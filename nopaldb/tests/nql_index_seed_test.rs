// tests/nql_index_seed_test.rs
//
// Un patrón con relaciones arranca del índice de igualdad de su nodo origen
// (#555) en vez de recorrer la etiqueta. Las filas, su orden y los errores
// tienen que ser los del scan.
//
// La referencia es la misma consulta sobre el mismo grafo sin el índice: se
// crea, se compara y se borra, así que los ids, las aristas y su orden son
// los mismos. Los ids se eligen al azar para que el orden de inserción no
// sea el de los ids, que es el del scan.
//
// Dominio ficticio: piezas de un taller (`Pieza`), unidas por `R` y `T`,
// con otras etiquetas que comparten valores.

use nopaldb::index::IndexType;
use nopaldb::types::{Edge, Node, NodeId, NodeKind, PropertyValue as V};
use nopaldb::{CandidateSet, Graph, NqlResult, QueryScope};

fn lcg(seed: u64) -> impl FnMut(usize) -> usize {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    move |m| {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((state >> 33) as usize) % m
    }
}

/// Valores de `k`: enteros, sus decimales, un texto que parece número,
/// nulo, ausente y -0.0.
fn k_value(i: usize) -> Option<V> {
    match i % 9 {
        0 => Some(V::Int(0)),
        1 => Some(V::Int(1)),
        2 => Some(V::Float(1.0)),
        3 => Some(V::Int(2)),
        4 => Some(V::String("1".into())),
        5 => Some(V::Null),
        6 => None,
        7 => Some(V::Float(-0.0)),
        _ => Some(V::Int(1)),
    }
}

/// Entre 10 y 17 piezas, dos nodos `Otra` con los mismos valores, un nodo
/// de clase `Pieza`, y aristas con lazos y repetidas. Ids al azar.
async fn build(seed: u64) -> (Graph, Vec<NodeId>) {
    let mut next = lcg(seed);
    let graph = Graph::in_memory().await.unwrap();
    let mut ids = Vec::new();
    let add = |label: &str, k: Option<V>, kind: NodeKind, next: &mut dyn FnMut(usize) -> usize| {
        let mut n = Node::new(label);
        n.id = NodeId::from_u128(((next(1 << 30) as u128) << 64) | next(1 << 30) as u128 | 1 << 120);
        n.kind = kind;
        if let Some(v) = k {
            n = n.with_property("k", v);
        }
        n = n.with_property("j", V::Int(next(3) as i64));
        if next(3) == 0 {
            n = n.with_property("x", V::String("t".into()));
        } else {
            n = n.with_property("x", V::Int(next(4) as i64));
        }
        n
    };
    let pieces = 10 + next(8);
    let mut nodes = Vec::new();
    for _ in 0..pieces {
        let k = k_value(next(9));
        nodes.push(add("Pieza", k, NodeKind::Individual, &mut next));
    }
    for i in 0..2 {
        nodes.push(add("Otra", k_value(i + 1), NodeKind::Individual, &mut next));
    }
    nodes.push(add("Pieza", Some(V::Int(1)), NodeKind::Class, &mut next));
    for n in nodes {
        ids.push(graph.add_node(n).await.unwrap());
    }
    let mut edges = 0;
    while edges < 3 * ids.len() {
        let (a, b) = (next(ids.len()), next(ids.len()));
        let ty = if next(4) == 0 { "T" } else { "R" };
        graph.add_edge(Edge::new(ids[a], ids[b], ty).with_property("w", V::Int(next(3) as i64))).await.unwrap();
        edges += 1;
    }
    (graph, ids)
}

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

/// Consultas que deben arrancar del índice de `Pieza.k`.
const SEEKS: &[&str] = &[
    "find a.id, b.id from (a:Pieza)-[:R]->(b) where a.k = 1",
    "find a.id, b.id from (a:Pieza)-[:R]->(b) where a.k = 1.0",
    "find a.id, b.id from (a:Pieza)-[:R]->(b) where a.k in [2, 1, 1, 1.0, 0]",
    "find a.id, b.id from (a:Pieza {k: 1})-[:R]->(b)",
    "find a.id, b.id from (a:Pieza {k: 1.0, j: 2})-[:R]->(b)",
    "find a.id, b.id from (a:Pieza)<-[:R]-(b) where a.k = 1",
    "find a.id, b.id from (a:Pieza)-[:R]-(b) where a.k = 0",
    "find a.id, b.id from (a:Pieza)-[:R|T]->(b) where a.k = -0.0",
    "find a.id, r.w, b.id from (a:Pieza)-[r:R]->(b) where a.k = 1 and r.w > 0",
    "find a.id, b.id from (a:Pieza)-[:R]->(b:Pieza) where a.k = 1 and b.k = 1",
    "find a.id, b.id from (a:Pieza)-[:R]->(b) where b.j = 1 and a.k = 1",
    "find a.id, b.id from (a:Pieza)-[:R]->(b) where a.k = null",
    "find a.id, b.id from (a:Pieza)-[:R]->(b) where a.k = '1'",
    "find a.id, b.id from (a:Pieza)-[:R]->(b) where a.k = 77",
    "find a.id, b.id, c.id from (a:Pieza)-[:R]->(b)-[:R]->(c) where a.k in [1, 2]",
    "find a.id, c.id from (a:Pieza)-[:R]->(b)-[:T]->(c) where a.k = 1 and c.j = a.j",
    "find a.id, b.id from (a:Pieza)-[:R]->{1,2}(b) where a.k = 1",
    "find a.k, count(b) from (a:Pieza)-[:R]->(b) where a.k in [1, 2] group by a.k",
    "find count(*) from (a:Pieza)-[:R]->(b) where a.k = 1",
    "find distinct b.id from (a:Pieza)-[:R]->(b) where a.k = 1 limit 2",
    "find a.id, b.id from (a:Pieza)-[:R]->(b) where a.k = 1 order by b.j limit 3 offset 1",
    "find a.id, b.id from (a:Pieza)-[:R]->(b) where a.k = 1 and is_class(a)",
    "find a.id, b.id from (a:Pieza)-[:R]->(b) where a.k = 1 and b.x / 0 > 1",
    "find a.id, b.id from (a:Pieza)-[:R]->(b) where a.x / 0 > 1 and a.k = 1",
    "find a.id, b.id from (a:Pieza)-[:R]->(b) where a.x + 1 > 1 and a.k = 1",
    "find a.id, b.id from (a:Pieza)-[:R]->(b) where a.x > 1 and a.k = 1",
    "find a.id, b.id from (a:Pieza)-[:R]->(b) where a.k = 1 and a.x > 1",
    "find a.id, b.id from (a:Pieza)-[:R]->(b) where a.x = 't' and a.k in [1, 2]",
    // La VM de caminos: el mapa en línea siembra igual.
    "find b.id, path_eval(\"n\") as n from (a:Pieza {k: 1})-[:R]->{1,2}(b) init \"n = 0\" gather \"n = n + 1\"",
];

/// Varios patrones: alguno arranca del índice.
const MULTI: &[&str] = &[
    "find a.id, c.id from (a:Pieza)-[:R]->(b), (c:Pieza)-[:T]->(b) where a.k = 1 and c.k = 2",
    "find a.id, c.id from (a:Pieza)-[:R]->(b), (c:Pieza) where a.k = 1 and c.k in [0, 2]",
    "find a.id, c.id from (a:Pieza), (c:Pieza) where a.k = 1 and c.k = 2",
    "find a.id, b.id from (a:Pieza)-[:R]->(b), (b)-[:R]->(a) where a.k = 1",
    "find a.id, c.id from (a:Pieza {k: 1}), (c:Otra {k: 1})",
];

/// No deben usar el índice: la igualdad no es una parte del `and` raíz
/// sobre el origen, o no es de un valor escalar.
const SCANS: &[&str] = &[
    "find a.id, b.id from (a:Pieza)-[:R]->(b) where a.k = 1 or a.k = 2",
    "find a.id, b.id from (a:Pieza)-[:R]->(b) where not (a.k = 1)",
    "find a.id, b.id from (a:Pieza)-[:R]->(b) where a.k not in [1]",
    "find a.id, b.id from (a:Pieza)-[:R]->(b) where a.k > 0",
    "find a.id, b.id from (a:Pieza)-[:R]->(b:Pieza) where b.k = 1",
    "find a.id, b.id from (a)-[:R]->(b) where a.k = 1",
    "find a.id, b.id from (a:Pieza)-[:R]->(b) where a.k = [1]",
    // Con la VM de caminos el WHERE usa otro evaluador: no siembra.
    "find b.id, path_eval(\"n\") as n from (a:Pieza)-[:R]->{1,2}(b) where a.k = 1 init \"n = 0\" gather \"n = n + 1\"",
];

/// Las consultas, sus filas sin índice, y con cada tipo de índice.
async fn compare(g: &Graph, queries: &[&str], seek: bool, context: &str) {
    let mut want = Vec::new();
    for q in queries {
        want.push(run(g, q).await);
    }
    for ty in [IndexType::Hash, IndexType::BTree] {
        let index = g.create_index("Pieza", "k", ty.clone()).await.unwrap();
        for (q, want) in queries.iter().zip(&want) {
            let plan = explain(g, q).await;
            // Un índice sin candidatos también se consulta; el scan confirma el cero.
            let used = plan.contains("INDEX SEEK") || plan.contains("gives no candidates");
            assert_eq!(used, seek, "{context} {ty:?}: {q}\n{plan}");
            assert_eq!(&run(g, q).await, want, "{context} {ty:?}: {q}\n{plan}");
        }
        g.drop_index(&index).await.unwrap();
    }
}

#[tokio::test]
async fn the_index_gives_the_rows_of_the_scan_in_its_order() {
    let mut rows = 0;
    for seed in 0..30 {
        let (g, _) = build(seed).await;
        compare(&g, SEEKS, true, &format!("seed {seed}")).await;
        compare(&g, MULTI, true, &format!("seed {seed}")).await;
        compare(&g, SCANS, false, &format!("seed {seed}")).await;
        for q in SEEKS {
            rows += run(&g, q).await.map(|r| r.1.len()).unwrap_or(0);
        }
    }
    // Las comparaciones tienen filas de verdad, no solo resultados vacíos.
    assert!(rows > 1000, "{rows}");
}

#[tokio::test]
async fn the_errors_are_those_of_the_scan() {
    // `a.x / 0` falla con un texto; `a.k = 1` va antes en el filtro del
    // origen en ambos caminos, así que el resultado es el mismo.
    let mut errors = 0;
    for seed in 0..30 {
        let (g, _) = build(seed).await;
        let q = "find a.id from (a:Pieza)-[:R]->(b) where b.x / 0 > 1 and a.k = 1";
        if run(&g, q).await.is_err() {
            errors += 1;
        }
        compare(&g, &[q], true, &format!("seed {seed}")).await;
    }
    assert!(errors > 0, "ninguna semilla produjo un error: la prueba no prueba nada");
}

#[tokio::test]
async fn numbers_null_and_absent_find_what_equality_finds() {
    let g = Graph::in_memory().await.unwrap();
    let target = g.add_node(Node::new("Destino")).await.unwrap();
    let values: &[(u128, Option<V>)] = &[
        (40, Some(V::Int(3))),
        (20, Some(V::Float(3.0))),
        (60, Some(V::String("3".into()))),
        (10, Some(V::Null)),
        (30, None),
        (70, Some(V::Float(-0.0))),
        (80, Some(V::Int(0))),
        (90, Some(V::Int(9_007_199_254_740_993))),
        (100, Some(V::Int(9_007_199_254_740_992))),
        (110, Some(V::Float(9_007_199_254_740_992.0))),
        (120, Some(V::Int(i64::MAX))),
        (130, Some(V::Float(9_223_372_036_854_775_807.0))),
    ];
    for (id, value) in values {
        let mut n = Node::new("Pieza");
        n.id = NodeId::from_u128(*id);
        if let Some(v) = value {
            n = n.with_property("k", v.clone());
        }
        let id = g.add_node(n).await.unwrap();
        g.add_edge(Edge::new(id, target, "R")).await.unwrap();
    }
    let qs: &[(&str, usize)] = &[
        ("find a.id from (a:Pieza)-[:R]->(b) where a.k = 3", 2),
        ("find a.id from (a:Pieza)-[:R]->(b) where a.k in [3.0, 3, 3]", 2),
        ("find a.id from (a:Pieza {k: 3.0})-[:R]->(b)", 2),
        ("find a.id from (a:Pieza)-[:R]->(b) where a.k in [0, -0.0]", 2),
        ("find a.id from (a:Pieza)-[:R]->(b) where a.k = null", 1),
        ("find a.id from (a:Pieza)-[:R]->(b) where a.k = '3'", 1),
        ("find a.id from (a:Pieza)-[:R]->(b) where a.k = 9007199254740993", 1),
        ("find a.id from (a:Pieza)-[:R]->(b) where a.k = 9007199254740992.0", 2),
        ("find a.id from (a:Pieza)-[:R]->(b) where a.k = 9223372036854775807", 1),
    ];
    for (q, n) in qs {
        assert_eq!(run(&g, q).await.unwrap().1.len(), *n, "{q}");
    }
    let queries: Vec<&str> = qs.iter().map(|(q, _)| *q).collect();
    compare(&g, &queries, true, "values").await;
    // Las dos semillas de `3` salen en orden de id (20, 40), no en el de
    // inserción (40, 20).
    let ids: Vec<String> = run(&g, qs[0].0).await.unwrap().1.into_iter().map(|r| r[0].clone()).collect();
    assert_eq!(ids, [NodeId::from_u128(20), NodeId::from_u128(40)].map(|i| format!("{:?}", V::String(i.to_string()))));
}

/// Con el índice ya creado, después de cada cambio, las filas con el índice
/// son las del scan sobre el mismo grafo.
async fn check_live(g: &Graph, index: &str, ty: &IndexType, step: &str) -> String {
    let queries = [
        "find a.id, b.id from (a:Pieza)-[:R]->(b) where a.k = 1",
        "find a.id, b.id from (a:Pieza)-[:R]->(b) where a.k in [1, 2]",
        "find a.id, b.id from (a:Pieza {k: 2})-[:R]->(b)",
        "find a.id, c.id from (a:Pieza)-[:R]->(b), (c:Pieza) where a.k = 1 and c.k = 2",
    ];
    let mut got = Vec::new();
    for q in queries {
        assert!(explain(g, q).await.contains("INDEX SEEK"), "{step}: {q}");
        got.push(run(g, q).await);
    }
    g.drop_index(index).await.unwrap();
    for (q, got) in queries.iter().zip(&got) {
        assert_eq!(got, &run(g, q).await, "{ty:?} after {step}: {q}");
    }
    g.create_index("Pieza", "k", ty.clone()).await.unwrap()
}

#[tokio::test]
async fn the_index_stays_right_after_writes() {
    for ty in [IndexType::Hash, IndexType::BTree] {
        let (g, ids) = build(7).await;
        let mut index = g.create_index("Pieza", "k", ty.clone()).await.unwrap();
        index = check_live(&g, &index, &ty, "create").await;

        // `update` por NQL cambia el valor de unas piezas.
        g.execute_statement("update (a:Pieza) set a.k = 2 where a.k = 1 and a.j = 0").await.unwrap();
        g.execute_statement("update (a:Pieza) set a.k = 1 where a.k = 0").await.unwrap();
        index = check_live(&g, &index, &ty, "update").await;

        // Sobrescribir un nodo: otro valor, y otra etiqueta.
        let mut moved = g.get_node(ids[0]).await.unwrap();
        moved.properties.insert("k".into(), V::Int(1));
        g.add_node(moved.clone()).await.unwrap();
        moved.label = "Otra".into();
        g.add_node(moved).await.unwrap();
        let mut back = g.get_node(ids[ids.len() - 2]).await.unwrap();
        back.label = "Pieza".into();
        back.properties.insert("k".into(), V::Int(2));
        g.add_node(back).await.unwrap();
        index = check_live(&g, &index, &ty, "overwrite").await;

        // Borrar nodos.
        g.delete_node(ids[1]).await.unwrap();
        g.delete_node(ids[2]).await.unwrap();
        index = check_live(&g, &index, &ty, "delete").await;

        // Una transacción que se revierte no deja nada.
        let mut tx = g.begin_transaction().await.unwrap();
        let ghost = tx.add_node(Node::new("Pieza").with_property("k", V::Int(1))).await.unwrap();
        tx.rollback_async().await.unwrap();
        assert!(g.get_nodes(&[ghost]).await.unwrap()[0].is_none());
        let q = "find a.id from (a:Pieza) where a.k = 1";
        assert!(!run(&g, q).await.unwrap().1.iter().any(|r| r[0].contains(&ghost.to_string())));
        index = check_live(&g, &index, &ty, "rollback").await;

        // Carga masiva de nodos con su arista.
        let fresh: Vec<Node> = (0..20).map(|i| Node::new("Pieza").with_property("k", V::Int(i % 3))).collect();
        let fresh = g.add_nodes_batch(fresh).await.unwrap();
        let edges: Vec<Edge> = fresh.iter().map(|id| Edge::new(*id, ids[3], "R")).collect();
        g.add_edges_batch(edges).await.unwrap();
        index = check_live(&g, &index, &ty, "batch").await;
        g.drop_index(&index).await.unwrap();
    }
}

#[tokio::test]
async fn the_universe_still_decides() {
    let g = Graph::in_memory().await.unwrap();
    let a = g.add_node(Node::new("Pieza").with_property("k", V::Int(1))).await.unwrap();
    let b = g.add_node(Node::new("Destino")).await.unwrap();
    g.add_edge(Edge::new(a, b, "R")).await.unwrap();
    let rows = |r: NqlResult| match r {
        NqlResult::Query(r) => r.rows().len(),
        other => panic!("{other:?}"),
    };
    let q = "find a.id, b.id from (a:Pieza)-[:R]->(b:Destino) where a.k = 1";
    let scopes = [
        (QueryScope { within: Some(CandidateSet::ids([b])), edge_filter: None }, 0),
        (QueryScope { within: Some(CandidateSet::ids([a, b])), edge_filter: None }, 1),
        (QueryScope::default(), 1),
    ];
    for (scope, n) in &scopes {
        assert_eq!(rows(g.execute_statement_scoped(q, scope).await.unwrap()), *n);
    }
    let index = g.create_index("Pieza", "k", IndexType::Hash).await.unwrap();
    assert!(explain(&g, q).await.contains("INDEX SEEK"));
    for (scope, n) in &scopes {
        assert_eq!(rows(g.execute_statement_scoped(q, scope).await.unwrap()), *n);
    }
    g.drop_index(&index).await.unwrap();
}

#[tokio::test]
async fn at_timestamp_reads_the_past_not_the_index() {
    let g = Graph::in_memory().await.unwrap();
    let target = g.add_node(Node::new("Destino")).await.unwrap();
    let mut ids = Vec::new();
    for k in [1, 1, 2] {
        let id = g.add_node(Node::new("Pieza").with_property("k", V::Int(k))).await.unwrap();
        g.add_edge(Edge::new(id, target, "R")).await.unwrap();
        ids.push(id);
    }
    let q = "find a.id from (a:Pieza)-[:R]->(b) where a.k = 1";
    let before = run(&g, q).await.unwrap();
    assert_eq!(before.1.len(), 2);
    let ts = g.last_commit_timestamp();
    g.create_index("Pieza", "k", IndexType::Hash).await.unwrap();
    // El presente cambia: una pieza deja de valer 1 y otra empieza.
    let mut n = g.get_node(ids[0]).await.unwrap();
    n.properties.insert("k".into(), V::Int(5));
    g.add_node(n).await.unwrap();
    let mut n = g.get_node(ids[2]).await.unwrap();
    n.properties.insert("k".into(), V::Int(1));
    g.add_node(n).await.unwrap();
    assert!(explain(&g, q).await.contains("INDEX SEEK"));
    assert_ne!(run(&g, q).await.unwrap(), before);
    let past = format!("{q} at timestamp {ts}");
    assert_eq!(run(&g, &past).await.unwrap(), before);
    assert!(!explain(&g, &past).await.contains("INDEX SEEK"));
}

#[tokio::test]
async fn explain_names_the_index_or_says_why_not() {
    let (g, _) = build(3).await;
    let one = "find a.id, b.id from (a:Pieza)-[:R]->(b) where a.k = 1";
    let two = "find a.id, b.id, c.id from (a:Pieza)-[:R]->(b)-[:R]->(c) where a.k in [1, 2]";
    let multi = "find a.id, c.id from (a:Pieza)-[:R]->(b), (c:Otra) where a.k = 1 and c.k = 1";
    let plain = "find a.id, b.id from (a:Pieza)-[:R]->(b) where a.j > 0";

    // Sin índice: el motivo, y el resto del plan como antes.
    let plan = explain(&g, one).await;
    assert!(plan.contains("Strategy: PATTERN PIPELINE\n"), "{plan}");
    assert!(plan.contains("Seed: LABEL SCAN; no equality index (hash or btree) on Pieza.k"), "{plan}");
    let before_plain = explain(&g, plain).await;
    assert!(!before_plain.contains("Seed:"), "{before_plain}");

    let index = g.create_index("Pieza", "k", IndexType::Hash).await.unwrap();
    let plan = explain(&g, one).await;
    assert!(plan.contains("Strategy: PATTERN PIPELINE (seed: INDEX SEEK)"), "{plan}");
    assert!(plan.contains(&format!("Seed: INDEX SEEK ({index}) on Pieza.k from the WHERE,")), "{plan}");
    let plan = explain(&g, two).await;
    assert!(plan.contains("Strategy: PATTERN PIPELINE (seed: INDEX SEEK, hops: 2)"), "{plan}");
    let plan = explain(&g, "find a.id, b.id from (a:Pieza {k: 1})-[:R]->(b)").await;
    assert!(plan.contains("from the inline properties"), "{plan}");
    let plan = explain(&g, multi).await;
    assert!(plan.contains(&format!("Pattern 1 seed: INDEX SEEK ({index}) on Pieza.k")), "{plan}");
    assert!(plan.contains("Pattern 2 seed: LABEL SCAN; no equality index (hash or btree) on Otra.k"), "{plan}");
    // Una consulta sin igualdad sobre el origen no cambia su texto.
    assert_eq!(explain(&g, plain).await, before_plain);
    let plan = explain(&g, one).await;
    assert!(plan.contains(", candidates: "), "{plan}");
    assert!(plan.contains(", in id order\n"), "{plan}");
}

#[tokio::test]
async fn a_value_the_index_does_not_have_is_confirmed_by_the_scan() {
    let (g, _) = build(5).await;
    let q = "find a.id, b.id from (a:Pieza)-[:R]->(b) where a.k = 77";
    let want = run(&g, q).await;
    g.create_index("Pieza", "k", IndexType::Hash).await.unwrap();
    let plan = explain(&g, q).await;
    assert!(plan.contains("Seed: LABEL SCAN; the index Pieza_k gives no candidates, and the scan confirms it"), "{plan}");
    assert!(!plan.contains("INDEX SEEK"), "{plan}");
    assert_eq!(run(&g, q).await, want);
}

#[tokio::test]
async fn explain_does_not_claim_the_index_when_an_id_seeds_the_pattern() {
    let (g, ids) = build(9).await;
    g.create_index("Pieza", "k", IndexType::Hash).await.unwrap();
    // El segundo patrón arranca por su id: la semilla es la lectura puntual.
    let q = format!(
        "find a.id, c.id from (a:Otra)-[:R]->(b), (c:Pieza)-[:R]->(d) where c.id = '{}' and c.k = 1",
        ids[0]
    );
    let plan = explain(&g, &q).await;
    assert!(!plan.contains("INDEX SEEK"), "{plan}");
    assert!(!plan.contains("Pattern 2 seed"), "{plan}");
}

#[tokio::test]
async fn a_reopened_base_rebuilds_the_index_and_seeds_the_same_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("taller");
    let queries = [
        "find a.id, b.id from (a:Pieza)-[:R]->(b) where a.k = 1",
        "find a.id, b.id, c.id from (a:Pieza)-[:R]->(b)-[:R]->(c) where a.k in [1, 2]",
        "find a.id, c.id from (a:Pieza)-[:R]->(b), (c:Pieza {k: 2})",
    ];
    let mut want = Vec::new();
    let ids;
    {
        let g = Graph::open(&path).await.unwrap();
        let (memory, _) = build(11).await;
        // La misma topología, en disco: nodos con sus ids y aristas en orden.
        let nodes = memory.get_all_nodes().await.unwrap();
        ids = nodes.iter().map(|n| n.id).collect::<Vec<_>>();
        g.add_nodes_batch(nodes).await.unwrap();
        for id in &ids {
            for e in memory.get_outgoing_edges(*id).await.unwrap() {
                g.add_edge(e).await.unwrap();
            }
        }
        for q in queries {
            want.push(run(&g, q).await);
        }
        g.create_index("Pieza", "k", IndexType::Hash).await.unwrap();
        g.close().await.unwrap();
    }
    let g = Graph::open(&path).await.unwrap();
    // Al reabrir, las aristas de cada nodo pueden salir en otro orden (el de
    // sus claves en disco), con o sin índice: contra lo de antes de cerrar
    // se comparan las filas como conjunto; el orden, contra el scan de la
    // base reabierta.
    let sorted = |r: &Result<(Vec<String>, Vec<Vec<String>>), String>| {
        let mut rows = r.clone().unwrap().1;
        rows.sort();
        rows
    };
    let mut seeded = Vec::new();
    for (q, want) in queries.iter().zip(&want) {
        assert!(explain(&g, q).await.contains("INDEX SEEK"), "{q}");
        let got = run(&g, q).await;
        assert_eq!(sorted(&got), sorted(want), "after reopen: {q}");
        seeded.push(got);
    }
    let index = g.list_indexes().await.into_iter().next().unwrap().name;
    g.drop_index(&index).await.unwrap();
    for (q, got) in queries.iter().zip(&seeded) {
        assert_eq!(got, &run(&g, q).await, "after reopen, against the scan: {q}");
    }
    g.create_index("Pieza", "k", IndexType::Hash).await.unwrap();
    // Una escritura después de reabrir también queda en el índice.
    let mut n = g.get_node(ids[0]).await.unwrap();
    n.label = "Pieza".into();
    n.properties.insert("k".into(), V::Int(1));
    g.add_node(n).await.unwrap();
    let got = run(&g, queries[0]).await;
    let index = g.list_indexes().await.into_iter().next().unwrap().name;
    g.drop_index(&index).await.unwrap();
    assert_eq!(got, run(&g, queries[0]).await, "after a write");
}
