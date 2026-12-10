//! Un salto desde un conjunto de nodos, con reporte de lo no recorrido
//! (#498, 0.11.16).
//!
//! [`Graph::run_step`] recorre, desde cada origen, las aristas de los tipos
//! y la dirección pedidos y devuelve cada `(origen, arista, destino)`, los
//! destinos distintos y, por origen, qué pasó con él. Sirve para recorrer un
//! grafo paso a paso: el `targets` de un paso es el `from` del siguiente, y
//! cuando un paso sale vacío el reporte dice si fue porque no había aristas,
//! porque un filtro o un tope las dejó fuera, o porque el origen no existe.
//!
//! **Por qué no `neighborhood(seeds, 1, ..)`.** Es la alternativa obvia y
//! da los mismos nodos, pero no sirve como paso:
//! - un destino que también es semilla no sale como alcanzado (ya está a
//!   profundidad 0). En un paso, "L1 cita a L2" con L1 y L2 de origen tiene
//!   a L2 como destino, y el paso siguiente debe partir de él;
//! - no dice qué origen llevó a qué destino;
//! - su `truncated` es un solo booleano y `labels`/`within` descartan en
//!   silencio;
//! - sus opciones traen el ranking PPR, que en un salto no significa nada.
//!
//! La lectura de aristas es la de `neighborhood` ([`Graph::adjacent_edges`]):
//! mismos filtros, mismo tope por nodo (cuenta aristas que pasan) y mismo
//! orden de adyacencia.

use std::collections::{HashMap, HashSet};

use super::{CandidateSet, Direction, EdgeFilter, Graph};
use crate::error::{NopalError, Result};
use crate::types::{Edge, Node, NodeId};

/// Un salto. Se construye con [`StepQuery::new`]; los demás campos tienen
/// default y se ajustan después.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct StepQuery {
    /// Orígenes, en su orden. Repetidos cuentan una vez; los que no existen
    /// van a [`StepReport::missing_sources`].
    pub from: Vec<NodeId>,
    /// Tipos de relación del salto. No puede ir vacío.
    pub edge_types: Vec<String>,
    /// Default: `Outgoing`.
    pub direction: Direction,
    /// Solo las aristas que pasan este filtro (#493).
    pub edge_filter: Option<EdgeFilter>,
    /// Solo destinos con alguna de estas etiquetas. Se lee el nodo.
    pub target_labels: Option<Vec<String>>,
    /// Solo destinos en este conjunto; se comprueba sin leer el nodo. No
    /// restringe los orígenes.
    pub within: Option<CandidateSet>,
    /// Tope de destinos distintos. Default 1000.
    pub max_targets: usize,
    /// Tope de aristas que pasan tipo y filtro, por origen. Misma semántica
    /// que [`super::ExpandOptions::max_edges_per_node`].
    pub max_edges_per_node: Option<usize>,
}

impl StepQuery {
    pub fn new(from: Vec<NodeId>, edge_types: Vec<String>) -> Self {
        Self {
            from,
            edge_types,
            direction: Direction::Outgoing,
            edge_filter: None,
            target_labels: None,
            within: None,
            max_targets: 1000,
            max_edges_per_node: None,
        }
    }
}

/// Una arista recorrida, orientada en el sentido del salto: `source` es el
/// origen desde el que se recorrió y `target` el otro extremo. `edge` es la
/// arista tal cual está guardada. Con `Both`, una arista entre dos orígenes
/// sale una vez desde cada uno.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct StepEdge {
    pub source: NodeId,
    pub target: NodeId,
    pub edge: Edge,
}

/// Qué pasó con un origen.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SourceOutcome {
    pub source: NodeId,
    /// `false` si `max_targets` se llenó antes de llegar a él.
    pub expanded: bool,
    /// Aristas que pasaron tipo y filtro.
    pub edges_passed: usize,
    /// Aristas que llegaron a un destino aceptado: las suyas en
    /// [`StepReport::edges`]. `edges_passed > 0` con `edges_kept == 0`
    /// quiere decir que los destinos se descartaron.
    pub edges_kept: usize,
    /// Ids de arista sin examinar porque `max_edges_per_node` se llenó. Con
    /// un filtro de tipo o de propiedad no se sabe cuántos habrían pasado.
    pub ids_unread: usize,
}

/// Lo que devuelve [`Graph::run_step`]. Todo va en orden fijo: el de `from`
/// y, dentro de cada origen, el de adyacencia.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct StepReport {
    pub edges: Vec<StepEdge>,
    /// Destinos distintos, en orden de primera aparición: el `from` del
    /// paso siguiente.
    pub targets: Vec<Node>,
    /// Uno por origen existente, en el orden de `from`.
    pub sources: Vec<SourceOutcome>,
    pub missing_sources: Vec<NodeId>,
    /// Destinos descartados por `target_labels`, una vez cada uno.
    pub rejected_by_label: Vec<NodeId>,
    /// Destinos descartados por `within`, una vez cada uno.
    pub rejected_by_within: Vec<NodeId>,
    /// `max_targets` dejó fuera destinos u orígenes.
    pub truncated: bool,
}

impl StepReport {
    /// Ids de [`StepReport::targets`], para encadenar el paso siguiente.
    pub fn target_ids(&self) -> Vec<NodeId> {
        self.targets.iter().map(|n| n.id).collect()
    }
}

impl Graph {
    /// Un salto desde `q.from`. Ver el doc del módulo.
    ///
    /// Si `max_targets` se llena a mitad de un origen, sus aristas hacia
    /// destinos ya aceptados se conservan y los destinos nuevos se
    /// descartan; los orígenes siguientes quedan con `expanded = false`.
    ///
    /// Errores: `edge_types` vacío o `max_targets = 0`. Un `from` vacío da un
    /// reporte vacío.
    pub async fn run_step(&self, q: StepQuery) -> Result<StepReport> {
        if q.edge_types.is_empty() {
            return Err(NopalError::custom("run_step: `edge_types` must not be empty"));
        }
        if q.max_targets == 0 {
            return Err(NopalError::custom("run_step: `max_targets` must be at least 1"));
        }
        let mut report = StepReport::default();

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

        // Destino aceptado → su posición en `targets`.
        let mut accepted: HashMap<NodeId, usize> = HashMap::new();
        let mut rejected: HashSet<NodeId> = HashSet::new();
        for src in sources {
            let mut outcome =
                SourceOutcome { source: src, expanded: false, edges_passed: 0, edges_kept: 0, ids_unread: 0 };
            if report.truncated {
                report.sources.push(outcome);
                continue;
            }
            outcome.expanded = true;
            let (edges, unread) = self
                .adjacent_edges_counted(
                    src,
                    q.direction,
                    Some(&q.edge_types),
                    q.edge_filter.as_ref(),
                    q.max_edges_per_node,
                )
                .await?;
            outcome.edges_passed = edges.len();
            outcome.ids_unread = unread;

            // Destinos nuevos, en orden de adyacencia y sin repetir.
            let mut want: Vec<NodeId> = Vec::new();
            let mut dedup: HashSet<NodeId> = HashSet::new();
            for edge in &edges {
                let other = if edge.source == src { edge.target } else { edge.source };
                if accepted.contains_key(&other) || rejected.contains(&other) || !dedup.insert(other) {
                    continue;
                }
                if q.within.as_ref().is_some_and(|w| !w.contains(&other)) {
                    rejected.insert(other);
                    report.rejected_by_within.push(other);
                    continue;
                }
                want.push(other);
            }
            for node in self.get_nodes(&want).await?.into_iter().flatten() {
                if let Some(labels) = &q.target_labels
                    && !labels.contains(&node.label)
                {
                    rejected.insert(node.id);
                    report.rejected_by_label.push(node.id);
                    continue;
                }
                if report.targets.len() >= q.max_targets {
                    report.truncated = true;
                    continue;
                }
                accepted.insert(node.id, report.targets.len());
                report.targets.push(node);
            }

            for edge in edges {
                let other = if edge.source == src { edge.target } else { edge.source };
                if accepted.contains_key(&other) {
                    outcome.edges_kept += 1;
                    report.edges.push(StepEdge { source: src, target: other, edge });
                }
            }
            report.sources.push(outcome);
        }
        Ok(report)
    }
}
