//! The graph package (`arrow_export::package`): export to a directory of
//! Parquet files plus a manifest, import all or nothing.
#![cfg(feature = "analytics")]

use std::collections::HashMap;
use std::path::Path;

use nopaldb::arrow_export::package::{self, OnConflict, PackageManifest, MANIFEST_FILE};
use nopaldb::index::IndexType;
use nopaldb::types::{Edge, Node, NodeKind, PropertyValue as V};
use nopaldb::{Graph, NopalError};

/// Floats by bits (NaN equals itself); everything else by `==`.
fn same_value(a: &V, b: &V) -> bool {
    match (a, b) {
        (V::Float(x), V::Float(y)) => x.to_bits() == y.to_bits() || (x.is_nan() && y.is_nan()),
        (V::List(x), V::List(y)) => x.len() == y.len() && x.iter().zip(y).all(|(a, b)| same_value(a, b)),
        (V::Object(x), V::Object(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|((ka, a), (kb, b))| ka == kb && same_value(a, b))
        }
        _ => a == b,
    }
}

fn same_properties(a: &HashMap<String, V>, b: &HashMap<String, V>) -> bool {
    a.len() == b.len() && a.iter().all(|(k, v)| b.get(k).is_some_and(|w| same_value(v, w)))
}

/// `got` holds exactly `nodes` and `edges` (by id, label, kind, endpoints,
/// type and properties).
async fn assert_graph(got: &Graph, nodes: &[Node], edges: &[Edge]) {
    let (gn, ge) = got.export_snapshot(None).await.unwrap();
    assert_eq!(gn.len(), nodes.len(), "nodes");
    assert_eq!(ge.len(), edges.len(), "edges");
    let by_id: HashMap<_, _> = gn.iter().map(|n| (n.id, n)).collect();
    for n in nodes {
        let g = by_id.get(&n.id).unwrap_or_else(|| panic!("node {} missing", n.id));
        assert_eq!((&g.label, &g.kind), (&n.label, &n.kind));
        assert!(same_properties(&g.properties, &n.properties), "{}: {:?} vs {:?}", n.id, g.properties, n.properties);
    }
    let by_id: HashMap<_, _> = ge.iter().map(|e| (e.id, e)).collect();
    for e in edges {
        let g = by_id.get(&e.id).unwrap_or_else(|| panic!("edge {} missing", e.id));
        assert_eq!((g.source, g.target, &g.edge_type), (e.source, e.target, &e.edge_type));
        assert!(same_properties(&g.properties, &e.properties));
    }
}

/// Every kind and value variant, a self-loop, parallel edges, an isolated
/// node, and enough rows (over 1 024) for the Parquet reader to return
/// several batches.
fn fixture() -> (Vec<Node>, Vec<Edge>) {
    let kinds = [
        NodeKind::Individual,
        NodeKind::Class,
        NodeKind::ObjectProperty,
        NodeKind::DataProperty,
        NodeKind::Restriction,
        NodeKind::AnnotationProperty,
    ];
    let mut nodes: Vec<Node> = kinds
        .into_iter()
        .map(|kind| {
            let mut n = Node::new("Planta");
            n.kind = kind;
            n
        })
        .collect();
    let values = [
        ("nulo", V::Null),
        ("si", V::Bool(false)),
        ("entero", V::Int(-7)),
        ("nan", V::Float(f64::NAN)),
        ("inf", V::Float(f64::INFINITY)),
        ("texto", V::String("Ñandú".into())),
        ("bytes", V::Bytes(vec![0, 255])),
        ("lista", V::List(vec![V::Int(1), V::Float(1.0), V::Null, V::Bytes(vec![9])])),
        ("objeto", V::Object(vec![("z".into(), V::Int(1)), ("a".into(), V::Int(2)), ("z".into(), V::Null)])),
    ];
    for (k, v) in values {
        nodes[0].properties.insert(k.into(), v);
    }
    for i in 0..1200 {
        nodes.push(
            Node::new("Ficha")
                .with_property("codigo", V::Int(i))
                .with_property("clave", V::String(format!("k{i}"))),
        );
    }
    nodes.push(Node::new("Aislado"));
    let (a, b) = (nodes[0].id, nodes[1].id);
    let mut edges = vec![
        Edge::new(a, a, "MISMA"),
        Edge::new(a, b, "JUNTO_A"),
        Edge::new(a, b, "JUNTO_A"),
    ];
    edges[1].properties.insert("peso".into(), V::Float(0.5));
    for w in nodes[6..1206].windows(2) {
        edges.push(Edge::new(w[0].id, w[1].id, "SIGUE"));
    }
    (nodes, edges)
}

async fn graph_with(nodes: &[Node], edges: &[Edge]) -> Graph {
    let g = Graph::in_memory().await.unwrap();
    let mut tx = g.begin_transaction().await.unwrap();
    for n in nodes {
        tx.add_node(n.clone()).await.unwrap();
    }
    for e in edges {
        tx.add_edge(e.clone()).unwrap();
    }
    tx.commit().await.unwrap();
    g
}

fn manifest(path: &Path) -> PackageManifest {
    serde_json::from_slice(&std::fs::read(path.join(MANIFEST_FILE)).unwrap()).unwrap()
}

#[tokio::test]
async fn export_then_import_into_an_empty_graph_gives_the_same_graph() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("grafo.nopal");
    let (nodes, edges) = fixture();
    let src = graph_with(&nodes, &edges).await;

    let written = src.export_package(&path, None).await.unwrap();
    assert_eq!(written, manifest(&path));
    assert_eq!(written.tables["nodes"].rows, nodes.len());
    assert_eq!(written.tables["edges"].rows, edges.len());
    let mut files: Vec<String> = std::fs::read_dir(&path)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    files.sort();
    assert_eq!(files, ["edge_properties.parquet", "edges.parquet", "manifest.json", "node_properties.parquet", "nodes.parquet"]);
    // No temporary directory left behind.
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

    let dst = Graph::in_memory().await.unwrap();
    let report = dst.import_package(&path, OnConflict::Error).await.unwrap();
    assert_eq!((report.nodes, report.edges), (nodes.len(), edges.len()));
    assert_graph(&dst, &nodes, &edges).await;
}

#[tokio::test]
async fn an_empty_graph_and_a_label_scope() {
    let dir = tempfile::tempdir().unwrap();
    let empty = Graph::in_memory().await.unwrap();
    empty.export_package(dir.path().join("vacio"), None).await.unwrap();
    let dst = Graph::in_memory().await.unwrap();
    let report = dst.import_package(dir.path().join("vacio"), OnConflict::Error).await.unwrap();
    assert_eq!((report.nodes, report.edges), (0, 0));
    assert_eq!(dst.export_snapshot(None).await.unwrap().0.len(), 0);

    let (nodes, edges) = fixture();
    let src = graph_with(&nodes, &edges).await;
    let m = src.export_package(dir.path().join("plantas"), Some("Planta")).await.unwrap();
    assert_eq!(m.label.as_deref(), Some("Planta"));
    let plantas: Vec<Node> = nodes.iter().filter(|n| n.label == "Planta").cloned().collect();
    let between: Vec<Edge> = edges[..3].to_vec();
    let dst = Graph::in_memory().await.unwrap();
    dst.import_package(dir.path().join("plantas"), OnConflict::Error).await.unwrap();
    assert_graph(&dst, &plantas, &between).await;
}

#[tokio::test]
async fn an_existing_path_is_never_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ya");
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("dato"), b"mio").unwrap();
    let g = Graph::in_memory().await.unwrap();
    let err = g.export_package(&path, None).await.unwrap_err().to_string();
    assert!(err.contains("already exists"), "{err}");
    assert_eq!(std::fs::read(path.join("dato")).unwrap(), b"mio");
}

#[tokio::test]
async fn the_conflict_modes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p");
    let (nodes, edges) = fixture();
    let src = graph_with(&nodes, &edges).await;
    src.export_package(&path, None).await.unwrap();

    // `error`: a second import fails and writes nothing.
    let dst = Graph::in_memory().await.unwrap();
    dst.import_package(&path, OnConflict::Error).await.unwrap();
    let err = dst.import_package(&path, OnConflict::Error).await.unwrap_err().to_string();
    assert!(err.contains("already exist") && err.contains("nothing was imported"), "{err}");
    assert_graph(&dst, &nodes, &edges).await;

    // `skip_identical`: the retry is a no-op.
    let report = dst.import_package(&path, OnConflict::SkipIdentical).await.unwrap();
    assert_eq!((report.nodes, report.edges), (0, 0));
    assert_eq!((report.skipped_nodes, report.skipped_edges), (nodes.len(), edges.len()));
    assert_graph(&dst, &nodes, &edges).await;

    // ... and fails if one node differs, still writing nothing.
    let mut changed = nodes[10].clone();
    changed.properties.insert("codigo".into(), V::Int(-1));
    dst.add_node(changed.clone()).await.unwrap();
    let err = dst.import_package(&path, OnConflict::SkipIdentical).await.unwrap_err().to_string();
    assert!(err.contains("different contents") && err.contains(&changed.id.to_string()), "{err}");

    // A partial graph: the missing part is written, the identical part skipped.
    let partial = graph_with(&nodes[..100], &[]).await;
    let report = partial.import_package(&path, OnConflict::SkipIdentical).await.unwrap();
    assert_eq!((report.skipped_nodes, report.nodes, report.edges), (100, nodes.len() - 100, edges.len()));
    assert_graph(&partial, &nodes, &edges).await;

    // `new_ids`: a second copy with fresh ids and the same structure.
    let report = src.import_package(&path, OnConflict::NewIds).await.unwrap();
    assert_eq!((report.nodes, report.edges), (nodes.len(), edges.len()));
    let (all_nodes, all_edges) = src.export_snapshot(None).await.unwrap();
    assert_eq!((all_nodes.len(), all_edges.len()), (2 * nodes.len(), 2 * edges.len()));
    let copy: HashMap<_, _> = all_nodes.iter().map(|n| (n.id, n)).collect();
    for n in &nodes {
        let new = copy[&report.node_ids[&n.id]];
        assert_ne!(new.id, n.id);
        assert!(same_properties(&new.properties, &n.properties));
    }
    for e in &edges {
        let (s, t) = (report.node_ids[&e.source], report.node_ids[&e.target]);
        assert!(all_edges.iter().any(|x| x.source == s && x.target == t && x.edge_type == e.edge_type));
    }
}

#[tokio::test]
async fn imported_data_is_indexed_like_any_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p");
    let (nodes, edges) = fixture();
    graph_with(&nodes, &edges).await.export_package(&path, None).await.unwrap();

    let dst = Graph::in_memory().await.unwrap();
    dst.create_index("Ficha", "codigo", IndexType::Hash).await.unwrap();
    dst.create_unique_index("Ficha", "clave", IndexType::Hash).await.unwrap();
    dst.import_package(&path, OnConflict::Error).await.unwrap();

    let count = |q: &'static str| {
        let dst = &dst;
        async move { dst.execute_nql(q).await.unwrap().rows.len() }
    };
    assert_eq!(count("find n from (n:Ficha) where n.codigo = 7").await, 1);
    assert_eq!(count(r#"find n from (n:Ficha) where n.clave = "k7""#).await, 1);

    // Later writes keep the index right.
    let mut n7 = nodes.iter().find(|n| n.properties.get("codigo") == Some(&V::Int(7))).unwrap().clone();
    n7.properties.insert("codigo".into(), V::Int(70_000));
    dst.add_node(n7.clone()).await.unwrap();
    assert_eq!(count("find n from (n:Ficha) where n.codigo = 7").await, 0);
    assert_eq!(count("find n from (n:Ficha) where n.codigo = 70000").await, 1);
    dst.delete_node(n7.id).await.unwrap();
    assert_eq!(count("find n from (n:Ficha) where n.codigo = 70000").await, 0);

    // The unique index holds for the import: a clash rolls back everything.
    let other = Graph::in_memory().await.unwrap();
    other.create_unique_index("Ficha", "clave", IndexType::Hash).await.unwrap();
    other.add_node(Node::new("Ficha").with_property("clave", V::String("k5".into()))).await.unwrap();
    let r = other.import_package(&path, OnConflict::Error).await;
    assert!(matches!(r, Err(NopalError::UniqueViolation(_))), "{r:?}");
    assert_eq!(other.export_snapshot(None).await.unwrap().0.len(), 1, "nothing imported");
}

#[tokio::test]
async fn a_broken_package_is_refused_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p");
    let (nodes, edges) = fixture();
    graph_with(&nodes, &edges).await.export_package(&path, None).await.unwrap();

    // Each case: a fresh copy of the package, broken one way.
    type Break = fn(&Path);
    let cases: [(&str, Break, &str); 7] = [
        ("garbage manifest", |p| std::fs::write(p.join(MANIFEST_FILE), b"{").unwrap(), "is not a package manifest"),
        ("unknown version", |p| edit_manifest(p, |m| m.package_version = 2), "package version 2"),
        ("unknown profile", |p| edit_manifest(p, |m| m.profile_version = "9".into()), "profile version \"9\""),
        ("wrong row count", |p| edit_manifest(p, |m| m.tables.get_mut("edges").unwrap().rows += 1), "the manifest says"),
        ("altered file", |p| {
            let f = p.join("nodes.parquet");
            let mut bytes = std::fs::read(&f).unwrap();
            bytes.truncate(bytes.len() / 2);
            std::fs::write(f, bytes).unwrap();
        }, "does not match its hash"),
        ("missing table", |p| edit_manifest(p, |m| { m.tables.remove("edge_properties"); }), "no table \"edge_properties\""),
        ("path in file name", |p| edit_manifest(p, |m| m.tables.get_mut("nodes").unwrap().file = "../x.parquet".into()), "not a plain file name"),
    ];
    for (what, break_it, want) in cases {
        let copy = dir.path().join(what.replace(' ', "_"));
        copy_dir(&path, &copy);
        break_it(&copy);
        let dst = Graph::in_memory().await.unwrap();
        let err = dst.import_package(&copy, OnConflict::Error).await.unwrap_err().to_string();
        assert!(err.contains(want), "{what}: want {want:?} in {err}");
        assert_eq!(dst.export_snapshot(None).await.unwrap().0.len(), 0, "{what}: nothing written");
    }

    // A package whose edge points outside it (written with the tables of a
    // graph that holds one: the graph API refuses such an edge since #485,
    // so it goes in through the raw storage primitive, as in a base written
    // by an older version).
    let g = Graph::in_memory().await.unwrap();
    let a = g.add_node(Node::new("P")).await.unwrap();
    g.storage().insert_edges_batch(&[Edge::new(a, uuid::Uuid::now_v7(), "R")]).await.unwrap();
    g.export_package(dir.path().join("colgante"), None).await.unwrap();
    let dst = Graph::in_memory().await.unwrap();
    let err = dst.import_package(dir.path().join("colgante"), OnConflict::Error).await.unwrap_err().to_string();
    assert!(err.contains("is not in the nodes table"), "{err}");
    assert_eq!(dst.export_snapshot(None).await.unwrap().0.len(), 0);
}

#[test]
fn read_package_checks_without_a_graph() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p");
    let (nodes, edges) = fixture();
    rt.block_on(async { graph_with(&nodes, &edges).await.export_package(&path, None).await.unwrap() });
    let (m, n, e) = package::read_package(&path).unwrap();
    assert_eq!((m.tables["nodes"].rows, n.len(), e.len()), (nodes.len(), nodes.len(), edges.len()));
    assert_eq!("skip_identical".parse::<OnConflict>().unwrap(), OnConflict::SkipIdentical);
    assert!("replace".parse::<OnConflict>().is_err());
}

fn edit_manifest(p: &Path, f: impl FnOnce(&mut PackageManifest)) {
    let mut m = manifest(p);
    f(&mut m);
    std::fs::write(p.join(MANIFEST_FILE), serde_json::to_vec(&m).unwrap()).unwrap();
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
    }
}
