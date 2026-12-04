// src/arrow_export/exchange.rs
//
// Perfil de intercambio tipado y versionado: `graph-exchange` v1.

//! Typed, versioned graph exchange over Arrow: the `graph-exchange` profile.
//!
//! The analytical view ([`super::graph_to_arrow`]) is wide (one column per
//! property) and lossy by design: it does not tell a missing property from
//! `null`, turns mixed types, lists, objects and bytes into text, drops the
//! node `kind` and its schema depends on the data. This profile is the
//! opposite trade: a long layout whose schema never changes, that
//! [`decode`] reads back to the same nodes and edges.
//!
//! # Tables (version 1)
//!
//! | table | columns | row order |
//! |---|---|---|
//! | `nodes` | `id`, `label`, `kind` (Utf8) | by `id` |
//! | `edges` | `id`, `source`, `target`, `edge_type` (Utf8) | by `id` |
//! | `node_properties` / `edge_properties` | `owner_id`, `key`, `type` (Utf8); `bool` Boolean, `int` Int64, `float` Float64, `string` Utf8, `bytes` Binary, `nested` Utf8 | by (`owner_id`, `key`) |
//!
//! - Ids are UUID text. `kind` is one of `Individual`, `Class`,
//!   `ObjectProperty`, `DataProperty`, `Restriction`, `AnnotationProperty`.
//! - A **missing** property has no row. An explicit **`null`** is a row with
//!   `type = "null"` and every value column null.
//! - Each other row fills exactly the value column its `type` names:
//!   `bool`, `int`, `float` (NaN, ±inf and −0 kept), `string`, `bytes`; and
//!   `list` / `object` fill `nested`.
//! - `nested` is **tagged JSON**: every value says its type,
//!   `{"t":"int","v":3}`, `{"t":"float","v":"0.5"}` (the float as text, so
//!   NaN and infinities survive and every other float comes back exact; the
//!   sign and payload of a nested NaN are not kept),
//!   `{"t":"bytes","v":[1,2]}`, `{"t":"null"}`, `{"t":"list","v":[…]}`,
//!   `{"t":"object","v":[["key",…],…]}`. An object is a list of pairs, so
//!   its key order and repeated keys are kept — a plain JSON object would
//!   reorder and merge them.
//! - Every table carries `nopaldb.profile = graph-exchange` and
//!   `nopaldb.profile_version = 1` in its schema metadata; [`decode`]
//!   rejects any other.
//!
//! Row order is part of the contract, so an id can be mapped to a row index
//! (ids are UUID v7: id order is roughly creation order).
//!
//! # What it is not
//!
//! Not a backup: no MVCC history, indexes, embeddings or schema
//! constraints. [`decode`] rebuilds nodes and edges in memory and writes
//! nothing; loading them into a graph is a separate step.
//!
//! The wide layout with typed columns was rejected: its schema still
//! depends on the data, a key with mixed types needs text again, and lists
//! or objects of mixed values have no Arrow type. Arrow unions were
//! rejected because the Parquet writer of arrow-rs does not write them, and
//! the storage encoding because no other tool can read it.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, BinaryArray, BinaryBuilder, BooleanArray, BooleanBuilder, Float64Array,
    Float64Builder, Int64Array, Int64Builder, RecordBatch, StringArray, StringBuilder,
};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use serde_json::{json, Value as Json};

use crate::error::{NopalError, Result};
use crate::types::{Edge, Node, NodeKind, Properties, PropertyValue};

/// Schema metadata key that names the profile.
pub const PROFILE_KEY: &str = "nopaldb.profile";
/// Value of [`PROFILE_KEY`].
pub const PROFILE: &str = "graph-exchange";
/// Schema metadata key that carries the profile version.
pub const PROFILE_VERSION_KEY: &str = "nopaldb.profile_version";
/// The version this build writes and the only one it reads.
pub const PROFILE_VERSION: &str = "1";

/// The four tables of the `graph-exchange` profile. See the module docs.
#[derive(Debug, Clone)]
pub struct GraphExchange {
    pub nodes: RecordBatch,
    pub edges: RecordBatch,
    pub node_properties: RecordBatch,
    pub edge_properties: RecordBatch,
}

impl GraphExchange {
    /// The tables with their names, in the order above.
    pub fn tables(&self) -> [(&'static str, &RecordBatch); 4] {
        [
            ("nodes", &self.nodes),
            ("edges", &self.edges),
            ("node_properties", &self.node_properties),
            ("edge_properties", &self.edge_properties),
        ]
    }
}

/// Exports the graph (or, with `label`, the subgraph induced by that label:
/// its nodes and the edges with both endpoints among them) in one
/// consistent read: no write lands halfway (see `Graph::export_snapshot`).
pub async fn export(graph: &crate::graph::Graph, label: Option<&str>) -> Result<GraphExchange> {
    let (nodes, edges) = graph.export_snapshot(label).await?;
    encode(&nodes, &edges)
}

/// Encodes nodes and edges as the four tables. Pure: rows are sorted, so
/// the input order does not matter.
pub fn encode(nodes: &[Node], edges: &[Edge]) -> Result<GraphExchange> {
    let mut nodes: Vec<&Node> = nodes.iter().collect();
    nodes.sort_by_key(|n| n.id);
    let mut edges: Vec<&Edge> = edges.iter().collect();
    edges.sort_by_key(|e| e.id);

    let mut id = StringBuilder::new();
    let mut label = StringBuilder::new();
    let mut kind = StringBuilder::new();
    for n in &nodes {
        id.append_value(n.id.to_string());
        label.append_value(&n.label);
        kind.append_value(kind_name(&n.kind));
    }
    let nodes_batch = batch(
        nodes_schema(),
        vec![Arc::new(id.finish()), Arc::new(label.finish()), Arc::new(kind.finish())],
    )?;

    let mut id = StringBuilder::new();
    let mut source = StringBuilder::new();
    let mut target = StringBuilder::new();
    let mut edge_type = StringBuilder::new();
    for e in &edges {
        id.append_value(e.id.to_string());
        source.append_value(e.source.to_string());
        target.append_value(e.target.to_string());
        edge_type.append_value(&e.edge_type);
    }
    let edges_batch = batch(
        edges_schema(),
        vec![
            Arc::new(id.finish()),
            Arc::new(source.finish()),
            Arc::new(target.finish()),
            Arc::new(edge_type.finish()),
        ],
    )?;

    let node_properties =
        properties_batch(nodes.iter().map(|n| (n.id, &n.properties)))?;
    let edge_properties =
        properties_batch(edges.iter().map(|e| (e.id, &e.properties)))?;

    Ok(GraphExchange { nodes: nodes_batch, edges: edges_batch, node_properties, edge_properties })
}

/// Reads the four tables back to nodes and edges, in table order.
///
/// Checks everything before returning: the profile and version of each
/// table, the column types, ids, kinds and value types; no repeated node,
/// edge or (owner, key); every edge endpoint among the nodes; every
/// property owner among its table's rows; each row fills exactly the value
/// column its `type` names. Any violation is an error that names it.
pub fn decode(exchange: &GraphExchange) -> Result<(Vec<Node>, Vec<Edge>)> {
    for (name, table) in exchange.tables() {
        check_profile(name, table)?;
    }

    let nodes_t = &exchange.nodes;
    let ids = utf8(nodes_t, "nodes", "id")?;
    let labels = utf8(nodes_t, "nodes", "label")?;
    let kinds = utf8(nodes_t, "nodes", "kind")?;
    let mut nodes = Vec::with_capacity(nodes_t.num_rows());
    let mut node_index: HashMap<uuid::Uuid, usize> = HashMap::new();
    for row in 0..nodes_t.num_rows() {
        let id = parse_id(required(ids, row, "nodes", "id")?, "nodes", "id", row)?;
        if node_index.insert(id, nodes.len()).is_some() {
            return Err(bad(format!("nodes: node {id} appears twice")));
        }
        let kind = parse_kind(required(kinds, row, "nodes", "kind")?, row)?;
        nodes.push(Node {
            id,
            label: required(labels, row, "nodes", "label")?.to_string(),
            properties: Properties::new(),
            kind,
        });
    }

    let edges_t = &exchange.edges;
    let ids = utf8(edges_t, "edges", "id")?;
    let sources = utf8(edges_t, "edges", "source")?;
    let targets = utf8(edges_t, "edges", "target")?;
    let types = utf8(edges_t, "edges", "edge_type")?;
    let mut edges = Vec::with_capacity(edges_t.num_rows());
    let mut edge_index: HashMap<uuid::Uuid, usize> = HashMap::new();
    for row in 0..edges_t.num_rows() {
        let id = parse_id(required(ids, row, "edges", "id")?, "edges", "id", row)?;
        if edge_index.insert(id, edges.len()).is_some() {
            return Err(bad(format!("edges: edge {id} appears twice")));
        }
        let source = parse_id(required(sources, row, "edges", "source")?, "edges", "source", row)?;
        let target = parse_id(required(targets, row, "edges", "target")?, "edges", "target", row)?;
        for (end, endpoint) in [("source", source), ("target", target)] {
            if !node_index.contains_key(&endpoint) {
                return Err(bad(format!(
                    "edges: the {end} {endpoint} of edge {id} is not in the nodes table"
                )));
            }
        }
        edges.push(Edge {
            id,
            source,
            target,
            edge_type: required(types, row, "edges", "edge_type")?.to_string(),
            properties: Properties::new(),
        });
    }

    for (owner_id, key, value) in decode_properties(&exchange.node_properties, "node_properties")? {
        let Some(&i) = node_index.get(&owner_id) else {
            return Err(bad(format!(
                "node_properties: owner {owner_id} is not in the nodes table"
            )));
        };
        if nodes[i].properties.insert(key.clone(), value).is_some() {
            return Err(bad(format!("node_properties: ({owner_id}, {key}) appears twice")));
        }
    }
    for (owner_id, key, value) in decode_properties(&exchange.edge_properties, "edge_properties")? {
        let Some(&i) = edge_index.get(&owner_id) else {
            return Err(bad(format!(
                "edge_properties: owner {owner_id} is not in the edges table"
            )));
        };
        if edges[i].properties.insert(key.clone(), value).is_some() {
            return Err(bad(format!("edge_properties: ({owner_id}, {key}) appears twice")));
        }
    }

    Ok((nodes, edges))
}

// ── Schemas ──────────────────────────────────────────────────────────────

fn metadata() -> HashMap<String, String> {
    HashMap::from([
        (PROFILE_KEY.to_string(), PROFILE.to_string()),
        (PROFILE_VERSION_KEY.to_string(), PROFILE_VERSION.to_string()),
    ])
}

fn nodes_schema() -> SchemaRef {
    Arc::new(
        Schema::new(vec![
            Field::new("id", DataType::Utf8, false),
            Field::new("label", DataType::Utf8, false),
            Field::new("kind", DataType::Utf8, false),
        ])
        .with_metadata(metadata()),
    )
}

fn edges_schema() -> SchemaRef {
    Arc::new(
        Schema::new(vec![
            Field::new("id", DataType::Utf8, false),
            Field::new("source", DataType::Utf8, false),
            Field::new("target", DataType::Utf8, false),
            Field::new("edge_type", DataType::Utf8, false),
        ])
        .with_metadata(metadata()),
    )
}

fn properties_schema() -> SchemaRef {
    Arc::new(
        Schema::new(vec![
            Field::new("owner_id", DataType::Utf8, false),
            Field::new("key", DataType::Utf8, false),
            Field::new("type", DataType::Utf8, false),
            Field::new("bool", DataType::Boolean, true),
            Field::new("int", DataType::Int64, true),
            Field::new("float", DataType::Float64, true),
            Field::new("string", DataType::Utf8, true),
            Field::new("bytes", DataType::Binary, true),
            Field::new("nested", DataType::Utf8, true),
        ])
        .with_metadata(metadata()),
    )
}

fn batch(schema: SchemaRef, columns: Vec<ArrayRef>) -> Result<RecordBatch> {
    RecordBatch::try_new(schema, columns)
        .map_err(|e| NopalError::Custom(format!("graph-exchange: cannot build a table: {e}")))
}

fn bad(message: String) -> NopalError {
    NopalError::Custom(format!("graph-exchange: {message}"))
}

// ── Encoding ─────────────────────────────────────────────────────────────

fn kind_name(kind: &NodeKind) -> &'static str {
    match kind {
        NodeKind::Individual => "Individual",
        NodeKind::Class => "Class",
        NodeKind::ObjectProperty => "ObjectProperty",
        NodeKind::DataProperty => "DataProperty",
        NodeKind::Restriction => "Restriction",
        NodeKind::AnnotationProperty => "AnnotationProperty",
    }
}

fn parse_kind(name: &str, row: usize) -> Result<NodeKind> {
    Ok(match name {
        "Individual" => NodeKind::Individual,
        "Class" => NodeKind::Class,
        "ObjectProperty" => NodeKind::ObjectProperty,
        "DataProperty" => NodeKind::DataProperty,
        "Restriction" => NodeKind::Restriction,
        "AnnotationProperty" => NodeKind::AnnotationProperty,
        other => return Err(bad(format!("nodes: unknown kind {other:?} in row {row}"))),
    })
}

fn type_name(value: &PropertyValue) -> &'static str {
    match value {
        PropertyValue::Null => "null",
        PropertyValue::Bool(_) => "bool",
        PropertyValue::Int(_) => "int",
        PropertyValue::Float(_) => "float",
        PropertyValue::String(_) => "string",
        PropertyValue::Bytes(_) => "bytes",
        PropertyValue::List(_) => "list",
        PropertyValue::Object(_) => "object",
    }
}

fn properties_batch<'a>(
    owners: impl Iterator<Item = (uuid::Uuid, &'a Properties)>,
) -> Result<RecordBatch> {
    let mut owner_id = StringBuilder::new();
    let mut key_b = StringBuilder::new();
    let mut type_b = StringBuilder::new();
    let mut bool_b = BooleanBuilder::new();
    let mut int_b = Int64Builder::new();
    let mut float_b = Float64Builder::new();
    let mut string_b = StringBuilder::new();
    let mut bytes_b = BinaryBuilder::new();
    let mut nested_b = StringBuilder::new();

    for (owner, properties) in owners {
        let owner = owner.to_string();
        let mut keys: Vec<&String> = properties.keys().collect();
        keys.sort();
        for key in keys {
            let value = &properties[key];
            owner_id.append_value(&owner);
            key_b.append_value(key);
            type_b.append_value(type_name(value));
            match value {
                PropertyValue::Bool(b) => bool_b.append_value(*b),
                _ => bool_b.append_null(),
            }
            match value {
                PropertyValue::Int(i) => int_b.append_value(*i),
                _ => int_b.append_null(),
            }
            match value {
                PropertyValue::Float(f) => float_b.append_value(*f),
                _ => float_b.append_null(),
            }
            match value {
                PropertyValue::String(s) => string_b.append_value(s),
                _ => string_b.append_null(),
            }
            match value {
                PropertyValue::Bytes(b) => bytes_b.append_value(b),
                _ => bytes_b.append_null(),
            }
            match value {
                PropertyValue::List(_) | PropertyValue::Object(_) => {
                    nested_b.append_value(tagged(value).to_string())
                }
                _ => nested_b.append_null(),
            }
        }
    }

    batch(
        properties_schema(),
        vec![
            Arc::new(owner_id.finish()),
            Arc::new(key_b.finish()),
            Arc::new(type_b.finish()),
            Arc::new(bool_b.finish()),
            Arc::new(int_b.finish()),
            Arc::new(float_b.finish()),
            Arc::new(string_b.finish()),
            Arc::new(bytes_b.finish()),
            Arc::new(nested_b.finish()),
        ],
    )
}

/// The tagged JSON of a value (see the module docs).
fn tagged(value: &PropertyValue) -> Json {
    let t = type_name(value);
    match value {
        PropertyValue::Null => json!({ "t": t }),
        PropertyValue::Bool(b) => json!({ "t": t, "v": b }),
        PropertyValue::Int(i) => json!({ "t": t, "v": i }),
        // Rust prints the shortest text that parses back to the same bits,
        // and "NaN", "inf", "-inf" and "-0" parse too.
        PropertyValue::Float(f) => json!({ "t": t, "v": f.to_string() }),
        PropertyValue::String(s) => json!({ "t": t, "v": s }),
        PropertyValue::Bytes(b) => json!({ "t": t, "v": b }),
        PropertyValue::List(items) => {
            json!({ "t": t, "v": items.iter().map(tagged).collect::<Vec<_>>() })
        }
        PropertyValue::Object(fields) => json!({
            "t": t,
            "v": fields.iter().map(|(k, v)| json!([k, tagged(v)])).collect::<Vec<_>>(),
        }),
    }
}

// ── Decoding ─────────────────────────────────────────────────────────────

fn check_profile(name: &str, table: &RecordBatch) -> Result<()> {
    let schema = table.schema();
    let meta = schema.metadata();
    match meta.get(PROFILE_KEY).map(String::as_str) {
        Some(PROFILE) => {}
        Some(other) => {
            return Err(bad(format!("{name}: profile {other:?} is not {PROFILE:?}")));
        }
        None => return Err(bad(format!("{name}: no {PROFILE_KEY} in the schema metadata"))),
    }
    match meta.get(PROFILE_VERSION_KEY).map(String::as_str) {
        Some(PROFILE_VERSION) => Ok(()),
        Some(other) => Err(bad(format!(
            "{name}: profile version {other:?} is not supported (this build reads {PROFILE_VERSION:?})"
        ))),
        None => Err(bad(format!("{name}: no {PROFILE_VERSION_KEY} in the schema metadata"))),
    }
}

fn column<'a, T: 'static>(
    table: &'a RecordBatch,
    name: &str,
    col: &str,
    expected: &str,
) -> Result<&'a T> {
    let array = table
        .column_by_name(col)
        .ok_or_else(|| bad(format!("{name}: no column {col:?}")))?;
    array
        .as_any()
        .downcast_ref::<T>()
        .ok_or_else(|| bad(format!("{name}: column {col:?} is {}, not {expected}", array.data_type())))
}

fn utf8<'a>(table: &'a RecordBatch, name: &str, col: &str) -> Result<&'a StringArray> {
    column(table, name, col, "Utf8")
}

fn required<'a>(array: &'a StringArray, row: usize, name: &str, col: &str) -> Result<&'a str> {
    if array.is_null(row) {
        return Err(bad(format!("{name}: {col} is null in row {row}")));
    }
    Ok(array.value(row))
}

fn parse_id(text: &str, name: &str, col: &str, row: usize) -> Result<uuid::Uuid> {
    uuid::Uuid::parse_str(text)
        .map_err(|_| bad(format!("{name}: {col} {text:?} in row {row} is not a UUID")))
}

fn decode_properties(
    table: &RecordBatch,
    name: &str,
) -> Result<Vec<(uuid::Uuid, String, PropertyValue)>> {
    let owners = utf8(table, name, "owner_id")?;
    let keys = utf8(table, name, "key")?;
    let types = utf8(table, name, "type")?;
    let bools: &BooleanArray = column(table, name, "bool", "Boolean")?;
    let ints: &Int64Array = column(table, name, "int", "Int64")?;
    let floats: &Float64Array = column(table, name, "float", "Float64")?;
    let strings = utf8(table, name, "string")?;
    let bytes: &BinaryArray = column(table, name, "bytes", "Binary")?;
    let nested = utf8(table, name, "nested")?;
    let value_columns: [(&str, &dyn Array); 6] = [
        ("bool", bools),
        ("int", ints),
        ("float", floats),
        ("string", strings),
        ("bytes", bytes),
        ("nested", nested),
    ];

    let mut seen: HashSet<(uuid::Uuid, String)> = HashSet::new();
    let mut out = Vec::with_capacity(table.num_rows());
    for row in 0..table.num_rows() {
        let owner = parse_id(required(owners, row, name, "owner_id")?, name, "owner_id", row)?;
        let key = required(keys, row, name, "key")?.to_string();
        if !seen.insert((owner, key.clone())) {
            return Err(bad(format!("{name}: ({owner}, {key}) appears twice")));
        }
        let ty = required(types, row, name, "type")?;
        let expected = match ty {
            "null" => None,
            "bool" | "int" | "float" | "string" | "bytes" => Some(ty),
            "list" | "object" => Some("nested"),
            other => return Err(bad(format!("{name}: unknown type {other:?} in row {row}"))),
        };
        for (col, array) in value_columns {
            let filled = !array.is_null(row);
            if filled != (Some(col) == expected) {
                return Err(bad(format!(
                    "{name}: row {row} has type {ty:?} but column {col:?} is {}",
                    if filled { "filled" } else { "null" }
                )));
            }
        }
        let value = match ty {
            "null" => PropertyValue::Null,
            "bool" => PropertyValue::Bool(bools.value(row)),
            "int" => PropertyValue::Int(ints.value(row)),
            "float" => PropertyValue::Float(floats.value(row)),
            "string" => PropertyValue::String(strings.value(row).to_string()),
            "bytes" => PropertyValue::Bytes(bytes.value(row).to_vec()),
            _ => {
                let json: Json = serde_json::from_str(nested.value(row)).map_err(|e| {
                    bad(format!("{name}: nested value in row {row} is not JSON: {e}"))
                })?;
                let value = untag(&json).map_err(|e| {
                    bad(format!("{name}: nested value in row {row}: {e}"))
                })?;
                if type_name(&value) != ty {
                    return Err(bad(format!(
                        "{name}: row {row} has type {ty:?} but its nested value is a {}",
                        type_name(&value)
                    )));
                }
                value
            }
        };
        out.push((owner, key, value));
    }
    Ok(out)
}

/// Inverse of [`tagged`].
fn untag(json: &Json) -> std::result::Result<PropertyValue, String> {
    let obj = json.as_object().ok_or_else(|| format!("{json} is not a tagged value"))?;
    let t = obj
        .get("t")
        .and_then(Json::as_str)
        .ok_or_else(|| format!("{json} has no \"t\""))?;
    let v = obj.get("v");
    let need = || v.ok_or_else(|| format!("{json} has no \"v\""));
    Ok(match t {
        "null" => PropertyValue::Null,
        "bool" => PropertyValue::Bool(need()?.as_bool().ok_or_else(|| format!("{json}: not a bool"))?),
        "int" => PropertyValue::Int(need()?.as_i64().ok_or_else(|| format!("{json}: not an i64"))?),
        "float" => {
            let text = need()?.as_str().ok_or_else(|| format!("{json}: a float is written as text"))?;
            PropertyValue::Float(text.parse().map_err(|_| format!("{json}: not a float"))?)
        }
        "string" => PropertyValue::String(
            need()?.as_str().ok_or_else(|| format!("{json}: not a string"))?.to_string(),
        ),
        "bytes" => PropertyValue::Bytes(
            need()?
                .as_array()
                .ok_or_else(|| format!("{json}: bytes are an array of numbers"))?
                .iter()
                .map(|b| {
                    b.as_u64()
                        .and_then(|b| u8::try_from(b).ok())
                        .ok_or_else(|| format!("{json}: {b} is not a byte"))
                })
                .collect::<std::result::Result<_, _>>()?,
        ),
        "list" => PropertyValue::List(
            need()?
                .as_array()
                .ok_or_else(|| format!("{json}: a list is an array"))?
                .iter()
                .map(untag)
                .collect::<std::result::Result<_, _>>()?,
        ),
        "object" => PropertyValue::Object(
            need()?
                .as_array()
                .ok_or_else(|| format!("{json}: an object is an array of pairs"))?
                .iter()
                .map(|pair| match pair.as_array().map(Vec::as_slice) {
                    Some([Json::String(k), v]) => Ok((k.clone(), untag(v)?)),
                    _ => Err(format!("{pair} is not a [key, value] pair")),
                })
                .collect::<std::result::Result<_, _>>()?,
        ),
        other => return Err(format!("unknown tag {other:?}")),
    })
}
