// tests/nql_chain_join_test.rs
//
// Una cadena de dos saltos `(a)-[e]-(m)-[f]-(b)` con una igualdad entre sus
// extremos en el `where` se lee como dos patrones unidos por hash en `m` y
// esa igualdad. Las filas, su orden y los errores tienen que ser los de
// expandir la cadena.
//
// Dos referencias:
// - la misma consulta con la igualdad escrita `(…) = true`, que no se
//   reescribe (EXPLAIN lo confirma) y da las filas de la expansión, en su
//   orden;
// - los caminos enumerados aquí con la lista de aristas, para una igualdad
//   entre enteros.
//
// Dominio ficticio: piezas de un taller unidas por `R` y `T`.

use std::collections::HashMap;

use nopaldb::types::{Edge, Node, NodeId, PropertyValue as V};
use nopaldb::{Graph, NqlResult};

/// Valores de `x`: enteros, un decimal entero, NaN, -0.0, un texto y ausente.
fn x_value(i: usize) -> Option<V> {
    match i % 8 {
        0 => Some(V::Int(0)),
        1 => Some(V::Int(1)),
        2 => Some(V::Int(2)),
        3 => Some(V::Float(2.0)),
        4 => Some(V::Float(f64::NAN)),
        5 => Some(V::String("t".into())),
        6 => None,
        _ => Some(V::Float(-0.0)),
    }
}

struct Built {
    graph: Graph,
    ids: Vec<NodeId>,
    k: Vec<i64>,
    /// (origen, destino, tipo) en orden de inserción.
    edges: Vec<(usize, usize, &'static str)>,
}

impl Built {
    /// Los caminos `(a)-[:R]->(b)-[:R]->(c)`, como (a, b, c).
    fn paths_r_r(&self) -> Vec<(usize, usize, usize)> {
        let out = |n: usize| self.edges.iter().filter(move |e| e.0 == n && e.2 == "R").map(|e| e.1);
        let mut paths = Vec::new();
        for a in 0..self.ids.len() {
            for b in out(a) {
                for c in out(b) {
                    paths.push((a, b, c));
                }
            }
        }
        paths
    }
}

fn lcg(seed: u64) -> impl FnMut(usize) -> usize {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    move |m| {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((state >> 33) as usize) % m
    }
}

/// Entre 6 y 8 piezas y 14 aristas, con lazos y aristas repetidas.
async fn build(seed: u64) -> Built {
    let mut next = lcg(seed);
    let graph = Graph::in_memory().await.unwrap();
    let nodes = 6 + next(3);
    let (mut ids, mut k, mut edges) = (Vec::new(), Vec::new(), Vec::new());
    for i in 0..nodes {
        let key = (i % 3) as i64;
        let mut n = Node::new("Pieza").with_property("k", V::Int(key));
        if let Some(v) = x_value(next(8)) {
            n = n.with_property("x", v);
        }
        if next(2) == 0 {
            n = n.with_property("s", V::String(if next(2) == 0 { "zzz" } else { "k" }.into()));
        }
        ids.push(graph.add_node(n).await.unwrap());
        k.push(key);
    }
    while edges.len() < 14 {
        let (a, b) = (next(nodes), next(nodes));
        let ty = if next(4) == 0 { "T" } else { "R" };
        let edge = Edge::new(ids[a], ids[b], ty).with_property("w", V::Int(next(3) as i64));
        graph.add_edge(edge).await.unwrap();
        edges.push((a, b, ty));
    }
    Built { graph, ids, k, edges }
}

/// Un valor escrito para comparar: NaN es igual a NaN.
fn show(v: Option<&V>) -> String {
    match v {
        None => "None".into(),
        Some(v) => format!("{v:?}"),
    }
}

/// Las filas, o `Err` si la consulta falló.
async fn run(g: &Graph, q: &str) -> Result<(Vec<String>, Vec<Vec<String>>), String> {
    match g.execute_nql(q).await {
        Ok(r) => {
            let rows = r.rows().iter().map(|row| r.columns.iter().map(|c| show(row.get(c))).collect()).collect();
            Ok((r.columns.clone(), rows))
        }
        Err(e) => Err(e.to_string()),
    }
}

async fn explain(g: &Graph, q: &str) -> String {
    match g.execute_statement(&format!("explain {q}")).await.unwrap() {
        NqlResult::Explain(text) => text,
        other => panic!("explain {q}: {other:?}"),
    }
}

const CHAINS: [&str; 6] = [
    "(a:Pieza)-[:R]->(b:Pieza)-[:R]->(c:Pieza)",
    "(a:Pieza)<-[:R]-(b:Pieza)-[]->(c:Pieza)",
    "(a:Pieza)-[:R]-(b:Pieza)-[:T]-(c:Pieza)",
    "(a:Pieza)-[e]->(b:Pieza)<-[f:T|R]-(c:Pieza)",
    "(a:Pieza)-[:R]->(:Pieza)-[]-(c:Pieza)",
    "(a:Pieza {k: 1})-[e:R]->(b)-[f]->(c:Pieza)",
];

/// (`find`, igualdad entre los extremos, resto del `where`, cola).
const QUERIES: [(&str, &str, &str, &str); 14] = [
    ("a.id, c.id", "c.x = a.x", "", ""),
    ("a.id, c.id", "c.k = a.k + 1", "", ""),
    ("a.id, c.id", "a.x = c.x", " and a.k = 1", ""),
    ("a, c", "c.k = a.k", "", ""),
    ("a.id, c.id", "c.x + 0 = a.x * 1", "", ""),
    ("a.id, c.id", "c.k = a.k / 0", "", ""),
    ("a.id, c.id", "c.k = a.k / 0", " and (a.s = \"zzz\" or a.x = 99)", ""),
    ("a.id, c.id", "c.k = a.k", " and c.x / 0 > 1", ""),
    ("a.id, c.id", "c.x = a.x", "", " limit 2"),
    ("a.k, c.k, count(*), sum(c.x), min(c.x)", "c.x = a.x", "", ""),
    ("a.k, count(*)", "c.k = a.k", " and a.x < c.x", " group by a.k having count(*) > 1"),
    ("distinct a.k, c.s", "c.s = a.s", "", " order by a.k"),
    // Una agregación cuyo `where` falla en una fila que pasa la unión.
    ("count(*)", "c.k = a.k", " and c.x / 0 > 1", ""),
    ("a.k, count(*)", "c.x = a.x", " and c.x + 1 > 0", " group by a.k"),
];

#[tokio::test]
async fn rows_order_and_errors_match_the_expanded_chain() {
    let (mut joined, mut failed) = (0, 0);
    for seed in 0..30 {
        let g = build(seed).await;
        for chain in CHAINS {
            for (find, eq, rest, tail) in QUERIES {
                let q = format!("find {find} from {chain} where {eq}{rest}{tail}");
                let reference = format!("find {find} from {chain} where ({eq}) = true{rest}{tail}");
                assert!(explain(&g.graph, &q).await.contains("Chain join"), "{q}");
                assert!(!explain(&g.graph, &reference).await.contains("Chain join"), "{reference}");
                let (got, want) = (run(&g.graph, &q).await, run(&g.graph, &reference).await);
                match (&got, &want) {
                    (Ok(got), Ok(want)) => {
                        assert_eq!(got, want, "seed {seed}: {q}");
                        joined += 1;
                    }
                    (Err(_), Err(_)) => failed += 1,
                    _ => panic!("seed {seed}: {q}\n  joined: {got:?}\n  chain: {want:?}"),
                }
            }
        }
    }
    // Que la comparación no sea solo de errores, ni de filas vacías.
    assert!(joined > 1500 && failed > 100, "{joined} bien, {failed} con error");
}

#[tokio::test]
async fn rows_match_the_paths_enumerated_here() {
    let mut rows = 0;
    for seed in 0..30 {
        let g = build(seed).await;
        let by_id: HashMap<String, usize> = g.ids.iter().enumerate().map(|(i, id)| (id.to_string(), i)).collect();
        let q = "find a.id, b.id, c.id from (a:Pieza)-[:R]->(b:Pieza)-[:R]->(c:Pieza) where c.k = a.k + 1";
        let (_, got) = run(&g.graph, q).await.unwrap();
        let mut got: Vec<(usize, usize, usize)> =
            got.iter().map(|r| (by_id[&r[0][8..44]], by_id[&r[1][8..44]], by_id[&r[2][8..44]])).collect();
        let mut want: Vec<_> = g.paths_r_r().into_iter().filter(|&(a, _, c)| g.k[c] == g.k[a] + 1).collect();
        got.sort();
        want.sort();
        assert_eq!(got, want, "seed {seed}");
        rows += want.len();
    }
    assert!(rows > 30, "{rows}");
}

#[tokio::test]
async fn the_middle_node_without_a_variable_stays_out_of_the_rows() {
    let g = build(3).await;
    let (columns, rows) =
        run(&g.graph, "find * from (a:Pieza)-[:R]->(:Pieza)-[:R]->(c:Pieza) where c.k = a.k").await.unwrap();
    let expanded = "find * from (a:Pieza)-[:R]->(:Pieza)-[:R]->(c:Pieza) where (c.k = a.k) = true";
    let (want_columns, want_rows) = run(&g.graph, expanded).await.unwrap();
    assert_eq!(columns, want_columns);
    assert!(columns.iter().all(|c| c.starts_with("a.") || c.starts_with("c.")), "{columns:?}");
    assert_eq!(rows, want_rows);
    assert!(!rows.is_empty());
    let text = explain(&g.graph, "find a from (a:Pieza)-[:R]->(:Pieza)-[:R]->(c:Pieza) where c.k = a.k").await;
    assert!(text.contains("joined by hash on the middle node, a.k = c.k"), "{text}");
}

#[tokio::test]
async fn the_join_has_no_row_limit() {
    let g = build(5).await;
    let q = "find a.id, c.id from (a:Pieza)-[]-(b:Pieza)-[]-(c:Pieza) where c.k = a.k";
    let (_, all) = run(&g.graph, q).await.unwrap();
    assert!(all.len() > 3, "{}", all.len());
    g.graph.set_max_join_rows(3);
    assert_eq!(run(&g.graph, q).await.unwrap().1, all);
    // La misma consulta en dos patrones sí lo tiene.
    let two = "find a.id, c.id from (a:Pieza)-[]-(b:Pieza), (b)-[]-(c:Pieza) where c.k = a.k";
    assert!(run(&g.graph, two).await.is_err());
}

#[tokio::test]
async fn explain_says_which_chains_are_joined() {
    let g = build(1).await;
    let joined = [
        "find a from (a:Pieza)-[:R]->(b:Pieza)-[:R]->(c:Pieza) where c.k = a.k + 1",
        "find a from (a:Pieza)-[e]->(b:Pieza)-[f]->(c:Pieza) where f.w = e.w",
        "find a from (a:Pieza)-[:R]->(b:Pieza)-[:R]->(c:Pieza) where b.k = 1 and a.x = c.x",
        "find a from (a:Pieza)-[:R]->(b:Pieza)-[:R]->(c:Pieza) where c.k = a.k + b.k",
    ];
    for q in joined {
        assert!(explain(&g.graph, q).await.contains("Chain join"), "{q}");
    }
    let text = explain(
        &g.graph,
        "find a from (a:Pieza)-[:R]->(b:Pieza)-[:R]->(c:Pieza) where c.k = a.k + 1 and b.x < 3 and c.x > a.x - 1",
    )
    .await;
    assert!(
        text.contains(
            "Chain join: read as two patterns, the second from each b the first reaches, joined by hash on b, \
             a.k + 1 = c.k; the join keeps rows with c.k = (a.k + 1) and c.x > (a.x - 1)"
        ),
        "{text}"
    );
    // Lo que cruza las dos mitades no se aplica al expandir.
    assert!(text.contains("Expansion filters: b: b.x < 3; applied"), "{text}");
    let expanded = [
        // Sin igualdad entre los extremos, o fuera del `and` raíz.
        "find a from (a:Pieza)-[:R]->(b:Pieza)-[:R]->(c:Pieza) where c.k = b.k",
        "find a from (a:Pieza)-[:R]->(b:Pieza)-[:R]->(c:Pieza) where c.k > a.k",
        "find a from (a:Pieza)-[:R]->(b:Pieza)-[:R]->(c:Pieza) where c.k = a.k or c.x = 1",
        // Un salto cuantificado, tres saltos, una variable repetida.
        "find a from (a:Pieza)-[:R]->(b:Pieza)-[:R]->{1,2}(c:Pieza) where c.k = a.k",
        "find a from (a:Pieza)-[:R]->(b:Pieza)-[:R]->(c:Pieza)-[:R]->(d:Pieza) where d.k = a.k",
        "find a from (a:Pieza)-[e]->(b:Pieza)-[f]->(a) where f.w = e.w",
        // `path(a, c)`.
        "find a, path(a, c) from (a:Pieza)-[:R]->(b:Pieza)-[:R]->(c:Pieza) where c.k = a.k",
    ];
    for q in expanded {
        assert!(!explain(&g.graph, q).await.contains("Chain join"), "{q}");
    }
}

#[tokio::test]
async fn a_false_part_discards_the_row_before_one_that_fails() {
    // `a.k > c.k + 5` es falsa en toda fila y descarta cada camino antes del
    // `where` final, donde `c.x / 0 > 1`, que va primero, fallaría. Expandir
    // la cadena da cero filas, y unirla también.
    let mut rows = 0;
    for seed in 0..30 {
        let g = build(seed).await;
        for chain in CHAINS {
            let q = format!("find a.id, c.id from {chain} where c.x / 0 > 1 and c.k = a.k and a.k > c.k + 5");
            assert!(explain(&g.graph, &q).await.contains("Chain join"), "{q}");
            let empty = Ok((vec!["a.id".into(), "c.id".into()], Vec::new()));
            assert_eq!(run(&g.graph, &q).await, empty, "seed {seed}: {q}");
            let all = format!("find a.id from {chain} where c.k = a.k");
            rows += run(&g.graph, &all).await.unwrap().1.len();
        }
    }
    assert!(rows > 100, "{rows}");
}

/// `bindings_examined` y `bindings_emitted` de `profile`.
async fn counters(g: &Graph, q: &str) -> (i64, i64) {
    let NqlResult::Profile(p) = g.execute_statement(&format!("profile {q}")).await.unwrap() else {
        panic!("profile {q}");
    };
    let fields = p.path_metrics.as_ref().and_then(|m| m.as_object()).expect("path_metrics");
    let get = |name: &str| match fields.iter().find(|(k, _)| k == name) {
        Some((_, V::Int(n))) => *n,
        other => panic!("{name}: {other:?}"),
    };
    (get("bindings_examined"), get("bindings_emitted"))
}

#[tokio::test]
async fn the_profile_counts_what_the_expansion_counts() {
    // Las filas que llegan al `where` final y las que lo cumplen: con la
    // unión, las que pasan sus partes del `where`; expandiendo, las que pasan
    // las conjunciones adelantadas.
    let mut seen = 0;
    for seed in 0..10 {
        let g = build(seed).await;
        for (find, eq, rest) in [
            ("a.id, c.id", "c.x = a.x", ""),
            ("a.k, count(*)", "c.k = a.k", " and c.x > a.x"),
            ("count(*)", "c.k = a.k + 1", " and c.s = \"k\""),
        ] {
            let chain = CHAINS[0];
            let q = format!("find {find} from {chain} where {eq}{rest}");
            let reference = format!("find {find} from {chain} where ({eq}) = true{rest}");
            let got = counters(&g.graph, &q).await;
            assert_eq!(got, counters(&g.graph, &reference).await, "seed {seed}: {q}");
            seen += got.0;
        }
    }
    assert!(seen > 20, "{seen}");
}
