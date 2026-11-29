// Hybrid search over several labels with one ranking (#413), and the
// full-text index resolution that no longer guesses.
//
// The oracle: each label's text ranking is the single-label search the
// engine already runs (its own index, its own BM25), the vector ranking is
// cosine by brute force over the union of the labels, and the fusion is RRF
// computed by hand. Three labels of very different sizes, so a fusion that
// mixed BM25 scores across indexes, or ranked vectors inside each label,
// would come out different.

use std::collections::HashMap;

use nopaldb::index::IndexType;
use nopaldb::types::{Node, NodeId, PropertyValue};
use nopaldb::{CandidateSet, Graph, HybridFilter, HybridQuery};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

const WORDS: [&str; 12] = [
    "nopal", "tuna", "maguey", "milpa", "xoconostle", "huerta", "arroyo", "cerro", "mezquite", "garambullo", "biznaga",
    "pitaya",
];
const LABELS: [(&str, usize); 3] = [("Articulo", 300), ("Nota", 60), ("Persona", 15)];
const DIM: usize = 8;

struct Fixture {
    graph: Graph,
    _dir: tempfile::TempDir,
    /// (label, tema, vector) by id.
    nodes: HashMap<NodeId, (String, String, Vec<f32>)>,
}

async fn fixture(seed: u64) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let graph = Graph::open(dir.path()).await.unwrap();
    let mut rng = StdRng::seed_from_u64(seed);
    let mut nodes = HashMap::new();
    for (label, n) in LABELS {
        for i in 0..n {
            let len = rng.random_range(3..9);
            let body: Vec<&str> = (0..len).map(|_| WORDS[rng.random_range(0..WORDS.len())]).collect();
            let tema = if i % 3 == 0 { "riego" } else { "suelo" };
            let v: Vec<f32> = (0..DIM).map(|_| rng.random_range(-1.0f32..1.0)).collect();
            let node = Node::new(label)
                .with_property("cuerpo", PropertyValue::String(body.join(" ")))
                .with_property("tema", PropertyValue::String(tema.into()));
            let id = graph.add_node(node).await.unwrap();
            graph.add_node_embedding(id, v.clone(), "m").await.unwrap();
            nodes.insert(id, (label.to_string(), tema.to_string(), v));
        }
        graph.create_index(label, "cuerpo", IndexType::FullText).await.unwrap();
    }
    Fixture { graph, _dir: dir, nodes }
}

fn cosine_distance(a: &[f32], b: &[f32]) -> f64 {
    let dot: f64 = a.iter().zip(b).map(|(x, y)| *x as f64 * *y as f64).sum();
    let na: f64 = a.iter().map(|x| (*x as f64).powi(2)).sum::<f64>().sqrt();
    let nb: f64 = b.iter().map(|x| (*x as f64).powi(2)).sum::<f64>().sqrt();
    1.0 - dot / (na * nb)
}

fn labels(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| s.to_string()).collect()
}

/// Expected hits by hand: per-label text ranks from the single-label search,
/// brute-force vector ranks over the union, RRF with the same tie-break.
async fn expected(
    fx: &Fixture,
    q: &HybridQuery,
    names: &[&str],
    tema: Option<&str>,
) -> Vec<(NodeId, Option<usize>, Option<usize>)> {
    let candidates = q.k * q.overfetch;
    let mut text: HashMap<NodeId, usize> = HashMap::new();
    if let Some(t) = &q.text {
        for label in names {
            let mut lq = HybridQuery::new();
            lq.text = Some(t.clone());
            lq.k = candidates;
            lq.overfetch = 1;
            lq.filter = Some(HybridFilter {
                label: Some(label.to_string()),
                props: tema.map(|t| vec![("tema".to_string(), PropertyValue::String(t.into()))]).unwrap_or_default(),
            });
            lq.candidates = q.candidates.clone();
            for h in fx.graph.search_hybrid(lq).await.unwrap() {
                text.insert(h.node_id, h.text_rank.unwrap());
            }
        }
    }
    let mut vector: HashMap<NodeId, usize> = HashMap::new();
    if let Some((v, _)) = &q.vector {
        let mut all: Vec<(NodeId, f64)> = fx
            .nodes
            .iter()
            .filter(|(id, (l, t, _))| {
                names.contains(&l.as_str())
                    && tema.is_none_or(|x| x == t)
                    && q.candidates.contains(id)
            })
            .map(|(id, (_, _, x))| (*id, cosine_distance(v, x)))
            .collect();
        all.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        for (r, (id, _)) in all.into_iter().take(candidates).enumerate() {
            vector.insert(id, r);
        }
    }
    let mut ids: Vec<NodeId> = text.keys().chain(vector.keys()).copied().collect();
    ids.sort();
    ids.dedup();
    let mut hits: Vec<(NodeId, f32, Option<usize>, Option<usize>)> = ids
        .into_iter()
        .map(|id| {
            let tr = text.get(&id).copied();
            let vr = vector.get(&id).copied();
            let score = tr.map_or(0.0, |r| 1.0 / (q.rrf_k + r as f32)) + vr.map_or(0.0, |r| 1.0 / (q.rrf_k + r as f32));
            (id, score, tr, vr)
        })
        .collect();
    hits.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    hits.truncate(q.k);
    hits.into_iter().map(|(id, _, tr, vr)| (id, tr, vr)).collect()
}

async fn check(fx: &Fixture, q: HybridQuery, names: &[&str], tema: Option<&str>) {
    let want = expected(fx, &q, names, tema).await;
    let got: Vec<_> = fx
        .graph
        .search_hybrid_labels(q, &labels(names))
        .await
        .unwrap()
        .into_iter()
        .map(|h| (h.node_id, h.text_rank, h.vector_rank))
        .collect();
    assert_eq!(got, want);
}

#[tokio::test]
async fn text_and_vector_over_three_labels_match_the_oracle() {
    for seed in [1, 7, 42] {
        let fx = fixture(seed).await;
        let mut rng = StdRng::seed_from_u64(seed + 1000);
        for word in ["nopal", "biznaga", "arroyo"] {
            let v: Vec<f32> = (0..DIM).map(|_| rng.random_range(-1.0f32..1.0)).collect();
            let mut q = HybridQuery::new();
            q.text = Some(word.into());
            q.vector = Some((v, "m".into()));
            q.k = 12;
            check(&fx, q, &["Articulo", "Nota", "Persona"], None).await;
        }
    }
}

#[tokio::test]
async fn every_label_gets_its_best_text_hit_in_the_top() {
    // Text only: the best document of each label ranks 0 in its own label,
    // so the three of them share the top score. Mixing BM25 scores across
    // indexes would let the large label take the whole top instead.
    let fx = fixture(3).await;
    let mut q = HybridQuery::new();
    q.text = Some("maguey".into());
    q.k = 3;
    let hits = fx.graph.search_hybrid_labels(q.clone(), &labels(&["Articulo", "Nota", "Persona"])).await.unwrap();
    assert_eq!(hits.len(), 3);
    let mut got: Vec<&str> = hits.iter().map(|h| fx.nodes[&h.node_id].0.as_str()).collect();
    got.sort();
    assert_eq!(got, ["Articulo", "Nota", "Persona"]);
    assert!(hits.iter().all(|h| h.text_rank == Some(0)));
    check(&fx, q, &["Articulo", "Nota", "Persona"], None).await;
}

#[tokio::test]
async fn vector_only_ranks_the_union_by_distance() {
    // No full-text index is needed without `text`; the vector ranking is
    // global across the labels, not one ranking per label.
    let fx = fixture(5).await;
    let mut q = HybridQuery::new();
    q.vector = Some((vec![0.5; DIM], "m".into()));
    q.k = 20;
    check(&fx, q, &["Articulo", "Persona"], None).await;
}

#[tokio::test]
async fn props_apply_to_every_label_and_candidates_are_only_reduced() {
    let fx = fixture(11).await;
    let tema = vec![("tema".to_string(), PropertyValue::String("riego".into()))];

    let mut q = HybridQuery::new();
    q.text = Some("milpa".into());
    q.vector = Some((vec![-0.3; DIM], "m".into()));
    q.k = 10;
    q.filter = Some(HybridFilter { label: None, props: tema.clone() });
    let hits = fx.graph.search_hybrid_labels(q.clone(), &labels(&["Articulo", "Nota"])).await.unwrap();
    assert!(!hits.is_empty());
    assert!(hits.iter().all(|h| fx.nodes[&h.node_id].1 == "riego"));
    check(&fx, q, &["Articulo", "Nota"], Some("riego")).await;

    // A caller set that also holds nodes of a label not asked for: those
    // never come back.
    let ids: Vec<NodeId> = fx
        .nodes
        .iter()
        .filter(|(_, (l, _, _))| l != "Articulo")
        .map(|(id, _)| *id)
        .collect();
    let mut q = HybridQuery::new();
    q.text = Some("cerro".into());
    q.vector = Some((vec![0.1; DIM], "m".into()));
    q.k = 10;
    q.candidates = CandidateSet::ids(ids);
    let hits = fx.graph.search_hybrid_labels(q.clone(), &labels(&["Articulo", "Nota"])).await.unwrap();
    assert!(!hits.is_empty());
    assert!(hits.iter().all(|h| fx.nodes[&h.node_id].0 == "Nota"));
    check(&fx, q, &["Articulo", "Nota"], None).await;
}

#[tokio::test]
async fn a_repeated_label_counts_once() {
    let fx = fixture(13).await;
    let mut q = HybridQuery::new();
    q.text = Some("tuna".into());
    q.vector = Some((vec![0.2; DIM], "m".into()));
    let once = fx.graph.search_hybrid_labels(q.clone(), &labels(&["Nota", "Persona"])).await.unwrap();
    let twice = fx.graph.search_hybrid_labels(q, &labels(&["Nota", "Persona", "Nota"])).await.unwrap();
    let ids = |h: &[nopaldb::HybridHit]| h.iter().map(|h| (h.node_id, h.text_rank, h.vector_rank)).collect::<Vec<_>>();
    assert_eq!(ids(&once), ids(&twice));
}

#[tokio::test]
async fn invalid_requests_fail_with_a_named_error() {
    let fx = fixture(17).await;
    let mut q = HybridQuery::new();
    q.text = Some("nopal".into());

    let err = |e: nopaldb::NopalError| e.to_string();
    let e = err(fx.graph.search_hybrid_labels(q.clone(), &[]).await.unwrap_err());
    assert!(e.contains("`labels` is empty"), "{e}");

    let mut with_index = q.clone();
    with_index.text_index = Some("cualquiera".into());
    let e = err(fx.graph.search_hybrid_labels(with_index, &labels(&["Nota"])).await.unwrap_err());
    assert!(e.contains("text_index"), "{e}");

    let mut with_label = q.clone();
    with_label.filter = Some(HybridFilter { label: Some("Nota".into()), props: vec![] });
    let e = err(fx.graph.search_hybrid_labels(with_label, &labels(&["Persona"])).await.unwrap_err());
    assert!(e.contains("filter.label"), "{e}");

    // A label without a full-text index fails the call: it would otherwise
    // be left out of the ranking in silence.
    let e = err(fx.graph.search_hybrid_labels(q, &labels(&["Nota", "Lugar"])).await.unwrap_err());
    assert!(e.contains("`Lugar` has no full-text index"), "{e}");
}

#[tokio::test]
async fn the_index_is_never_guessed() {
    // Until 0.11.9 a search without a label took the first full-text index
    // and never searched the others, and a label with no index took another
    // label's (whose hits the label filter then dropped).
    let fx = fixture(19).await;
    let mut q = HybridQuery::new();
    q.text = Some("nopal".into());

    let e = fx.graph.search_hybrid(q.clone()).await.unwrap_err().to_string();
    assert!(e.contains("several full-text indexes"), "{e}");
    for label in ["Articulo", "Nota", "Persona"] {
        assert!(e.contains(&format!("({label}.cuerpo)")), "{e}");
    }

    let mut lugar = q.clone();
    lugar.filter = Some(HybridFilter { label: Some("Lugar".into()), props: vec![] });
    let e = fx.graph.search_hybrid(lugar).await.unwrap_err().to_string();
    assert!(e.contains("`Lugar` has no full-text index"), "{e}");

    // Two indexes on one label: the label alone does not pick one.
    fx.graph.create_index("Nota", "tema", IndexType::FullText).await.unwrap();
    let mut nota = q.clone();
    nota.filter = Some(HybridFilter { label: Some("Nota".into()), props: vec![] });
    let e = fx.graph.search_hybrid(nota.clone()).await.unwrap_err().to_string();
    assert!(e.contains("`Nota` has several full-text indexes"), "{e}");

    // Naming the index still works, and a label with one index needs nothing.
    let names: Vec<String> = fx
        .graph
        .list_indexes()
        .await
        .into_iter()
        .filter(|m| m.label == "Nota" && m.property == "cuerpo")
        .map(|m| m.name)
        .collect();
    nota.text_index = Some(names[0].clone());
    assert!(!fx.graph.search_hybrid(nota).await.unwrap().is_empty());
    let mut persona = q;
    persona.filter = Some(HybridFilter { label: Some("Persona".into()), props: vec![] });
    assert!(!fx.graph.search_hybrid(persona).await.unwrap().is_empty());
}
