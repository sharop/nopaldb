// Vector search over a set of allowed nodes, at a scale where the index walks
// its HNSW graph (more than `EXACT_SEARCH_THRESHOLD`, 1 024 points).
//
// The other set tests use small indexes, which always answer with an exact
// scan. Here the index has 3 000 points and each test states and checks the
// route it covers:
//
// - exact over the allowed set (the set is at most
//   `exact_over_allowed_limit(N)`): the answer is the brute-force top-k over
//   the set, in the same order. Nodes outside the set cannot change it.
// - filtered HNSW walk (larger sets): approximate. Every hit is inside the
//   set, and recall against the brute force stays high across queries.
//
// The brute force is written here, not `rank_exact`, which is the code under
// test. Ties are broken by `NodeId`, as the engine documents.
//
// Fictional domain: a library of documents with a vector and a short text.

use std::collections::HashSet;

use nopaldb::embeddings::exact_over_allowed_limit;
use nopaldb::index::IndexType;
use nopaldb::types::{Node, NodeId, PropertyValue};
use nopaldb::{CandidateSet, Graph, HybridExplain, HybridQuery, QueryScope, VectorPath, VectorStop};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

const DIM: usize = 16;
const N: usize = 3_000;
const MODEL: &str = "m";
const WORDS: [&str; 8] = ["riego", "cactus", "poda", "rosal", "semilla", "abono", "sombra", "maceta"];

fn s(v: &str) -> PropertyValue {
    PropertyValue::String(v.to_string())
}

fn vector(rng: &mut StdRng) -> Vec<f32> {
    (0..DIM).map(|_| rng.random_range(-1.0f32..1.0)).collect()
}

fn cosine_dist(a: &[f32], b: &[f32]) -> f32 {
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    1.0 - dot / (na * nb)
}

/// The exact top-k of `allowed`, by (distance, `NodeId`).
fn brute_force(docs: &[(NodeId, Vec<f32>)], allowed: &HashSet<NodeId>, q: &[f32], k: usize) -> Vec<(NodeId, f32)> {
    let mut scored: Vec<(NodeId, f32)> =
        docs.iter().filter(|(id, _)| allowed.contains(id)).map(|(id, v)| (*id, cosine_dist(q, v))).collect();
    scored.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    scored.truncate(k);
    scored
}

fn recall(got: &[NodeId], want: &[(NodeId, f32)]) -> (usize, usize) {
    let want: HashSet<NodeId> = want.iter().map(|(id, _)| *id).collect();
    (got.iter().filter(|id| want.contains(id)).count(), want.len())
}

struct Library {
    graph: Graph,
    /// Every document with its vector, in insertion order.
    docs: Vec<(NodeId, Vec<f32>)>,
}

impl Library {
    fn ids(&self, pick: impl Fn(usize) -> bool) -> Vec<NodeId> {
        self.docs.iter().enumerate().filter(|(i, _)| pick(*i)).map(|(_, (id, _))| *id).collect()
    }
}

/// Adds one `Doc` per vector, with a name, a text and the vector.
async fn fill(graph: &Graph, vectors: Vec<Vec<f32>>, rng: &mut StdRng) -> Vec<(NodeId, Vec<f32>)> {
    let nodes: Vec<Node> = (0..vectors.len())
        .map(|i| {
            let text = format!("{} {}", WORDS[rng.random_range(0..WORDS.len())], WORDS[rng.random_range(0..WORDS.len())]);
            Node::new("Doc").with_property("name", s(&format!("d{i}"))).with_property("texto", s(&text))
        })
        .collect();
    let ids = graph.add_nodes_batch(nodes).await.unwrap();
    let docs: Vec<(NodeId, Vec<f32>)> = ids.into_iter().zip(vectors).collect();
    graph.add_node_embeddings(MODEL, docs.clone()).await.unwrap();
    docs
}

/// `N` documents with seeded random vectors.
async fn library() -> Library {
    let graph = Graph::in_memory().await.unwrap();
    let mut rng = StdRng::seed_from_u64(1_600);
    let vectors = (0..N).map(|_| vector(&mut rng)).collect();
    let docs = fill(&graph, vectors, &mut rng).await;
    graph.create_index("Doc", "texto", IndexType::FullText).await.unwrap();
    Library { graph, docs }
}

fn query_vector(seed: u64) -> Vec<f32> {
    vector(&mut StdRng::seed_from_u64(seed))
}

async fn explain(graph: &Graph, q: &[f32], k: usize, set: &[NodeId]) -> HybridExplain {
    let mut hq = HybridQuery::new();
    hq.vector = Some((q.to_vec(), MODEL.into()));
    hq.k = k;
    hq.candidates = CandidateSet::ids(set.iter().copied());
    graph.search_hybrid_explain(hq).await.unwrap()
}

async fn explain_unfiltered(graph: &Graph, q: &[f32], k: usize) -> HybridExplain {
    let mut hq = HybridQuery::new();
    hq.vector = Some((q.to_vec(), MODEL.into()));
    hq.k = k;
    graph.search_hybrid_explain(hq).await.unwrap()
}

fn hit_ids(e: &HybridExplain) -> Vec<NodeId> {
    e.hits.iter().map(|h| h.node_id).collect()
}

/// The hits equal the brute force: same ids in the same order, same
/// distances up to rounding.
fn assert_exact(e: &HybridExplain, want: &[(NodeId, f32)]) {
    assert_eq!(hit_ids(e), want.iter().map(|(id, _)| *id).collect::<Vec<_>>());
    for (h, (_, d)) in e.hits.iter().zip(want) {
        let got = h.vector_distance.expect("vector hit");
        assert!((got - d).abs() < 1e-5, "distance {got} vs {d}");
    }
}

/// `similar_to` in a statement universe, ids in order.
async fn similar_to_in(graph: &Graph, q: &[f32], k: usize, within: &[NodeId]) -> Vec<NodeId> {
    let scope = QueryScope { within: Some(CandidateSet::ids(within.iter().copied())), edge_filter: None };
    let literal = q.iter().map(|x| format!("{x:?}")).collect::<Vec<_>>().join(", ");
    let stmt = format!(r#"find n.id from (n) where similar_to(n, vector = [{literal}], model = "{MODEL}") limit {k}"#);
    let rows = graph.execute_statement_scoped(&stmt, &scope).await.unwrap().into_query().unwrap().rows;
    rows.iter()
        .map(|r| match r.get("n.id") {
            Some(PropertyValue::String(id)) => id.parse().unwrap(),
            other => panic!("n.id: {other:?}"),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// T1: a set larger than the exact index threshold.

/// Exact route: the answer is the brute force over the set. Twenty nodes
/// outside the set sit exactly on the query and never show up.
#[tokio::test]
async fn exact_route_answers_the_brute_force_over_the_set() {
    let lib = library().await;
    let q = query_vector(1);
    let mut rng = StdRng::seed_from_u64(2);
    let decoys = fill(&lib.graph, vec![q.clone(); 20], &mut rng).await;
    let decoys: HashSet<NodeId> = decoys.iter().map(|(id, _)| *id).collect();

    let set = lib.ids(|i| i % 15 < 4);
    assert_eq!(set.len(), 800);
    assert!(set.len() <= exact_over_allowed_limit(N + 20));
    let allowed: HashSet<NodeId> = set.iter().copied().collect();

    let e = explain(&lib.graph, &q, 10, &set).await;
    assert_eq!(e.vector_path, Some(VectorPath::ExactOverAllowed));
    assert_eq!(e.vector_search.unwrap().stop, VectorStop::ExactScan);
    let want = brute_force(&lib.docs, &allowed, &q, 10);
    assert_exact(&e, &want);
    assert!(hit_ids(&e).iter().all(|id| !decoys.contains(id)));

    // `similar_to` in a statement universe takes the same route.
    let got = similar_to_in(&lib.graph, &q, 10, &set).await;
    assert_eq!(got, hit_ids(&e));
}

/// Filtered HNSW route: every hit is inside the set, k is filled, the nodes
/// outside the set on the query never show up, and recall against the brute
/// force stays high across twenty queries.
#[tokio::test]
async fn hnsw_route_stays_inside_the_set() {
    let lib = library().await;
    let q0 = query_vector(1);
    let mut rng = StdRng::seed_from_u64(2);
    let decoys = fill(&lib.graph, vec![q0.clone(); 20], &mut rng).await;
    let decoys: HashSet<NodeId> = decoys.iter().map(|(id, _)| *id).collect();

    let set = lib.ids(|i| i % 3 != 0);
    assert_eq!(set.len(), 2_000);
    assert!(set.len() > exact_over_allowed_limit(N + 20));
    let allowed: HashSet<NodeId> = set.iter().copied().collect();

    let (mut found, mut total) = (0, 0);
    for seed in 1..=20 {
        let q = query_vector(seed);
        let e = explain(&lib.graph, &q, 10, &set).await;
        assert_eq!(e.vector_path, Some(VectorPath::HnswFiltered), "query {seed}");
        let got = hit_ids(&e);
        assert_eq!(got.len(), 10, "query {seed}: k is filled");
        assert!(got.iter().all(|id| allowed.contains(id)), "query {seed}: a hit outside the set");
        assert!(got.iter().all(|id| !decoys.contains(id)));
        let (f, t) = recall(&got, &brute_force(&lib.docs, &allowed, &q, 10));
        found += f;
        total += t;
    }
    let r = found as f64 / total as f64;
    assert!(r >= 0.8, "recall@10 over 20 queries: {r:.3}");
}

// ---------------------------------------------------------------------------
// T3: the edge of `exact_over_allowed_limit`.

/// At the limit the search is still exact; one past it, it walks the graph.
/// The route is chosen by the size of the set, so every member has a vector.
#[tokio::test]
async fn the_route_changes_one_past_the_exact_limit() {
    let lib = library().await;
    let limit = exact_over_allowed_limit(N);
    assert!(limit > 1_024 && limit < N, "limit {limit}");

    for size in [limit - 1, limit] {
        let set: Vec<NodeId> = lib.docs[..size].iter().map(|(id, _)| *id).collect();
        let allowed: HashSet<NodeId> = set.iter().copied().collect();
        for seed in 1..=5 {
            let q = query_vector(seed);
            let e = explain(&lib.graph, &q, 10, &set).await;
            assert_eq!(e.vector_path, Some(VectorPath::ExactOverAllowed), "size {size}");
            assert_exact(&e, &brute_force(&lib.docs, &allowed, &q, 10));
        }
    }

    let set: Vec<NodeId> = lib.docs[..limit + 1].iter().map(|(id, _)| *id).collect();
    let allowed: HashSet<NodeId> = set.iter().copied().collect();
    let (mut found, mut total) = (0, 0);
    for seed in 1..=20 {
        let q = query_vector(seed);
        let e = explain(&lib.graph, &q, 10, &set).await;
        assert_eq!(e.vector_path, Some(VectorPath::HnswFiltered), "size {}", limit + 1);
        let got = hit_ids(&e);
        assert!(got.iter().all(|id| allowed.contains(id)));
        let (f, t) = recall(&got, &brute_force(&lib.docs, &allowed, &q, 10));
        found += f;
        total += t;
    }
    let r = found as f64 / total as f64;
    assert!(r >= 0.8, "recall@10 one past the limit: {r:.3}");
}

// ---------------------------------------------------------------------------
// T5: a corpus with many duplicates.

/// Thirty distinct vectors, a hundred copies each. On the exact route the
/// ties are broken by `NodeId`, so the answer is the brute force. On the HNSW
/// route the answer stays inside the set and repeats on the same base.
#[tokio::test]
async fn duplicates_stay_inside_the_set_and_repeat() {
    let graph = Graph::in_memory().await.unwrap();
    let mut rng = StdRng::seed_from_u64(55);
    let distinct: Vec<Vec<f32>> = (0..30).map(|_| vector(&mut rng)).collect();
    let vectors = (0..N).map(|i| distinct[i % 30].clone()).collect();
    let docs = fill(&graph, vectors, &mut rng).await;
    let lib = Library { graph, docs };
    // Close to one of the distinct vectors, so its copies tie at the top.
    let q: Vec<f32> = distinct[7].iter().map(|x| x + 0.01).collect();

    let exact_set = lib.ids(|i| i % 5 == 0);
    let allowed: HashSet<NodeId> = exact_set.iter().copied().collect();
    let want = brute_force(&lib.docs, &allowed, &q, 25);
    // Twenty copies of the nearest vector are in the set: the cut of k = 25
    // falls inside the next tie group, so the tie-break decides.
    assert!(want[..20].iter().all(|(_, d)| (d - want[0].1).abs() < 1e-6));
    let e = explain(&lib.graph, &q, 25, &exact_set).await;
    assert_eq!(e.vector_path, Some(VectorPath::ExactOverAllowed));
    assert_exact(&e, &want);

    let hnsw_set = lib.ids(|i| i % 3 != 0);
    let allowed: HashSet<NodeId> = hnsw_set.iter().copied().collect();
    let first = explain(&lib.graph, &q, 25, &hnsw_set).await;
    assert_eq!(first.vector_path, Some(VectorPath::HnswFiltered));
    assert!(!first.hits.is_empty());
    assert!(hit_ids(&first).iter().all(|id| allowed.contains(id)));
    for _ in 0..3 {
        let again = explain(&lib.graph, &q, 25, &hnsw_set).await;
        assert_eq!(hit_ids(&again), hit_ids(&first), "same base, same answer");
    }
}

// ---------------------------------------------------------------------------
// T6: a node that leaves the set, or is deleted, does not come back.

async fn on_disk(dir: &tempfile::TempDir) -> Library {
    let graph = Graph::open(dir.path()).await.unwrap();
    let mut rng = StdRng::seed_from_u64(1_600);
    let vectors = (0..N).map(|_| vector(&mut rng)).collect();
    let docs = fill(&graph, vectors, &mut rng).await;
    Library { graph, docs }
}

/// Each target is searched with its own vector: it would be first. Asserts
/// that none comes back, unfiltered and on both routes with its id still in
/// the set.
async fn assert_gone(graph: &Graph, docs: &[(NodeId, Vec<f32>)], targets: &[usize], when: &str) {
    let small: Vec<NodeId> = docs.iter().take(800).map(|(id, _)| *id).collect();
    let large: Vec<NodeId> = docs.iter().take(2_000).map(|(id, _)| *id).collect();
    for &t in targets {
        let (id, v) = &docs[t];
        let e = explain_unfiltered(graph, v, 10).await;
        assert_eq!(e.vector_path, Some(VectorPath::Unfiltered), "{when}");
        assert!(!hit_ids(&e).contains(id), "{when}: d{t} came back unfiltered");
        let e = explain(graph, v, 10, &small).await;
        assert_eq!(e.vector_path, Some(VectorPath::ExactOverAllowed), "{when}");
        assert!(!hit_ids(&e).contains(id), "{when}: d{t} came back on the exact route");
        assert_eq!(e.hits.len(), 10);
        let e = explain(graph, v, 10, &large).await;
        assert_eq!(e.vector_path, Some(VectorPath::HnswFiltered), "{when}");
        assert!(!hit_ids(&e).contains(id), "{when}: d{t} came back on the HNSW route");
        assert_eq!(e.hits.len(), 10);
        assert!(!similar_to_in(graph, v, 10, &small).await.contains(id), "{when}: similar_to");
    }
}

#[tokio::test]
async fn a_node_removed_from_the_set_does_not_come_back() {
    let lib = library().await;
    for t in [5usize, 300, 799] {
        let (id, v) = &lib.docs[t];
        // In the set, it is the first hit on both routes.
        for size in [800, 2_000] {
            let set: Vec<NodeId> = lib.docs[..size].iter().map(|(id, _)| *id).collect();
            assert_eq!(explain(&lib.graph, v, 10, &set).await.hits[0].node_id, *id);
            let set: Vec<NodeId> = set.into_iter().filter(|x| x != id).collect();
            let e = explain(&lib.graph, v, 10, &set).await;
            assert!(!hit_ids(&e).contains(id), "d{t} came back with {size} candidates");
            assert_eq!(e.hits.len(), 10);
        }
    }
}

#[tokio::test]
async fn a_deleted_node_does_not_come_back_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let targets = [5usize, 300, 799, 1_500];
    let docs = {
        let lib = on_disk(&dir).await;
        for &t in &targets {
            assert_eq!(explain_unfiltered(&lib.graph, &lib.docs[t].1, 10).await.hits[0].node_id, lib.docs[t].0);
        }
        for &t in &targets {
            lib.graph.delete_node(lib.docs[t].0).await.unwrap();
        }
        assert_gone(&lib.graph, &lib.docs, &targets, "after delete").await;
        lib.graph.close().await.unwrap();
        lib.docs
    };
    let graph = Graph::open(dir.path()).await.unwrap();
    assert_gone(&graph, &docs, &targets, "after reopen").await;
    graph.close().await.unwrap();
}

// ---------------------------------------------------------------------------
// T7: native hybrid search with candidates.

/// With text and vector, the vector branch's ranks are the exact cosine
/// ranks over the set: each hit that came by vector sits at the position the
/// brute force gives it.
#[tokio::test]
async fn hybrid_vector_ranks_are_the_exact_ranks_over_the_set() {
    let lib = library().await;
    let set = lib.ids(|i| i % 4 == 1);
    assert_eq!(set.len(), 750);
    let allowed: HashSet<NodeId> = set.iter().copied().collect();
    for seed in 1..=5 {
        let q = query_vector(seed);
        let mut hq = HybridQuery::new();
        hq.text = Some("cactus riego".into());
        hq.vector = Some((q.clone(), MODEL.into()));
        hq.k = 10;
        hq.candidates = CandidateSet::ids(set.iter().copied());
        let e = lib.graph.search_hybrid_explain(hq).await.unwrap();
        assert_eq!(e.vector_path, Some(VectorPath::ExactOverAllowed));
        let branch = e.vector.as_ref().expect("vector branch");
        let want = brute_force(&lib.docs, &allowed, &q, branch.requested);
        assert_eq!(branch.returned, want.len());
        let mut by_vector = 0;
        for h in &e.hits {
            assert!(allowed.contains(&h.node_id));
            if let Some(r) = h.vector_rank {
                by_vector += 1;
                assert_eq!(h.node_id, want[r].0, "query {seed}: rank {r}");
                assert!((h.vector_distance.unwrap() - want[r].1).abs() < 1e-5);
            }
        }
        assert!(by_vector > 0, "query {seed}: no hit came by vector");
    }
}
