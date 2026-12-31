// src/query/nql/executor/mod.rs
//
// NQL Query Executor

pub mod result;
pub mod operators;
pub mod write;
pub mod aggregations;
pub mod export;
pub(crate) mod value_ops;
pub(crate) mod group_ops;
mod exists;

use operators::RowStream;

use crate::error::{NopalError, Result};
use crate::graph::Graph;
use crate::query::nql::parser::{parse_vm_assignment, parse_vm_expression};
use crate::query::nql::parser::ast::{
    Query, Expression, Pattern, PatternElement, BinaryOperator, Projection,
    AddStmt, DeleteStmt, UpdateStmt, Statement,
    CreateIndexStmt, DropIndexStmt, IndexType, UpsertStmt,
    OrderByClause, SortOrder, GroupByClause, Direction,
    RelationshipPattern, NodePattern, Quantifier, UnaryOperator,
};
use crate::types::Node;
use crate::types::{Edge, NodeId, PropertyValue};
use crate::Transaction;
use crate::index::IndexType as GraphIndexType;
use crate::planner::PlanNode;
use std::collections::{HashMap, HashSet};
use std::borrow::Cow;
use std::sync::{Arc, Mutex};

// Re-export result types
pub use result::{QueryResult, Row, AddResult, DeleteResult, UpdateResult, ProfileResult};
pub use write::{WriteExecutor, MatchedElement};

use aggregations::{has_aggregations, execute_aggregations,
    has_real_aggregations,
    precompute_for_query, query_names_algorithms, lookup_algo_value};

/// The value of a per-node algorithm for a node, in a condition. A node
/// without a value (outside the scope of `leiden(n, labels = …)`, without
/// contacts for `constraint(n)`) is "no value", like a missing property: a
/// comparison with it is false. As `Some(Null)` it compared as less than
/// every number, so `where leiden(n, labels = […]) < 5` kept the nodes
/// outside the scope.
fn algo_condition_value(name: &str, node_id: &NodeId, cache: &aggregations::AlgoResults) -> Option<PropertyValue> {
    match lookup_algo_value(name, node_id, cache) {
        PropertyValue::Null => None,
        v => Some(v),
    }
}

/// Evaluate a WHERE-style boolean expression against an already-projected row,
/// using the algorithm cache to resolve `degree(e)`-style function calls.
///
/// Used for Bug 1 post-projection algorithm filtering. Supports the common
/// shapes: AND/OR/NOT, comparisons between properties/literals/algorithm
/// calls. Properties are looked up from the row by `<var>.<prop>` key.
fn eval_row_condition_with_algo(
    row: &result::Row,
    expr: &Expression,
    source_var: &str,
    target_var: &str,
    algo_cache: &aggregations::AlgoResults,
) -> Result<bool> {
    value_ops::condition(expr, &mut |e| row_leaf_with_algo(row, e, source_var, target_var, algo_cache))
}

/// `Vec::retain` with a predicate that can fail: the first error is
/// returned and the vector is left as it was.
fn try_retain<T>(items: &mut Vec<T>, mut keep: impl FnMut(&T) -> Result<bool>) -> Result<()> {
    let mut flags = Vec::with_capacity(items.len());
    for item in items.iter() {
        flags.push(keep(item)?);
    }
    let mut flags = flags.into_iter();
    items.retain(|_| flags.next().unwrap_or(false));
    Ok(())
}

/// Columnas de la fila que `row_leaf_with_algo` lee al evaluar `expr`:
/// `var.id` para `var` y para el argumento de un algoritmo, `var.p` para
/// una propiedad. Cada camino las proyecta aunque la consulta no las pida
/// y las retira después del filtro (#438: sin `e.id` en la fila,
/// `where degree(e) > 2` descartaba todas). Sigue los mismos casos que
/// `row_leaf_with_algo`.
fn post_filter_row_keys(expr: &Expression, keys: &mut Vec<String>) {
    let key = match expr {
        Expression::Property { variable, property } if property.is_empty() => format!("{variable}.id"),
        Expression::Property { variable, property } => format!("{variable}.{property}"),
        Expression::FunctionCall { args, .. } if expr.is_algorithm() => match args.first() {
            Some(Expression::Property { variable, property }) if property.is_empty() => format!("{variable}.id"),
            _ => return,
        },
        Expression::BinaryOp { left, right, .. } => {
            post_filter_row_keys(left, keys);
            post_filter_row_keys(right, keys);
            return;
        }
        Expression::UnaryOp { expr, .. } => return post_filter_row_keys(expr, keys),
        _ => return,
    };
    if !keys.contains(&key) {
        keys.push(key);
    }
}

/// Añade a `projections` las columnas de `keys` que no trae ya la fila y
/// devuelve las añadidas, para retirarlas después. `*` y `var.*` ya traen
/// `var.id` y todas las propiedades de `var`.
fn add_aux_keys(projections: &mut Vec<String>, keys: &[String]) -> Vec<String> {
    let mut added = Vec::new();
    for key in keys {
        let var = key.split_once('.').map_or(key.as_str(), |(var, _)| var);
        let covered = projections.iter()
            .any(|p| p == key || p == "*" || p.strip_suffix(".*") == Some(var));
        if !covered {
            projections.push(key.clone());
            added.push(key.clone());
        }
    }
    added
}

fn row_leaf_with_algo(
    row: &result::Row,
    expr: &Expression,
    source_var: &str,
    target_var: &str,
    algo_cache: &aggregations::AlgoResults,
) -> Result<Option<PropertyValue>> {
    match expr {
        Expression::Literal(v) => Ok(Some(v.clone())),
        Expression::Property { variable, property } => {
            if property.is_empty() {
                let id_key = format!("{}.id", variable);
                Ok(row.values.get(&id_key).cloned())
            } else {
                let key = format!("{}.{}", variable, property);
                Ok(row.values.get(&key).cloned())
            }
        }
        Expression::FunctionCall { name, args } if expr.is_algorithm() => {
            let var = match args.first() {
                Some(Expression::Property { variable, property })
                    if property.is_empty() => variable.clone(),
                _ => return Ok(None),
            };
            let _ = (source_var, target_var); // not needed: we use row-stored ids
            let id_key = format!("{}.id", var);
            if let Some(PropertyValue::String(id_str)) = row.values.get(&id_key)
                && let Ok(node_id) = uuid::Uuid::parse_str(id_str)
            {
                Ok(algo_condition_value(name, &node_id, algo_cache))
            } else {
                Ok(None)
            }
        }
        other => Err(operators::unsupported_here(other)),
    }
}

/// Returns true if the expression references any algorithm function
/// (degree, pagerank, betweenness, clustering, community, leiden, etc.).
fn expr_contains_algorithm_function(expr: &Expression) -> bool {
    match expr {
        Expression::FunctionCall { args, .. } => {
            if expr.is_algorithm() {
                return true;
            }
            args.iter().any(expr_contains_algorithm_function)
        }
        Expression::BinaryOp { left, right, .. } => {
            expr_contains_algorithm_function(left)
                || expr_contains_algorithm_function(right)
        }
        Expression::UnaryOp { expr, .. } => expr_contains_algorithm_function(expr),
        _ => false,
    }
}

/// Strip algorithm predicates from a WHERE-style boolean expression.
///
/// Returns the residual expression with algo-touching subtrees removed.
/// Conservative: only handles AND chains. For complex expressions (OR, NOT
/// containing algos), returns None so the caller can defer the entire
/// filter to post-projection.
fn strip_algorithm_predicates(expr: &Expression) -> Option<Expression> {
    if !expr_contains_algorithm_function(expr) {
        return Some(expr.clone());
    }
    match expr {
        Expression::BinaryOp { left, op, right } if matches!(op, BinaryOperator::And) => {
            let l = strip_algorithm_predicates(left);
            let r = strip_algorithm_predicates(right);
            match (l, r) {
                (Some(l), Some(r)) => Some(Expression::BinaryOp {
                    left: Box::new(l),
                    op: op.clone(),
                    right: Box::new(r),
                }),
                (Some(only), None) | (None, Some(only)) => Some(only),
                (None, None) => None,
            }
        }
        // The expression itself is an algo predicate at top level.
        _ => None,
    }
}

/// Extract ONLY the algorithm-bearing subexpressions, AND-combined.
///
/// Inverse of `strip_algorithm_predicates`. Used as the post-projection
/// filter: only the algo predicates are re-evaluated after rows are
/// projected (the non-algo predicates already filtered the stream).
fn extract_algorithm_predicates(expr: &Expression) -> Option<Expression> {
    if !expr_contains_algorithm_function(expr) {
        return None;
    }
    match expr {
        Expression::BinaryOp { left, op, right } if matches!(op, BinaryOperator::And) => {
            let l = extract_algorithm_predicates(left);
            let r = extract_algorithm_predicates(right);
            match (l, r) {
                (Some(l), Some(r)) => Some(Expression::BinaryOp {
                    left: Box::new(l),
                    op: op.clone(),
                    right: Box::new(r),
                }),
                (Some(only), None) | (None, Some(only)) => Some(only),
                (None, None) => None,
            }
        }
        // Top-level algo predicate (e.g. `degree(e) > 3` directly).
        _ => Some(expr.clone()),
    }
}

fn is_path_reducer(name: &str) -> bool {
    matches!(name.to_lowercase().as_str(), "path_sum" | "path_min" | "path_max" | "path_avg")
}

fn expr_contains_path_reducer(expr: &Expression) -> bool {
    match expr {
        Expression::FunctionCall { name, .. } => is_path_reducer(name),
        Expression::BinaryOp { left, right, .. } =>
            expr_contains_path_reducer(left) || expr_contains_path_reducer(right),
        Expression::UnaryOp { expr, .. } => expr_contains_path_reducer(expr),
        _ => false,
    }
}

fn projections_contain_path_reducer(projections: &[Projection]) -> bool {
    projections.iter().any(|p| match p {
        Projection::Expression { expr: Expression::FunctionCall { name, .. }, .. } => is_path_reducer(name),
        _ => false,
    })
}

fn is_path_eval(name: &str) -> bool {
    name.eq_ignore_ascii_case("path_eval")
}

fn is_path_semantic_filter(name: &str) -> bool {
    matches!(
        name.to_lowercase().as_str(),
        "path_start_instanceof"
            | "path_end_instanceof"
            | "path_any_instanceof"
            | "path_all_instanceof"
            | "path_start_subclassof"
            | "path_end_subclassof"
            | "path_any_subclassof"
            | "path_all_subclassof"
    )
}

fn expr_contains_path_semantic_filter(expr: &Expression) -> bool {
    match expr {
        Expression::FunctionCall { name, args } => {
            is_path_semantic_filter(name) || args.iter().any(expr_contains_path_semantic_filter)
        }
        Expression::BinaryOp { left, right, .. } => {
            expr_contains_path_semantic_filter(left) || expr_contains_path_semantic_filter(right)
        }
        Expression::UnaryOp { expr, .. } => expr_contains_path_semantic_filter(expr),
        _ => false,
    }
}

fn is_path_embedding_fn(name: &str) -> bool {
    matches!(
        name.to_lowercase().as_str(),
        "path_has_embeddings"
            | "path_embedding"
            | "pattern_has_embeddings"
            | "path_embedding_similarity"
            | "path_knn_references"
            | "path_anomaly_score"
            | "pattern_embedding"
            | "pattern_embedding_similarity"
    )
}

fn expr_contains_path_embedding_fn(expr: &Expression) -> bool {
    match expr {
        Expression::FunctionCall { name, args } => {
            is_path_embedding_fn(name) || args.iter().any(expr_contains_path_embedding_fn)
        }
        Expression::BinaryOp { left, right, .. } => {
            expr_contains_path_embedding_fn(left) || expr_contains_path_embedding_fn(right)
        }
        Expression::UnaryOp { expr, .. } => expr_contains_path_embedding_fn(expr),
        _ => false,
    }
}

/// Verifica recursivamente si una expresión usa `path.<prop>` (F4-C).
fn expr_uses_path_property_exec(expr: &Expression, prop: &str) -> bool {
    match expr {
        Expression::Property { variable, property } => variable == "path" && property == prop,
        Expression::BinaryOp { left, right, .. } =>
            expr_uses_path_property_exec(left, prop) || expr_uses_path_property_exec(right, prop),
        Expression::UnaryOp { expr, .. } => expr_uses_path_property_exec(expr, prop),
        Expression::FunctionCall { args, .. } =>
            args.iter().any(|a| expr_uses_path_property_exec(a, prop)),
        _ => false,
    }
}

/// Construye un PropertyValue::Object con `id` y `label` del nodo (F4-C).
fn build_path_node_object(node: &Node) -> PropertyValue {
    PropertyValue::Object(vec![
        ("id".to_string(), PropertyValue::String(node.id.to_string())),
        ("label".to_string(), PropertyValue::String(node.label.clone())),
    ])
}

/// Vector E-7 de un path (`media(nodos) ‖ media(aristas)`) con la dimensión de
/// cada mitad, para que los errores de dimensión expliquen de dónde sale el
/// tamaño del vector.
#[cfg(feature = "embeddings")]
struct PathEmbeddingParts {
    vector: Vec<f32>,
    node_dim: usize,
    edge_dim: usize,
}

/// Error de dimensión entre el vector del path y referencias registradas con
/// `add_path_reference_embedding` (#297). Nombra las referencias culpables
/// (hasta cinco), las dos dimensiones y cómo se construye el vector del path,
/// porque el error típico es registrar la referencia a la dimensión de los
/// nodos en vez de `node_dim + edge_dim`.
#[cfg(feature = "embeddings")]
fn path_reference_dimension_mismatch(
    function: &str,
    parts: &PathEmbeddingParts,
    node_model: &str,
    edge_model: &str,
    mismatched: &[(&str, usize)],
) -> NopalError {
    const SHOWN: usize = 5;
    let mut listed: Vec<String> = mismatched
        .iter()
        .take(SHOWN)
        .map(|(name, len)| format!("'{}' has {}", name, len))
        .collect();
    if mismatched.len() > SHOWN {
        listed.push(format!("and {} more", mismatched.len() - SHOWN));
    }
    NopalError::QueryExecutionError(format!(
        "{}: dimension mismatch — the path vector has {} dimensions but path reference {} \
         (node_model='{}', edge_model='{}'). The path vector is the concatenation \
         [mean of node embeddings ({} dims) ‖ mean of edge embeddings ({} dims)]; \
         register the references with add_path_reference_embedding at {} dimensions",
        function,
        parts.vector.len(),
        listed.join(", "),
        node_model,
        edge_model,
        parts.node_dim,
        parts.edge_dim,
        parts.vector.len(),
    ))
}

/// Cosine similarity entre dos vectores de f32 (E-8).
/// Falla explicitamente si los vectores estan vacios, tienen dimensiones
/// distintas o alguna norma cero.
#[cfg(feature = "embeddings")]
fn cosine_similarity_f32(a: &[f32], b: &[f32]) -> Result<f32> {
    if a.len() != b.len() {
        return Err(NopalError::QueryExecutionError(format!(
            "PathSimilarity E-8 requires vectors with the same dimension, got {} and {}",
            a.len(),
            b.len()
        )));
    }
    if a.is_empty() {
        return Err(NopalError::QueryExecutionError(
            "PathSimilarity E-8 cannot compare empty vectors".into(),
        ));
    }
    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let norm_a: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let norm_b: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm_a == 0.0 || norm_b == 0.0 {
        return Err(NopalError::QueryExecutionError(
            "PathSimilarity E-8 cannot compare zero-norm vectors".into(),
        ));
    }
    Ok(dot / (norm_a * norm_b))
}

fn expr_contains_path_eval(expr: &Expression) -> bool {
    match expr {
        Expression::FunctionCall { name, args } => {
            is_path_eval(name) || args.iter().any(expr_contains_path_eval)
        }
        Expression::BinaryOp { left, right, .. } => {
            expr_contains_path_eval(left) || expr_contains_path_eval(right)
        }
        Expression::UnaryOp { expr, .. } => expr_contains_path_eval(expr),
        _ => false,
    }
}

fn projections_contain_path_eval(projections: &[Projection]) -> bool {
    projections.iter().any(|p| match p {
        Projection::Expression { expr, .. } => expr_contains_path_eval(expr),
        _ => false,
    })
}

/// The schema of the result (#335): one column per projection, in the
/// order of the projection, named by its alias or by the text of its
/// expression; `*` and `all(var)` expanded to the keys of the variables.
///
/// Built once at the end of `execute` instead of in each path: there are
/// five projection paths, and until 0.10.3 each one named and ordered the
/// columns its own way (`count(*)` was `count`, `group by` put the group
/// keys first, `find *` declared a symbolic `*`). The paths only give
/// values now; the columns come from the query. Keys a path adds for its
/// own use (an aliased property's original key, `var.id`) are dropped.
struct OutputShape {
    columns: Vec<OutputColumn>,
    /// For each leaf of a computed column (its text), the row key that holds
    /// its value (see `split_computed`).
    leaf_keys: HashMap<String, String>,
    /// Names asked for explicitly, left out of the expansion of `*`/`all`.
    asked: HashSet<String>,
    /// The variables of the patterns in order, and whether each one is a
    /// relationship (its second key is `type`, not `label`).
    variables: Vec<(String, bool)>,
}

enum OutputColumn {
    Named(String),
    /// A literal is a constant column: no path evaluates it.
    Literal(String, PropertyValue),
    /// An expression with operators (`r.porciones * 2`, `-r.x`, #269),
    /// computed here from its leaves; the paths only give the leaves.
    Computed(String, Expression),
    AllOf(String),
    Every,
}

impl OutputShape {
    fn of(query: &Query) -> Self {
        let mut columns = Vec::new();
        let mut asked = HashSet::new();
        for p in &query.find.projections {
            let column = match p {
                Projection::Wildcard => OutputColumn::Every,
                Projection::All(var) => OutputColumn::AllOf(var.clone()),
                Projection::Expression { expr, .. } => match (expr.all_of_variable(), p.column_name()) {
                    (Some(var), _) => OutputColumn::AllOf(var.to_string()),
                    (None, Some(name)) => {
                        asked.insert(name.clone());
                        match expr {
                            Expression::Literal(v) => OutputColumn::Literal(name, v.clone()),
                            e if is_computed(e) => OutputColumn::Computed(name, e.clone()),
                            _ => OutputColumn::Named(name),
                        }
                    }
                    (None, None) => continue,
                },
            };
            columns.push(column);
        }
        let mut variables: Vec<(String, bool)> = Vec::new();
        for pattern in &query.from.patterns {
            for element in &pattern.elements {
                let (var, is_rel) = match element {
                    PatternElement::Node(n) => (n.variable.as_deref(), false),
                    PatternElement::Relationship(r) => (r.variable.as_deref(), true),
                };
                if let Some(var) = var
                    && !variables.iter().any(|(v, _)| v == var)
                {
                    variables.push((var.to_string(), is_rel));
                }
            }
        }
        OutputShape { columns, leaf_keys: HashMap::new(), asked, variables }
    }

    fn apply(&self, result: &mut QueryResult) -> Result<()> {
        for column in &self.columns {
            match column {
                OutputColumn::Literal(name, value) => {
                    for row in &mut result.rows {
                        row.set(name.clone(), value.clone());
                    }
                }
                OutputColumn::Computed(name, expr) => {
                    for row in &mut result.rows {
                        let value = value_ops::scalar(expr, &mut |e| match e {
                            Expression::Literal(v) => Ok(Some(v.clone())),
                            _ => Ok(self.leaf_keys.get(&e.to_string()).and_then(|k| row.values.get(k)).cloned()),
                        })?;
                        if let Some(value) = value {
                            row.set(name.clone(), value);
                        }
                    }
                }
                _ => {}
            }
        }
        let mut names: Vec<String> = Vec::new();
        let push = |names: &mut Vec<String>, name: String| {
            if !names.contains(&name) {
                names.push(name);
            }
        };
        for column in &self.columns {
            match column {
                OutputColumn::Named(name) | OutputColumn::Literal(name, _) | OutputColumn::Computed(name, _) => {
                    push(&mut names, name.clone())
                }
                OutputColumn::AllOf(var) => {
                    for k in self.keys_of(var, result) {
                        push(&mut names, k);
                    }
                }
                OutputColumn::Every => {
                    for (var, _) in &self.variables {
                        for k in self.keys_of(var, result) {
                            push(&mut names, k);
                        }
                    }
                    let mut rest: Vec<String> = result
                        .rows
                        .iter()
                        .flat_map(|r| r.values.keys())
                        .filter(|k| !names.contains(*k) && !self.asked.contains(*k))
                        .cloned()
                        .collect::<HashSet<_>>()
                        .into_iter()
                        .collect();
                    rest.sort();
                    for k in rest {
                        push(&mut names, k);
                    }
                }
            }
        }
        let keep: HashSet<&String> = names.iter().collect();
        for row in &mut result.rows {
            row.values.retain(|k, _| keep.contains(k));
        }
        // `prop(n, 'label')` (#495): internally a marked key, named here.
        let public = |k: &String| crate::query::nql::reserved::public_text(k).into_owned();
        if names.iter().any(|n| public(n) != *n) {
            for row in &mut result.rows {
                row.values = std::mem::take(&mut row.values).into_iter().map(|(k, v)| (public(&k), v)).collect();
            }
            names = names.iter().map(public).collect();
        }
        result.columns = names;
        Ok(())
    }

    /// The keys of `var` in the rows: `id`, `label` (`type` for a
    /// relationship), then the properties sorted. With no rows, the first
    /// two, so the schema does not depend on the data being there.
    fn keys_of(&self, var: &str, result: &QueryResult) -> Vec<String> {
        let prefix = format!("{var}.");
        let mut keys: Vec<String> = result
            .rows
            .iter()
            .flat_map(|r| r.values.keys())
            .filter(|k| k.starts_with(&prefix) && !self.asked.contains(*k))
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let is_rel = self.variables.iter().any(|(v, rel)| v == var && *rel);
        let second = if is_rel { "type" } else { "label" };
        if keys.is_empty() {
            keys = [format!("{var}.id"), format!("{var}.{second}")]
                .into_iter()
                .filter(|k| !self.asked.contains(k))
                .collect();
        }
        let rank = |k: &String| match &k[prefix.len()..] {
            "id" => 0,
            s if s == second => 1,
            _ => 2,
        };
        keys.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.cmp(b)));
        keys
    }
}

/// Gives every projection that is not a property its column name as alias
/// (#335), so every path keys its value by that name (`count(*)`, not
/// `count`), and points `order by <expression>` at the column of the same
/// expression. Until 0.10.3 `order by count(*)` did nothing.
fn name_projections(mut query: Query) -> Query {
    for p in &mut query.find.projections {
        if let Projection::Expression { expr, alias } = p
            && alias.is_none()
            && !matches!(expr, Expression::Property { .. })
            && expr.all_of_variable().is_none()
        {
            *alias = Some(expr.to_string());
        }
    }
    if let Some(order_by) = query.order_by.as_mut() {
        for item in &mut order_by.items {
            // Only aggregates and per-node algorithms: path functions in
            // `order by` have their own errors.
            let Expression::FunctionCall { name, .. } = &item.expression else { continue };
            if !crate::query::nql::validator::AGGREGATIONS.contains(&name.as_str()) && !crate::query::nql::validator::PER_NODE_ALGORITHMS.contains(&name.as_str()) {
                continue;
            }
            let column = query.find.projections.iter().find_map(|p| match p {
                Projection::Expression { expr, alias } if *expr == item.expression => alias.clone(),
                _ => None,
            });
            if let Some(column) = column {
                item.expression = Expression::Property { variable: column, property: String::new() };
            }
        }
    }
    query
}

/// An expression with operators: a column computed from its leaves (#269).
fn is_computed(expr: &Expression) -> bool {
    matches!(expr, Expression::BinaryOp { .. } | Expression::UnaryOp { .. })
}

/// The leaves of an expression with operators: the properties and function
/// calls whose values it combines.
fn expression_leaves(expr: &Expression, out: &mut Vec<Expression>) {
    match expr {
        Expression::BinaryOp { left, right, .. } => {
            expression_leaves(left, out);
            expression_leaves(right, out);
        }
        Expression::UnaryOp { expr, .. } => expression_leaves(expr, out),
        Expression::Literal(_) => {}
        leaf => {
            if !out.contains(leaf) {
                out.push(leaf.clone());
            }
        }
    }
}

/// Computed columns (`r.porciones * 2 as doble`, #269) are evaluated once,
/// at the end (`OutputShape`), not in each of the five projection paths:
/// here they leave the projection and their leaves enter it, so every path
/// gives the leaves the way it gives any property or aggregate. A leaf that
/// was not asked for is dropped by `OutputShape` with the rest of the keys
/// the paths add.
///
/// `order by` on a computed expression is rewritten over the row keys of its
/// leaves, which `apply_order_by` evaluates.
fn split_computed(mut query: Query, shape: &mut OutputShape) -> Result<Query> {
    let computed: Vec<(String, Expression)> = query
        .find
        .projections
        .iter()
        .filter_map(|p| match (p, p.column_name()) {
            (Projection::Expression { expr, .. }, Some(name)) if is_computed(expr) => Some((name, expr.clone())),
            _ => None,
        })
        .collect();
    // `order by <alias of a computed column>` and `order by <its expression>`
    // sort by the expression.
    let mut order_exprs = Vec::new();
    if let Some(order_by) = query.order_by.as_mut() {
        for item in &mut order_by.items {
            if let Expression::Property { variable, property } = &item.expression
                && property.is_empty()
                && let Some((_, expr)) = computed.iter().find(|(name, _)| name == variable)
            {
                item.expression = expr.clone();
            }
            if is_computed(&item.expression) {
                order_exprs.push(item.expression.clone());
            }
        }
    }
    if computed.is_empty() && order_exprs.is_empty() {
        return Ok(query);
    }
    // `distinct` compares the columns the paths give, and the leaves of a
    // computed column or of an `order by` expression are among them: it
    // would keep rows that differ only in a leaf.
    if query.find.distinct
        && let Some(expr) = computed.first().map(|(_, e)| e).or(order_exprs.first())
    {
        return Err(NopalError::QueryExecutionError(format!(
            "distinct with a computed column or an order by expression (`{expr}`) is not supported yet"
        )));
    }
    query.find.projections.retain(|p| !matches!(p, Projection::Expression { expr, .. } if is_computed(expr)));
    let mut leaves = Vec::new();
    for expr in computed.iter().map(|(_, e)| e).chain(order_exprs.iter()) {
        expression_leaves(expr, &mut leaves);
    }
    for leaf in leaves {
        let key = match &leaf {
            Expression::Property { variable, property } => {
                let key = property_projection_key(variable, property);
                let projected = query.find.projections.iter().any(
                    |p| matches!(p, Projection::Expression { expr, alias: None } if *expr == leaf),
                );
                if !projected {
                    query.find.projections.push(Projection::Expression { expr: leaf.clone(), alias: None });
                }
                key
            }
            _ => {
                let existing = query.find.projections.iter().find_map(|p| match p {
                    Projection::Expression { expr, .. } if *expr == leaf => p.column_name(),
                    _ => None,
                });
                existing.unwrap_or_else(|| {
                    let key = leaf.to_string();
                    query.find.projections.push(Projection::Expression { expr: leaf.clone(), alias: Some(key.clone()) });
                    key
                })
            }
        };
        shape.leaf_keys.insert(leaf.to_string(), key);
    }
    // `apply_order_by` reads leaves by row key: a function leaf becomes a
    // reference to its column.
    if let Some(order_by) = query.order_by.as_mut() {
        for item in &mut order_by.items {
            if is_computed(&item.expression) {
                item.expression = rewrite_leaves(&item.expression, &shape.leaf_keys);
            }
        }
    }
    Ok(query)
}

fn rewrite_leaves(expr: &Expression, keys: &HashMap<String, String>) -> Expression {
    match expr {
        Expression::BinaryOp { left, op, right } => Expression::BinaryOp {
            left: Box::new(rewrite_leaves(left, keys)),
            op: op.clone(),
            right: Box::new(rewrite_leaves(right, keys)),
        },
        Expression::UnaryOp { op, expr: inner } => {
            Expression::UnaryOp { op: op.clone(), expr: Box::new(rewrite_leaves(inner, keys)) }
        }
        Expression::FunctionCall { .. } => match keys.get(&expr.to_string()) {
            Some(key) => Expression::Property { variable: key.clone(), property: String::new() },
            None => expr.clone(),
        },
        other => other.clone(),
    }
}

fn property_projection_key(variable: &str, property: &str) -> String {
    if property.is_empty() {
        variable.to_string()
    } else {
        format!("{}.{}", variable, property)
    }
}

fn projection_literal_key(value: &PropertyValue) -> Option<String> {
    match value {
        PropertyValue::String(s) => Some(format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))),
        PropertyValue::Int(i) => Some(i.to_string()),
        PropertyValue::Float(f) => Some(f.to_string()),
        PropertyValue::Bool(b) => Some(b.to_string()),
        PropertyValue::Null => Some("null".to_string()),
        _ => None,
    }
}

fn path_embedding_projection_key(name: &str, args: &[Expression]) -> Result<String> {
    let rendered_args: Result<Vec<String>> = args
        .iter()
        .map(|arg| match arg {
            Expression::Literal(value) => projection_literal_key(value).ok_or_else(|| {
                NopalError::QueryExecutionError(format!(
                    "{} uses unsupported projection literal {:?} in path/pattern embedding projections",
                    name, value
                ))
            }),
            other => Err(NopalError::QueryExecutionError(format!(
                "{} requires literal arguments for canonical projection keys; got {:?}",
                name, other
            ))),
        })
        .collect();

    Ok(format!("{}({})", name, rendered_args?.join(", ")))
}

//Uso de Lifetimes para garantizar memory safe
/// Query Executor
pub struct Executor<'a> {
    graph: &'a Graph,
    path_profile: Mutex<Option<PathProfileCounters>>,
    /// Qué variables con etiqueta admiten nodos de clase (#411). Lo fija
    /// `execute` con la consulta entera.
    class_rule: std::sync::RwLock<ClassRule>,
    /// Scores de cada candidato de la búsqueda vectorial del WHERE de la
    /// consulta en curso, para proyectar `score(var)` (#174c) y, desde #228,
    /// `rank(var)`, `text_score(var)` y `vector_score(var)`. Lo llena
    /// `vector_search_candidates`; vacío si la consulta no busca.
    search_scores: Mutex<HashMap<NodeId, SearchScores>>,
    /// El universo que fijan los demás patrones del `from` cuando la consulta
    /// busca con varios patrones (#384): la variable buscada y sus ids. Lo
    /// pone `multi_pattern_sets` mientras siembra el primer patrón y lo lee
    /// la búsqueda (`apply_pattern_universe`).
    #[cfg(feature = "embeddings-index")]
    pattern_universe: Mutex<Option<(String, HashSet<NodeId>)>>,
    /// El universo de la sentencia (#494): qué nodos y aristas puede ver.
    /// `None` = todo el grafo. No confundir con `pattern_universe` (#384),
    /// que es interno de la búsqueda con varios patrones.
    scope: Option<std::sync::Arc<crate::query::nql::QueryScope>>,
}

/// Lo que la búsqueda del WHERE sabe de un candidato (#228). `score` es lo
/// que ordena las filas (coseno con `similar_to`, RRF con `hybrid`); el
/// resto son las piezas crudas que `score` resume: la posición en el
/// ranking y, cuando la búsqueda las tiene, el BM25 del texto y la similitud
/// coseno del vector. Son las mismas que `search_hybrid_explain` expone.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SearchScores {
    pub score: f32,
    pub rank: usize,
    pub text_score: Option<f32>,
    pub vector_score: Option<f32>,
}

/// Qué columna de score pide el FIND (#228). Las cuatro siguen las mismas
/// reglas que `score(var)`: solo FIND, sobre la variable buscada.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScoreKind {
    Score,
    Rank,
    TextScore,
    VectorScore,
}

impl ScoreKind {
    fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "score" => Some(ScoreKind::Score),
            "rank" => Some(ScoreKind::Rank),
            "text_score" => Some(ScoreKind::TextScore),
            "vector_score" => Some(ScoreKind::VectorScore),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            ScoreKind::Score => "score",
            ScoreKind::Rank => "rank",
            ScoreKind::TextScore => "text_score",
            ScoreKind::VectorScore => "vector_score",
        }
    }

    fn value(self, s: &SearchScores) -> PropertyValue {
        match self {
            ScoreKind::Score => PropertyValue::Float(s.score as f64),
            ScoreKind::Rank => PropertyValue::Int(s.rank as i64),
            ScoreKind::TextScore => s.text_score.map(|v| PropertyValue::Float(v as f64)).unwrap_or(PropertyValue::Null),
            ScoreKind::VectorScore => s.vector_score.map(|v| PropertyValue::Float(v as f64)).unwrap_or(PropertyValue::Null),
        }
    }
}

#[derive(Clone, Debug)]
struct LinearPatternBinding {
    // Los nodos y aristas se comparten (`Arc`) entre las ligaduras que salen
    // de un mismo camino y con las cachés de la expansión: clonar una
    // ligadura copia punteros, no propiedades.
    nodes: Vec<Arc<Node>>,
    edges: Vec<Arc<Edge>>,
    node_vars: HashMap<String, Arc<Node>>,
    edge_vars: HashMap<String, Arc<Edge>>,
    /// En una unión de varios patrones reordenada (#349): de qué ligadura
    /// de cada patrón viene esta fila, como (patrón, índice). Vacío fuera de
    /// ella.
    origin: Vec<(usize, usize)>,
    /// Los valores de `path(a, b)` / `shortestPath(a, b)` de esta fila (#416),
    /// en el orden de `path_calls`. Se calculan antes de armar las filas
    /// (`attach_path_values`), porque el BFS es async y el armado no.
    computed: Vec<PropertyValue>,
}

impl LinearPatternBinding {
    /// Liga `var` a `node`. Una variable que el patrón ya ligó a otro nodo no
    /// se pisa: `(a)-[:T]->(b)-[:T]->(a)` exige que las dos `a` sean el mismo
    /// nodo. Hasta 0.9.3 la segunda sobrescribía a la primera y el patrón
    /// devolvía caminos que no cerraban (#293). Devuelve `false` si choca.
    fn bind_node_var(&mut self, var: &str, node: &Arc<Node>) -> bool {
        match self.node_vars.get(var) {
            Some(bound) => bound.id == node.id,
            None => {
                self.node_vars.insert(var.to_string(), Arc::clone(node));
                true
            }
        }
    }
}

/// La agregación de las ligaduras de un patrón mientras se producen: por
/// grupo, la primera ligadura (para las claves y lo que no es agregación) y
/// un acumulador por agregación que se lee, en vez de todas sus filas.
struct PatternGroups<'q> {
    keys: Vec<Expression>,
    /// Cada llamada a una agregación SQL que se lee (de `find` o una hoja del
    /// `having`), con lo que calcula o el error de una llamada mal formada,
    /// que solo se da si se lee.
    aggregates: Vec<(&'q Expression, std::result::Result<group_ops::AggregateSpec<'q>, String>)>,
    groups: Vec<PatternGroup>,
    index: group_ops::GroupIndex,
    /// Si algo se lee en la primera ligadura del grupo y no es una clave.
    needs_first: bool,
    /// Las ligaduras que cumplieron el `where` (`bindings_emitted`).
    emitted: usize,
}

struct PatternGroup {
    /// Los valores de las claves, en el orden de `PatternGroups::keys`.
    key: Vec<PropertyValue>,
    /// La primera ligadura, si `needs_first`.
    first: Option<LinearPatternBinding>,
    accumulators: Vec<group_ops::Accumulator>,
}

/// Registra `expr` si es una llamada a una agregación SQL.
fn push_aggregate<'q>(
    expr: &'q Expression,
    out: &mut Vec<(&'q Expression, std::result::Result<group_ops::AggregateSpec<'q>, String>)>,
) {
    if let Expression::FunctionCall { name, args } = expr
        && let Some(spec) = group_ops::AggregateSpec::of(name, args)
    {
        out.push((expr, spec));
    }
}

/// Las agregaciones entre las hojas de una condición del `having`.
fn having_aggregates<'q>(
    expr: &'q Expression,
    out: &mut Vec<(&'q Expression, std::result::Result<group_ops::AggregateSpec<'q>, String>)>,
) {
    for leaf in having_leaves(expr) {
        push_aggregate(leaf, out);
    }
}

/// Las hojas de una condición del `having`: lo que `value_ops::condition` y
/// `value_ops::scalar` no descomponen (todo lo que no es una operación
/// binaria o unaria).
fn having_leaves(expr: &Expression) -> Vec<&Expression> {
    match expr {
        Expression::BinaryOp { left, right, .. } => {
            let mut out = having_leaves(left);
            out.extend(having_leaves(right));
            out
        }
        Expression::UnaryOp { expr: inner, .. } => having_leaves(inner),
        leaf => vec![leaf],
    }
}

/// Un salto fijo de un patrón lineal: la relación, el nodo al que llega y
/// lo que se comprueba al llegar.
#[derive(Clone, Copy)]
struct LinearHop<'a> {
    rel: &'a RelationshipPattern,
    target: &'a NodePattern,
    filters: &'a ExpansionFilters,
    early: &'a [&'a Expression],
}

/// Estado de frontera para BFS acotado en rutas cuantificadas (F1).
struct FrontierState {
    binding: LinearPatternBinding,
    current_node: Arc<Node>,
    depth: usize,
    visited: HashSet<NodeId>,
}

#[derive(Clone, Debug, Default)]
struct PathProfileCounters {
    bindings_examined: usize,
    bindings_emitted: usize,
    frontier_states_visited: usize,
    cycle_prunes: usize,
    max_depth_observed: usize,
}

#[derive(Clone, Debug)]
struct PathMetadata {
    depth: usize,
    nodes: PropertyValue,
    edges: PropertyValue,
}

#[derive(Clone, Debug, Default)]
struct PathVmState {
    vars: HashMap<String, PropertyValue>,
    return_result: Option<PropertyValue>,  // F4-C: result of RETURN clause
}

struct PathVmHopContext<'a> {
    source: Option<&'a Node>,
    target: Option<&'a Node>,
    edge: Option<&'a Edge>,
    path_depth: usize,
    binding: Option<&'a LinearPatternBinding>,  // F4-C: for final context (return/FIND/WHERE)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PathPropertyKind {
    Depth,
    Nodes,
    Edges,
    Start,   // F4-C
    End,     // F4-C
    State,   // F4-C
    Result,  // F4-C
}

/// Resultado de [`Executor::index_fast_path_decision`] — ver su doc: única
/// fuente para el despacho de `execute()` y el reporte de EXPLAIN.
pub(crate) enum FastPathDecision {
    /// `execute()` intentará `find_nodes_indexed` con estos parámetros.
    Attempt {
        label: String,
        property: String,
        value: PropertyValue,
        /// `(nombre, tipo)` del índice REAL si existe. `None` ⇒
        /// `find_nodes_indexed` cae a label-scan interno; tipo
        /// FullText/Taxonomy ⇒ la consulta de igualdad falla y también se
        /// cae a scan. El tipo puede ser `None` si el índice existe sin
        /// metadata (skew conocida de `set_taxonomy`).
        index: Option<(String, Option<crate::index::IndexType>)>,
    },
    /// `var.id = "uuid"` o `var.id in [...]`: lecturas puntuales por id +
    /// filtro de etiqueta. SIN fallback a scan: un id que no existe es cero
    /// filas, no un motivo para recorrer la etiqueta (hasta 0.6.7 este caso
    /// costaba DOS scans: el fast-path filtraba una propiedad `id` que no
    /// existe y caía al scan estándar). `non_uuid` = literales descartados.
    IdLookup { label: String, ids: Vec<NodeId>, non_uuid: usize },
    /// `var.prop in [v1, …, vn]`: n consultas de igualdad al índice (o scan
    /// de la etiqueta si no lo hay), mismo fallback que `Attempt`.
    IndexIn {
        label: String,
        property: String,
        values: Vec<PropertyValue>,
        index: Option<(String, Option<crate::index::IndexType>)>,
    },
    /// El fast-path no aplica; `reason` explica por qué (para EXPLAIN).
    Scan { reason: &'static str },
}

/// Los candidatos del nodo origen de un patrón según un índice de igualdad
/// (#555): el índice, la propiedad, los ids en orden y si la igualdad venía
/// del WHERE o del patrón en línea.
struct IndexSeed {
    index: String,
    property: String,
    ids: Vec<NodeId>,
    from_where: bool,
}

/// Lo que da buscar la semilla de un patrón en un índice (#555).
enum SeedLookup {
    Seed(IndexSeed),
    /// Ninguna igualdad del origen tiene índice de igualdad.
    NoIndex,
    /// El índice no dio candidatos: el patrón recorre la etiqueta.
    Empty(String),
    /// El índice falló: el patrón recorre la etiqueta.
    Failed,
}

/// Condición del WHERE que puede sembrar candidatos (ver
/// [`Executor::extract_seed_condition`]).
enum SeedCondition {
    Eq { variable: String, property: String, value: PropertyValue },
    In { variable: String, property: String, values: Vec<PropertyValue> },
}

impl SeedCondition {
    fn variable(&self) -> &str {
        match self {
            SeedCondition::Eq { variable, .. } | SeedCondition::In { variable, .. } => variable,
        }
    }
    fn property(&self) -> &str {
        match self {
            SeedCondition::Eq { property, .. } | SeedCondition::In { property, .. } => property,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExecutionMode {
    FastTraverse,
    LinearBindings,
}

impl<'a> Executor<'a> {
    pub fn new(graph: &'a Graph) -> Self {
        Executor {
            graph,
            path_profile: Mutex::new(None),
            search_scores: Mutex::new(HashMap::new()),
            #[cfg(feature = "embeddings-index")]
            pattern_universe: Mutex::new(None),
            class_rule: std::sync::RwLock::new(ClassRule::default()),
            scope: None,
        }
    }

    /// El mismo ejecutor, limitado al universo `scope` (#494; ver
    /// [`QueryScope`](crate::query::nql::QueryScope)). Un universo sin
    /// restricción deja el ejecutor como estaba.
    pub fn with_scope(mut self, scope: Option<std::sync::Arc<crate::query::nql::QueryScope>>) -> Self {
        self.scope = scope.filter(|s| !s.is_unrestricted());
        self
    }

    /// Si el nodo `id` está en el universo de la sentencia.
    fn scope_admits_node(&self, id: &NodeId) -> bool {
        self.scope.as_ref().is_none_or(|s| s.admits_node(id))
    }

    /// Envuelve una fuente de nodos para que solo deje pasar los del
    /// universo. Sin universo la devuelve tal cual.
    fn scoped_nodes(&self, stream: Box<dyn operators::NodeStream + 'a>) -> Box<dyn operators::NodeStream + 'a> {
        match self.scope.clone() {
            None => stream,
            Some(scope) => Box::new(operators::FilterNodesStream::new(stream, move |n| Ok(scope.admits_node(&n.id)))),
        }
    }

    fn class_rule(&self) -> ClassRule {
        self.class_rule.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Execute NQL query
    pub async fn execute(&self, query: Query) -> Result<QueryResult> {
        let query = name_projections(query);
        *self.class_rule.write().unwrap_or_else(|e| e.into_inner()) = ClassRule::of_query(&query);
        // The schema rules are checked on the projection as written, before
        // computed columns are split into their leaves.
        crate::query::nql::validator::check_result_schema(&query)?;
        if self.scope.is_some() {
            crate::query::nql::scope::check_scoped_query(&query)?;
        }
        let mut shape = OutputShape::of(&query);
        let query = split_computed(query, &mut shape)?;
        let mut result = self.execute_inner(query).await?;
        shape.apply(&mut result)?;
        Ok(result)
    }

    async fn execute_inner(&self, query: Query) -> Result<QueryResult> {
        // Un alias de la proyección en `where`/`having` es su expresión (#294).
        let query = crate::query::nql::validator::resolve_projection_aliases(query);
        // F4-C: Run semantic validation (path.result, return rules, etc.)
        {
            use crate::query::nql::validator::SemanticValidator;
            use crate::query::nql::parser::ast::Statement;
            SemanticValidator::new().validate(&Statement::Query(query.clone()))?;
        }
        self.reset_path_profile();
        self.validate_path_metadata_usage(&query)?;
        // `exists(...)` se resuelve aquí, una vez, sobre el grafo de este
        // ejecutor (el pasado con `at timestamp`); todo camino de abajo lo lee.
        let mut query = query;
        if let Some(w) = query.filter.as_mut() {
            self.resolve_exists(&mut w.condition, &query.from.patterns).await?;
        }
        let query = query;
        // Sin índice vectorial compilado no hay nada que precompute
        // `similar_to`/`hybrid`; el evaluador los pasaría como `true` y la
        // consulta devolvería todo. Mejor un error con nombre.
        #[cfg(not(feature = "embeddings-index"))]
        if let Some(kind) = where_vector_search(&query) {
            return Err(NopalError::QueryExecutionError(format!(
                "{kind}: this build has no vector index (enable the `embeddings-index` / `hybrid` feature)"
            )));
        }
        log::info!("Executing NQL query with {} patterns", query.from.patterns.len());
        let has_relationships = query.from.patterns.iter().any(|p| {
            p.elements.iter().any(|e| matches!(e, PatternElement::Relationship(_)))
        });
        if query_uses_path_calls(&query) {
            // Las opciones y el lugar se validan antes de leer nada.
            path_calls(&query)?;
            if !has_relationships && query.from.patterns.len() < 2 {
                return Err(NopalError::SemanticError(
                    "path(a, b) and shortestPath(a, b) take two node variables of the FROM, e.g. \
                     from (a {…}), (b {…}) or from (a)-[:T]->(b)"
                        .into(),
                ));
            }
        }

        // ========================================
        // OPTIMIZATION: Try to use indexes
        // ========================================
        // La decisión sale de index_fast_path_decision — la MISMA fuente que
        // usa EXPLAIN, para que el plan reportado nunca diverja del despacho
        // real (antes eran dos caminos independientes).

        match self.index_fast_path_decision(&query).await? {
            FastPathDecision::IdLookup { label, ids, non_uuid: _ } => {
                // Sin valores de la consulta en el log (CodeQL cleartext-logging):
                // qué se buscó lo dice EXPLAIN, no el log.
                log::info!("🚀 Id lookup: point reads, no scan");
                let nodes: Vec<Node> = self
                    .graph
                    .get_nodes(&ids)
                    .await?
                    .into_iter()
                    .flatten()
                    .filter(|n| n.label == label)
                    .collect();
                let filtered = self.apply_remaining_filters(nodes, &query)?;
                // Sin fallback: cero filas es la respuesta, no un motivo para
                // recorrer la etiqueta.
                return self.finish_fast_path(filtered, &query).await;
            }
            FastPathDecision::IndexIn { label, property, values, index } => {
                log::info!("🚀 Attempting index IN lookup: {}.{} in {} values (índice: {:?})", label, property, values.len(), index);
                match self.graph.find_nodes_indexed_in(&label, &property, &values).await {
                    Ok(nodes) if !nodes.is_empty() => {
                        let filtered = self.apply_remaining_filters(nodes, &query)?;
                        return self.finish_fast_path(filtered, &query).await;
                    }
                    Ok(_) => log::info!("⚠️  Index IN returned 0 results, falling back to scan"),
                    Err(e) => log::warn!("❌ Index IN lookup failed: {}, falling back to scan", e),
                }
            }
            FastPathDecision::Attempt { label, property, value, index } => {
                log::info!(
                    "🚀 Attempting index lookup: {}.{} = {:?} (índice: {:?})",
                    label, property, value, index
                );

                // Try to use index (find_nodes_indexed cae a label-scan interno
                // cuando no hay índice — mismo comportamiento de siempre)
                match self.graph.find_nodes_indexed(&label, &property, value).await {
                    Ok(nodes) if !nodes.is_empty() => {
                        log::info!("✅ Index returned {} nodes", nodes.len());
                        let filtered = self.apply_remaining_filters(nodes, &query)?;
                        return self.finish_fast_path(filtered, &query).await;
                    }
                    Ok(_) => {
                        log::info!("⚠️  Index returned 0 results, falling back to scan");
                    }
                    Err(e) => {
                        log::warn!("❌ Index lookup failed: {}, falling back to scan", e);
                    }
                }
            }
            FastPathDecision::Scan { .. } => {}
        }

        // ========================================
        // FALLBACK: Standard execution path
        // ========================================

        log::info!("📊 Using full scan (no index used)");

        // Varios patrones van al pipeline de patrones aunque ninguno tenga
        // aristas: la ruta de un nodo solo lee el primer patrón. Hasta 0.10.4
        // `from (a:X), (b:Y)` devolvía las filas de `a` con `b` vacío, en vez
        // del producto cruzado que ya daba `(a)-[:R]->(c), (b:Y)` (#345).
        if has_relationships || query.from.patterns.len() > 1 {
            return self.execute_pattern_query(query).await;
        }

        // Step 1: Execute FROM clause (get nodes stream).
        //
        // Con `similar_to`/`hybrid` en el WHERE la fuente NO es el scan de la
        // etiqueta sino los candidatos del índice (ya hidratados, en orden de
        // score): O(k) lecturas puntuales en vez de O(N), y las filas salen
        // mejor-primero cuando no hay ORDER BY (0.6.9). Antes se recorría la
        // etiqueta entera y se filtraba por pertenencia a un HashSet, que
        // además perdía el ranking.
        #[cfg(feature = "embeddings-index")]
        let nodes_stream: Box<dyn operators::NodeStream + 'a> = match self.vector_search_candidates(&query).await? {
            Some(nodes) => {
                log::info!("🚀 Vector search seeded the query: {} candidates", nodes.len());
                // El property map inline del patrón (`(c:Chunk {kind: "book"})`)
                // lo aplica `execute_from_stream`; aquí hay que aplicarlo a mano.
                let inline_props = query
                    .from
                    .patterns
                    .first()
                    .and_then(|p| p.elements.first())
                    .and_then(|e| match e {
                        PatternElement::Node(n) => Some(n.properties.clone()),
                        _ => None,
                    })
                    .unwrap_or_default();
                let nodes: Vec<Node> = nodes
                    .into_iter()
                    .filter(|n| inline_props.iter().all(|(k, v)| n.properties.get(k).is_some_and(|x| x.same_value(v))))
                    .collect();
                Box::new(operators::VecNodesStream::new(nodes))
            }
            None => self.execute_from_stream(&query).await?,
        };
        #[cfg(not(feature = "embeddings-index"))]
        let nodes_stream = self.execute_from_stream(&query).await?;
        
        // Resolve root variable for single-node queries.
        let root_variable = query.from.patterns.first()
            .and_then(|p| p.elements.first())
            .and_then(|e| match e {
                PatternElement::Node(n) => n.variable.as_deref().or(Some("n")),
                _ => None,
            })
            .unwrap_or("n");

        // Step 2: Apply WHERE filter (streaming - full).
        // When the `embeddings` feature is active we use a graph-aware variant that can
        // resolve `has_embedding(n, model)` predicates via synchronous storage access.
        // `similar_to`/`hybrid` evalúan a `true` aquí: los candidatos ya son
        // exactamente los suyos (ver `vector_search_candidates`).
        let mut final_node_stream = nodes_stream;
        // #411: `(n:Felino)` no admite el nodo de la clase `Felino`.
        if let Some(PatternElement::Node(pattern)) = query.from.patterns.first().and_then(|p| p.elements.first())
            && pattern.label.is_some()
        {
            let (rule, pattern) = (self.class_rule(), pattern.clone());
            final_node_stream = Box::new(operators::FilterNodesStream::new(final_node_stream, move |n| {
                Ok(rule.admits_pattern(&pattern, n))
            }));
        }

        // Bug 1 fix: en single-node queries, separar WHERE algo-bearing
        // predicates (que necesitan algo cache) de los stream-time predicates.
        // Mismo enfoque que en el pattern path (execute_pattern_match).
        let single_where_post_filter: Option<Expression> = query.filter.as_ref()
            .and_then(|f| extract_algorithm_predicates(&f.condition));

        if let Some(filter) = &query.filter {
            // Si WHERE tiene algos, sólo pushdown el residuo non-algo.
            let stream_pred = if single_where_post_filter.is_some() {
                strip_algorithm_predicates(&filter.condition)
            } else {
                Some(filter.condition.clone())
            };
            if let Some(expr) = stream_pred {
                let condition = std::sync::Arc::new(expr);
                let rv = root_variable.to_string();
                #[cfg(any(feature = "embeddings", feature = "reasoner"))]
                {
                    let graph_arc = std::sync::Arc::new(self.graph.clone());
                    final_node_stream = operators::filter_stream_from_expr_with_graph(
                        final_node_stream,
                        condition,
                        rv,
                        graph_arc,
                    );
                }
                #[cfg(not(any(feature = "embeddings", feature = "reasoner")))]
                {
                    final_node_stream = operators::filter_stream_from_expr(
                        final_node_stream,
                        condition,
                        rv,
                    );
                }
            }
        }

        // Aggregations/group-by require materialized nodes. The streaming projection
        // path only supports property projections and will yield null/empty values for
        // function expressions if we don't branch here.
        if has_aggregations(&query.find.projections) || query.group_by.is_some() {
            let mut nodes = Vec::new();
            while let Some(node) = final_node_stream.next().await? {
                nodes.push(node);
            }
            // Los predicados con algoritmos del WHERE (`degree(n) > 1`) no
            // corren en el stream. El camino sin agregaciones los aplica sobre
            // las filas; este los perdía y, con `degree(n) as dg` en la
            // proyección, devolvía todos los nodos (#294).
            if let Some(post_expr) = &single_where_post_filter {
                let all_nodes = self.graph.get_all_nodes().await?;
                let cache = precompute_for_query(self.graph, &all_nodes, &query, self.scope.as_deref()).await?;
                let id_key = format!("{root_variable}.id");
                try_retain(&mut nodes, |node| {
                    let mut row = result::Row::new();
                    row.set(id_key.clone(), PropertyValue::String(node.id.to_string()));
                    eval_row_condition_with_algo(&row, post_expr, root_variable, "", &cache)
                })?;
            }

            let mut result = execute_aggregations(self.graph, nodes, &query, root_variable, self.scope.as_deref()).await?;

            self.apply_distinct_if_needed(&mut result, &query.find);

            if let Some(order_by) = &query.order_by {
                self.apply_order_by(&mut result, order_by)?;
            }

            if let Some(limit) = &query.limit {
                let offset = limit.offset.unwrap_or(0);
                result.rows = result.rows.into_iter()
                    .skip(offset)
                    .take(limit.limit)
                    .collect();
            }

            return Ok(result);
        }

        // Step 3: Project to Row stream
        // P2: Also handle wildcard vs specific projections
        let is_wildcard = query.find.projections.len() == 1 &&
            matches!(&query.find.projections[0], Projection::Wildcard);

        let order_by_extras = self.extract_order_by_extras(&query);

        // Bug 1 fix: el post-filter con algos lee de la fila `var.id` y las
        // propiedades que cite (#438); las que la consulta no proyecta se
        // añaden como columnas auxiliares y se retiran después del filtro.
        let mut single_post_keys: Vec<String> = Vec::new();
        if let Some(expr) = &single_where_post_filter {
            post_filter_row_keys(expr, &mut single_post_keys);
        }
        let mut single_post_aux: Vec<String> = Vec::new();

        // Columnas `var.id` añadidas solo para resolver `score(var)` (#174c).
        let mut score_aux_ids: Vec<String> = Vec::new();
        let mut row_stream: Box<dyn operators::RowStream + 'a> = if is_wildcard {
            Box::new(operators::ProjectWildcardStream::new(final_node_stream, root_variable.to_string()))
        } else {
            // Convert projections to strings for the operator
            let mut projection_strings: Vec<String> = query.find.projections.iter()
                .filter_map(|p| match p {
                    Projection::Wildcard => None,
                    Projection::All(var) => Some(format!("{}.*", var)),
                    Projection::Expression { expr, .. } => match expr {
                        Expression::Property { variable, property } => Some(property_projection_key(variable, property)),
                        Expression::FunctionCall { name, args } if name.eq_ignore_ascii_case("all") && args.len() == 1 => {
                            match &args[0] {
                                Expression::Property { variable, property } if property.is_empty() => {
                                    Some(format!("{}.*", variable))
                                }
                                _ => None,
                            }
                        }
                        _ => None, // Handle other expressions if needed
                    },
                })
                .collect();

            // Add extra columns needed for ORDER BY
            for extra in &order_by_extras {
                if !projection_strings.contains(extra) {
                    projection_strings.push(extra.clone());
                }
            }

            // Add aux keys for Bug 1 post-filter if not already present.
            single_post_aux = add_aux_keys(&mut projection_strings, &single_post_keys);
            // `score(var)` se resuelve por el id del nodo de cada fila; si la
            // consulta no pedía `var.id`, se añade y se retira tras inyectar.
            for (_, var, _) in score_projections(&query) {
                let id_key = format!("{var}.id");
                if !projection_strings.contains(&id_key) {
                    projection_strings.push(id_key.clone());
                    score_aux_ids.push(id_key);
                }
            }
            Box::new(operators::ProjectNodesStream::new(final_node_stream, root_variable.to_string(), projection_strings))
        };

        // Step 4: Collect to result (public API compatibility).
        // Optimization: if there is no ORDER BY, apply LIMIT/OFFSET while streaming
        // to avoid materializing all rows in memory. Not with DISTINCT: the
        // limit counts distinct rows (until 0.8.3 it could stop on duplicates).
        // Nor with algorithm predicates in the WHERE: they filter after
        // projecting, and the limit counts the rows that pass them (#438).
        let limit_after = query.order_by.is_some() || query.find.distinct
            || single_where_post_filter.is_some();
        let mut rows = Vec::new();
        if !limit_after {
            let (offset, take_limit) = if let Some(limit) = &query.limit {
                (limit.offset.unwrap_or(0), limit.limit)
            } else {
                (0, usize::MAX)
            };

            let mut skipped = 0usize;
            while let Some(row) = row_stream.next().await? {
                if skipped < offset {
                    skipped += 1;
                    continue;
                }
                if rows.len() >= take_limit {
                    break;
                }
                rows.push(row);
            }
        } else {
            while let Some(row) = row_stream.next().await? {
                rows.push(row);
            }
        }

        // Initialize QueryResult with the expected column names (original + extras for now)
        let mut column_names: Vec<String> = query.find.projections.iter()
            .filter_map(|p| match p {
                Projection::Wildcard => Some("*".into()),
                Projection::All(var) => Some(format!("{}.*", var)),
                Projection::Expression { expr, alias } => {
                    if let Some(a) = alias {
                        Some(a.clone())
                    } else if let Expression::Property { variable, property } = expr {
                        Some(property_projection_key(variable, property))
                    } else if let Expression::FunctionCall { name, args } = expr {
                        if name.eq_ignore_ascii_case("all") && args.len() == 1 {
                            if let Expression::Property { variable, property } = &args[0]
                                && property.is_empty() {
                                    Some(format!("{}.*", variable))
                            } else {
                                None
                            }
                        } else {
                            score_column(name, args)
                        }
                    } else {
                        None
                    }
                }
            })
            .collect();
        
        // Add extras to columns so row values are kept
        for extra in &order_by_extras {
            if !column_names.contains(extra) {
                column_names.push(extra.clone());
            }
        }
        let score_projs = score_projections(&query);
        
        // Alias renaming for non-pattern queries (mirrors execute_pattern_query)
        let alias_pairs: Vec<(String, String)> = query.find.projections.iter()
            .filter_map(|projection| match projection {
                Projection::Expression {
                    expr: Expression::Property { variable, property },
                    alias: Some(alias),
                } => Some((property_projection_key(variable, property), alias.clone())),
                _ => None,
            })
            .collect();

        if !alias_pairs.is_empty() {
            for row in &mut rows {
                for (from, to) in &alias_pairs {
                    if let Some(value) = row.values.get(from).cloned() {
                        row.values.insert(to.clone(), value);
                    }
                }
            }
        }

        // Bug 1 fix (single-node path): apply algorithm-bearing WHERE
        // predicates as a post-filter using the pre-computed algo cache.
        if let Some(post_expr) = &single_where_post_filter {
            let nodes_for_algo = self.graph.get_all_nodes().await?;
            let cache = precompute_for_query(self.graph, &nodes_for_algo, &query, self.scope.as_deref()).await?;
            let target = String::new(); // single-node: no target var, but eval handles by var name
            try_retain(&mut rows, |row| {
                eval_row_condition_with_algo(row, post_expr, root_variable, &target, &cache)
            })?;
            // Strip the auxiliary keys we added.
            for row in &mut rows {
                for key in &single_post_aux {
                    row.values.remove(key);
                }
            }
        }

        self.inject_scores(&mut rows, &score_projs);
        if !score_aux_ids.is_empty() {
            for row in &mut rows {
                for key in &score_aux_ids {
                    row.values.remove(key);
                }
            }
        }

        let mut result = QueryResult::new(column_names);
        result.rows = rows;

        self.apply_distinct_if_needed(&mut result, &query.find);

        log::debug!("After filter and project: {} rows (including {} extras)", result.len(), order_by_extras.len());

        // Step 5: Apply ORDER BY (BEFORE LIMIT — P0 fix)
        if let Some(order_by) = &query.order_by {
            self.apply_order_by(&mut result, order_by)?;
        }

        // Step 6: Apply LIMIT/OFFSET on projected result
        // (only needed here when ORDER BY or DISTINCT is present)
        if limit_after && let Some(limit) = &query.limit {
            let offset = limit.offset.unwrap_or(0);
            result.rows = result.rows.into_iter()
                .skip(offset)
                .take(limit.limit)
                .collect();
        }

        // Step 7: Strip extra ORDER BY columns that weren't in the original projection (P2)
        if !order_by_extras.is_empty() {
            self.strip_extra_columns(&mut result, &order_by_extras);
        }

        log::info!("Query execution complete: {} rows", result.len());

        Ok(result)
    }

    /// Execute FROM clause (streaming)
    async fn execute_from_stream(&self, query: &Query) -> Result<Box<dyn operators::NodeStream + 'a>> {
        if query.from.patterns.is_empty() {
             return Err(NopalError::QueryExecutionError("No patterns in FROM clause".into()));
        }

        let pattern = &query.from.patterns[0];

        if pattern.elements.is_empty() {
             return Err(NopalError::QueryExecutionError("Empty pattern".into()));
        }

        if pattern.elements.len() == 1 {
            match &pattern.elements[0] {
                PatternElement::Node(node_pattern) => {
                    let mut stream = operators::scan_nodes_stream(
                        self.graph,
                        node_pattern.label.as_deref(),
                    ).await?;
                    // Apply inline property map from the FROM pattern, e.g. `(n:Person {dept: "eng"})`.
                    if !node_pattern.properties.is_empty() {
                        let props = node_pattern.properties.clone();
                        stream = Box::new(operators::FilterNodesStream::new(
                            stream,
                            move |node| Ok(props.iter().all(|(k, v)| node.properties.get(k).is_some_and(|x| x.same_value(v)))),
                        ));
                    }
                    Ok(self.scoped_nodes(stream))
                }
                PatternElement::Relationship(_) => {
                     Err(NopalError::QueryExecutionError("Pattern cannot start with relationship".into()))
                }
            }
        } else {
             Err(NopalError::QueryExecutionError(
                "Relationship patterns need execute_pattern_query()".into()
            ))
        }
    }

    /// Decisión estática del fast-path de índice.
    ///
    /// ÚNICA fuente tanto para el despacho real de `execute()` como para el
    /// plan que reporta `execute_explain()`. Antes eran dos caminos sin
    /// relación: EXPLAIN ignoraba el operador, el RHS, la variable del patrón
    /// y las relaciones, y consultaba la METADATA de índices mientras la
    /// ejecución consulta el mapa REAL — con 10 divergencias documentadas
    /// (rangos reportados como seek, seeks reales reportados como scan en
    /// labels chicos, etc.). Compartir la decisión las elimina por
    /// construcción.
    pub(crate) async fn index_fast_path_decision(
        &self,
        query: &Query,
    ) -> Result<FastPathDecision> {
        // Varios patrones se combinan en el pipeline de patrones (#345); la
        // ruta rápida solo mira el primero y perdería los demás.
        if query.from.patterns.len() > 1 {
            return Ok(FastPathDecision::Scan {
                reason: "varios patrones en FROM (pipeline de patrones)",
            });
        }
        let has_relationships = query.from.patterns.iter().any(|p| {
            p.elements.iter().any(|e| matches!(e, PatternElement::Relationship(_)))
        });
        if has_relationships {
            return Ok(FastPathDecision::Scan {
                reason: "el patrón tiene relaciones (pipeline de patrones)",
            });
        }
        // Una búsqueda vectorial fija los candidatos por sí misma: un índice
        // de propiedad en el resto del WHERE no debe adelantarse a ella (si
        // lo hiciera, `similar_to` se quedaría sin precomputar y pasaría
        // como `true`).
        if where_vector_search(query).is_some() {
            return Ok(FastPathDecision::Scan {
                reason: "similar_to/hybrid fija los candidatos desde el índice vectorial",
            });
        }
        let Some(filter) = &query.filter else {
            return Ok(FastPathDecision::Scan { reason: "sin cláusula WHERE" });
        };
        let Some(cond) = self.extract_seed_condition(&filter.condition) else {
            return Ok(FastPathDecision::Scan {
                reason: "la condición no es `var.prop = literal` ni `var.prop in [...]` (ni un AND que los contenga)",
            });
        };
        let variable = cond.variable().to_string();
        // `prop(n, 'id')` es la propiedad guardada: va al índice como
        // cualquier otra, no a la lectura por id (#495).
        let stored = crate::query::nql::reserved::is_stored_ref(cond.property());
        let property = crate::query::nql::reserved::stored_key(cond.property()).to_string();
        let Some(pattern) = query.from.patterns.first() else {
            return Ok(FastPathDecision::Scan { reason: "FROM sin patrones" });
        };
        let Some(PatternElement::Node(node_pattern)) = pattern.elements.first() else {
            return Ok(FastPathDecision::Scan { reason: "el patrón no inicia con un nodo" });
        };
        let Some(label) = &node_pattern.label else {
            return Ok(FastPathDecision::Scan { reason: "nodo sin label (full scan)" });
        };
        if Some(&variable) != node_pattern.variable.as_ref() {
            return Ok(FastPathDecision::Scan {
                reason: "la variable del WHERE no es la del patrón",
            });
        }
        // `id` no es una propiedad (no está en ningún índice): se resuelve
        // por lectura puntual, antes de mirar índices.
        // `n.label` es la etiqueta del sistema: un índice sobre una propiedad
        // guardada `label` no la responde (#495).
        if property == "label" && !stored {
            return Ok(FastPathDecision::Scan {
                reason: "`label` es la etiqueta del nodo, no una propiedad indexada",
            });
        }
        if property == "id" && !stored {
            let literals: Vec<&PropertyValue> = match &cond {
                SeedCondition::Eq { value, .. } => vec![value],
                SeedCondition::In { values, .. } => values.iter().collect(),
            };
            let mut ids = Vec::with_capacity(literals.len());
            let mut non_uuid = 0usize;
            for v in literals {
                match v {
                    PropertyValue::String(s) => match s.parse::<NodeId>() {
                        Ok(id) => ids.push(id),
                        Err(_) => non_uuid += 1,
                    },
                    _ => non_uuid += 1,
                }
            }
            return Ok(FastPathDecision::IdLookup { label: label.clone(), ids, non_uuid });
        }
        let index = self.graph.equality_index_info(label, &property).await;
        Ok(match cond {
            SeedCondition::Eq { value, .. } => FastPathDecision::Attempt { label: label.clone(), property, value, index },
            SeedCondition::In { values, .. } => FastPathDecision::IndexIn { label: label.clone(), property, values, index },
        })
    }

    /// Ids con los que el WHERE siembra la variable origen del patrón
    /// (`where c.id = "…"` o `c.id in [...]`, también dentro de un AND raíz),
    /// o `None` si no hay tal condición.
    fn pattern_seed_ids(&self, query: &Query, source_pattern: &NodePattern) -> Option<Vec<NodeId>> {
        let cond = self.extract_seed_condition(&query.filter.as_ref()?.condition)?;
        if cond.property() != "id" || Some(cond.variable()) != source_pattern.variable.as_deref() {
            return None;
        }
        let literals: Vec<&PropertyValue> = match &cond {
            SeedCondition::Eq { value, .. } => vec![value],
            SeedCondition::In { values, .. } => values.iter().collect(),
        };
        Some(
            literals
                .into_iter()
                .filter_map(|v| match v {
                    PropertyValue::String(s) => s.parse::<NodeId>().ok(),
                    _ => None,
                })
                .collect(),
        )
    }

    /// Las igualdades que pueden sembrar el nodo origen desde un índice
    /// (#555), en orden de preferencia: las del WHERE y después las del
    /// patrón en línea, por clave. Cada una es `(propiedad guardada,
    /// valores, viene del WHERE)`.
    ///
    /// Las del WHERE salen de `ExpansionFilters::of_var`: son las
    /// conjunciones que cada camino ya aplica al nodo origen en cuanto lo
    /// lee, antes que cualquier otra parte del WHERE. Sembrar con una de
    /// ellas deja fuera exactamente los nodos que ese filtro descartaría,
    /// así que no cambia filas, orden ni errores. Con la VM de caminos esos
    /// filtros no se aplican (el WHERE usa otro evaluador) y no se siembra
    /// desde el WHERE. El patrón en línea siempre se comprueba al leer.
    ///
    /// Solo valores escalares: el índice y `=` coinciden en ellos (#540).
    /// Una lista u objeto, o una clave del sistema (`id`, `label`), se queda
    /// con el scan.
    fn index_seed_conditions(&self, query: &Query, source: &NodePattern) -> Vec<(String, Vec<PropertyValue>, bool)> {
        use crate::query::nql::reserved::{NODE_RESERVED, is_stored_ref, stored_key};
        let scalar = |v: &PropertyValue| {
            matches!(
                v,
                PropertyValue::Null | PropertyValue::Bool(_) | PropertyValue::Int(_) | PropertyValue::Float(_) | PropertyValue::String(_)
            )
        };
        let mut out = Vec::new();
        if let Some(var) = source.variable.as_deref()
            && !self.query_uses_quoted_path_vm(query)
        {
            let filters = ExpansionFilters::of(query);
            for part in filters.of_var(var) {
                let Some(cond) = self.extract_seed_condition(part) else { continue };
                let property = cond.property();
                if cond.variable() != var || (!is_stored_ref(property) && NODE_RESERVED.contains(&property)) {
                    continue;
                }
                let property = stored_key(property).to_string();
                let values = match cond {
                    SeedCondition::Eq { value, .. } => vec![value],
                    SeedCondition::In { values, .. } => values,
                };
                if values.iter().all(scalar) {
                    out.push((property, values, true));
                }
            }
        }
        let mut inline: Vec<_> = source.properties.iter().collect();
        inline.sort_unstable_by(|a, b| a.0.cmp(b.0));
        for (key, value) in inline {
            if !NODE_RESERVED.contains(&key.as_str()) && scalar(value) {
                out.push((key.clone(), vec![value.clone()], false));
            }
        }
        out
    }

    /// La semilla del nodo origen desde un índice de igualdad: la primera de
    /// [`Self::index_seed_conditions`] cuya propiedad tiene índice hash o
    /// btree en la etiqueta del origen.
    ///
    /// Si ese índice no da ningún candidato, o falla, no hay semilla y el
    /// patrón recorre la etiqueta, como la consulta de un nodo con índice
    /// (`Attempt`): el scan confirma el cero en vez de creerle al índice.
    async fn index_seed_lookup(&self, query: &Query, source: &NodePattern) -> SeedLookup {
        let Some(label) = source.label.as_deref() else { return SeedLookup::NoIndex };
        for (property, values, from_where) in self.index_seed_conditions(query, source) {
            match self.graph.equality_seed_ids(label, &property, &values).await {
                Ok(None) => continue,
                Ok(Some((index, ids))) if ids.is_empty() => return SeedLookup::Empty(index),
                Ok(Some((index, ids))) => return SeedLookup::Seed(IndexSeed { index, property, ids, from_where }),
                Err(e) => {
                    log::warn!("❌ Index seed lookup failed: {e}, falling back to scan");
                    return SeedLookup::Failed;
                }
            }
        }
        SeedLookup::NoIndex
    }

    /// [`Self::index_seed_lookup`] si da una semilla.
    async fn index_seed(&self, query: &Query, source: &NodePattern) -> Option<IndexSeed> {
        match self.index_seed_lookup(query, source).await {
            SeedLookup::Seed(seed) => Some(seed),
            _ => None,
        }
    }

    /// Los nodos de una semilla por índice, en lotes y en orden de id, con
    /// la etiqueta y la regla de nodos de clase del patrón.
    fn index_seed_stream(&self, seed: IndexSeed, source: &NodePattern) -> Box<dyn operators::NodeStream + 'a> {
        log::info!("🚀 Pattern pipeline seeded by index {}: {} candidates", seed.index, seed.ids.len());
        let stream = Box::new(operators::IdsNodesStream::new(Arc::new(self.graph.clone()), seed.ids, 512));
        let (rule, pattern) = (self.class_rule(), source.clone());
        Box::new(operators::FilterNodesStream::new(stream, move |n| {
            Ok(pattern.label.as_deref().is_none_or(|l| l == n.label) && rule.admits_pattern(&pattern, n))
        }))
    }

    /// Fuente del pipeline de patrones: si el WHERE fija el id del nodo
    /// origen, arranca de esos nodos (lectura puntual + filtro de etiqueta)
    /// en vez de recorrer la etiqueta entera. Es la consulta canónica de un
    /// GraphRAG (`(c:Chunk)-[:MENTIONS]->(e) where c.id in [...]`): con 100k
    /// chunks pasaba de segundos a milisegundos. El WHERE se sigue evaluando
    /// sobre cada match, así que sembrar no cambia el resultado.
    async fn seeded_source_stream(
        &self,
        query: &Query,
        source_pattern: &NodePattern,
    ) -> Result<Box<dyn operators::NodeStream + 'a>> {
        // El universo (#494) filtra cualquier fuente: semillas por id, scan.
        let stream = self.unscoped_source_stream(query, source_pattern).await?;
        Ok(self.scoped_nodes(stream))
    }

    async fn unscoped_source_stream(
        &self,
        query: &Query,
        source_pattern: &NodePattern,
    ) -> Result<Box<dyn operators::NodeStream + 'a>> {
        // `similar_to`/`hybrid` (0.6.9): los candidatos del índice, en orden
        // de score, son la fuente del patrón — buscar y expandir en una sola
        // consulta. El validador garantiza que la variable buscada es la del
        // nodo origen; se re-comprueba aquí por si la consulta no pasó por él.
        #[cfg(feature = "embeddings-index")]
        if let Some(kind) = where_vector_search(query) {
            let searched = vector_search_variable(query);
            if searched.as_deref() != source_pattern.variable.as_deref() {
                return Err(NopalError::SemanticError(format!(
                    "{kind}: `{}` must be the first node of the pattern (write the pattern starting from the searched variable)",
                    searched.unwrap_or_default()
                )));
            }
            let nodes: Vec<Node> = self
                .vector_search_candidates(query)
                .await?
                .unwrap_or_default()
                .into_iter()
                .filter(|n| source_pattern.label.as_deref().is_none_or(|l| l == n.label))
                .filter(|n| self.class_rule().admits_pattern(source_pattern, n))
                .collect();
            log::info!("🚀 Pattern pipeline seeded by vector search: {} nodes", nodes.len());
            return Ok(Box::new(operators::VecNodesStream::new(nodes)));
        }
        if let Some(ids) = self.pattern_seed_ids(query, source_pattern) {
            let nodes: Vec<Node> = self
                .graph
                .get_nodes(&ids)
                .await?
                .into_iter()
                .flatten()
                .filter(|n| source_pattern.label.as_deref().is_none_or(|l| l == n.label))
                .filter(|n| self.class_rule().admits_pattern(source_pattern, n))
                .collect();
            log::info!("🚀 Pattern pipeline seeded by id: {} nodes", nodes.len());
            return Ok(Box::new(operators::VecNodesStream::new(nodes)));
        }
        if let Some(seed) = self.index_seed(query, source_pattern).await {
            return Ok(self.index_seed_stream(seed, source_pattern));
        }
        let stream = operators::scan_nodes_stream(self.graph, source_pattern.label.as_deref()).await?;
        if source_pattern.label.is_none() {
            return Ok(stream);
        }
        let (rule, pattern) = (self.class_rule(), source_pattern.clone());
        Ok(Box::new(operators::FilterNodesStream::new(stream, move |n| Ok(rule.admits_pattern(&pattern, n)))))
    }

    /// Los predicados del WHERE sobre el nodo origen de un patrón de un salto
    /// que se pueden evaluar antes de expandir, unidos con `and`: los de
    /// `ExpansionFilters` (comparaciones `v.p op literal` de una sola
    /// variable). Los de algoritmo por nodo (`degree(e) > 3`) no entran: el
    /// pipeline los evalúa después de proyectar.
    fn one_hop_source_filter(&self, query: &Query, source: &NodePattern) -> Option<(String, Expression)> {
        let var = source.variable.as_deref()?;
        if self.query_uses_quoted_path_vm(query) {
            return None;
        }
        let filters = ExpansionFilters::of(query);
        let expr = filters.of_var(var).iter().cloned().reduce(|left, right| Expression::BinaryOp {
            left: Box::new(left),
            op: BinaryOperator::And,
            right: Box::new(right),
        })?;
        Some((var.to_string(), expr))
    }

    /// Condición del WHERE que puede sembrar el conjunto de candidatos:
    /// `var.prop = literal`, `var.prop in [literales]`, o cualquiera de las
    /// dos dentro de un `AND` raíz (el resto del WHERE se re-aplica entero
    /// sobre los candidatos en `apply_remaining_filters`, así que sembrar
    /// con un lado es correcto). Nunca desciende en `OR` ni usa `NOT IN`.
    /// Con dos candidatos prefiere `id` (lectura puntual sin índice).
    fn extract_seed_condition(&self, expr: &Expression) -> Option<SeedCondition> {
        match expr {
            Expression::BinaryOp { left, op, right } => match op {
                BinaryOperator::Eq => match (&**left, &**right) {
                    (Expression::Property { variable, property }, Expression::Literal(value)) => Some(SeedCondition::Eq {
                        variable: variable.clone(),
                        property: property.clone(),
                        value: value.clone(),
                    }),
                    _ => None,
                },
                BinaryOperator::In => match (&**left, &**right) {
                    (Expression::Property { variable, property }, Expression::Literal(PropertyValue::List(values))) => {
                        Some(SeedCondition::In {
                            variable: variable.clone(),
                            property: property.clone(),
                            values: values.clone(),
                        })
                    }
                    _ => None,
                },
                BinaryOperator::And => {
                    let l = self.extract_seed_condition(left);
                    let r = self.extract_seed_condition(right);
                    match (l, r) {
                        (Some(a), Some(b)) => Some(if b.property() == "id" && a.property() != "id" { b } else { a }),
                        (Some(a), None) | (None, Some(a)) => Some(a),
                        (None, None) => None,
                    }
                }
                _ => None,
            },
            _ => None,
        }
    }

    /// Lo que pasa después de tener los candidatos filtrados de un
    /// fast-path: proyección, DISTINCT, ORDER BY, LIMIT/OFFSET.
    async fn finish_fast_path(&self, filtered: Vec<Node>, query: &Query) -> Result<QueryResult> {
        // P2: Inject ORDER BY extras
        let order_by_extras = self.extract_order_by_extras(query);
        let mut result = self.project_result_with_extras(filtered, query, &order_by_extras).await?;

        self.apply_distinct_if_needed(&mut result, &query.find);

        if let Some(order_by) = &query.order_by {
            self.apply_order_by(&mut result, order_by)?;
        }

        if let Some(limit) = &query.limit {
            let offset = limit.offset.unwrap_or(0);
            result.rows = result.rows.into_iter().skip(offset).take(limit.limit).collect();
        }

        if !order_by_extras.is_empty() {
            self.strip_extra_columns(&mut result, &order_by_extras);
        }

        log::info!("🎯 Returning {} results from fast path", result.len());
        Ok(result)
    }

    /// Apply remaining filters after index lookup
    /// For now, just returns the nodes as-is
    /// TODO: Implement proper filtering for complex conditions
    fn apply_remaining_filters(
        &self,
        mut nodes: Vec<Node>,
        query: &Query,
    ) -> Result<Vec<Node>> {
        if let Some(PatternElement::Node(pattern)) = query.from.patterns.first().and_then(|p| p.elements.first()) {
            let rule = self.class_rule();
            nodes.retain(|n| rule.admits_pattern(pattern, n));
        }
        // Los caminos rápidos (id, índice) también quedan en el universo.
        nodes.retain(|n| self.scope_admits_node(&n.id));
        let root_variable = query.from.patterns.first()
            .and_then(|p| p.elements.first())
            .and_then(|e| match e {
                PatternElement::Node(n) => n.variable.as_deref().or(Some("n")),
                _ => None,
            })
            .unwrap_or("n");

        // Apply WHERE conditions that weren't handled by the index lookup
        // The index handled the equality condition; apply remaining filter conditions
        if let Some(filter) = &query.filter {
            Ok(self.apply_filter(nodes, &filter.condition, root_variable)?)
        } else {
            Ok(nodes)
        }
    }

    /// Execute query with pattern matching (relationships)
    async fn execute_pattern_query(&self, query: Query) -> Result<QueryResult> {
        log::info!("Executing streaming pattern matching query");

        if query.from.patterns.len() > 1 {
            return self.execute_multi_pattern_query(query).await;
        }

        // Extract pattern
        let pattern = &query.from.patterns[0];

        if pattern.elements.len() < 3 {
            return Err(NopalError::QueryExecutionError(
                "Pattern must have at least: node -> rel -> node".into()
            ));
        }

        let execution_mode = self.determine_execution_mode(&query, pattern);
        log::debug!(
            "Pattern query execution mode selected: {:?}",
            execution_mode
        );

        if execution_mode == ExecutionMode::LinearBindings {
            // Two hops are seeded through the linear executor (#231): the
            // candidates replace the label scan and `score(a)` travels with
            // each expanded row. Anything else that lands here with a search
            // (longer chains, quantifiers, path functions) is rejected: the
            // predicate would pass as `true` and the query return everything.
            if let Some(kind) = where_vector_search(&query) {
                let two_plain_hops = pattern.elements.len() == 5
                    && !pattern
                        .elements
                        .iter()
                        .any(|e| matches!(e, PatternElement::Relationship(r) if r.quantifier.is_some()))
                    && !self.query_uses_path_metadata(&query)
                    && !self.query_uses_quoted_path_vm(&query)
                    && !projections_contain_path_reducer(&query.find.projections)
                    && !query.filter.as_ref().is_some_and(|f| {
                        expr_contains_path_reducer(&f.condition)
                            || expr_contains_path_semantic_filter(&f.condition)
                            || expr_contains_path_embedding_fn(&f.condition)
                    });
                if !two_plain_hops {
                    return Err(NopalError::SemanticError(format!(
                        "{kind}: only one or two hops `(a)-[:T1]->(b)-[:T2]->(c)` without quantifiers or path functions can be expanded from the search"
                    )));
                }
            }
            let pattern = pattern.clone();
            return self.execute_linear_multihop_pattern_query(query, &pattern).await;
        }

        // 1. Establish source stream
        let source_pattern = match &pattern.elements[0] {
            PatternElement::Node(n) => n,
            _ => return Err(NopalError::QueryExecutionError("Pattern must start with node".into())),
        };
        let mut source_stream = self.seeded_source_stream(&query, source_pattern).await?;

        // Apply inline property map filter for source node pattern, e.g. `(a:Person {active: true})`.
        // The label is already handled by scan_nodes_stream; properties need an explicit post-filter.
        if !source_pattern.properties.is_empty() {
            let props = source_pattern.properties.clone();
            source_stream = Box::new(operators::FilterNodesStream::new(
                source_stream,
                move |node| Ok(props.iter().all(|(k, v)| node.properties.get(k).is_some_and(|x| x.same_value(v)))),
            ));
        }

        // Los predicados del WHERE que solo leen el origen se aplican antes
        // de expandir (#389), como en el camino de varios saltos (#214 fase
        // 2b): un origen que no los cumple no lee sus aristas. El WHERE
        // entero se re-aplica a cada fila, así que las filas son las mismas.
        if let Some((var, expr)) = self.one_hop_source_filter(&query, source_pattern) {
            source_stream = operators::filter_stream_from_expr(source_stream, std::sync::Arc::new(expr), var);
        }

        // 2. Setup Traversal
        let rel_pattern = match &pattern.elements[1] {
            PatternElement::Relationship(r) => r,
            _ => return Err(NopalError::QueryExecutionError("Expected relationship after node".into())),
        };

        let target_pattern = match &pattern.elements[2] {
            PatternElement::Node(n) => n,
            _ => return Err(NopalError::QueryExecutionError("Expected node after relationship".into())),
        };

        // Construir TraverseStream con pushdown sobre:
        //   - label + properties del nodo destino
        //   - properties inline de la arista, e.g. -[r:TRANS {amount: 1000}]->
        let mut pattern_stream: Box<dyn operators::PatternMatchStream + 'a> = Box::new(
            operators::TraverseStream::new(
                self.graph,
                source_stream,
                rel_pattern.rel_types.clone(),
                target_pattern.label.clone(),
                target_pattern.properties.clone(),
            )
            .with_edge_properties(rel_pattern.properties.clone())
            .with_direction(rel_pattern.direction.clone())
            .with_target_classes(self.class_rule().includes(target_pattern.variable.as_deref()))
            .with_scope(self.scope.clone()),
        );

        // 3. Resolve pattern variables (with fallback inference for parser edge cases).
        let edge_var = rel_pattern.variable.clone();
        let (source_var, target_var) = self.resolve_pattern_vars_for_query(
            source_pattern.variable.as_deref(),
            target_pattern.variable.as_deref(),
            edge_var.as_deref(),
            &query,
        );

        // `(a)-[:T]->(a)`: la misma variable en los dos extremos es un
        // self-loop, no dos nodos cualesquiera (#293).
        if let (Some(s), Some(t)) = (&source_pattern.variable, &target_pattern.variable)
            && s == t {
                pattern_stream = Box::new(operators::FilterPatternStream::new(
                    pattern_stream,
                    |m| Ok(m.source.id == m.target.id),
                ));
            }

        // Bug 1 fix: detect if WHERE contains per-node algorithm predicates
        // (degree, pagerank, ...). These cannot be evaluated by the streaming
        // pattern filter (which has no access to the global algo cache), so
        // we extract them as a post-projection row filter where the algo
        // cache is available. Non-algo predicates still run during streaming
        // for early filtering.
        let where_post_filter: Option<Expression> = query.filter.as_ref()
            .and_then(|f| extract_algorithm_predicates(&f.condition));

        if let Some(filter) = &query.filter {
            // If the entire WHERE is algorithm-only, skip stream-time filter.
            // Otherwise, push down everything that is not algo-related.
            let stream_pred = if where_post_filter.is_some() {
                strip_algorithm_predicates(&filter.condition)
            } else {
                Some(filter.condition.clone())
            };
            if let Some(expr) = stream_pred {
                pattern_stream = operators::filter_pattern_stream_from_expr(
                    pattern_stream,
                    std::sync::Arc::new(expr),
                    source_var.clone(),
                    target_var.clone(),
                );
            }
        }

        log::debug!("Streaming pattern matches ready");

        // 4. Handle Aggregations (Transition: collect matches for aggregation logic)
        //
        // Solo enrutamos al engine de agregaciones si hay agregaciones reales
        // (count/sum/avg/min/max) o GROUP BY explícito. Las funciones algorítmicas
        // por sí solas (degree, pagerank, etc.) NO disparan el aggregation path —
        // se manejan en el regular pattern path con post-projection algo lookup
        // (Bug 2: emitían NULL al colapsar matches en una sola fila).
        if has_real_aggregations(&query.find.projections) || query.group_by.is_some() {
            let mut matches = Vec::new();
            while let Some(m) = pattern_stream.next().await? {
                matches.push(m);
            }
            let edge_var = rel_pattern.variable.as_deref();
            // Bug 3 fix: pre-compute algorithm cache so HAVING/projections
            // referencing degree(), pagerank(), etc. resolve correctly.
            // Sin algoritmos no hay nada que pre-calcular: leer el grafo
            // entero aquí costaba con el grafo, no con la consulta (#553).
            let agg_algo_cache = if query_names_algorithms(&query) {
                let all_nodes = self.graph.get_all_nodes().await?;
                precompute_for_query(self.graph, &all_nodes, &query, self.scope.as_deref()).await?
            } else {
                aggregations::AlgoResults::default()
            };
            // Los predicados con algoritmos del WHERE no corren en el stream;
            // sin aplicarlos aquí la agregación contaba también los matches
            // que no los cumplen (#438), como el camino de un nodo antes de #294.
            if let Some(post_expr) = &where_post_filter {
                try_retain(&mut matches, |m| {
                    value_ops::condition(post_expr, &mut |e| match e {
                        Expression::FunctionCall { name, args } if e.is_algorithm() => {
                            let node = match args.first() {
                                Some(Expression::Property { variable, property }) if property.is_empty() => {
                                    if *variable == source_var { Some(&m.source) }
                                    else if *variable == target_var { Some(&m.target) }
                                    else { None }
                                }
                                _ => None,
                            };
                            Ok(node.and_then(|n| algo_condition_value(name, &n.id, &agg_algo_cache)))
                        }
                        _ => operators::eval_pattern_expression(m, e, &source_var, &target_var),
                    })
                })?;
            }
            let mut result = self.execute_pattern_aggregations(
                &matches,
                &query,
                &source_var,
                &target_var,
                edge_var,
                &agg_algo_cache,
            )?;
            self.apply_distinct_if_needed(&mut result, &query.find);

            if let Some(order_by) = &query.order_by {
                self.apply_order_by(&mut result, order_by)?;
            }
            if let Some(limit) = &query.limit {
                let offset = limit.offset.unwrap_or(0);
                result.rows = result.rows.into_iter()
                    .skip(offset)
                    .take(limit.limit)
                    .collect();
            }
            return Ok(result);
        }

        // 5. Projection (Non-aggregation path)
        // Keep internal projection keys separate from output column names so
        // aliases can be applied after streaming rows are materialized.
        let mut projection_strings: Vec<String> = query.find.projections.iter()
            .filter_map(|p| match p {
                Projection::Wildcard => Some("*".into()),
                Projection::All(var) => Some(format!("{}.*", var)),
                Projection::Expression { expr, .. } => {
                    if let Expression::Property { variable, property } = expr {
                        Some(property_projection_key(variable, property))
                    } else if let Expression::FunctionCall { name, args } = expr {
                        if name.eq_ignore_ascii_case("all") && args.len() == 1 {
                            if let Expression::Property { variable, property } = &args[0]
                                && property.is_empty() {
                                    Some(format!("{}.*", variable))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }
            })
            .collect();

        let order_by_extras = self.extract_order_by_extras(&query);
        for extra in &order_by_extras {
            if !projection_strings.contains(extra) {
                projection_strings.push(extra.clone());
            }
        }

        // Bug 2 fix: collect algorithm function projections so we can resolve
        // them per-row after streaming. We need each algo's source variable's
        // `.id` in projection_strings to look up the node in the algo cache.
        let algo_projs: Vec<(String, String, String)> = query.find.projections.iter()
            .filter_map(|p| match p {
                Projection::Expression { expr, alias } if expr.is_algorithm() => {
                    let (name, var) = match expr {
                        Expression::FunctionCall { name, args } => {
                            let v = match args.first() {
                                Some(Expression::Property { variable, property })
                                    if property.is_empty() => variable.clone(),
                                _ => return None,
                            };
                            (name.clone(), v)
                        }
                        _ => return None,
                    };
                    let lower = name.to_lowercase();
                    let default_key = format!("{}({})", lower, var);
                    let key = alias.clone().unwrap_or(default_key);
                    Some((key, name.clone(), var))
                }
                _ => None,
            })
            .collect();

        // Track which `<var>.id` keys we added solely to support algo lookup,
        // so we can strip them from the final result.
        let mut algo_extra_id_keys: Vec<String> = Vec::new();
        for (_, _, var) in &algo_projs {
            let id_key = format!("{}.id", var);
            if !projection_strings.contains(&id_key) {
                projection_strings.push(id_key.clone());
                algo_extra_id_keys.push(id_key);
            }
        }
        // `score(var)` (#174c) también se resuelve por el id del nodo.
        for (_, var, _) in score_projections(&query) {
            let id_key = format!("{var}.id");
            if !projection_strings.contains(&id_key) {
                projection_strings.push(id_key.clone());
                algo_extra_id_keys.push(id_key);
            }
        }
        // El post-filter de algoritmos del WHERE lee de la fila `var.id` y
        // las propiedades que cite, aunque no se proyecten (#438).
        if let Some(expr) = &where_post_filter {
            let mut keys = Vec::new();
            post_filter_row_keys(expr, &mut keys);
            algo_extra_id_keys.extend(add_aux_keys(&mut projection_strings, &keys));
        }

        let mut row_stream = operators::ProjectPatternStream::new(
            pattern_stream,
            source_var.clone(),
            target_var.clone(),
            edge_var,
            projection_strings,
        );

        // 6. Collect result rows
        // Optimization: if there is no ORDER BY, apply LIMIT/OFFSET while streaming.
        // Not with DISTINCT: the limit counts distinct rows, so it applies
        // after deduplicating (until 0.8.3 `find distinct … limit 3` could
        // stop after three duplicates and return one row). Nor with
        // algorithm predicates in the WHERE: they filter after projecting,
        // and the limit counts the rows that pass them (#438).
        let limit_after = query.order_by.is_some() || query.find.distinct
            || where_post_filter.is_some();
        let mut rows = Vec::new();
        if !limit_after {
            let (offset, take_limit) = if let Some(limit) = &query.limit {
                (limit.offset.unwrap_or(0), limit.limit)
            } else {
                (0, usize::MAX)
            };

            let mut skipped = 0usize;
            while let Some(row) = row_stream.next().await? {
                if skipped < offset {
                    skipped += 1;
                    continue;
                }
                if rows.len() >= take_limit {
                    break;
                }
                rows.push(row);
            }
        } else {
            while let Some(row) = row_stream.next().await? {
                rows.push(row);
            }
        }

        // Determine final output columns for QueryResult
        let mut column_names: Vec<String> = query.find.projections.iter()
            .filter_map(|p| match p {
                Projection::Wildcard => Some("*".into()),
                Projection::All(var) => Some(format!("{}.*", var)),
                Projection::Expression { expr, alias } => {
                    if let Some(a) = alias {
                        Some(a.clone())
                    } else if let Expression::Property { variable, property } = expr {
                        Some(property_projection_key(variable, property))
                    } else if let Expression::FunctionCall { name, args } = expr {
                        if name.eq_ignore_ascii_case("all") && args.len() == 1 {
                            if let Expression::Property { variable, property } = &args[0]
                                && property.is_empty() {
                                    Some(format!("{}.*", variable))
                            } else {
                                None
                            }
                        } else if expr.is_algorithm() {
                            // Algorithm function without alias: use canonical
                            // form `<name>(<var>)`. Bug 2 fix.
                            let var = match args.first() {
                                Some(Expression::Property { variable, property })
                                    if property.is_empty() => variable.clone(),
                                _ => return None,
                            };
                            Some(format!("{}({})", name.to_lowercase(), var))
                        } else {
                            score_column(name, args)
                        }
                    } else {
                        None
                    }
                }
            })
            .collect();
        
        for extra in &order_by_extras {
            if !column_names.contains(extra) {
                column_names.push(extra.clone());
            }
        }
        let score_projs = score_projections(&query);

        let alias_pairs: Vec<(String, String)> = query.find.projections.iter()
            .filter_map(|projection| match projection {
                Projection::Expression {
                    expr: Expression::Property { variable, property },
                    alias: Some(alias),
                } => Some((property_projection_key(variable, property), alias.clone())),
                _ => None,
            })
            .collect();

        if !alias_pairs.is_empty() {
            for row in &mut rows {
                for (from, to) in &alias_pairs {
                    if let Some(value) = row.values.get(from).cloned() {
                        row.values.insert(to.clone(), value);
                    }
                }
            }
        }

        // Bug 2 fix: resolve algorithm function values per row using the
        // pre-computed algorithm cache. Cache is shared with Bug 1's WHERE
        // post-filter so we only compute once.
        let need_algo_cache = !algo_projs.is_empty() || where_post_filter.is_some();
        let row_algo_cache = if need_algo_cache {
            let all_nodes = self.graph.get_all_nodes().await?;
            Some(precompute_for_query(self.graph, &all_nodes, &query, self.scope.as_deref()).await?)
        } else {
            None
        };
        if !algo_projs.is_empty()
            && let Some(cache) = row_algo_cache.as_ref()
        {
            for row in &mut rows {
                for (output_key, fn_name, var) in &algo_projs {
                    let id_key = format!("{}.id", var);
                    if let Some(PropertyValue::String(id_str)) = row.values.get(&id_key)
                        && let Ok(node_id) = uuid::Uuid::parse_str(id_str)
                    {
                        let val = lookup_algo_value(fn_name, &node_id, cache);
                        row.values.insert(output_key.clone(), val);
                    }
                }
            }
        }

        // Bug 1 fix: apply algorithm-bearing WHERE predicates as a post-filter
        // using the algo cache and the resolved row values.
        if let (Some(post_expr), Some(cache)) = (where_post_filter.as_ref(), row_algo_cache.as_ref()) {
            try_retain(&mut rows, |row| {
                eval_row_condition_with_algo(row, post_expr, &source_var, &target_var, cache)
            })?;
        }

        self.inject_scores(&mut rows, &score_projs);

        if !algo_extra_id_keys.is_empty() {
            for row in &mut rows {
                for key in &algo_extra_id_keys {
                    row.values.remove(key);
                }
            }
        }

        let mut result = QueryResult::new(column_names);
        result.rows = rows;

        self.apply_distinct_if_needed(&mut result, &query.find);

        // 7. Post-processing (ORDER BY, LIMIT, STRIP)
        if let Some(order_by) = &query.order_by {
            self.apply_order_by(&mut result, order_by)?;
        }

        if limit_after && let Some(limit) = &query.limit {
            let offset = limit.offset.unwrap_or(0);
            result.rows = result.rows.into_iter()
                .skip(offset)
                .take(limit.limit)
                .collect();
        }

        if !order_by_extras.is_empty() {
            self.strip_extra_columns(&mut result, &order_by_extras);
        }

        log::info!("Pattern query execution complete: {} rows", result.len());

        Ok(result)
    }

    fn determine_execution_mode(&self, query: &Query, pattern: &Pattern) -> ExecutionMode {
        // `path(a, b)` se calcula sobre las ligaduras (#416).
        if pattern.elements.len() > 3 || query_uses_path_calls(query) {
            return ExecutionMode::LinearBindings;
        }

        if self.query_uses_path_metadata(query) {
            return ExecutionMode::LinearBindings;
        }

        let rel_has_quantifier = matches!(
            &pattern.elements[1],
            PatternElement::Relationship(r) if r.quantifier.is_some()
        );
        if rel_has_quantifier {
            return ExecutionMode::LinearBindings;
        }

        let uses_path_reducers = projections_contain_path_reducer(&query.find.projections)
            || query
                .filter
                .as_ref()
                .is_some_and(|f| expr_contains_path_reducer(&f.condition));
        if uses_path_reducers {
            return ExecutionMode::LinearBindings;
        }

        let uses_path_semantic_filters = query
            .filter
            .as_ref()
            .is_some_and(|f| expr_contains_path_semantic_filter(&f.condition));
        if uses_path_semantic_filters {
            return ExecutionMode::LinearBindings;
        }

        let uses_path_embeddings = query.find.projections.iter().any(|p| match p {
            Projection::Expression { expr, .. } => expr_contains_path_embedding_fn(expr),
            _ => false,
        }) || query
            .filter
            .as_ref()
            .is_some_and(|f| expr_contains_path_embedding_fn(&f.condition));
        if uses_path_embeddings {
            return ExecutionMode::LinearBindings;
        }

        if self.query_uses_quoted_path_vm(query) {
            return ExecutionMode::LinearBindings;
        }

        ExecutionMode::FastTraverse
    }

    async fn execute_multi_pattern_query(&self, query: Query) -> Result<QueryResult> {
        if projections_contain_path_reducer(&query.find.projections)
            || query.filter.as_ref().map(|f| expr_contains_path_reducer(&f.condition)).unwrap_or(false)
        {
            return Err(NopalError::QueryExecutionError(
                "Path reducers (path_sum, path_min, path_max, path_avg) are not supported in multi-pattern queries in Path Queries F3".into()
            ));
        }

        if query
            .filter
            .as_ref()
            .is_some_and(|f| expr_contains_path_semantic_filter(&f.condition))
        {
            return Err(NopalError::QueryExecutionError(
                "Semantic path filters are not supported in multi-pattern queries in Path Queries F4-D.1".into()
            ));
        }

        if query.find.projections.iter().any(|p| match p {
            Projection::Expression { expr, .. } => expr_contains_path_embedding_fn(expr),
            _ => false,
        }) || query
            .filter
            .as_ref()
            .is_some_and(|f| expr_contains_path_embedding_fn(&f.condition))
        {
            return Err(NopalError::QueryExecutionError(
                "Path embedding functions are not supported in multi-pattern queries in Path Queries F4-D".into()
            ));
        }

        if query.return_expr.is_some() {
            return Err(NopalError::QueryExecutionError(
                "RETURN clause is not supported in multi-pattern queries in Path Queries F4-C".into()
            ));
        }

        if self.query_uses_quoted_path_vm(&query) {
            return Err(NopalError::QueryExecutionError(
                "INIT/GATHER/path_eval are not supported in multi-pattern queries in Path Queries F4-B".into()
            ));
        }

        if query.from.patterns.is_empty() {
            return Err(NopalError::QueryExecutionError("No patterns in FROM clause".into()));
        }

        // Las partes del `where` se aplican en cuanto sus variables están
        // ligadas (#349): una fila combinada que no las cumple no se guarda.
        // Hasta 0.10.5 se guardaba el producto entero y se filtraba al
        // final: `from (a:X), (b:X) where … limit 10` sobre 2000 nodos
        // ocupaba 10 GB. El `where` completo se vuelve a aplicar al final.
        let sets = self.multi_pattern_sets(&query).await?;
        let mut joined_bindings = self.join_pattern_sets(&query, sets)?;
        self.attach_path_values(&query, &mut joined_bindings).await?;

        if is_aggregate_query(&query) {
            return self.aggregate_bindings(joined_bindings, &query);
        }
        self.build_query_result_from_bindings(joined_bindings, &query)
    }

    /// Las filas de cada patrón del `from`, en su orden. Con una búsqueda
    /// (#384), los demás patrones se leen sin ella, el grupo que llega a la
    /// variable buscada fija el universo, y el primer patrón se siembra con
    /// la búsqueda dentro de ese universo.
    async fn multi_pattern_sets(&self, query: &Query) -> Result<Vec<Vec<LinearPatternBinding>>> {
        #[cfg(feature = "embeddings-index")]
        if let Some(var) = vector_search_variable(query) {
            let others = without_searches(query, &var);
            let mut sets = self.extra_pattern_sets(query, &others, &var).await?;
            let universe = self.pattern_universe_of(query, &var, &sets)?.map(|(ids, _)| (var.clone(), ids));
            *self.pattern_universe.lock().unwrap_or_else(|e| e.into_inner()) = universe;
            let first = self.execute_pattern_bindings(query, &query.from.patterns[0]).await;
            *self.pattern_universe.lock().unwrap_or_else(|e| e.into_inner()) = None;
            sets[0] = first?;
            // Para la unión, los patrones extra que empiezan en `var` se leen
            // desde las semillas (#388): las filas de las demás nunca se unen.
            let seeded: Vec<usize> =
                (1..sets.len()).filter(|&p| seedable_from(&query.from.patterns[p], &var)).collect();
            if !seeded.is_empty() {
                let mut seen = HashSet::new();
                let seeds: Vec<NodeId> = sets[0]
                    .iter()
                    .filter_map(|b| b.node_vars.get(&var).map(|n| n.id))
                    .filter(|id| seen.insert(*id))
                    .collect();
                let from_seeds = with_ids(&others, &var, &seeds);
                for p in seeded {
                    sets[p] = if seeds.is_empty() {
                        Vec::new()
                    } else {
                        self.execute_pattern_bindings(&from_seeds, &query.from.patterns[p]).await?
                    };
                }
            }
            return Ok(sets);
        }
        let mut sets = Vec::with_capacity(query.from.patterns.len());
        for pattern in &query.from.patterns {
            sets.push(self.execute_pattern_bindings(query, pattern).await?);
        }
        Ok(sets)
    }

    /// Las filas de los patrones extra (2.º en adelante; el 1.º queda vacío),
    /// leídas sin la búsqueda para sacar el universo (#384). Un patrón que
    /// empieza en `var` y cuyo otro extremo tiene una igualdad o un `in` se
    /// lee desde ese extremo (#388): hacia adelante recorrería toda la
    /// etiqueta de `var` para quedarse con unos cuantos. Sus filas solo
    /// sirven para el universo, que es un conjunto; la unión las vuelve a
    /// leer desde las semillas.
    #[cfg(feature = "embeddings-index")]
    async fn extra_pattern_sets(
        &self,
        query: &Query,
        others: &Query,
        var: &str,
    ) -> Result<Vec<Vec<LinearPatternBinding>>> {
        let mut sets = vec![Vec::new(); query.from.patterns.len()];
        for (p, pattern) in query.from.patterns.iter().enumerate().skip(1) {
            let pattern = match self.reversed_for_universe(others, pattern, var) {
                Some(reversed) => reversed,
                None => pattern.clone(),
            };
            sets[p] = self.execute_pattern_bindings(others, &pattern).await?;
        }
        Ok(sets)
    }

    /// `pattern` escrito desde su otro extremo, si conviene leerlo así para
    /// el universo (#388): empieza en `var`, sus saltos son fijos y en una
    /// dirección, y el último nodo tiene etiqueta y una igualdad o un `in`
    /// (del `where` o inline) que `var` no tiene. Sin estadísticas por
    /// etiqueta, esa condición es la que asegura leer menos: la regla es
    /// conservadora y deja todo lo demás como estaba.
    #[cfg(feature = "embeddings-index")]
    fn reversed_for_universe(&self, others: &Query, pattern: &Pattern, var: &str) -> Option<Pattern> {
        if !seedable_from(pattern, var)
            || self.query_uses_path_metadata(others)
            || self.query_uses_quoted_path_vm(others)
        {
            return None;
        }
        let PatternElement::Node(first) = &pattern.elements[0] else { return None };
        let PatternElement::Node(last) = pattern.elements.last()? else { return None };
        let far = last.variable.as_deref();
        let far_is_selective = !last.properties.is_empty() || far.is_some_and(|f| has_eq_or_in(others, f));
        if !first.properties.is_empty() || last.label.is_none() || far == Some(var) || !far_is_selective {
            return None;
        }
        let mut elements = Vec::with_capacity(pattern.elements.len());
        for element in pattern.elements.iter().rev() {
            elements.push(match element {
                PatternElement::Relationship(r) => {
                    let mut r = r.clone();
                    r.direction = match r.direction {
                        Direction::Outgoing => Direction::Incoming,
                        Direction::Incoming => Direction::Outgoing,
                        Direction::Bidirectional => return None,
                    };
                    PatternElement::Relationship(r)
                }
                node => node.clone(),
            });
        }
        Some(Pattern { elements })
    }

    /// Los ids de `var` que cumplen el grupo de patrones (2.º en adelante)
    /// que llega a ella, con las partes del WHERE cuyas variables están
    /// todas en el grupo (#384), y la descripción para EXPLAIN. `None` si
    /// ningún patrón extra habla de `var`. `sets` trae las filas de cada
    /// patrón, leídas sin la búsqueda.
    #[cfg(feature = "embeddings-index")]
    fn pattern_universe_of(
        &self,
        query: &Query,
        var: &str,
        sets: &[Vec<LinearPatternBinding>],
    ) -> Result<Option<(HashSet<NodeId>, String)>> {
        let Some(group) = UniverseGroup::of(query, var) else { return Ok(None) };
        let sub = group.query(query);
        let sub_sets: Vec<Vec<LinearPatternBinding>> = group.patterns.iter().map(|&p| sets[p].clone()).collect();
        let rows = self.join_pattern_sets(&sub, sub_sets)?;
        let mut ids = HashSet::new();
        for row in rows {
            let keep = match &sub.filter {
                Some(f) => self.evaluate_linear_pattern_condition(&row, &f.condition)?,
                None => true,
            };
            if keep && let Some(node) = row.node_vars.get(var) {
                ids.insert(node.id);
            }
        }
        let described = group.describe(var);
        Ok(Some((ids, described)))
    }

    /// Une las filas de cada patrón en el orden de `join_order`, aplicando
    /// cada parte del WHERE en cuanto sus variables están ligadas (#349).
    fn join_pattern_sets(
        &self,
        query: &Query,
        mut sets: Vec<Vec<LinearPatternBinding>>,
    ) -> Result<Vec<LinearPatternBinding>> {
        let plan = JoinFilterPlan::of(query);
        let order = join_order(query, &plan.conjuncts);
        let reordered = order.iter().enumerate().any(|(i, p)| i != *p);
        let mut pending = plan.conjuncts;
        let max_rows = self.graph.max_join_rows();
        if reordered {
            for (p, bindings) in sets.iter_mut().enumerate() {
                for (i, b) in bindings.iter_mut().enumerate() {
                    b.origin = vec![(p, i)];
                }
            }
        }

        let first = order[0];
        let mut bound = pattern_variables(&query.from.patterns[first]);
        // Sin reordenar, cada conjunto se usa una vez; reordenado, hacen
        // falta todos al final para rearmar las filas.
        let mut joined_bindings =
            if reordered { sets[first].clone() } else { std::mem::take(&mut sets[first]) };
        for (step, &p) in order.iter().enumerate().skip(1) {
            let pattern = &query.from.patterns[p];
            let left_vars = bound.clone();
            let right_vars = pattern_variables(pattern);
            bound.extend(right_vars.iter().cloned());
            let (ready, waiting): (Vec<_>, Vec<_>) =
                pending.into_iter().partition(|(_, vars)| vars.is_subset(&bound));
            pending = waiting;
            let ready: Vec<&Expression> = ready.into_iter().map(|(e, _)| e).collect();
            // Sin `order by` ni `distinct`, y con todo el `where` ya aplicado,
            // las primeras `offset + limit` filas de la última unión son la
            // respuesta. Con los patrones reordenados no: las primeras filas
            // son otras hasta volver al orden del `from`.
            let stop_at = (step + 1 == order.len() && pending.is_empty() && plan.all_pushable && !reordered)
                .then(|| early_limit(query))
                .flatten();
            let keys = JoinKeys::of(&ready, &left_vars, &right_vars);
            joined_bindings = self.join_pattern_bindings(
                &joined_bindings,
                &sets[p],
                &JoinStep { filters: &ready, keys: &keys, max_rows, stop_at },
            )?;
        }

        if reordered {
            joined_bindings = in_from_order(joined_bindings, &sets);
        }
        Ok(joined_bindings)
    }

    async fn execute_linear_multihop_pattern_query(
        &self,
        query: Query,
        pattern: &Pattern,
    ) -> Result<QueryResult> {
        // F3: path reducers no soportados en ORDER BY
        if let Some(order_by) = &query.order_by {
            for item in &order_by.items {
                if expr_contains_path_reducer(&item.expression) {
                    return Err(NopalError::QueryExecutionError(
                        "Path reducers (path_sum, path_min, path_max, path_avg) are not supported in ORDER BY in Path Queries F3".into()
                    ));
                }
                if expr_contains_path_eval(&item.expression) {
                    return Err(NopalError::QueryExecutionError(
                        "path_eval(\"...\") is not supported in ORDER BY in Path Queries F4-B".into()
                    ));
                }
            }
        }

        self.initialize_path_profile();
        // Una agregación va al ritmo de la expansión: cada ligadura completa
        // se suma a su grupo y no se guarda. `path(a, b)` necesita las filas
        // antes (`attach_path_values` es async), así que con él se guardan.
        let split = self.chain_split(&query, pattern);
        if is_aggregate_query(&query) && path_calls(&query).is_ok_and(|calls| calls.is_empty()) {
            let mut groups = self.pattern_groups(&query)?;
            let mut examined = 0;
            let mut sink = |binding: Cow<'_, LinearPatternBinding>| {
                examined += 1;
                self.group_binding(&mut groups, &query, &binding)
            };
            match &split {
                Some(split) => self.chain_join_into(&query, split, &mut sink).await?,
                None => self.linear_pattern_into(&query, pattern, &mut sink).await?,
            }
            self.update_path_profile(|metrics| {
                metrics.bindings_examined = examined;
            });
            return self.finish_groups(groups, &query);
        }
        let mut bindings = match &split {
            Some(split) => {
                let mut out = Vec::new();
                self.chain_join_into(&query, split, &mut |binding| {
                    out.push(binding.into_owned());
                    Ok(())
                })
                .await?;
                out
            }
            None => self.execute_linear_pattern_bindings(&query, pattern).await?,
        };
        self.update_path_profile(|metrics| {
            metrics.bindings_examined = bindings.len();
        });
        self.attach_path_values(&query, &mut bindings).await?;
        if is_aggregate_query(&query) {
            return self.aggregate_bindings(bindings, &query);
        }
        self.build_query_result_from_bindings(bindings, &query)
    }

    /// La cadena `(a)-[e]-(m)-[f]-(b)` partida en `m`, si se puede leer como
    /// dos patrones unidos por hash (#551). Hace falta que sean dos saltos
    /// fijos, con variables distintas, y que una parte del `and` raíz del
    /// `where` sea una igualdad entre un lado que lee `a` o `e` y otro que
    /// lee `f` o `b` (`b.n = a.n + 1`). Sin ella la unión solo agruparía por
    /// `m`, que es lo que ya hace la expansión. Quedan fuera lo que la unión
    /// de varios patrones no admite (`return`, funciones de camino, la VM,
    /// `path(a, b)`) y las búsquedas, que siembran la cadena desde `a`.
    ///
    /// Con más saltos el corte podría ir en cualquier nodo de en medio, y
    /// elegirlo pide estimar tamaños; se dejó para cuando haga falta.
    fn chain_split(&self, query: &Query, pattern: &Pattern) -> Option<ChainSplit> {
        let [
            PatternElement::Node(a),
            PatternElement::Relationship(e),
            PatternElement::Node(m),
            PatternElement::Relationship(f),
            PatternElement::Node(b),
        ] = pattern.elements.as_slice()
        else {
            return None;
        };
        if e.quantifier.is_some()
            || f.quantifier.is_some()
            || query.from.patterns.len() != 1
            || query.return_expr.is_some()
            || where_vector_search(query).is_some()
            || self.query_uses_quoted_path_vm(query)
            || self.query_uses_path_metadata(query)
            || projections_contain_path_reducer(&query.find.projections)
            || query.find.projections.iter().any(|p| match p {
                Projection::Expression { expr, .. } => expr_contains_path_embedding_fn(expr),
                _ => false,
            })
            || query.filter.as_ref().is_some_and(|w| {
                expr_contains_path_reducer(&w.condition)
                    || expr_contains_path_semantic_filter(&w.condition)
                    || expr_contains_path_embedding_fn(&w.condition)
            })
            || !path_calls(query).is_ok_and(|calls| calls.is_empty())
        {
            return None;
        }
        let named: Vec<&str> = [&a.variable, &e.variable, &m.variable, &f.variable, &b.variable]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect();
        if named.iter().collect::<HashSet<_>>().len() != named.len() {
            return None;
        }
        let junction = m.variable.clone().unwrap_or_else(|| CHAIN_JUNCTION.to_string());
        let mut middle = m.clone();
        middle.variable = Some(junction.clone());
        let prefix = Pattern {
            elements: vec![
                pattern.elements[0].clone(),
                pattern.elements[1].clone(),
                PatternElement::Node(middle.clone()),
            ],
        };
        let suffix = Pattern {
            elements: vec![PatternElement::Node(middle), pattern.elements[3].clone(), pattern.elements[4].clone()],
        };
        let plan = JoinFilterPlan::of(query);
        let ready: Vec<&Expression> = plan.conjuncts.iter().map(|(expr, _)| *expr).collect();
        let (left_vars, right_vars) = (pattern_variables(&prefix), pattern_variables(&suffix));
        let keys = JoinKeys::of(&ready, &left_vars, &right_vars);
        let crossing: Vec<String> = plan
            .conjuncts
            .iter()
            .filter(|(_, vars)| !vars.is_subset(&left_vars) && !vars.is_subset(&right_vars))
            .map(|(expr, _)| expr.to_string())
            .collect();
        let beyond = |expr: &Expression| {
            let mut vars = HashSet::new();
            plain_variables(expr, &mut vars);
            vars.iter().any(|v| *v != junction)
        };
        let equalities: Vec<String> = keys
            .equalities
            .iter()
            .filter(|(left, right)| beyond(left) && beyond(right))
            .map(|(left, right)| format!("{left} = {right}"))
            .collect();
        if equalities.is_empty() {
            return None;
        }
        Some(ChainSplit { prefix, suffix, synthetic: m.variable.is_none(), junction, equalities, crossing })
    }

    /// Las filas de la cadena partida en `split`, en el orden y con la forma
    /// que da la expansión del patrón entero (#551). Primero se leen los
    /// caminos `(a)-[e]-(m)`; después `(m)-[f]-(b)` solo desde los `m` a los
    /// que llegaron, cada uno una vez; y cada camino de la
    /// izquierda se une con los de la derecha que tienen su `m` y su clave.
    ///
    /// El orden es el de la cadena: las filas salen por camino de la
    /// izquierda, y para cada uno, los de la derecha de su `m` en el orden de
    /// sus aristas, que es el de la expansión. La clave solo agrupa: cada fila
    /// pasa por todas las partes del `where` que la unión puede aplicar, y
    /// solo una falsa la descarta (docs/NQL_SEMANTICS.md §3). Si la clave da
    /// error en alguna fila (`b.n = a.n / 0`), se agrupa solo por `m`, como
    /// la expansión, en vez de pasar al ciclo anidado. A diferencia de la
    /// unión de varios patrones, no tiene el tope de `max_join_rows`: la
    /// cadena no lo tiene.
    async fn chain_join_into<F>(&self, query: &Query, split: &ChainSplit, sink: &mut F) -> Result<()>
    where
        F: FnMut(Cow<'_, LinearPatternBinding>) -> Result<()> + Send,
    {
        let left = self.execute_linear_pattern_bindings(query, &split.prefix).await?;
        let mut seen = HashSet::new();
        let middles: Vec<Node> = left
            .iter()
            .filter_map(|row| row.node_vars.get(&split.junction))
            .filter(|node| seen.insert(node.id))
            .map(|node| Node::clone(node))
            .collect();
        if middles.is_empty() {
            return Ok(());
        }
        let mut right = Vec::new();
        self.linear_pattern_from_into(query, &split.suffix, Some(middles), &mut |row| {
            right.push(row.into_owned());
            Ok(())
        })
        .await?;
        if right.is_empty() {
            return Ok(());
        }

        let plan = JoinFilterPlan::of(query);
        let filters: Vec<&Expression> = plan.conjuncts.iter().map(|(expr, _)| *expr).collect();
        let keys = JoinKeys::of(&filters, &pattern_variables(&split.prefix), &pattern_variables(&split.suffix));
        let by_middle = |rows: &[LinearPatternBinding]| -> Vec<Option<Vec<JoinKey>>> {
            rows.iter()
                .map(|row| row.node_vars.get(&split.junction).map(|n| vec![JoinKey::Node(n.id)]))
                .collect()
        };
        let (left_keys, right_keys) =
            match (self.join_keys_of(&left, &keys, Side::Left)?, self.join_keys_of(&right, &keys, Side::Right)?) {
                (Some(l), Some(r)) => (l, r),
                _ => (by_middle(&left), by_middle(&right)),
            };
        let mut groups: HashMap<Vec<JoinKey>, Vec<usize>> = HashMap::new();
        for (i, key) in right_keys.into_iter().enumerate() {
            if let Some(key) = key {
                groups.entry(key).or_default().push(i);
            }
        }
        // Cada fila de la izquierda se extiende en el sitio con las de la
        // derecha de su grupo, se presta a `sink` y se deshace la extensión,
        // como en el último salto de la expansión: unir no copia mapas.
        // Las variables son distintas en toda la cadena y todas las filas de
        // la derecha ligan las mismas, así que cada una sobrescribe las de
        // la anterior y no hace falta quitarlas.
        let mut joined = LinearPatternBinding {
            nodes: Vec::new(),
            edges: Vec::new(),
            node_vars: HashMap::new(),
            edge_vars: HashMap::new(),
            origin: Vec::new(),
            computed: Vec::new(),
        };
        for (row, key) in left.iter().zip(left_keys) {
            let Some(group) = key.as_ref().and_then(|k| groups.get(k)) else {
                continue;
            };
            joined.clone_from(row);
            if split.synthetic {
                joined.node_vars.remove(CHAIN_JUNCTION);
            }
            let (nodes, edges) = (joined.nodes.len(), joined.edges.len());
            for &i in group {
                let other = &right[i];
                joined.nodes.extend(other.nodes.iter().skip(1).cloned());
                joined.edges.extend(other.edges.iter().cloned());
                for (var, node) in &other.node_vars {
                    if *var != split.junction {
                        joined.node_vars.insert(var.clone(), Arc::clone(node));
                    }
                }
                for (var, edge) in &other.edge_vars {
                    joined.edge_vars.insert(var.clone(), Arc::clone(edge));
                }
                let passes =
                    !filters.iter().any(|f| matches!(self.evaluate_linear_pattern_condition(&joined, f), Ok(false)));
                let sunk = if passes { sink(Cow::Borrowed(&joined)) } else { Ok(()) };
                joined.nodes.truncate(nodes);
                joined.edges.truncate(edges);
                sunk?;
            }
        }
        Ok(())
    }

    /// Agrega las filas de un patrón de varios saltos o de varios patrones
    /// (#362): las que cumplen el `where`, en grupos por las claves del
    /// `group by` (o, sin él, por las propiedades de `find` que no son
    /// agregaciones, como en los demás caminos), en el orden en que cada
    /// grupo aparece. Hasta 0.10.9 era un error.
    ///
    /// La semántica es la de la agregación de un salto
    /// (`execute_pattern_aggregations`), que es la de SQL: `count(*)` cuenta
    /// filas y `count(x)` los valores presentes; `sum` y `avg` toman los
    /// números (`avg` sin ninguno es nulo); `min` y `max` comparan como el
    /// `order by` y sin valores son nulos. Las columnas llevan el nombre que
    /// les da `name_projections`; `OutputShape` arma el esquema.
    ///
    /// Las filas pasan una a una por [`PatternGroups`], igual que cuando la
    /// agregación va al ritmo de la expansión
    /// (`execute_linear_multihop_pattern_query`).
    fn aggregate_bindings(&self, bindings: Vec<LinearPatternBinding>, query: &Query) -> Result<QueryResult> {
        let mut groups = self.pattern_groups(query)?;
        for binding in &bindings {
            self.group_binding(&mut groups, query, binding)?;
        }
        drop(bindings);
        self.finish_groups(groups, query)
    }

    /// El estado vacío de la agregación de `query` sobre ligaduras de
    /// patrones, o el error si la agregación no está soportada ahí.
    fn pattern_groups<'q>(&self, query: &'q Query) -> Result<PatternGroups<'q>> {
        for p in &query.find.projections {
            if let Projection::Expression { expr, .. } = p
                && let Some(bad) = unsupported_in_pattern_aggregate(expr)
            {
                return Err(NopalError::QueryExecutionError(format!(
                    "{bad} is not supported in aggregations over several patterns or a multi-hop pattern yet"
                )));
            }
        }
        if query.filter.as_ref().is_some_and(|f| filter_uses_path_vm(&f.condition)) {
            return Err(NopalError::QueryExecutionError(
                "path_eval and INIT/GATHER are not supported with aggregations over patterns yet".into(),
            ));
        }
        let keys = match &query.group_by {
            Some(group_by) => group_by.expressions.clone(),
            None => query
                .find
                .projections
                .iter()
                .filter_map(|p| match p {
                    Projection::Expression { expr: e @ Expression::Property { .. }, .. } => Some(e.clone()),
                    _ => None,
                })
                .collect(),
        };
        // Las agregaciones que se leen: las de `find` y las hojas del
        // `having`, que se evalúan como en `value_ops::condition`.
        let mut aggregates = Vec::new();
        for p in &query.find.projections {
            if let Projection::Expression { expr, .. } = p {
                push_aggregate(expr, &mut aggregates);
            }
        }
        if let Some(having) = &query.having {
            having_aggregates(&having.condition, &mut aggregates);
        }
        // En `find`, lo que no es una agregación es una clave (el validador
        // lo exige, y las columnas calculadas se arman al final, en
        // `OutputShape`) y vale lo mismo que su valor en el grupo. El resto,
        // como una función en el `having` (`degree(a) > 0`), se evalúa en la
        // primera ligadura del grupo, que entonces se guarda.
        let read_aside = |e: &Expression| !aggregates.iter().any(|(a, _)| std::ptr::eq(*a, e)) && !keys.contains(e);
        let mut needs_first = query.find.projections.iter().any(|p| match p {
            Projection::Expression { expr, .. } => read_aside(expr),
            _ => false,
        });
        if let Some(having) = &query.having {
            needs_first |= having_leaves(&having.condition).into_iter().any(|leaf| {
                !matches!(leaf, Expression::Literal(_)) && read_aside(leaf)
            });
        }
        Ok(PatternGroups {
            keys,
            aggregates,
            groups: Vec::new(),
            index: group_ops::GroupIndex::default(),
            needs_first,
            emitted: 0,
        })
    }

    /// Suma `binding` a su grupo si cumple el `where`.
    fn group_binding(&self, groups: &mut PatternGroups<'_>, query: &Query, binding: &LinearPatternBinding) -> Result<()> {
        if let Some(filter) = &query.filter
            && !self.evaluate_linear_pattern_condition(binding, &filter.condition)?
        {
            return Ok(());
        }
        groups.emitted += 1;
        let mut values = Vec::with_capacity(groups.keys.len());
        for key in &groups.keys {
            values.push(self.evaluate_linear_pattern_expression(binding, key)?.unwrap_or(PropertyValue::Null));
        }
        let (i, new) = groups.index.group_of(&values);
        if new {
            let accumulators = groups.aggregates.iter().map(|_| group_ops::Accumulator::default()).collect();
            let first = groups.needs_first.then(|| binding.clone());
            groups.groups.push(PatternGroup { key: values, first, accumulators });
        }
        let group = &mut groups.groups[i];
        for ((_, spec), acc) in groups.aggregates.iter().zip(group.accumulators.iter_mut()) {
            if let Ok(spec) = spec {
                acc.feed(spec, binding, &mut |row, e| self.evaluate_linear_pattern_expression(row, e));
            }
        }
        Ok(())
    }

    /// Las filas de la agregación: una por grupo, con `having`, `distinct`,
    /// `order by` y `limit`.
    fn finish_groups(&self, mut groups: PatternGroups<'_>, query: &Query) -> Result<QueryResult> {
        let emitted = groups.emitted;
        self.update_path_profile(|metrics| {
            metrics.bindings_emitted = emitted;
        });
        // Sin claves y sin filas, `count(*)` es 0: un grupo vacío.
        if groups.groups.is_empty() && groups.keys.is_empty() {
            let accumulators = groups.aggregates.iter().map(|_| group_ops::Accumulator::default()).collect();
            groups.groups.push(PatternGroup { key: Vec::new(), first: None, accumulators });
        }

        let names: Vec<Option<String>> = query.find.projections.iter().map(|p| p.column_name()).collect();
        let columns: Vec<String> = names.iter().flatten().cloned().collect();
        let mut out = Vec::new();
        let PatternGroups { keys, aggregates, groups: list, .. } = groups;
        for mut group in list {
            let mut row = Row::new();
            for (p, name) in query.find.projections.iter().zip(&names) {
                let (Projection::Expression { expr, .. }, Some(name)) = (p, name) else { continue };
                let value = self.group_value(expr, &keys, &aggregates, &mut group)?;
                row.set(name.clone(), value);
            }
            if let Some(having) = &query.having {
                let holds = value_ops::condition(&having.condition, &mut |leaf| match leaf {
                    Expression::Literal(v) => Ok(Some(v.clone())),
                    Expression::Property { variable, property } if property.is_empty() && row.values.contains_key(variable) => {
                        Ok(row.values.get(variable).cloned())
                    }
                    other => self.group_value(other, &keys, &aggregates, &mut group).map(Some),
                })?;
                if !holds {
                    continue;
                }
            }
            out.push(row);
        }

        let mut result = QueryResult::new(columns);
        result.rows = out;
        self.apply_distinct_if_needed(&mut result, &query.find);
        if let Some(order_by) = &query.order_by {
            self.apply_order_by(&mut result, order_by)?;
        }
        if let Some(limit) = &query.limit {
            let offset = limit.offset.unwrap_or(0);
            result.rows = result.rows.into_iter().skip(offset).take(limit.limit).collect();
        }
        Ok(result)
    }

    /// El valor de `expr` para un grupo: una agregación sobre sus filas, o
    /// una clave del grupo leída en su primera fila (todas la comparten).
    fn group_value(
        &self,
        expr: &Expression,
        keys: &[Expression],
        aggregates: &[(&Expression, std::result::Result<group_ops::AggregateSpec<'_>, String>)],
        group: &mut PatternGroup,
    ) -> Result<PropertyValue> {
        if let Some(i) = aggregates.iter().position(|(e, _)| std::ptr::eq(*e, expr)) {
            return match &aggregates[i].1 {
                Ok(spec) => group.accumulators[i].value(spec),
                Err(message) => Err(NopalError::QueryExecutionError(message.clone())),
            };
        }
        if let Some(i) = keys.iter().position(|k| k == expr)
            && let Some(value) = group.key.get(i)
        {
            return Ok(value.clone());
        }
        Ok(match &group.first {
            Some(first) => self.evaluate_linear_pattern_expression(first, expr)?.unwrap_or(PropertyValue::Null),
            None => PropertyValue::Null,
        })
    }

    /// Calcula `path(a, b)` / `shortestPath(a, b)` de cada fila (#416) y lo
    /// deja en `binding.computed`, en el orden de `path_calls`. Va antes de
    /// armar las filas porque el BFS es async. Primero aplica el `where`,
    /// para no buscar caminos de filas que se van a descartar (el armado lo
    /// vuelve a aplicar); el BFS corre una vez por par de nodos distinto y
    /// antes de `limit`, así que el tope es `Graph::max_join_rows`.
    async fn attach_path_values(&self, query: &Query, bindings: &mut Vec<LinearPatternBinding>) -> Result<()> {
        let calls = path_calls(query)?;
        if calls.is_empty() {
            return Ok(());
        }
        if let Some(filter) = &query.filter
            && !filter_uses_path_vm(&filter.condition)
        {
            let mut kept = Vec::with_capacity(bindings.len());
            for binding in std::mem::take(bindings) {
                if self.evaluate_linear_pattern_condition(&binding, &filter.condition)? {
                    kept.push(binding);
                }
            }
            *bindings = kept;
        }
        let mut found: HashMap<(usize, NodeId, NodeId), PropertyValue> = HashMap::new();
        for binding in bindings.iter_mut() {
            let mut values = Vec::with_capacity(calls.len());
            for (i, call) in calls.iter().enumerate() {
                let end = |var: &str| {
                    binding.node_vars.get(var).map(|n| n.id).ok_or_else(|| {
                        NopalError::SemanticError(format!(
                            "{}: `{var}` is not a node variable of the FROM",
                            call.key
                        ))
                    })
                };
                let (a, b) = (end(&call.from)?, end(&call.to)?);
                let value = match found.get(&(i, a, b)) {
                    Some(v) => v.clone(),
                    None => {
                        let path = match &self.scope {
                            None => self.graph.shortest_path_between(a, b, &call.opts).await?,
                            Some(scope) => {
                                // El universo (#494) se suma a las opciones
                                // del `path(…)`: los extremos y cada salto
                                // quedan dentro.
                                let mut opts = call.opts.clone();
                                opts.within = scope.within.clone();
                                opts.edge_filter = scope.edge_filter.clone();
                                self.graph.shortest_path_between(a, b, &opts).await?
                            }
                        };
                        let v = if call.distance {
                            PropertyValue::Float(path.map_or(-1.0, |p| p.len() as f64))
                        } else {
                            path_value(path.as_ref())
                        };
                        found.insert((i, a, b), v.clone());
                        v
                    }
                };
                values.push(value);
            }
            binding.computed = values;
        }
        Ok(())
    }

    fn build_query_result_from_bindings(
        &self,
        bindings: Vec<LinearPatternBinding>,
        query: &Query,
    ) -> Result<QueryResult> {
        let filter_needs_vm = query.filter.as_ref().is_some_and(|f| filter_uses_path_vm(&f.condition));
        let uses_path_vm = self.query_uses_quoted_path_vm(query);

        let mut binding_states: Vec<(LinearPatternBinding, Option<PathVmState>)> = Vec::new();

        for binding in bindings {
            let vm_state = if uses_path_vm {
                let mut state = self.evaluate_path_vm_state(&binding, &query.init, &query.gather)?;
                // F4-C: evaluate RETURN once per path and store result in state
                if let Some(return_expr) = &query.return_expr {
                    let result = self.evaluate_path_return(&binding, &state, return_expr)?;
                    state.return_result = Some(result);
                }
                Some(state)
            } else {
                None
            };

            let keep = if let Some(filter) = &query.filter {
                if filter_needs_vm
                {
                    self.evaluate_linear_pattern_condition_with_vm(
                        &binding,
                        &filter.condition,
                        vm_state.as_ref(),
                    )?
                } else {
                    self.evaluate_linear_pattern_condition(&binding, &filter.condition)?
                }
            } else {
                true
            };

            if keep {
                binding_states.push((binding, vm_state));
            }
        }

        self.update_path_profile(|metrics| {
            metrics.bindings_emitted = binding_states.len();
        });

        // F3: recopilar proyecciones de path reducers con propagación de error de aridad/tipo.
        let path_reducer_projs: Vec<(String, String, String)> = {
            let collected: Result<Vec<_>> = query.find.projections.iter()
                .filter_map(|p| match p {
                    Projection::Expression { expr: Expression::FunctionCall { name, args }, alias }
                        if is_path_reducer(name) =>
                    {
                        let result = Self::extract_reducer_prop(args).map(|prop| {
                            let key = alias.clone()
                                .unwrap_or_else(|| format!("{}(\"{}\")", name.to_lowercase(), prop));
                            (key, name.clone(), prop.to_string())
                        });
                        Some(result)
                    }
                    _ => None,
                })
                .collect();
            collected?
        };

        let path_eval_projs: Vec<(String, String)> = {
            let collected: Result<Vec<_>> = query
                .find
                .projections
                .iter()
                .filter_map(|p| match p {
                    Projection::Expression {
                        expr: Expression::FunctionCall { name, args },
                        alias,
                    } if is_path_eval(name) => {
                        let result = Self::extract_path_eval_expr(args).map(|quoted| {
                            let key = alias
                                .clone()
                                .unwrap_or_else(|| format!("path_eval(\"{}\")", quoted));
                            (key, quoted.to_string())
                        });
                        Some(result)
                    }
                    _ => None,
                })
                .collect();
            collected?
        };

        let path_embedding_projs: Vec<(String, String, Vec<Expression>)> = {
            let collected: Result<Vec<_>> = query
                .find
                .projections
                .iter()
                .filter_map(|p| match p {
                    Projection::Expression {
                        expr: Expression::FunctionCall { name, args },
                        alias,
                    } if is_path_embedding_fn(name) => {
                        let key = match alias.clone() {
                            Some(alias) => alias,
                            None => match path_embedding_projection_key(name, args) {
                                Ok(key) => key,
                                Err(err) => return Some(Err(err)),
                            },
                        };
                        Some(Ok((key, name.clone(), args.clone())))
                    }
                    _ => None,
                })
                .collect();
            collected?
        };

        // #416: `path(a, b)` / `shortestPath(a, b)`, ya calculados en `computed`.
        let path_call_keys: Vec<String> = path_calls(query)?.into_iter().map(|c| c.key).collect();

        // F4-C: detect path.start/end/state/result projections
        let path_object_projs: Vec<(String, String, Option<String>)> = query.find.projections.iter()
            .filter_map(|p| match p {
                Projection::Expression {
                    expr: Expression::Property { variable, property },
                    alias,
                } if variable == "path"
                    && matches!(property.as_str(), "start" | "end" | "state" | "result") =>
                {
                    let key = alias.clone().unwrap_or_else(|| format!("path.{}", property));
                    Some((key, property.clone(), alias.clone()))
                }
                _ => None,
            })
            .collect();

        let mut projection_strings: Vec<String> = query.find.projections.iter()
            .filter_map(|p| match p {
                Projection::Wildcard => Some("*".into()),
                Projection::All(var) => Some(format!("{}.*", var)),
                Projection::Expression { expr, .. } => match expr {
                    Expression::Property { variable, property } => Some(property_projection_key(variable, property)),
                    Expression::FunctionCall { name, args } if name.eq_ignore_ascii_case("all") && args.len() == 1 => {
                        match &args[0] {
                            Expression::Property { variable, property } if property.is_empty() => {
                                Some(format!("{}.*", variable))
                            }
                            _ => None,
                        }
                    }
                    _ => None,
                },
            })
            .collect();

        let order_by_extras = self.extract_order_by_extras(query);
        for extra in &order_by_extras {
            if !projection_strings.contains(extra) {
                projection_strings.push(extra.clone());
            }
        }

        // `score(var)` & co. (#174c, #228) resolve by the node's id, as in the
        // one-hop pipeline: `var.id` is projected only for that and removed.
        let score_projs = score_projections(query);
        let mut score_extra_id_keys: Vec<String> = Vec::new();
        for (_, var, _) in &score_projs {
            let id_key = format!("{var}.id");
            if !projection_strings.contains(&id_key) {
                projection_strings.push(id_key.clone());
                score_extra_id_keys.push(id_key);
            }
        }

        // F3: computar rows con path reducers (propagando errores estrictamente).
        let rows_result: Result<Vec<Row>> = binding_states
            .iter()
            .map(|(binding, vm_state)| {
                let mut row = self.project_linear_pattern_binding(binding, &projection_strings);
                for (key, value) in path_call_keys.iter().zip(&binding.computed) {
                    row.set(key.clone(), value.clone());
                }
                for (key, name, prop) in &path_reducer_projs {
                    let value = Self::evaluate_path_reducer(binding, name, prop)?;
                    row.set(key.clone(), value);
                }
                for (key, quoted) in &path_eval_projs {
                    let value = self.evaluate_path_eval(binding, vm_state.as_ref(), quoted)?;
                    row.set(key.clone(), value);
                }
                for (key, name, args) in &path_embedding_projs {
                    let value = self.evaluate_path_embedding_function(binding, name, args)?;
                    row.set(key.clone(), value);
                }
                // F4-C: compute path.start/end/state/result projections
                for (key, kind, _) in &path_object_projs {
                    let value = match kind.as_str() {
                        "start" => binding.nodes.first().map(|n| build_path_node_object(n)),
                        "end" => binding.nodes.last().map(|n| build_path_node_object(n)),
                        "state" => vm_state.as_ref().map(|s| {
                            let entries: Vec<(String, PropertyValue)> =
                                s.vars.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                            PropertyValue::Object(entries)
                        }),
                        "result" => vm_state.as_ref().and_then(|s| s.return_result.clone()),
                        _ => None,
                    };
                    if let Some(v) = value {
                        row.set(key.clone(), v);
                    }
                }
                Ok(row)
            })
            .collect();
        let mut rows = rows_result?;

        self.inject_scores(&mut rows, &score_projs);
        for row in &mut rows {
            for key in &score_extra_id_keys {
                row.values.remove(key);
            }
        }

        let alias_pairs: Vec<(String, String)> = query.find.projections.iter()
            .filter_map(|projection| match projection {
                Projection::Expression {
                    expr: Expression::Property { variable, property },
                    alias: Some(alias),
                } => Some((property_projection_key(variable, property), alias.clone())),
                _ => None,
            })
            .collect();

        if !alias_pairs.is_empty() {
            for row in &mut rows {
                for (from, to) in &alias_pairs {
                    if let Some(value) = row.values.get(from).cloned() {
                        row.values.insert(to.clone(), value);
                    }
                }
            }
        }

        let mut column_names: Vec<String> = query.find.projections.iter()
            .filter_map(|p| match p {
                Projection::Wildcard => Some("*".into()),
                Projection::All(var) => Some(format!("{}.*", var)),
                Projection::Expression { expr, alias } => {
                    if let Some(a) = alias {
                        Some(a.clone())
                    } else if let Expression::Property { variable, property } = expr {
                        Some(property_projection_key(variable, property))
                    } else if let Expression::FunctionCall { name, args } = expr {
                        if name.eq_ignore_ascii_case("all") && args.len() == 1 {
                            if let Expression::Property { variable, property } = &args[0]
                                && property.is_empty() {
                                    Some(format!("{}.*", variable))
                            } else {
                                None
                            }
                        } else if is_path_reducer(name) {
                            let prop = Self::extract_reducer_prop(args).ok()?;
                            Some(format!("{}(\"{}\")", name.to_lowercase(), prop))
                        } else if is_path_eval(name) {
                            let quoted = Self::extract_path_eval_expr(args).ok()?;
                            Some(format!("path_eval(\"{}\")", quoted))
                        } else if is_path_embedding_fn(name) {
                            path_embedding_projection_key(name, args).ok()
                        } else {
                            score_column(name, args)
                        }
                    } else {
                        None
                    }
                }
            })
            .collect();

        // Nombres de columna para path reducer con alias ya quedan en el alias_pairs;
        // aquí añadimos la clave canónica para reducers sin alias.
        for (key, _, _) in &path_reducer_projs {
            if !column_names.contains(key) {
                column_names.push(key.clone());
            }
        }

        for (key, _) in &path_eval_projs {
            if !column_names.contains(key) {
                column_names.push(key.clone());
            }
        }

        // F4-C: column names for path object projections
        for (key, _, _) in &path_object_projs {
            if !column_names.contains(key) {
                column_names.push(key.clone());
            }
        }

        for extra in &order_by_extras {
            if !column_names.contains(extra) {
                column_names.push(extra.clone());
            }
        }

        let mut result = QueryResult::new(column_names);
        result.rows = rows;

        self.apply_distinct_if_needed(&mut result, &query.find);

        if let Some(order_by) = &query.order_by {
            self.apply_order_by(&mut result, order_by)?;
        }

        if let Some(limit) = &query.limit {
            let offset = limit.offset.unwrap_or(0);
            result.rows = result.rows.into_iter()
                .skip(offset)
                .take(limit.limit)
                .collect();
        }

        if !order_by_extras.is_empty() {
            self.strip_extra_columns(&mut result, &order_by_extras);
        }

        Ok(result)
    }

    async fn execute_pattern_bindings(
        &self,
        query: &Query,
        pattern: &Pattern,
    ) -> Result<Vec<LinearPatternBinding>> {
        if pattern.elements.len() == 1 {
            let source_pattern = match &pattern.elements[0] {
                PatternElement::Node(node_pattern) => node_pattern,
                _ => {
                    return Err(NopalError::QueryExecutionError(
                        "Pattern must start with node".into()
                    ))
                }
            };

            // Los predicados del WHERE sobre esta variable se aplican al leer
            // (#349), como al expandir un patrón con aristas: un nodo que no
            // los cumple no entra a la unión.
            let filters = if self.query_uses_quoted_path_vm(query) {
                ExpansionFilters::default()
            } else {
                ExpansionFilters::of(query)
            };
            let own_filters = source_pattern.variable.as_deref().map(|v| filters.of_var(v)).unwrap_or(&[]);

            let mut bindings = Vec::new();
            // El patrón de la variable buscada se siembra con la búsqueda
            // (#384, varios patrones); los demás leen su etiqueta.
            // Con un índice de igualdad sobre su etiqueta, el patrón arranca
            // de los nodos que da (#555), en el orden del scan. La siembra
            // por id no entra aquí: sigue el orden del `in`.
            let mut source_stream = if searches_from(query, source_pattern.variable.as_deref()) {
                self.seeded_source_stream(query, source_pattern).await?
            } else if let Some(seed) = self.index_seed(query, source_pattern).await {
                self.index_seed_stream(seed, source_pattern)
            } else {
                operators::scan_nodes_stream(self.graph, source_pattern.label.as_deref()).await?
            };
            while let Some(node) = source_stream.next().await? {
                if !self.node_matches_pattern(&node, source_pattern) {
                    continue;
                }
                let node = Arc::new(node);

                let mut node_vars = HashMap::new();
                if let Some(var) = &source_pattern.variable {
                    node_vars.insert(var.clone(), Arc::clone(&node));
                }

                let binding = LinearPatternBinding {
                    nodes: vec![node],
                    edges: Vec::new(),
                    node_vars,
                    edge_vars: HashMap::new(),
                    origin: Vec::new(),
                    computed: Vec::new(),
                };
                if !self.binding_passes(&binding, own_filters)? {
                    continue;
                }
                bindings.push(binding);
            }

            Ok(bindings)
        } else {
            self.execute_linear_pattern_bindings(query, pattern).await
        }
    }

    /// Vinculaciones de un patrón lineal: la fuente son los candidatos de la
    /// búsqueda vectorial o del `where var.id` del WHERE cuando los hay
    /// (`seeded_source_stream`, igual que el pipeline de un salto), y el scan
    /// de la etiqueta si no; luego un salto por relación.
    async fn execute_linear_pattern_bindings(
        &self,
        query: &Query,
        pattern: &Pattern,
    ) -> Result<Vec<LinearPatternBinding>> {
        let mut out = Vec::new();
        self.linear_pattern_into(query, pattern, &mut |binding| {
            out.push(binding.into_owned());
            Ok(())
        })
        .await?;
        Ok(out)
    }

    /// Las ligaduras de un patrón lineal, en el orden de
    /// [`Self::execute_linear_pattern_bindings`], entregadas a `sink`. Si el
    /// último salto es fijo, se entregan prestadas mientras se expande, sin
    /// copiarlas; si no, al final.
    async fn linear_pattern_into<F>(&self, query: &Query, pattern: &Pattern, sink: &mut F) -> Result<()>
    where
        F: FnMut(Cow<'_, LinearPatternBinding>) -> Result<()> + Send,
    {
        self.linear_pattern_from_into(query, pattern, None, sink).await
    }

    /// Como [`Self::linear_pattern_into`], pero con `sources` como los nodos
    /// de origen, en ese orden, en vez de los que da la consulta.
    async fn linear_pattern_from_into<F>(
        &self,
        query: &Query,
        pattern: &Pattern,
        sources: Option<Vec<Node>>,
        sink: &mut F,
    ) -> Result<()>
    where
        F: FnMut(Cow<'_, LinearPatternBinding>) -> Result<()> + Send,
    {
        #[allow(clippy::manual_is_multiple_of)]
        if pattern.elements.is_empty() || pattern.elements.len() % 2 == 0 {
            return Err(NopalError::QueryExecutionError(
                "Linear pattern must alternate node and relationship elements".into()
            ));
        }

        let source_pattern = match &pattern.elements[0] {
            PatternElement::Node(node_pattern) => node_pattern,
            _ => {
                return Err(NopalError::QueryExecutionError(
                    "Pattern must start with node".into()
                ))
            }
        };

        // Los predicados del WHERE sobre una sola variable se aplican al
        // expandir (#214 fase 2b): un nodo que no los cumple no se expande
        // más. El WHERE entero se re-aplica al final, así que las filas son
        // las mismas; solo se leen menos aristas y nodos.
        let filters = if self.query_uses_quoted_path_vm(query) {
            ExpansionFilters::default()
        } else {
            ExpansionFilters::of(query)
        };
        let mut node_cache: HashMap<NodeId, Option<Arc<Node>>> = HashMap::new();
        let early = filters.schedule(pattern);

        let mut bindings = Vec::new();
        let mut source_stream = match sources {
            Some(nodes) => self.scoped_nodes(Box::new(operators::VecNodesStream::new(nodes))),
            None => self.seeded_source_stream(query, source_pattern).await?,
        };
        while let Some(node) = source_stream.next().await? {
            if !self.node_matches_pattern(&node, source_pattern) {
                continue;
            }
            let node = Arc::new(node);

            let mut node_vars = HashMap::new();
            if let Some(var) = &source_pattern.variable {
                node_vars.insert(var.clone(), Arc::clone(&node));
            }

            let binding = LinearPatternBinding {
                nodes: vec![node],
                edges: Vec::new(),
                node_vars,
                edge_vars: HashMap::new(),
                origin: Vec::new(),
                computed: Vec::new(),
            };
            if let Some(var) = &source_pattern.variable
                && !self.binding_passes(&binding, filters.of_var(var))?
            {
                continue;
            }
            if !self.early_passes(&binding, &early[0]) {
                continue;
            }
            bindings.push(binding);
        }

        for hop_idx in (1..pattern.elements.len()).step_by(2) {
            let rel_pattern = match &pattern.elements[hop_idx] {
                PatternElement::Relationship(rel_pattern) => rel_pattern,
                _ => {
                    return Err(NopalError::QueryExecutionError(
                        "Expected relationship in linear pattern".into()
                    ))
                }
            };
            let target_pattern = match &pattern.elements[hop_idx + 1] {
                PatternElement::Node(node_pattern) => node_pattern,
                _ => {
                    return Err(NopalError::QueryExecutionError(
                        "Expected node after relationship".into()
                    ))
                }
            };

            // Dispatch: fixed hop vs. quantified BFS (F1)
            let last = hop_idx + 2 == pattern.elements.len();
            bindings = match &rel_pattern.quantifier {
                None if last => {
                    let early = &early[hop_idx.div_ceil(2)];
                    let hop = LinearHop { rel: rel_pattern, target: target_pattern, filters: &filters, early };
                    return self.expand_linear_hop_into(bindings, hop, &mut node_cache, sink).await;
                }
                None => {
                    let early = &early[hop_idx.div_ceil(2)];
                    let hop = LinearHop { rel: rel_pattern, target: target_pattern, filters: &filters, early };
                    let mut next = Vec::new();
                    self.expand_linear_hop_into(bindings, hop, &mut node_cache, &mut |b: Cow<'_, LinearPatternBinding>| {
                        next.push(b.into_owned());
                        Ok(())
                    })
                    .await?;
                    next
                }
                Some(q) => self.expand_quantified_hop(bindings, rel_pattern, q, target_pattern).await?,
            };
        }

        for binding in bindings {
            sink(Cow::Owned(binding))?;
        }
        Ok(())
    }

    /// Si `binding` cumple todos los predicados de expansión de una variable,
    /// con el mismo evaluador que el WHERE final de este camino.
    fn binding_passes(&self, binding: &LinearPatternBinding, filters: &[Expression]) -> Result<bool> {
        for f in filters {
            if !self.evaluate_linear_pattern_condition(binding, f)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Si `binding` no queda descartado por las conjunciones adelantadas
    /// (`ExpansionFilters::early`): solo un `Ok(false)` lo descarta; con un
    /// error se conserva y el WHERE final decide.
    fn early_passes(&self, binding: &LinearPatternBinding, early: &[&Expression]) -> bool {
        early.iter().all(|e| !matches!(self.evaluate_linear_pattern_condition(binding, e), Ok(false)))
    }

    /// Expande exactamente un salto fijo del patrón lineal.
    ///
    /// Las aristas de cada nodo se leen una vez por salto, ya filtradas por
    /// tipo y propiedades en línea, aunque lleguen a él varios caminos; el
    /// orden es el de siempre, así que las filas salen en el mismo orden. Cada
    /// candidato se prueba extendiendo el binding en el sitio (arista, nodo y
    /// las variables nuevas) y deshaciendo después: solo se clona el que pasa
    /// los predicados del destino, de la arista y las conjunciones que este
    /// salto termina de ligar (`early`).
    ///
    /// Cada camino que pasa se entrega a `sink` prestado, extendido en el
    /// sitio: quien lo guarda lo copia.
    async fn expand_linear_hop_into<F>(
        &self,
        bindings: Vec<LinearPatternBinding>,
        hop: LinearHop<'_>,
        node_cache: &mut HashMap<NodeId, Option<Arc<Node>>>,
        sink: &mut F,
    ) -> Result<()>
    where
        F: FnMut(Cow<'_, LinearPatternBinding>) -> Result<()> + Send,
    {
        let LinearHop { rel, target, filters, early } = hop;
        let target_filters = target.variable.as_deref().map(|v| filters.of_var(v)).unwrap_or(&[]);
        let edge_filters = rel.variable.as_deref().map(|v| filters.of_var(v)).unwrap_or(&[]);
        let target_ids = target.variable.as_deref().and_then(|v| filters.ids_of(v));
        let mut adjacency: HashMap<NodeId, Arc<Vec<Arc<Edge>>>> = HashMap::new();

        for mut binding in bindings {
            let current = binding
                .nodes
                .last()
                .ok_or_else(|| NopalError::QueryExecutionError("Linear pattern binding missing current node".into()))?
                .id;

            let candidate_edges = match adjacency.get(&current) {
                Some(edges) => edges.clone(),
                None => {
                    let mut edges = self.get_edges_for_direction(current, &rel.direction).await?;
                    // Propiedades inline de la arista, `-[:T {w: 1}]->`.
                    // Hasta 0.8.3 este salto no las miraba (un salto y los
                    // cuantificadores sí).
                    edges.retain(|edge| {
                        rel.matches_type(&edge.edge_type)
                            && rel.properties.iter().all(|(k, v)| edge.properties.get(k).is_some_and(|x| x.same_value(v)))
                    });
                    let edges = Arc::new(edges.into_iter().map(Arc::new).collect::<Vec<_>>());
                    adjacency.insert(current, edges.clone());
                    edges
                }
            };
            for edge in candidate_edges.iter() {
                let next_node_id = match rel.direction {
                    Direction::Outgoing => edge.target,
                    Direction::Incoming => edge.source,
                    Direction::Bidirectional => {
                        if edge.source == current { edge.target } else { edge.source }
                    }
                };

                // `x.id = …` / `x.id in […]` se comprueba sin leer el nodo.
                if target_ids.is_some_and(|ids| !ids.contains(&next_node_id)) {
                    continue;
                }
                // Un nodo alcanzado desde varias semillas o caminos se lee una vez.
                if let std::collections::hash_map::Entry::Vacant(slot) = node_cache.entry(next_node_id) {
                    slot.insert(self.graph.get_node(next_node_id).await.ok().map(Arc::new));
                }
                let Some(next_node) = node_cache.get(&next_node_id).and_then(Option::as_ref) else {
                    continue;
                };
                if !self.node_matches_pattern(next_node, target) {
                    continue;
                }

                // Una variable ya ligada (repetida en el patrón) tiene que
                // ser la misma arista o el mismo nodo; una nueva se liga
                // aquí y se quita al deshacer.
                let new_edge_var = match &rel.variable {
                    Some(v) => match binding.edge_vars.get(v) {
                        Some(bound) if bound.id != edge.id => continue,
                        Some(_) => None,
                        None => Some(v),
                    },
                    None => None,
                };
                let new_node_var = match &target.variable {
                    Some(v) => match binding.node_vars.get(v) {
                        Some(bound) if bound.id != next_node_id => continue,
                        Some(_) => None,
                        None => Some(v),
                    },
                    None => None,
                };
                binding.edges.push(Arc::clone(edge));
                binding.nodes.push(Arc::clone(next_node));
                if let Some(v) = new_edge_var {
                    binding.edge_vars.insert(v.clone(), Arc::clone(edge));
                }
                if let Some(v) = new_node_var {
                    binding.node_vars.insert(v.clone(), Arc::clone(next_node));
                }

                let passes = self.binding_passes(&binding, target_filters)
                    .and_then(|ok| Ok(ok && self.binding_passes(&binding, edge_filters)?))
                    .map(|ok| ok && self.early_passes(&binding, early));
                let sunk = if matches!(passes, Ok(true)) { sink(Cow::Borrowed(&binding)) } else { Ok(()) };

                if let Some(v) = new_edge_var {
                    binding.edge_vars.remove(v);
                }
                if let Some(v) = new_node_var {
                    binding.node_vars.remove(v);
                }
                binding.edges.pop();
                binding.nodes.pop();
                passes?;
                sunk?;
            }
        }

        Ok(())
    }

    /// BFS acotado para relaciones cuantificadas (F1).
    ///
    /// Semántica:
    /// - `{n}` → profundidad exacta n
    /// - `{n,m}` → todas las profundidades en [n, m]
    /// - `{n,}` → error explícito (unbounded no soportado en F1)
    /// - Variable en la relación cuantificada → error explícito
    /// - simple-path: un nodo no puede repetirse dentro de un mismo camino
    /// - El patrón terminal solo se aplica al nodo final del segmento cuantificado
    async fn expand_quantified_hop(
        &self,
        bindings: Vec<LinearPatternBinding>,
        rel: &RelationshipPattern,
        quantifier: &Quantifier,
        target: &NodePattern,
    ) -> Result<Vec<LinearPatternBinding>> {
        // F1: rechazar unbounded
        let max_depth = quantifier.max.ok_or_else(|| {
            NopalError::QueryExecutionError(
                "Unbounded quantified traversals are not supported in Path Queries F1; provide an upper bound".into()
            )
        })?;

        // F1: rechazar min=0 — semántica de zero-hop no está definida en F1
        if quantifier.min == 0 {
            return Err(NopalError::QueryExecutionError(
                "Zero-hop quantifiers ({0} or {0,n}) are not supported in Path Queries F1; min must be >= 1".into()
            ));
        }

        // F1: rechazar variable en relación cuantificada
        if rel.variable.is_some() {
            return Err(NopalError::QueryExecutionError(
                "Relationship variables on quantified hops are not supported in Path Queries F1".into()
            ));
        }

        let min_depth = quantifier.min;
        let mut results = Vec::new();

        for binding in bindings {
            let source_node = binding.nodes.last().ok_or_else(|| {
                NopalError::QueryExecutionError("Linear pattern binding missing current node".into())
            })?;

            // Inicializar frontera BFS
            let mut frontier: std::collections::VecDeque<FrontierState> = std::collections::VecDeque::new();
            let mut initial_visited = HashSet::new();
            initial_visited.insert(source_node.id);

            frontier.push_back(FrontierState {
                binding: binding.clone(),
                current_node: source_node.clone(),
                depth: 0,
                visited: initial_visited,
            });

            while let Some(state) = frontier.pop_front() {
                self.update_path_profile(|metrics| {
                    metrics.frontier_states_visited += 1;
                });

                if state.depth >= max_depth {
                    continue;
                }

                let candidate_edges = self.get_edges_for_direction(state.current_node.id, &rel.direction).await?;

                for edge in candidate_edges {
                    // Filtrar por tipo de relación
                    if !rel.matches_type(&edge.edge_type) {
                        continue;
                    }

                    // Filtrar por propiedades de arista (cada hop debe satisfacerlas)
                    let mut props_ok = true;
                    for (key, expected) in &rel.properties {
                        match edge.properties.get(key) {
                            Some(actual) if actual.same_value(expected) => {}
                            _ => { props_ok = false; break; }
                        }
                    }
                    if !props_ok {
                        continue;
                    }

                    let next_node_id = match rel.direction {
                        Direction::Outgoing => edge.target,
                        Direction::Incoming => edge.source,
                        Direction::Bidirectional => {
                            if edge.source == state.current_node.id { edge.target } else { edge.source }
                        }
                    };

                    // simple-path: descartar si el nodo ya fue visitado en este camino
                    if state.visited.contains(&next_node_id) {
                        self.update_path_profile(|metrics| {
                            metrics.cycle_prunes += 1;
                        });
                        continue;
                    }

                    let next_node = match self.graph.get_node(next_node_id).await {
                        Ok(node) => Arc::new(node),
                        Err(_) => continue,
                    };
                    let edge = Arc::new(edge);

                    let next_depth = state.depth + 1;
                    self.update_path_profile(|metrics| {
                        metrics.max_depth_observed = metrics.max_depth_observed.max(next_depth);
                    });

                    // Emitir resultado si profundidad en rango y terminal coincide
                    if next_depth >= min_depth && self.node_matches_pattern(&next_node, target) {
                        let mut next_binding = state.binding.clone();
                        next_binding.edges.push(Arc::clone(&edge));
                        next_binding.nodes.push(Arc::clone(&next_node));
                        let bound = match &target.variable {
                            Some(var) => next_binding.bind_node_var(var, &next_node),
                            None => true,
                        };
                        if bound {
                            results.push(next_binding);
                        }
                    }

                    // Continuar expandiendo si no alcanzamos el máximo
                    if next_depth < max_depth {
                        let mut next_visited = state.visited.clone();
                        next_visited.insert(next_node_id);

                        let mut next_binding = state.binding.clone();
                        next_binding.edges.push(Arc::clone(&edge));
                        next_binding.nodes.push(Arc::clone(&next_node));

                        frontier.push_back(FrontierState {
                            binding: next_binding,
                            current_node: next_node,
                            depth: next_depth,
                            visited: next_visited,
                        });
                    }
                }
            }
        }

        Ok(results)
    }

    /// Une dos conjuntos de ligaduras por sus variables comunes (producto
    /// cruzado si no hay ninguna). Con una clave (variables comunes o
    /// igualdades entre los dos lados, [`JoinKeys`]) agrupa el lado derecho
    /// por clave y cada fila izquierda solo mira su grupo: L + R en vez de
    /// L × R (#349). Las filas y su orden son los del ciclo anidado: cada
    /// grupo guarda el orden del lado derecho, y cada par candidato pasa por
    /// las mismas comprobaciones (`pattern_bindings_compatible` y todos los
    /// `filters`), porque la clave solo agrupa, no decide.
    fn join_pattern_bindings(
        &self,
        left_bindings: &[LinearPatternBinding],
        right_bindings: &[LinearPatternBinding],
        step: &JoinStep<'_>,
    ) -> Result<Vec<LinearPatternBinding>> {
        let mut joined = Vec::new();
        if left_bindings.is_empty() || right_bindings.is_empty() {
            return Ok(joined);
        }

        if !step.keys.is_empty()
            && let Some(left_keys) = self.join_keys_of(left_bindings, step.keys, Side::Left)?
            && let Some(right_keys) = self.join_keys_of(right_bindings, step.keys, Side::Right)?
        {
            let mut groups: HashMap<Vec<JoinKey>, Vec<usize>> = HashMap::new();
            for (i, key) in right_keys.into_iter().enumerate() {
                if let Some(key) = key {
                    groups.entry(key).or_default().push(i);
                }
            }
            for (left, key) in left_bindings.iter().zip(left_keys) {
                let Some(group) = key.as_ref().and_then(|k| groups.get(k)) else {
                    continue;
                };
                for &i in group {
                    if !self.push_joined(&mut joined, left, &right_bindings[i], step)? {
                        return Ok(joined);
                    }
                }
            }
            return Ok(joined);
        }

        for left in left_bindings {
            for right in right_bindings {
                if !self.push_joined(&mut joined, left, right, step)? {
                    return Ok(joined);
                }
            }
        }

        Ok(joined)
    }

    /// Combina `left` con `right` y la guarda en `joined` si son
    /// compatibles y pasan los filtros. `false` cuando ya hay `stop_at`
    /// filas: la unión termina ahí.
    fn push_joined(
        &self,
        joined: &mut Vec<LinearPatternBinding>,
        left: &LinearPatternBinding,
        right: &LinearPatternBinding,
        step: &JoinStep<'_>,
    ) -> Result<bool> {
        if step.stop_at.is_some_and(|n| joined.len() >= n) {
            return Ok(false);
        }
        if !self.pattern_bindings_compatible(left, right) {
            return Ok(true);
        }

        let mut merged = left.clone();
        merged.nodes.extend(right.nodes.clone());
        merged.edges.extend(right.edges.clone());
        merged.origin.extend(right.origin.iter().copied());

        for (var, node) in &right.node_vars {
            merged.node_vars.entry(var.clone()).or_insert_with(|| node.clone());
        }
        for (var, edge) in &right.edge_vars {
            merged.edge_vars.entry(var.clone()).or_insert_with(|| edge.clone());
        }

        // Una parte que falla no descarta la fila; solo una falsa
        // (docs/NQL_SEMANTICS.md §3, *Errors*). De izquierda a derecha, una
        // parte anterior que todavía no se aplicó, porque espera a otro
        // patrón, puede ser falsa y descartar la fila antes del error. Si
        // ninguna parte de la fila es falsa, el `where` completo, que se
        // vuelve a aplicar al final, llega al error y lo devuelve.
        for f in step.filters {
            if matches!(self.evaluate_linear_pattern_condition(&merged, f), Ok(false)) {
                return Ok(true);
            }
        }
        if joined.len() >= step.max_rows {
            return Err(NopalError::QueryExecutionError(format!(
                "the patterns of FROM combine into more than {} rows \
                 (Graph::max_join_rows; every join counts, in the order of FROM); \
                 relate each pattern to the ones before it in WHERE, by a shared \
                 variable or a condition on both, or raise the limit with \
                 set_max_join_rows",
                step.max_rows
            )));
        }
        joined.push(merged);
        Ok(true)
    }

    /// La clave de unión de cada ligadura de un lado. Una ligadura sin
    /// clave (una propiedad que falta) no puede cumplir la igualdad: queda
    /// en `None`. `Ok(None)` si la expresión de un lado da error (`p.x / 0`)
    /// o falta una variable común: la unión vuelve al ciclo anidado.
    ///
    /// El error no se propaga aquí porque la clave se calcula sobre filas
    /// que el `where` todavía no filtró: con `(a.x = 9 or p.x = 9) and
    /// q.x = p.x / 0` ninguna fila llega a evaluar la división, y la misma
    /// consulta en un solo patrón termina bien. En el ciclo anidado cada par
    /// pasa por `push_joined`, y el error aparece solo si una fila lo
    /// alcanza (docs/NQL_SEMANTICS.md, contrato 5b).
    fn join_keys_of(
        &self,
        bindings: &[LinearPatternBinding],
        keys: &JoinKeys<'_>,
        side: Side,
    ) -> Result<Option<Vec<Option<Vec<JoinKey>>>>> {
        let mut out = Vec::with_capacity(bindings.len());
        'rows: for binding in bindings {
            let mut key = Vec::with_capacity(keys.shared.len() + keys.equalities.len());
            for var in &keys.shared {
                match (binding.node_vars.get(var), binding.edge_vars.get(var)) {
                    (Some(n), _) => key.push(JoinKey::Node(n.id)),
                    (None, Some(e)) => key.push(JoinKey::Edge(e.id)),
                    (None, None) => return Ok(None),
                }
            }
            for (left, right) in &keys.equalities {
                let expr = match side {
                    Side::Left => left,
                    Side::Right => right,
                };
                match self.evaluate_linear_pattern_expression(binding, expr) {
                    Err(_) => return Ok(None),
                    Ok(None) => {
                        out.push(None);
                        continue 'rows;
                    }
                    Ok(Some(v)) => key.push(JoinKey::of(&v)),
                }
            }
            out.push(Some(key));
        }
        Ok(Some(out))
    }

    fn pattern_bindings_compatible(
        &self,
        left: &LinearPatternBinding,
        right: &LinearPatternBinding,
    ) -> bool {
        for (var, left_node) in &left.node_vars {
            if let Some(right_node) = right.node_vars.get(var)
                && left_node.id != right_node.id {
                    return false;
                }

            if right.edge_vars.contains_key(var) {
                return false;
            }
        }

        for (var, left_edge) in &left.edge_vars {
            if let Some(right_edge) = right.edge_vars.get(var)
                && left_edge.id != right_edge.id {
                    return false;
                }

            if right.node_vars.contains_key(var) {
                return false;
            }
        }

        true
    }

    async fn get_edges_for_direction(
        &self,
        node_id: uuid::Uuid,
        direction: &Direction,
    ) -> Result<Vec<Edge>> {
        // Fuera del universo (#494) un nodo no tiene aristas, y una arista
        // solo está dentro si sus dos extremos lo están y pasa el filtro.
        if !self.scope_admits_node(&node_id) {
            return Ok(Vec::new());
        }
        let mut edges = match direction {
            Direction::Outgoing => self.graph.get_outgoing_edges(node_id).await?,
            Direction::Incoming => self.graph.get_incoming_edges(node_id).await?,
            Direction::Bidirectional => {
                let mut outgoing = self.graph.get_outgoing_edges(node_id).await?;
                let mut incoming = self.graph.get_incoming_edges(node_id).await?;
                outgoing.append(&mut incoming);
                outgoing
            }
        };
        if let Some(scope) = &self.scope {
            edges.retain(|e| scope.admits_edge(e));
        }
        Ok(edges)
    }

    fn node_matches_pattern(
        &self,
        node: &Node,
        pattern: &crate::query::nql::parser::ast::NodePattern,
    ) -> bool {
        if !self.scope_admits_node(&node.id) {
            return false;
        }
        if let Some(label) = &pattern.label
            && node.label != *label {
                return false;
            }
        if !self.class_rule().admits_pattern(pattern, node) {
            return false;
        }

        for (key, expected) in &pattern.properties {
            match node.properties.get(key) {
                Some(actual) if actual.same_value(expected) => {}
                _ => return false,
            }
        }

        true
    }

    fn evaluate_linear_pattern_condition(
        &self,
        binding: &LinearPatternBinding,
        expr: &Expression,
    ) -> Result<bool> {
        value_ops::condition(expr, &mut |e| self.linear_pattern_leaf(binding, e))
    }

    fn evaluate_linear_pattern_expression(
        &self,
        binding: &LinearPatternBinding,
        expr: &Expression,
    ) -> Result<Option<PropertyValue>> {
        value_ops::scalar(expr, &mut |e| self.linear_pattern_leaf(binding, e))
    }

    fn linear_pattern_leaf(&self, binding: &LinearPatternBinding, expr: &Expression) -> Result<Option<PropertyValue>> {
        match expr {
            Expression::Literal(val) => Ok(Some(val.clone())),
            Expression::Property { variable, property } => {
                if variable == "path" {
                    let metadata = self.path_metadata_from_binding(binding);
                    return Ok(match property.as_str() {
                        "depth" => Some(PropertyValue::Int(metadata.depth as i64)),
                        "nodes" => Some(metadata.nodes),
                        "edges" => Some(metadata.edges),
                        _ => None,
                    });
                }

                if let Some(node) = binding.node_vars.get(variable) {
                    return Ok(crate::query::nql::reserved::node_value(node, property));
                }

                if let Some(edge) = binding.edge_vars.get(variable) {
                    return Ok(crate::query::nql::reserved::edge_value(edge, property));
                }

                Ok(None)
            }
            e if is_class_call(e).is_some() => {
                let Some(var) = is_class_call(e) else { unreachable!() };
                Ok(binding.node_vars.get(var).map(|n| PropertyValue::Bool(n.kind == crate::types::NodeKind::Class)))
            }
            e if operators::is_seeded_predicate(e) => Ok(Some(PropertyValue::Bool(true))),
            other => Err(operators::unsupported_here(other)),
        }
    }

    // ─── F3: Path Reducers ───────────────────────────────────────────────────

    /// Extrae el valor numérico de la propiedad `prop` de una arista.
    /// Falla explícitamente si la propiedad no existe o no es numérica (semántica estricta F3).
    fn edge_property_as_numeric(edge: &Edge, prop: &str) -> Result<PropertyValue> {
        match edge.properties.get(prop) {
            Some(PropertyValue::Int(n))   => Ok(PropertyValue::Int(*n)),
            Some(PropertyValue::Float(f)) => Ok(PropertyValue::Float(*f)),
            Some(_) => Err(NopalError::QueryExecutionError(format!(
                "path reducer: property '{}' on edge {} is not numeric",
                prop, edge.id
            ))),
            None => Err(NopalError::QueryExecutionError(format!(
                "path reducer: property '{}' missing on edge {}",
                prop, edge.id
            ))),
        }
    }

    /// Valida y extrae el único argumento string-literal de un path reducer.
    fn extract_reducer_prop(args: &[Expression]) -> Result<&str> {
        if args.len() != 1 {
            return Err(NopalError::QueryExecutionError(format!(
                "path reducers require exactly 1 argument (property name), got {}",
                args.len()
            )));
        }
        match &args[0] {
            Expression::Literal(PropertyValue::String(s)) => Ok(s.as_str()),
            _ => Err(NopalError::QueryExecutionError(
                "path reducer argument must be a string literal, e.g. path_sum(\"amount\")".into()
            )),
        }
    }

    /// Evalúa un path reducer sobre todas las aristas del binding.
    /// Semántica estricta: falla si alguna arista no tiene la propiedad o es de tipo incorrecto.
    fn evaluate_path_reducer(binding: &LinearPatternBinding, name: &str, prop: &str) -> Result<PropertyValue> {
        if binding.edges.is_empty() {
            return Err(NopalError::QueryExecutionError(
                "path reducers require at least one traversed edge in the path".into()
            ));
        }

        let values: Result<Vec<PropertyValue>> = binding.edges.iter()
            .map(|e| Self::edge_property_as_numeric(e, prop))
            .collect();
        let values = values?;

        match name.to_lowercase().as_str() {
            "path_sum" => {
                if values.iter().any(|v| matches!(v, PropertyValue::Float(_))) {
                    let sum: f64 = values.iter().map(|v| match v {
                        PropertyValue::Float(f) => *f,
                        PropertyValue::Int(i)   => *i as f64,
                        _ => unreachable!(),
                    }).sum();
                    Ok(PropertyValue::Float(sum))
                } else {
                    let sum: i64 = values.iter().map(|v| match v {
                        PropertyValue::Int(i) => *i,
                        _ => unreachable!(),
                    }).sum();
                    Ok(PropertyValue::Int(sum))
                }
            }
            "path_min" => {
                if values.iter().any(|v| matches!(v, PropertyValue::Float(_))) {
                    let min_val = values.iter().map(|v| match v {
                        PropertyValue::Float(f) => *f,
                        PropertyValue::Int(i)   => *i as f64,
                        _ => unreachable!(),
                    }).fold(f64::INFINITY, f64::min);
                    Ok(PropertyValue::Float(min_val))
                } else {
                    let min_val = values.iter().map(|v| match v {
                        PropertyValue::Int(i) => *i,
                        _ => unreachable!(),
                    }).min().expect("non-empty");
                    Ok(PropertyValue::Int(min_val))
                }
            }
            "path_max" => {
                if values.iter().any(|v| matches!(v, PropertyValue::Float(_))) {
                    let max_val = values.iter().map(|v| match v {
                        PropertyValue::Float(f) => *f,
                        PropertyValue::Int(i)   => *i as f64,
                        _ => unreachable!(),
                    }).fold(f64::NEG_INFINITY, f64::max);
                    Ok(PropertyValue::Float(max_val))
                } else {
                    let max_val = values.iter().map(|v| match v {
                        PropertyValue::Int(i) => *i,
                        _ => unreachable!(),
                    }).max().expect("non-empty");
                    Ok(PropertyValue::Int(max_val))
                }
            }
            "path_avg" => {
                let sum: f64 = values.iter().map(|v| match v {
                    PropertyValue::Float(f) => *f,
                    PropertyValue::Int(i)   => *i as f64,
                    _ => unreachable!(),
                }).sum();
                Ok(PropertyValue::Float(sum / values.len() as f64))
            }
            _ => unreachable!("caller must check is_path_reducer before calling"),
        }
    }

    fn extract_path_eval_expr(args: &[Expression]) -> Result<&str> {
        if args.len() != 1 {
            return Err(NopalError::QueryExecutionError(format!(
                "path_eval requires exactly 1 quoted expression, got {}",
                args.len()
            )));
        }

        match &args[0] {
            Expression::Literal(PropertyValue::String(s)) => Ok(s.as_str()),
            _ => Err(NopalError::QueryExecutionError(
                "path_eval argument must be a quoted expression, e.g. path_eval(\"sum\")".into(),
            )),
        }
    }

    fn evaluate_path_vm_state(
        &self,
        binding: &LinearPatternBinding,
        init: &[String],
        gather: &[String],
    ) -> Result<PathVmState> {
        let mut state = PathVmState::default();
        let init_ctx = PathVmHopContext {
            source: None,
            target: None,
            edge: None,
            path_depth: binding.edges.len(),
            binding: None,
        };

        for stmt in init {
            let assignment = parse_vm_assignment(stmt)?;
            let value = self.evaluate_path_vm_expr(&assignment.expr, &state, &init_ctx)?;
            state.vars.insert(assignment.variable, value);
        }

        for hop_idx in 0..binding.edges.len() {
            let ctx = PathVmHopContext {
                source: binding.nodes.get(hop_idx).map(|n| &**n),
                target: binding.nodes.get(hop_idx + 1).map(|n| &**n),
                edge: binding.edges.get(hop_idx).map(|e| &**e),
                path_depth: binding.edges.len(),
                binding: None,
            };

            for stmt in gather {
                let assignment = parse_vm_assignment(stmt)?;
                let value = self.evaluate_path_vm_expr(&assignment.expr, &state, &ctx)?;
                state.vars.insert(assignment.variable, value);
            }
        }

        Ok(state)
    }

    fn evaluate_path_eval(
        &self,
        binding: &LinearPatternBinding,
        vm_state: Option<&PathVmState>,
        quoted_expr: &str,
    ) -> Result<PropertyValue> {
        let expr = parse_vm_expression(quoted_expr)?;
        let empty_state = PathVmState::default();
        let ctx = PathVmHopContext {
            source: None,
            target: None,
            edge: None,
            path_depth: binding.edges.len(),
            binding: None,
        };

        self.evaluate_path_vm_expr(&expr, vm_state.unwrap_or(&empty_state), &ctx)
    }

    /// Evalúa la cláusula `return "..."` una vez por path completo (F4-C).
    ///
    /// Contexto disponible: variables finales del mini-VM, path.depth/start/end/state.
    /// Restricción: el resultado debe ser escalar (Int, Float, Bool, String, Null).
    fn evaluate_path_return(
        &self,
        binding: &LinearPatternBinding,
        vm_state: &PathVmState,
        quoted: &str,
    ) -> Result<PropertyValue> {
        let expr = parse_vm_expression(quoted)?;
        let ctx = PathVmHopContext {
            source: None,
            target: None,
            edge: None,
            path_depth: binding.edges.len(),
            binding: Some(binding),  // habilita path.start/end/state en el contexto final
        };
        let value = self.evaluate_path_vm_expr(&expr, vm_state, &ctx)?;
        match &value {
            PropertyValue::Object(_) | PropertyValue::List(_) => {
                Err(NopalError::QueryExecutionError(
                    "RETURN must produce a scalar value (Int, Float, Bool, String, or Null) in Path Queries F4-C".into()
                ))
            }
            _ => Ok(value),
        }
    }

    fn evaluate_path_vm_expr(
        &self,
        expr: &Expression,
        state: &PathVmState,
        ctx: &PathVmHopContext<'_>,
    ) -> Result<PropertyValue> {
        match expr {
            Expression::Literal(value) => Ok(value.clone()),
            Expression::Property { variable, property } => {
                self.resolve_path_vm_property(variable, property, state, ctx)
            }
            Expression::BinaryOp { left, op, right } => {
                if *op == BinaryOperator::And {
                    let left_value = self.evaluate_path_vm_expr(left, state, ctx)?;
                    let PropertyValue::Bool(left_bool) = left_value else {
                        return Err(NopalError::QueryExecutionError(
                            "VM operator 'and' requires Bool operands".into(),
                        ));
                    };
                    if !left_bool {
                        return Ok(PropertyValue::Bool(false));
                    }

                    let right_value = self.evaluate_path_vm_expr(right, state, ctx)?;
                    let PropertyValue::Bool(right_bool) = right_value else {
                        return Err(NopalError::QueryExecutionError(
                            "VM operator 'and' requires Bool operands".into(),
                        ));
                    };
                    return Ok(PropertyValue::Bool(right_bool));
                }

                if *op == BinaryOperator::Or {
                    let left_value = self.evaluate_path_vm_expr(left, state, ctx)?;
                    let PropertyValue::Bool(left_bool) = left_value else {
                        return Err(NopalError::QueryExecutionError(
                            "VM operator 'or' requires Bool operands".into(),
                        ));
                    };
                    if left_bool {
                        return Ok(PropertyValue::Bool(true));
                    }

                    let right_value = self.evaluate_path_vm_expr(right, state, ctx)?;
                    let PropertyValue::Bool(right_bool) = right_value else {
                        return Err(NopalError::QueryExecutionError(
                            "VM operator 'or' requires Bool operands".into(),
                        ));
                    };
                    return Ok(PropertyValue::Bool(right_bool));
                }

                let left_value = self.evaluate_path_vm_expr(left, state, ctx)?;
                let right_value = self.evaluate_path_vm_expr(right, state, ctx)?;
                self.evaluate_path_vm_binary(op, left_value, right_value)
            }
            Expression::UnaryOp { op, expr } => {
                let value = self.evaluate_path_vm_expr(expr, state, ctx)?;
                self.evaluate_path_vm_unary(op, value)
            }
            Expression::FunctionCall { .. } => Err(NopalError::QueryExecutionError(
                "Function calls are not supported inside quoted VM expressions in Path Queries F4-B".into(),
            )),
            Expression::NamedArg { name, .. } => Err(NopalError::QueryExecutionError(format!(
                "named argument `{name}` is only valid inside hybrid(...)"
            ))),
            Expression::Exists(_) => Err(operators::unsupported_here(expr)),
            Expression::Wildcard => Err(NopalError::QueryExecutionError(
                "Wildcard is not supported inside quoted VM expressions in Path Queries F4-B".into(),
            )),
        }
    }

    fn resolve_path_vm_property(
        &self,
        variable: &str,
        property: &str,
        state: &PathVmState,
        ctx: &PathVmHopContext<'_>,
    ) -> Result<PropertyValue> {
        if property.is_empty() {
            return state
                .vars
                .get(variable)
                .cloned()
                .ok_or_else(|| NopalError::QueryExecutionError(format!(
                    "VM variable '{}' is not defined; initialize it with INIT or assign it earlier in GATHER",
                    variable
                )));
        }

        match variable {
            "path" => match property {
                "depth" => Ok(PropertyValue::Int(ctx.path_depth as i64)),
                "start" => {
                    let binding = ctx.binding.ok_or_else(|| NopalError::QueryExecutionError(
                        "path.start is not available inside INIT or GATHER expressions; use it in RETURN or FIND".into()
                    ))?;
                    let node = binding.nodes.first().ok_or_else(|| NopalError::QueryExecutionError(
                        "path.start: path has no nodes".into()
                    ))?;
                    Ok(build_path_node_object(node))
                }
                "end" => {
                    let binding = ctx.binding.ok_or_else(|| NopalError::QueryExecutionError(
                        "path.end is not available inside INIT or GATHER expressions; use it in RETURN or FIND".into()
                    ))?;
                    let node = binding.nodes.last().ok_or_else(|| NopalError::QueryExecutionError(
                        "path.end: path has no nodes".into()
                    ))?;
                    Ok(build_path_node_object(node))
                }
                "state" => {
                    // Expone el estado final del mini-VM como Object (disponible en RETURN)
                    let entries: Vec<(String, PropertyValue)> =
                        state.vars.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                    Ok(PropertyValue::Object(entries))
                }
                "result" => Err(NopalError::QueryExecutionError(
                    "path.result cannot be used inside a RETURN expression in Path Queries F4-C".into()
                )),
                _ => Err(NopalError::QueryExecutionError(format!(
                    "VM path property 'path.{}' is not supported in Path Queries F4-B",
                    property
                ))),
            },
            "edge" => {
                let edge = ctx.edge.ok_or_else(|| NopalError::QueryExecutionError(
                    "VM context 'edge' is only available while executing GATHER clauses".into(),
                ))?;
                match property {
                    "id" => Ok(PropertyValue::String(edge.id.to_string())),
                    "type" | "edge_type" => Ok(PropertyValue::String(edge.edge_type.clone())),
                    prop => edge.properties.get(prop).cloned().ok_or_else(|| {
                        NopalError::QueryExecutionError(format!(
                            "VM property 'edge.{}' is missing on edge {}",
                            prop, edge.id
                        ))
                    }),
                }
            }
            "source" => {
                let node = ctx.source.ok_or_else(|| NopalError::QueryExecutionError(
                    "VM context 'source' is only available while executing GATHER clauses".into(),
                ))?;
                match property {
                    "id" => Ok(PropertyValue::String(node.id.to_string())),
                    "label" => Ok(PropertyValue::String(node.label.clone())),
                    prop => node.properties.get(prop).cloned().ok_or_else(|| {
                        NopalError::QueryExecutionError(format!(
                            "VM property 'source.{}' is missing on node {}",
                            prop, node.id
                        ))
                    }),
                }
            }
            "target" => {
                let node = ctx.target.ok_or_else(|| NopalError::QueryExecutionError(
                    "VM context 'target' is only available while executing GATHER clauses".into(),
                ))?;
                match property {
                    "id" => Ok(PropertyValue::String(node.id.to_string())),
                    "label" => Ok(PropertyValue::String(node.label.clone())),
                    prop => node.properties.get(prop).cloned().ok_or_else(|| {
                        NopalError::QueryExecutionError(format!(
                            "VM property 'target.{}' is missing on node {}",
                            prop, node.id
                        ))
                    }),
                }
            }
            other => Err(NopalError::QueryExecutionError(format!(
                "VM object '{}' is not supported in Path Queries F4-B",
                other
            ))),
        }
    }

    fn evaluate_path_vm_binary(
        &self,
        op: &BinaryOperator,
        left: PropertyValue,
        right: PropertyValue,
    ) -> Result<PropertyValue> {
        match op {
            BinaryOperator::Eq
            | BinaryOperator::NotEq
            | BinaryOperator::In
            | BinaryOperator::NotIn
            | BinaryOperator::Contains
            | BinaryOperator::StartsWith
            | BinaryOperator::EndsWith => {
                Ok(PropertyValue::Bool(value_ops::compare(&left, op, &right)))
            }
            BinaryOperator::Gt | BinaryOperator::Lt | BinaryOperator::GtEq | BinaryOperator::LtEq => {
                let result = match (&left, &right) {
                    (PropertyValue::Int(a), PropertyValue::Int(b)) => match op {
                        BinaryOperator::Gt => a > b,
                        BinaryOperator::Lt => a < b,
                        BinaryOperator::GtEq => a >= b,
                        BinaryOperator::LtEq => a <= b,
                        _ => unreachable!(),
                    },
                    (PropertyValue::Float(a), PropertyValue::Float(b)) => match op {
                        BinaryOperator::Gt => a > b,
                        BinaryOperator::Lt => a < b,
                        BinaryOperator::GtEq => a >= b,
                        BinaryOperator::LtEq => a <= b,
                        _ => unreachable!(),
                    },
                    (PropertyValue::Int(a), PropertyValue::Float(b)) => match op {
                        BinaryOperator::Gt => (*a as f64) > *b,
                        BinaryOperator::Lt => (*a as f64) < *b,
                        BinaryOperator::GtEq => (*a as f64) >= *b,
                        BinaryOperator::LtEq => (*a as f64) <= *b,
                        _ => unreachable!(),
                    },
                    (PropertyValue::Float(a), PropertyValue::Int(b)) => match op {
                        BinaryOperator::Gt => *a > (*b as f64),
                        BinaryOperator::Lt => *a < (*b as f64),
                        BinaryOperator::GtEq => *a >= (*b as f64),
                        BinaryOperator::LtEq => *a <= (*b as f64),
                        _ => unreachable!(),
                    },
                    (PropertyValue::String(a), PropertyValue::String(b)) => match op {
                        BinaryOperator::Gt => a > b,
                        BinaryOperator::Lt => a < b,
                        BinaryOperator::GtEq => a >= b,
                        BinaryOperator::LtEq => a <= b,
                        _ => unreachable!(),
                    },
                    (PropertyValue::Bool(a), PropertyValue::Bool(b)) => match op {
                        BinaryOperator::Gt => a > b,
                        BinaryOperator::Lt => a < b,
                        BinaryOperator::GtEq => a >= b,
                        BinaryOperator::LtEq => a <= b,
                        _ => unreachable!(),
                    },
                    _ => {
                        return Err(NopalError::QueryExecutionError(format!(
                            "VM comparison '{:?}' is not supported for values {:?} and {:?}",
                            op, left, right
                        )))
                    }
                };
                Ok(PropertyValue::Bool(result))
            }
            BinaryOperator::Add | BinaryOperator::Sub | BinaryOperator::Mul | BinaryOperator::Div | BinaryOperator::Mod => {
                value_ops::arith(op, &left, &right)
            }
            BinaryOperator::And | BinaryOperator::Or => Err(NopalError::QueryExecutionError(
                "VM logical operators are handled before binary evaluation".into(),
            )),
        }
    }

    fn evaluate_path_vm_unary(
        &self,
        op: &UnaryOperator,
        value: PropertyValue,
    ) -> Result<PropertyValue> {
        value_ops::unary(op, &value)
    }

    fn evaluate_linear_pattern_expression_with_vm(
        &self,
        binding: &LinearPatternBinding,
        expr: &Expression,
        vm_state: Option<&PathVmState>,
    ) -> Result<Option<PropertyValue>> {
        match expr {
            Expression::Literal(_) | Expression::Property { .. } => {
                if let Expression::Property { variable, property } = expr
                    && property.is_empty()
                    && let Some(state) = vm_state
                    && let Some(value) = state.vars.get(variable)
                {
                    return Ok(Some(value.clone()));
                }
                // F4-C: new path.* properties available after RETURN evaluation
                if let Expression::Property { variable, property } = expr
                    && variable == "path"
                {
                    match property.as_str() {
                        "start" => {
                            return Ok(binding.nodes.first().map(|n| build_path_node_object(n)));
                        }
                        "end" => {
                            return Ok(binding.nodes.last().map(|n| build_path_node_object(n)));
                        }
                        "state" => {
                            return Ok(vm_state.map(|s| {
                                let entries: Vec<(String, PropertyValue)> =
                                    s.vars.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                                PropertyValue::Object(entries)
                            }));
                        }
                        "result" => {
                            return if let Some(state) = vm_state {
                                Ok(state.return_result.clone())
                            } else {
                                Err(NopalError::QueryExecutionError(
                                    "path.result requires a RETURN clause in Path Queries F4-C".into()
                                ))
                            };
                        }
                        _ => {} // fall through: path.depth/nodes/edges handled by evaluate_linear_pattern_expression
                    }
                }
                self.evaluate_linear_pattern_expression(binding, expr)
            }
            Expression::FunctionCall { name, args } if is_path_reducer(name) => {
                let prop = Self::extract_reducer_prop(args)?;
                Ok(Some(Self::evaluate_path_reducer(binding, name, prop)?))
            }
            Expression::FunctionCall { name, args } if is_path_eval(name) => {
                let quoted = Self::extract_path_eval_expr(args)?;
                Ok(Some(self.evaluate_path_eval(binding, vm_state, quoted)?))
            }
            Expression::FunctionCall { name, args } if is_path_semantic_filter(name) => {
                Ok(Some(self.evaluate_path_semantic_filter(binding, name, args)?))
            }
            Expression::FunctionCall { name, args } if is_path_embedding_fn(name) => {
                Ok(Some(self.evaluate_path_embedding_function(binding, name, args)?))
            }
            e if operators::is_seeded_predicate(e) => Ok(Some(PropertyValue::Bool(true))),
            Expression::FunctionCall { .. } => Err(operators::unsupported_here(expr)),
            Expression::BinaryOp { left, op, right } => {
                if *op == BinaryOperator::And || *op == BinaryOperator::Or {
                    let value = self.evaluate_linear_pattern_condition_with_vm(binding, expr, vm_state)?;
                    return Ok(Some(PropertyValue::Bool(value)));
                }

                let left_value =
                    self.evaluate_linear_pattern_expression_with_vm(binding, left, vm_state)?;
                let right_value =
                    self.evaluate_linear_pattern_expression_with_vm(binding, right, vm_state)?;

                match (left_value, right_value) {
                    (Some(left), Some(right)) => {
                        Ok(Some(self.evaluate_path_vm_binary(op, left, right)?))
                    }
                    _ => Ok(None),
                }
            }
            Expression::UnaryOp { op, expr } => {
                let value = self.evaluate_linear_pattern_expression_with_vm(binding, expr, vm_state)?;
                match value {
                    Some(value) => Ok(Some(self.evaluate_path_vm_unary(op, value)?)),
                    None => Ok(None),
                }
            }
            Expression::NamedArg { name, .. } => Err(NopalError::QueryExecutionError(format!(
                "named argument `{name}` is only valid inside hybrid(...)"
            ))),
            Expression::Exists(_) => Err(operators::unsupported_here(expr)),
            Expression::Wildcard => Err(operators::unsupported_here(expr)),
        }
    }

    fn evaluate_linear_pattern_condition_with_vm(
        &self,
        binding: &LinearPatternBinding,
        expr: &Expression,
        vm_state: Option<&PathVmState>,
    ) -> Result<bool> {
        if let Expression::BinaryOp { left, op, right } = expr {
            match op {
                BinaryOperator::And => {
                    return Ok(
                        self.evaluate_linear_pattern_condition_with_vm(binding, left, vm_state)?
                            && self.evaluate_linear_pattern_condition_with_vm(
                                binding, right, vm_state,
                            )?,
                    );
                }
                BinaryOperator::Or => {
                    return Ok(
                        self.evaluate_linear_pattern_condition_with_vm(binding, left, vm_state)?
                            || self.evaluate_linear_pattern_condition_with_vm(
                                binding, right, vm_state,
                            )?,
                    );
                }
                _ => {}
            }
        }

        match self.evaluate_linear_pattern_expression_with_vm(binding, expr, vm_state)? {
            Some(PropertyValue::Bool(value)) => Ok(value),
            Some(other) => Err(NopalError::QueryExecutionError(format!(
                "Path-aware WHERE expression must evaluate to Bool, got {:?}",
                other
            ))),
            None => Ok(false),
        }
    }

    // ─── End F3 ──────────────────────────────────────────────────────────────

    fn project_linear_pattern_binding(
        &self,
        binding: &LinearPatternBinding,
        projections: &[String],
    ) -> Row {
        let mut row = Row::new();

        for proj in projections {
            if proj == "*" {
                for (var, node) in &binding.node_vars {
                    self.populate_row_with_node(&mut row, var, node);
                }
                for (var, edge) in &binding.edge_vars {
                    self.populate_row_with_edge(&mut row, var, edge);
                }
                continue;
            }

            let parts: Vec<&str> = proj.split('.').collect();
            if parts.len() == 2 {
                let var = parts[0];
                let prop = parts[1];

                if prop == "*" {
                    if let Some(node) = binding.node_vars.get(var) {
                        self.populate_row_with_node(&mut row, var, node);
                    } else if let Some(edge) = binding.edge_vars.get(var) {
                        self.populate_row_with_edge(&mut row, var, edge);
                    }
                    continue;
                }

                if let Ok(Some(value)) = self.evaluate_linear_pattern_expression(
                    binding,
                    &Expression::Property {
                        variable: var.to_string(),
                        property: prop.to_string(),
                    },
                ) {
                    row.set(proj.clone(), value);
                }
            } else if parts.len() == 1
                && let Ok(Some(value)) = self.evaluate_linear_pattern_expression(
                    binding,
                    &Expression::Property {
                        variable: parts[0].to_string(),
                        property: String::new(),
                    },
                ) {
                    row.set(proj.clone(), value);
                }
        }

        row
    }

    fn populate_row_with_node(&self, row: &mut Row, var: &str, node: &Node) {
        for (key, value) in crate::query::nql::reserved::node_columns(var, node) {
            row.set(key, value);
        }
    }

    fn populate_row_with_edge(&self, row: &mut Row, var: &str, edge: &Edge) {
        for (key, value) in crate::query::nql::reserved::edge_columns(var, edge) {
            row.set(key, value);
        }
    }

    fn execute_pattern_aggregations(
        &self,
        matches: &[operators::PatternMatch],
        query: &Query,
        source_var: &str,
        target_var: &str,
        edge_var: Option<&str>,
        algo_cache: &aggregations::AlgoResults,
    ) -> Result<QueryResult> {
        let columns: Vec<String> = query.find.projections.iter()
            .enumerate()
            .map(|(idx, p)| {
                match p {
                    Projection::Expression { expr, alias } => {
                        if let Some(a) = alias {
                            a.clone()
                        } else if let Expression::Property { variable: v, property: prop } = expr {
                            if prop.is_empty() {
                                v.clone()
                            } else {
                                property_projection_key(v, prop)
                            }
                        } else if let Expression::FunctionCall { name, .. } = expr {
                            name.clone()
                        } else {
                            format!("col_{}", idx)
                        }
                    }
                    Projection::Wildcard => "*".to_string(),
                    Projection::All(var) => format!("all({})", var),
                }
            })
            .collect();

        // Sin `group by`, las propiedades proyectadas junto a un agregado son
        // las llaves (agrupamiento implícito), como en el camino de un nodo
        // (`execute_aggregations`) y en el lineal (`aggregate_bindings`).
        // Hasta 0.11.10 este camino ponía todo en un grupo y devolvía una
        // fila con los valores del primer match.
        let implicit_group_by = match &query.group_by {
            Some(_) => None,
            None => {
                let keys: Vec<Expression> = query.find.projections.iter()
                    .filter_map(|p| match p {
                        Projection::Expression { expr: e @ Expression::Property { .. }, .. } => Some(e.clone()),
                        _ => None,
                    })
                    .collect();
                (!keys.is_empty()).then_some(GroupByClause { expressions: keys })
            }
        };
        let group_by = query.group_by.as_ref().or(implicit_group_by.as_ref());

        // Grupos en orden de aparición (`group_ops`, #364). Hasta 0.10.10 un
        // `HashMap`: el orden de los grupos no estaba definido.
        let grouped: Vec<(Vec<PropertyValue>, Vec<&operators::PatternMatch>)> = match group_by {
            Some(group_by) => group_ops::group_rows(matches.iter().collect(), &group_by.expressions, &mut |m, e| {
                self.evaluate_pattern_expression(m, e, source_var, target_var)
            })?,
            None => vec![(Vec::new(), matches.iter().collect())],
        };

        let mut result = QueryResult::new(columns.clone());

        // Sin claves y sin filas queda un grupo vacío y sale una fila
        // (`count(*)` = 0), como en los otros caminos (#364). Hasta 0.11.19
        // este camino lo saltaba y no devolvía ninguna fila. Con claves,
        // `group_rows` no da grupos vacíos.
        for (group_key_values, group_matches) in grouped {
            if let Some(having) = &query.having
                && !self.evaluate_pattern_group_condition(
                    &group_matches,
                    &having.condition,
                    source_var,
                    target_var,
                    edge_var,
                    group_by,
                    &group_key_values,
                    algo_cache,
                )? {
                    continue;
            }

            let mut row = Row::new();

            for (idx, projection) in query.find.projections.iter().enumerate() {
                match projection {
                    Projection::Expression { expr, alias } => {
                        let key = columns[idx].clone();

                        let value = if self.is_pattern_aggregation_expr(expr) {
                            self.evaluate_pattern_aggregation(
                                expr,
                                &group_matches,
                                source_var,
                                target_var,
                                edge_var,
                                algo_cache,
                            )?
                        } else {
                            match group_matches.first() {
                                Some(first) => self
                                    .evaluate_pattern_expression(first, expr, source_var, target_var)?
                                    .unwrap_or(PropertyValue::Null),
                                None => PropertyValue::Null,
                            }
                        };

                        let output_key = alias.clone().unwrap_or(key);
                        row.set(output_key, value);
                    }
                    Projection::Wildcard | Projection::All(_) => {
                        return Err(NopalError::QueryExecutionError(
                            "Wildcard/all() projections are not supported with pattern aggregations".into()
                        ));
                    }
                }
            }

            result.add_row(row);
        }

        Ok(result)
    }

    fn is_pattern_aggregation_expr(&self, expr: &Expression) -> bool {
        match expr {
            Expression::FunctionCall { name, .. } => {
                let lower = name.to_lowercase();
                matches!(
                    lower.as_str(),
                    "count" | "sum" | "avg" | "min" | "max"
                ) || expr.is_algorithm()
            }
            _ => false,
        }
    }

    fn resolve_pattern_vars_for_query(
        &self,
        source_var: Option<&str>,
        target_var: Option<&str>,
        edge_var: Option<&str>,
        query: &Query,
    ) -> (String, String) {
        let mut resolved_source = source_var.unwrap_or("n").to_string();
        let mut resolved_target = target_var.unwrap_or("m").to_string();
        let source_missing = source_var.is_none();
        let target_missing = target_var.is_none();

        if !source_missing && !target_missing {
            return (resolved_source, resolved_target);
        }

        let mut vars: Vec<String> = Vec::new();
        for proj in &query.find.projections {
            match proj {
                Projection::All(var) => {
                    if !vars.contains(var) {
                        vars.push(var.clone());
                    }
                }
                Projection::Expression { expr, .. } => {
                    self.collect_property_vars(expr, &mut vars);
                }
                Projection::Wildcard => {}
            }
        }
        if let Some(filter) = &query.filter {
            self.collect_property_vars(&filter.condition, &mut vars);
        }

        if let Some(edge_name) = edge_var {
            vars.retain(|v| v != edge_name);
        }
        // Un extremo anónimo nunca toma el nombre que el patrón ya da al otro
        // extremo: en `()-[:F]->(u)` la `u` proyectada es el destino. Hasta
        // 0.9.3 la adivinanza la asignaba al origen y `find u.name`
        // devolvía los orígenes (#293).
        if let Some(named) = source_var {
            vars.retain(|v| v != named);
        }
        if let Some(named) = target_var {
            vars.retain(|v| v != named);
        }

        if source_missing
            && let Some(first) = vars.first() {
                resolved_source = first.clone();
        }

        if target_missing {
            let candidate = vars.into_iter().find(|v| v != &resolved_source);
            if let Some(v) = candidate {
                resolved_target = v;
            }
        }

        (resolved_source, resolved_target)
    }

    fn collect_property_vars(&self, expr: &Expression, vars: &mut Vec<String>) {
        match expr {
            Expression::Property { variable, .. } => {
                if !vars.contains(variable) {
                    vars.push(variable.clone());
                }
            }
            Expression::BinaryOp { left, right, .. } => {
                self.collect_property_vars(left, vars);
                self.collect_property_vars(right, vars);
            }
            Expression::UnaryOp { expr, .. } => {
                self.collect_property_vars(expr, vars);
            }
            Expression::FunctionCall { args, .. } => {
                for arg in args {
                    self.collect_property_vars(arg, vars);
                }
            }
            Expression::Exists(e) => {
                if let Some(anchor) = e.anchor()
                    && !vars.iter().any(|v| v == anchor)
                {
                    vars.push(anchor.to_string());
                }
            }
            _ => {}
        }
    }

    fn evaluate_pattern_aggregation(
        &self,
        expr: &Expression,
        group_matches: &[&operators::PatternMatch],
        source_var: &str,
        target_var: &str,
        edge_var: Option<&str>,
        algo_cache: &aggregations::AlgoResults,
    ) -> Result<PropertyValue> {
        let Expression::FunctionCall { name, args } = expr else {
            return Err(NopalError::QueryExecutionError(
                "Not an aggregation expression".into()
            ));
        };

        // Algorithm functions (degree, pagerank, community, ...) operate per
        // node. For a group, we resolve the value of the node referenced by
        // the function's argument (typically the source variable) using the
        // first match in the group. When grouping by source-node properties,
        // the source node is identical for all matches in a group.
        if expr.is_algorithm() {
            let var = match args.first() {
                Some(Expression::Property { variable, property })
                    if property.is_empty() => variable.clone(),
                _ => return Ok(PropertyValue::Null),
            };
            let Some(first) = group_matches.first() else {
                return Ok(PropertyValue::Null);
            };
            let node_id = if var == source_var {
                first.source.id
            } else if var == target_var {
                first.target.id
            } else {
                return Ok(PropertyValue::Null);
            };
            return Ok(lookup_algo_value(name, &node_id, algo_cache));
        }

        if let Some(value) = group_ops::sql_aggregate(name, args, group_matches, &mut |m, e| {
            self.evaluate_pattern_group_expression(m, e, source_var, target_var, edge_var, Some(algo_cache))
        })? {
            return Ok(value);
        }
        Err(NopalError::QueryExecutionError(format!("Unsupported aggregation for relationship patterns: {name}")))
    }

    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::too_many_arguments)]
    fn evaluate_pattern_group_condition(
        &self,
        group_matches: &[&operators::PatternMatch],
        expr: &Expression,
        source_var: &str,
        target_var: &str,
        edge_var: Option<&str>,
        group_by: Option<&GroupByClause>,
        group_key_values: &[PropertyValue],
        algo_cache: &aggregations::AlgoResults,
    ) -> Result<bool> {
        value_ops::condition(expr, &mut |e| {
            self.pattern_group_leaf(group_matches, e, source_var, target_var, edge_var, group_by, group_key_values, algo_cache)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn pattern_group_leaf(
        &self,
        group_matches: &[&operators::PatternMatch],
        expr: &Expression,
        source_var: &str,
        target_var: &str,
        edge_var: Option<&str>,
        group_by: Option<&GroupByClause>,
        group_key_values: &[PropertyValue],
        algo_cache: &aggregations::AlgoResults,
    ) -> Result<Option<PropertyValue>> {
        match expr {
            Expression::Literal(v) => Ok(Some(v.clone())),
            Expression::FunctionCall { .. } => Ok(Some(self.evaluate_pattern_aggregation(
                expr,
                group_matches,
                source_var,
                target_var,
                edge_var,
                algo_cache,
            )?)),
            Expression::Property { .. } => {
                if let Some(group_by_clause) = group_by
                    && let Some(idx) = group_by_clause.expressions.iter().position(|e| e == expr)
                    && let Some(v) = group_key_values.get(idx) {
                        return Ok(Some(v.clone()));
                }

                match group_matches.first() {
                    Some(m) => self.evaluate_pattern_group_expression(m, expr, source_var, target_var, edge_var, None),
                    None => Ok(None),
                }
            }
            other => Err(operators::unsupported_here(other)),
        }
    }

    /// The value of `expr` for one match of a group: the argument of an
    /// aggregate (`sum(l.gramos * 2)`, `max(degree(e))`, #269).
    fn evaluate_pattern_group_expression(
        &self,
        m: &operators::PatternMatch,
        expr: &Expression,
        source_var: &str,
        target_var: &str,
        edge_var: Option<&str>,
        algo_cache: Option<&aggregations::AlgoResults>,
    ) -> Result<Option<PropertyValue>> {
        value_ops::scalar(expr, &mut |e| match e {
            Expression::Property { variable, property } if property.is_empty() => Ok({
                if variable == source_var {
                    Some(PropertyValue::String(m.source.id.to_string()))
                } else if variable == target_var {
                    Some(PropertyValue::String(m.target.id.to_string()))
                } else if Some(variable.as_str()) == edge_var {
                    m.edge.as_ref().map(|e| PropertyValue::String(e.id.to_string()))
                } else {
                    None
                }
            }),
            // A per-node algorithm, for the node of this match.
            Expression::FunctionCall { name, args } if e.is_algorithm() => {
                let (Some(cache), Some(Expression::Property { variable, property })) = (algo_cache, args.first()) else {
                    return Err(operators::unsupported_here(e));
                };
                if !property.is_empty() {
                    return Err(operators::unsupported_here(e));
                }
                let node_id = if variable == source_var {
                    m.source.id
                } else if variable == target_var {
                    m.target.id
                } else {
                    return Err(operators::unsupported_here(e));
                };
                Ok(algo_condition_value(name, &node_id, cache))
            }
            _ => operators::eval_pattern_expression(m, e, source_var, target_var),
        })
    }

    /// Apply WHERE filter
    fn apply_filter(
        &self,
        nodes: Vec<crate::types::Node>,
        condition: &Expression,
        variable: &str,
    ) -> Result<Vec<crate::types::Node>> {
        let filtered: Result<Vec<_>> = nodes
            .into_iter()
            .filter_map(|node| match self.evaluate_condition(&node, condition, variable) {
                Ok(true) => Some(Ok(node)),
                Ok(false) => None,
                Err(err) => Some(Err(err)),
            })
            .collect();

        filtered
    }

    /// Evaluate condition on a node (with AND/OR support)
    fn evaluate_condition(&self, node: &crate::types::Node, expr: &Expression, variable: &str) -> Result<bool> {
        value_ops::condition(expr, &mut |e| self.node_leaf(node, e, variable))
    }

    /// What `evaluate_condition` resolves itself: literals, properties of
    /// `variable`, and the predicates that read the graph.
    fn node_leaf(&self, node: &crate::types::Node, expr: &Expression, variable: &str) -> Result<Option<PropertyValue>> {
        match expr {
            // Embedding predicates: has_embedding(var, "model")
            #[cfg(feature = "embeddings")]
            Expression::FunctionCall { name, args } if name.to_lowercase() == "has_embedding" => {
                self.evaluate_embedding_predicate(node, args).map(|b| Some(PropertyValue::Bool(b)))
            }
            // Ontology predicates: instanceOf(var, "ClassName") and subClassOf(var, "ClassName")
            Expression::FunctionCall { name, args }
                if matches!(name.to_lowercase().as_str(), "instanceof" | "subclassof") =>
            {
                Ok(Some(PropertyValue::Bool(self.evaluate_ontology_predicate(node, name, args, variable)?)))
            }
            // is_class(n) (#411): lo único que mira es el tipo de nodo.
            e if is_class_call(e).is_some() => {
                let Some(var) = is_class_call(e) else { unreachable!() };
                Ok((var == variable).then(|| PropertyValue::Bool(node.kind == crate::types::NodeKind::Class)))
            }
            _ => self.evaluate_expression(node, expr, variable),
        }
    }

    /// Evaluate `instanceOf(var, "ClassName")` and `subClassOf(var, "ClassName")` predicates.
    ///
    /// Returns `false` if no TaxonomyIndex is registered or the class is
    /// unknown, and an error if the class has a prefix the catalog lacks.
    fn evaluate_ontology_predicate(
        &self,
        node: &crate::types::Node,
        name: &str,
        args: &[Expression],
        variable: &str,
    ) -> Result<bool> {
        if args.len() != 2 {
            return Ok(false);
        }
        // Second argument must be a string literal naming the target class.
        let class_name = match &args[1] {
            Expression::Literal(crate::types::PropertyValue::String(s)) => s.clone(),
            _ => return Ok(false),
        };
        // First argument must reference the correct variable (or be ignored if not applicable).
        if let Expression::Property { variable: var, .. } = &args[0] && var != variable {
            return Ok(false);
        }

        // Get taxonomy snapshot (non-blocking clone). The class may be named by
        // label, `prefix:Local` or full IRI.
        let Some(mut tax) = self.graph.get_taxonomy_sync() else {
            return Ok(false);
        };
        let Some(class_id) = tax.resolve_class_in_query(name, &class_name)? else {
            return Ok(false);
        };

        Ok(self.evaluate_node_ontology_predicate(node, name, &mut tax, class_id))
    }

    fn evaluate_node_ontology_predicate(
        &self,
        node: &crate::types::Node,
        name: &str,
        tax: &mut crate::index::TaxonomyIndex,
        parent_id: NodeId,
    ) -> bool {
        match name.to_lowercase().as_str() {
            "instanceof" => {
                if node.kind != crate::types::NodeKind::Individual {
                    return false;
                }
                // Every declared type counts (the `instanceOf` edges), direct
                // or inherited; a node without registered types is read by label.
                tax.is_instance_of(node.id, &node.label, parent_id)
            }
            "subclassof" => {
                if node.kind != crate::types::NodeKind::Class {
                    return false;
                }
                tax.is_class_subclass_of(node.id, &node.label, parent_id)
            }
            _ => false,
        }
    }

    fn evaluate_path_semantic_filter(
        &self,
        binding: &LinearPatternBinding,
        name: &str,
        args: &[Expression],
    ) -> Result<PropertyValue> {
        if args.len() != 1 {
            return Err(NopalError::QueryExecutionError(format!(
                "{} requires exactly 1 string literal class name in Path Queries F4-D.1",
                name
            )));
        }

        let class_name = match &args[0] {
            Expression::Literal(PropertyValue::String(s)) => s.clone(),
            _ => {
                return Err(NopalError::QueryExecutionError(format!(
                    "{} requires a string literal class name in Path Queries F4-D.1",
                    name
                )))
            }
        };

        let Some(mut tax) = self.graph.get_taxonomy_sync() else {
            return Ok(PropertyValue::Bool(false));
        };
        let Some(parent_id) = tax.resolve_class_in_query(name, &class_name)? else {
            return Ok(PropertyValue::Bool(false));
        };

        let lower = name.to_lowercase();
        let predicate = if lower.ends_with("instanceof") {
            "instanceof"
        } else if lower.ends_with("subclassof") {
            "subclassof"
        } else {
            return Err(NopalError::QueryExecutionError(format!(
                "Unsupported semantic path filter '{}' in Path Queries F4-D.1",
                name
            )));
        };

        let matches_node =
            |node: &crate::types::Node, this: &Self, tax: &mut crate::index::TaxonomyIndex| {
                this.evaluate_node_ontology_predicate(node, predicate, tax, parent_id)
            };

        let result = match lower.as_str() {
            "path_start_instanceof" | "path_start_subclassof" => binding
                .nodes
                .first()
                .is_some_and(|node| matches_node(node, self, &mut tax)),
            "path_end_instanceof" | "path_end_subclassof" => binding
                .nodes
                .last()
                .is_some_and(|node| matches_node(node, self, &mut tax)),
            "path_any_instanceof" | "path_any_subclassof" => binding
                .nodes
                .iter()
                .any(|node| matches_node(node, self, &mut tax)),
            "path_all_instanceof" | "path_all_subclassof" => binding
                .nodes
                .iter()
                .all(|node| matches_node(node, self, &mut tax)),
            _ => {
                return Err(NopalError::QueryExecutionError(format!(
                    "Unsupported semantic path filter '{}' in Path Queries F4-D.1",
                    name
                )))
            }
        };

        Ok(PropertyValue::Bool(result))
    }

    #[cfg(feature = "embeddings")]
    fn path_has_embeddings(
        &self,
        binding: &LinearPatternBinding,
        node_model: &str,
        edge_model: &str,
    ) -> Result<bool> {
        if binding.nodes.is_empty() || binding.edges.is_empty() {
            return Ok(false);
        }
        for node in &binding.nodes {
            if !self.graph.try_node_embedding_exists_sync(node.id, node_model)? {
                return Ok(false);
            }
        }
        for edge in &binding.edges {
            if !self.graph.try_edge_embedding_exists_sync(edge.id, edge_model)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    #[cfg(feature = "embeddings")]
    fn pattern_has_embeddings(
        &self,
        binding: &LinearPatternBinding,
        node_model: &str,
        edge_model: &str,
    ) -> Result<bool> {
        if binding.nodes.is_empty() || binding.edges.is_empty() {
            return Ok(false);
        }

        for node in &binding.nodes {
            if !self.graph.try_node_embedding_exists_sync(node.id, node_model)? {
                return Ok(false);
            }
        }
        for edge in &binding.edges {
            if !self.graph.try_edge_embedding_exists_sync(edge.id, edge_model)? {
                return Ok(false);
            }
        }

        Ok(true)
    }

    #[cfg(feature = "embeddings")]
    fn build_path_embedding_vector(
        &self,
        binding: &LinearPatternBinding,
        node_model: &str,
        edge_model: &str,
    ) -> Result<Vec<f32>> {
        Ok(self.build_path_embedding_parts(binding, node_model, edge_model)?.vector)
    }

    /// Construye el vector E-7 del path y conserva las dimensiones de sus dos
    /// mitades para que los errores de dimensión digan de dónde sale el tamaño.
    ///
    /// El vector es siempre `media(nodos) ‖ media(aristas)`: si una arista del
    /// path no tiene embedding para `edge_model` la llamada falla (no se recorta
    /// a la mitad de los nodos), así que para un par de modelos con dimensiones
    /// fijas todos los paths miden lo mismo: `node_dim + edge_dim`.
    #[cfg(feature = "embeddings")]
    fn build_path_embedding_parts(
        &self,
        binding: &LinearPatternBinding,
        node_model: &str,
        edge_model: &str,
    ) -> Result<PathEmbeddingParts> {
        if binding.nodes.is_empty() || binding.edges.is_empty() {
            return Err(NopalError::QueryExecutionError(
                "PathEmbedding requires a materialized linear path with at least one relationship in E-7".into(),
            ));
        }

        if binding.nodes.len() != binding.edges.len() + 1 {
            return Err(NopalError::QueryExecutionError(format!(
                "PathEmbedding E-7 expects nodes = edges + 1, got {} nodes and {} edges",
                binding.nodes.len(),
                binding.edges.len()
            )));
        }

        let mut node_vectors: Vec<Vec<f32>> = Vec::with_capacity(binding.nodes.len());
        for node in &binding.nodes {
            let emb = self.graph.get_node_embedding_sync(node.id, node_model)?;
            node_vectors.push(emb.vector);
        }

        let node_dim = node_vectors
            .first()
            .map(|v| v.len())
            .ok_or_else(|| NopalError::QueryExecutionError("PathEmbedding E-7: empty node vector set".into()))?;

        if node_vectors.iter().any(|v| v.len() != node_dim) {
            return Err(NopalError::QueryExecutionError(
                format!(
                    "PathEmbedding E-7: inconsistent node embedding dimensions for model '{}'",
                    node_model
                ),
            ));
        }

        let mut mean_nodes = vec![0.0f32; node_dim];
        for vector in &node_vectors {
            for (i, value) in vector.iter().enumerate() {
                mean_nodes[i] += *value;
            }
        }
        let node_count = node_vectors.len() as f32;
        for value in &mut mean_nodes {
            *value /= node_count;
        }

        let mut edge_vectors: Vec<Vec<f32>> = Vec::with_capacity(binding.edges.len());
        for edge in &binding.edges {
            let emb = self.graph.get_edge_embedding_sync(edge.id, edge_model)?;
            edge_vectors.push(emb.vector);
        }

        let edge_dim = edge_vectors
            .first()
            .map(|v| v.len())
            .ok_or_else(|| NopalError::QueryExecutionError("PathEmbedding E-7: empty edge vector set".into()))?;

        if edge_vectors.iter().any(|v| v.len() != edge_dim) {
            return Err(NopalError::QueryExecutionError(
                format!(
                    "PathEmbedding E-7: inconsistent edge embedding dimensions for model '{}'",
                    edge_model
                ),
            ));
        }

        let mut mean_edges = vec![0.0f32; edge_dim];
        for vector in &edge_vectors {
            for (i, value) in vector.iter().enumerate() {
                mean_edges[i] += *value;
            }
        }
        let edge_count = edge_vectors.len() as f32;
        for value in &mut mean_edges {
            *value /= edge_count;
        }

        let mut combined = mean_nodes;
        combined.extend(mean_edges);
        Ok(PathEmbeddingParts {
            vector: combined,
            node_dim,
            edge_dim,
        })
    }

    #[cfg(feature = "embeddings")]
    fn build_pattern_embedding_vector(
        &self,
        binding: &LinearPatternBinding,
        node_model: &str,
        edge_model: &str,
    ) -> Result<Vec<f32>> {
        if binding.nodes.is_empty() || binding.edges.is_empty() {
            return Err(NopalError::QueryExecutionError(
                "PatternEmbedding requires a materialized linear path with at least one relationship in E-3".into(),
            ));
        }

        if binding.nodes.len() != binding.edges.len() + 1 {
            return Err(NopalError::QueryExecutionError(format!(
                "PatternEmbedding E-3 expects nodes = edges + 1, got {} nodes and {} edges",
                binding.nodes.len(),
                binding.edges.len()
            )));
        }

        let mut combined = Vec::new();
        let mut node_dim: Option<usize> = None;
        let mut edge_dim: Option<usize> = None;

        for (index, node) in binding.nodes.iter().enumerate() {
            let embedding = self.graph.get_node_embedding_sync(node.id, node_model)?;
            let current_node_dim = embedding.vector.len();
            if let Some(expected) = node_dim {
                if expected != current_node_dim {
                    return Err(NopalError::QueryExecutionError(format!(
                        "PatternEmbedding E-3: inconsistent node embedding dimensions for model '{}': expected {}, got {}",
                        node_model, expected, current_node_dim
                    )));
                }
            } else {
                node_dim = Some(current_node_dim);
            }
            combined.extend(embedding.vector);

            if index < binding.edges.len() {
                let edge = &binding.edges[index];
                let embedding = self.graph.get_edge_embedding_sync(edge.id, edge_model)?;
                let current_edge_dim = embedding.vector.len();
                if let Some(expected) = edge_dim {
                    if expected != current_edge_dim {
                        return Err(NopalError::QueryExecutionError(format!(
                            "PatternEmbedding E-3: inconsistent edge embedding dimensions for model '{}': expected {}, got {}",
                            edge_model, expected, current_edge_dim
                        )));
                    }
                } else {
                    edge_dim = Some(current_edge_dim);
                }
                combined.extend(embedding.vector);
            }
        }

        Ok(combined)
    }

    fn evaluate_path_embedding_function(
        &self,
        binding: &LinearPatternBinding,
        name: &str,
        args: &[Expression],
    ) -> Result<PropertyValue> {
        #[cfg(feature = "embeddings")]
        {
            let lower = name.to_lowercase();
            match lower.as_str() {
                "path_has_embeddings" => {
                    if args.len() == 1 {
                        Err(NopalError::QueryExecutionError(
                            "path_has_embeddings(\"model\") was replaced in PathEmbedding E-7; use path_has_embeddings(node_model, edge_model)".into(),
                        ))
                    } else if args.len() != 2 {
                        Err(NopalError::QueryExecutionError(
                            "path_has_embeddings(node_model, edge_model) requires exactly 2 string literal model names in PathEmbedding E-7".into(),
                        ))
                    } else {
                        let node_model = match &args[0] {
                            Expression::Literal(PropertyValue::String(s)) => s.clone(),
                            _ => {
                                return Err(NopalError::QueryExecutionError(
                                    "path_has_embeddings(node_model, edge_model) requires a string literal node model as first argument in PathEmbedding E-7".into(),
                                ))
                            }
                        };
                        let edge_model = match &args[1] {
                            Expression::Literal(PropertyValue::String(s)) => s.clone(),
                            _ => {
                                return Err(NopalError::QueryExecutionError(
                                    "path_has_embeddings(node_model, edge_model) requires a string literal edge model as second argument in PathEmbedding E-7".into(),
                                ))
                            }
                        };
                        Ok(PropertyValue::Bool(
                            self.path_has_embeddings(binding, &node_model, &edge_model)?,
                        ))
                    }
                }
                "path_embedding" => {
                    if args.len() != 2 {
                        Err(NopalError::QueryExecutionError(
                            "path_embedding(node_model, edge_model) requires exactly 2 string literal model names in PathEmbedding E-7".into(),
                        ))
                    } else {
                        let node_model = match &args[0] {
                            Expression::Literal(PropertyValue::String(s)) => s.clone(),
                            _ => {
                                return Err(NopalError::QueryExecutionError(
                                    "path_embedding(node_model, edge_model) requires a string literal node model as first argument in PathEmbedding E-7".into(),
                                ))
                            }
                        };
                        let edge_model = match &args[1] {
                            Expression::Literal(PropertyValue::String(s)) => s.clone(),
                            _ => {
                                return Err(NopalError::QueryExecutionError(
                                    "path_embedding(node_model, edge_model) requires a string literal edge model as second argument in PathEmbedding E-7".into(),
                                ))
                            }
                        };
                        let vector =
                            self.build_path_embedding_vector(binding, &node_model, &edge_model)?;
                        Ok(PropertyValue::List(
                            vector
                                .into_iter()
                                .map(|value| PropertyValue::Float(value as f64))
                                .collect(),
                        ))
                    }
                }
                "pattern_has_embeddings" => {
                    if args.len() == 1 {
                        Err(NopalError::QueryExecutionError(
                            "pattern_has_embeddings(\"model\") was replaced in PatternEmbedding E-3; use pattern_has_embeddings(node_model, edge_model)".into(),
                        ))
                    } else if args.len() != 2 {
                        Err(NopalError::QueryExecutionError(
                            "pattern_has_embeddings(node_model, edge_model) requires exactly 2 string literal model names in PatternEmbedding E-3".into(),
                        ))
                    } else {
                        let node_model = match &args[0] {
                            Expression::Literal(PropertyValue::String(s)) => s.clone(),
                            _ => {
                                return Err(NopalError::QueryExecutionError(
                                    "pattern_has_embeddings(node_model, edge_model) requires a string literal node model as first argument in PatternEmbedding E-3".into(),
                                ))
                            }
                        };
                        let edge_model = match &args[1] {
                            Expression::Literal(PropertyValue::String(s)) => s.clone(),
                            _ => {
                                return Err(NopalError::QueryExecutionError(
                                    "pattern_has_embeddings(node_model, edge_model) requires a string literal edge model as second argument in PatternEmbedding E-3".into(),
                                ))
                            }
                        };
                        Ok(PropertyValue::Bool(
                            self.pattern_has_embeddings(binding, &node_model, &edge_model)?,
                        ))
                    }
                }
                "pattern_embedding" => {
                    if args.len() != 2 {
                        Err(NopalError::QueryExecutionError(
                            "pattern_embedding(node_model, edge_model) requires exactly 2 string literal model names in PatternEmbedding E-3".into(),
                        ))
                    } else {
                        let node_model = match &args[0] {
                            Expression::Literal(PropertyValue::String(s)) => s.clone(),
                            _ => {
                                return Err(NopalError::QueryExecutionError(
                                    "pattern_embedding(node_model, edge_model) requires a string literal node model as first argument in PatternEmbedding E-3".into(),
                                ))
                            }
                        };
                        let edge_model = match &args[1] {
                            Expression::Literal(PropertyValue::String(s)) => s.clone(),
                            _ => {
                                return Err(NopalError::QueryExecutionError(
                                    "pattern_embedding(node_model, edge_model) requires a string literal edge model as second argument in PatternEmbedding E-3".into(),
                                ))
                            }
                        };
                        let vector =
                            self.build_pattern_embedding_vector(binding, &node_model, &edge_model)?;
                        Ok(PropertyValue::List(
                            vector
                                .into_iter()
                                .map(|value| PropertyValue::Float(value as f64))
                                .collect(),
                        ))
                    }
                }
                "path_embedding_similarity" => {
                    // E-8: path_embedding_similarity(ref_name, node_model, edge_model)
                    if args.len() != 3 {
                        return Err(NopalError::QueryExecutionError(format!(
                            "path_embedding_similarity requires exactly 3 arguments: \
                             path_embedding_similarity(ref_name, node_model, edge_model), got {}",
                            args.len()
                        )));
                    }
                    let ref_name = match &args[0] {
                        Expression::Literal(PropertyValue::String(s)) => s.clone(),
                        _ => return Err(NopalError::QueryExecutionError(
                            "path_embedding_similarity: ref_name (arg 1) must be a string literal".into()
                        )),
                    };
                    let node_model = match &args[1] {
                        Expression::Literal(PropertyValue::String(s)) => s.clone(),
                        _ => return Err(NopalError::QueryExecutionError(
                            "path_embedding_similarity: node_model (arg 2) must be a string literal".into()
                        )),
                    };
                    let edge_model = match &args[2] {
                        Expression::Literal(PropertyValue::String(s)) => s.clone(),
                        _ => return Err(NopalError::QueryExecutionError(
                            "path_embedding_similarity: edge_model (arg 3) must be a string literal".into()
                        )),
                    };
                    let parts = self.build_path_embedding_parts(binding, &node_model, &edge_model)?;
                    let reference = self.graph.get_path_reference_embedding_sync(&ref_name, &node_model, &edge_model)?;
                    if parts.vector.len() != reference.vector.len() {
                        return Err(path_reference_dimension_mismatch(
                            "path_embedding_similarity",
                            &parts,
                            &node_model,
                            &edge_model,
                            &[(reference.name.as_str(), reference.vector.len())],
                        ));
                    }
                    let path_vec = parts.vector;
                    let score = cosine_similarity_f32(&path_vec, &reference.vector)?;
                    Ok(PropertyValue::Float(score as f64))
                }
                "path_knn_references" => {
                    // E-9: path_knn_references(node_model, edge_model, k, min_score)
                    if args.len() != 4 {
                        return Err(NopalError::QueryExecutionError(format!(
                            "path_knn_references requires exactly 4 arguments, got {}",
                            args.len()
                        )));
                    }
                    let node_model = match &args[0] {
                        Expression::Literal(PropertyValue::String(s)) => s.clone(),
                        _ => return Err(NopalError::QueryExecutionError(
                            "path_knn_references: node_model (arg 1) must be a string literal".into()
                        )),
                    };
                    let edge_model = match &args[1] {
                        Expression::Literal(PropertyValue::String(s)) => s.clone(),
                        _ => return Err(NopalError::QueryExecutionError(
                            "path_knn_references: edge_model (arg 2) must be a string literal".into()
                        )),
                    };
                    let k = match &args[2] {
                        Expression::Literal(PropertyValue::Int(n)) if *n > 0 => *n as usize,
                        _ => return Err(NopalError::QueryExecutionError(
                            "path_knn_references: k (arg 3) must be a positive integer literal".into()
                        )),
                    };
                    let min_score = match &args[3] {
                        Expression::Literal(PropertyValue::Float(f)) => *f as f32,
                        Expression::Literal(PropertyValue::Int(i)) => *i as f32,
                        _ => return Err(NopalError::QueryExecutionError(
                            "path_knn_references: min_score (arg 4) must be a numeric literal (0.0..1.0)".into()
                        )),
                    };
                    let path_vec = self.build_path_embedding_vector(binding, &node_model, &edge_model)?;
                    let norm_sq: f32 = path_vec.iter().map(|x| x * x).sum();
                    if norm_sq == 0.0 {
                        return Err(NopalError::QueryExecutionError(
                            "path_knn_references: path vector has zero norm — cannot compute similarity (PathKNN E-9)".into()
                        ));
                    }
                    let references = self.graph.get_all_path_references_for_models_sync(&node_model, &edge_model)?;
                    let mut scored: Vec<(String, f32)> = references
                        .iter()
                        .filter_map(|r| {
                            if r.vector.len() != path_vec.len() {
                                return None; // dimensión distinta → ignorar silenciosamente
                            }
                            let score = cosine_similarity_f32(&path_vec, &r.vector).ok()?;
                            if score >= min_score { Some((r.name.clone(), score)) } else { None }
                        })
                        .collect();
                    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
                    scored.truncate(k);
                    Ok(PropertyValue::List(
                        scored.into_iter()
                            .map(|(name, score)| PropertyValue::Object(vec![
                                ("name".to_string(), PropertyValue::String(name)),
                                ("score".to_string(), PropertyValue::Float(score as f64)),
                            ]))
                            .collect(),
                    ))
                }
                "path_anomaly_score" => {
                    // E-10: path_anomaly_score(node_model, edge_model)
                    // Score de anomalía = 1.0 - cosine_similarity(path_vec, centroid)
                    // El centroide es la media aritmética de todos los vectores de referencia
                    // para el par (node_model, edge_model). Score 0.0 = idéntico al centroide;
                    // score 1.0 = ortogonal u opuesto (máxima anomalía; se recorta a [0, 1]).
                    //
                    // Casos degenerados (#297):
                    // - Sin referencias para el par de modelos → 1.0 (máxima anomalía por
                    //   ausencia de baseline). Es el contrato documentado y probado; la
                    //   consulta del tutorial lo anuncia ("sin referencias, score = 1.0").
                    // - Alguna referencia con dimensión distinta a la del vector del path →
                    //   error con nombre. Antes se descartaba en silencio y, si ninguna
                    //   encajaba, el score era 1.0 fijo para todos los paths: indistinguible
                    //   de un resultado real. El vector del path mide siempre
                    //   node_dim + edge_dim, así que una referencia de otro tamaño no puede
                    //   compararse con ningún path: es un error de registro, no un dato.
                    // - Path sin embeddings (algún nodo o arista) → error de
                    //   `build_path_embedding_parts`; path de norma cero → error.
                    // - Centroide de norma cero (referencias que se cancelan) → error: no hay
                    //   dirección contra la que medir y 1.0 sería otra constante muda.
                    //
                    // La dimensión no puede validarse en `add_path_reference_embedding`:
                    // depende de los embeddings de nodos y aristas, que pueden registrarse
                    // después que la referencia.
                    if args.len() != 2 {
                        return Err(NopalError::QueryExecutionError(format!(
                            "path_anomaly_score requires exactly 2 arguments: \
                             path_anomaly_score(node_model, edge_model), got {}",
                            args.len()
                        )));
                    }
                    let node_model = match &args[0] {
                        Expression::Literal(PropertyValue::String(s)) => s.clone(),
                        _ => return Err(NopalError::QueryExecutionError(
                            "path_anomaly_score: node_model (arg 1) must be a string literal".into()
                        )),
                    };
                    let edge_model = match &args[1] {
                        Expression::Literal(PropertyValue::String(s)) => s.clone(),
                        _ => return Err(NopalError::QueryExecutionError(
                            "path_anomaly_score: edge_model (arg 2) must be a string literal".into()
                        )),
                    };
                    let parts = self.build_path_embedding_parts(binding, &node_model, &edge_model)?;
                    let norm_sq: f32 = parts.vector.iter().map(|x| x * x).sum();
                    if norm_sq == 0.0 {
                        return Err(NopalError::QueryExecutionError(
                            "path_anomaly_score: path vector has zero norm — cannot compute anomaly score (PathAnomaly E-10)".into()
                        ));
                    }
                    let references = self.graph.get_all_path_references_for_models_sync(&node_model, &edge_model)?;
                    if references.is_empty() {
                        // Sin baseline → máxima anomalía por definición (contrato documentado)
                        return Ok(PropertyValue::Float(1.0));
                    }
                    let dim = parts.vector.len();
                    let incompatible: Vec<(&str, usize)> = references
                        .iter()
                        .filter(|r| r.vector.len() != dim)
                        .map(|r| (r.name.as_str(), r.vector.len()))
                        .collect();
                    if !incompatible.is_empty() {
                        return Err(path_reference_dimension_mismatch(
                            "path_anomaly_score",
                            &parts,
                            &node_model,
                            &edge_model,
                            &incompatible,
                        ));
                    }
                    let path_vec = parts.vector;
                    // Centroide: media aritmética de los vectores de referencia
                    let n = references.len() as f32;
                    let mut centroid = vec![0.0f32; dim];
                    for reference in &references {
                        for (i, v) in reference.vector.iter().enumerate() {
                            centroid[i] += v;
                        }
                    }
                    for v in centroid.iter_mut() {
                        *v /= n;
                    }
                    // Centroide de norma cero → las referencias se cancelan entre sí
                    let centroid_norm: f32 = centroid.iter().map(|x| x * x).sum::<f32>().sqrt();
                    if centroid_norm == 0.0 {
                        return Err(NopalError::QueryExecutionError(format!(
                            "path_anomaly_score: the centroid of the {} path references for \
                             (node_model='{}', edge_model='{}') has zero norm — the references \
                             cancel each other out, so there is no baseline to compare against \
                             (PathAnomaly E-10)",
                            references.len(),
                            node_model,
                            edge_model
                        )));
                    }
                    // cosine similarity entre path y centroide (centroide no es cero)
                    let dot: f32 = path_vec.iter().zip(centroid.iter()).map(|(a, b)| a * b).sum();
                    let path_norm: f32 = path_vec.iter().map(|x| x * x).sum::<f32>().sqrt();
                    let similarity = dot / (path_norm * centroid_norm);
                    // anomaly score = 1 - similarity; clamped a [0, 1]
                    let anomaly = (1.0 - similarity).clamp(0.0, 1.0);
                    Ok(PropertyValue::Float(anomaly as f64))
                }
                "pattern_embedding_similarity" => {
                    Err(NopalError::QueryExecutionError(
                        "pattern_embedding_similarity(...) is no longer the official PatternEmbedding surface in E-3; use pattern_embedding(node_model, edge_model)".into(),
                    ))
                }
                _ => Err(NopalError::QueryExecutionError(format!(
                    "Unsupported path/pattern embedding function '{}'",
                    name
                ))),
            }
        }

        #[cfg(not(feature = "embeddings"))]
        {
            let _ = (binding, name, args);
            Err(NopalError::QueryExecutionError(
                "Path/pattern embedding functions require feature `embeddings`".into(),
            ))
        }
    }

    /// Evalúa el predicado `has_embedding(n, "model")` en una cláusula WHERE.
    ///
    /// Retorna `true` si el nodo tiene un embedding persistido para ese modelo.
    /// Usa una lectura sync no-bloqueante del árbol Sled de embeddings.
    #[cfg(feature = "embeddings")]
    fn evaluate_embedding_predicate(
        &self,
        node: &crate::types::Node,
        args: &[Expression],
    ) -> Result<bool> {
        if args.len() != 2 {
            return Ok(false);
        }
        let model = match &args[1] {
            Expression::Literal(crate::types::PropertyValue::String(s)) => s.as_str(),
            _ => return Ok(false),
        };
        self.graph.try_node_embedding_exists_sync(node.id, model)
    }

    /// Evaluate expression to get a value (with special field support)
    fn evaluate_expression(&self, node: &crate::types::Node, expr: &Expression, expected_variable: &str) -> Result<Option<PropertyValue>> {
        operators::eval_expression(node, expr, expected_variable)
    }

    pub fn take_path_profile_value(&self) -> Option<PropertyValue> {
        let mut guard = self.path_profile.lock().expect("path_profile poisoned");
        guard.take().map(|metrics| {
            PropertyValue::Object(vec![
                ("bindings_examined".to_string(), PropertyValue::Int(metrics.bindings_examined as i64)),
                ("bindings_emitted".to_string(), PropertyValue::Int(metrics.bindings_emitted as i64)),
                ("frontier_states_visited".to_string(), PropertyValue::Int(metrics.frontier_states_visited as i64)),
                ("cycle_prunes".to_string(), PropertyValue::Int(metrics.cycle_prunes as i64)),
                ("max_depth_observed".to_string(), PropertyValue::Int(metrics.max_depth_observed as i64)),
            ])
        })
    }

    fn initialize_path_profile(&self) {
        let mut guard = self.path_profile.lock().expect("path_profile poisoned");
        *guard = Some(PathProfileCounters::default());
    }

    fn reset_path_profile(&self) {
        let mut guard = self.path_profile.lock().expect("path_profile poisoned");
        *guard = None;
    }

    fn update_path_profile<F>(&self, update: F)
    where
        F: FnOnce(&mut PathProfileCounters),
    {
        let mut guard = self.path_profile.lock().expect("path_profile poisoned");
        if let Some(metrics) = guard.as_mut() {
            update(metrics);
        }
    }

    fn path_metadata_from_binding(&self, binding: &LinearPatternBinding) -> PathMetadata {
        let nodes = binding
            .nodes
            .iter()
            .map(|node| {
                PropertyValue::Object(vec![
                    ("id".to_string(), PropertyValue::String(node.id.to_string())),
                    ("label".to_string(), PropertyValue::String(node.label.clone())),
                ])
            })
            .collect();

        let edges = binding
            .edges
            .iter()
            .map(|edge| {
                PropertyValue::Object(vec![
                    ("id".to_string(), PropertyValue::String(edge.id.to_string())),
                    ("type".to_string(), PropertyValue::String(edge.edge_type.clone())),
                    ("source".to_string(), PropertyValue::String(edge.source.to_string())),
                    ("target".to_string(), PropertyValue::String(edge.target.to_string())),
                ])
            })
            .collect();

        PathMetadata {
            depth: binding.edges.len(),
            nodes: PropertyValue::List(nodes),
            edges: PropertyValue::List(edges),
        }
    }

    fn query_uses_path_metadata(&self, query: &Query) -> bool {
        query.find.projections.iter().any(|projection| match projection {
            Projection::Expression { expr, .. } => self.expression_references_path(expr),
            _ => false,
        }) || query.filter.as_ref().is_some_and(|filter| self.expression_references_path(&filter.condition))
            || query.order_by.as_ref().is_some_and(|order_by| {
                order_by.items.iter().any(|item| self.expression_references_path(&item.expression))
            })
            || query.group_by.as_ref().is_some_and(|group_by| {
                group_by.expressions.iter().any(|expr| self.expression_references_path(expr))
            })
            || query.having.as_ref().is_some_and(|having| self.expression_references_path(&having.condition))
    }

    fn query_uses_quoted_path_vm(&self, query: &Query) -> bool {
        !query.init.is_empty()
            || !query.gather.is_empty()
            || query.return_expr.is_some()  // F4-C
            || projections_contain_path_eval(&query.find.projections)
            || query
                .filter
                .as_ref()
                .is_some_and(|filter| expr_contains_path_eval(&filter.condition))
            || query.order_by.as_ref().is_some_and(|order_by| {
                order_by
                    .items
                    .iter()
                    .any(|item| expr_contains_path_eval(&item.expression))
            })
            || query.group_by.as_ref().is_some_and(|group_by| {
                group_by
                    .expressions
                    .iter()
                    .any(expr_contains_path_eval)
            })
            || query
                .having
                .as_ref()
                .is_some_and(|having| expr_contains_path_eval(&having.condition))
    }

    fn validate_path_metadata_usage(&self, query: &Query) -> Result<()> {
        let find_path_props: Vec<PathPropertyKind> = query.find.projections.iter().filter_map(|projection| {
            match projection {
                Projection::Expression { expr, .. } => self.collect_path_property_kinds(expr).into_iter().next(),
                _ => None,
            }
        }).collect();

        let filter_path_props = query.filter.as_ref()
            .map(|filter| self.collect_path_property_kinds(&filter.condition))
            .unwrap_or_default();

        let order_path_props: Vec<PathPropertyKind> = query.order_by.as_ref()
            .map(|order_by| order_by.items.iter().flat_map(|item| self.collect_path_property_kinds(&item.expression)).collect())
            .unwrap_or_default();

        let group_path_props: Vec<PathPropertyKind> = query.group_by.as_ref()
            .map(|group_by| group_by.expressions.iter().flat_map(|expr| self.collect_path_property_kinds(expr)).collect())
            .unwrap_or_default();

        let having_path_props = query.having.as_ref()
            .map(|having| self.collect_path_property_kinds(&having.condition))
            .unwrap_or_default();

        let any_path_usage = !find_path_props.is_empty()
            || !filter_path_props.is_empty()
            || !order_path_props.is_empty()
            || !group_path_props.is_empty()
            || !having_path_props.is_empty();

        if !any_path_usage {
            return Ok(());
        }

        if let Some(invalid_prop) = self.find_invalid_path_property(query) {
            return Err(NopalError::QueryExecutionError(format!(
                "Unknown path metadata property 'path.{}' in Path Queries F2",
                invalid_prop
            )));
        }

        if query.from.patterns.len() != 1 || !self.pattern_has_relationships(&query.from.patterns[0]) {
            return Err(NopalError::QueryExecutionError(
                "path.* is only supported for a single linear pattern with at least one relationship in Path Queries F2".into()
            ));
        }

        if filter_path_props.iter().any(|kind| matches!(kind, PathPropertyKind::Nodes | PathPropertyKind::Edges)) {
            return Err(NopalError::QueryExecutionError(
                "path.nodes and path.edges are only supported in FIND projections in Path Queries F2".into()
            ));
        }

        if order_path_props.iter().any(|kind| matches!(kind, PathPropertyKind::Nodes | PathPropertyKind::Edges)) {
            return Err(NopalError::QueryExecutionError(
                "path.nodes and path.edges are not supported in ORDER BY in Path Queries F2".into()
            ));
        }

        if !group_path_props.is_empty() || !having_path_props.is_empty() {
            return Err(NopalError::QueryExecutionError(
                "path.* is not supported in GROUP BY or HAVING in Path Queries F2".into()
            ));
        }

        Ok(())
    }

    fn pattern_has_relationships(&self, pattern: &Pattern) -> bool {
        pattern.elements.iter().any(|element| matches!(element, PatternElement::Relationship(_)))
    }

    fn expression_references_path(&self, expr: &Expression) -> bool {
        !self.collect_path_property_kinds(expr).is_empty()
    }

    fn find_invalid_path_property(&self, query: &Query) -> Option<String> {
        for projection in &query.find.projections {
            if let Projection::Expression { expr, .. } = projection
                && let Some(prop) = self.find_invalid_path_property_in_expr(expr) {
                    return Some(prop);
                }
        }

        if let Some(filter) = &query.filter
            && let Some(prop) = self.find_invalid_path_property_in_expr(&filter.condition) {
                return Some(prop);
            }

        if let Some(order_by) = &query.order_by {
            for item in &order_by.items {
                if let Some(prop) = self.find_invalid_path_property_in_expr(&item.expression) {
                    return Some(prop);
                }
            }
        }

        if let Some(group_by) = &query.group_by {
            for expr in &group_by.expressions {
                if let Some(prop) = self.find_invalid_path_property_in_expr(expr) {
                    return Some(prop);
                }
            }
        }

        if let Some(having) = &query.having
            && let Some(prop) = self.find_invalid_path_property_in_expr(&having.condition) {
                return Some(prop);
            }

        None
    }

    fn find_invalid_path_property_in_expr(&self, expr: &Expression) -> Option<String> {
        match expr {
            Expression::Property { variable, property } if variable == "path" => match property.as_str() {
                "depth" | "nodes" | "edges" | "start" | "end" | "state" | "result" => None,
                _ => Some(property.clone()),
            },
            Expression::BinaryOp { left, right, .. } => self
                .find_invalid_path_property_in_expr(left)
                .or_else(|| self.find_invalid_path_property_in_expr(right)),
            Expression::UnaryOp { expr, .. } => self.find_invalid_path_property_in_expr(expr),
            Expression::FunctionCall { args, .. } => args
                .iter()
                .find_map(|arg| self.find_invalid_path_property_in_expr(arg)),
            Expression::NamedArg { value, .. } => self.find_invalid_path_property_in_expr(value),
            Expression::Literal(_) | Expression::Wildcard | Expression::Property { .. } | Expression::Exists(_) => None,
        }
    }

    fn collect_path_property_kinds(&self, expr: &Expression) -> Vec<PathPropertyKind> {
        let mut kinds = Vec::new();
        self.collect_path_property_kinds_inner(expr, &mut kinds);
        kinds
    }

    fn collect_path_property_kinds_inner(&self, expr: &Expression, kinds: &mut Vec<PathPropertyKind>) {
        match expr {
            Expression::Property { variable, property } if variable == "path" => {
                match property.as_str() {
                    "depth" => kinds.push(PathPropertyKind::Depth),
                    "nodes" => kinds.push(PathPropertyKind::Nodes),
                    "edges" => kinds.push(PathPropertyKind::Edges),
                    "start" => kinds.push(PathPropertyKind::Start),
                    "end" => kinds.push(PathPropertyKind::End),
                    "state" => kinds.push(PathPropertyKind::State),
                    "result" => kinds.push(PathPropertyKind::Result),
                    _ => {}
                }
            }
            Expression::BinaryOp { left, right, .. } => {
                self.collect_path_property_kinds_inner(left, kinds);
                self.collect_path_property_kinds_inner(right, kinds);
            }
            Expression::UnaryOp { expr, .. } => self.collect_path_property_kinds_inner(expr, kinds),
            Expression::FunctionCall { args, .. } => {
                for arg in args {
                    self.collect_path_property_kinds_inner(arg, kinds);
                }
            }
            Expression::NamedArg { value, .. } => self.collect_path_property_kinds_inner(value, kinds),
            Expression::Literal(_) | Expression::Wildcard | Expression::Property { .. } | Expression::Exists(_) => {}
        }
    }


    /// Apply ORDER BY to query result (I1)
    /// Sorts the rows. A property (or a column, by its name) is read from
    /// the row; an expression with operators is evaluated over the row keys
    /// of its leaves (`split_computed`, #269).
    fn apply_order_by(&self, result: &mut QueryResult, order_by: &OrderByClause) -> Result<()> {
        let mut keyed: Vec<(Vec<Option<PropertyValue>>, Row)> = Vec::with_capacity(result.rows.len());
        for row in std::mem::take(&mut result.rows) {
            let mut keys = Vec::with_capacity(order_by.items.len());
            for item in &order_by.items {
                let key = match &item.expression {
                    Expression::Property { variable, property } => {
                        row.get(&property_projection_key(variable, property)).cloned()
                    }
                    e if is_computed(e) => value_ops::scalar(e, &mut |leaf| match leaf {
                        Expression::Literal(v) => Ok(Some(v.clone())),
                        Expression::Property { variable, property } => {
                            Ok(row.get(&property_projection_key(variable, property)).cloned())
                        }
                        other => Err(operators::unsupported_here(other)),
                    })?,
                    _ => None,
                };
                keys.push(key);
            }
            keyed.push((keys, row));
        }
        keyed.sort_by(|(a, _), (b, _)| {
            for (item, (av, bv)) in order_by.items.iter().zip(a.iter().zip(b)) {
                let ordering = match (av, bv) {
                    (Some(av), Some(bv)) => av.cmp(bv),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                };
                let ordering = match item.order {
                    SortOrder::Desc => ordering.reverse(),
                    SortOrder::Asc => ordering,
                };
                if ordering != std::cmp::Ordering::Equal {
                    return ordering;
                }
            }
            std::cmp::Ordering::Equal
        });
        result.rows = keyed.into_iter().map(|(_, row)| row).collect();
        Ok(())
    }

    fn apply_distinct_if_needed(
        &self,
        result: &mut QueryResult,
        find: &crate::query::nql::parser::ast::FindClause,
    ) {
        if !find.distinct {
            return;
        }

        let distinct_columns = result.columns.clone();
        let mut seen: HashSet<Vec<PropertyValue>> = HashSet::new();

        result.rows.retain(|row| {
            let key: Vec<PropertyValue> = distinct_columns.iter()
                .map(|column| row.get(column).cloned().unwrap_or(PropertyValue::Null))
                .collect();
            seen.insert(key)
        });
    }

    // ═══════════════════════════════════════════════════════════
    // P2: ORDER BY on non-projected columns support
    // ═══════════════════════════════════════════════════════════

    /// Extract ORDER BY column names that are NOT in the FIND projection.
    /// These need to be temporarily injected for sorting, then stripped.
    fn extract_order_by_extras(&self, query: &Query) -> Vec<String> {
        let order_by = match &query.order_by {
            Some(ob) => ob,
            None => return vec![],
        };

        // Collect projected column names
        let projected: std::collections::HashSet<String> = query.find.projections.iter()
            .filter_map(|p| match p {
                Projection::Expression { expr, alias } => {
                    if let Some(a) = alias {
                        Some(a.clone())
                    } else if let Expression::Property { variable, property } = expr {
                        Some(property_projection_key(variable, property))
                    } else {
                        None
                    }
                }
                Projection::Wildcard => None, // wildcard includes everything
                Projection::All(_) => None,
            })
            .collect();

        // If wildcard, all columns are available — no extras needed
        let has_wildcard = query.find.projections.iter().any(|p| matches!(p, Projection::Wildcard));
        if has_wildcard {
            return vec![];
        }

        // Find ORDER BY columns not in projection
        order_by.items.iter()
            .filter_map(|item| {
                if let Expression::Property { variable, property } = &item.expression {
                    let col = property_projection_key(variable, property);
                    if !projected.contains(&col) {
                        Some(col)
                    } else {
                        None
                    }
                } else {
                    None
                }
            })
            .collect()
    }

    /// Project result with extra ORDER BY columns temporarily included
    async fn project_result_with_extras(
        &self,
        nodes: Vec<crate::types::Node>,
        query: &Query,
        extras: &[String],
    ) -> Result<QueryResult> {
        let mut result = self.project_result(nodes.clone(), query).await?;

        if extras.is_empty() {
            return Ok(result);
        }

        // Extract variable from pattern
        let variable = query.from.patterns.first()
            .and_then(|p| p.elements.first())
            .and_then(|e| match e {
                PatternElement::Node(n) => n.variable.as_deref().or(Some("n")),
                _ => None,
            })
            .unwrap_or("n");

        // Add extra columns to each row from the original nodes
        for (row, node) in result.rows.iter_mut().zip(nodes.iter()) {
            for extra_col in extras {
                // Parse "variable.property" to get property name
                let property = extra_col.strip_prefix(&format!("{}.", variable))
                    .unwrap_or(extra_col);

                let value = crate::query::nql::reserved::node_value(node, property);

                if let Some(v) = value {
                    row.set(extra_col.clone(), v);
                }
            }
        }

        // Add extra columns to the column list
        for extra in extras {
            result.columns.push(extra.clone());
        }

        Ok(result)
    }

    /// Strip temporary ORDER BY columns from the result
    fn strip_extra_columns(&self, result: &mut QueryResult, extras: &[String]) {
        // Remove from column list
        result.columns.retain(|c| !extras.contains(c));

        // Remove from each row
        for row in &mut result.rows {
            for extra in extras {
                row.values.remove(extra);
            }
        }
    }

    /// Evaluate expression on a pattern match with proper variable scoping (I3)
    fn evaluate_pattern_expression(
        &self,
        m: &operators::PatternMatch,
        expr: &Expression,
        source_var: &str,
        target_var: &str,
    ) -> Result<Option<PropertyValue>> {
        operators::eval_pattern_expression(m, expr, source_var, target_var)
    }

    /// Project result based on FIND clause
    async fn project_result(&self, nodes: Vec<crate::types::Node>, query: &Query) -> Result<QueryResult> {
        if nodes.is_empty() {
            return Ok(QueryResult::empty());
        }

        // Extract variable from first pattern
        let pattern = &query.from.patterns[0];
        let first_element = &pattern.elements[0];

        let variable = match first_element {
            PatternElement::Node(node_pattern) => {
                node_pattern.variable.as_deref()
                    .unwrap_or("n")
            }
            PatternElement::Relationship(_) => {
                return Err(NopalError::QueryExecutionError("Pattern cannot start with relationship".into()));
            }
        };

        //CHECK FOR AGGREGATIONS
        if has_aggregations(&query.find.projections) || query.group_by.is_some() {
            return execute_aggregations(self.graph, nodes, query, variable, self.scope.as_deref()).await;
        }

        // Check if wildcard
        let is_wildcard = query.find.projections.len() == 1 &&
            matches!(&query.find.projections[0], Projection::Wildcard);

        if is_wildcard {
            // Wildcard: return all properties
            self.project_wildcard(nodes, variable)
        } else {
            // Specific projections
            self.project_specific(nodes, variable, query)
        }
    }

    /// Project wildcard (all properties)
    fn project_wildcard(&self, nodes: Vec<crate::types::Node>, variable: &str) -> Result<QueryResult> {
        // `*` como en las demás rutas: las columnas son las claves de cada
        // fila. Con `[id, label]` Python y `export` perdían las propiedades
        // cuando la consulta usaba un índice (#331).
        let mut result = QueryResult::new(vec!["*".to_string()]);

        for node in nodes {
            let mut row = Row::new();
            for (key, value) in crate::query::nql::reserved::node_columns(variable, &node) {
                row.set(key, value);
            }
            result.add_row(row);
        }

        Ok(result)
    }

    /// Project specific fields
    fn project_specific(
        &self,
        nodes: Vec<crate::types::Node>,
        variable: &str,
        query: &Query,
    ) -> Result<QueryResult> {
        // Extract column names
        let columns: Vec<String> = query.find.projections.iter()
            .enumerate()
            .map(|(idx, p)| {
                match p {
                    Projection::Expression { expr, alias } => {
                        if let Some(var) = expr.all_of_variable() {
                            format!("{var}.*")
                        } else if let Some(a) = alias {
                            a.clone()
                        } else if let Expression::Property { variable: v, property: prop } = expr {
                            property_projection_key(v, prop)
                        } else {
                            format!("expr_{}", idx)
                        }
                    }
                    Projection::Wildcard => "*".to_string(),
                    Projection::All(var) => format!("{var}.*"),
                }
            })
            .collect();

        let mut result = QueryResult::new(columns.clone());

        for node in nodes {
            let mut row = Row::new();

            for (i, projection) in query.find.projections.iter().enumerate() {
                let col_name = &columns[i];

                let all_of = match projection {
                    Projection::All(var) => Some(var.as_str()),
                    Projection::Expression { expr, .. } => expr.all_of_variable(),
                    Projection::Wildcard => None,
                };
                if let Some(var) = all_of {
                    // `all(n)`: daba la columna `expr_0` vacía (#331).
                    if variable == var {
                        for (key, value) in crate::query::nql::reserved::node_columns(var, &node) {
                            row.set(key, value);
                        }
                    }
                    continue;
                }
                match projection {
                    Projection::Expression { expr, .. } => {
                        match expr {
                            Expression::Property { variable: proj_var, property: prop } => {
                                if proj_var != variable {
                                    continue;
                                }

                                if let Some(value) = crate::query::nql::reserved::node_value(&node, prop) {
                                    row.set(col_name.clone(), value);
                                }
                            }
                            _ => {
                                // Handle other expressions
                            }
                        }
                    }
                    Projection::Wildcard => {
                        // Add all properties
                        for (key, value) in &node.properties {
                            row.set(key.clone(), value.clone());
                        }
                    }
                    Projection::All(_) => {}
                }
            }

            result.add_row(row);
        }

        Ok(result)
    }

    // ═══════════════════════════════════════════════════════════
    // WRITE OPERATIONS (NQL v0.2)
    // ═══════════════════════════════════════════════════════════

    /// Execute ADD statement
    pub async fn execute_add(
        &self,
        add: &AddStmt,
        tx: &mut Transaction,
    ) -> Result<AddResult> {
        let write_executor = WriteExecutor::new(self.graph);
        write_executor.execute_add(add, tx).await
    }

    /// Execute DELETE statement
    pub async fn execute_delete(
        &self,
        delete: &DeleteStmt,
        tx: &mut Transaction,
    ) -> Result<DeleteResult> {
        let mut delete = delete.clone();
        if let Some(w) = delete.filter.as_mut() {
            self.resolve_exists(&mut w.condition, std::slice::from_ref(&delete.pattern)).await?;
        }
        let write_executor = WriteExecutor::new(self.graph);
        write_executor.execute_delete(&delete, tx).await
    }

    /// Execute UPDATE statement
    pub async fn execute_update(
        &self,
        update: &UpdateStmt,
        tx: &mut Transaction,
    ) -> Result<UpdateResult> {
        let mut update = update.clone();
        if let Some(w) = update.filter.as_mut() {
            self.resolve_exists(&mut w.condition, std::slice::from_ref(&update.pattern)).await?;
        }
        let write_executor = WriteExecutor::new(self.graph);
        write_executor.execute_update(&update, tx).await
    }

    /// Execute UPSERT (F2, F3); runs its own transaction.
    pub async fn execute_upsert(&self, upsert: &UpsertStmt) -> Result<result::WriteResult> {
        let (outcome, changed) = WriteExecutor::new(self.graph).execute_upsert(upsert).await?;
        Ok(result::WriteResult::from_upsert(&outcome, changed))
    }

    /// EXPLAIN of an UPSERT: which unique index finds each node, how each
    /// edge is found, and what is written when created or found. Reads
    /// nothing but the catalog.
    async fn explain_upsert(&self, upsert: &UpsertStmt) -> Result<String> {
        let shape = crate::query::nql::validator::upsert_shape(upsert)?;
        let name = |i: usize| {
            let n = shape.nodes[i];
            n.variable.clone().unwrap_or_else(|| format!("({})", n.label.as_deref().unwrap_or_default()))
        };
        let mut out = vec!["UPSERT".to_string()];
        for (i, node) in shape.nodes.iter().enumerate() {
            let label = node.label.as_deref().unwrap_or_default();
            let mut keys: Vec<String> = self
                .graph
                .unique_properties(label)
                .await
                .into_iter()
                .filter(|(_, p)| node.properties.contains_key(p))
                .map(|(index, p)| format!("{label}.{p} (unique index {index})"))
                .collect();
            keys.sort();
            out.push(if keys.is_empty() {
                format!(
                    "  node {}: no unique index on the literal's properties; executing it is an error",
                    name(i)
                )
            } else {
                format!("  node {}: find by {}", name(i), keys.join(", "))
            });
        }
        for (source, rel, target) in &shape.edges {
            out.push(format!(
                "  edge {}{} -> {}: find by (source, {}, target)",
                rel.variable.as_ref().map(|v| format!("{v} ")).unwrap_or_default(),
                name(*source),
                name(*target),
                rel.single_type().unwrap_or_default()
            ));
        }
        let set: Vec<String> = upsert.assignments.iter().map(|a| format!("{}.{}", a.variable, a.property)).collect();
        let set = if set.is_empty() { "nothing".to_string() } else { set.join(", ") };
        out.push(format!("  if absent: create with the literal, then set {set}"));
        out.push(format!("  if found: set {set} over its properties (no write if no value changes)"));
        Ok(out.join("\n"))
    }

    /// Execute CREATE INDEX
    pub async fn execute_create_index(&self, stmt: CreateIndexStmt) -> Result<String> {
        // Convertir IndexType del AST a IndexType del graph
        let index_type = match stmt.index_type {
            IndexType::Hash => GraphIndexType::Hash,
            IndexType::BTree => GraphIndexType::BTree,
            IndexType::FullText => GraphIndexType::FullText,
            IndexType::Taxonomy => GraphIndexType::Taxonomy,
        };
        if stmt.unique {
            return self.graph.create_unique_index(&stmt.label, &stmt.property, index_type).await;
        }

        // `with (language = "x")` alone means the whole chain for that
        // language; each switch can still be turned off explicitly.
        let analyzer = stmt.options.as_ref().map(|o| {
            let mut a = match &o.language {
                Some(lang) => crate::index::FullTextAnalyzer::for_language(lang),
                None => crate::index::FullTextAnalyzer::default(),
            };
            if let Some(v) = o.stemming {
                a.stemming = v;
            }
            if let Some(v) = o.stopwords {
                a.stopwords = v;
            }
            if let Some(v) = o.ascii_folding {
                a.ascii_folding = v;
            }
            a
        });
        let options = crate::index::IndexOptions { analyzer };

        self.graph.create_index_with(&stmt.label, &stmt.property, index_type, options).await
    }

    /// Execute DROP INDEX
    pub async fn execute_drop_index(&self, stmt: DropIndexStmt) -> Result<()> {
        self.graph.drop_index(&stmt.index_name).await
    }

    /// Execute EXPLAIN
    ///
    /// El plan reportado sale de [`Self::index_fast_path_decision`] — la
    /// MISMA decisión que despacha `execute()` — así que EXPLAIN describe la
    /// estrategia real. El planner de costos se conserva solo para las
    /// estimaciones mostradas (y para señalar cuando su modelo habría
    /// preferido otra cosa, cosa que la ejecución ignora a propósito).
    pub async fn execute_explain(&self, stmt: Statement) -> Result<String> {
        match stmt {
            Statement::Query(query) => {
                // El plan de una consulta que no correría es un error (#328).
                crate::query::nql::validator::check_known_functions(
                    crate::query::nql::validator::query_expressions(&query),
                )?;
                if self.scope.is_some() {
                    crate::query::nql::scope::check_scoped_query(&query)?;
                }
                let decision = self.index_fast_path_decision(&query).await?;
                let mut explanation = self.render_decision_plan(&query, &decision).await?;
                if let Some(scope) = &self.scope {
                    explanation.push('\n');
                    explanation.push_str(&scope.describe());
                    const ALGORITHMS: &[&str] = &[
                        "pagerank", "betweenness", "clustering", "degree", "community", "community_fast", "leiden",
                        "constraint", "effective_size",
                    ];
                    // Todo el `where`, no solo las proyecciones: ahí van las
                    // búsquedas y los predicados de algoritmo.
                    let uses = |names: &[&str]| {
                        crate::query::nql::validator::query_expressions(&query)
                            .into_iter()
                            .any(|e| self.expr_contains_function(e, names))
                    };
                    if uses(ALGORITHMS) {
                        explanation.push_str(
                            "\nAlgorithms: computed over the statement universe, not the whole graph; \
                             cached community partitions are not used",
                        );
                    }
                    if uses(&["similar_to", "hybrid"])
                        && scope.within.as_ref().is_some_and(|w| !w.is_all())
                    {
                        explanation.push_str(
                            "\nSearch: top-k computed inside the universe's nodes \
                             (hybrid: BM25 statistics are the whole index's)",
                        );
                    }
                }
                if self.query_uses_function(&query, &["community", "community_fast"]) {
                    explanation.push_str(
                        "\nCost note: community() requires global community partition computation (LIMIT applies after aggregation).",
                    );
                    explanation.push_str(
                        "\nCost note: community_fast() uses approximate local partitioning for lower latency.",
                    );
                }
                #[cfg(feature = "embeddings-index")]
                if let Some(call) = query.filter.as_ref().and_then(|f| extract_similar_to_params(&f.condition)) {
                    explanation.push_str("\nSimilarTo: ");
                    explanation.push_str(&describe_similar_to(&call, &query));
                }
                #[cfg(feature = "hybrid")]
                if let Some(call) = query.filter.as_ref().and_then(|f| extract_hybrid_params(&f.condition)) {
                    explanation.push_str("\nHybrid: ");
                    explanation.push_str(&describe_hybrid(&call, &query));
                }
                // What the WHERE pushed into the search's universe (#214
                // phase 2): the top-k is computed inside it.
                #[cfg(feature = "embeddings-index")]
                if let Some(var) = vector_search_variable(&query) {
                    let pushed = pushed_predicates(&query, &var);
                    if !pushed.is_empty() {
                        explanation.push_str(&format!(
                            "\nSearch universe: top-k computed inside {}; the whole WHERE still applies to the rows",
                            pushed.described.join(" and ")
                        ));
                    }
                    // Los demás patrones del `from` como universo (#384).
                    if query.from.patterns.len() > 1 && UniverseGroup::of(&query, &var).is_some() {
                        let others = without_searches(&query, &var);
                        let sets = self.extra_pattern_sets(&query, &others, &var).await?;
                        if let Some((ids, described)) = self.pattern_universe_of(&query, &var, &sets)? {
                            explanation.push_str(&format!(
                                "\nSearch universe from patterns: top-k computed inside {described} ({} nodes); pattern 1 expands from the seeds",
                                ids.len()
                            ));
                        }
                        // Cómo se lee cada patrón extra (#388).
                        for (p, pattern) in query.from.patterns.iter().enumerate().skip(1) {
                            if self.reversed_for_universe(&others, pattern, &var).is_some() {
                                let far = match pattern.elements.last() {
                                    Some(PatternElement::Node(n)) => n
                                        .variable
                                        .clone()
                                        .or_else(|| n.label.as_ref().map(|l| format!(":{l}")))
                                        .unwrap_or_default(),
                                    _ => String::new(),
                                };
                                explanation.push_str(&format!(
                                    "\nPattern {}: read from {far} for the universe",
                                    p + 1
                                ));
                            }
                            if seedable_from(pattern, &var) {
                                explanation.push_str(&format!(
                                    "\nPattern {}: read again from the seeds for the join",
                                    p + 1
                                ));
                            }
                        }
                    }
                }
                // In a pattern, `k` bounds the seeds and LIMIT the expanded
                // rows (#231): say both, they are easy to confuse.
                #[cfg(feature = "embeddings-index")]
                if let (Some(kind), Some(var), Some(pattern)) =
                    (where_vector_search(&query), vector_search_variable(&query), query.from.patterns.first())
                    && pattern.elements.len() > 1
                {
                    let k = effective_k(explicit_search_k(&query), &query);
                    let limit = query.limit.as_ref().map(|l| l.limit.to_string()).unwrap_or_else(|| "none".to_string());
                    explanation.push_str(&format!(
                        "\nSeeds: k = {k} candidates of {var} ({kind}); hops: {}; LIMIT ({limit}) applies to the expanded rows",
                        pattern.elements.len() / 2
                    ));
                }
                // Predicates applied while expanding a multi-hop pattern
                // (#214 phase 2b): they prune, the rows do not change.
                // Una cadena que se une por hash (#551) se expande en dos
                // mitades, y lo que cruza de una a otra se aplica en la unión.
                let chain = query.from.patterns.first().and_then(|p| {
                    self.chain_split(&query, p)
                        .filter(|_| self.determine_execution_mode(&query, p) == ExecutionMode::LinearBindings)
                });
                if let Some(pattern) = query.from.patterns.first()
                    && pattern.elements.len() > 3
                    && !self.query_uses_quoted_path_vm(&query)
                {
                    let filters = ExpansionFilters::of(&query);
                    // Por variable (de nodo, o de arista de un salto fijo),
                    // y después las conjunciones que se evalúan al ligar un
                    // nodo (`ExpansionFilters::schedule`).
                    let mut parts: Vec<String> = Vec::new();
                    let mut seen = HashSet::new();
                    for element in &pattern.elements {
                        let var = match element {
                            PatternElement::Node(n) => n.variable.as_deref(),
                            PatternElement::Relationship(r) if r.quantifier.is_none() => r.variable.as_deref(),
                            PatternElement::Relationship(_) => None,
                        };
                        if let Some(v) = var
                            && seen.insert(v)
                            && !filters.of_var(v).is_empty()
                        {
                            let conds: Vec<String> = filters.of_var(v).iter().map(describe_comparison).collect();
                            parts.push(format!("{v}: {}", conds.join(" and ")));
                        }
                    }
                    let nodes: Vec<&NodePattern> = pattern
                        .elements
                        .iter()
                        .filter_map(|e| match e {
                            PatternElement::Node(n) => Some(n),
                            _ => None,
                        })
                        .collect();
                    // (mitad, primer nodo de la mitad en el patrón entero).
                    let halves: Vec<(&Pattern, usize)> = match &chain {
                        Some(split) => vec![(&split.prefix, 0), (&split.suffix, 1)],
                        None => vec![(pattern, 0)],
                    };
                    for (h, (half, offset)) in halves.into_iter().enumerate() {
                        for (j, early) in filters.schedule(half).into_iter().enumerate() {
                            // El nodo de en medio ya salió en la primera mitad.
                            if early.is_empty() || (h > 0 && j == 0) {
                                continue;
                            }
                            let k = offset + j;
                            let at = nodes[k].variable.clone().unwrap_or_else(|| format!("node {k}"));
                            let conds: Vec<String> = early.iter().map(|e| describe_comparison(e)).collect();
                            parts.push(format!("at {at}: {}", conds.join(" and ")));
                        }
                    }
                    if !parts.is_empty() {
                        explanation.push_str(&format!(
                            "\nExpansion filters: {}; applied while expanding, the rows do not change",
                            parts.join("; ")
                        ));
                    }
                }
                // Two hops with an equality across the ends (#551).
                if let Some(split) = &chain {
                    let middle = if split.synthetic { "the middle node".to_string() } else { split.junction.clone() };
                    explanation.push_str(&format!(
                        "\nChain join: read as two patterns, the second from each {middle} the first reaches, \
                         joined by hash on {middle}, {}; the join keeps rows with {}; the rows and their order \
                         do not change",
                        split.equalities.join(", "),
                        split.crossing.join(" and ")
                    ));
                }
                // One hop (#389): the source predicates run before expanding.
                if query.from.patterns.len() == 1
                    && let Some(pattern) = query.from.patterns.first()
                    && pattern.elements.len() == 3
                    && self.determine_execution_mode(&query, pattern) != ExecutionMode::LinearBindings
                    && let Some(PatternElement::Node(source)) = pattern.elements.first()
                    && let Some((var, _)) = self.one_hop_source_filter(&query, source)
                {
                    let conds: Vec<String> =
                        ExpansionFilters::of(&query).of_var(&var).iter().map(describe_comparison).collect();
                    explanation.push_str(&format!(
                        "\nSource filter: {var}: {}; applied before expanding, the rows do not change",
                        conds.join(" and ")
                    ));
                }
                if query.from.patterns.len() > 1 && !self.query_uses_quoted_path_vm(&query) {
                    explanation.push_str(&describe_join(&query, self.graph.max_join_rows()));
                }
                for (column, var, kind) in score_projections(&query) {
                    let has = |f: &str| {
                        query.filter.as_ref().is_some_and(|w| expr_searches_var(&w.condition, f, &var))
                    };
                    let search = if has("similar_to") { "similar_to" } else if has("hybrid") { "hybrid" } else { "" };
                    let source = match (kind, search) {
                        (_, "") => "no vector search on this variable".to_string(),
                        (ScoreKind::Score, "similar_to") => {
                            format!("cosine similarity of similar_to({var}) = 1 - distance, higher is better")
                        }
                        (ScoreKind::Score, _) => format!("RRF score of hybrid({var}), higher is better (at most 2/rrf_k)"),
                        (ScoreKind::Rank, f) => format!("0-based position of {var} in the {f}({var}) ranking"),
                        (ScoreKind::TextScore, "hybrid") => {
                            format!("raw BM25 of the text branch of hybrid({var}); null if that branch did not rank it")
                        }
                        (ScoreKind::TextScore, _) => format!("null: similar_to({var}) has no text branch"),
                        (ScoreKind::VectorScore, "hybrid") => {
                            format!("cosine similarity of the vector branch of hybrid({var}); null if that branch did not rank it")
                        }
                        (ScoreKind::VectorScore, _) => format!("cosine similarity of similar_to({var}) = 1 - distance"),
                    };
                    explanation.push_str(&format!("\nScore: {column} = {source}"));
                }
                if self.query_uses_function(&query, &["leiden"]) {
                    explanation.push_str(
                        "\nCost note: leiden() runs Leiden CPM community detection (Traag et al. 2019). \
                         Guarantees well-connected communities unlike Louvain. \
                         Uses a separate cache from community() — both can coexist in the same query. \
                         Options: labels, edge_types, weight, gamma (default 0.1).",
                    );
                    #[cfg(feature = "algorithms")]
                    if let Ok(Some(config)) = aggregations::leiden_config_of_query(&query) {
                        explanation.push_str(&format!(
                            "\nLeiden: gamma={} labels={} edge_types={} weight={}",
                            config.gamma,
                            config.labels.as_ref().map(|l| l.join(",")).unwrap_or_else(|| "all".into()),
                            config.edge_types.as_ref().map(|t| t.join(",")).unwrap_or_else(|| "all".into()),
                            config.weight_property.as_deref().unwrap_or("none (1 per connected pair)"),
                        ));
                    }
                }
                if self.query_uses_function(&query, &["constraint", "effective_size"]) {
                    explanation.push_str(
                        "\nCost note: constraint() and effective_size() (structural holes, Burt 1992) \
                         run once over the whole graph (or the statement universe), or the scope of their options, \
                         not over the matched nodes; \
                         about the sum of degree² over the nodes. Nodes without contacts give null. \
                         Options: labels, edge_types, weight.",
                    );
                }
                Ok(explanation)
            }
            other => {
                // Antes: Debug dump del AST completo. Mensaje claro en su lugar.
                let kind = match &other {
                    Statement::Add(_) => "ADD",
                    Statement::Upsert(u) => return self.explain_upsert(u).await,
                    Statement::Update(_) => "UPDATE",
                    Statement::Delete(_) => "DELETE",
                    Statement::CreateIndex(_) => "CREATE INDEX",
                    Statement::DropIndex(_) => "DROP INDEX",
                    _ => "write/DDL",
                };
                Ok(format!(
                    "EXPLAIN: statement {kind} — plan de lectura no disponible \
                     (EXPLAIN aplica a consultas find)"
                ))
            }
        }
    }

    /// Render textual del plan a partir de la decisión real de despacho.
    async fn render_decision_plan(
        &self,
        query: &Query,
        decision: &FastPathDecision,
    ) -> Result<String> {
        use crate::index::IndexType;

        let mut out = String::from("Query Execution Plan\n====================\n");
        // `prop(n, 'label')` (#495): the decision carries the stored key
        // (`label`), which would read as the system label here.
        let shown_property = query
            .filter
            .as_ref()
            .and_then(|f| self.extract_seed_condition(&f.condition))
            .filter(|c| crate::query::nql::reserved::is_stored_ref(c.property()))
            .map(|c| crate::query::nql::reserved::public_text(&format!("{}.{}", c.variable(), c.property())).into_owned());
        match decision {
            FastPathDecision::Attempt { label, property, value, index } => {
                match index {
                    Some((name, ty)) if !matches!(ty, Some(IndexType::FullText) | Some(IndexType::Taxonomy)) => {
                        let ty_str = ty
                            .as_ref()
                            .map(|t| format!("{t:?}"))
                            .unwrap_or_else(|| "desconocido (sin metadata)".to_string());
                        out.push_str(&format!(
                            "Strategy: INDEX SEEK\n  Index: {name} (tipo {ty_str})\n  \
                             Label: {label}\n  Predicate: {} = {}\n  \
                             Runtime fallback: label scan si el índice regresa vacío o falla.\n",
                            shown_property.as_deref().unwrap_or(property),
                            value.to_display_string()
                        ));
                        // Estimaciones del planner (solo informativas): si su
                        // modelo de costos habría preferido scan, decirlo —
                        // la ejecución usa el índice de todas formas.
                        if let Ok(planner) = self.graph.create_planner().await {
                            let plan = planner.choose_best_plan(label, Some(property), true);
                            out.push_str(&format!(
                                "Planner estimate: ~{} rows, cost {:.1}\n",
                                plan.estimated_rows(),
                                plan.cost()
                            ));
                            if matches!(plan, PlanNode::LabelScan { .. }) {
                                out.push_str(
                                    "Cost note: el modelo de costos preferiría LABEL SCAN \
                                     (label chico); la ejecución usa el índice de todas formas.\n",
                                );
                            }
                        }
                    }
                    Some((name, ty)) => {
                        out.push_str(&format!(
                            "Strategy: LABEL SCAN\n  Label: {label}\n  Predicate: {} = {}\n  \
                             Reason: el índice {name} es de tipo {ty:?} y no sirve para igualdad \
                             (la igualdad no lo usa y recorre la etiqueta).\n",
                            shown_property.as_deref().unwrap_or(property),
                            value.to_display_string()
                        ));
                    }
                    None => {
                        out.push_str(&format!(
                            "Strategy: LABEL SCAN\n  Label: {label}\n  Predicate: {} = {}\n  \
                             Reason: no existe índice para {label}.{property} \
                             (crear con CREATE INDEX).\n",
                            shown_property.as_deref().unwrap_or(property),
                            value.to_display_string()
                        ));
                    }
                }
            }
            FastPathDecision::IdLookup { label, ids, non_uuid } => {
                out.push_str(&format!(
                    "Strategy: ID LOOKUP\n  Label: {label}\n  Ids: {}{}\n  \
                     Runtime: lecturas puntuales por id + filtro de etiqueta; sin scan ni fallback \
                     (un id inexistente es cero filas).\n",
                    ids.len(),
                    if *non_uuid > 0 { format!(" ({non_uuid} literal(es) no-UUID descartado(s))") } else { String::new() }
                ));
            }
            FastPathDecision::IndexIn { label, property, values, index } => {
                match index {
                    Some((name, ty)) if !matches!(ty, Some(IndexType::FullText) | Some(IndexType::Taxonomy)) => {
                        let ty_str = ty.as_ref().map(|t| format!("{t:?}")).unwrap_or_else(|| "desconocido (sin metadata)".to_string());
                        out.push_str(&format!(
                            "Strategy: INDEX SEEK (IN)\n  Index: {name} (tipo {ty_str})\n  Label: {label}\n  \
                             Predicate: {} IN [{} valores]\n  \
                             Runtime fallback: label scan si el índice regresa vacío o falla.\n",
                            shown_property.as_deref().unwrap_or(property),
                            values.len()
                        ));
                    }
                    Some((name, ty)) => {
                        out.push_str(&format!(
                            "Strategy: LABEL SCAN\n  Label: {label}\n  Predicate: {} IN [{} valores]\n  \
                             Reason: el índice {name} es de tipo {ty:?} y no sirve para igualdad.\n",
                            shown_property.as_deref().unwrap_or(property),
                            values.len()
                        ));
                    }
                    None => {
                        out.push_str(&format!(
                            "Strategy: LABEL SCAN\n  Label: {label}\n  Predicate: {} IN [{} valores]\n  \
                             Reason: no existe índice para {label}.{property} (crear con CREATE INDEX).\n",
                            shown_property.as_deref().unwrap_or(property),
                            values.len()
                        ));
                    }
                }
            }
            FastPathDecision::Scan { reason } => {
                let mut index_seeds: Vec<(usize, String)> = Vec::new();
                let strategy = if query.from.patterns.len() > 1 || query.from.patterns.iter().any(|p| {
                    p.elements.iter().any(|e| matches!(e, PatternElement::Relationship(_)))
                }) {
                    let seeded = query
                        .from
                        .patterns
                        .first()
                        .and_then(|p| p.elements.first())
                        .and_then(|e| match e {
                            PatternElement::Node(n) => self.pattern_seed_ids(query, n),
                            _ => None,
                        })
                        .is_some();
                    let hops = query.from.patterns.first().map(|p| p.elements.len() / 2).unwrap_or(1);
                    // Las semillas por índice (#555), una línea por patrón;
                    // solo si alguno tiene una igualdad que podría usarlo,
                    // para no cambiar el texto de las demás consultas.
                    index_seeds = if where_vector_search(query).is_none() {
                        self.explain_index_seeds(query).await?
                    } else {
                        Vec::new()
                    };
                    let single_seeded = query.from.patterns.len() == 1
                        && index_seeds.first().is_some_and(|(_, line)| line.starts_with("INDEX SEEK"));
                    let seed = match where_vector_search(query) {
                        Some("similar_to") if query.from.patterns.len() == 1 => Some("SIMILAR_TO"),
                        Some(_) if query.from.patterns.len() == 1 => Some("HYBRID"),
                        _ if seeded && query.from.patterns.len() == 1 => Some("ID LOOKUP"),
                        _ if single_seeded => Some("INDEX SEEK"),
                        _ => None,
                    };
                    // One hop keeps the 0.6.9 wording (integrators parse it);
                    // two hops say so (#231).
                    match seed {
                        Some(seed) if hops > 1 => format!("PATTERN PIPELINE (seed: {seed}, hops: {hops})"),
                        Some(seed) => format!("PATTERN PIPELINE (seed: {seed})"),
                        None => "PATTERN PIPELINE".to_string(),
                    }
                } else {
                    let labeled = query
                        .from
                        .patterns
                        .first()
                        .and_then(|p| p.elements.first())
                        .and_then(|e| match e {
                            PatternElement::Node(n) => n.label.as_deref(),
                            _ => None,
                        });
                    match where_vector_search(query) {
                        Some("similar_to") => "VECTOR SEARCH (similar_to)",
                        Some(_) => "VECTOR SEARCH (hybrid)",
                        None if labeled.is_some() => "LABEL SCAN",
                        None => "FULL SCAN",
                    }
                    .to_string()
                };
                out.push_str(&format!("Strategy: {strategy}\n  Reason: {reason}\n"));
                for (pattern, line) in &index_seeds {
                    if query.from.patterns.len() == 1 {
                        out.push_str(&format!("  Seed: {line}\n"));
                    } else {
                        out.push_str(&format!("  Pattern {pattern} seed: {line}\n"));
                    }
                }
                // Una unión `-[:A|B]->` se dice aparte; sin unión el texto
                // no cambia (hay integradores que lo leen).
                let unions: Vec<String> = query
                    .from
                    .patterns
                    .iter()
                    .flat_map(|p| p.elements.iter())
                    .filter_map(|e| match e {
                        PatternElement::Relationship(r) if r.rel_types.len() > 1 => Some(r.rel_types.join("|")),
                        _ => None,
                    })
                    .collect();
                if !unions.is_empty() {
                    out.push_str(&format!(
                        "  Edge types: {} (each hop follows the edges of either type from the node's adjacency)\n",
                        unions.iter().map(|u| format!("`:{u}`")).collect::<Vec<_>>().join(", ")
                    ));
                }
            }
        }
        Ok(out)
    }

    /// Lo que EXPLAIN dice de la semilla por índice de cada patrón (#555):
    /// `(número de patrón, texto)`, solo de los patrones cuyo origen tiene
    /// una igualdad que podría sembrarlo. Usa la misma decisión que la
    /// ejecución ([`Self::index_seed`]); no lee nodos.
    async fn explain_index_seeds(&self, query: &Query) -> Result<Vec<(usize, String)>> {
        let mut out = Vec::new();
        for (i, pattern) in query.from.patterns.iter().enumerate() {
            let Some(PatternElement::Node(source)) = pattern.elements.first() else { continue };
            let Some(label) = source.label.as_deref() else { continue };
            let conditions = self.index_seed_conditions(query, source);
            if conditions.is_empty() {
                continue;
            }
            // Un patrón con relaciones cuyo origen tiene un id en el WHERE
            // arranca por lectura puntual, antes que por índice.
            if pattern.elements.len() > 1 && self.pattern_seed_ids(query, source).is_some() {
                continue;
            }
            let line = match self.index_seed_lookup(query, source).await {
                SeedLookup::Seed(seed) => format!(
                    "INDEX SEEK ({}) on {label}.{} from {}, candidates: {}, in id order",
                    seed.index,
                    seed.property,
                    if seed.from_where { "the WHERE" } else { "the inline properties" },
                    seed.ids.len()
                ),
                SeedLookup::Empty(index) => {
                    format!("LABEL SCAN; the index {index} gives no candidates, and the scan confirms it")
                }
                SeedLookup::Failed => "LABEL SCAN; the index lookup failed".to_string(),
                SeedLookup::NoIndex => {
                    let mut keys: Vec<String> = Vec::new();
                    for (p, _, _) in &conditions {
                        let key = format!("{label}.{p}");
                        if !keys.contains(&key) {
                            keys.push(key);
                        }
                    }
                    format!("LABEL SCAN; no equality index (hash or btree) on {}", keys.join(", "))
                }
            };
            out.push((i + 1, line));
        }
        Ok(out)
    }

    fn query_uses_function(&self, query: &Query, names: &[&str]) -> bool {
        query.find.projections.iter().any(|projection| match projection {
            Projection::Expression { expr, .. } => self.expr_contains_function(expr, names),
            _ => false,
        })
    }

    fn expr_contains_function(&self, expr: &Expression, names: &[&str]) -> bool {
        match expr {
            Expression::FunctionCall { name, args } => {
                if names.iter().any(|candidate| name.eq_ignore_ascii_case(candidate)) {
                    return true;
                }
                args.iter().any(|arg| self.expr_contains_function(arg, names))
            }
            Expression::BinaryOp { left, right, .. } => {
                self.expr_contains_function(left, names)
                    || self.expr_contains_function(right, names)
            }
            Expression::UnaryOp { expr, .. } => self.expr_contains_function(expr, names),
            _ => false,
        }
    }

    // ═══════════════════════════════════════════════════════════
    // HELPER METHODS FOR SKETCH MANAGER
    // ═══════════════════════════════════════════════════════════

    /// Match pattern against graph (for preview)
    pub async fn match_pattern(&self, pattern: &crate::query::nql::parser::ast::Pattern) -> Result<Vec<MatchedElement>> {
        let write_executor = WriteExecutor::new(self.graph);
        write_executor.match_pattern(pattern).await
    }

    /// Filter matched elements
    pub fn filter_matches(
        &self,
        matches: Vec<MatchedElement>,
        condition: &Expression,
    ) -> Result<Vec<MatchedElement>> {
        let write_executor = WriteExecutor::new(self.graph);
        write_executor.filter_matches(matches, condition)
    }

    /// Count nodes and edges
    pub fn count_elements(&self, elements: &[MatchedElement]) -> (usize, usize) {
        let write_executor = WriteExecutor::new(self.graph);
        write_executor.count_elements(elements)
    }

    /// Sample node IDs
    pub fn sample_node_ids(&self, elements: &[MatchedElement], limit: usize) -> Vec<String> {
        let write_executor = WriteExecutor::new(self.graph);
        write_executor.sample_node_ids(elements, limit)
    }

    /// Sample updates
    pub fn sample_updates(
        &self,
        elements: &[MatchedElement],
        assignments: &[crate::query::nql::parser::ast::Assignment],
        limit: usize,
    ) -> Vec<crate::query::sketch_manager::UpdateSample> {
        let write_executor = WriteExecutor::new(self.graph);
        write_executor.sample_updates(elements, assignments, limit)
    }

    /// Candidatos de la búsqueda vectorial del WHERE (`similar_to` y/o
    /// `hybrid`), hidratados y en orden de score (mejor primero), o `None`
    /// si el WHERE no tiene ninguna. Es la fuente del stream en los dos
    /// caminos (nodo suelto y patrón de un salto): sustituye el scan de la
    /// etiqueta y conserva el ranking. Con ambas funciones a la vez el
    /// resultado es la intersección en el orden de `similar_to`.
    ///
    /// Los scores de cada candidato quedan en `search_scores` para
    /// `score(var)` (#174c) y las columnas crudas de #228: similitud coseno
    /// (`1 - distancia`) para `similar_to`, score RRF para `hybrid`; con las
    /// dos, los de `similar_to`, que es el orden, más el `text_score` que el
    /// `hybrid` tenga para ese nodo.
    #[cfg(feature = "embeddings-index")]
    async fn vector_search_candidates(&self, query: &Query) -> Result<Option<Vec<Node>>> {
        let Some(filter) = &query.filter else { return Ok(None) };
        let similar = self.precompute_similar_to(&filter.condition, query).await?;
        #[cfg(feature = "hybrid")]
        let hybrid = self.precompute_hybrid(&filter.condition, query).await?;
        #[cfg(not(feature = "hybrid"))]
        let hybrid: Option<Vec<(Node, SearchScores)>> = None;
        let scored: Vec<(Node, SearchScores)> = match (similar, hybrid) {
            (None, None) => return Ok(None),
            (Some(nodes), None) | (None, Some(nodes)) => nodes,
            (Some(similar), Some(hybrid)) => {
                let text: HashMap<NodeId, Option<f32>> = hybrid.iter().map(|(n, s)| (n.id, s.text_score)).collect();
                similar
                    .into_iter()
                    .filter(|(n, _)| text.contains_key(&n.id))
                    .map(|(n, mut s)| {
                        s.text_score = text.get(&n.id).copied().flatten();
                        (n, s)
                    })
                    .collect()
            }
        };
        let mut scores = self.search_scores.lock().unwrap_or_else(|e| e.into_inner());
        scores.clear();
        scores.extend(scored.iter().map(|(n, s)| (n.id, *s)));
        Ok(Some(scored.into_iter().map(|(n, _)| n).collect()))
    }

    /// Escribe `score(var)` en cada fila desde `search_scores`, por el id del
    /// nodo de `var` (la fila trae `var.id`, añadido como columna auxiliar si
    /// la consulta no lo pedía). Una fila cuyo nodo no vino de la búsqueda
    /// recibe `null`.
    fn inject_scores(&self, rows: &mut [Row], score_projs: &[(String, String, ScoreKind)]) {
        if score_projs.is_empty() {
            return;
        }
        let scores = self.search_scores.lock().unwrap_or_else(|e| e.into_inner());
        for row in rows.iter_mut() {
            for (key, var, kind) in score_projs {
                let value = match row.values.get(&format!("{var}.id")) {
                    Some(PropertyValue::String(id)) => uuid::Uuid::parse_str(id)
                        .ok()
                        .and_then(|id| scores.get(&id))
                        .map(|s| kind.value(s))
                        .unwrap_or(PropertyValue::Null),
                    _ => PropertyValue::Null,
                };
                row.values.insert(key.clone(), value);
            }
        }
    }

    /// El vector de consulta: el literal escrito en la consulta (0.6.9) o el
    /// embedding del nodo de referencia resuelto por `name` (forma clásica).
    #[cfg(feature = "embeddings-index")]
    async fn resolve_query_vector(&self, what: &str, source: &VectorSource, model: &str) -> Result<Vec<f32>> {
        match source {
            VectorSource::Literal(vector) => Ok(vector.clone()),
            VectorSource::RefName(ref_name) => {
                let not_found =
                    || NopalError::QueryExecutionError(format!("{what}: reference node '{ref_name}' not found"));
                let ref_node = self.graph.get_node_by_property("name", ref_name).await.map_err(|_| not_found())?;
                // Fuera del universo, el nodo de referencia no existe (#494).
                if !self.scope_admits_node(&ref_node.id) {
                    return Err(not_found());
                }
                let embedding = self.graph.get_node_embedding(ref_node.id, model).await.map_err(|_| {
                    NopalError::QueryExecutionError(format!(
                        "{what}: reference node '{ref_name}' has no embedding for model '{model}'"
                    ))
                })?;
                Ok(embedding.vector)
            }
        }
    }

    /// Pre-compute `similar_to(...)` from the WHERE: the k nearest nodes of
    /// the pattern's label, hydrated, closest first. `None` when the WHERE
    /// has no `similar_to`.
    ///
    /// The label is honoured without a scan: the index is asked for
    /// `overfetch·k` neighbours (4·k by default), the candidates are read by
    /// id and the first `k` of the label are kept. If fewer than `k` carry
    /// the label, the fetch escalates ×4; if the label is that rare among the
    /// nearest neighbours, the label's own nodes are searched (#174b,
    /// `Graph::knn_in_label`). So the query returns `k` rows whenever the
    /// label has `k` embedded nodes. Until 0.6.9 the fetch was a fixed `4·k`
    /// and with embeddings spread over several labels the query returned
    /// fewer rows without saying so; before 0.6.9 the label was ignored.
    #[cfg(feature = "embeddings-index")]
    async fn precompute_similar_to(&self, condition: &Expression, query: &Query) -> Result<Option<Vec<(Node, SearchScores)>>> {
        let Some(call) = extract_similar_to_params(condition) else { return Ok(None) };
        let k = effective_k(call.k, query);
        let label = pattern_label_for(query, &call.variable);
        let vector = self.resolve_query_vector("similar_to", &call.source, &call.model).await?;
        let ef = call.ef_search.unwrap_or(crate::embeddings::DEFAULT_EF_SEARCH);
        // La etiqueta del patrón y lo que el WHERE empuja (#214 fase 2) son
        // el universo: el top-k se calcula dentro de ellos.
        let mut pushed = pushed_predicates(query, &call.variable);
        self.resolve_pushed_communities(&mut pushed).await?;
        self.apply_pattern_universe(&call.variable, &mut pushed);
        self.apply_scope_within(&mut pushed);
        let node_filter = crate::graph::hybrid::NodeFilter {
            label: label.clone(),
            eq: pushed.eq.clone(),
            any_of: pushed.any_of.clone(),
        };
        let hits = match (node_filter.is_empty(), pushed.ids.is_some()) {
            (false, _) | (_, true) => {
                let overfetch = call.overfetch.unwrap_or(SIMILAR_TO_LABEL_OVERFETCH);
                self.graph
                    .knn_in_filter(&call.model, &vector, &node_filter, &pushed.candidates(), k, overfetch, ef)
                    .await?
                    .0
            }
            (true, false) => {
                let index = self.graph.get_or_build_embedding_index(&call.model).await?;
                let guard = index.read().unwrap_or_else(|e| e.into_inner());
                guard.search_knn_with_ef(&vector, k, ef)?
            }
        };
        let ids: Vec<NodeId> = hits.iter().map(|(id, _)| *id).collect();
        let nodes = self
            .graph
            .get_nodes(&ids)
            .await?
            .into_iter()
            .zip(hits)
            // score = similitud coseno: 1 - distancia (mayor = mejor).
            .filter_map(|(node, (_, distance))| node.map(|n| (n, 1.0 - distance)))
            .filter(|(n, _)| label.as_deref().is_none_or(|l| l == n.label))
            .take(k)
            .enumerate()
            .map(|(rank, (n, cosine))| {
                (n, SearchScores { score: cosine, rank, text_score: None, vector_score: Some(cosine) })
            })
            .collect();
        Ok(Some(nodes))
    }

    /// Intersecta el universo de los demás patrones del `from` (#384) con los
    /// `ids` del WHERE, si la consulta en curso lo fijó para `var`.
    #[cfg(feature = "embeddings-index")]
    fn apply_pattern_universe(&self, var: &str, pushed: &mut PushedPredicates) {
        let guard = self.pattern_universe.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((v, ids)) = guard.as_ref()
            && v == var
        {
            pushed.ids = Some(match pushed.ids.take() {
                None => ids.clone(),
                Some(cur) => cur.intersection(ids).copied().collect(),
            });
        }
    }

    /// Intersecta el `within` del universo de la sentencia (#494 fase 2) con
    /// los `ids` empujados: el top-k se calcula dentro del universo y llena
    /// `k` si el universo tiene `k` candidatos. Sin esto el stream igual
    /// tiraría los hits de fuera, pero después del top-k: menos filas.
    #[cfg(feature = "embeddings-index")]
    fn apply_scope_within(&self, pushed: &mut PushedPredicates) {
        let Some(crate::graph::CandidateSet::Ids(within)) = self.scope.as_ref().and_then(|s| s.within.as_ref()) else { return };
        pushed.ids = Some(match pushed.ids.take() {
            None => within.iter().copied().collect(),
            Some(cur) => cur.into_iter().filter(|id| within.contains(id)).collect(),
        });
    }

    /// Resuelve los `in_community(...)` empujados a ids de la comunidad (o de
    /// sus vecinos por `via`) y los intersecta con los `ids` del WHERE: el
    /// universo de la búsqueda. Una clave inexistente es un error.
    #[cfg(feature = "embeddings-index")]
    async fn resolve_pushed_communities(&self, pushed: &mut PushedPredicates) -> Result<()> {
        for (key, via) in std::mem::take(&mut pushed.communities) {
            let ids: HashSet<NodeId> = match &via {
                Some(edge_type) => self.graph.community_members_via(&key, edge_type).await?,
                None => self.graph.community_members(&key).await?,
            }
            .into_iter()
            .collect();
            pushed.ids = Some(match pushed.ids.take() {
                None => ids,
                Some(cur) => cur.intersection(&ids).copied().collect(),
            });
        }
        Ok(())
    }

    /// Pre-compute `hybrid(...)` from the WHERE into the top-k hybrid hits
    /// (RRF fusion of full-text + vector), hydrated, best first. `None` when
    /// the WHERE has no `hybrid`.
    ///
    /// The FROM pattern's label is passed as the hybrid filter (#115): the
    /// top-k is computed INSIDE the label. Before, the search ran over every
    /// label and the stream dropped the foreign hits afterwards, so with
    /// `limit 1` a better-matching node of another label could leave the query
    /// with zero rows. Since #174 a label-only filter is checked on each
    /// branch's candidates instead of scanning the label (see
    /// `Graph::search_hybrid_explain`).
    #[cfg(feature = "hybrid")]
    async fn precompute_hybrid(&self, condition: &Expression, query: &Query) -> Result<Option<Vec<(Node, SearchScores)>>> {
        let Some(call) = extract_hybrid_params(condition) else { return Ok(None) };
        let k = effective_k(call.k, query);
        // La etiqueta del patrón y los predicados que el WHERE empuja (#214
        // fase 2) son el universo de la búsqueda: el top-k se calcula dentro.
        let mut pushed = pushed_predicates(query, &call.variable);
        self.resolve_pushed_communities(&mut pushed).await?;
        self.apply_pattern_universe(&call.variable, &mut pushed);
        self.apply_scope_within(&mut pushed);
        let label = pattern_label_for(query, &call.variable);
        let filter = (label.is_some() || !pushed.eq.is_empty())
            .then(|| crate::graph::HybridFilter { label, props: pushed.eq.clone() });
        let vector = match &call.vector {
            Some((source, model)) => Some((self.resolve_query_vector("hybrid", source, model).await?, model.clone())),
            None => None,
        };
        let hq = crate::graph::HybridQuery {
            text: call.text.clone(),
            text_index: call.options.text_index.clone(),
            vector,
            k,
            ef_search: call.options.ef_search,
            rrf_k: call.options.rrf_k.unwrap_or(60.0) as f32,
            overfetch: call.options.overfetch.unwrap_or(4),
            filter,
            candidates: pushed.candidates(),
        };
        // La versión explicada es el mismo cómputo (`search_hybrid` delega en
        // ella) y trae las piezas crudas que #228 proyecta: BM25 del texto y
        // distancia del vector por hit.
        let hits = self.graph.search_hybrid_explain_with(hq, pushed.any_of).await?.hits;
        let ids: Vec<NodeId> = hits.iter().map(|h| h.node_id).collect();
        let nodes = self
            .graph
            .get_nodes(&ids)
            .await?
            .into_iter()
            .zip(hits)
            .enumerate()
            .filter_map(|(rank, (node, hit))| {
                node.map(|n| {
                    (
                        n,
                        SearchScores {
                            score: hit.score,
                            rank,
                            text_score: hit.text_score,
                            vector_score: hit.vector_distance.map(|d| 1.0 - d),
                        },
                    )
                })
            })
            .collect();
        Ok(Some(nodes))
    }
}

/// ¿Hay un `fname(var, …)` (`similar_to`/`hybrid`) en esta expresión del WHERE?
fn expr_searches_var(expr: &Expression, fname: &str, var: &str) -> bool {
    match expr {
        Expression::FunctionCall { name, args } if name.eq_ignore_ascii_case(fname) => {
            matches!(args.first(), Some(Expression::Property { variable, .. }) if variable == var)
        }
        Expression::BinaryOp { left, right, .. } => {
            expr_searches_var(left, fname, var) || expr_searches_var(right, fname, var)
        }
        _ => false,
    }
}

/// Nombre de columna de `score(var)` / `rank(var)` / `text_score(var)` /
/// `vector_score(var)` sin alias; `None` si no es una de esas llamadas.
fn score_column(name: &str, args: &[Expression]) -> Option<String> {
    let kind = ScoreKind::from_name(name)?;
    match args {
        [Expression::Property { variable, property }] if property.is_empty() => {
            Some(format!("{}({variable})", kind.name()))
        }
        _ => None,
    }
}

/// Las proyecciones de score del FIND (#174c, #228): `(columna, variable,
/// qué columna)`. La columna es el alias, o `fn(var)` sin alias.
fn score_projections(query: &Query) -> Vec<(String, String, ScoreKind)> {
    query
        .find
        .projections
        .iter()
        .filter_map(|p| match p {
            Projection::Expression { expr: Expression::FunctionCall { name, args }, alias } => {
                let kind = ScoreKind::from_name(name)?;
                match args.as_slice() {
                    [Expression::Property { variable, property }] if property.is_empty() => Some((
                        alias.clone().unwrap_or_else(|| format!("{}({variable})", kind.name())),
                        variable.clone(),
                        kind,
                    )),
                    _ => None,
                }
            }
            _ => None,
        })
        .collect()
}

/// Cuántos vecinos pide `similar_to` al índice por cada uno que devolverá
/// cuando el patrón tiene etiqueta, antes de escalar (los de otras etiquetas
/// se descartan tras leerlos). Default de `overfetch = N`; mismo valor que
/// el `overfetch` por defecto de `hybrid`.
#[cfg(feature = "embeddings-index")]
const SIMILAR_TO_LABEL_OVERFETCH: usize = 4;

/// De dónde sale el vector de consulta de `similar_to`/`hybrid`.
#[cfg(feature = "embeddings-index")]
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum VectorSource {
    /// El embedding del nodo cuya propiedad `name` es esta (forma clásica).
    RefName(String),
    /// El vector escrito en la consulta: `vector = [0.1, -0.2, …]` (0.6.9).
    /// Es lo que permite a un agente por MCP buscar con el embedding de la
    /// pregunta sin haber creado un nodo para ella.
    Literal(Vec<f32>),
}

/// Lo que `similar_to(...)` pidió, ya validado por el validador.
#[cfg(feature = "embeddings-index")]
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SimilarToCall {
    pub variable: String,
    pub source: VectorSource,
    pub model: String,
    /// `k = N` explícito; si falta, `effective_k` decide.
    pub k: Option<usize>,
    /// `overfetch = N`: vecinos pedidos al índice por cada uno que se
    /// devuelve, antes de escalar (#174b). `None` = 4.
    pub overfetch: Option<usize>,
    /// `ef_search = N` del HNSW. `None` = el default del índice.
    pub ef_search: Option<usize>,
}

/// `k` efectivo de una búsqueda vectorial: el `k = N` de la llamada; si no,
/// el `LIMIT` cuando la consulta es de un solo nodo (cada candidato es una
/// fila); en un patrón con relación el `LIMIT` acota filas EXPANDIDAS, así
/// que no sirve como k y se usa el default 10 (dar `k` explícito).
#[cfg(feature = "embeddings-index")]
fn effective_k(explicit: Option<usize>, query: &Query) -> usize {
    let has_relationships = query
        .from
        .patterns
        .iter()
        .any(|p| p.elements.iter().any(|e| matches!(e, PatternElement::Relationship(_))));
    explicit
        .or_else(|| if has_relationships { None } else { query.limit.as_ref().map(|l| l.limit) })
        .unwrap_or(10)
}

/// Argumentos posicionales de una llamada (los que no son `nombre = valor`).
#[cfg(feature = "embeddings-index")]
fn positional_args(args: &[Expression]) -> Vec<&Expression> {
    args.iter().filter(|a| !matches!(a, Expression::NamedArg { .. })).collect()
}

/// Argumentos con nombre de una llamada, como `(nombre, valor)`.
#[cfg(feature = "embeddings-index")]
fn named_args(args: &[Expression]) -> impl Iterator<Item = (&str, &Expression)> {
    args.iter().filter_map(|a| match a {
        Expression::NamedArg { name, value } => Some((name.as_str(), value.as_ref())),
        _ => None,
    })
}

#[cfg(feature = "embeddings-index")]
fn string_literal(expr: &Expression) -> Option<String> {
    match expr {
        Expression::Literal(PropertyValue::String(s)) => Some(s.clone()),
        _ => None,
    }
}

/// `similar_to`/`hybrid` en el WHERE de la consulta, por nombre; `None` si
/// no hay búsqueda vectorial. Con las dos, gana `similar_to` (es la que
/// impone el orden en `vector_search_candidates`).
pub(crate) fn where_vector_search(query: &Query) -> Option<&'static str> {
    fn walk(expr: &Expression) -> Option<&'static str> {
        match expr {
            Expression::FunctionCall { name, .. } if name.eq_ignore_ascii_case("similar_to") => Some("similar_to"),
            Expression::FunctionCall { name, .. } if name.eq_ignore_ascii_case("hybrid") => Some("hybrid"),
            Expression::BinaryOp { left, right, .. } => match (walk(left), walk(right)) {
                (Some("similar_to"), _) | (_, Some("similar_to")) => Some("similar_to"),
                (l, r) => l.or(r),
            },
            Expression::UnaryOp { expr, .. } => walk(expr),
            _ => None,
        }
    }
    walk(&query.filter.as_ref()?.condition)
}

/// El `k = N` explícito de la búsqueda del WHERE, si lo hay.
#[cfg(feature = "embeddings-index")]
fn explicit_search_k(query: &Query) -> Option<usize> {
    let cond = &query.filter.as_ref()?.condition;
    if let Some(call) = extract_similar_to_params(cond) {
        return call.k;
    }
    #[cfg(feature = "hybrid")]
    if let Some(call) = extract_hybrid_params(cond) {
        return call.k;
    }
    None
}

/// Variable del patrón que busca `similar_to`/`hybrid` (el primer argumento).
#[cfg(feature = "embeddings-index")]
fn vector_search_variable(query: &Query) -> Option<String> {
    let cond = &query.filter.as_ref()?.condition;
    if let Some(call) = extract_similar_to_params(cond) {
        return Some(call.variable);
    }
    #[cfg(feature = "hybrid")]
    if let Some(call) = extract_hybrid_params(cond) {
        return Some(call.variable);
    }
    None
}

/// Extrae `similar_to(...)` de un árbol de expresiones (recursivo sobre
/// AND/OR). Dos formas:
///
/// - clásica: `similar_to(var, "ref_name"[, "model"])`;
/// - nombrada (0.6.9): `similar_to(var, vector = [...], model = "…"[, k = N])`.
///
/// `k = N` vale en ambas. El validador ya garantiza la forma; aquí `None`
/// solo significa "no hay similar_to en esta expresión".
#[cfg(feature = "embeddings-index")]
fn extract_similar_to_params(expr: &Expression) -> Option<SimilarToCall> {
    match expr {
        Expression::FunctionCall { name, args } if name.eq_ignore_ascii_case("similar_to") => {
            let positional = positional_args(args);
            if positional.is_empty() || positional.len() > 3 {
                return None;
            }
            let variable = match positional[0] {
                Expression::Property { variable, .. } => variable.clone(),
                _ => "n".to_string(),
            };
            let ref_name = match positional.get(1) {
                Some(a) => Some(string_literal(a)?),
                None => None,
            };
            let mut model = match positional.get(2) {
                Some(a) => Some(string_literal(a)?),
                None => None,
            };
            let mut literal = None;
            let (mut k, mut overfetch, mut ef_search) = (None, None, None);
            for (name, value) in named_args(args) {
                match (name, value) {
                    ("vector", Expression::Literal(v)) => literal = v.as_f32_vec(),
                    ("model", Expression::Literal(PropertyValue::String(s))) => model = Some(s.clone()),
                    ("k", Expression::Literal(PropertyValue::Int(v))) if *v >= 1 => k = Some(*v as usize),
                    ("overfetch", Expression::Literal(PropertyValue::Int(v))) if *v >= 1 => overfetch = Some(*v as usize),
                    ("ef_search", Expression::Literal(PropertyValue::Int(v))) if *v >= 1 => ef_search = Some(*v as usize),
                    _ => {}
                }
            }
            let source = match (ref_name, literal) {
                (Some(name), None) => VectorSource::RefName(name),
                (None, Some(vector)) => VectorSource::Literal(vector),
                _ => return None,
            };
            Some(SimilarToCall {
                variable,
                source,
                model: model.unwrap_or_else(|| "default".to_string()),
                k,
                overfetch,
                ef_search,
            })
        }
        Expression::BinaryOp { left, op: BinaryOperator::And, right }
        | Expression::BinaryOp { left, op: BinaryOperator::Or, right } => {
            extract_similar_to_params(left).or_else(|| extract_similar_to_params(right))
        }
        _ => None,
    }
}

/// Opciones con nombre de `hybrid(...)` (#115): `rrf_k`, `ef_search`,
/// `overfetch`, `text_index`. `None` = el default de `HybridQuery`.
#[cfg(feature = "hybrid")]
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct HybridOptions {
    pub rrf_k: Option<f64>,
    pub ef_search: Option<usize>,
    pub overfetch: Option<usize>,
    pub text_index: Option<String>,
}

/// Lo que `hybrid(...)` pidió, ya validado por el validador. Al menos uno
/// de `text` / `vector` está presente (como en `HybridQuery`).
#[cfg(feature = "hybrid")]
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct HybridCall {
    pub variable: String,
    pub text: Option<String>,
    /// `(fuente, modelo)`: el modelo elige el índice HNSW.
    pub vector: Option<(VectorSource, String)>,
    pub k: Option<usize>,
    pub options: HybridOptions,
}

/// Extrae `hybrid(...)` de un árbol de expresiones (recursivo sobre AND/OR).
/// Dos formas:
///
/// - clásica: `hybrid(var, "text", "ref_name", "model", opción = valor, …)`;
/// - nombrada (0.6.9): `hybrid(var, text = "…", vector = [...], model = "…",
///   k = N, opción = valor, …)`, con `text` y/o `vector`.
///
/// El validador ya garantiza la forma; aquí `None` solo significa "no hay
/// hybrid en esta expresión".
#[cfg(feature = "hybrid")]
fn extract_hybrid_params(expr: &Expression) -> Option<HybridCall> {
    match expr {
        Expression::FunctionCall { name, args } if name.eq_ignore_ascii_case("hybrid") => {
            let positional = positional_args(args);
            let variable = match positional.first()? {
                Expression::Property { variable, .. } => variable.clone(),
                _ => "n".to_string(),
            };
            let mut text = None;
            let mut literal = None;
            let mut model = None;
            let mut k = None;
            let mut options = HybridOptions::default();
            for (name, value) in named_args(args) {
                match (name, value) {
                    ("text", Expression::Literal(PropertyValue::String(s))) => text = Some(s.clone()),
                    ("vector", Expression::Literal(v)) => literal = v.as_f32_vec(),
                    ("model", Expression::Literal(PropertyValue::String(s))) => model = Some(s.clone()),
                    ("k", Expression::Literal(PropertyValue::Int(v))) if *v >= 1 => k = Some(*v as usize),
                    ("rrf_k", Expression::Literal(PropertyValue::Int(v))) => options.rrf_k = Some(*v as f64),
                    ("rrf_k", Expression::Literal(PropertyValue::Float(v))) => options.rrf_k = Some(*v),
                    ("ef_search", Expression::Literal(PropertyValue::Int(v))) => options.ef_search = Some(*v as usize),
                    ("overfetch", Expression::Literal(PropertyValue::Int(v))) => options.overfetch = Some(*v as usize),
                    ("text_index", Expression::Literal(PropertyValue::String(s))) => options.text_index = Some(s.clone()),
                    _ => {}
                }
            }
            let (text, vector) = match positional.len() {
                4 => (
                    Some(string_literal(positional[1])?),
                    Some((VectorSource::RefName(string_literal(positional[2])?), string_literal(positional[3])?)),
                ),
                1 => {
                    let vector = match (literal, model) {
                        (Some(v), Some(m)) => Some((VectorSource::Literal(v), m)),
                        (None, _) => None,
                        (Some(_), None) => return None,
                    };
                    if text.is_none() && vector.is_none() {
                        return None;
                    }
                    (text, vector)
                }
                _ => return None,
            };
            Some(HybridCall { variable, text, vector, k, options })
        }
        Expression::BinaryOp { left, op: BinaryOperator::And, right }
        | Expression::BinaryOp { left, op: BinaryOperator::Or, right } => {
            extract_hybrid_params(left).or_else(|| extract_hybrid_params(right))
        }
        _ => None,
    }
}

/// Lo que el WHERE empuja al universo de la búsqueda (#214 fase 2): los
/// predicados sobre la variable buscada que se pueden calcular ANTES de
/// puntuar, para que `k` sea el top-k dentro de ellos y no el top-k de la
/// etiqueta filtrado después (que podía dejar menos de `k` filas, o cero).
///
/// Solo los conjuntos del AND raíz (el validador garantiza que la búsqueda
/// también lo es) y solo formas que significan lo mismo en el índice de
/// propiedades y en el evaluador (`compare_values`, igualdad tipada):
/// `v.p = literal` y `v.p in [literales]` con escalares no nulos, `v.id =`
/// / `v.id in` (ids), y las props inline del nodo del patrón. Todo lo demás
/// (rangos, `<>`, `not in`, `null`, listas u objetos como valor, funciones,
/// otras variables) se queda donde estaba. El WHERE entero se sigue
/// aplicando después, así que empujar solo cambia QUÉ `k` se puntúan, nunca
/// admite una fila que no lo cumpla.
#[cfg(feature = "embeddings-index")]
#[derive(Debug, Default, Clone)]
pub(crate) struct PushedPredicates {
    pub eq: Vec<(String, PropertyValue)>,
    pub any_of: Vec<(String, Vec<PropertyValue>)>,
    /// `None` = el WHERE no fija ids; `Some` = intersección de los que fija
    /// (vacía si ninguno es un UUID: ningún nodo los tiene).
    pub ids: Option<HashSet<NodeId>>,
    /// `in_community(v, key[, via = "T"])` (#214 fase 2b): `(key, via)`. Se
    /// resuelven a ids en el paso asíncrono previo a la búsqueda
    /// ([`Executor::resolve_pushed_communities`]) y se intersectan con `ids`.
    pub communities: Vec<(String, Option<String>)>,
    /// Los predicados empujados tal como se escribieron, para EXPLAIN.
    pub described: Vec<String>,
}

#[cfg(feature = "embeddings-index")]
impl PushedPredicates {
    pub(crate) fn is_empty(&self) -> bool {
        self.eq.is_empty() && self.any_of.is_empty() && self.ids.is_none() && self.communities.is_empty()
    }

    pub(crate) fn candidates(&self) -> crate::graph::CandidateSet {
        match &self.ids {
            Some(ids) => crate::graph::CandidateSet::ids(ids.iter().copied()),
            None => crate::graph::CandidateSet::All,
        }
    }
}

#[cfg(feature = "embeddings-index")]
fn pushable_literal(v: &PropertyValue) -> bool {
    matches!(v, PropertyValue::Bool(_) | PropertyValue::Int(_) | PropertyValue::Float(_) | PropertyValue::String(_))
}

#[cfg(feature = "embeddings-index")]
pub(crate) fn pushed_predicates(query: &Query, var: &str) -> PushedPredicates {
    fn uuid_of(v: &PropertyValue) -> Option<NodeId> {
        match v {
            PropertyValue::String(s) => s.parse::<NodeId>().ok(),
            _ => None,
        }
    }
    fn conjuncts<'e>(expr: &'e Expression, out: &mut Vec<&'e Expression>) {
        match expr {
            Expression::BinaryOp { left, op: BinaryOperator::And, right } => {
                conjuncts(left, out);
                conjuncts(right, out);
            }
            other => out.push(other),
        }
    }
    let mut pushed = PushedPredicates::default();
    let restrict_ids = |pushed: &mut PushedPredicates, ids: HashSet<NodeId>| {
        pushed.ids = Some(match pushed.ids.take() {
            None => ids,
            Some(cur) => cur.intersection(&ids).copied().collect(),
        });
    };

    // Props inline del nodo buscado: `(c:Chunk {kind: "x"})`.
    for pattern in &query.from.patterns {
        for element in &pattern.elements {
            if let PatternElement::Node(n) = element
                && n.variable.as_deref() == Some(var)
            {
                let mut props: Vec<(&String, &PropertyValue)> = n.properties.iter().collect();
                props.sort_by(|a, b| a.0.cmp(b.0));
                for (p, v) in props {
                    if pushable_literal(v) && !matches!(p.as_str(), "" | "id" | "label") {
                        pushed.eq.push((p.clone(), v.clone()));
                        pushed.described.push(format!("{var}.{p} = {v:?} (inline)"));
                    }
                }
            }
        }
    }

    let Some(filter) = &query.filter else { return pushed };
    let mut parts = Vec::new();
    conjuncts(&filter.condition, &mut parts);
    for part in parts {
        if let Some((target, key, via)) = in_community_call(part)
            && target == var
        {
            pushed.described.push(match &via {
                Some(t) => format!("in_community({var}, {key:?}, via = {t:?})"),
                None => format!("in_community({var}, {key:?})"),
            });
            pushed.communities.push((key, via));
            continue;
        }
        let Expression::BinaryOp { left, op, right } = part else { continue };
        let (prop, value) = match (&**left, &**right) {
            (Expression::Property { variable, property }, Expression::Literal(v))
            | (Expression::Literal(v), Expression::Property { variable, property })
                if variable == var && matches!(op, BinaryOperator::Eq) =>
            {
                (property, v)
            }
            (Expression::Property { variable, property }, Expression::Literal(v))
                if variable == var && matches!(op, BinaryOperator::In) =>
            {
                (property, v)
            }
            _ => continue,
        };
        match (op, property_kind(prop), value) {
            (BinaryOperator::Eq, PropKind::Id, v) => {
                restrict_ids(&mut pushed, uuid_of(v).into_iter().collect());
                pushed.described.push(format!("{var}.id = {v:?}"));
            }
            (BinaryOperator::In, PropKind::Id, PropertyValue::List(vs)) => {
                restrict_ids(&mut pushed, vs.iter().filter_map(uuid_of).collect());
                pushed.described.push(format!("{var}.id in [{} values]", vs.len()));
            }
            (BinaryOperator::Eq, PropKind::Plain, v) if pushable_literal(v) => {
                pushed.eq.push((crate::query::nql::reserved::stored_key(prop).to_string(), v.clone()));
                pushed.described.push(crate::query::nql::reserved::public_text(&format!("{var}.{prop} = {v:?}")).into_owned());
            }
            (BinaryOperator::In, PropKind::Plain, PropertyValue::List(vs))
                if !vs.is_empty() && vs.iter().all(pushable_literal) =>
            {
                pushed.any_of.push((crate::query::nql::reserved::stored_key(prop).to_string(), vs.clone()));
                pushed.described.push(crate::query::nql::reserved::public_text(&format!("{var}.{prop} in [{} values]", vs.len())).into_owned());
            }
            _ => {}
        }
    }
    pushed
}

/// `in_community(v, "key"[, via = "T"])` → `(v, key, via)`, si la expresión
/// tiene exactamente esa forma (el validador ya la exige).
#[cfg(feature = "embeddings-index")]
pub(crate) fn in_community_call(expr: &Expression) -> Option<(String, String, Option<String>)> {
    let Expression::FunctionCall { name, args } = expr else { return None };
    if !name.eq_ignore_ascii_case("in_community") {
        return None;
    }
    let positional = positional_args(args);
    let [Expression::Property { variable, property }, Expression::Literal(PropertyValue::String(key))] =
        positional.as_slice()
    else {
        return None;
    };
    if !property.is_empty() {
        return None;
    }
    let mut via = None;
    for (n, v) in named_args(args) {
        match (n, v) {
            ("via", Expression::Literal(PropertyValue::String(t))) => via = Some(t.clone()),
            _ => return None,
        }
    }
    Some((variable.clone(), key.clone(), via))
}

/// `v.id`, las pseudo-propiedades que el evaluador resuelve sin mirar
/// `properties` (`label`, `""`) o una propiedad de verdad.
#[cfg(feature = "embeddings-index")]
enum PropKind {
    Id,
    Pseudo,
    Plain,
}

#[cfg(feature = "embeddings-index")]
fn property_kind(prop: &str) -> PropKind {
    match prop {
        "id" => PropKind::Id,
        "" | "label" => PropKind::Pseudo,
        _ => PropKind::Plain,
    }
}

/// Label del patrón de nodo cuya variable es `variable` (o del primer patrón
/// si ninguna coincide), para que `similar_to`/`hybrid` calculen su top-k
/// DENTRO del label en vez de dejar que el stream tire lo que sobra después.
#[cfg(feature = "embeddings-index")]
fn pattern_label_for(query: &Query, variable: &str) -> Option<String> {
    let mut first: Option<&NodePattern> = None;
    for pattern in &query.from.patterns {
        for element in &pattern.elements {
            if let PatternElement::Node(n) = element {
                if first.is_none() {
                    first = Some(n);
                }
                if n.variable.as_deref() == Some(variable) {
                    return n.label.clone();
                }
            }
        }
    }
    first.and_then(|n| n.label.clone())
}

/// Cómo se ve la fuente del vector en EXPLAIN: el nombre de referencia, o
/// `<literal dim=N>` — nunca el vector entero.
#[cfg(feature = "embeddings-index")]
fn describe_vector_source(source: &VectorSource) -> String {
    match source {
        VectorSource::RefName(name) => format!("ref={name:?}"),
        VectorSource::Literal(v) => format!("vector=<literal dim={}>", v.len()),
    }
}

/// Texto de EXPLAIN con los parámetros efectivos de `similar_to(...)`.
#[cfg(feature = "embeddings-index")]
fn describe_similar_to(call: &SimilarToCall, query: &Query) -> String {
    let k = effective_k(call.k, query);
    let ef = call
        .ef_search
        .map(|v| v.to_string())
        .unwrap_or_else(|| format!("default ({})", crate::embeddings::DEFAULT_EF_SEARCH));
    let label = match pattern_label_for(query, &call.variable) {
        Some(label) => format!(
            "{label} (checked on the neighbours: fetch {}·k, ×4 up to {} while short, then the label's own nodes)",
            call.overfetch.unwrap_or(SIMILAR_TO_LABEL_OVERFETCH),
            crate::embeddings::MAX_FILTERED_EF_SEARCH,
        ),
        None => "none".to_string(),
    };
    format!(
        "similar_to({}): {} model={:?} k={k} filter.label={label} ef_search={ef}",
        call.variable,
        describe_vector_source(&call.source),
        call.model,
    )
}

/// Texto de EXPLAIN con los parámetros efectivos de `hybrid(...)`: los dados
/// y los default, para que lo que se ve sea lo que corre.
#[cfg(feature = "hybrid")]
fn describe_hybrid(call: &HybridCall, query: &Query) -> String {
    let o = &call.options;
    let (source, model) = match &call.vector {
        Some((source, model)) => (describe_vector_source(source), format!("{model:?}")),
        None => ("vector=none".to_string(), "none".to_string()),
    };
    format!(
        "hybrid({}): text={} {} model={} k={} rrf_k={} overfetch={} ef_search={} text_index={} filter.label={}",
        call.variable,
        call.text.as_ref().map(|t| format!("{t:?}")).unwrap_or_else(|| "none".to_string()),
        source,
        model,
        effective_k(call.k, query),
        o.rrf_k.unwrap_or(60.0),
        o.overfetch.unwrap_or(4),
        o.ef_search.map(|v| v.to_string()).unwrap_or_else(|| format!("default ({})", crate::embeddings::DEFAULT_EF_SEARCH)),
        o.text_index.as_deref().unwrap_or("auto"),
        pattern_label_for(query, &call.variable)
            .map(|l| format!("{l} (checked on each branch's candidates, no label scan)"))
            .unwrap_or_else(|| "none".to_string()),
    )
}


/// Si el WHERE necesita el evaluador de la VM de caminos (funciones de
/// camino, `path.result`, reducers, filtros semánticos o embeddings de
/// camino) en vez de `evaluate_linear_pattern_condition`.
fn filter_uses_path_vm(condition: &Expression) -> bool {
    expr_contains_path_reducer(condition)
        || expr_contains_path_eval(condition)
        || expr_uses_path_property_exec(condition, "result")
        || expr_contains_path_semantic_filter(condition)
        || expr_contains_path_embedding_fn(condition)
}

/// Predicados del AND raíz del WHERE que se pueden aplicar al expandir un
/// patrón lineal, por variable (#214 fase 2b).
///
/// Solo entra un conjunto que habla de una sola variable y está hecho de
/// comparaciones entre sus propiedades y literales, unidas por `and`/`or`:
/// nada de funciones (que el evaluador lineal da por verdaderas), unarios ni
/// `path`, y nada que cruce variables (`e.x = f.y`), que solo se puede
/// evaluar con la fila completa. Como el WHERE entero se vuelve a aplicar a
/// cada fila, aplicar estos antes solo evita expandir lo que se descartaría:
/// las filas no cambian.
/// Las partes de primer nivel del `where` (unidas por `and`) que la unión
/// de varios patrones puede aplicar en cuanto sus variables están ligadas
/// (#349), con esas variables. Solo propiedades, literales y operadores: una
/// función (algoritmos, búsquedas) se resuelve en la pasada final.
struct JoinFilterPlan<'q> {
    conjuncts: Vec<(&'q Expression, HashSet<String>)>,
    /// `true` si todas las partes del `where` están en `conjuncts`.
    all_pushable: bool,
}

impl<'q> JoinFilterPlan<'q> {
    fn of(query: &'q Query) -> Self {
        let Some(filter) = &query.filter else {
            return Self { conjuncts: Vec::new(), all_pushable: true };
        };
        if filter_uses_path_vm(&filter.condition) {
            return Self { conjuncts: Vec::new(), all_pushable: false };
        }
        // Las comparaciones de una variable de nodo ya las aplica cada patrón
        // al leer (`ExpansionFilters`); la unión no las repite.
        let node_vars: HashSet<&str> = query
            .from
            .patterns
            .iter()
            .flat_map(|p| p.elements.iter())
            .filter_map(|e| match e {
                PatternElement::Node(n) => n.variable.as_deref(),
                _ => None,
            })
            .collect();
        let mut parts = Vec::new();
        root_conjuncts(&filter.condition, &mut parts);
        let mut conjuncts = Vec::new();
        let mut all_pushable = true;
        for part in parts {
            if single_var_comparison(part).is_some_and(|v| node_vars.contains(v.as_str())) {
                continue;
            }
            let mut vars = HashSet::new();
            if plain_variables(part, &mut vars) && !vars.is_empty() {
                conjuncts.push((part, vars));
            } else {
                all_pushable = false;
            }
        }
        Self { conjuncts, all_pushable }
    }
}

/// Las variables que lee `expr`; `false` si tiene algo que no es propiedad,
/// literal u operador.
fn plain_variables(expr: &Expression, out: &mut HashSet<String>) -> bool {
    match expr {
        Expression::Literal(_) => true,
        Expression::Property { variable, .. } => {
            out.insert(variable.clone());
            true
        }
        Expression::BinaryOp { left, right, .. } => plain_variables(left, out) && plain_variables(right, out),
        Expression::UnaryOp { expr, .. } => plain_variables(expr, out),
        _ => false,
    }
}

/// Las variables de nodo y de arista que liga un patrón.
fn pattern_variables(pattern: &Pattern) -> HashSet<String> {
    pattern
        .elements
        .iter()
        .filter_map(|e| match e {
            PatternElement::Node(n) => n.variable.clone(),
            PatternElement::Relationship(r) => r.variable.clone(),
        })
        .collect()
}

/// ¿Busca la consulta (`similar_to`/`hybrid`) sobre `var`?
fn searches_from(query: &Query, var: Option<&str>) -> bool {
    #[cfg(feature = "embeddings-index")]
    {
        var.is_some() && vector_search_variable(query).as_deref() == var
    }
    #[cfg(not(feature = "embeddings-index"))]
    {
        let _ = (query, var);
        false
    }
}

/// ¿Llama `expr` a una búsqueda o a `in_community`? Son las partes del
/// WHERE que solo resuelve la búsqueda del primer patrón.
#[cfg(feature = "embeddings-index")]
fn mentions_search(expr: &Expression) -> bool {
    match expr {
        Expression::FunctionCall { name, args } => {
            ["similar_to", "hybrid", "in_community"].iter().any(|f| name.eq_ignore_ascii_case(f))
                || args.iter().any(mentions_search)
        }
        Expression::BinaryOp { left, right, .. } => mentions_search(left) || mentions_search(right),
        Expression::UnaryOp { expr, .. } => mentions_search(expr),
        _ => false,
    }
}

/// La consulta con la que se leen los demás patrones (#384): sin las partes
/// del `and` raíz que buscan, y sin las que solo leen la variable buscada.
/// Esas siguen las reglas de 2a: las igualdades e `in` ya están en el
/// universo, y un rango o un `!=` sobre ella filtra las filas de la
/// búsqueda, nunca el universo (contrato 2). El WHERE entero se vuelve a
/// aplicar a cada fila.
#[cfg(feature = "embeddings-index")]
fn without_searches(query: &Query, var: &str) -> Query {
    let mut q = query.clone();
    if let Some(filter) = &query.filter {
        let mut parts = Vec::new();
        root_conjuncts(&filter.condition, &mut parts);
        q.filter = and_all(parts.into_iter().filter(|e| !mentions_search(e) && !reads_only(e, var)).cloned())
            .map(|condition| crate::query::nql::parser::ast::WhereClause { condition });
    }
    q
}

/// ¿Empieza `pattern` en `var` con saltos fijos? Entonces leerlo desde unos
/// ids de `var` da, para cada uno, las mismas filas en el mismo orden que
/// leerlo completo (#388): las de un mismo origen salen juntas y en el orden
/// de sus aristas. Eso depende de que `expand_linear_hop` recorra las filas
/// en orden y emita juntas las de cada una; si ese ciclo se paraleliza, el
/// orden se rompe y lo detecta
/// `reading_from_the_selective_end_gives_the_same_rows_in_the_same_order`.
/// Con cuantificadores no se supone.
#[cfg(feature = "embeddings-index")]
fn seedable_from(pattern: &Pattern, var: &str) -> bool {
    matches!(pattern.elements.first(), Some(PatternElement::Node(n)) if n.variable.as_deref() == Some(var))
        && pattern
            .elements
            .iter()
            .all(|e| !matches!(e, PatternElement::Relationship(r) if r.quantifier.is_some()))
}

/// ¿Tiene el `and` raíz del WHERE un `var.prop = literal` o un
/// `var.prop in [literales]`?
#[cfg(feature = "embeddings-index")]
fn has_eq_or_in(query: &Query, var: &str) -> bool {
    let Some(filter) = &query.filter else { return false };
    let mut parts = Vec::new();
    root_conjuncts(&filter.condition, &mut parts);
    parts.iter().any(|part| {
        matches!(part, Expression::BinaryOp { left, op: BinaryOperator::Eq | BinaryOperator::In, right }
            if matches!(left.as_ref(), Expression::Property { variable, .. } if variable == var)
                && matches!(right.as_ref(), Expression::Literal(_)))
    })
}

/// `query` con `var.id in [ids]` delante del WHERE, para que la lectura
/// del patrón empiece en esos nodos (`pattern_seed_ids` elige la condición
/// de `id` más a la izquierda).
#[cfg(feature = "embeddings-index")]
fn with_ids(query: &Query, var: &str, ids: &[NodeId]) -> Query {
    let restriction = Expression::BinaryOp {
        left: Box::new(Expression::Property { variable: var.to_string(), property: "id".to_string() }),
        op: BinaryOperator::In,
        right: Box::new(Expression::Literal(PropertyValue::List(
            ids.iter().map(|id| PropertyValue::String(id.to_string())).collect(),
        ))),
    };
    let mut q = query.clone();
    q.filter = and_all(std::iter::once(restriction).chain(query.filter.iter().map(|f| f.condition.clone())))
        .map(|condition| crate::query::nql::parser::ast::WhereClause { condition });
    q
}

/// ¿Lee `expr` solo la variable `var`?
#[cfg(feature = "embeddings-index")]
fn reads_only(expr: &Expression, var: &str) -> bool {
    let mut used = HashSet::new();
    plain_variables(expr, &mut used) && used.len() == 1 && used.contains(var)
}

/// `a and b and …`; `None` sin partes.
#[cfg(feature = "embeddings-index")]
fn and_all(parts: impl Iterator<Item = Expression>) -> Option<Expression> {
    parts.reduce(|left, right| Expression::BinaryOp {
        left: Box::new(left),
        op: BinaryOperator::And,
        right: Box::new(right),
    })
}

/// Los patrones del `from` (del 2.º en adelante) que llegan a la variable
/// buscada, directo o por variables compartidas entre ellos, con las partes
/// del WHERE cuyas variables están todas en ellos (#384). Son un predicado
/// de grafo sobre la variable: el universo de la búsqueda. Los patrones que
/// solo se unen al primero por otra variable no entran: son restricciones
/// de expansión, como un WHERE sobre otra variable.
#[cfg(feature = "embeddings-index")]
struct UniverseGroup<'q> {
    patterns: Vec<usize>,
    conjuncts: Vec<&'q Expression>,
}

#[cfg(feature = "embeddings-index")]
impl<'q> UniverseGroup<'q> {
    fn of(query: &'q Query, var: &str) -> Option<Self> {
        let vars: Vec<HashSet<String>> = query.from.patterns.iter().map(pattern_variables).collect();
        let mut patterns: Vec<usize> = (1..vars.len()).filter(|&p| vars[p].contains(var)).collect();
        if patterns.is_empty() {
            return None;
        }
        let mut bound: HashSet<String> = patterns.iter().flat_map(|&p| vars[p].iter().cloned()).collect();
        loop {
            let next: Vec<usize> =
                (1..vars.len()).filter(|p| !patterns.contains(p) && !vars[*p].is_disjoint(&bound)).collect();
            if next.is_empty() {
                break;
            }
            for p in next {
                bound.extend(vars[p].iter().cloned());
                patterns.push(p);
            }
        }
        patterns.sort_unstable();
        let mut conjuncts = Vec::new();
        if let Some(filter) = &query.filter {
            let mut parts = Vec::new();
            root_conjuncts(&filter.condition, &mut parts);
            for part in parts {
                let mut used = HashSet::new();
                // Las que solo leen `var` siguen las reglas de 2a.
                if plain_variables(part, &mut used)
                    && !used.is_empty()
                    && used.is_subset(&bound)
                    && !(used.len() == 1 && used.contains(var))
                {
                    conjuncts.push(part);
                }
            }
        }
        Some(Self { patterns, conjuncts })
    }

    /// La consulta que lee solo el grupo, con sus partes del WHERE.
    fn query(&self, query: &Query) -> Query {
        let mut q = query.clone();
        q.from.patterns = self.patterns.iter().map(|&p| query.from.patterns[p].clone()).collect();
        q.filter = and_all(self.conjuncts.iter().map(|e| (*e).clone())).map(|condition| crate::query::nql::parser::ast::WhereClause { condition });
        q.group_by = None;
        q.having = None;
        q.order_by = None;
        q.limit = None;
        q.return_expr = None;
        q.export = None;
        q
    }

    fn describe(&self, var: &str) -> String {
        let names: Vec<String> = self.patterns.iter().map(|p| (p + 1).to_string()).collect();
        let mut text = format!(
            "the nodes of {var} that match pattern{} {}",
            if names.len() > 1 { "s" } else { "" },
            names.join(", ")
        );
        if !self.conjuncts.is_empty() {
            let conds: Vec<String> = self.conjuncts.iter().map(|e| e.to_string()).collect();
            text.push_str(&format!(" with {}", conds.join(" and ")));
        }
        text
    }
}

/// Lo que EXPLAIN dice de la unión de varios patrones (#349): qué partes del
/// `where` filtra cada patrón al leer, cuáles se aplican en cada unión, el
/// corte por `limit` y el tope de filas.
fn describe_join(query: &Query, max_rows: usize) -> String {
    let filters = ExpansionFilters::of(query);
    let plan = JoinFilterPlan::of(query);
    let order = join_order(query, &plan.conjuncts);
    let reordered = order.iter().enumerate().any(|(i, p)| i != *p);
    let mut pending = plan.conjuncts;
    let mut bound: HashSet<String> = HashSet::new();
    let mut lines = Vec::new();
    let last = query.from.patterns.len();
    for (i, &p) in order.iter().enumerate() {
        let pattern = &query.from.patterns[p];
        let vars = pattern_variables(pattern);
        let mut own: Vec<String> = Vec::new();
        for element in &pattern.elements {
            if let PatternElement::Node(n) = element
                && let Some(v) = n.variable.as_deref()
            {
                own.extend(filters.of_var(v).iter().map(describe_comparison));
            }
        }
        let left_vars = bound.clone();
        bound.extend(vars.iter().cloned());
        let mut line = format!("pattern {}", p + 1);
        if !own.is_empty() {
            line.push_str(&format!(" reads with {}", own.join(" and ")));
        }
        if i > 0 {
            let (ready, waiting): (Vec<_>, Vec<_>) =
                pending.into_iter().partition(|(_, vars)| vars.is_subset(&bound));
            pending = waiting;
            let ready: Vec<&Expression> = ready.into_iter().map(|(e, _)| e).collect();
            let keys = JoinKeys::of(&ready, &left_vars, &vars);
            if !keys.is_empty() {
                line.push_str(&format!("; joins by hash on {}", keys.describe()));
            }
            if !ready.is_empty() {
                let ready: Vec<String> = ready.iter().map(|e| e.to_string()).collect();
                line.push_str(&format!("; the join keeps rows with {}", ready.join(" and ")));
            }
            if i + 1 == last
                && pending.is_empty()
                && plan.all_pushable
                && !reordered
                && let Some(n) = early_limit(query)
            {
                line.push_str(&format!("; stops at {n} rows"));
            }
        }
        lines.push(line);
    }
    let order_note = if reordered {
        let names: Vec<String> = order.iter().map(|p| (p + 1).to_string()).collect();
        format!(
            "order {} (each pattern related to the ones before it; rows in the order of FROM); ",
            names.join(", ")
        )
    } else {
        String::new()
    };
    format!(
        "\nJoin: {order_note}{}; at most {max_rows} rows (Graph::max_join_rows)",
        lines.join("; ")
    )
}

/// `offset + limit` cuando las primeras filas de la unión son la respuesta:
/// sin `order by` ni `distinct`.
fn early_limit(query: &Query) -> Option<usize> {
    // Con agregaciones, `limit` cuenta grupos, no filas de la unión.
    if query.order_by.is_some() || query.find.distinct || is_aggregate_query(query) {
        return None;
    }
    let limit = query.limit.as_ref()?;
    Some(limit.limit.saturating_add(limit.offset.unwrap_or(0)))
}

/// Si la consulta agrega: una agregación en `find` o un `group by`.
fn is_aggregate_query(query: &Query) -> bool {
    has_aggregations(&query.find.projections) || query.group_by.is_some()
}

/// Qué nodos de clase admite cada patrón con etiqueta (#411). Al importar
/// RDF, la clase `zoo:Felino` lleva la etiqueta `Felino`, la misma que sus
/// instancias, así que `(n:Felino)` mezclaba el esquema con los datos. Desde
/// 0.11.5 un patrón con etiqueta no admite nodos `NodeKind::Class`, salvo que
/// la consulta pregunte por la clase de esa variable: `is_class(n)` o
/// `subClassOf(n, …)` en el `where` o el `having` (también bajo `or`/`not`);
/// `path_*_subClassOf(…)` pregunta por las clases del camino y las admite en
/// todas las variables. Sin etiqueta, `(n)`, no cambia nada. La regla mira
/// `node.kind`, no el importador: vale igual para una clase creada a mano.
#[derive(Debug, Clone, Default)]
pub(crate) struct ClassRule {
    with_classes: HashSet<String>,
    /// `path_*_subClassOf(…)` pregunta por las clases del camino: todas las
    /// variables las admiten.
    all: bool,
}

impl ClassRule {
    pub(crate) fn of<'e>(conditions: impl IntoIterator<Item = &'e Expression>) -> Self {
        fn collect(expr: &Expression, rule: &mut ClassRule) {
            match expr {
                Expression::FunctionCall { name, args } => {
                    let lower = name.to_lowercase();
                    if lower.starts_with("path_") && lower.ends_with("_subclassof") {
                        rule.all = true;
                    }
                    if (lower == "is_class" || lower == "subclassof")
                        && let Some(Expression::Property { variable, property }) = args.first()
                        && property.is_empty()
                    {
                        rule.with_classes.insert(variable.clone());
                    }
                    args.iter().for_each(|a| collect(a, rule));
                }
                Expression::BinaryOp { left, right, .. } => {
                    collect(left, rule);
                    collect(right, rule);
                }
                Expression::UnaryOp { expr, .. } => collect(expr, rule),
                _ => {}
            }
        }
        let mut rule = Self::default();
        conditions.into_iter().for_each(|c| collect(c, &mut rule));
        rule
    }

    /// Para una consulta `find`.
    pub(crate) fn of_query(query: &Query) -> Self {
        Self::of(query.filter.iter().map(|f| &f.condition).chain(query.having.iter().map(|h| &h.condition)))
    }

    /// Si la variable pidió las clases (`is_class(n)`, `subClassOf(n, …)`).
    pub(crate) fn includes(&self, variable: Option<&str>) -> bool {
        self.all || variable.is_some_and(|v| self.with_classes.contains(v))
    }

    pub(crate) fn admits(&self, label: Option<&str>, variable: Option<&str>, node: &Node) -> bool {
        label.is_none() || node.kind != crate::types::NodeKind::Class || self.includes(variable)
    }

    pub(crate) fn admits_pattern(&self, pattern: &NodePattern, node: &Node) -> bool {
        self.admits(pattern.label.as_deref(), pattern.variable.as_deref(), node)
    }
}

/// `is_class(n)` (#411): la variable que pregunta, si `expr` es esa llamada.
pub(crate) fn is_class_call(expr: &Expression) -> Option<&str> {
    match expr {
        Expression::FunctionCall { name, args } if name.eq_ignore_ascii_case("is_class") => match args.as_slice() {
            [Expression::Property { variable, property }] if property.is_empty() => Some(variable),
            _ => None,
        },
        _ => None,
    }
}

/// Una llamada `path(a, b, …)` o `shortestPath(a, b, …)` de `find` (#416):
/// el camino entre los dos nodos de cada fila.
struct PathCall {
    /// La columna (`name_projections` le dio alias a toda función).
    key: String,
    /// `shortestPath`: la distancia (`-1.0` sin camino), no el camino.
    distance: bool,
    from: String,
    to: String,
    opts: crate::graph::PathOptions,
}

fn contains_path_call(expr: &Expression) -> bool {
    match expr {
        e if e.is_path_call() => true,
        Expression::FunctionCall { args, .. } => args.iter().any(contains_path_call),
        Expression::BinaryOp { left, right, .. } => contains_path_call(left) || contains_path_call(right),
        Expression::UnaryOp { expr, .. } => contains_path_call(expr),
        Expression::NamedArg { value, .. } => contains_path_call(value),
        _ => false,
    }
}

/// Si la consulta usa `path(a, b)` / `shortestPath(a, b)` en algún sitio.
fn query_uses_path_calls(query: &Query) -> bool {
    query.find.projections.iter().any(|p| matches!(p, Projection::Expression { expr, .. } if contains_path_call(expr)))
        || query.filter.as_ref().is_some_and(|f| contains_path_call(&f.condition))
        || query.order_by.as_ref().is_some_and(|o| o.items.iter().any(|i| contains_path_call(&i.expression)))
        || query.having.as_ref().is_some_and(|h| contains_path_call(&h.condition))
}

/// Las llamadas de camino de `find`, con sus opciones ya validadas. Solo
/// valen como columna (también dentro de una cuenta, que `split_computed`
/// convierte en columna): en `where`, `order by` o `having` son un error,
/// porque se calculan después de filtrar.
fn path_calls(query: &Query) -> Result<Vec<PathCall>> {
    let misplaced = query.filter.as_ref().is_some_and(|f| contains_path_call(&f.condition))
        || query.having.as_ref().is_some_and(|h| contains_path_call(&h.condition))
        || query.order_by.as_ref().is_some_and(|o| o.items.iter().any(|i| contains_path_call(&i.expression)));
    if misplaced {
        return Err(NopalError::SemanticError(
            "path(a, b) and shortestPath(a, b) go only in `find`; to filter or sort by the length, \
             name the column and filter the result"
                .into(),
        ));
    }
    let mut calls = Vec::new();
    for p in &query.find.projections {
        let Projection::Expression { expr, alias } = p else { continue };
        if !expr.is_path_call() {
            if contains_path_call(expr) {
                return Err(NopalError::SemanticError(format!(
                    "{expr}: path(a, b) and shortestPath(a, b) cannot go inside another function"
                )));
            }
            continue;
        }
        let Expression::FunctionCall { name, args } = expr else { unreachable!("is_path_call is a call") };
        calls.push(path_call(name, args, alias.clone().unwrap_or_else(|| expr.to_string()))?);
    }
    Ok(calls)
}

/// La forma y las opciones de `path(a, b, …)`, para el validador: el mismo
/// código que las aplica.
pub(crate) fn validate_path_call(name: &str, args: &[Expression]) -> Result<()> {
    path_call(name, args, String::new()).map(|_| ())
}

fn path_call(name: &str, args: &[Expression], key: String) -> Result<PathCall> {
    let bad = |m: String| NopalError::SemanticError(format!("{name}: {m}"));
    let vars: Vec<&str> = args
        .iter()
        .filter(|a| !matches!(a, Expression::NamedArg { .. }))
        .map(|a| match a {
            Expression::Property { variable, property } if property.is_empty() => Ok(variable.as_str()),
            other => Err(bad(format!(
                "takes two node variables of the FROM, e.g. {name}(a, b); got `{other}`"
            ))),
        })
        .collect::<Result<_>>()?;
    let [from, to] = vars.as_slice() else {
        return Err(bad(format!("takes two node variables of the FROM, e.g. {name}(a, b); got {}", vars.len())));
    };
    let mut opts = crate::graph::PathOptions::default();
    for arg in args {
        let Expression::NamedArg { name: option, value } = arg else { continue };
        let Expression::Literal(v) = value.as_ref() else {
            return Err(bad(format!("option `{option}` must be a literal")));
        };
        match option.as_str() {
            "edge_types" => {
                opts.edge_types = Some(match v {
                    PropertyValue::List(items) if !items.is_empty() => items
                        .iter()
                        .map(|i| match i {
                            PropertyValue::String(s) if !s.is_empty() => Ok(s.clone()),
                            _ => Err(bad("option `edge_types` must be a non-empty list of non-empty strings".into())),
                        })
                        .collect::<Result<_>>()?,
                    _ => return Err(bad("option `edge_types` must be a non-empty list of non-empty strings".into())),
                })
            }
            "direction" => {
                opts.direction = match v {
                    PropertyValue::String(d) if d == "out" => crate::graph::Direction::Outgoing,
                    PropertyValue::String(d) if d == "in" => crate::graph::Direction::Incoming,
                    PropertyValue::String(d) if d == "both" => crate::graph::Direction::Both,
                    _ => return Err(bad("option `direction` must be \"out\", \"in\" or \"both\"".into())),
                }
            }
            "max_depth" => {
                opts.max_depth = match v {
                    PropertyValue::Int(n) if *n >= 0 => Some(*n as usize),
                    _ => return Err(bad("option `max_depth` must be an integer >= 0".into())),
                }
            }
            other => {
                return Err(bad(format!(
                    "unknown option `{other}`; valid options are edge_types, direction, max_depth"
                )))
            }
        }
    }
    Ok(PathCall { key, distance: !name.eq_ignore_ascii_case("path"), from: from.to_string(), to: to.to_string(), opts })
}

/// El valor de `path(a, b)`: `{nodes, edges, length}` con los nodos y aristas
/// en la forma de `path.nodes` / `path.edges`, o nulo sin camino.
fn path_value(path: Option<&crate::graph::GraphPath>) -> PropertyValue {
    let Some(path) = path else { return PropertyValue::Null };
    let edges = path
        .edges
        .iter()
        .map(|edge| {
            PropertyValue::Object(vec![
                ("id".to_string(), PropertyValue::String(edge.id.to_string())),
                ("type".to_string(), PropertyValue::String(edge.edge_type.clone())),
                ("source".to_string(), PropertyValue::String(edge.source.to_string())),
                ("target".to_string(), PropertyValue::String(edge.target.to_string())),
            ])
        })
        .collect();
    PropertyValue::Object(vec![
        ("nodes".to_string(), PropertyValue::List(path.nodes.iter().map(build_path_node_object).collect())),
        ("edges".to_string(), PropertyValue::List(edges)),
        ("length".to_string(), PropertyValue::Int(path.len() as i64)),
    ])
}

/// Lo que la agregación de patrones (#362) aún no evalúa dentro de `find`:
/// algoritmos por nodo (`avg(degree(r))`) y las funciones de embeddings.
fn unsupported_in_pattern_aggregate(expr: &Expression) -> Option<&Expression> {
    match expr {
        e if e.is_algorithm() || e.is_path_call() => Some(e),
        Expression::FunctionCall { name, args } => {
            if matches!(name.as_str(), "embedding_similarity" | "knn_nodes") {
                return Some(expr);
            }
            args.iter().find_map(unsupported_in_pattern_aggregate)
        }
        Expression::BinaryOp { left, right, .. } => {
            unsupported_in_pattern_aggregate(left).or_else(|| unsupported_in_pattern_aggregate(right))
        }
        Expression::UnaryOp { expr, .. } => unsupported_in_pattern_aggregate(expr),
        _ => None,
    }
}

/// En qué orden se unen los patrones del `from` (#349): el del `from`,
/// salvo que el siguiente no se relacione con los ya unidos (ni una
/// variable común ni una parte del `where` sobre los dos) y uno posterior
/// sí; entonces va primero el primero de esos. Así `(a), (b), (c) where
/// a.k = c.k and b.k = c.k` une `a` con `c` y después `b`, en vez de armar
/// el producto de `a` y `b`. Sin ninguno relacionado se sigue el `from`: el
/// producto no se puede evitar. Se descartó ordenar por tamaño estimado:
/// la regla de relación evita el caso que explota, y es la que el usuario
/// puede predecir y leer en EXPLAIN.
fn join_order(query: &Query, conjuncts: &[(&Expression, HashSet<String>)]) -> Vec<usize> {
    let vars: Vec<HashSet<String>> = query.from.patterns.iter().map(pattern_variables).collect();
    let mut order = Vec::with_capacity(vars.len());
    if vars.is_empty() {
        return order;
    }
    order.push(0);
    let mut bound = vars[0].clone();
    let mut remaining: Vec<usize> = (1..vars.len()).collect();
    while !remaining.is_empty() {
        let related = |p: usize| {
            !vars[p].is_disjoint(&bound)
                || conjuncts.iter().any(|(_, v)| {
                    !v.is_disjoint(&vars[p])
                        && !v.is_disjoint(&bound)
                        && v.iter().all(|x| bound.contains(x) || vars[p].contains(x))
                })
        };
        let pos = remaining.iter().position(|&p| related(p)).unwrap_or(0);
        let p = remaining.remove(pos);
        bound.extend(vars[p].iter().cloned());
        order.push(p);
    }
    order
}

/// Las filas de una unión reordenada en el orden y la forma que da el
/// `from` escrito: cada fila se rearma con sus ligaduras en el orden de los
/// patrones (`nodes` y `edges` como los concatenaba la unión sin reordenar)
/// y las filas se ordenan por sus índices en ese orden, que es la secuencia
/// del ciclo anidado.
fn in_from_order(rows: Vec<LinearPatternBinding>, sets: &[Vec<LinearPatternBinding>]) -> Vec<LinearPatternBinding> {
    let mut keyed: Vec<(Vec<usize>, LinearPatternBinding)> = rows
        .into_iter()
        .map(|row| {
            let mut idx = vec![0; sets.len()];
            for &(p, i) in &row.origin {
                idx[p] = i;
            }
            let mut out = LinearPatternBinding {
                nodes: Vec::new(),
                edges: Vec::new(),
                node_vars: HashMap::new(),
                edge_vars: HashMap::new(),
                origin: Vec::new(),
                computed: Vec::new(),
            };
            for (p, &i) in idx.iter().enumerate() {
                let part = &sets[p][i];
                out.nodes.extend(part.nodes.iter().cloned());
                out.edges.extend(part.edges.iter().cloned());
                for (var, node) in &part.node_vars {
                    out.node_vars.entry(var.clone()).or_insert_with(|| node.clone());
                }
                for (var, edge) in &part.edge_vars {
                    out.edge_vars.entry(var.clone()).or_insert_with(|| edge.clone());
                }
            }
            (idx, out)
        })
        .collect();
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    keyed.into_iter().map(|(_, row)| row).collect()
}

/// Una cadena de dos saltos leída como dos patrones unidos por hash
/// (`Executor::chain_split`).
struct ChainSplit {
    /// `(a)-[e]-(m)`.
    prefix: Pattern,
    /// `(m)-[f]-(b)`.
    suffix: Pattern,
    /// La variable de `m`; [`CHAIN_JUNCTION`] si el nodo no tiene.
    junction: String,
    synthetic: bool,
    /// Para EXPLAIN: las igualdades entre los extremos que dan la clave.
    equalities: Vec<String>,
    /// Para EXPLAIN: las partes del `where` que leen las dos mitades, que se
    /// aplican en la unión.
    crossing: Vec<String>,
}

/// La variable que se le da al nodo de en medio de una cadena cuando no
/// tiene (`(a)-[:T]->()-[:T]->(b)`). Lleva un espacio, que ninguna variable
/// de la consulta puede tener, y se quita de cada fila al unirla.
const CHAIN_JUNCTION: &str = " middle";

/// Lo que necesita una unión de dos lados (#349).
struct JoinStep<'a> {
    /// Las partes del `where` cuyas variables quedan ligadas con esta unión.
    filters: &'a [&'a Expression],
    keys: &'a JoinKeys<'a>,
    /// [`Graph::max_join_rows`].
    max_rows: usize,
    /// Corta en cuanto hay esas filas (ver [`early_limit`]).
    stop_at: Option<usize>,
}

#[derive(Clone, Copy)]
enum Side {
    Left,
    Right,
}

/// Por qué se agrupa una unión: las variables que ligan los dos lados y las
/// igualdades del `where` con un lado en cada uno (`a.k = b.k`, también
/// `a.x + 1 = b.y`). Vacía, la unión es el producto cruzado.
struct JoinKeys<'q> {
    shared: Vec<String>,
    /// (expresión del lado izquierdo, expresión del lado derecho).
    equalities: Vec<(&'q Expression, &'q Expression)>,
}

impl<'q> JoinKeys<'q> {
    fn of(ready: &[&'q Expression], left: &HashSet<String>, right: &HashSet<String>) -> Self {
        let mut shared: Vec<String> = left.intersection(right).cloned().collect();
        shared.sort();
        let mut equalities = Vec::new();
        for expr in ready {
            let Expression::BinaryOp { left: l, op: BinaryOperator::Eq, right: r } = expr else {
                continue;
            };
            let (mut lv, mut rv) = (HashSet::new(), HashSet::new());
            if !plain_variables(l, &mut lv) || !plain_variables(r, &mut rv) || lv.is_empty() || rv.is_empty() {
                continue;
            }
            if lv.is_subset(left) && rv.is_subset(right) {
                equalities.push((&**l, &**r));
            } else if rv.is_subset(left) && lv.is_subset(right) {
                equalities.push((&**r, &**l));
            }
        }
        Self { shared, equalities }
    }

    fn is_empty(&self) -> bool {
        self.shared.is_empty() && self.equalities.is_empty()
    }

    /// Para EXPLAIN: `m, a.k = b.k`.
    fn describe(&self) -> String {
        self.shared
            .iter()
            .cloned()
            .chain(self.equalities.iter().map(|(l, r)| format!("{l} = {r}")))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Una parte de la clave de unión. Solo agrupa: dos valores que `=` da por
/// iguales ([`value_ops::equal`]) tienen la misma clave, y los pares de un
/// grupo se comprueban después con el `where`. Los números van por su valor
/// en `f64`: un entero igual a un decimal cabe exacto en un `f64` (`3 = 3.0`
/// da la misma clave), y dos enteros grandes que redondean al mismo `f64`
/// comparten grupo sin ser iguales, lo que el `where` resuelve. Todo `NaN`
/// va a un grupo, porque solo es igual a otro `NaN` (#538); hasta 0.11.19
/// `=` lo daba igual a todo entero y la unión volvía al ciclo anidado. Los
/// objetos van todos al mismo grupo.
#[derive(Clone, PartialEq, Eq, Hash)]
enum JoinKey {
    Node(NodeId),
    Edge(uuid::Uuid),
    Null,
    Bool(bool),
    Number(u64),
    String(String),
    Bytes(Vec<u8>),
    List(Vec<JoinKey>),
    Object,
}

impl JoinKey {
    fn of(value: &PropertyValue) -> Self {
        let number = |f: f64| {
            JoinKey::Number(if f.is_nan() {
                f64::NAN.to_bits()
            } else if f == 0.0 {
                0
            } else {
                f.to_bits()
            })
        };
        match value {
            PropertyValue::Null => JoinKey::Null,
            PropertyValue::Bool(b) => JoinKey::Bool(*b),
            PropertyValue::Int(i) => number(*i as f64),
            PropertyValue::Float(f) => number(*f),
            PropertyValue::String(s) => JoinKey::String(s.clone()),
            PropertyValue::Bytes(b) => JoinKey::Bytes(b.clone()),
            PropertyValue::List(items) => JoinKey::List(items.iter().map(JoinKey::of).collect()),
            PropertyValue::Object(_) => JoinKey::Object,
        }
    }
}

#[derive(Default)]
struct ExpansionFilters {
    by_var: HashMap<String, Vec<Expression>>,
    ids: HashMap<String, HashSet<NodeId>>,
    /// Las demás conjunciones del WHERE que se pueden evaluar al expandir:
    /// propiedades, literales y operadores (también aritmética, `not` y
    /// comparaciones entre variables), con sus variables. Se evalúan en el
    /// salto que liga la última de ellas ([`Self::schedule`]). Pueden fallar
    /// (`/ 0`, un texto en una suma), y por eso solo un `Ok(false)` descarta
    /// el candidato: con un error se conserva y el WHERE final decide, en su
    /// orden. Así una optimización puede hacer desaparecer un error (otra
    /// conjunción descarta la fila), nunca hacerlo aparecer.
    early: Vec<(HashSet<String>, Expression)>,
}

impl ExpansionFilters {
    fn of(query: &Query) -> Self {
        let mut out = Self::default();
        let Some(filter) = &query.filter else { return out };
        // Con funciones de camino el WHERE final usa el evaluador de la VM;
        // podar con el lineal podría no coincidir con él.
        if filter_uses_path_vm(&filter.condition) {
            return out;
        }
        let mut parts = Vec::new();
        root_conjuncts(&filter.condition, &mut parts);
        for part in parts {
            let Some(var) = single_var_comparison(part) else {
                let mut vars = HashSet::new();
                if pure_vars(part, &mut vars) && !vars.is_empty() {
                    out.early.push((vars, part.clone()));
                }
                continue;
            };
            if let Some(ids) = id_restriction(part, &var) {
                let entry = out.ids.entry(var.clone()).or_insert_with(|| ids.clone());
                entry.retain(|id| ids.contains(id));
            }
            out.by_var.entry(var).or_default().push(part.clone());
        }
        out
    }

    fn of_var(&self, var: &str) -> &[Expression] {
        self.by_var.get(var).map(Vec::as_slice).unwrap_or(&[])
    }

    fn ids_of(&self, var: &str) -> Option<&HashSet<NodeId>> {
        self.ids.get(var)
    }

    /// Qué conjunciones de [`Self::early`] evaluar en cada nodo de un patrón
    /// lineal: la posición `k` es el nodo `k` (0 = el origen, `k` = el
    /// destino del salto `k`). Cada una va en el primer nodo en el que todas
    /// sus variables (de nodo o de arista) están ligadas, y se evalúa una
    /// vez. Si ese nodo lo alcanza un salto con cuantificador, no se adelanta:
    /// queda para el WHERE final. Una conjunción con variables de otro
    /// patrón del `from` nunca queda ligada aquí y tampoco se adelanta.
    fn schedule<'f>(&'f self, pattern: &Pattern) -> Vec<Vec<&'f Expression>> {
        let mut bound: HashSet<&str> = HashSet::new();
        let mut done = vec![false; self.early.len()];
        let mut out = Vec::new();
        let mut fixed = true;
        for element in &pattern.elements {
            match element {
                PatternElement::Relationship(rel) => {
                    fixed = rel.quantifier.is_none();
                    if fixed && let Some(v) = &rel.variable {
                        bound.insert(v);
                    }
                }
                PatternElement::Node(node) => {
                    if let Some(v) = &node.variable {
                        bound.insert(v);
                    }
                    let mut ready = Vec::new();
                    for (i, (vars, expr)) in self.early.iter().enumerate() {
                        if !done[i] && vars.iter().all(|v| bound.contains(v.as_str())) {
                            done[i] = true;
                            if fixed {
                                ready.push(expr);
                            }
                        }
                    }
                    out.push(ready);
                }
            }
        }
        out
    }
}

/// Las variables de una expresión hecha solo de literales, propiedades
/// (`v.p`, no `path.*`) y operadores; `false` si contiene otra cosa
/// (funciones, `exists`, búsquedas), que no se adelanta.
fn pure_vars(expr: &Expression, out: &mut HashSet<String>) -> bool {
    match expr {
        Expression::Literal(_) => true,
        Expression::Property { variable, .. } => {
            if variable == "path" {
                return false;
            }
            out.insert(variable.clone());
            true
        }
        Expression::BinaryOp { left, right, .. } => pure_vars(left, out) && pure_vars(right, out),
        Expression::UnaryOp { expr, .. } => pure_vars(expr, out),
        _ => false,
    }
}

fn root_conjuncts<'e>(expr: &'e Expression, out: &mut Vec<&'e Expression>) {
    match expr {
        Expression::BinaryOp { left, op: BinaryOperator::And, right } => {
            root_conjuncts(left, out);
            root_conjuncts(right, out);
        }
        other => out.push(other),
    }
}

/// La variable de un predicado hecho solo de comparaciones `v.p op literal`
/// (o `literal op v.p`) unidas por `and`/`or`, todas sobre la misma `v`.
fn single_var_comparison(expr: &Expression) -> Option<String> {
    match expr {
        Expression::BinaryOp { left, op: BinaryOperator::And | BinaryOperator::Or, right } => {
            let l = single_var_comparison(left)?;
            let r = single_var_comparison(right)?;
            (l == r).then_some(l)
        }
        Expression::BinaryOp {
            left,
            op:
                BinaryOperator::Eq
                | BinaryOperator::NotEq
                | BinaryOperator::Lt
                | BinaryOperator::Gt
                | BinaryOperator::LtEq
                | BinaryOperator::GtEq
                | BinaryOperator::In
                | BinaryOperator::NotIn
                | BinaryOperator::Contains
                | BinaryOperator::StartsWith
                | BinaryOperator::EndsWith,
            right,
        } => {
            match (left.as_ref(), right.as_ref()) {
                (Expression::Property { variable, .. }, Expression::Literal(_))
                | (Expression::Literal(_), Expression::Property { variable, .. })
                    if variable != "path" =>
                {
                    Some(variable.clone())
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Texto de un predicado de expansión para EXPLAIN: comparaciones,
/// aritmética y `not` (lo que admiten `single_var_comparison` y
/// `pure_vars`); un operando que es a su vez una operación va entre
/// paréntesis.
fn describe_comparison(expr: &Expression) -> String {
    match expr {
        Expression::BinaryOp { left, op: BinaryOperator::And, right } => {
            format!("{} and {}", describe_comparison(left), describe_comparison(right))
        }
        Expression::BinaryOp { left, op: BinaryOperator::Or, right } => {
            format!("({} or {})", describe_comparison(left), describe_comparison(right))
        }
        Expression::BinaryOp { left, op, right } => {
            let side = |e: &Expression| match e {
                Expression::Property { variable, property } => format!("{variable}.{property}"),
                Expression::Literal(PropertyValue::String(s)) => format!("{s:?}"),
                Expression::Literal(v) => format!("{v}"),
                Expression::BinaryOp { .. } => format!("({})", describe_comparison(e)),
                other => describe_comparison(other),
            };
            let symbol = match op {
                BinaryOperator::Eq => "=",
                BinaryOperator::NotEq => "!=",
                BinaryOperator::Lt => "<",
                BinaryOperator::Gt => ">",
                BinaryOperator::LtEq => "<=",
                BinaryOperator::GtEq => ">=",
                BinaryOperator::In => "in",
                BinaryOperator::NotIn => "not in",
                BinaryOperator::Contains => "contains",
                BinaryOperator::StartsWith => "starts with",
                BinaryOperator::EndsWith => "ends with",
                BinaryOperator::Add => "+",
                BinaryOperator::Sub => "-",
                BinaryOperator::Mul => "*",
                BinaryOperator::Div => "/",
                BinaryOperator::Mod => "%",
                BinaryOperator::And | BinaryOperator::Or => unreachable!("handled above"),
            };
            format!("{} {symbol} {}", side(left), side(right))
        }
        Expression::UnaryOp { op: UnaryOperator::Not, expr } => format!("not ({})", describe_comparison(expr)),
        Expression::UnaryOp { op: UnaryOperator::Neg, expr } => match expr.as_ref() {
            Expression::BinaryOp { .. } => format!("-({})", describe_comparison(expr)),
            other => format!("-{}", describe_comparison(other)),
        },
        Expression::Property { variable, property } => format!("{variable}.{property}"),
        Expression::Literal(PropertyValue::String(s)) => format!("{s:?}"),
        Expression::Literal(v) => format!("{v}"),
        other => format!("{other:?}"),
    }
}

/// Los ids que admite `v.id = "uuid"` o `v.id in ["uuid", …]`.
fn id_restriction(expr: &Expression, var: &str) -> Option<HashSet<NodeId>> {
    let Expression::BinaryOp { left, op, right } = expr else { return None };
    let Expression::Property { variable, property } = left.as_ref() else { return None };
    if variable != var || property != "id" {
        return None;
    }
    let parse = |v: &PropertyValue| match v {
        PropertyValue::String(s) => s.parse::<NodeId>().ok(),
        _ => None,
    };
    match (op, right.as_ref()) {
        (BinaryOperator::Eq, Expression::Literal(v)) => Some(parse(v).into_iter().collect()),
        (BinaryOperator::In, Expression::Literal(PropertyValue::List(items))) => {
            Some(items.iter().filter_map(parse).collect())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{ExecutionMode, Executor};
    use crate::index::TaxonomyIndex;
    use crate::graph::Graph;
    use crate::query::nql::parse_query;
    use crate::types::{Edge, Node, NodeKind, PropertyValue};

    fn str_val(v: &str) -> PropertyValue {
        PropertyValue::String(v.to_string())
    }

    async fn install_financial_taxonomy(graph: &Graph) {
        let mut taxonomy = TaxonomyIndex::new();

        let financial_entity = uuid::Uuid::new_v4();
        let account = uuid::Uuid::new_v4();
        let savings_account = uuid::Uuid::new_v4();
        let document = uuid::Uuid::new_v4();

        taxonomy.register_class(financial_entity, "FinancialEntity");
        taxonomy.register_class(account, "Account");
        taxonomy.register_class(savings_account, "SavingsAccount");
        taxonomy.register_class(document, "Document");

        taxonomy.add_subclass(financial_entity, account).unwrap();
        taxonomy.add_subclass(account, savings_account).unwrap();

        graph.install_taxonomy_snapshot(taxonomy).await;
    }

    #[tokio::test]
    async fn test_determine_execution_mode_simple_single_hop_uses_fast_traverse() {
        let graph = Graph::in_memory().await.unwrap();
        let executor = Executor::new(&graph);
        let query = parse_query("find a.name, b.name from (a:Person)-[:KNOWS]->(b:Person)").unwrap();
        let pattern = &query.from.patterns[0];

        assert_eq!(
            executor.determine_execution_mode(&query, pattern),
            ExecutionMode::FastTraverse
        );
    }

    #[tokio::test]
    async fn test_determine_execution_mode_quantified_pattern_uses_linear_bindings() {
        let graph = Graph::in_memory().await.unwrap();
        let executor = Executor::new(&graph);
        let query = parse_query("find a.name, b.name from (a:Person)-[:KNOWS]->{1,2}(b:Person)").unwrap();
        let pattern = &query.from.patterns[0];

        assert_eq!(
            executor.determine_execution_mode(&query, pattern),
            ExecutionMode::LinearBindings
        );
    }

    #[tokio::test]
    async fn test_determine_execution_mode_path_metadata_uses_linear_bindings() {
        let graph = Graph::in_memory().await.unwrap();
        let executor = Executor::new(&graph);
        let query = parse_query("find b.name, path.depth as depth from (a:Person)-[:KNOWS]->(b:Person)").unwrap();
        let pattern = &query.from.patterns[0];

        assert_eq!(
            executor.determine_execution_mode(&query, pattern),
            ExecutionMode::LinearBindings
        );
    }

    #[tokio::test]
    async fn test_determine_execution_mode_path_reducer_uses_linear_bindings() {
        let graph = Graph::in_memory().await.unwrap();
        let executor = Executor::new(&graph);
        let query = parse_query("find b.name, path_sum(\"amount\") as total from (a:Account)-[:TRANSFER]->(b:Account)").unwrap();
        let pattern = &query.from.patterns[0];

        assert_eq!(
            executor.determine_execution_mode(&query, pattern),
            ExecutionMode::LinearBindings
        );
    }

    #[tokio::test]
    async fn test_determine_execution_mode_fixed_multihop_uses_linear_bindings() {
        let graph = Graph::in_memory().await.unwrap();
        let executor = Executor::new(&graph);
        let query = parse_query("find c.name from (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person)").unwrap();
        let pattern = &query.from.patterns[0];

        assert_eq!(
            executor.determine_execution_mode(&query, pattern),
            ExecutionMode::LinearBindings
        );
    }

    #[tokio::test]
    async fn test_determine_execution_mode_semantic_path_filter_uses_linear_bindings() {
        let graph = Graph::in_memory().await.unwrap();
        let executor = Executor::new(&graph);
        let query = parse_query(
            "find b.name from (a:Account)-[:TX]->(b:Account) where path_end_instanceOf(\"FinancialEntity\")",
        )
        .unwrap();
        let pattern = &query.from.patterns[0];

        assert_eq!(
            executor.determine_execution_mode(&query, pattern),
            ExecutionMode::LinearBindings
        );
    }

    #[tokio::test]
    async fn test_path_end_instanceof_filters_paths() {
        let graph = Graph::in_memory().await.unwrap();
        install_financial_taxonomy(&graph).await;

        let mut tx = graph.begin_transaction().await.unwrap();
        let a = tx
            .add_node(Node::new("SavingsAccount").with_property("name", str_val("A")))
            .await
            .unwrap();
        let b = tx
            .add_node(Node::new("Account").with_property("name", str_val("B")))
            .await
            .unwrap();
        let c = tx
            .add_node(Node::new("Document").with_property("name", str_val("C")))
            .await
            .unwrap();
        tx.add_edge(Edge::new(a, b, "TX")).unwrap();
        tx.add_edge(Edge::new(b, c, "TX")).unwrap();
        tx.commit().await.unwrap();

        let result = graph
            .execute_nql(
                r#"
                find n.name
                from (a:SavingsAccount {name: "A"})-[:TX]->{1,2}(n)
                where path_end_instanceOf("FinancialEntity")
            "#,
            )
            .await
            .unwrap();

        assert_eq!(result.len(), 1);
        assert_eq!(
            result.rows()[0].get("n.name"),
            Some(&PropertyValue::String("B".to_string()))
        );
    }

    #[tokio::test]
    async fn test_path_all_instanceof_rejects_mixed_semantic_paths() {
        let graph = Graph::in_memory().await.unwrap();
        install_financial_taxonomy(&graph).await;

        let mut tx = graph.begin_transaction().await.unwrap();
        let a = tx
            .add_node(Node::new("SavingsAccount").with_property("name", str_val("A")))
            .await
            .unwrap();
        let b = tx
            .add_node(Node::new("Account").with_property("name", str_val("B")))
            .await
            .unwrap();
        let c = tx
            .add_node(Node::new("Document").with_property("name", str_val("C")))
            .await
            .unwrap();
        tx.add_edge(Edge::new(a, b, "TX")).unwrap();
        tx.add_edge(Edge::new(b, c, "TX")).unwrap();
        tx.commit().await.unwrap();

        let result = graph
            .execute_nql(
                r#"
                find n.name
                from (a:SavingsAccount {name: "A"})-[:TX]->{1,2}(n)
                where path_all_instanceOf("FinancialEntity")
            "#,
            )
            .await
            .unwrap();

        assert_eq!(result.len(), 1);
        assert_eq!(
            result.rows()[0].get("n.name"),
            Some(&PropertyValue::String("B".to_string()))
        );
    }

    #[tokio::test]
    async fn test_path_any_subclassof_matches_class_nodes() {
        let graph = Graph::in_memory().await.unwrap();
        install_financial_taxonomy(&graph).await;

        let mut tx = graph.begin_transaction().await.unwrap();
        let mut a_node = Node::new("FinancialEntity");
        a_node.kind = NodeKind::Class;
        a_node.properties.insert("name".to_string(), str_val("FinancialEntity"));
        let a = tx.add_node(a_node).await.unwrap();

        let mut b_node = Node::new("Account");
        b_node.kind = NodeKind::Class;
        b_node.properties.insert("name".to_string(), str_val("Account"));
        let b = tx.add_node(b_node).await.unwrap();

        let mut c_node = Node::new("Document");
        c_node.kind = NodeKind::Class;
        c_node.properties.insert("name".to_string(), str_val("Document"));
        let c = tx.add_node(c_node).await.unwrap();

        tx.add_edge(Edge::new(a, b, "REL")).unwrap();
        tx.add_edge(Edge::new(b, c, "REL")).unwrap();
        tx.commit().await.unwrap();

        let result = graph
            .execute_nql(
                r#"
                find n.name
                from (a:FinancialEntity {name: "FinancialEntity"})-[:REL]->{1,2}(n)
                where path_any_subClassOf("FinancialEntity")
            "#,
            )
            .await
            .unwrap();

        assert_eq!(result.len(), 2);
    }

    #[cfg(feature = "embeddings")]
    #[tokio::test]
    async fn test_path_embedding_projects_vector() {
        let graph = Graph::in_memory().await.unwrap();

        let mut tx = graph.begin_transaction().await.unwrap();
        let a = tx
            .add_node(Node::new("Account").with_property("name", str_val("A")))
            .await
            .unwrap();
        let b = tx
            .add_node(Node::new("Account").with_property("name", str_val("B")))
            .await
            .unwrap();
        let c = tx
            .add_node(Node::new("Account").with_property("name", str_val("C")))
            .await
            .unwrap();
        tx.add_edge(Edge::new(a, b, "TX")).unwrap();
        tx.add_edge(Edge::new(b, c, "TX")).unwrap();
        tx.commit().await.unwrap();

        graph
            .add_node_embedding(a, vec![1.0, 0.0], "node-minilm")
            .await
            .unwrap();
        graph
            .add_node_embedding(b, vec![1.0, 0.0], "node-minilm")
            .await
            .unwrap();
        graph
            .add_node_embedding(c, vec![0.0, 1.0], "node-minilm")
            .await
            .unwrap();
        for edge in graph.get_all_edges().await.unwrap() {
            graph
                .add_edge_embedding(edge.id, vec![10.0], "edge-relbert")
                .await
                .unwrap();
        }

        let result = graph
            .execute_nql(
                r#"
                find n.name, path_embedding("node-minilm", "edge-relbert") as path_vec
                from (a:Account {name: "A"})-[:TX]->{1,2}(n:Account)
            "#,
            )
            .await
            .unwrap();

        assert_eq!(result.len(), 2);
        let vectors: Vec<Vec<f64>> = result
            .rows()
            .iter()
            .filter_map(|row| row.get("path_vec"))
            .filter_map(|v| match v {
                PropertyValue::List(items) => Some(
                    items
                        .iter()
                        .map(|item| match item {
                            PropertyValue::Float(f) => *f,
                            other => panic!("expected float in path_vec, got {:?}", other),
                        })
                        .collect(),
                ),
                _ => None,
            })
            .collect();
        assert_eq!(vectors.len(), 2);
        assert!(vectors.iter().all(|v| v.len() == 3));
    }

    #[cfg(feature = "embeddings")]
    #[tokio::test]
    async fn test_path_embedding_without_alias_uses_unique_canonical_columns() {
        let graph = Graph::in_memory().await.unwrap();

        let mut tx = graph.begin_transaction().await.unwrap();
        let a = tx
            .add_node(Node::new("Account").with_property("name", str_val("A")))
            .await
            .unwrap();
        let b = tx
            .add_node(Node::new("Account").with_property("name", str_val("B")))
            .await
            .unwrap();
        let c = tx
            .add_node(Node::new("Account").with_property("name", str_val("C")))
            .await
            .unwrap();
        tx.add_edge(Edge::new(a, b, "TX")).unwrap();
        tx.add_edge(Edge::new(a, c, "TX")).unwrap();
        tx.commit().await.unwrap();

        graph
            .add_node_embedding(a, vec![1.0, 0.0], "node-minilm")
            .await
            .unwrap();
        graph
            .add_node_embedding(b, vec![1.0, 0.0], "node-minilm")
            .await
            .unwrap();
        graph
            .add_node_embedding(c, vec![0.0, 1.0], "node-minilm")
            .await
            .unwrap();
        for edge in graph.get_all_edges().await.unwrap() {
            graph
                .add_edge_embedding(edge.id, vec![10.0], "edge-relbert")
                .await
                .unwrap();
            graph
                .add_edge_embedding(edge.id, vec![20.0], "edge-transe")
                .await
                .unwrap();
        }

        let key_relbert = "path_embedding(\"node-minilm\", \"edge-relbert\")".to_string();
        let key_transe = "path_embedding(\"node-minilm\", \"edge-transe\")".to_string();

        let result = graph
            .execute_nql(
                r#"
                find
                    n.name,
                    path_embedding("node-minilm", "edge-relbert"),
                    path_embedding("node-minilm", "edge-transe")
                from (a:Account {name: "A"})-[:TX]->(n:Account)
                where path_has_embeddings("node-minilm", "edge-relbert")
            "#,
            )
            .await
            .unwrap();

        assert!(result.columns.contains(&key_relbert));
        assert!(result.columns.contains(&key_transe));
        assert_ne!(key_relbert, key_transe);
        for row in result.rows() {
            assert!(matches!(row.get(&key_relbert), Some(PropertyValue::List(_))));
            assert!(matches!(row.get(&key_transe), Some(PropertyValue::List(_))));
        }
    }

    #[cfg(feature = "embeddings")]
    #[tokio::test]
    async fn test_path_has_embeddings_filters_missing_node_or_edge_vectors() {
        let graph = Graph::in_memory().await.unwrap();

        let mut tx = graph.begin_transaction().await.unwrap();
        let a = tx
            .add_node(Node::new("Account").with_property("name", str_val("A")))
            .await
            .unwrap();
        let b = tx
            .add_node(Node::new("Account").with_property("name", str_val("B")))
            .await
            .unwrap();
        let c = tx
            .add_node(Node::new("Account").with_property("name", str_val("C")))
            .await
            .unwrap();
        tx.add_edge(Edge::new(a, b, "TX")).unwrap();
        tx.add_edge(Edge::new(b, c, "TX")).unwrap();
        tx.commit().await.unwrap();

        graph
            .add_node_embedding(a, vec![1.0, 0.0], "node-minilm")
            .await
            .unwrap();
        graph
            .add_node_embedding(b, vec![1.0, 0.0], "node-minilm")
            .await
            .unwrap();
        // Obtener el edge A→B de forma determinista (get_all_edges no garantiza orden)
        let edge_a_b = graph
            .get_outgoing_edges(a)
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        graph
            .add_edge_embedding(edge_a_b.id, vec![10.0], "edge-relbert")
            .await
            .unwrap();

        let result = graph
            .execute_nql(
                r#"
                find n.name
                from (a:Account {name: "A"})-[:TX]->{1,2}(n:Account)
                where path_has_embeddings("node-minilm", "edge-relbert")
            "#,
            )
            .await
            .unwrap();

        assert_eq!(result.len(), 1);
        assert_eq!(
            result.rows()[0].get("n.name"),
            Some(&PropertyValue::String("B".to_string()))
        );
    }

    #[cfg(feature = "embeddings")]
    #[tokio::test]
    async fn test_path_embedding_similarity_rejected_with_migration_error() {
        let graph = Graph::in_memory().await.unwrap();

        let mut tx = graph.begin_transaction().await.unwrap();
        let a = tx
            .add_node(Node::new("Account").with_property("name", str_val("A")))
            .await
            .unwrap();
        let b = tx
            .add_node(Node::new("Account").with_property("name", str_val("B")))
            .await
            .unwrap();
        let c = tx
            .add_node(Node::new("Account").with_property("name", str_val("C")))
            .await
            .unwrap();
        tx.add_edge(Edge::new(a, b, "TX")).unwrap();
        tx.add_edge(Edge::new(a, c, "TX")).unwrap();
        tx.commit().await.unwrap();

        graph
            .add_node_embedding(a, vec![1.0, 0.0], "node-minilm")
            .await
            .unwrap();

        let err = graph
            .execute_nql(&format!(
                r#"
                find n.name, path_embedding_similarity("{b}", "node-minilm") as sem_score
                from (a:Account {{name: "A"}})-[:TX]->(n:Account)
                where true
            "#
            ))
            .await
            .expect_err("legacy path_embedding_similarity must fail with migration error");
        assert!(err
            .to_string()
            .contains("requires exactly 3 arguments"));
    }
}
