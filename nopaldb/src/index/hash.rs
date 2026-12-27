// src/index/hash.rs
//
// Hash-based index for O(1) equality lookups

use crate::error::Result;
use crate::types::{NodeId, PropertyValue};
use crate::index::{Index, IndexQuery};
use std::collections::HashMap;

/// Hash index - O(1) equality lookups
///
/// The keys are [`PropertyValue::canonical`]: equal by value, one key
/// (`3` and `3.0`, `0` and `-0.0`), so a lookup finds what NQL's `=` finds
/// and a unique index refuses `3.0` next to `3` (#540). Until 0.11.19 the
/// key was the value as stored, and `x = 3` missed the nodes with `3.0`.
pub struct HashIndex {
    /// Map from the canonical property value to list of node IDs
    map: HashMap<PropertyValue, Vec<NodeId>>,
    /// The nodes with a `NaN`. Not in `map`: the `==` of `PropertyValue` is
    /// the float's, under which a `NaN` is not equal to itself, so a `NaN`
    /// key could be inserted but never found again.
    nan: Vec<NodeId>,
}

impl HashIndex {
    fn bucket_mut(&mut self, value: &PropertyValue) -> &mut Vec<NodeId> {
        match value.canonical() {
            PropertyValue::Float(f) if f.is_nan() => &mut self.nan,
            key => self.map.entry(key).or_default(),
        }
    }
}

impl HashIndex {
    /// Create new hash index
    pub fn new() -> Self {
        HashIndex {
            map: HashMap::new(),
            nan: Vec::new(),
        }
    }

    /// Get all node IDs for a value
    pub fn get(&self, value: &PropertyValue) -> Option<&Vec<NodeId>> {
        match value.canonical() {
            PropertyValue::Float(f) if f.is_nan() => Some(&self.nan).filter(|n| !n.is_empty()),
            key => self.map.get(&key),
        }
    }
}

impl Index for HashIndex {
    fn insert(&mut self, value: PropertyValue, node_id: NodeId) -> Result<()> {
        // Idempotente por (valor, nodo): reindexar el mismo par —re-ingesta de
        // una fuente sin cambios, sobrescritura que no toca esta propiedad—
        // no puede acumular el nodo N veces en el bucket. Es la misma garantía
        // que ya da el índice de propiedades del storage.
        let nodes = self.bucket_mut(&value);
        if !nodes.contains(&node_id) {
            nodes.push(node_id);
        }
        Ok(())
    }

    fn remove(&mut self, value: &PropertyValue, node_id: NodeId) -> Result<()> {
        let value = value.canonical();
        if matches!(value, PropertyValue::Float(f) if f.is_nan()) {
            self.nan.retain(|&id| id != node_id);
        } else if let Some(nodes) = self.map.get_mut(&value) {
            nodes.retain(|&id| id != node_id);

            // Remove entry if empty
            if nodes.is_empty() {
                self.map.remove(&value);
            }
        }
        Ok(())
    }

    fn query(&self, query: &IndexQuery) -> Result<Vec<NodeId>> {
        match query {
            IndexQuery::Equals(value) => {
                Ok(self.get(value).cloned().unwrap_or_default())
            }
            _ => {
                // Hash index only supports equality
                Err(crate::error::NopalError::index_error(
                    "Hash index only supports equality queries".to_string()
                ))
            }
        }
    }

    fn clear(&mut self) -> Result<()> {
        self.map.clear();
        self.nan.clear();
        Ok(())
    }

    fn size(&self) -> usize {
        self.map.len() + usize::from(!self.nan.is_empty())
    }

    fn entries(&self) -> usize {
        self.map.values().map(Vec::len).sum::<usize>() + self.nan.len()
    }

    fn duplicate_values(&self) -> Vec<(PropertyValue, Vec<NodeId>)> {
        let nan = (self.nan.len() > 1).then(|| (PropertyValue::Float(f64::NAN), self.nan.clone()));
        self.map
            .iter()
            .filter(|(_, nodes)| nodes.len() > 1)
            .map(|(value, nodes)| (value.clone(), nodes.clone()))
            .chain(nan)
            .collect()
    }
}

impl Default for HashIndex {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hash_index_insert_query() {
        let mut index = HashIndex::new();

        let node1 = uuid::Uuid::new_v4();
        let node2 = uuid::Uuid::new_v4();
        let node3 = uuid::Uuid::new_v4();

        // Insert
        index.insert(PropertyValue::String("Alice".to_string()), node1).unwrap();
        index.insert(PropertyValue::String("Bob".to_string()), node2).unwrap();
        index.insert(PropertyValue::String("Alice".to_string()), node3).unwrap();

        // Query
        let result = index.query(&IndexQuery::Equals(
            PropertyValue::String("Alice".to_string())
        )).unwrap();

        assert_eq!(result.len(), 2);
        assert!(result.contains(&node1));
        assert!(result.contains(&node3));

        // Query non-existent
        let result = index.query(&IndexQuery::Equals(
            PropertyValue::String("Charlie".to_string())
        )).unwrap();
        assert_eq!(result.len(), 0);
    }

    #[test]
    fn test_hash_index_remove() {
        let mut index = HashIndex::new();

        let node1 = uuid::Uuid::new_v4();
        let node2 = uuid::Uuid::new_v4();

        let value = PropertyValue::String("Alice".to_string());

        index.insert(value.clone(), node1).unwrap();
        index.insert(value.clone(), node2).unwrap();

        // Remove one
        index.remove(&value, node1).unwrap();

        let result = index.query(&IndexQuery::Equals(value.clone())).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0], node2);

        // Remove last
        index.remove(&value, node2).unwrap();

        let result = index.query(&IndexQuery::Equals(value)).unwrap();
        assert_eq!(result.len(), 0);
        assert_eq!(index.size(), 0);
    }

    #[test]
    fn test_hash_index_multiple_types() {
        let mut index = HashIndex::new();

        let node1 = uuid::Uuid::new_v4();
        let node2 = uuid::Uuid::new_v4();
        let node3 = uuid::Uuid::new_v4();
        let node4 = uuid::Uuid::new_v4();

        index.insert(PropertyValue::Int(42), node1).unwrap();
        index.insert(PropertyValue::String("42".to_string()), node2).unwrap();
        index.insert(PropertyValue::Float(42.0), node3).unwrap();
        index.insert(PropertyValue::Float(42.5), node4).unwrap();

        // Text is not a number; `42` and `42.0` are one value by value (#540).
        fn by_index(index: &HashIndex, v: PropertyValue) -> Vec<NodeId> {
            let mut ids = index.query(&IndexQuery::Equals(v)).unwrap();
            ids.sort();
            ids
        }
        let mut numbers = vec![node1, node3];
        numbers.sort();
        assert_eq!(by_index(&index, PropertyValue::Int(42)), numbers);
        assert_eq!(by_index(&index, PropertyValue::Float(42.0)), numbers);
        assert_eq!(by_index(&index, PropertyValue::String("42".to_string())), vec![node2]);
        assert_eq!(by_index(&index, PropertyValue::Float(42.5)), vec![node4]);

        // Zero and minus zero, and every NaN, are one key each.
        index.insert(PropertyValue::Float(-0.0), node1).unwrap();
        assert_eq!(by_index(&index, PropertyValue::Int(0)), vec![node1]);
        index.insert(PropertyValue::Float(f64::from_bits(0x7ff8_0000_0000_0001)), node2).unwrap();
        assert_eq!(by_index(&index, PropertyValue::Float(f64::NAN)), vec![node2]);

        // Removing by the other spelling removes the entry.
        index.remove(&PropertyValue::Int(42), node3).unwrap();
        assert_eq!(by_index(&index, PropertyValue::Float(42.0)), vec![node1]);
    }
}