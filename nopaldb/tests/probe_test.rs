//! `probe` (#500, 0.11.16): resumen de los tipos de relación alrededor de un
//! conjunto de nodos.
//!
//! Lo central es la equivalencia con `run_step`: con una sola dirección y
//! sin tope, cada fila (tipo, dirección) tiene las mismas aristas, los mismos
//! orígenes con salida y los mismos vecinos distintos que un `run_step` por
//! ese tipo y dirección, y las etiquetas de sus destinos.

use std::collections::{BTreeMap, BTreeSet};

use nopaldb::{Direction, Edge, EdgeFilter, Graph, Node, NodeId, ProbeQuery, ProbeReport, PropertyValue, StepQuery};

fn s(v: &str) -> PropertyValue {
    PropertyValue::String(v.into())
}

/// (tipo, dirección, aristas, orígenes, vecinos) de cada fila, en orden.
fn rows(r: &ProbeReport) -> Vec<(String, Direction, usize, usize, usize)> {
    r.relations.iter().map(|x| (x.edge_type.clone(), x.direction, x.edges, x.sources, x.neighbors)).collect()
}

fn row(t: &str, d: Direction, e: usize, s: usize, n: usize) -> (String, Direction, usize, usize, usize) {
    (t.to_string(), d, e, s, n)
}

/// Biblioteca ficticia: L1 -CITA-> L2, L1 -CITA-> L3, L2 -CITA-> L3,
/// L2 -ESCRITO_POR-> A1, L3 -ESCRITO_POR-> A1, L4 sin aristas.
struct Biblioteca {
    g: Graph,
    l1: NodeId,
    l2: NodeId,
    l3: NodeId,
    l4: NodeId,
}

async fn biblioteca() -> Biblioteca {
    let g = Graph::in_memory().await.unwrap();
    let libro = |n: &str| Node::new("Libro").with_property("titulo", s(n));
    let l1 = g.add_node(libro("L1")).await.unwrap();
    let l2 = g.add_node(libro("L2")).await.unwrap();
    let l3 = g.add_node(libro("L3")).await.unwrap();
    let l4 = g.add_node(libro("L4")).await.unwrap();
    let a1 = g.add_node(Node::new("Autor").with_property("nombre", s("A1"))).await.unwrap();
    g.add_edge(Edge::new(l1, l2, "CITA").with_property("fuente", s("f1"))).await.unwrap();
    g.add_edge(Edge::new(l1, l3, "CITA").with_property("fuente", s("f2"))).await.unwrap();
    g.add_edge(Edge::new(l2, l3, "CITA").with_property("fuente", s("f1"))).await.unwrap();
    g.add_edge(Edge::new(l2, a1, "ESCRITO_POR")).await.unwrap();
    g.add_edge(Edge::new(l3, a1, "ESCRITO_POR")).await.unwrap();
    Biblioteca { g, l1, l2, l3, l4 }
}

#[tokio::test]
async fn one_row_per_type_and_direction_both_by_default() {
    let x = biblioteca().await;
    let r = x.g.probe(ProbeQuery::new(vec![x.l2])).await.unwrap();
    // L2: sale CITA a L3, sale ESCRITO_POR a A1, entra CITA desde L1.
    assert_eq!(
        rows(&r),
        vec![
            row("CITA", Direction::Outgoing, 1, 1, 1),
            row("CITA", Direction::Incoming, 1, 1, 1),
            row("ESCRITO_POR", Direction::Outgoing, 1, 1, 1),
        ]
    );
    assert!(r.relations.iter().all(|x| x.neighbor_labels.is_empty()));
    assert!(!r.truncated);
}

#[tokio::test]
async fn an_edge_between_two_members_counts_from_each_side() {
    let x = biblioteca().await;
    let r = x.g.probe(ProbeQuery::new(vec![x.l1, x.l2, x.l3])).await.unwrap();
    assert_eq!(
        rows(&r),
        vec![
            // Empate en aristas: salida antes que entrada.
            row("CITA", Direction::Outgoing, 3, 2, 2),
            row("CITA", Direction::Incoming, 3, 2, 2),
            row("ESCRITO_POR", Direction::Outgoing, 2, 2, 1),
        ]
    );
}

#[tokio::test]
async fn neighbor_labels_count_distinct_neighbors() {
    let x = biblioteca().await;
    let mut q = ProbeQuery::new(vec![x.l1, x.l2]);
    q.direction = Direction::Outgoing;
    q.neighbor_labels = true;
    let r = x.g.probe(q).await.unwrap();
    let cita = r.relations.iter().find(|x| x.edge_type == "CITA").unwrap();
    // L1→L2, L1→L3, L2→L3: 3 aristas, 2 vecinos distintos (L2, L3).
    assert_eq!((cita.edges, cita.neighbors), (3, 2));
    assert_eq!(cita.neighbor_labels, vec![("Libro".to_string(), 2)]);
    let escrito = r.relations.iter().find(|x| x.edge_type == "ESCRITO_POR").unwrap();
    assert_eq!(escrito.neighbor_labels, vec![("Autor".to_string(), 1)]);
}

#[tokio::test]
async fn missing_repeated_and_isolated_members() {
    let x = biblioteca().await;
    let ghost = uuid::Uuid::new_v4();
    let r = x.g.probe(ProbeQuery::new(vec![x.l4, ghost, x.l4])).await.unwrap();
    assert_eq!(r.missing_sources, vec![ghost]);
    assert_eq!(r.sources.iter().map(|p| (p.source, p.edges_read)).collect::<Vec<_>>(), vec![(x.l4, 0)]);
    assert!(r.relations.is_empty());

    let r = x.g.probe(ProbeQuery::new(Vec::new())).await.unwrap();
    assert!(r.relations.is_empty() && r.sources.is_empty() && !r.truncated);
}

#[tokio::test]
async fn a_self_loop_counts_once_and_follows_the_requested_direction() {
    let g = Graph::in_memory().await.unwrap();
    let a = g.add_node(Node::new("Libro")).await.unwrap();
    g.add_edge(Edge::new(a, a, "CITA")).await.unwrap();
    let r = g.probe(ProbeQuery::new(vec![a])).await.unwrap();
    assert_eq!(rows(&r), vec![row("CITA", Direction::Outgoing, 1, 1, 1)]);
    let mut q = ProbeQuery::new(vec![a]);
    q.direction = Direction::Incoming;
    let r = g.probe(q).await.unwrap();
    assert_eq!(rows(&r), vec![row("CITA", Direction::Incoming, 1, 1, 1)]);
}

#[tokio::test]
async fn the_edge_filter_applies_before_counting() {
    let x = biblioteca().await;
    let mut q = ProbeQuery::new(vec![x.l1]);
    q.edge_filter = Some(EdgeFilter::property_in("fuente", [s("f1")]));
    let r = x.g.probe(q).await.unwrap();
    assert_eq!(rows(&r), vec![row("CITA", Direction::Outgoing, 1, 1, 1)]);
}

#[tokio::test]
async fn the_cap_makes_counts_lower_bounds_and_says_so() {
    let g = Graph::in_memory().await.unwrap();
    let h = g.add_node(Node::new("Libro")).await.unwrap();
    for i in 0..30 {
        let t = g.add_node(Node::new("Libro")).await.unwrap();
        g.add_edge(Edge::new(h, t, if i < 20 { "CITA" } else { "RESENA" })).await.unwrap();
    }
    let mut q = ProbeQuery::new(vec![h]);
    q.max_edges_per_node = Some(10);
    let r = g.probe(q).await.unwrap();
    assert!(r.truncated);
    assert_eq!((r.sources[0].edges_read, r.sources[0].ids_unread), (10, 20));
    assert_eq!(rows(&r), vec![row("CITA", Direction::Outgoing, 10, 1, 10)]);

    let r = g.probe(ProbeQuery::new(vec![h])).await.unwrap();
    assert!(!r.truncated);
    assert_eq!(
        rows(&r),
        vec![row("CITA", Direction::Outgoing, 20, 1, 20), row("RESENA", Direction::Outgoing, 10, 1, 10)]
    );
}

// ── Equivalencia con `run_step` ────────────────────────────────────────

struct Lcg(u64);
impl Lcg {
    fn next(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }
}

const TYPES: [&str; 4] = ["CITA", "RESENA", "ESCRITO_POR", "TRADUCE"];

/// 300 nodos (dos etiquetas), 1 200 aristas de cuatro tipos con una fuente
/// de cinco; algunos self-loops por azar.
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
        let tipo = TYPES[rng.next(4) as usize];
        let f = rng.next(5);
        g.add_edge(Edge::new(a, b, tipo).with_property("fuente", s(&format!("f{f}")))).await.unwrap();
    }
    (g, nodes)
}

#[tokio::test]
async fn probe_matches_run_step_per_type_and_direction() {
    for seed in [1u64, 7, 42] {
        let (g, nodes) = seeded(seed).await;
        let mut rng = Lcg(seed ^ 0x5eed);
        for variant in 0..2 {
            let from: Vec<NodeId> = (0..15).map(|_| nodes[rng.next(300) as usize]).collect();
            let filter = (variant == 1).then(|| EdgeFilter::property_in("fuente", [s("f0"), s("f2")]));
            let mut both_total = 0;
            for direction in [Direction::Outgoing, Direction::Incoming] {
                let mut q = ProbeQuery::new(from.clone());
                q.direction = direction;
                q.edge_filter = filter.clone();
                q.neighbor_labels = true;
                let r = g.probe(q).await.unwrap();
                assert!(!r.truncated);
                let got: BTreeMap<String, _> = r
                    .relations
                    .iter()
                    .map(|x| {
                        assert_eq!(x.direction, direction);
                        (x.edge_type.clone(), (x.edges, x.sources, x.neighbors, x.neighbor_labels.clone()))
                    })
                    .collect();
                assert_eq!(got.len(), r.relations.len(), "una fila por tipo");

                let mut want = BTreeMap::new();
                for t in TYPES {
                    let mut sq = StepQuery::new(from.clone(), vec![t.to_string()]);
                    sq.direction = direction;
                    sq.edge_filter = filter.clone();
                    sq.max_targets = usize::MAX;
                    let step = g.run_step(sq).await.unwrap();
                    if step.edges.is_empty() {
                        continue;
                    }
                    let sources = step.sources.iter().filter(|o| o.edges_passed > 0).count();
                    let mut labels: BTreeMap<String, usize> = BTreeMap::new();
                    for n in &step.targets {
                        *labels.entry(n.label.clone()).or_default() += 1;
                    }
                    let mut labels: Vec<(String, usize)> = labels.into_iter().collect();
                    labels.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                    want.insert(t.to_string(), (step.edges.len(), sources, step.targets.len(), labels));
                }
                assert_eq!(got, want, "seed {seed} v{variant} {direction:?}");
                both_total += r.relations.iter().map(|x| x.edges).sum::<usize>();
            }

            // `Both`: cada arista incidente una vez por miembro; un self-loop
            // está en las dos listas de una dirección y aquí cuenta una vez.
            let mut q = ProbeQuery::new(from.clone());
            q.edge_filter = filter.clone();
            let r = g.probe(q).await.unwrap();
            let members: BTreeSet<NodeId> = from.iter().copied().collect();
            let mut loops = 0;
            for id in &members {
                let mut sq = StepQuery::new(vec![*id], TYPES.iter().map(|t| t.to_string()).collect());
                sq.edge_filter = filter.clone();
                sq.max_targets = usize::MAX;
                loops += g.run_step(sq).await.unwrap().edges.iter().filter(|e| e.edge.source == e.edge.target).count();
            }
            let total: usize = r.relations.iter().map(|x| x.edges).sum();
            assert_eq!(total, both_total - loops, "seed {seed} v{variant} Both");
            let read: usize = r.sources.iter().map(|p| p.edges_read).sum();
            assert_eq!(read, total);
        }
    }
}
