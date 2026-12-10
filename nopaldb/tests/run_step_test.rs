//! `run_step` (#498, 0.11.16): un salto con reporte de lo no recorrido.
//!
//! Lo central es la equivalencia con `neighborhood(depth = 1)` en grafos
//! sembrados: sin truncado, las aristas de `run_step` son las del vecindario
//! orientadas desde cada origen, y los destinos son los nodos alcanzados más
//! las semillas que son destino de una arista del salto (las que
//! `neighborhood` no lista porque ya están a profundidad 0).

use std::collections::{BTreeSet, HashMap};

use nopaldb::{
    CandidateSet, Direction, Edge, EdgeFilter, ExpandOptions, Graph, Node, NodeId, PropertyValue, StepQuery,
    StepReport,
};

fn s(v: &str) -> PropertyValue {
    PropertyValue::String(v.into())
}

fn cita() -> Vec<String> {
    vec!["CITA".into()]
}

/// Biblioteca ficticia: L1 -CITA-> L2, L1 -CITA-> L3, L2 -CITA-> L3,
/// L3 -CITA-> A1 (un autor, por error de captura), L4 sin aristas.
struct Biblioteca {
    g: Graph,
    l1: NodeId,
    l2: NodeId,
    l3: NodeId,
    l4: NodeId,
    a1: NodeId,
}

async fn biblioteca() -> Biblioteca {
    let g = Graph::in_memory().await.unwrap();
    let libro = |n: &str| Node::new("Libro").with_property("titulo", s(n));
    let l1 = g.add_node(libro("L1")).await.unwrap();
    let l2 = g.add_node(libro("L2")).await.unwrap();
    let l3 = g.add_node(libro("L3")).await.unwrap();
    let l4 = g.add_node(libro("L4")).await.unwrap();
    let a1 = g.add_node(Node::new("Autor").with_property("nombre", s("A1"))).await.unwrap();
    g.add_edge(Edge::new(l1, l2, "CITA")).await.unwrap();
    g.add_edge(Edge::new(l1, l3, "CITA")).await.unwrap();
    g.add_edge(Edge::new(l2, l3, "CITA")).await.unwrap();
    g.add_edge(Edge::new(l3, a1, "CITA")).await.unwrap();
    Biblioteca { g, l1, l2, l3, l4, a1 }
}

fn pairs(r: &StepReport) -> Vec<(NodeId, NodeId)> {
    r.edges.iter().map(|e| (e.source, e.target)).collect()
}

#[tokio::test]
async fn a_target_that_is_also_a_source_counts() {
    let x = biblioteca().await;
    let r = x.g.run_step(StepQuery::new(vec![x.l1, x.l2], cita())).await.unwrap();
    assert_eq!(pairs(&r), vec![(x.l1, x.l2), (x.l1, x.l3), (x.l2, x.l3)]);
    assert_eq!(r.target_ids(), vec![x.l2, x.l3]);
    assert!(!r.truncated);

    // `neighborhood` no lista a L2 como alcanzado: ya es semilla.
    let nb = x.g.neighborhood(&[x.l1, x.l2], 1, &ExpandOptions::default()).await.unwrap();
    let reached: Vec<NodeId> = nb.nodes.iter().map(|n| n.id).filter(|id| nb.depth_of[id] == 1).collect();
    assert_eq!(reached, vec![x.l3]);
}

#[tokio::test]
async fn steps_chain_through_target_ids() {
    let x = biblioteca().await;
    let first = x.g.run_step(StepQuery::new(vec![x.l1], cita())).await.unwrap();
    let mut q = StepQuery::new(first.target_ids(), cita());
    q.target_labels = Some(vec!["Libro".into()]);
    let second = x.g.run_step(q).await.unwrap();
    assert_eq!(pairs(&second), vec![(x.l2, x.l3)]);
    assert_eq!(second.rejected_by_label, vec![x.a1]);
    // L3 pasó un tipo y filtro, pero su destino se descartó.
    let l3 = second.sources.iter().find(|o| o.source == x.l3).unwrap();
    assert_eq!((l3.expanded, l3.edges_passed, l3.edges_kept), (true, 1, 0));
}

#[tokio::test]
async fn dead_end_missing_and_repeated_sources() {
    let x = biblioteca().await;
    let ghost = uuid::Uuid::new_v4();
    let r = x.g.run_step(StepQuery::new(vec![x.l4, ghost, x.l4, x.l2], cita())).await.unwrap();
    assert_eq!(r.missing_sources, vec![ghost]);
    let outcomes: Vec<(NodeId, bool, usize)> = r.sources.iter().map(|o| (o.source, o.expanded, o.edges_passed)).collect();
    assert_eq!(outcomes, vec![(x.l4, true, 0), (x.l2, true, 1)]);
    assert_eq!(pairs(&r), vec![(x.l2, x.l3)]);
}

#[tokio::test]
async fn incoming_and_both_orient_edges_from_the_source() {
    let x = biblioteca().await;
    let mut q = StepQuery::new(vec![x.l3], cita());
    q.direction = Direction::Incoming;
    let r = x.g.run_step(q).await.unwrap();
    assert_eq!(pairs(&r), vec![(x.l3, x.l1), (x.l3, x.l2)]);
    assert!(r.edges.iter().all(|e| e.edge.target == x.l3));

    // Con `Both`, la arista L1-L2 sale una vez desde cada origen; dentro de
    // un origen, salientes y después entrantes.
    let mut q = StepQuery::new(vec![x.l1, x.l2], cita());
    q.direction = Direction::Both;
    let r = x.g.run_step(q).await.unwrap();
    assert_eq!(pairs(&r), vec![(x.l1, x.l2), (x.l1, x.l3), (x.l2, x.l3), (x.l2, x.l1)]);
    assert_eq!(r.target_ids(), vec![x.l2, x.l3, x.l1]);
}

#[tokio::test]
async fn a_self_loop_with_both_counts_once() {
    let g = Graph::in_memory().await.unwrap();
    let a = g.add_node(Node::new("Libro")).await.unwrap();
    g.add_edge(Edge::new(a, a, "CITA")).await.unwrap();
    let mut q = StepQuery::new(vec![a], cita());
    q.direction = Direction::Both;
    let r = g.run_step(q).await.unwrap();
    assert_eq!(pairs(&r), vec![(a, a)]);
    assert_eq!(r.target_ids(), vec![a]);
}

#[tokio::test]
async fn within_rejects_targets_without_restricting_sources() {
    let x = biblioteca().await;
    let mut q = StepQuery::new(vec![x.l1], cita());
    q.within = Some([x.l3].into_iter().collect::<CandidateSet>());
    let r = x.g.run_step(q).await.unwrap();
    assert_eq!(pairs(&r), vec![(x.l1, x.l3)]);
    assert_eq!(r.rejected_by_within, vec![x.l2]);
}

/// Un hub con 300 aristas `RESENA` y 20 `CITA` después, para el tope.
async fn hub() -> (Graph, NodeId) {
    let g = Graph::in_memory().await.unwrap();
    let h = g.add_node(Node::new("Libro")).await.unwrap();
    for i in 0..320 {
        let t = g.add_node(Node::new("Libro")).await.unwrap();
        let tipo = if i < 300 { "RESENA" } else { "CITA" };
        let fuente = if i % 2 == 0 { "f1" } else { "f2" };
        g.add_edge(Edge::new(h, t, tipo).with_property("fuente", s(fuente))).await.unwrap();
    }
    (g, h)
}

#[tokio::test]
async fn ids_unread_reports_what_the_cap_left_unexamined() {
    let (g, h) = hub().await;

    // Sin tope: nada sin leer.
    let r = g.run_step(StepQuery::new(vec![h], cita())).await.unwrap();
    assert_eq!((r.sources[0].edges_passed, r.sources[0].ids_unread), (20, 0));

    // Tope 5 con filtro de tipo: se examinan 300 RESENA + 5 CITA.
    let mut q = StepQuery::new(vec![h], cita());
    q.max_edges_per_node = Some(5);
    let r = g.run_step(q).await.unwrap();
    assert_eq!((r.sources[0].edges_passed, r.sources[0].ids_unread), (5, 15));

    // El tope se llena justo con la última arista: nada queda sin leer.
    let mut q = StepQuery::new(vec![h], cita());
    q.max_edges_per_node = Some(20);
    let r = g.run_step(q).await.unwrap();
    assert_eq!((r.sources[0].edges_passed, r.sources[0].ids_unread), (20, 0));

    // Con filtro por propiedad: lo sin leer no dice cuántos habrían pasado.
    let mut q = StepQuery::new(vec![h], cita());
    q.edge_filter = Some(EdgeFilter::property_in("fuente", [s("f1")]));
    q.max_edges_per_node = Some(3);
    let r = g.run_step(q).await.unwrap();
    assert_eq!(r.sources[0].edges_passed, 3);
    // Las CITA con f1 son la 300, 302 y 304: se examinan 305 ids de 320.
    assert_eq!(r.sources[0].ids_unread, 15);

    // Tope 0: no se examina ninguna.
    let mut q = StepQuery::new(vec![h], cita());
    q.max_edges_per_node = Some(0);
    let r = g.run_step(q).await.unwrap();
    assert_eq!((r.sources[0].edges_passed, r.sources[0].ids_unread), (0, 320));
}

#[tokio::test]
async fn ids_unread_with_a_single_type_is_the_rest_of_the_adjacency() {
    // Un solo tipo: todas pasan, y lo sin examinar es el resto de la adyacencia.
    let g = Graph::in_memory().await.unwrap();
    let h = g.add_node(Node::new("Libro")).await.unwrap();
    for _ in 0..10 {
        let t = g.add_node(Node::new("Libro")).await.unwrap();
        g.add_edge(Edge::new(h, t, "CITA")).await.unwrap();
    }
    let mut q = StepQuery::new(vec![h], cita());
    q.max_edges_per_node = Some(4);
    let r = g.run_step(q).await.unwrap();
    assert_eq!((r.sources[0].edges_passed, r.sources[0].ids_unread), (4, 6));
}

#[tokio::test]
async fn max_targets_cuts_mid_source_and_skips_the_rest() {
    let x = biblioteca().await;
    // L2 -> L3 se acepta; L1 llega a L2 (nuevo, no cabe) y a L3 (ya aceptado).
    let mut q = StepQuery::new(vec![x.l2, x.l1, x.l3], cita());
    q.max_targets = 1;
    let r = x.g.run_step(q).await.unwrap();
    assert!(r.truncated);
    assert_eq!(r.target_ids(), vec![x.l3]);
    assert_eq!(pairs(&r), vec![(x.l2, x.l3), (x.l1, x.l3)]);
    let outcomes: Vec<(NodeId, bool, usize, usize)> =
        r.sources.iter().map(|o| (o.source, o.expanded, o.edges_passed, o.edges_kept)).collect();
    assert_eq!(outcomes, vec![(x.l2, true, 1, 1), (x.l1, true, 2, 1), (x.l3, false, 0, 0)]);
}

#[tokio::test]
async fn validation_errors_and_empty_from() {
    let x = biblioteca().await;
    assert!(x.g.run_step(StepQuery::new(vec![x.l1], Vec::new())).await.is_err());
    let mut q = StepQuery::new(vec![x.l1], cita());
    q.max_targets = 0;
    assert!(x.g.run_step(q).await.is_err());
    let r = x.g.run_step(StepQuery::new(Vec::new(), cita())).await.unwrap();
    assert!(r.edges.is_empty() && r.targets.is_empty() && r.sources.is_empty() && !r.truncated);
}

// ── Equivalencia con `neighborhood(depth = 1)` ──────────────────────────

/// Generador determinista (LCG) para el grafo sembrado.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }
}

/// 300 nodos (dos etiquetas) y 1 200 aristas de dos tipos con una fuente de
/// cinco; algunos self-loops por azar.
async fn seeded(seed: u64) -> (Graph, Vec<NodeId>) {
    let g = Graph::in_memory().await.unwrap();
    let mut rng = Lcg(seed);
    let mut nodes = Vec::new();
    for i in 0..300 {
        let label = if rng.next(4) == 0 { "Autor" } else { "Libro" };
        nodes.push(g.add_node(Node::new(label).with_property("i", PropertyValue::Int(i))).await.unwrap());
    }
    for _ in 0..1200 {
        let (a, b) = (nodes[rng.next(300) as usize], nodes[rng.next(300) as usize]);
        let tipo = if rng.next(3) == 0 { "RESENA" } else { "CITA" };
        let f = rng.next(5);
        g.add_edge(Edge::new(a, b, tipo).with_property("fuente", s(&format!("f{f}")))).await.unwrap();
    }
    (g, nodes)
}

#[tokio::test]
async fn run_step_matches_neighborhood_at_depth_one() {
    for seed in [1u64, 7, 42] {
        let (g, nodes) = seeded(seed).await;
        let mut rng = Lcg(seed ^ 0xabc);
        let label_of: HashMap<NodeId, String> = g
            .get_nodes(&nodes)
            .await
            .unwrap()
            .into_iter()
            .flatten()
            .map(|n| (n.id, n.label))
            .collect();
        let within: CandidateSet = nodes.iter().copied().filter(|_| rng.next(3) != 0).collect();
        let mut checked_seed_targets = 0;
        for direction in [Direction::Outgoing, Direction::Incoming, Direction::Both] {
            for variant in 0..5 {
                let seeds: Vec<NodeId> = (0..12).map(|_| nodes[rng.next(300) as usize]).collect();
                let types = vec!["CITA".to_string()];
                let filter = (variant == 1 || variant == 4).then(|| EdgeFilter::property_in("fuente", [s("f0"), s("f3")]));
                let labels = (variant == 2 || variant == 4).then(|| vec!["Libro".to_string()]);
                let within = (variant == 3 || variant == 4).then(|| within.clone());
                // Con `Both` y tope, una arista entre dos semillas puede quedar
                // dentro del tope de una y fuera del de la otra; `neighborhood`
                // la lista una vez y la comparación no sabría desde cuál.
                let cap = (variant == 0 && direction != Direction::Both).then_some(2);

                let opts = ExpandOptions {
                    direction,
                    edge_types: Some(types.clone()),
                    labels: labels.clone(),
                    max_nodes: usize::MAX,
                    max_edges_per_node: cap,
                    within: within.clone(),
                    edge_filter: filter.clone(),
                    ..Default::default()
                };
                let nb = g.neighborhood(&seeds, 1, &opts).await.unwrap();

                let mut q = StepQuery::new(seeds.clone(), types);
                q.direction = direction;
                q.edge_filter = filter;
                q.target_labels = labels.clone();
                q.within = within.clone();
                q.max_targets = usize::MAX;
                q.max_edges_per_node = cap;
                let r = g.run_step(q).await.unwrap();
                assert!(!r.truncated && !nb.truncated);

                // Aristas esperadas: las del vecindario, orientadas desde cada
                // semilla incidente; una semilla destino debe pasar los filtros
                // de destino (en `neighborhood` las semillas no se filtran).
                let seed_set: BTreeSet<NodeId> = seeds.iter().copied().collect();
                let target_ok = |id: &NodeId| {
                    labels.as_ref().is_none_or(|l| l.contains(&label_of[id]))
                        && within.as_ref().is_none_or(|w| w.contains(id))
                };
                let mut expected: BTreeSet<(NodeId, NodeId, uuid::Uuid)> = BTreeSet::new();
                for e in &nb.edges {
                    let mut add = |src: NodeId, other: NodeId| {
                        if !seed_set.contains(&other) || target_ok(&other) {
                            expected.insert((src, other, e.id));
                        }
                    };
                    let (from_source, from_target) = match direction {
                        Direction::Outgoing => (true, false),
                        Direction::Incoming => (false, true),
                        Direction::Both => (true, true),
                    };
                    if from_source && seed_set.contains(&e.source) {
                        add(e.source, e.target);
                    }
                    // Un self-loop con `Both` cuenta una vez.
                    if from_target && seed_set.contains(&e.target) && !(from_source && e.source == e.target) {
                        add(e.target, e.source);
                    }
                }
                let got: BTreeSet<(NodeId, NodeId, uuid::Uuid)> =
                    r.edges.iter().map(|e| (e.source, e.target, e.edge.id)).collect();
                assert_eq!(got.len(), r.edges.len(), "seed {seed} {direction:?} v{variant}: aristas repetidas");
                assert_eq!(got, expected, "seed {seed} {direction:?} v{variant}: aristas");

                // Destinos: alcanzados por el vecindario + semillas destino.
                let reached: BTreeSet<NodeId> =
                    nb.nodes.iter().map(|n| n.id).filter(|id| nb.depth_of[id] == 1).collect();
                let seed_targets: BTreeSet<NodeId> =
                    expected.iter().map(|t| t.1).filter(|id| seed_set.contains(id)).collect();
                checked_seed_targets += seed_targets.len();
                let want: BTreeSet<NodeId> = reached.union(&seed_targets).copied().collect();
                let targets: BTreeSet<NodeId> = r.target_ids().into_iter().collect();
                assert_eq!(targets, want, "seed {seed} {direction:?} v{variant}: destinos");

                // Contabilidad por origen.
                let kept: usize = r.sources.iter().map(|o| o.edges_kept).sum();
                assert_eq!(kept, r.edges.len());
                assert!(r.sources.iter().all(|o| o.expanded && o.edges_kept <= o.edges_passed));
            }
        }
        assert!(checked_seed_targets > 0, "seed {seed}: ningún caso de semilla destino");
    }
}
