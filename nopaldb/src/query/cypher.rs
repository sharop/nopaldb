// src/query/cypher.rs
//
//! Cypher de solo lectura, traducido a NQL (feature `cypher`).
//!
//! [`to_nql`] lee una consulta Cypher con el parser `open-cypher` y devuelve
//! el texto NQL equivalente; [`Graph::execute_cypher`](crate::Graph::execute_cypher)
//! ejecuta ese texto con `execute_nql`. El subconjunto es `MATCH … WHERE …
//! RETURN … ORDER BY … SKIP … LIMIT`; todo lo demás (escrituras, `OPTIONAL
//! MATCH`, `WITH`, `UNWIND`, `UNION`, parámetros, funciones sin equivalente)
//! es un error que nombra la parte rechazada. Nada se descarta en silencio.
//!
//! Se traduce a texto NQL y no al AST de NQL: el texto pasa por el mismo
//! parser, validador, planner y ejecutor que una consulta escrita a mano, y
//! la tabla "Cypher aceptado → NQL equivalente" se puede comprobar en los
//! tests (lo que `to_nql` devuelve es exactamente lo que se ejecuta). Armar
//! el AST directamente se saltaría las reglas que hoy viven en el parser de
//! NQL (cuantificadores, literales, `-[]-`) y obligaría a duplicarlas aquí.
//!
//! Diferencias que el traductor no puede cerrar, documentadas en
//! `docs/CYPHER.md`:
//! - `RETURN n` da las columnas de `all(n)` (`n.id`, `n.label` y una por
//!   propiedad), no un objeto nodo.
//! - Una propiedad ausente no es `null` en NQL: `n.x = 1` es falso, y
//!   `NOT n.x = 1` es verdadero, donde Cypher da `null` y descarta la fila.
//! - `(n:Label)` no admite nodos de clase (0.11.5, #411).
//! - Un salto con cuantificador sigue caminos simples (no repite nodos);
//!   Cypher solo no repite relaciones (#545).
//!
//! Lo que sí cierra: en Cypher un `MATCH` no liga la misma relación dos
//! veces, y en NQL dos saltos pueden ligar la misma arista. Por cada par de
//! saltos fijos de un `MATCH` que podrían ligar la misma arista, el
//! traductor agrega `r1.id <> r2.id` (#545); ver [`Translator::distinct_edges`].

use open_cypher::ast::{
    BinaryOperator, ClauseKind, Expr, ExprKind, IntegerRadix, IsPredicate, LabelExpression,
    LabelExpressionKind, LiteralKind, NodePattern, PathFactorKind, PatternPart, ProjectionClause,
    ProjectionItemKind, QuantifierKind, QueryKind, RelationshipDirection, RelationshipPattern,
    SetQuantifier, SortDirection, StatementKind, UnaryOperator,
};
use open_cypher::Span;

use crate::error::{NopalError, Result};

/// Traduce una consulta Cypher de solo lectura a NQL.
///
/// ```
/// let nql = nopaldb::query::cypher::to_nql(
///     "MATCH (p:Persona)-[:CONOCE]->(q) WHERE p.edad > 30 RETURN q.nombre LIMIT 5",
/// ).unwrap();
/// assert_eq!(nql, "find q.nombre from (p:Persona)-[:CONOCE]->(q) where p.edad > 30 limit 5");
/// ```
pub fn to_nql(cypher: &str) -> Result<String> {
    Translator { src: cypher }.query()
}

struct Translator<'a> {
    src: &'a str,
}

/// Lo que los `MATCH` aportan: patrones y condiciones (su `WHERE` y los
/// `WHERE` dentro de los patrones).
#[derive(Default)]
struct Matched {
    patterns: Vec<String>,
    conditions: Vec<String>,
    /// Las variables que escribió el usuario, en orden de aparición: lo que
    /// `RETURN *` devuelve cuando hay nombres generados.
    variables: Vec<String>,
    /// Si alguna relación recibió un nombre generado (`*` lo mostraría).
    generated: bool,
}

/// Un salto fijo de un `MATCH` (sin cuantificador): su variable y sus tipos
/// (`None` = cualquier tipo).
struct FixedHop {
    variable: Option<String>,
    types: Option<Vec<String>>,
}

impl Translator<'_> {
    fn text(&self, span: Span) -> &str {
        span.text(self.src).unwrap_or("").trim()
    }

    /// Error para una parte que no se soporta: cita el texto de la consulta.
    fn unsupported(&self, what: &str, span: Span) -> NopalError {
        NopalError::QueryParseError(format!(
            "Cypher: {what} is not supported (only MATCH … WHERE … RETURN … ORDER BY … SKIP … LIMIT): `{}`",
            self.text(span)
        ))
    }

    fn query(&self) -> Result<String> {
        let parsed = open_cypher::parse(self.src)
            .map_err(|e| NopalError::QueryParseError(format!("Cypher: {}", e.render(self.src))))?;
        let [statement] = parsed.program.statements.as_slice() else {
            return Err(NopalError::QueryParseError("Cypher: one statement per query".into()));
        };
        let StatementKind::Query(query) = &statement.kind else {
            return Err(self.unsupported("this statement", statement.span));
        };
        if let Some(mode) = &query.mode {
            return Err(self.unsupported("EXPLAIN/PROFILE", mode.span));
        }
        let QueryKind::Regular(regular) = &query.query.kind else {
            return Err(self.unsupported("this query", query.query.span));
        };
        if let Some(union) = regular.unions.first() {
            return Err(self.unsupported("UNION", union.operator.span));
        }

        let clauses = &regular.head.kind.clauses;
        let mut matched = Matched::default();
        let mut taken = words(self.src);
        let mut projection = None;
        for (i, clause) in clauses.iter().enumerate() {
            match &clause.kind {
                ClauseKind::Match(m) if projection.is_none() => {
                    if m.optional {
                        return Err(self.unsupported("OPTIONAL MATCH", clause.span));
                    }
                    if m.mode.is_some() || !m.hints.is_empty() {
                        return Err(self.unsupported("MATCH modes and hints", clause.span));
                    }
                    let (mut names, distinct) = self.distinct_edges(&m.pattern.parts, &mut taken)?;
                    matched.generated |= names.iter().any(Option::is_some);
                    let mut names = names.drain(..);
                    for part in &m.pattern.parts {
                        let pattern = self.pattern(part, &mut names, &mut matched)?;
                        matched.patterns.push(pattern);
                    }
                    if let Some(w) = &m.where_clause {
                        matched.conditions.push(self.expr(w)?);
                    }
                    if let Some(distinct) = distinct {
                        matched.conditions.push(distinct);
                    }
                }
                ClauseKind::Return(r) if i + 1 == clauses.len() && !matched.patterns.is_empty() => {
                    projection = Some(&r.projection);
                }
                ClauseKind::Return(_) => {
                    return Err(self.unsupported("RETURN without a MATCH before it", clause.span));
                }
                ClauseKind::Match(_) => return Err(self.unsupported("MATCH after RETURN", clause.span)),
                ClauseKind::Create(_)
                | ClauseKind::Insert(_)
                | ClauseKind::Merge(_)
                | ClauseKind::Delete(_)
                | ClauseKind::Set(_)
                | ClauseKind::Remove(_)
                | ClauseKind::Foreach(_)
                | ClauseKind::LoadCsv(_) => {
                    return Err(NopalError::QueryParseError(format!(
                        "Cypher: read-only; writes go through NQL (add/update/delete/upsert): `{}`",
                        self.text(clause.span)
                    )));
                }
                ClauseKind::With(_) => return Err(self.unsupported("WITH", clause.span)),
                ClauseKind::Unwind(_) => return Err(self.unsupported("UNWIND", clause.span)),
                ClauseKind::Call(_) => return Err(self.unsupported("CALL", clause.span)),
                _ => return Err(self.unsupported("this clause", clause.span)),
            }
        }
        let Some(projection) = projection else {
            return Err(NopalError::QueryParseError("Cypher: the query must end with RETURN".into()));
        };

        let mut nql = format!("find {} from {}", self.projection(projection, &matched)?, matched.patterns.join(", "));
        match matched.conditions.as_slice() {
            [] => {}
            [one] => nql.push_str(&format!(" where {one}")),
            many => {
                let joined: Vec<String> = many.iter().map(|c| format!("({c})")).collect();
                nql.push_str(&format!(" where {}", joined.join(" and ")));
            }
        }
        nql.push_str(&self.tail(projection)?);
        Ok(nql)
    }

    // ── RETURN ────────────────────────────────────────────────────────

    fn projection(&self, p: &ProjectionClause, matched: &Matched) -> Result<String> {
        let aggregates = p.items.iter().any(|i| match &i.kind {
            ProjectionItemKind::Expression { expression, .. } => has_aggregate(expression),
            _ => false,
        });
        let mut items = Vec::with_capacity(p.items.len());
        for item in &p.items {
            items.push(match &item.kind {
                // `*` de NQL también daría las relaciones con nombre
                // generado: se nombran las variables del usuario.
                ProjectionItemKind::Wildcard if matched.generated => {
                    if matched.variables.is_empty() {
                        return Err(self.unsupported("RETURN * without variables", item.span));
                    }
                    let all: Vec<String> = matched.variables.iter().map(|v| format!("all({v})")).collect();
                    all.join(", ")
                }
                ProjectionItemKind::Wildcard => "*".to_string(),
                ProjectionItemKind::Expression { expression, alias } => {
                    let alias = alias.as_ref().map(|a| self.identifier(&a.kind.text, a.span)).transpose()?;
                    match (&expression.kind, alias) {
                        // `RETURN n`: las columnas del nodo; NQL no tiene un
                        // valor "nodo" con alias.
                        (ExprKind::Variable(_), None) if aggregates => {
                            return Err(self.unsupported(
                                "a whole node next to an aggregate (group by its properties instead)",
                                item.span,
                            ));
                        }
                        (ExprKind::Variable(v), None) => format!("all({})", self.identifier(&v.kind.text, v.span)?),
                        (ExprKind::Variable(_), Some(_)) => {
                            return Err(self.unsupported("an alias on a whole node or relationship", item.span));
                        }
                        (_, None) => self.expr(expression)?,
                        (_, Some(a)) => format!("{} as {a}", self.expr(expression)?),
                    }
                }
                _ => return Err(self.unsupported("this projection", item.span)),
            });
        }
        let distinct = match p.quantifier.as_ref().map(|q| &q.kind) {
            Some(SetQuantifier::Distinct) => "distinct ",
            _ => "",
        };
        Ok(format!("{distinct}{}", items.join(", ")))
    }

    /// `ORDER BY`, `SKIP`/`OFFSET` y `LIMIT`.
    fn tail(&self, p: &ProjectionClause) -> Result<String> {
        let mut out = String::new();
        if let Some(order) = &p.order_by {
            let mut items = Vec::with_capacity(order.items.len());
            for item in &order.items {
                if item.nulls.is_some() {
                    return Err(self.unsupported("NULLS FIRST/LAST", item.span));
                }
                let dir = match item.direction.as_ref().map(|d| &d.kind) {
                    Some(SortDirection::Descending) => " desc",
                    _ => "",
                };
                items.push(format!("{}{dir}", self.expr(&item.expression)?));
            }
            out.push_str(&format!(" order by {}", items.join(", ")));
        }
        let skip = match (&p.skip, &p.offset) {
            (Some(e), None) | (None, Some(e)) => Some(self.count(e)?),
            (None, None) => None,
            (Some(_), Some(e)) => return Err(self.unsupported("SKIP and OFFSET together", e.span)),
        };
        match (&p.limit, skip) {
            (Some(limit), skip) => {
                out.push_str(&format!(" limit {}", self.count(limit)?));
                if let Some(skip) = skip {
                    out.push_str(&format!(" offset {skip}"));
                }
            }
            // NQL no tiene `offset` sin `limit`, y un tope inventado
            // cambiaría el resultado.
            (None, Some(_)) => return Err(self.unsupported("SKIP without LIMIT", p.span)),
            (None, None) => {}
        }
        Ok(out)
    }

    /// Un entero literal no negativo (`SKIP`, `LIMIT`).
    fn count(&self, e: &Expr) -> Result<u64> {
        if let ExprKind::Literal(lit) = &e.kind
            && let LiteralKind::Integer(i) = &lit.kind
            && let Some(n) = integer(&i.text, &i.radix).and_then(|n| u64::try_from(n).ok())
        {
            return Ok(n);
        }
        Err(self.unsupported("a non-literal SKIP/LIMIT", e.span))
    }

    // ── MATCH ─────────────────────────────────────────────────────────

    /// Las relaciones de un `MATCH` que no pueden ligar la misma arista.
    ///
    /// En Cypher un `MATCH` no liga la misma relación dos veces; en NQL dos
    /// saltos de un patrón, o dos patrones de un `from`, sí pueden. Por cada
    /// par de saltos fijos de la cláusula que podrían ligar la misma arista
    /// (tipos que se cruzan, o alguno sin tipo) se pide `a.id <> b.id`. Los
    /// pares de tipos disjuntos no lo necesitan, y así la traducción de esas
    /// consultas no cambia. Entre dos cláusulas `MATCH` no hay restricción,
    /// como en Cypher.
    ///
    /// Devuelve, por cada relación del `MATCH` en orden, el nombre generado
    /// que debe llevar (`Some` solo si no tiene variable y entra en un par),
    /// y la condición. Un salto con cuantificador no tiene variable en NQL ni
    /// forma de pedir que no comparta arista: sigue caminos simples, que no
    /// repiten nodos (documentado en `docs/CYPHER.md`).
    fn distinct_edges(
        &self,
        parts: &[PatternPart],
        taken: &mut std::collections::HashSet<String>,
    ) -> Result<(Vec<Option<String>>, Option<String>)> {
        // Por relación: el índice de su salto fijo, o `None` si tiene cuantificador.
        let mut slots: Vec<Option<usize>> = Vec::new();
        let mut hops: Vec<FixedHop> = Vec::new();
        for part in parts {
            for factor in &part.kind.path.kind.factors {
                let PathFactorKind::Relationship(r) = &factor.kind else { continue };
                if r.legacy_quantifier.is_some() || r.graph_quantifier.is_some() {
                    slots.push(None);
                    continue;
                }
                let variable = r.variable.as_ref().map(|v| v.kind.text.clone());
                if let Some(v) = &variable
                    && hops.iter().any(|h| h.variable.as_ref() == Some(v))
                {
                    return Err(NopalError::QueryParseError(format!(
                        "Cypher: relationship variable `{v}` is used twice in one MATCH, \
                         where a relationship is bound once: `{}`",
                        self.text(factor.span)
                    )));
                }
                let types = r.labels.as_ref().map(|l| self.rel_types(l)).transpose()?;
                slots.push(Some(hops.len()));
                hops.push(FixedHop { variable, types });
            }
        }
        let overlap = |a: &FixedHop, b: &FixedHop| match (&a.types, &b.types) {
            (Some(x), Some(y)) => x.iter().any(|t| y.contains(t)),
            _ => true,
        };
        let mut pairs = Vec::new();
        for i in 0..hops.len() {
            for j in i + 1..hops.len() {
                if overlap(&hops[i], &hops[j]) {
                    pairs.push((i, j));
                }
            }
        }
        let mut names: Vec<Option<String>> = vec![None; hops.len()];
        for &(i, j) in &pairs {
            for k in [i, j] {
                if hops[k].variable.is_none() && names[k].is_none() {
                    names[k] = Some(fresh(taken));
                }
            }
        }
        let name = |k: usize| names[k].clone().or_else(|| hops[k].variable.clone()).unwrap_or_default();
        let distinct: Vec<String> = pairs.iter().map(|&(i, j)| format!("{}.id <> {}.id", name(i), name(j))).collect();
        let per_relationship = slots.into_iter().map(|s| s.and_then(|k| names[k].clone())).collect();
        Ok((per_relationship, (!distinct.is_empty()).then(|| distinct.join(" and "))))
    }

    fn pattern(
        &self,
        part: &PatternPart,
        names: &mut impl Iterator<Item = Option<String>>,
        matched: &mut Matched,
    ) -> Result<String> {
        if part.kind.binding.is_some() {
            return Err(self.unsupported("a path variable (`p = …`)", part.span));
        }
        if part.kind.selector.is_some() {
            return Err(self.unsupported("a path selector", part.span));
        }
        let mut out = String::new();
        for factor in &part.kind.path.kind.factors {
            match &factor.kind {
                PathFactorKind::Node(n) => out.push_str(&self.node(n, factor.span, matched)?),
                PathFactorKind::Relationship(r) => {
                    let name = names.next().flatten();
                    out.push_str(&self.relationship(r, factor.span, name, matched)?);
                }
                PathFactorKind::LegacyShortest { .. } => {
                    return Err(NopalError::QueryParseError(format!(
                        "Cypher: shortestPath is not supported; NQL has `find path(a, b) from (a), (b) where …`: `{}`",
                        self.text(factor.span)
                    )));
                }
                _ => return Err(self.unsupported("this pattern", factor.span)),
            }
        }
        Ok(out)
    }

    fn node(&self, n: &NodePattern, span: Span, matched: &mut Matched) -> Result<String> {
        let conditions = &mut matched.conditions;
        let mut out = String::from("(");
        if let Some(v) = &n.variable {
            let v = self.identifier(&v.kind.text, v.span)?;
            if !matched.variables.contains(&v) {
                matched.variables.push(v.clone());
            }
            out.push_str(&v);
        }
        if let Some(labels) = &n.labels {
            match &labels.kind {
                LabelExpressionKind::Name(l) => {
                    out.push(':');
                    out.push_str(&self.identifier(&l.kind.text, l.span)?);
                }
                _ => return Err(self.unsupported("a node with several labels or a label expression", labels.span)),
            }
        }
        if let Some(props) = &n.properties {
            let var = n.variable.as_ref().map(|v| v.kind.text.as_str());
            out.push_str(&self.property_map(props, var, crate::query::nql::reserved::NODE_RESERVED, conditions)?);
        }
        if let Some(w) = &n.where_clause {
            if n.variable.is_none() {
                return Err(self.unsupported("WHERE in a node without a variable", span));
            }
            conditions.push(self.expr(w)?);
        }
        out.push(')');
        Ok(out)
    }

    /// `generated`: el nombre que lleva una relación sin variable que
    /// [`Self::distinct_edges`] necesita nombrar.
    fn relationship(
        &self,
        r: &RelationshipPattern,
        span: Span,
        generated: Option<String>,
        matched: &mut Matched,
    ) -> Result<String> {
        let conditions = &mut matched.conditions;
        let mut inner = String::new();
        if let Some(v) = &r.variable {
            let v = self.identifier(&v.kind.text, v.span)?;
            if !matched.variables.contains(&v) {
                matched.variables.push(v.clone());
            }
            inner.push_str(&v);
        } else if let Some(g) = generated {
            inner.push_str(&g);
        }
        if let Some(labels) = &r.labels {
            inner.push(':');
            inner.push_str(&self.rel_types(labels)?.join("|"));
        }
        if let Some(props) = &r.properties {
            let var = r.variable.as_ref().map(|v| v.kind.text.as_str());
            inner.push_str(&self.property_map(props, var, crate::query::nql::reserved::EDGE_RESERVED, conditions)?);
        }
        if let Some(w) = &r.where_clause {
            if r.variable.is_none() {
                return Err(self.unsupported("WHERE in a relationship without a variable", span));
            }
            conditions.push(self.expr(w)?);
        }
        let quantifier = match (&r.legacy_quantifier, &r.graph_quantifier) {
            (None, None) => String::new(),
            (Some(q), None) | (None, Some(q)) => {
                if r.variable.is_some() {
                    // En Cypher la variable sería la lista de aristas.
                    return Err(self.unsupported("a variable on a variable-length relationship", span));
                }
                let (min, max) = match &q.kind {
                    QuantifierKind::Fixed(n) => (bound(n), bound(n)),
                    QuantifierKind::Range { lower, upper: Some(upper) } => {
                        (lower.as_deref().map_or(Some(1), bound), bound(upper))
                    }
                    _ => (None, None),
                };
                match (min, max) {
                    // NQL exige al menos un salto y un tope (Path Queries F1).
                    (Some(min), Some(max)) if min >= 1 && min <= max => format!("{{{min},{max}}}"),
                    _ => {
                        return Err(self.unsupported(
                            "this length (NQL needs at least 1 hop and an upper bound, e.g. *1..3)",
                            q.span,
                        ));
                    }
                }
            }
            (Some(_), Some(q)) => return Err(self.unsupported("two quantifiers", q.span)),
        };
        let body = if inner.is_empty() { String::new() } else { format!("[{inner}]") };
        Ok(match r.direction.kind {
            RelationshipDirection::Right => format!("-{}->{quantifier}", if body.is_empty() { "[]" } else { &body }),
            RelationshipDirection::Left => format!("<-{}-{quantifier}", if body.is_empty() { "[]" } else { &body }),
            RelationshipDirection::Undirected | RelationshipDirection::Both => {
                format!("-{}-{quantifier}", if body.is_empty() { "[]" } else { &body })
            }
            _ => return Err(self.unsupported("this direction", r.direction.span)),
        })
    }

    /// `:A` o `:A|B` (también `:A|:B`).
    fn rel_types(&self, labels: &LabelExpression) -> Result<Vec<String>> {
        match &labels.kind {
            LabelExpressionKind::Name(l) => Ok(vec![self.identifier(&l.kind.text, l.span)?]),
            LabelExpressionKind::Or(alternatives) => {
                let mut out = Vec::new();
                for a in alternatives {
                    out.extend(self.rel_types(a)?);
                }
                Ok(out)
            }
            _ => Err(self.unsupported("this relationship type expression", labels.span)),
        }
    }

    /// `{k: literal, …}` dentro de un patrón: NQL solo admite literales.
    ///
    /// En Cypher `{id: 'x'}` es siempre la propiedad; en NQL `id`, `label` y
    /// `type` en línea son un error porque `n.id` es el id del nodo (#495).
    /// Esas claves salen como `prop(var, 'k') = literal` en el WHERE, lo que
    /// exige una variable.
    fn property_map(
        &self,
        props: &Expr,
        variable: Option<&str>,
        reserved: &[&str],
        conditions: &mut Vec<String>,
    ) -> Result<String> {
        let ExprKind::Map(entries) = &props.kind else {
            return Err(self.unsupported("a property map that is not a literal map", props.span));
        };
        let mut items = Vec::with_capacity(entries.len());
        for entry in entries {
            let value = self.literal(&entry.value).ok_or_else(|| {
                self.unsupported("a non-literal value in a pattern property map", entry.value.span)
            })?;
            let key = &entry.key.kind.text;
            if reserved.contains(&key.as_str()) {
                let Some(var) = variable else {
                    return Err(NopalError::QueryParseError(format!(
                        "Cypher: `{key}` in a pattern map needs a variable on that node or relationship \
                         (NQL reads it as prop(var, '{key}')): `{}`",
                        self.text(props.span)
                    )));
                };
                let var = self.identifier(var, props.span)?;
                conditions.push(format!("prop({var}, '{}') = {value}", key.replace('\'', "\\'")));
                continue;
            }
            items.push(format!("{}: {value}", self.identifier(key, entry.key.span)?));
        }
        if items.is_empty() {
            return Ok(String::new());
        }
        Ok(format!(" {{{}}}", items.join(", ")))
    }

    // ── Expresiones ───────────────────────────────────────────────────

    fn expr(&self, e: &Expr) -> Result<String> {
        if let Some(lit) = self.literal(e) {
            return Ok(lit);
        }
        match &e.kind {
            ExprKind::Variable(v) => self.identifier(&v.kind.text, v.span),
            ExprKind::Property { expression, key } => match &expression.kind {
                ExprKind::Variable(v) => Ok(format!(
                    "{}.{}",
                    self.identifier(&v.kind.text, v.span)?,
                    self.identifier(&key.kind.text, key.span)?
                )),
                _ => Err(self.unsupported("a property of something that is not a variable", e.span)),
            },
            ExprKind::Parenthesized(inner) => self.expr(inner),
            ExprKind::Unary { operator, operand } => match operator.kind {
                UnaryOperator::Not => Ok(format!("!({})", self.expr(operand)?)),
                UnaryOperator::Minus => Ok(format!("-{}", self.operand(operand)?)),
                UnaryOperator::Plus => self.expr(operand),
                _ => Err(self.unsupported("this operator", operator.span)),
            },
            ExprKind::Binary { left, operator, right } => {
                let op = match operator.kind {
                    BinaryOperator::Or => "or",
                    BinaryOperator::And => "and",
                    BinaryOperator::Equal => "=",
                    BinaryOperator::NotEqual => "!=",
                    BinaryOperator::Less => "<",
                    BinaryOperator::LessEqual => "<=",
                    BinaryOperator::Greater => ">",
                    BinaryOperator::GreaterEqual => ">=",
                    BinaryOperator::Add => "+",
                    BinaryOperator::Subtract => "-",
                    BinaryOperator::Multiply => "*",
                    BinaryOperator::Divide => "/",
                    BinaryOperator::Remainder => "%",
                    BinaryOperator::Contains => "contains",
                    BinaryOperator::StartsWith => "starts with",
                    BinaryOperator::EndsWith => "ends with",
                    BinaryOperator::In => {
                        let list = self.literal(right).filter(|l| l.starts_with('['));
                        let Some(list) = list else {
                            return Err(self.unsupported("IN with something other than a literal list", right.span));
                        };
                        return Ok(format!("{} in {list}", self.operand(left)?));
                    }
                    _ => return Err(self.unsupported("this operator", operator.span)),
                };
                Ok(format!("{} {op} {}", self.operand(left)?, self.operand(right)?))
            }
            // Una propiedad ausente no es `= null` en NQL, pero sí falla
            // `!= null`: `IS NOT NULL` es `!= null` e `IS NULL` su negación.
            ExprKind::Is { expression, negated, predicate: IsPredicate::Null } => {
                let x = self.operand(expression)?;
                Ok(if *negated { format!("{x} != null") } else { format!("!({x} != null)") })
            }
            ExprKind::Function(f) => self.function(e, f),
            // `WHERE (a)-[:R]->(:L)` y `WHERE NOT (a)-[:R]->(:L)`: un patrón
            // como condición es `exists(...)` en NQL (#489).
            ExprKind::Pattern(p) => self.exists_pattern(p, e.span),
            ExprKind::Subquery(sq) => self.exists_subquery(e, sq),
            ExprKind::Parameter(_) => Err(self.unsupported("a parameter", e.span)),
            _ => Err(self.unsupported("this expression", e.span)),
        }
    }

    /// Un patrón usado como condición: `exists(patrón)` en NQL. Un salto, sin
    /// `WHERE` dentro; el validador de NQL nombra los demás límites.
    fn exists_pattern(&self, p: &open_cypher::ast::Pattern, span: Span) -> Result<String> {
        let [part] = p.parts.as_slice() else {
            return Err(self.unsupported("a pattern with several parts as a condition", span));
        };
        // Un solo salto: no hay par de relaciones que separar, y las
        // variables del patrón son las de fuera (no cuentan para `RETURN *`).
        let mut inner = Matched::default();
        let pattern = self.pattern(part, &mut std::iter::empty(), &mut inner)?;
        if !inner.conditions.is_empty() {
            return Err(self.unsupported("WHERE inside a pattern used as a condition", span));
        }
        Ok(format!("exists({pattern})"))
    }

    /// `EXISTS { (a)-[:R]->(:L) }` (o `EXISTS { MATCH … }`) con un solo
    /// patrón y sin `WHERE`. `COUNT { }` y `COLLECT { }` no tienen equivalente.
    fn exists_subquery(&self, e: &Expr, sq: &open_cypher::ast::SubqueryExpression) -> Result<String> {
        if !matches!(sq.kind.kind, open_cypher::ast::SubqueryExpressionKind::Exists) {
            return Err(self.unsupported("COUNT { … } and COLLECT { … }", e.span));
        }
        let QueryKind::Regular(regular) = &sq.query.kind else {
            return Err(self.unsupported("this EXISTS subquery", e.span));
        };
        if !regular.unions.is_empty() {
            return Err(self.unsupported("UNION inside EXISTS", e.span));
        }
        match regular.head.kind.clauses.as_slice() {
            [clause] => match &clause.kind {
                ClauseKind::Match(m) if !m.optional && m.mode.is_none() && m.hints.is_empty() => {
                    if let Some(w) = &m.where_clause {
                        return Err(self.unsupported("WHERE inside EXISTS { … }", w.span));
                    }
                    self.exists_pattern(&m.pattern, e.span)
                }
                _ => Err(self.unsupported("EXISTS { … } with something other than one pattern", e.span)),
            },
            _ => Err(self.unsupported("EXISTS { … } with more than one clause", e.span)),
        }
    }

    /// Un operando de un operador: entre paréntesis si es a su vez una
    /// operación, para no depender de la precedencia de NQL.
    fn operand(&self, e: &Expr) -> Result<String> {
        let mut inner = e;
        while let ExprKind::Parenthesized(x) = &inner.kind {
            inner = x;
        }
        let text = self.expr(inner)?;
        Ok(match &inner.kind {
            ExprKind::Binary { .. } | ExprKind::Is { .. } => format!("({text})"),
            _ => text,
        })
    }

    fn function(&self, e: &Expr, f: &open_cypher::ast::FunctionInvocation) -> Result<String> {
        let [name] = f.name.parts.as_slice() else {
            return Err(self.unsupported("a namespaced function", e.span));
        };
        let name = name.kind.text.to_ascii_lowercase();
        // `count(DISTINCT x)` sí: NQL lo tiene. En los demás agregados no.
        let distinct = match f.quantifier.as_ref().map(|q| &q.kind) {
            None => false,
            Some(SetQuantifier::Distinct) if name == "count" => true,
            Some(_) => return Err(self.unsupported("DISTINCT inside an aggregate other than count", e.span)),
        };
        let var = |f: &open_cypher::ast::FunctionInvocation| match f.arguments.as_slice() {
            [a] => match &a.kind {
                ExprKind::Variable(v) => Some(v.kind.text.clone()),
                _ => None,
            },
            _ => None,
        };
        match name.as_str() {
            "count" | "sum" | "avg" | "min" | "max" => {
                let args = match f.arguments.as_slice() {
                    [a] if matches!(a.kind, ExprKind::Wildcard) && !distinct => "*".to_string(),
                    [a] if distinct => format!("distinct {}", self.expr(a)?),
                    [a] => self.expr(a)?,
                    _ => return Err(self.unsupported("this aggregate call", e.span)),
                };
                Ok(format!("{name}({args})"))
            }
            "id" | "elementid" => match var(f) {
                Some(v) => Ok(format!("{}.id", self.identifier(&v, e.span)?)),
                None => Err(self.unsupported("id() of something that is not a variable", e.span)),
            },
            // `exists((a)-[:R]->())`, la forma vieja de la función.
            "exists" => match f.arguments.as_slice() {
                [a] => match &a.kind {
                    ExprKind::Pattern(p) => self.exists_pattern(p, a.span),
                    _ => Err(self.unsupported("exists() of something that is not a pattern", e.span)),
                },
                _ => Err(self.unsupported("this exists() call", e.span)),
            },
            "type" => match var(f) {
                Some(v) => Ok(format!("{}.type", self.identifier(&v, e.span)?)),
                None => Err(self.unsupported("type() of something that is not a variable", e.span)),
            },
            _ => Err(self.unsupported(&format!("the function `{}`", name), e.span)),
        }
    }

    /// El literal NQL de `e`, si `e` es un literal (o una lista de ellos, o
    /// un número negado).
    fn literal(&self, e: &Expr) -> Option<String> {
        match &e.kind {
            ExprKind::Literal(lit) => match &lit.kind {
                LiteralKind::Null => Some("null".into()),
                LiteralKind::Boolean(b) => Some(b.to_string()),
                LiteralKind::Integer(i) => integer(&i.text, &i.radix).map(|n| n.to_string()),
                LiteralKind::Float(x) => x.text.replace('_', "").parse::<f64>().ok().map(|x| format!("{x:?}")),
                LiteralKind::String(s) => Some(nql_string(&s.value)),
                _ => None,
            },
            ExprKind::List(items) => {
                let items: Option<Vec<String>> = items.iter().map(|i| self.literal(i)).collect();
                Some(format!("[{}]", items?.join(", ")))
            }
            ExprKind::Unary { operator, operand } if operator.kind == UnaryOperator::Minus => {
                match &operand.kind {
                    ExprKind::Literal(l) if matches!(l.kind, LiteralKind::Integer(_) | LiteralKind::Float(_)) => {
                        self.literal(operand).map(|x| format!("-{x}"))
                    }
                    _ => None,
                }
            }
            ExprKind::Parenthesized(inner) => self.literal(inner),
            _ => None,
        }
    }

    /// Un nombre de variable, etiqueta, tipo o propiedad tal como lo acepta
    /// NQL; uno con espacios o símbolos (posible en Cypher con backticks)
    /// no tiene forma en NQL.
    fn identifier(&self, name: &str, span: Span) -> Result<String> {
        let mut chars = name.chars();
        let ok = chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
        if ok {
            Ok(name.to_string())
        } else {
            Err(self.unsupported("this name (NQL names are letters, digits and `_`)", span))
        }
    }
}

/// Las palabras de la consulta (letras, dígitos y `_`): un nombre generado
/// no puede ser ninguna, para no chocar con una variable, una propiedad o
/// una palabra clave.
fn words(src: &str) -> std::collections::HashSet<String> {
    src.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

/// Un nombre `r1`, `r2`, … que no está en `taken`; lo agrega.
fn fresh(taken: &mut std::collections::HashSet<String>) -> String {
    let name = (1..).map(|i| format!("r{i}")).find(|n| !taken.contains(n)).expect("unbounded");
    taken.insert(name.clone());
    name
}

/// Si `e` contiene una llamada a un agregado.
fn has_aggregate(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Function(f) => {
            let aggregate = matches!(
                f.name.parts.as_slice(),
                [n] if ["count", "sum", "avg", "min", "max"].iter().any(|a| n.kind.text.eq_ignore_ascii_case(a))
            );
            aggregate || f.arguments.iter().any(has_aggregate)
        }
        ExprKind::Binary { left, right, .. } => has_aggregate(left) || has_aggregate(right),
        ExprKind::Unary { operand, .. } => has_aggregate(operand),
        ExprKind::Parenthesized(inner) => has_aggregate(inner),
        _ => false,
    }
}

fn integer(text: &str, radix: &IntegerRadix) -> Option<i64> {
    let text = text.replace('_', "");
    match radix {
        IntegerRadix::Decimal => text.parse().ok(),
        IntegerRadix::Hexadecimal => i64::from_str_radix(text.trim_start_matches("0x").trim_start_matches("0X"), 16).ok(),
        IntegerRadix::Octal => i64::from_str_radix(text.trim_start_matches("0o").trim_start_matches("0O"), 8).ok(),
        _ => None,
    }
}

fn bound(text: &str) -> Option<usize> {
    text.replace('_', "").parse().ok()
}

/// Un string NQL entre comillas dobles; NQL reconoce `\"`, `\\`, `\n`, `\r`
/// y `\t`, y todo lo demás va tal cual.
fn nql_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
