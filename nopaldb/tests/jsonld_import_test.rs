//! JSON-LD and YAML-LD import: the same content in Turtle, JSON-LD and
//! YAML-LD gives the same graph, a re-import writes nothing, and what cannot
//! be imported (a remote context, a named graph) fails before any write.
#![cfg(feature = "json-ld")]

use std::collections::BTreeSet;

use nopaldb::{Graph, NopalError, PropertyValue};

const TTL: &str = r#"
@prefix : <https://huerto.example/> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .

:Planta a owl:Class .
:Hortaliza a owl:Class ; rdfs:subClassOf :Planta .
:Plaga a owl:Class .

:jitomate a :Hortaliza ;
    :nombre "Jitomate" ;
    :dias "80"^^xsd:integer ;
    :sembrado "2026-03-01"^^xsd:date ;
    :nota "rojo"@es ;
    :riego [ :litros "3"^^xsd:integer ] ;
    :vecinoDe :albahaca ;
    :atacadoPor :mosca .
:albahaca a :Hortaliza ; :nombre "Albahaca" .
:mosca a :Plaga ; :nombre "Mosca blanca" .
"#;

/// The context a caller would compose (from a folder of `_context` files,
/// say): it is passed in, never fetched.
const CONTEXT: &str = r#"{
  "@vocab": "https://huerto.example/",
  "@base": "https://huerto.example/",
  "owl": "http://www.w3.org/2002/07/owl#",
  "rdfs": "http://www.w3.org/2000/01/rdf-schema#",
  "xsd": "http://www.w3.org/2001/XMLSchema#",
  "id": "@id",
  "type": "@type",
  "subClassOf": {"@id": "rdfs:subClassOf", "@type": "@id"},
  "vecinoDe": {"@type": "@id"},
  "atacadoPor": {"@type": "@id"},
  "dias": {"@type": "xsd:integer"},
  "sembrado": {"@type": "xsd:date"}
}"#;

const JSON: &str = r#"{
  "@context": {"nota": {"@language": "es"}},
  "@graph": [
    {"id": "Planta", "type": "owl:Class"},
    {"id": "Hortaliza", "type": "owl:Class", "subClassOf": "Planta"},
    {"id": "Plaga", "type": "owl:Class"},
    {"id": "jitomate", "type": "Hortaliza", "nombre": "Jitomate", "dias": "80",
     "sembrado": "2026-03-01", "nota": "rojo", "riego": {"litros": 3},
     "vecinoDe": "albahaca", "atacadoPor": "mosca"},
    {"id": "albahaca", "type": "Hortaliza", "nombre": "Albahaca"},
    {"id": "mosca", "type": "Plaga", "nombre": "Mosca blanca"}
  ]
}"#;

const YAML: &str = r#"
"@context":
  nota: {"@language": "es"}
"@graph":
  - {id: Planta, type: "owl:Class"}
  - {id: Hortaliza, type: "owl:Class", subClassOf: Planta}
  - {id: Plaga, type: "owl:Class"}
  - id: jitomate
    type: Hortaliza
    nombre: Jitomate
    dias: "80"
    sembrado: "2026-03-01"
    nota: rojo
    riego: {litros: 3}
    vecinoDe: albahaca
    atacadoPor: mosca
  - {id: albahaca, type: Hortaliza, nombre: Albahaca}
  - {id: mosca, type: Plaga, nombre: Mosca blanca}
"#;

fn context() -> serde_json::Value {
    serde_json::from_str(CONTEXT).unwrap()
}

/// The graph without ids: nodes as `label kind props`, edges as
/// `source -type-> target props`, named by IRI. A blank node's IRI carries
/// the hash of its document, which differs between syntaxes by design, so it
/// is written as `_:blank`, and so is the label it gives the node.
async fn canon(g: &Graph) -> (BTreeSet<String>, BTreeSet<String>) {
    let (nodes, edges) = g.export_snapshot(None).await.unwrap();
    let show = |v: &PropertyValue| match v {
        PropertyValue::String(s) if s.starts_with("_:") => "_:blank".to_string(),
        other => format!("{other:?}"),
    };
    let props = |p: &std::collections::HashMap<String, PropertyValue>| {
        let mut out: Vec<_> = p.iter().map(|(k, v)| format!("{k}={}", show(v))).collect();
        out.sort();
        out.join(" ")
    };
    let name = |id| {
        let n = nodes.iter().find(|n| n.id == id).unwrap();
        n.properties.get("iri").map(show).unwrap_or_else(|| n.label.clone())
    };
    // A blank node's label is its document-scoped name as well.
    let label = |n: &nopaldb::Node| match n.properties.get("iri") {
        Some(PropertyValue::String(s)) if s.starts_with("_:") => "_:blank".to_string(),
        _ => n.label.clone(),
    };
    let ns = nodes.iter().map(|n| format!("{} {:?} {}", label(n), n.kind, props(&n.properties))).collect();
    let es = edges
        .iter()
        .map(|e| format!("{} -{}-> {} {}", name(e.source), e.edge_type, name(e.target), props(&e.properties)))
        .collect();
    (ns, es)
}

#[tokio::test]
async fn turtle_jsonld_and_yamlld_give_the_same_graph() {
    let t = Graph::in_memory().await.unwrap();
    let rt = t.import_turtle(TTL).await.unwrap();
    let j = Graph::in_memory().await.unwrap();
    let rj = j.import_jsonld(JSON, Some(&context())).await.unwrap();
    let y = Graph::in_memory().await.unwrap();
    let ry = y.import_yamlld(YAML, Some(&context())).await.unwrap();

    let expected = canon(&t).await;
    assert_eq!(canon(&j).await, expected, "JSON-LD");
    assert_eq!(canon(&y).await, expected, "YAML-LD");
    for r in [&rt, &rj, &ry] {
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        assert_eq!(r.skipped.len(), r.triples_skipped);
        assert_eq!(
            (r.classes_added, r.subclass_edges_added, r.instances_added, r.edges_created, r.triples_skipped),
            (rt.classes_added, rt.subclass_edges_added, rt.instances_added, rt.edges_created, rt.triples_skipped)
        );
    }
    assert_eq!(rt.classes_added, 3);
    assert_eq!(rt.instances_added, 3);

    // The catalog keeps the context's prefixes, not its terms or keyword
    // aliases (the exporter writes them as `@prefix`).
    let prefixes = j.rdf_prefixes().await.unwrap();
    assert_eq!(prefixes.get("rdfs").map(String::as_str), Some("http://www.w3.org/2000/01/rdf-schema#"));
    for term in ["id", "type", "subClassOf", "vecinoDe", "dias", "nota"] {
        assert!(!prefixes.contains_key(term), "{term} in {prefixes:?}");
    }
}

#[tokio::test]
async fn a_reimport_writes_nothing() {
    let g = Graph::in_memory().await.unwrap();
    g.import_yamlld(YAML, Some(&context())).await.unwrap();
    g.import_jsonld(JSON, Some(&context())).await.unwrap();
    let before = canon(&g).await;
    let (n0, e0) = g.export_snapshot(None).await.unwrap();

    let y = g.import_yamlld(YAML, Some(&context())).await.unwrap();
    let j = g.import_jsonld(JSON, Some(&context())).await.unwrap();
    for r in [&y, &j] {
        assert_eq!(
            (r.classes_added, r.subclass_edges_added, r.instances_added, r.edges_created, r.placeholders_created),
            (0, 0, 0, 0, 0),
            "{r:?}"
        );
    }
    let (n1, e1) = g.export_snapshot(None).await.unwrap();
    assert_eq!((n0.len(), e0.len()), (n1.len(), e1.len()));
    assert_eq!(canon(&g).await, before);
}

#[tokio::test]
async fn what_cannot_be_imported_fails_before_any_write() {
    let g = Graph::in_memory().await.unwrap();

    let remote = r#"{"@context": "https://ejemplo.invalid/huerto.jsonld", "@id": "x", "n": "y"}"#;
    match g.import_jsonld(remote, None).await {
        Err(NopalError::RdfRemoteContext(iri)) => assert_eq!(iri, "https://ejemplo.invalid/huerto.jsonld"),
        other => panic!("expected RdfRemoteContext, got {other:?}"),
    }
    let remote_yaml = "\"@context\": https://ejemplo.invalid/huerto.jsonld\nid: x\n";
    assert!(matches!(g.import_yamlld(remote_yaml, None).await, Err(NopalError::RdfRemoteContext(_))));

    let named = r#"{"@id": "huerto-2026", "@graph": [{"@id": "jitomate", "nombre": "Jitomate"}]}"#;
    let err = g.import_jsonld(named, Some(&context())).await.unwrap_err();
    assert!(matches!(err, NopalError::RdfParseError(ref m) if m.contains("named graph")), "{err}");

    let (nodes, edges) = g.export_snapshot(None).await.unwrap();
    assert!(nodes.is_empty() && edges.is_empty(), "{nodes:?} {edges:?}");
}

#[tokio::test]
async fn warnings_take_the_place_of_the_turtle_ones() {
    let g = Graph::in_memory().await.unwrap();
    // No `@base`: `jitomate` is relative. No term for `titulo`: dropped.
    let src = r#"{"@context": {"@vocab": "https://huerto.example/", "titulo": null},
                  "@id": "jitomate", "nombre": "Jitomate"}"#;
    let r = g.import_jsonld(src, None).await.unwrap();
    assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
    assert!(r.warnings[0].contains("@base"), "{}", r.warnings[0]);

    let frontmatter = "titulo: Diario del huerto\ntags: [riego]\n\"@id\": https://huerto.example/diario\n\
                       \"https://huerto.example/autor\": Ana\n";
    let r = g.import_yamlld(frontmatter, None).await.unwrap();
    assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
    assert!(r.warnings[0].contains("tags, titulo"), "{}", r.warnings[0]);
}

#[tokio::test]
async fn a_jsonld_import_exports_as_turtle_and_comes_back() {
    let g = Graph::in_memory().await.unwrap();
    g.import_jsonld(JSON, Some(&context())).await.unwrap();
    let nopaldb::rdf_owl::exporter::TurtleExport { turtle: ttl, report } = g.export_turtle().await.unwrap();
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);

    let back = Graph::in_memory().await.unwrap();
    back.import_turtle(&ttl).await.unwrap();
    let (a, b) = (canon(&g).await, canon(&back).await);
    assert_eq!(a, b, "{ttl}");
}
