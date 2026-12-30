// tests/nql_one_hop_aggregation_reads_test.rs
//
// A one-hop pattern with aggregations reads only the nodes it reaches
// (#553). Until 0.11.20 it read and decoded every node of the graph to
// pre-compute algorithms, even when the query named none: the cost grew with
// the graph, and a node record that cannot be read, anywhere, failed the
// query. The test writes such a record outside the labels of the queries and
// checks that the rows are the same as before it.
//
// Fictional domain: a library. Members borrow books; each book has a shelf.

use nopaldb::types::{Edge, Node, PropertyValue};
use nopaldb::Graph;

fn s(v: &str) -> PropertyValue {
    PropertyValue::String(v.to_string())
}

/// Aggregations of one hop that name no algorithm.
const QUERIES: [&str; 7] = [
    "find m.name, count(b) from (m:Member)-[:BORROWS]->(b:Book)",
    "find b.shelf, count(*), sum(b.pages) from (m:Member)-[:BORROWS]->(b:Book) group by b.shelf",
    "find m.name, max(b.pages) from (m:Member)-[:BORROWS]->(b:Book) where b.pages > 100",
    "find b.title, count(m) from (m:Member)-[:BORROWS]->(b:Book) group by b.title having count(m) > 1",
    "find m.name, count(b) from (m:Member {name: 'ana'})-[:BORROWS]->(b:Book)",
    "find b.title, count(m) from (b:Book)<-[:BORROWS]-(m:Member)",
    "find count(*) from (m:Member)-[r:BORROWS]->(b:Book) where r.days >= 7",
];

async fn library() -> Graph {
    let g = Graph::in_memory().await.unwrap();
    let mut members = Vec::new();
    for name in ["ana", "beto", "carla", "dario"] {
        members.push(g.add_node(Node::new("Member").with_property("name", s(name))).await.unwrap());
    }
    let mut books = Vec::new();
    for (i, (title, shelf, pages)) in
        [("quijote", "a", 900), ("aleph", "b", 150), ("pedro", "a", 120), ("ficciones", "b", 90)].into_iter().enumerate()
    {
        let book = Node::new("Book")
            .with_property("title", s(title))
            .with_property("shelf", s(shelf))
            .with_property("pages", PropertyValue::Int(pages));
        books.push((i, g.add_node(book).await.unwrap()));
    }
    for (k, m) in members.iter().enumerate() {
        for (i, b) in &books {
            if (k + i) % 3 != 0 {
                let edge = Edge::new(*m, *b, "BORROWS").with_property("days", PropertyValue::Int((3 * k + i) as i64));
                g.add_edge(edge).await.unwrap();
            }
        }
    }
    g
}

async fn rows(g: &Graph, q: &str) -> Vec<String> {
    let result = g.execute_nql(q).await.unwrap_or_else(|e| panic!("{q}: {e}"));
    result.rows().iter().map(|r| format!("{:?}", r.values.iter().collect::<std::collections::BTreeMap<_, _>>())).collect()
}

#[tokio::test]
async fn a_node_the_query_does_not_reach_is_not_read() {
    let g = library().await;
    let mut before = Vec::new();
    for q in QUERIES {
        let r = rows(&g, q).await;
        assert!(!r.is_empty(), "{q}");
        before.push(r);
    }

    // A node record under no label, whose bytes are not a node.
    let mut key = vec![b'n'];
    key.extend_from_slice(&[0xab; 16]);
    g.storage().debug_raw_insert("entities", &key, &[0xc1]).unwrap();
    assert!(g.get_all_nodes().await.is_err(), "the record must be unreadable");

    for (q, expected) in QUERIES.iter().zip(before) {
        assert_eq!(rows(&g, q).await, expected, "{q}");
    }
}

/// With an algorithm in the projection the nodes are still read: a member
/// only has the edges it borrows, so its degree is its count.
#[cfg(feature = "algorithms")]
#[tokio::test]
async fn an_algorithm_in_the_projection_is_still_computed() {
    let g = library().await;
    let q = "find m.name, count(b) as n, max(degree(m)) as d from (m:Member)-[:BORROWS]->(b:Book) group by m.name";
    let result = g.execute_nql(q).await.unwrap();
    assert_eq!(result.rows().len(), 4);
    for row in result.rows() {
        let n = &row.values["n"];
        let d = row.values["d"].as_number();
        assert_eq!(d, n.as_number(), "{:?}", row.values);
    }
}
