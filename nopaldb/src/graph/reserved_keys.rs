//! Avisos al escribir una propiedad con nombre de clave reservada (#495).
//!
//! En NQL, `n.id` y `n.label` son el id y la etiqueta del nodo, y `r.id`,
//! `r.type` y `r.edge_type` el id y el tipo de la arista. Una propiedad
//! guardada con uno de esos nombres es legal, pero solo se lee con
//! `prop(n, 'id')`. Quien la escribe recibe un aviso: un `log::warn!` en
//! Rust y un `UserWarning` en Python.
//!
//! El aviso sale una vez por clave y por operación (una llamada, un lote,
//! una sentencia, una carga), nunca una vez por nodo.
//!
//! Se avisa cuando la escritura *nombra* la clave: las propiedades que recibe
//! un alta o un upsert, o el destino de una asignación de `set`. No se avisa
//! por un nodo que ya traía la propiedad y se reescribe por otro cambio. Por
//! eso el aviso no vive en `Transaction::add_node`: un `update` de NQL
//! reescribe el nodo entero por ahí y avisaría por propiedades que no tocó.
//! Tampoco se compara con la versión guardada, porque costaría una lectura
//! por nodo en cada carga.

use std::collections::BTreeSet;

use crate::types::{Edge, Node};

/// Claves que en un nodo son del sistema: NQL lee `n.id` y `n.label` del nodo.
pub const NODE_RESERVED_KEYS: &[&str] = &["id", "label"];
/// Claves que en una arista son del sistema: NQL lee `r.id`, `r.type` y
/// `r.edge_type` de la arista.
pub const EDGE_RESERVED_KEYS: &[&str] = &["id", "type", "edge_type"];

/// Claves reservadas que una operación escribe como propiedades.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReservedKeyWrites {
    node: BTreeSet<&'static str>,
    edge: BTreeSet<&'static str>,
}

impl ReservedKeyWrites {
    pub fn new() -> Self {
        Self::default()
    }

    /// Anota `key` si es una clave reservada de nodo.
    pub fn note_node_key(&mut self, key: &str) {
        if let Some(k) = NODE_RESERVED_KEYS.iter().find(|k| **k == key) {
            self.node.insert(k);
        }
    }

    /// Anota `key` si es una clave reservada de arista.
    pub fn note_edge_key(&mut self, key: &str) {
        if let Some(k) = EDGE_RESERVED_KEYS.iter().find(|k| **k == key) {
            self.edge.insert(k);
        }
    }

    /// Anota las propiedades que lleva un nodo que se escribe.
    pub fn note_node(&mut self, node: &Node) {
        for key in node.properties.keys() {
            self.note_node_key(key);
        }
    }

    /// Anota las propiedades que lleva una arista que se escribe.
    pub fn note_edge(&mut self, edge: &Edge) {
        for key in edge.properties.keys() {
            self.note_edge_key(key);
        }
    }

    /// Junta lo anotado por otra operación.
    pub fn extend(&mut self, other: &ReservedKeyWrites) {
        self.node.extend(other.node.iter().copied());
        self.edge.extend(other.edge.iter().copied());
    }

    /// Junta `other` y devuelve solo lo que no estaba: para quien avisa una
    /// vez por clave a lo largo de una operación larga (una carga).
    pub fn absorb(&mut self, other: &ReservedKeyWrites) -> ReservedKeyWrites {
        let fresh = ReservedKeyWrites {
            node: other.node.difference(&self.node).copied().collect(),
            edge: other.edge.difference(&self.edge).copied().collect(),
        };
        self.extend(&fresh);
        fresh
    }

    pub fn is_empty(&self) -> bool {
        self.node.is_empty() && self.edge.is_empty()
    }

    /// Claves de nodo anotadas, en orden.
    pub fn node_keys(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.node.iter().copied()
    }

    /// Claves de arista anotadas, en orden.
    pub fn edge_keys(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.edge.iter().copied()
    }

    /// Un mensaje por clave anotada (nodos primero).
    pub fn messages(&self) -> Vec<String> {
        let node = self.node.iter().map(|key| {
            format!(
                "node property `{key}`: NQL reads `n.{key}` as the node's own {}, \
                 not this property; read it with prop(n, '{key}')",
                if *key == "id" { "id" } else { "label" }
            )
        });
        let edge = self.edge.iter().map(|key| {
            format!(
                "relationship property `{key}`: NQL reads `r.{key}` as the relationship's own {}, \
                 not this property; read it with prop(r, '{key}')",
                if *key == "id" { "id" } else { "type" }
            )
        });
        node.chain(edge).collect()
    }

    /// Emite un `log::warn!` por clave anotada.
    pub fn log(&self) {
        for message in self.messages() {
            log::warn!("{message}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PropertyValue;

    #[test]
    fn the_reserved_set_depends_on_the_kind() {
        let mut w = ReservedKeyWrites::new();
        w.note_node_key("type");
        w.note_node_key("nombre");
        w.note_edge_key("label");
        assert!(w.is_empty());

        let node = Node::new("Entity")
            .with_property("id", PropertyValue::String("x".into()))
            .with_property("label", PropertyValue::String("y".into()))
            .with_property("type", PropertyValue::String("z".into()));
        w.note_node(&node);
        w.note_node(&node);
        w.note_edge_key("edge_type");
        assert_eq!(w.node_keys().collect::<Vec<_>>(), ["id", "label"]);
        assert_eq!(w.edge_keys().collect::<Vec<_>>(), ["edge_type"]);
        let messages = w.messages();
        assert_eq!(messages.len(), 3);
        assert!(messages[0].contains("prop(n, 'id')"));
        assert!(messages[2].contains("prop(r, 'edge_type')"));

        let mut seen = ReservedKeyWrites::new();
        assert_eq!(seen.absorb(&w), w);
        assert!(seen.absorb(&w).is_empty());
    }
}
