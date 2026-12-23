// tests/ontology_regression_test.rs
//
// What an application still concludes when the same small model reaches the
// engine in different shapes (#525). Each input below carries ONE effect a model
// conversion can have, so that each effect fails its own test:
//
//   - the model as written: the instance query, the impossible class and the
//     export round trip answer as expected;
//   - class IRIs whose separator changed (`#` → `/`): a query by the original
//     IRI comes back empty, while the hierarchy stays connected under the
//     new IRIs;
//   - `owl:disjointWith` dropped: the instance is still found, but the
//     impossible class is no longer detected;
//   - both effects together, and the disjointness restored.
//
// Known losses are pinned as controls: what the engine answers today, with a
// comment. A change in one of them is not a failure to silence: explain it in
// the CHANGELOG and update the expectation.
//
// Fictional domain: records, invoices and people of a made-up registry.

use std::collections::BTreeSet;

use nopaldb::reasoner::ELReasoner;
use nopaldb::{Graph, Result};

const NS: &str = "https://lab.example/r#";

/// The model as written: Invoice ⊑ TaxRecord ⊑ Record, Person disjoint with
/// Record, and an object property with a domain and a range.
const MODEL: &str = r#"
@prefix :     <https://lab.example/r#> .
@prefix owl:  <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
<https://lab.example/r> a owl:Ontology .
:Record    a owl:Class .
:TaxRecord a owl:Class ; rdfs:subClassOf :Record .
:Invoice   a owl:Class ; rdfs:subClassOf :TaxRecord .
:Person    a owl:Class ; owl:disjointWith :Record .
:issuer    a owl:ObjectProperty ; rdfs:domain :Invoice ; rdfs:range :Person .
"#;

/// The same model with the separator of three class IRIs changed from `#`
/// to `/` (Invoice keeps `#`). The disjointness is kept, between the new
/// IRIs.
const SEPARATOR_CHANGED: &str = r#"
@prefix owl:  <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix s:    <https://lab.example/r/> .
s:Record a owl:Class .
s:TaxRecord a owl:Class ; rdfs:subClassOf s:Record .
<https://lab.example/r#Invoice> a owl:Class ; rdfs:subClassOf s:TaxRecord .
s:Person a owl:Class ; owl:disjointWith s:Record .
"#;

/// The model as written without its `owl:disjointWith`.
const DISJOINTNESS_DROPPED: &str = r#"
@prefix :     <https://lab.example/r#> .
@prefix owl:  <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
:Record    a owl:Class .
:TaxRecord a owl:Class ; rdfs:subClassOf :Record .
:Invoice   a owl:Class ; rdfs:subClassOf :TaxRecord .
:Person    a owl:Class .
"#;

/// Both effects: the separator changed and the disjointness dropped.
const BOTH_EFFECTS: &str = r#"
@prefix owl:  <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix s:    <https://lab.example/r/> .
s:Record a owl:Class .
s:TaxRecord a owl:Class ; rdfs:subClassOf s:Record .
<https://lab.example/r#Invoice> a owl:Class ; rdfs:subClassOf s:TaxRecord .
s:Person a owl:Class .
"#;

/// An instance, stated by the application in the original vocabulary.
const INSTANCE: &str = "<https://lab.example/r#inv1> a <https://lab.example/r#Invoice> .";

/// A class that inherits from Invoice and from Person: necessarily empty
/// while Person is disjoint with Record. Stated in the original vocabulary.
const IMPOSSIBLE: &str = r#"
<https://lab.example/r#Impossible> a <http://www.w3.org/2002/07/owl#Class> ;
    <http://www.w3.org/2000/01/rdf-schema#subClassOf>
        <https://lab.example/r#Invoice>, <https://lab.example/r#Person> .
"#;

/// The disjointness restored from the source, on top of [`DISJOINTNESS_DROPPED`].
const DISJOINTNESS_RESTORED: &str = r#"
<https://lab.example/r#Person> <http://www.w3.org/2002/07/owl#disjointWith> <https://lab.example/r#Record> .
"#;

fn r(local: &str) -> String {
    format!("{NS}{local}")
}

/// IRIs of the nodes `instanceOf` the class with this IRI, through NQL.
async fn members(graph: &Graph, class_iri: &str) -> Result<BTreeSet<String>> {
    let result = graph
        .execute_nql(&format!(r#"find n.iri from (n) where instanceOf(n, "{class_iri}")"#))
        .await?;
    Ok(result
        .rows()
        .iter()
        .filter_map(|row| row.get("n.iri").and_then(|v| v.as_str()).map(str::to_string))
        .collect())
}

/// How many classes the reasoner finds unsatisfiable, loaded from the graph.
async fn unsatisfiable(graph: &Graph) -> Result<usize> {
    let mut reasoner = ELReasoner::from_graph_at(graph, u64::MAX).await?;
    Ok(reasoner.unsatisfiable_classes().len())
}

/// Imports `model`, then the instance and the impossible class: what the
/// application would do after receiving the model.
async fn load(model: &str) -> Result<Graph> {
    let graph = Graph::in_memory().await?;
    graph.import_turtle(model).await?;
    graph.import_turtle(INSTANCE).await?;
    graph.import_turtle(IMPOSSIBLE).await?;
    Ok(graph)
}

fn one(iri: &str) -> BTreeSet<String> {
    BTreeSet::from([iri.to_string()])
}

// ---- the model as written ----------------------------------------------------

#[tokio::test]
async fn the_model_as_written_answers_the_instance_and_the_impossible_class() -> Result<()> {
    let graph = load(MODEL).await?;
    assert_eq!(members(&graph, &r("Record")).await?, one(&r("inv1")), "Invoice ⊑ TaxRecord ⊑ Record");
    assert_eq!(unsatisfiable(&graph).await?, 1, "Impossible ⊑ Invoice ⊓ Person, Person disjoint with Record");
    Ok(())
}

#[tokio::test]
async fn the_direct_round_trip_keeps_classes_subclasses_and_disjointness() -> Result<()> {
    let graph = Graph::in_memory().await?;
    let imported = graph.import_turtle(MODEL).await?;
    assert_eq!(imported.classes_added, 4);
    assert_eq!(imported.subclass_edges_added, 2);
    assert_eq!(imported.disjoint_pairs_added, 1);

    let export = graph.export_turtle().await?;
    assert_eq!(export.report.classes, 4);
    assert_eq!(export.report.subclass_edges, 2);
    assert_eq!(export.report.edges, 1, "the disjoint pair");
    assert!(export.report.skipped.is_empty(), "{:?}", export.report.skipped);

    // The exported document, read back, gives the same answers.
    let again = load(&export.turtle).await?;
    assert_eq!(members(&again, &r("Record")).await?, one(&r("inv1")));
    assert_eq!(unsatisfiable(&again).await?, 1);
    Ok(())
}

/// Control, known loss: `rdfs:domain` and `rdfs:range` are not read, so they
/// are counted as skipped and are missing from the export. They are lost on
/// the direct path already, before any conversion. The four skipped triples
/// are the ontology header, the property declaration, its domain and its
/// range; there is no warning for them, but `skipped` names each one (#527).
#[tokio::test]
async fn control_domain_and_range_are_dropped_on_the_direct_path() -> Result<()> {
    let graph = Graph::in_memory().await?;
    let imported = graph.import_turtle(MODEL).await?;
    assert_eq!(imported.triples_skipped, 4, "header, property declaration, domain and range");
    assert!(imported.warnings.is_empty(), "{:?}", imported.warnings);
    let lost: Vec<_> = imported.skipped.iter().map(|t| (t.subject.as_str(), t.predicate.as_str())).collect();
    assert_eq!(
        lost,
        [
            ("https://lab.example/r", "http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
            ("https://lab.example/r#issuer", "http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
            ("https://lab.example/r#issuer", "http://www.w3.org/2000/01/rdf-schema#domain"),
            ("https://lab.example/r#issuer", "http://www.w3.org/2000/01/rdf-schema#range"),
        ],
        "{:?}",
        imported.skipped
    );

    let export = graph.export_turtle().await?;
    assert!(!export.turtle.contains("domain"), "{}", export.turtle);
    assert!(!export.turtle.contains("range"), "{}", export.turtle);
    Ok(())
}

// ---- one effect at a time ------------------------------------------------------

#[tokio::test]
async fn a_changed_separator_empties_the_query_by_the_original_iri() -> Result<()> {
    let graph = load(SEPARATOR_CHANGED).await?;
    assert!(members(&graph, &r("Record")).await?.is_empty(), "the original IRI names no class now");
    assert_eq!(
        members(&graph, "https://lab.example/r/Record").await?,
        one(&r("inv1")),
        "the hierarchy stays connected under the new IRIs"
    );

    // The disjointness survived between the new IRIs: stated in the new
    // vocabulary, the impossible class is still detected.
    let same = Graph::in_memory().await?;
    same.import_turtle(SEPARATOR_CHANGED).await?;
    same.import_turtle(
        r#"<https://lab.example/r/Impossible> a <http://www.w3.org/2002/07/owl#Class> ;
            <http://www.w3.org/2000/01/rdf-schema#subClassOf>
                <https://lab.example/r#Invoice>, <https://lab.example/r/Person> ."#,
    )
    .await?;
    assert_eq!(unsatisfiable(&same).await?, 1);
    Ok(())
}

#[tokio::test]
async fn a_dropped_disjointness_hides_the_impossible_class() -> Result<()> {
    let graph = load(DISJOINTNESS_DROPPED).await?;
    assert_eq!(members(&graph, &r("Record")).await?, one(&r("inv1")), "the instance is still found");
    assert_eq!(unsatisfiable(&graph).await?, 0, "nothing makes Impossible empty");
    Ok(())
}

#[tokio::test]
async fn both_effects_lose_both_answers() -> Result<()> {
    let graph = load(BOTH_EFFECTS).await?;
    assert!(members(&graph, &r("Record")).await?.is_empty());
    assert_eq!(unsatisfiable(&graph).await?, 0);
    Ok(())
}

#[tokio::test]
async fn restoring_the_disjointness_brings_the_impossible_class_back() -> Result<()> {
    let graph = load(DISJOINTNESS_DROPPED).await?;
    graph.import_turtle(DISJOINTNESS_RESTORED).await?;
    assert_eq!(members(&graph, &r("Record")).await?, one(&r("inv1")));
    assert_eq!(unsatisfiable(&graph).await?, 1);
    Ok(())
}

// ---- same local name, two namespaces -----------------------------------------

/// Two classes named `Record` in different namespaces stay two classes: each
/// full IRI finds only its own instances, and the import says how the second
/// one was labelled. A query by the bare label resolves to the first one.
#[tokio::test]
async fn same_local_name_in_two_namespaces_stays_two_classes() -> Result<()> {
    let graph = Graph::in_memory().await?;
    let report = graph
        .import_turtle(
            r#"
@prefix a:    <https://a.example/ns#> .
@prefix b:    <https://b.example/ns#> .
@prefix owl:  <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
a:Record  a owl:Class .
b:Record  a owl:Class .
a:Invoice a owl:Class ; rdfs:subClassOf a:Record .
a:x a a:Invoice .
b:y a b:Record .
"#,
        )
        .await?;
    assert_eq!(report.classes_added, 3);
    assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
    assert!(report.warnings[0].contains("b:Record"), "{}", report.warnings[0]);

    assert_eq!(members(&graph, "https://a.example/ns#Record").await?, one("https://a.example/ns#x"));
    assert_eq!(members(&graph, "https://b.example/ns#Record").await?, one("https://b.example/ns#y"));
    assert_eq!(members(&graph, "Record").await?, one("https://a.example/ns#x"), "the bare label is the first class");
    Ok(())
}

// ---- validation: what the boolean does not say ---------------------------------

const SHAPE: &str = r#"
@prefix :   <https://lab.example/r#> .
@prefix sh: <http://www.w3.org/ns/shacl#> .
:S a sh:NodeShape ; sh:targetClass :Record ;
   sh:property [ sh:path :number ; sh:minCount 1 ; sh:maxCount 1 ; sh:pattern "^[A-Z][0-9]+$" ] .
"#;

const CLOSED: &str = r#"
@prefix :   <https://lab.example/r#> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix sh: <http://www.w3.org/ns/shacl#> .
:S sh:closed true ; sh:ignoredProperties ( rdf:type ) .
"#;

/// Validates `SHAPE` (plus `extra_shapes`) on the model with `inv1` and its
/// properties: `(conforms, failed components, ignored terms, notes)`.
async fn validate(props: &str, extra_shapes: &str) -> Result<(bool, Vec<String>, usize, usize)> {
    let graph = Graph::in_memory().await?;
    graph.import_turtle(MODEL).await?;
    let instance = if props.is_empty() {
        format!("<{NS}inv1> a <{NS}Invoice> .")
    } else {
        format!("@prefix : <{NS}> .\n:inv1 a :Invoice ; {props} .")
    };
    graph.import_turtle(&instance).await?;
    let (report, shapes) = graph.validate_shapes(&format!("{SHAPE}\n{extra_shapes}")).await?;
    let mut failed: Vec<String> = report.violations.iter().map(|v| v.constraint.clone()).collect();
    failed.sort();
    Ok((report.conforms, failed, shapes.ignored.len(), report.notes.len()))
}

#[tokio::test]
async fn the_four_supported_cases_give_the_expected_component() -> Result<()> {
    // The target reaches inv1 through Invoice ⊑ TaxRecord ⊑ Record.
    assert_eq!(validate(r#":number "A1""#, "").await?, (true, vec![], 0, 0));
    assert_eq!(validate("", "").await?, (false, vec!["sh:MinCountConstraintComponent".into()], 0, 0));
    assert_eq!(
        validate(r#":number "A1", "B2""#, "").await?,
        (false, vec!["sh:MaxCountConstraintComponent".into()], 0, 0)
    );
    assert_eq!(
        validate(r#":number "abc""#, "").await?,
        (false, vec!["sh:PatternConstraintComponent".into()], 0, 0)
    );
    Ok(())
}

/// Control, known gap: `sh:closed` is not implemented. A closed shape with
/// an extra property conforms; the shapes report names the two terms it did
/// not check (`sh:closed`, `sh:ignoredProperties`). Reading only `conforms`
/// accepts what a complete validator rejects.
#[tokio::test]
async fn control_a_closed_shape_conforms_and_reports_what_it_did_not_check() -> Result<()> {
    assert_eq!(validate(r#":number "A1" ; :extra "x""#, CLOSED).await?, (true, vec![], 2, 0));
    Ok(())
}

/// A closed shape that also fails a supported rule: the violation is
/// reported, and so are the unchecked terms. Partial coverage never hides a
/// violation found.
#[tokio::test]
async fn a_closed_shape_with_a_failing_rule_reports_both() -> Result<()> {
    assert_eq!(
        validate(r#":number "abc" ; :extra "x""#, CLOSED).await?,
        (false, vec!["sh:PatternConstraintComponent".into()], 2, 0)
    );
    Ok(())
}

/// Control: a target class with no instances yields a conforming report with
/// no violations and no note. Since #529 `coverage` tells "no record was
/// there to check" from "every record passed": one target, zero focus nodes.
#[tokio::test]
async fn control_a_target_with_no_focus_nodes_conforms_and_coverage_shows_it() -> Result<()> {
    let graph = Graph::in_memory().await?;
    graph.import_turtle(MODEL).await?;
    let (report, shapes) = graph.validate_shapes(SHAPE).await?;
    assert_eq!((shapes.shapes, shapes.property_shapes, shapes.constraints), (1, 1, 3));
    assert!(report.conforms);
    assert!(report.violations.is_empty());
    assert!(report.notes.is_empty(), "{:?}", report.notes);
    assert!(shapes.ignored.is_empty(), "{:?}", shapes.ignored);
    let c = &report.coverage;
    assert_eq!((c.len(), c[0].targets, c[0].focus_nodes, c[0].constraints), (1, 1, 0, 3), "{c:?}");
    Ok(())
}
