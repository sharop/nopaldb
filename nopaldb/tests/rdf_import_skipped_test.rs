//! What an RDF import leaves out, triple by triple and with its cause
//! (`ImportReport::skipped`, #527): one test per cause, the sum against
//! `triples_skipped`, and the same breakdown from Turtle, JSON-LD and YAML-LD.
#![cfg(feature = "owl-import")]

use nopaldb::rdf_owl::importer::{ImportReport, SkipCause};
use nopaldb::Graph;

const R: &str = "https://lab.example/r#";
const OWL: &str = "http://www.w3.org/2002/07/owl#";
const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const RDFS: &str = "http://www.w3.org/2000/01/rdf-schema#";

const PREFIXES: &str = r#"
@prefix :     <https://lab.example/r#> .
@prefix owl:  <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
"#;

/// A small model with a declared property: its header, its declaration and
/// the property's domain and range leave nothing in the graph.
const MODEL: &str = r#"
<https://lab.example/r> a owl:Ontology .
:Record  a owl:Class .
:Invoice a owl:Class ; rdfs:subClassOf :Record .
:Person  a owl:Class .
:issuer  a owl:ObjectProperty ; rdfs:domain :Invoice ; rdfs:range :Person .
"#;

async fn import(body: &str) -> ImportReport {
    let g = Graph::in_memory().await.unwrap();
    g.import_turtle(&format!("{PREFIXES}{body}")).await.unwrap()
}

/// `(subject, predicate, object, cause)` of every skipped triple.
fn entries(report: &ImportReport) -> Vec<(String, String, String, SkipCause)> {
    assert_eq!(report.skipped.len(), report.triples_skipped, "the list is the count: {report:?}");
    report
        .skipped
        .iter()
        .map(|t| (t.subject.clone(), t.predicate.clone(), t.object.clone(), t.cause))
        .collect()
}

fn e(s: &str, p: &str, o: &str, c: SkipCause) -> (String, String, String, SkipCause) {
    (s.to_string(), p.to_string(), o.to_string(), c)
}

#[tokio::test]
async fn a_declared_property_loses_its_domain_and_range_as_a_vocabulary_subject() {
    let report = import(MODEL).await;
    let issuer = format!("{R}issuer");
    assert_eq!(
        entries(&report),
        vec![
            e("https://lab.example/r", RDF_TYPE, &format!("{OWL}Ontology"), SkipCause::VocabularySubject),
            e(&issuer, RDF_TYPE, &format!("{OWL}ObjectProperty"), SkipCause::VocabularySubject),
            e(&issuer, &format!("{RDFS}domain"), &format!("{R}Invoice"), SkipCause::VocabularySubject),
            e(&issuer, &format!("{RDFS}range"), &format!("{R}Person"), SkipCause::VocabularySubject),
        ],
        "in document order"
    );
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
}

#[tokio::test]
async fn a_domain_on_an_undeclared_property_is_an_unmodelled_predicate() {
    let report = import(
        r#"
:Invoice a owl:Class .
:Bill    a owl:Class ; owl:equivalentClass :Invoice .
:issuer  rdfs:domain :Invoice .
"#,
    )
    .await;
    assert_eq!(
        entries(&report),
        vec![
            e(&format!("{R}Bill"), &format!("{OWL}equivalentClass"), &format!("{R}Invoice"), SkipCause::UnmodelledPredicate),
            e(&format!("{R}issuer"), &format!("{RDFS}domain"), &format!("{R}Invoice"), SkipCause::UnmodelledPredicate),
        ]
    );
}

#[tokio::test]
async fn a_reserved_type_beside_a_class_declaration_is_a_reserved_type() {
    let report = import(":Record a owl:Class , owl:Thing .\n").await;
    assert_eq!(entries(&report), vec![e(&format!("{R}Record"), RDF_TYPE, &format!("{OWL}Thing"), SkipCause::ReservedType)]);
}

#[tokio::test]
async fn a_literal_where_a_resource_is_expected_is_a_literal_object() {
    let report = import(
        r#"
:Record a owl:Class ; rdfs:subClassOf "Top" ; owl:disjointWith "Other" .
:inv1   a "Record" .
"#,
    )
    .await;
    assert_eq!(
        entries(&report),
        vec![
            e(&format!("{R}Record"), &format!("{RDFS}subClassOf"), "\"Top\"", SkipCause::LiteralObject),
            e(&format!("{R}Record"), &format!("{OWL}disjointWith"), "\"Other\"", SkipCause::LiteralObject),
            e(&format!("{R}inv1"), RDF_TYPE, "\"Record\"", SkipCause::LiteralObject),
        ]
    );
}

#[tokio::test]
async fn nothing_and_a_self_disjoint_class_are_listed_and_also_warned() {
    let report = import(
        r#"
:Record a owl:Class ; rdfs:subClassOf owl:Nothing .
:Person a owl:Class ; owl:disjointWith :Person .
"#,
    )
    .await;
    assert_eq!(
        entries(&report),
        vec![
            e(&format!("{R}Record"), &format!("{RDFS}subClassOf"), &format!("{OWL}Nothing"), SkipCause::Nothing),
            e(&format!("{R}Person"), &format!("{OWL}disjointWith"), &format!("{R}Person"), SkipCause::SelfDisjoint),
        ]
    );
    assert_eq!(report.warnings.len(), 2, "{:?}", report.warnings);
}

#[tokio::test]
async fn what_the_graph_keeps_is_never_listed() {
    let report = import(
        r#"
:Record  a owl:Class ; rdfs:label "Record" ; rdfs:comment "Any record" .
:Invoice a owl:Class ; rdfs:subClassOf :Record ; owl:disjointWith :Person .
:Person  a owl:Class .
:inv1    a :Invoice , owl:NamedIndividual ; :number "A1" ; :issuer :p1 .
"#,
    )
    .await;
    assert!(entries(&report).is_empty(), "{report:?}");
}

/// Not only schema: reserved statements on individuals and the cells of an
/// RDF collection are skipped once per individual or per cell, so the list
/// grows with the data. Fixes today's answer; reading any of them changes it.
#[tokio::test]
async fn reserved_statements_on_data_are_listed_once_per_individual() {
    let mut body = String::from(":Invoice a owl:Class .\n");
    for i in 0..3 {
        body.push_str(&format!(
            ":inv{i} a :Invoice , owl:Thing ; owl:sameAs :bill{i} ; rdfs:seeAlso :page{i} ; :lines ( :l{i}a :l{i}b ) .\n"
        ));
    }
    let report = import(&body).await;
    let mut tally = std::collections::BTreeMap::new();
    for (_, p, _, c) in entries(&report) {
        *tally.entry((c.as_str(), p.rsplit(['#', '/']).next().unwrap().to_string())).or_insert(0) += 1;
    }
    let t = |c: SkipCause, p: &str| tally.get(&(c.as_str(), p.to_string())).copied().unwrap_or(0);
    assert_eq!(t(SkipCause::ReservedType, "type"), 3, "{tally:?}");
    assert_eq!(t(SkipCause::UnmodelledPredicate, "sameAs"), 3, "{tally:?}");
    assert_eq!(t(SkipCause::UnmodelledPredicate, "seeAlso"), 3, "{tally:?}");
    assert_eq!(t(SkipCause::UnmodelledPredicate, "first"), 6, "two cells per list: {tally:?}");
    assert_eq!(t(SkipCause::UnmodelledPredicate, "rest"), 6, "{tally:?}");
    assert_eq!(report.triples_skipped, 21);
}

#[tokio::test]
async fn a_second_import_lists_what_it_counts() {
    let g = Graph::in_memory().await.unwrap();
    let doc = format!("{PREFIXES}{MODEL}");
    let first = g.import_turtle(&doc).await.unwrap();
    let second = g.import_turtle(&doc).await.unwrap();
    assert_eq!(entries(&first).len(), 4);
    assert_eq!(entries(&second), entries(&first), "the vocabulary is skipped again, not stored");
}

#[test]
fn every_cause_has_a_stable_name() {
    let names: Vec<_> = [
        SkipCause::VocabularySubject,
        SkipCause::UnmodelledPredicate,
        SkipCause::ReservedType,
        SkipCause::LiteralObject,
        SkipCause::Nothing,
        SkipCause::SelfDisjoint,
    ]
    .iter()
    .map(|c| c.to_string())
    .collect();
    assert_eq!(
        names,
        ["vocabulary_subject", "unmodelled_predicate", "reserved_type", "literal_object", "nothing", "self_disjoint"]
    );
}

#[cfg(feature = "json-ld")]
mod other_syntaxes {
    use super::*;

    const JSON: &str = r#"{
  "@context": {
    "owl": "http://www.w3.org/2002/07/owl#",
    "rdfs": "http://www.w3.org/2000/01/rdf-schema#",
    "r": "https://lab.example/r#"
  },
  "@graph": [
    {"@id": "https://lab.example/r", "@type": "owl:Ontology"},
    {"@id": "r:Record", "@type": "owl:Class"},
    {"@id": "r:Invoice", "@type": "owl:Class", "rdfs:subClassOf": {"@id": "r:Record"}},
    {"@id": "r:Person", "@type": "owl:Class"},
    {"@id": "r:issuer", "@type": "owl:ObjectProperty",
     "rdfs:domain": {"@id": "r:Invoice"}, "rdfs:range": {"@id": "r:Person"}}
  ]
}"#;

    const YAML: &str = r#"
"@context":
  owl: "http://www.w3.org/2002/07/owl#"
  rdfs: "http://www.w3.org/2000/01/rdf-schema#"
  r: "https://lab.example/r#"
"@graph":
  - {"@id": "https://lab.example/r", "@type": "owl:Ontology"}
  - {"@id": "r:Record", "@type": "owl:Class"}
  - {"@id": "r:Invoice", "@type": "owl:Class", "rdfs:subClassOf": {"@id": "r:Record"}}
  - {"@id": "r:Person", "@type": "owl:Class"}
  - "@id": "r:issuer"
    "@type": "owl:ObjectProperty"
    "rdfs:domain": {"@id": "r:Invoice"}
    "rdfs:range": {"@id": "r:Person"}
"#;

    fn sorted(report: &ImportReport) -> Vec<(String, String, String, SkipCause)> {
        let mut v = entries(report);
        v.sort_by(|a, b| (&a.0, &a.1, &a.2).cmp(&(&b.0, &b.1, &b.2)));
        v
    }

    #[tokio::test]
    async fn turtle_jsonld_and_yamlld_skip_the_same_triples_for_the_same_cause() {
        let turtle = import(MODEL).await;
        let j = Graph::in_memory().await.unwrap();
        let json = j.import_jsonld(JSON, None).await.unwrap();
        let y = Graph::in_memory().await.unwrap();
        let yaml = y.import_yamlld(YAML, None).await.unwrap();

        let expected = sorted(&turtle);
        assert_eq!(expected.len(), 4);
        assert_eq!(sorted(&json), expected, "JSON-LD");
        assert_eq!(sorted(&yaml), expected, "YAML-LD");
    }
}
