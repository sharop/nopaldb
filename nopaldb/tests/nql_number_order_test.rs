// tests/nql_number_order_test.rs
//
// NQL over integers and decimals that the order used to get wrong (#538,
// #539). A `NaN` (it cannot be written in NQL, `0.0 / 0` is an error, but
// it can be stored through the API or an import) is equal only to a `NaN`
// and greater than every number, as in PostgreSQL. An integer past 2^53 is
// compared with a decimal exactly. Each question goes by every path: the
// nodes of one pattern, one hop and several patterns.
//
// The conditions are written `3 = l.valor`, with the literal on the left:
// `l.valor = 3` and `l.valor in [..]` take a lookup by exact type (#540).
//
// Fictional domain: the readings of some sensors, all tied to one station.

use nopaldb::types::{Edge, Node, PropertyValue};
use nopaldb::Graph;

const TWO_53: i64 = 1 << 53;

async fn readings(values: &[(&str, PropertyValue)]) -> Graph {
    let g = Graph::in_memory().await.unwrap();
    let station = g.add_node(Node::new("Estacion")).await.unwrap();
    for (name, v) in values {
        let id = g
            .add_node(
                Node::new("Lectura")
                    .with_property("sensor", PropertyValue::String(name.to_string()))
                    .with_property("valor", v.clone()),
            )
            .await
            .unwrap();
        g.add_edge(Edge::new(id, station, "EN")).await.unwrap();
    }
    g
}

/// The `from` of each path, with one row per reading.
const PATHS: [(&str, &str); 3] = [
    ("nodes", "(l:Lectura)"),
    ("one hop", "(l:Lectura)-[:EN]->(e:Estacion)"),
    ("several patterns", "(l:Lectura), (e:Estacion)"),
];

async fn column(g: &Graph, q: &str) -> Vec<String> {
    let r = g.execute_nql(q).await.unwrap_or_else(|e| panic!("{q}\n{e}"));
    r.rows()
        .iter()
        .map(|row| match row.get(&r.columns[0]) {
            Some(PropertyValue::String(s)) => s.clone(),
            other => format!("{other:?}"),
        })
        .collect()
}

/// The rows of `find a.sensor, b.sensor ...` as `a-b`, sorted.
async fn pairs(g: &Graph, q: &str) -> Vec<String> {
    let r = g.execute_nql(q).await.unwrap_or_else(|e| panic!("{q}\n{e}"));
    let text = |v: Option<&PropertyValue>| match v {
        Some(PropertyValue::String(s)) => s.clone(),
        other => format!("{other:?}"),
    };
    let mut v: Vec<String> = r
        .rows()
        .iter()
        .map(|row| format!("{}-{}", text(row.get("a.sensor")), text(row.get("b.sensor"))))
        .collect();
    v.sort();
    v
}

async fn sorted(g: &Graph, q: &str) -> Vec<String> {
    let mut v = column(g, q).await;
    v.sort();
    v
}

fn nan_and_three() -> Vec<(&'static str, PropertyValue)> {
    vec![
        ("roto", PropertyValue::Float(f64::NAN)),
        ("tres", PropertyValue::Int(3)),
        ("tres_dec", PropertyValue::Float(3.0)),
        ("dos", PropertyValue::Int(2)),
    ]
}

#[tokio::test]
async fn a_nan_is_equal_to_no_number_and_greater_than_all_by_every_path() {
    let g = readings(&nan_and_three()).await;
    for (path, from) in PATHS {
        let q = |w: &str| format!("find l.sensor from {from} where {w}");
        assert_eq!(sorted(&g, &q("3 = l.valor")).await, ["tres", "tres_dec"], "{path}");
        assert_eq!(sorted(&g, &q("3 >= l.valor")).await, ["dos", "tres", "tres_dec"], "{path}");
        assert_eq!(sorted(&g, &q("3 < l.valor")).await, ["roto"], "{path}");
        assert_eq!(sorted(&g, &q("l.valor > 1000000.0")).await, ["roto"], "{path}");
        assert_eq!(sorted(&g, &q("3 <> l.valor")).await, ["dos", "roto"], "{path}");
        let order = format!("find l.sensor from {from} order by l.valor");
        let got = column(&g, &order).await;
        assert_eq!(got.last().map(String::as_str), Some("roto"), "{path}: {got:?}");
        assert_eq!(got.first().map(String::as_str), Some("dos"), "{path}: {got:?}");
        let agg = format!("find min(l.valor), max(l.valor) from {from}");
        let r = g.execute_nql(&agg).await.unwrap();
        let row = &r.rows()[0];
        assert_eq!(row.get("min(l.valor)"), Some(&PropertyValue::Int(2)), "{path}");
        assert!(matches!(row.get("max(l.valor)"), Some(PropertyValue::Float(f)) if f.is_nan()), "{path}");
    }
}

#[tokio::test]
async fn a_join_pairs_a_nan_only_with_a_nan() {
    let mut values = nan_and_three();
    values.push(("roto2", PropertyValue::Float(f64::from_bits(0x7ff8_0000_0000_0001))));
    let g = readings(&values).await;
    for from in [
        "(a:Lectura), (b:Lectura)",
        "(a:Lectura)-[:EN]->(e:Estacion), (b:Lectura)-[:EN]->(e)",
        "(a:Lectura)-[:EN]->(e:Estacion)<-[:EN]-(b:Lectura)",
    ] {
        let q = format!(
            "find a.sensor, b.sensor from {from} where a.valor = b.valor and a.sensor < b.sensor"
        );
        assert_eq!(pairs(&g, &q).await, ["roto-roto2", "tres-tres_dec"], "{from}");
    }
}

#[tokio::test]
async fn an_integer_past_2_53_is_compared_with_a_decimal_exactly_by_every_path() {
    let g = readings(&[
        ("a", PropertyValue::Int(TWO_53 + 1)),
        ("b", PropertyValue::Int(TWO_53)),
        ("c", PropertyValue::Float(TWO_53 as f64)),
        ("d", PropertyValue::Int(i64::MAX)),
        ("e", PropertyValue::Float(9_223_372_036_854_775_808.0)), // 2^63
    ])
    .await;
    for (path, from) in PATHS {
        let q = |w: &str| format!("find l.sensor from {from} where {w}");
        assert_eq!(sorted(&g, &q("9007199254740992.0 = l.valor")).await, ["b", "c"], "{path}");
        assert_eq!(sorted(&g, &q("9007199254740992.0 < l.valor")).await, ["a", "d", "e"], "{path}");
        assert_eq!(sorted(&g, &q("9223372036854775807 < l.valor")).await, ["e"], "{path}");
        let order = format!("find l.sensor from {from} order by l.valor");
        let got = column(&g, &order).await;
        assert!(got == ["b", "c", "a", "d", "e"] || got == ["c", "b", "a", "d", "e"], "{path}: {got:?}");
    }
    let q = "find a.sensor, b.sensor from (a:Lectura), (b:Lectura) where a.valor = b.valor and a.sensor < b.sensor";
    assert_eq!(pairs(&g, q).await, ["b-c"]);
}

/// Until 0.11.19 sorting a mix of integers, decimals and `NaN` could make
/// the standard library's sort panic: the order was not total.
#[tokio::test]
async fn order_by_over_a_mix_with_nan_is_sorted() {
    let mut values = Vec::new();
    for i in 0..60i64 {
        let v = match i % 4 {
            0 => PropertyValue::Float(f64::NAN),
            1 => PropertyValue::Int(i),
            2 => PropertyValue::Float(i as f64 + 0.5),
            _ => PropertyValue::Int(TWO_53 + i),
        };
        values.push((Box::leak(format!("s{i:02}").into_boxed_str()) as &str, v));
    }
    let g = readings(&values).await;
    for (path, from) in PATHS {
        let q = format!("find l.valor from {from} order by l.valor");
        let r = g.execute_nql(&q).await.unwrap_or_else(|e| panic!("{path}: {e}"));
        let got: Vec<PropertyValue> = r.rows().iter().map(|row| row.get("l.valor").cloned().unwrap()).collect();
        assert_eq!(got.len(), 60, "{path}");
        for w in got.windows(2) {
            assert!(w[0] <= w[1], "{path}: {:?}", w);
        }
        assert!(got[45..].iter().all(|v| matches!(v, PropertyValue::Float(f) if f.is_nan())), "{path}");
    }
}
