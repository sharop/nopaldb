// src/python/graph.rs

use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use crate::Graph as RustGraph;
use crate::{LinkSpec, StorageEngine, StorageOptions, StorageProfile, UpsertRequest};
use super::{PyNqlResult, PyTransaction, to_py_result};
use super::{edge_to_pydict, node_to_pydict, parse_direction, parse_uuid};
use super::PyBulkLoader;

fn parse_profile(profile: &str) -> PyResult<StorageProfile> {
    match profile.to_ascii_lowercase().as_str() {
        "default" => Ok(StorageProfile::Default),
        "mobile" => Ok(StorageProfile::Mobile),
        "server" => Ok(StorageProfile::Server),
        _ => Err(PyErr::new::<pyo3::exceptions::PyValueError, _>(
            format!(
                "Invalid profile '{}'. Use 'default', 'mobile', or 'server'",
                profile
            ),
        )),
    }
}

/// Traduce el nombre del engine, rechazando los que ESTE build no trae.
///
/// El engine se valida contra lo compilado, no contra lo que el enum sabe
/// nombrar: el rechazo ocurre en la llamada, con un `ValueError` que dice qué
/// backends tiene ESTE build. `"auto"` (default desde 0.6.0) elige el motor
/// del directorio si ya hay una base y, si no, el del build.
fn parse_engine(engine: &str) -> PyResult<StorageEngine> {
    match engine.to_ascii_lowercase().as_str() {
        "auto" => Ok(StorageEngine::Auto),
        "redb" => Ok(StorageEngine::Redb),
        // Retirado en 0.8.0 (#141): el error lleva la receta de migración.
        "sled" => Err(PyErr::new::<pyo3::exceptions::PyValueError, _>(
            crate::storage::kv::SLED_REMOVED_RECIPE,
        )),
        _ => Err(PyErr::new::<pyo3::exceptions::PyValueError, _>(format!(
            "Invalid engine '{engine}'. Use one of: auto, redb"
        ))),
    }
}

fn engine_str(name: &str) -> &'static str {
    match name {
        "redb" => "redb",
        _ => "unknown",
    }
}

/// Envuelve un callable Python como callback de progreso del motor (#158).
///
/// El motor lo invoca desde el hilo del runtime Tokio mientras el hilo
/// Python que llamó está en `block_on` con el GIL SOLTADO (`py.detach`), así
/// que aquí se vuelve a tomar con `Python::attach`. Un error del callable no
/// puede propagarse a la operación (sería abortar un replay por un `print`
/// roto): se escribe en el log y se sigue.
fn progress_callback(callable: Py<PyAny>) -> crate::ProgressCallback {
    Arc::new(move |p: crate::Progress| {
        Python::attach(|py| {
            let event = PyDict::new(py);
            let ok = event
                .set_item("phase", p.phase)
                .and_then(|_| event.set_item("done", p.done))
                .and_then(|_| event.set_item("total", p.total))
                .and_then(|_| callable.bind(py).call1((event,)).map(|_| ()));
            if let Err(e) = ok {
                log::warn!("progress callback raised and was ignored: {e}");
            }
        })
    })
}

/// `EmbeddingIndexStats` como dict; lo comparten `embedding_index_stats` y la
/// sección `hnsw` de `get_stats`.
fn hnsw_stats_dict<'py>(py: Python<'py>, st: &crate::EmbeddingIndexStats) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("model", &st.model)?;
    dict.set_item("size", st.size)?;
    dict.set_item("tombstones", st.tombstones)?;
    dict.set_item("dimension", st.dimension)?;
    dict.set_item("needs_rebuild", st.needs_rebuild)?;
    dict.set_item("persisted", st.persisted)?;
    dict.set_item("loaded_from_disk_ms", st.loaded_from_disk_ms)?;
    Ok(dict)
}

/// Python wrapper for NopalDB Graph
#[pyclass(name = "Graph")]
pub struct PyGraph {
    // Mutex<Option<...>> permite que close() extraiga y suelte el Arc, liberando
    // el lock del motor aunque el objeto Python siga vivo.
    inner: Mutex<Option<Arc<RustGraph>>>,
}

impl PyGraph {
    /// Devuelve un clone del Arc interno, o error si el grafo ya fue cerrado.
    pub(crate) fn graph(&self) -> PyResult<Arc<RustGraph>> {
        self.inner
            .lock()
            .map_err(|_| PyErr::new::<pyo3::exceptions::PyRuntimeError, _>(
                "Graph mutex poisoned"
            ))?
            .as_ref()
            .ok_or_else(|| PyErr::new::<pyo3::exceptions::PyRuntimeError, _>(
                "Graph is closed"
            ))
            .map(Arc::clone)
    }
}

#[pymethods]
impl PyGraph {
    /// Open a graph database
    #[staticmethod]
    fn open(py: Python<'_>, path: &str) -> PyResult<Self> {
        let graph = crate::python::runtime::block_on(py, async {
            RustGraph::open(path).await
        });

        to_py_result(graph).map(|g| PyGraph {
            inner: Mutex::new(Some(Arc::new(g))),
        })
    }

    /// Open a graph database with runtime profile.
    ///
    /// profile: "default" | "mobile" | "server"
    #[staticmethod]
    #[pyo3(signature = (path, profile="default"))]
    fn open_with_profile(py: Python<'_>, path: &str, profile: &str) -> PyResult<Self> {
        let profile = parse_profile(profile)?;
        let graph = crate::python::runtime::block_on(py, async { RustGraph::open_with_profile(path, profile).await });
        to_py_result(graph).map(|g| PyGraph {
            inner: Mutex::new(Some(Arc::new(g))),
        })
    }

    /// Open a graph database with explicit storage options.
    ///
    /// engine: "auto" (default) or "redb", the only engine since 0.8.0.
    ///     "sled" raises ValueError with the migration recipe, and so does
    ///     opening a sled database from 0.5.x: migrate it with NopalDB 0.7
    ///     (`pip install "nopaldb==0.7.*"`, then `Graph.migrate`).
    /// profile: "default" | "mobile" | "server"
    /// on_progress: optional callable receiving a dict
    ///     `{"phase": str, "done": int, "total": int | None}` while the open
    ///     replays the WAL or rebuilds adjacency/indexes, and afterwards for
    ///     every long operation on this graph (same as
    ///     `set_progress_callback`). Called from a worker thread every ~1000
    ///     items or ~250 ms; keep it cheap.
    ///
    /// Example:
    ///     >>> g = nopaldb.Graph.open_with_options("big.db",
    ///     ...         on_progress=lambda e: print(e["phase"], e["done"], e["total"]))
    #[staticmethod]
    #[pyo3(signature = (path, engine="auto", profile="default", on_progress=None))]
    fn open_with_options(
        py: Python<'_>,
        path: &str,
        engine: &str,
        profile: &str,
        on_progress: Option<Py<PyAny>>,
    ) -> PyResult<Self> {
        let engine = parse_engine(engine)?;
        let profile = parse_profile(profile)?;
        let options = StorageOptions { engine, profile, ..Default::default() };
        let progress = on_progress.map(progress_callback);

        let graph = crate::python::runtime::block_on(py, async {
            RustGraph::open_with_progress(path, options, progress).await
        });
        to_py_result(graph).map(|g| PyGraph {
            inner: Mutex::new(Some(Arc::new(g))),
        })
    }

    /// Create in-memory graph
    #[staticmethod]
    fn in_memory(py: Python<'_>, ) -> PyResult<Self> {
        let graph = crate::python::runtime::block_on(py, async {
            RustGraph::in_memory().await
        });

        to_py_result(graph).map(|g| PyGraph {
            inner: Mutex::new(Some(Arc::new(g))),
        })
    }

    /// Create in-memory graph with runtime profile.
    ///
    /// profile: "default" | "mobile" | "server"
    #[staticmethod]
    #[pyo3(signature = (profile="default"))]
    fn in_memory_with_profile(py: Python<'_>, profile: &str) -> PyResult<Self> {
        let profile = parse_profile(profile)?;
        let graph = crate::python::runtime::block_on(py, async { RustGraph::in_memory_with_profile(profile).await });
        to_py_result(graph).map(|g| PyGraph {
            inner: Mutex::new(Some(Arc::new(g))),
        })
    }

    /// Create in-memory graph with explicit storage options.
    ///
    /// engine: same values as `open_with_options`; "auto" means the build's
    ///     default engine (redb).
    /// profile: "default" | "mobile" | "server"
    #[staticmethod]
    #[pyo3(signature = (engine="auto", profile="default"))]
    fn in_memory_with_options(py: Python<'_>, engine: &str, profile: &str) -> PyResult<Self> {
        let engine = parse_engine(engine)?;
        let profile = parse_profile(profile)?;
        let options = StorageOptions { engine, profile, ..Default::default() };

        let graph = crate::python::runtime::block_on(py, async { RustGraph::in_memory_with_options(options).await });
        to_py_result(graph).map(|g| PyGraph {
            inner: Mutex::new(Some(Arc::new(g))),
        })
    }

    // -------------------------------------------------------------------------
    // Retrieval: fetch by id and expand the neighbourhood (GraphRAG, 0.6.8)
    // -------------------------------------------------------------------------

    /// Node by id: `{"id", "label", "properties"}`, or None if it does not exist.
    ///
    /// A point read, no scan. Until 0.6.7 the only way from Python was NQL
    /// `where n.id = "…"`, which scanned the whole label (327 ms with 100k
    /// nodes). Raises ValueError for a string that is not a UUID.
    fn get_node(&self, py: Python<'_>, id: &str) -> PyResult<Option<Py<PyDict>>> {
        let graph = self.graph()?;
        let id = parse_uuid(id, "node")?;
        let nodes = to_py_result(crate::python::runtime::block_on(py, async move { graph.get_nodes(&[id]).await }))?;
        nodes.into_iter().next().flatten().map(|n| node_to_pydict(py, &n).map(|d| d.unbind())).transpose()
    }

    /// Nodes by id, in input order; None in the position of an id that does
    /// not exist. Use it to hydrate the hits of `knn_nodes`/`search_hybrid`
    /// in one call (or pass `hydrate=True` to them).
    fn get_nodes(&self, py: Python<'_>, ids: Vec<String>) -> PyResult<Vec<Option<Py<PyDict>>>> {
        let graph = self.graph()?;
        let ids = ids.iter().map(|s| parse_uuid(s, "node")).collect::<PyResult<Vec<_>>>()?;
        let nodes = to_py_result(crate::python::runtime::block_on(py, async move { graph.get_nodes(&ids).await }))?;
        nodes
            .iter()
            .map(|n| n.as_ref().map(|n| node_to_pydict(py, n).map(|d| d.unbind())).transpose())
            .collect()
    }

    /// Edge by id: `{"id", "source", "target", "type", "properties"}`, or None.
    fn get_edge(&self, py: Python<'_>, id: &str) -> PyResult<Option<Py<PyDict>>> {
        let graph = self.graph()?;
        let id = parse_uuid(id, "edge")?;
        let edges = to_py_result(crate::python::runtime::block_on(py, async move { graph.get_edges(&[id]).await }))?;
        edges.into_iter().next().flatten().map(|e| edge_to_pydict(py, &e).map(|d| d.unbind())).transpose()
    }

    /// Edges by id, in input order; None where the id does not exist.
    fn get_edges(&self, py: Python<'_>, ids: Vec<String>) -> PyResult<Vec<Option<Py<PyDict>>>> {
        let graph = self.graph()?;
        let ids = ids.iter().map(|s| parse_uuid(s, "edge")).collect::<PyResult<Vec<_>>>()?;
        let edges = to_py_result(crate::python::runtime::block_on(py, async move { graph.get_edges(&ids).await }))?;
        edges
            .iter()
            .map(|e| e.as_ref().map(|e| edge_to_pydict(py, e).map(|d| d.unbind())).transpose())
            .collect()
    }

    /// Neighbouring nodes of `id` at one hop, as node dicts.
    ///
    /// direction: "out" (default), "in" or "both". edge_types: keep only
    /// these relationship types. A neighbour reachable through several
    /// edges appears once.
    #[pyo3(signature = (id, direction="out", edge_types=None))]
    fn neighbors(&self, py: Python<'_>, id: &str, direction: &str, edge_types: Option<Vec<String>>) -> PyResult<Vec<Py<PyDict>>> {
        let graph = self.graph()?;
        let id = parse_uuid(id, "node")?;
        let opts = crate::ExpandOptions { direction: parse_direction(direction)?, edge_types, max_nodes: usize::MAX, ..Default::default() };
        let nb = to_py_result(crate::python::runtime::block_on(py, async move { graph.neighborhood(&[id], 1, &opts).await }))?;
        nb.nodes
            .iter()
            .filter(|n| nb.depth_of.get(&n.id) == Some(&1))
            .map(|n| node_to_pydict(py, n).map(|d| d.unbind()))
            .collect()
    }

    /// Leiden communities (CPM, Traag et al. 2019) as {node_id: community}.
    ///
    /// labels / edge_types: only nodes with these labels and edges of these
    /// types take part (e.g. labels=["Entity"] leaves text chunks out).
    /// weight: numeric edge property used as weight; the weight of a pair is
    /// the sum of its edges (an edge without the property weighs 1). Without
    /// it every connected pair weighs 1, as before. gamma: CPM resolution
    /// (default 0.1); with weights it compares against weight density. Same
    /// options and same cached result as NQL `leiden(n, ...)`. Runs with the
    /// GIL released.
    ///
    /// Example:
    ///     >>> comms = graph.leiden(labels=["Entity"], edge_types=["RELATED"], weight="w")
    #[cfg(feature = "algorithms")]
    #[pyo3(signature = (labels=None, edge_types=None, weight=None, gamma=0.1))]
    fn leiden(
        &self,
        py: Python<'_>,
        labels: Option<Vec<String>>,
        edge_types: Option<Vec<String>>,
        weight: Option<String>,
        gamma: f64,
    ) -> PyResult<std::collections::HashMap<String, usize>> {
        if !(gamma.is_finite() && gamma > 0.0) {
            return Err(PyErr::new::<pyo3::exceptions::PyValueError, _>("gamma must be a number > 0"));
        }
        let graph = self.graph()?;
        let config = crate::algorithms::community::LeidenConfig {
            gamma,
            labels,
            edge_types,
            weight_property: weight,
            ..Default::default()
        };
        let parts = to_py_result(crate::python::runtime::block_on(py, async move {
            crate::query::nql::executor::aggregations::get_or_compute_leiden(&graph, &config).await
        }))?;
        Ok(parts.into_iter().map(|(id, c)| (id.to_string(), c)).collect())
    }

    /// Structural holes (Burt 1992) as {node_id: {"constraint",
    /// "effective_size", "efficiency"}}.
    ///
    /// constraint: how tied a node is because its contacts know each other;
    /// low means many structural holes (a broker). It can exceed 1 in small
    /// dense networks. effective_size: contacts that are not redundant.
    /// efficiency: effective_size over the number of contacts. A node
    /// without contacts is absent: its measures are undefined, not 0.
    ///
    /// Contacts are predecessors and successors; a tie is the sum of the
    /// edges in both directions, so parallel edges add up (as NetworkX on a
    /// DiGraph with summed weights). labels / edge_types: scope, as in
    /// `leiden`. weight: numeric edge property (an edge without it weighs 1).
    /// Same options and result as NQL `constraint(n, ...)` and
    /// `effective_size(n, ...)`. Runs over the whole graph with the GIL
    /// released.
    ///
    /// Example:
    ///     >>> holes = graph.structural_holes(edge_types=["KNOWS"])
    ///     >>> brokers = sorted(holes, key=lambda n: holes[n]["constraint"])[:5]
    #[cfg(feature = "algorithms")]
    #[pyo3(signature = (labels=None, edge_types=None, weight=None))]
    fn structural_holes(
        &self,
        py: Python<'_>,
        labels: Option<Vec<String>>,
        edge_types: Option<Vec<String>>,
        weight: Option<String>,
    ) -> PyResult<Py<PyDict>> {
        let graph = self.graph()?;
        let config = crate::algorithms::StructuralHolesConfig { labels, edge_types, weight_property: weight };
        let scores = to_py_result(crate::python::runtime::block_on(py, async move {
            crate::algorithms::StructuralHoles::new(config).compute(&*graph).await
        }))?;
        let out = PyDict::new(py);
        for (id, s) in scores {
            let d = PyDict::new(py);
            d.set_item("constraint", s.constraint)?;
            d.set_item("effective_size", s.effective_size)?;
            d.set_item("efficiency", s.efficiency)?;
            out.set_item(id.to_string(), d)?;
        }
        Ok(out.unbind())
    }

    /// Leiden community hierarchy, coarsest first: a list of
    /// {node_id: community}, one per level.
    ///
    /// Level 0 is `leiden(...)` with the same options. For level L+1 every
    /// community of level L with more than `max_cluster_size` nodes is split
    /// again by Leiden on its own subgraph with gamma ·
    /// resolution_factor^(L+1); smaller ones carry over. Stops when nothing
    /// splits or at `max_levels`. Every community of level L+1 lies inside
    /// one community of level L, so a node's parent community is simply its
    /// community one level up. Not cached; runs with the GIL released.
    ///
    /// Example:
    ///     >>> levels = graph.leiden_hierarchy(labels=["Entity"], max_cluster_size=10)
    ///     >>> top, finer = levels[0], levels[-1]
    #[cfg(feature = "algorithms")]
    #[pyo3(signature = (
        labels=None, edge_types=None, weight=None, gamma=0.1,
        max_cluster_size=10, resolution_factor=2.0, max_levels=8
    ))]
    #[allow(clippy::too_many_arguments)]
    fn leiden_hierarchy(
        &self,
        py: Python<'_>,
        labels: Option<Vec<String>>,
        edge_types: Option<Vec<String>>,
        weight: Option<String>,
        gamma: f64,
        max_cluster_size: usize,
        resolution_factor: f64,
        max_levels: usize,
    ) -> PyResult<Vec<std::collections::HashMap<String, usize>>> {
        if !(gamma.is_finite() && gamma > 0.0) {
            return Err(PyErr::new::<pyo3::exceptions::PyValueError, _>("gamma must be a number > 0"));
        }
        let graph = self.graph()?;
        let config = crate::algorithms::community::LeidenConfig {
            gamma,
            labels,
            edge_types,
            weight_property: weight,
            ..Default::default()
        };
        let options =
            crate::algorithms::community::LeidenHierarchyOptions { max_cluster_size, resolution_factor, max_levels };
        let hierarchy = to_py_result(crate::python::runtime::block_on(py, async move {
            crate::algorithms::community::LeidenCommunity::new(config).detect_hierarchy(graph.as_ref(), &options).await
        }))?;
        Ok(hierarchy
            .levels
            .into_iter()
            .map(|level| level.into_iter().map(|(id, c)| (id.to_string(), c)).collect())
            .collect())
    }

    /// Persist a community hierarchy as graph nodes with stable keys.
    ///
    /// `levels` is what `leiden_hierarchy(...)` returns: a list of
    /// {node_id: community}, coarsest first, nested. Writes
    /// (:Community {partition, level, key, size}), (member)-[:IN_COMMUNITY]->
    /// (community) for every level and (level L)-[:PARENT_OF]->(level L+1),
    /// as a diff against what `partition` already holds, in one transaction.
    /// A community that overlaps a previous one of its level by Jaccard >=
    /// `min_jaccard` keeps its key and node id, so whatever hangs from it (a
    /// report) stays attached; a new one gets a key derived from its members.
    /// Re-running on an unchanged partition writes nothing. Returns counts:
    /// communities, kept_keys, created, updated, deleted, memberships_added,
    /// memberships_removed, parent_links_added, parent_links_removed.
    ///
    /// Example:
    ///     >>> levels = graph.leiden_hierarchy(labels=["Entity"])
    ///     >>> graph.materialize_communities(levels)["kept_keys"]
    #[pyo3(signature = (levels, partition="leiden", min_jaccard=0.5))]
    fn materialize_communities(
        &self,
        py: Python<'_>,
        levels: Vec<std::collections::HashMap<String, usize>>,
        partition: &str,
        min_jaccard: f64,
    ) -> PyResult<std::collections::HashMap<&'static str, usize>> {
        let graph = self.graph()?;
        let mut parsed = Vec::with_capacity(levels.len());
        for level in levels {
            let mut map = std::collections::HashMap::with_capacity(level.len());
            for (id, c) in level {
                map.insert(parse_uuid(&id, "node")?, c);
            }
            parsed.push(map);
        }
        let options = crate::graph::communities::CommunityMaterializeOptions {
            partition: partition.to_string(),
            min_jaccard,
        };
        let r = to_py_result(crate::python::runtime::block_on(py, async move {
            graph.materialize_communities(&parsed, &options).await
        }))?;
        Ok(std::collections::HashMap::from([
            ("communities", r.communities),
            ("kept_keys", r.kept_keys),
            ("created", r.created),
            ("updated", r.updated),
            ("deleted", r.deleted),
            ("memberships_added", r.memberships_added),
            ("memberships_removed", r.memberships_removed),
            ("parent_links_added", r.parent_links_added),
            ("parent_links_removed", r.parent_links_removed),
        ]))
    }

    /// The members of the materialized community `community_key`, as a list
    /// of ids sorted by id: the universe for a search "inside this
    /// community" (`search_hybrid(candidates=…)`).
    ///
    /// With `via="MENTIONS"`, instead of the members it returns the nodes
    /// that have a `MENTIONS` edge pointing at one of them: communities are
    /// usually computed on entities while the search runs on chunks, and
    /// this is the hop between them. Reads only the edges of that community
    /// and of its members, never the whole graph. Unknown key → error.
    #[pyo3(signature = (community_key, via=None))]
    fn community_members(&self, py: Python<'_>, community_key: &str, via: Option<String>) -> PyResult<Vec<String>> {
        let graph = self.graph()?;
        let key = community_key.to_string();
        let ids = to_py_result(crate::python::runtime::block_on(py, async move {
            match via {
                Some(edge_type) => graph.community_members_via(&key, &edge_type).await,
                None => graph.community_members(&key).await,
            }
        }))?;
        Ok(ids.iter().map(|id| id.to_string()).collect())
    }

    /// Current fingerprint of the content a community report summarizes:
    /// its members (label and properties) and the edges between them (type
    /// and properties). `upsert_community_report` stores it as
    /// `source_version`; `stale_reports` compares against it.
    fn community_fingerprint(&self, py: Python<'_>, community_key: &str) -> PyResult<String> {
        let graph = self.graph()?;
        let key = community_key.to_string();
        to_py_result(crate::python::runtime::block_on(py, async move { graph.community_fingerprint(&key).await }))
    }

    /// Write (or rewrite) the report of a community: upserts
    /// (:Report {community_key, partition, level, title, summary, rating,
    /// generated_at, source_version})-[:SUMMARIZES]->(:Community), one per
    /// community, with source_version = the community's current fingerprint.
    /// `vector`/`model` embed the summary so reports can be searched by
    /// similarity. NopalDB does not call the LLM: you pass what it wrote.
    /// Returns (outcome, report_id).
    ///
    /// Example:
    ///     >>> g.upsert_community_report(key, title, summary, rating=7.5,
    ///     ...                           vector=embed(summary), model="m")
    #[pyo3(signature = (community_key, title, summary, rating=None, vector=None, model=None))]
    #[allow(clippy::too_many_arguments)]
    fn upsert_community_report(
        &self,
        py: Python<'_>,
        community_key: &str,
        title: String,
        summary: String,
        rating: Option<f64>,
        vector: Option<Vec<f32>>,
        model: Option<String>,
    ) -> PyResult<(String, String)> {
        let embedding = match (vector, model) {
            (Some(v), Some(m)) => Some((v, m)),
            (None, None) => None,
            _ => {
                return Err(PyErr::new::<pyo3::exceptions::PyValueError, _>(
                    "vector and model go together",
                ))
            }
        };
        let graph = self.graph()?;
        let key = community_key.to_string();
        let report = crate::graph::communities::CommunityReport { title, summary, rating, embedding };
        let (outcome, id) = to_py_result(crate::python::runtime::block_on(py, async move {
            graph.upsert_community_report(&key, report).await
        }))?;
        Ok((outcome.as_str().to_string(), id.to_string()))
    }

    /// Communities of `partition` (of `level`, or of every level) whose
    /// report is missing or stale, plus orphan reports (their community no
    /// longer exists), sorted by level and key. Each item:
    /// {"status": "missing" | "stale" | "orphan", "community_key", "level",
    /// "community": id or None, "report": id or None}. A community whose
    /// report is up to date is not listed.
    #[pyo3(signature = (partition="leiden", level=None))]
    fn stale_reports(
        &self,
        py: Python<'_>,
        partition: &str,
        level: Option<usize>,
    ) -> PyResult<Vec<Py<PyDict>>> {
        let graph = self.graph()?;
        let partition = partition.to_string();
        let stale = to_py_result(crate::python::runtime::block_on(py, async move {
            graph.stale_reports(&partition, level).await
        }))?;
        stale
            .into_iter()
            .map(|s| {
                let d = PyDict::new(py);
                d.set_item("status", s.status.as_str())?;
                d.set_item("community_key", s.community_key)?;
                d.set_item("level", s.level)?;
                d.set_item("community", s.community.map(|id| id.to_string()))?;
                d.set_item("report", s.report.map(|id| id.to_string()))?;
                Ok(d.unbind())
            })
            .collect()
    }

    /// Number of edges incident to `id`: "out", "in" or "both" (default).
    #[pyo3(signature = (id, direction="both"))]
    fn degree(&self, py: Python<'_>, id: &str, direction: &str) -> PyResult<usize> {
        let graph = self.graph()?;
        let id = parse_uuid(id, "node")?;
        let direction = parse_direction(direction)?;
        to_py_result(crate::python::runtime::block_on(py, async move { graph.degree(id, direction).await }))
    }

    /// The neighbourhood of `ids` up to `depth` hops, in one call: the
    /// context subgraph of a GraphRAG.
    ///
    /// `direction` is "out" (the default: only the edges leaving each node),
    /// "in" or "both". Seeded at a node that only receives edges, such as an
    /// entity that documents MENTION, "out" returns the seed alone: pass
    /// direction="both" for the context around it.
    ///
    /// BFS by node: a node reachable by several paths appears once, at its
    /// minimum depth; seeds are depth 0. Edge ids come from the in-memory
    /// adjacency, edges are filtered by type BEFORE their target node is
    /// read, `labels` keeps only nodes with those labels (a filtered node is
    /// neither returned nor expanded; seeds are not filtered), `max_nodes`
    /// caps the result (then `truncated` is True) and `max_edges_per_node`
    /// caps how many edges of one node are considered: the first ones, in
    /// adjacency order, that pass the edge filters (the brake on a
    /// super-node; until 0.11.15 it cut before filtering by type). `within` = [ids] restricts the walk to that set, like
    /// `labels` (a node outside is neither returned nor expanded; seeds are
    /// not filtered), checked before the node is read. `within` restricts
    /// nodes, not edges: an edge between two nodes of `within` is returned.
    ///
    /// Edge filter (0.11.16, #493): `edge_ids` = [edge ids] walks only those
    /// edges; `edge_where` = {"key": [allowed values]} walks only edges whose
    /// property `key` has one of the values (several keys: all must hold).
    /// An edge without the property does not pass, and an empty list lets no
    /// edge through. The filter applies during the walk: a node reached only
    /// through excluded edges is not returned, and PPR scores come from the
    /// filtered subgraph. Values compare exactly (1 is not 1.0). Runs with
    /// the GIL released.
    ///
    /// rank="ppr" (0.6.10, #176): when the neighbourhood does not fit in
    /// `max_nodes`, keep the most relevant nodes instead of BFS order. The BFS
    /// gathers up to `candidate_factor * max_nodes` candidates, a Personalized
    /// PageRank seeded at `ids` runs over them in memory (`alpha` = teleport
    /// probability, `iterations` power steps, `seed_weights` = {id: weight},
    /// e.g. the search score of each hit), and the best by score are kept.
    /// Seeds always stay. Deterministic: ties break by node id.
    ///
    /// Returns:
    ///     dict: {"nodes": [node dicts, seeds first], "edges": [edge dicts
    ///     whose both endpoints are in "nodes"], "depth": {id: int},
    ///     "score": {id: float} (PPR score; empty with rank="bfs"),
    ///     "truncated": bool}
    ///
    /// Example:
    ///     >>> hits = graph.search_hybrid(text=q, vector=v, model="m", k=10)
    ///     >>> ctx = graph.neighborhood([h["node_id"] for h in hits], depth=1,
    ///     ...                          edge_types=["MENTIONS"], max_nodes=200)
    #[pyo3(signature = (ids, depth=1, direction="out", edge_types=None, labels=None, max_nodes=1000, max_edges_per_node=None, rank="bfs", alpha=0.15, iterations=20, candidate_factor=5, seed_weights=None, within=None, edge_ids=None, edge_where=None))]
    #[allow(clippy::too_many_arguments)]
    fn neighborhood(
        &self,
        py: Python<'_>,
        ids: Vec<String>,
        depth: usize,
        direction: &str,
        edge_types: Option<Vec<String>>,
        labels: Option<Vec<String>>,
        max_nodes: usize,
        max_edges_per_node: Option<usize>,
        rank: &str,
        alpha: f64,
        iterations: usize,
        candidate_factor: usize,
        seed_weights: Option<std::collections::HashMap<String, f64>>,
        within: Option<Vec<String>>,
        edge_ids: Option<Vec<String>>,
        edge_where: Option<Bound<'_, PyDict>>,
    ) -> PyResult<Py<PyDict>> {
        let graph = self.graph()?;
        let ids = ids.iter().map(|s| parse_uuid(s, "node")).collect::<PyResult<Vec<_>>>()?;
        let within = within_from_py(within)?;
        let edge_filter = edge_filter_from_py(edge_ids, edge_where.as_ref())?;
        let rank = match rank {
            "bfs" => crate::Rank::Bfs,
            "ppr" => {
                if !(0.0..=1.0).contains(&alpha) {
                    return Err(PyErr::new::<pyo3::exceptions::PyValueError, _>("alpha must be in [0, 1]"));
                }
                let seed_weights = match seed_weights {
                    Some(m) => Some(
                        m.iter()
                            .map(|(k, v)| parse_uuid(k, "seed").map(|id| (id, *v)))
                            .collect::<PyResult<std::collections::HashMap<_, _>>>()?,
                    ),
                    None => None,
                };
                crate::Rank::Ppr { alpha, iterations, candidate_factor, seed_weights }
            }
            other => {
                return Err(PyErr::new::<pyo3::exceptions::PyValueError, _>(format!(
                    "rank must be \"bfs\" or \"ppr\", got {other:?}"
                )))
            }
        };
        let opts = crate::ExpandOptions { direction: parse_direction(direction)?, edge_types, labels, max_nodes, max_edges_per_node, rank, within, edge_filter };
        let nb = to_py_result(crate::python::runtime::block_on(py, async move { graph.neighborhood(&ids, depth, &opts).await }))?;
        let out = PyDict::new(py);
        let nodes = PyList::empty(py);
        for n in &nb.nodes {
            nodes.append(node_to_pydict(py, n)?)?;
        }
        let edges = PyList::empty(py);
        for e in &nb.edges {
            edges.append(edge_to_pydict(py, e)?)?;
        }
        let depth_map = PyDict::new(py);
        for (id, d) in &nb.depth_of {
            depth_map.set_item(id.to_string(), *d)?;
        }
        out.set_item("nodes", nodes)?;
        out.set_item("edges", edges)?;
        out.set_item("depth", depth_map)?;
        let score_map = PyDict::new(py);
        for (id, s) in &nb.score_of {
            score_map.set_item(id.to_string(), *s)?;
        }
        out.set_item("score", score_map)?;
        out.set_item("truncated", nb.truncated)?;
        Ok(out.into())
    }

    /// Shortest path, in hops, from `a` to `b`, with its nodes AND edges
    /// (0.11.4, #416). With several edges between the same pair, the edges
    /// say which one the path took. Same walk and filters as `neighborhood`:
    /// `edge_types` keeps only edges of those types, `direction` is "out",
    /// "in" or "both", and `max_depth` caps the hops (a longer path counts as
    /// none). Among paths of the same length it returns the first the BFS
    /// reaches, which depends on adjacency (insertion) order. Each edge is
    /// returned as stored: with "in" or "both" its source may be the later
    /// node of the path.
    ///
    /// `within` (0.11.16, #493) = [ids] keeps the whole path inside that set,
    /// `a` and `b` included: if either is outside, there is no path.
    /// `edge_ids` and `edge_where` filter edges as in `neighborhood`. Runs
    /// with the GIL released.
    ///
    /// Returns:
    ///     dict | None: {"nodes": [node dicts, a to b], "edges": [edge
    ///     dicts, edges[i] joins nodes[i] and nodes[i+1]], "length": hops};
    ///     None if there is no path or `a`/`b` does not exist. a == b gives
    ///     one node, no edges, length 0.
    ///
    /// Example:
    ///     >>> p = graph.shortest_path(a, b, edge_types=["KNOWS"], direction="both")
    ///     >>> [e["type"] for e in p["edges"]] if p else None
    #[pyo3(signature = (a, b, edge_types=None, direction="out", max_depth=None, within=None, edge_ids=None, edge_where=None))]
    #[allow(clippy::too_many_arguments)]
    fn shortest_path(
        &self,
        py: Python<'_>,
        a: &str,
        b: &str,
        edge_types: Option<Vec<String>>,
        direction: &str,
        max_depth: Option<usize>,
        within: Option<Vec<String>>,
        edge_ids: Option<Vec<String>>,
        edge_where: Option<Bound<'_, PyDict>>,
    ) -> PyResult<Option<Py<PyDict>>> {
        let graph = self.graph()?;
        let (a, b) = (parse_uuid(a, "a")?, parse_uuid(b, "b")?);
        let opts = crate::PathOptions {
            direction: parse_direction(direction)?,
            edge_types,
            max_depth,
            within: within_from_py(within)?,
            edge_filter: edge_filter_from_py(edge_ids, edge_where.as_ref())?,
        };
        let path = to_py_result(crate::python::runtime::block_on(py, async move {
            graph.shortest_path_between(a, b, &opts).await
        }))?;
        let Some(path) = path else { return Ok(None) };
        let out = PyDict::new(py);
        let nodes = PyList::empty(py);
        for n in &path.nodes {
            nodes.append(node_to_pydict(py, n)?)?;
        }
        let edges = PyList::empty(py);
        for e in &path.edges {
            edges.append(edge_to_pydict(py, e)?)?;
        }
        out.set_item("nodes", nodes)?;
        out.set_item("edges", edges)?;
        out.set_item("length", path.len())?;
        Ok(Some(out.into()))
    }

    /// One hop from `ids` along `edge_types` (0.11.16, #498), with a report
    /// of what was not traversed. Use it to walk a graph step by step: the
    /// `targets` of one step are the `ids` of the next.
    ///
    /// Unlike `neighborhood(ids, depth=1)`, a target that is also one of
    /// `ids` counts (with B1 -CITES-> B2 and ids [B1, B2], B2 is a target),
    /// each traversed edge says which source led to which target, and the
    /// report says why a step came out short: a source with no edge that
    /// passes, a source never expanded because `max_targets` filled, edges
    /// left unexamined by `max_edges_per_node`, targets dropped by
    /// `target_labels` or `within`, and ids that do not exist.
    ///
    /// `edge_types` must not be empty. `direction` is "out" (default), "in"
    /// or "both"; with "both" an edge between two sources comes out once from
    /// each. `edge_ids` / `edge_where` filter edges as in `neighborhood`;
    /// `within` = [ids] restricts targets, not sources; `max_targets` caps
    /// distinct targets; `max_edges_per_node` caps the edges that pass, per
    /// source (as in `neighborhood`). `ids_unread` counts edge ids left
    /// unexamined by that cap; with a type or property filter it does not
    /// say how many would have passed (knowing it means reading them).
    /// Deterministic: everything comes in the order of `ids`, then adjacency
    /// order. Runs with the GIL released.
    ///
    /// Returns:
    ///     dict: {"edges": [{"source": id, "target": id, "edge": edge dict}],
    ///     "targets": [node dicts, distinct, first-seen order],
    ///     "sources": [{"source", "expanded", "edges_passed", "edges_kept",
    ///     "ids_unread"}], "missing_sources": [ids], "rejected_by_label":
    ///     [ids], "rejected_by_within": [ids], "truncated": bool}
    ///
    /// Example:
    ///     >>> step = graph.run_step(anchor_ids, ["DIRECTED_BY"])
    ///     >>> nxt = graph.run_step([n["id"] for n in step["targets"]], ["BORN_IN"])
    #[pyo3(signature = (ids, edge_types, direction="out", target_labels=None, within=None, edge_ids=None, edge_where=None, max_targets=1000, max_edges_per_node=None))]
    #[allow(clippy::too_many_arguments)]
    fn run_step(
        &self,
        py: Python<'_>,
        ids: Vec<String>,
        edge_types: Vec<String>,
        direction: &str,
        target_labels: Option<Vec<String>>,
        within: Option<Vec<String>>,
        edge_ids: Option<Vec<String>>,
        edge_where: Option<Bound<'_, PyDict>>,
        max_targets: usize,
        max_edges_per_node: Option<usize>,
    ) -> PyResult<Py<PyDict>> {
        let graph = self.graph()?;
        let ids = ids.iter().map(|s| parse_uuid(s, "node")).collect::<PyResult<Vec<_>>>()?;
        let mut q = crate::StepQuery::new(ids, edge_types);
        q.direction = parse_direction(direction)?;
        q.target_labels = target_labels;
        q.within = within_from_py(within)?;
        q.edge_filter = edge_filter_from_py(edge_ids, edge_where.as_ref())?;
        q.max_targets = max_targets;
        q.max_edges_per_node = max_edges_per_node;
        let r = to_py_result(crate::python::runtime::block_on(py, async move { graph.run_step(q).await }))?;

        let ids_list = |v: &[crate::NodeId]| -> PyResult<Bound<'_, PyList>> {
            PyList::new(py, v.iter().map(|id| id.to_string()))
        };
        let edges = PyList::empty(py);
        for e in &r.edges {
            let d = PyDict::new(py);
            d.set_item("source", e.source.to_string())?;
            d.set_item("target", e.target.to_string())?;
            d.set_item("edge", edge_to_pydict(py, &e.edge)?)?;
            edges.append(d)?;
        }
        let targets = PyList::empty(py);
        for n in &r.targets {
            targets.append(node_to_pydict(py, n)?)?;
        }
        let sources = PyList::empty(py);
        for o in &r.sources {
            let d = PyDict::new(py);
            d.set_item("source", o.source.to_string())?;
            d.set_item("expanded", o.expanded)?;
            d.set_item("edges_passed", o.edges_passed)?;
            d.set_item("edges_kept", o.edges_kept)?;
            d.set_item("ids_unread", o.ids_unread)?;
            sources.append(d)?;
        }
        let out = PyDict::new(py);
        out.set_item("edges", edges)?;
        out.set_item("targets", targets)?;
        out.set_item("sources", sources)?;
        out.set_item("missing_sources", ids_list(&r.missing_sources)?)?;
        out.set_item("rejected_by_label", ids_list(&r.rejected_by_label)?)?;
        out.set_item("rejected_by_within", ids_list(&r.rejected_by_within)?)?;
        out.set_item("truncated", r.truncated)?;
        Ok(out.into())
    }

    /// Which relation types touch a set of nodes (0.11.16, #500): one row per
    /// (type, direction) with how many edges there are, from how many of the
    /// nodes and to how many distinct neighbours. Use it to choose the
    /// `edge_types` of `run_step` from what is around a set, without listing
    /// the whole schema (`get_schema` gives the types of the whole graph).
    ///
    /// `direction` defaults to "both" (unlike `run_step`): each row says
    /// "out" or "in". An edge between two nodes of the set counts once from
    /// each side; a self-loop counts once, as "out" unless direction="in".
    /// `edge_ids` / `edge_where` filter edges as in `neighborhood`.
    /// `neighbor_labels=True` also counts the labels of the distinct
    /// neighbours, which reads each of them.
    ///
    /// Cost: edge types are not in the in-memory adjacency, so every edge
    /// touching a node is read, as `run_step` with every type would.
    /// `max_edges_per_node` caps that per node; with a cap the counts are
    /// lower bounds, `sources[i]["ids_unread"]` says how many edge ids were
    /// left unexamined and `truncated` is True. Rows come sorted by edges
    /// (descending), then type, then "out" before "in". Runs with the GIL
    /// released.
    ///
    /// Returns:
    ///     dict: {"relations": [{"type", "direction": "out" | "in", "edges",
    ///     "sources", "neighbors", "neighbor_labels": {label: count}}],
    ///     "sources": [{"source", "edges_read", "ids_unread"}],
    ///     "missing_sources": [ids], "truncated": bool}
    ///
    /// Example:
    ///     >>> around = graph.probe(anchor_ids, neighbor_labels=True)
    ///     >>> [(r["type"], r["direction"], r["edges"]) for r in around["relations"]]
    #[pyo3(signature = (ids, direction="both", edge_ids=None, edge_where=None, max_edges_per_node=None, neighbor_labels=false))]
    #[allow(clippy::too_many_arguments)]
    fn probe(
        &self,
        py: Python<'_>,
        ids: Vec<String>,
        direction: &str,
        edge_ids: Option<Vec<String>>,
        edge_where: Option<Bound<'_, PyDict>>,
        max_edges_per_node: Option<usize>,
        neighbor_labels: bool,
    ) -> PyResult<Py<PyDict>> {
        let graph = self.graph()?;
        let ids = ids.iter().map(|s| parse_uuid(s, "node")).collect::<PyResult<Vec<_>>>()?;
        let mut q = crate::ProbeQuery::new(ids);
        q.direction = parse_direction(direction)?;
        q.edge_filter = edge_filter_from_py(edge_ids, edge_where.as_ref())?;
        q.max_edges_per_node = max_edges_per_node;
        q.neighbor_labels = neighbor_labels;
        let r = to_py_result(crate::python::runtime::block_on(py, async move { graph.probe(q).await }))?;

        let relations = PyList::empty(py);
        for x in &r.relations {
            let d = PyDict::new(py);
            d.set_item("type", &x.edge_type)?;
            d.set_item("direction", if x.direction == crate::Direction::Incoming { "in" } else { "out" })?;
            d.set_item("edges", x.edges)?;
            d.set_item("sources", x.sources)?;
            d.set_item("neighbors", x.neighbors)?;
            let labels = PyDict::new(py);
            for (label, n) in &x.neighbor_labels {
                labels.set_item(label, *n)?;
            }
            d.set_item("neighbor_labels", labels)?;
            relations.append(d)?;
        }
        let sources = PyList::empty(py);
        for p in &r.sources {
            let d = PyDict::new(py);
            d.set_item("source", p.source.to_string())?;
            d.set_item("edges_read", p.edges_read)?;
            d.set_item("ids_unread", p.ids_unread)?;
            sources.append(d)?;
        }
        let out = PyDict::new(py);
        out.set_item("relations", relations)?;
        out.set_item("sources", sources)?;
        out.set_item("missing_sources", PyList::new(py, r.missing_sources.iter().map(|id| id.to_string()))?)?;
        out.set_item("truncated", r.truncated)?;
        Ok(out.into())
    }

    /// Execute any NQL statement and return a unified result.
    ///
    /// Statement universe (0.11.16, #494): `within` = [node ids], `edge_ids`
    /// = [edge ids] and `edge_where` = {"key": [allowed values]} limit a
    /// query to that part of the graph. It answers what it would answer on
    /// the graph without the nodes outside `within` and the edges that fail
    /// the filter or have an end outside: pattern nodes, hops, exists(...)
    /// and path(a, b) stay inside. An empty list lets nothing through; None
    /// (the default) = no limit. Since 0.11.17 algorithms run on the
    /// universe and `similar_to` / `hybrid` take their top-k inside
    /// `within` (hybrid's BM25 statistics stay index-wide). Writes and the
    /// functions that would still read outside (`in_community`,
    /// `knn_nodes`, `embedding_similarity`, `shortestPath` between literal
    /// ids, ontology) raise RuntimeError naming them.
    #[pyo3(signature = (query, within=None, edge_ids=None, edge_where=None))]
    fn execute_nql(
        &self,
        py: Python<'_>,
        query: &str,
        within: Option<Vec<String>>,
        edge_ids: Option<Vec<String>>,
        edge_where: Option<Bound<'_, PyDict>>,
    ) -> PyResult<PyNqlResult> {
        let scope = crate::query::nql::QueryScope {
            within: within_from_py(within)?,
            edge_filter: edge_filter_from_py(edge_ids, edge_where.as_ref())?,
        };
        let graph = self.graph()?;
        let query_str = query.to_string();
        // Avisos antes de escribir (con `-W error` la escritura no ocurre).
        // Un error de sintaxis se deja a la ejecución, que lo reporta.
        if let Ok(statement) = crate::query::nql::parse(query) {
            super::warn_reserved(py, &crate::query::nql::reserved::reserved_writes(&statement))?;
        }

        let result = crate::python::runtime::block_on(py, async move {
            graph.execute_statement_scoped(&query_str, &scope).await
        });

        to_py_result(result).map(PyNqlResult::new)
    }

    /// Run a read-only Cypher query (`MATCH … WHERE … RETURN … ORDER BY … SKIP …
    /// LIMIT`), translated to NQL and run like `execute_nql`. Anything outside
    /// the subset (writes, `OPTIONAL MATCH`, `WITH`, parameters…) raises
    /// RuntimeError naming the rejected part. See docs/CYPHER.md.
    #[cfg(feature = "cypher")]
    fn execute_cypher(&self, py: Python<'_>, query: &str) -> PyResult<PyNqlResult> {
        let nql = Self::cypher_to_nql(query)?;
        self.execute_nql(py, &nql, None, None, None)
    }

    /// The NQL that `execute_cypher` would run, without running it.
    #[cfg(feature = "cypher")]
    #[staticmethod]
    fn cypher_to_nql(query: &str) -> PyResult<String> {
        to_py_result(crate::query::cypher::to_nql(query))
    }

    /// Begin a transaction
    ///
    /// Returns:
    ///     Transaction: Active transaction
    ///
    /// Example:
    ///     >>> tx = graph.begin_transaction()
    ///     >>> node_id = tx.add_node("Person", {"name": "Alice"})
    ///     >>> tx.commit()
    /// Begin a transaction.
    ///
    /// isolation: None (default ReadCommitted) | "read_uncommitted" |
    ///            "read_committed" | "repeatable_read" | "serializable"
    ///            (requires the `full-isolation` feature)
    #[pyo3(signature = (isolation=None))]
    fn begin_transaction(&self, py: Python<'_>, isolation: Option<&str>) -> PyResult<PyTransaction> {
        let graph = self.graph()?;

        let tx = crate::python::runtime::block_on(py, async move {
            graph.begin_transaction().await
        });
        let tx = to_py_result(tx)?;

        let tx = match isolation {
            None => tx,
            Some(level) => {
                #[cfg(feature = "full-isolation")]
                {
                    use crate::transaction::IsolationLevel;
                    let level = match level.to_ascii_lowercase().as_str() {
                        "read_uncommitted" => IsolationLevel::ReadUncommitted,
                        "read_committed" => IsolationLevel::ReadCommitted,
                        "repeatable_read" => IsolationLevel::RepeatableRead,
                        "serializable" => IsolationLevel::Serializable,
                        other => {
                            return Err(PyErr::new::<pyo3::exceptions::PyValueError, _>(format!(
                                "Invalid isolation level '{}'. Use 'read_uncommitted' | 'read_committed' | 'repeatable_read' | 'serializable'",
                                other
                            )))
                        }
                    };
                    tx.with_isolation(level)
                }
                #[cfg(not(feature = "full-isolation"))]
                {
                    let _ = level;
                    return Err(PyErr::new::<pyo3::exceptions::PyRuntimeError, _>(
                        "Isolation levels require building with the 'full-isolation' feature",
                    ));
                }
            }
        };

        Ok(PyTransaction::new(tx))
    }

    /// Number of nodes.
    ///
    /// Counts storage keys without deserializing any node: exact, and it
    /// does not depend on the schema cache. O(N) in keys but allocation-free
    /// (until 0.6.5 it materialized every node). For per-label counts use
    /// `get_stats()["graph"]["nodes_per_label"]` or `get_label_count`.
    fn node_count(&self, py: Python<'_>) -> PyResult<usize> {
        let graph = self.graph()?;
        to_py_result(crate::python::runtime::block_on(py, async move { graph.node_count().await }))
    }

    /// Number of edges; same cost and guarantees as `node_count`.
    fn edge_count(&self, py: Python<'_>) -> PyResult<usize> {
        let graph = self.graph()?;
        to_py_result(crate::python::runtime::block_on(py, async move { graph.edge_count().await }))
    }

    /// Export graph to Apache Arrow format
    ///
    /// Returns bytes in Arrow IPC stream format.
    /// Load in Python with: pyarrow.ipc.open_stream(bytes)
    ///
    /// Returns:
    ///     bytes: Arrow IPC stream
    ///
    /// Example:
    ///     >>> import pyarrow as pa
    ///     >>> arrow_bytes = graph.to_arrow()
    ///     >>> reader = pa.ipc.open_stream(arrow_bytes)
    ///     >>> batch = reader.read_next_batch()
    ///     >>> df = batch.to_pandas()
    #[pyo3(signature = (label=None))]
    fn to_arrow<'py>(
        &self,
        py: Python<'py>,
        label: Option<&str>
    ) -> PyResult<Bound<'py, PyBytes>> {
        use crate::python::arrow::export_to_arrow;
        let graph = self.graph()?;
        export_to_arrow(py, &graph, label)
    }

    /// The whole graph, or the subgraph induced by `label`, as plain Python
    /// objects: `{"nodes": [node dicts], "edges": [edge dicts]}`, with the
    /// properties in their native types (int, float, str, bool, None, list,
    /// dict, bytes), nothing turned into text. With `label`, only the edges
    /// whose two endpoints have that label.
    ///
    /// Read as one consistent state: writers wait while it reads, so no
    /// write is seen halfway. It is what `nopaldb.networkx.to_networkx`
    /// builds on. Runs with the GIL released.
    #[pyo3(signature = (label=None))]
    fn export_graph(&self, py: Python<'_>, label: Option<String>) -> PyResult<Py<PyDict>> {
        let graph = self.graph()?;
        let (nodes, edges) = to_py_result(crate::python::runtime::block_on(py, async move {
            graph.export_snapshot(label.as_deref()).await
        }))?;
        let out = PyDict::new(py);
        let py_nodes = PyList::empty(py);
        for n in &nodes {
            py_nodes.append(node_to_pydict(py, n)?)?;
        }
        let py_edges = PyList::empty(py);
        for e in &edges {
            py_edges.append(edge_to_pydict(py, e)?)?;
        }
        out.set_item("nodes", py_nodes)?;
        out.set_item("edges", py_edges)?;
        Ok(out.unbind())
    }

    /// Export edges to Arrow format
    #[pyo3(signature = ())]
    fn edges_to_arrow<'py>(
        &self,
        py: Python<'py>
    ) -> PyResult<Bound<'py, PyBytes>> {
        use crate::python::arrow::export_edges_to_arrow;
        let graph = self.graph()?;
        export_edges_to_arrow(py, &graph)
    }

    /// Export complete graph (nodes + edges) to Arrow format
    ///
    /// Returns: (nodes_bytes, edges_bytes)
    #[pyo3(signature = (label=None))]
    fn to_arrow_complete<'py>(
        &self,
        py: Python<'py>,
        label: Option<&str>
    ) -> PyResult<(Bound<'py, PyBytes>, Bound<'py, PyBytes>)> {
        use crate::python::arrow::export_graph_to_arrow;
        let graph = self.graph()?;
        export_graph_to_arrow(py, &graph, label)
    }

    /// Export the graph in the typed, versioned `graph-exchange` profile.
    ///
    /// Unlike `to_arrow_complete` (a wide analytical view), these tables can
    /// be read back to the same graph: a missing property is not `null`,
    /// every value keeps its type (lists and objects as tagged JSON), nodes
    /// keep their `kind`, and the schema never depends on the data.
    ///
    /// Returns: dict with the Arrow IPC streams `nodes`, `edges`,
    /// `node_properties` and `edge_properties` (`pyarrow.ipc.open_stream`).
    /// With `label`, the subgraph induced by that label.
    #[pyo3(signature = (label=None))]
    fn to_arrow_exchange<'py>(
        &self,
        py: Python<'py>,
        label: Option<&str>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let graph = self.graph()?;
        let tables = crate::python::arrow::export_exchange(py, &graph, label)?;
        let dict = PyDict::new(py);
        for (name, bytes) in tables {
            dict.set_item(name, bytes)?;
        }
        Ok(dict)
    }

    /// Export the graph as a package directory at `path`: the four
    /// `graph-exchange` tables as Parquet files plus `manifest.json`
    /// (versions, label, row counts and SHA-256 of each file). Written to a
    /// temporary directory and renamed at the end; an existing `path` is an
    /// error. With `label`, the subgraph induced by that label.
    ///
    /// Returns: the manifest as a dict.
    #[pyo3(signature = (path, label=None))]
    fn export_package<'py>(
        &self,
        py: Python<'py>,
        path: std::path::PathBuf,
        label: Option<String>,
    ) -> PyResult<Bound<'py, PyDict>> {
        crate::python::arrow::export_package(py, &self.graph()?, path, label)
    }

    /// Import a package written by `export_package`, all or nothing: the
    /// manifest, hashes, row counts and every table are checked before
    /// anything is written, then everything goes in one transaction.
    ///
    /// Args:
    ///     on_conflict: what to do with an id that already exists:
    ///         "error" (default; nothing is written), "skip_identical" (skip
    ///         it if identical, fail if it differs) or "new_ids" (import
    ///         everything with fresh ids).
    ///
    /// Returns: dict with `nodes` and `edges` written, `skipped_nodes`,
    /// `skipped_edges`, and `node_ids` (package id -> new id, with "new_ids").
    #[pyo3(signature = (path, on_conflict="error"))]
    fn import_package<'py>(
        &self,
        py: Python<'py>,
        path: std::path::PathBuf,
        on_conflict: &str,
    ) -> PyResult<Bound<'py, PyDict>> {
        crate::python::arrow::import_package(py, &self.graph()?, path, on_conflict)
    }

    /// Create a BulkLoader for high-throughput ingestion.
    ///
    /// The loader buffers up to `batch_size` nodes (and, separately, edges)
    /// and writes each buffer in one batch; `finish()` flushes the rest and
    /// makes the load durable. Use it as a context manager so `finish()`
    /// runs on exit. Bulk batches bypass the transactional path: nodes are
    /// not indexed by user indexes until `rebuild_indexes()`.
    ///
    /// Args:
    ///     batch_size (int): rows buffered before each flush (e.g. 10_000).
    ///
    /// Example:
    ///     >>> with graph.bulk_loader(10_000) as loader:
    ///     ...     a = loader.add_node("Person", {"name": "Alice"})
    ///     ...     b = loader.add_node("Person", {"name": "Bob"})
    ///     ...     loader.add_edge(a, b, "KNOWS", {"since": 2020})
    fn bulk_loader(
        &self,
        batch_size: usize
    ) -> PyResult<PyBulkLoader> {
        let graph = self.graph()?;
        let loader = graph.bulk_loader(batch_size);
        PyBulkLoader::new(loader)
    }

    /// Get all node labels in the graph
    ///
    /// Returns:
    ///     list[str]: List of unique node labels
    ///
    /// Example:
    ///     >>> labels = graph.get_labels()
    ///     >>> print(labels)
    ///     ['Person', 'Entity', 'Address']
    fn get_labels(&self, py: Python<'_>) -> PyResult<Vec<String>> {
        let graph = self.graph()?;

        let result = crate::python::runtime::block_on(py, async move {
            graph.get_labels().await
        });

        to_py_result(result)
    }

    /// Get all edge types in the graph
    ///
    /// Returns:
    ///     list[str]: List of unique edge types
    ///
    /// Example:
    ///     >>> types = graph.get_edge_types()
    ///     >>> print(types)
    ///     ['KNOWS', 'OFFICER_OF']
    fn get_edge_types(&self, py: Python<'_>) -> PyResult<Vec<String>> {
        let graph = self.graph()?;

        let result = crate::python::runtime::block_on(py, async move {
            graph.get_edge_types().await
        });

        to_py_result(result)
    }

    /// Get complete schema information
    ///
    /// Returns:
    ///     dict: Schema information including labels, types, properties, and counts
    ///
    /// Example:
    ///     >>> schema = graph.get_schema()
    ///     >>> print(schema['node_labels'])
    ///     ['Person', 'Entity']
    ///     >>> print(schema['node_counts'])
    ///     {'Person': 100, 'Entity': 50}
    fn get_schema(&self, py: Python) -> PyResult<Py<pyo3::types::PyDict>> {
        let graph = self.graph()?;

        let schema = crate::python::runtime::block_on(py, async move {
            graph.get_schema().await
        });

        let schema = to_py_result(schema)?;

        // Convert to Python dict
        let dict = pyo3::types::PyDict::new(py);
        dict.set_item("node_labels", schema.node_labels)?;
        dict.set_item("edge_types", schema.edge_types)?;
        dict.set_item("node_counts", schema.node_counts)?;
        dict.set_item("edge_counts", schema.edge_counts)?;
        dict.set_item("total_nodes", schema.total_nodes)?;
        dict.set_item("total_edges", schema.total_edges)?;

        // Convert properties HashSets to lists
        let node_props = pyo3::types::PyDict::new(py);
        for (label, props) in schema.node_properties {
            let props_list: Vec<String> = props.into_iter().collect();
            node_props.set_item(label, props_list)?;
        }
        dict.set_item("node_properties", node_props)?;

        let edge_props = pyo3::types::PyDict::new(py);
        for (etype, props) in schema.edge_properties {
            let props_list: Vec<String> = props.into_iter().collect();
            edge_props.set_item(etype, props_list)?;
        }
        dict.set_item("edge_properties", edge_props)?;

        Ok(dict.into())
    }

    /// Get properties for a specific node label
    ///
    /// Args:
    ///     label (str): The node label
    ///
    /// Returns:
    ///     list[str]: List of property names
    ///
    /// Example:
    ///     >>> props = graph.get_label_properties("Person")
    ///     >>> print(props)
    ///     ['name', 'age', 'email']
    #[pyo3(signature = (label))]
    fn get_label_properties(&self, py: Python<'_>, label: &str) -> PyResult<Vec<String>> {
        let graph = self.graph()?;
        let label_str = label.to_string();

        let result = crate::python::runtime::block_on(py, async move {
            graph.get_label_properties(&label_str).await
        });

        to_py_result(result)
    }

    /// Get node count for a specific label
    ///
    /// Args:
    ///     label (str): The node label
    ///
    /// Returns:
    ///     int: Number of nodes with this label. Since 0.11.5 class nodes
    ///     (an RDF `owl:Class` imported as `Felino`) are not counted, as
    ///     `(n:Felino)` in NQL leaves them out (#411).
    ///
    /// Example:
    ///     >>> count = graph.get_label_count("Person")
    ///     >>> print(f"Total Person nodes: {count}")
    ///     Total Person nodes: 100
    #[pyo3(signature = (label))]
    fn get_label_count(&self, py: Python<'_>, label: &str) -> PyResult<usize> {
        let graph = self.graph()?;
        let label_str = label.to_string();

        let result = crate::python::runtime::block_on(py, async move {
            graph.get_label_count(&label_str).await
        });

        to_py_result(result)
    }

    /// Get properties for a specific edge type
    ///
    /// Args:
    ///     edge_type (str): The edge type
    ///
    /// Returns:
    ///     list[str]: List of property names
    ///
    /// Example:
    ///     >>> props = graph.get_edge_type_properties("KNOWS")
    ///     >>> print(props)
    ///     ['since', 'strength']
    #[pyo3(signature = (edge_type))]
    fn get_edge_type_properties(&self, py: Python<'_>, edge_type: &str) -> PyResult<Vec<String>> {
        let graph = self.graph()?;
        let type_str = edge_type.to_string();

        let result = crate::python::runtime::block_on(py, async move {
            graph.get_edge_type_properties(&type_str).await
        });

        to_py_result(result)
    }

    /// Get edge count for a specific type
    ///
    /// Args:
    ///     edge_type (str): The edge type
    ///
    /// Returns:
    ///     int: Number of edges with this type
    ///
    /// Example:
    ///     >>> count = graph.get_edge_type_count("KNOWS")
    ///     >>> print(f"Total KNOWS edges: {count}")
    ///     Total KNOWS edges: 42
    #[pyo3(signature = (edge_type))]
    fn get_edge_type_count(&self, py: Python<'_>, edge_type: &str) -> PyResult<usize> {
        let graph = self.graph()?;
        let type_str = edge_type.to_string();

        let result = crate::python::runtime::block_on(py, async move {
            graph.get_edge_type_count(&type_str).await
        });

        to_py_result(result)
    }

    /// Rebuild schema cache
    ///
    /// Use after bulk imports or major changes.
    ///
    /// Example:
    ///     >>> graph.rebuild_schema()
    fn rebuild_schema(&self, py: Python<'_>) -> PyResult<()> {
        let graph = self.graph()?;

        let result = crate::python::runtime::block_on(py, async move {
            graph.rebuild_schema().await
        });

        to_py_result(result)
    }

    /// Create an index on a property
    ///
    /// Args:
    ///     label (str): Node label
    ///     property (str): Property name
    ///     index_type (str): 'hash', 'btree', 'fulltext' or 'taxonomy' (default: 'hash')
    ///     analyzer (dict | None): full-text only. Keys: `language` (tantivy
    ///         language name, e.g. "spanish"), `stemming`, `stopwords`,
    ///         `ascii_folding` (bools). `language` alone turns the three on.
    ///         The same analyzer is applied to every query on the index;
    ///         changing it requires `drop_index` + `create_index`.
    ///     unique (bool): hash or btree only. No two nodes of `label` may
    ///         hold the same value of `property`: any write that would leave
    ///         two is refused with a "Unique index violation" error and writes
    ///         nothing. Nodes without the property, or with None, are not
    ///         constrained. Fails, creating nothing, if the existing nodes
    ///         already repeat a value; the error lists them. On an existing
    ///         plain index of the same type it makes that index unique in
    ///         place (no drop, entries kept); with duplicates it fails and
    ///         the index stays as it was.
    ///
    /// Returns:
    ///     str: Index name
    ///
    /// Example:
    ///     >>> graph.create_index("Person", "name", "hash")
    ///     'Person_name'
    ///     >>> graph.create_index("Nota", "cuerpo", "fulltext", analyzer={"language": "spanish"})
    ///     'Nota_cuerpo'
    ///     >>> graph.create_index("Persona", "email", unique=True)
    ///     'Persona_email'
    ///     >>> graph.create_index("Nota", "cuerpo", "hash")    # equality next to the full-text
    ///     'Nota_cuerpo_hash'
    ///
    /// An index is (label, property, type): a property can carry an
    /// equality and a full-text index. The returned name is the handle for
    /// `drop_index`; the first index of a property is `Label_property`.
    #[pyo3(signature = (label, property, index_type="hash", analyzer=None, unique=false))]
    fn create_index(
        &self,
        py: Python<'_>,
        label: String,
        property: String,
        index_type: &str,
        analyzer: Option<&Bound<'_, pyo3::types::PyDict>>,
        unique: bool,
    ) -> PyResult<String> {
        use crate::index::{FullTextAnalyzer, IndexOptions, IndexType};

        let graph = self.graph()?;
        let idx_type = match index_type {
            "hash" => IndexType::Hash,
            "btree" => IndexType::BTree,
            "fulltext" => IndexType::FullText,
            "taxonomy" => IndexType::Taxonomy,
            _ => return Err(PyErr::new::<pyo3::exceptions::PyValueError, _>(
                format!("Invalid index type '{}'. Use 'hash', 'btree', 'fulltext' or 'taxonomy'", index_type)
            )),
        };
        if unique {
            if !matches!(idx_type, IndexType::Hash | IndexType::BTree) {
                return Err(PyErr::new::<pyo3::exceptions::PyValueError, _>(format!(
                    "unique=True needs index_type 'hash' or 'btree', not '{index_type}'"
                )));
            }
            if analyzer.is_some() {
                return Err(PyErr::new::<pyo3::exceptions::PyValueError, _>(
                    "analyzer applies to full-text indexes; a unique index is hash or btree",
                ));
            }
            let result = crate::python::runtime::block_on(py, async move {
                graph.create_unique_index(&label, &property, idx_type).await
            });
            return to_py_result(result);
        }
        let analyzer = match analyzer {
            None => None,
            Some(dict) => {
                let language: Option<String> = match dict.get_item("language")? {
                    Some(v) if !v.is_none() => Some(v.extract::<String>()?),
                    _ => None,
                };
                let mut a = match &language {
                    Some(lang) => FullTextAnalyzer::for_language(lang),
                    None => FullTextAnalyzer::default(),
                };
                for (key, slot) in [
                    ("stemming", &mut a.stemming),
                    ("stopwords", &mut a.stopwords),
                    ("ascii_folding", &mut a.ascii_folding),
                ] {
                    if let Some(v) = dict.get_item(key)? && !v.is_none() {
                        *slot = v.extract::<bool>()?;
                    }
                }
                for key in dict.keys().iter() {
                    let k: String = key.extract()?;
                    if !matches!(k.as_str(), "language" | "stemming" | "stopwords" | "ascii_folding") {
                        return Err(PyErr::new::<pyo3::exceptions::PyValueError, _>(format!(
                            "analyzer: unknown key '{k}'; valid keys are language, stemming, stopwords, ascii_folding"
                        )));
                    }
                }
                Some(a)
            }
        };
        let options = IndexOptions { analyzer };

        let result = crate::python::runtime::block_on(py, async move {
            graph.create_index_with(&label, &property, idx_type, options).await
        });

        to_py_result(result)
    }

    /// Describe one index: metadata plus, for a full-text index, its analyzer.
    ///
    /// Returns:
    ///     dict | None: {name, label, property, type, unique, entries,
    ///     created_at, analyzer}. `entries` is the number of indexed nodes
    ///     now; `created_at` the creation time as RFC 3339 (UTC), stable
    ///     across reopens. `analyzer` is {language, stemming, stopwords,
    ///     ascii_folding} for a full-text index and None otherwise. None if
    ///     no index has that name.
    #[pyo3(signature = (index_name))]
    fn describe_index(&self, py: Python<'_>, index_name: String) -> PyResult<Option<Py<pyo3::types::PyDict>>> {
        let graph = self.graph()?;
        let info = crate::python::runtime::block_on(py, async move { graph.describe_index(&index_name).await });
        let Some(info) = info else { return Ok(None) };
        let dict = pyo3::types::PyDict::new(py);
        dict.set_item("name", info.metadata.name)?;
        dict.set_item("label", info.metadata.label)?;
        dict.set_item("property", info.metadata.property)?;
        dict.set_item("type", format!("{:?}", info.metadata.index_type))?;
        dict.set_item("unique", info.metadata.unique)?;
        dict.set_item("entries", info.entries)?;
        dict.set_item("created_at", info.metadata.created_at.to_rfc3339())?;
        match info.analyzer {
            Some(a) => {
                let an = pyo3::types::PyDict::new(py);
                an.set_item("language", a.language)?;
                an.set_item("stemming", a.stemming)?;
                an.set_item("stopwords", a.stopwords)?;
                an.set_item("ascii_folding", a.ascii_folding)?;
                dict.set_item("analyzer", an)?;
            }
            None => dict.set_item("analyzer", py.None())?,
        }
        Ok(Some(dict.into()))
    }

    /// Drop an index
    ///
    /// Args:
    ///     index_name (str): Name of the index to drop
    ///
    /// Example:
    ///     >>> graph.drop_index("Person_name")
    #[pyo3(signature = (index_name))]
    fn drop_index(&self, py: Python<'_>, index_name: String) -> PyResult<()> {
        let graph = self.graph()?;

        let result = crate::python::runtime::block_on(py, async move {
            graph.drop_index(&index_name).await
        });

        to_py_result(result)
    }

    /// List all indexes
    ///
    /// Returns:
    ///     list[tuple]: List of (name, label, property, type) tuples
    ///
    /// Example:
    ///     indexes = graph.list_indexes()
    ///     for name, label, prop, type in indexes:
    ///     ...     print(f"{name}: {label}.{prop} [{type}]")
    ///     Person_name: Person.name [Hash]
    ///     Person_age: Person.age [BTree]
    fn list_indexes(&self, py: Python<'_>) -> PyResult<Vec<(String, String, String, String)>> {
        let graph = self.graph()?;

        let indexes = crate::python::runtime::block_on(py, async move {
            graph.list_indexes().await
        });

        Ok(indexes.into_iter().map(|meta| {
            let type_str = match meta.index_type {
                crate::index::IndexType::Hash => "Hash",
                crate::index::IndexType::BTree => "BTree",
                crate::index::IndexType::FullText => "FullText",
                crate::index::IndexType::Taxonomy => "Taxonomy",
            };
            (
                meta.name,
                meta.label,
                meta.property,
                type_str.to_string(),
            )
        }).collect())
    }

    /// Operational state of the database in one call (#158): what to look at
    /// when something is slow or seems stuck. See docs/OPERATIONS.md.
    ///
    /// Returns a nested dict with native types:
    ///     graph:    total_nodes, total_edges, avg_degree, nodes_per_label,
    ///               edges_per_type
    ///     storage:  engine, profile, data_dir (None in memory), read_only
    ///     wal:      bytes, checkpoint_threshold_bytes, checkpoints_this_session,
    ///               last_checkpoint_unix_ms (None if none yet),
    ///               direct_write_durability
    ///     recovery: what the open that created this handle did —
    ///               wal_records_read, operations_replayed,
    ///               uncommitted_txs_discarded, crash_recovery,
    ///               adjacency_rebuilt, open_ms {storage, wal_replay,
    ///               adjacency, indexes, total}
    ///     indexes:  [{name, label, property, type, size, analyzer}] — the
    ///               analyzer is a string ("default", "spanish+stemming+…")
    ///               for full-text indexes, None otherwise
    ///     hnsw:     [{model, size, tombstones, dimension, needs_rebuild,
    ///               persisted, loaded_from_disk_ms}] per model whose index
    ///               is in cache (built or loaded on the first search)
    ///     gc:       auto_running, auto (None or {interval_secs,
    ///               cutoff_timestamp, min_age_ms, min_versions_to_keep,
    ///               max_nodes_per_cycle, dry_run, use_active_horizon}),
    ///               last_run (None or {unix_ms, nodes_scanned,
    ///               versions_removed, bytes_freed, duration_ms, dry_run}),
    ///               horizon (logical ts, 0 = GC never removed anything)
    ///
    /// Deprecated flat keys, kept at the top level for one more minor so
    /// 0.6.x readers keep working — all of them strings, as before:
    /// "total_nodes", "total_edges", "avg_degree", "storage_engine",
    /// "wal_bytes". Read the sections instead.
    ///
    /// Cheap: nothing is scanned; it reads what open/checkpoint/gc already
    /// recorded plus the in-memory index catalog.
    ///
    /// Example:
    ///     >>> s = graph.get_stats()
    ///     >>> s["recovery"]["operations_replayed"], s["recovery"]["open_ms"]["total"]
    ///     (0, 12)
    ///     >>> [(ix["name"], ix["size"], ix["analyzer"]) for ix in s["indexes"]]
    ///     [('Doc_texto', 1200, 'spanish+stemming+stopwords+ascii_folding')]
    fn get_stats(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        let graph = self.graph()?;
        let report = to_py_result(crate::python::runtime::block_on(py, async move { graph.stats().await }))?;

        let out = PyDict::new(py);

        let g = PyDict::new(py);
        g.set_item("total_nodes", report.graph.total_nodes)?;
        g.set_item("total_edges", report.graph.total_edges)?;
        g.set_item("avg_degree", report.graph.avg_degree)?;
        g.set_item("nodes_per_label", &report.graph.nodes_per_label)?;
        g.set_item("edges_per_type", &report.graph.edges_per_type)?;
        out.set_item("graph", g)?;

        let s = PyDict::new(py);
        s.set_item("engine", report.storage.engine)?;
        s.set_item("profile", report.storage.profile)?;
        s.set_item("data_dir", report.storage.data_dir.as_ref().map(|p| p.display().to_string()))?;
        s.set_item("read_only", report.storage.read_only)?;
        out.set_item("storage", s)?;

        let w = PyDict::new(py);
        w.set_item("bytes", report.wal.bytes)?;
        w.set_item("checkpoint_threshold_bytes", report.wal.checkpoint_threshold_bytes)?;
        w.set_item("checkpoints_this_session", report.wal.checkpoints_this_session)?;
        w.set_item("last_checkpoint_unix_ms", report.wal.last_checkpoint_unix_ms)?;
        w.set_item("direct_write_durability", report.wal.direct_write_durability)?;
        out.set_item("wal", w)?;

        let r = PyDict::new(py);
        r.set_item("wal_records_read", report.recovery.wal_records_read)?;
        r.set_item("operations_replayed", report.recovery.operations_replayed)?;
        r.set_item("uncommitted_txs_discarded", report.recovery.uncommitted_txs_discarded)?;
        r.set_item("crash_recovery", report.recovery.crash_recovery)?;
        r.set_item("adjacency_rebuilt", report.recovery.adjacency_rebuilt)?;
        let ms = PyDict::new(py);
        ms.set_item("storage", report.recovery.open_ms.storage)?;
        ms.set_item("wal_replay", report.recovery.open_ms.wal_replay)?;
        ms.set_item("adjacency", report.recovery.open_ms.adjacency)?;
        ms.set_item("indexes", report.recovery.open_ms.indexes)?;
        ms.set_item("total", report.recovery.open_ms.total)?;
        r.set_item("open_ms", ms)?;
        out.set_item("recovery", r)?;

        let indexes = PyList::empty(py);
        for ix in &report.indexes {
            let d = PyDict::new(py);
            d.set_item("name", &ix.name)?;
            d.set_item("label", &ix.label)?;
            d.set_item("property", &ix.property)?;
            d.set_item("type", &ix.kind)?;
            d.set_item("unique", ix.unique)?;
            d.set_item("size", ix.size)?;
            d.set_item("analyzer", ix.analyzer.as_deref())?;
            indexes.append(d)?;
        }
        out.set_item("indexes", indexes)?;

        let hnsw = PyList::empty(py);
        for st in &report.hnsw {
            hnsw.append(hnsw_stats_dict(py, st)?)?;
        }
        out.set_item("hnsw", hnsw)?;

        let gc = PyDict::new(py);
        gc.set_item("auto_running", report.gc.auto_running)?;
        match &report.gc.auto {
            Some(a) => {
                let d = PyDict::new(py);
                d.set_item("interval_secs", a.interval_secs)?;
                d.set_item("cutoff_timestamp", a.cutoff_timestamp)?;
                d.set_item("min_age_ms", a.min_age_ms)?;
                d.set_item("min_versions_to_keep", a.min_versions_to_keep)?;
                d.set_item("max_nodes_per_cycle", a.max_nodes_per_cycle)?;
                d.set_item("dry_run", a.dry_run)?;
                d.set_item("use_active_horizon", a.use_active_horizon)?;
                gc.set_item("auto", d)?;
            }
            None => gc.set_item("auto", py.None())?,
        }
        match &report.gc.last_run {
            Some(run) => {
                let d = PyDict::new(py);
                d.set_item("unix_ms", run.unix_ms)?;
                d.set_item("nodes_scanned", run.nodes_scanned)?;
                d.set_item("versions_removed", run.versions_removed)?;
                d.set_item("bytes_freed", run.bytes_freed)?;
                d.set_item("duration_ms", run.duration_ms)?;
                d.set_item("dry_run", run.dry_run)?;
                gc.set_item("last_run", d)?;
            }
            None => gc.set_item("last_run", py.None())?,
        }
        gc.set_item("horizon", report.gc.horizon)?;
        out.set_item("gc", gc)?;

        // Claves planas de 0.6.x (strings, como siempre fueron). Un minor más.
        out.set_item("total_nodes", report.graph.total_nodes.to_string())?;
        out.set_item("total_edges", report.graph.total_edges.to_string())?;
        out.set_item("avg_degree", format!("{:.2}", report.graph.avg_degree))?;
        out.set_item("storage_engine", report.storage.engine)?;
        out.set_item("wal_bytes", report.wal.bytes.to_string())?;

        Ok(out.into())
    }

    /// Register (or replace) the progress callback for long operations:
    /// `create_index`, `upsert_many`, `BulkLoader`, and the WAL replay and
    /// rebuilds of an open made with `open_with_options(on_progress=...)`.
    /// The callable receives `{"phase": str, "done": int, "total": int | None}`
    /// every ~1000 items or ~250 ms, from a worker thread: keep it cheap and
    /// do not call back into the graph from it. Pass `None` to remove it.
    /// Without a callback the cost is one comparison per batch. The existing
    /// log lines stay; this complements them for whoever does not read logs.
    ///
    /// Example:
    ///     >>> graph.set_progress_callback(lambda e: print(e))
    ///     >>> graph.upsert_many(rows)          # prints upsert_batch 0/5000, 1000/5000, …
    ///     >>> graph.set_progress_callback(None)
    #[pyo3(signature = (callback))]
    fn set_progress_callback(&self, callback: Option<Py<PyAny>>) -> PyResult<()> {
        let graph = self.graph()?;
        match callback {
            Some(cb) => graph.set_progress_callback(progress_callback(cb)),
            None => graph.clear_progress_callback(),
        }
        Ok(())
    }

    /// Name of the storage engine this handle opened: "redb" (the only one
    /// since 0.8.0).
    fn storage_engine(&self) -> PyResult<&'static str> {
        let graph = self.graph()?;
        Ok(engine_str(graph.storage().backend_name()))
    }

    /// Copy a whole database directory, verifying the copy.
    ///
    /// Byte-for-byte copy of every keyspace (nodes, MVCC versions, edges,
    /// adjacency, indexes, clocks, embeddings) followed by a re-scan of the
    /// destination that checks counts and checksums. Time-travel and indexes
    /// survive intact because nothing is reinterpreted.
    ///
    /// Preconditions: both directories closed (no open Graph on them); the
    /// source opened and closed cleanly at least once with NopalDB (so its
    /// WAL is applied); the destination directory empty or absent. Since
    /// 0.8.0 both ends are redb (useful to change the profile or take a
    /// verified cold copy); a sled database from 0.5.x is migrated with
    /// NopalDB 0.7, the last version that reads sled.
    ///
    /// Args:
    ///     src (str): source directory.
    ///     dst (str): destination directory (empty or absent).
    ///     src_engine (str): "auto" (detect from the directory) or "redb".
    ///     dst_engine (str): "auto" (redb) or "redb".
    ///     profile (str): tuning profile used to open both.
    ///
    /// Returns:
    ///     dict: {"keyspaces": [{"name", "pairs", "bytes"}, ...], "verified": bool}.
    ///     A failed verification is raised as an error and the destination
    ///     must not be used.
    ///
    /// Example:
    ///     >>> report = nopaldb.Graph.migrate("kb.db", "kb_copy.db")
    ///     >>> report["verified"]
    ///     True
    ///     >>> [ix["name"] for ix in report["indexes"]]   # user indexes that travelled
    ///     ['idx_Doc_texto']
    ///     >>> report["hnsw_copied"]                       # False = rebuilt on first search
    ///     True
    #[staticmethod]
    #[pyo3(signature = (src, dst, src_engine="auto", dst_engine="auto", profile="default"))]
    fn migrate(
        py: Python<'_>,
        src: &str,
        dst: &str,
        src_engine: &str,
        dst_engine: &str,
        profile: &str,
    ) -> PyResult<Py<PyDict>> {
        let profile = parse_profile(profile)?;
        let src_opts = StorageOptions { engine: parse_engine(src_engine)?, profile, ..Default::default() };
        let dst_opts = StorageOptions { engine: parse_engine(dst_engine)?, profile, ..Default::default() };
        let (src, dst) = (src.to_string(), dst.to_string());
        let report = crate::python::runtime::block_on(py, async move {
            crate::Storage::copy_database(&src, src_opts, &dst, dst_opts).await
        });
        let report = to_py_result(report)?;
        let dict = PyDict::new(py);
        let keyspaces = PyList::empty(py);
        for (name, pairs, bytes) in &report.keyspaces {
            let ks = PyDict::new(py);
            ks.set_item("name", name)?;
            ks.set_item("pairs", *pairs)?;
            ks.set_item("bytes", *bytes)?;
            keyspaces.append(ks)?;
        }
        dict.set_item("keyspaces", keyspaces)?;
        dict.set_item("verified", report.verified)?;
        let sidecars = PyList::empty(py);
        for sc in &report.sidecars {
            let d = PyDict::new(py);
            d.set_item("dir", &sc.dir)?;
            d.set_item("files", sc.files)?;
            d.set_item("bytes", sc.bytes)?;
            sidecars.append(d)?;
        }
        dict.set_item("sidecars", sidecars)?;
        let indexes = PyList::empty(py);
        for ix in &report.indexes {
            let d = PyDict::new(py);
            d.set_item("name", &ix.name)?;
            d.set_item("label", &ix.label)?;
            d.set_item("property", &ix.property)?;
            d.set_item("type", &ix.kind)?;
            d.set_item("analyzer", ix.analyzer.as_deref())?;
            indexes.append(d)?;
        }
        dict.set_item("indexes", indexes)?;
        dict.set_item("hnsw_copied", report.hnsw_copied)?;
        Ok(dict.into())
    }

    /// Rebuild the user indexes from `<dir>/indexes/metadata.bin` and the
    /// current nodes, as `Graph.open` does. Returns how many indexes are
    /// loaded. For databases copied by hand (not with `Graph.migrate`, which
    /// already carries the catalog): put `indexes/` in place, then call this.
    fn rebuild_indexes(&self, py: Python<'_>) -> PyResult<usize> {
        let graph = self.graph()?;
        to_py_result(crate::python::runtime::block_on(py, async move {
            graph.rebuild_indexes().await
        }))
    }

    /// Checkpoint: make everything applied so far durable in the storage
    /// engine and truncate the WAL, so the next `open` replays nothing.
    ///
    /// Runs on its own when the WAL grows past 16 MiB and on `close()`; call
    /// it after a big load if you want the reopen to be instant. Every
    /// acknowledged `upsert`, `add_node`, commit or bulk load is recoverable
    /// with or without it; what it changes is how long the next open takes
    /// (and, for direct writes in the default mode, it is also an fsync).
    /// Raises on a read-only graph.
    ///
    /// Example:
    ///     >>> graph.upsert_many(rows)
    ///     >>> graph.checkpoint()
    ///     >>> graph.get_stats()["wal_bytes"]   # back to ~'100'
    fn checkpoint(&self, py: Python<'_>) -> PyResult<()> {
        let graph = self.graph()?;
        to_py_result(crate::python::runtime::block_on(py, async move { graph.checkpoint().await }))
    }

    /// Logical timestamp of the latest applied write (a transaction commit
    /// or a direct write such as `upsert`), as an int.
    ///
    /// Every write whose call returned before this one has a timestamp
    /// `<=` the value. It is the database's logical clock (the one MVCC
    /// versions use), not Unix time; `begin_transaction()`, rollbacks,
    /// empty commits and rejected commits do not move it. Right after open it is the restored
    /// clock minus one; 0 on a new database.
    ///
    /// Example:
    ///     >>> tx = graph.begin_transaction()
    ///     >>> tx.add_node("Sensor", {"zone": "north"})
    ///     >>> tx.commit()
    ///     >>> ts = graph.last_commit_timestamp()
    fn last_commit_timestamp(&self) -> PyResult<u64> {
        Ok(self.graph()?.last_commit_timestamp())
    }

    /// GC horizon: the largest `valid_to` among the MVCC versions the
    /// garbage collector removed, persisted across reopen; 0 if it never
    /// removed anything. Historical reads at a logical timestamp below it
    /// may find the version of that moment collected (and say so).
    /// Also in `get_stats()["gc"]["horizon"]`.
    ///
    /// Example:
    ///     >>> graph.gc_horizon()
    ///     0
    fn gc_horizon(&self) -> PyResult<u64> {
        to_py_result(self.graph()?.gc_horizon())
    }

    /// Most rows the join of several patterns of an NQL `from` may give
    /// (`from (a:X), (b:Y)`); past it the query fails with a named error
    /// instead of running out of memory. 400 000 by default (~1 GB),
    /// 100 000 with the "mobile" profile. The rows that pass the `where`
    /// are what count: relate the patterns there to stay below it.
    ///
    /// Example:
    ///     >>> graph.max_join_rows()
    ///     400000
    fn max_join_rows(&self) -> PyResult<usize> {
        Ok(self.graph()?.max_join_rows())
    }

    /// Change the limit of `max_join_rows()` for this graph; 0 goes back to
    /// the profile's value.
    ///
    /// Example:
    ///     >>> graph.set_max_join_rows(2_000_000)
    fn set_max_join_rows(&self, rows: usize) -> PyResult<()> {
        self.graph()?.set_max_join_rows(rows);
        Ok(())
    }

    /// Close the database
    ///
    /// Extrae el Arc interno y lo suelta, permitiendo que el motor libere su lock
    /// aunque el objeto Python todavía esté vivo. Llamadas posteriores a cualquier
    /// método devolverán RuntimeError("Graph is closed").
    ///
    /// Example:
    ///     >>> graph = nopaldb.Graph.open("my.db")
    ///     >>> # ... use graph ...
    ///     >>> graph.close()
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        let arc = self.inner
            .lock()
            .map_err(|_| PyErr::new::<pyo3::exceptions::PyRuntimeError, _>(
                "Graph mutex poisoned"
            ))?
            .take(); // extrae el Arc<RustGraph>, deja None en su lugar

        if let Some(graph) = arc {
            // graph se mueve al bloque — cuando termine, el Arc se suelta aquí.
            // Si este era el último clone, el motor libera el lock en este punto.
            let result = crate::python::runtime::block_on(py, async move { graph.close().await });
            to_py_result(result)
        } else {
            Ok(()) // ya cerrado — idempotente
        }
    }

    /// Context manager: __enter__
    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    /// Context manager: __exit__
    fn __exit__<'py>(
        &self,
        _py: Python<'py>,
        _exc_type: Option<&Bound<'py, PyAny>>,
        _exc_value: Option<&Bound<'py, PyAny>>,
        _traceback: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<bool> {
        self.close(_py)?;
        Ok(false)
    }



    // -------------------------------------------------------------------------
    // Embeddings API
    // -------------------------------------------------------------------------

    /// Agrega un embedding vectorial a un nodo existente.
    ///
    /// Args:
    ///     node_id (str): UUID del nodo.
    ///     vector (list[float]): Vector de embedding (debe ser consistente en dimensión por modelo).
    ///     model (str): Nombre del modelo, e.g. "minilm", "openai-ada-002".
    ///
    /// Example:
    ///     >>> graph.add_node_embedding(node_id, [0.1, 0.2, 0.3], "minilm")
    #[cfg(feature = "embeddings")]
    fn add_node_embedding(&self, py: Python<'_>, node_id: &str, vector: Vec<f32>, model: &str) -> PyResult<()> {
        let graph = self.graph()?;
        let model = model.to_string();
        let node_id: uuid::Uuid = node_id.parse().map_err(|e| {
            PyErr::new::<pyo3::exceptions::PyValueError, _>(format!("Invalid node_id UUID: {}", e))
        })?;

        to_py_result(crate::python::runtime::block_on(py, async move {
            graph.add_node_embedding(node_id, vector, &model).await
        }))
    }

    /// Agrega varios embeddings de un modelo de una vez (#175).
    ///
    /// Igual que llamar `add_node_embedding` por cada par, pero valida todo
    /// antes de escribir (misma dimensión en todo el lote y en el índice del
    /// modelo, sin nodos repetidos, todos existen: si algo falla no se
    /// escribe nada), guarda en storage por bloques y, si el índice HNSW del
    /// modelo ya está en memoria, inserta el lote en paralelo. Esto último es
    /// lo que cambia la cuenta: de uno en uno cada embedding cuesta varios
    /// ms en un índice cargado. Suelta el GIL mientras trabaja.
    ///
    /// Args:
    ///     model (str): Nombre del modelo.
    ///     items (list[tuple[str, list[float]]]): Pares `(node_id, vector)`.
    ///
    /// Returns:
    ///     int: Embeddings escritos.
    ///
    /// Example:
    ///     >>> graph.add_node_embeddings("minilm", [(id1, v1), (id2, v2)])
    ///     2
    #[cfg(feature = "embeddings")]
    fn add_node_embeddings(&self, py: Python<'_>, model: &str, items: Vec<(String, Vec<f32>)>) -> PyResult<usize> {
        let graph = self.graph()?;
        let model = model.to_string();
        let mut parsed = Vec::with_capacity(items.len());
        for (i, (node_id, vector)) in items.into_iter().enumerate() {
            let id: uuid::Uuid = node_id.parse().map_err(|e| {
                PyErr::new::<pyo3::exceptions::PyValueError, _>(format!("item {i}: invalid node_id UUID: {e}"))
            })?;
            parsed.push((id, vector));
        }
        to_py_result(crate::python::runtime::block_on(py, async move {
            graph.add_node_embeddings(&model, parsed).await
        }))
    }

    /// Agrega un embedding vectorial a una arista existente.
    ///
    /// Args:
    ///     edge_id (str): UUID de la arista (devuelto por `tx.add_edge()`).
    ///     vector (list[float]): Vector de embedding.
    ///     model (str): Nombre del modelo, e.g. "relbert", "openai-ada-002".
    ///
    /// Example:
    ///     >>> graph.add_edge_embedding(edge_id, [0.1, 0.2, 0.3], "relbert")
    #[cfg(feature = "embeddings")]
    fn add_edge_embedding(&self, py: Python<'_>, edge_id: &str, vector: Vec<f32>, model: &str) -> PyResult<()> {
        let graph = self.graph()?;
        let model = model.to_string();
        let edge_id: uuid::Uuid = edge_id.parse().map_err(|e| {
            PyErr::new::<pyo3::exceptions::PyValueError, _>(format!("Invalid edge_id UUID: {}", e))
        })?;

        to_py_result(crate::python::runtime::block_on(py, async move {
            graph.add_edge_embedding(edge_id, vector, &model).await
        }))
    }

    /// Persiste un embedding de referencia de path para usar con
    /// `path_embedding_similarity`, `path_knn_references` y `path_anomaly_score`.
    ///
    /// El vector debe tener dimensión = dim(node_model) + dim(edge_model): es la
    /// concatenación media-nodos || media-aristas del path (formato E-7). Por
    /// ejemplo, con nodos y aristas de 384 dimensiones la referencia mide 768.
    /// La dimensión no se valida aquí (depende de los embeddings del grafo); una
    /// referencia de otro tamaño hace fallar la consulta NQL con un error de
    /// dimensión.
    ///
    /// Args:
    ///     name (str): Identificador único de la referencia (e.g. "baseline_normal").
    ///     node_model (str): Nombre del modelo de nodos.
    ///     edge_model (str): Nombre del modelo de aristas.
    ///     vector (list[float]): Vector de referencia.
    ///
    /// Example:
    ///     >>> graph.add_path_reference_embedding("normal_tx", "minilm", "relbert", ref_vec)
    #[cfg(feature = "embeddings")]
    fn add_path_reference_embedding(
        &self,
        py: Python<'_>,
        name: &str,
        node_model: &str,
        edge_model: &str,
        vector: Vec<f32>,
    ) -> PyResult<()> {
        let graph = self.graph()?;
        let name = name.to_string();
        let node_model = node_model.to_string();
        let edge_model = edge_model.to_string();

        to_py_result(crate::python::runtime::block_on(py, async move {
            graph.add_path_reference_embedding(name, node_model, edge_model, vector).await
        }))
    }

    /// Recupera el vector de embedding de un nodo.
    ///
    /// Args:
    ///     node_id (str): UUID del nodo.
    ///     model (str): Nombre del modelo usado al insertar.
    ///
    /// Returns:
    ///     list[float]: Vector de embedding.
    ///
    /// Example:
    ///     >>> vec = graph.get_node_embedding(node_id, "minilm")
    #[cfg(feature = "embeddings")]
    fn get_node_embedding(&self, py: Python<'_>, node_id: &str, model: &str) -> PyResult<Vec<f32>> {
        let graph = self.graph()?;
        let model = model.to_string();
        let node_id: uuid::Uuid = node_id.parse().map_err(|e| {
            PyErr::new::<pyo3::exceptions::PyValueError, _>(format!("Invalid node_id UUID: {}", e))
        })?;

        to_py_result(crate::python::runtime::block_on(py, async move {
            graph.get_node_embedding(node_id, &model).await
        })).map(|emb| emb.vector)
    }

    /// Find the k nearest nodes in embedding space.
    ///
    /// Uses the HNSW index the graph caches per model: built (or loaded
    /// from disk) on the first search and updated in place by later
    /// `add_node_embedding` calls; see `embedding_index_stats(model)`. The
    /// search itself runs with the GIL released.
    ///
    /// Args:
    ///     query_vector (list[float]): Query vector.
    ///     k (int): Number of neighbours to return.
    ///     model (str): Model name.
    ///     ef_search (int, optional): HNSW candidate list size (higher =
    ///         better recall, slower). Default: 30. Only matters above the
    ///         exact-search threshold (1024 points); below it the search is
    ///         exact and the parameter is irrelevant.
    ///
    ///     hydrate (bool): if True, return `[{"node_id", "distance", "node"}]`
    ///         with each node read in the same call (`"node"` is None if the
    ///         node vanished); if False (default) return `(node_id, distance)`
    ///         tuples, as before.
    ///
    /// Returns:
    ///     list[tuple[str, float]]: (node_id, cosine distance) pairs, nearest first
    ///     (or list[dict] with hydrate=True).
    ///
    /// Example:
    ///     >>> results = graph.knn_nodes([0.1, 0.2, 0.3], k=5, model="minilm")
    ///     >>> for node_id, dist in results:
    ///     ...     print(node_id, dist)
    ///     >>> for hit in graph.knn_nodes(q, k=5, model="minilm", hydrate=True):
    ///     ...     print(hit["distance"], hit["node"]["properties"]["text"])
    #[cfg(feature = "embeddings-index")]
    #[pyo3(signature = (query_vector, k, model, ef_search=None, hydrate=false))]
    fn knn_nodes(&self, py: Python<'_>, query_vector: Vec<f32>, k: usize, model: &str, ef_search: Option<usize>, hydrate: bool) -> PyResult<Py<PyAny>> {
        let graph = self.graph()?;
        let graph_for_hydrate = graph.clone();
        let model = model.to_string();

        // Índice cacheado del Graph (antes se reconstruía COMPLETO en cada
        // llamada: 90 s por consulta con 100k vectores).
        let idx = to_py_result(crate::python::runtime::block_on(py, async move {
            graph.get_or_build_embedding_index(&model).await
        }))?;

        let ef = ef_search.unwrap_or(crate::embeddings::DEFAULT_EF_SEARCH);
        // La búsqueda es la parte cara: fuera del GIL (hasta 0.6.5 corría
        // con él tomado y paraba a los demás hilos Python). El guard del
        // RwLock nace y muere dentro del closure.
        let hits = to_py_result(py.detach(move || {
            let guard = idx.read().unwrap_or_else(|e| e.into_inner());
            guard.search_knn_with_ef(&query_vector, k, ef)
        }))?;
        if !hydrate {
            let tuples: Vec<(String, f32)> = hits.into_iter().map(|(id, dist)| (id.to_string(), dist)).collect();
            return Ok(tuples.into_pyobject(py)?.into_any().unbind());
        }
        let ids: Vec<crate::NodeId> = hits.iter().map(|(id, _)| *id).collect();
        let nodes = to_py_result(crate::python::runtime::block_on(py, async move { graph_for_hydrate.get_nodes(&ids).await }))?;
        let out = PyList::empty(py);
        for ((id, dist), node) in hits.into_iter().zip(nodes) {
            let d = PyDict::new(py);
            d.set_item("node_id", id.to_string())?;
            d.set_item("distance", dist)?;
            d.set_item("node", node.as_ref().map(|n| node_to_pydict(py, n)).transpose()?)?;
            out.append(d)?;
        }
        Ok(out.into_any().unbind())
    }

    /// State of the cached HNSW index for `model`.
    ///
    /// Returns:
    ///     dict | None: {model, size, tombstones, dimension, needs_rebuild,
    ///     persisted, loaded_from_disk_ms} (the same entry `get_stats()["hnsw"]`
    ///     lists), or None if the index has not been built yet (it is built
    ///     or loaded on the first search).
    #[cfg(feature = "embeddings-index")]
    fn embedding_index_stats(&self, py: Python<'_>, model: &str) -> PyResult<Option<Py<pyo3::types::PyDict>>> {
        let graph = self.graph()?;
        let model = model.to_string();
        let stats = crate::python::runtime::block_on(py, async move { graph.embedding_index_stats(&model).await });
        let Some(st) = stats else { return Ok(None) };
        Ok(Some(hnsw_stats_dict(py, &st)?.into()))
    }

    /// Importa una fuente Turtle (OWL/RDF) en el grafo.
    ///
    /// Registra clases (`owl:Class`), jerarquía de subclases (`rdfs:subClassOf`) e individuos
    /// (`rdf:type SomeClass`) en el grafo persistido y actualiza el TaxonomyIndex, habilitando
    /// las predicados NQL `instanceOf` y `subClassOf` con inferencia transitiva.
    ///
    /// Args:
    ///     ttl_source (str): Contenido Turtle como string.
    ///     replace (list[str] | None): IRIs de los sujetos que este documento
    ///         reemplaza. Sin él el import solo agrega: lo que el documento ya
    ///         no dice se queda. Con él, a esos sujetos se les quita lo que un
    ///         import les escribió (literales, aristas salientes, nodos en
    ///         blanco propios) antes de aplicar el documento; el nodo, su id y
    ///         las aristas que llegan a él se quedan. Un documento vacío con
    ///         `replace=[iri]` borra el sujeto, o lo deja como placeholder si
    ///         algo apunta a él. También en `import_jsonld` / `import_yamlld`.
    ///
    /// Returns:
    ///     dict: {classes_added, subclass_edges_added, disjoint_pairs_added, instances_added,
    ///           edges_created, placeholders_created, triples_skipped, skipped, warnings,
    ///           properties_removed, edges_removed, nodes_removed}.
    ///     `disjoint_pairs_added` cuenta las aristas `disjointWith` (una por par de clases
    ///     de `owl:disjointWith` u `owl:AllDisjointClasses`), que `ELReasoner.from_graph` lee.
    ///     `triples_skipped` cuenta solo los triples que no dejaron nada en el grafo
    ///     (metadatos de clases, tipos desconocidos, axiomas no modelados); las data
    ///     properties de individuos se importan y no cuentan.
    ///     `skipped` lista esos mismos triples, uno por entrada y en el orden del
    ///     documento (`len(skipped) == triples_skipped`): dicts {subject, predicate,
    ///     object, cause}, con `cause` en "vocabulary_subject", "unmodelled_predicate",
    ///     "reserved_type", "literal_object", "nothing" o "self_disjoint".
    ///
    /// Requires:
    ///     Wheel compilado con `--features python-owl` (incluido en el tier `semantic`).
    #[cfg(feature = "python-owl")]
    #[pyo3(signature = (ttl_source, replace=None))]
    fn import_turtle(
        &self,
        py: Python<'_>,
        ttl_source: &str,
        replace: Option<Vec<String>>,
    ) -> PyResult<Py<pyo3::types::PyDict>> {
        let graph = self.graph()?;
        let source = ttl_source.to_string();
        let options = crate::rdf_owl::importer::RdfImportOptions::replacing(replace.unwrap_or_default());
        let report = to_py_result(crate::python::runtime::block_on(py, async move {
            graph.import_turtle_with(&source, &options).await
        }))?;
        import_report_to_dict(py, &report)
    }

    /// Importa un documento JSON-LD: el mismo import que `import_turtle`
    /// (identidad por IRI, idempotente, el mismo reporte).
    ///
    /// Args:
    ///     source: el documento JSON-LD (texto).
    ///     context: contexto JSON-LD ya compuesto por quien llama (dict, list
    ///         o texto JSON), o None. Se aplica antes del `@context` propio
    ///         del documento: el del documento gana. Nada se descarga: un
    ///         contexto remoto es un error y no se escribe nada.
    ///
    /// Returns:
    ///     dict: el mismo reporte que `import_turtle`. Las claves sin IRI
    ///     (sin término ni `@vocab`) que JSON-LD descarta se nombran en
    ///     `warnings`.
    ///
    /// Requires:
    ///     Wheel compilado con `--features python-jsonld` (incluido en `python-full`).
    #[cfg(feature = "python-jsonld")]
    #[pyo3(signature = (source, context=None, replace=None))]
    fn import_jsonld(
        &self,
        py: Python<'_>,
        source: &str,
        context: Option<&Bound<'_, PyAny>>,
        replace: Option<Vec<String>>,
    ) -> PyResult<Py<pyo3::types::PyDict>> {
        let graph = self.graph()?;
        let source = source.to_string();
        let context = jsonld_context(py, context)?;
        let options = crate::rdf_owl::importer::RdfImportOptions::replacing(replace.unwrap_or_default());
        let report = to_py_result(crate::python::runtime::block_on(py, async move {
            graph.import_jsonld_with(&source, context.as_ref(), &options).await
        }))?;
        import_report_to_dict(py, &report)
    }

    /// Importa un documento YAML-LD (JSON-LD escrito en YAML, como el
    /// frontmatter de un markdown). Igual que `import_jsonld`, con el mismo
    /// `context`. Un `80` o `true` sin comillas es número o booleano, como
    /// dice YAML; entre comillas queda como texto.
    ///
    /// Requires:
    ///     Wheel compilado con `--features python-jsonld` (incluido en `python-full`).
    #[cfg(feature = "python-jsonld")]
    #[pyo3(signature = (source, context=None, replace=None))]
    fn import_yamlld(
        &self,
        py: Python<'_>,
        source: &str,
        context: Option<&Bound<'_, PyAny>>,
        replace: Option<Vec<String>>,
    ) -> PyResult<Py<pyo3::types::PyDict>> {
        let graph = self.graph()?;
        let source = source.to_string();
        let context = jsonld_context(py, context)?;
        let options = crate::rdf_owl::importer::RdfImportOptions::replacing(replace.unwrap_or_default());
        let report = to_py_result(crate::python::runtime::block_on(py, async move {
            graph.import_yamlld_with(&source, context.as_ref(), &options).await
        }))?;
        import_report_to_dict(py, &report)
    }

    /// Exporta el contenido RDF del grafo como Turtle.
    ///
    /// Returns:
    ///     tuple[str, dict]: el documento Turtle y el reporte
    ///     {classes, subclass_edges, individuals, type_triples, edges, literals,
    ///     triples_written, skipped}. `skipped` es la lista de valores y aristas
    ///     sin representación en Turtle (Bytes, Object, NaN, propiedades de
    ///     arista, aristas hacia nodos sin `iri`), una línea por cada uno con la
    ///     razón; vacía significa que el export es fiel.
    ///
    /// Requires:
    ///     Wheel compilado con `--features python-owl` (incluido en el tier `semantic`).
    #[cfg(feature = "python-owl")]
    fn export_turtle(&self, py: Python<'_>) -> PyResult<(String, Py<pyo3::types::PyDict>)> {
        let graph = self.graph()?;
        let export = to_py_result(
            crate::python::runtime::block_on(py, async move { graph.export_turtle().await })
        )?;
        Ok((export.turtle, export_report_dict(py, &export.report)?))
    }

    /// Exporta el contenido RDF del grafo a un archivo Turtle (.ttl).
    ///
    /// Returns:
    ///     dict: el mismo reporte que `export_turtle`.
    #[cfg(feature = "python-owl")]
    fn export_owl_file(&self, py: Python<'_>, path: &str) -> PyResult<Py<pyo3::types::PyDict>> {
        let graph = self.graph()?;
        let path = path.to_string();
        let report = to_py_result(
            crate::python::runtime::block_on(py, async move { graph.export_owl_file(&path).await })
        )?;
        export_report_dict(py, &report)
    }

    /// Valida el grafo contra shapes SHACL escritas en Turtle.
    ///
    /// Returns:
    ///     dict: {conforms, violations, notes, coverage, shapes, property_shapes,
    ///     constraints, ignored, warnings}. Cada violación es
    ///     {focus_node, shape_id, shape, constraint, path, value, message,
    ///     severity, nested}.
    ///     `coverage` tiene una entrada por shape activa,
    ///     {shape_id, shape, iri, targets, focus_nodes, constraints}; se cruza
    ///     con las violaciones por `shape_id`, porque `shape` (el nombre) puede
    ///     repetirse, y el id solo vale dentro del mismo informe. Con `conforms`
    ///     verdadero, una shape con `targets > 0` y `focus_nodes == 0` no
    ///     validó ningún nodo («nada que comprobar», no «todo pasó»).
    ///     `ignored` lista, con razón, cada término `sh:*` que este validador
    ///     no comprueba; vacío significa que las shapes se aplican completas.
    ///     Un Turtle malformado levanta con línea y columna. El grafo no se
    ///     modifica.
    ///
    /// Requires:
    ///     Wheel compilado con `--features python-shacl` (incluido en `python-full`).
    #[cfg(feature = "python-shacl")]
    fn validate_shapes(&self, py: Python<'_>, shapes_turtle: &str) -> PyResult<Py<pyo3::types::PyDict>> {
        let graph = self.graph()?;
        let source = shapes_turtle.to_string();
        let (report, shapes) = to_py_result(
            crate::python::runtime::block_on(py, async move { graph.validate_shapes(&source).await })
        )?;
        let dict = pyo3::types::PyDict::new(py);
        dict.set_item("conforms", report.conforms)?;
        dict.set_item("violations", violations_to_py(py, &report.violations)?)?;
        dict.set_item("notes", report.notes.clone())?;
        let coverage = pyo3::types::PyList::empty(py);
        for c in &report.coverage {
            let d = pyo3::types::PyDict::new(py);
            d.set_item("shape_id", c.shape_id.to_string())?;
            d.set_item("shape", &c.shape)?;
            d.set_item("iri", c.iri.as_deref())?;
            d.set_item("targets", c.targets)?;
            d.set_item("focus_nodes", c.focus_nodes)?;
            d.set_item("constraints", c.constraints)?;
            coverage.append(d)?;
        }
        dict.set_item("coverage", coverage)?;
        dict.set_item("shapes", shapes.shapes)?;
        dict.set_item("property_shapes", shapes.property_shapes)?;
        dict.set_item("constraints", shapes.constraints)?;
        dict.set_item("ignored", shapes.ignored.clone())?;
        dict.set_item("warnings", shapes.warnings.clone())?;
        Ok(dict.into())
    }

    /// Prefijos declarados por los documentos Turtle importados en este grafo
    /// (`{prefijo: namespace}`), fusionados entre imports. Vacío si nunca se
    /// importó Turtle.
    #[cfg(feature = "python-owl")]
    fn rdf_prefixes(&self, py: Python<'_>) -> PyResult<Py<pyo3::types::PyDict>> {
        let graph = self.graph()?;
        let map = to_py_result(
            crate::python::runtime::block_on(py, async move { graph.rdf_prefixes().await })
        )?;
        let dict = pyo3::types::PyDict::new(py);
        for (k, v) in map {
            dict.set_item(k, v)?;
        }
        Ok(dict.into())
    }

    /// Qué predicado de datos guarda cada propiedad (`{clave: IRI}`), desde
    /// 0.11.2: dos predicados con el mismo local name escriben `fecha` y
    /// `vet:fecha`, no una lista mezclada. El export lo usa para escribir cada
    /// propiedad con su predicado. Vacío si nunca se importó Turtle.
    #[cfg(feature = "python-owl")]
    fn rdf_properties(&self, py: Python<'_>) -> PyResult<Py<pyo3::types::PyDict>> {
        let graph = self.graph()?;
        let map = to_py_result(
            crate::python::runtime::block_on(py, async move { graph.rdf_properties().await })
        )?;
        let dict = pyo3::types::PyDict::new(py);
        for (k, v) in map {
            dict.set_item(k, v)?;
        }
        Ok(dict.into())
    }

    /// String representation
    fn __repr__(&self) -> String {
        let closed = self.inner.lock()
            .map(|g| g.is_none())
            .unwrap_or(true);
        if closed {
            "<NopalDB Graph (closed)>".to_string()
        } else {
            "<NopalDB Graph>".to_string()
        }
    }

    /// Idempotently write the desired state of a node keyed by `(label, key)`.
    ///
    /// Re-running the same upsert over unchanged data performs no writes.
    ///
    /// Args:
    ///     label (str): node label.
    ///     key (str): name of the identity property (must be present in `props`).
    ///     props (dict): full desired property map (includes the key property).
    ///     vector (list[float], optional): embedding vector (requires `model`).
    ///     model (str, optional): embedding model name (requires `vector`).
    ///     links (list[dict], optional): outgoing edges to reconcile. Each dict:
    ///         {"type": str, "target_label": str, "target_key": str,
    ///          "target_key_value": Any, "props": dict?, "stub": bool?}.
    ///
    /// Returns:
    ///     tuple[str, str]: (outcome, node_id) where outcome is
    ///     "created" | "updated" | "unchanged".
    ///
    /// Example:
    ///     >>> graph.upsert("Chunk", "key", {"key": "note:a", "path": "a.md"})
    ///     ('created', '…uuid…')
    #[pyo3(signature = (label, key, props, vector=None, model=None, links=None))]
    fn upsert(
        &self,
        py: Python<'_>,
        label: &str,
        key: &str,
        props: &Bound<'_, PyDict>,
        vector: Option<Vec<f32>>,
        model: Option<String>,
        links: Option<&Bound<'_, PyList>>,
    ) -> PyResult<(String, String)> {
        let graph = self.graph()?;
        let req = build_upsert_request(label, key, props, vector, model, links)?;
        super::warn_reserved(py, &req.reserved_writes())?;
        let (outcome, id) = to_py_result(crate::python::runtime::block_on(py, async move {
            graph.upsert_node(req).await
        }))?;
        Ok((outcome.as_str().to_string(), id.to_string()))
    }

    /// Upsert many nodes. Each item is a dict with the same fields as `upsert`:
    /// {"label", "key", "props", "vector"?, "model"?, "links"?}.
    ///
    /// One transaction (one fsync) per chunk of 1 024 items. A chunk is
    /// atomic: if an item fails, nothing of its chunk is written and the error
    /// is raised; earlier chunks stay committed. A key repeated inside the
    /// list updates the node created by the earlier item, and a link to
    /// another item of the list resolves to that item's node.
    ///
    /// Returns:
    ///     list[tuple[str, str]]: (outcome, node_id) per item, in order.
    fn upsert_many(
        &self,
        py: Python<'_>,
        requests: &Bound<'_, PyList>,
    ) -> PyResult<Vec<(String, String)>> {
        let graph = self.graph()?;
        let mut reqs = Vec::with_capacity(requests.len());
        for item in requests.iter() {
            let dict = item.cast::<PyDict>().map_err(|_| {
                PyErr::new::<pyo3::exceptions::PyTypeError, _>(
                    "upsert_many: each request must be a dict",
                )
            })?;
            reqs.push(build_upsert_request_from_dict(dict)?);
        }
        let mut reserved = crate::graph::reserved_keys::ReservedKeyWrites::new();
        for req in &reqs {
            reserved.extend(&req.reserved_writes());
        }
        super::warn_reserved(py, &reserved)?;
        let out = to_py_result(crate::python::runtime::block_on(py, async move {
            graph.upsert_batch(reqs).await
        }))?;
        Ok(out
            .into_iter()
            .map(|(o, id)| (o.as_str().to_string(), id.to_string()))
            .collect())
    }

    /// Hybrid search: Reciprocal Rank Fusion of full-text (tantivy) and vector
    /// (HNSW) retrieval, with an optional label/property filter.
    ///
    /// Args:
    ///     text (str, optional): full-text query (needs a fulltext index).
    ///     vector (list[float], optional): query vector (requires `model`).
    ///     model (str, optional): embedding model name (requires `vector`).
    ///     k (int): number of fused results (default 10).
    ///     ef (int, optional): HNSW ef_search (default 100).
    ///     label (str, optional): restrict to this node label.
    ///     props (dict, optional): restrict to these property equalities (AND).
    ///     text_index (str, optional): fulltext index name; auto-discovered if omitted.
    ///     rrf_k (float): RRF constant (default 60.0).
    ///     hydrate (bool): if True each hit also carries `"node"` (the node
    ///         dict, read in the same call; None if it vanished). Default False.
    ///     candidates (list[str], optional): the universe to search in — node
    ///         ids the caller already resolved (a document's chunks, an ACL,
    ///         tenant ∩ case ∩ authorized documents). Both branches compute
    ///         their top-k inside it with the same scores they would get
    ///         without it, and `label` / `props` can only reduce it, never
    ///         widen it (#214). Ids that do not exist never score.
    ///     labels (list[str], optional): search several labels with one
    ///         ranking (#413), each through its own full-text index. Not
    ///         with `label` or `text_index`. Vector distances are ranked
    ///         across the labels; BM25 scores are not comparable between
    ///         indexes, so each label's text ranking enters the fusion as a
    ///         path of its own and `text_rank` is the rank inside the label.
    ///
    /// Without `labels` or `text_index`, the full-text index is the one on
    /// `label`, or the only one in the graph; several candidates raise an
    /// error that names them (until 0.11.9 the first one was taken).
    ///
    /// Returns:
    ///     list[dict]: {node_id, score, text_rank, vector_rank[, node]}, best first.
    #[cfg(feature = "hybrid")]
    #[pyo3(signature = (text=None, vector=None, model=None, k=10, ef=None, label=None, props=None, text_index=None, rrf_k=60.0, hydrate=false, candidates=None, labels=None))]
    #[allow(clippy::too_many_arguments)]
    fn search_hybrid(
        &self,
        py: Python<'_>,
        text: Option<String>,
        vector: Option<Vec<f32>>,
        model: Option<String>,
        k: usize,
        ef: Option<usize>,
        label: Option<String>,
        props: Option<&Bound<'_, PyDict>>,
        text_index: Option<String>,
        rrf_k: f32,
        hydrate: bool,
        candidates: Option<Vec<String>>,
        labels: Option<Vec<String>>,
    ) -> PyResult<Vec<Py<PyDict>>> {
        let graph = self.graph()?;
        if labels.is_some() && label.is_some() {
            return Err(PyErr::new::<pyo3::exceptions::PyValueError, _>("search_hybrid: pass `label` or `labels`, not both"));
        }
        let hq = build_hybrid_query(text, vector, model, k, ef, label, props, text_index, rrf_k, candidates)?;

        let graph_for_hydrate = graph.clone();
        let hits = to_py_result(crate::python::runtime::block_on(py, async move {
            match labels {
                Some(labels) => graph.search_hybrid_labels(hq, &labels).await,
                None => graph.search_hybrid(hq).await,
            }
        }))?;
        let nodes: Vec<Option<crate::Node>> = if hydrate {
            let ids: Vec<crate::NodeId> = hits.iter().map(|h| h.node_id).collect();
            to_py_result(crate::python::runtime::block_on(py, async move { graph_for_hydrate.get_nodes(&ids).await }))?
        } else {
            Vec::new()
        };

        hits.into_iter()
            .enumerate()
            .map(|(i, h)| {
                let d = PyDict::new(py);
                d.set_item("node_id", h.node_id.to_string())?;
                d.set_item("score", h.score)?;
                d.set_item("text_rank", h.text_rank)?;
                d.set_item("vector_rank", h.vector_rank)?;
                if hydrate {
                    d.set_item("node", nodes.get(i).and_then(|n| n.as_ref()).map(|n| node_to_pydict(py, n)).transpose()?)?;
                }
                Ok(d.unbind())
            })
            .collect()
    }

    /// Same search as `search_hybrid`, plus why each hit ranked where it did.
    ///
    /// The RRF score orders results but does not explain them: it is a sum of
    /// reciprocal *ranks*, so it cannot tell you whether a document rose
    /// through text, through vectors, or both. This returns the raw numbers
    /// the fusion consumes and discards.
    ///
    /// Args: same as `search_hybrid`.
    ///
    /// Returns:
    ///     dict with:
    ///       - `hits`: list[dict] {node_id, score, text_rank, text_score,
    ///         vector_rank, vector_distance}, best first. `text_score` is the
    ///         raw BM25 score and `vector_distance` the cosine distance
    ///         (0 = identical); each is None when the hit did not come
    ///         through that branch.
    ///       - `k`, `rrf_k`, `overfetch`, `candidates`: effective config.
    ///       - `ef_search`, `text_index`, `allowed_set_size`: what was
    ///         actually used — including values the caller did not pick.
    ///         `ef_search` is the ef the vector index used: None on an exact
    ///         scan, where ef does not apply, and the escalated value on
    ///         "hnsw_filtered" (#511; until 0.11.17 it was the requested ef).
    ///       - `ef_requested`: the ef asked for (the call's or the default).
    ///       - `vector_search`: how the vector branch searched, or None
    ///         without a vector: {ef_requested, ef_effective, rounds,
    ///         index_underfilled, stop, label_check}. `stop` is
    ///         "exact_scan" | "filled" | "ef_cap" | "index_exhausted"; after
    ///         "ef_cap" a short branch may only mean the walk found no more.
    ///         `label_check` is {rounds, last_fetch, fell_back} when the
    ///         "label_checked" attempt ran, also if it fell back to the
    ///         allowed set.
    ///       - `text`, `vector`: {requested, returned, underfilled} per
    ///         branch, or None if that branch did not run.
    ///       - `vector_path`: "unfiltered" | "exact_over_allowed" |
    ///         "exact_index" | "hnsw_filtered" | "label_checked".
    ///         "label_checked" is the label-only filter resolved without a
    ///         label scan (`allowed_set_size` is then None); "exact_index"
    ///         is a filter over an index small enough to be scanned whole.
    ///       - `vector_exact`: whether the vector branch had recall = 1,
    ///         already resolved by path and index size (#218). This is what
    ///         decides how to read a short vector branch: True means there
    ///         genuinely are no more allowed vectors; False means no more
    ///         were *found* by the HNSW walk. None without a vector branch.
    ///       - `text_path`: "global" | "global_label_checked" |
    ///         "term_set_over_allowed" | "global_then_term_set". With a
    ///         filter every one of them is complete: a short text branch
    ///         means no more allowed documents match the text (#213).
    ///       - `candidate_set`: {source, caller_size, size} — where the
    ///         universe came from ("unrestricted" | "filter" | "ids" |
    ///         "ids_and_filter"), how many ids the caller passed, and how
    ///         many both branches ran in after the filter (#214). A hit
    ///         missing with `size` < `caller_size` was left out by the
    ///         filter, not outranked. `caller_size` counts distinct ids;
    ///         without a filter the ids are taken unread, so `size` does
    ///         not confirm that the nodes exist or carry an embedding.
    ///
    /// Example:
    ///     >>> e = graph.search_hybrid_explain(text="cactus", k=5)
    ///     >>> e["hits"][0]["text_score"], e["vector_path"]
    #[cfg(feature = "hybrid")]
    #[pyo3(signature = (text=None, vector=None, model=None, k=10, ef=None, label=None, props=None, text_index=None, rrf_k=60.0, candidates=None))]
    #[allow(clippy::too_many_arguments)]
    fn search_hybrid_explain(
        &self,
        py: Python<'_>,
        text: Option<String>,
        vector: Option<Vec<f32>>,
        model: Option<String>,
        k: usize,
        ef: Option<usize>,
        label: Option<String>,
        props: Option<&Bound<'_, PyDict>>,
        text_index: Option<String>,
        rrf_k: f32,
        candidates: Option<Vec<String>>,
    ) -> PyResult<Py<PyDict>> {
        let graph = self.graph()?;
        let hq = build_hybrid_query(text, vector, model, k, ef, label, props, text_index, rrf_k, candidates)?;

        let e = to_py_result(crate::python::runtime::block_on(py, async move {
            graph.search_hybrid_explain(hq).await
        }))?;

        let branch = |b: Option<crate::BranchReport>| -> PyResult<Option<Py<PyDict>>> {
            b.map(|b| {
                let d = PyDict::new(py);
                d.set_item("requested", b.requested)?;
                d.set_item("returned", b.returned)?;
                d.set_item("underfilled", b.underfilled())?;
                Ok(d.unbind())
            })
            .transpose()
        };

        let hits = pyo3::types::PyList::empty(py);
        for h in &e.hits {
            let d = PyDict::new(py);
            d.set_item("node_id", h.node_id.to_string())?;
            d.set_item("score", h.score)?;
            d.set_item("text_rank", h.text_rank)?;
            d.set_item("text_score", h.text_score)?;
            d.set_item("vector_rank", h.vector_rank)?;
            d.set_item("vector_distance", h.vector_distance)?;
            hits.append(d)?;
        }

        let out = PyDict::new(py);
        out.set_item("hits", hits)?;
        out.set_item("k", e.k)?;
        out.set_item("rrf_k", e.rrf_k)?;
        out.set_item("overfetch", e.overfetch)?;
        out.set_item("candidates", e.candidates)?;
        out.set_item("ef_search", e.ef_search)?;
        out.set_item("ef_requested", e.ef_requested)?;
        let vector_search = match e.vector_search {
            None => None,
            Some(v) => {
                let d = PyDict::new(py);
                d.set_item("ef_requested", v.ef_requested)?;
                d.set_item("ef_effective", v.ef_effective)?;
                d.set_item("rounds", v.rounds)?;
                d.set_item("index_underfilled", v.index_underfilled)?;
                d.set_item(
                    "stop",
                    match v.stop {
                        crate::VectorStop::ExactScan => "exact_scan",
                        crate::VectorStop::Filled => "filled",
                        crate::VectorStop::EfCap => "ef_cap",
                        crate::VectorStop::IndexExhausted => "index_exhausted",
                    },
                )?;
                let label_check = match v.label_check {
                    None => None,
                    Some(l) => {
                        let ld = PyDict::new(py);
                        ld.set_item("rounds", l.rounds)?;
                        ld.set_item("last_fetch", l.last_fetch)?;
                        ld.set_item("fell_back", l.fell_back)?;
                        Some(ld)
                    }
                };
                d.set_item("label_check", label_check)?;
                Some(d)
            }
        };
        out.set_item("vector_search", vector_search)?;
        out.set_item("text_index", e.text_index.clone())?;
        out.set_item("allowed_set_size", e.allowed_set_size)?;
        let cs = PyDict::new(py);
        cs.set_item(
            "source",
            match e.candidate_set.source {
                crate::CandidateSource::Unrestricted => "unrestricted",
                crate::CandidateSource::Filter => "filter",
                crate::CandidateSource::Ids => "ids",
                crate::CandidateSource::IdsAndFilter => "ids_and_filter",
            },
        )?;
        cs.set_item("caller_size", e.candidate_set.caller_size)?;
        cs.set_item("size", e.candidate_set.size)?;
        out.set_item("candidate_set", cs)?;
        out.set_item("text", branch(e.text)?)?;
        out.set_item("vector", branch(e.vector)?)?;
        out.set_item(
            "vector_path",
            e.vector_path.map(|p| match p {
                crate::VectorPath::Unfiltered => "unfiltered",
                crate::VectorPath::ExactOverAllowed => "exact_over_allowed",
                crate::VectorPath::ExactIndex => "exact_index",
                crate::VectorPath::HnswFiltered => "hnsw_filtered",
                crate::VectorPath::LabelChecked => "label_checked",
            }),
        )?;
        out.set_item("vector_exact", e.vector_exact)?;
        out.set_item(
            "text_path",
            e.text_path.map(|p| match p {
                crate::TextPath::Global => "global",
                crate::TextPath::GlobalLabelChecked => "global_label_checked",
                crate::TextPath::TermSetOverAllowed => "term_set_over_allowed",
                crate::TextPath::GlobalThenTermSet => "global_then_term_set",
            }),
        )?;
        Ok(out.unbind())
    }

    /// The entities a text names: a full-text search over the nodes of
    /// `label`, then a cutoff decides how many candidates become anchors.
    /// The rest of the candidates come back in "discarded" with the reason,
    /// to revise the decision.
    ///
    /// cutoff:
    ///   - "top" (default): the first `n` by BM25 (`n=2`).
    ///   - "relative": those with BM25 >= `ratio` x the first one's.
    ///   - "gap": stops at the first drop, when a candidate scores below
    ///     `ratio` x the previous one.
    ///
    /// The cutoff works on the raw BM25 score, not on the fused score of
    /// `search_hybrid`, which is rank-based and nearly flat. `n=2` was
    /// fitted on questions that name one or two entities; "relative" and
    /// "gap" give fewer, cleaner anchors, not better ones.
    ///
    /// `max_anchors` caps the anchors after the cutoff (default 5); `pool`
    /// is how many candidates are fetched and judged (default 10, raised to
    /// `max_anchors`). `candidates` restricts the universe to those ids.
    ///
    /// Returns {"anchors": [...], "discarded": [...], "cutoff": {...},
    /// "text_index": str}. Each anchor is {node_id, text_score, rank}; each
    /// discarded one adds "reason": "below_cutoff" | "over_max_anchors".
    /// A text with no words gives empty lists. Raises if the label has no
    /// full-text index (or several, without `text_index`).
    ///
    /// Example:
    ///     >>> r = graph.resolve_anchors("who founded the river port?", "Entity")
    ///     >>> [a["node_id"] for a in r["anchors"]]
    #[cfg(feature = "hybrid")]
    #[pyo3(signature = (text, label, cutoff="top", n=2, ratio=None, max_anchors=5, pool=10, text_index=None, candidates=None))]
    #[allow(clippy::too_many_arguments)]
    fn resolve_anchors(
        &self,
        py: Python<'_>,
        text: String,
        label: String,
        cutoff: &str,
        n: usize,
        ratio: Option<f32>,
        max_anchors: usize,
        pool: usize,
        text_index: Option<String>,
        candidates: Option<Vec<String>>,
    ) -> PyResult<Py<PyDict>> {
        let value_error = |m: String| PyErr::new::<pyo3::exceptions::PyValueError, _>(m);
        let need_ratio = || ratio.ok_or_else(|| value_error(format!("cutoff={cutoff:?} needs `ratio`")));
        let rule = match cutoff {
            "top" => crate::AnchorCutoff::Top(n),
            "relative" => crate::AnchorCutoff::RelativeToTop(need_ratio()?),
            "gap" => crate::AnchorCutoff::Gap(need_ratio()?),
            other => return Err(value_error(format!("cutoff must be \"top\", \"relative\" or \"gap\", got {other:?}"))),
        };
        let graph = self.graph()?;
        let mut q = crate::AnchorQuery::new(text, label);
        q.cutoff = rule;
        q.max_anchors = max_anchors;
        q.pool = pool;
        q.text_index = text_index;
        if let Some(list) = candidates {
            q.candidates = list.iter().map(|s| parse_uuid(s, "candidates")).collect::<PyResult<crate::CandidateSet>>()?;
        }
        let r = to_py_result(crate::python::runtime::block_on(py, async move { graph.resolve_anchors(q).await }))?;

        let anchor = |a: &crate::Anchor| -> PyResult<Bound<'_, PyDict>> {
            let d = PyDict::new(py);
            d.set_item("node_id", a.node_id.to_string())?;
            d.set_item("text_score", a.text_score)?;
            d.set_item("rank", a.rank)?;
            Ok(d)
        };
        let anchors = PyList::empty(py);
        for a in &r.anchors {
            anchors.append(anchor(a)?)?;
        }
        let discarded = PyList::empty(py);
        for (a, why) in &r.discarded {
            let d = anchor(a)?;
            d.set_item(
                "reason",
                match why {
                    crate::DiscardReason::OverMaxAnchors => "over_max_anchors",
                    _ => "below_cutoff",
                },
            )?;
            discarded.append(d)?;
        }
        let cut = PyDict::new(py);
        match r.cutoff {
            crate::AnchorCutoff::Top(n) => {
                cut.set_item("rule", "top")?;
                cut.set_item("n", n)?;
            }
            crate::AnchorCutoff::RelativeToTop(x) => {
                cut.set_item("rule", "relative")?;
                cut.set_item("ratio", x)?;
            }
            crate::AnchorCutoff::Gap(x) => {
                cut.set_item("rule", "gap")?;
                cut.set_item("ratio", x)?;
            }
        }
        let out = PyDict::new(py);
        out.set_item("anchors", anchors)?;
        out.set_item("discarded", discarded)?;
        out.set_item("cutoff", cut)?;
        out.set_item("text_index", r.text_index)?;
        Ok(out.unbind())
    }

    /// Delete the node identified by a business key `(label, key, value)` — the
    /// counterpart of `upsert` for incremental reconciliation.
    ///
    /// Returns the deleted node id, or None if no node matched (idempotent).
    /// Raises if more than one node matches the key.
    ///
    /// Example:
    ///     >>> graph.delete("Note", "key", "note:intro")
    ///     '…uuid…'
    fn delete(
        &self,
        py: Python<'_>,
        label: &str,
        key: &str,
        value: &Bound<'_, PyAny>,
    ) -> PyResult<Option<String>> {
        let graph = self.graph()?;
        let value = pyany_to_property(value)?;
        let label = label.to_string();
        let key = key.to_string();
        let id = to_py_result(crate::python::runtime::block_on(py, async move {
            graph.delete_node_by_key(&label, &key, &value).await
        }))?;
        Ok(id.map(|i| i.to_string()))
    }
}

// ─── Conversión Python → tipos de upsert ────────────────────────────────────
// Conversor único en super:: (python/mod.rs) — ver su doc para el orden de
// despacho (bool antes que int, PyBytes por downcast).

use super::{pyany_to_property, pydict_to_props};

fn build_link(dict: &Bound<'_, PyDict>) -> PyResult<LinkSpec> {
    let get_str = |name: &str| -> PyResult<String> {
        dict.get_item(name)?
            .ok_or_else(|| {
                PyErr::new::<pyo3::exceptions::PyKeyError, _>(format!("link missing '{name}'"))
            })?
            .extract::<String>()
    };
    let edge_type = get_str("type")?;
    let target_label = get_str("target_label")?;
    let target_key = get_str("target_key")?;
    let target_key_value = pyany_to_property(&dict.get_item("target_key_value")?.ok_or_else(
        || PyErr::new::<pyo3::exceptions::PyKeyError, _>("link missing 'target_key_value'"),
    )?)?;
    let props = match dict.get_item("props")? {
        Some(p) => pydict_to_props(p.cast::<PyDict>().map_err(|_| {
            PyErr::new::<pyo3::exceptions::PyTypeError, _>("link 'props' must be a dict")
        })?)?,
        None => HashMap::new(),
    };
    let create_target_stub = match dict.get_item("stub")? {
        Some(b) => b.extract::<bool>().unwrap_or(false),
        None => false,
    };
    Ok(LinkSpec {
        edge_type,
        target_label,
        target_key,
        target_key_value,
        props,
        create_target_stub,
    })
}

/// Arma la `HybridQuery` desde los argumentos de Python.
///
/// Compartida por `search_hybrid` y `search_hybrid_explain`: si cada uno
/// armara la suya, podrían divergir en un default —el `overfetch`, por
/// ejemplo— y la explicación describiría una búsqueda distinta de la que el
/// usuario obtiene.
#[cfg(feature = "hybrid")]
#[allow(clippy::too_many_arguments)]
fn build_hybrid_query(
    text: Option<String>,
    vector: Option<Vec<f32>>,
    model: Option<String>,
    k: usize,
    ef: Option<usize>,
    label: Option<String>,
    props: Option<&Bound<'_, PyDict>>,
    text_index: Option<String>,
    rrf_k: f32,
    candidates: Option<Vec<String>>,
) -> PyResult<crate::HybridQuery> {
    let embedding = build_embedding(vector, model)?;
    let candidates = match candidates {
        None => crate::CandidateSet::All,
        Some(ids) => ids
            .iter()
            .map(|s| parse_uuid(s, "node"))
            .collect::<PyResult<Vec<crate::NodeId>>>()?
            .into_iter()
            .collect(),
    };
    let filter = if label.is_some() || props.is_some() {
        let mut f = crate::HybridFilter { label, props: Vec::new() };
        if let Some(p) = props {
            for (key, value) in p.iter() {
                f.props.push((key.extract()?, pyany_to_property(&value)?));
            }
        }
        Some(f)
    } else {
        None
    };
    Ok(crate::HybridQuery {
        text,
        text_index,
        vector: embedding,
        k,
        ef_search: ef,
        rrf_k,
        overfetch: 4,
        filter,
        candidates,
    })
}

fn build_embedding(
    vector: Option<Vec<f32>>,
    model: Option<String>,
) -> PyResult<Option<(Vec<f32>, String)>> {
    match (vector, model) {
        (Some(v), Some(m)) => Ok(Some((v, m))),
        (None, None) => Ok(None),
        _ => Err(PyErr::new::<pyo3::exceptions::PyValueError, _>(
            "upsert: provide both 'vector' and 'model', or neither",
        )),
    }
}

fn build_links(links: Option<&Bound<'_, PyList>>) -> PyResult<Vec<LinkSpec>> {
    let mut out = Vec::new();
    if let Some(list) = links {
        for item in list.iter() {
            let dict = item.cast::<PyDict>().map_err(|_| {
                PyErr::new::<pyo3::exceptions::PyTypeError, _>("each link must be a dict")
            })?;
            out.push(build_link(dict)?);
        }
    }
    Ok(out)
}

fn build_upsert_request(
    label: &str,
    key: &str,
    props: &Bound<'_, PyDict>,
    vector: Option<Vec<f32>>,
    model: Option<String>,
    links: Option<&Bound<'_, PyList>>,
) -> PyResult<UpsertRequest> {
    Ok(UpsertRequest {
        label: label.to_string(),
        key: key.to_string(),
        props: pydict_to_props(props)?,
        embedding: build_embedding(vector, model)?,
        links: build_links(links)?,
    })
}

/// Parse a full request dict for `upsert_many`.
fn build_upsert_request_from_dict(dict: &Bound<'_, PyDict>) -> PyResult<UpsertRequest> {
    let label: String = dict
        .get_item("label")?
        .ok_or_else(|| PyErr::new::<pyo3::exceptions::PyKeyError, _>("request missing 'label'"))?
        .extract()?;
    let key: String = dict
        .get_item("key")?
        .ok_or_else(|| PyErr::new::<pyo3::exceptions::PyKeyError, _>("request missing 'key'"))?
        .extract()?;
    let props_item = dict
        .get_item("props")?
        .ok_or_else(|| PyErr::new::<pyo3::exceptions::PyKeyError, _>("request missing 'props'"))?;
    let props = pydict_to_props(props_item.cast::<PyDict>().map_err(|_| {
        PyErr::new::<pyo3::exceptions::PyTypeError, _>("'props' must be a dict")
    })?)?;
    let vector: Option<Vec<f32>> = match dict.get_item("vector")? {
        Some(v) if !v.is_none() => Some(v.extract()?),
        _ => None,
    };
    let model: Option<String> = match dict.get_item("model")? {
        Some(m) if !m.is_none() => Some(m.extract()?),
        _ => None,
    };
    let links = match dict.get_item("links")? {
        Some(l) if !l.is_none() => build_links(Some(l.cast::<PyList>().map_err(|_| {
            PyErr::new::<pyo3::exceptions::PyTypeError, _>("'links' must be a list")
        })?))?,
        _ => Vec::new(),
    };
    Ok(UpsertRequest {
        label,
        key,
        props,
        embedding: build_embedding(vector, model)?,
        links,
    })
}

#[cfg(feature = "python-owl")]
fn export_report_dict(
    py: Python<'_>,
    report: &crate::rdf_owl::exporter::ExportReport,
) -> PyResult<Py<pyo3::types::PyDict>> {
    let dict = pyo3::types::PyDict::new(py);
    dict.set_item("classes",         report.classes)?;
    dict.set_item("subclass_edges",  report.subclass_edges)?;
    dict.set_item("individuals",     report.individuals)?;
    dict.set_item("type_triples",    report.type_triples)?;
    dict.set_item("edges",           report.edges)?;
    dict.set_item("literals",        report.literals)?;
    dict.set_item("triples_written", report.triples_written)?;
    dict.set_item("skipped",         report.skipped.clone())?;
    Ok(dict.into())
}

#[cfg(feature = "python-shacl")]
fn violations_to_py<'py>(
    py: Python<'py>,
    violations: &[crate::shacl::ConstraintViolation],
) -> PyResult<Bound<'py, pyo3::types::PyList>> {
    let list = pyo3::types::PyList::empty(py);
    for v in violations {
        let d = pyo3::types::PyDict::new(py);
        d.set_item("focus_node", v.focus_node.to_string())?;
        d.set_item("shape_id", v.shape_id.to_string())?;
        d.set_item("shape", v.shape_name.clone())?;
        d.set_item("constraint", v.constraint.clone())?;
        d.set_item("path", v.path.clone())?;
        match &v.value {
            Some(value) => d.set_item("value", crate::python::property_to_py(py, value)?)?,
            None => d.set_item("value", py.None())?,
        }
        d.set_item("message", v.message.clone())?;
        d.set_item("severity", format!("{:?}", v.severity))?;
        d.set_item("nested", violations_to_py(py, &v.nested)?)?;
        list.append(d)?;
    }
    Ok(list)
}

/// The report of an RDF import as the dict `import_turtle` has always returned.
#[cfg(feature = "python-owl")]
fn import_report_to_dict(
    py: Python<'_>,
    report: &crate::rdf_owl::importer::ImportReport,
) -> PyResult<Py<pyo3::types::PyDict>> {
    let dict = pyo3::types::PyDict::new(py);
    dict.set_item("classes_added",        report.classes_added)?;
    dict.set_item("subclass_edges_added", report.subclass_edges_added)?;
    dict.set_item("disjoint_pairs_added", report.disjoint_pairs_added)?;
    dict.set_item("instances_added",      report.instances_added)?;
    dict.set_item("triples_skipped",      report.triples_skipped)?;
    let skipped = pyo3::types::PyList::empty(py);
    for t in &report.skipped {
        let d = pyo3::types::PyDict::new(py);
        d.set_item("subject",   &t.subject)?;
        d.set_item("predicate", &t.predicate)?;
        d.set_item("object",    &t.object)?;
        d.set_item("cause",     t.cause.as_str())?;
        skipped.append(d)?;
    }
    dict.set_item("skipped",              skipped)?;
    dict.set_item("edges_created",        report.edges_created)?;
    dict.set_item("placeholders_created", report.placeholders_created)?;
    dict.set_item("warnings",             report.warnings.clone())?;
    dict.set_item("properties_removed",   report.properties_removed)?;
    dict.set_item("edges_removed",        report.edges_removed)?;
    dict.set_item("nodes_removed",        report.nodes_removed)?;
    Ok(dict.into())
}

/// A JSON-LD context from Python: JSON text, or any JSON-shaped value
/// (dict, list), which goes through `json.dumps`.
#[cfg(feature = "python-jsonld")]
fn jsonld_context(py: Python<'_>, context: Option<&Bound<'_, PyAny>>) -> PyResult<Option<serde_json::Value>> {
    let Some(ctx) = context.filter(|c| !c.is_none()) else { return Ok(None) };
    let text: String = match ctx.extract::<String>() {
        Ok(s) => s,
        Err(_) => py.import("json")?.call_method1("dumps", (ctx,))?.extract()?,
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| PyErr::new::<pyo3::exceptions::PyValueError, _>(format!("context is not JSON: {e}")))
}

/// `edge_ids` y `edge_where` de Python → `EdgeFilter` (#493). `None` en
/// los dos (o `edge_where={}` sin `edge_ids`) = sin filtro. Una lista vacía
/// no deja pasar ninguna arista. Cada valor de `edge_where` es una lista o
/// tupla de valores permitidos; un escalar es un error, para que un `str`
/// no se tome por una lista de caracteres.
fn edge_filter_from_py(
    edge_ids: Option<Vec<String>>,
    edge_where: Option<&Bound<'_, PyDict>>,
) -> PyResult<Option<crate::EdgeFilter>> {
    let mut filter: Option<crate::EdgeFilter> = None;
    if let Some(ids) = edge_ids {
        let ids = ids.iter().map(|s| parse_uuid(s, "edge_ids")).collect::<PyResult<Vec<_>>>()?;
        filter = Some(crate::EdgeFilter::ids(ids));
    }
    if let Some(dict) = edge_where {
        for (key, values) in dict.iter() {
            let key: String = key.extract()?;
            let values = match super::pyany_to_property(&values)? {
                crate::PropertyValue::List(items) => items,
                _ => {
                    return Err(PyErr::new::<pyo3::exceptions::PyTypeError, _>(format!(
                        "edge_where[{key:?}] must be a list or tuple of allowed values"
                    )))
                }
            };
            let cond = crate::EdgeFilter::property_in(key, values);
            filter = Some(match filter {
                Some(f) => f.and(cond),
                None => cond,
            });
        }
    }
    Ok(filter)
}

fn within_from_py(within: Option<Vec<String>>) -> PyResult<Option<crate::CandidateSet>> {
    within
        .map(|list| list.iter().map(|s| parse_uuid(s, "within")).collect::<PyResult<crate::CandidateSet>>())
        .transpose()
}
