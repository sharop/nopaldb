// src/query/nql/validator.rs
//
// Semantic Validator for NQL
//
// Validates semantic rules that go beyond syntax:
// - HAVING requires GROUP BY
// - HAVING can only use aggregations or GROUP BY columns
// - Aggregation functions not allowed in WHERE
// - ORDER BY columns must be in SELECT (optional rule)
// - DELETE/UPDATE without WHERE warns about danger

use crate::error::{NopalError, Result};
use crate::query::nql::parser::ast::*;
use crate::types::PropertyValue;
use std::collections::HashSet;

// ═══════════════════════════════════════════════════════════════
// SEMANTIC VALIDATOR
// ═══════════════════════════════════════════════════════════════

/// Validates semantic rules for NQL statements
pub struct SemanticValidator {
    /// Strict mode (more validations)
    strict: bool,
}

impl SemanticValidator {
    /// Create a new validator
    pub fn new() -> Self {
        Self { strict: false }
    }

    /// Create a strict validator
    pub fn strict() -> Self {
        Self { strict: true }
    }

    /// Validate a statement
    pub fn validate(&self, statement: &Statement) -> Result<Vec<ValidationWarning>> {
        let mut warnings = Vec::new();

        match statement {
            Statement::Query(query) => {
                self.validate_query(query)?;
                warnings.extend(self.check_query_warnings(query));
            }
            Statement::Sketch(sketch) => {
                // Validate the inner statement
                let inner_warnings = self.validate(&sketch.operation)?;
                warnings.extend(inner_warnings);
            }
            Statement::Commit(_) => {
                // Commits are validated when the sketch is defined
            }
            Statement::Delete(delete) => {
                check_known_functions(delete.filter.iter().map(|w| &w.condition))?;
                let filter = delete.filter.as_ref().map(|w| &w.condition);
                check_exists(filter, filter, std::slice::from_ref(&delete.pattern))?;
                warnings.extend(self.check_delete_warnings(delete));
            }
            Statement::Update(update) => {
                self.validate_update(update)?;
                let filter = update.filter.as_ref().map(|w| &w.condition);
                let values = update.assignments.iter().map(|a| &a.value);
                check_exists(filter.into_iter().chain(values), filter, std::slice::from_ref(&update.pattern))?;
                warnings.extend(self.check_update_warnings(update));
            }
            Statement::Add(create) => {
                self.validate_add(create)?;
            }
            Statement::Upsert(upsert) => {
                check_upsert_shape(upsert)?;
            }
            Statement::CreateIndex(_) => {}, // Always valid
            Statement::DropIndex(_) => {},   // Always valid
            Statement::Explain(inner) => {
                let inner_validator = SemanticValidator::new();
                inner_validator.validate(inner)?;
            }
            Statement::Profile(inner) => {
                let inner_validator = SemanticValidator::new();
                inner_validator.validate(inner)?;
            }
        }

        Ok(warnings)
    }
}

// ═══════════════════════════════════════════════════════════════
// KNOWN FUNCTIONS (#328)
// ═══════════════════════════════════════════════════════════════

/// The expressions of a query that the executor evaluates: projections,
/// `where`, `having`, `group by` and `order by`.
pub(crate) fn query_expressions(query: &Query) -> Vec<&Expression> {
    let mut exprs: Vec<&Expression> = Vec::new();
    for p in &query.find.projections {
        if let Projection::Expression { expr, .. } = p {
            exprs.push(expr);
        }
    }
    exprs.extend(query.filter.iter().map(|w| &w.condition));
    exprs.extend(query.having.iter().map(|h| &h.condition));
    exprs.extend(query.group_by.iter().flat_map(|g| g.expressions.iter()));
    exprs.extend(query.order_by.iter().flat_map(|o| o.items.iter().map(|i| &i.expression)));
    exprs
}

/// `is_class(n)` (#411) is a condition on one node variable, and it is also
/// the switch that lets `(n:Label)` match class nodes, so it goes in `where`.
fn check_is_class(query: &Query) -> Result<()> {
    fn calls<'e>(expr: &'e Expression, out: &mut Vec<&'e Expression>) {
        match expr {
            Expression::FunctionCall { name, args } => {
                if name.eq_ignore_ascii_case("is_class") {
                    out.push(expr);
                }
                args.iter().for_each(|a| calls(a, out));
            }
            Expression::BinaryOp { left, right, .. } => {
                calls(left, out);
                calls(right, out);
            }
            Expression::UnaryOp { expr, .. } => calls(expr, out),
            _ => {}
        }
    }
    let mut outside = Vec::new();
    for p in &query.find.projections {
        if let Projection::Expression { expr, .. } = p {
            calls(expr, &mut outside);
        }
    }
    query.group_by.iter().flat_map(|g| g.expressions.iter()).for_each(|e| calls(e, &mut outside));
    query.order_by.iter().flat_map(|o| o.items.iter()).for_each(|i| calls(&i.expression, &mut outside));
    if let Some(e) = outside.first() {
        return Err(NopalError::SemanticError(format!("{e}: is_class(n) goes in `where`")));
    }
    let mut inside = Vec::new();
    query.filter.iter().for_each(|f| calls(&f.condition, &mut inside));
    query.having.iter().for_each(|h| calls(&h.condition, &mut inside));
    for e in inside {
        if crate::query::nql::executor::is_class_call(e).is_none() {
            return Err(NopalError::SemanticError(format!(
                "{e}: is_class takes one node variable, e.g. is_class(n)"
            )));
        }
    }
    Ok(())
}

/// Los `exists(...)` de `expr`, en orden.
pub(crate) fn exists_calls<'e>(expr: &'e Expression, out: &mut Vec<&'e ExistsPattern>) {
    match expr {
        Expression::Exists(e) => out.push(e),
        Expression::FunctionCall { args, .. } => args.iter().for_each(|a| exists_calls(a, out)),
        Expression::BinaryOp { left, right, .. } => {
            exists_calls(left, out);
            exists_calls(right, out);
        }
        Expression::UnaryOp { expr, .. } => exists_calls(expr, out),
        Expression::NamedArg { value, .. } => exists_calls(value, out),
        Expression::Literal(_) | Expression::Property { .. } | Expression::Wildcard => {}
    }
}

/// `exists(...)` (#489) va solo en el `where` y su patrón es un salto desde
/// una variable de nodo ligada por `patterns`, con el otro extremo anónimo.
/// `all` son todas las expresiones de la sentencia; `filter`, la del `where`.
pub(crate) fn check_exists<'e>(
    all: impl IntoIterator<Item = &'e Expression>,
    filter: Option<&'e Expression>,
    patterns: &[Pattern],
) -> Result<()> {
    let mut found = Vec::new();
    all.into_iter().for_each(|e| exists_calls(e, &mut found));
    let mut inside = Vec::new();
    filter.iter().for_each(|e| exists_calls(e, &mut inside));
    if found.len() != inside.len() {
        let e = found.iter().find(|e| !inside.iter().any(|i| std::ptr::eq(*i, **e))).unwrap_or(&found[0]);
        return Err(NopalError::SemanticError(format!(
            "exists({}) goes in `where`: it is a condition on a node, not a value",
            e.pattern
        )));
    }
    let bound: HashSet<&str> = patterns
        .iter()
        .flat_map(|p| p.elements.iter())
        .filter_map(|e| match e {
            PatternElement::Node(n) => n.variable.as_deref(),
            PatternElement::Relationship(_) => None,
        })
        .collect();
    for e in inside {
        exists_shape(e, &bound)?;
    }
    Ok(())
}

/// Qué pide un `exists(...)` ya validado: la variable ancla, si el ancla es
/// el primer nodo del patrón, la arista y los dos extremos.
pub(crate) struct ExistsShape<'e> {
    pub anchor: &'e str,
    pub anchor_first: bool,
    pub anchor_node: &'e NodePattern,
    pub rel: &'e RelationshipPattern,
    pub other: &'e NodePattern,
}

/// Comprueba la forma de un `exists(...)` contra las variables de nodo que
/// liga la sentencia. Lo llaman el validador y, antes de resolverlo, el ejecutor.
pub(crate) fn exists_shape<'e>(e: &'e ExistsPattern, bound: &HashSet<&str>) -> Result<ExistsShape<'e>> {
    let err = |why: &str| NopalError::SemanticError(format!("exists({}): {why}", e.pattern));
    let [PatternElement::Node(first), PatternElement::Relationship(rel), PatternElement::Node(last)] =
        e.pattern.elements.as_slice()
    else {
        return Err(err(
            "exists takes one hop, like exists((a)-[:R]->(:L)); chain the other hops in `from`",
        ));
    };
    if rel.quantifier.is_some() {
        return Err(err("exists takes one hop; a quantifier ({n,m}) is not supported in it"));
    }
    if let Some(v) = &rel.variable {
        return Err(err(&format!(
            "the relationship cannot be named (`{v}`): exists only checks that one is there"
        )));
    }
    let (anchor_first, anchor_node, other) = match (&first.variable, &last.variable) {
        (Some(_), Some(_)) => {
            return Err(err(
                "only one end can be a variable: the other end of exists is anonymous, `()` or `(:Label)`",
            ));
        }
        (Some(_), None) => (true, first, last),
        (None, Some(_)) => (false, last, first),
        (None, None) => {
            return Err(err("one end must be a node variable bound in `from`, like (a)"));
        }
    };
    let anchor = anchor_node.variable.as_deref().unwrap_or_default();
    if !bound.contains(anchor) {
        return Err(err(&format!(
            "`{anchor}` is not a node variable bound in `from`; exists checks a node the query already has"
        )));
    }
    Ok(ExistsShape { anchor, anchor_first, anchor_node, rel, other })
}

/// Aggregations: N rows give one value.
pub(crate) const AGGREGATIONS: &[&str] = &["count", "sum", "avg", "min", "max", "embedding_similarity", "knn_nodes"];

/// Algorithms that give one value per node.
pub(crate) const PER_NODE_ALGORITHMS: &[&str] =
    &["pagerank", "betweenness", "clustering", "degree", "community", "community_fast", "leiden", "constraint", "effective_size"];

fn call_name(expr: &Expression) -> Option<&str> {
    match expr {
        Expression::FunctionCall { name, .. } => Some(name.as_str()),
        _ => None,
    }
}

/// The schema rules of a `find` that the validator can check (#335); the
/// executor builds the columns from the projection (`OutputShape`).
///
/// - Two columns with one name are an error. Until 0.10.3 the second value
///   overwrote the first in the row and one column was lost without a word.
/// - With `group by`, a projection is a group key or an aggregate. Until
///   0.10.3 any other one was dropped (`find n.peso, count(*) … group by
///   n.nombre` gave `n.nombre` and `count`), and a per-node algorithm gave
///   the average of the group. The SQL rule, not Cypher's implicit grouping,
///   because NQL already has an explicit `group by`.
/// - `order by` on an aggregate or an algorithm sorts by a column of `find`.
///   Until 0.10.3 it did nothing; a column that is not projected has no
///   value to sort by.
pub(crate) fn check_result_schema(query: &Query) -> Result<()> {
    let mut names: HashSet<String> = HashSet::new();
    for p in &query.find.projections {
        if let Some(name) = p.column_name()
            && !names.insert(name.clone())
        {
            return Err(NopalError::SemanticError(format!(
                "two columns of find are named `{name}`: give one of them another alias"
            )));
        }
    }
    if let Some(group_by) = &query.group_by {
        for p in &query.find.projections {
            let (expr, alias) = match p {
                Projection::Expression { expr, alias } if expr.all_of_variable().is_none() => (expr, alias),
                _ => {
                    return Err(NopalError::SemanticError(
                        "find * and all(var) cannot be used with group by: list the columns, each one \
                         in group by or inside an aggregate (count, sum, avg, min, max)"
                            .to_string(),
                    ))
                }
            };
            let in_group_by = group_by.expressions.iter().any(|g| {
                g == expr
                    || matches!((g, alias), (Expression::Property { variable, property }, Some(a))
                        if property.is_empty() && variable == a)
            });
            if in_group_by || matches!(expr, Expression::Literal(_)) {
                continue;
            }
            // An expression with operators (#269): each of its leaves is a
            // group key or an aggregate (`count(*) * 2`, `n.ciudad + "!"`).
            if matches!(expr, Expression::BinaryOp { .. } | Expression::UnaryOp { .. }) {
                fn bad_leaf<'e>(e: &'e Expression, keys: &[Expression]) -> Option<&'e Expression> {
                    match e {
                        Expression::BinaryOp { left, right, .. } => bad_leaf(left, keys).or_else(|| bad_leaf(right, keys)),
                        Expression::UnaryOp { expr, .. } => bad_leaf(expr, keys),
                        Expression::Literal(_) => None,
                        leaf if keys.contains(leaf) => None,
                        leaf if call_name(leaf).is_some_and(|n| AGGREGATIONS.contains(&n)) => None,
                        leaf => Some(leaf),
                    }
                }
                if let Some(leaf) = bad_leaf(expr, &group_by.expressions) {
                    return Err(NopalError::SemanticError(format!(
                        "{leaf} in `{expr}` is not in group by: add it to group by or put it inside an \
                         aggregate (count, sum, avg, min, max)"
                    )));
                }
                continue;
            }
            match call_name(expr) {
                Some(name) if AGGREGATIONS.contains(&name) => {}
                Some(name) if PER_NODE_ALGORITHMS.contains(&name) => {
                    return Err(NopalError::SemanticError(format!(
                        "{expr} gives one value per node, not per group: write avg({expr}) \
                         (or min, max, sum), or add {expr} to group by"
                    )))
                }
                _ => {
                    return Err(NopalError::SemanticError(format!(
                        "{expr} is not in group by: add it to group by or put it inside an aggregate \
                         (count, sum, avg, min, max)"
                    )))
                }
            }
        }
    }
    if let Some(order_by) = &query.order_by {
        for item in &order_by.items {
            let e = &item.expression;
            let sortable = call_name(e).is_none_or(|n| !AGGREGATIONS.contains(&n) && !PER_NODE_ALGORITHMS.contains(&n));
            let projected = query
                .find
                .projections
                .iter()
                .any(|p| matches!(p, Projection::Expression { expr, .. } if expr == e));
            if !sortable && !projected {
                return Err(NopalError::SemanticError(format!(
                    "order by {e}: it is not a column of find; add it (`{e} as x`) and order by x"
                )));
            }
        }
    }
    Ok(())
}

/// Every function call must be one of [`NQL_FUNCTIONS`]; see its doc
/// comment. The parser already wrote known names in their documented
/// spelling, so an exact match is enough here.
pub(crate) fn check_known_functions<'e>(exprs: impl IntoIterator<Item = &'e Expression>) -> Result<()> {
    fn unknown(expr: &Expression) -> Option<(&str, &[Expression])> {
        match expr {
            // `count(distinct x)`: el único lugar donde vale `distinct`.
            Expression::FunctionCall { name, args } if name == "count" => match args.as_slice() {
                [Expression::FunctionCall { name: d, args: inner }] if d == "distinct" => inner.iter().find_map(unknown),
                _ => args.iter().find_map(unknown),
            },
            Expression::FunctionCall { name, args } => {
                if NQL_FUNCTIONS.contains(&name.as_str()) {
                    args.iter().find_map(unknown)
                } else {
                    Some((name.as_str(), args.as_slice()))
                }
            }
            Expression::BinaryOp { left, right, .. } => unknown(left).or_else(|| unknown(right)),
            Expression::UnaryOp { expr, .. } => unknown(expr),
            Expression::NamedArg { value, .. } => unknown(value),
            Expression::Literal(_) | Expression::Property { .. } | Expression::Wildcard | Expression::Exists(_) => None,
        }
    }
    let Some((name, args)) = exprs.into_iter().find_map(unknown) else {
        return Ok(());
    };
    if name == "distinct" {
        return Err(NopalError::SemanticError(
            "distinct inside a function is only supported as count(distinct x)".into(),
        ));
    }
    if name.eq_ignore_ascii_case("id") {
        let var = match args {
            [Expression::Property { variable, property }] if property.is_empty() => variable.as_str(),
            _ => "n",
        };
        return Err(NopalError::SemanticError(format!(
            "id(...) is not an NQL function: the id is a property, write {var}.id"
        )));
    }
    Err(NopalError::SemanticError(format!(
        "unknown function {name}(...): NQL functions are listed in the NQL reference \
         (docs/en/NQL_REFERENCE.md)"
    )))
}

// ═══════════════════════════════════════════════════════════════
// TIME TRAVEL (#298)
// ═══════════════════════════════════════════════════════════════

/// Funciones que leen datos SIN versión: los vectores y el índice HNSW, el
/// texto completo y las comunidades guardadas. En una consulta `at
/// timestamp` contestarían con el estado actual, así que son un error con
/// nombre. `score`/`rank`/`text_score`/`vector_score` salen de esas
/// búsquedas.
const UNVERSIONED_FUNCTIONS: &[&str] = &[
    "similar_to",
    "hybrid",
    "in_community",
    "score",
    "rank",
    "text_score",
    "vector_score",
    "has_embedding",
    "path_has_embeddings",
    "path_embedding",
    "path_embedding_similarity",
    "path_knn_references",
    "path_anomaly_score",
    "pattern_has_embeddings",
    "pattern_embedding",
    "pattern_embedding_similarity",
];

/// Lo que una consulta `at timestamp` no puede usar (ver
/// [`UNVERSIONED_FUNCTIONS`]). La llama `Graph` antes de materializar.
pub(crate) fn check_time_travel_query(query: &Query) -> Result<()> {
    fn found(expr: &Expression) -> Option<&str> {
        match expr {
            Expression::FunctionCall { name, args } => UNVERSIONED_FUNCTIONS
                .iter()
                .find(|f| name.eq_ignore_ascii_case(f))
                .copied()
                .or_else(|| args.iter().find_map(found)),
            Expression::BinaryOp { left, right, .. } => found(left).or_else(|| found(right)),
            Expression::UnaryOp { expr, .. } => found(expr),
            Expression::NamedArg { value, .. } => found(value),
            // Se resuelve sobre el grafo materializado en el timestamp.
            Expression::Literal(_) | Expression::Property { .. } | Expression::Wildcard | Expression::Exists(_) => None,
        }
    }
    // Antes de materializar: un nombre desconocido es error igual.
    let exprs = query_expressions(query);
    check_known_functions(exprs.iter().copied())?;
    let mut culprit = exprs.into_iter().find_map(found).map(str::to_string);

    // `init`/`gather`/`return` de las consultas de caminos son expresiones
    // de la VM en texto.
    if culprit.is_none() {
        let texts = query.init.iter().chain(query.gather.iter()).chain(query.return_expr.iter());
        for text in texts {
            let lower = text.to_lowercase();
            if let Some(f) = UNVERSIONED_FUNCTIONS.iter().find(|f| {
                lower.match_indices(*f).any(|(i, _)| {
                    let before_ok = i == 0 || !lower.as_bytes()[i - 1].is_ascii_alphanumeric() && lower.as_bytes()[i - 1] != b'_';
                    let rest = lower[i + f.len()..].trim_start();
                    before_ok && rest.starts_with('(')
                })
            }) {
                culprit = Some(f.to_string());
                break;
            }
        }
    }

    match culprit {
        Some(f) => Err(NopalError::SemanticError(format!(
            "{f}(...) is not available with AT TIMESTAMP: it reads vectors, full-text or saved \
             communities, which have no history, so it would answer with the current state"
        ))),
        None => Ok(()),
    }
}

// ═══════════════════════════════════════════════════════════════
// QUERY VALIDATION
// ═══════════════════════════════════════════════════════════════

impl SemanticValidator {
    /// Validate a query
    fn validate_query(&self, query: &Query) -> Result<()> {
        // `at timestamp <n>` lo aplica `Graph` (execute_nql/execute_statement),
        // que materializa el grafo en ese instante y quita la cláusula antes
        // de llegar aquí (#298). Un `Executor` corre sobre un solo grafo, el
        // actual: con la cláusula puesta devolvería el presente sin aviso.
        if query.time_travel.is_some() {
            return Err(NopalError::SemanticError(
                "AT TIMESTAMP is applied by Graph::execute_nql / Graph::execute_statement; \
                 an Executor alone reads the current graph"
                    .to_string(),
            ));
        }
        check_known_functions(query_expressions(query))?;
        check_is_class(query)?;
        check_exists(query_expressions(query), query.filter.as_ref().map(|w| &w.condition), &query.from.patterns)?;
        check_result_schema(query)?;
        // Rule 1: HAVING normalmente requiere GROUP BY, EXCEPTO cuando sólo
        // referencia funciones algorítmicas (degree, pagerank, etc.) que son
        // per-node y no necesitan agrupación.
        if let Some(having) = query.having.as_ref()
            && query.group_by.is_none()
            && !having_only_uses_algorithms(&having.condition)
        {
            return Err(NopalError::SemanticError(
                "HAVING clause requires GROUP BY".to_string()
            ));
        }

        // Rule 2: HAVING puede usar:
        //  - funciones de agregación (count, sum, avg, min, max)
        //  - funciones algorítmicas (degree, pagerank, etc.) — per-node
        //  - columnas presentes en GROUP BY
        if let Some(having) = &query.having {
            let empty_group_by: Vec<Expression> = Vec::new();
            let group_by_exprs = query.group_by.as_ref()
                .map(|gb| &gb.expressions)
                .unwrap_or(&empty_group_by);

            self.validate_having_expression(
                &having.condition,
                group_by_exprs,
            )?;
        }

        // Rule 3: WHERE no permite agregaciones (count/sum/avg/etc.).
        // Sí permite funciones algorítmicas (degree, pagerank, etc.) que son
        // per-node — son perfectamente válidas como predicados de filtrado.
        if let Some(where_clause) = &query.filter {
            self.validate_no_aggregations_in_where(&where_clause.condition)?;
        }

        // Rule 3b: INIT/GATHER only supported on a single pattern with relationships
        if (!query.init.is_empty() || !query.gather.is_empty())
            && !self.query_is_single_pattern_with_relationships(query)
        {
            return Err(NopalError::SemanticError(
                "INIT/GATHER are only supported for a single pattern with at least one relationship in Path Queries F4-B".to_string()
            ));
        }

        // Rule 3c: path_eval only in FIND and WHERE in F4-B
        if let Some(order_by) = &query.order_by {
            for item in &order_by.items {
                if expr_contains_function_validator(&item.expression, &["path_eval"]) {
                    return Err(NopalError::SemanticError(
                        "path_eval(\"...\") is not supported in ORDER BY in Path Queries F4-B".to_string()
                    ));
                }
            }
        }

        if let Some(group_by) = &query.group_by {
            for expr in &group_by.expressions {
                if expr_contains_function_validator(expr, &["path_eval"]) {
                    return Err(NopalError::SemanticError(
                        "path_eval(\"...\") is not supported in GROUP BY in Path Queries F4-B".to_string()
                    ));
                }
            }
        }

        if let Some(having) = &query.having
            && expr_contains_function_validator(&having.condition, &["path_eval"])
        {
            return Err(NopalError::SemanticError(
                "path_eval(\"...\") is not supported in HAVING in Path Queries F4-B".to_string()
            ));
        }

        // Rule 4: If strict, ORDER BY columns must be in SELECT
        if self.strict
            && let Some(order_by) = &query.order_by {
                self.validate_order_by_in_select(order_by, &query.find)?;
        }

        // Rule 5: Path reducers not allowed in ORDER BY (F3 scope: FIND + WHERE only)
        if let Some(order_by) = &query.order_by {
            for item in &order_by.items {
                if expr_contains_path_reducer_validator(&item.expression) {
                    return Err(NopalError::SemanticError(
                        "Path reducers (path_sum, path_min, path_max, path_avg) are not supported in ORDER BY in Path Queries F3".to_string()
                    ));
                }
            }
        }

        // Rule 6: Path reducers not allowed in GROUP BY (F3 scope: FIND + WHERE only)
        if let Some(group_by) = &query.group_by {
            for expr in &group_by.expressions {
                if expr_contains_path_reducer_validator(expr) {
                    return Err(NopalError::SemanticError(
                        "Path reducers (path_sum, path_min, path_max, path_avg) are not supported in GROUP BY in Path Queries F3".to_string()
                    ));
                }
            }
        }

        // Rule 7: RETURN requires a single pattern with at least one relationship
        if query.return_expr.is_some()
            && !self.query_is_single_pattern_with_relationships(query)
        {
            return Err(NopalError::SemanticError(
                "RETURN requires a path pattern with at least one relationship in Path Queries F4-C".to_string()
            ));
        }

        // Rule 8: RETURN not allowed with ORDER BY, GROUP BY, or HAVING
        if query.return_expr.is_some() {
            if query.order_by.is_some() {
                return Err(NopalError::SemanticError(
                    "RETURN is not supported with ORDER BY in Path Queries F4-C".to_string()
                ));
            }
            if query.group_by.is_some() {
                return Err(NopalError::SemanticError(
                    "RETURN is not supported with GROUP BY in Path Queries F4-C".to_string()
                ));
            }
            if query.having.is_some() {
                return Err(NopalError::SemanticError(
                    "RETURN is not supported with HAVING in Path Queries F4-C".to_string()
                ));
            }
        }

        // Rule 9: path.result requires a RETURN clause
        let uses_path_result =
            projections_use_path_property(&query.find.projections, "result")
            || query.filter.as_ref().is_some_and(|f| expr_uses_path_property(&f.condition, "result"));
        if uses_path_result && query.return_expr.is_none() {
            return Err(NopalError::SemanticError(
                "path.result requires a RETURN clause in Path Queries F4-C".to_string()
            ));
        }

        // Rule 10: path.start, path.end, path.state not allowed in WHERE
        if let Some(filter) = &query.filter {
            for prop in ["start", "end", "state"] {
                if expr_uses_path_property(&filter.condition, prop) {
                    return Err(NopalError::SemanticError(format!(
                        "path.{} is not allowed in WHERE in Path Queries F4-C; use it in FIND",
                        prop
                    )));
                }
            }
        }

        // Rule 11: path.result not allowed in ORDER BY or GROUP BY
        if let Some(order_by) = &query.order_by {
            for item in &order_by.items {
                if expr_uses_path_property(&item.expression, "result") {
                    return Err(NopalError::SemanticError(
                        "path.result is not supported in ORDER BY in Path Queries F4-C".to_string()
                    ));
                }
            }
        }
        if let Some(group_by) = &query.group_by {
            for expr in &group_by.expressions {
                if expr_uses_path_property(expr, "result") {
                    return Err(NopalError::SemanticError(
                        "path.result is not supported in GROUP BY in Path Queries F4-C".to_string()
                    ));
                }
            }
        }

        // Rule 12: semantic path filters are only supported in WHERE over a single path-aware pattern
        let uses_semantic_path_filters_in_where = query
            .filter
            .as_ref()
            .is_some_and(|filter| expr_contains_function_validator(&filter.condition, PATH_SEMANTIC_FILTERS));
        if uses_semantic_path_filters_in_where
            && !self.query_is_single_pattern_with_relationships(query)
        {
            return Err(NopalError::SemanticError(
                "Semantic path filters are only supported for a single path pattern with at least one relationship in Path Queries F4-D.1".to_string()
            ));
        }

        for projection in &query.find.projections {
            if let Projection::Expression { expr, .. } = projection
                && expr_contains_function_validator(expr, PATH_SEMANTIC_FILTERS)
            {
                return Err(NopalError::SemanticError(
                    "Semantic path filters are only supported in WHERE in Path Queries F4-D.1".to_string()
                ));
            }
        }

        if let Some(order_by) = &query.order_by {
            for item in &order_by.items {
                if expr_contains_function_validator(&item.expression, PATH_SEMANTIC_FILTERS) {
                    return Err(NopalError::SemanticError(
                        "Semantic path filters are not supported in ORDER BY in Path Queries F4-D.1".to_string()
                    ));
                }
            }
        }

        if let Some(group_by) = &query.group_by {
            for expr in &group_by.expressions {
                if expr_contains_function_validator(expr, PATH_SEMANTIC_FILTERS) {
                    return Err(NopalError::SemanticError(
                        "Semantic path filters are not supported in GROUP BY in Path Queries F4-D.1".to_string()
                    ));
                }
            }
        }

        if let Some(having) = &query.having
            && expr_contains_function_validator(&having.condition, PATH_SEMANTIC_FILTERS)
        {
            return Err(NopalError::SemanticError(
                "Semantic path filters are not supported in HAVING in Path Queries F4-D.1".to_string()
            ));
        }

        self.validate_score_usage(query)?;
        #[cfg(feature = "algorithms")]
        crate::query::nql::executor::aggregations::leiden_config_of_query(query)?;
        #[cfg(feature = "algorithms")]
        crate::query::nql::executor::aggregations::structural_holes_config_of_query(query)?;

        for projection in &query.find.projections {
            if let Projection::Expression { expr, .. } = projection {
                self.validate_pattern_embedding_usage(expr, EmbeddingExprContext::Find, query)?;
                self.validate_path_embedding_usage(expr, EmbeddingExprContext::Find, query)?;
                self.validate_vector_search_usage(expr, query)?;
            }
        }
        if let Some(filter) = &query.filter {
            self.validate_pattern_embedding_usage(&filter.condition, EmbeddingExprContext::Where, query)?;
            self.validate_path_embedding_usage(&filter.condition, EmbeddingExprContext::Where, query)?;
            self.validate_vector_search_usage(&filter.condition, query)?;
            validate_search_is_root_conjunct(&filter.condition)?;
        }
        validate_in_community(query)?;
        if let Some(order_by) = &query.order_by {
            for item in &order_by.items {
                self.validate_pattern_embedding_usage(&item.expression, EmbeddingExprContext::OrderBy, query)?;
                self.validate_path_embedding_usage(&item.expression, EmbeddingExprContext::OrderBy, query)?;
                self.validate_vector_search_usage(&item.expression, query)?;
            }
        }
        if let Some(group_by) = &query.group_by {
            for expr in &group_by.expressions {
                self.validate_pattern_embedding_usage(expr, EmbeddingExprContext::GroupBy, query)?;
                self.validate_path_embedding_usage(expr, EmbeddingExprContext::GroupBy, query)?;
            }
        }
        if let Some(having) = &query.having {
            self.validate_pattern_embedding_usage(&having.condition, EmbeddingExprContext::Having, query)?;
            self.validate_path_embedding_usage(&having.condition, EmbeddingExprContext::Having, query)?;
        }

        // Al final: las reglas de arriba dan errores más específicos para
        // ciertas condiciones sueltas (p. ej. `where path.state`).
        if let Some(where_clause) = &query.filter {
            check_condition(&where_clause.condition, "WHERE")?;
        }
        if let Some(having) = &query.having {
            check_condition(&having.condition, "HAVING")?;
        }

        Ok(())
    }

    /// `score(var)` (#174c) y `rank(var)`, `text_score(var)`,
    /// `vector_score(var)` (#228): lo que la búsqueda vectorial del WHERE
    /// sabe del nodo de `var`. Solo tienen sentido como columna del FIND y
    /// con un `similar_to`/`hybrid` sobre esa misma variable; en cualquier
    /// otro sitio no habría score que leer, y en vez de una columna `null`
    /// en silencio es un error con nombre. En ORDER BY no hace falta: las
    /// filas ya salen mejor-primero.
    fn validate_score_usage(&self, query: &Query) -> Result<()> {
        const SCORE_FNS: [&str; 4] = ["score", "rank", "text_score", "vector_score"];
        let score_fn = |e: &Expression| match e {
            Expression::FunctionCall { name, .. } => SCORE_FNS.iter().find(|f| name.eq_ignore_ascii_case(f)).copied(),
            _ => None,
        };
        let elsewhere = query.filter.as_ref().is_some_and(|f| expr_contains_function_validator(&f.condition, &SCORE_FNS))
            || query.order_by.as_ref().is_some_and(|o| o.items.iter().any(|i| expr_contains_function_validator(&i.expression, &SCORE_FNS)))
            || query.group_by.as_ref().is_some_and(|g| g.expressions.iter().any(|e| expr_contains_function_validator(e, &SCORE_FNS)))
            || query.having.as_ref().is_some_and(|h| expr_contains_function_validator(&h.condition, &SCORE_FNS));
        if elsewhere {
            return Err(NopalError::SemanticError(
                "score(var) / rank(var) / text_score(var) / vector_score(var) is only supported as a FIND column; rows already come best first, so ORDER BY is not needed".to_string(),
            ));
        }
        let mut searched: Vec<String> = Vec::new();
        if let Some(filter) = &query.filter {
            collect_vector_search_vars(&filter.condition, &mut searched);
        }
        for projection in &query.find.projections {
            let Projection::Expression { expr, .. } = projection else { continue };
            if !expr_contains_function_validator(expr, &SCORE_FNS) {
                continue;
            }
            let (Expression::FunctionCall { args, .. }, Some(fname)) = (expr, score_fn(expr)) else {
                return Err(NopalError::SemanticError(
                    "score(var) (and rank/text_score/vector_score) must be a column of its own, not part of another expression".to_string(),
                ));
            };
            let var = match args.as_slice() {
                [Expression::Property { variable, property }] if property.is_empty() => variable,
                _ => {
                    return Err(NopalError::SemanticError(format!(
                        "{fname} takes exactly one argument: the variable searched by similar_to/hybrid (e.g. {fname}(c))"
                    )))
                }
            };
            if !searched.iter().any(|v| v == var) {
                return Err(NopalError::SemanticError(format!(
                    "{fname}({var}) needs similar_to({var}, …) or hybrid({var}, …) in the WHERE: that search is where the score comes from"
                )));
            }
            if query.find.projections.iter().any(|p| matches!(p, Projection::Expression { expr, .. } if expr.is_aggregation())) {
                return Err(NopalError::SemanticError(format!(
                    "{fname}(var) cannot be combined with aggregations in the same FIND"
                )));
            }
        }
        Ok(())
    }

    /// Validate HAVING expression
    ///
    /// HAVING can reference:
    /// 1. Aggregation functions (count, sum, avg, min, max)
    /// 2. Algorithm functions (degree, pagerank, betweenness, community, etc.)
    /// 3. Columns in GROUP BY
    fn validate_having_expression(
        &self,
        expr: &Expression,
        group_by_exprs: &[Expression],
    ) -> Result<()> {
        match expr {
            Expression::FunctionCall { name, args } => {
                // Aceptamos agregaciones y funciones algorítmicas.
                // Las algorítmicas son per-node y no requieren que sus
                // argumentos estén en GROUP BY (la pre-computación corre
                // sobre todo el grafo).
                let is_agg  = is_aggregation_function(name);
                let is_algo = is_algorithm_function(name);
                if !is_agg && !is_algo {
                    return Err(NopalError::SemanticError(format!(
                        "HAVING can only use aggregation or algorithm functions, got: {}",
                        name
                    )));
                }

                // Para funciones algorítmicas, los argumentos son típicamente
                // referencias a nodos (variable-only, e.g. `degree(e)`); no
                // las validamos contra GROUP BY. Los de una agregación
                // tampoco: `avg(r.w)` agrega `r.w`, no la agrupa (hasta 0.9.3
                // `having avg(r.w) > 0.5` pedía `r.w` en el GROUP BY, #294).
                if !is_algo && !is_agg {
                    for arg in args {
                        self.validate_having_expression(arg, group_by_exprs)?;
                    }
                }
            }
            Expression::Property { variable, property } => {
                // Variable-only (e.g. `degree(e)` parsed as Property{e, ""})
                // se permite — referencia al nodo, no a una columna.
                if property.is_empty() {
                    return Ok(());
                }
                // Otherwise must be in GROUP BY
                let prop_expr = Expression::property_access(variable, property);
                if !group_by_exprs.contains(&prop_expr) {
                    return Err(NopalError::SemanticError(format!(
                        "Column {}.{} must appear in GROUP BY to use in HAVING",
                        variable, property
                    )));
                }
            }
            Expression::BinaryOp { left, right, .. } => {
                self.validate_having_expression(left, group_by_exprs)?;
                self.validate_having_expression(right, group_by_exprs)?;
            }
            Expression::UnaryOp { expr, .. } => {
                self.validate_having_expression(expr, group_by_exprs)?;
            }
            Expression::NamedArg { name, .. } => {
                return Err(NopalError::SemanticError(format!(
                    "named argument `{name}` is only valid inside similar_to(...), hybrid(...), leiden(...), constraint(...) or effective_size(...)"
                )));
            }
            Expression::Exists(e) => {
                return Err(NopalError::SemanticError(format!(
                    "exists({}) goes in `where`, not in `having`",
                    e.pattern
                )));
            }
            Expression::Literal(_) | Expression::Wildcard => {
                // Literals and wildcards are OK
            }
        }

        Ok(())
    }

    /// Validate that WHERE doesn't use aggregations
    fn validate_no_aggregations_in_where(&self, expr: &Expression) -> Result<()> {
        if expr.is_aggregation() {
            return Err(NopalError::SemanticError(
                "Aggregation functions not allowed in WHERE clause. Use HAVING instead.".to_string()
            ));
        }

        // Recursively check nested expressions
        match expr {
            Expression::BinaryOp { left, right, .. } => {
                self.validate_no_aggregations_in_where(left)?;
                self.validate_no_aggregations_in_where(right)?;
            }
            Expression::UnaryOp { expr, .. } => {
                self.validate_no_aggregations_in_where(expr)?;
            }
            Expression::FunctionCall { args, .. } => {
                for arg in args {
                    self.validate_no_aggregations_in_where(arg)?;
                }
            }
            _ => {}
        }

        Ok(())
    }

    fn query_is_single_pattern_with_relationships(&self, query: &Query) -> bool {
        query.from.patterns.len() == 1
            && query.from.patterns[0]
                .elements
                .iter()
                .any(|e| matches!(e, PatternElement::Relationship(_)))
    }

    /// `similar_to(...)` y `hybrid(...)`: los dos únicos sitios donde un
    /// argumento con nombre es legal, y las dos únicas funciones que fijan los
    /// candidatos de la consulta desde el índice vectorial.
    ///
    /// Hasta 0.5.19 `hybrid` no se validaba, y hasta 0.6.9 `similar_to`
    /// tampoco: una aridad incorrecta hacía que el executor no precomputara
    /// nada y el predicado pasara como `true`, devolviendo TODOS los nodos en
    /// silencio. Ahora es un error con nombre. Lo mismo para la forma de la
    /// consulta (`validate_vector_search_placement`): el executor solo sabe
    /// sembrar un nodo suelto o un patrón de un salto desde la variable
    /// buscada; cualquier otra forma se rechaza en vez de ignorarse.
    ///
    /// Formas aceptadas:
    ///
    /// - `similar_to(var, "ref_name"[, "model"][, k = N][, overfetch = N][, ef_search = N])`
    /// - `similar_to(var, vector = [...], model = "…"[, k = N][, overfetch = N][, ef_search = N])`
    /// - `hybrid(var, "text", "ref_name", "model"[, opciones…])`
    /// - `hybrid(var, text = "…" y/o vector = [...] + model = "…"[, k = N][, opciones…])`
    fn validate_vector_search_usage(&self, expr: &Expression, query: &Query) -> Result<()> {
        match expr {
            Expression::FunctionCall { name, args }
                if name.eq_ignore_ascii_case("similar_to") || name.eq_ignore_ascii_case("hybrid") =>
            {
                let is_hybrid = name.eq_ignore_ascii_case("hybrid");
                let fname = if is_hybrid { "hybrid" } else { "similar_to" };
                let (positional, named): (Vec<&Expression>, Vec<&Expression>) =
                    args.iter().partition(|a| !matches!(a, Expression::NamedArg { .. }));
                let Some(Expression::Property { variable, .. }) = positional.first() else {
                    return Err(NopalError::SemanticError(format!(
                        "{fname}: the first argument must be the pattern variable (e.g. `n`)"
                    )));
                };
                // Forma clásica (nodo de referencia por `name`) o nombrada (solo la variable).
                let has_ref = match (is_hybrid, positional.len()) {
                    (_, 1) => false,
                    (true, 4) | (false, 2) | (false, 3) => {
                        let what: &[&str] = if is_hybrid { &["text", "ref_name", "model"] } else { &["ref_name", "model"] };
                        for (i, arg) in positional.iter().enumerate().skip(1) {
                            if !matches!(arg, Expression::Literal(PropertyValue::String(_))) {
                                return Err(NopalError::SemanticError(format!(
                                    "{fname}: argument {} ({}) must be a string literal",
                                    i + 1,
                                    what[i - 1]
                                )));
                            }
                        }
                        true
                    }
                    (true, n) => {
                        return Err(NopalError::SemanticError(format!(
                            "hybrid(var, \"text\", \"ref_name\", \"model\") requires exactly 4 positional arguments, got {n} \
                             (or the named form: hybrid(var, text = \"…\", vector = [...], model = \"…\"))"
                        )));
                    }
                    (false, n) => {
                        return Err(NopalError::SemanticError(format!(
                            "similar_to(var, \"ref_name\"[, \"model\"]) takes 2 or 3 positional arguments, got {n} \
                             (or the named form: similar_to(var, vector = [...], model = \"…\"))"
                        )));
                    }
                };
                let valid_options = if is_hybrid {
                    "text, vector, model, k, rrf_k, ef_search, overfetch, text_index"
                } else {
                    "vector, model, k, overfetch, ef_search"
                };
                let (mut has_text, mut has_vector, mut has_model) = (false, false, false);
                for arg in named {
                    let Expression::NamedArg { name, value } = arg else { unreachable!() };
                    let ok = match (name.as_str(), value.as_ref()) {
                        ("vector", Expression::Literal(v)) => {
                            has_vector = true;
                            v.as_f32_vec().is_some()
                        }
                        ("model", Expression::Literal(PropertyValue::String(s))) => {
                            has_model = true;
                            !s.is_empty()
                        }
                        ("k", Expression::Literal(PropertyValue::Int(v))) => *v >= 1,
                        ("text", Expression::Literal(PropertyValue::String(s))) if is_hybrid => {
                            has_text = true;
                            !s.is_empty()
                        }
                        ("rrf_k", Expression::Literal(PropertyValue::Int(v))) if is_hybrid => *v > 0,
                        ("rrf_k", Expression::Literal(PropertyValue::Float(v))) if is_hybrid => *v > 0.0,
                        ("ef_search" | "overfetch", Expression::Literal(PropertyValue::Int(v))) => *v >= 1,
                        ("text_index", Expression::Literal(PropertyValue::String(s))) if is_hybrid => !s.is_empty(),
                        ("vector" | "model" | "k" | "ef_search" | "overfetch", _) => false,
                        ("text" | "rrf_k" | "text_index", _) if is_hybrid => false,
                        (other, _) => {
                            return Err(NopalError::SemanticError(format!(
                                "{fname}: unknown option `{other}`; valid options are {valid_options}"
                            )));
                        }
                    };
                    if !ok {
                        return Err(NopalError::SemanticError(format!(
                            "{fname}: option `{name}` has an invalid value (vector: non-empty list of numbers; \
                             model, text, text_index: non-empty string; k, ef_search, overfetch: integer >= 1; rrf_k: number > 0)"
                        )));
                    }
                }
                if has_ref && (has_vector || has_model || has_text) {
                    return Err(NopalError::SemanticError(format!(
                        "{fname}: give either the reference node name (positional form) or `vector = [...]` / `model = …`{} (named form), not both",
                        if is_hybrid { " / `text = …`" } else { "" }
                    )));
                }
                if !has_ref {
                    if has_vector && !has_model {
                        return Err(NopalError::SemanticError(format!(
                            "{fname}: `vector = [...]` needs `model = \"…\"` (the embedding model whose index is searched)"
                        )));
                    }
                    if !has_vector && has_model {
                        return Err(NopalError::SemanticError(format!(
                            "{fname}: `model = …` needs `vector = [...]`"
                        )));
                    }
                    if !has_vector && !has_text {
                        return Err(NopalError::SemanticError(if is_hybrid {
                            "hybrid: the named form needs `text = \"…\"` and/or `vector = [...]` with `model = \"…\"`".to_string()
                        } else {
                            "similar_to: give a reference node name or `vector = [...]` with `model = \"…\"`".to_string()
                        }));
                    }
                }
                self.validate_vector_search_placement(fname, variable, query)
            }
            Expression::FunctionCall { name, args } => {
                // leiden(n, labels = [...], edge_types = [...], weight = "w",
                // gamma = 0.1) (#190): sus opciones las valida el mismo código
                // que las aplica.
                if name.eq_ignore_ascii_case("leiden") {
                    #[cfg(feature = "algorithms")]
                    crate::query::nql::executor::aggregations::leiden_config_from_args(args)?;
                    return Ok(());
                }
                // constraint(n, labels = [...], edge_types = [...], weight = "w"),
                // y lo mismo effective_size: las valida el código que las aplica.
                if name.eq_ignore_ascii_case("constraint") || name.eq_ignore_ascii_case("effective_size") {
                    #[cfg(feature = "algorithms")]
                    crate::query::nql::executor::aggregations::structural_holes_config_from_args(name, args)?;
                    return Ok(());
                }
                // Su forma y su lugar los valida `validate_in_community`.
                if name.eq_ignore_ascii_case("in_community") {
                    return Ok(());
                }
                // path(a, b, edge_types = [...], direction = "both",
                // max_depth = 4) (#416): las valida el código que las aplica.
                if expr.is_path_call() {
                    return crate::query::nql::executor::validate_path_call(name, args);
                }
                if let Some(Expression::NamedArg { name: arg, .. }) =
                    args.iter().find(|a| matches!(a, Expression::NamedArg { .. }))
                {
                    return Err(NopalError::SemanticError(format!(
                        "named argument `{arg}` is not accepted by {name}(...): only similar_to(...), hybrid(...), leiden(...), constraint(...), effective_size(...), path(...) and shortestPath(a, b, ...) take named options"
                    )));
                }
                for a in args {
                    self.validate_vector_search_usage(a, query)?;
                }
                Ok(())
            }
            Expression::BinaryOp { left, right, .. } => {
                self.validate_vector_search_usage(left, query)?;
                self.validate_vector_search_usage(right, query)
            }
            Expression::UnaryOp { expr, .. } => self.validate_vector_search_usage(expr, query),
            _ => Ok(()),
        }
    }

    /// Dónde puede vivir una búsqueda vectorial: un patrón de un solo nodo, o
    /// UN patrón lineal de uno o dos saltos `(a)-[:T1]->(b)[-[:T2]->(c)]` sin
    /// cuantificadores cuya variable origen es la buscada (el executor
    /// siembra el pipeline con los candidatos; "buscar y expandir en una
    /// consulta", 0.6.9; dos saltos desde 0.6.19, #231). Todo lo demás —
    /// varios patrones, cadenas más largas, la variable destino — se rechaza
    /// con nombre: antes de 0.6.9 esas consultas devolvían todo el grafo en
    /// silencio porque el predicado pasaba como `true`.
    fn validate_vector_search_placement(&self, fname: &str, variable: &str, query: &Query) -> Result<()> {
        let Some(pattern) = query.from.patterns.first() else { return Ok(()) };
        // Con varios patrones (#384), la búsqueda siembra el primero y los
        // demás fijan el universo: la variable buscada abre el primero.
        if query.from.patterns.len() > 1 {
            let first_var = match pattern.elements.first() {
                Some(PatternElement::Node(n)) => n.variable.as_deref(),
                _ => None,
            };
            if first_var != Some(variable) {
                return Err(NopalError::SemanticError(format!(
                    "{fname}: with several patterns in FROM, `{variable}` must be the first node of the first pattern (the search seeds it; the other patterns define where it searches)"
                )));
            }
        }
        if !pattern.elements.iter().any(|e| matches!(e, PatternElement::Relationship(_))) {
            return Ok(());
        }
        if pattern.elements.len() != 3 && pattern.elements.len() != 5 {
            return Err(NopalError::SemanticError(format!(
                "{fname}: only one or two hops `(a)-[:T1]->(b)-[:T2]->(c)` can be expanded from the search; longer chains are not supported yet"
            )));
        }
        if pattern
            .elements
            .iter()
            .any(|e| matches!(e, PatternElement::Relationship(r) if r.quantifier.is_some()))
        {
            return Err(NopalError::SemanticError(format!(
                "{fname}: relationship quantifiers are not supported together with the search"
            )));
        }
        let source_var = match &pattern.elements[0] {
            PatternElement::Node(n) => n.variable.as_deref(),
            _ => None,
        };
        if source_var != Some(variable) {
            return Err(NopalError::SemanticError(format!(
                "{fname}: `{variable}` must be the first node of the pattern (write the pattern starting from the searched variable)"
            )));
        }
        Ok(())
    }

    fn validate_pattern_embedding_usage(
        &self,
        expr: &Expression,
        context: EmbeddingExprContext,
        query: &Query,
    ) -> Result<()> {
        match expr {
            Expression::FunctionCall { name, args } => {
                match name.to_lowercase().as_str() {
                    "pattern_has_embeddings" => {
                        if !self.query_is_single_pattern_with_relationships(query) {
                            return Err(NopalError::SemanticError(
                                "Pattern embedding functions are only supported for a single path pattern with at least one relationship in PatternEmbedding E-3".to_string()
                            ));
                        }
                        match context {
                            EmbeddingExprContext::Find | EmbeddingExprContext::Where => {}
                            EmbeddingExprContext::OrderBy => {
                                return Err(NopalError::SemanticError(
                                    "pattern_has_embeddings(node_model, edge_model) is not supported in ORDER BY in PatternEmbedding E-3".to_string()
                                ));
                            }
                            EmbeddingExprContext::GroupBy => {
                                return Err(NopalError::SemanticError(
                                    "pattern_has_embeddings(node_model, edge_model) is not supported in GROUP BY in PatternEmbedding E-3".to_string()
                                ));
                            }
                            EmbeddingExprContext::Having => {
                                return Err(NopalError::SemanticError(
                                    "pattern_has_embeddings(node_model, edge_model) is not supported in HAVING in PatternEmbedding E-3".to_string()
                                ));
                            }
                        }

                        if args.len() == 1 {
                            return Err(NopalError::SemanticError(
                                "pattern_has_embeddings(\"model\") was replaced in PatternEmbedding E-3; use pattern_has_embeddings(node_model, edge_model)".to_string()
                            ));
                        }
                        if args.len() != 2
                            || !args.iter().all(|arg| matches!(arg, Expression::Literal(PropertyValue::String(_))))
                        {
                            return Err(NopalError::SemanticError(
                                "pattern_has_embeddings(node_model, edge_model) requires exactly 2 string literal model names in PatternEmbedding E-3".to_string()
                            ));
                        }
                    }
                    "pattern_embedding" => {
                        if !self.query_is_single_pattern_with_relationships(query) {
                            return Err(NopalError::SemanticError(
                                "Pattern embedding functions are only supported for a single path pattern with at least one relationship in PatternEmbedding E-3".to_string()
                            ));
                        }
                        match context {
                            EmbeddingExprContext::Find => {}
                            EmbeddingExprContext::Where => {
                                return Err(NopalError::SemanticError(
                                    "pattern_embedding(node_model, edge_model) is only supported in FIND in PatternEmbedding E-3".to_string()
                                ));
                            }
                            EmbeddingExprContext::OrderBy => {
                                return Err(NopalError::SemanticError(
                                    "pattern_embedding(node_model, edge_model) is not supported in ORDER BY in PatternEmbedding E-3".to_string()
                                ));
                            }
                            EmbeddingExprContext::GroupBy => {
                                return Err(NopalError::SemanticError(
                                    "pattern_embedding(node_model, edge_model) is not supported in GROUP BY in PatternEmbedding E-3".to_string()
                                ));
                            }
                            EmbeddingExprContext::Having => {
                                return Err(NopalError::SemanticError(
                                    "pattern_embedding(node_model, edge_model) is not supported in HAVING in PatternEmbedding E-3".to_string()
                                ));
                            }
                        }

                        if args.len() != 2
                            || !args.iter().all(|arg| matches!(arg, Expression::Literal(PropertyValue::String(_))))
                        {
                            return Err(NopalError::SemanticError(
                                "pattern_embedding(node_model, edge_model) requires exactly 2 string literal model names in PatternEmbedding E-3".to_string()
                            ));
                        }
                    }
                    "pattern_embedding_similarity" => {
                        return Err(NopalError::SemanticError(
                            "pattern_embedding_similarity(...) is no longer the official PatternEmbedding surface in E-3; use pattern_embedding(node_model, edge_model)".to_string()
                        ));
                    }
                    _ => {}
                }

                for arg in args {
                    self.validate_pattern_embedding_usage(arg, context, query)?;
                }
            }
            Expression::BinaryOp { left, right, .. } => {
                self.validate_pattern_embedding_usage(left, context, query)?;
                self.validate_pattern_embedding_usage(right, context, query)?;
            }
            Expression::UnaryOp { expr, .. } => {
                self.validate_pattern_embedding_usage(expr, context, query)?;
            }
            _ => {}
        }

        Ok(())
    }

    fn validate_path_embedding_usage(
        &self,
        expr: &Expression,
        context: EmbeddingExprContext,
        query: &Query,
    ) -> Result<()> {
        match expr {
            Expression::FunctionCall { name, args } => {
                match name.to_lowercase().as_str() {
                    "path_has_embeddings" => {
                        if !self.query_is_single_pattern_with_relationships(query) {
                            return Err(NopalError::SemanticError(
                                "Path embedding functions are only supported for a single path pattern with at least one relationship in PathEmbedding E-7".to_string()
                            ));
                        }
                        match context {
                            EmbeddingExprContext::Find | EmbeddingExprContext::Where => {}
                            EmbeddingExprContext::OrderBy => {
                                return Err(NopalError::SemanticError(
                                    "path_has_embeddings(node_model, edge_model) is not supported in ORDER BY in PathEmbedding E-7".to_string()
                                ));
                            }
                            EmbeddingExprContext::GroupBy => {
                                return Err(NopalError::SemanticError(
                                    "path_has_embeddings(node_model, edge_model) is not supported in GROUP BY in PathEmbedding E-7".to_string()
                                ));
                            }
                            EmbeddingExprContext::Having => {
                                return Err(NopalError::SemanticError(
                                    "path_has_embeddings(node_model, edge_model) is not supported in HAVING in PathEmbedding E-7".to_string()
                                ));
                            }
                        }

                        if args.len() == 1 {
                            return Err(NopalError::SemanticError(
                                "path_has_embeddings(\"model\") was replaced in PathEmbedding E-7; use path_has_embeddings(node_model, edge_model)".to_string()
                            ));
                        }
                        if args.len() != 2
                            || !args.iter().all(|arg| matches!(arg, Expression::Literal(PropertyValue::String(_))))
                        {
                            return Err(NopalError::SemanticError(
                                "path_has_embeddings(node_model, edge_model) requires exactly 2 string literal model names in PathEmbedding E-7".to_string()
                            ));
                        }
                    }
                    "path_embedding" => {
                        if !self.query_is_single_pattern_with_relationships(query) {
                            return Err(NopalError::SemanticError(
                                "Path embedding functions are only supported for a single path pattern with at least one relationship in PathEmbedding E-7".to_string()
                            ));
                        }
                        match context {
                            EmbeddingExprContext::Find => {}
                            EmbeddingExprContext::Where => {
                                return Err(NopalError::SemanticError(
                                    "path_embedding(node_model, edge_model) is only supported in FIND in PathEmbedding E-7".to_string()
                                ));
                            }
                            EmbeddingExprContext::OrderBy => {
                                return Err(NopalError::SemanticError(
                                    "path_embedding(node_model, edge_model) is not supported in ORDER BY in PathEmbedding E-7".to_string()
                                ));
                            }
                            EmbeddingExprContext::GroupBy => {
                                return Err(NopalError::SemanticError(
                                    "path_embedding(node_model, edge_model) is not supported in GROUP BY in PathEmbedding E-7".to_string()
                                ));
                            }
                            EmbeddingExprContext::Having => {
                                return Err(NopalError::SemanticError(
                                    "path_embedding(node_model, edge_model) is not supported in HAVING in PathEmbedding E-7".to_string()
                                ));
                            }
                        }

                        if args.len() != 2
                            || !args.iter().all(|arg| matches!(arg, Expression::Literal(PropertyValue::String(_))))
                        {
                            return Err(NopalError::SemanticError(
                                "path_embedding(node_model, edge_model) requires exactly 2 string literal model names in PathEmbedding E-7".to_string()
                            ));
                        }
                    }
                    "path_embedding_similarity" => {
                        // E-8: path_embedding_similarity(ref_name, node_model, edge_model)
                        if args.len() != 3 {
                            return Err(NopalError::SemanticError(format!(
                                "path_embedding_similarity requires exactly 3 arguments: \
                                 path_embedding_similarity(ref_name, node_model, edge_model), got {}. \
                                 The old 1- or 2-argument form is no longer valid — see PathSimilarity E-8.",
                                args.len()
                            )));
                        }
                        if !self.query_is_single_pattern_with_relationships(query) {
                            return Err(NopalError::SemanticError(
                                "path_embedding_similarity requires a single linear path-aware pattern with at least one relationship (PathSimilarity E-8)".to_string()
                            ));
                        }
                        match context {
                            EmbeddingExprContext::Find | EmbeddingExprContext::Where => {}
                            EmbeddingExprContext::OrderBy => {
                                return Err(NopalError::SemanticError(
                                    "path_embedding_similarity cannot be used directly in ORDER BY in PathSimilarity E-8; \
                                     project it with an alias in FIND and ORDER BY the alias".to_string()
                                ));
                            }
                            EmbeddingExprContext::GroupBy => {
                                return Err(NopalError::SemanticError(
                                    "path_embedding_similarity cannot be used in GROUP BY in PathSimilarity E-8".to_string()
                                ));
                            }
                            EmbeddingExprContext::Having => {
                                return Err(NopalError::SemanticError(
                                    "path_embedding_similarity cannot be used in HAVING in PathSimilarity E-8".to_string()
                                ));
                            }
                        }
                    }
                    "path_knn_references" => {
                        // E-9/E-10: path_knn_references(node_model, edge_model, k, min_score)
                        if args.len() != 4 {
                            return Err(NopalError::SemanticError(format!(
                                "path_knn_references requires exactly 4 arguments: \
                                 path_knn_references(node_model, edge_model, k, min_score), got {} (PathKNN E-9/E-10)",
                                args.len()
                            )));
                        }
                        if !self.query_is_single_pattern_with_relationships(query) {
                            return Err(NopalError::SemanticError(
                                "path_knn_references requires a single linear path-aware pattern \
                                 with at least one relationship (PathKNN E-9/E-10)".to_string()
                            ));
                        }
                        match context {
                            EmbeddingExprContext::Find => {}
                            EmbeddingExprContext::Where => {
                                return Err(NopalError::SemanticError(
                                    "path_knn_references returns a List and cannot be used in WHERE; \
                                     project it with an alias in FIND (PathKNN E-9)".to_string()
                                ));
                            }
                            EmbeddingExprContext::OrderBy => {
                                return Err(NopalError::SemanticError(
                                    "path_knn_references cannot be used directly in ORDER BY; \
                                     project it with an alias in FIND".to_string()
                                ));
                            }
                            EmbeddingExprContext::GroupBy => {
                                return Err(NopalError::SemanticError(
                                    "path_knn_references cannot be used in GROUP BY".to_string()
                                ));
                            }
                            EmbeddingExprContext::Having => {
                                return Err(NopalError::SemanticError(
                                    "path_knn_references cannot be used in HAVING".to_string()
                                ));
                            }
                        }
                    }
                    "path_anomaly_score" => {
                        // E-10: path_anomaly_score(node_model, edge_model)
                        if args.len() != 2 {
                            return Err(NopalError::SemanticError(format!(
                                "path_anomaly_score requires exactly 2 arguments: \
                                 path_anomaly_score(node_model, edge_model), got {} (PathAnomaly E-10)",
                                args.len()
                            )));
                        }
                        if !self.query_is_single_pattern_with_relationships(query) {
                            return Err(NopalError::SemanticError(
                                "path_anomaly_score requires a single linear path-aware pattern \
                                 with at least one relationship (PathAnomaly E-10)".to_string()
                            ));
                        }
                        match context {
                            EmbeddingExprContext::Find | EmbeddingExprContext::Where => {}
                            EmbeddingExprContext::OrderBy => {
                                return Err(NopalError::SemanticError(
                                    "path_anomaly_score cannot be used directly in ORDER BY in PathAnomaly E-10; \
                                     project it with an alias in FIND".to_string()
                                ));
                            }
                            EmbeddingExprContext::GroupBy => {
                                return Err(NopalError::SemanticError(
                                    "path_anomaly_score cannot be used in GROUP BY in PathAnomaly E-10".to_string()
                                ));
                            }
                            EmbeddingExprContext::Having => {
                                return Err(NopalError::SemanticError(
                                    "path_anomaly_score cannot be used in HAVING in PathAnomaly E-10".to_string()
                                ));
                            }
                        }
                    }
                    _ => {}
                }

                for arg in args {
                    self.validate_path_embedding_usage(arg, context, query)?;
                }
            }
            Expression::BinaryOp { left, right, .. } => {
                self.validate_path_embedding_usage(left, context, query)?;
                self.validate_path_embedding_usage(right, context, query)?;
            }
            Expression::UnaryOp { expr, .. } => {
                self.validate_path_embedding_usage(expr, context, query)?;
            }
            _ => {}
        }

        Ok(())
    }

    /// Validate ORDER BY columns are in SELECT (strict mode). Not enforced:
    /// it needs `Expression: Eq + Hash` to compare the ORDER BY items with the
    /// projections, so strict mode adds no check here yet.
    fn validate_order_by_in_select(
        &self,
        _order_by: &OrderByClause,
        _find: &FindClause,
    ) -> Result<()> {
        Ok(())
    }

    /// Check for query warnings
    fn check_query_warnings(&self, query: &Query) -> Vec<ValidationWarning> {
        let mut warnings = Vec::new();

        // Warn if GROUP BY without aggregations in SELECT
        if query.group_by.is_some() {
            let has_aggregations = query.find.projections.iter().any(|proj| {
                match proj {
                    Projection::Expression { expr, .. } => expr.is_aggregation(),
                    _ => false,
                }
            });

            if !has_aggregations {
                warnings.push(ValidationWarning {
                    level: WarningLevel::Info,
                    message: "GROUP BY without aggregations in SELECT - consider if this is intended".to_string(),
                });
            }
        }

        warnings
    }
}

// ═══════════════════════════════════════════════════════════════
// UPDATE VALIDATION
// ═══════════════════════════════════════════════════════════════

impl SemanticValidator {
    /// Validate UPDATE statement
    fn validate_update(&self, update: &UpdateStmt) -> Result<()> {
        check_known_functions(update.filter.iter().map(|w| &w.condition))?;
        check_update_values(update)?;
        // Rule 1: Must have at least one assignment
        if update.assignments.is_empty() {
            return Err(NopalError::SemanticError(
                "UPDATE requires at least one SET assignment".to_string()
            ));
        }

        // Rule 2: Variables in assignments must be in pattern
        let pattern_vars: HashSet<_> = update.pattern.variables()
            .into_iter()
            .collect();

        for assignment in &update.assignments {
            if !pattern_vars.contains(&assignment.variable) {
                return Err(NopalError::SemanticError(format!(
                    "Variable '{}' in SET not found in pattern",
                    assignment.variable
                )));
            }
        }

        Ok(())
    }

    /// Check UPDATE warnings
    fn check_update_warnings(&self, update: &UpdateStmt) -> Vec<ValidationWarning> {
        let mut warnings = Vec::new();

        // Warn if no WHERE and no LIMIT
        if update.filter.is_none() && update.limit.is_none() {
            warnings.push(ValidationWarning {
                level: WarningLevel::Critical,
                message: "UPDATE without WHERE will modify ALL matching nodes".to_string(),
            });
        }

        warnings
    }
}

// ═══════════════════════════════════════════════════════════════
// DELETE VALIDATION
// ═══════════════════════════════════════════════════════════════

impl SemanticValidator {
    /// Check DELETE warnings
    fn check_delete_warnings(&self, delete: &DeleteStmt) -> Vec<ValidationWarning> {
        let mut warnings = Vec::new();

        // Warn based on danger level
        match delete.danger_level() {
            DangerLevel::High => {
                warnings.push(ValidationWarning {
                    level: WarningLevel::Critical,
                    message: "DELETE without WHERE will delete ALL matching nodes".to_string(),
                });
            }
            DangerLevel::Medium => {
                warnings.push(ValidationWarning {
                    level: WarningLevel::Warning,
                    message: "DELETE without WHERE but with LIMIT - still dangerous".to_string(),
                });
            }
            DangerLevel::Low => {
                // No warning
            }
        }

        warnings
    }
}

// ═══════════════════════════════════════════════════════════════
// CREATE VALIDATION
// ═══════════════════════════════════════════════════════════════

impl SemanticValidator {
    /// Validate CREATE statement
    fn validate_add(&self, create: &AddStmt) -> Result<()> {
        // Rule 1: Must have at least one node or edge
        if create.pattern.elements.is_empty() {
            return Err(NopalError::SemanticError(
                "CREATE requires at least one node or edge".to_string()
            ));
        }

        Ok(())
    }
}

// ═══════════════════════════════════════════════════════════════
// HELPERS
// ═══════════════════════════════════════════════════════════════

/// Verifica si un nombre de función es un path reducer de F3.
fn is_path_reducer_fn(name: &str) -> bool {
    matches!(name.to_lowercase().as_str(), "path_sum" | "path_min" | "path_max" | "path_avg")
}

/// Verifica recursivamente si una expresión contiene un path reducer.
fn expr_contains_path_reducer_validator(expr: &Expression) -> bool {
    match expr {
        Expression::FunctionCall { name, .. } => is_path_reducer_fn(name),
        Expression::BinaryOp { left, right, .. } =>
            expr_contains_path_reducer_validator(left) || expr_contains_path_reducer_validator(right),
        Expression::UnaryOp { expr, .. } => expr_contains_path_reducer_validator(expr),
        _ => false,
    }
}

/// Variables buscadas por `similar_to(var, …)` / `hybrid(var, …)` en una
/// expresión del WHERE.
fn collect_vector_search_vars(expr: &Expression, out: &mut Vec<String>) {
    match expr {
        Expression::FunctionCall { name, args }
            if name.eq_ignore_ascii_case("similar_to") || name.eq_ignore_ascii_case("hybrid") =>
        {
            if let Some(Expression::Property { variable, .. }) = args.first() {
                out.push(variable.clone());
            }
        }
        Expression::BinaryOp { left, right, .. } => {
            collect_vector_search_vars(left, out);
            collect_vector_search_vars(right, out);
        }
        Expression::UnaryOp { expr, .. } => collect_vector_search_vars(expr, out),
        _ => {}
    }
}

fn expr_contains_function_validator(expr: &Expression, names: &[&str]) -> bool {
    match expr {
        Expression::FunctionCall { name, args } => {
            if names.iter().any(|candidate| name.eq_ignore_ascii_case(candidate)) {
                return true;
            }
            args.iter()
                .any(|arg| expr_contains_function_validator(arg, names))
        }
        Expression::BinaryOp { left, right, .. } => {
            expr_contains_function_validator(left, names)
                || expr_contains_function_validator(right, names)
        }
        Expression::UnaryOp { expr, .. } => expr_contains_function_validator(expr, names),
        _ => false,
    }
}

const PATH_SEMANTIC_FILTERS: &[&str] = &[
    "path_start_instanceof",
    "path_end_instanceof",
    "path_any_instanceof",
    "path_all_instanceof",
    "path_start_subclassof",
    "path_end_subclassof",
    "path_any_subclassof",
    "path_all_subclassof",
];

#[derive(Clone, Copy)]
enum EmbeddingExprContext {
    Find,
    Where,
    OrderBy,
    GroupBy,
    Having,
}

/// Verifica recursivamente si una expresión usa `path.<prop>` (F4-C).
fn expr_uses_path_property(expr: &Expression, prop: &str) -> bool {
    match expr {
        Expression::Property { variable, property } => variable == "path" && property == prop,
        Expression::BinaryOp { left, right, .. } =>
            expr_uses_path_property(left, prop) || expr_uses_path_property(right, prop),
        Expression::UnaryOp { expr, .. } => expr_uses_path_property(expr, prop),
        Expression::FunctionCall { args, .. } =>
            args.iter().any(|a| expr_uses_path_property(a, prop)),
        _ => false,
    }
}

/// Verifica si alguna proyección usa `path.<prop>` (F4-C).
fn projections_use_path_property(projections: &[Projection], prop: &str) -> bool {
    projections.iter().any(|p| match p {
        Projection::Expression { expr, .. } => expr_uses_path_property(expr, prop),
        _ => false,
    })
}

/// Returns true if the HAVING expression references ONLY algorithm functions
/// (and literals, comparisons, logical ops over them) — without any true
/// aggregation function nor property reference. En ese caso, HAVING puede
/// usarse sin GROUP BY porque los algoritmos son per-node.
fn having_only_uses_algorithms(expr: &Expression) -> bool {
    match expr {
        Expression::FunctionCall { name, args } => {
            if !is_algorithm_function(name) {
                return false;
            }
            args.iter().all(|a| matches!(a,
                Expression::Property { .. } | Expression::Literal(_)
            ) || having_only_uses_algorithms(a))
        }
        Expression::BinaryOp { left, right, op } => {
            // Comparisons and logical ops are fine if both sides only have
            // algos or literals.
            let side_ok = |e: &Expression| match e {
                Expression::Literal(_) => true,
                Expression::FunctionCall { .. } => having_only_uses_algorithms(e),
                Expression::BinaryOp { .. } | Expression::UnaryOp { .. } => {
                    having_only_uses_algorithms(e)
                }
                _ => false,
            };
            // Disallow if either side is a property reference (those need GROUP BY).
            let _ = op; // op type doesn't matter — we just check the sides
            side_ok(left) && side_ok(right)
        }
        Expression::UnaryOp { expr, .. } => having_only_uses_algorithms(expr),
        Expression::Literal(_) => true,
        _ => false,
    }
}

/// Check if function name is a TRUE aggregation (combines N rows → 1).
///
/// Solo `count`, `sum`, `avg`, `min`, `max`. Las funciones algorítmicas se
/// identifican con `is_algorithm_function`.
fn is_aggregation_function(name: &str) -> bool {
    let lower = name.to_lowercase();
    if matches!(lower.as_str(), "count" | "sum" | "avg" | "min" | "max") {
        return true;
    }
    #[cfg(feature = "embeddings")]
    if matches!(lower.as_str(), "embedding_similarity" | "knn_nodes") {
        return true;
    }
    false
}

/// Check if function name is a per-node algorithm function.
///
/// Estas funciones operan por nodo individual (degree de cada nodo, PageRank
/// de cada nodo, etc.) y son válidas en WHERE, HAVING y proyecciones
/// non-aggregated. Comparten el path de pre-cómputo con agregaciones porque
/// requieren correr el algoritmo una vez sobre el grafo.
#[cfg(feature = "algorithms")]
fn is_algorithm_function(name: &str) -> bool {
    matches!(
        name.to_lowercase().as_str(),
        "pagerank"
            | "betweenness"
            | "clustering"
            | "degree"
            | "community"
            | "community_fast"
            | "leiden"
            | "constraint"
            | "effective_size"
            | "shortestpath"
    )
}

#[cfg(not(feature = "algorithms"))]
fn is_algorithm_function(_name: &str) -> bool {
    false
}

// ═══════════════════════════════════════════════════════════════
// WARNINGS
// ═══════════════════════════════════════════════════════════════

/// Validation warning
#[derive(Debug, Clone)]
pub struct ValidationWarning {
    pub level: WarningLevel,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarningLevel {
    Info,     // Informational
    Warning,  // Should review
    Critical, // Dangerous operation
}

impl std::fmt::Display for ValidationWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.level {
            WarningLevel::Info => write!(f, "[INFO] {}", self.message),
            WarningLevel::Warning => write!(f, "[WARNING] {}", self.message),
            WarningLevel::Critical => write!(f, "[CRITICAL] {}", self.message),
        }
    }
}

impl Default for SemanticValidator {
    fn default() -> Self {
        Self::new()
    }
}

// ═══════════════════════════════════════════════════════════════
// TESTS
// ═══════════════════════════════════════════════════════════════

/// `similar_to`/`hybrid` deciden QUÉ nodos entran a la consulta (el ejecutor
/// los precomputa y siembra el patrón con ellos), así que solo tienen sentido
/// como un conjunto del AND raíz del WHERE: `búsqueda and resto`. En
/// cualquier otra posición el evaluador no tiene con qué calcularlas y antes
/// de #214 fase 2 pasaban en silencio como `true`: `hybrid(c, …) or c.x = 1`
/// devolvía solo los hits de la búsqueda (la rama del OR se perdía),
/// `not hybrid(…)` todo, una segunda `hybrid(…)` no restringía nada. Ahora
/// son errores con nombre. Un OR que no contiene la búsqueda sigue siendo
/// válido junto a ella (`hybrid(c, …) and (c.a = 1 or c.b = 2)`, cuando NQL
/// acepte paréntesis en el WHERE: hoy el AST los rechaza). AND liga más que
/// OR: `hybrid(…) and c.a = 1 or c.b = 2` es `(hybrid and a) or b`.
/// `in_community(v, "key"[, via = "EDGE_TYPE"])` (#214 fase 2b) restringe el
/// universo de una búsqueda sobre `v`: es una restricción de semilla
/// (`docs/NQL_SEMANTICS.md` § 2). Por eso solo vale como condición del AND
/// raíz del WHERE y junto a `hybrid(v, …)` o `similar_to(v, …)` sobre la
/// misma variable. En cualquier otro sitio sería una función que los
/// evaluadores de fila no conocen, y dejaría pasar todas las filas: es un
/// error con nombre.
fn validate_in_community(query: &Query) -> Result<()> {
    const FORM: &str = "in_community(var, \"community key\"[, via = \"EDGE_TYPE\"])";
    fn is_in_community(name: &str) -> bool {
        name.eq_ignore_ascii_case("in_community")
    }
    fn contains(expr: &Expression) -> bool {
        match expr {
            Expression::FunctionCall { name, args } => is_in_community(name) || args.iter().any(contains),
            Expression::BinaryOp { left, right, .. } => contains(left) || contains(right),
            Expression::UnaryOp { expr, .. } => contains(expr),
            Expression::NamedArg { value, .. } => contains(value),
            _ => false,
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
    let first_var = |args: &[Expression]| -> Option<String> {
        match args.iter().find(|a| !matches!(a, Expression::NamedArg { .. })) {
            Some(Expression::Property { variable, property }) if property.is_empty() => Some(variable.clone()),
            _ => None,
        }
    };
    let misplaced = || {
        NopalError::SemanticError(format!(
            "in_community: must be a condition of the WHERE's top-level AND, next to hybrid(...) or \
             similar_to(...) on the same variable: `{FORM}`. To filter rows by community without a \
             search, use the pattern `(e)-[:IN_COMMUNITY]->(k:Community) where k.key = \"…\"`"
        ))
    };

    for proj in &query.find.projections {
        if let Projection::Expression { expr, .. } = proj
            && contains(expr)
        {
            return Err(misplaced());
        }
    }
    if let Some(order_by) = &query.order_by
        && order_by.items.iter().any(|i| contains(&i.expression))
    {
        return Err(misplaced());
    }
    if query.having.as_ref().is_some_and(|h| contains(&h.condition)) {
        return Err(misplaced());
    }
    let Some(filter) = &query.filter else { return Ok(()) };
    let mut parts = Vec::new();
    conjuncts(&filter.condition, &mut parts);

    let searched: Vec<String> = parts
        .iter()
        .filter_map(|p| match p {
            Expression::FunctionCall { name, args }
                if name.eq_ignore_ascii_case("hybrid") || name.eq_ignore_ascii_case("similar_to") =>
            {
                first_var(args)
            }
            _ => None,
        })
        .collect();

    for part in parts {
        match part {
            Expression::FunctionCall { name, args } if is_in_community(name) => {
                let positional: Vec<&Expression> =
                    args.iter().filter(|a| !matches!(a, Expression::NamedArg { .. })).collect();
                let var = match positional.as_slice() {
                    [Expression::Property { variable, property }, Expression::Literal(PropertyValue::String(_))]
                        if property.is_empty() =>
                    {
                        variable.clone()
                    }
                    _ => {
                        return Err(NopalError::SemanticError(format!(
                            "in_community: expected `{FORM}` (a variable and the community key as a string)"
                        )))
                    }
                };
                for arg in args {
                    if let Expression::NamedArg { name, value } = arg {
                        let ok = name.eq_ignore_ascii_case("via")
                            && matches!(value.as_ref(), Expression::Literal(PropertyValue::String(_)));
                        if !ok {
                            return Err(NopalError::SemanticError(format!(
                                "in_community: unknown option `{name}`; the only one is `via = \"EDGE_TYPE\"`"
                            )));
                        }
                    }
                }
                if !searched.contains(&var) {
                    return Err(misplaced());
                }
            }
            other if contains(other) => return Err(misplaced()),
            _ => {}
        }
    }
    Ok(())
}

fn validate_search_is_root_conjunct(condition: &Expression) -> Result<()> {
    fn search_name(name: &str) -> Option<&'static str> {
        if name.eq_ignore_ascii_case("hybrid") {
            Some("hybrid")
        } else if name.eq_ignore_ascii_case("similar_to") {
            Some("similar_to")
        } else {
            None
        }
    }
    fn contains_search(expr: &Expression) -> Option<&'static str> {
        match expr {
            Expression::FunctionCall { name, args } => {
                search_name(name).or_else(|| args.iter().find_map(contains_search))
            }
            Expression::BinaryOp { left, right, .. } => contains_search(left).or_else(|| contains_search(right)),
            Expression::UnaryOp { expr, .. } => contains_search(expr),
            Expression::NamedArg { value, .. } => contains_search(value),
            _ => None,
        }
    }
    fn walk(expr: &Expression, seen: &mut Vec<&'static str>) -> Result<()> {
        match expr {
            Expression::BinaryOp { left, op: BinaryOperator::And, right } => {
                walk(left, seen)?;
                walk(right, seen)
            }
            Expression::FunctionCall { name, args } if search_name(name).is_some() => {
                let fname = search_name(name).unwrap_or_default();
                if seen.contains(&fname) {
                    return Err(NopalError::SemanticError(format!(
                        "{fname}: only one {fname}(...) per query; a second one would not restrict anything"
                    )));
                }
                seen.push(fname);
                if let Some(inner) = args.iter().find_map(contains_search) {
                    return Err(NopalError::SemanticError(format!(
                        "{inner}: cannot be an argument of {fname}(...)"
                    )));
                }
                Ok(())
            }
            other => match contains_search(other) {
                Some(fname) => Err(NopalError::SemanticError(format!(
                    "{fname}: must be a condition of the WHERE's top-level AND (`{fname}(...) and ...`); \
                     under OR or NOT, or inside another expression, it cannot be computed"
                ))),
                None => Ok(()),
            },
        }
    }
    walk(condition, &mut Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use crate::types::PropertyValue;

    /// `NQL_FUNCTIONS` is the one list of names (#328). Each name the
    /// evaluators classify must be in it, or a working query would become
    /// an "unknown function" error.
    #[test]
    fn every_evaluated_function_is_a_known_name() {
        let known = |n: &str| canonical_function_name(n).is_some();
        let mut names: Vec<&str> = Vec::new();
        names.extend(UNVERSIONED_FUNCTIONS);
        names.extend(PATH_SEMANTIC_FILTERS);
        names.extend(["count", "sum", "avg", "min", "max", "embedding_similarity", "knn_nodes"]);
        names.extend(["pagerank", "betweenness", "clustering", "degree", "community", "community_fast", "leiden", "constraint", "effective_size", "shortestpath"]);
        names.extend(["path_sum", "path_min", "path_max", "path_avg", "path_eval"]);
        names.extend(["instanceof", "subclassof", "all"]);
        for n in names {
            assert!(known(n), "{n} is evaluated but missing from NQL_FUNCTIONS");
        }
        assert!(["count", "sum", "avg", "min", "max"].iter().all(|n| is_aggregation_function(n)));
        assert!(["path_sum", "path_min", "path_max", "path_avg"].iter().all(|n| is_path_reducer_fn(n)));
        #[cfg(feature = "algorithms")]
        assert!(["pagerank", "betweenness", "clustering", "degree", "community", "community_fast", "leiden", "constraint", "effective_size", "shortestPath"]
            .iter()
            .all(|n| is_algorithm_function(n)));
    }

    /// Each known name parses in any case to its documented spelling.
    #[test]
    fn known_functions_parse_to_their_documented_spelling() {
        for f in NQL_FUNCTIONS {
            let q = format!("find {}(n) as x from (n:Fruta)", f.to_uppercase());
            let stmt = crate::query::nql::parser::parse(&q).unwrap_or_else(|e| panic!("{q}: {e}"));
            let Statement::Query(query) = stmt else { panic!("{q}") };
            match &query.find.projections[0] {
                Projection::Expression { expr: Expression::FunctionCall { name, .. }, .. } => assert_eq!(name, f, "{q}"),
                Projection::All(_) => assert_eq!(*f, "all"),
                other => panic!("{q}: {other:?}"),
            }
        }
    }

    #[test]
    fn test_having_without_group_by() {
        let validator = SemanticValidator::new();

        // Create query with HAVING but no GROUP BY
        let query = Query {
            export: None,
            find: FindClause {
                distinct: false,
                projections: vec![
                    Projection::Expression {
                        expr: Expression::property_access("p", "name"),
                        alias: None,
                    },
                ],
            },
            from: FromClause { patterns: vec![] },
            filter: None,
            init: vec![],
            gather: vec![],
            return_expr: None,
            group_by: None,
            having: Some(HavingClause {
                condition: Expression::function("count", vec![Expression::wildcard()]),
            }),
            order_by: None,
            limit: None,
            time_travel: None,
        };

        let result = validator.validate_query(&query);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("HAVING clause requires GROUP BY"));
    }

    #[test]
    fn test_aggregation_in_where() {
        let validator = SemanticValidator::new();

        let query = Query {
            export: None,
            find: FindClause { distinct: false, projections: vec![] },
            from: FromClause { patterns: vec![] },
            filter: Some(WhereClause {
                condition: Expression::function("count", vec![Expression::wildcard()]),
            }),
            init: vec![],
            gather: vec![],
            return_expr: None,
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
            time_travel: None,
        };

        let result = validator.validate_query(&query);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("not allowed in WHERE"));
    }

    #[test]
    fn test_init_requires_relationship_pattern() {
        let validator = SemanticValidator::new();

        let query = Query {
            export: None,
            find: FindClause { distinct: false, projections: vec![] },
            from: FromClause {
                patterns: vec![Pattern {
                    elements: vec![PatternElement::Node(NodePattern {
                        variable: Some("n".to_string()),
                        label: Some("Person".to_string()),
                        properties: HashMap::new(),
                    })],
                }],
            },
            filter: None,
            init: vec!["sum = 0".to_string()],
            gather: vec![],
            return_expr: None,
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
            time_travel: None,
        };

        let result = validator.validate_query(&query);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("INIT/GATHER"));
    }

    #[test]
    fn test_path_eval_rejected_in_order_by() {
        let validator = SemanticValidator::new();

        let query = Query {
            export: None,
            find: FindClause {
                distinct: false,
                projections: vec![Projection::Expression {
                    expr: Expression::property_access("b", "name"),
                    alias: None,
                }],
            },
            from: FromClause {
                patterns: vec![Pattern {
                    elements: vec![
                        PatternElement::Node(NodePattern {
                            variable: Some("a".to_string()),
                            label: Some("Account".to_string()),
                            properties: HashMap::new(),
                        }),
                        PatternElement::Relationship(RelationshipPattern {
                            variable: None,
                            rel_types: vec!["TRANSFER".to_string()],
                            properties: HashMap::new(),
                            direction: Direction::Outgoing,
                            quantifier: None,
                        }),
                        PatternElement::Node(NodePattern {
                            variable: Some("b".to_string()),
                            label: Some("Account".to_string()),
                            properties: HashMap::new(),
                        }),
                    ],
                }],
            },
            filter: None,
            init: vec!["sum = 0".to_string()],
            gather: vec!["sum = sum + edge.amount".to_string()],
            return_expr: None,
            group_by: None,
            having: None,
            order_by: Some(OrderByClause {
                items: vec![OrderByItem {
                    expression: Expression::function(
                        "path_eval",
                        vec![Expression::Literal(PropertyValue::String("sum".to_string()))],
                    ),
                    order: SortOrder::Asc,
                }],
            }),
            limit: None,
            time_travel: None,
        };

        let result = validator.validate_query(&query);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("path_eval(\"...\") is not supported in ORDER BY"));
    }

    // ─── F4-C validator tests ────────────────────────────────────────────────

    fn path_pattern() -> FromClause {
        FromClause {
            patterns: vec![Pattern {
                elements: vec![
                    PatternElement::Node(NodePattern {
                        variable: Some("a".to_string()),
                        label: Some("Account".to_string()),
                        properties: HashMap::new(),
                    }),
                    PatternElement::Relationship(RelationshipPattern {
                        variable: None,
                        rel_types: vec!["TRANSFER".to_string()],
                        properties: HashMap::new(),
                        direction: Direction::Outgoing,
                        quantifier: None,
                    }),
                    PatternElement::Node(NodePattern {
                        variable: Some("b".to_string()),
                        label: Some("Account".to_string()),
                        properties: HashMap::new(),
                    }),
                ],
            }],
        }
    }

    #[test]
    fn test_return_requires_relationship() {
        let validator = SemanticValidator::new();
        let query = Query {
            export: None,
            find: FindClause { distinct: false, projections: vec![] },
            from: FromClause {
                patterns: vec![Pattern {
                    elements: vec![PatternElement::Node(NodePattern {
                        variable: Some("n".to_string()),
                        label: None,
                        properties: HashMap::new(),
                    })],
                }],
            },
            filter: None,
            init: vec![],
            gather: vec![],
            return_expr: Some("1".to_string()),
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
            time_travel: None,
        };
        let result = validator.validate_query(&query);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("RETURN requires a path pattern"));
    }

    #[test]
    fn test_return_rejected_with_order_by() {
        let validator = SemanticValidator::new();
        let query = Query {
            export: None,
            find: FindClause { distinct: false, projections: vec![] },
            from: path_pattern(),
            filter: None,
            init: vec![],
            gather: vec![],
            return_expr: Some("1".to_string()),
            group_by: None,
            having: None,
            order_by: Some(OrderByClause {
                items: vec![OrderByItem {
                    expression: Expression::property_access("b", "name"),
                    order: SortOrder::Asc,
                }],
            }),
            limit: None,
            time_travel: None,
        };
        let result = validator.validate_query(&query);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("RETURN is not supported with ORDER BY"));
    }

    #[test]
    fn test_return_rejected_with_group_by() {
        let validator = SemanticValidator::new();
        let query = Query {
            export: None,
            find: FindClause { distinct: false, projections: vec![] },
            from: path_pattern(),
            filter: None,
            init: vec![],
            gather: vec![],
            return_expr: Some("1".to_string()),
            group_by: Some(GroupByClause {
                expressions: vec![Expression::property_access("b", "label")],
            }),
            having: None,
            order_by: None,
            limit: None,
            time_travel: None,
        };
        let result = validator.validate_query(&query);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("RETURN is not supported with GROUP BY"));
    }

    #[test]
    fn test_path_result_requires_return() {
        let validator = SemanticValidator::new();
        let query = Query {
            export: None,
            find: FindClause {
                distinct: false,
                projections: vec![Projection::Expression {
                    expr: Expression::Property {
                        variable: "path".to_string(),
                        property: "result".to_string(),
                    },
                    alias: None,
                }],
            },
            from: path_pattern(),
            filter: None,
            init: vec![],
            gather: vec![],
            return_expr: None,
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
            time_travel: None,
        };
        let result = validator.validate_query(&query);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("path.result requires a RETURN clause"));
    }

    #[test]
    fn test_path_state_in_where_rejected() {
        let validator = SemanticValidator::new();
        let query = Query {
            export: None,
            find: FindClause { distinct: false, projections: vec![] },
            from: path_pattern(),
            filter: Some(WhereClause {
                condition: Expression::Property {
                    variable: "path".to_string(),
                    property: "state".to_string(),
                },
            }),
            init: vec![],
            gather: vec![],
            return_expr: None,
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
            time_travel: None,
        };
        let result = validator.validate_query(&query);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("path.state is not allowed in WHERE"));
    }

    #[test]
    fn test_path_start_in_where_rejected() {
        let validator = SemanticValidator::new();
        let query = Query {
            export: None,
            find: FindClause { distinct: false, projections: vec![] },
            from: path_pattern(),
            filter: Some(WhereClause {
                condition: Expression::Property {
                    variable: "path".to_string(),
                    property: "start".to_string(),
                },
            }),
            init: vec![],
            gather: vec![],
            return_expr: None,
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
            time_travel: None,
        };
        let result = validator.validate_query(&query);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("path.start is not allowed in WHERE"));
    }

    #[test]
    fn test_path_result_in_order_by_rejected() {
        let validator = SemanticValidator::new();
        let query = Query {
            export: None,
            find: FindClause { distinct: false, projections: vec![] },
            from: path_pattern(),
            filter: None,
            init: vec![],
            gather: vec![],
            return_expr: Some("1".to_string()),
            group_by: None,
            having: None,
            order_by: Some(OrderByClause {
                items: vec![OrderByItem {
                    expression: Expression::Property {
                        variable: "path".to_string(),
                        property: "result".to_string(),
                    },
                    order: SortOrder::Asc,
                }],
            }),
            limit: None,
            time_travel: None,
        };
        // Rule 8 fires first (return + order_by)
        let result = validator.validate_query(&query);
        assert!(result.is_err());
    }

    #[test]
    fn test_semantic_path_filter_allowed_in_where_for_path_pattern() {
        let validator = SemanticValidator::new();
        let query = Query {
            export: None,
            find: FindClause {
                distinct: false,
                projections: vec![Projection::Expression {
                    expr: Expression::property_access("b", "name"),
                    alias: None,
                }],
            },
            from: path_pattern(),
            filter: Some(WhereClause {
                condition: Expression::function(
                    "path_end_instanceOf",
                    vec![Expression::Literal(PropertyValue::String("FinancialEntity".into()))],
                ),
            }),
            init: vec![],
            gather: vec![],
            return_expr: None,
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
            time_travel: None,
        };

        assert!(validator.validate_query(&query).is_ok());
    }

    #[test]
    fn test_semantic_path_filter_rejected_in_find() {
        let validator = SemanticValidator::new();
        let query = Query {
            export: None,
            find: FindClause {
                distinct: false,
                projections: vec![Projection::Expression {
                    expr: Expression::function(
                        "path_end_instanceOf",
                        vec![Expression::Literal(PropertyValue::String("FinancialEntity".into()))],
                    ),
                    alias: Some("ok".into()),
                }],
            },
            from: path_pattern(),
            filter: None,
            init: vec![],
            gather: vec![],
            return_expr: None,
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
            time_travel: None,
        };

        let result = validator.validate_query(&query);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("only supported in WHERE"));
    }

    #[test]
    fn test_semantic_path_filter_rejected_without_path_pattern() {
        let validator = SemanticValidator::new();
        let query = Query {
            export: None,
            find: FindClause { distinct: false, projections: vec![] },
            from: FromClause {
                patterns: vec![Pattern {
                    elements: vec![PatternElement::Node(NodePattern {
                        variable: Some("n".to_string()),
                        label: Some("Account".to_string()),
                        properties: HashMap::new(),
                    })],
                }],
            },
            filter: Some(WhereClause {
                condition: Expression::function(
                    "path_any_instanceOf",
                    vec![Expression::Literal(PropertyValue::String("FinancialEntity".into()))],
                ),
            }),
            init: vec![],
            gather: vec![],
            return_expr: None,
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
            time_travel: None,
        };

        let result = validator.validate_query(&query);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("single path pattern"));
    }

    #[test]
    fn test_path_embedding_two_models_allowed_in_find_and_where() {
        let validator = SemanticValidator::new();
        let query = Query {
            export: None,
            find: FindClause {
                distinct: false,
                projections: vec![Projection::Expression {
                    expr: Expression::function(
                        "path_embedding",
                        vec![
                            Expression::Literal(PropertyValue::String("node-minilm".into())),
                            Expression::Literal(PropertyValue::String("edge-relbert".into())),
                        ],
                    ),
                    alias: Some("path_vec".into()),
                }],
            },
            from: path_pattern(),
            filter: Some(WhereClause {
                condition: Expression::BinaryOp {
                    left: Box::new(Expression::function(
                        "path_has_embeddings",
                        vec![
                            Expression::Literal(PropertyValue::String("node-minilm".into())),
                            Expression::Literal(PropertyValue::String("edge-relbert".into())),
                        ],
                    )),
                    op: BinaryOperator::And,
                    right: Box::new(Expression::Literal(PropertyValue::Bool(true))),
                },
            }),
            init: vec![],
            gather: vec![],
            return_expr: None,
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
            time_travel: None,
        };

        assert!(validator.validate_query(&query).is_ok());
    }

    #[test]
    fn test_path_embedding_rejected_in_where() {
        let validator = SemanticValidator::new();
        let query = Query {
            export: None,
            find: FindClause { distinct: false, projections: vec![] },
            from: path_pattern(),
            filter: Some(WhereClause {
                condition: Expression::function(
                    "path_embedding",
                    vec![
                        Expression::Literal(PropertyValue::String("node-minilm".into())),
                        Expression::Literal(PropertyValue::String("edge-relbert".into())),
                    ],
                ),
            }),
            init: vec![],
            gather: vec![],
            return_expr: None,
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
            time_travel: None,
        };

        let result = validator.validate_query(&query);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("only supported in FIND"));
    }

    #[test]
    fn test_path_has_embeddings_single_model_rejected_with_migration_error() {
        let validator = SemanticValidator::new();
        let query = Query {
            export: None,
            find: FindClause {
                distinct: false,
                projections: vec![Projection::Expression {
                    expr: Expression::function(
                        "path_has_embeddings",
                        vec![Expression::Literal(PropertyValue::String("minilm".into()))],
                    ),
                    alias: Some("legacy".into()),
                }],
            },
            from: path_pattern(),
            filter: None,
            init: vec![],
            gather: vec![],
            return_expr: None,
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
            time_travel: None,
        };

        let result = validator.validate_query(&query);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("was replaced"));
    }

    #[test]
    fn test_path_embedding_similarity_old_two_arg_form_rejected() {
        // E-8: 2-arg form (old baseline) must fail with arity error
        let validator = SemanticValidator::new();
        let query = Query {
            export: None,
            find: FindClause {
                distinct: false,
                projections: vec![Projection::Expression {
                    expr: Expression::function(
                        "path_embedding_similarity",
                        vec![
                            Expression::Literal(PropertyValue::String("ref-name".into())),
                            Expression::Literal(PropertyValue::String("node-minilm".into())),
                        ],
                    ),
                    alias: Some("legacy_sim".into()),
                }],
            },
            from: path_pattern(),
            filter: None,
            init: vec![],
            gather: vec![],
            return_expr: None,
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
            time_travel: None,
        };

        let result = validator.validate_query(&query);
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("exactly 3 arguments"), "expected arity error, got: {}", msg);
    }

    #[test]
    fn test_path_embedding_similarity_three_arg_form_accepted_in_find() {
        // E-8: 3-arg form in FIND is valid
        let validator = SemanticValidator::new();
        let query = Query {
            export: None,
            find: FindClause {
                distinct: false,
                projections: vec![Projection::Expression {
                    expr: Expression::function(
                        "path_embedding_similarity",
                        vec![
                            Expression::Literal(PropertyValue::String("fraud_ring_v1".into())),
                            Expression::Literal(PropertyValue::String("node-minilm".into())),
                            Expression::Literal(PropertyValue::String("edge-relbert".into())),
                        ],
                    ),
                    alias: Some("score".into()),
                }],
            },
            from: path_pattern(),
            filter: None,
            init: vec![],
            gather: vec![],
            return_expr: None,
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
            time_travel: None,
        };

        let result = validator.validate_query(&query);
        assert!(result.is_ok(), "expected Ok, got: {:?}", result);
    }

    #[test]
    fn test_path_embedding_similarity_rejected_in_order_by_direct() {
        // E-8: ORDER BY path_embedding_similarity(...) directly must fail
        let validator = SemanticValidator::new();
        let order_expr = Expression::function(
            "path_embedding_similarity",
            vec![
                Expression::Literal(PropertyValue::String("ref".into())),
                Expression::Literal(PropertyValue::String("node-m".into())),
                Expression::Literal(PropertyValue::String("edge-m".into())),
            ],
        );
        let query = Query {
            export: None,
            find: FindClause {
                distinct: false,
                projections: vec![Projection::Expression {
                    expr: Expression::Property { variable: "n".into(), property: "id".into() },
                    alias: None,
                }],
            },
            from: path_pattern(),
            filter: None,
            init: vec![],
            gather: vec![],
            return_expr: None,
            group_by: None,
            having: None,
            order_by: Some(crate::query::nql::parser::ast::OrderByClause {
                items: vec![crate::query::nql::parser::ast::OrderByItem {
                    expression: order_expr,
                    order: crate::query::nql::parser::ast::SortOrder::Asc,
                }],
            }),
            limit: None,
            time_travel: None,
        };

        let result = validator.validate_query(&query);
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("ORDER BY") || msg.contains("alias"), "expected ORDER BY rejection, got: {}", msg);
    }

    // ────────────────────────────────────────────────────────────
    // E-9 PathKNN validator tests
    // ────────────────────────────────────────────────────────────

    #[test]
    fn test_path_knn_references_wrong_arity_rejected() {
        // E-9: 3 args instead of 4 must fail
        let validator = SemanticValidator::new();
        let query = Query {
            export: None,
            find: FindClause {
                distinct: false,
                projections: vec![Projection::Expression {
                    expr: Expression::function(
                        "path_knn_references",
                        vec![
                            Expression::Literal(PropertyValue::String("nm".into())),
                            Expression::Literal(PropertyValue::String("em".into())),
                            Expression::Literal(PropertyValue::Int(3)),
                        ],
                    ),
                    alias: Some("refs".into()),
                }],
            },
            from: path_pattern(),
            filter: None,
            init: vec![],
            gather: vec![],
            return_expr: None,
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
            time_travel: None,
        };
        let result = validator.validate_query(&query);
        assert!(result.is_err(), "expected arity error");
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("4 arguments") || msg.contains("E-9"), "expected arity error, got: {}", msg);
    }

    #[test]
    fn test_path_knn_references_four_arg_form_accepted_in_find() {
        // E-9: 4-arg form in FIND is valid
        let validator = SemanticValidator::new();
        let query = Query {
            export: None,
            find: FindClause {
                distinct: false,
                projections: vec![Projection::Expression {
                    expr: Expression::function(
                        "path_knn_references",
                        vec![
                            Expression::Literal(PropertyValue::String("nm".into())),
                            Expression::Literal(PropertyValue::String("em".into())),
                            Expression::Literal(PropertyValue::Int(5)),
                            Expression::Literal(PropertyValue::Float(0.8)),
                        ],
                    ),
                    alias: Some("refs".into()),
                }],
            },
            from: path_pattern(),
            filter: None,
            init: vec![],
            gather: vec![],
            return_expr: None,
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
            time_travel: None,
        };
        let result = validator.validate_query(&query);
        assert!(result.is_ok(), "expected Ok, got: {:?}", result);
    }

    #[test]
    fn test_path_knn_references_rejected_in_where() {
        // E-9: path_knn_references in WHERE must fail
        let validator = SemanticValidator::new();
        let query = Query {
            export: None,
            find: FindClause {
                distinct: false,
                projections: vec![Projection::Expression {
                    expr: Expression::Property { variable: "n".into(), property: "id".into() },
                    alias: None,
                }],
            },
            from: path_pattern(),
            filter: Some(crate::query::nql::parser::ast::WhereClause {
                condition: Expression::function(
                    "path_knn_references",
                    vec![
                        Expression::Literal(PropertyValue::String("nm".into())),
                        Expression::Literal(PropertyValue::String("em".into())),
                        Expression::Literal(PropertyValue::Int(3)),
                        Expression::Literal(PropertyValue::Float(0.5)),
                    ],
                ),
            }),
            init: vec![],
            gather: vec![],
            return_expr: None,
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
            time_travel: None,
        };
        let result = validator.validate_query(&query);
        assert!(result.is_err(), "expected SemanticError for path_knn_references in WHERE");
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("WHERE") || msg.contains("E-9"), "expected WHERE rejection, got: {}", msg);
    }

    #[test]
    fn test_pattern_has_embeddings_two_models_allowed_in_find_and_where() {
        let validator = SemanticValidator::new();
        let query = Query {
            export: None,
            find: FindClause {
                distinct: false,
                projections: vec![Projection::Expression {
                    expr: Expression::function(
                        "pattern_has_embeddings",
                        vec![
                            Expression::Literal(PropertyValue::String("node-minilm".into())),
                            Expression::Literal(PropertyValue::String("edge-relbert".into())),
                        ],
                    ),
                    alias: Some("has_pat".into()),
                }],
            },
            from: path_pattern(),
            filter: Some(WhereClause {
                condition: Expression::function(
                    "pattern_has_embeddings",
                    vec![
                        Expression::Literal(PropertyValue::String("node-minilm".into())),
                        Expression::Literal(PropertyValue::String("edge-relbert".into())),
                    ],
                ),
            }),
            init: vec![],
            gather: vec![],
            return_expr: None,
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
            time_travel: None,
        };

        assert!(validator.validate_query(&query).is_ok());
    }

    #[test]
    fn test_pattern_embedding_allowed_in_find() {
        let validator = SemanticValidator::new();
        let query = Query {
            export: None,
            find: FindClause {
                distinct: false,
                projections: vec![Projection::Expression {
                    expr: Expression::function(
                        "pattern_embedding",
                        vec![
                            Expression::Literal(PropertyValue::String("node-minilm".into())),
                            Expression::Literal(PropertyValue::String("edge-relbert".into())),
                        ],
                    ),
                    alias: Some("pat_vec".into()),
                }],
            },
            from: path_pattern(),
            filter: None,
            init: vec![],
            gather: vec![],
            return_expr: None,
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
            time_travel: None,
        };

        assert!(validator.validate_query(&query).is_ok());
    }

    #[test]
    fn test_pattern_embedding_rejected_in_where() {
        let validator = SemanticValidator::new();
        let query = Query {
            export: None,
            find: FindClause { distinct: false, projections: vec![] },
            from: path_pattern(),
            filter: Some(WhereClause {
                condition: Expression::function(
                    "pattern_embedding",
                    vec![
                        Expression::Literal(PropertyValue::String("node-minilm".into())),
                        Expression::Literal(PropertyValue::String("edge-relbert".into())),
                    ],
                ),
            }),
            init: vec![],
            gather: vec![],
            return_expr: None,
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
            time_travel: None,
        };

        let result = validator.validate_query(&query);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("only supported in FIND"));
    }

    #[test]
    fn test_pattern_has_embeddings_single_model_rejected_with_migration_error() {
        let validator = SemanticValidator::new();
        let query = Query {
            export: None,
            find: FindClause {
                distinct: false,
                projections: vec![Projection::Expression {
                    expr: Expression::function(
                        "pattern_has_embeddings",
                        vec![Expression::Literal(PropertyValue::String("minilm".into()))],
                    ),
                    alias: Some("legacy".into()),
                }],
            },
            from: path_pattern(),
            filter: None,
            init: vec![],
            gather: vec![],
            return_expr: None,
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
            time_travel: None,
        };

        let result = validator.validate_query(&query);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("was replaced"));
    }

    #[test]
    fn test_pattern_embedding_similarity_rejected_with_migration_error() {
        let validator = SemanticValidator::new();
        let query = Query {
            export: None,
            find: FindClause {
                distinct: false,
                projections: vec![Projection::Expression {
                    expr: Expression::function(
                        "pattern_embedding_similarity",
                        vec![
                            Expression::Literal(PropertyValue::String("ref-uuid".into())),
                            Expression::Literal(PropertyValue::String("minilm".into())),
                        ],
                    ),
                    alias: Some("legacy_sim".into()),
                }],
            },
            from: path_pattern(),
            filter: None,
            init: vec![],
            gather: vec![],
            return_expr: None,
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
            time_travel: None,
        };

        let result = validator.validate_query(&query);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("no longer the official PatternEmbedding surface"));
    }

    #[test]
    fn test_pattern_embedding_rejected_without_relationship_pattern() {
        let validator = SemanticValidator::new();
        let query = Query {
            export: None,
            find: FindClause {
                distinct: false,
                projections: vec![Projection::Expression {
                    expr: Expression::function(
                        "pattern_embedding",
                        vec![
                            Expression::Literal(PropertyValue::String("node-minilm".into())),
                            Expression::Literal(PropertyValue::String("edge-relbert".into())),
                        ],
                    ),
                    alias: Some("pat_vec".into()),
                }],
            },
            from: FromClause {
                patterns: vec![Pattern {
                    elements: vec![PatternElement::Node(NodePattern {
                        variable: Some("n".to_string()),
                        label: Some("Account".to_string()),
                        properties: HashMap::new(),
                    })],
                }],
            },
            filter: None,
            init: vec![],
            gather: vec![],
            return_expr: None,
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
            time_travel: None,
        };

        let result = validator.validate_query(&query);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("single path pattern"));
    }
}

// ═══════════════════════════════════════════════════════════════
// CONDITIONS AND PROJECTION ALIASES (#294)
// ═══════════════════════════════════════════════════════════════

/// Una condición de `where`/`having` tiene que producir un booleano.
///
/// Hasta 0.9.3 una propiedad, un literal o un alias sueltos se aceptaban y
/// cada evaluador los resolvía distinto: el `find` los dejaba pasar todos
/// (`where p.active` devolvía también `active: false`) y `delete`/`update`
/// no tocaban ninguno (#294). Se rechazan con un error con nombre en lugar
/// de dar a la propiedad suelta un valor de verdad: cinco evaluadores
/// tendrían que acordarlo, y la comparación explícita no es ambigua.
/// What `set var.prop = <value>` can write (#330, #269): literals, the
/// properties of `var` itself and NQL's operators over them
/// (`set n.porciones = n.porciones + 1`). Until 0.10.2 any other value was
/// dropped with a log line and the UPDATE answered OK with nothing updated;
/// until 0.10.4 only literals were accepted.
///
/// Reading another variable of the pattern (`set b.city = a.city`) stays an
/// error: one node can take part in several matches with different values.
/// Functions (`degree(n)`) are not evaluated in SET.
pub(crate) fn check_update_values(update: &UpdateStmt) -> Result<()> {
    check_assignment_values(&update.assignments)
}

/// The nodes and edges of an UPSERT pattern, each written once: a variable
/// repeated bare (`(a)`) is the node it named first.
pub(crate) struct UpsertShape<'s> {
    pub nodes: Vec<&'s NodePattern>,
    /// `(source, relationship, target)`, indexes into `nodes`, in the
    /// arrow's direction: `(a)<-[:R]-(b)` is b → a.
    pub edges: Vec<(usize, &'s RelationshipPattern, usize)>,
}

impl UpsertShape<'_> {
    pub fn node_of(&self, var: &str) -> Option<usize> {
        self.nodes.iter().position(|n| n.variable.as_deref() == Some(var))
    }

    pub fn edge_of(&self, var: &str) -> Option<usize> {
        self.edges.iter().position(|(_, r, _)| r.variable.as_deref() == Some(var))
    }
}

/// What UPSERT needs before looking at the graph: a label and a literal to
/// take each node's identity from, a type and a direction for each edge, a
/// `set` that only touches variables of the pattern, and the value rules of
/// UPDATE's `set`. Whether a property of a literal has a unique index is
/// checked at execution, against the graph.
pub(crate) fn upsert_shape(upsert: &UpsertStmt) -> Result<UpsertShape<'_>> {
    let mut shape = UpsertShape { nodes: Vec::new(), edges: Vec::new() };
    // The node a pattern node reuses (`Some`), or `None` for a new one.
    fn reused(shape: &UpsertShape<'_>, node: &NodePattern) -> Result<Option<usize>> {
        if let Some(var) = &node.variable {
            if shape.edge_of(var).is_some() {
                return Err(NopalError::SemanticError(format!(
                    "UPSERT: `{var}` names a relationship and a node"
                )));
            }
            if let Some(i) = shape.node_of(var) {
                if node.label.is_some() || !node.properties.is_empty() {
                    return Err(NopalError::SemanticError(format!(
                        "UPSERT: `{var}` is already in the pattern; write it bare, `({var})`, to reuse it"
                    )));
                }
                return Ok(Some(i));
            }
        }
        if node.label.is_none() {
            return Err(NopalError::SemanticError(
                "UPSERT needs a label: `upsert (p:Persona {email: ...})`".into(),
            ));
        }
        if node.properties.is_empty() {
            return Err(NopalError::SemanticError(
                "UPSERT needs the node's key in the literal: `upsert (p:Persona {email: ...})`".into(),
            ));
        }
        Ok(None)
    }

    let mut prev = None;
    let mut pending: Option<&RelationshipPattern> = None;
    for element in &upsert.pattern.elements {
        match element {
            PatternElement::Node(node) => {
                let i = match reused(&shape, node)? {
                    Some(i) => i,
                    None => {
                        shape.nodes.push(node);
                        shape.nodes.len() - 1
                    }
                };
                if let (Some(rel), Some(p)) = (pending.take(), prev) {
                    let (source, target) = match rel.direction {
                        Direction::Outgoing => (p, i),
                        Direction::Incoming => (i, p),
                        Direction::Bidirectional => {
                            return Err(NopalError::SemanticError(
                                "UPSERT needs a direction for each relationship: use `-[:TYPE]->` or `<-[:TYPE]-`"
                                    .into(),
                            ))
                        }
                    };
                    let rel_type = rel.single_type().unwrap_or_default();
                    if shape.edges.iter().any(|(s, r, t)| (*s, r.single_type(), *t) == (source, Some(rel_type), target)) {
                        return Err(NopalError::SemanticError(format!(
                            "UPSERT: the relationship {rel_type} between the same two nodes appears twice"
                        )));
                    }
                    shape.edges.push((source, rel, target));
                }
                prev = Some(i);
            }
            PatternElement::Relationship(rel) => {
                if rel.quantifier.is_some() {
                    return Err(NopalError::SemanticError(
                        "UPSERT relationships take no quantifier: one edge per arrow".into(),
                    ));
                }
                if rel.rel_types.len() > 1 {
                    return Err(NopalError::SemanticError(format!(
                        "UPSERT: `:{}` is a union of edge types, which only a read can match; \
                         an upserted edge has one type: `-[:TYPE]->`",
                        rel.rel_types.join("|")
                    )));
                }
                if rel.rel_types.is_empty() {
                    return Err(NopalError::SemanticError(
                        "UPSERT needs the type of each relationship: `-[:TYPE]->`; an edge is found by \
                         its source, type and target"
                            .into(),
                    ));
                }
                if let Some(var) = &rel.variable
                    && (shape.node_of(var).is_some() || shape.edge_of(var).is_some())
                {
                    return Err(NopalError::SemanticError(format!(
                        "UPSERT: `{var}` is already in the pattern; a relationship variable names one edge"
                    )));
                }
                pending = Some(rel);
            }
        }
    }

    for a in &upsert.assignments {
        if shape.node_of(&a.variable).is_none() && shape.edge_of(&a.variable).is_none() {
            return Err(NopalError::SemanticError(format!(
                "SET {}.{}: UPSERT can only set properties of the nodes and relationships of its pattern",
                a.variable, a.property
            )));
        }
    }
    check_assignment_values(&upsert.assignments)?;
    Ok(shape)
}

pub(crate) fn check_upsert_shape(upsert: &UpsertStmt) -> Result<()> {
    upsert_shape(upsert).map(|_| ())
}

/// The `set` rules of [`check_update_values`], shared with UPSERT.
pub(crate) fn check_assignment_values(assignments: &[Assignment]) -> Result<()> {
    check_known_functions(assignments.iter().map(|a| &a.value))?;
    fn first_unsupported<'e>(expr: &'e Expression, var: &str) -> Option<&'e Expression> {
        match expr {
            Expression::Literal(_) => None,
            Expression::Property { variable, .. } if variable == var => None,
            Expression::BinaryOp { left, right, .. } => {
                first_unsupported(left, var).or_else(|| first_unsupported(right, var))
            }
            Expression::UnaryOp { expr, .. } => first_unsupported(expr, var),
            other => Some(other),
        }
    }
    for a in assignments {
        let Some(bad) = first_unsupported(&a.value, &a.variable) else { continue };
        let why = match bad {
            Expression::Property { variable, .. } => format!(
                "it reads `{variable}`, another variable of the pattern (one node can take part in \
                 several matches with different values)"
            ),
            _ => format!("`{bad}` cannot be evaluated in SET"),
        };
        return Err(NopalError::SemanticError(format!(
            "SET {}.{} only accepts literals, properties of {} and arithmetic: {why}",
            a.variable, a.property, a.variable
        )));
    }
    Ok(())
}

fn seeded_search(expr: &Expression) -> Option<&Expression> {
    match expr {
        Expression::FunctionCall { name, .. } if matches!(name.as_str(), "similar_to" | "hybrid" | "in_community") => {
            Some(expr)
        }
        Expression::BinaryOp { left, right, .. } => seeded_search(left).or_else(|| seeded_search(right)),
        Expression::UnaryOp { expr, .. } => seeded_search(expr),
        _ => None,
    }
}

pub(crate) fn check_condition(expr: &Expression, clause: &str) -> Result<()> {
    match expr {
        Expression::BinaryOp { left, op: BinaryOperator::And | BinaryOperator::Or, right } => {
            check_condition(left, clause)?;
            check_condition(right, clause)
        }
        // `not <condición>` / `!(…)`: lo de dentro también es condición. Las
        // búsquedas (`similar_to`, `hybrid`, `in_community`) siembran los
        // candidatos antes de evaluar: negarlas pediría las filas que dejaron
        // fuera, y daría vacío sin aviso.
        Expression::UnaryOp { op: UnaryOperator::Not, expr: inner } => {
            if let Some(search) = seeded_search(inner) {
                return Err(NopalError::SemanticError(format!(
                    "{clause}: `not {search}` is not supported: {search} picks candidates, it cannot \
                     be negated"
                )));
            }
            check_condition(inner, clause)
        }
        Expression::BinaryOp {
            op: BinaryOperator::Add | BinaryOperator::Sub | BinaryOperator::Mul | BinaryOperator::Div | BinaryOperator::Mod,
            ..
        } => {
            Err(NopalError::SemanticError(format!(
                "{clause} condition `{expr}` is arithmetic, not a comparison: compare it (`{expr} > 0`)"
            )))
        }
        Expression::UnaryOp { .. } => Err(NopalError::SemanticError(format!(
            "{clause} condition `{expr}` is a number, not a comparison"
        ))),
        Expression::BinaryOp { .. } | Expression::FunctionCall { .. } | Expression::Exists(_) => Ok(()),
        Expression::NamedArg { .. } => Ok(()),
        Expression::Property { variable, property } => {
            let shown = if property.is_empty() { variable.clone() } else { format!("{variable}.{property}") };
            Err(NopalError::SemanticError(format!(
                "{clause} condition `{shown}` is not a comparison: write `{shown} = true` \
                 (a bare property, variable or alias is not a condition)"
            )))
        }
        // `true`/`false` son condiciones; cada evaluador las resuelve por su
        // valor (antes `where false` dejaba pasar todas las filas).
        Expression::Literal(PropertyValue::Bool(_)) => Ok(()),
        Expression::Literal(v) => Err(NopalError::SemanticError(format!(
            "{clause} condition `{v:?}` is a literal, not a comparison"
        ))),
        Expression::Wildcard => Err(NopalError::SemanticError(format!(
            "{clause} condition `*` is not a comparison"
        ))),
    }
}

/// Sustituye en `where` y `having` cada alias de la proyección por su
/// expresión: `find degree(n) as dg … where dg > 1` se evalúa como
/// `where degree(n) > 1`, y `avg(r.w) as m … having m > 0.5` como
/// `having avg(r.w) > 0.5`.
///
/// Hasta 0.9.3 el alias se leía como una propiedad del nodo que no existe:
/// `where dg > 1` daba 0 filas y `having m > 0.5` ninguna (#294). Un alias
/// que coincide con una variable del patrón no se sustituye: la variable
/// manda. Un alias de una agregación en el `where` queda como agregación y
/// el validador lo rechaza con su error de siempre.
pub(crate) fn resolve_projection_aliases(mut query: Query) -> Query {
    let mut pattern_vars: HashSet<&str> = HashSet::new();
    for pattern in &query.from.patterns {
        for element in &pattern.elements {
            match element {
                PatternElement::Node(n) => pattern_vars.extend(n.variable.as_deref()),
                PatternElement::Relationship(r) => pattern_vars.extend(r.variable.as_deref()),
            }
        }
    }
    let aliases: Vec<(String, Expression)> = query
        .find
        .projections
        .iter()
        .filter_map(|p| match p {
            Projection::Expression { expr, alias: Some(alias) } if !pattern_vars.contains(alias.as_str()) => {
                Some((alias.clone(), expr.clone()))
            }
            _ => None,
        })
        .collect();
    if aliases.is_empty() {
        return query;
    }
    if let Some(filter) = query.filter.as_mut() {
        substitute_aliases(&mut filter.condition, &aliases);
    }
    if let Some(having) = query.having.as_mut() {
        substitute_aliases(&mut having.condition, &aliases);
    }
    query
}

fn substitute_aliases(expr: &mut Expression, aliases: &[(String, Expression)]) {
    match expr {
        Expression::Property { variable, property } if property.is_empty() => {
            if let Some((_, replacement)) = aliases.iter().find(|(a, _)| a == variable) {
                *expr = replacement.clone();
            }
        }
        Expression::BinaryOp { left, right, .. } => {
            substitute_aliases(left, aliases);
            substitute_aliases(right, aliases);
        }
        Expression::UnaryOp { expr: inner, .. } => substitute_aliases(inner, aliases),
        Expression::FunctionCall { args, .. } => {
            for arg in args {
                substitute_aliases(arg, aliases);
            }
        }
        _ => {}
    }
}
