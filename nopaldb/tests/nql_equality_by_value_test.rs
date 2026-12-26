// tests/nql_equality_by_value_test.rs
//
// Every way of saying "this property equals this value" means NQL's `=`
// (#540): numbers by value (`3` is `3.0`, `0` is `-0.0`), lists element by
// element, text as written (`"3"` is not `3`). Until 0.11.19 `where x = 3`,
// `where x in [3]`, the inline map `{x: 3}` (nodes and edges, reads and
// writes, `exists`), the search universe and the hash index compared by
// type: the answer depended on the data (`x = 3` lost the nodes with `3.0`
// only if some node had `3`) and on the index (a btree index compared by
// value).
//
// The oracle is brute force in Rust with its own equality (`same`), not
// another spelling of the query nor the engine's `PropertyValue::same_value`.
//
// Fictional domain: sensor readings, each tied to its own station by an
// edge. The reading's `valor`, the station's `zona` and the edge's `peso`
// hold the same value.

use std::collections::HashMap;

use nopaldb::types::{Edge, Node, PropertyValue};
use nopaldb::Graph;

const TWO_53: i64 = 1 << 53;

fn int(i: i64) -> PropertyValue {
    PropertyValue::Int(i)
}

fn float(f: f64) -> PropertyValue {
    PropertyValue::Float(f)
}

fn text(s: &str) -> PropertyValue {
    PropertyValue::String(s.into())
}

/// `(sensor, valor)`. Integers next to their decimal twins, both zeros, the
/// edge of 2^53, a fraction, text that looks like a number, two lists that
/// are equal by value and a `NaN`.
fn values() -> Vec<(&'static str, PropertyValue)> {
    vec![
        ("i3", int(3)),
        ("f3", float(3.0)),
        ("f3.5", float(3.5)),
        ("i0", int(0)),
        ("f0", float(0.0)),
        ("neg0", float(-0.0)),
        ("big", int(TWO_53)),
        ("big1", int(TWO_53 + 1)),
        ("bigf", float(TWO_53 as f64)),
        ("txt3", text("3")),
        ("l12", PropertyValue::List(vec![int(1), int(2)])),
        ("lf12", PropertyValue::List(vec![float(1.0), float(2.0)])),
        ("nan", float(f64::NAN)),
    ]
}

/// The literals asked for, as NQL writes them, with their value.
fn literals() -> Vec<(&'static str, PropertyValue)> {
    vec![
        ("3", int(3)),
        ("3.0", float(3.0)),
        ("3.5", float(3.5)),
        ("0", int(0)),
        ("0.0", float(0.0)),
        ("9007199254740992", int(TWO_53)),
        ("9007199254740993", int(TWO_53 + 1)),
        ("9007199254740992.0", float(TWO_53 as f64)),
        ("'3'", text("3")),
        ("[1, 2]", PropertyValue::List(vec![int(1), int(2)])),
        ("[1.0, 2.0]", PropertyValue::List(vec![float(1.0), float(2.0)])),
    ]
}

#[derive(Clone, Copy, Debug)]
enum IndexKind {
    None,
    Hash,
    BTree,
}

async fn stations(data: &[(&'static str, PropertyValue)], index: IndexKind) -> Graph {
    let g = Graph::in_memory().await.unwrap();
    let spec = match index {
        IndexKind::None => None,
        IndexKind::Hash => Some(""),
        IndexKind::BTree => Some(" type btree"),
    };
    if let Some(ty) = spec {
        g.execute_nql(&format!("create index on Lectura(valor){ty}")).await.unwrap();
        g.execute_nql(&format!("create index on Estacion(zona){ty}")).await.unwrap();
    }
    g.add_node(Node::new("Clave")).await.unwrap();
    for (name, v) in data {
        let l = g
            .add_node(Node::new("Lectura").with_property("sensor", text(name)).with_property("valor", v.clone()))
            .await
            .unwrap();
        let e = g.add_node(Node::new("Estacion").with_property("zona", v.clone())).await.unwrap();
        g.add_edge(Edge::new(l, e, "EN").with_property("peso", v.clone())).await.unwrap();
    }
    g
}

async fn sensors(g: &Graph, q: &str) -> Vec<String> {
    let r = g.execute_nql(q).await.unwrap_or_else(|e| panic!("{q}\n{e}"));
    let mut out: Vec<String> = r
        .rows()
        .iter()
        .map(|row| match row.get(&r.columns[0]) {
            Some(PropertyValue::String(s)) => s.clone(),
            other => format!("{other:?}"),
        })
        .collect();
    out.sort();
    out
}

/// Equality by value, written out: an integer and a decimal are equal when
/// the decimal is a whole number in the range of `i64` with that value.
fn same(a: &PropertyValue, b: &PropertyValue) -> bool {
    use PropertyValue::{Float, Int, List};
    let int_float = |i: i64, f: f64| f.fract() == 0.0 && (-(2f64.powi(63))..2f64.powi(63)).contains(&f) && f as i64 == i;
    match (a, b) {
        (Int(x), Int(y)) => x == y,
        (Float(x), Float(y)) => x == y || (x.is_nan() && y.is_nan()),
        (Int(i), Float(f)) | (Float(f), Int(i)) => int_float(*i, *f),
        (List(x), List(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| same(p, q)),
        _ => a == b,
    }
}

fn expected(data: &[(&'static str, PropertyValue)], literal: &PropertyValue) -> Vec<String> {
    let mut out: Vec<String> = data.iter().filter(|(_, v)| same(v, literal)).map(|(n, _)| n.to_string()).collect();
    out.sort();
    out
}

/// Every spelling of the equality, by every path, against brute force.
async fn check(data: &[(&'static str, PropertyValue)], index: IndexKind) {
    let g = stations(data, index).await;
    for (lit, value) in literals() {
        let want = expected(data, &value);
        let mut forms = vec![
            format!("find l.sensor from (l:Lectura) where l.valor = {lit}"),
            format!("find l.sensor from (l:Lectura) where {lit} = l.valor"),
            format!("find l.sensor from (l:Lectura {{valor: {lit}}})"),
            format!("find l.sensor from (l:Lectura {{valor: {lit}}})-[:EN]->(e:Estacion)"),
            format!("find l.sensor from (l:Lectura)-[:EN]->(e:Estacion {{zona: {lit}}})"),
            format!("find l.sensor from (l:Lectura)-[:EN {{peso: {lit}}}]->(e:Estacion)"),
            format!("find l.sensor from (l:Lectura)-[:EN]->(e:Estacion) where e.zona = {lit}"),
            format!("find l.sensor from (l:Lectura {{valor: {lit}}}), (k:Clave)"),
            format!("find l.sensor from (l:Lectura), (k:Clave) where l.valor = {lit}"),
            format!("find l.sensor from (l:Lectura) where exists((l)-[:EN]->(:Estacion {{zona: {lit}}}))"),
            format!("find l.sensor from (l:Lectura) where exists((l)-[:EN {{peso: {lit}}}]->(:Estacion))"),
            format!("find l.sensor from (l:Lectura)-[:EN]->{{1,1}}(e:Estacion {{zona: {lit}}})"),
            format!("find l.sensor from (l:Lectura)-[:EN {{peso: {lit}}}]->{{1,1}}(e:Estacion)"),
            format!("find l.sensor from (l:Lectura {{valor: {lit}}})-[:EN]->(e:Estacion)<-[:EN]-(o:Lectura)"),
            format!("find l.sensor from (l:Lectura)-[:EN {{peso: {lit}}}]->(e:Estacion)<-[:EN]-(o:Lectura)"),
        ];
        // `in` takes scalars.
        if !lit.starts_with('[') {
            forms.push(format!("find l.sensor from (l:Lectura) where l.valor in [{lit}]"));
            forms.push(format!("find l.sensor from (l:Lectura) where l.valor in [{lit}, 'ninguno']"));
        }
        for q in forms {
            assert_eq!(sensors(&g, &q).await, want, "{index:?}: {q}");
        }
    }
    // `in` with two values that are equal by value gives each node once.
    let q = "find l.sensor from (l:Lectura) where l.valor in [3, 3.0, 0, -0.0]";
    let mut want: Vec<String> = expected(data, &int(3)).into_iter().chain(expected(data, &int(0))).collect();
    want.sort();
    assert_eq!(sensors(&g, q).await, want, "{index:?}: {q}");
}

#[tokio::test]
async fn every_spelling_of_equality_compares_by_value() {
    for index in [IndexKind::None, IndexKind::Hash, IndexKind::BTree] {
        check(&values(), index).await;
    }
}

/// Without the integers, `x = 3` used to fall back to the scan and find
/// `3.0` (the typed lookup found nothing); with them it lost it. Both give
/// the same now.
#[tokio::test]
async fn the_answer_does_not_depend_on_which_twins_exist() {
    let floats_only: Vec<_> = values().into_iter().filter(|(_, v)| !matches!(v, PropertyValue::Int(_))).collect();
    let ints_only: Vec<_> = values().into_iter().filter(|(_, v)| !matches!(v, PropertyValue::Float(_))).collect();
    for index in [IndexKind::None, IndexKind::Hash, IndexKind::BTree] {
        check(&floats_only, index).await;
        check(&ints_only, index).await;
    }
}

/// `update` and `delete` with an inline map match by value too: the same
/// pattern means the same in reads and writes.
#[tokio::test]
async fn writes_with_an_inline_map_match_by_value() {
    for index in [IndexKind::None, IndexKind::Hash, IndexKind::BTree] {
        let g = stations(&values(), index).await;
        g.execute_nql("update (l:Lectura {valor: 3}) set l.marca = 1").await.unwrap();
        assert_eq!(sensors(&g, "find l.sensor from (l:Lectura) where l.marca = 1").await, ["f3", "i3"], "{index:?}");
        g.execute_nql("delete (l:Lectura {valor: 0.0})").await.unwrap();
        let left = sensors(&g, "find l.sensor from (l:Lectura)").await;
        assert!(!left.iter().any(|s| ["i0", "f0", "neg0"].contains(&s.as_str())), "{index:?}: {left:?}");
        assert_eq!(left.len(), values().len() - 3, "{index:?}: {left:?}");
    }
}

/// A unique index holds one value per node by value: `3.0` next to `3` is a
/// duplicate, and `upsert` with the key `3` finds the node with `3.0`.
#[tokio::test]
async fn a_unique_index_and_upsert_go_by_value() {
    for ty in ["", " type btree"] {
        let g = Graph::in_memory().await.unwrap();
        g.execute_nql(&format!("create unique index on Lectura(valor){ty}")).await.unwrap();
        let held = g
            .add_node(Node::new("Lectura").with_property("sensor", text("f3")).with_property("valor", float(3.0)))
            .await
            .unwrap();
        let dup = g.add_node(Node::new("Lectura").with_property("valor", int(3))).await;
        assert!(dup.is_err(), "{ty}: 3 next to 3.0 is a duplicate");
        g.add_node(Node::new("Lectura").with_property("valor", float(3.5))).await.unwrap();
        // Every NaN is one value (#538), whatever its bits; `0` is `-0.0`.
        g.add_node(Node::new("Lectura").with_property("valor", float(f64::NAN))).await.unwrap();
        let other_nan = float(f64::from_bits(0x7ff8_0000_0000_0001));
        assert!(g.add_node(Node::new("Lectura").with_property("valor", other_nan)).await.is_err(), "{ty}: NaN");
        g.add_node(Node::new("Lectura").with_property("valor", float(-0.0))).await.unwrap();
        assert!(g.add_node(Node::new("Lectura").with_property("valor", int(0))).await.is_err(), "{ty}: 0");

        // NQL `upsert`: found by value, nothing else changes, nothing written.
        let r = g.execute_nql("upsert (l:Lectura {valor: 3})").await.unwrap();
        let summary = format!("{:?}", r.rows());
        assert!(summary.contains("1 nodes unchanged"), "{ty}: {summary}");
        assert_eq!(sensors(&g, "find l.sensor from (l:Lectura) where l.valor = 3").await, ["f3"], "{ty}");
        let r = g.execute_nql("upsert (l:Lectura {valor: 3}) set l.marca = 1").await.unwrap();
        assert!(format!("{:?}", r.rows()).contains("1 nodes updated"), "{ty}");
        let n = g.get_node(held).await.unwrap();
        assert_eq!(n.properties.get("marca"), Some(&int(1)), "{ty}");

        // The Rust API: `upsert_node` by key `3` updates the node with `3.0`.
        let mut props = HashMap::new();
        props.insert("valor".to_string(), int(3));
        props.insert("sensor".to_string(), text("nuevo"));
        let (_, id) = g
            .upsert_node(nopaldb::UpsertRequest {
                label: "Lectura".into(),
                key: "valor".into(),
                props,
                embedding: None,
                links: Vec::new(),
            })
            .await
            .unwrap();
        assert_eq!(id, held, "{ty}");
        assert_eq!(g.get_nodes_by_label("Lectura").await.unwrap().len(), 4, "{ty}");
    }

    // A unique index cannot be created over 3 and 3.0.
    let g = Graph::in_memory().await.unwrap();
    g.add_node(Node::new("Lectura").with_property("valor", int(3))).await.unwrap();
    g.add_node(Node::new("Lectura").with_property("valor", float(3.0))).await.unwrap();
    assert!(g.execute_nql("create unique index on Lectura(valor)").await.is_err());
}
