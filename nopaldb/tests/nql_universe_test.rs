// tests/nql_universe_test.rs
//
// The statement universe of NQL (#494): `execute_statement_scoped` with a
// set of nodes (`within`) and an edge filter answers what the same query
// answers on the graph where the nodes outside `within` and the edges that
// fail the filter (or have an end outside) were deleted.
//
// The oracle builds that subgraph with the same ids and runs the query on
// it without a universe. The queries cover each execution path: one node
// (scan and the fast paths by id and by property), one hop in each
// direction, two hops, a quantifier, several patterns, aggregates, the
// three strategies of `exists(...)` and `path(a, b)`. Phase 2 (0.11.17) adds
// the algorithms against the same oracle, and the searches.
//
// Fictional domain: collections that contain documents, and documents that
// cite each other. Each relation carries the source it was extracted from.

use nopaldb::types::{Edge, Node, NodeId, PropertyValue};
use nopaldb::{CandidateSet, EdgeFilter, Graph, NqlResult, PathOptions, QueryScope};
use proptest::prelude::*;

fn s(v: &str) -> PropertyValue {
    PropertyValue::String(v.to_string())
}

const SOURCES: [&str; 3] = ["f1", "f2", "f3"];
const TYPES: [&str; 2] = ["CONTIENE", "CITA"];

/// A generated graph: per node (is a collection, document kind, k); per
/// edge (from, to, type, source).
#[derive(Debug, Clone)]
struct Spec {
    nodes: Vec<(bool, bool, i64)>,
    edges: Vec<(usize, usize, usize, usize)>,
}

/// Which universe to try: the nodes kept, the sources allowed, the edges
/// kept by index. `None` = that part does not restrict.
#[derive(Debug, Clone)]
struct Universe {
    nodes: Option<Vec<bool>>,
    sources: Option<Vec<bool>>,
    edges: Option<Vec<bool>>,
}

fn node_of(i: usize, (collection, acta, k): (bool, bool, i64)) -> Node {
    let mut n = Node::new(if collection { "Coleccion" } else { "Documento" })
        .with_property("nombre", s(&format!("n{i}")))
        .with_property("k", PropertyValue::Int(k));
    if !collection {
        n = n.with_property("tipo", s(if acta { "Acta" } else { "Nota" }));
    }
    n
}

struct Built {
    graph: Graph,
    nodes: Vec<Node>,
    edges: Vec<Edge>,
}

async fn build(spec: &Spec) -> Built {
    let graph = Graph::in_memory().await.unwrap();
    let nodes: Vec<Node> = spec.nodes.iter().enumerate().map(|(i, n)| node_of(i, *n)).collect();
    for n in &nodes {
        graph.add_node(n.clone()).await.unwrap();
    }
    let mut edges = Vec::new();
    for &(a, b, t, f) in &spec.edges {
        let e = Edge::new(nodes[a].id, nodes[b].id, TYPES[t]).with_property("fuente", s(SOURCES[f]));
        graph.add_edge(e.clone()).await.unwrap();
        edges.push(e);
    }
    Built { graph, nodes, edges }
}

fn scope_of(built: &Built, u: &Universe) -> QueryScope {
    let within = u.nodes.as_ref().map(|keep| {
        CandidateSet::ids(built.nodes.iter().zip(keep).filter(|(_, k)| **k).map(|(n, _)| n.id))
    });
    let by_source = u.sources.as_ref().map(|keep| {
        EdgeFilter::property_in("fuente", SOURCES.iter().zip(keep).filter(|(_, k)| **k).map(|(f, _)| s(f)))
    });
    let by_id = u.edges.as_ref().map(|keep| {
        EdgeFilter::ids(built.edges.iter().zip(keep).filter(|(_, k)| **k).map(|(e, _)| e.id))
    });
    let edge_filter = match (by_source, by_id) {
        (Some(a), Some(b)) => Some(a.and(b)),
        (a, b) => a.or(b),
    };
    QueryScope { within, edge_filter }
}

/// The oracle: the same nodes and edges, with the same ids, minus what is
/// outside the universe.
async fn subgraph(built: &Built, scope: &QueryScope) -> Graph {
    let graph = Graph::in_memory().await.unwrap();
    for n in &built.nodes {
        if scope.admits_node(&n.id) {
            graph.add_node(n.clone()).await.unwrap();
        }
    }
    for e in &built.edges {
        if scope.admits_edge(e) {
            graph.add_edge(e.clone()).await.unwrap();
        }
    }
    graph
}

/// The rows as sorted text, so the order of the rows does not count.
fn rows(result: NqlResult) -> Vec<String> {
    let q = result.into_query().unwrap();
    let mut out: Vec<String> = q
        .rows
        .iter()
        .map(|r| q.columns.iter().map(|c| format!("{:?}", r.get(c))).collect::<Vec<_>>().join("|"))
        .collect();
    out.sort();
    out
}

/// One query per execution path. `ids` are a few node ids for the fast path
/// by id.
fn queries(ids: &[NodeId]) -> Vec<String> {
    let id_list = ids.iter().map(|id| format!("'{id}'")).collect::<Vec<_>>().join(", ");
    vec![
        // One node: scan, by property, by id, aggregate.
        "find d.id from (d:Documento)".into(),
        "find d.id from (d:Documento) where d.tipo = 'Acta'".into(),
        format!("find n.id from (n:Documento) where n.id in [{id_list}]"),
        "find d.k, count(d) from (d:Documento)".into(),
        // exists: the other end has a label (1), only the anchor has one (2),
        // neither (3).
        "find c.id from (c:Coleccion) where not exists((c)-[:CONTIENE]->(:Documento {tipo: 'Acta'}))".into(),
        "find c.id from (c:Coleccion) where exists((c)-[:CONTIENE]->())".into(),
        "find a.id from (a) where exists((a)-[:CITA]->())".into(),
        "find a.id from (a) where not exists((a)<-[:CITA]-())".into(),
        // Hops: out, in, both, with edge variable, two hops, a quantifier.
        "find a.id, r.id, b.id from (a)-[r:CONTIENE]->(b)".into(),
        "find a.id, b.id from (a:Documento)<-[:CITA]-(b)".into(),
        "find a.id, b.id from (a:Documento)-[:CITA]-(b:Documento)".into(),
        "find a.id, c.id from (a:Coleccion)-[:CONTIENE]->(b)-[:CITA]->(c)".into(),
        "find a.id, b.id from (a)-[:CITA]->{1,3}(b)".into(),
        // Several patterns, with and without a hop.
        "find c.id, d.id, e.id from (c:Coleccion)-[:CONTIENE]->(d), (d)-[:CITA]->(e)".into(),
        "find c.id, d.id from (c:Coleccion), (d:Documento) where c.k = d.k".into(),
        // Aggregates over a pattern.
        "find a.id, count(b) from (a)-[:CITA]->(b)".into(),
        "find count(*) from (a:Coleccion)-[:CONTIENE]->(b:Documento)".into(),
        // Path between two variables, in hops.
        "find a.id, b.id, shortestPath(a, b, direction = 'both') from (a:Coleccion), (b:Documento)".into(),
    ]
}

async fn check(spec: Spec, universe: Universe) {
    let built = build(&spec).await;
    let scope = scope_of(&built, &universe);
    let oracle = subgraph(&built, &scope).await;
    let ids: Vec<NodeId> = built.nodes.iter().step_by(3).map(|n| n.id).collect();
    for q in queries(&ids) {
        let scoped = built.graph.execute_statement_scoped(&q, &scope).await;
        let want = oracle.execute_statement(&q).await;
        match (scoped, want) {
            (Ok(got), Ok(want)) => assert_eq!(rows(got), rows(want), "{q}\nuniverse: {universe:?}"),
            (got, want) => panic!("{q}: scoped {got:?}, oracle {want:?}"),
        }
    }
}

fn spec_strategy() -> impl Strategy<Value = Spec> {
    (3usize..14).prop_flat_map(|n| {
        (
            proptest::collection::vec((proptest::bool::weighted(0.3), any::<bool>(), 0i64..3), n),
            proptest::collection::vec((0..n, 0..n, 0..TYPES.len(), 0..SOURCES.len()), 0..(3 * n)),
        )
            .prop_map(|(nodes, edges)| Spec { nodes, edges })
    })
}

fn universe_strategy(nodes: usize, edges: usize) -> impl Strategy<Value = Universe> {
    (
        proptest::option::of(proptest::collection::vec(proptest::bool::weighted(0.7), nodes)),
        proptest::option::of(proptest::collection::vec(any::<bool>(), SOURCES.len())),
        proptest::option::weighted(0.3, proptest::collection::vec(proptest::bool::weighted(0.7), edges)),
    )
        .prop_map(|(nodes, sources, edges)| Universe { nodes, sources, edges })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]

    /// ∀ graph, universe, query: the scoped query gives the rows the same
    /// query gives on the subgraph.
    #[test]
    fn a_scoped_query_answers_what_the_subgraph_answers(
        (spec, universe) in spec_strategy().prop_flat_map(|spec| {
            let (n, e) = (spec.nodes.len(), spec.edges.len());
            (Just(spec), universe_strategy(n, e))
        })
    ) {
        tokio::runtime::Runtime::new().unwrap().block_on(check(spec, universe));
    }
}

/// A seeded graph at scale: hundreds of nodes, so the hops cross many
/// edges outside the universe.
#[tokio::test]
async fn a_scoped_query_answers_what_the_subgraph_answers_at_scale() {
    let mut x: u64 = 0x2545_F491_4F6C_DD1D;
    let mut next = move |m: usize| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x % m as u64) as usize
    };
    let n = 400;
    let nodes: Vec<(bool, bool, i64)> = (0..n).map(|_| (next(4) == 0, next(2) == 0, next(3) as i64)).collect();
    let edges: Vec<(usize, usize, usize, usize)> =
        (0..3 * n).map(|_| (next(n), next(n), next(TYPES.len()), next(SOURCES.len()))).collect();
    let keep: Vec<bool> = (0..n).map(|_| next(10) < 6).collect();
    let universe = Universe { nodes: Some(keep), sources: Some(vec![true, true, false]), edges: None };
    check(Spec { nodes, edges }, universe).await;
}

fn sample() -> Spec {
    Spec {
        // 0 collection; 1 acta; 2 nota; 3 collection.
        nodes: vec![(true, false, 0), (false, true, 1), (false, false, 1), (true, false, 2)],
        edges: vec![(0, 1, 0, 0), (0, 2, 0, 1), (1, 2, 1, 0), (3, 2, 0, 2), (2, 1, 1, 1)],
    }
}

/// Universe = the whole graph gives what no universe gives (criterion 6).
#[tokio::test]
async fn the_whole_graph_as_universe_changes_nothing() {
    let built = build(&sample()).await;
    let everything = QueryScope {
        within: Some(CandidateSet::ids(built.nodes.iter().map(|n| n.id))),
        edge_filter: Some(EdgeFilter::property_in("fuente", SOURCES.map(s))),
    };
    let ids: Vec<NodeId> = built.nodes.iter().map(|n| n.id).collect();
    for q in queries(&ids) {
        let plain = rows(built.graph.execute_statement(&q).await.unwrap());
        assert_eq!(rows(built.graph.execute_statement_scoped(&q, &everything).await.unwrap()), plain, "{q}");
        assert_eq!(rows(built.graph.execute_statement_scoped(&q, &QueryScope::default()).await.unwrap()), plain, "{q}");
    }
}

/// `within = []` lets no node through; an empty edge filter no edge.
#[tokio::test]
async fn empty_sets_let_nothing_through() {
    let built = build(&sample()).await;
    let no_nodes = QueryScope { within: Some(CandidateSet::ids([])), edge_filter: None };
    let got = rows(built.graph.execute_statement_scoped("find n.id from (n)", &no_nodes).await.unwrap());
    assert!(got.is_empty(), "{got:?}");
    let no_edges = QueryScope { within: None, edge_filter: Some(EdgeFilter::ids([])) };
    let hops = rows(built.graph.execute_statement_scoped("find a.id from (a)-[]->(b)", &no_edges).await.unwrap());
    assert!(hops.is_empty(), "{hops:?}");
    let nodes = rows(built.graph.execute_statement_scoped("find n.id from (n)", &no_edges).await.unwrap());
    assert_eq!(nodes.len(), 4, "an edge filter does not hide nodes");
}

/// The motivating case: "without an acta" means without one inside the
/// universe, and a collection outside it does not appear.
#[tokio::test]
async fn not_exists_means_inside_the_universe() {
    let built = build(&sample()).await;
    let q = "find c.nombre from (c:Coleccion) where not exists((c)-[:CONTIENE]->(:Documento {tipo: 'Acta'}))";
    let all = rows(built.graph.execute_statement(q).await.unwrap());
    assert_eq!(all, vec![r#"Some(String("n3"))"#.to_string()]);
    // Only the nota (2) and collection 0: n0's acta is outside.
    let scope = QueryScope {
        within: Some(CandidateSet::ids([built.nodes[0].id, built.nodes[2].id])),
        edge_filter: None,
    };
    let got = rows(built.graph.execute_statement_scoped(q, &scope).await.unwrap());
    assert_eq!(got, vec![r#"Some(String("n0"))"#.to_string()]);
}

/// `path(a, b)` with a universe gives what `shortest_path_between` gives
/// with the same `within` and edge filter (criterion 3).
#[tokio::test]
async fn path_matches_shortest_path_between_with_the_same_limits() {
    let built = build(&sample()).await;
    let scope = QueryScope {
        within: Some(CandidateSet::ids([built.nodes[0].id, built.nodes[1].id, built.nodes[2].id])),
        edge_filter: Some(EdgeFilter::property_in("fuente", [s("f1"), s("f2")])),
    };
    let q = format!(
        "find path(a, b) as p from (a), (b) where a.id = '{}' and b.id = '{}'",
        built.nodes[0].id, built.nodes[2].id
    );
    let got = built.graph.execute_statement_scoped(&q, &scope).await.unwrap().into_query().unwrap();
    let opts = PathOptions { within: scope.within.clone(), edge_filter: scope.edge_filter.clone(), ..Default::default() };
    let want = built.graph.shortest_path_between(built.nodes[0].id, built.nodes[2].id, &opts).await.unwrap().unwrap();
    let field = |v: &PropertyValue, key: &str| -> PropertyValue {
        match v {
            PropertyValue::Object(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()).unwrap(),
            other => panic!("{other:?}"),
        }
    };
    let p = got.rows[0].get("p").unwrap_or_else(|| panic!("{:?}", got.rows)).clone();
    assert_eq!(field(&p, "length"), PropertyValue::Int(want.len() as i64));
    let PropertyValue::List(edges) = field(&p, "edges") else { panic!("{p:?}") };
    let got_ids: Vec<PropertyValue> = edges.iter().map(|e| field(e, "id")).collect();
    let edge_ids: Vec<PropertyValue> = want.edges.iter().map(|e| s(&e.id.to_string())).collect();
    assert_eq!(got_ids, edge_ids);
}

/// Writes, and the functions that would read outside the universe, are an
/// error that names them (criterion 5).
#[tokio::test]
async fn what_does_not_respect_the_universe_is_an_error() {
    let built = build(&sample()).await;
    let scope = QueryScope { within: Some(CandidateSet::ids([built.nodes[0].id])), edge_filter: None };
    for (q, name) in [
        ("add (n:X {a: 1})", "`add`"),
        ("delete (n:Documento)", "`delete`"),
        ("update (n:Documento) set n.k = 1", "`update`"),
        ("upsert (n:Documento {nombre: 'n9'})", "`upsert`"),
        ("find n.id from (n) where in_community(n, 'x')", "in_community(...)"),
        ("find n.id, knn_nodes(n, 3, 'm') from (n)", "knn_nodes(...)"),
        ("explain find n.id from (n:Documento) where instanceOf(n, 'Acta')", "instanceOf(...)"),
    ] {
        let err = built.graph.execute_statement_scoped(q, &scope).await.unwrap_err().to_string();
        assert!(err.contains(name), "{q}: {err}");
    }
    // Nothing was written.
    let n = rows(built.graph.execute_statement("find count(*) from (n)").await.unwrap());
    assert_eq!(n, vec!["Some(Int(4))".to_string()]);
}

/// EXPLAIN says the statement has a universe and how big it is, without
/// the values (criterion 4).
#[tokio::test]
async fn explain_shows_the_universe() {
    let built = build(&sample()).await;
    let scope = QueryScope {
        within: Some(CandidateSet::ids([built.nodes[0].id, built.nodes[1].id])),
        edge_filter: Some(EdgeFilter::property_in("fuente", [s("f1")])),
    };
    let Ok(NqlResult::Explain(plan)) =
        built.graph.execute_statement_scoped("explain find a.id from (a)-[:CONTIENE]->(b)", &scope).await
    else {
        panic!("not an explain")
    };
    assert!(plan.contains("Statement universe: 2 nodes; edge property `fuente` in 1 values"), "{plan}");
    assert!(!plan.contains("f1"), "{plan}");
    let Ok(NqlResult::Explain(plain)) = built.graph.execute_statement("explain find a.id from (a)-[:CONTIENE]->(b)").await
    else {
        panic!("not an explain")
    };
    assert!(!plain.contains("Statement universe"), "{plain}");
}

/// `at timestamp` keeps the ids, so the universe applies to the past too.
#[tokio::test]
async fn the_universe_applies_to_the_past() {
    let built = build(&sample()).await;
    let scope = QueryScope { within: Some(CandidateSet::ids([built.nodes[0].id, built.nodes[1].id])), edge_filter: None };
    let ts = built.graph.last_commit_timestamp();
    let q = format!("find a.id, b.id from (a)-[:CONTIENE]->(b) at timestamp {ts}");
    let got = rows(built.graph.execute_statement_scoped(&q, &scope).await.unwrap());
    let want = vec![format!(
        "Some(String(\"{}\"))|Some(String(\"{}\"))",
        built.nodes[0].id, built.nodes[1].id
    )];
    assert_eq!(got, want);
}

// ─── Phase 2: algorithms ────────────────────────────────────────────────────
//
// An algorithm with a universe is the algorithm on the subgraph: the same
// oracle. Floating-point measures are compared with a tolerance, and
// communities as partitions (which nodes share one), not by their ids.

/// `id → value` of column `v`, values as f64 (`None` for null).
#[cfg(feature = "algorithms")]
fn by_id(result: NqlResult) -> std::collections::BTreeMap<String, Option<f64>> {
    let q = result.into_query().unwrap();
    q.rows
        .iter()
        .map(|r| {
            let id = match r.get("n.id") {
                Some(PropertyValue::String(id)) => id.clone(),
                other => panic!("n.id: {other:?}"),
            };
            let v = match r.get("v") {
                Some(PropertyValue::Float(f)) => Some(*f),
                Some(PropertyValue::Int(i)) => Some(*i as f64),
                Some(PropertyValue::Null) | None => None,
                other => panic!("v: {other:?}"),
            };
            (id, v)
        })
        .collect()
}

/// The blocks of a partition, each sorted, sorted: equal partitions with
/// other community ids compare equal.
#[cfg(feature = "algorithms")]
fn partition(values: &std::collections::BTreeMap<String, Option<f64>>) -> Vec<Vec<String>> {
    let mut blocks: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
    for (id, v) in values {
        blocks.entry(format!("{v:?}")).or_default().push(id.clone());
    }
    let mut out: Vec<Vec<String>> = blocks.into_values().collect();
    out.sort();
    out
}

#[cfg(feature = "algorithms")]
const MEASURES: [&str; 6] = [
    "find n.id, degree(n) as v from (n)",
    "find n.id, pagerank(n) as v from (n)",
    "find n.id, betweenness(n) as v from (n:Documento)",
    "find n.id, clustering(n) as v from (n)",
    "find n.id, constraint(n) as v from (n)",
    "find n.id, effective_size(n) as v from (n)",
];

#[cfg(feature = "algorithms")]
const PARTITIONS: [&str; 3] = [
    "find n.id, community(n) as v from (n)",
    "find n.id, community_fast(n) as v from (n)",
    "find n.id, leiden(n) as v from (n)",
];

/// Algorithms in the `where` of one node (alone and under an aggregate), in a
/// hop (per row and under an aggregate): each path that precomputes them.
/// Several patterns do not take algorithms yet, with or without a universe.
#[cfg(feature = "algorithms")]
const ALGORITHM_ROWS: [&str; 5] = [
    "find n.id from (n:Documento) where degree(n) > 2",
    "find a.id, b.id, degree(b) from (a:Coleccion)-[:CONTIENE]->(b)",
    "find d.tipo, count(d) from (d:Documento) where degree(d) >= 2",
    "find a.id, count(b) from (a:Coleccion)-[:CONTIENE]->(b) where degree(b) > 1",
    "find n.id from (n) where pagerank(n) > 0.002 order by n.id",
];

#[cfg(feature = "algorithms")]
async fn check_algorithms(spec: Spec, universe: Universe) {
    let built = build(&spec).await;
    let scope = scope_of(&built, &universe);
    let oracle = subgraph(&built, &scope).await;
    for q in MEASURES {
        let got = by_id(built.graph.execute_statement_scoped(q, &scope).await.unwrap());
        let want = by_id(oracle.execute_statement(q).await.unwrap());
        assert_eq!(got.keys().collect::<Vec<_>>(), want.keys().collect::<Vec<_>>(), "{q}\n{universe:?}");
        for (id, w) in &want {
            match (got[id], w) {
                (Some(g), Some(w)) => assert!((g - w).abs() < 1e-9, "{q} {id}: {g} vs {w}\n{universe:?}"),
                (g, w) => assert_eq!(g, *w, "{q} {id}\n{universe:?}"),
            }
        }
    }
    for q in PARTITIONS {
        let got = partition(&by_id(built.graph.execute_statement_scoped(q, &scope).await.unwrap()));
        let want = partition(&by_id(oracle.execute_statement(q).await.unwrap()));
        assert_eq!(got, want, "{q}\n{universe:?}");
    }
    for q in ALGORITHM_ROWS {
        let got = rows(built.graph.execute_statement_scoped(q, &scope).await.unwrap());
        let want = rows(oracle.execute_statement(q).await.unwrap());
        assert_eq!(got, want, "{q}\n{universe:?}");
    }
}

#[cfg(feature = "algorithms")]
proptest! {
    #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]

    /// ∀ graph, universe: each algorithm with the universe gives what it
    /// gives on the subgraph.
    #[test]
    fn an_algorithm_in_a_universe_answers_what_the_subgraph_answers(
        (spec, universe) in spec_strategy().prop_flat_map(|spec| {
            let (n, e) = (spec.nodes.len(), spec.edges.len());
            (Just(spec), universe_strategy(n, e))
        })
    ) {
        tokio::runtime::Runtime::new().unwrap().block_on(check_algorithms(spec, universe));
    }
}

#[cfg(feature = "algorithms")]
#[tokio::test]
async fn an_algorithm_in_a_universe_answers_what_the_subgraph_answers_at_scale() {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = move |m: usize| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x % m as u64) as usize
    };
    let n = 400;
    let nodes: Vec<(bool, bool, i64)> = (0..n).map(|_| (next(4) == 0, next(2) == 0, next(3) as i64)).collect();
    let edges: Vec<(usize, usize, usize, usize)> =
        (0..3 * n).map(|_| (next(n), next(n), next(TYPES.len()), next(SOURCES.len()))).collect();
    let keep: Vec<bool> = (0..n).map(|_| next(10) < 6).collect();
    let universe = Universe { nodes: Some(keep), sources: Some(vec![true, true, false]), edges: None };
    check_algorithms(Spec { nodes, edges }, universe).await;
}

/// Two triangles joined by a bridge from node 2; the first triangle's edges
/// come from source f2. Without f2, nodes 0 and 1 are isolated, so each is
/// its own community; with it they share one.
#[cfg(feature = "algorithms")]
fn two_triangles() -> Spec {
    let tri = |a: usize, b: usize, c: usize, f: usize| vec![(a, b, 1, f), (b, c, 1, f), (c, a, 1, f)];
    let mut edges = tri(0, 1, 2, 1);
    edges.extend(tri(3, 4, 5, 0));
    edges.push((2, 3, 1, 0));
    Spec { nodes: (0..6).map(|i| (false, false, i as i64 % 3)).collect(), edges }
}

/// The cached community partitions belong to the whole graph: a query with a
/// universe neither reads them nor writes them.
#[cfg(feature = "algorithms")]
#[tokio::test]
async fn a_universe_neither_reads_nor_poisons_the_community_cache() {
    let built = build(&two_triangles()).await;
    let no_f2 = QueryScope { within: None, edge_filter: Some(EdgeFilter::property_in("fuente", [s("f1"), s("f3")])) };
    for q in ["find n.id, community(n) as v from (n)", "find n.id, leiden(n) as v from (n)"] {
        let before = partition(&by_id(built.graph.execute_statement(q).await.unwrap()));
        let scoped = partition(&by_id(built.graph.execute_statement_scoped(q, &no_f2).await.unwrap()));
        let after = partition(&by_id(built.graph.execute_statement(q).await.unwrap()));
        assert_eq!(before, after, "{q}: the scoped query changed the cached partition");
        assert_ne!(scoped, before, "{q}: the universe must change the partition here");
        // Node 2 keeps the bridge; 0 and 1 are left alone.
        let alone: Vec<String> = built.nodes[..2].iter().map(|n| n.id.to_string()).collect();
        assert!(
            alone.iter().all(|id| scoped.iter().any(|b| b == &vec![id.clone()])),
            "{q}: without f2 nodes 0 and 1 are singletons: {scoped:?}"
        );
        // And the other way round: a cached partition is not served to a
        // scoped query.
        let again = partition(&by_id(built.graph.execute_statement_scoped(q, &no_f2).await.unwrap()));
        assert_eq!(again, scoped, "{q}");
    }
}

/// EXPLAIN says the algorithms run over the universe.
#[cfg(feature = "algorithms")]
#[tokio::test]
async fn explain_says_algorithms_run_over_the_universe() {
    let built = build(&sample()).await;
    let scope = QueryScope { within: Some(CandidateSet::ids([built.nodes[0].id])), edge_filter: None };
    let Ok(NqlResult::Explain(plan)) =
        built.graph.execute_statement_scoped("explain find n.id from (n) where degree(n) > 0", &scope).await
    else {
        panic!("not an explain")
    };
    assert!(plan.contains("Algorithms: computed over the statement universe"), "{plan}");
}

// ─── Phase 2: searches ──────────────────────────────────────────────────────
//
// `similar_to` and `hybrid` compute their top-k inside `within`: k is filled
// from the universe, not cut from the whole graph's top-k. `similar_to`
// scores are cosines, so they match the subgraph. `hybrid`'s BM25 uses the
// whole index's statistics, so it matches `search_hybrid` with
// `candidates = within`, not a graph with only those documents.

/// Twelve documents on a line of vectors from [1, 0, 0] to [0, 1, 0], each
/// with a text, and two collections that contain the even and the odd ones.
/// Only the documents `keep` admits are created (the oracle keeps a part).
#[cfg(feature = "hybrid")]
async fn library(keep: impl Fn(usize) -> bool) -> (Graph, Vec<NodeId>, Vec<NodeId>) {
    use nopaldb::index::IndexType;
    let graph = Graph::in_memory().await.unwrap();
    let cols = vec![
        graph.add_node(Node::new("Coleccion").with_property("nombre", s("pares"))).await.unwrap(),
        graph.add_node(Node::new("Coleccion").with_property("nombre", s("nones"))).await.unwrap(),
    ];
    let mut docs = Vec::new();
    for i in (0..12usize).filter(|i| keep(*i)) {
        let t = i as f32 / 11.0;
        let texto = if i % 3 == 0 { "riego de cactus en verano" } else { "poda de rosales" };
        let n = Node::new("Doc").with_property("name", s(&format!("d{i}"))).with_property("texto", s(texto));
        let id = graph.add_node(n).await.unwrap();
        graph.add_node_embedding(id, vec![1.0 - t, t, 0.0], "m").await.unwrap();
        graph.add_edge(Edge::new(cols[i % 2], id, "CONTIENE").with_property("fuente", s("f1"))).await.unwrap();
        docs.push(id);
    }
    graph.create_index("Doc", "texto", IndexType::FullText).await.unwrap();
    (graph, cols, docs)
}

/// `n.id` of each row, in order.
#[cfg(feature = "hybrid")]
fn ids_in_order(result: NqlResult) -> Vec<String> {
    let q = result.into_query().unwrap();
    q.rows.iter().map(|r| format!("{:?}", r.get("n.id"))).collect()
}

/// (name, score) of each row, in order.
#[cfg(feature = "hybrid")]
async fn named(g: &Graph, rows: &[nopaldb::query::nql::Row]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for r in rows {
        let q = format!("find n.name from (n) where n.id = '{}'", r.get("n.id").unwrap());
        let found = g.execute_statement(&q).await.unwrap().into_query().unwrap();
        out.push((found.rows[0].get("n.name").unwrap().to_string(), format!("{:.6?}", r.get("sc"))));
    }
    out
}

/// `similar_to` inside the universe fills k from it and gives what the
/// subgraph gives, scores included.
#[cfg(feature = "hybrid")]
#[tokio::test]
async fn similar_to_ranks_inside_the_universe() {
    let (graph, _, docs) = library(|_| true).await;
    // The far end of the line: the whole graph's top-3 is d0, d1, d2, all
    // outside.
    let within: Vec<NodeId> = docs[6..].to_vec();
    let scope = QueryScope { within: Some(CandidateSet::ids(within.iter().copied())), edge_filter: None };
    let q = r#"find n.id, score(n) as sc from (n:Doc) where similar_to(n, vector = [1.0, 0.0, 0.0], model = "m") limit 3"#;
    let got = graph.execute_statement_scoped(q, &scope).await.unwrap().into_query().unwrap();
    assert_eq!(got.rows.len(), 3, "k is filled from the universe: {:?}", got.rows);
    let (oracle, _, _) = library(|i| i >= 6).await;
    let want = oracle.execute_statement(q).await.unwrap().into_query().unwrap();
    // The oracle has other ids: compare the names and the scores.
    let got = named(&graph, &got.rows).await;
    assert_eq!(got, named(&oracle, &want.rows).await);
    let names: Vec<&str> = got.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["d6", "d7", "d8"]);
}

/// `hybrid` with a universe is `search_hybrid` with `candidates = within`.
#[cfg(feature = "hybrid")]
#[tokio::test]
async fn hybrid_is_search_hybrid_with_the_universe_as_candidates() {
    let (graph, _, docs) = library(|_| true).await;
    let within: Vec<NodeId> = docs.iter().copied().skip(5).collect();
    let scope = QueryScope { within: Some(CandidateSet::ids(within.iter().copied())), edge_filter: None };
    let q = r#"find n.id from (n:Doc) where hybrid(n, text = "cactus", vector = [1.0, 0.0, 0.0], model = "m") limit 4"#;
    let got = ids_in_order(graph.execute_statement_scoped(q, &scope).await.unwrap());
    let mut hq = nopaldb::HybridQuery::new();
    hq.text = Some("cactus".into());
    hq.vector = Some((vec![1.0, 0.0, 0.0], "m".into()));
    hq.k = 4;
    hq.filter = Some(nopaldb::HybridFilter { label: Some("Doc".into()), props: vec![] });
    hq.candidates = CandidateSet::ids(within.iter().copied());
    let want: Vec<String> = graph
        .search_hybrid(hq)
        .await
        .unwrap()
        .iter()
        .map(|h| format!("{:?}", Some(&PropertyValue::String(h.node_id.to_string()))))
        .collect();
    assert_eq!(got.len(), 4, "{got:?}");
    assert_eq!(got, want);
}

/// A reference node outside the universe does not exist for the query.
#[cfg(feature = "hybrid")]
#[tokio::test]
async fn a_reference_node_outside_the_universe_is_not_found() {
    let (graph, _, docs) = library(|_| true).await;
    let scope = QueryScope { within: Some(CandidateSet::ids(docs[6..].iter().copied())), edge_filter: None };
    let q = r#"find n.id from (n:Doc) where similar_to(n, "d0", "m") limit 3"#;
    let err = graph.execute_statement_scoped(q, &scope).await.unwrap_err().to_string();
    assert!(err.contains("'d0' not found"), "{err}");
    let inside = r#"find n.id from (n:Doc) where similar_to(n, "d7", "m") limit 3"#;
    assert_eq!(ids_in_order(graph.execute_statement_scoped(inside, &scope).await.unwrap()).len(), 3);
}

/// A search with another pattern (#384): the other pattern's hops respect
/// the universe too, so the search's universe is the hop's, inside `within`.
#[cfg(feature = "hybrid")]
#[tokio::test]
async fn a_search_with_another_pattern_stays_inside_the_universe() {
    let (graph, cols, docs) = library(|_| true).await;
    // The even collection and every document but d0 and d2.
    let mut keep: Vec<NodeId> = vec![cols[0]];
    keep.extend(docs.iter().enumerate().filter(|(i, _)| *i != 0 && *i != 2).map(|(_, d)| *d));
    let scope = QueryScope { within: Some(CandidateSet::ids(keep.iter().copied())), edge_filter: None };
    let q = r#"find n.id from (n:Doc), (c:Coleccion)-[:CONTIENE]->(n) where c.nombre = "pares" and similar_to(n, vector = [1.0, 0.0, 0.0], model = "m") limit 2"#;
    let got = ids_in_order(graph.execute_statement_scoped(q, &scope).await.unwrap());
    let want: Vec<String> = [docs[4], docs[6]]
        .iter()
        .map(|d| format!("{:?}", Some(&PropertyValue::String(d.to_string()))))
        .collect();
    assert_eq!(got, want);
}

/// EXPLAIN says the search ranks inside the universe.
#[cfg(feature = "hybrid")]
#[tokio::test]
async fn explain_says_the_search_ranks_inside_the_universe() {
    let (graph, _, docs) = library(|_| true).await;
    let scope = QueryScope { within: Some(CandidateSet::ids(docs[6..].iter().copied())), edge_filter: None };
    let q = r#"explain find n.id from (n:Doc) where similar_to(n, vector = [1.0, 0.0, 0.0], model = "m") limit 3"#;
    let Ok(NqlResult::Explain(plan)) = graph.execute_statement_scoped(q, &scope).await else { panic!("not an explain") };
    assert!(plan.contains("Search: top-k computed inside the universe's nodes"), "{plan}");
}

/// Criterion 6 for the algorithms: the whole graph as universe gives what no
/// universe gives. Without a universe the communities come from the cache;
/// with one, from the view: both must agree.
#[cfg(feature = "algorithms")]
#[tokio::test]
async fn the_whole_graph_as_universe_changes_no_algorithm() {
    let mut x: u64 = 0xD1B5_4A32_D192_ED03;
    let mut next = move |m: usize| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x % m as u64) as usize
    };
    let n = 120;
    let nodes: Vec<(bool, bool, i64)> = (0..n).map(|_| (next(4) == 0, next(2) == 0, next(3) as i64)).collect();
    let edges: Vec<(usize, usize, usize, usize)> =
        (0..3 * n).map(|_| (next(n), next(n), next(TYPES.len()), next(SOURCES.len()))).collect();
    let built = build(&Spec { nodes, edges }).await;
    let everything = QueryScope {
        within: Some(CandidateSet::ids(built.nodes.iter().map(|n| n.id))),
        edge_filter: Some(EdgeFilter::property_in("fuente", SOURCES.map(s))),
    };
    for q in MEASURES {
        let plain = by_id(built.graph.execute_statement(q).await.unwrap());
        let scoped = by_id(built.graph.execute_statement_scoped(q, &everything).await.unwrap());
        assert_eq!(plain.keys().collect::<Vec<_>>(), scoped.keys().collect::<Vec<_>>(), "{q}");
        for (id, p) in &plain {
            match (scoped[id], p) {
                (Some(g), Some(w)) => assert!((g - w).abs() < 1e-9, "{q} {id}: {g} vs {w}"),
                (g, w) => assert_eq!(g, *w, "{q} {id}"),
            }
        }
    }
    for q in PARTITIONS {
        let plain = partition(&by_id(built.graph.execute_statement(q).await.unwrap()));
        let scoped = partition(&by_id(built.graph.execute_statement_scoped(q, &everything).await.unwrap()));
        assert_eq!(plain, scoped, "{q}");
    }
    for q in ALGORITHM_ROWS {
        let plain = rows(built.graph.execute_statement(q).await.unwrap());
        assert_eq!(rows(built.graph.execute_statement_scoped(q, &everything).await.unwrap()), plain, "{q}");
    }
}
