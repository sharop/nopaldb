//! The typed `graph-exchange` profile (`arrow_export::exchange`): what
//! `encode`/`export` write is what `decode` reads back, value for value.
#![cfg(feature = "analytics")]

use std::collections::HashMap;
use std::sync::Arc;

use arrow::array::{Array, StringArray};
use arrow::record_batch::RecordBatch;
use nopaldb::arrow_export::exchange::{self, GraphExchange, PROFILE_VERSION_KEY};
use nopaldb::types::{Edge, Node, NodeKind, PropertyValue as V};
use nopaldb::Graph;

fn assert_same(got: (Vec<Node>, Vec<Edge>), want_nodes: &[Node], want_edges: &[Edge]) {
    let (nodes, edges) = got;
    let by_id: HashMap<_, _> = want_nodes.iter().map(|n| (n.id, n)).collect();
    assert_eq!(nodes.len(), want_nodes.len());
    for n in &nodes {
        let w = by_id[&n.id];
        assert_eq!((&n.label, &n.kind), (&w.label, &w.kind), "node {}", n.id);
        assert_same_properties(&n.properties, &w.properties, &n.id.to_string());
    }
    let by_id: HashMap<_, _> = want_edges.iter().map(|e| (e.id, e)).collect();
    assert_eq!(edges.len(), want_edges.len());
    for e in &edges {
        let w = by_id[&e.id];
        assert_eq!((e.source, e.target, &e.edge_type), (w.source, w.target, &w.edge_type));
        assert_same_properties(&e.properties, &w.properties, &e.id.to_string());
    }
}

/// `==` on `PropertyValue` says NaN != NaN and -0.0 == 0.0; compare floats by bits.
fn assert_same_properties(got: &HashMap<String, V>, want: &HashMap<String, V>, owner: &str) {
    assert_eq!(got.len(), want.len(), "{owner}: {got:?} vs {want:?}");
    for (k, w) in want {
        let g = got.get(k).unwrap_or_else(|| panic!("{owner}: {k} missing"));
        assert!(same_value(g, w), "{owner}.{k}: {g:?} vs {w:?}");
    }
}

fn same_value(a: &V, b: &V) -> bool {
    match (a, b) {
        (V::Float(x), V::Float(y)) => x.to_bits() == y.to_bits(),
        (V::List(x), V::List(y)) => x.len() == y.len() && x.iter().zip(y).all(|(a, b)| same_value(a, b)),
        (V::Object(x), V::Object(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|((ka, a), (kb, b))| ka == kb && same_value(a, b))
        }
        _ => a == b,
    }
}

fn every_value() -> Vec<(&'static str, V)> {
    vec![
        ("nulo", V::Null),
        ("si", V::Bool(true)),
        ("entero", V::Int(i64::MIN)),
        ("real", V::Float(0.1)),
        ("nan", V::Float(f64::NAN)),
        ("inf", V::Float(f64::NEG_INFINITY)),
        ("cero_neg", V::Float(-0.0)),
        ("texto", V::String("Ñandú \"x\"".into())),
        ("vacio", V::String(String::new())),
        ("bytes", V::Bytes(vec![0, 255, 7])),
        ("lista", V::List(vec![
            V::Int(3),
            V::Float(3.0),
            V::String("3".into()),
            V::Null,
            V::Float(f64::INFINITY),
            V::Bytes(vec![1]),
            V::List(vec![]),
        ])),
        // Key order and the repeated key are part of the value.
        ("objeto", V::Object(vec![
            ("z".into(), V::Int(1)),
            ("a".into(), V::Float(f64::NAN)),
            ("z".into(), V::Object(vec![("t".into(), V::String("int".into()))])),
        ])),
    ]
}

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
    for (k, v) in every_value() {
        nodes[0].properties.insert(k.to_string(), v);
    }
    // Same key, a different type on each node.
    nodes[1].properties.insert("mixta".into(), V::Int(1));
    nodes[2].properties.insert("mixta".into(), V::String("uno".into()));
    nodes[3].properties.insert("mixta".into(), V::Null);
    nodes.push(Node::new("Aislado")); // no edges, no properties

    let (a, b) = (nodes[0].id, nodes[1].id);
    let mut lazo = Edge::new(a, a, "MISMA");
    for (k, v) in every_value() {
        lazo.properties.insert(k.to_string(), v);
    }
    let edges = vec![
        lazo,
        Edge::new(a, b, "JUNTO_A"),
        Edge::new(a, b, "JUNTO_A"), // parallel
        Edge::new(b, a, "JUNTO_A"),
    ];
    (nodes, edges)
}

#[test]
fn encode_then_decode_gives_back_every_node_edge_and_value() {
    let (nodes, edges) = fixture();
    let x = exchange::encode(&nodes, &edges).unwrap();
    assert_same(exchange::decode(&x).unwrap(), &nodes, &edges);
}

#[test]
fn missing_and_null_are_different_rows() {
    let (nodes, edges) = fixture();
    let x = exchange::encode(&nodes, &edges).unwrap();
    let owners = col(&x.node_properties, "owner_id");
    let keys = col(&x.node_properties, "key");
    let types = col(&x.node_properties, "type");
    let rows: Vec<_> = (0..owners.len())
        .filter(|&i| keys[i] == "mixta")
        .map(|i| (owners[i].clone(), types[i].clone()))
        .collect();
    // Three nodes have "mixta" (int, string, null); the rest have no row.
    let mut got: Vec<&str> = rows.iter().map(|(_, t)| t.as_str()).collect();
    got.sort();
    assert_eq!(got, ["int", "null", "string"]);
}

#[test]
fn schema_and_rows_do_not_depend_on_input_order() {
    let (nodes, edges) = fixture();
    let a = exchange::encode(&nodes, &edges).unwrap();
    let mut rn = nodes.clone();
    rn.reverse();
    let mut re = edges.clone();
    re.reverse();
    let b = exchange::encode(&rn, &re).unwrap();
    for ((name, x), (_, y)) in a.tables().into_iter().zip(b.tables()) {
        assert_eq!(x, y, "table {name}");
    }
    // An empty graph has the same four schemas.
    let empty = exchange::encode(&[], &[]).unwrap();
    for ((name, x), (_, y)) in a.tables().into_iter().zip(empty.tables()) {
        assert_eq!(x.schema(), y.schema(), "table {name}");
        assert_eq!(y.num_rows(), 0);
    }
    assert_same(exchange::decode(&empty).unwrap(), &[], &[]);
}

#[test]
fn rows_are_sorted_by_id() {
    let (nodes, edges) = fixture();
    let x = exchange::encode(&nodes, &edges).unwrap();
    for (table, column) in [(&x.nodes, "id"), (&x.edges, "id"), (&x.node_properties, "owner_id")] {
        let ids = col(table, column);
        let mut sorted = ids.clone();
        sorted.sort();
        assert_eq!(ids, sorted, "{column}");
    }
}

#[test]
fn decode_rejects_another_version_and_broken_tables() {
    let (nodes, edges) = fixture();
    let x = exchange::encode(&nodes, &edges).unwrap();

    let mut other = x.clone();
    other.edges = with_metadata(&x.edges, PROFILE_VERSION_KEY, "2");
    let err = exchange::decode(&other).unwrap_err().to_string();
    assert!(err.contains("edges") && err.contains("\"2\""), "{err}");

    // An edge whose endpoint is not exported.
    let only_first = exchange::encode(&nodes[..1], &edges).unwrap();
    let err = exchange::decode(&only_first).unwrap_err().to_string();
    assert!(err.contains("is not in the nodes table"), "{err}");

    // A repeated node.
    let twice = exchange::encode(&[nodes[0].clone(), nodes[0].clone()], &[]).unwrap();
    let err = exchange::decode(&twice).unwrap_err().to_string();
    assert!(err.contains("appears twice"), "{err}");

    // Plain (untagged) JSON in `nested` is not read as a value.
    let mut plain = x.clone();
    plain.node_properties = replace_text(&x.node_properties, "nested", r#"[1,2]"#);
    let err = exchange::decode(&plain).unwrap_err().to_string();
    assert!(err.contains("nested value"), "{err}");
}

#[tokio::test]
async fn export_reads_the_graph_and_scopes_by_label() {
    let g = Graph::in_memory().await.unwrap();
    let (nodes, edges) = fixture();
    for n in &nodes {
        g.add_node(n.clone()).await.unwrap();
    }
    for e in &edges {
        g.add_edge(e.clone()).await.unwrap();
    }
    let all = exchange::export(&g, None).await.unwrap();
    assert_same(exchange::decode(&all).unwrap(), &nodes, &edges);

    // With a label: its nodes, and only the edges with both ends among them.
    let other = g.add_node(Node::new("Plaga")).await.unwrap();
    g.add_edge(Edge::new(other, nodes[0].id, "ATACA")).await.unwrap();
    let scoped = exchange::export(&g, Some("Planta")).await.unwrap();
    let planta: Vec<Node> = nodes.iter().filter(|n| n.label == "Planta").cloned().collect();
    assert_same(exchange::decode(&scoped).unwrap(), &planta, &edges);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_export_during_writes_is_always_a_coherent_graph() {
    let g = Arc::new(Graph::in_memory().await.unwrap());
    let writer = {
        let g = Arc::clone(&g);
        tokio::spawn(async move {
            for i in 0..200 {
                let a = g.add_node(Node::new("P").with_property("i", V::Int(i))).await.unwrap();
                let b = g.add_node(Node::new("P")).await.unwrap();
                g.add_edge(Edge::new(a, b, "R")).await.unwrap();
            }
        })
    };
    // decode checks that every endpoint and property owner is exported.
    let mut halfway = 0;
    while !writer.is_finished() {
        let x = exchange::export(&g, None).await.unwrap();
        let (nodes, edges) = exchange::decode(&x).unwrap();
        // Each pair of nodes is written before its edge, never after.
        assert!(nodes.len() >= edges.len() * 2, "{} nodes, {} edges", nodes.len(), edges.len());
        halfway += usize::from(!nodes.is_empty() && nodes.len() < 400);
        tokio::task::yield_now().await;
    }
    writer.await.unwrap();
    assert!(halfway > 0, "no export ran while the writer was writing");
}

#[test]
fn the_tables_survive_parquet() {
    let dir = tempfile::tempdir().unwrap();
    let (nodes, edges) = fixture();
    for x in [exchange::encode(&nodes, &edges).unwrap(), exchange::encode(&[], &[]).unwrap()] {
        let read: Vec<RecordBatch> = x
            .tables()
            .into_iter()
            .map(|(name, table)| {
                let path = dir.path().join(format!("{name}.parquet"));
                nopaldb::arrow_export::write_parquet(table, &path).unwrap();
                nopaldb::arrow_export::read_parquet(&path).unwrap()
            })
            .collect();
        for ((name, table), back) in x.tables().into_iter().zip(&read) {
            assert_eq!(table.schema().metadata(), back.schema().metadata(), "{name}");
        }
        let back = exchange::GraphExchange {
            nodes: read[0].clone(),
            edges: read[1].clone(),
            node_properties: read[2].clone(),
            edge_properties: read[3].clone(),
        };
        let (want_nodes, want_edges) = exchange::decode(&x).unwrap();
        assert_same(exchange::decode(&back).unwrap(), &want_nodes, &want_edges);
    }
}

#[test]
fn decode_names_each_kind_of_bad_row() {
    let (nodes, edges) = fixture();
    let x = exchange::encode(&nodes, &edges).unwrap();
    let cases: Vec<(GraphExchange, &str)> = vec![
        ({ let mut y = x.clone(); y.nodes = replace_text(&x.nodes, "kind", "Planta"); y }, "unknown kind"),
        ({ let mut y = x.clone(); y.nodes = replace_text(&x.nodes, "id", "no-es-uuid"); y }, "is not a UUID"),
        ({ let mut y = x.clone(); y.node_properties = replace_text(&x.node_properties, "type", "int"); y }, "but column"),
        ({ let mut y = x.clone(); y.node_properties = replace_text(&x.node_properties, "type", "fecha"); y }, "unknown type"),
        ({ let mut y = x.clone(); y.nodes = with_metadata(&x.nodes, "nopaldb.profile", "otro"); y }, "profile"),
    ];
    for (y, want) in cases {
        let err = exchange::decode(&y).unwrap_err().to_string();
        assert!(err.contains(want), "want {want:?}: {err}");
    }
}

fn col(table: &RecordBatch, name: &str) -> Vec<String> {
    let a = table.column_by_name(name).unwrap().as_any().downcast_ref::<StringArray>().unwrap();
    (0..a.len()).map(|i| a.value(i).to_string()).collect()
}

fn with_metadata(table: &RecordBatch, key: &str, value: &str) -> RecordBatch {
    let mut meta = table.schema().metadata().clone();
    meta.insert(key.to_string(), value.to_string());
    let schema = Arc::new(table.schema().as_ref().clone().with_metadata(meta));
    RecordBatch::try_new(schema, table.columns().to_vec()).unwrap()
}

/// `table` with every non-null cell of the Utf8 column `name` set to `text`.
fn replace_text(table: &RecordBatch, name: &str, text: &str) -> RecordBatch {
    let i = table.schema().index_of(name).unwrap();
    let old = table.column(i).as_any().downcast_ref::<StringArray>().unwrap();
    let new: StringArray = (0..old.len()).map(|r| (!old.is_null(r)).then_some(text)).collect();
    let mut columns = table.columns().to_vec();
    columns[i] = Arc::new(new);
    RecordBatch::try_new(table.schema(), columns).unwrap()
}

/// A base written by an older version can hold an edge to a node that does
/// not exist (the bulk path did not check endpoints before #485; here it
/// goes in through the raw storage primitive). The export writes the
/// graph as it is (dropping the edge would lose data silently) and `decode`
/// refuses it, naming the edge.
#[tokio::test]
async fn an_edge_to_a_missing_node_is_exported_and_refused_by_decode() {
    let g = Graph::in_memory().await.unwrap();
    let a = g.add_node(Node::new("P")).await.unwrap();
    let ghost = uuid::Uuid::now_v7();
    let [edge] = g.storage().insert_edges_batch(&[Edge::new(a, ghost, "R")]).await.unwrap()[..] else {
        panic!("one edge")
    };
    let x = exchange::export(&g, None).await.unwrap();
    assert_eq!(col(&x.edges, "id"), [edge.to_string()]);
    let err = exchange::decode(&x).unwrap_err().to_string();
    assert!(err.contains(&ghost.to_string()) && err.contains(&edge.to_string()), "{err}");
}
