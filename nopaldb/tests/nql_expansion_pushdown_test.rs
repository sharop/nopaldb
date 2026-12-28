// tests/nql_expansion_pushdown_test.rs
//
// Un patrón lineal evalúa al expandir las conjunciones del WHERE de varias
// variables (y las de una sola con aritmética), en el salto que liga la
// última de sus variables. Las filas no cambian, ni su orden; un error de
// la evaluación adelantada conserva el candidato, así que un error puede
// desaparecer (otra conjunción descarta la fila) pero nunca aparecer.
//
// La referencia no pasa por la poda: cada camino se evalúa aparte, como una
// consulta de varios patrones de un nodo con los ids fijos (un nodo por
// patrón, así que no hay expansión), y las condiciones sobre aristas se
// calculan aquí con pesos enteros.
//
// Dominio ficticio: piezas de un taller, unidas por `R` (con un peso `w`) y
// `T`, con aristas paralelas, lazos y ciclos.

use nopaldb::types::{Edge, Node, NodeId, PropertyValue as V};
use nopaldb::{CandidateSet, Graph, NqlResult, QueryScope};

/// Valores de `x`: enteros, un decimal entero, NaN, un texto (falla en
/// aritmética) y ausente.
fn x_value(i: usize) -> Option<V> {
    match i % 9 {
        0 => Some(V::Int(0)),
        1 => Some(V::Int(1)),
        2 => Some(V::Int(2)),
        3 => Some(V::Float(2.0)),
        4 => Some(V::Int(3)),
        5 => Some(V::Float(f64::NAN)),
        6 => Some(V::String("t".into())),
        7 => None,
        _ => Some(V::Int(-1)),
    }
}

struct Built {
    graph: Graph,
    ids: Vec<NodeId>,
    /// (origen, destino, tipo, w) en orden de inserción.
    edges: Vec<(usize, usize, &'static str, i64)>,
}

#[derive(Clone, Copy)]
enum Dir {
    Out,
    In,
    /// Salientes y después entrantes, como lee el motor: un lazo cuenta dos veces.
    Both,
}

impl Built {
    /// Los vecinos de `n` por un salto: (vecino, índice de la arista).
    fn step(&self, n: usize, dir: Dir, types: &[&str]) -> Vec<(usize, usize)> {
        let ok = |t: &str| types.is_empty() || types.contains(&t);
        let out = self.edges.iter().enumerate().filter(|(_, e)| e.0 == n && ok(e.2)).map(|(i, e)| (e.1, i));
        let inc = self.edges.iter().enumerate().filter(|(_, e)| e.1 == n && ok(e.2)).map(|(i, e)| (e.0, i));
        match dir {
            Dir::Out => out.collect(),
            Dir::In => inc.collect(),
            Dir::Both => out.chain(inc).collect(),
        }
    }

    /// Los caminos de dos saltos fijos, como multiconjunto de `a|b|c` (ids),
    /// sin pasar por el motor.
    fn two_hops(&self, first: (Dir, &[&str]), second: (Dir, &[&str])) -> Vec<String> {
        let mut out = Vec::new();
        for a in 0..self.ids.len() {
            for (b, _) in self.step(a, first.0, first.1) {
                for (c, _) in self.step(b, second.0, second.1) {
                    out.push(format!("{}|{}|{}", self.ids[a], self.ids[b], self.ids[c]));
                }
            }
        }
        out.sort();
        out
    }

    /// `(a)-[:R]->{1,2}(b)-[:R]->(c)`: el tramo cuantificado es un camino
    /// simple (no repite nodos, tampoco `a`); el salto fijo, cualquiera.
    fn quantified_then_hop(&self) -> Vec<String> {
        let mut out = Vec::new();
        for a in 0..self.ids.len() {
            let mut ends = Vec::new();
            for (b1, _) in self.step(a, Dir::Out, &["R"]) {
                if b1 == a {
                    continue;
                }
                ends.push(b1);
                for (b2, _) in self.step(b1, Dir::Out, &["R"]) {
                    if b2 != a && b2 != b1 {
                        ends.push(b2);
                    }
                }
            }
            for b in ends {
                for (c, _) in self.step(b, Dir::Out, &["R"]) {
                    out.push(format!("{}|{}|{}", self.ids[a], self.ids[b], self.ids[c]));
                }
            }
        }
        out.sort();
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

async fn build(seed: u64) -> Built {
    let mut next = lcg(seed);
    let graph = Graph::in_memory().await.unwrap();
    let nodes = 5 + next(2);
    let mut ids = Vec::new();
    let mut edges = Vec::new();
    for i in 0..nodes {
        // `k`: entero en todos los nodos, para compararlo con un peso.
        let mut n = Node::new("Pieza").with_property("k", V::Int((i % 4) as i64));
        if let Some(x) = x_value(next(9)) {
            n = n.with_property("x", x);
        }
        match next(3) {
            0 => n = n.with_property("s", V::String("zzz".into())),
            1 => n = n.with_property("s", V::String("k".into())),
            _ => {}
        }
        ids.push(graph.add_node(n).await.unwrap());
    }
    for _ in 0..11 {
        let (a, b) = (next(nodes), next(nodes));
        let ty = if next(4) == 0 { "T" } else { "R" };
        let w = next(4) as i64;
        graph.add_edge(Edge::new(ids[a], ids[b], ty).with_property("w", V::Int(w))).await.unwrap();
        edges.push((a, b, ty, w));
    }
    Built { graph, ids, edges }
}

fn text(v: Option<&V>) -> String {
    match v {
        Some(V::String(s)) => s.clone(),
        Some(V::Int(i)) => i.to_string(),
        other => format!("{other:?}"),
    }
}

/// Las filas de `q` como cadenas `col|col|…`, en el orden en que salen.
fn rows_of(r: &nopaldb::query::nql::QueryResult) -> Vec<String> {
    r.rows().iter().map(|row| r.columns.iter().map(|c| text(row.get(c))).collect::<Vec<_>>().join("|")).collect()
}

/// Condiciones sobre `a`, `b`, `c`: comparaciones entre variables,
/// aritmética que puede fallar (`/ 0`, `"t" + 1`), `not`, `or`, mezcladas
/// con condiciones de una variable que ya se podaban.
const NODE_CONDITIONS: [&str; 16] = [
    "a.x < b.x",
    "b.x = a.x + 1",
    "c.x = a.x / b.x",
    "a.x + b.x > c.x",
    // Evaluada de izquierda a derecha nunca llega a `/ 0` si la primera es
    // falsa; adelantar la segunda con `?` haría aparecer el error.
    "(a.s = \"zzz\" or a.x = 99) and c.x = b.x / 0",
    "not (a.x = c.x)",
    "a.x - c.x = 0 or b.s = \"k\"",
    "a.x > 1 and b.x * 2 = c.x",
    "a.x = c.x",
    "c.x % b.x = 0",
    "-a.x < c.x",
    "a.x = 2 and c.x = b.x + a.x",
    "b.s = \"zzz\" and a.x / c.x > 0",
    "a.x + 1 = 2 and b.x >= 0",
    "c.x = b.x and b.x = a.x",
    "a.s = c.s and a.x != b.x",
];

/// La referencia de una condición: por cada camino, si la cumple
/// (`Ok(bool)`) o si su evaluación falla (`Err`).
async fn reference(g: &Graph, paths: &[[String; 3]], cond: &str) -> Vec<Result<bool, String>> {
    let mut out = Vec::new();
    for [a, b, c] in paths {
        let q = format!(
            "find count(*) from (a:Pieza), (b:Pieza), (c:Pieza) \
             where a.id = \"{a}\" and b.id = \"{b}\" and c.id = \"{c}\" and ({cond})"
        );
        out.push(match g.execute_nql(&q).await {
            Ok(r) => Ok(r.rows()[0].get("count(*)") == Some(&V::Int(1))),
            Err(e) => Err(e.to_string()),
        });
    }
    out
}

/// `from` de dos saltos y las variables de nodo que liga, en orden.
const CHAINS: [&str; 4] = [
    "(a:Pieza)-[:R]->(b:Pieza)-[:R]->(c:Pieza)",
    "(a:Pieza)<-[:R]-(b:Pieza)-[:R]->(c:Pieza)",
    "(a:Pieza)-[]-(b:Pieza)-[:R|T]->(c:Pieza)",
    // Un cuantificador antes: lo que liga no se adelanta en ese salto.
    "(a:Pieza)-[:R]->{1,2}(b:Pieza)-[:R]->(c:Pieza)",
];

/// Los caminos de cada `CHAINS[i]` sin el motor (sin universo).
fn expected_paths(built: &Built, i: usize) -> Vec<String> {
    match i {
        0 => built.two_hops((Dir::Out, &["R"]), (Dir::Out, &["R"])),
        1 => built.two_hops((Dir::In, &["R"]), (Dir::Out, &["R"])),
        2 => built.two_hops((Dir::Both, &[]), (Dir::Out, &["R", "T"])),
        _ => built.quantified_then_hop(),
    }
}

async fn differential(built: &Built, scope: Option<&QueryScope>, label: &str) {
    let g = &built.graph;
    let run = |q: String| async move {
        match scope {
            Some(s) => g.execute_statement_scoped(&q, s).await.map(|r| match r {
                NqlResult::Query(r) => r,
                other => panic!("{other:?}"),
            }),
            None => g.execute_nql(&q).await,
        }
    };
    for (i, chain) in CHAINS.iter().enumerate() {
        let base = run(format!("find a.id, b.id, c.id from {chain}")).await.unwrap();
        // Los caminos sin `where` son los que da la lista de aristas.
        if scope.is_none() {
            let mut got = rows_of(&base);
            got.sort();
            assert_eq!(got, expected_paths(built, i), "{label}: {chain}");
        }
        let paths: Vec<[String; 3]> = rows_of(&base)
            .into_iter()
            .map(|r| {
                let v: Vec<String> = r.split('|').map(str::to_string).collect();
                [v[0].clone(), v[1].clone(), v[2].clone()]
            })
            .collect();
        for cond in NODE_CONDITIONS {
            let truth = reference(g, &paths, cond).await;
            let want: Vec<String> = paths
                .iter()
                .zip(&truth)
                .filter(|(_, t)| matches!(t, Ok(true)))
                .map(|(p, _)| p.join("|"))
                .collect();
            let any_error = truth.iter().any(Result::is_err);
            let q = format!("find a.id, b.id, c.id from {chain} where {cond}");
            match run(q.clone()).await {
                // El orden también: la poda solo quita filas.
                Ok(r) => assert_eq!(rows_of(&r), want, "{label}: {q}"),
                // Un error solo si la referencia también falla.
                Err(e) => assert!(any_error, "{label}: {q}: error that the reference does not give: {e}"),
            }
            // Con agregación, el mismo número de filas.
            let count = format!("find count(*) from {chain} where {cond}");
            match run(count.clone()).await {
                Ok(r) => assert_eq!(r.rows()[0].get("count(*)"), Some(&V::Int(want.len() as i64)), "{label}: {count}"),
                Err(e) => assert!(any_error, "{label}: {count}: {e}"),
            }
        }
    }
}

#[tokio::test]
async fn rows_match_the_per_path_reference() {
    for seed in 1..=8 {
        let built = build(seed).await;
        differential(&built, None, &format!("seed {seed}")).await;
    }
}

/// Dentro de un universo (#494): las aristas leídas una vez por salto son
/// las del universo.
#[tokio::test]
async fn rows_match_the_reference_inside_a_universe() {
    for seed in 1..=4 {
        let built = build(seed).await;
        let keep: Vec<NodeId> = built.ids.iter().copied().skip(1).collect();
        let scope = QueryScope { within: Some(CandidateSet::ids(keep)), edge_filter: None };
        differential(&built, Some(&scope), &format!("seed {seed} within")).await;
    }
}

/// Condiciones sobre variables de arista (y de arista con nodo), contra un
/// filtro sobre los caminos sin `where`. Los pesos son enteros: ninguna falla.
#[tokio::test]
async fn edge_variable_conditions() {
    type Check = fn(i64, i64, i64) -> bool;
    let cases: [(&str, Check); 5] = [
        ("r1.w < r2.w", |w1, w2, _| w1 < w2),
        ("r1.w + 1 = r2.w", |w1, w2, _| w1 + 1 == w2),
        ("r2.w > 2", |_, w2, _| w2 > 2),
        ("r1.w = r2.w and r1.w > 0", |w1, w2, _| w1 == w2 && w1 > 0),
        ("r2.w = b.k", |_, w2, k| w2 == k),
    ];
    for seed in 1..=8 {
        let built = build(seed).await;
        let g = &built.graph;
        let chain = "(a:Pieza)-[r1:R]->(b:Pieza)-[r2:R|T]->(c:Pieza)";
        let base = g.execute_nql(&format!("find a.id, b.id, c.id, r1.w, r2.w, b.k from {chain}")).await.unwrap();
        let all = rows_of(&base);
        // Los caminos y pesos sin `where` son los de la lista de aristas.
        let mut expected: Vec<String> = Vec::new();
        for a in 0..built.ids.len() {
            for (b, e1) in built.step(a, Dir::Out, &["R"]) {
                for (c, e2) in built.step(b, Dir::Out, &["R", "T"]) {
                    let (ids, w1, w2) = (&built.ids, built.edges[e1].3, built.edges[e2].3);
                    expected.push(format!("{}|{}|{}|{w1}|{w2}|{}", ids[a], ids[b], ids[c], b % 4));
                }
            }
        }
        expected.sort();
        let mut sorted = all.clone();
        sorted.sort();
        assert_eq!(sorted, expected, "seed {seed}: {chain}");
        for (cond, check) in cases {
            let want: Vec<String> = all
                .iter()
                .filter(|r| {
                    let v: Vec<&str> = r.split('|').collect();
                    check(v[3].parse().unwrap(), v[4].parse().unwrap(), v[5].parse().unwrap())
                })
                .map(|r| r.split('|').take(3).collect::<Vec<_>>().join("|"))
                .collect();
            let q = format!("find a.id, b.id, c.id from {chain} where {cond}");
            assert_eq!(rows_of(&g.execute_nql(&q).await.unwrap()), want, "seed {seed}: {q}");
        }
    }
}

/// Variables repetidas: un ciclo `(a)->(b)->(a)` y una arista repetida
/// `(a)-[r]->(b)<-[r]-(c)`, que liga la misma arista (y entonces `c = a`).
/// La extensión en el sitio deshace solo lo que el salto ligó.
#[tokio::test]
async fn repeated_variables() {
    for seed in 1..=8 {
        let built = build(seed).await;
        let g = &built.graph;
        for (from, filter) in [
            ("(a:Pieza)-[:R]->(b:Pieza)-[:R]->(a)", "a.x < b.x"),
            ("(a:Pieza)-[:R]->(b:Pieza)-[:R]->(a)", "b.x = a.x + 1 or b.s = a.s"),
            ("(a:Pieza)-[r:R]->(b:Pieza)<-[r:R]-(c:Pieza)", "r.w + a.x > b.x"),
            ("(a:Pieza)-[r:R]->(b:Pieza)-[q:R]->(c:Pieza)-[r:R]->(d:Pieza)", "q.w = r.w"),
        ] {
            let all = g.execute_nql(&format!("find a.id, b.id, a.x, b.x from {from}")).await.unwrap();
            let filtered = g.execute_nql(&format!("find a.id, b.id, a.x, b.x from {from} where {filter}")).await;
            // Las filas filtradas salen en el orden de todas: son una subsecuencia.
            let all = rows_of(&all);
            let Ok(filtered) = filtered else { continue };
            let mut rest = all.iter();
            for row in rows_of(&filtered) {
                assert!(rest.any(|r| *r == row), "seed {seed}: {from} where {filter}: {row} out of order or invented");
            }
        }
    }
}

/// El caso que la evaluación adelantada con `?` rompería: la primera
/// conjunción descarta todas las filas antes de llegar a `/ 0`.
#[tokio::test]
async fn an_early_error_does_not_appear() {
    let g = Graph::in_memory().await.unwrap();
    let mut ids = Vec::new();
    for x in 0..3 {
        ids.push(g.add_node(Node::new("Pieza").with_property("x", V::Int(x)).with_property("s", V::String("k".into()))).await.unwrap());
    }
    g.add_edge(Edge::new(ids[0], ids[1], "R")).await.unwrap();
    g.add_edge(Edge::new(ids[1], ids[2], "R")).await.unwrap();
    let r = g
        .execute_nql(
            "find count(*) from (a:Pieza)-[:R]->(b:Pieza)-[:R]->(c:Pieza) \
             where (a.s = \"zzz\" or a.x = 99) and c.x = b.x / 0",
        )
        .await
        .unwrap();
    assert_eq!(r.rows()[0].get("count(*)"), Some(&V::Int(0)));
    // Sin la conjunción que descarta, el error sí sale (del WHERE final).
    let e = g
        .execute_nql("find a.x from (a:Pieza)-[:R]->(b:Pieza)-[:R]->(c:Pieza) where c.x = b.x / 0")
        .await
        .unwrap_err();
    assert!(e.to_string().contains("division by zero"), "{e}");
}

/// `profile`: con agregación, `bindings_emitted` es lo que pasa el WHERE
/// (antes 0), y `bindings_examined` lo que llega a él, ya podado.
#[tokio::test]
async fn profile_counts_with_aggregation() {
    let g = Graph::in_memory().await.unwrap();
    let mut ids = Vec::new();
    for x in 0..6 {
        ids.push(g.add_node(Node::new("Pieza").with_property("x", V::Int(x))).await.unwrap());
    }
    for (a, b) in [(0, 1), (1, 2), (2, 3), (3, 4), (4, 5), (1, 3), (0, 2)] {
        g.add_edge(Edge::new(ids[a], ids[b], "R")).await.unwrap();
    }
    let field = |r: &NqlResult, name: &str| match r {
        NqlResult::Profile(p) => {
            let m = p.path_metrics.as_ref().expect("path metrics");
            m.as_object().unwrap().iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
        }
        other => panic!("{other:?}"),
    };
    // Caminos de dos saltos: 0-1-2, 0-1-3, 1-2-3, 2-3-4, 3-4-5, 1-3-4, 0-2-3.
    // `c.x = b.x + 1`: 0-1-2, 1-2-3, 1-3-4, 2-3-4, 3-4-5, 0-2-3 → 6.
    let q = "profile find count(*) from (a:Pieza)-[:R]->(b:Pieza)-[:R]->(c:Pieza) where c.x = b.x + 1";
    let r = g.execute_statement(q).await.unwrap();
    assert_eq!(field(&r, "bindings_emitted"), Some(V::Int(6)));
    assert_eq!(field(&r, "bindings_examined"), Some(V::Int(6)), "the early conjunction prunes before the WHERE");
    let q = "profile find a.x from (a:Pieza)-[:R]->(b:Pieza)-[:R]->(c:Pieza) where c.x = b.x + 1";
    let r = g.execute_statement(q).await.unwrap();
    assert_eq!(field(&r, "bindings_emitted"), Some(V::Int(6)));
}

/// EXPLAIN lista las conjunciones adelantadas en el nodo que las liga.
#[tokio::test]
async fn explain_lists_the_early_conjunctions() {
    let g = Graph::in_memory().await.unwrap();
    let r = g
        .execute_statement(
            "explain find a.x from (a:Pieza)-[r:R]->(b:Pieza)-[:R]->(c:Pieza) \
             where a.x > 1 and r.w < 3 and c.x = b.x + 1 and not (a.x = c.x)",
        )
        .await
        .unwrap();
    let NqlResult::Explain(text) = r else { panic!("{r:?}") };
    let text = text.to_string();
    assert!(
        text.contains("Expansion filters: a: a.x > 1; r: r.w < 3; at c: c.x = (b.x + 1) and not (a.x = c.x)"),
        "{text}"
    );
}
