// src/arrow_export/package.rs
//
// Paquete Parquet de grafo: el perfil `graph-exchange` en disco.

//! A graph package on disk: the [`super::exchange`] tables as Parquet files
//! plus a manifest, written atomically and imported all or nothing.
//!
//! ```text
//! grafo.nopal/
//!   manifest.json
//!   nodes.parquet  edges.parquet  node_properties.parquet  edge_properties.parquet
//! ```
//!
//! `manifest.json` names the profile and its version, the package version,
//! the nopaldb version that wrote it, the label scope, and the file, row
//! count and SHA-256 of each table. One `.parquet` per table so that pandas,
//! Polars or DuckDB read the package as it is; Parquet cannot hold four
//! tables in one file, and a zip would have to be unpacked first.
//!
//! # Export
//!
//! One consistent read (see [`super::exchange::export`]), written to a
//! temporary directory next to the target and renamed at the end: an
//! interrupted export never leaves a half package under the final name. An
//! existing target is an error, never overwritten.
//!
//! # Import
//!
//! Everything is checked before anything is written: the manifest (profile
//! and versions), each file's hash and row count, every check of
//! [`super::exchange::decode`], and the conflicts with the graph under the
//! chosen [`OnConflict`]. Then nodes (with their id and `kind`) and edges are
//! written in **one transaction**, through the normal write path (WAL,
//! history, user and unique indexes): if anything fails, unique index
//! included, nothing is written. The transaction holds the whole import in
//! memory.
//!
//! There is no "replace" mode: overwriting an existing node is the silent
//! destructive import that `import_parquet` stopped doing in 0.8.5.
//!
//! Not a backup: no MVCC history, index definitions, embeddings or schema
//! constraints.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::exchange::{self, GraphExchange, PROFILE, PROFILE_VERSION};
use crate::error::{NopalError, Result};
use crate::graph::Graph;
use crate::types::{fresh_id, Edge, Node, PropertyValue};

/// The package layout version this build writes and the only one it reads.
pub const PACKAGE_VERSION: u32 = 1;
/// Name of the manifest inside a package.
pub const MANIFEST_FILE: &str = "manifest.json";

/// What `manifest.json` holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageManifest {
    /// Always `graph-exchange`.
    pub profile: String,
    /// The profile version of the tables, `"1"`.
    pub profile_version: String,
    /// The layout version of the package, [`PACKAGE_VERSION`].
    pub package_version: u32,
    /// The nopaldb version that wrote it (informative).
    pub nopaldb_version: String,
    /// The label the export was scoped to, if any.
    pub label: Option<String>,
    /// `nodes`, `edges`, `node_properties`, `edge_properties`.
    pub tables: BTreeMap<String, TableEntry>,
}

/// One table of a package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableEntry {
    /// File name inside the package directory.
    pub file: String,
    /// Number of rows.
    pub rows: usize,
    /// SHA-256 of the file, lowercase hex.
    pub sha256: String,
}

/// What [`import_package`] does with an id that already exists in the graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OnConflict {
    /// Fail, listing the ids, and write nothing. Safe default for importing
    /// into an empty graph.
    #[default]
    Error,
    /// Skip a node or edge that exists and is identical (same label, kind,
    /// endpoints, type and properties); fail if it differs. Makes a retry
    /// after a finished import a no-op.
    SkipIdentical,
    /// Give every node and edge a fresh id, keeping the structure: copies
    /// the package into the graph whatever ids it already has.
    NewIds,
}

impl std::str::FromStr for OnConflict {
    type Err = NopalError;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "error" => Ok(Self::Error),
            "skip_identical" => Ok(Self::SkipIdentical),
            "new_ids" => Ok(Self::NewIds),
            other => Err(NopalError::Custom(format!(
                "on_conflict must be \"error\", \"skip_identical\" or \"new_ids\", not {other:?}"
            ))),
        }
    }
}

/// What an import wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    /// Nodes written.
    pub nodes: usize,
    /// Edges written.
    pub edges: usize,
    /// Identical nodes skipped (`SkipIdentical`).
    pub skipped_nodes: usize,
    /// Identical edges skipped (`SkipIdentical`).
    pub skipped_edges: usize,
    /// Package id → new id of every node, with `NewIds`; empty otherwise.
    pub node_ids: HashMap<uuid::Uuid, uuid::Uuid>,
}

fn bad(message: String) -> NopalError {
    NopalError::Custom(format!("graph package: {message}"))
}

fn io(what: &str, path: &Path, e: std::io::Error) -> NopalError {
    bad(format!("{what} {}: {e}", path.display()))
}

fn sha256_of(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path).map_err(|e| io("cannot open", path, e))?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher).map_err(|e| io("cannot read", path, e))?;
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Exports the graph (or the subgraph induced by `label`) as a package at
/// `path`, which must not exist. Returns the manifest written.
pub async fn export_package(
    graph: &Graph,
    path: impl AsRef<Path>,
    label: Option<&str>,
) -> Result<PackageManifest> {
    let path = path.as_ref();
    if path.exists() {
        return Err(bad(format!("{} already exists; a package is never overwritten", path.display())));
    }
    let tables = exchange::export(graph, label).await?;

    let name = path
        .file_name()
        .ok_or_else(|| bad(format!("{} has no file name", path.display())))?
        .to_string_lossy()
        .into_owned();
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let tmp = parent.join(format!(".{name}.tmp-{}", fresh_id()));
    std::fs::create_dir(&tmp).map_err(|e| io("cannot create", &tmp, e))?;

    let written = write_tables(&tables, &tmp, label).and_then(|manifest| {
        std::fs::rename(&tmp, path).map_err(|e| io("cannot rename the package to", path, e))?;
        Ok(manifest)
    });
    if written.is_err() {
        let _ = std::fs::remove_dir_all(&tmp);
    }
    written
}

fn write_tables(tables: &GraphExchange, dir: &Path, label: Option<&str>) -> Result<PackageManifest> {
    let mut entries = BTreeMap::new();
    for (name, batch) in tables.tables() {
        let file = format!("{name}.parquet");
        let file_path = dir.join(&file);
        super::write_parquet(batch, &file_path)?;
        entries.insert(
            name.to_string(),
            TableEntry { file, rows: batch.num_rows(), sha256: sha256_of(&file_path)? },
        );
    }
    let manifest = PackageManifest {
        profile: PROFILE.to_string(),
        profile_version: PROFILE_VERSION.to_string(),
        package_version: PACKAGE_VERSION,
        nopaldb_version: env!("CARGO_PKG_VERSION").to_string(),
        label: label.map(str::to_string),
        tables: entries,
    };
    let json = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| bad(format!("cannot write the manifest: {e}")))?;
    let manifest_path = dir.join(MANIFEST_FILE);
    std::fs::write(&manifest_path, json).map_err(|e| io("cannot write", &manifest_path, e))?;
    Ok(manifest)
}

/// Reads and checks a package without touching any graph: the manifest,
/// each file's hash and row count, and every check of
/// [`exchange::decode`]. Returns the manifest and the nodes and edges.
pub fn read_package(path: impl AsRef<Path>) -> Result<(PackageManifest, Vec<Node>, Vec<Edge>)> {
    let dir = path.as_ref();
    let manifest_path = dir.join(MANIFEST_FILE);
    let text = std::fs::read(&manifest_path).map_err(|e| io("cannot read", &manifest_path, e))?;
    let manifest: PackageManifest = serde_json::from_slice(&text)
        .map_err(|e| bad(format!("{} is not a package manifest: {e}", manifest_path.display())))?;
    if manifest.profile != PROFILE {
        return Err(bad(format!("profile {:?} is not {PROFILE:?}", manifest.profile)));
    }
    if manifest.profile_version != PROFILE_VERSION {
        return Err(bad(format!(
            "profile version {:?} is not supported (this build reads {PROFILE_VERSION:?})",
            manifest.profile_version
        )));
    }
    if manifest.package_version != PACKAGE_VERSION {
        return Err(bad(format!(
            "package version {} is not supported (this build reads {PACKAGE_VERSION})",
            manifest.package_version
        )));
    }

    let read = |name: &str| -> Result<arrow::record_batch::RecordBatch> {
        let entry = manifest
            .tables
            .get(name)
            .ok_or_else(|| bad(format!("the manifest has no table {name:?}")))?;
        if entry.file.contains(['/', '\\']) || entry.file.starts_with('.') {
            return Err(bad(format!("table {name:?}: file {:?} is not a plain file name", entry.file)));
        }
        let file_path = dir.join(&entry.file);
        let hash = sha256_of(&file_path)?;
        if hash != entry.sha256 {
            return Err(bad(format!(
                "{} does not match its hash in the manifest (altered or truncated)",
                file_path.display()
            )));
        }
        let batch = super::read_parquet(&file_path)?;
        if batch.num_rows() != entry.rows {
            return Err(bad(format!(
                "{} has {} rows, the manifest says {}",
                file_path.display(),
                batch.num_rows(),
                entry.rows
            )));
        }
        Ok(batch)
    };
    let tables = GraphExchange {
        nodes: read("nodes")?,
        edges: read("edges")?,
        node_properties: read("node_properties")?,
        edge_properties: read("edge_properties")?,
    };
    let (nodes, edges) = exchange::decode(&tables)?;
    Ok((manifest, nodes, edges))
}

/// Imports a package into `graph`, all or nothing. See the module docs.
pub async fn import_package(
    graph: &Graph,
    path: impl AsRef<Path>,
    on_conflict: OnConflict,
) -> Result<ImportReport> {
    let (_, mut nodes, mut edges) = read_package(path)?;
    let mut report = ImportReport::default();

    match on_conflict {
        OnConflict::NewIds => {
            let ids: HashMap<_, _> = nodes.iter().map(|n| (n.id, fresh_id())).collect();
            for n in &mut nodes {
                n.id = ids[&n.id];
            }
            for e in &mut edges {
                e.id = fresh_id();
                e.source = ids[&e.source];
                e.target = ids[&e.target];
            }
            report.node_ids = ids;
        }
        OnConflict::Error | OnConflict::SkipIdentical => {
            let existing_nodes =
                graph.get_nodes(&nodes.iter().map(|n| n.id).collect::<Vec<_>>()).await?;
            let existing_edges =
                graph.get_edges(&edges.iter().map(|e| e.id).collect::<Vec<_>>()).await?;
            let mut clashes = Vec::new();
            let mut keep_nodes = Vec::with_capacity(nodes.len());
            for (node, old) in nodes.into_iter().zip(existing_nodes) {
                match old {
                    None => keep_nodes.push(node),
                    Some(old) if on_conflict == OnConflict::SkipIdentical && same_node(&old, &node) => {
                        report.skipped_nodes += 1;
                    }
                    Some(_) => clashes.push(format!("node {}", node.id)),
                }
            }
            let mut keep_edges = Vec::with_capacity(edges.len());
            for (edge, old) in edges.into_iter().zip(existing_edges) {
                match old {
                    None => keep_edges.push(edge),
                    Some(old) if on_conflict == OnConflict::SkipIdentical && same_edge(&old, &edge) => {
                        report.skipped_edges += 1;
                    }
                    Some(_) => clashes.push(format!("edge {}", edge.id)),
                }
            }
            if !clashes.is_empty() {
                let shown = clashes.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
                let why = match on_conflict {
                    OnConflict::Error => "already exist in the graph",
                    _ => "already exist in the graph with different contents",
                };
                return Err(bad(format!(
                    "{} ids {why} ({shown}{}); nothing was imported",
                    clashes.len(),
                    if clashes.len() > 5 { ", …" } else { "" }
                )));
            }
            nodes = keep_nodes;
            edges = keep_edges;
        }
    }

    report.nodes = nodes.len();
    report.edges = edges.len();
    if nodes.is_empty() && edges.is_empty() {
        return Ok(report);
    }
    let mut tx = graph.begin_transaction().await?;
    for node in nodes {
        tx.add_node(node).await?;
    }
    for edge in edges {
        tx.add_edge(edge)?;
    }
    tx.commit().await?;
    Ok(report)
}

fn same_node(a: &Node, b: &Node) -> bool {
    a.label == b.label && a.kind == b.kind && same_properties(&a.properties, &b.properties)
}

fn same_edge(a: &Edge, b: &Edge) -> bool {
    a.source == b.source
        && a.target == b.target
        && a.edge_type == b.edge_type
        && same_properties(&a.properties, &b.properties)
}

fn same_properties(a: &HashMap<String, PropertyValue>, b: &HashMap<String, PropertyValue>) -> bool {
    a.len() == b.len() && a.iter().all(|(k, v)| b.get(k).is_some_and(|w| same_value(v, w)))
}

/// Equality that is true for a value and its exported copy: floats by bits,
/// so a NaN equals itself.
fn same_value(a: &PropertyValue, b: &PropertyValue) -> bool {
    use PropertyValue as V;
    match (a, b) {
        (V::Float(x), V::Float(y)) => x.to_bits() == y.to_bits() || (x.is_nan() && y.is_nan()),
        (V::List(x), V::List(y)) => x.len() == y.len() && x.iter().zip(y).all(|(a, b)| same_value(a, b)),
        (V::Object(x), V::Object(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|((ka, a), (kb, b))| ka == kb && same_value(a, b))
        }
        _ => a == b,
    }
}

impl Graph {
    /// Exports the graph, or the subgraph induced by `label`, as a package
    /// directory at `path` (which must not exist). See
    /// [`crate::arrow_export::package`].
    pub async fn export_package(
        &self,
        path: impl AsRef<Path>,
        label: Option<&str>,
    ) -> Result<PackageManifest> {
        export_package(self, path, label).await
    }

    /// Imports a package written by [`Self::export_package`], all or
    /// nothing. See [`crate::arrow_export::package`].
    pub async fn import_package(
        &self,
        path: impl AsRef<Path>,
        on_conflict: OnConflict,
    ) -> Result<ImportReport> {
        import_package(self, path, on_conflict).await
    }
}
