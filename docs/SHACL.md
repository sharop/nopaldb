# SHACL validation

NopalDB validates a graph against [SHACL](https://www.w3.org/TR/shacl/) shapes
written in standard Turtle, and tells you two things a validator usually keeps
to itself: **which constraint failed on which value**, and **which parts of your
shapes it did not check**. Feature `shacl` (included in the `semantic` and
`full` tiers). The graph is never modified.

> Español: [docs/es/SHACL.md](es/SHACL.md).

## Five minutes

```rust
use nopaldb::Graph;

let graph = Graph::in_memory().await?;
graph.import_owl_file("recetario.ttl").await?;          // the data, as Turtle

let (report, shapes) = graph.validate_shapes_file("recetario_shapes.ttl").await?;

assert!(shapes.ignored.is_empty());   // every sh:* term in the file is checked
if !report.conforms {
    for v in &report.violations {
        println!("{} · {} · {:?} · {:?}: {}", v.shape_name, v.constraint, v.path, v.value, v.message);
    }
}
```

Python:

```python
result = graph.validate_shapes(open("recetario_shapes.ttl").read())
result["conforms"], result["ignored"]
for v in result["violations"]:
    print(v["shape"], v["constraint"], v["path"], v["value"], v["message"])
```

A shapes file, for a fictional cookbook:

```turtle
@prefix sh:  <http://www.w3.org/ns/shacl#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix :    <http://cocina.example/> .

:RecetaShape a sh:NodeShape ;
    sh:name "Receta bien descrita" ;
    sh:targetClass :Receta ;
    sh:property [ sh:path :nombre ;     sh:minCount 1 ; sh:maxCount 1 ; sh:datatype xsd:string ] ,
                [ sh:path :tiempoMin ;  sh:datatype xsd:integer ; sh:minInclusive 1 ] ,
                [ sh:path :dificultad ; sh:in ( "fácil" "media" "difícil" ) ] ,
                [ sh:path :usa ;        sh:minCount 2 ; sh:class :Ingrediente ] .
```

## What is checked

| Term | Meaning here |
|---|---|
| `sh:NodeShape`, `sh:name` | A shape; the name appears in every violation. Any subject with a target (`sh:targetClass`, `sh:targetNode`, `sh:targetSubjectsOf`, `sh:targetObjectsOf`) is a shape too. A shape with no target validates nothing by itself: it is there to be referenced by `sh:node` or a combinator (as SHACL says; only the programmatic API keeps "no targets = every node"). |
| `sh:targetClass :C` | Focus nodes = the instances of `C` **and of its subclasses**, through the graph's class hierarchy, by any of their declared types; `C` may be a label, a `prefix:Local` or a full IRI (the same resolution as `instanceOf` in NQL). The class node itself is never one. Without a hierarchy (a graph built by hand) it is the individuals labelled `C`. |
| `sh:targetNode <iri>` | The node whose `iri` property is that IRI. An IRI that matches nothing is reported in `report.notes`, not ignored. |
| `sh:targetSubjectsOf :p` | Every node that is a subject of `p`: it has an edge of type `p` **or** a property `p` (the same "both" rule as `sh:path`). This is how you check the **domain** of a property: unlike `sh:targetClass`, it sees the subjects that do not have the expected type, including those with no type at all. Several targets on one shape validate the union, each node once. The predicate is resolved as in `sh:path`: its local name, except the terms the import renames (`rdf:type` is the `instanceOf` edge, so `sh:targetSubjectsOf rdf:type` is every typed node and `sh:targetObjectsOf rdf:type` every class used as a type; `rdfs:label`/`rdfs:comment` are the properties `rdfs_label`/`rdfs_comment`). |
| `sh:targetObjectsOf :p` | Every node that is the target of an edge of type `p`: the **range** of a property. Literals are not focus nodes (in SHACL only nodes are), so the values of a property `p` do not count. |
| `sh:property [ sh:path :p ; … ]` | Constraints on the values of `p`: the property `p` of the node (a list counts one value per element) **and** the targets of its edges of type `p`. Turtle does not say which one a predicate became in NopalDB, so both are the path. `p` is the predicate's local name, except the terms the import renames: `rdf:type` → `instanceOf`, `rdfs:subClassOf` → `subClassOf`, `rdfs:label`/`rdfs:comment` → `rdfs_label`/`rdfs_comment`. |
| `sh:path ( :a :b … )` | A sequence: the values of one hop are the focus of the next, through nodes only (a literal ends its branch); the result is the union of all branches without duplicates. Violations show the path as `a/b`. |
| `sh:minCount`, `sh:maxCount` | Number of values. |
| `sh:datatype xsd:*` | Read with the importer's own table: the integer family → integer, `decimal`/`double`/`float` → float, `boolean`, everything else (`xsd:string`, `xsd:date`, …) → text, with a warning when a datatype is checked as text. A node value never satisfies a datatype. |
| `sh:minInclusive` … `sh:maxExclusive` | Numeric ranges; a non-number does not satisfy them. |
| `sh:minLength`, `sh:maxLength` | On strings; other values are not judged. |
| `sh:pattern` | A regex (Rust `regex` syntax) on strings, compiled once when the shape loads; a non-string does not match. An invalid pattern is a load error that names the shape and the pattern. |
| `sh:in ( … )` | The value is one of the listed literals. IRIs in the list are reported and skipped. |
| `sh:hasValue` | Some value equals the literal, or some node value has that IRI. |
| `sh:class :C` | Every node value is an instance of `C`: directly or through the class hierarchy when the graph has one (`C` by label, `prefix:Local` or IRI), by label otherwise. A literal never is. |
| `sh:nodeKind sh:IRI` / `sh:BlankNode` / `sh:Literal` and combinations | A node value is an IRI (or a blank node when its `iri` starts with `_:`); a property value is a literal. |

| `sh:and ( s1 s2 … )`, `sh:or ( … )`, `sh:xone ( … )`, `sh:not s` | Each value must conform to all / at least one / exactly one / none of the member shapes (anonymous `[ … ]` or named). The violation carries the failing branches in `nested`, so an `or` says why every branch failed. |
| `sh:node :OtherShape` | Each value must conform to another shape of the same document (by IRI or name), property shapes included: the validator fetches the value's own paths. The violation nests the other shape's violations. A reference that does not exist is a violation. |
| `sh:severity sh:Violation` / `sh:Warning` / `sh:Info`, `sh:message "…"` | On a shape or a property shape. `conforms` only looks at `Violation`; the author's message replaces the generated one. |
| `sh:deactivated true` | The shape loads and validates nothing. |

Node-level constraints (`sh:class`, `sh:nodeKind`, the combinators written
directly on the shape) are evaluated on the focus node itself with the same
code as property shapes: there is one evaluator, `evaluate_shape`.

## What is not checked, and how you know

Everything else in the `sh:` vocabulary is **reported, never ignored in
silence**: each unsupported or malformed term is one line in
`ShapesReport.ignored` with the reason, and the rest of the shape still loads.
Today that covers the other path forms (`sh:inversePath`,
`sh:alternativePath`, `sh:zeroOrMorePath`, `sh:oneOrMorePath`,
`sh:zeroOrOnePath`: each changes what cardinality means over a closure and
deserves its own design with the taxonomy), `sh:closed`,
`sh:qualifiedValueShape`, property comparisons (`sh:equals`, `sh:lessThan`, …),
`sh:languageIn`/`sh:uniqueLang` (language tags are not kept by the import),
`sh:flags` and SHACL-SPARQL. A
property shape without `sh:path`, or with one of those path forms, is dropped
with a line saying so.

`ShapesReport` also carries `shapes`, `property_shapes`, `constraints` counts
and the Turtle parser's `warnings` (a missing `@prefix :`, a relative IRI
without `@base`). Malformed Turtle is an error with line and column, and
nothing is validated.

## The report

`ValidationReport { conforms, violations, notes, coverage }`. `conforms` is `true` when
no violation has severity `Violation`. Each `ConstraintViolation`:

| Field | |
|---|---|
| `focus_node` | The node that failed (`NodeId`). |
| `shape_name`, `shape_id` | Which shape. |
| `constraint` | The SHACL component, e.g. `sh:MinCountConstraintComponent`. |
| `path` | The predicate of the property shape; `None` for node-level constraints. |
| `value` | The offending value: the literal, or the `iri` of the node (its id when it has none). `None` for cardinality. |
| `message`, `severity` | Human text (the author's `sh:message` when given) and `Violation` / `Warning` / `Info`. |
| `nested` | For combinators and `sh:node`: the violations of the branches / the referenced shape. |

**One violation per failing value.** A value constraint (`sh:datatype`,
the ranges, the lengths, `sh:pattern`, `sh:in`, `sh:nodeKind`, `sh:class`)
and a combinator or `sh:node` give one violation for each value that does
not conform, each with its own `value` (and its own `nested`), as SHACL asks.
`sh:minCount`, `sh:maxCount` and `sh:hasValue` judge the set of values and
give at most one per focus node and path. Until 0.6.17 a value constraint
stopped at the first failing value.

`notes` lists what the validator could not do at all (a `sh:targetNode` that
matches nothing). Both types derive `Serialize`.

**What was checked.** `conforms` says whether something failed, not how much
was checked. `coverage` has one `ShapeCoverage` per active shape (a
deactivated one is not listed), in load order:

| Field | |
|---|---|
| `shape_id` | The shape's id, the same `shape_id` its top-level violations carry: join coverage and violations on it, not on the name. It is only valid within one report (a Turtle shape gets a new id on every load), and a violation under `nested` may carry the id of an inline branch, which has no entry. |
| `shape`, `iri` | Which shape (the same name as `shape_name`; readable, not unique). |
| `targets` | Targets declared. Zero: a Turtle shape that only exists to be used by another (`sh:node`, `sh:or`); a Rust shape without targets or IRI checks every node. |
| `focus_nodes` | Distinct nodes those targets reached and that were validated. |
| `constraints` | Its constraints, inline combinator branches included, counted as `ShapesReport::constraints`. Summed, they give that total minus the constraints of deactivated shapes: the difference is what was loaded and not run. |

A shape with `targets > 0` and `focus_nodes == 0` checked nothing: a
`sh:targetClass` with no instances, or one that names a class the data does
not use. That is neither a violation nor a note, because an empty class is
often fine; whether nodes were expected is for the caller to decide. In
Python, `validate_shapes` returns the same list under `coverage`, and each
violation and coverage entry carries `shape_id` as a string.

## Shapes from Rust

The programmatic API is unchanged and shares the evaluator:

```rust
use nopaldb::shacl::{ConstraintType, PathSpec, PropertyShape, ShaclValidator, Shape, Target};

let shape = Shape::new("PersonShape")
    .with_target(Target::Class("Person".into()))
    .with_property_shape(PropertyShape::new(PathSpec::Property("age".into()), vec![ConstraintType::MinCount(1)]));
let report = ShaclValidator::from_shapes(vec![shape]).validate(&graph).await?;
```

`PathSpec::Property` reads only the property, `PathSpec::Edge` only the edges,
`PathSpec::Predicate` both (what `sh:path` loads as).

### Target mode

`sh:targetClass` follows the taxonomy by default. If you depend on the
pre-0.5.15 behaviour (individuals whose `label` is exactly the text, no
subclasses, no IRIs):

```rust
let validator = ShaclValidator::from_shapes(shapes).with_target_mode(TargetMode::ExactLabel);
```

## Feature

`shacl = ["regex", "owl-import"]`: shapes are Turtle, so the feature brings the
bridge's parser, and `sh:class` resolves through the taxonomy, which lives
behind `owl-import` (and its `reasoner`). `cargo build --features shacl` or any
tier from `semantic` up.
