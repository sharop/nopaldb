// Structural holes (Burt 1992): constraint and effective size.
//
// 1. The fixed table of the design (values from NetworkX 3.7), through the
//    Rust API and through NQL.
// 2. A reference written as NetworkX computes it (dense, set of contacts,
//    `nmw` with sum and max) against the implementation, on seeded directed
//    graphs of a few hundred nodes with hubs, parallel edges, both directions,
//    self-loops and weights. The real NetworkX oracle runs in the Python job
//    (`structural_holes_sample.py`).
// 3. NQL: every path that reads a per-node algorithm (node only, one hop,
//    where, order by, having, group by, avg(...)), null for a node without
//    contacts, and the options.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use nopaldb::algorithms::{StructuralHoles, StructuralHolesConfig};
use nopaldb::types::{Edge, Node, NodeId, PropertyValue};
use nopaldb::Graph;

fn rng(seed: u64) -> impl FnMut(usize) -> usize {
    let mut x = seed;
    move |m| {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % m
    }
}

fn s(v: &str) -> PropertyValue {
    PropertyValue::String(v.to_string())
}

/// The design's case B: triangles a-b-c and d-e-f, and p tied to c and d.
/// Plus `solo`, without contacts, and `otro`, with another label, tied to
/// `a` by another edge type.
async fn bridge_graph() -> (Graph, HashMap<&'static str, NodeId>) {
    let g = Graph::in_memory().await.unwrap();
    let mut ids = HashMap::new();
    for name in ["a", "b", "c", "d", "e", "f", "p", "solo"] {
        ids.insert(name, g.add_node(Node::new("N").with_property("name", s(name))).await.unwrap());
    }
    ids.insert("otro", g.add_node(Node::new("M").with_property("name", s("otro"))).await.unwrap());
    for (a, b) in [("a", "b"), ("b", "c"), ("a", "c"), ("d", "e"), ("e", "f"), ("d", "f"), ("p", "c"), ("p", "d")] {
        g.add_edge(Edge::new(ids[a], ids[b], "R")).await.unwrap();
    }
    g.add_edge(Edge::new(ids["otro"], ids["a"], "OTRA")).await.unwrap();
    (g, ids)
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-4
}

const TABLE: [(&str, f64, f64); 7] = [
    ("a", 1.0069, 1.0),
    ("b", 1.0069, 1.0),
    ("c", 0.6111, 7.0 / 3.0),
    ("d", 0.6111, 7.0 / 3.0),
    ("e", 1.0069, 1.0),
    ("f", 1.0069, 1.0),
    ("p", 0.5, 2.0),
];

fn edge_scope() -> StructuralHolesConfig {
    StructuralHolesConfig { edge_types: Some(vec!["R".into()]), ..Default::default() }
}

#[tokio::test]
async fn the_design_table_through_the_rust_api() {
    let (g, ids) = bridge_graph().await;
    let r = StructuralHoles::new(edge_scope()).compute(&g).await.unwrap();
    for (name, c, e) in TABLE {
        let got = r[&ids[name]];
        assert!(close(got.constraint, c) && close(got.effective_size, e), "{name}: {got:?}");
        assert!(close(got.efficiency, e / if name == "c" || name == "d" { 3.0 } else { 2.0 }), "{name}: {got:?}");
    }
    assert!(!r.contains_key(&ids["solo"]), "a node without contacts has no value");
    assert!(!r.contains_key(&ids["otro"]), "outside the edge types, `otro` has no contacts");
    // Without the scope, `otro` is a contact of `a` and changes it.
    let all = StructuralHoles::with_defaults().compute(&g).await.unwrap();
    assert!(close(all[&ids["otro"]].constraint, 1.0), "{:?}", all[&ids["otro"]]);
    assert!(!close(all[&ids["a"]].constraint, 1.0069), "{:?}", all[&ids["a"]]);
}

/// Structural holes as NetworkX computes them on a `DiGraph` whose weights
/// are the sums of the parallel edges: sets of contacts, `nmw` normalized
/// by the sum or by the max, every term over all contacts of u.
fn reference(nodes: &[NodeId], edges: &[(NodeId, NodeId, f64)]) -> HashMap<NodeId, (f64, f64)> {
    let mut w: BTreeMap<(NodeId, NodeId), f64> = BTreeMap::new();
    for &(a, b, x) in edges {
        if a != b {
            *w.entry((a, b)).or_insert(0.0) += x;
        }
    }
    let mut nbrs: HashMap<NodeId, BTreeSet<NodeId>> = HashMap::new();
    for &(a, b) in w.keys() {
        nbrs.entry(a).or_default().insert(b);
        nbrs.entry(b).or_default().insert(a);
    }
    let mutual = |u: NodeId, v: NodeId| w.get(&(u, v)).copied().unwrap_or(0.0) + w.get(&(v, u)).copied().unwrap_or(0.0);
    let nmw = |u: NodeId, v: NodeId, max: bool| {
        let all = nbrs[&u].iter().map(|&k| mutual(u, k));
        let scale = if max { all.fold(0.0, f64::max) } else { all.sum() };
        if scale == 0.0 { 0.0 } else { mutual(u, v) / scale }
    };
    let mut out = HashMap::new();
    for &u in nodes {
        let Some(nu) = nbrs.get(&u) else { continue };
        let mut c = 0.0;
        let mut e = 0.0;
        for &v in nu {
            let indirect: f64 = nu.iter().map(|&q| nmw(u, q, false) * nmw(q, v, false)).sum();
            c += (nmw(u, v, false) + indirect).powi(2);
            let r: f64 = nu.iter().map(|&q| nmw(u, q, false) * nmw(v, q, true)).sum();
            e += 1.0 - r;
        }
        out.insert(u, (c, e));
    }
    out
}

/// A seeded directed multigraph: a few hubs that take a share of every edge,
/// dense pockets, edges in both directions, parallel edges and self-loops,
/// and a weight `w` on most edges (0 included).
async fn seeded(seed: u64, n: usize, m: usize) -> (Graph, Vec<NodeId>, Vec<(NodeId, NodeId, f64)>) {
    let g = Graph::in_memory().await.unwrap();
    let mut r = rng(seed);
    let mut ids = Vec::with_capacity(n);
    for _ in 0..n {
        ids.push(g.add_node(Node::new("N")).await.unwrap());
    }
    let mut edges = Vec::with_capacity(m);
    for _ in 0..m {
        let a = r(n);
        let b = match r(10) {
            0..=2 => r(4),                                // hubs 0..4
            3..=5 => (a / 8) * 8 + r(8).min(n - 1 - (a / 8) * 8), // a pocket of 8
            6 => a,                                       // self-loop
            _ => r(n),
        };
        let mut edge = Edge::new(ids[a], ids[b], "R");
        let weight = match r(5) {
            0 => 1.0, // no property: weighs 1
            1 => 0.0,
            k => (k * 3 + r(7)) as f64 / 4.0,
        };
        if r(5) != 0 {
            edge.properties.insert("w".into(), PropertyValue::Float(weight));
        }
        let weight = match edge.properties.get("w") {
            Some(PropertyValue::Float(x)) => *x,
            _ => 1.0,
        };
        edges.push((ids[a], ids[b], weight));
        g.add_edge(edge).await.unwrap();
        if r(4) == 0 {
            // The same pair again, sometimes the other way.
            let (x, y) = if r(2) == 0 { (a, b) } else { (b, a) };
            g.add_edge(Edge::new(ids[x], ids[y], "R")).await.unwrap();
            edges.push((ids[x], ids[y], 1.0));
        }
    }
    (g, ids, edges)
}

#[tokio::test]
async fn matches_the_networkx_definition_on_seeded_graphs() {
    for (seed, n, m) in [(1u64, 60usize, 150usize), (7, 300, 900), (42, 400, 2000)] {
        let (g, ids, edges) = seeded(seed, n, m).await;
        let weighted = StructuralHolesConfig { weight_property: Some("w".into()), ..Default::default() };
        let got = StructuralHoles::new(weighted).compute(&g).await.unwrap();
        let want = reference(&ids, &edges);
        assert_eq!(got.len(), want.len(), "seed {seed}: nodes with a value");
        for (id, (c, e)) in &want {
            let s = got[id];
            assert!((s.constraint - c).abs() < 1e-9, "seed {seed} {id}: constraint {} vs {c}", s.constraint);
            assert!((s.effective_size - e).abs() < 1e-9, "seed {seed} {id}: effective size {} vs {e}", s.effective_size);
        }
        // Without a weight property every edge weighs 1.
        let ones: Vec<_> = edges.iter().map(|&(a, b, _)| (a, b, 1.0)).collect();
        let got = StructuralHoles::with_defaults().compute(&g).await.unwrap();
        for (id, (c, e)) in reference(&ids, &ones) {
            assert!((got[&id].constraint - c).abs() < 1e-9 && (got[&id].effective_size - e).abs() < 1e-9, "seed {seed} {id}");
        }
    }
}

/// Undirected, unweighted: adding a tie between two contacts of u lowers
/// e(u) by exactly 2/n (Borgatti 1997). A star of k leaves gives c = 1/k at
/// the centre.
#[tokio::test]
async fn borgatti_and_star_properties() {
    let g = Graph::in_memory().await.unwrap();
    let k = 12;
    let centre = g.add_node(Node::new("N")).await.unwrap();
    let mut leaves = Vec::new();
    for _ in 0..k {
        let leaf = g.add_node(Node::new("N")).await.unwrap();
        g.add_edge(Edge::new(centre, leaf, "R")).await.unwrap();
        leaves.push(leaf);
    }
    let sh = StructuralHoles::with_defaults();
    let before = sh.compute(&g).await.unwrap()[&centre];
    assert!(close(before.constraint, 1.0 / k as f64) && close(before.effective_size, k as f64), "{before:?}");
    let mut prev = before.effective_size;
    for i in 0..5 {
        g.add_edge(Edge::new(leaves[2 * i], leaves[2 * i + 1], "R")).await.unwrap();
        let now = sh.compute(&g).await.unwrap()[&centre].effective_size;
        assert!((prev - now - 2.0 / k as f64).abs() < 1e-9, "tie {i}: {prev} → {now}");
        prev = now;
    }
}

fn rows(r: &nopaldb::query::nql::QueryResult, cols: &[&str]) -> Vec<Vec<PropertyValue>> {
    r.rows()
        .iter()
        .map(|row| cols.iter().map(|c| row.get(*c).cloned().unwrap_or(PropertyValue::Null)).collect())
        .collect()
}

fn float(v: &PropertyValue) -> f64 {
    v.as_number().unwrap_or_else(|| panic!("expected a number, got {v:?}"))
}

fn name(v: &PropertyValue) -> &str {
    match v {
        PropertyValue::String(s) => s,
        other => panic!("expected a name, got {other:?}"),
    }
}

#[tokio::test]
async fn nql_node_rows_and_null_without_contacts() {
    let (g, _) = bridge_graph().await;
    let r = g
        .execute_nql(
            "find n.name, constraint(n, edge_types = [\"R\"]) as c, effective_size(n, edge_types = [\"R\"]) as e \
             from (n:N) order by n.name",
        )
        .await
        .unwrap();
    let got = rows(&r, &["n.name", "c", "e"]);
    assert_eq!(got.len(), 8, "{got:?}");
    for (row, (want, c, e)) in got.iter().zip(TABLE) {
        assert_eq!(name(&row[0]), want);
        assert!(close(float(&row[1]), c) && close(float(&row[2]), e), "{row:?}");
    }
    assert_eq!(got[7], vec![s("solo"), PropertyValue::Null, PropertyValue::Null], "no contacts: null, not 0");
}

#[tokio::test]
async fn nql_where_order_by_and_one_hop() {
    let (g, _) = bridge_graph().await;
    let opts = "edge_types = [\"R\"]";
    let names = |r: &nopaldb::query::nql::QueryResult, col: &str| -> Vec<String> {
        rows(r, &[col]).iter().map(|row| name(&row[0]).to_string()).collect()
    };

    // where: the bridge and the two gates. `solo` has no value: a comparison
    // with it is false, as with a missing property (null used to compare as
    // less than every number and passed `<`).
    let r = g.execute_nql(&format!("find n.name from (n:N) where constraint(n, {opts}) < 0.7 order by n.name")).await.unwrap();
    assert_eq!(names(&r, "n.name"), ["c", "d", "p"]);
    let r = g.execute_nql(&format!("find a.name from (a:N)-[:R]->(b:N) where constraint(a, {opts}) < 0.7 order by a.name")).await.unwrap();
    assert_eq!(names(&r, "a.name"), ["d", "d", "p", "p"], "c has no outgoing edge, d and p two each");
    // The same for leiden outside its scope: every N is outside labels = [M].
    let r = g.execute_nql("find n.name from (n:N) where leiden(n, labels = [\"M\"]) < 5").await.unwrap();
    assert!(r.rows().is_empty(), "{:?}", rows(&r, &["n.name"]));

    // order by the projected value; without projecting it, the validator
    // asks for it, as with pagerank.
    let r = g
        .execute_nql(&format!("find n.name, constraint(n, {opts}) as c from (n:N) where effective_size(n, {opts}) > 0 order by c limit 1"))
        .await
        .unwrap();
    assert_eq!(names(&r, "n.name"), ["p"]);
    let e = g.execute_nql(&format!("find n.name from (n:N) order by constraint(n, {opts})")).await.unwrap_err().to_string();
    assert!(e.contains("it is not a column of find"), "{e}");

    // One hop: the value of the target of each row, from the whole graph,
    // not from the matched pairs.
    let r = g
        .execute_nql(&format!("find a.name, b.name, constraint(b, {opts}) as c from (a:N)-[:R]->(b:N) where a.name = \"p\" order by b.name"))
        .await
        .unwrap();
    let got = rows(&r, &["b.name", "c"]);
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(name(&got[0][0]) == "c" && close(float(&got[0][1]), 0.6111), "{got:?}");
    assert!(name(&got[1][0]) == "d" && close(float(&got[1][1]), 0.6111), "{got:?}");
}

#[tokio::test]
async fn nql_groups_skip_nodes_without_contacts() {
    let (g, _) = bridge_graph().await;
    // avg over N: the seven nodes with contacts; `solo` does not pull it to 0.
    let want = TABLE.iter().map(|t| t.1).sum::<f64>() / 7.0;
    let r = g.execute_nql("find avg(constraint(n, edge_types = [\"R\"])) as c from (n:N)").await.unwrap();
    assert!(close(float(&rows(&r, &["c"])[0][0]), want), "{:?}", rows(&r, &["c"]));

    // group by a property: the group of `solo` alone has no value.
    g.execute_nql("update (n:N) set n.grupo = \"solo\" where n.name = \"solo\"").await.unwrap();
    g.execute_nql("update (n:N) set n.grupo = \"puente\" where n.name = \"p\"").await.unwrap();
    let r = g
        .execute_nql("find n.grupo as grupo, avg(constraint(n, edge_types = [\"R\"])) as c from (n:N) group by n.grupo having count(*) = 1 order by grupo")
        .await
        .unwrap();
    let got = rows(&r, &["grupo", "c"]);
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(name(&got[0][0]) == "puente" && close(float(&got[0][1]), 0.5), "{got:?}");
    assert_eq!(got[1], vec![s("solo"), PropertyValue::Null], "{got:?}");
}

#[tokio::test]
async fn nql_options() {
    let (g, _) = bridge_graph().await;
    // labels: only N, so the edge to `otro` (label M) drops out as well.
    let r = g.execute_nql("find constraint(n, labels = [\"N\"]) as c from (n:N) where n.name = \"a\"").await.unwrap();
    assert!(close(float(&rows(&r, &["c"])[0][0]), 1.0069), "{:?}", rows(&r, &["c"]));
    // Without options `otro` is a contact of `a`.
    let r = g.execute_nql("find constraint(n) as c from (n:N) where n.name = \"a\"").await.unwrap();
    assert!(!close(float(&rows(&r, &["c"])[0][0]), 1.0069));

    // weight: x-y weighs 3 and x-z has no property (1), so p = 3/4 and 1/4
    // → (3/4)² + (1/4)² = 0.625; unweighted it would be 0.5.
    let w = Graph::in_memory().await.unwrap();
    let [x, y, z] = [
        w.add_node(Node::new("N").with_property("name", s("x"))).await.unwrap(),
        w.add_node(Node::new("N")).await.unwrap(),
        w.add_node(Node::new("N")).await.unwrap(),
    ];
    w.add_edge(Edge::new(x, y, "R").with_property("w", PropertyValue::Int(3))).await.unwrap();
    w.add_edge(Edge::new(x, z, "R")).await.unwrap();
    let r = w.execute_nql("find constraint(n, weight = \"w\") as c from (n:N) where n.name = \"x\"").await.unwrap();
    assert!(close(float(&rows(&r, &["c"])[0][0]), 0.625), "{:?}", rows(&r, &["c"]));

    // Same options in any order are the same options.
    g.execute_nql(
        "find constraint(n, edge_types = [\"R\", \"OTRA\"]) as c, effective_size(n, edge_types = [\"OTRA\", \"R\"]) as e from (n:N)",
    )
    .await
    .unwrap();

    for (q, msg) in [
        ("find constraint(n, edge_types = [\"R\"]) as c, effective_size(n) as e from (n:N)", "same options"),
        ("find constraint(n, gamma = 0.1) from (n:N)", "unknown option `gamma`"),
        ("find constraint(n, weight = 3) from (n:N)", "option `weight` must be a non-empty string"),
        ("find effective_size(n, labels = []) from (n:N)", "option `labels` must be a non-empty list"),
        ("find constraint(n, 3) from (n:N)", "exactly one positional argument"),
        ("find degree(n, labels = [\"N\"]) from (n:N)", "constraint(...), effective_size(...)"),
    ] {
        let e = g.execute_nql(q).await.expect_err(q).to_string();
        assert!(e.contains(msg), "{q}: {e}");
    }
    let r = g.execute_nql("explain find constraint(n) from (n:N)").await.unwrap();
    assert!(format!("{r:?}").contains("structural holes"), "{r:?}");
}

