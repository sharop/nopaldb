// Claves reservadas de NQL frente a propiedades homónimas (#495).
//
// `n.id` y `n.label` (en una arista `r.id`, `r.type` y `r.edge_type`) son
// el id, la etiqueta y el tipo del sistema. Una propiedad guardada con ese
// nombre se lee con `prop(n, 'label')`.
//
// Diseño:
//   * El parser reescribe `prop(n, 'k')` como `Expression::Property` con la
//     clave marcada (`stored_ref`). Toda la consulta (proyección, where,
//     group by, order by, update, delete) sigue viendo una propiedad, así
//     que no hay una función nueva que cada camino deba conocer: los que
//     leen valores pasan por `node_value`/`edge_value`, que quitan la marca.
//   * La marca lleva inicio y fin (`\u{1}k\u{2}`): una clave puede tener
//     cualquier carácter, y `public_text` necesita saber dónde acaba para
//     escribir `prop(n, 'k')` en columnas, EXPLAIN y mensajes.
//   * `all(n)` y `*` ponen el id y la etiqueta del sistema en `n.id` y
//     `n.label`, y la propiedad homónima en la columna `prop(n, 'label')`,
//     el mismo nombre con el que se lee.
//   * En línea (`(n {label: 'x'})`) una clave reservada es un error en
//     `find`, `update`, `delete` y `exists`: hasta 0.11.15 leía la propiedad
//     mientras `n.label` leía el sistema. No pasó a leer el sistema porque
//     una consulta que hoy funciona devolvería 0 filas sin avisar. `add` y
//     `upsert` quedan fuera: su literal son las propiedades a escribir.

use std::borrow::Cow;

use crate::error::{NopalError, Result};
use crate::query::nql::parser::ast::{
    Expression, Pattern, PatternElement, Query, Statement,
};
use crate::types::{Edge, Node, PropertyValue};

const MARK_START: char = '\u{1}';
const MARK_END: char = '\u{2}';

/// Claves que en un nodo son del sistema.
pub(crate) const NODE_RESERVED: &[&str] = crate::graph::reserved_keys::NODE_RESERVED_KEYS;
/// Claves que en una arista son del sistema.
pub(crate) const EDGE_RESERVED: &[&str] = crate::graph::reserved_keys::EDGE_RESERVED_KEYS;

/// La clave interna con la que `prop(v, 'key')` lee la propiedad guardada.
pub(crate) fn stored_ref(key: &str) -> String {
    format!("{MARK_START}{key}{MARK_END}")
}

/// La propiedad guardada que nombra `property`: sin la marca si la tiene.
pub(crate) fn stored_key(property: &str) -> &str {
    property
        .strip_prefix(MARK_START)
        .and_then(|p| p.strip_suffix(MARK_END))
        .unwrap_or(property)
}

/// Si `property` viene de `prop(v, ...)`.
pub(crate) fn is_stored_ref(property: &str) -> bool {
    property.starts_with(MARK_START) && property.ends_with(MARK_END)
}

/// El valor de `property` en `node`: `""`/`id` y `label` del sistema, y
/// la propiedad guardada en lo demás (también en `prop(n, 'label')`).
pub(crate) fn node_value(node: &Node, property: &str) -> Option<PropertyValue> {
    match property {
        "" | "id" => Some(PropertyValue::String(node.id.to_string())),
        "label" => Some(PropertyValue::String(node.label.clone())),
        p => node.properties.get(stored_key(p)).cloned(),
    }
}

/// El valor de `property` en `edge`: `""`/`id` y `type`/`edge_type` del
/// sistema, y la propiedad guardada en lo demás.
pub(crate) fn edge_value(edge: &Edge, property: &str) -> Option<PropertyValue> {
    match property {
        "" | "id" => Some(PropertyValue::String(edge.id.to_string())),
        "type" | "edge_type" => Some(PropertyValue::String(edge.edge_type.clone())),
        p => edge.properties.get(stored_key(p)).cloned(),
    }
}

/// Las claves de `all(var)` para un nodo: id y etiqueta del sistema, cada
/// propiedad con su nombre, y las reservadas en `prop(var, 'k')`.
pub(crate) fn node_columns(var: &str, node: &Node) -> Vec<(String, PropertyValue)> {
    let mut out = Vec::with_capacity(node.properties.len() + 2);
    out.push((format!("{var}.id"), PropertyValue::String(node.id.to_string())));
    out.push((format!("{var}.label"), PropertyValue::String(node.label.clone())));
    for (key, value) in &node.properties {
        let column = if NODE_RESERVED.contains(&key.as_str()) {
            format!("{var}.{}", stored_ref(key))
        } else {
            format!("{var}.{key}")
        };
        out.push((column, value.clone()));
    }
    out
}

/// Las claves de `all(var)` para una arista (ver [`node_columns`]).
pub(crate) fn edge_columns(var: &str, edge: &Edge) -> Vec<(String, PropertyValue)> {
    let mut out = Vec::with_capacity(edge.properties.len() + 2);
    out.push((format!("{var}.id"), PropertyValue::String(edge.id.to_string())));
    out.push((format!("{var}.type"), PropertyValue::String(edge.edge_type.clone())));
    for (key, value) in &edge.properties {
        let column = if EDGE_RESERVED.contains(&key.as_str()) {
            format!("{var}.{}", stored_ref(key))
        } else {
            format!("{var}.{key}")
        };
        out.push((column, value.clone()));
    }
    out
}

/// `text` con cada `var.<marca>k<marca>` escrito como `prop(var, 'k')`:
/// el nombre de columna y el texto de EXPLAIN o de un error.
pub(crate) fn public_text(text: &str) -> Cow<'_, str> {
    if !text.contains(MARK_START) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 8);
    let mut rest = text;
    while let Some(start) = rest.find(MARK_START) {
        let before = &rest[..start];
        // `before` acaba en `var.`: la variable son los caracteres de
        // identificador justo antes del punto.
        let Some(head) = before.strip_suffix('.') else {
            out.push_str(&rest[..start + MARK_START.len_utf8()]);
            rest = &rest[start + MARK_START.len_utf8()..];
            continue;
        };
        let var_start = head
            .char_indices()
            .rev()
            .take_while(|(_, c)| c.is_alphanumeric() || *c == '_')
            .last()
            .map_or(head.len(), |(i, _)| i);
        let after = &rest[start + MARK_START.len_utf8()..];
        let Some(end) = after.find(MARK_END) else {
            out.push_str(rest);
            return Cow::Owned(out);
        };
        out.push_str(&head[..var_start]);
        let var = &head[var_start..];
        let key = after[..end].replace('\'', "\\'");
        out.push_str(&format!("prop({var}, '{key}')"));
        rest = &after[end + MARK_END.len_utf8()..];
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// Claves reservadas que una sentencia de escritura nombra como propiedades:
/// las del literal de `add` y `upsert`, y el destino de cada asignación de
/// `set` (en `update` y `upsert`), según la variable sea un nodo o una
/// arista del patrón. Las demás sentencias no escriben propiedades.
pub(crate) fn reserved_writes(statement: &Statement) -> crate::graph::reserved_keys::ReservedKeyWrites {
    let mut w = crate::graph::reserved_keys::ReservedKeyWrites::new();
    let (pattern, assignments, literal) = match statement {
        Statement::Add(add) => (&add.pattern, &[][..], true),
        Statement::Upsert(ups) => (&ups.pattern, &ups.assignments[..], true),
        Statement::Update(upd) => (&upd.pattern, &upd.assignments[..], false),
        _ => return w,
    };
    let mut edge_vars = Vec::new();
    for element in &pattern.elements {
        match element {
            PatternElement::Node(n) if literal => n.properties.keys().for_each(|k| w.note_node_key(k)),
            PatternElement::Relationship(r) => {
                if literal {
                    r.properties.keys().for_each(|k| w.note_edge_key(k));
                }
                edge_vars.extend(r.variable.as_deref());
            }
            PatternElement::Node(_) => {}
        }
    }
    for a in assignments {
        if edge_vars.contains(&a.variable.as_str()) {
            w.note_edge_key(&a.property);
        } else {
            w.note_node_key(&a.property);
        }
    }
    w
}

/// Rechaza las claves reservadas en línea en los patrones que filtran:
/// los de `find`, `update`, `delete` y los de `exists(...)` en cualquier
/// expresión. `add` y `upsert` escriben su literal y quedan fuera.
pub(crate) fn check_inline_reserved(statement: &Statement) -> Result<()> {
    match statement {
        Statement::Query(q) => check_query(q),
        Statement::Delete(d) => {
            check_pattern(&d.pattern)?;
            if let Some(w) = &d.filter {
                check_expr(&w.condition)?;
            }
            Ok(())
        }
        Statement::Update(u) => {
            check_pattern(&u.pattern)?;
            if let Some(w) = &u.filter {
                check_expr(&w.condition)?;
            }
            for a in &u.assignments {
                check_expr(&a.value)?;
            }
            Ok(())
        }
        Statement::Explain(inner) | Statement::Profile(inner) => check_inline_reserved(inner),
        Statement::Sketch(s) => check_inline_reserved(&s.operation),
        _ => Ok(()),
    }
}

fn check_query(q: &Query) -> Result<()> {
    for p in &q.from.patterns {
        check_pattern(p)?;
    }
    for e in crate::query::nql::validator::query_expressions(q) {
        check_expr(e)?;
    }
    Ok(())
}

fn check_pattern(pattern: &Pattern) -> Result<()> {
    for element in &pattern.elements {
        let (var, props, reserved, what) = match element {
            PatternElement::Node(n) => (n.variable.as_deref(), &n.properties, NODE_RESERVED, "node"),
            PatternElement::Relationship(r) => (r.variable.as_deref(), &r.properties, EDGE_RESERVED, "relationship"),
        };
        let mut keys: Vec<&String> = props.keys().filter(|k| reserved.contains(&k.as_str())).collect();
        keys.sort();
        if let Some(key) = keys.first() {
            let v = var.unwrap_or("x");
            let name_it = if var.is_none() { format!(" (give the {what} a variable, e.g. `{v}`)") } else { String::new() };
            return Err(NopalError::SemanticError(format!(
                "`{{{key}: ...}}` in a {what} pattern is ambiguous: `{v}.{key}` is the {what}'s own {sys}, \
                 not a property. To match a stored property named `{key}`, write \
                 `where prop({v}, '{key}') = ...`{name_it}",
                sys = system_name(key),
            )));
        }
    }
    Ok(())
}

fn system_name(key: &str) -> &'static str {
    match key {
        "id" => "id",
        "label" => "label",
        _ => "type",
    }
}

fn check_expr(expr: &Expression) -> Result<()> {
    match expr {
        Expression::Exists(e) => check_pattern(&e.pattern),
        Expression::BinaryOp { left, right, .. } => {
            check_expr(left)?;
            check_expr(right)
        }
        Expression::UnaryOp { expr, .. } => check_expr(expr),
        Expression::FunctionCall { args, .. } => args.iter().try_for_each(check_expr),
        Expression::NamedArg { value, .. } => check_expr(value),
        Expression::Literal(_) | Expression::Property { .. } | Expression::Wildcard => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_text_names_the_stored_reads() {
        let k = stored_ref("label");
        assert_eq!(public_text(&format!("n.{k}")), "prop(n, 'label')");
        assert_eq!(
            public_text(&format!("n.{k} = \"Acme\" AND m.nombre = 1")),
            "prop(n, 'label') = \"Acme\" AND m.nombre = 1"
        );
        let odd = stored_ref("a.b c");
        assert_eq!(public_text(&format!("x_1.{odd}")), "prop(x_1, 'a.b c')");
        assert_eq!(public_text("n.label"), "n.label");
        assert_eq!(stored_key(&k), "label");
        assert_eq!(stored_key("label"), "label");
    }
}
