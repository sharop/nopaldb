//! Patrones de dos saltos por un nodo compartido (#535).
//!
//! Mide las consultas NQL cuyo costo depende de cómo se expande el segundo
//! salto: dos aristas que salen del mismo nodo (`(i)<-(r)->(j)`) o que
//! llegan a él (`(r)->(i)<-(s)`), con una condición entre los extremos. Con
//! un nodo intermedio de grado `d`, la expansión ingenua produce `d²`
//! caminos antes de aplicar la condición.
//!
//! Escenario ficticio y determinista: lectores de una revista y sus números.
//! Cada número tiene entre 2 y 7 lectores (`READS`) y un editor (`EDITS`),
//! que es uno de ellos. Las consultas:
//!
//! - `degree`: números por lector (un salto, control);
//! - `pairs`: pares de lectores del mismo número y cuántos comparten;
//! - `consecutive`: números consecutivos con lectores en común, como cadena
//!   y como dos patrones;
//! - `fan`: por número, cuántos caminos de dos saltos salen de él (agrega
//!   todos los caminos, sin `where`);
//! - `size`: lectores por número (un salto, control);
//! - `editor`: números por editor (un salto, control);
//! - `editor_run`: el mismo editor en dos números consecutivos;
//! - `consecutive_from_one`: `consecutive` desde un solo número;
//! - `fan_all_equal`: `fan` con una igualdad entre los extremos que todos
//!   los caminos cumplen;
//! - `degree_from_one`: `degree` desde un solo lector, cuyo costo no debe
//!   crecer con el grafo (#553).
//!
//! Después, un barrido por grado: grupos de 4 lectores que reaparecen cada
//! `G` números y nunca en dos consecutivos, así que `consecutive` da cero
//! filas con `4 × números × grado` caminos de dos saltos. El barrido corre la
//! consulta como cadena y como dos patrones, que se unen por hash (#349).
//!
//! Imprime una tabla Markdown con filas, mediana y p95 en ms, y
//! `bindings_examined` del `profile`. Las cifras dependen de la máquina y no
//! se guardan en el repo.
//!
//! Variables de entorno:
//!
//! - `NOPALDB_BENCH_READERS` (400) y `NOPALDB_BENCH_ISSUES` (1200);
//! - `NOPALDB_BENCH_REPS` (15): repeticiones por consulta, tras 2 de
//!   calentamiento.
//!
//! Uso: `make bench BENCH=nql_two_hops`.

use std::time::Instant;

use nopaldb::{Edge, Graph, Node, NqlResult, PropertyValue as V};
use rand::rngs::StdRng;
use rand::seq::IndexedRandom;
use rand::{Rng, SeedableRng};

fn env(name: &str, default: usize) -> usize {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

const QUERIES: [(&str, &str); 11] = [
    ("degree", "find r.code, count(i) from (r:Reader)-[:READS]->(i:Issue)"),
    (
        "pairs",
        "find r.code, s.code, count(i) from (r:Reader)-[:READS]->(i:Issue)<-[:READS]-(s:Reader) where r.code < s.code",
    ),
    (
        "consecutive",
        "find i.num, j.num, count(r) from (i:Issue)<-[:READS]-(r:Reader)-[:READS]->(j:Issue) where j.num = i.num + 1",
    ),
    (
        "consecutive (2 patterns)",
        "find i.num, j.num, count(r) from (i:Issue)<-[:READS]-(r:Reader), (r)-[:READS]->(j:Issue) where j.num = i.num + 1",
    ),
    ("fan", "find i.num, count(*) from (i:Issue)<-[:READS]-(r:Reader)-[:READS]->(j:Issue)"),
    ("size", "find i.num, count(r) from (r:Reader)-[:READS]->(i:Issue)"),
    ("editor", "find r.code, count(i) from (r:Reader)-[:EDITS]->(i:Issue)"),
    (
        "editor_run",
        "find i.num, j.num, r.code from (i:Issue)<-[:EDITS]-(r:Reader)-[:EDITS]->(j:Issue) where j.num = i.num + 1",
    ),
    (
        "consecutive_from_one",
        "find i.num, j.num, count(r) from (i:Issue)<-[:READS]-(r:Reader)-[:READS]->(j:Issue) where i.num = 600 and j.num = i.num + 1",
    ),
    (
        "fan_all_equal",
        "find i.num, count(*) from (i:Issue)<-[:READS]-(r:Reader)-[:READS]->(j:Issue) where j.num * 0 = i.num * 0",
    ),
    ("degree_from_one", "find r.code, count(i) from (r:Reader {code: 'r00010'})-[:READS]->(i:Issue)"),
];

async fn magazine(readers: usize, issues: usize) -> nopaldb::Result<Graph> {
    let mut rng = StdRng::seed_from_u64(7);
    let g = Graph::in_memory().await?;
    let mut ids = Vec::with_capacity(readers);
    for k in 0..readers {
        ids.push(g.add_node(Node::new("Reader").with_property("code", V::String(format!("r{k:05}")))).await?);
    }
    for n in 1..=issues {
        let issue = g.add_node(Node::new("Issue").with_property("num", V::Int(n as i64))).await?;
        let size = rng.random_range(2..=7);
        let group: Vec<_> = ids.choose_multiple(&mut rng, size).copied().collect();
        for r in &group {
            g.add_edge(Edge::new(*r, issue, "READS")).await?;
        }
        g.add_edge(Edge::new(*group.choose(&mut rng).unwrap(), issue, "EDITS")).await?;
    }
    Ok(g)
}

/// Grupos de 4 lectores; el grupo `n % groups` lee el número `n`.
async fn rotation(groups: usize, issues: usize) -> nopaldb::Result<Graph> {
    let g = Graph::in_memory().await?;
    let mut ids = Vec::with_capacity(4 * groups);
    for k in 0..4 * groups {
        ids.push(g.add_node(Node::new("Reader").with_property("code", V::String(format!("r{k:05}")))).await?);
    }
    for n in 0..issues {
        let issue = g.add_node(Node::new("Issue").with_property("num", V::Int(n as i64 + 1))).await?;
        let start = 4 * (n % groups);
        for r in &ids[start..start + 4] {
            g.add_edge(Edge::new(*r, issue, "READS")).await?;
        }
    }
    Ok(g)
}

struct Row {
    rows: usize,
    median: f64,
    p95: f64,
    examined: String,
}

async fn measure(g: &Graph, q: &str, reps: usize) -> nopaldb::Result<Row> {
    let mut rows = 0;
    for _ in 0..2 {
        rows = g.execute_nql(q).await?.rows().len();
    }
    let mut ms = Vec::with_capacity(reps);
    for _ in 0..reps {
        let t = Instant::now();
        let n = g.execute_nql(q).await?.rows().len();
        ms.push(t.elapsed().as_secs_f64() * 1e3);
        assert_eq!(n, rows, "{q}");
    }
    ms.sort_by(|a, b| a.total_cmp(b));
    let examined = match g.execute_statement(&format!("profile {q}")).await? {
        NqlResult::Profile(p) => p
            .path_metrics
            .as_ref()
            .and_then(|m| m.as_object())
            .and_then(|f| f.iter().find(|(k, _)| k == "bindings_examined"))
            .map(|(_, v)| match v {
                V::Int(n) => n.to_string(),
                other => format!("{other:?}"),
            })
            .unwrap_or_else(|| "-".into()),
        _ => "-".into(),
    };
    Ok(Row { rows, median: ms[reps / 2], p95: ms[(reps * 95).div_ceil(100) - 1], examined })
}

#[tokio::main]
async fn main() -> nopaldb::Result<()> {
    let readers = env("NOPALDB_BENCH_READERS", 400);
    let issues = env("NOPALDB_BENCH_ISSUES", 1200);
    let reps = env("NOPALDB_BENCH_REPS", 15).max(1);

    let g = magazine(readers, issues).await?;
    println!("{readers} lectores, {issues} números, {reps} repeticiones\n");
    println!("| consulta | filas | mediana ms | p95 ms | bindings_examined |");
    println!("|---|---:|---:|---:|---:|");
    for (name, q) in QUERIES {
        let r = measure(&g, q, reps).await?;
        println!("| {name} | {} | {:.2} | {:.2} | {} |", r.rows, r.median, r.p95, r.examined);
    }

    println!("\nBarrido por grado (`consecutive`, cero filas, como cadena y como dos patrones)\n");
    println!("| grado | caminos de dos saltos | mediana ms | p95 ms | bindings_examined |");
    println!("|---:|---:|---:|---:|---:|");
    for groups in [300, 150, 60, 30] {
        let g = rotation(groups, issues).await?;
        let degree = issues / groups;
        for (name, q) in [QUERIES[2], QUERIES[3]] {
            let r = measure(&g, q, reps).await?;
            assert_eq!(r.rows, 0, "{q}");
            println!("| {degree} ({name}) | {} | {:.2} | {:.2} | {} |", 4 * issues * degree, r.median, r.p95, r.examined);
        }
    }
    Ok(())
}
