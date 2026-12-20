// What the explain reports about the vector branch's `ef` (#511).
//
// Until 0.11.17, `HybridExplain::ef_search` carried the requested value on
// every route. An exact scan, which uses no `ef`, reported 100. A filtered
// walk that escalated to the cap also reported 100. These tests pin what
// each route used: the effective `ef`, the rounds, and why it stopped.

use std::collections::HashSet;

use nopaldb::types::{Node, NodeId};
use nopaldb::{CandidateSet, Graph, HybridFilter, HybridQuery, VectorPath, VectorStop};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

const DIM: usize = 8;
/// Large enough that the index walks its HNSW graph (above
/// `EXACT_SEARCH_THRESHOLD`, 1 024 points).
const N: usize = 5_000;
/// Filtered-walk cap, `MAX_FILTERED_EF_SEARCH`.
const EF_CAP: usize = 4_096;

fn vector(rng: &mut StdRng) -> Vec<f32> {
    (0..DIM).map(|_| rng.random_range(-1.0f32..1.0)).collect()
}

/// A library of `N` documents with a vector. One in 50 is also a `Rare`
/// document, and three are `Unique`. `notes` nodes have no vector.
struct Library {
    graph: Graph,
    docs: Vec<NodeId>,
    notes: Vec<NodeId>,
}

async fn library(notes: usize) -> Library {
    let graph = Graph::in_memory().await.unwrap();
    let mut rng = StdRng::seed_from_u64(511);
    let nodes: Vec<Node> = (0..N)
        .map(|i| {
            let label = if i < 3 {
                "Unique"
            } else if i % 50 == 0 {
                "Rare"
            } else {
                "Doc"
            };
            Node::new(label)
        })
        .collect();
    let docs = graph.add_nodes_batch(nodes).await.unwrap();
    let items = docs.iter().map(|id| (*id, vector(&mut rng))).collect();
    graph.add_node_embeddings("m", items).await.unwrap();
    let notes = graph
        .add_nodes_batch((0..notes).map(|_| Node::new("Note")).collect())
        .await
        .unwrap();
    Library { graph, docs, notes }
}

fn vector_query(k: usize) -> HybridQuery {
    let mut rng = StdRng::seed_from_u64(7);
    let mut q = HybridQuery::new();
    q.vector = Some((vector(&mut rng), "m".into()));
    q.k = k;
    q
}

/// A caller set above the exact cutoff (1 710 for 5 000 points) whose
/// members all have a vector, asked for more candidates than it has: the
/// filtered HNSW walk cannot fill, `ef` escalates ×4 to the cap, and the
/// branch is still short. The explain has to say all of that.
#[tokio::test]
async fn escalation_to_the_cap_is_reported() {
    let lib = library(0).await;
    let mut q = vector_query(500);
    q.candidates = CandidateSet::ids(lib.docs[..1_800].iter().copied());

    let e = lib.graph.search_hybrid_explain(q).await.unwrap();
    let v = e.vector_search.expect("vector branch ran");

    assert_eq!(e.vector_path, Some(VectorPath::HnswFiltered));
    assert_eq!(e.candidates, 2_000, "k × overfetch, above the 1 800 members");
    assert_eq!(e.ef_requested, Some(100), "the default ef");
    assert_eq!(v.ef_requested, 100);
    assert_eq!(v.stop, VectorStop::EfCap);
    assert!(v.index_underfilled);
    assert!(v.label_check.is_none());
    // The walk starts at max(ef, requested candidates) and multiplies by 4
    // per attempt up to the cap: 2 000 → 4 096.
    let start = 100usize.max(e.candidates);
    let expected = (1..v.rounds).fold(start, |ef, _| (ef * 4).min(EF_CAP));
    assert_eq!(v.rounds, 2);
    assert_eq!(v.ef_effective, Some(expected));
    assert_eq!(v.ef_effective, Some(EF_CAP));
    assert_eq!(e.ef_search, v.ef_effective, "ef_search is the effective ef");
}

/// A caller set above the exact cutoff with only three members that have a
/// vector (the rest are notes without one) is ranked exactly over those
/// three (#515): the route counts the members with a vector, not the set.
/// Until 0.11.17 it walked the graph to the `ef` cap.
#[tokio::test]
async fn a_large_set_with_few_vectors_is_ranked_exactly() {
    let lib = library(1_997).await;
    let mut q = vector_query(10);
    let set: Vec<NodeId> = lib.docs[100..103].iter().chain(&lib.notes).copied().collect();
    q.candidates = CandidateSet::ids(set);

    let e = lib.graph.search_hybrid_explain(q).await.unwrap();
    let v = e.vector_search.expect("vector branch ran");

    assert_eq!(e.vector_path, Some(VectorPath::ExactOverAllowed));
    assert_eq!(e.hits.len(), 3, "only three members have a vector");
    let found: HashSet<NodeId> = e.hits.iter().map(|h| h.node_id).collect();
    assert_eq!(found, lib.docs[100..103].iter().copied().collect());
    assert_eq!(v.stop, VectorStop::ExactScan);
    assert_eq!(v.ef_effective, None);
    assert_eq!(v.rounds, 1);
}

/// A filtered walk that fills on the first attempt reports the starting ef.
#[tokio::test]
async fn a_filtered_walk_that_fills_reports_one_round() {
    let lib = library(0).await;
    let mut q = vector_query(5);
    q.ef_search = Some(64);
    q.candidates = CandidateSet::ids(lib.docs[..3_000].iter().copied());

    let e = lib.graph.search_hybrid_explain(q).await.unwrap();
    let v = e.vector_search.unwrap();

    assert_eq!(e.vector_path, Some(VectorPath::HnswFiltered));
    assert_eq!(v.stop, VectorStop::Filled);
    assert_eq!(v.rounds, 1);
    assert!(!v.index_underfilled);
    assert_eq!(v.ef_requested, 64);
    assert_eq!(v.ef_effective, Some(64usize.max(e.candidates)));
}

/// An exact scan uses no `ef`. Both exact routes report `None`: the scan
/// over a small allowed set, and a small index read whole.
#[tokio::test]
async fn exact_scans_report_no_ef() {
    let lib = library(0).await;
    let mut q = vector_query(10);
    q.candidates = CandidateSet::ids(lib.docs[..50].iter().copied());
    let e = lib.graph.search_hybrid_explain(q).await.unwrap();
    let v = e.vector_search.unwrap();
    assert_eq!(e.vector_path, Some(VectorPath::ExactOverAllowed));
    assert_eq!(v.stop, VectorStop::ExactScan);
    assert_eq!(v.ef_effective, None);
    assert_eq!(e.ef_search, None, "no ef was used");
    assert_eq!(e.ef_requested, Some(100), "the requested ef is still visible");
    assert_eq!(v.rounds, 1);

    // A small index (under the exact threshold), no filter.
    let small = Graph::in_memory().await.unwrap();
    let mut rng = StdRng::seed_from_u64(1);
    let ids = small.add_nodes_batch((0..20).map(|_| Node::new("Doc")).collect()).await.unwrap();
    small
        .add_node_embeddings("m", ids.iter().map(|id| (*id, vector(&mut rng))).collect())
        .await
        .unwrap();
    let e = small.search_hybrid_explain(vector_query(5)).await.unwrap();
    let v = e.vector_search.unwrap();
    assert_eq!(e.vector_path, Some(VectorPath::Unfiltered));
    assert_eq!(v.stop, VectorStop::ExactScan);
    assert_eq!(e.ef_search, None);
}

/// Without a filter the walk uses `max(ef, requested)`: an ef below the
/// candidates asked for is raised, and the explain says by how much.
#[tokio::test]
async fn unfiltered_walk_reports_ef_raised_to_the_candidates() {
    let lib = library(0).await;
    let mut q = vector_query(10);
    q.ef_search = Some(8);

    let e = lib.graph.search_hybrid_explain(q).await.unwrap();
    let v = e.vector_search.unwrap();

    assert_eq!(e.vector_path, Some(VectorPath::Unfiltered));
    assert_eq!(e.candidates, 40, "k × overfetch");
    assert_eq!(v.ef_requested, 8);
    assert_eq!(v.ef_effective, Some(40));
    assert_eq!(v.stop, VectorStop::Filled);
}

/// A label-only filter is checked on the neighbours, and the fetch grows ×4
/// while too few pass. With one `Rare` document in 50 the first fetch
/// cannot fill the branch, so the explain reports more than one round.
#[tokio::test]
async fn label_check_rounds_are_reported() {
    let lib = library(0).await;
    let mut q = vector_query(10);
    q.filter = Some(HybridFilter { label: Some("Rare".into()), props: vec![] });

    let e = lib.graph.search_hybrid_explain(q).await.unwrap();
    let v = e.vector_search.unwrap();

    assert_eq!(e.vector_path, Some(VectorPath::LabelChecked));
    assert_eq!(v.stop, VectorStop::Filled);
    let lc = v.label_check.expect("the label check ran");
    assert!(!lc.fell_back);
    assert!(lc.rounds > 1, "one in 50 passes: the first fetch of 40 cannot fill 40");
    assert_eq!(v.rounds, lc.rounds);
    assert!(lc.last_fetch > e.candidates);
    assert!(v.ef_effective.unwrap() >= lc.last_fetch, "the walk asks for at least the fetch");
}

/// Three `Unique` documents among 5 000: the label check gives up and the
/// allowed set resolves the branch exactly. The final route is reported,
/// and so are the rounds the attempt spent.
#[tokio::test]
async fn a_label_check_that_falls_back_keeps_its_rounds() {
    let lib = library(0).await;
    let mut q = vector_query(10);
    q.filter = Some(HybridFilter { label: Some("Unique".into()), props: vec![] });

    let e = lib.graph.search_hybrid_explain(q).await.unwrap();
    let v = e.vector_search.unwrap();

    assert_eq!(e.vector_path, Some(VectorPath::ExactOverAllowed));
    assert_eq!(e.hits.len(), 3);
    let found: HashSet<NodeId> = e.hits.iter().map(|h| h.node_id).collect();
    assert_eq!(found, lib.docs[..3].iter().copied().collect());
    assert_eq!(v.stop, VectorStop::ExactScan);
    assert_eq!(v.ef_effective, None);
    let lc = v.label_check.expect("the attempt is kept");
    assert!(lc.fell_back);
    assert!(lc.rounds >= 1);
    assert_eq!(lc.last_fetch, EF_CAP, "it gave up at the fetch cap");
}
