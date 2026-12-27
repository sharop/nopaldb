// tests/nql_equality_by_value_search_test.rs
//
// A vector search narrowed by an equality keeps NQL's `=` (#540): the
// predicate goes into the search universe (`NodeFilter`, built from the
// property index of the storage, which keeps the type) and must find `3.0`
// for `3`. Until 0.11.19 it compared by type, also written `3 = l.valor`,
// and the final `where` could not bring the lost rows back.
//
// Fictional domain: sensor readings with a two-dimensional embedding.

use nopaldb::types::{Node, PropertyValue};
use nopaldb::Graph;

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

#[tokio::test]
async fn a_search_narrowed_by_equality_compares_by_value() {
    let g = Graph::in_memory().await.unwrap();
    let readings = [
        ("i3", PropertyValue::Int(3), [1.0f32, 0.0]),
        ("f3", PropertyValue::Float(3.0), [0.9, 0.1]),
        ("i5", PropertyValue::Int(5), [0.8, 0.2]),
        ("f0", PropertyValue::Float(-0.0), [0.7, 0.3]),
        ("txt", PropertyValue::String("3".into()), [0.6, 0.4]),
    ];
    for (name, v, e) in readings {
        let id = g
            .add_node(Node::new("Lectura").with_property("sensor", PropertyValue::String(name.into())).with_property("valor", v))
            .await
            .unwrap();
        g.add_node_embedding(id, e.to_vec(), "m").await.unwrap();
    }
    let search = r#"similar_to(l, vector = [1.0, 0.0], model = "m", k = 5)"#;
    for (cond, want) in [
        ("l.valor = 3", vec!["f3", "i3"]),
        ("3 = l.valor", vec!["f3", "i3"]),
        ("l.valor = 3.0", vec!["f3", "i3"]),
        ("l.valor in [3, 0]", vec!["f0", "f3", "i3"]),
        ("l.valor = 0", vec!["f0"]),
        ("l.valor = '3'", vec!["txt"]),
    ] {
        let q = format!("find l.sensor from (l:Lectura) where {search} and {cond}");
        assert_eq!(sensors(&g, &q).await, want, "{q}");
    }
    let q = format!("find l.sensor from (l:Lectura {{valor: 3}}) where {search}");
    assert_eq!(sensors(&g, &q).await, ["f3", "i3"], "{q}");
}
