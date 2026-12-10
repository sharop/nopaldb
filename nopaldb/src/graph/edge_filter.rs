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
    property_in: Vec<(String, Vec<PropertyValue>)>,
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
    fn property_in_uses_exact_equality() {
        let e = edge(&[("n", PropertyValue::Int(1))]);
        assert!(EdgeFilter::property_in("n", [PropertyValue::Int(1)]).matches(&e));
        assert!(!EdgeFilter::property_in("n", [PropertyValue::Float(1.0)]).matches(&e));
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
