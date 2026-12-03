// src/algorithms/structural_holes.rs
//
// Structural holes (Burt 1992): constraint and effective size.
//
// A structural hole is the absence of a tie between two contacts of the same
// node. A node next to many holes links groups that do not touch each other:
// low constraint, high effective size. Both measures look only at the node's
// ego network (its contacts and the ties among them), so they are local and
// cheaper per node than betweenness, which looks at every shortest path.
//
// The definitions follow Burt (1992) as NetworkX implements them
// (`nx.constraint`, `nx.effective_size` on a directed graph), which is the
// oracle of the tests:
//
//   a(u,v) = w(u→v) + w(v→u)                    mutual weight
//   p(u,v) = a(u,v) / Σ_{k∈N(u)} a(u,k)         proportional tie strength
//   m(v,q) = a(v,q) / max_{k∈N(v)} a(v,k)
//   c(u)   = Σ_{v∈N(u)} (p(u,v) + Σ_{q∈N(u)} p(u,q)·p(q,v))²
//   e(u)   = Σ_{v∈N(u)} (1 − Σ_{q∈N(u)} p(u,q)·m(v,q))
//
// N(u) are the contacts of u in either direction.

use crate::error::{NopalError, Result};
use crate::graph::GraphView;
use crate::types::{Edge, Node, NodeId};
use std::collections::HashMap;

/// Scope and weight of [`StructuralHoles`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StructuralHolesConfig {
    /// Only nodes with these labels take part; edges with an end outside are
    /// dropped. `None` = every node.
    pub labels: Option<Vec<String>>,
    /// Only edges of these types. `None` = every edge.
    pub edge_types: Option<Vec<String>>,
    /// Numeric edge property that gives the weight of an edge. `None` = every
    /// edge weighs 1. An edge without the property weighs 1; a non-numeric,
    /// negative or non-finite value is an error.
    pub weight_property: Option<String>,
}

/// Constraint and effective size of one node.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HoleScores {
    /// Burt's constraint: how much the node's contacts are tied to each other.
    /// Low = many structural holes. Can exceed 1 in small dense networks.
    pub constraint: f64,
    /// Non-redundant contacts: the number of contacts minus their redundancy.
    pub effective_size: f64,
    /// Effective size over the number of contacts, in (0, 1].
    pub efficiency: f64,
}

/// Structural holes: Burt's constraint and effective size per node.
///
/// Edges are directed in NopalDB and the measures follow Burt and NetworkX:
/// the contacts of a node are its predecessors and successors, and the tie
/// between two nodes is the sum of the edges in both directions. Every edge
/// counts, so a pair with `a→b` and `b→a` weighs 2 and parallel edges add
/// up, as in a NetworkX `DiGraph` with summed weights. This is unlike
/// `leiden`, where a connected pair weighs 1 without a weight property: the
/// partition only needs to know whether a pair is tied, these measures
/// compare how strong each tie is.
///
/// A node without contacts in the scope has no value (it is absent from the
/// result), not 0: its constraint and effective size are undefined. Edges
/// from a node to itself are ignored.
///
/// Runs over the whole graph (or the scope of the configuration), not over a
/// query's matched nodes: the measure of a node depends on all its contacts.
pub struct StructuralHoles {
    config: StructuralHolesConfig,
}

impl StructuralHoles {
    pub fn new(config: StructuralHolesConfig) -> Self {
        StructuralHoles { config }
    }

    pub fn with_defaults() -> Self {
        Self::new(StructuralHolesConfig::default())
    }

    /// Constraint, effective size and efficiency of every node with at least
    /// one contact in the scope.
    pub async fn compute<G: GraphView>(&self, graph: &G) -> Result<HashMap<NodeId, HoleScores>> {
        let nodes = match &self.config.labels {
            Some(labels) => graph.get_nodes_with_labels(labels).await?,
            None => graph.get_all_nodes().await?,
        };
        if nodes.is_empty() {
            return Ok(HashMap::new());
        }
        let edges = graph.get_all_edges().await?;
        let config = self.config.clone();
        tokio::task::spawn_blocking(move || compute_cpu(&nodes, &edges, &config))
            .await
            .map_err(|e| NopalError::custom(format!("structural holes join error: {e}")))?
    }

    /// Burt's constraint of every node with at least one contact.
    pub async fn constraint<G: GraphView>(&self, graph: &G) -> Result<HashMap<NodeId, f64>> {
        Ok(self.compute(graph).await?.into_iter().map(|(id, s)| (id, s.constraint)).collect())
    }

    /// Effective size of every node with at least one contact.
    pub async fn effective_size<G: GraphView>(&self, graph: &G) -> Result<HashMap<NodeId, f64>> {
        Ok(self.compute(graph).await?.into_iter().map(|(id, s)| (id, s.effective_size)).collect())
    }
}

/// The weight of one edge under `config`.
fn edge_weight(edge: &Edge, config: &StructuralHolesConfig) -> Result<f64> {
    let Some(prop) = &config.weight_property else { return Ok(1.0) };
    let weight = match edge.properties.get(prop) {
        None => return Ok(1.0),
        Some(v) => v.as_number().ok_or_else(|| {
            NopalError::custom(format!("structural holes: edge {} has a non-numeric `{prop}` ({v:?})", edge.id))
        })?,
    };
    if !weight.is_finite() || weight < 0.0 {
        return Err(NopalError::custom(format!(
            "structural holes: edge {} has weight {weight} in `{prop}`; weights must be finite and >= 0",
            edge.id
        )));
    }
    Ok(weight)
}

/// Mutual weight `a(u, v)` in `u`'s sorted contact list, 0 if not a contact.
fn mutual(adj: &[Vec<(usize, f64)>], u: usize, v: usize) -> f64 {
    adj[u].binary_search_by_key(&v, |&(j, _)| j).map_or(0.0, |i| adj[u][i].1)
}

fn compute_cpu(nodes: &[Node], edges: &[Edge], config: &StructuralHolesConfig) -> Result<HashMap<NodeId, HoleScores>> {
    // Dense, sorted indices: the sums run in a fixed order, so the result
    // does not depend on the order of the storage.
    let mut ids: Vec<NodeId> = nodes
        .iter()
        .filter(|n| config.labels.as_ref().is_none_or(|l| l.contains(&n.label)))
        .map(|n| n.id)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    let index: HashMap<NodeId, usize> = ids.iter().enumerate().map(|(i, id)| (*id, i)).collect();

    // Mutual weight per unordered pair, summed in edge-id order.
    let mut sorted: Vec<&Edge> = edges
        .iter()
        .filter(|e| config.edge_types.as_ref().is_none_or(|t| t.contains(&e.edge_type)))
        .collect();
    sorted.sort_by_key(|e| e.id);
    let mut pairs: std::collections::BTreeMap<(usize, usize), f64> = std::collections::BTreeMap::new();
    for edge in sorted {
        let (Some(&a), Some(&b)) = (index.get(&edge.source), index.get(&edge.target)) else { continue };
        if a == b {
            continue;
        }
        *pairs.entry((a.min(b), a.max(b))).or_insert(0.0) += edge_weight(edge, config)?;
    }

    // Contacts by existence of an edge, as NetworkX does: a pair whose edges
    // all weigh 0 is still a contact, with p = 0.
    let n = ids.len();
    let mut adj: Vec<Vec<(usize, f64)>> = vec![Vec::new(); n];
    for (&(a, b), &w) in &pairs {
        adj[a].push((b, w));
        adj[b].push((a, w));
    }
    for list in &mut adj {
        list.sort_unstable_by_key(|&(j, _)| j);
    }
    let total: Vec<f64> = adj.iter().map(|l| l.iter().map(|&(_, w)| w).sum()).collect();
    let max: Vec<f64> = adj.iter().map(|l| l.iter().map(|&(_, w)| w).fold(0.0, f64::max)).collect();
    let p = |u: usize, w: f64| if total[u] > 0.0 { w / total[u] } else { 0.0 };

    let mut out = HashMap::with_capacity(n);
    for u in 0..n {
        let contacts = &adj[u];
        if contacts.is_empty() {
            continue;
        }
        let mut constraint = 0.0;
        let mut effective_size = 0.0;
        for &(v, a_uv) in contacts {
            // Common contacts q of u and v: walk the shorter list, look up in
            // the other. A hub with k leaves costs k·1, not k².
            let (short, long) = if contacts.len() <= adj[v].len() { (u, v) } else { (v, u) };
            let mut indirect = 0.0;
            let mut redundancy = 0.0;
            for &(q, _) in &adj[short] {
                if q == u || q == v {
                    continue;
                }
                if adj[long].binary_search_by_key(&q, |&(j, _)| j).is_err() {
                    continue;
                }
                let a_uq = mutual(&adj, u, q);
                let a_qv = mutual(&adj, q, v);
                indirect += p(u, a_uq) * p(q, a_qv);
                if max[v] > 0.0 {
                    redundancy += p(u, a_uq) * a_qv / max[v];
                }
            }
            let local = p(u, a_uv) + indirect;
            constraint += local * local;
            effective_size += 1.0 - redundancy;
        }
        let degree = contacts.len() as f64;
        out.insert(ids[u], HoleScores { constraint, effective_size, efficiency: effective_size / degree });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Undirected unweighted graph from name pairs.
    fn build(pairs: &[(&str, &str)]) -> (Vec<Node>, Vec<Edge>, HashMap<String, NodeId>) {
        let mut names: HashMap<String, NodeId> = HashMap::new();
        let mut nodes = Vec::new();
        let mut edges = Vec::new();
        for (a, b) in pairs {
            for x in [a, b] {
                names.entry(x.to_string()).or_insert_with(|| {
                    let node = Node::new("N");
                    let id = node.id;
                    nodes.push(node);
                    id
                });
            }
            edges.push(Edge::new(names[*a], names[*b], "R"));
        }
        (nodes, edges, names)
    }

    fn scores(pairs: &[(&str, &str)]) -> HashMap<String, HoleScores> {
        let (nodes, edges, names) = build(pairs);
        let r = compute_cpu(&nodes, &edges, &StructuralHolesConfig::default()).unwrap();
        names.into_iter().filter_map(|(k, id)| r.get(&id).map(|s| (k, *s))).collect()
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-4
    }

    // The fixed table of the design: values from NetworkX 3.7.
    #[test]
    fn star_of_three() {
        let s = scores(&[("x", "1"), ("x", "2"), ("x", "3")]);
        assert!(close(s["x"].constraint, 1.0 / 3.0) && close(s["x"].effective_size, 3.0), "{:?}", s["x"]);
        assert!(close(s["1"].constraint, 1.0) && close(s["1"].effective_size, 1.0), "{:?}", s["1"]);
    }

    #[test]
    fn two_triangles_and_a_bridge() {
        let s = scores(&[
            ("a", "b"), ("b", "c"), ("a", "c"),
            ("d", "e"), ("e", "f"), ("d", "f"),
            ("p", "c"), ("p", "d"),
        ]);
        assert!(close(s["p"].constraint, 0.5) && close(s["p"].effective_size, 2.0), "{:?}", s["p"]);
        for g in ["c", "d"] {
            assert!(close(s[g].constraint, 0.6111) && close(s[g].effective_size, 7.0 / 3.0), "{g}: {:?}", s[g]);
        }
        for e in ["a", "b", "e", "f"] {
            assert!(close(s[e].constraint, 1.0069) && close(s[e].effective_size, 1.0), "{e}: {:?}", s[e]);
        }
    }

    #[test]
    fn complete_group_of_four() {
        let s = scores(&[("a", "b"), ("a", "c"), ("a", "d"), ("b", "c"), ("b", "d"), ("c", "d")]);
        for v in s.values() {
            assert!(close(v.constraint, 0.9259) && close(v.effective_size, 1.0), "{v:?}");
        }
    }

    #[test]
    fn isolated_nodes_and_self_loops_have_no_value() {
        let (mut nodes, mut edges, names) = build(&[("a", "b")]);
        let lonely = Node::new("N");
        let lonely_id = lonely.id;
        nodes.push(lonely);
        edges.push(Edge::new(lonely_id, lonely_id, "R"));
        edges.push(Edge::new(names["a"], names["a"], "R"));
        let r = compute_cpu(&nodes, &edges, &StructuralHolesConfig::default()).unwrap();
        assert!(!r.contains_key(&lonely_id), "a node with only a self-loop has no contacts");
        assert!(close(r[&names["a"]].constraint, 1.0), "the self-loop of a is ignored: {:?}", r[&names["a"]]);
    }

    #[test]
    fn bad_weights_are_errors_that_name_the_edge() {
        let (nodes, mut edges, _) = build(&[("a", "b")]);
        let config = StructuralHolesConfig { weight_property: Some("w".into()), ..Default::default() };
        edges[0].properties.insert("w".into(), crate::types::PropertyValue::String("x".into()));
        let e = compute_cpu(&nodes, &edges, &config).unwrap_err().to_string();
        assert!(e.contains("non-numeric `w`") && e.contains(&edges[0].id.to_string()), "{e}");
        edges[0].properties.insert("w".into(), crate::types::PropertyValue::Float(-1.0));
        let e = compute_cpu(&nodes, &edges, &config).unwrap_err().to_string();
        assert!(e.contains("weights must be finite and >= 0"), "{e}");
    }
}
