// src/query/nql/executor/aggregations.rs
//
// Aggregation functions for NQL

#[cfg(feature = "algorithms")]
use std::cmp::Reverse;
#[cfg(any(feature = "algorithms", feature = "embeddings-index"))]
use std::collections::HashMap;
#[cfg(feature = "algorithms")]
use std::collections::HashSet;
use crate::error::{NopalError, Result};
use crate::query::nql::executor::result::{QueryResult, Row};
use crate::query::nql::parser::ast::{Expression, GroupByClause, Projection, Query};
use crate::query::nql::QueryScope;
use crate::types::{Node, PropertyValue};
#[cfg(feature = "algorithms")]
use crate::graph::Direction;
use crate::graph::Graph;
#[cfg(feature = "algorithms")]
use crate::types::NodeId;

// ─────────────────────────────────────────────────────────────────────────────
// AlgoResults — resultados precomputados de algoritmos de grafos
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(feature = "algorithms")]
#[derive(Default)]
pub struct AlgoResults {
    pub pagerank: Option<HashMap<NodeId, f64>>,
    pub betweenness: Option<HashMap<NodeId, f64>>,
    pub clustering: Option<HashMap<NodeId, f64>>,
    pub degree: Option<HashMap<NodeId, f64>>,
    pub community: Option<HashMap<NodeId, usize>>,
    /// Resultado de leiden() — caché separada de community() (Louvain).
    pub leiden: Option<HashMap<NodeId, usize>>,
    /// constraint() y effective_size(): una pasada sirve a las dos.
    pub structural_holes: Option<HashMap<NodeId, crate::algorithms::HoleScores>>,
}

#[cfg(not(feature = "algorithms"))]
#[derive(Default)]
pub struct AlgoResults {}

/// Pre-compute algorithm caches needed by a query.
///
/// Inspect the projections and HAVING clause to figure out which algorithms
/// to run. Returns an `AlgoResults` with the per-node maps populated.
/// Used by the pattern executor for per-row algorithm lookups in
/// non-aggregated queries (e.g. `find ... degree(e) ... from (e) -> (j)`).
#[cfg(feature = "algorithms")]
pub async fn precompute_for_query(
    graph: &Graph,
    nodes: &[Node],
    query: &Query,
    scope: Option<&QueryScope>,
) -> Result<AlgoResults> {
    precompute_algorithms(graph, nodes, query, scope).await
}

#[cfg(not(feature = "algorithms"))]
pub async fn precompute_for_query(
    _graph: &Graph,
    _nodes: &[Node],
    _query: &Query,
    _scope: Option<&QueryScope>,
) -> Result<AlgoResults> {
    Ok(AlgoResults::default())
}

/// Look up a single node's algorithm value from the cache by function name.
/// Returns `PropertyValue::Null` if the algorithm wasn't pre-computed or the
/// node is missing from the cache.
#[cfg(feature = "algorithms")]
pub fn lookup_algo_value(
    name: &str,
    node_id: &NodeId,
    cache: &AlgoResults,
) -> PropertyValue {
    let lower = name.to_lowercase();
    match lower.as_str() {
        "pagerank" => cache.pagerank.as_ref()
            .and_then(|m| m.get(node_id))
            .map(|v| PropertyValue::Float(*v))
            .unwrap_or(PropertyValue::Null),
        "betweenness" => cache.betweenness.as_ref()
            .and_then(|m| m.get(node_id))
            .map(|v| PropertyValue::Float(*v))
            .unwrap_or(PropertyValue::Null),
        "clustering" => cache.clustering.as_ref()
            .and_then(|m| m.get(node_id))
            .map(|v| PropertyValue::Float(*v))
            .unwrap_or(PropertyValue::Null),
        "degree" => cache.degree.as_ref()
            .and_then(|m| m.get(node_id))
            .map(|v| PropertyValue::Float(*v))
            .unwrap_or(PropertyValue::Null),
        "community" | "community_fast" => cache.community.as_ref()
            .and_then(|m| m.get(node_id))
            .map(|v| PropertyValue::Int(*v as i64))
            .unwrap_or(PropertyValue::Null),
        "leiden" => cache.leiden.as_ref()
            .and_then(|m| m.get(node_id))
            .map(|v| PropertyValue::Int(*v as i64))
            .unwrap_or(PropertyValue::Null),
        "constraint" | "effective_size" => cache.structural_holes.as_ref()
            .and_then(|m| m.get(node_id))
            .map(|s| PropertyValue::Float(hole_measure(&lower, s)))
            .unwrap_or(PropertyValue::Null),
        _ => PropertyValue::Null,
    }
}

#[cfg(not(feature = "algorithms"))]
pub fn lookup_algo_value(
    _name: &str,
    _node_id: &crate::NodeId,
    _cache: &AlgoResults,
) -> PropertyValue {
    PropertyValue::Null
}

// ─────────────────────────────────────────────────────────────────────────────
// QueryContext — contexto combinado para la evaluación de una query
// Une AlgoResults (algoritmos) con índices de embeddings (embeddings-index).
// Siempre presente; campos internos son condicionalmente compilados.
// ─────────────────────────────────────────────────────────────────────────────

struct QueryContext {
    #[cfg_attr(not(feature = "algorithms"), allow(dead_code))]
    algo: AlgoResults,
    #[cfg(feature = "embeddings-index")]
    emb_indices: HashMap<String, crate::graph::SharedHnswIndex>,
}

impl QueryContext {
    fn new(algo: AlgoResults) -> Self {
        Self {
            algo,
            #[cfg(feature = "embeddings-index")]
            emb_indices: HashMap::new(),
        }
    }
}

/// Check if query projections contain TRUE aggregations or per-node algorithms
/// or embedding aggregations — i.e. anything que requiera enrutarse al engine
/// de agregaciones (con pre-cómputo de algoritmos).
///
/// Mantiene el comportamiento histórico de routing. Para distinguir
/// aggregations puras de algorithms, usar `has_real_aggregations` y
/// `has_algorithm_projections` por separado.
pub fn has_aggregations(projections: &[Projection]) -> bool {
    projections.iter().any(|p| match p {
        Projection::Expression { expr, .. } => is_aggregation_or_algorithm_expr(expr),
        _ => false,
    })
}

/// Returns true ONLY for true aggregations (count/sum/avg/min/max).
/// Used to decide if the engine should collapse rows.
pub fn has_real_aggregations(projections: &[Projection]) -> bool {
    projections.iter().any(|p| match p {
        Projection::Expression { expr, .. } => expr.is_aggregation(),
        _ => false,
    })
}

/// Returns true if any projection contains a per-node algorithm function.
pub fn has_algorithm_projections(projections: &[Projection]) -> bool {
    projections.iter().any(|p| match p {
        Projection::Expression { expr, .. } => expr.is_algorithm(),
        _ => false,
    })
}

fn is_aggregation_or_algorithm_expr(expr: &Expression) -> bool {
    if expr.is_path_call() {
        return false;
    }
    match expr {
        Expression::FunctionCall { name, .. } => {
            if matches!(name.as_str(), "count" | "sum" | "avg" | "min" | "max") {
                return true;
            }
            if matches!(name.as_str(), "pagerank" | "betweenness" | "clustering" | "degree" | "community" | "community_fast" | "leiden" | "constraint" | "effective_size" | "shortestPath") {
                return true;
            }
            #[cfg(feature = "embeddings")]
            if matches!(name.as_str(), "embedding_similarity" | "knn_nodes") {
                return true;
            }
            false
        }
        _ => false,
    }
}

/// Execute aggregation query
pub async fn execute_aggregations(
    graph: &Graph,
    nodes: Vec<Node>,
    query: &Query,
    variable: &str,
    scope: Option<&QueryScope>,
) -> Result<QueryResult> {
    let algo_results = precompute_algorithms(graph, &nodes, query, scope).await?;
    #[cfg(feature = "embeddings-index")]
    let mut ctx = QueryContext::new(algo_results);
    #[cfg(not(feature = "embeddings-index"))]
    let ctx = QueryContext::new(algo_results);

    // Precomputar índices HNSW para cualquier función knn_nodes(n, k, "model")
    // detectada en las proyecciones. Un índice por modelo único.
    #[cfg(feature = "embeddings-index")]
    for projection in &query.find.projections {
        if let Projection::Expression { expr, .. } = projection
            && let Expression::FunctionCall { name, args } = expr
            && name == "knn_nodes"
            && args.len() == 3
            && let Expression::Literal(PropertyValue::String(model)) = &args[2]
            && !ctx.emb_indices.contains_key(model)
            && let Ok(idx) = graph.get_or_build_embedding_index(model).await
        {
            ctx.emb_indices.insert(model.clone(), idx);
        }
    }

    // Solo algoritmos por nodo (y propiedades): una fila por nodo, sin
    // agrupar (#336). Hasta 0.10.2 caían en la agregación: `find degree(n)`
    // daba una fila para todo el grafo y `find degree(n) as d, n.nombre`
    // agrupaba por nombre, fundiendo nodos distintos.
    if query.group_by.is_none() && only_per_node_algorithms(&query.find.projections) {
        return execute_per_node_algorithms(graph, nodes, query, variable, &ctx).await;
    }

    // Check if there's a GROUP BY clause
    if let Some(group_by) = &query.group_by {
        execute_grouped_aggregation(graph, nodes, query, variable, group_by, &ctx).await
    } else {
        // SQL-like convenience: if projections mix aggregations with plain
        // property expressions, treat plain expressions as an implicit GROUP BY.
        let implicit_group_exprs: Vec<Expression> = query.find.projections.iter()
            .filter_map(|projection| {
                if let Projection::Expression { expr, .. } = projection
                    && !is_aggregation_or_algorithm_expr(expr)
                    && matches!(expr, Expression::Property { .. }) {
                        return Some(expr.clone());
                }
                None
            })
            .collect();

        if implicit_group_exprs.is_empty() {
            execute_simple_aggregation(graph, nodes, query, variable, &ctx).await
        } else {
            let implicit_group_by = GroupByClause {
                expressions: implicit_group_exprs,
            };
            execute_grouped_aggregation(graph, nodes, query, variable, &implicit_group_by, &ctx).await
        }
    }
}

/// `degree(n)`, `pagerank(n)`… : un valor por nodo.
fn is_per_node_algorithm(expr: &Expression) -> bool {
    matches!(
        expr,
        Expression::FunctionCall { name, .. }
            if matches!(
                name.to_lowercase().as_str(),
                "pagerank" | "betweenness" | "clustering" | "degree" | "community" | "community_fast" | "leiden"
                    | "constraint" | "effective_size"
            )
    )
}

/// Las proyecciones son algoritmos por nodo y propiedades, y nada más.
/// `shortestPath` y las funciones de embeddings no son por nodo: siguen por
/// la agregación.
fn only_per_node_algorithms(projections: &[Projection]) -> bool {
    let mut any_algorithm = false;
    for p in projections {
        match p {
            Projection::Expression { expr: Expression::Property { .. }, .. } => {}
            Projection::Expression { expr, .. } if is_per_node_algorithm(expr) => {
                any_algorithm = true;
            }
            _ => return false,
        }
    }
    any_algorithm
}

/// Una fila por nodo con el valor de cada algoritmo para ese nodo. Lleva
/// `var.id`, como la agregación agrupada: el post-filtro de un `where` con
/// algoritmos busca el nodo por esa clave.
async fn execute_per_node_algorithms(
    graph: &Graph,
    nodes: Vec<Node>,
    query: &Query,
    variable: &str,
    ctx: &QueryContext,
) -> Result<QueryResult> {
    let id_key = format!("{variable}.id");
    let mut columns = vec![id_key.clone()];
    for projection in &query.find.projections {
        let Projection::Expression { expr, alias } = projection else { continue };
        let key = match (alias, expr) {
            (Some(a), _) => a.clone(),
            (None, Expression::Property { variable: v, property }) if property.is_empty() => v.clone(),
            (None, Expression::Property { variable: v, property }) => format!("{v}.{property}"),
            (None, Expression::FunctionCall { name, .. }) => name.clone(),
            (None, _) => continue,
        };
        if !columns.contains(&key) {
            columns.push(key);
        }
    }
    let mut result = QueryResult::new(columns);
    for node in &nodes {
        let mut row = Row::new();
        row.set(id_key.clone(), PropertyValue::String(node.id.to_string()));
        for projection in &query.find.projections {
            let Projection::Expression { expr, alias } = projection else { continue };
            match expr {
                Expression::Property { variable: v, property } => {
                    let key = alias.clone().unwrap_or_else(|| {
                        if property.is_empty() { v.clone() } else { format!("{v}.{property}") }
                    });
                    let value = if v != variable {
                        None
                    } else {
                        crate::query::nql::reserved::node_value(node, property)
                    };
                    if let Some(value) = value {
                        row.set(key, value);
                    }
                }
                _ => {
                    let (key, value) =
                        evaluate_aggregation(graph, expr, std::slice::from_ref(node), variable, alias, ctx).await?;
                    row.set(key, value);
                }
            }
        }
        result.add_row(row);
    }
    Ok(result)
}

/// Execute simple aggregation (no GROUP BY)
async fn execute_simple_aggregation(
    graph: &Graph,
    nodes: Vec<Node>,
    query: &Query,
    variable: &str,
    ctx: &QueryContext,
) -> Result<QueryResult> {
    let mut columns = Vec::new();
    let mut row = Row::new();

    for projection in &query.find.projections {
        if let Projection::Expression { expr, alias } = projection {
            let (key, value) = evaluate_aggregation(graph, expr, &nodes, variable, alias, ctx).await?;
            columns.push(key.clone());
            row.set(key, value);
        }
    }

    let mut result = QueryResult::new(columns);
    result.add_row(row);
    Ok(result)
}

/// Execute grouped aggregation (with GROUP BY)
async fn execute_grouped_aggregation(
    graph: &Graph,
    nodes: Vec<Node>,
    query: &Query,
    variable: &str,
    group_by: &crate::query::nql::parser::ast::GroupByClause,
    ctx: &QueryContext,
) -> Result<QueryResult> {
    // Group nodes by ALL GROUP BY expressions (I2: multi-column support), in
    // the order each group first appears (`group_ops`, #364). Until 0.10.10
    // a `BTreeMap` by the text of the key: `10` came before `9`, the keys
    // came back as text (`"4"` for 4), and a value with `|` split the key.
    for expr in &group_by.expressions {
        check_group_key(expr, variable)?;
    }
    let groups = super::group_ops::group_rows(nodes, &group_by.expressions, &mut |node, e| {
        super::operators::eval_expression(node, e, variable)
    })?;

    // Always inject `var.id` as the first column so that the graph-hint system
    // can detect UUID values without needing a separate fallback query.
    // This column is populated with the UUID of the representative node in each group.
    let node_id_col = format!("{}.id", variable);
    let mut columns = vec![node_id_col.clone()];

    // Add ALL GROUP BY columns (I2), skipping `var.id` if the user already wrote it.
    // Si la proyección declara un alias para esta expresión (e.g. `n.label as etiqueta`),
    // usar el alias como nombre de columna para que el resultado lo exponga correctamente.
    for expr in &group_by.expressions {
        if let Expression::Property { variable: v, property } = expr {
            let raw_col = format!("{}.{}", v, property);
            if raw_col == node_id_col {
                continue;
            }
            let col_name = query.find.projections.iter()
                .find_map(|p| {
                    if let Projection::Expression { expr: pexpr, alias: Some(a) } = p
                        && let Expression::Property { variable: pv, property: pp } = pexpr
                        && pv == v && pp == property
                    {
                        Some(a.clone())
                    } else {
                        None
                    }
                })
                .unwrap_or(raw_col);
            columns.push(col_name);
        }
    }

    // Add aggregation columns
    for projection in &query.find.projections {
        if let Projection::Expression { expr, alias } = projection
            && is_aggregation_or_algorithm_expr(expr)
            && let Expression::FunctionCall { name, .. } = expr {
                let col_name = alias.clone().unwrap_or_else(|| name.clone());
                columns.push(col_name);
        }
    }

    let mut result = QueryResult::new(columns);

    for (group_key, group_nodes) in groups {
        // HAVING por grupo, como en el camino de patrones. Hasta 0.9.3 este
        // camino (consulta de un nodo) no lo evaluaba y devolvía todos los
        // grupos (#299).
        if let Some(having) = &query.having
            && !group_passes_having(graph, &having.condition, &group_nodes, variable, ctx).await?
        {
            continue;
        }
        let mut row = Row::new();

        // Inject the UUID of the representative node for this group so the
        // graph-hint system (row_graph_hints_from_query_result) can focus correctly.
        if let Some(first_node) = group_nodes.first() {
            row.set(node_id_col.clone(), PropertyValue::String(first_node.id.to_string()));
        }

        // The group columns (I2), with their values (#364), named as above
        // (with the alias if there is one).
        for (i, expr) in group_by.expressions.iter().enumerate() {
            if let Expression::Property { variable: v, property } = expr {
                let raw_key = format!("{}.{}", v, property);
                if raw_key == node_id_col {
                    continue;
                }
                let row_key = query.find.projections.iter()
                    .find_map(|p| {
                        if let Projection::Expression { expr: pexpr, alias: Some(a) } = p
                            && let Expression::Property { variable: pv, property: pp } = pexpr
                            && pv == v && pp == property
                        {
                            Some(a.clone())
                        } else {
                            None
                        }
                    })
                    .unwrap_or(raw_key);
                let value = group_key.get(i).cloned().unwrap_or(PropertyValue::Null);
                row.set(row_key, value);
            }
        }

        // Compute aggregations for this group
        for projection in &query.find.projections {
            if let Projection::Expression { expr, alias } = projection
                && is_aggregation_or_algorithm_expr(expr) {
                    let (key, value) = evaluate_aggregation(graph, expr, &group_nodes, variable, alias, ctx).await?;
                    row.set(key, value);
            }
        }

        result.add_row(row);
    }

    Ok(result)
}

/// Si un grupo cumple la condición del HAVING. Las agregaciones y los
/// algoritmos se calculan sobre los nodos del grupo con el mismo
/// `evaluate_aggregation` que las columnas; una propiedad toma el valor del
/// primer nodo (la clave del grupo).
async fn group_passes_having(
    graph: &Graph,
    expr: &Expression,
    nodes: &[Node],
    variable: &str,
    ctx: &QueryContext,
) -> Result<bool> {
    // The aggregates are async; resolve them first, then apply NQL's
    // operators (`value_ops`) over the values (#269).
    let mut leaves: std::collections::HashMap<String, Option<PropertyValue>> = std::collections::HashMap::new();
    collect_having_leaves(graph, expr, nodes, variable, ctx, &mut leaves).await?;
    super::value_ops::condition(expr, &mut |e| match e {
        Expression::Literal(v) => Ok(Some(v.clone())),
        _ => leaves
            .get(&e.to_string())
            .cloned()
            .ok_or_else(|| super::operators::unsupported_here(e)),
    })
}

async fn collect_having_leaves(
    graph: &Graph,
    expr: &Expression,
    nodes: &[Node],
    variable: &str,
    ctx: &QueryContext,
    leaves: &mut std::collections::HashMap<String, Option<PropertyValue>>,
) -> Result<()> {
    match expr {
        Expression::BinaryOp { left, right, .. } => {
            Box::pin(collect_having_leaves(graph, left, nodes, variable, ctx, leaves)).await?;
            Box::pin(collect_having_leaves(graph, right, nodes, variable, ctx, leaves)).await
        }
        Expression::UnaryOp { expr: inner, .. } => {
            Box::pin(collect_having_leaves(graph, inner, nodes, variable, ctx, leaves)).await
        }
        Expression::FunctionCall { .. } | Expression::Property { .. } => {
            let value = having_scalar(graph, expr, nodes, variable, ctx).await?;
            leaves.insert(expr.to_string(), value);
            Ok(())
        }
        _ => Ok(()),
    }
}

async fn having_scalar(
    graph: &Graph,
    expr: &Expression,
    nodes: &[Node],
    variable: &str,
    ctx: &QueryContext,
) -> Result<Option<PropertyValue>> {
    Ok(match expr {
        Expression::Literal(v) => Some(v.clone()),
        Expression::FunctionCall { .. } => {
            Some(evaluate_aggregation(graph, expr, nodes, variable, &None, ctx).await?.1)
        }
        Expression::Property { variable: v, property } if v == variable => {
            nodes.first().and_then(|n| crate::query::nql::reserved::node_value(n, property))
        }
        _ => None,
    })
}

/// A key of `group by` in the node path: a property of `variable` (also
/// `id` and `label`).
fn check_group_key(expr: &Expression, variable: &str) -> Result<()> {
    match expr {
        Expression::Property { variable: var, .. } if var == variable => Ok(()),
        Expression::Property { variable: var, .. } => {
            Err(NopalError::QueryExecutionError(format!("Unknown variable in GROUP BY: {var}")))
        }
        _ => Err(NopalError::QueryExecutionError("GROUP BY only supports property expressions".into())),
    }
}

/// The argument of an aggregate in the node path reads only `variable`.
fn check_aggregate_arg(expr: &Expression, variable: &str) -> Result<()> {
    match expr {
        Expression::Property { variable: var, .. } if var != variable => {
            Err(NopalError::QueryExecutionError(format!("Unknown variable: {var}")))
        }
        Expression::BinaryOp { left, right, .. } => {
            check_aggregate_arg(left, variable)?;
            check_aggregate_arg(right, variable)
        }
        Expression::UnaryOp { expr, .. } => check_aggregate_arg(expr, variable),
        Expression::FunctionCall { name, args } if name == "distinct" => {
            args.iter().try_for_each(|a| check_aggregate_arg(a, variable))
        }
        _ => Ok(()),
    }
}

/// Evaluate aggregation expression
#[allow(unused_variables)]
async fn evaluate_aggregation(
    graph: &Graph,
    expr: &Expression,
    nodes: &[Node],
    variable: &str,
    alias: &Option<String>,
    ctx: &QueryContext,
) -> Result<(String, PropertyValue)> {
    match expr {
        Expression::FunctionCall { name, args } => {
            let result_key = alias.clone().unwrap_or_else(|| name.clone());

            match name.as_str() {
                "count" if args.is_empty() || matches!(args.first(), Some(Expression::Wildcard)) => {
                    Ok((result_key, PropertyValue::Int(nodes.len() as i64)))
                }
                // `avg(degree(n))`: el promedio que hasta 0.10.2 daba
                // `find degree(n)` sin agrupar, ahora pedido de forma
                // explícita (#336).
                "sum" | "avg" | "min" | "max" if args.first().is_some_and(is_per_node_algorithm) => {
                    if let Some(Expression::FunctionCall { name: inner, .. }) = args.first()
                        && matches!(inner.to_lowercase().as_str(), "community" | "community_fast" | "leiden")
                    {
                        return Err(NopalError::QueryExecutionError(format!(
                            "{name}({inner}(...)) is not supported: a community id is a label, not a quantity"
                        )));
                    }
                    let mut values = Vec::with_capacity(nodes.len());
                    for node in nodes {
                        let (_, v) = Box::pin(evaluate_aggregation(
                            graph, &args[0], std::slice::from_ref(node), variable, &None, ctx,
                        ))
                        .await?;
                        match v {
                            PropertyValue::Float(f) => values.push(f),
                            PropertyValue::Int(i) => values.push(i as f64),
                            _ => {}
                        }
                    }
                    let value = match (name.as_str(), values.is_empty()) {
                        ("sum", _) => PropertyValue::Float(values.iter().sum()),
                        (_, true) => PropertyValue::Null,
                        ("avg", false) => PropertyValue::Float(values.iter().sum::<f64>() / values.len() as f64),
                        ("min", false) => PropertyValue::Float(values.iter().copied().fold(f64::INFINITY, f64::min)),
                        _ => PropertyValue::Float(values.iter().copied().fold(f64::NEG_INFINITY, f64::max)),
                    };
                    Ok((result_key, value))
                }
                // SQL's aggregates, shared with the pattern paths (#364).
                // Until 0.10.10 `count(x)` counted every node, `avg(x)`
                // divided by every node, `min`/`max` failed with no values
                // and the argument could only be a property.
                "count" | "sum" | "avg" | "min" | "max" => {
                    if let Some(arg) = args.first() {
                        check_aggregate_arg(arg, variable)?;
                    }
                    let value = super::group_ops::sql_aggregate(name, args, nodes, &mut |node, e| {
                        super::operators::eval_expression(node, e, variable)
                    })?
                    .unwrap_or(PropertyValue::Null);
                    Ok((result_key, value))
                }
                #[cfg(feature = "algorithms")]
                "pagerank" => {
                    let ranks = ctx.algo.pagerank.as_ref().ok_or_else(|| NopalError::QueryExecutionError("pagerank algorithm not precomputed".into()))?;
                    Ok((result_key, PropertyValue::Float(average_algo_scores(nodes, ranks))))
                }
                #[cfg(feature = "algorithms")]
                "betweenness" => {
                    let scores = ctx.algo.betweenness.as_ref().ok_or_else(|| NopalError::QueryExecutionError("betweenness algorithm not precomputed".into()))?;
                    Ok((result_key, PropertyValue::Float(average_algo_scores(nodes, scores))))
                }
                #[cfg(feature = "algorithms")]
                "clustering" => {
                    let coeffs = ctx.algo.clustering.as_ref().ok_or_else(|| NopalError::QueryExecutionError("clustering algorithm not precomputed".into()))?;
                    Ok((result_key, PropertyValue::Float(average_algo_scores(nodes, coeffs))))
                }
                #[cfg(feature = "algorithms")]
                "degree" => {
                    let degrees = ctx.algo.degree.as_ref().ok_or_else(|| NopalError::QueryExecutionError("degree algorithm not precomputed".into()))?;
                    Ok((result_key, PropertyValue::Float(average_algo_scores(nodes, degrees))))
                }
                #[cfg(feature = "algorithms")]
                "community" | "community_fast" => {
                    let communities = ctx.algo.community.as_ref().ok_or_else(|| NopalError::QueryExecutionError("community algorithm not precomputed".into()))?;
                    Ok((result_key, community_value(nodes, communities)))
                }
                #[cfg(feature = "algorithms")]
                // leiden(n) — Constant Potts Model community detection (Traag et al. 2019).
                // Retorna el ID de comunidad Leiden como Float.
                // Usa caché separada de community() para que ambos puedan coexistir en la misma query.
                "leiden" => {
                    let communities = ctx.algo.leiden.as_ref().ok_or_else(|| NopalError::QueryExecutionError(
                        "leiden algorithm not precomputed — asegúrate de tener feature `algorithms`".into()
                    ))?;
                    Ok((result_key, community_value(nodes, communities)))
                }
                #[cfg(feature = "algorithms")]
                "constraint" | "effective_size" => {
                    let scores = ctx.algo.structural_holes.as_ref().ok_or_else(|| {
                        NopalError::QueryExecutionError(format!("{name} algorithm not precomputed"))
                    })?;
                    Ok((result_key, hole_value(name, nodes, scores)))
                }
                #[cfg(feature = "algorithms")]
                "shortestPath" => {
                    execute_shortest_path(graph, args, &result_key).await
                }
                #[cfg(not(feature = "algorithms"))]
                "pagerank" | "betweenness" | "clustering" | "degree" | "community" | "community_fast" | "leiden"
                | "constraint" | "effective_size" | "shortestPath" => {
                    Err(NopalError::QueryExecutionError(
                        format!("{}() requires feature `algorithms` (enable `--features core` or `--features algorithms`)", name)
                    ))
                }

                // ── Embedding functions ────────────────────────────────────
                //
                // embedding_similarity(n, "ref-uuid", "model")
                //   Retorna la similitud coseno promedio entre todos los nodos
                //   del grupo y el nodo de referencia. Para grupos de un nodo
                //   (implicit GROUP BY) equivale a la similitud individual.
                //
                // knn_nodes(n, k, "model")
                //   Retorna los k vecinos más cercanos al primer nodo del
                //   grupo como JSON array de UUIDs. Usa el EmbeddingIndex
                //   HNSW precomputado en QueryContext.
                #[cfg(feature = "embeddings")]
                "embedding_similarity" => {
                    execute_embedding_similarity(graph, args, nodes, &result_key).await
                }
                #[cfg(feature = "embeddings-index")]
                "knn_nodes" => {
                    execute_knn_nodes(graph, args, nodes, &result_key, ctx).await
                }

                _ => Err(NopalError::QueryExecutionError(
                    format!("Unknown aggregation function: {}", name)
                ))
            }
        }
        _ => Err(NopalError::QueryExecutionError(
            "Not an aggregation expression".into()
        ))
    }
}

#[cfg(feature = "algorithms")]
async fn precompute_algorithms(
    graph: &Graph,
    nodes: &[Node],
    query: &Query,
    scope: Option<&QueryScope>,
) -> Result<AlgoResults> {
    let mut results = AlgoResults::default();
    let needed = algorithm_names(query);
    if needed.is_empty() {
        return Ok(results);
    }

    use crate::graph::view::Subgraph;
    use crate::query::nql::scope::ScopedView;
    let subgraph = Subgraph::from_nodes(graph, nodes);

    // Con universo (#494 fase 2) cada algoritmo corre sobre la vista del
    // universo, nunca sobre el grafo entero; las cachés de comunidades, que
    // son del grafo entero, no se leen ni se escriben.
    for name in &needed {
        match (name.as_str(), scope) {
            ("pagerank", _) if results.pagerank.is_none() => {
                use crate::algorithms::pagerank::{PageRank, PageRankConfig};
                let pr = PageRank::new(PageRankConfig { damping: 0.85, max_iterations: 100, tolerance: 1e-6, parallel: false });
                results.pagerank = Some(match scope {
                    Some(s) => pr.compute(&ScopedView::new(graph, s)).await?,
                    None => pr.compute(graph).await?,
                });
            }
            ("betweenness", _) if results.betweenness.is_none() => {
                use crate::algorithms::betweenness::{BetweennessCentrality, BetweennessConfig};
                let bc = BetweennessCentrality::new(BetweennessConfig { normalize: true, parallel: false });
                results.betweenness = Some(match scope {
                    Some(s) => bc.compute(&ScopedView::new(graph, s).only(nodes)).await?,
                    None => bc.compute(&subgraph).await?,
                });
            }
            ("clustering", _) if results.clustering.is_none() => {
                use crate::algorithms::clustering::{ClusteringCoefficient, ClusteringConfig};
                let cc = ClusteringCoefficient::new(ClusteringConfig { weighted: false });
                results.clustering = Some(match scope {
                    Some(s) => cc.compute(&ScopedView::new(graph, s).only(nodes)).await?,
                    None => cc.compute(&subgraph).await?,
                });
            }
            ("degree", _) if results.degree.is_none() => {
                use crate::algorithms::degree::{DegreeCentrality, DegreeConfig, DegreeType};
                let dc = DegreeCentrality::new(DegreeConfig { degree_type: DegreeType::Total, normalize: false });
                results.degree = Some(match scope {
                    Some(s) => dc.compute(&ScopedView::new(graph, s)).await?,
                    None => dc.compute(graph).await?,
                });
            }
            ("community", Some(s)) if results.community.is_none() => {
                use crate::algorithms::community::LouvainCommunity;
                results.community = Some(LouvainCommunity::with_defaults().detect(&ScopedView::new(graph, s)).await?);
            }
            ("community", None) if results.community.is_none() => {
                results.community = Some(get_or_compute_community_exact(graph).await?);
            }
            ("community_fast", _) if results.community.is_none() => {
                results.community = Some(compute_community_fast_map(graph, nodes, scope).await?);
            }
            ("leiden", _) if results.leiden.is_none() => {
                // El validador ya exigió una sola configuración por consulta.
                let config = leiden_config_of_query(query)?.unwrap_or_default();
                results.leiden = Some(match scope {
                    Some(s) => {
                        use crate::algorithms::community::LeidenCommunity;
                        LeidenCommunity::new(config).detect(&ScopedView::new(graph, s)).await?
                    }
                    None => get_or_compute_leiden(graph, &config).await?,
                });
            }
            // Sobre el grafo entero (o el alcance de sus opciones), no sobre
            // los nodos de la consulta: la medida de un nodo depende de
            // todos sus contactos. Con universo, sobre el universo.
            ("constraint" | "effective_size", _) if results.structural_holes.is_none() => {
                use crate::algorithms::StructuralHoles;
                let config = structural_holes_config_of_query(query)?.unwrap_or_default();
                let holes = StructuralHoles::new(config);
                results.structural_holes = Some(match scope {
                    Some(s) => holes.compute(&ScopedView::new(graph, s)).await?,
                    None => holes.compute(graph).await?,
                });
            }
            _ => {}
        }
    }
    Ok(results)
}

/// Every algorithm function name referenced anywhere in the query:
/// projections, WHERE, HAVING. Bug #67: previously only the projections were
/// inspected, so `where degree(e) > 3` had no pre-computed cache and
/// post-filtering returned 0 rows.
#[cfg(feature = "algorithms")]
fn algorithm_names(query: &Query) -> std::collections::HashSet<String> {
    let mut needed = std::collections::HashSet::new();
    for projection in &query.find.projections {
        if let Projection::Expression { expr, .. } = projection {
            collect_algorithm_names(expr, &mut needed);
        }
    }
    if let Some(filter) = &query.filter {
        collect_algorithm_names(&filter.condition, &mut needed);
    }
    if let Some(having) = &query.having {
        collect_algorithm_names(&having.condition, &mut needed);
    }
    needed
}

/// Whether [`precompute_for_query`] has anything to compute for `query`.
/// Without an algorithm it reads no node, so a caller need not read the
/// graph to pass it its nodes (#553).
#[cfg(feature = "algorithms")]
pub fn query_names_algorithms(query: &Query) -> bool {
    !algorithm_names(query).is_empty()
}

#[cfg(not(feature = "algorithms"))]
pub fn query_names_algorithms(_query: &Query) -> bool {
    false
}

#[cfg(feature = "algorithms")]
fn collect_algorithm_names(expr: &Expression, out: &mut std::collections::HashSet<String>) {
    match expr {
        Expression::FunctionCall { name, args } => {
            let lower = name.to_lowercase();
            if matches!(lower.as_str(),
                "pagerank" | "betweenness" | "clustering" | "degree"
                | "community" | "community_fast" | "leiden" | "constraint" | "effective_size")
            {
                out.insert(lower);
            }
            for a in args {
                collect_algorithm_names(a, out);
            }
        }
        Expression::BinaryOp { left, right, .. } => {
            collect_algorithm_names(left, out);
            collect_algorithm_names(right, out);
        }
        Expression::UnaryOp { expr, .. } => collect_algorithm_names(expr, out),
        _ => {}
    }
}

#[cfg(not(feature = "algorithms"))]
async fn precompute_algorithms(
    _graph: &Graph,
    _nodes: &[Node],
    _query: &Query,
    _scope: Option<&QueryScope>,
) -> Result<AlgoResults> {
    Ok(AlgoResults::default())
}

#[cfg(feature = "algorithms")]
fn average_algo_scores(nodes: &[Node], scores: &HashMap<NodeId, f64>) -> f64 {
    if nodes.is_empty() { return 0.0; }
    let sum: f64 = nodes.iter().filter_map(|n| scores.get(&n.id).copied()).sum();
    sum / nodes.len() as f64
}

/// Comunidad de un grupo de nodos: el promedio de sus ids de comunidad (un
/// grupo de un nodo da su comunidad), o `null` si ninguno está en la
/// partición. Con `leiden(n, labels = …)` un nodo fuera del alcance no tiene
/// comunidad (#190); antes el promedio vacío daba 0.0 y el nodo parecía estar
/// en la comunidad 0.
/// `constraint` o `effective_size` de unas medidas.
#[cfg(feature = "algorithms")]
fn hole_measure(name: &str, s: &crate::algorithms::HoleScores) -> f64 {
    if name.eq_ignore_ascii_case("constraint") { s.constraint } else { s.effective_size }
}

/// Medida de huecos estructurales de un grupo: el promedio sobre los nodos
/// que la tienen, o `null` si ninguno. Un nodo sin contactos no tiene valor;
/// contarlo como 0 lo haría pasar por el nodo menos restringido.
#[cfg(feature = "algorithms")]
fn hole_value(name: &str, nodes: &[Node], scores: &HashMap<NodeId, crate::algorithms::HoleScores>) -> PropertyValue {
    let values: Vec<f64> = nodes.iter().filter_map(|n| scores.get(&n.id)).map(|s| hole_measure(name, s)).collect();
    if values.is_empty() {
        PropertyValue::Null
    } else {
        PropertyValue::Float(values.iter().sum::<f64>() / values.len() as f64)
    }
}

#[cfg(feature = "algorithms")]
fn community_value(nodes: &[Node], scores: &HashMap<NodeId, usize>) -> PropertyValue {
    if nodes.iter().any(|n| scores.contains_key(&n.id)) {
        PropertyValue::Float(average_algo_scores_usize(nodes, scores))
    } else {
        PropertyValue::Null
    }
}

#[cfg(feature = "algorithms")]
fn average_algo_scores_usize(nodes: &[Node], scores: &HashMap<NodeId, usize>) -> f64 {
    if nodes.is_empty() { return 0.0; }
    let sum: f64 = nodes.iter().filter_map(|n| scores.get(&n.id).map(|&v| v as f64)).sum();
    sum / nodes.len() as f64
}

#[cfg(feature = "algorithms")]
/// Get exact Louvain partition from cache if topology is unchanged; otherwise compute and store.
async fn get_or_compute_community_exact(graph: &Graph) -> Result<HashMap<uuid::Uuid, usize>> {
    use crate::algorithms::community::LouvainCommunity;

    let current_topology = graph.topology_version();
    if let Some((cached_topology, assignments)) = graph.get_cached_community_partition_exact().await
        && cached_topology == current_topology {
            return Ok(assignments);
    }

    let lc = LouvainCommunity::with_defaults();
    let assignments = lc.detect(graph).await?;
    graph
        .set_cached_community_partition_exact(current_topology, assignments.clone())
        .await;
    Ok(assignments)
}

#[cfg(feature = "algorithms")]
/// Obtiene la partición Leiden desde caché si la topología Y la configuración
/// no cambiaron; si no, recomputa y guarda.
///
/// La caché es independiente de la de Louvain (`get_or_compute_community_exact`):
/// leiden() y community() pueden coexistir en la misma query. La clave
/// incluye la configuración (`LeidenConfig::cache_key`, #190): dos consultas
/// seguidas con opciones distintas no se devuelven la partición de la otra.
pub(crate) async fn get_or_compute_leiden(
    graph: &Graph,
    config: &crate::algorithms::community::LeidenConfig,
) -> Result<HashMap<uuid::Uuid, usize>> {
    use crate::algorithms::community::LeidenCommunity;

    let current_topology = graph.topology_version();
    let key = config.cache_key();
    if let Some((cached_topology, cached_key, assignments)) = graph.get_cached_leiden_partition().await
        && cached_topology == current_topology
        && cached_key == key
    {
        return Ok(assignments);
    }

    let leiden = LeidenCommunity::new(config.clone());
    let assignments = leiden.detect(graph).await?;
    graph.set_cached_leiden_partition(current_topology, key, assignments.clone()).await;
    Ok(assignments)
}

/// `LeidenConfig` a partir de los argumentos de `leiden(n, …)` (#190).
///
/// Opciones con nombre: `labels = ["…"]` y `edge_types = ["…"]` (listas de
/// cadenas no vacías), `weight = "propiedad"` y `gamma = número > 0`. La
/// misma función la usa el validador, así que lo que valida es exactamente
/// lo que corre.
#[cfg(feature = "algorithms")]
pub(crate) fn leiden_config_from_args(args: &[Expression]) -> Result<crate::algorithms::community::LeidenConfig> {
    use crate::algorithms::community::LeidenConfig;
    use crate::error::NopalError;
    let bad = |m: String| NopalError::SemanticError(format!("leiden: {m}"));
    let strings = |name: &str, v: &PropertyValue| -> Result<Vec<String>> {
        match v {
            PropertyValue::List(items) if !items.is_empty() => items
                .iter()
                .map(|i| match i {
                    PropertyValue::String(s) if !s.is_empty() => Ok(s.clone()),
                    _ => Err(bad(format!("option `{name}` must be a non-empty list of non-empty strings"))),
                })
                .collect(),
            _ => Err(bad(format!("option `{name}` must be a non-empty list of non-empty strings"))),
        }
    };
    let mut config = LeidenConfig::default();
    let positional = args.iter().filter(|a| !matches!(a, Expression::NamedArg { .. })).count();
    if positional != 1 {
        return Err(bad(format!(
            "takes exactly one positional argument, the node variable (e.g. leiden(n)); got {positional}"
        )));
    }
    for arg in args {
        let Expression::NamedArg { name, value } = arg else { continue };
        let Expression::Literal(v) = value.as_ref() else {
            return Err(bad(format!("option `{name}` must be a literal")));
        };
        match name.as_str() {
            "labels" => config.labels = Some(strings(name, v)?),
            "edge_types" => config.edge_types = Some(strings(name, v)?),
            "weight" => match v {
                PropertyValue::String(s) if !s.is_empty() => config.weight_property = Some(s.clone()),
                _ => return Err(bad("option `weight` must be a non-empty string (the edge property)".into())),
            },
            "gamma" => match v.as_number() {
                Some(g) if g.is_finite() && g > 0.0 => config.gamma = g,
                _ => return Err(bad("option `gamma` must be a number > 0".into())),
            },
            other => {
                return Err(bad(format!(
                    "unknown option `{other}`; valid options are labels, edge_types, weight, gamma"
                )))
            }
        }
    }
    Ok(config)
}

/// Los argumentos de cada llamada a una función de `names` en la consulta:
/// proyecciones, `where`, `having` y `order by`.
#[cfg(feature = "algorithms")]
fn calls_in_query<'q>(query: &'q Query, names: &[&str]) -> Vec<(&'q str, &'q [Expression])> {
    fn walk<'e>(e: &'e Expression, names: &[&str], out: &mut Vec<(&'e str, &'e [Expression])>) {
        match e {
            Expression::FunctionCall { name, args } => {
                if names.iter().any(|n| name.eq_ignore_ascii_case(n)) {
                    out.push((name.as_str(), args));
                }
                for a in args {
                    walk(a, names, out);
                }
            }
            Expression::BinaryOp { left, right, .. } => {
                walk(left, names, out);
                walk(right, names, out);
            }
            Expression::UnaryOp { expr, .. } => walk(expr, names, out),
            _ => {}
        }
    }
    let mut calls = Vec::new();
    for p in &query.find.projections {
        if let Projection::Expression { expr, .. } = p {
            walk(expr, names, &mut calls);
        }
    }
    if let Some(f) = &query.filter {
        walk(&f.condition, names, &mut calls);
    }
    if let Some(h) = &query.having {
        walk(&h.condition, names, &mut calls);
    }
    if let Some(o) = &query.order_by {
        for item in &o.items {
            walk(&item.expression, names, &mut calls);
        }
    }
    calls
}

/// `StructuralHolesConfig` a partir de los argumentos de `constraint(n, …)`
/// o `effective_size(n, …)`: `labels = ["…"]`, `edge_types = ["…"]` y
/// `weight = "propiedad"`, como en `leiden`. La usa también el validador.
#[cfg(feature = "algorithms")]
pub(crate) fn structural_holes_config_from_args(
    name: &str,
    args: &[Expression],
) -> Result<crate::algorithms::StructuralHolesConfig> {
    use crate::error::NopalError;
    let bad = |m: String| NopalError::SemanticError(format!("{name}: {m}"));
    let strings = |opt: &str, v: &PropertyValue| -> Result<Vec<String>> {
        match v {
            PropertyValue::List(items) if !items.is_empty() => items
                .iter()
                .map(|i| match i {
                    PropertyValue::String(s) if !s.is_empty() => Ok(s.clone()),
                    _ => Err(bad(format!("option `{opt}` must be a non-empty list of non-empty strings"))),
                })
                .collect(),
            _ => Err(bad(format!("option `{opt}` must be a non-empty list of non-empty strings"))),
        }
    };
    let sorted = |mut v: Vec<String>| {
        v.sort();
        v.dedup();
        v
    };
    let mut config = crate::algorithms::StructuralHolesConfig::default();
    let positional = args.iter().filter(|a| !matches!(a, Expression::NamedArg { .. })).count();
    if positional != 1 {
        return Err(bad(format!(
            "takes exactly one positional argument, the node variable (e.g. {name}(n)); got {positional}"
        )));
    }
    for arg in args {
        let Expression::NamedArg { name: opt, value } = arg else { continue };
        let Expression::Literal(v) = value.as_ref() else {
            return Err(bad(format!("option `{opt}` must be a literal")));
        };
        match opt.as_str() {
            // Ordenadas: el orden en que se escribieron no cambia el alcance,
            // ni hace distintas dos llamadas de la misma consulta.
            "labels" => config.labels = Some(sorted(strings(opt, v)?)),
            "edge_types" => config.edge_types = Some(sorted(strings(opt, v)?)),
            "weight" => match v {
                PropertyValue::String(s) if !s.is_empty() => config.weight_property = Some(s.clone()),
                _ => return Err(bad("option `weight` must be a non-empty string (the edge property)".into())),
            },
            other => {
                return Err(bad(format!("unknown option `{other}`; valid options are labels, edge_types, weight")));
            }
        }
    }
    Ok(config)
}

/// La configuración de `constraint(...)` y `effective_size(...)` en la
/// consulta, o `None` si no las usa. Las dos comparten una pasada, así que
/// todas sus llamadas deben llevar las mismas opciones.
#[cfg(feature = "algorithms")]
pub(crate) fn structural_holes_config_of_query(
    query: &Query,
) -> Result<Option<crate::algorithms::StructuralHolesConfig>> {
    let mut config: Option<crate::algorithms::StructuralHolesConfig> = None;
    for (name, args) in calls_in_query(query, &["constraint", "effective_size"]) {
        let c = structural_holes_config_from_args(name, args)?;
        match &config {
            None => config = Some(c),
            Some(prev) if *prev == c => {}
            Some(_) => {
                return Err(crate::error::NopalError::SemanticError(
                    "constraint and effective_size: every call in one query must use the same options".into(),
                ))
            }
        }
    }
    Ok(config)
}

/// La configuración de `leiden(...)` de la consulta, o `None` si no lo usa.
/// Error si aparece con configuraciones distintas: el resultado por fila se
/// resuelve con una sola partición por consulta.
#[cfg(feature = "algorithms")]
pub(crate) fn leiden_config_of_query(query: &Query) -> Result<Option<crate::algorithms::community::LeidenConfig>> {
    fn walk<'e>(e: &'e Expression, out: &mut Vec<&'e [Expression]>) {
        match e {
            Expression::FunctionCall { name, args } => {
                if name.eq_ignore_ascii_case("leiden") {
                    out.push(args);
                }
                for a in args {
                    walk(a, out);
                }
            }
            Expression::BinaryOp { left, right, .. } => {
                walk(left, out);
                walk(right, out);
            }
            Expression::UnaryOp { expr, .. } => walk(expr, out),
            _ => {}
        }
    }
    let mut calls = Vec::new();
    for p in &query.find.projections {
        if let Projection::Expression { expr, .. } = p {
            walk(expr, &mut calls);
        }
    }
    if let Some(f) = &query.filter {
        walk(&f.condition, &mut calls);
    }
    if let Some(h) = &query.having {
        walk(&h.condition, &mut calls);
    }
    if let Some(o) = &query.order_by {
        for item in &o.items {
            walk(&item.expression, &mut calls);
        }
    }
    let mut config: Option<crate::algorithms::community::LeidenConfig> = None;
    for args in calls {
        let c = leiden_config_from_args(args)?;
        match &config {
            None => config = Some(c),
            Some(prev) if prev.cache_key() == c.cache_key() => {}
            Some(_) => {
                return Err(crate::error::NopalError::SemanticError(
                    "leiden: every leiden(...) call in one query must use the same options".into(),
                ))
            }
        }
    }
    Ok(config)
}

#[cfg(feature = "algorithms")]
/// Approximate community labels via local induced-subgraph label propagation (few iterations).
///
/// Returns per-node community assignments as a map. Used by `community_fast()` in NQL.
/// This avoids global Louvain computation and is intended for low-latency exploration.
async fn compute_community_fast_map(
    graph: &Graph,
    nodes: &[Node],
    scope: Option<&QueryScope>,
) -> Result<HashMap<NodeId, usize>> {
    if nodes.is_empty() {
        return Ok(HashMap::new());
    }

    let selected_ids: HashSet<uuid::Uuid> = nodes.iter().map(|n| n.id).collect();
    let mut adjacency: HashMap<uuid::Uuid, Vec<uuid::Uuid>> = HashMap::new();

    for node in nodes {
        // Con universo, solo los vecinos por aristas que lo pasan (#494).
        let neighbors = match scope {
            Some(s) => {
                let mut edges = graph.get_outgoing_edges(node.id).await?;
                edges.extend(graph.get_incoming_edges(node.id).await?);
                edges
                    .into_iter()
                    .filter(|e| s.admits_edge(e))
                    .map(|e| if e.source == node.id { e.target } else { e.source })
                    .collect()
            }
            None => graph.neighbors(node.id, Direction::Both).await?,
        };
        let mut local = neighbors
            .into_iter()
            .filter(|nid| selected_ids.contains(nid))
            .collect::<Vec<_>>();
        local.sort_unstable();
        local.dedup();
        adjacency.insert(node.id, local);
    }

    let mut labels: HashMap<uuid::Uuid, usize> = HashMap::new();
    for (idx, node) in nodes.iter().enumerate() {
        labels.insert(node.id, idx);
    }

    // Small fixed number of iterations keeps runtime predictable.
    for _ in 0..3 {
        let mut changed = false;
        let mut next_labels = labels.clone();

        for node in nodes {
            let neighbors = adjacency
                .get(&node.id)
                .map(|n| n.as_slice())
                .unwrap_or(&[]);
            if neighbors.is_empty() {
                continue;
            }

            let mut counts: HashMap<usize, usize> = HashMap::new();
            for neighbor in neighbors {
                if let Some(label) = labels.get(neighbor) {
                    *counts.entry(*label).or_insert(0) += 1;
                }
            }
            if counts.is_empty() {
                continue;
            }

            let best_label = counts
                .into_iter()
                .max_by_key(|(label, count)| (*count, Reverse(*label)))
                .map(|(label, _)| label)
                .unwrap_or_else(|| labels[&node.id]);

            if best_label != labels[&node.id] {
                changed = true;
                next_labels.insert(node.id, best_label);
            }
        }

        labels = next_labels;
        if !changed {
            break;
        }
    }

    // Densify label IDs to stable 0..N ordering for predictable averages.
    let mut compact_map: HashMap<usize, usize> = HashMap::new();
    let mut next_compact = 0usize;
    for node in nodes {
        let label = labels[&node.id];
        compact_map.entry(label).or_insert_with(|| {
            let current = next_compact;
            next_compact += 1;
            current
        });
    }

    let result: HashMap<NodeId, usize> = nodes
        .iter()
        .map(|n| (n.id, compact_map[&labels[&n.id]]))
        .collect();

    Ok(result)
}

#[cfg(feature = "algorithms")]
/// Execute Shortest Path algorithm.
///
/// Expects exactly two String-literal arguments that are node UUID strings:
///   `shortestPath("uuid-of-source", "uuid-of-target")`
///
/// Returns the path distance as Float, or -1.0 when no path exists.
async fn execute_shortest_path(
    graph: &Graph,
    args: &[Expression],
    result_key: &str,
) -> Result<(String, PropertyValue)> {
    use crate::algorithms::shortest_path::{ShortestPath, ShortestPathConfig};
    use uuid::Uuid;

    if args.len() != 2 {
        return Err(NopalError::QueryExecutionError(
            "shortestPath() requires exactly two arguments (source_id, target_id)".into(),
        ));
    }

    // Extract source UUID string from arg 0
    let source_str = match &args[0] {
        Expression::Literal(PropertyValue::String(s)) => s.clone(),
        _ => return Err(NopalError::QueryExecutionError(
            "shortestPath() arguments must be string literals (node UUIDs)".into(),
        )),
    };

    // Extract target UUID string from arg 1
    let target_str = match &args[1] {
        Expression::Literal(PropertyValue::String(s)) => s.clone(),
        _ => return Err(NopalError::QueryExecutionError(
            "shortestPath() arguments must be string literals (node UUIDs)".into(),
        )),
    };

    let source = Uuid::parse_str(&source_str).map_err(|_| {
        NopalError::QueryExecutionError(format!("Invalid node UUID for source: {}", source_str))
    })?;
    let target = Uuid::parse_str(&target_str).map_err(|_| {
        NopalError::QueryExecutionError(format!("Invalid node UUID for target: {}", target_str))
    })?;

    let sp = ShortestPath::new(ShortestPathConfig::default());
    let result = sp.find_path(graph, source, target).await?;

    let distance = match result {
        Some(path_result) => path_result.distance,
        None => -1.0, // No path found
    };

    Ok((result_key.to_string(), PropertyValue::Float(distance)))
}

// ─────────────────────────────────────────────────────────────────────────────
// Embedding NQL functions
// ─────────────────────────────────────────────────────────────────────────────

/// `embedding_similarity(n, "ref-uuid", "model")`
///
/// Retorna la similitud coseno promedio entre los embeddings de todos los nodos
/// del grupo y el embedding del nodo de referencia.
/// Nodos sin embedding son ignorados. Si ningún nodo tiene embedding, retorna 0.0.
#[cfg(feature = "embeddings")]
async fn execute_embedding_similarity(
    graph: &Graph,
    args: &[Expression],
    nodes: &[Node],
    result_key: &str,
) -> Result<(String, PropertyValue)> {
    if args.len() != 3 {
        return Err(NopalError::QueryExecutionError(
            "embedding_similarity(n, \"ref-uuid\", \"model\") requires 3 arguments".into(),
        ));
    }
    let ref_uuid_str = match &args[1] {
        Expression::Literal(PropertyValue::String(s)) => s.clone(),
        _ => return Err(NopalError::QueryExecutionError(
            "embedding_similarity: second argument must be a UUID string".into(),
        )),
    };
    let model = match &args[2] {
        Expression::Literal(PropertyValue::String(s)) => s.clone(),
        _ => return Err(NopalError::QueryExecutionError(
            "embedding_similarity: third argument must be a model name string".into(),
        )),
    };

    let ref_id = uuid::Uuid::parse_str(&ref_uuid_str).map_err(|_| {
        NopalError::QueryExecutionError(format!(
            "embedding_similarity: invalid UUID '{}'", ref_uuid_str
        ))
    })?;

    // Cargar el embedding de referencia una sola vez
    let ref_emb = graph.get_node_embedding(ref_id, &model).await
        .map_err(|_| NopalError::QueryExecutionError(format!(
            "embedding_similarity: no embedding found for reference node '{}' model '{}'",
            ref_uuid_str, model
        )))?;

    // Calcular similitud promedio sobre los nodos del grupo
    let mut total = 0.0_f64;
    let mut count = 0_usize;
    for node in nodes {
        if let Ok(emb) = graph.get_node_embedding(node.id, &model).await {
            total += emb.cosine_similarity(&ref_emb) as f64;
            count += 1;
        }
    }

    let avg = if count > 0 { total / count as f64 } else { 0.0 };
    Ok((result_key.to_string(), PropertyValue::Float(avg)))
}

/// `knn_nodes(n, k, "model")`
///
/// Retorna los k nodos más cercanos al primer nodo del grupo (o al único nodo
/// si no hay GROUP BY) en el espacio de embeddings del modelo dado.
///
/// Usa el `HnswIndex` HNSW precomputado en `QueryContext`.
/// Devuelve los UUIDs como JSON array en un `PropertyValue::String`.
/// Si el nodo no tiene embedding, retorna un array vacío `"[]"`.
#[cfg(feature = "embeddings-index")]
async fn execute_knn_nodes(
    graph: &Graph,
    args: &[Expression],
    nodes: &[Node],
    result_key: &str,
    ctx: &QueryContext,
) -> Result<(String, PropertyValue)> {
    if args.len() != 3 {
        return Err(NopalError::QueryExecutionError(
            "knn_nodes(n, k, \"model\") requires 3 arguments".into(),
        ));
    }
    let k = match &args[1] {
        Expression::Literal(PropertyValue::Int(k)) => *k as usize,
        _ => return Err(NopalError::QueryExecutionError(
            "knn_nodes: second argument must be an integer k".into(),
        )),
    };
    let model = match &args[2] {
        Expression::Literal(PropertyValue::String(s)) => s.clone(),
        _ => return Err(NopalError::QueryExecutionError(
            "knn_nodes: third argument must be a model name string".into(),
        )),
    };

    // Tomar el primer nodo del grupo como representante
    let Some(node) = nodes.first() else {
        return Ok((result_key.to_string(), PropertyValue::String("[]".into())));
    };

    // Cargar su embedding
    let emb = match graph.get_node_embedding(node.id, &model).await {
        Ok(e) => e,
        Err(_) => return Ok((result_key.to_string(), PropertyValue::String("[]".into()))),
    };

    // Buscar en el índice precomputado
    let index = ctx.emb_indices.get(&model).ok_or_else(|| {
        NopalError::QueryExecutionError(format!(
            "knn_nodes: no embedding index for model '{}' (not precomputed)",
            model
        ))
    })?;

    let results = index.read().unwrap_or_else(|e| e.into_inner()).search_knn(&emb.vector, k)?;
    let json = format!(
        "[{}]",
        results.iter()
            .map(|(id, _dist)| format!("\"{}\"", id))
            .collect::<Vec<_>>()
            .join(",")
    );
    Ok((result_key.to_string(), PropertyValue::String(json)))
}
