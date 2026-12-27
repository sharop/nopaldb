//! `exists(...)` (#489): resolverlo antes de evaluar.
//!
//! Cada `exists((a)-[:R]->(:L))` del `where` se convierte, una vez por
//! sentencia, en el conjunto de nodos ancla que tienen una arista que cumple
//! el patrón (ver [`ExistsPattern`]). Lo evalúa luego `value_ops` leyendo
//! `a.id`, así que vale en todos los caminos de ejecución que saben leer
//! propiedades.
//!
//! El conjunto se arma desde el lado más barato que el patrón deja ver:
//! 1. los nodos de la etiqueta del otro extremo, si la tiene (`(:Premio)`),
//!    recorriendo su adyacencia hacia el ancla;
//! 2. si no, los nodos de la etiqueta del ancla (la del `exists` o la del
//!    `from`), mirando si alguno de sus vecinos cumple;
//! 3. si no hay etiqueta en ninguno de los dos, todas las aristas.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::Executor;
use crate::error::{NopalError, Result};
use crate::query::nql::parser::ast::{
    Direction, ExistsPattern, Expression, NodePattern, Pattern, PatternElement, RelationshipPattern,
};
use crate::query::nql::validator::{ExistsShape, exists_shape};
use crate::types::{Edge, NodeId};

fn exists_calls_mut<'e>(expr: &'e mut Expression, out: &mut Vec<&'e mut ExistsPattern>) {
    match expr {
        Expression::Exists(e) => out.push(e),
        Expression::FunctionCall { args, .. } => args.iter_mut().for_each(|a| exists_calls_mut(a, out)),
        Expression::BinaryOp { left, right, .. } => {
            exists_calls_mut(left, out);
            exists_calls_mut(right, out);
        }
        Expression::UnaryOp { expr, .. } => exists_calls_mut(expr, out),
        Expression::NamedArg { value, .. } => exists_calls_mut(value, out),
        Expression::Literal(_) | Expression::Property { .. } | Expression::Wildcard => {}
    }
}

fn reverse(d: &Direction) -> Direction {
    match d {
        Direction::Outgoing => Direction::Incoming,
        Direction::Incoming => Direction::Outgoing,
        Direction::Bidirectional => Direction::Bidirectional,
    }
}

/// El extremo de `edge` que no es `from`, recorrida en `dir` desde `from`.
fn far_end(edge: &Edge, from: NodeId, dir: &Direction) -> NodeId {
    match dir {
        Direction::Outgoing => edge.target,
        Direction::Incoming => edge.source,
        Direction::Bidirectional => {
            if edge.source == from { edge.target } else { edge.source }
        }
    }
}

fn edge_matches(rel: &RelationshipPattern, edge: &Edge) -> bool {
    rel.matches_type(&edge.edge_type)
        && rel.properties.iter().all(|(k, v)| edge.properties.get(k).is_some_and(|x| x.same_value(v)))
}

impl<'a> Executor<'a> {
    /// Resuelve los `exists(...)` de `expr` sobre el grafo de este ejecutor.
    /// `patterns` son los que ligan las variables de la sentencia (el `from`,
    /// o el patrón de `delete`/`update`).
    pub(super) async fn resolve_exists(&self, expr: &mut Expression, patterns: &[Pattern]) -> Result<()> {
        let mut calls = Vec::new();
        exists_calls_mut(expr, &mut calls);
        if calls.is_empty() {
            return Ok(());
        }
        let bound: HashMap<&str, &NodePattern> = patterns
            .iter()
            .flat_map(|p| p.elements.iter())
            .filter_map(|e| match e {
                PatternElement::Node(n) => n.variable.as_deref().map(|v| (v, n)),
                PatternElement::Relationship(_) => None,
            })
            .collect();
        let names: HashSet<&str> = bound.keys().copied().collect();
        for call in calls {
            if call.resolved.is_some() {
                continue;
            }
            let set = {
                let shape = exists_shape(call, &names)?;
                let from_label = bound.get(shape.anchor).and_then(|n| n.label.as_deref());
                self.exists_anchors(&shape, from_label).await?
            };
            call.resolved = Some(Arc::new(set));
        }
        Ok(())
    }

    async fn exists_anchors(&self, shape: &ExistsShape<'_>, from_label: Option<&str>) -> Result<HashSet<NodeId>> {
        // Dirección de la arista vista desde el ancla.
        let dir = if shape.anchor_first { shape.rel.direction.clone() } else { reverse(&shape.rel.direction) };
        let mut cache: HashMap<NodeId, bool> = HashMap::new();
        let mut anchors = HashSet::new();

        if let Some(label) = &shape.other.label {
            // 1. Desde los nodos del otro extremo, hacia el ancla.
            let back = reverse(&dir);
            for other in self.graph.get_nodes_by_label(label).await? {
                if !self.node_matches_pattern(&other, shape.other) {
                    continue;
                }
                for edge in self.get_edges_for_direction(other.id, &back).await? {
                    if !edge_matches(shape.rel, &edge) {
                        continue;
                    }
                    let anchor = far_end(&edge, other.id, &back);
                    if self.matches_cached(anchor, shape.anchor_node, &mut cache).await? {
                        anchors.insert(anchor);
                    }
                }
            }
            return Ok(anchors);
        }

        let anchor_label = shape.anchor_node.label.as_deref().or(from_label);
        if let Some(label) = anchor_label {
            // 2. Desde los nodos del ancla: ¿alguna arista llega a un vecino que cumple?
            let mut others: HashMap<NodeId, bool> = HashMap::new();
            for anchor in self.graph.get_nodes_by_label(label).await? {
                if !self.node_matches_pattern(&anchor, shape.anchor_node) {
                    continue;
                }
                for edge in self.get_edges_for_direction(anchor.id, &dir).await? {
                    if edge_matches(shape.rel, &edge)
                        && self.matches_cached(far_end(&edge, anchor.id, &dir), shape.other, &mut others).await?
                    {
                        anchors.insert(anchor.id);
                        break;
                    }
                }
            }
            return Ok(anchors);
        }

        // 3. Sin etiquetas: todas las aristas.
        let mut others: HashMap<NodeId, bool> = HashMap::new();
        for edge in self.graph.get_all_edges().await? {
            // El universo (#494): los otros dos caminos lo aplican al leer la
            // adyacencia (`get_edges_for_direction`).
            if !edge_matches(shape.rel, &edge) || self.scope.as_ref().is_some_and(|s| !s.admits_edge(&edge)) {
                continue;
            }
            let pairs: &[(NodeId, NodeId)] = match dir {
                Direction::Outgoing => &[(edge.source, edge.target)],
                Direction::Incoming => &[(edge.target, edge.source)],
                Direction::Bidirectional => &[(edge.source, edge.target), (edge.target, edge.source)],
            };
            for &(anchor, other) in pairs {
                if self.matches_cached(other, shape.other, &mut others).await?
                    && self.matches_cached(anchor, shape.anchor_node, &mut cache).await?
                {
                    anchors.insert(anchor);
                }
            }
        }
        Ok(anchors)
    }

    /// Si el nodo `id` cumple `pattern`. Un nodo que no existe (una arista
    /// colgante de una base anterior a #485) no cumple.
    async fn matches_cached(&self, id: NodeId, pattern: &NodePattern, cache: &mut HashMap<NodeId, bool>) -> Result<bool> {
        if let Some(&hit) = cache.get(&id) {
            return Ok(hit);
        }
        let hit = match self.graph.get_node(id).await {
            Ok(node) => self.node_matches_pattern(&node, pattern),
            Err(NopalError::NodeNotFound(_)) => false,
            Err(e) => return Err(e),
        };
        cache.insert(id, hit);
        Ok(hit)
    }
}
