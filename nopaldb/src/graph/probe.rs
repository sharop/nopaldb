//! Resumen de los tipos de relación alrededor de un conjunto de nodos
//! (#500, 0.11.16).
//!
//! [`Graph::probe`] dice qué tipos de relación salen de un conjunto y entran
//! en él: una fila por (tipo, dirección) con cuántas aristas hay, desde
//! cuántos de los nodos y hacia cuántos vecinos distintos. Sirve para elegir
//! los `edge_types` de [`Graph::run_step`] mirando lo que hay alrededor, sin
//! enumerar todo el esquema.
//!
//! **Por qué no `get_schema()` ni `run_step`.** El esquema da los tipos de
//! todo el grafo, no los que tocan a unos nodos. `run_step` exige
//! `edge_types` a propósito y devuelve aristas y nodos, no un resumen por
//! tipo.
//!
//! **Costo.** La adyacencia en RAM guarda solo ids de arista, sin tipo:
//! para saber el tipo hay que leer cada arista incidente. Es lo que costaría
//! `run_step` con todos los tipos. `max_edges_per_node` corta por nodo; sin
//! filtro de propiedad corta la lista de ids antes de leer. Con tope, los
//! conteos son cotas inferiores y [`ProbeReport::truncated`] lo dice.
//! Contar las etiquetas del otro extremo lee además cada vecino distinto,
//! por eso es opcional.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::{Direction, EdgeFilter, Graph};
use crate::error::Result;
use crate::types::NodeId;

/// Qué resumir. Se construye con [`ProbeQuery::new`]; los demás campos
/// tienen default.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ProbeQuery {
    /// Nodos del conjunto. Repetidos cuentan una vez; los que no existen
    /// van a [`ProbeReport::missing_sources`].
    pub from: Vec<NodeId>,
    /// Default `Both`: cada fila dice su dirección. (`run_step` y
    /// `neighborhood` usan `Outgoing` por defecto; aquí interesa también lo
    /// que entra.)
    pub direction: Direction,
    /// Solo cuenta las aristas que pasan este filtro (#493).
    pub edge_filter: Option<EdgeFilter>,
    /// Tope de aristas por nodo. Default: sin tope.
    pub max_edges_per_node: Option<usize>,
    /// Cuenta las etiquetas de los vecinos. Default `false`: lee cada
    /// vecino distinto.
    pub neighbor_labels: bool,
}

impl ProbeQuery {
    pub fn new(from: Vec<NodeId>) -> Self {
        Self { from, direction: Direction::Both, edge_filter: None, max_edges_per_node: None, neighbor_labels: false }
    }
}

/// Una fila del resumen: un tipo de relación en una dirección.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct RelationSummary {
    pub edge_type: String,
    /// `Outgoing` o `Incoming`, visto desde el conjunto; nunca `Both`. Un
    /// self-loop cuenta como `Outgoing` salvo que se pida `Incoming`.
    pub direction: Direction,
    /// Aristas de este tipo y dirección. Una arista entre dos nodos del
    /// conjunto cuenta una vez desde cada uno (salida en uno, entrada en el
    /// otro).
    pub edges: usize,
    /// Nodos del conjunto que tienen al menos una.
    pub sources: usize,
    /// Vecinos distintos al otro extremo.
    pub neighbors: usize,
    /// (etiqueta, vecinos distintos con ella), de más a menos y luego por
    /// etiqueta. Vacío si no se pidió `neighbor_labels`.
    pub neighbor_labels: Vec<(String, usize)>,
}

/// Qué se leyó de un nodo del conjunto.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProbeSource {
    pub source: NodeId,
    /// Aristas contadas (las que pasan el filtro, hasta el tope).
    pub edges_read: usize,
    /// Ids de arista sin examinar porque el tope se llenó.
    pub ids_unread: usize,
}

/// Lo que devuelve [`Graph::probe`].
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ProbeReport {
    /// Por `edges` descendente; empates por tipo y luego salida antes que
    /// entrada.
    pub relations: Vec<RelationSummary>,
    /// Uno por nodo existente, en el orden de `from`.
    pub sources: Vec<ProbeSource>,
    pub missing_sources: Vec<NodeId>,
    /// Algún nodo dejó ids sin leer: los conteos son cotas inferiores.
    pub truncated: bool,
}

#[derive(Default)]
struct Row {
    edges: usize,
    sources: HashSet<NodeId>,
    neighbors: Vec<NodeId>,
    seen: HashSet<NodeId>,
}

fn dir_rank(d: Direction) -> u8 {
    match d {
        Direction::Outgoing => 0,
        Direction::Incoming => 1,
        Direction::Both => 2,
    }
}

impl Graph {
    /// Resume los tipos de relación alrededor de `q.from`. Ver el doc del
    /// módulo. Un `from` vacío da un reporte vacío.
    pub async fn probe(&self, q: ProbeQuery) -> Result<ProbeReport> {
        let mut report = ProbeReport::default();

        let mut seen: HashSet<NodeId> = HashSet::new();
        let from: Vec<NodeId> = q.from.iter().copied().filter(|id| seen.insert(*id)).collect();
        let mut sources: Vec<NodeId> = Vec::with_capacity(from.len());
        for (id, node) in from.iter().zip(self.get_nodes(&from).await?) {
            if node.is_some() {
                sources.push(*id);
            } else {
                report.missing_sources.push(*id);
            }
        }

        // (tipo, rango de dirección) → fila; BTreeMap para un orden estable.
        let mut rows: BTreeMap<(String, u8), Row> = BTreeMap::new();
        for src in sources {
            let (edges, unread) = self
                .adjacent_edges_counted(src, q.direction, None, q.edge_filter.as_ref(), q.max_edges_per_node)
                .await?;
            report.truncated |= unread > 0;
            report.sources.push(ProbeSource { source: src, edges_read: edges.len(), ids_unread: unread });
            for edge in edges {
                let (direction, other) = match q.direction {
                    Direction::Outgoing => (Direction::Outgoing, edge.target),
                    Direction::Incoming => (Direction::Incoming, edge.source),
                    Direction::Both if edge.source == src => (Direction::Outgoing, edge.target),
                    Direction::Both => (Direction::Incoming, edge.source),
                };
                let row = rows.entry((edge.edge_type, dir_rank(direction))).or_default();
                row.edges += 1;
                row.sources.insert(src);
                if row.seen.insert(other) {
                    row.neighbors.push(other);
                }
            }
        }

        let label_of: HashMap<NodeId, String> = if q.neighbor_labels {
            let mut all: Vec<NodeId> = Vec::new();
            let mut dedup: HashSet<NodeId> = HashSet::new();
            for row in rows.values() {
                all.extend(row.neighbors.iter().copied().filter(|id| dedup.insert(*id)));
            }
            self.get_nodes(&all).await?.into_iter().flatten().map(|n| (n.id, n.label)).collect()
        } else {
            HashMap::new()
        };

        for ((edge_type, rank), row) in rows {
            let direction = if rank == 0 { Direction::Outgoing } else { Direction::Incoming };
            let mut neighbor_labels: Vec<(String, usize)> = Vec::new();
            if q.neighbor_labels {
                let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
                for id in &row.neighbors {
                    if let Some(label) = label_of.get(id) {
                        *counts.entry(label.as_str()).or_default() += 1;
                    }
                }
                neighbor_labels = counts.into_iter().map(|(l, n)| (l.to_string(), n)).collect();
                neighbor_labels.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            }
            report.relations.push(RelationSummary {
                edge_type,
                direction,
                edges: row.edges,
                sources: row.sources.len(),
                neighbors: row.neighbors.len(),
                neighbor_labels,
            });
        }
        report.relations.sort_by(|a, b| {
            b.edges
                .cmp(&a.edges)
                .then_with(|| a.edge_type.cmp(&b.edge_type))
                .then_with(|| dir_rank(a.direction).cmp(&dir_rank(b.direction)))
        });
        Ok(report)
    }
}
