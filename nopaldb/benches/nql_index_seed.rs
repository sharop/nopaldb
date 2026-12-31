//! Un patrón con relaciones que arranca del índice de igualdad de su nodo
//! origen (#555).
//!
//! Escenario ficticio y determinista: `N` lectores en un anillo, cada uno
//! con cinco aristas `SIGUE` hacia los siguientes. `clave` es única y
//! `mitad` la comparte la mitad de la etiqueta. Los ids son al azar, así que
//! el orden de inserción no es el de los ids. Cada consulta se mide sobre el
//! mismo grafo sin índice y con índices hash en `clave` y `mitad`, y las
//! filas tienen que ser las mismas:
//!
//! - `node`: el nodo solo (ya usaba el índice; control);
//! - `hop_eq`, `hop_inline`: un salto desde una clave, en el `where` y en
//!   línea;
//! - `two_in`: dos saltos desde dos claves;
//! - `hop_id`: un salto desde un id (referencia: no recorre la etiqueta);
//! - `agg`: un salto agregado desde una clave;
//! - `half`: un salto desde la mitad de la etiqueta, contado; con el índice
//!   no debe ir más lento que el scan;
//! - `absent`: una clave que no existe.
//!
//! Imprime una tabla Markdown con filas y mediana en ms de cada lado. Las
//! cifras dependen de la máquina y no se guardan en el repo.
//!
//! Variables de entorno:
//!
//! - `NOPALDB_BENCH_SIZES` (`2000,20000,100000`): tamaños de la etiqueta;
//! - `NOPALDB_BENCH_REPS` (15): repeticiones por consulta, tras 2 de
//!   calentamiento.
//!
//! Uso: `make bench BENCH=nql_index_seed`.

use std::time::Instant;

use nopaldb::index::IndexType;
use nopaldb::{Edge, Graph, Node, NodeId, PropertyValue as V};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

fn env(name: &str, default: usize) -> usize {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

async fn ring(n: usize) -> nopaldb::Result<(Graph, Vec<NodeId>)> {
    let mut rng = StdRng::seed_from_u64(555);
    let g = Graph::in_memory().await?;
    let ids: Vec<NodeId> = (0..n).map(|_| NodeId::from_u128(rng.random())).collect();
    let nodes = ids.iter().enumerate().map(|(i, id)| {
        let mut node = Node::new("Lector").with_property("clave", V::Int(i as i64)).with_property("mitad", V::Bool(i % 2 == 0));
        node.id = *id;
        node
    });
    g.add_nodes_batch(nodes.collect()).await?;
    let edges: Vec<Edge> = (0..n).flat_map(|i| (1..=5).map(move |j| (i, (i + j) % n))).map(|(a, b)| Edge::new(ids[a], ids[b], "SIGUE")).collect();
    for chunk in edges.chunks(50_000) {
        g.add_edges_batch(chunk.to_vec()).await?;
    }
    Ok((g, ids))
}

/// Las filas de `q` y la mediana de `reps` corridas, en ms.
async fn measure(g: &Graph, q: &str, reps: usize) -> nopaldb::Result<(String, usize, f64)> {
    let first = g.execute_nql(q).await?;
    let rows = format!("{:?}", first.rows().iter().map(|r| format!("{:?}", r.values.iter().collect::<std::collections::BTreeMap<_, _>>())).collect::<Vec<_>>());
    let n = first.rows().len();
    g.execute_nql(q).await?;
    let mut ms = Vec::with_capacity(reps);
    for _ in 0..reps {
        let t = Instant::now();
        std::hint::black_box(g.execute_nql(q).await?);
        ms.push(t.elapsed().as_secs_f64() * 1e3);
    }
    ms.sort_by(|a, b| a.total_cmp(b));
    Ok((rows, n, ms[reps / 2]))
}

#[tokio::main]
async fn main() -> nopaldb::Result<()> {
    let sizes: Vec<usize> = std::env::var("NOPALDB_BENCH_SIZES")
        .unwrap_or_else(|_| "2000,20000,100000".into())
        .split(',')
        .filter_map(|s| s.trim().parse().ok())
        .collect();
    let reps = env("NOPALDB_BENCH_REPS", 15).max(1);
    println!("{reps} repeticiones; mediana en ms\n");
    println!("| lectores | consulta | filas | sin índice | con índice |");
    println!("|---:|---|---:|---:|---:|");
    for n in sizes {
        let (g, ids) = ring(n).await?;
        let queries = [
            ("node", "find a.clave from (a:Lector) where a.clave = 77".to_string()),
            ("hop_eq", "find b.clave from (a:Lector)-[:SIGUE]->(b:Lector) where a.clave = 77".into()),
            ("hop_inline", "find b.clave from (a:Lector {clave: 77})-[:SIGUE]->(b:Lector)".into()),
            ("two_in", "find c.clave from (a:Lector)-[:SIGUE]->(b:Lector)-[:SIGUE]->(c:Lector) where a.clave in [77, 78]".into()),
            ("hop_id", format!("find b.clave from (a:Lector)-[:SIGUE]->(b:Lector) where a.id = '{}'", ids[77 % n])),
            ("agg", "find a.clave, count(b) from (a:Lector)-[:SIGUE]->(b:Lector) where a.clave = 77 group by a.clave".into()),
            ("half", "find count(b) from (a:Lector)-[:SIGUE]->(b:Lector) where a.mitad = true".into()),
            ("absent", "find b.clave from (a:Lector)-[:SIGUE]->(b:Lector) where a.clave = -1".into()),
        ];
        let mut scan = Vec::new();
        for (_, q) in &queries {
            scan.push(measure(&g, q, reps).await?);
        }
        let clave = g.create_index("Lector", "clave", IndexType::Hash).await?;
        let mitad = g.create_index("Lector", "mitad", IndexType::Hash).await?;
        for ((name, q), (want, rows, before)) in queries.iter().zip(&scan) {
            let (got, _, after) = measure(&g, q, reps).await?;
            assert_eq!(&got, want, "{name}: las filas cambian con el índice");
            println!("| {n} | {name} | {rows} | {before:.3} | {after:.3} |");
        }
        g.drop_index(&clave).await?;
        g.drop_index(&mitad).await?;
    }
    Ok(())
}
