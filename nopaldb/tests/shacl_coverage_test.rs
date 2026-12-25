// tests/shacl_coverage_test.rs
//
// How much each shape reached in a validation (`ValidationReport::coverage`,
// #529): "nothing to check" is told apart from "everything passed" without
// changing `conforms`. Fictional domain: records and invoices.

use nopaldb::{Graph, Result, ShapeCoverage};

const DATA: &str = r#"
@prefix :     <https://lab.example/r#> .
@prefix owl:  <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
:Record  a owl:Class .
:Invoice a owl:Class ; rdfs:subClassOf :Record .
:Person  a owl:Class .
:rec1 a :Record  ; :number "R1" .
:inv1 a :Invoice ; :number "A1" ; :issuer :p1 .
:inv2 a :Invoice ; :number "A2" ; :issuer :p1 .
:p1   a :Person  ; :name "Ana" .
"#;

const PREFIXES: &str = r#"
@prefix sh:  <http://www.w3.org/ns/shacl#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix :    <https://lab.example/r#> .
"#;

async fn validate(data: &str, shapes: &str) -> Result<(nopaldb::ValidationReport, nopaldb::ShapesReport)> {
    let graph = Graph::in_memory().await?;
    if !data.is_empty() {
        graph.import_turtle(data).await?;
    }
    graph.validate_shapes(&format!("{PREFIXES}{shapes}")).await
}

/// `(shape, targets, focus_nodes, constraints)` of every entry.
fn rows(coverage: &[ShapeCoverage]) -> Vec<(&str, usize, usize, usize)> {
    coverage.iter().map(|c| (c.shape.as_str(), c.targets, c.focus_nodes, c.constraints)).collect()
}

const RECORD_SHAPE: &str = r#"
:RecordShape a sh:NodeShape ;
    sh:targetClass :Record ;
    sh:property [ sh:path :number ; sh:minCount 1 ; sh:maxCount 1 ] .
"#;

#[tokio::test]
async fn a_target_class_reaches_direct_instances_and_those_of_subclasses() -> Result<()> {
    let (report, _) = validate(DATA, RECORD_SHAPE).await?;
    assert!(report.conforms, "{:?}", report.violations);
    assert_eq!(rows(&report.coverage), [("RecordShape", 1, 3, 2)], "rec1, inv1 and inv2, once each");
    assert_eq!(report.coverage[0].iri.as_deref(), Some("https://lab.example/r#RecordShape"));
    Ok(())
}

#[tokio::test]
async fn the_same_shape_on_a_graph_without_instances_conforms_and_says_it_checked_nothing() -> Result<()> {
    let (report, _) = validate("", RECORD_SHAPE).await?;
    assert!(report.conforms);
    assert!(report.violations.is_empty() && report.notes.is_empty());
    assert_eq!(rows(&report.coverage), [("RecordShape", 1, 0, 2)]);
    Ok(())
}

#[tokio::test]
async fn a_shape_only_used_through_sh_node_has_no_targets() -> Result<()> {
    let (report, shapes) = validate(
        DATA,
        r#"
:InvoiceShape a sh:NodeShape ;
    sh:targetClass :Invoice ;
    sh:property [ sh:path :issuer ; sh:minCount 1 ; sh:node :PersonShape ] .
:PersonShape a sh:NodeShape ;
    sh:property [ sh:path :name ; sh:minCount 1 ] .
"#,
    )
    .await?;
    assert!(report.conforms, "{:?}", report.violations);
    assert_eq!(rows(&report.coverage), [("InvoiceShape", 1, 2, 2), ("PersonShape", 0, 0, 1)]);
    assert_eq!(report.coverage.iter().map(|c| c.constraints).sum::<usize>(), shapes.constraints, "sh:node counts one");
    Ok(())
}

#[tokio::test]
async fn a_deactivated_shape_is_not_listed() -> Result<()> {
    let (report, shapes) = validate(
        DATA,
        r#"
:RecordShape a sh:NodeShape ; sh:targetClass :Record ; sh:deactivated true ;
    sh:property [ sh:path :missing ; sh:minCount 1 ] .
:PersonShape a sh:NodeShape ; sh:targetClass :Person ;
    sh:property [ sh:path :name ; sh:minCount 1 ] .
"#,
    )
    .await?;
    assert_eq!(shapes.shapes, 2);
    assert!(report.conforms, "the deactivated shape would fail: {:?}", report.violations);
    assert_eq!(rows(&report.coverage), [("PersonShape", 1, 1, 1)]);
    // Loaded but not run: the difference is the deactivated shape's constraint.
    assert_eq!(shapes.constraints, 2);
    Ok(())
}

#[tokio::test]
async fn two_targets_reaching_the_same_node_count_it_once() -> Result<()> {
    let (report, _) = validate(
        DATA,
        r#"
:InvoiceShape a sh:NodeShape ;
    sh:targetClass :Invoice ;
    sh:targetNode :inv1 ;
    sh:targetSubjectsOf :issuer ;
    sh:property [ sh:path :number ; sh:pattern "^A[0-9]+$" ] .
"#,
    )
    .await?;
    assert!(report.conforms, "{:?}", report.violations);
    assert_eq!(rows(&report.coverage), [("InvoiceShape", 3, 2, 1)]);
    Ok(())
}

#[tokio::test]
async fn constraints_per_shape_add_up_to_what_was_loaded() -> Result<()> {
    let (report, shapes) = validate(
        DATA,
        r#"
:RecordShape a sh:NodeShape ; sh:targetClass :Record ; sh:nodeKind sh:IRI ;
    sh:property [ sh:path :number ; sh:minCount 1 ; sh:maxCount 1 ; sh:datatype xsd:string ] .
:PersonShape a sh:NodeShape ; sh:targetClass :Person ;
    sh:property [ sh:path :name ; sh:minCount 1 ] ,
                [ sh:path :age ; sh:or ( [ sh:datatype xsd:integer ] [ sh:datatype xsd:decimal ] ) ] .
"#,
    )
    .await?;
    let total: usize = report.coverage.iter().map(|c| c.constraints).sum();
    assert_eq!(total, shapes.constraints, "{:?}", report.coverage);
    // PersonShape: minCount, the sh:or and its two inline branches.
    assert_eq!(rows(&report.coverage), [("RecordShape", 1, 3, 4), ("PersonShape", 1, 1, 4)]);
    Ok(())
}

#[tokio::test]
async fn every_combinator_counts_its_inline_branches() -> Result<()> {
    let (report, shapes) = validate(
        DATA,
        r#"
:RecordShape a sh:NodeShape ; sh:targetClass :Record ;
    sh:not [ sh:nodeKind sh:Literal ] ;
    sh:property [ sh:path :number ;
                  sh:and ( [ sh:minLength 1 ] [ sh:maxLength 9 ] ) ;
                  sh:xone ( [ sh:pattern "^A" ] [ sh:pattern "^R" ] ) ] .
"#,
    )
    .await?;
    assert!(report.conforms, "{:?}", report.violations);
    // not + 1 branch, and + 2, xone + 2.
    assert_eq!(rows(&report.coverage), [("RecordShape", 1, 3, 8)]);
    assert_eq!(shapes.constraints, 8);
    Ok(())
}

/// A property shape dropped for lacking `sh:path` adds nothing to the loaded
/// total, its combinator branches included.
#[tokio::test]
async fn a_discarded_property_shape_counts_nothing() -> Result<()> {
    let (report, shapes) = validate(
        DATA,
        r#"
:RecordShape a sh:NodeShape ; sh:targetClass :Record ;
    sh:property [ sh:or ( [ sh:datatype xsd:integer ] [ sh:datatype xsd:decimal ] ) ] ,
                [ sh:path :number ; sh:minCount 1 ] .
"#,
    )
    .await?;
    assert_eq!(shapes.ignored.len(), 1, "{:?}", shapes.ignored);
    assert_eq!((shapes.property_shapes, shapes.constraints), (1, 1));
    assert_eq!(rows(&report.coverage), [("RecordShape", 1, 3, 1)]);
    Ok(())
}

#[tokio::test]
async fn coverage_and_violations_are_reported_together() -> Result<()> {
    let (report, _) = validate(
        DATA,
        r#"
:InvoiceShape a sh:NodeShape ; sh:targetClass :Invoice ;
    sh:property [ sh:path :number ; sh:pattern "^A1$" ] .
:EmptyShape a sh:NodeShape ; sh:targetClass :Missing ;
    sh:property [ sh:path :number ; sh:minCount 1 ] .
"#,
    )
    .await?;
    assert!(!report.conforms);
    assert_eq!(report.violations.len(), 1, "inv2 fails the pattern: {:?}", report.violations);
    assert_eq!(rows(&report.coverage), [("InvoiceShape", 1, 2, 1), ("EmptyShape", 1, 0, 1)]);
    Ok(())
}

#[tokio::test]
async fn a_rust_shape_without_targets_or_iri_reaches_every_node() -> Result<()> {
    use nopaldb::{ShaclValidator, Shape};
    let graph = Graph::in_memory().await?;
    graph.import_turtle(DATA).await?;
    let nodes = graph.export_snapshot(None).await?.0.len();
    let validator = ShaclValidator::from_shapes(vec![Shape::new("Everything")]);
    let report = validator.validate(&graph).await?;
    assert_eq!(rows(&report.coverage), [("Everything", 0, nodes, 0)]);
    Ok(())
}

#[tokio::test]
async fn two_shapes_with_the_same_local_name_are_told_apart_by_shape_id() -> Result<()> {
    // Same local name in two namespaces: the name cannot join coverage and
    // violations, `shape_id` can.
    let (report, _) = validate(
        DATA,
        r#"
@prefix b: <https://lab.example/billing#> .
:RecordShape a sh:NodeShape ; sh:targetClass :Record ;
    sh:property [ sh:path :number ; sh:pattern "^R" ] .
b:RecordShape a sh:NodeShape ; sh:targetClass :Invoice ;
    sh:property [ sh:path :issuer ; sh:maxCount 0 ] .
"#,
    )
    .await?;
    let [a, b] = report.coverage.as_slice() else { panic!("{:?}", report.coverage) };
    assert_eq!((a.shape.as_str(), b.shape.as_str()), ("RecordShape", "RecordShape"));
    assert_ne!(a.shape_id, b.shape_id);

    // :RecordShape: inv1 and inv2 are Records whose number does not start with R.
    // b:RecordShape: inv1 and inv2 each have an issuer.
    assert_eq!(report.violations.len(), 4, "{:?}", report.violations);
    for v in &report.violations {
        let owners: Vec<_> = report.coverage.iter().filter(|c| c.shape_id == v.shape_id).collect();
        assert_eq!(owners.len(), 1, "violation without a single coverage entry: {v:?}");
        let expected = if v.constraint.contains("Pattern") { "https://lab.example/r#RecordShape" } else { "https://lab.example/billing#RecordShape" };
        assert_eq!(owners[0].iri.as_deref(), Some(expected), "{v:?}");
    }
    Ok(())
}
