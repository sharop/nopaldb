// tests/cypher_distinct_relationships_test.rs
//
// Un `MATCH` de Cypher no liga la misma relación dos veces (#545). En NQL
// dos saltos sí pueden ligar la misma arista, así que el traductor agrega
// `r1.id <> r2.id` por cada par de saltos fijos de un `MATCH` que podrían
// compartir arista. Aquí se fija la traducción y se comparan las filas de
// `execute_cypher` contra una enumeración por fuerza bruta de asignaciones
// de aristas distintas por `MATCH`, en grafos sembrados con aristas
// paralelas, lazos y ciclos.

use nopaldb::query::cypher::to_nql;
use nopaldb::types::{Node, PropertyValue};
use nopaldb::{Edge, Graph};

/// Cypher → NQL que se ejecuta.
#[test]
fn translation() {
    let cases = [
        // Cadena y varios patrones: el mismo tipo, nombres generados.
        (
            "MATCH (x)-[:CUIDA]->(m)<-[:CUIDA]-(y) RETURN x.nombre, y.nombre",
            "find x.nombre, y.nombre from (x)-[r1:CUIDA]->(m)<-[r2:CUIDA]-(y) where r1.id <> r2.id",
        ),
        (
            "MATCH (x)-[:CUIDA]->(m), (y)-[:CUIDA]->(m) RETURN x.nombre",
            "find x.nombre from (x)-[r1:CUIDA]->(m), (y)-[r2:CUIDA]->(m) where r1.id <> r2.id",
        ),
        // Variables del usuario: se usan las suyas.
        (
            "MATCH (x)-[a:CUIDA]->(m)<-[b:CUIDA]-(y) RETURN x.nombre",
            "find x.nombre from (x)-[a:CUIDA]->(m)<-[b:CUIDA]-(y) where a.id <> b.id",
        ),
        // Con un WHERE: las dos condiciones.
        (
            "MATCH (x)-[:CUIDA]-(m)-[:CUIDA]-(y) WHERE x.edad > 2 RETURN x.nombre",
            "find x.nombre from (x)-[r1:CUIDA]-(m)-[r2:CUIDA]-(y) where (x.edad > 2) and (r1.id <> r2.id)",
        ),
        // Tipos disjuntos: no pueden compartir arista, la traducción no cambia.
        (
            "MATCH (x)-[:CUIDA]->(m)-[:JUEGA_CON]->(y) RETURN x.nombre",
            "find x.nombre from (x)-[:CUIDA]->(m)-[:JUEGA_CON]->(y)",
        ),
        // Uniones que se cruzan y relaciones sin tipo.
        (
            "MATCH (x)-[:CUIDA|JUEGA_CON]->(m)-[:JUEGA_CON]->(y) RETURN x.nombre",
            "find x.nombre from (x)-[r1:CUIDA|JUEGA_CON]->(m)-[r2:JUEGA_CON]->(y) where r1.id <> r2.id",
        ),
        (
            "MATCH (x)-->(m)-[:JUEGA_CON]->(y) RETURN x.nombre",
            "find x.nombre from (x)-[r1]->(m)-[r2:JUEGA_CON]->(y) where r1.id <> r2.id",
        ),
        // Tres saltos: los tres pares.
        (
            "MATCH (x)-[:T]->(m)-[:T]->(y)-[:T]->(z) RETURN x.n",
            "find x.n from (x)-[r1:T]->(m)-[r2:T]->(y)-[r3:T]->(z) \
             where r1.id <> r2.id and r1.id <> r3.id and r2.id <> r3.id",
        ),
        // Un nombre generado no choca con una palabra de la consulta.
        (
            "MATCH (r1)-[:T]->(m)<-[:T]-(y) RETURN r1.n",
            "find r1.n from (r1)-[r2:T]->(m)<-[r3:T]-(y) where r2.id <> r3.id",
        ),
        // `RETURN *` no muestra los nombres generados.
        (
            "MATCH (x)-[:T]->(m)<-[:T]-(y) RETURN *",
            "find all(x), all(m), all(y) from (x)-[r1:T]->(m)<-[r2:T]-(y) where r1.id <> r2.id",
        ),
        ("MATCH (x)-[:T]->(m) RETURN *", "find * from (x)-[:T]->(m)"),
        // Dos cláusulas MATCH: sin restricción entre ellas, como en Cypher.
        (
            "MATCH (x)-[:T]->(m) MATCH (y)-[:T]->(m) RETURN x.n",
            "find x.n from (x)-[:T]->(m), (y)-[:T]->(m)",
        ),
        // Un salto con cuantificador no entra en los pares (camino simple).
        (
            "MATCH (x)-[:T*1..2]->(m)<-[:T]-(y) RETURN x.n",
            "find x.n from (x)-[:T]->{1,2}(m)<-[:T]-(y)",
        ),
        // Un patrón como condición no se cruza con el MATCH.
        (
            "MATCH (x)-[:T]->(m)<-[:T]-(y) WHERE (x)-[:T]->(:Z) RETURN x.n",
            "find x.n from (x)-[r1:T]->(m)<-[r2:T]-(y) where (exists((x)-[:T]->(:Z))) and (r1.id <> r2.id)",
        ),
    ];
    for (cypher, nql) in cases {
        assert_eq!(to_nql(cypher).unwrap_or_else(|e| panic!("{cypher}: {e}")), nql, "{cypher}");
    }
}

#[test]
fn rejected() {
    // Una variable de relación dos veces en un MATCH: Cypher la liga una vez.
    let e = to_nql("MATCH (x)-[r:T]->(m)<-[r:T]-(y) RETURN x.n").unwrap_err().to_string();
    assert!(e.contains("relationship variable `r` is used twice in one MATCH"), "{e}");
    let e = to_nql("MATCH ()-[:T]->()<-[:T]-() RETURN *").unwrap_err().to_string();
    assert!(e.contains("RETURN * without variables"), "{e}");
}

/// Un grafo sembrado: `n` nodos `N` con `n` = "v0", "v1", …, y aristas de
/// tipo `A` o `B` entre nodos al azar (con aristas paralelas y, si
/// `loops`, lazos).
fn edges(seed: u64, nodes: usize, count: usize, loops: bool) -> Vec<(usize, usize, &'static str)> {
    let mut state = seed;
    let mut next = |m: usize| {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((state >> 33) as usize) % m
    };
    let mut out = Vec::new();
    while out.len() < count {
        let (s, t) = (next(nodes), next(nodes));
        if s == t && !loops {
            continue;
        }
        out.push((s, t, if next(3) == 0 { "B" } else { "A" }));
    }
    out
}

#[derive(Clone, Copy)]
enum Dir {
    Right,
    Left,
    Both,
}

/// Un salto fijo: variable de origen, de destino, tipos (`&[]` = cualquiera)
/// y dirección.
type Hop = (usize, usize, &'static [&'static str], Dir);

/// Las filas que Cypher da: por cada `MATCH`, asignaciones de aristas
/// distintas a sus saltos; las variables de nodo, consistentes entre todos.
fn oracle(graph: &[(usize, usize, &str)], clauses: &[&[Hop]], vars: usize) -> Vec<String> {
    let hops: Vec<(usize, Hop)> =
        clauses.iter().enumerate().flat_map(|(c, hs)| hs.iter().map(move |h| (c, *h))).collect();
    let mut rows = Vec::new();
    let mut chosen: Vec<(usize, usize)> = Vec::new(); // (cláusula, arista)
    let mut binding: Vec<Option<usize>> = vec![None; vars];
    fn walk(
        i: usize,
        hops: &[(usize, Hop)],
        graph: &[(usize, usize, &str)],
        chosen: &mut Vec<(usize, usize)>,
        binding: &mut Vec<Option<usize>>,
        rows: &mut Vec<String>,
    ) {
        if i == hops.len() {
            rows.push(binding.iter().map(|b| format!("v{}", b.unwrap())).collect::<Vec<_>>().join("|"));
            return;
        }
        let (clause, (a, b, types, dir)) = hops[i];
        for (e, &(s, t, ty)) in graph.iter().enumerate() {
            if !types.is_empty() && !types.contains(&ty) {
                continue;
            }
            if chosen.contains(&(clause, e)) {
                continue;
            }
            let mut ends = match dir {
                Dir::Right => vec![(s, t)],
                Dir::Left => vec![(t, s)],
                Dir::Both => vec![(s, t), (t, s)],
            };
            ends.dedup();
            for (x, y) in ends {
                let saved = binding.clone();
                let ok_a = binding[a].is_none_or(|v| v == x);
                if ok_a {
                    binding[a] = Some(x);
                }
                let ok_b = ok_a && binding[b].is_none_or(|v| v == y);
                if ok_b {
                    binding[b] = Some(y);
                    chosen.push((clause, e));
                    walk(i + 1, hops, graph, chosen, binding, rows);
                    chosen.pop();
                }
                *binding = saved;
            }
        }
    }
    walk(0, &hops, graph, &mut chosen, &mut binding, &mut rows);
    rows.sort();
    rows
}

async fn build(graph: &[(usize, usize, &str)], nodes: usize) -> Graph {
    let g = Graph::in_memory().await.unwrap();
    let mut ids = Vec::new();
    for i in 0..nodes {
        ids.push(g.add_node(Node::new("N").with_property("n", PropertyValue::String(format!("v{i}")))).await.unwrap());
    }
    for &(s, t, ty) in graph {
        g.add_edge(Edge::new(ids[s], ids[t], ty)).await.unwrap();
    }
    g
}

async fn run(g: &Graph, cypher: &str, vars: usize) -> Vec<String> {
    let r = g.execute_cypher(cypher).await.unwrap_or_else(|e| panic!("{cypher}: {e}"));
    let cols: Vec<String> = (0..vars).map(|i| format!("{}.n", VARS[i])).collect();
    let mut rows: Vec<String> = r
        .rows()
        .iter()
        .map(|row| {
            cols.iter()
                .map(|c| match row.get(c) {
                    Some(PropertyValue::String(s)) => s.clone(),
                    other => format!("{other:?}"),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect();
    rows.sort();
    rows
}

const VARS: [&str; 4] = ["a", "b", "c", "d"];
const A: &[&str] = &["A"];
const B: &[&str] = &["B"];
const AB: &[&str] = &["A", "B"];
const ANY: &[&str] = &[];

/// (MATCH sin RETURN, cláusulas para el oráculo, variables a..).
fn queries() -> Vec<(&'static str, Vec<Vec<Hop>>, usize)> {
    use Dir::*;
    vec![
        ("MATCH (a)-[:A]->(b)<-[:A]-(c)", vec![vec![(0, 1, A, Right), (2, 1, A, Right)]], 3),
        ("MATCH (a)-[:A]->(b)-[:A]->(c)", vec![vec![(0, 1, A, Right), (1, 2, A, Right)]], 3),
        ("MATCH (a)-[:A]->(b), (c)-[:A]->(d)", vec![vec![(0, 1, A, Right), (2, 3, A, Right)]], 4),
        ("MATCH (a)-[:A|B]->(b)-[:B]->(c)", vec![vec![(0, 1, AB, Right), (1, 2, B, Right)]], 3),
        ("MATCH (a)-->(b)-[:A]->(c)", vec![vec![(0, 1, ANY, Right), (1, 2, A, Right)]], 3),
        ("MATCH (a)-[:A]->(b)-[:B]->(c)", vec![vec![(0, 1, A, Right), (1, 2, B, Right)]], 3),
        (
            "MATCH (a)-[:A]->(b)-[:A]->(c)<-[:A]-(d)",
            vec![vec![(0, 1, A, Right), (1, 2, A, Right), (3, 2, A, Right)]],
            4,
        ),
        ("MATCH (a)-[x:A]->(b)<-[y:A]-(c)", vec![vec![(0, 1, A, Right), (2, 1, A, Right)]], 3),
        ("MATCH (a)<-[:A]-(b)-[:A]->(c)", vec![vec![(0, 1, A, Left), (1, 2, A, Right)]], 3),
        // Dos cláusulas: distintas dentro de cada una, no entre ellas.
        ("MATCH (a)-[:A]->(b) MATCH (c)-[:A]->(b)", vec![vec![(0, 1, A, Right)], vec![(2, 1, A, Right)]], 3),
        (
            "MATCH (a)-[:A]->(b)<-[:A]-(c) MATCH (c)-[:A]->(d)",
            vec![vec![(0, 1, A, Right), (2, 1, A, Right)], vec![(2, 3, A, Right)]],
            4,
        ),
        // Sin dirección (en grafos sin lazos; ver `undirected`).
        ("MATCH (a)-[:A]-(b)-[:A]-(c)", vec![vec![(0, 1, A, Both), (1, 2, A, Both)]], 3),
        ("MATCH (a)-[:A]-(b), (b)-[:A]-(c)", vec![vec![(0, 1, A, Both), (1, 2, A, Both)]], 3),
        ("MATCH (a)--(b)-[:B]-(c)", vec![vec![(0, 1, ANY, Both), (1, 2, B, Both)]], 3),
    ]
}

async fn check(loops: bool) {
    for seed in 1..=12u64 {
        let nodes = 4 + (seed as usize % 3);
        let graph = edges(seed, nodes, 9, loops);
        let g = build(&graph, nodes).await;
        for (m, clauses, vars) in queries() {
            let undirected = clauses.iter().flatten().any(|h| matches!(h.3, Dir::Both));
            if undirected && loops {
                continue;
            }
            let ret: Vec<String> = (0..vars).map(|i| format!("{}.n", VARS[i])).collect();
            let cypher = format!("{m} RETURN {}", ret.join(", "));
            let refs: Vec<&[Hop]> = clauses.iter().map(Vec::as_slice).collect();
            let want = oracle(&graph, &refs, vars);
            let got = run(&g, &cypher, vars).await;
            assert_eq!(got, want, "seed {seed}: {cypher}\nNQL: {}\nedges: {graph:?}", to_nql(&cypher).unwrap());
            // count(*) da el mismo número de filas.
            let r = g.execute_cypher(&format!("{m} RETURN count(*) AS c")).await.unwrap();
            assert_eq!(r.rows()[0].get("c"), Some(&PropertyValue::Int(want.len() as i64)), "seed {seed}: {m}");
        }
    }
}

/// Con aristas paralelas y lazos: patrones con dirección.
#[tokio::test]
async fn rows_match_distinct_edge_enumeration() {
    check(true).await;
}

/// Sin lazos: también los patrones sin dirección.
#[tokio::test]
async fn undirected_rows_match_distinct_edge_enumeration() {
    check(false).await;
}

/// El ejemplo de #545, en un zoo.
#[tokio::test]
async fn zoo_example() {
    let s = |v: &str| PropertyValue::String(v.into());
    let g = Graph::in_memory().await.unwrap();
    let ana = g.add_node(Node::new("Cuidador").with_property("nombre", s("ana"))).await.unwrap();
    let luis = g.add_node(Node::new("Cuidador").with_property("nombre", s("luis"))).await.unwrap();
    let michi = g.add_node(Node::new("Animal").with_property("nombre", s("michi"))).await.unwrap();
    g.add_edge(Edge::new(ana, michi, "CUIDA")).await.unwrap();
    g.add_edge(Edge::new(luis, michi, "CUIDA")).await.unwrap();
    g.add_edge(Edge::new(michi, michi, "JUEGA_CON")).await.unwrap();
    let names = |q: &'static str| {
        let g = &g;
        async move {
            let r = g.execute_cypher(q).await.unwrap();
            let mut v: Vec<String> = r
                .rows()
                .iter()
                .map(|row| {
                    r.columns
                        .iter()
                        .map(|c| match row.get(c) {
                            Some(PropertyValue::String(s)) => s.clone(),
                            other => format!("{other:?}"),
                        })
                        .collect::<Vec<_>>()
                        .join("-")
                })
                .collect();
            v.sort();
            v
        }
    };
    assert_eq!(
        names("MATCH (x)-[:CUIDA]->(m)<-[:CUIDA]-(y) RETURN x.nombre, y.nombre").await,
        ["ana-luis", "luis-ana"]
    );
    assert_eq!(
        names("MATCH (x)-[:CUIDA]-(m)-[:CUIDA]-(y) RETURN x.nombre, y.nombre").await,
        ["ana-luis", "luis-ana"]
    );
    assert!(names("MATCH (x)-[:JUEGA_CON]->(y)-[:JUEGA_CON]->(z) RETURN z.nombre").await.is_empty());
    assert_eq!(names("MATCH (x)-[:CUIDA]->(m)<-[:CUIDA]-(y) RETURN count(*)").await, ["Some(Int(2))"]);
    // Dos cláusulas: la misma relación puede ir en las dos.
    assert_eq!(
        names("MATCH (x)-[:CUIDA]->(m) MATCH (y)-[:CUIDA]->(m) RETURN x.nombre, y.nombre").await,
        ["ana-ana", "ana-luis", "luis-ana", "luis-luis"]
    );
    // `RETURN *` da las columnas de las variables del usuario.
    let r = g.execute_cypher("MATCH (x)-[:CUIDA]->(m)<-[:CUIDA]-(y) RETURN *").await.unwrap();
    assert_eq!(r.rows().len(), 2);
    assert!(r.columns.iter().all(|c| ["x.", "m.", "y."].iter().any(|p| c.starts_with(p))), "{:?}", r.columns);
}
