// `resolve_anchors`: from a text to the entities it names, with a cutoff
// over the BM25 scores and a report of what was left out.
//
// Fictional domain: a gazetteer of an invented country. Places share words
// on purpose ("Almendra", "Río Almendra", "Almendra Alta", "Puerto
// Almendra"), so a text scores several near-homonyms and the cutoff has
// something to decide. 300 filler places with seeded syllable names keep the
// BM25 statistics of a real index instead of a five-node toy.

use std::collections::HashSet;
use std::sync::OnceLock;

use nopaldb::index::IndexType;
use nopaldb::types::{Node, NodeId, PropertyValue};
use nopaldb::{
    AnchorCutoff, AnchorQuery, AnchorReport, CandidateSet, DiscardReason, Graph, HybridFilter, HybridQuery,
};
use proptest::prelude::*;

const NAMED: [&str; 12] = [
    "Almendra",
    "Río Almendra",
    "Almendra Alta",
    "Almendra Baja",
    "Puerto Almendra",
    "Sierra de Almendra",
    "Coyal",
    "Coyal Viejo",
    "Laguna Coyal",
    "Bresca",
    "Monte Bresca",
    "Valle Hondo",
];

const SYLLABLES: [&str; 12] = ["ta", "mo", "ri", "sel", "van", "co", "lu", "pe", "ar", "nis", "do", "qui"];

struct Gazetteer {
    rt: tokio::runtime::Runtime,
    graph: Graph,
    /// Every `Lugar`, by name.
    places: Vec<(String, NodeId)>,
}

fn filler(i: u64) -> String {
    // A small LCG: the same names on every run.
    let mut x = i.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    let mut word = || {
        let mut w = String::new();
        for _ in 0..3 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            w.push_str(SYLLABLES[(x >> 33) as usize % SYLLABLES.len()]);
        }
        w
    };
    format!("{} {}", word(), word())
}

fn gazetteer() -> &'static Gazetteer {
    static G: OnceLock<Gazetteer> = OnceLock::new();
    G.get_or_init(|| {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (graph, places) = rt.block_on(async {
            let graph = Graph::in_memory().await.unwrap();
            let mut places = Vec::new();
            let names = NAMED.iter().map(|n| n.to_string()).chain((0..300).map(filler));
            for name in names {
                let id = graph
                    .add_node(Node::new("Lugar").with_property("nombre", PropertyValue::String(name.clone())))
                    .await
                    .unwrap();
                places.push((name, id));
            }
            // Another label with its own index and the same words: the label
            // must keep it out.
            for name in ["Almendra", "Coyal"] {
                graph
                    .add_node(Node::new("Persona").with_property("nombre", PropertyValue::String(name.into())))
                    .await
                    .unwrap();
            }
            // A label with no full-text index.
            graph
                .add_node(Node::new("Rio").with_property("nombre", PropertyValue::String("Almendra".into())))
                .await
                .unwrap();
            graph.create_index("Lugar", "nombre", IndexType::FullText).await.unwrap();
            graph.create_index("Persona", "nombre", IndexType::FullText).await.unwrap();
            (graph, places)
        });
        Gazetteer { rt, graph, places }
    })
}

fn resolve(q: AnchorQuery) -> AnchorReport {
    let g = gazetteer();
    g.rt.block_on(g.graph.resolve_anchors(q)).unwrap()
}

fn name_of(id: NodeId) -> &'static str {
    gazetteer().places.iter().find(|(_, i)| *i == id).map(|(n, _)| n.as_str()).expect("a Lugar")
}

/// The scores of the report, anchors then discarded.
fn scores(r: &AnchorReport) -> Vec<f32> {
    r.anchors.iter().map(|a| a.text_score).chain(r.discarded.iter().map(|(a, _)| a.text_score)).collect()
}

/// Shared by every case: anchors and discarded are one list sorted by BM25,
/// ranks 0.., no duplicates, all of the label.
fn check_shape(r: &AnchorReport) {
    let s = scores(r);
    assert!(s.windows(2).all(|w| w[0] >= w[1]), "sorted by BM25: {s:?}");
    let ranks: Vec<usize> = r.anchors.iter().map(|a| a.rank).chain(r.discarded.iter().map(|(a, _)| a.rank)).collect();
    assert_eq!(ranks, (0..ranks.len()).collect::<Vec<_>>());
    let ids: HashSet<NodeId> = r.anchors.iter().map(|a| a.node_id).chain(r.discarded.iter().map(|(a, _)| a.node_id)).collect();
    assert_eq!(ids.len(), ranks.len(), "no duplicates");
    for id in ids {
        name_of(id);
    }
}

#[test]
fn the_default_keeps_the_two_best_and_reports_the_rest() {
    let r = resolve(AnchorQuery::new("el puerto sobre el río Almendra", "Lugar"));
    check_shape(&r);
    assert_eq!(r.cutoff, AnchorCutoff::Top(2));
    assert_eq!(r.anchors.len(), 2);
    let names: Vec<&str> = r.anchors.iter().map(|a| name_of(a.node_id)).collect();
    assert!(names.contains(&"Río Almendra") && names.contains(&"Puerto Almendra"), "{names:?}");
    assert!(r.discarded.len() >= 4, "the other Almendras are reported: {:?}", r.discarded);
    assert!(r.discarded.iter().all(|(_, why)| *why == DiscardReason::BelowCutoff));
}

#[test]
fn top_n_gives_what_search_hybrid_gives_with_k_n() {
    let g = gazetteer();
    for text in ["el puerto sobre el río Almendra", "Laguna Coyal", "Monte Bresca y Valle Hondo", "Almendra"] {
        for n in 1..=4 {
            let mut q = AnchorQuery::new(text, "Lugar");
            q.cutoff = AnchorCutoff::Top(n);
            let got: Vec<NodeId> = resolve(q).anchors.iter().map(|a| a.node_id).collect();
            let mut hq = HybridQuery::new();
            hq.text = Some(text.into());
            hq.k = n;
            hq.filter = Some(HybridFilter { label: Some("Lugar".into()), props: vec![] });
            let want: Vec<NodeId> = g.rt.block_on(g.graph.search_hybrid(hq)).unwrap().iter().map(|h| h.node_id).collect();
            assert_eq!(got, want, "{text}, Top({n})");
        }
    }
}

#[test]
fn relative_to_top_keeps_the_scores_near_the_first() {
    for ratio in [0.3f32, 0.6, 0.9, 1.0] {
        let mut q = AnchorQuery::new("Sierra de Almendra", "Lugar");
        q.cutoff = AnchorCutoff::RelativeToTop(ratio);
        q.max_anchors = 20;
        let r = resolve(q);
        check_shape(&r);
        let top = r.anchors[0].text_score;
        assert!(r.anchors.iter().all(|a| a.text_score >= ratio * top), "{ratio}");
        assert!(r.discarded.iter().all(|(a, why)| a.text_score < ratio * top && *why == DiscardReason::BelowCutoff), "{ratio}");
    }
}

#[test]
fn gap_stops_at_the_first_drop() {
    for ratio in [0.5f32, 0.8, 0.95] {
        let mut q = AnchorQuery::new("Coyal Viejo", "Lugar");
        q.cutoff = AnchorCutoff::Gap(ratio);
        q.max_anchors = 20;
        let r = resolve(q);
        check_shape(&r);
        assert!(r.anchors.windows(2).all(|w| w[1].text_score >= ratio * w[0].text_score), "{ratio}");
        if let Some((first_out, _)) = r.discarded.first() {
            assert!(first_out.text_score < ratio * r.anchors.last().unwrap().text_score, "{ratio}");
        }
    }
}

#[test]
fn the_cap_comes_after_the_cutoff() {
    let mut q = AnchorQuery::new("Almendra", "Lugar");
    q.cutoff = AnchorCutoff::Top(5);
    q.max_anchors = 2;
    let r = resolve(q);
    check_shape(&r);
    assert_eq!(r.anchors.len(), 2);
    let reasons: Vec<DiscardReason> = r.discarded.iter().map(|(_, why)| *why).collect();
    assert_eq!(&reasons[..3], &[DiscardReason::OverMaxAnchors; 3]);
    assert!(reasons[3..].iter().all(|why| *why == DiscardReason::BelowCutoff));
}

#[test]
fn the_pool_bounds_what_is_judged_and_grows_to_the_cap() {
    let mut q = AnchorQuery::new("Almendra", "Lugar");
    q.pool = 3;
    let r = resolve(q);
    assert_eq!(r.anchors.len() + r.discarded.len(), 5, "a pool below max_anchors (5) is raised to it");
    let mut q = AnchorQuery::new("Almendra", "Lugar");
    q.pool = 50;
    let r = resolve(q);
    assert_eq!(r.anchors.len() + r.discarded.len(), 6, "every place with the word, no more");
}

#[test]
fn the_universe_restricts_the_anchors() {
    let g = gazetteer();
    let allowed: Vec<NodeId> = g
        .places
        .iter()
        .filter(|(n, _)| ["Almendra Baja", "Sierra de Almendra", "Coyal"].contains(&n.as_str()))
        .map(|(_, id)| *id)
        .collect();
    let mut q = AnchorQuery::new("el puerto sobre el río Almendra", "Lugar");
    q.candidates = CandidateSet::ids(allowed.iter().copied());
    let r = resolve(q);
    check_shape(&r);
    let got: HashSet<NodeId> = r.anchors.iter().map(|a| a.node_id).chain(r.discarded.iter().map(|(a, _)| a.node_id)).collect();
    let want: HashSet<NodeId> = allowed.into_iter().filter(|id| name_of(*id).contains("Almendra")).collect();
    assert_eq!(got, want);
}

#[test]
fn an_empty_text_gives_an_empty_report() {
    for text in ["", "   ", "\n\t"] {
        let r = resolve(AnchorQuery::new(text, "Lugar"));
        assert!(r.anchors.is_empty() && r.discarded.is_empty(), "{text:?}");
    }
    // Words the index does not have: nothing to anchor, no error.
    let r = resolve(AnchorQuery::new("zzzz qqqq", "Lugar"));
    assert!(r.anchors.is_empty() && r.discarded.is_empty());
}

#[test]
fn a_label_without_a_full_text_index_is_an_error_even_with_an_empty_text() {
    let g = gazetteer();
    for text in ["Almendra", ""] {
        let err = g.rt.block_on(g.graph.resolve_anchors(AnchorQuery::new(text, "Rio"))).unwrap_err();
        assert!(err.to_string().contains("`Rio`"), "{err}");
    }
}

#[test]
fn the_label_keeps_other_labels_out() {
    let r = resolve(AnchorQuery::new("Almendra Coyal", "Lugar"));
    // `Persona` has "Almendra" and "Coyal" too, with its own index;
    // `check_shape` fails on any id that is not a `Lugar`.
    check_shape(&r);
    assert!(!r.anchors.is_empty());
}

#[test]
fn bad_parameters_are_errors() {
    let g = gazetteer();
    let mut bad = Vec::new();
    for cutoff in [
        AnchorCutoff::Top(0),
        AnchorCutoff::RelativeToTop(0.0),
        AnchorCutoff::RelativeToTop(1.5),
        AnchorCutoff::Gap(f32::NAN),
        AnchorCutoff::Gap(-0.2),
    ] {
        let mut q = AnchorQuery::new("Almendra", "Lugar");
        q.cutoff = cutoff;
        bad.push(q);
    }
    let mut q = AnchorQuery::new("Almendra", "Lugar");
    q.max_anchors = 0;
    bad.push(q);
    for q in bad {
        let what = format!("{:?} max={}", q.cutoff, q.max_anchors);
        assert!(g.rt.block_on(g.graph.resolve_anchors(q)).is_err(), "{what}");
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

    /// ∀ text, rule, cap, pool: the report is one BM25-sorted list split in
    /// anchors and discarded; the anchors are the rule's prefix, capped; and
    /// no anchor scores below a discarded candidate.
    #[test]
    fn the_report_is_the_rule_applied_to_the_pool(
        words in proptest::collection::vec(0usize..NAMED.len(), 1..4),
        rule in 0u8..3,
        n in 1usize..6,
        ratio in 0.05f32..=1.0,
        max_anchors in 1usize..6,
        pool in 1usize..15,
    ) {
        let text = words.iter().map(|i| NAMED[*i]).collect::<Vec<_>>().join(" ");
        let cutoff = match rule { 0 => AnchorCutoff::Top(n), 1 => AnchorCutoff::RelativeToTop(ratio), _ => AnchorCutoff::Gap(ratio) };
        let mut q = AnchorQuery::new(text, "Lugar");
        q.cutoff = cutoff;
        q.max_anchors = max_anchors;
        q.pool = pool;
        let r = resolve(q);
        check_shape(&r);
        let total = r.anchors.len() + r.discarded.len();
        prop_assert!(total <= pool.max(max_anchors));
        prop_assert!(total > 0, "every text names some place");
        prop_assert!(!r.anchors.is_empty() && r.anchors.len() <= max_anchors);
        let s = scores(&r);
        let kept = match cutoff {
            AnchorCutoff::Top(n) => n.min(s.len()),
            AnchorCutoff::RelativeToTop(x) => s.iter().filter(|v| **v >= x * s[0]).count(),
            AnchorCutoff::Gap(x) => 1 + s.windows(2).take_while(|w| w[1] >= x * w[0]).count(),
            _ => unreachable!(),
        };
        prop_assert_eq!(r.anchors.len(), kept.min(max_anchors));
        for (a, why) in &r.discarded {
            let want = if a.rank < kept { DiscardReason::OverMaxAnchors } else { DiscardReason::BelowCutoff };
            prop_assert_eq!(*why, want);
        }
    }
}
