//! El universo de una sentencia NQL (#494, desde 0.11.16).
//!
//! [`QueryScope`] limita lo que ve una consulta a un conjunto de nodos
//! (`within`) y a las aristas que pasan un [`EdgeFilter`]. La consulta
//! responde lo mismo que respondería sobre el grafo del que se borraron los
//! nodos y aristas de fuera:
//!
//! - un **nodo** está dentro si `within` lo contiene (sin `within`, todos);
//! - una **arista** está dentro si sus dos extremos están dentro y pasa el
//!   filtro. Pedir los dos extremos es lo que hace que un salto sea igual
//!   que sobre el subgrafo, y es la regla de
//!   [`PathOptions::within`](crate::PathOptions) (los extremos no quedan
//!   exentos).
//!
//! **Qué lo respeta:** los nodos de cada patrón del `from`, con salto o sin
//! él; los saltos (uno, varios, cuantificados, varios patrones, agregados);
//! `exists(…)`/`not exists(…)` y `path(a, b)` / `shortestPath(a, b)` entre
//! variables (primera entrega). Desde la fase 2, los algoritmos (`degree`,
//! `pagerank`, `betweenness`, `clustering`, `community`, `community_fast`,
//! `leiden`, `constraint`, `effective_size`) corren sobre el universo
//! ([`ScopedView`]), y `similar_to` / `hybrid` calculan su top-k dentro de
//! `within`.
//!
//! **Una excepción a "como sobre el grafo borrado":** el BM25 de `hybrid`
//! usa estadísticas del índice entero (frecuencia de cada término en todos
//! los documentos). Con universo, `hybrid` da lo mismo que
//! `search_hybrid` con `candidates = within`, no lo mismo que sobre un grafo
//! con solo esos documentos: `text_score` y, a veces, el orden cambian.
//!
//! **Qué no, todavía:** `in_community`, `knn_nodes`,
//! `embedding_similarity`, la ontología (`instanceOf`, `subClassOf`), las
//! funciones de embeddings de caminos y las escrituras. Leen o escriben
//! fuera del universo, así que con un universo son un error que los nombra
//! ([`check_scoped_query`]); nunca se ignora el universo en silencio.
//!
//! Se descartó materializar el subgrafo y correr la consulta sobre él, como
//! hace `at timestamp`: con solo un filtro de aristas el subgrafo es casi
//! todo el grafo, y copiarlo cuesta O(grafo) por consulta. Filtrar al leer
//! cuesta una búsqueda en un conjunto por nodo o arista leída.

use crate::error::{NopalError, Result};
use crate::graph::{CandidateSet, EdgeFilter};
use crate::query::nql::parser::ast::{Expression, Query};
use crate::types::{Edge, NodeId};

/// El universo de una sentencia NQL. Ver el doc del módulo.
///
/// `Default` = sin restricción. Un `within` vacío no deja ver ningún nodo,
/// y un filtro de aristas vacío ninguna arista (fallan cerrado, como en
/// [`EdgeFilter`]); "sin restricción" es `None`.
#[derive(Debug, Clone, Default)]
pub struct QueryScope {
    /// Solo estos nodos. `None` = todos.
    pub within: Option<CandidateSet>,
    /// Solo las aristas que pasan este filtro. `None` = todas.
    pub edge_filter: Option<EdgeFilter>,
}

impl QueryScope {
    /// `true` si no restringe nada: la sentencia corre como sin universo.
    pub fn is_unrestricted(&self) -> bool {
        self.within.as_ref().is_none_or(CandidateSet::is_all) && self.edge_filter.is_none()
    }

    /// Si el nodo `id` está dentro.
    pub fn admits_node(&self, id: &NodeId) -> bool {
        self.within.as_ref().is_none_or(|w| w.contains(id))
    }

    /// Si `edge` está dentro: sus dos extremos y el filtro.
    pub fn admits_edge(&self, edge: &Edge) -> bool {
        self.admits_node(&edge.source)
            && self.admits_node(&edge.target)
            && self.edge_filter.as_ref().is_none_or(|f| f.matches(edge))
    }

    /// La línea de EXPLAIN: el tamaño del conjunto de nodos y las
    /// condiciones de arista, sin los valores.
    pub(crate) fn describe(&self) -> String {
        let nodes = match self.within.as_ref().and_then(CandidateSet::len) {
            Some(n) => format!("{n} nodes"),
            None => "all nodes".to_string(),
        };
        let edges = match &self.edge_filter {
            Some(f) => f.describe(),
            None => "all edges".to_string(),
        };
        format!("Statement universe: {nodes}; {edges}; an edge needs both ends inside")
    }
}

/// El grafo visto a través de un universo: lo que leen los algoritmos de NQL
/// cuando la sentencia tiene universo (#494 fase 2). Un algoritmo sobre esta
/// vista da lo mismo que sobre el grafo del que se borraron los nodos y
/// aristas de fuera.
///
/// Sin `only`, lee el grafo entero y filtra: el mismo orden que daría el
/// grafo borrado (algunos algoritmos, como Louvain, dependen del orden), y el
/// mismo costo O(grafo) que el algoritmo sin universo, que ya lee todo. Leer
/// por id los nodos de `within` sería más barato con un conjunto chico, pero
/// el orden dejaría de ser el del almacenamiento.
///
/// Con `only` (betweenness y clustering, que corren sobre los nodos de la
/// consulta) lee esos nodos por id, como [`Subgraph`](crate::graph::view::Subgraph).
#[cfg(feature = "algorithms")]
pub(crate) struct ScopedView<'a> {
    graph: &'a crate::graph::Graph,
    scope: &'a QueryScope,
    only: Option<std::collections::HashSet<NodeId>>,
}

#[cfg(feature = "algorithms")]
impl<'a> ScopedView<'a> {
    pub(crate) fn new(graph: &'a crate::graph::Graph, scope: &'a QueryScope) -> Self {
        Self { graph, scope, only: None }
    }

    /// Además del universo, solo estos nodos.
    pub(crate) fn only(mut self, nodes: &[crate::types::Node]) -> Self {
        self.only = Some(nodes.iter().map(|n| n.id).filter(|id| self.scope.admits_node(id)).collect());
        self
    }

    fn admits_node(&self, id: &NodeId) -> bool {
        self.scope.admits_node(id) && self.only.as_ref().is_none_or(|o| o.contains(id))
    }

    fn admits_edge(&self, edge: &Edge) -> bool {
        self.scope.admits_edge(edge) && self.admits_node(&edge.source) && self.admits_node(&edge.target)
    }

    fn only_sorted(&self) -> Option<Vec<NodeId>> {
        self.only.as_ref().map(|o| {
            let mut ids: Vec<NodeId> = o.iter().copied().collect();
            ids.sort_unstable();
            ids
        })
    }
}

#[cfg(feature = "algorithms")]
impl crate::graph::view::GraphView for ScopedView<'_> {
    async fn get_all_nodes(&self) -> Result<Vec<crate::types::Node>> {
        let mut nodes = match self.only_sorted() {
            Some(ids) => self.graph.get_nodes(&ids).await?.into_iter().flatten().collect(),
            None => self.graph.get_all_nodes().await?,
        };
        nodes.retain(|n| self.admits_node(&n.id));
        Ok(nodes)
    }

    async fn get_nodes_with_labels(&self, labels: &[String]) -> Result<Vec<crate::types::Node>> {
        let mut nodes = match self.only {
            Some(_) => self.get_all_nodes().await?,
            None => crate::graph::view::GraphView::get_nodes_with_labels(self.graph, labels).await?,
        };
        nodes.retain(|n| labels.contains(&n.label) && self.admits_node(&n.id));
        Ok(nodes)
    }

    async fn get_all_edges(&self) -> Result<Vec<Edge>> {
        let mut edges = match self.only_sorted() {
            Some(ids) => {
                let mut out = Vec::new();
                for id in ids {
                    out.extend(self.graph.get_outgoing_edges(id).await?);
                }
                out
            }
            None => self.graph.get_all_edges().await?,
        };
        edges.retain(|e| self.admits_edge(e));
        Ok(edges)
    }
}

/// Funciones que respetan el universo: se calculan sobre las filas o sobre
/// el camino ya ligado (que está dentro), o leen solo el nodo de la fila.
/// `path`/`shortestPath` entre variables reciben el universo en sus
/// opciones; `shortestPath("uuid", "uuid")` con literales es el algoritmo
/// global y no está aquí.
///
/// Fase 2: los algoritmos corren sobre [`ScopedView`]; `similar_to` e
/// `hybrid` calculan su top-k dentro de `within` (y sus scores salen de esa
/// búsqueda). `in_community`, `knn_nodes`, `embedding_similarity`, la
/// ontología y las funciones de embeddings de caminos siguen fuera.
const SCOPED_FUNCTIONS: &[&str] = &[
    "count", "sum", "avg", "min", "max", "distinct", "all", "is_class", "path", "path_sum", "path_min",
    "path_max", "path_avg", "path_eval",
    // Algoritmos (#494 fase 2).
    "pagerank", "betweenness", "clustering", "degree", "community", "community_fast", "leiden", "constraint",
    "effective_size",
    // Búsquedas y sus scores (#494 fase 2); `has_embedding` lee solo el nodo.
    "similar_to", "hybrid", "score", "rank", "text_score", "vector_score", "has_embedding",
];

/// Lo que el texto de la VM de caminos (`init`/`gather`/`return`) puede
/// llamar con universo: solo lo de la primera entrega. Los algoritmos y las
/// búsquedas se calculan sobre el universo en el ejecutor de NQL, no dentro
/// de la VM; con universo, nombrarlos ahí sigue siendo error.
const VM_SCOPED_FUNCTIONS: &[&str] = &[
    "count", "sum", "avg", "min", "max", "distinct", "all", "is_class", "path", "path_sum", "path_min",
    "path_max", "path_avg", "path_eval",
];

fn respects_scope(expr: &Expression) -> bool {
    match expr {
        Expression::FunctionCall { name, .. } => SCOPED_FUNCTIONS.contains(&name.as_str()) || expr.is_path_call(),
        _ => true,
    }
}

/// La primera función de `expr` que no respeta el universo.
fn unscoped_call(expr: &Expression) -> Option<&str> {
    match expr {
        Expression::FunctionCall { name, args } => {
            if respects_scope(expr) {
                args.iter().find_map(unscoped_call)
            } else {
                Some(name.as_str())
            }
        }
        Expression::BinaryOp { left, right, .. } => unscoped_call(left).or_else(|| unscoped_call(right)),
        Expression::UnaryOp { expr, .. } => unscoped_call(expr),
        Expression::NamedArg { value, .. } => unscoped_call(value),
        // `exists(…)` se resuelve con el universo (`resolve_exists`).
        Expression::Literal(_) | Expression::Property { .. } | Expression::Wildcard | Expression::Exists(_) => None,
    }
}

/// Lo que una consulta con universo no puede usar todavía (ver el doc del
/// módulo): un error que nombra la función. Mira `find`, `where`, `having`,
/// `group by`, `order by` y las expresiones en texto de las consultas de
/// caminos (`init`/`gather`/`return`).
pub(crate) fn check_scoped_query(query: &Query) -> Result<()> {
    let exprs = crate::query::nql::validator::query_expressions(query);
    let mut culprit = exprs.into_iter().find_map(unscoped_call).map(str::to_string);
    if culprit.is_none() {
        // Las expresiones de la VM de caminos son texto: se busca cualquier
        // función conocida que no respete el universo seguida de `(`.
        let texts = query.init.iter().chain(query.gather.iter()).chain(query.return_expr.iter());
        'texts: for text in texts {
            let lower = text.to_lowercase();
            for f in crate::query::nql::parser::ast::NQL_FUNCTIONS {
                if VM_SCOPED_FUNCTIONS.contains(f) {
                    continue;
                }
                let f_lower = f.to_lowercase();
                let called = lower.match_indices(&f_lower).any(|(i, _)| {
                    let b = lower.as_bytes();
                    let before_ok = i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
                    before_ok && lower[i + f_lower.len()..].trim_start().starts_with('(')
                });
                if called {
                    culprit = Some(f.to_string());
                    break 'texts;
                }
            }
        }
    }
    match culprit {
        Some(f) => Err(NopalError::SemanticError(format!(
            "{f}(...) does not respect the statement universe yet (within / edge filter): it would read \
             outside it. Supported with a universe: patterns, hops, exists(...), path(a, b) / \
             shortestPath(a, b), aggregations, graph algorithms (degree, pagerank, community, ...) \
             and the searches similar_to / hybrid"
        ))),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::nql::parse;
    use crate::query::nql::parser::ast::Statement;

    fn query(nql: &str) -> Query {
        match parse(nql).unwrap() {
            Statement::Query(q) => q,
            other => panic!("not a query: {other}"),
        }
    }

    #[test]
    fn scoped_constructs_pass_and_the_others_are_named() {
        for ok in [
            "find count(*) from (a)-[:R]->(b)",
            "find a.id, path(a, b) from (a)-[:R]->(b)",
            "find a from (a) where not exists((a)-[:R]->(:X))",
            "find a from (a) where is_class(a)",
            "find a from (a) where degree(a) > 1",
            "find a.id from (a) order by pagerank(a)",
        ] {
            check_scoped_query(&query(ok)).unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        for (bad, name) in [
            ("find a from (a:X) where instanceOf(a, 'Y')", "instanceOf"),
            ("find a from (a) where in_community(a, 'x')", "in_community"),
            // In the path VM's text an algorithm is still an error: the VM
            // does not compute it over the universe.
            (
                "find n.id, path_eval(\"s\") from (a)-[:R]->{1,2}(n) init \"s = 0\" gather \"s = s + degree(target)\"",
                "degree",
            ),
            ("find shortestPath('00000000-0000-0000-0000-000000000001', '00000000-0000-0000-0000-000000000002') from (a)", "shortestPath"),
        ] {
            let err = check_scoped_query(&query(bad)).unwrap_err().to_string();
            assert!(err.contains(&format!("{name}(...)")), "{bad}: {err}");
        }
    }

    #[test]
    fn empty_sets_restrict_and_none_does_not() {
        assert!(QueryScope::default().is_unrestricted());
        assert!(QueryScope { within: Some(CandidateSet::All), edge_filter: None }.is_unrestricted());
        let empty = QueryScope { within: Some(CandidateSet::ids([])), edge_filter: None };
        assert!(!empty.is_unrestricted());
        assert!(!empty.admits_node(&uuid::Uuid::new_v4()));
        let no_edges = QueryScope { within: None, edge_filter: Some(EdgeFilter::ids([])) };
        assert!(!no_edges.is_unrestricted());
        let e = Edge::new(uuid::Uuid::new_v4(), uuid::Uuid::new_v4(), "R");
        assert!(!no_edges.admits_edge(&e));
        assert!(QueryScope::default().admits_edge(&e));
    }
}
