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
// three strategies of `exists(...)` and `path(a, b)`.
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
        ("find n.id from (n) where degree(n) > 0", "degree(...)"),
        ("find n.id, pagerank(n) from (n)", "pagerank(...)"),
        ("explain find n.id from (n) order by betweenness(n)", "betweenness(...)"),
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
