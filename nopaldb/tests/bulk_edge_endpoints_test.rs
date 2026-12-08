//! #485: `add_edges_batch` (and the `BulkLoader` on top of it) checks the
//! endpoints of every edge, like `add_edge`. A batch with a missing endpoint
//! fails whole: no edge, no adjacency, no schema entry.

use nopaldb::{Direction, Edge, Graph, Node, NopalError};

fn missing(err: &NopalError, id: uuid::Uuid) -> bool {
    matches!(err, NopalError::NodeNotFound(s) if *s == id.to_string())
}

#[tokio::test]
async fn a_batch_with_a_missing_endpoint_writes_nothing() {
    let g = Graph::in_memory().await.unwrap();
    let a = g.add_node(Node::new("P")).await.unwrap();
    let b = g.add_node(Node::new("P")).await.unwrap();
    let ghost = uuid::Uuid::now_v7();

    // Missing target, after a valid edge in the same batch.
    let good = Edge::new(a, b, "R");
    let err = g
        .add_edges_batch(vec![good.clone(), Edge::new(a, ghost, "OTRO")])
        .await
        .unwrap_err();
    assert!(missing(&err, ghost), "{err}");

    // Missing source.
    let err = g.add_edges_batch(vec![Edge::new(ghost, b, "OTRO")]).await.unwrap_err();
    assert!(missing(&err, ghost), "{err}");

    assert_eq!(g.edge_count().await.unwrap(), 0);
    assert!(g.get_edge(good.id).await.is_err(), "the valid edge of the failed batch is not written");
    assert!(g.neighbors(a, Direction::Both).await.unwrap().is_empty());
    assert!(g.get_edge_types().await.unwrap().is_empty(), "the schema saw nothing");

    // The same batch without the bad edge goes in.
    g.add_edges_batch(vec![good.clone()]).await.unwrap();
    assert_eq!(g.edge_count().await.unwrap(), 1);
    assert_eq!(g.neighbors(a, Direction::Outgoing).await.unwrap(), vec![b]);
}

#[tokio::test]
async fn single_and_batch_paths_agree() {
    let g = Graph::in_memory().await.unwrap();
    let a = g.add_node(Node::new("P")).await.unwrap();
    let ghost = uuid::Uuid::now_v7();
    let one = g.add_edge(Edge::new(a, ghost, "R")).await.unwrap_err();
    let many = g.add_edges_batch(vec![Edge::new(a, ghost, "R")]).await.unwrap_err();
    assert!(missing(&one, ghost) && missing(&many, ghost), "{one} / {many}");
}

/// The edge buffer can fill while nodes of the same loader are still
/// buffered: the loader writes them first, so a valid load is not refused.
#[tokio::test]
async fn loader_writes_its_pending_nodes_before_an_edge_batch() {
    let g = Graph::in_memory().await.unwrap();
    let mut bl = g.bulk_loader(2);
    let a = Node::new("P");
    let b = Node::new("P");
    let c = Node::new("P");
    let (ia, ib, ic) = (a.id, b.id, c.id);
    bl.add_node(a).await.unwrap();
    bl.add_node(b).await.unwrap(); // node buffer full: a, b written
    bl.add_node(c).await.unwrap(); // c still buffered
    bl.add_edge(Edge::new(ia, ic, "R")).await.unwrap();
    bl.add_edge(Edge::new(ib, ic, "R")).await.unwrap(); // edge buffer full, needs c
    let stats = bl.finish().await.unwrap();
    assert_eq!((stats.nodes_inserted, stats.edges_inserted), (3, 2));
    assert_eq!(g.edge_count().await.unwrap(), 2);
    let mut into_c = g.neighbors(ic, Direction::Incoming).await.unwrap();
    into_c.sort();
    let mut want = vec![ia, ib];
    want.sort();
    assert_eq!(into_c, want);
}

#[tokio::test]
async fn loader_refuses_an_edge_to_a_missing_node() {
    let g = Graph::in_memory().await.unwrap();
    let mut bl = g.bulk_loader(100);
    let a = Node::new("P");
    let ia = a.id;
    let ghost = uuid::Uuid::now_v7();
    bl.add_node(a).await.unwrap();
    bl.add_edge(Edge::new(ia, ghost, "R")).await.unwrap(); // buffered
    let err = bl.finish().await.unwrap_err();
    assert!(missing(&err, ghost), "{err}");
    assert_eq!(g.node_count().await.unwrap(), 1, "the nodes were written");
    assert_eq!(g.edge_count().await.unwrap(), 0);
}
