//! Qué aristas puede recorrer una operación (#493, desde 0.11.16).
//!
//! [`ExpandOptions::within`](super::ExpandOptions) acota los **nodos** de un
//! recorrido, pero no las aristas: toda arista recorrida que une dos nodos
//! permitidos pasa. Cuando cada relación lleva el dato de su origen (la
//! fuente de la que se extrajo, por ejemplo), quien consulta necesita
//! recorrer solo algunas, aunque los nodos sean comunes. [`EdgeFilter`] lo
//! expresa con dos condiciones que se combinan con AND:
//!
//! - **ids:** solo estas aristas. Se comprueba sobre el id, antes de leer la
//!   arista del storage.
//! - **propiedad ∈ conjunto:** solo aristas cuya propiedad `key` vale uno de
//!   los valores dados. Cuesta poco porque el recorrido ya lee cada arista
//!   antes de mirar el otro extremo. No hay índice de propiedades de arista,
//!   así que una lista de ids obligaría al llamador a mantener su propio
//!   mapa propiedad → aristas; por eso existen las dos formas.
//!
//! **Falla cerrado.** Un conjunto vacío (`ids([])`, `property_in(k, [])`)
//! no deja pasar ninguna arista, y una arista sin la propiedad pedida
//! tampoco pasa. "Sin filtro" se expresa con `None` en las opciones, nunca
//! con un conjunto vacío.
//!
//! La igualdad de valores es la de [`PropertyValue`]: `Int(1)` no es igual a
//! `Float(1.0)`.
//!
//! **Costo.** Los valores de texto y enteros se guardan en conjuntos con
//! hash, así que comprobar una arista no depende de cuántos valores se
//! permitan (una lista de miles de documentos cuesta lo mismo que una de
//! diez). Los demás tipos (flotantes, booleanos, listas, objetos, bytes) se
//! comparan uno por uno: `PropertyValue` no implementa `Hash` porque los
//! flotantes no lo admiten, y en la práctica esos filtros llevan pocos
//! valores.
//!
//! Los campos son privados para poder añadir predicados sin otro cambio de
//! API (lo reutilizan `run_step` y el universo de NQL).

use std::collections::HashSet;

use crate::types::{Edge, EdgeId, PropertyValue};

/// Qué aristas puede recorrer una operación. Ver el doc del módulo.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EdgeFilter {
    /// `None` = cualquier id.
    ids: Option<HashSet<EdgeId>>,
    /// Cada `(clave, valores)` exige que la propiedad exista y valga uno de
    /// los valores.
    property_in: Vec<(String, ValueSet)>,
}

/// Valores permitidos de una propiedad: texto y enteros con hash, el resto
/// en una lista (ver el doc del módulo). Se guardan y se buscan en su forma
/// canónica (`PropertyValue::canonical`), así que comparan por valor, como el
/// `=` de NQL: `3` deja pasar una arista con `3.0` (#540). Hasta 0.11.19
/// comparaban por tipo.
#[derive(Debug, Clone, Default, PartialEq)]
struct ValueSet {
    strings: HashSet<String>,
    ints: HashSet<i64>,
    others: Vec<PropertyValue>,
}

impl FromIterator<PropertyValue> for ValueSet {
    fn from_iter<I: IntoIterator<Item = PropertyValue>>(iter: I) -> Self {
        let mut set = ValueSet::default();
        for v in iter {
            match v.canonical() {
                PropertyValue::String(s) => {
                    set.strings.insert(s);
                }
                PropertyValue::Int(i) => {
                    set.ints.insert(i);
                }
                other => {
                    if !set.others.contains(&other) {
                        set.others.push(other);
                    }
                }
            }
        }
        set
    }
}

impl ValueSet {
    fn contains(&self, v: &PropertyValue) -> bool {
        match v {
            PropertyValue::String(s) => self.strings.contains(s),
            PropertyValue::Int(i) => self.ints.contains(i),
            other => match other.canonical() {
                PropertyValue::Int(i) => self.ints.contains(&i),
                canonical => self.others.contains(&canonical),
            },
        }
    }
}

impl EdgeFilter {
    /// Solo las aristas con estos ids. Vacío = ninguna.
    pub fn ids<I: IntoIterator<Item = EdgeId>>(ids: I) -> Self {
        Self { ids: Some(ids.into_iter().collect()), property_in: Vec::new() }
    }

    /// Solo las aristas cuya propiedad `key` vale uno de `values`. Sin
    /// valores = ninguna; una arista sin `key` no pasa.
    pub fn property_in<K: Into<String>, I: IntoIterator<Item = PropertyValue>>(key: K, values: I) -> Self {
        Self { ids: None, property_in: vec![(key.into(), values.into_iter().collect())] }
    }

    /// `self` AND `other`: una arista pasa si pasa los dos. Dos listas de
    /// ids se intersecan.
    pub fn and(mut self, other: EdgeFilter) -> Self {
        self.ids = match (self.ids.take(), other.ids) {
            (Some(a), Some(b)) => Some(a.intersection(&b).copied().collect()),
            (a, b) => a.or(b),
        };
        self.property_in.extend(other.property_in);
        self
    }

    /// `true` si la condición de ids deja pasar `id`. Permite descartar una
    /// arista antes de leerla.
    pub fn allows_id(&self, id: &EdgeId) -> bool {
        self.ids.as_ref().is_none_or(|ids| ids.contains(id))
    }

    /// `true` si el filtro necesita leer la arista (tiene condiciones sobre
    /// propiedades).
    pub(crate) fn needs_edge(&self) -> bool {
        !self.property_in.is_empty()
    }

    /// Las condiciones sin sus valores, para EXPLAIN: cuántos ids y qué
    /// claves con cuántos valores.
    pub(crate) fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(ids) = &self.ids {
            parts.push(format!("{} edge ids", ids.len()));
        }
        for (key, values) in &self.property_in {
            let n = values.strings.len() + values.ints.len() + values.others.len();
            parts.push(format!("edge property `{key}` in {n} values"));
        }
        if parts.is_empty() { "all edges".to_string() } else { parts.join(" and ") }
    }

    /// `true` si `edge` cumple todas las condiciones.
    pub fn matches(&self, edge: &Edge) -> bool {
        self.allows_id(&edge.id)
            && self
                .property_in
                .iter()
                .all(|(key, values)| edge.properties.get(key).is_some_and(|v| values.contains(v)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;


    fn edge(props: &[(&str, PropertyValue)]) -> Edge {
        let mut e = Edge::new(uuid::Uuid::new_v4(), uuid::Uuid::new_v4(), "R");
        for (k, v) in props {
            e = e.with_property(*k, v.clone());
        }
        e
    }

    #[test]
    fn empty_sets_let_nothing_through() {
        let e = edge(&[("fuente", PropertyValue::String("f1".into()))]);
        assert!(!EdgeFilter::ids([]).matches(&e));
        assert!(!EdgeFilter::property_in("fuente", []).matches(&e));
    }

    #[test]
    fn missing_property_does_not_pass() {
        let e = edge(&[]);
        assert!(!EdgeFilter::property_in("fuente", [PropertyValue::String("f1".into())]).matches(&e));
    }

    #[test]
    fn property_in_compares_numbers_by_value() {
        // NQL's `=` (#540): `1` is `1.0`; until 0.11.19 they were two values.
        let e = edge(&[("n", PropertyValue::Int(1))]);
        assert!(EdgeFilter::property_in("n", [PropertyValue::Int(1)]).matches(&e));
        assert!(EdgeFilter::property_in("n", [PropertyValue::Float(1.0)]).matches(&e));
        assert!(!EdgeFilter::property_in("n", [PropertyValue::Float(1.5)]).matches(&e));
    }

    #[test]
    fn value_set_compares_by_value_across_types() {
        let f = EdgeFilter::property_in(
            "v",
            [
                PropertyValue::String("1".into()),
                PropertyValue::Int(2),
                PropertyValue::Float(3.0),
                PropertyValue::Float(-0.0),
                PropertyValue::Float(4.5),
                PropertyValue::Bool(true),
                PropertyValue::List(vec![PropertyValue::Int(4)]),
            ],
        );
        let pass = |v: PropertyValue| f.matches(&edge(&[("v", v)]));
        assert!(pass(PropertyValue::String("1".into())));
        assert!(!pass(PropertyValue::Int(1)), "\"1\" is not 1");
        assert!(pass(PropertyValue::Int(2)));
        assert!(pass(PropertyValue::Float(2.0)), "2 is 2.0");
        assert!(!pass(PropertyValue::String("2".into())));
        assert!(pass(PropertyValue::Float(3.0)));
        assert!(pass(PropertyValue::Int(3)), "3.0 is 3");
        assert!(pass(PropertyValue::Int(0)), "-0.0 is 0");
        assert!(pass(PropertyValue::Float(4.5)));
        assert!(!pass(PropertyValue::Int(4)));
        assert!(pass(PropertyValue::Bool(true)));
        assert!(!pass(PropertyValue::Bool(false)));
        assert!(pass(PropertyValue::List(vec![PropertyValue::Int(4)])));
        assert!(pass(PropertyValue::List(vec![PropertyValue::Float(4.0)])), "[4] is [4.0]");
        assert!(!pass(PropertyValue::Null));
    }

    #[test]
    fn a_large_allowed_set_matches_exactly() {
        let allowed: Vec<PropertyValue> = (0..20_000).map(|i| PropertyValue::String(format!("doc-{i}"))).collect();
        let f = EdgeFilter::property_in("fuente", allowed);
        assert!(f.matches(&edge(&[("fuente", PropertyValue::String("doc-19999".into()))])));
        assert!(!f.matches(&edge(&[("fuente", PropertyValue::String("doc-20000".into()))])));
    }

    #[test]
    fn and_intersects_ids_and_adds_predicates() {
        let e = edge(&[("fuente", PropertyValue::String("f1".into()))]);
        let other = uuid::Uuid::new_v4();
        let both = EdgeFilter::ids([e.id, other]).and(EdgeFilter::ids([e.id]));
        assert!(both.matches(&e));
        assert!(!both.allows_id(&other));
        let f = EdgeFilter::ids([e.id]).and(EdgeFilter::property_in("fuente", [PropertyValue::String("f2".into())]));
        assert!(!f.matches(&e));
        assert!(EdgeFilter::default().matches(&e));
    }
}
