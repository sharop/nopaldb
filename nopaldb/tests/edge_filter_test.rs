//! Filtro de aristas en `neighborhood` y `shortest_path_between`, y `within`
//! en el camino (#493, 0.11.16).
//!
//! Lo central es la equivalencia: el resultado con un filtro es el mismo que
//! sin filtro sobre el grafo del que se borraron las aristas excluidas. Se
//! comprueba en el MISMO grafo (filtrar, borrar y volver a consultar), para
//! que los `NodeId` y los desempates de PPR coincidan.

use std::collections::BTreeSet;

use nopaldb::{CandidateSet, Direction, Edge, EdgeFilter, EdgeId, ExpandOptions, Graph, Neighborhood, Node, NodeId, PathOptions, PropertyValue, Rank};

fn s(v: &str) -> PropertyValue {
    PropertyValue::String(v.into())
}

fn fuente(values: &[&str]) -> EdgeFilter {
    EdgeFilter::property_in("fuente", values.iter().map(|v| s(v)))
}

/// Autores ficticios: A-CITA->B sale de la fuente "f1", B-CITA->C de "f2",
/// A-CITA->D de "f1" y D-CITA->C sin fuente.
struct Biblioteca {
    g: Graph,
    a: NodeId,
    b: NodeId,
    c: NodeId,
    d: NodeId,
    ab: EdgeId,
    bc: EdgeId,
}

async fn biblioteca() -> Biblioteca {
    let g = Graph::in_memory().await.unwrap();
    let autor = |n: &str| Node::new("Autor").with_property("nombre", s(n));
    let a = g.add_node(autor("A")).await.unwrap();
    let b = g.add_node(autor("B")).await.unwrap();
    let c = g.add_node(autor("C")).await.unwrap();
    let d = g.add_node(autor("D")).await.unwrap();
    let ab = g.add_edge(Edge::new(a, b, "CITA").with_property("fuente", s("f1"))).await.unwrap();
    let bc = g.add_edge(Edge::new(b, c, "CITA").with_property("fuente", s("f2"))).await.unwrap();
    g.add_edge(Edge::new(a, d, "CITA").with_property("fuente", s("f1"))).await.unwrap();
    g.add_edge(Edge::new(d, c, "CITA")).await.unwrap();
    Biblioteca { g, a, b, c, d, ab, bc }
}

fn node_ids(nb: &Neighborhood) -> BTreeSet<NodeId> {
    nb.nodes.iter().map(|n| n.id).collect()
}

fn edge_ids(nb: &Neighborhood) -> BTreeSet<EdgeId> {
    nb.edges.iter().map(|e| e.id).collect()
}

#[tokio::test]
async fn within_restricts_nodes_but_not_edges_and_the_filter_does() {
    let x = biblioteca().await;
    let within: CandidateSet = [x.a, x.b, x.c].into_iter().collect();
    let opts = ExpandOptions { direction: Direction::Both, within: Some(within.clone()), ..Default::default() };
    let nb = x.g.neighborhood(&[x.a], 2, &opts).await.unwrap();
    assert!(edge_ids(&nb).contains(&x.bc), "within alone keeps B-C");

    let opts = ExpandOptions { edge_filter: Some(fuente(&["f1"])), ..opts };
    let nb = x.g.neighborhood(&[x.a], 2, &opts).await.unwrap();
    assert_eq!(node_ids(&nb), [x.a, x.b].into_iter().collect());
    assert_eq!(edge_ids(&nb), [x.ab].into_iter().collect());
}

#[tokio::test]
async fn a_node_reached_only_through_excluded_edges_does_not_enter() {
    let x = biblioteca().await;
    // C solo se alcanza por B-C (f2) o D-C (sin fuente): con f1 no entra.
    let opts = ExpandOptions { edge_filter: Some(fuente(&["f1"])), ..Default::default() };
    let nb = x.g.neighborhood(&[x.a], 3, &opts).await.unwrap();
    assert_eq!(node_ids(&nb), [x.a, x.b, x.d].into_iter().collect());
    assert!(!nb.depth_of.contains_key(&x.c));
    // La arista sin la propiedad tampoco pasa con f1+f2.
    let opts = ExpandOptions { edge_filter: Some(fuente(&["f1", "f2"])), ..Default::default() };
    let nb = x.g.neighborhood(&[x.d], 1, &opts).await.unwrap();
    assert_eq!(node_ids(&nb), [x.d].into_iter().collect());
}

#[tokio::test]
async fn empty_sets_let_nothing_through() {
    let x = biblioteca().await;
    for filter in [EdgeFilter::ids([]), fuente(&[])] {
        let opts = ExpandOptions { direction: Direction::Both, edge_filter: Some(filter.clone()), ..Default::default() };
        let nb = x.g.neighborhood(&[x.a], 3, &opts).await.unwrap();
        assert_eq!(node_ids(&nb), [x.a].into_iter().collect());
        assert!(nb.edges.is_empty());
        let p = PathOptions { edge_filter: Some(filter), ..Default::default() };
        assert!(x.g.shortest_path_between(x.a, x.b, &p).await.unwrap().is_none());
    }
    let p = PathOptions { within: Some(CandidateSet::ids([])), ..Default::default() };
    assert!(x.g.shortest_path_between(x.a, x.b, &p).await.unwrap().is_none());
    assert!(x.g.shortest_path_between(x.a, x.a, &p).await.unwrap().is_none(), "a == b outside within");
}

#[tokio::test]
async fn edge_ids_and_property_combine_with_and() {
    let x = biblioteca().await;
    let filter = EdgeFilter::ids([x.ab, x.bc]).and(fuente(&["f1"]));
    let opts = ExpandOptions { edge_filter: Some(filter), ..Default::default() };
    let nb = x.g.neighborhood(&[x.a], 3, &opts).await.unwrap();
    assert_eq!(node_ids(&nb), [x.a, x.b].into_iter().collect());
}

#[tokio::test]
async fn shortest_path_honours_within_and_the_edge_filter() {
    let x = biblioteca().await;
    // Sin restricción: A-B-C (B-C se insertó antes que D-C).
    let p = x.g.shortest_path_between(x.a, x.c, &PathOptions::default()).await.unwrap().unwrap();
    assert_eq!(p.nodes.iter().map(|n| n.id).collect::<Vec<_>>(), vec![x.a, x.b, x.c]);
    // Sin B en within: el camino pasa por D.
    let p = PathOptions { within: Some([x.a, x.c, x.d].into_iter().collect()), ..Default::default() };
    let path = x.g.shortest_path_between(x.a, x.c, &p).await.unwrap().unwrap();
    assert_eq!(path.nodes.iter().map(|n| n.id).collect::<Vec<_>>(), vec![x.a, x.d, x.c]);
    // Extremo fuera de within: no hay camino.
    let p = PathOptions { within: Some([x.a, x.b].into_iter().collect()), ..Default::default() };
    assert!(x.g.shortest_path_between(x.a, x.c, &p).await.unwrap().is_none());
    // Con f2 excluida queda A-D-C, pero D-C no tiene fuente: no hay camino.
    let p = PathOptions { edge_filter: Some(fuente(&["f1"])), ..Default::default() };
    assert!(x.g.shortest_path_between(x.a, x.c, &p).await.unwrap().is_none());
    // Las aristas del camino pasan el filtro.
    let p = PathOptions { edge_filter: Some(EdgeFilter::ids([x.ab])), ..Default::default() };
    let path = x.g.shortest_path_between(x.a, x.b, &p).await.unwrap().unwrap();
    assert_eq!(path.edges.iter().map(|e| e.id).collect::<Vec<_>>(), vec![x.ab]);
}

/// Generador determinista (LCG) para el grafo sembrado.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }
}

/// Grafo de 300 nodos y 1 200 aristas de dos tipos; cada arista lleva una
/// fuente de cinco, y una de cada diez no lleva ninguna.
async fn seeded(seed: u64) -> (Graph, Vec<NodeId>, Vec<(EdgeId, Option<u64>, bool)>) {
    let g = Graph::in_memory().await.unwrap();
    let mut rng = Lcg(seed);
    let mut nodes = Vec::new();
    for i in 0..300 {
        nodes.push(g.add_node(Node::new("Autor").with_property("i", PropertyValue::Int(i))).await.unwrap());
    }
    let mut edges = Vec::new();
    for _ in 0..1200 {
        let (a, b) = (nodes[rng.next(300) as usize], nodes[rng.next(300) as usize]);
        let tipo = if rng.next(3) == 0 { "RESENA" } else { "CITA" };
        let f = (rng.next(10) != 0).then(|| rng.next(5));
        let mut e = Edge::new(a, b, tipo);
        if let Some(f) = f {
            e = e.with_property("fuente", s(&format!("f{f}")));
        }
        let id = g.add_edge(e).await.unwrap();
        edges.push((id, f, rng.next(4) != 0));
    }
    (g, nodes, edges)
}

#[tokio::test]
async fn filtering_equals_deleting_the_excluded_edges() {
    for seed in [1u64, 7, 42] {
        let (g, nodes, edges) = seeded(seed).await;
        let mut rng = Lcg(seed ^ 0xabcd);
        let allowed_sources: Vec<String> = (0..5).filter(|_| rng.next(2) == 0).map(|f| format!("f{f}")).collect();
        let allowed_ids: Vec<EdgeId> = edges.iter().filter(|(_, _, keep)| *keep).map(|(id, _, _)| *id).collect();
        let filter = EdgeFilter::ids(allowed_ids.iter().copied())
            .and(EdgeFilter::property_in("fuente", allowed_sources.iter().map(|f| s(f))));
        let passes = |(id, f, _): &(EdgeId, Option<u64>, bool)| {
            allowed_ids.contains(id) && f.is_some_and(|f| allowed_sources.contains(&format!("f{f}")))
        };

        let seeds: Vec<NodeId> = (0..4).map(|_| nodes[rng.next(300) as usize]).collect();
        let pairs: Vec<(NodeId, NodeId)> =
            (0..20).map(|_| (nodes[rng.next(300) as usize], nodes[rng.next(300) as usize])).collect();
        let variants = [
            ExpandOptions { direction: Direction::Both, max_nodes: 10_000, ..Default::default() },
            ExpandOptions { direction: Direction::Outgoing, edge_types: Some(vec!["CITA".into()]), max_edges_per_node: Some(3), ..Default::default() },
            ExpandOptions { direction: Direction::Both, max_nodes: 25, rank: Rank::ppr(), ..Default::default() },
        ];

        let mut filtered = Vec::new();
        for v in &variants {
            let opts = ExpandOptions { edge_filter: Some(filter.clone()), ..v.clone() };
            filtered.push(g.neighborhood(&seeds, 3, &opts).await.unwrap());
        }
        let mut paths = Vec::new();
        for (a, b) in &pairs {
            let p = PathOptions { direction: Direction::Both, edge_filter: Some(filter.clone()), ..Default::default() };
            paths.push(g.shortest_path_between(*a, *b, &p).await.unwrap().map(|p| p.len()));
        }

        let excluded = edges.iter().filter(|e| !passes(e)).count();
        assert!(excluded > 100 && excluded < edges.len() - 100, "seed {seed}: the filter must be partial ({excluded})");
        assert!(filtered[0].nodes.len() > seeds.len(), "seed {seed}: the walk must reach something");
        for e in edges.iter().filter(|e| !passes(e)) {
            g.delete_edge(e.0).await.unwrap();
        }
        for (v, got) in variants.iter().zip(&filtered) {
            let want = g.neighborhood(&seeds, 3, v).await.unwrap();
            assert_eq!(node_ids(got), node_ids(&want), "seed {seed}: nodes");
            assert_eq!(got.nodes.iter().map(|n| n.id).collect::<Vec<_>>(), want.nodes.iter().map(|n| n.id).collect::<Vec<_>>(), "seed {seed}: order");
            assert_eq!(edge_ids(got), edge_ids(&want), "seed {seed}: edges");
            assert_eq!(got.depth_of, want.depth_of, "seed {seed}: depth");
            assert_eq!(got.score_of, want.score_of, "seed {seed}: ppr");
            assert_eq!(got.truncated, want.truncated, "seed {seed}: truncated");
        }
        for ((a, b), got) in pairs.iter().zip(&paths) {
            let p = PathOptions { direction: Direction::Both, ..Default::default() };
            let want = g.shortest_path_between(*a, *b, &p).await.unwrap().map(|p| p.len());
            assert_eq!(*got, want, "seed {seed}: path length");
        }
    }
}

#[tokio::test]
async fn no_filter_and_a_pass_everything_filter_give_the_same_result() {
    let (g, nodes, edges) = seeded(3).await;
    let all = EdgeFilter::ids(edges.iter().map(|e| e.0));
    for v in [
        ExpandOptions { direction: Direction::Both, max_nodes: 50, ..Default::default() },
        ExpandOptions { direction: Direction::Both, max_nodes: 20, rank: Rank::ppr(), max_edges_per_node: Some(4), ..Default::default() },
    ] {
        let plain = g.neighborhood(&nodes[..3], 2, &v).await.unwrap();
        let opts = ExpandOptions { edge_filter: Some(all.clone()), ..v };
        let with = g.neighborhood(&nodes[..3], 2, &opts).await.unwrap();
        assert_eq!(plain.nodes.iter().map(|n| n.id).collect::<Vec<_>>(), with.nodes.iter().map(|n| n.id).collect::<Vec<_>>());
        assert_eq!(edge_ids(&plain), edge_ids(&with));
        assert_eq!(plain.score_of, with.score_of);
    }
}
