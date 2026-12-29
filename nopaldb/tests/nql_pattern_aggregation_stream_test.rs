// tests/nql_pattern_aggregation_stream_test.rs
//
// Un patrón de varios saltos que agrega no guarda sus caminos: cada camino
// completo se suma a su grupo mientras se expande (un acumulador por
// agregación). Las filas, su orden y los errores tienen que ser los de
// guardar los caminos y agregar después.
//
// Tres referencias:
// - los grupos y sus agregaciones, calculados aquí a partir de los caminos
//   enumerados en Rust con la lista de aristas, sin pasar por el motor;
// - la misma consulta con el último salto cuantificado `{1,1}`, que guarda
//   los caminos (sin lazos, los dos dan los mismos caminos en el mismo
//   orden), comparada fila por fila;
// - casos de error escritos a mano: una agregación que solo lee el `having`
//   y que su cortocircuito no alcanza no falla.
//
// Dominio ficticio: piezas de un taller unidas por `R` y `T`.

use std::collections::{HashMap, HashSet};

use nopaldb::types::{Edge, Node, NodeId, PropertyValue as V};
use nopaldb::{Graph, NqlResult};

/// Valores de `x`: enteros, un decimal entero, NaN, un texto y ausente.
fn x_value(i: usize) -> Option<V> {
    match i % 8 {
        0 => Some(V::Int(0)),
        1 => Some(V::Int(1)),
        2 => Some(V::Int(2)),
        3 => Some(V::Float(2.0)),
        4 => Some(V::Float(f64::NAN)),
        5 => Some(V::String("t".into())),
        6 => None,
        _ => Some(V::Int(-1)),
    }
}

struct Built {
    graph: Graph,
    ids: Vec<NodeId>,
    k: Vec<i64>,
    x: Vec<Option<V>>,
    /// (origen, destino, tipo) en orden de inserción.
    edges: Vec<(usize, usize, &'static str)>,
}

#[derive(Clone, Copy)]
enum Dir {
    Out,
    In,
    /// Salientes y después entrantes, como lee el motor: un lazo cuenta dos veces.
    Both,
}

impl Built {
    fn step(&self, n: usize, dir: Dir, types: &[&str]) -> Vec<usize> {
        let ok = |t: &str| types.is_empty() || types.contains(&t);
        let out = self.edges.iter().filter(|e| e.0 == n && ok(e.2)).map(|e| e.1);
        let inc = self.edges.iter().filter(|e| e.1 == n && ok(e.2)).map(|e| e.0);
        match dir {
            Dir::Out => out.collect(),
            Dir::In => inc.collect(),
            Dir::Both => out.chain(inc).collect(),
        }
    }

    /// Los caminos de dos saltos fijos, como (a, b, c), sin pasar por el motor.
    fn paths(&self, first: (Dir, &[&str]), second: (Dir, &[&str])) -> Vec<(usize, usize, usize)> {
        let mut out = Vec::new();
        for a in 0..self.ids.len() {
            for b in self.step(a, first.0, first.1) {
                for c in self.step(b, second.0, second.1) {
                    out.push((a, b, c));
                }
            }
        }
        out
    }
}

fn lcg(seed: u64) -> impl FnMut(usize) -> usize {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    move |m| {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((state >> 33) as usize) % m
    }
}

async fn build(seed: u64, loops: bool) -> Built {
    let mut next = lcg(seed);
    let graph = Graph::in_memory().await.unwrap();
    let nodes = 6 + next(3);
    let (mut ids, mut k, mut x, mut edges) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for i in 0..nodes {
        let key = (i % 3) as i64;
        let mut n = Node::new("Pieza").with_property("k", V::Int(key));
        let value = x_value(next(8));
        if let Some(v) = &value {
            n = n.with_property("x", v.clone());
        }
        ids.push(graph.add_node(n).await.unwrap());
        k.push(key);
        x.push(value);
    }
    while edges.len() < 14 {
        let (a, b) = (next(nodes), next(nodes));
        if a == b && !loops {
            continue;
        }
        let ty = if next(4) == 0 { "T" } else { "R" };
        graph.add_edge(Edge::new(ids[a], ids[b], ty)).await.unwrap();
        edges.push((a, b, ty));
    }
    Built { graph, ids, k, x, edges }
}

/// Un valor escrito para comparar: NaN es igual a NaN.
fn show(v: Option<&V>) -> String {
    match v {
        None => "None".into(),
        Some(v) => format!("{v:?}"),
    }
}

fn rows_of(r: &nopaldb::query::nql::QueryResult) -> Vec<Vec<String>> {
    r.rows().iter().map(|row| r.columns.iter().map(|c| show(row.get(c))).collect()).collect()
}

/// Un salto: dirección y tipos (vacío, cualquiera).
type Hop = (Dir, &'static [&'static str]);

/// `from` de dos saltos y cómo se enumeran sus caminos.
const CHAINS: [(&str, Hop, Hop); 4] = [
    ("(a:Pieza)-[:R]->(b:Pieza)-[:R]->(c:Pieza)", (Dir::Out, &["R"]), (Dir::Out, &["R"])),
    ("(a:Pieza)<-[:R]-(b:Pieza)-[]->(c:Pieza)", (Dir::In, &["R"]), (Dir::Out, &[])),
    ("(a:Pieza)-[:R]-(b:Pieza)-[:T]-(c:Pieza)", (Dir::Both, &["R"]), (Dir::Both, &["T"])),
    ("(a:Pieza)-[]->(b:Pieza)<-[:T|R]-(c:Pieza)", (Dir::Out, &[]), (Dir::In, &["T", "R"])),
];

const AGGREGATES: &str =
    "count(*), count(c.x), sum(c.x), avg(c.x), min(c.x), max(c.x), count(distinct c.x), count(distinct b.k)";

/// Las agregaciones de `AGGREGATES` sobre los caminos de un grupo, a la
/// manera de SQL: `count(x)` los valores presentes, `sum`/`avg` los números,
/// `min`/`max` en el orden de `order by`, `count(distinct x)` los distintos.
fn expected_group(g: &Built, paths: &[(usize, usize, usize)]) -> Vec<String> {
    let xs: Vec<&V> = paths.iter().filter_map(|&(_, _, c)| g.x[c].as_ref()).collect();
    let numbers: Vec<f64> = xs
        .iter()
        .filter_map(|v| match v {
            V::Int(i) => Some(*i as f64),
            V::Float(f) => Some(*f),
            _ => None,
        })
        .collect();
    let total: f64 = numbers.iter().sum();
    let avg = if numbers.is_empty() { V::Null } else { V::Float(total / numbers.len() as f64) };
    let min = xs.iter().copied().reduce(|a, b| if b < a { b } else { a }).cloned().unwrap_or(V::Null);
    let max = xs.iter().copied().reduce(|a, b| if b > a { b } else { a }).cloned().unwrap_or(V::Null);
    let distinct_x: HashSet<&V> = xs.iter().copied().collect();
    let distinct_bk: HashSet<i64> = paths.iter().map(|&(_, b, _)| g.k[b]).collect();
    [
        V::Int(paths.len() as i64),
        V::Int(xs.len() as i64),
        V::Float(total),
        avg,
        min,
        max,
        V::Int(distinct_x.len() as i64),
        V::Int(distinct_bk.len() as i64),
    ]
    .iter()
    .map(|v| show(Some(v)))
    .collect()
}

#[tokio::test]
async fn groups_match_the_paths_enumerated_here() {
    // Los caminos, en el orden en que el motor los da sin agregar: el mismo
    // multiconjunto que la enumeración de aquí. De ese orden dependen el de
    // los grupos y cuál de dos iguales (`Int(2)`, `Float(2.0)`) dan `min` y
    // `max`.
    let mut groups_seen = 0;
    for seed in 0..30 {
        let g = build(seed, true).await;
        let by_id: HashMap<String, usize> = g.ids.iter().enumerate().map(|(i, id)| (id.to_string(), i)).collect();
        for (from, first, second) in CHAINS {
            let listed = g.graph.execute_nql(&format!("find a.id, b.id, c.id from {from}")).await.unwrap();
            let index = |row: &nopaldb::query::nql::Row, c: &str| match row.get(c) {
                Some(V::String(id)) => by_id[id],
                other => panic!("{c}: {other:?}"),
            };
            let order: Vec<(usize, usize, usize)> =
                listed.rows().iter().map(|row| (index(row, "a.id"), index(row, "b.id"), index(row, "c.id"))).collect();
            let (mut sorted, mut enumerated) = (order.clone(), g.paths(first, second));
            sorted.sort();
            enumerated.sort();
            assert_eq!(sorted, enumerated, "seed {seed}: {from}");

            let mut keys: Vec<i64> = Vec::new();
            let mut groups: HashMap<i64, Vec<(usize, usize, usize)>> = HashMap::new();
            for &p in &order {
                if !groups.contains_key(&g.k[p.0]) {
                    keys.push(g.k[p.0]);
                }
                groups.entry(g.k[p.0]).or_default().push(p);
            }
            let want: Vec<Vec<String>> = keys
                .iter()
                .map(|k| {
                    let mut row = vec![show(Some(&V::Int(*k)))];
                    row.extend(expected_group(&g, &groups[k]));
                    row
                })
                .collect();
            let q = format!("find a.k, {AGGREGATES} from {from}");
            let r = g.graph.execute_nql(&q).await.unwrap_or_else(|e| panic!("{q}: {e}"));
            assert_eq!(rows_of(&r), want, "seed {seed}: {q}");
            groups_seen += want.len();
        }
    }
    assert!(groups_seen > 200, "{groups_seen} groups");
}

#[tokio::test]
async fn a_key_of_two_columns_matches_the_paths_enumerated_here() {
    for seed in 0..30 {
        let g = build(seed, true).await;
        for (from, first, second) in CHAINS {
            let q = format!("find c.k, a.k, count(*), sum(b.k) from {from}");
            let r = g.graph.execute_nql(&q).await.unwrap_or_else(|e| panic!("{q}: {e}"));
            let mut want: HashMap<(i64, i64), (i64, i64)> = HashMap::new();
            for (a, b, c) in g.paths(first, second) {
                let e = want.entry((g.k[c], g.k[a])).or_default();
                e.0 += 1;
                e.1 += g.k[b];
            }
            let mut got = HashMap::new();
            for row in r.rows() {
                let (Some(V::Int(c)), Some(V::Int(a)), Some(V::Int(n)), Some(V::Float(t))) =
                    (row.get("c.k"), row.get("a.k"), row.get("count(*)"), row.get("sum(b.k)"))
                else {
                    panic!("seed {seed}: {q}: {:?}", row);
                };
                assert!(got.insert((*c, *a), (*n, *t as i64)).is_none(), "seed {seed}: {q}: repeated group");
            }
            assert_eq!(got, want, "seed {seed}: {q}");
        }
    }
}

#[tokio::test]
async fn rows_and_their_order_match_keeping_the_paths() {
    // Con el último salto cuantificado `{1,1}` el motor guarda los caminos y
    // agrega después; sin lazos, `{1,1}` da los mismos caminos, en el mismo
    // orden, que el salto fijo.
    let queries = [
        format!("find a.k, {AGGREGATES} from (a:Pieza)-[:R]->(b:Pieza)-[:R]->(c:Pieza)"),
        format!("find a.k, c.k, {AGGREGATES} from (a:Pieza)-[:R]->(b:Pieza)-[:R]->(c:Pieza) where a.x < c.x or b.k = 1"),
        "find b.k, b.k * 2 as s, count(*) from (a:Pieza)-[:R]->(b:Pieza)-[:R]->(c:Pieza) group by b.k".into(),
        "find a.k, sum(c.x) as t from (a:Pieza)-[:R]->(b:Pieza)-[:R]->(c:Pieza) group by a.k having count(*) > 2 or t > 1".into(),
        "find count(*), sum(c.x), min(c.x) from (a:Pieza)-[:R]->(b:Pieza)-[:R]->(c:Pieza) where a.k = 99".into(),
        "find distinct count(*) from (a:Pieza)-[:R]->(b:Pieza)-[:R]->(c:Pieza) group by a.k, c.k order by count(*) desc".into(),
        "find a.k, c.k, count(*) from (a:Pieza)-[:R]->(b:Pieza)-[:R]->(c:Pieza) group by a.k, c.k order by a.k limit 3 offset 1"
            .into(),
    ];
    let mut compared = 0;
    for seed in 0..30 {
        let g = build(seed, false).await;
        for q in &queries {
            let kept = q.replacen("(b:Pieza)-[:R]->(c:Pieza)", "(b:Pieza)-[:R]->{1,1}(c:Pieza)", 1);
            assert_ne!(&kept, q);
            let streamed = g.graph.execute_nql(q).await.unwrap_or_else(|e| panic!("seed {seed}: {q}: {e}"));
            let stored = g.graph.execute_nql(&kept).await.unwrap_or_else(|e| panic!("seed {seed}: {kept}: {e}"));
            assert_eq!(streamed.columns, stored.columns, "seed {seed}: {q}");
            assert_eq!(rows_of(&streamed), rows_of(&stored), "seed {seed}: {q}");
            compared += streamed.rows().len();
        }
    }
    assert!(compared > 300, "{compared} rows");
}

async fn piece(g: &Graph, k: i64, x: i64) -> NodeId {
    g.add_node(Node::new("Pieza").with_property("k", V::Int(k)).with_property("x", V::Int(x))).await.unwrap()
}

/// Un grafo con cinco caminos `a -> b -> c` en dos grupos de `a.k`: uno con
/// un camino y otro con cuatro. `c.x` es 1, 2 o 3.
async fn small() -> Graph {
    let g = Graph::in_memory().await.unwrap();
    let (a0, a1, b) = (piece(&g, 0, 1).await, piece(&g, 1, 1).await, piece(&g, 2, 1).await);
    let (c0, c1, c2) = (piece(&g, 3, 1).await, piece(&g, 3, 2).await, piece(&g, 3, 3).await);
    for (s, t) in [(a0, b), (a1, b), (b, c0)] {
        g.add_edge(Edge::new(s, t, "R")).await.unwrap();
    }
    // `a1` llega a los tres `c` por un segundo `b`.
    let b1 = piece(&g, 2, 1).await;
    g.add_edge(Edge::new(a1, b1, "T")).await.unwrap();
    for c in [c0, c1, c2] {
        g.add_edge(Edge::new(b1, c, "R")).await.unwrap();
    }
    g
}

#[tokio::test]
async fn an_aggregate_the_having_does_not_reach_does_not_fail() {
    let g = small().await;
    // Ningún grupo tiene más de 5 caminos: el `and` no llega a `sum(c.x / 0)`.
    let q = "find a.k from (a:Pieza)-[]->(b:Pieza)-[:R]->(c:Pieza) group by a.k having count(*) > 5 and sum(c.x / 0) > 0";
    let r = g.execute_nql(q).await.unwrap_or_else(|e| panic!("{q}: {e}"));
    assert!(r.rows().is_empty());
    // Solo el grupo de cuatro caminos llega a ella, y ahí falla.
    let q = "find a.k from (a:Pieza)-[]->(b:Pieza)-[:R]->(c:Pieza) group by a.k having count(*) > 2 and sum(c.x / 0) > 0";
    assert!(g.execute_nql(q).await.is_err(), "{q}");
    // Un error del `where` llega aunque la fila no se guarde.
    let q = "find a.k, count(*) from (a:Pieza)-[]->(b:Pieza)-[:R]->(c:Pieza) where c.x / 0 > 1";
    assert!(g.execute_nql(q).await.is_err(), "{q}");
    // Una función que no es agregación en el `having` se evalúa en el primer
    // camino del grupo; `degree` no se puede evaluar ahí, y el error sigue
    // llegando (sin ese camino daría nulo, y cero filas en vez del error).
    let q = "find a.k, count(*) from (a:Pieza)-[]->(b:Pieza)-[:R]->(c:Pieza) group by a.k having degree(a) > 0";
    let err = g.execute_nql(q).await.expect_err(q).to_string();
    assert!(err.contains("degree(a)"), "{err}");
    // Una clave en el `having` vale lo que en el grupo.
    let q = "find a.k, count(*) from (a:Pieza)-[]->(b:Pieza)-[:R]->(c:Pieza) group by a.k having a.k > 0";
    let r = g.execute_nql(q).await.unwrap_or_else(|e| panic!("{q}: {e}"));
    assert_eq!(rows_of(&r), [["Int(1)", "Int(4)"]]);
    // Una agregación bajo `not` también se calcula.
    let q = "find a.k from (a:Pieza)-[]->(b:Pieza)-[:R]->(c:Pieza) group by a.k having not (count(*) > 2)";
    let r = g.execute_nql(q).await.unwrap_or_else(|e| panic!("{q}: {e}"));
    assert_eq!(rows_of(&r), [["Int(0)"]]);
}

#[tokio::test]
async fn no_paths_give_one_row_of_zeros_without_keys() {
    let g = small().await;
    let q = "find count(*), count(c.x), sum(c.x), avg(c.x), max(c.x) from (a:Pieza)-[]->(b:Pieza)-[:R]->(c:Pieza) where a.k = 9";
    let r = g.execute_nql(q).await.unwrap();
    let row = &r.rows()[0];
    let got: Vec<V> = r.columns.iter().map(|c| row.get(c).cloned().unwrap_or(V::Null)).collect();
    assert_eq!(r.rows().len(), 1);
    // `sum` de nada es cero (el de `Iterator::sum`, que es -0.0).
    assert_eq!(got, [V::Int(0), V::Int(0), V::Float(0.0), V::Null, V::Null]);
    let q = "find a.k, count(*) from (a:Pieza)-[]->(b:Pieza)-[:R]->(c:Pieza) where a.k = 9";
    assert!(g.execute_nql(q).await.unwrap().rows().is_empty());
}

#[tokio::test]
async fn the_profile_counts_paths_and_rows() {
    let g = small().await;
    let counts = async |q: &str| {
        let NqlResult::Profile(p) = g.execute_statement(&format!("profile {q}")).await.unwrap() else { panic!() };
        let metrics = p.path_metrics.as_ref().and_then(|m| m.as_object()).unwrap();
        let get = |k: &str| metrics.iter().find(|(name, _)| name == k).map(|(_, v)| v.clone());
        (get("bindings_examined"), get("bindings_emitted"))
    };
    let q = "find a.k, count(*) from (a:Pieza)-[]->(b:Pieza)-[:R]->(c:Pieza)";
    assert_eq!(counts(q).await, (Some(V::Int(5)), Some(V::Int(5))));
    // `c.x > 1` poda al expandir: solo dos caminos llegan al `where`.
    let q = "find a.k, count(*) from (a:Pieza)-[]->(b:Pieza)-[:R]->(c:Pieza) where c.x > 1";
    assert_eq!(counts(q).await, (Some(V::Int(2)), Some(V::Int(2))));
}
