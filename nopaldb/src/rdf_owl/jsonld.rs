// src/rdf_owl/jsonld.rs
//
// JSON-LD and YAML-LD front ends for the RDF bridge.
//
// Both parse into the same `ParsedDocument` the Turtle parser builds and hand
// it to `importer::import_parsed`, so identity, idempotence, the passes and
// the report are exactly the Turtle import's. This module only decides how a
// JSON-LD document becomes triples, and what it reports on the way.
//
// Feature gate: compiled only when `json-ld` is enabled.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use oxjsonld::{JsonLdErrorCode, JsonLdParser, JsonLdSyntaxError};
use oxrdf::{BlankNode, NamedOrBlankNode, Term, Triple};
use serde_json::{Map, Value};

use super::importer::{fnv1a_64, ParsedDocument, DEFAULT_BASE};
use crate::error::{NopalError, Result};

/// Lowest-priority `@vocab` of the second, diagnostic parse (see
/// [`dropped_keys`]). An IRI scheme that no real document uses, so any
/// predicate under it is a key the real parse dropped.
const UNMAPPED_VOCAB: &str = "urn:x-nopaldb-unmapped:";

/// How many dropped keys the warning names before it summarizes the rest.
const DROPPED_KEYS_SHOWN: usize = 10;

/// Parse a JSON-LD document into the bridge's intermediate form.
///
/// `context`, if given, is the caller's already composed context: it is
/// applied before the document's own `@context`, so the document wins where
/// both define a term. The core never reads files or fetches anything; a
/// remote context is [`NopalError::RdfRemoteContext`].
pub(crate) fn parse_jsonld(source: &str, context: Option<&Value>) -> Result<ParsedDocument> {
    let doc: Value = serde_json::from_str(source)
        .map_err(|e| NopalError::RdfParseError(format!("JSON syntax error: {e}")))?;
    parse_value(doc, context, fnv1a_64(source.as_bytes()))
}

/// Parse a YAML-LD document: YAML → JSON → [`parse_jsonld`].
///
/// The conversion follows the YAML 1.2 core schema: an unquoted `80` is a
/// number and an unquoted `true` a boolean, and JSON-LD turns them into
/// `xsd:integer` and `xsd:boolean` literals; quote them to keep them as text.
/// A stream with more than one document, a non-string mapping key, a tag,
/// and a NaN or infinite number are errors, since JSON has no form for them.
/// Aliases are expanded (with the loader's limit against alias bombs).
pub(crate) fn parse_yamlld(source: &str, context: Option<&Value>) -> Result<ParsedDocument> {
    use saphyr::{LoadableYamlNode, Yaml};

    let mut docs = Yaml::load_from_str(source)
        .map_err(|e| NopalError::RdfParseError(format!("YAML syntax error: {e}")))?;
    let doc = match docs.len() {
        0 => Value::Object(Map::new()),
        1 => yaml_to_json(docs.remove(0))?,
        n => {
            return Err(NopalError::RdfParseError(format!(
                "YAML-LD: the stream has {n} documents; import them one at a time"
            )))
        }
    };
    parse_value(doc, context, fnv1a_64(source.as_bytes()))
}

fn yaml_to_json(y: saphyr::Yaml<'_>) -> Result<Value> {
    use saphyr::{Scalar, Yaml};

    let err = |what: String| NopalError::RdfParseError(format!("YAML-LD: {what}"));
    Ok(match y {
        Yaml::Value(Scalar::Null) => Value::Null,
        Yaml::Value(Scalar::Boolean(b)) => Value::Bool(b),
        Yaml::Value(Scalar::Integer(i)) => Value::from(i),
        Yaml::Value(Scalar::FloatingPoint(f)) => serde_json::Number::from_f64(f.into_inner())
            .map(Value::Number)
            .ok_or_else(|| err(format!("the number {f} has no JSON form")))?,
        Yaml::Value(Scalar::String(s)) => Value::String(s.into_owned()),
        Yaml::Sequence(items) => Value::Array(items.into_iter().map(yaml_to_json).collect::<Result<_>>()?),
        Yaml::Mapping(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                let Yaml::Value(Scalar::String(key)) = k else {
                    return Err(err(format!("mapping key {k:?} is not a string")));
                };
                out.insert(key.into_owned(), yaml_to_json(v)?);
            }
            Value::Object(out)
        }
        Yaml::Tagged(tag, _) => return Err(err(format!("tag `{tag}` is not supported"))),
        // What the loader makes of a core-schema tag it cannot resolve
        // (`!!binary`, `!!timestamp`, …).
        Yaml::BadValue => return Err(err("a value with a tag JSON cannot hold (`!!binary`, …)".into())),
        other => return Err(err(format!("unsupported node {other:?}"))),
    })
}

/// Shared by both syntaxes, once the document is a JSON value. `hash` is the
/// FNV-1a of the original source text: the identity of its blank nodes.
fn parse_value(doc: Value, context: Option<&Value>, hash: u64) -> Result<ParsedDocument> {
    let declares_base = context.is_some_and(|c| has_base_key(c, false)) || has_base_key(&doc, false);
    let nulls_base = context.is_some_and(|c| has_base_key(c, true)) || has_base_key(&doc, true);
    let bytes = to_bytes(&with_context(doc.clone(), context))?;
    let (quads, prefixes) = run_parser(&bytes)?;
    let real_count = quads.len();

    let mut triples = Vec::with_capacity(quads.len());
    let mut blank_labels: HashMap<String, BlankNode> = HashMap::new();
    let mut relabel = |b: &BlankNode| -> BlankNode {
        let n = blank_labels.len();
        blank_labels
            .entry(b.as_str().to_owned())
            .or_insert_with(|| BlankNode::new_unchecked(format!("b{n}")))
            .clone()
    };
    for quad in quads {
        if !quad.graph_name.is_default_graph() {
            return Err(NopalError::RdfParseError(format!(
                "JSON-LD: the document has a named graph ({}); the property graph has no place \
                 for it. Drop the `@id` next to `@graph`, or split the graph into its own document",
                quad.graph_name
            )));
        }
        // oxjsonld labels blank nodes at random: renumbered by first
        // appearance, the same document always yields the same labels, so a
        // re-import finds the same `_:<hash>-<label>` identities.
        let subject = match quad.subject {
            NamedOrBlankNode::BlankNode(b) => NamedOrBlankNode::BlankNode(relabel(&b)),
            s => s,
        };
        let object = match quad.object {
            Term::BlankNode(b) => Term::BlankNode(relabel(&b)),
            o => o,
        };
        triples.push(Triple::new(subject, quad.predicate, object));
    }

    let mut warnings = Vec::new();
    if !declares_base && triples.iter().any(uses_default_base) {
        warnings.push(format!(
            "el documento usa IRIs relativos sin `@base` — se resolvieron contra `{DEFAULT_BASE}`"
        ));
    }
    if nulls_base {
        warnings.push(
            "un contexto pone `@base` en null — JSON-LD descarta los nodos con `@id` relativo, si los hay".into(),
        );
    }
    let dropped = dropped_keys(doc, context, real_count);
    if !dropped.is_empty() {
        let shown: Vec<&str> = dropped.iter().take(DROPPED_KEYS_SHOWN).map(String::as_str).collect();
        let more = dropped.len().saturating_sub(DROPPED_KEYS_SHOWN);
        warnings.push(format!(
            "{} clave(s) sin IRI (ni término ni `@vocab` en el contexto) — JSON-LD las descartó: {}{}",
            dropped.len(),
            shown.join(", "),
            if more > 0 { format!(" y {more} más") } else { String::new() }
        ));
    }

    Ok(ParsedDocument { triples, prefixes, warnings, document_hash: hash })
}

/// The document with the caller's context in front of its own. A top-level
/// array (valid JSON-LD) is wrapped in `@graph`, which is the same default
/// graph, so it can carry the context too.
fn with_context(doc: Value, context: Option<&Value>) -> Value {
    let Some(ctx) = context else { return doc };
    let mut obj = match doc {
        Value::Object(o) => o,
        other => {
            let mut o = Map::new();
            o.insert("@graph".into(), other);
            o
        }
    };
    let merged = match obj.remove("@context") {
        None => ctx.clone(),
        Some(Value::Array(mut own)) => {
            own.insert(0, ctx.clone());
            Value::Array(own)
        }
        Some(own) => Value::Array(vec![ctx.clone(), own]),
    };
    obj.insert("@context".into(), merged);
    Value::Object(obj)
}

fn to_bytes(doc: &Value) -> Result<Vec<u8>> {
    serde_json::to_vec(doc).map_err(|e| NopalError::RdfParseError(format!("JSON-LD: {e}")))
}

type Quads = Vec<oxrdf::Quad>;

/// Run oxjsonld over a document with no network: the loader records the IRI
/// it was asked for and refuses, and that refusal becomes
/// [`NopalError::RdfRemoteContext`] naming the IRI.
fn run_parser(bytes: &[u8]) -> Result<(Quads, BTreeMap<String, String>)> {
    let asked: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let record = Arc::clone(&asked);
    let mut parser = JsonLdParser::new()
        .with_base_iri(DEFAULT_BASE)
        .map_err(|e| NopalError::RdfParseError(format!("invalid base IRI: {e}")))?
        .for_slice(bytes)
        .with_load_document_callback(move |iri, _| {
            if let Ok(mut slot) = record.lock() {
                slot.get_or_insert_with(|| iri.to_owned());
            }
            Err("remote documents are never loaded".into())
        });
    let mut quads = Vec::new();
    for quad in parser.by_ref() {
        quads.push(quad.map_err(|e| jsonld_error(e, &asked))?);
    }
    let prefixes = parser.prefixes().map(|(name, iri)| (name.to_owned(), iri.to_owned())).collect();
    Ok((quads, prefixes))
}

fn jsonld_error(e: JsonLdSyntaxError, asked: &Mutex<Option<String>>) -> NopalError {
    if matches!(e.code(), Some(JsonLdErrorCode::LoadingRemoteContextFailed | JsonLdErrorCode::LoadingDocumentFailed)) {
        let iri = asked.lock().ok().and_then(|slot| slot.clone()).unwrap_or_default();
        return NopalError::RdfRemoteContext(iri);
    }
    // No position: the parser read the document after the context was
    // spliced in, so its offsets do not point into the caller's text. JSON
    // and YAML syntax errors were caught before, with their positions.
    NopalError::RdfParseError(format!("JSON-LD error: {e}"))
}

/// Keys of the document that JSON-LD dropped because they map to no IRI.
///
/// JSON-LD assumes no namespace: where Turtle resolves `:foo` against a
/// default prefix, a JSON-LD key with no term definition and no `@vocab` is
/// discarded by the standard algorithm, silently. To report it, the document
/// is parsed a second time with [`UNMAPPED_VOCAB`] as the first (so weakest)
/// `@vocab`; every predicate that lands under it is such a key. The second
/// parse is only a diagnostic: its errors are not the caller's concern (the
/// first parse already succeeded) and yield no warning.
///
/// A relative `@vocab` (`""`, `"#"`) resolves against the previous one, which
/// in the second parse is the sentinel: its predicates land under it too, but
/// nothing was dropped. So keys are reported only when the second parse has
/// more triples than the first (`real_count`).
fn dropped_keys(doc: Value, context: Option<&Value>, real_count: usize) -> BTreeSet<String> {
    let sentinel = serde_json::json!({ "@vocab": UNMAPPED_VOCAB });
    let ctx = match context {
        None => sentinel,
        Some(Value::Array(items)) => {
            let mut all = vec![sentinel];
            all.extend(items.iter().cloned());
            Value::Array(all)
        }
        Some(c) => Value::Array(vec![sentinel, c.clone()]),
    };
    let Ok(bytes) = to_bytes(&with_context(doc, Some(&ctx))) else { return BTreeSet::new() };
    let Ok((quads, _)) = run_parser(&bytes) else { return BTreeSet::new() };
    if quads.len() <= real_count {
        return BTreeSet::new();
    }
    quads
        .iter()
        .filter_map(|q| q.predicate.as_str().strip_prefix(UNMAPPED_VOCAB).map(str::to_owned))
        .collect()
}

/// Does any context in the document (or the caller's) set `@base` to an IRI
/// (`null == false`), or to `null` (`null == true`)?
fn has_base_key(v: &Value, null: bool) -> bool {
    match v {
        Value::Object(o) => {
            o.get("@base").is_some_and(|b| b.is_null() == null) || o.values().any(|x| has_base_key(x, null))
        }
        Value::Array(items) => items.iter().any(|x| has_base_key(x, null)),
        _ => false,
    }
}

fn uses_default_base(t: &Triple) -> bool {
    let under = |iri: &str| iri.starts_with(DEFAULT_BASE);
    matches!(&t.subject, NamedOrBlankNode::NamedNode(n) if under(n.as_str()))
        || under(t.predicate.as_str())
        || matches!(&t.object, Term::NamedNode(n) if under(n.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> Value {
        serde_json::json!({ "@vocab": "https://huerto.example/", "@base": "https://huerto.example/" })
    }

    #[test]
    fn blank_nodes_are_numbered_the_same_on_every_parse() {
        let src = r#"{"@id":"j","riego":{"litros":3},"otro":{"litros":4}}"#;
        let a = parse_jsonld(src, Some(&ctx())).unwrap();
        let b = parse_jsonld(src, Some(&ctx())).unwrap();
        assert_eq!(a.triples, b.triples);
        assert!(a.triples.iter().any(|t| t.subject.to_string() == "_:b0"), "{:?}", a.triples);
    }

    #[test]
    fn a_named_graph_is_an_error() {
        let src = r#"{"@id":"g","@graph":[{"@id":"j","n":"x"}]}"#;
        let err = parse_jsonld(src, Some(&ctx())).err().unwrap().to_string();
        assert!(err.contains("named graph"), "{err}");
        // `@graph` without `@id` is the default graph.
        assert_eq!(parse_jsonld(r#"{"@graph":[{"@id":"j","n":"x"}]}"#, Some(&ctx())).unwrap().triples.len(), 1);
    }

    #[test]
    fn a_top_level_array_takes_the_callers_context() {
        let doc = parse_jsonld(r#"[{"@id":"j","n":"x"},{"@id":"k","n":"y"}]"#, Some(&ctx())).unwrap();
        assert_eq!(doc.triples.len(), 2);
        assert!(doc.warnings.is_empty(), "{:?}", doc.warnings);
    }

    #[test]
    fn the_document_context_wins_over_the_callers() {
        let src = r#"{"@context":{"n":"https://otro.example/nombre"},"@id":"j","n":"x"}"#;
        let doc = parse_jsonld(src, Some(&ctx())).unwrap();
        assert_eq!(doc.triples[0].predicate.as_str(), "https://otro.example/nombre");
    }

    #[test]
    fn relative_iris_without_base_are_resolved_and_reported() {
        let src = r#"{"@context":{"@vocab":"https://huerto.example/"},"@id":"j","n":"x"}"#;
        let doc = parse_jsonld(src, None).unwrap();
        assert_eq!(doc.triples[0].subject.to_string(), format!("<{DEFAULT_BASE}j>"));
        assert_eq!(doc.warnings.len(), 1, "{:?}", doc.warnings);
        assert!(doc.warnings[0].contains("@base"));
    }

    #[test]
    fn keys_without_an_iri_are_reported_not_lost_in_silence() {
        let src = r#"{"@context":{"ex":"https://huerto.example/"},"@id":"ex:j","titulo":"T","tags":["a"],"ex:n":"x"}"#;
        let doc = parse_jsonld(src, None).unwrap();
        assert_eq!(doc.triples.len(), 1, "only ex:n survives: {:?}", doc.triples);
        assert_eq!(doc.warnings.len(), 1, "{:?}", doc.warnings);
        assert!(doc.warnings[0].contains("tags, titulo"), "{}", doc.warnings[0]);
        // With a `@vocab` nothing is dropped and nothing is reported.
        assert!(parse_jsonld(src, Some(&ctx())).unwrap().warnings.is_empty());
    }

    #[test]
    fn a_relative_vocab_drops_nothing_and_reports_nothing() {
        let src = r#"{"@context":{"@base":"https://huerto.example/","@vocab":""},"@id":"j","n":"x"}"#;
        let doc = parse_jsonld(src, None).unwrap();
        assert_eq!(doc.triples[0].predicate.as_str(), "https://huerto.example/n");
        assert!(doc.warnings.is_empty(), "{:?}", doc.warnings);
    }

    #[test]
    fn a_null_base_is_reported() {
        let src = r#"{"@context":{"@base":null,"@vocab":"https://huerto.example/"},"@id":"j","n":"x"}"#;
        let doc = parse_jsonld(src, None).unwrap();
        assert!(doc.triples.is_empty(), "JSON-LD drops the relative node: {:?}", doc.triples);
        assert_eq!(doc.warnings.len(), 1, "{:?}", doc.warnings);
        assert!(doc.warnings[0].contains("`@base` en null"), "{}", doc.warnings[0]);
    }

    #[test]
    fn a_remote_context_names_the_iri_and_touches_no_network() {
        let src = r#"{"@context":"https://ejemplo.invalid/ctx.jsonld","@id":"x"}"#;
        match parse_jsonld(src, None) {
            Err(NopalError::RdfRemoteContext(iri)) => assert_eq!(iri, "https://ejemplo.invalid/ctx.jsonld"),
            other => panic!("expected RdfRemoteContext, got {:?}", other.err()),
        }
        let in_callers = serde_json::json!(["https://ejemplo.invalid/c2.jsonld"]);
        assert!(matches!(parse_jsonld(r#"{"@id":"x"}"#, Some(&in_callers)), Err(NopalError::RdfRemoteContext(_))));
    }

    #[test]
    fn json_syntax_errors_point_into_the_source() {
        let err = parse_jsonld("{\n  \"@id\": \"x\",\n  \"n\": \n}", Some(&ctx())).err().unwrap().to_string();
        assert!(err.contains("line 4"), "{err}");
    }

    #[test]
    fn yaml_scalars_follow_the_core_schema() {
        let doc = parse_yamlld("\"@id\": j\nn: 80\nq: \"80\"\nb: true\n", Some(&ctx())).unwrap();
        let lit = |p: &str| {
            doc.triples.iter().find(|t| t.predicate.as_str().ends_with(p)).map(|t| t.object.to_string()).unwrap()
        };
        assert!(lit("/n").ends_with("XMLSchema#integer>"), "{}", lit("/n"));
        assert_eq!(lit("/q"), "\"80\"");
        assert!(lit("/b").ends_with("XMLSchema#boolean>"), "{}", lit("/b"));
    }

    #[test]
    fn yaml_without_a_json_form_is_an_error() {
        for (src, what) in [
            ("a: 1\n---\nb: 2\n", "2 documents"),
            ("1: x\n", "not a string"),
            ("a: !!binary aGk=\n", "tag"),
            ("a: !huerto x\n", "tag"),
            ("a: .nan\n", "no JSON form"),
            ("a: 1\nb: [\n", "line 3"),
        ] {
            let err = parse_yamlld(src, Some(&ctx())).err().unwrap().to_string();
            assert!(err.contains(what), "{src:?}: {err}");
        }
    }

    #[test]
    fn a_yaml_document_that_is_not_a_node_object_imports_nothing_or_fails() {
        for src in ["", "~\n", "hola\n", "- 1\n- 2\n"] {
            match parse_yamlld(src, Some(&ctx())) {
                Ok(doc) => assert!(doc.triples.is_empty(), "{src:?}: {:?}", doc.triples),
                Err(e) => assert!(matches!(e, NopalError::RdfParseError(_)), "{src:?}: {e}"),
            }
        }
    }

    #[test]
    fn yaml_aliases_are_expanded() {
        let src = "\"@graph\":\n  - {\"@id\": j, n: &v hola}\n  - {\"@id\": k, n: *v}\n";
        assert_eq!(parse_yamlld(src, Some(&ctx())).unwrap().triples.len(), 2);
    }
}
