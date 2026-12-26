// tests/nql_pattern_properties_test.rs
//
// Properties that every way of running an NQL pattern must keep (contract 5
// of docs/NQL_SEMANTICS.md), checked on random small graphs:
//
// - direction symmetry: `(a)-[:T]->(b)` and `(b)<-[:T]-(a)` give the same
//   pairs, with the same multiplicity;
// - two hops with predicates on the expanded variables give exactly the
//   paths a brute-force enumeration of the edges gives (so pruning during
//   the expansion never changes the rows);
// - partitioning the WHERE (the TLP oracle of SQLancer/GDBMeter): the rows
//   without a filter are the rows of `P` plus the rows of its complement;
// - a DELETE with a pattern deletes exactly the edges the equivalent FIND
//   returns;
// - two hops through a shared node, as one chain and as two patterns, give
//   the paths of a brute-force enumeration, the same edge bound twice
//   included, with integers and floats of the same value;
// - an error never appears where evaluating the WHERE left to right
//   succeeds (section 3, *Errors*).
//
// Each graph: up to 12 nodes labelled A or B with an integer `x` in 0..4,
// up to 30 edges of type T or U with an integer `w` in 1..=2.

use std::collections::BTreeMap;

use nopaldb::types::{Edge, Node, NodeId, PropertyValue};
use nopaldb::Graph;
use proptest::prelude::*;

#[derive(Debug, Clone)]
struct Spec {
    nodes: Vec<(bool, i64)>,               // (is A, x)
    edges: Vec<(usize, usize, bool, i64)>, // (from, to, is T, w)
}

fn spec() -> impl Strategy<Value = Spec> {
    proptest::collection::vec((any::<bool>(), 0i64..4), 2..=12).prop_flat_map(|nodes| {
        let n = nodes.len();
        let edges = proptest::collection::vec((0..n, 0..n, any::<bool>(), 1i64..=2), 0..=30);
        (Just(nodes), edges).prop_map(|(nodes, edges)| Spec { nodes, edges })
    })
}

struct Built {
    graph: Graph,
    ids: Vec<NodeId>,
}

async fn build(spec: &Spec) -> Built {
    let graph = Graph::in_memory().await.unwrap();
    let mut ids = Vec::new();
    for (i, (is_a, x)) in spec.nodes.iter().enumerate() {
        let node = Node::new(if *is_a { "A" } else { "B" })
            .with_property("x", PropertyValue::Int(*x))
            .with_property("name", PropertyValue::String(format!("n{i}")));
        ids.push(graph.add_node(node).await.unwrap());
    }
    for (from, to, is_t, w) in &spec.edges {
        let e = Edge::new(ids[*from], ids[*to], if *is_t { "T" } else { "U" }).with_property("w", PropertyValue::Int(*w));
        graph.add_edge(e).await.unwrap();
    }
    Built { graph, ids }
}

/// Rows as a multiset of the given columns.
async fn bag(graph: &Graph, q: &str, cols: &[&str]) -> BTreeMap<Vec<String>, usize> {
    let result = graph.execute_nql(q).await.unwrap_or_else(|e| panic!("{q}\n{e}"));
    let mut out = BTreeMap::new();
    for r in result.rows() {
        let key: Vec<String> = cols.iter().map(|c| format!("{:?}", r.get(c))).collect();
        *out.entry(key).or_insert(0) += 1;
    }
    out
}

fn name(i: usize) -> String {
    format!("{:?}", Some(&PropertyValue::String(format!("n{i}"))))
}

fn sum(a: &BTreeMap<Vec<String>, usize>, b: &BTreeMap<Vec<String>, usize>) -> BTreeMap<Vec<String>, usize> {
    let mut out = a.clone();
    for (k, v) in b {
        *out.entry(k.clone()).or_insert(0) += v;
    }
    out
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

    #[test]
    fn direction_is_symmetric(spec in spec()) {
        rt().block_on(async {
            let b = build(&spec).await;
            let out = bag(&b.graph, "find a.name, z.name from (a:A)-[:T]->(z:B)", &["a.name", "z.name"]).await;
            let inc = bag(&b.graph, "find a.name, z.name from (z:B)<-[:T]-(a:A)", &["a.name", "z.name"]).await;
            assert_eq!(out, inc, "{spec:?}");
            // And both match the edges.
            let mut want = BTreeMap::new();
            for (f, t, is_t, _) in &spec.edges {
                if *is_t && spec.nodes[*f].0 && !spec.nodes[*t].0 {
                    *want.entry(vec![name(*f), name(*t)]).or_insert(0) += 1;
                }
            }
            assert_eq!(out, want, "{spec:?}");
        });
    }

    #[test]
    fn two_hops_with_predicates_match_brute_force(spec in spec(), k in 0i64..4, w in 1i64..=2) {
        rt().block_on(async {
            let b = build(&spec).await;
            let q = format!(
                "find a.name, m.name, z.name from (a:A)-[:T {{w: {w}}}]->(m)-[:U]->(z) where m.x >= {k} and (z.x < {k} or z.x = 3)"
            );
            let got = bag(&b.graph, &q, &["a.name", "m.name", "z.name"]).await;
            let mut want = BTreeMap::new();
            for (f1, t1, is_t1, w1) in &spec.edges {
                if !(*is_t1 && *w1 == w && spec.nodes[*f1].0 && spec.nodes[*t1].1 >= k) {
                    continue;
                }
                for (f2, t2, is_t2, _) in &spec.edges {
                    let zx = spec.nodes[*t2].1;
                    if f2 == t1 && !*is_t2 && (zx < k || zx == 3) {
                        *want.entry(vec![name(*f1), name(*t1), name(*t2)]).or_insert(0) += 1;
                    }
                }
            }
            assert_eq!(got, want, "{q}\n{spec:?}");
        });
    }

    #[test]
    fn partitioning_the_where_adds_up(spec in spec(), k in 0i64..4) {
        rt().block_on(async {
            let b = build(&spec).await;
            let cols = ["a.name", "m.name", "z.name"];
            let base = "find a.name, m.name, z.name from (a)-[:T]->(m)-[:U]->(z)";
            let all = bag(&b.graph, base, &cols).await;
            let p = bag(&b.graph, &format!("{base} where m.x < {k}"), &cols).await;
            let not_p = bag(&b.graph, &format!("{base} where m.x >= {k}"), &cols).await;
            assert_eq!(all, sum(&p, &not_p), "{spec:?}");
            // One hop too.
            let base1 = "find a.name, m.name from (a)-[:T]->(m)";
            let all1 = bag(&b.graph, base1, &cols[..2]).await;
            let p1 = bag(&b.graph, &format!("{base1} where m.x < {k}"), &cols[..2]).await;
            let not_p1 = bag(&b.graph, &format!("{base1} where m.x >= {k}"), &cols[..2]).await;
            assert_eq!(all1, sum(&p1, &not_p1), "{spec:?}");
        });
    }

    #[test]
    fn delete_with_a_pattern_deletes_what_find_returns(spec in spec(), w in 1i64..=2) {
        rt().block_on(async {
            let b = build(&spec).await;
            let pattern = format!("(z:B)<-[r:T {{w: {w}}}]-(a:A)");
            let found = b.graph.execute_nql(&format!("find a.name from {pattern}")).await.unwrap().rows().len();
            let before = b.graph.get_all_edges().await.unwrap().len();
            b.graph.execute_statement(&format!("delete {pattern}")).await.unwrap();
            let after = b.graph.get_all_edges().await.unwrap();
            assert_eq!(before - after.len(), found, "{spec:?}");
            // What remains has no edge that the pattern describes.
            for e in &after {
                let a = b.ids.iter().position(|id| *id == e.source).unwrap();
                let z = b.ids.iter().position(|id| *id == e.target).unwrap();
                let matches = e.edge_type == "T"
                    && e.properties.get("w") == Some(&PropertyValue::Int(w))
                    && spec.nodes[a].0
                    && !spec.nodes[z].0;
                assert!(!matches, "{spec:?}");
            }
        });
    }
}

// --- Two hops through a shared node, and errors (contract 5b) ---
//
// The shapes where a cross-variable condition can be checked before the
// last hop, or turned into a join key: two edges out of the same node
// (`(p)<-(a)->(q)`) and two edges into it (`(a)->(m)<-(z)`), written as one
// chain and as two patterns joined by the shared variable. Some nodes store
// `x` as a float with the same value, because `=` compares numbers by value.

/// `x` as stored: an integer, or a float with the same value.
fn x_value(x: i64, float: bool) -> PropertyValue {
    if float { PropertyValue::Float(x as f64) } else { PropertyValue::Int(x) }
}

async fn build_mixed(spec: &Spec, floats: &[bool]) -> Built {
    let graph = Graph::in_memory().await.unwrap();
    let mut ids = Vec::new();
    for (i, (is_a, x)) in spec.nodes.iter().enumerate() {
        let float = floats.get(i).copied().unwrap_or(false);
        let node = Node::new(if *is_a { "A" } else { "B" })
            .with_property("x", x_value(*x, float))
            .with_property("name", PropertyValue::String(format!("n{i}")));
        ids.push(graph.add_node(node).await.unwrap());
    }
    for (from, to, is_t, w) in &spec.edges {
        let e = Edge::new(ids[*from], ids[*to], if *is_t { "T" } else { "U" }).with_property("w", PropertyValue::Int(*w));
        graph.add_edge(e).await.unwrap();
    }
    Built { graph, ids }
}

/// The `T` edges from an A node to a B node, as (from, to).
fn a_to_b(spec: &Spec) -> Vec<(usize, usize)> {
    spec.edges
        .iter()
        .filter(|(f, t, is_t, _)| *is_t && spec.nodes[*f].0 && !spec.nodes[*t].0)
        .map(|(f, t, _, _)| (*f, *t))
        .collect()
}

/// Every pair of `T` edges out of the same A node, in both orders and with
/// an edge paired with itself: what `(p:B)<-[:T]-(a:A)-[:T]->(q:B)` binds,
/// as (p, a, q).
fn diverging(spec: &Spec) -> Vec<(usize, usize, usize)> {
    let edges = a_to_b(spec);
    let mut out = Vec::new();
    for (a1, p) in &edges {
        for (a2, q) in &edges {
            if a1 == a2 {
                out.push((*p, *a1, *q));
            }
        }
    }
    out
}

/// Every pair of `T` edges into the same B node, the same edge twice
/// included: what `(a:A)-[:T]->(m:B)<-[:T]-(z:A)` binds, as (a, m, z).
fn converging(spec: &Spec) -> Vec<(usize, usize, usize)> {
    let edges = a_to_b(spec);
    let mut out = Vec::new();
    for (a, m1) in &edges {
        for (z, m2) in &edges {
            if m1 == m2 {
                out.push((*a, *m1, *z));
            }
        }
    }
    out
}

fn bag_of(rows: impl IntoIterator<Item = Vec<String>>) -> BTreeMap<Vec<String>, usize> {
    let mut out = BTreeMap::new();
    for r in rows {
        *out.entry(r).or_insert(0) += 1;
    }
    out
}

/// Three `T` edges out of the same A node, as (p, a, q, r).
fn diverging3(spec: &Spec) -> Vec<(usize, usize, usize, usize)> {
    let edges = a_to_b(spec);
    let mut out = Vec::new();
    for (p, a, q) in diverging(spec) {
        for (a2, r) in &edges {
            if *a2 == a {
                out.push((p, a, q, *r));
            }
        }
    }
    out
}

/// With three patterns a part of the `where` can wait for the last one
/// while a later part, which fails, is ready after the first join.
const DIVERGING3: [&str; 3] = [
    "(p:B)<-[:T]-(a:A), (a)-[:T]->(q:B), (a)-[:T]->(r:B)",
    "(p:B)<-[:T]-(a:A)-[:T]->(q:B), (a)-[:T]->(r:B)",
    "(r:B)<-[:T]-(a:A), (p:B)<-[:T]-(a), (a)-[:T]->(q:B)",
];

const DIVERGING: [&str; 2] = ["(p:B)<-[:T]-(a:A)-[:T]->(q:B)", "(p:B)<-[:T]-(a:A), (a)-[:T]->(q:B)"];
const CONVERGING: [&str; 2] = ["(a:A)-[:T]->(m:B)<-[:T]-(z:A)", "(a:A)-[:T]->(m:B), (z:A)-[:T]->(m)"];

/// What a query must give under contract 5b, computed per row from its
/// top-level conjuncts. Each conjunct of a row is `Some(true)`,
/// `Some(false)` or `None` (its evaluation fails).
#[derive(Debug, PartialEq)]
enum Outcome {
    /// Evaluated left to right, no row reaches a failing conjunct: the
    /// query must succeed with exactly these rows.
    Rows(BTreeMap<Vec<String>, usize>),
    /// Some row has a failing conjunct and no false one: every order
    /// reaches the failure, so the query must fail.
    Fails,
    /// Left to right some row reaches a failure, but every such row has a
    /// false conjunct: an executor may drop the row before it fails. Either
    /// it fails, or it gives exactly these rows.
    RowsOrFails(BTreeMap<Vec<String>, usize>),
}

fn outcome(rows: Vec<(Vec<String>, Vec<Option<bool>>)>) -> Outcome {
    let mut passing = Vec::new();
    let (mut reaches_failure, mut must_fail) = (false, false);
    for (key, conjuncts) in rows {
        let left_to_right_fails = conjuncts.iter().find(|c| **c != Some(true)) == Some(&None);
        let has_false = conjuncts.contains(&Some(false));
        reaches_failure |= left_to_right_fails;
        must_fail |= conjuncts.contains(&None) && !has_false;
        if conjuncts.iter().all(|c| *c == Some(true)) {
            passing.push(key);
        }
    }
    if must_fail {
        Outcome::Fails
    } else if reaches_failure {
        Outcome::RowsOrFails(bag_of(passing))
    } else {
        Outcome::Rows(bag_of(passing))
    }
}

async fn check_outcome(graph: &Graph, q: &str, cols: &[&str], want: &Outcome, spec: &Spec) {
    let got = graph.execute_nql(q).await;
    match (want, got) {
        (Outcome::Rows(w) | Outcome::RowsOrFails(w), Ok(r)) => {
            let mut rows = BTreeMap::new();
            for row in r.rows() {
                let key: Vec<String> = cols.iter().map(|c| format!("{:?}", row.get(c))).collect();
                *rows.entry(key).or_insert(0) += 1;
            }
            assert_eq!(&rows, w, "{q}\n{spec:?}");
        }
        (Outcome::Fails | Outcome::RowsOrFails(_), Err(e)) => {
            assert!(e.to_string().contains("division by zero"), "{q}\n{e}");
        }
        (Outcome::Rows(_), Err(e)) => panic!("an error left to right never reaches:\n{q}\n{e}\n{spec:?}"),
        (Outcome::Fails, Ok(_)) => panic!("every order reaches the error, but the query succeeded:\n{q}\n{spec:?}"),
    }
}

/// `n / d` as NQL computes it on integers; `None` for a division by zero.
fn div(n: i64, d: i64) -> Option<i64> {
    if d == 0 { None } else { Some(n / d) }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

    #[test]
    fn shared_node_two_hops_match_brute_force(
        spec in spec(),
        floats in proptest::collection::vec(any::<bool>(), 12),
        k in 0i64..4,
    ) {
        rt().block_on(async {
            let b = build_mixed(&spec, &floats).await;
            let x = |i: usize| spec.nodes[i].1;

            // Out of the same node, with a condition across both ends.
            let want = bag_of(diverging(&spec).into_iter().filter(|(p, _, q)| x(*q) == x(*p) + 1)
                .map(|(p, a, q)| vec![name(p), name(a), name(q)]));
            for shape in DIVERGING {
                let q = format!("find p.name, a.name, q.name from {shape} where q.x = p.x + 1");
                assert_eq!(bag(&b.graph, &q, &["p.name", "a.name", "q.name"]).await, want, "{q}\n{spec:?}");
            }
            // The same, counted per pair of ends.
            let want_counts = bag_of(diverging(&spec).into_iter().filter(|(p, _, q)| x(*q) == x(*p) + 1)
                .map(|(p, _, q)| vec![name(p), name(q)]));
            for shape in DIVERGING {
                let q = format!("find p.name, q.name, count(a) as n from {shape} where q.x = p.x + 1");
                let rows = b.graph.execute_nql(&q).await.unwrap_or_else(|e| panic!("{q}\n{e}"));
                let got: BTreeMap<Vec<String>, usize> = rows.rows().iter().map(|r| {
                    let n = match r.get("n") { Some(PropertyValue::Int(n)) => *n as usize, other => panic!("{q}: {other:?}") };
                    (vec![format!("{:?}", r.get("p.name")), format!("{:?}", r.get("q.name"))], n)
                }).collect();
                assert_eq!(got, want_counts, "{q}\n{spec:?}");
            }

            // Into the same node: the same edge can be bound twice.
            let all = bag_of(converging(&spec).into_iter().map(|(a, m, z)| vec![name(a), name(m), name(z)]));
            let ordered = bag_of(converging(&spec).into_iter()
                .filter(|(a, _, z)| format!("n{a}") < format!("n{z}"))
                .map(|(a, m, z)| vec![name(a), name(m), name(z)]));
            let near = bag_of(converging(&spec).into_iter().filter(|(a, _, z)| x(*z) >= x(*a) + k)
                .map(|(a, m, z)| vec![name(a), name(m), name(z)]));
            for shape in CONVERGING {
                let cols = ["a.name", "m.name", "z.name"];
                let base = format!("find a.name, m.name, z.name from {shape}");
                assert_eq!(bag(&b.graph, &base, &cols).await, all, "{base}\n{spec:?}");
                let q = format!("{base} where a.name < z.name");
                assert_eq!(bag(&b.graph, &q, &cols).await, ordered, "{q}\n{spec:?}");
                let q = format!("{base} where z.x >= a.x + {k}");
                assert_eq!(bag(&b.graph, &q, &cols).await, near, "{q}\n{spec:?}");
            }
        });
    }

    #[test]
    fn errors_never_appear_where_left_to_right_succeeds(
        spec in spec(),
        k1 in 0i64..4,
        k2 in 0i64..4,
        k3 in 0i64..4,
    ) {
        rt().block_on(async {
            let b = build(&spec).await;
            let x = |i: usize| spec.nodes[i].1;
            let rows = diverging(&spec);
            let cols = ["p.name", "a.name", "q.name"];

            // `c1` never fails. `c2` reads both ends and the middle and fails
            // when `a.x = 0`; `c3` reads one variable and fails when `p.x = k3`.
            let c1 = format!("(a.x = {k1} or p.x = {k2})");
            let c2 = "q.x = p.x / a.x".to_string();
            let c3 = format!("p.x / (p.x - {k3}) = 1");
            let eval = |which: &str, (p, a, q): (usize, usize, usize)| -> Option<bool> {
                match which {
                    "c1" => Some(x(a) == k1 || x(p) == k2),
                    "c2" => div(x(p), x(a)).map(|v| x(q) == v),
                    _ => div(x(p), x(p) - k3).map(|v| v == 1),
                }
            };
            for order in [["c1", "c2"], ["c2", "c1"], ["c1", "c3"], ["c3", "c1"]] {
                let text = |w: &str| match w { "c1" => c1.clone(), "c2" => c2.clone(), _ => c3.clone() };
                let want = outcome(rows.iter().map(|&(p, a, q)| {
                    (vec![name(p), name(a), name(q)], order.iter().map(|w| eval(w, (p, a, q))).collect())
                }).collect());
                for shape in DIVERGING {
                    let q = format!("find p.name, a.name, q.name from {shape} where {} and {}", text(order[0]), text(order[1]));
                    check_outcome(&b.graph, &q, &cols, &want, &spec).await;
                }
            }

            // Three patterns: `c4` reads the last one, so it waits while `c2`
            // or `c3` is evaluated after the first join.
            let c4 = format!("(r.x = {k1} or p.x = {k2})");
            let rows3 = diverging3(&spec);
            let cols3 = ["p.name", "a.name", "q.name", "r.name"];
            for order in [["c4", "c2"], ["c2", "c4"], ["c4", "c3"], ["c3", "c4"]] {
                let text = |w: &str| match w { "c4" => c4.clone(), "c2" => c2.clone(), _ => c3.clone() };
                let want = outcome(rows3.iter().map(|&(p, a, q, r)| {
                    let conjuncts = order.iter().map(|w| match *w {
                        "c4" => Some(x(r) == k1 || x(p) == k2),
                        other => eval(other, (p, a, q)),
                    }).collect();
                    (vec![name(p), name(a), name(q), name(r)], conjuncts)
                }).collect());
                for shape in DIVERGING3 {
                    let q = format!(
                        "find p.name, a.name, q.name, r.name from {shape} where {} and {}",
                        text(order[0]),
                        text(order[1])
                    );
                    check_outcome(&b.graph, &q, &cols3, &want, &spec).await;
                }
            }
        });
    }
}

// --- Fixed cases ---

async fn graph_with(nodes: &[(&str, &str, PropertyValue)], edges: &[(usize, usize, &str)]) -> (Graph, Vec<NodeId>) {
    let g = Graph::in_memory().await.unwrap();
    let mut ids = Vec::new();
    for (label, name, x) in nodes {
        let n = Node::new(*label)
            .with_property("name", PropertyValue::String((*name).to_string()))
            .with_property("x", x.clone());
        ids.push(g.add_node(n).await.unwrap());
    }
    for (f, t, ty) in edges {
        g.add_edge(Edge::new(ids[*f], ids[*t], *ty)).await.unwrap();
    }
    (g, ids)
}

async fn counts(g: &Graph, q: &str) -> Vec<(String, String, i64)> {
    let r = g.execute_nql(q).await.unwrap_or_else(|e| panic!("{q}\n{e}"));
    let s = |v: Option<&PropertyValue>| match v { Some(PropertyValue::String(s)) => s.clone(), other => format!("{other:?}") };
    let mut out: Vec<_> = r.rows().iter().map(|row| {
        let n = match row.get("n") { Some(PropertyValue::Int(n)) => *n, other => panic!("{q}: {other:?}") };
        (s(row.get("l")), s(row.get("r")), n)
    }).collect();
    out.sort();
    out
}

/// Two edges from `u1` and three from `u2` to the same node. A pattern binds
/// the same edge to both of its variables, so `u2` with itself counts 3 × 3;
/// `l < r` keeps the pairs of distinct nodes, 2 × 3 for (u1, u2).
#[tokio::test]
async fn parallel_edges_into_a_shared_node_count_every_pair_of_edges() {
    let (g, _) = graph_with(
        &[("A", "u1", PropertyValue::Int(0)), ("A", "u2", PropertyValue::Int(0)), ("B", "m", PropertyValue::Int(0))],
        &[(0, 2, "T"), (0, 2, "T"), (1, 2, "T"), (1, 2, "T"), (1, 2, "T")],
    )
    .await;
    for shape in CONVERGING {
        let base = format!("find a.name as l, z.name as r, count(m) as n from {shape}");
        let pairs = |v: &[(&str, &str, i64)]| v.iter().map(|(a, b, n)| (a.to_string(), b.to_string(), *n)).collect::<Vec<_>>();
        assert_eq!(
            counts(&g, &base).await,
            pairs(&[("u1", "u1", 4), ("u1", "u2", 6), ("u2", "u1", 6), ("u2", "u2", 9)]),
            "{base}"
        );
        let q = format!("{base} where a.name < z.name");
        assert_eq!(counts(&g, &q).await, pairs(&[("u1", "u2", 6)]), "{q}");
    }
    // A quantified hop follows simple paths: no node twice, so no edge twice.
    let q = "find a.name as l, z.name as r, count(*) as n from (a:A)-[:T]-{2}(z:A)";
    assert_eq!(
        counts(&g, q).await,
        vec![("u1".to_string(), "u2".to_string(), 6), ("u2".to_string(), "u1".to_string(), 6)],
        "{q}"
    );
}

/// One node joined to four others with `x` 1, 3, 3 and 4.0: the pairs with
/// `q.x = p.x + 1` are the two (3, 4.0), and never (1, 3). A node without
/// `x` gives no pair, and a text `x` reached by the condition is an error.
#[tokio::test]
async fn consecutive_values_through_a_shared_node() {
    let nodes = [
        ("A", "a", PropertyValue::Int(0)),
        ("B", "b1", PropertyValue::Int(1)),
        ("B", "b3", PropertyValue::Int(3)),
        ("B", "b3b", PropertyValue::Int(3)),
        ("B", "b4", PropertyValue::Float(4.0)),
    ];
    let edges = [(0, 1, "T"), (0, 2, "T"), (0, 3, "T"), (0, 4, "T")];
    let (g, ids) = graph_with(&nodes, &edges).await;
    for shape in DIVERGING {
        let q = format!("find p.x as l, q.x as r, count(a) as n from {shape} where q.x = p.x + 1");
        let r = g.execute_nql(&q).await.unwrap_or_else(|e| panic!("{q}\n{e}"));
        let got: Vec<_> = r.rows().iter().map(|row| (row.get("l").cloned(), row.get("r").cloned(), row.get("n").cloned())).collect();
        assert_eq!(
            got,
            vec![(Some(PropertyValue::Int(3)), Some(PropertyValue::Float(4.0)), Some(PropertyValue::Int(2)))],
            "{q}"
        );
    }

    // Without `x` the comparison is false: no pair, no error.
    let no_x = g.add_node(Node::new("B").with_property("name", PropertyValue::String("bx".into()))).await.unwrap();
    g.add_edge(Edge::new(ids[0], no_x, "T")).await.unwrap();
    for shape in DIVERGING {
        let q = format!("find p.name, q.name from {shape} where q.x = p.x + 1");
        assert_eq!(g.execute_nql(&q).await.unwrap().rows().len(), 2, "{q}");
    }

    // A text `x` that the condition reaches is a named error.
    let text = g.add_node(
        Node::new("B").with_property("name", PropertyValue::String("bt".into())).with_property("x", PropertyValue::String("3".into())),
    ).await.unwrap();
    g.add_edge(Edge::new(ids[0], text, "T")).await.unwrap();
    for shape in DIVERGING {
        let q = format!("find p.name, q.name from {shape} where q.x = p.x + 1");
        assert!(g.execute_nql(&q).await.is_err(), "{q}");
    }
}

/// The case that the hash join of two patterns got wrong: the first
/// conjunct drops every row, so left to right the division is never
/// evaluated, as in the chain.
#[tokio::test]
async fn a_join_key_that_fails_on_rows_the_where_drops_is_not_an_error() {
    let (g, _) = graph_with(
        &[("A", "a", PropertyValue::Int(0)), ("B", "b1", PropertyValue::Int(1)), ("B", "b2", PropertyValue::Int(2))],
        &[(0, 1, "T"), (0, 2, "T")],
    )
    .await;
    for shape in DIVERGING {
        let q = format!("find p.name, q.name from {shape} where (a.x = 9 or p.x = 9) and q.x = p.x / 0");
        let r = g.execute_nql(&q).await.unwrap_or_else(|e| panic!("{q}\n{e}"));
        assert!(r.rows().is_empty(), "{q}");
        // Three patterns: the first part waits for `r`.
        for shape in DIVERGING3 {
            let q = format!("find p.name, q.name, r.name from {shape} where (r.x = 9 or p.x = 9) and q.x = p.x / 0");
            let r = g.execute_nql(&q).await.unwrap_or_else(|e| panic!("{q}\n{e}"));
            assert!(r.rows().is_empty(), "{q}");
        }
        // Reached by a row, the same division is an error by every shape.
        let q = format!("find p.name, q.name from {shape} where (a.x = 0 or p.x = 9) and q.x = p.x / 0");
        let e = g.execute_nql(&q).await.unwrap_err();
        assert!(e.to_string().contains("division by zero"), "{q}\n{e}");
    }
}

/// A row kept because a part of the `where` failed before every pattern was
/// joined does not count toward `limit`: the rows that pass still fill it.
/// Node `b2` makes `q.x / (p.x - 2)` fail; the first part, which waits for
/// `r`, drops every row with `p = b2`.
#[tokio::test]
async fn a_deferred_failure_does_not_shorten_limit() {
    let (g, _) = graph_with(
        &[("A", "a", PropertyValue::Int(0)), ("B", "b2", PropertyValue::Int(2)), ("B", "b1", PropertyValue::Int(1))],
        &[(0, 1, "T"), (0, 2, "T")],
    )
    .await;
    for shape in DIVERGING3 {
        for limit in [1, 2, 4, 9] {
            let q = format!(
                "find p.name, q.name, r.name from {shape} where (r.x = 9 or p.x = 1) and q.x / (p.x - 2) = 0 - q.x limit {limit}"
            );
            let r = g.execute_nql(&q).await.unwrap_or_else(|e| panic!("{q}\n{e}"));
            assert_eq!(r.rows().len(), limit.min(4), "{q}");
            for row in r.rows() {
                assert_eq!(row.get("p.name"), Some(&PropertyValue::String("b1".into())), "{q}");
            }
        }
    }
}
