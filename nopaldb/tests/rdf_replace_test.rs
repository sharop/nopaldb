//! `RdfImportOptions::replace`: a document becomes the whole truth about the
//! subjects it names. Without it the import only adds (and these tests show
//! what that leaves behind); with it, what the document no longer says is
//! removed, while the node, its id and the edges into it stay.
#![cfg(feature = "owl-import")]

use std::collections::BTreeSet;

use nopaldb::rdf_owl::importer::RdfImportOptions;
use nopaldb::{Graph, Node, PropertyValue};

const P: &str = "@prefix : <https://h.example/> .\n@prefix owl: <http://www.w3.org/2002/07/owl#> .\n\
                 @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n";

const SCHEMA: &str = ":Planta a owl:Class .\n:Hortaliza a owl:Class ; rdfs:subClassOf :Planta .\n:Hierba a owl:Class .\n";

const A_V1: &str = ":a a :Hortaliza ; :nombre \"A\" ; :color \"rojo\" ; :enlaza :c ; :riego [ :litros 3 ] .\n";
const A_V2: &str = ":a a :Hierba ; :nombre \"A2\" ; :riego [ :litros 4 ] .\n";
const B: &str = ":b a :Planta ; :nombre \"B\" ; :enlaza :a .\n";

const A: &str = "https://h.example/a";

fn ttl(body: &str) -> String {
    format!("{P}{body}")
}

fn replacing(iris: &[&str]) -> RdfImportOptions {
    RdfImportOptions::replacing(iris.iter().copied())
}

async fn by_iri(g: &Graph, iri: &str) -> Option<Node> {
    let (nodes, _) = g.export_snapshot(None).await.unwrap();
    nodes.into_iter().find(|n| n.properties.get("iri") == Some(&PropertyValue::String(iri.into())))
}

/// Edges as `source -type-> target`, named by IRI (blank nodes as `_:`).
async fn edges(g: &Graph) -> BTreeSet<String> {
    let (nodes, edges) = g.export_snapshot(None).await.unwrap();
    let name = |id| match nodes.iter().find(|n| n.id == id).and_then(|n| n.properties.get("iri")) {
        Some(PropertyValue::String(s)) if s.starts_with("_:") => "_:".to_string(),
        Some(PropertyValue::String(s)) => s.trim_start_matches("https://h.example/").to_string(),
        _ => "?".to_string(),
    };
    edges.iter().map(|e| format!("{} -{}-> {}", name(e.source), e.edge_type, name(e.target))).collect()
}

async fn blank_count(g: &Graph) -> usize {
    let (nodes, _) = g.export_snapshot(None).await.unwrap();
    nodes
        .iter()
        .filter(|n| matches!(n.properties.get("iri"), Some(PropertyValue::String(s)) if s.starts_with("_:")))
        .count()
}

async fn instance_of(g: &Graph, class: &str) -> Vec<String> {
    let q = format!("find n.nombre from (n) where instanceOf(n, \"{class}\")");
    let r = g.execute_nql(&q).await.unwrap();
    let mut out: Vec<String> = r
        .rows
        .iter()
        .filter_map(|row| match row.values.get("n.nombre") {
            Some(PropertyValue::String(s)) => Some(s.clone()),
            _ => None,
        })
        .collect();
    out.sort();
    out
}

async fn graph_v1() -> Graph {
    let g = Graph::in_memory().await.unwrap();
    g.import_turtle(&ttl(SCHEMA)).await.unwrap();
    g.import_turtle(&ttl(A_V1)).await.unwrap();
    g.import_turtle(&ttl(B)).await.unwrap();
    g
}

#[tokio::test]
async fn without_replace_a_reimport_only_adds() {
    let g = graph_v1().await;
    g.import_turtle(&ttl(A_V2)).await.unwrap();
    let a = by_iri(&g, A).await.unwrap();
    assert_eq!(a.properties.get("color"), Some(&PropertyValue::String("rojo".into())), "stale literal kept");
    assert_eq!(a.label, "Hortaliza", "label of the old type kept");
    assert!(edges(&g).await.contains("a -enlaza-> c"));
    assert_eq!(blank_count(&g).await, 2, "blank nodes pile up");
}

#[tokio::test]
async fn replace_makes_the_document_the_whole_truth() {
    let g = graph_v1().await;
    let id_before = by_iri(&g, A).await.unwrap().id;

    let r = g.import_turtle_with(&ttl(A_V2), &replacing(&[A])).await.unwrap();
    let a = by_iri(&g, A).await.unwrap();

    assert_eq!(a.id, id_before, "same node, same id");
    assert_eq!(a.label, "Hierba", "relabelled with the new type");
    assert_eq!(a.properties.get("nombre"), Some(&PropertyValue::String("A2".into())));
    assert!(!a.properties.contains_key("color"), "dropped literal removed");
    assert!(!a.properties.contains_key("rdf_placeholder"), "{:?}", a.properties);

    let e = edges(&g).await;
    assert!(!e.contains("a -enlaza-> c"), "dropped relation removed: {e:?}");
    assert!(!e.contains("a -instanceOf-> Hortaliza"), "old type removed: {e:?}");
    assert!(e.contains("a -instanceOf-> Hierba"), "{e:?}");
    assert!(e.contains("b -enlaza-> a"), "the edge into it stays: {e:?}");
    assert_eq!(blank_count(&g).await, 1, "the old blank node went with its subject");

    // The taxonomy follows: `instanceOf` answers for the new type only.
    assert_eq!(instance_of(&g, "Hierba").await, vec!["A2".to_string()]);
    assert_eq!(instance_of(&g, "Hortaliza").await, Vec::<String>::new());

    // A retype is a change, not a new instance; `c` loses its only edge but
    // was never named, so it stays.
    assert_eq!(r.instances_added, 0, "{r:?}");
    // `nombre` and `color`; `instanceOf`, `enlaza` and `riego`.
    assert_eq!((r.properties_removed, r.edges_removed), (2, 3), "{r:?}");
    assert_eq!(r.nodes_removed, 1, "the old blank node: {r:?}");
    assert!(by_iri(&g, "https://h.example/c").await.is_some());
}

#[tokio::test]
async fn replacing_with_the_same_document_gives_the_same_graph() {
    let g = graph_v1().await;
    let before = (edges(&g).await, by_iri(&g, A).await.unwrap().properties);
    g.import_turtle_with(&ttl(A_V1), &replacing(&[A])).await.unwrap();
    let after = (edges(&g).await, by_iri(&g, A).await.unwrap().properties);
    assert_eq!(before, after);
    assert_eq!(blank_count(&g).await, 1);
}

#[tokio::test]
async fn a_malformed_document_replaces_nothing() {
    let g = graph_v1().await;
    let before = (edges(&g).await, by_iri(&g, A).await.unwrap().properties);
    assert!(g.import_turtle_with(&ttl(":a :nombre \"roto"), &replacing(&[A])).await.is_err());
    let after = (edges(&g).await, by_iri(&g, A).await.unwrap().properties);
    assert_eq!(before, after);
}

#[tokio::test]
async fn what_an_import_did_not_write_survives() {
    let g = graph_v1().await;
    let mut a = by_iri(&g, A).await.unwrap();
    a.properties.insert("nota_a_mano".into(), PropertyValue::String("x".into()));
    g.add_node(a.clone()).await.unwrap();
    let hand = nopaldb::Edge::new(a.id, by_iri(&g, "https://h.example/b").await.unwrap().id, "manual");
    g.add_edge(hand).await.unwrap();

    g.import_turtle_with(&ttl(A_V2), &replacing(&[A])).await.unwrap();
    let a = by_iri(&g, A).await.unwrap();
    assert_eq!(a.properties.get("nota_a_mano"), Some(&PropertyValue::String("x".into())));
    assert!(edges(&g).await.contains("a -manual-> b"));
}

#[tokio::test]
async fn an_empty_document_deletes_or_leaves_a_placeholder() {
    let g = graph_v1().await;
    // `a` is pointed at by `b`: it stays, as a placeholder with nothing of its own.
    let r = g.import_turtle_with(&ttl(""), &replacing(&[A])).await.unwrap();
    let a = by_iri(&g, A).await.unwrap();
    assert_eq!(a.properties.get("rdf_placeholder"), Some(&PropertyValue::Bool(true)));
    assert!(!a.properties.contains_key("nombre"));
    assert!(!edges(&g).await.iter().any(|e| e.starts_with("a ")), "{:?}", edges(&g).await);
    assert_eq!(blank_count(&g).await, 0);
    assert_eq!(r.nodes_removed, 1, "only the blank node: {r:?}");

    // `b` is pointed at by nothing: it goes.
    let r = g.import_turtle_with(&ttl(""), &replacing(&["https://h.example/b"])).await.unwrap();
    assert!(by_iri(&g, "https://h.example/b").await.is_none());
    assert_eq!(r.nodes_removed, 1, "{r:?}");
    assert_eq!(instance_of(&g, "Planta").await, Vec::<String>::new());

    // A subject the graph never had is not an error.
    let r = g.import_turtle_with(&ttl(""), &replacing(&["https://h.example/nunca"])).await.unwrap();
    assert_eq!((r.properties_removed, r.edges_removed, r.nodes_removed), (0, 0, 0));
}

#[tokio::test]
async fn replacing_a_class_rewires_the_taxonomy() {
    let g = graph_v1().await;
    // Hortaliza is no longer a Planta.
    g.import_turtle_with(&ttl(":Hortaliza a owl:Class .\n"), &replacing(&["https://h.example/Hortaliza"]))
        .await
        .unwrap();
    assert!(!edges(&g).await.contains("Hortaliza -subClassOf-> Planta"));
    // `a` is a Hortaliza; it is no longer a Planta by inheritance.
    assert_eq!(instance_of(&g, "Planta").await, vec!["B".to_string()]);
    assert_eq!(instance_of(&g, "Hortaliza").await, vec!["A".to_string()]);
}

#[cfg(feature = "json-ld")]
#[tokio::test]
async fn jsonld_and_yamlld_take_the_same_option() {
    let ctx = serde_json::json!({"@vocab": "https://h.example/", "@base": "https://h.example/", "enlaza": {"@type": "@id"}});
    let g = Graph::in_memory().await.unwrap();
    g.import_jsonld(r#"{"@id": "a", "@type": "Planta", "color": "rojo", "enlaza": "c"}"#, Some(&ctx))
        .await
        .unwrap();
    g.import_yamlld_with("\"@id\": a\n\"@type\": Planta\nnombre: A\n", Some(&ctx), &replacing(&[A]))
        .await
        .unwrap();
    let a = by_iri(&g, A).await.unwrap();
    assert!(!a.properties.contains_key("color"));
    assert!(!edges(&g).await.contains("a -enlaza-> c"));
    g.import_jsonld_with("{}", Some(&ctx), &replacing(&[A])).await.unwrap();
    assert!(by_iri(&g, A).await.is_none(), "nothing points at it: deleted");
}
