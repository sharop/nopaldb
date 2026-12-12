// tests/nql_reserved_keys_test.rs
//
// `id`, `label` y `type` contra propiedades homónimas (#495). `n.id` y
// `n.label` (en una arista `r.id`, `r.type`, `r.edge_type`) son siempre los
// del sistema; la propiedad guardada con ese nombre se lee con
// `prop(n, 'label')`, y `all(n)` la devuelve en esa columna. En línea, una
// clave reservada es un error en find/update/delete/exists; `add` y
// `upsert` la escriben como propiedad.
//
// Dominio ficticio: una biblioteca con una entidad que trae sus propias
// claves `id` y `label`, y una relación con una propiedad `type`.

use std::collections::BTreeSet;

use nopaldb::index::IndexType;
use nopaldb::query::nql::{NqlResult, QueryResult};
use nopaldb::types::{Edge, Node, NodeId, PropertyValue};
use nopaldb::{Graph, NopalError};

fn s(v: &str) -> PropertyValue {
    PropertyValue::String(v.to_string())
}

struct Fixture {
    g: Graph,
    acme: NodeId,
    otro: NodeId,
}

/// La reproducción del issue: un `Entity` con `label: "Acme"` e
/// `id: "propio"`, otro sin ellas, y una arista `REL` con `type: "otro"`.
async fn fixture() -> Fixture {
    let g = Graph::in_memory().await.unwrap();
    let acme = g
        .add_node(
            Node::new("Entity")
                .with_property("label", s("Acme"))
                .with_property("id", s("propio"))
                .with_property("nombre", s("a")),
        )
        .await
        .unwrap();
    let otro = g.add_node(Node::new("Entity").with_property("nombre", s("b"))).await.unwrap();
    g.add_edge(Edge::new(acme, otro, "REL").with_property("type", s("otro")).with_property("peso", PropertyValue::Int(3)))
        .await
        .unwrap();
    Fixture { g, acme, otro }
}

async fn run(g: &Graph, q: &str) -> QueryResult {
    g.execute_nql(q).await.unwrap_or_else(|e| panic!("{q}\n{e}"))
}

fn col(r: &QueryResult, name: &str) -> Vec<Option<PropertyValue>> {
    r.rows().iter().map(|row| row.values.get(name).cloned()).collect()
}

fn sorted_strings(r: &QueryResult, name: &str) -> Vec<String> {
    let mut v: Vec<String> = col(r, name)
        .into_iter()
        .map(|v| match v {
            Some(PropertyValue::String(x)) => x,
            other => format!("{other:?}"),
        })
        .collect();
    v.sort();
    v
}

fn ambiguous(r: nopaldb::Result<QueryResult>, key: &str) -> String {
    match r {
        Err(NopalError::SemanticError(m)) => {
            assert!(m.contains(&format!("{{{key}: ...}}")), "{m}");
            assert!(m.contains(&format!("prop(")) && m.contains(&format!("'{key}'")), "{m}");
            m
        }
        other => panic!("expected an error naming prop(), got {other:?}"),
    }
}

/// Cada fila de la tabla del issue, con el resultado nuevo.
#[tokio::test]
async fn the_table_of_the_issue() {
    let Fixture { g, acme, otro } = fixture().await;

    // 1. Proyección: sistema.
    let r = run(&g, "find n.label, n.id from (n:Entity)").await;
    assert_eq!(sorted_strings(&r, "n.label"), ["Entity", "Entity"]);
    let mut ids = vec![acme.to_string(), otro.to_string()];
    ids.sort();
    assert_eq!(sorted_strings(&r, "n.id"), ids);

    // 2. where n.label: sistema (ningún Entity tiene la etiqueta Acme).
    assert!(run(&g, "find n.label from (n:Entity) where n.label = 'Acme'").await.rows().is_empty());

    // 3. En línea: error que nombra prop().
    ambiguous(g.execute_nql("find n.id from (n:Entity {label: 'Acme'})").await, "label");
    ambiguous(g.execute_nql("find n.id from (n:Entity {id: 'propio'})").await, "id");

    // 4. all(n): el id y la etiqueta del sistema; las propiedades homónimas
    //    en prop(n, ...).
    let r = run(&g, "find all(n) from (n:Entity) where n.nombre = 'a'").await;
    assert_eq!(r.columns, ["n.id", "n.label", "prop(n, 'id')", "prop(n, 'label')", "n.nombre"]);
    let row = &r.rows()[0].values;
    assert_eq!(row["n.id"], s(&acme.to_string()));
    assert_eq!(row["n.label"], s("Entity"));
    assert_eq!(row["prop(n, 'id')"], s("propio"));
    assert_eq!(row["prop(n, 'label')"], s("Acme"));

    // 5. Arista en línea: error; la proyección es el tipo del sistema.
    ambiguous(g.execute_nql("find r.type from (x)-[r:REL {type: 'otro'}]->(y)").await, "type");
    ambiguous(g.execute_nql("find r.id from (x)-[r:REL {id: 'e'}]->(y)").await, "id");
    ambiguous(g.execute_nql("find r.id from (x)-[r:REL {edge_type: 'e'}]->(y)").await, "edge_type");
    let r = run(&g, "find r.type, r.edge_type, prop(r, 'type') from (x)-[r:REL]->(y)").await;
    assert_eq!(col(&r, "r.type"), [Some(s("REL"))]);
    assert_eq!(col(&r, "r.edge_type"), [Some(s("REL"))]);
    assert_eq!(col(&r, "prop(r, 'type')"), [Some(s("otro"))]);
}

/// `all(n)` nunca da un `n.id` distinto del `n.id` proyectado, en ningún
/// camino del ejecutor.
#[tokio::test]
async fn all_n_keeps_the_system_values_on_every_path() {
    let Fixture { g, acme, .. } = fixture().await;
    let acme = s(&acme.to_string());
    for q in [
        "find all(n) from (n:Entity) where n.nombre = 'a'",
        "find * from (n:Entity) where n.nombre = 'a'",
        "find all(n), n.id as real from (n:Entity) where n.nombre = 'a'",
        "find all(n) from (n:Entity)-[:REL]->(m:Entity)",
        "find * from (n:Entity)-[:REL]->(m:Entity)",
        "find all(n), all(r) from (n:Entity)-[r:REL]->(m)",
        "find all(n) from (n:Entity)-[:REL]->{1,2}(m) where n.nombre = 'a'",
    ] {
        let r = run(&g, q).await;
        assert!(!r.rows().is_empty(), "{q}: no rows");
        for row in r.rows() {
            assert_eq!(row.values.get("n.id"), Some(&acme), "{q}");
            assert_eq!(row.values.get("n.label"), Some(&s("Entity")), "{q}");
            assert_eq!(row.values.get("prop(n, 'id')"), Some(&s("propio")), "{q}");
            assert_eq!(row.values.get("prop(n, 'label')"), Some(&s("Acme")), "{q}");
            let keys: BTreeSet<&String> = row.values.keys().collect();
            let columns: BTreeSet<&String> = r.columns.iter().collect();
            assert_eq!(keys, columns, "{q}: row keys differ from the columns");
        }
    }
    let r = run(&g, "find all(r) from (x)-[r:REL]->(y)").await;
    assert_eq!(r.columns[..2], ["r.id", "r.type"]);
    let columns: BTreeSet<&str> = r.columns.iter().map(String::as_str).collect();
    assert_eq!(columns, BTreeSet::from(["r.id", "r.type", "r.peso", "prop(r, 'type')"]));
    let row = &r.rows()[0].values;
    assert_eq!(row["r.type"], s("REL"));
    assert_eq!(row["prop(r, 'type')"], s("otro"));
    assert_eq!(row["r.peso"], PropertyValue::Int(3));

    // Con la historia: `at timestamp` pasa por otro camino.
    let ts = g.last_commit_timestamp();
    let r = run(&g, &format!("find all(n) from (n:Entity) where n.nombre = 'a' at timestamp {ts}")).await;
    assert_eq!(r.rows()[0].values.get("n.id"), Some(&acme));
    assert_eq!(r.rows()[0].values.get("prop(n, 'id')"), Some(&s("propio")));
}

/// `prop()` lee la propiedad en proyección, where, group by y order by.
#[tokio::test]
async fn prop_reads_the_stored_property_everywhere() {
    let Fixture { g, .. } = fixture().await;
    g.add_node(Node::new("Entity").with_property("label", s("Zeta")).with_property("nombre", s("c"))).await.unwrap();

    let r = run(&g, "find n.nombre, prop(n, 'label') from (n:Entity) where prop(n, 'label') = 'Acme'").await;
    assert_eq!(r.columns, ["n.nombre", "prop(n, 'label')"]);
    assert_eq!(col(&r, "n.nombre"), [Some(s("a"))]);
    assert_eq!(col(&r, "prop(n, 'label')"), [Some(s("Acme"))]);

    // Comillas dobles: la misma columna.
    let r = run(&g, r#"find prop(n, "id") from (n:Entity) where prop(n, "id") = "propio""#).await;
    assert_eq!(r.columns, ["prop(n, 'id')"]);
    assert_eq!(col(&r, "prop(n, 'id')"), [Some(s("propio"))]);

    let r = run(&g, "find n.nombre from (n:Entity) where prop(n, 'label') in ['Acme', 'Zeta'] order by prop(n, 'label') desc").await;
    assert_eq!(col(&r, "n.nombre"), [Some(s("c")), Some(s("a"))]);

    let r = run(&g, "find prop(n, 'label') as l, count(*) as c from (n:Entity) where prop(n, 'label') != null group by prop(n, 'label') order by l").await;
    assert_eq!(col(&r, "l"), [Some(s("Acme")), Some(s("Zeta"))]);
    assert_eq!(col(&r, "c"), [Some(PropertyValue::Int(1)), Some(PropertyValue::Int(1))]);

    // Una clave no reservada es la misma propiedad.
    let r = run(&g, "find prop(n, 'nombre') from (n:Entity) where prop(n, 'nombre') = 'b'").await;
    assert_eq!(col(&r, "prop(n, 'nombre')"), [Some(s("b"))]);

    // En un patrón con arista.
    let r = run(&g, "find m.nombre from (n:Entity)-[r:REL]->(m) where prop(r, 'type') = 'otro' and prop(n, 'id') = 'propio'").await;
    assert_eq!(col(&r, "m.nombre"), [Some(s("b"))]);

    // Uso incorrecto.
    for bad in ["find prop(n) from (n:Entity)", "find prop(n, label) from (n:Entity)", "find prop(n, 'a.b') from (n:Entity)"] {
        assert!(g.execute_nql(bad).await.is_err(), "{bad}");
    }
}

/// Con un índice sobre la propiedad guardada `label`, `prop(n, 'label')` lo
/// usa y `n.label` (la etiqueta) no.
#[tokio::test]
async fn an_index_on_the_stored_property_serves_prop_and_not_the_label() {
    let Fixture { g, .. } = fixture().await;
    for with_index in [false, true] {
        if with_index {
            g.create_index("Entity", "label", IndexType::Hash).await.unwrap();
        }
        let r = run(&g, "find n.nombre from (n:Entity) where prop(n, 'label') = 'Acme'").await;
        assert_eq!(col(&r, "n.nombre"), [Some(s("a"))], "index: {with_index}");
        let r = run(&g, "find n.nombre from (n:Entity) where n.label = 'Entity'").await;
        assert_eq!(sorted_strings(&r, "n.nombre"), ["a", "b"], "index: {with_index}");
        let r = run(&g, "find n.nombre from (n:Entity) where prop(n, 'id') = 'propio'").await;
        assert_eq!(col(&r, "n.nombre"), [Some(s("a"))], "index: {with_index}");

        let plan = run(&g, "explain find n.nombre from (n:Entity) where prop(n, 'label') = 'Acme'").await;
        let text = format!("{:?}", plan.rows()[0].values);
        assert!(text.contains("prop(n, 'label') = Acme"), "{text}");
        assert_eq!(text.contains("INDEX SEEK"), with_index, "{text}");
        let plan = run(&g, "explain find n.nombre from (n:Entity) where n.label = 'Entity'").await;
        let text = format!("{:?}", plan.rows()[0].values);
        assert!(!text.contains("INDEX SEEK"), "{text}");
    }
}

/// En un nodo, `type` no es reservada; en una arista, `label` tampoco.
#[tokio::test]
async fn the_reserved_set_depends_on_the_kind() {
    let g = Graph::in_memory().await.unwrap();
    let a = g.add_node(Node::new("Doc").with_property("type", s("pdf"))).await.unwrap();
    let b = g.add_node(Node::new("Doc").with_property("type", s("txt"))).await.unwrap();
    g.add_edge(Edge::new(a, b, "CITA").with_property("label", s("fuerte"))).await.unwrap();
    let r = run(&g, "find n.type from (n:Doc {type: 'pdf'})").await;
    assert_eq!(col(&r, "n.type"), [Some(s("pdf"))]);
    let r = run(&g, "find r.label from (x)-[r:CITA {label: 'fuerte'}]->(y)").await;
    assert_eq!(col(&r, "r.label"), [Some(s("fuerte"))]);
}

/// update/delete/exists: error en línea, y la forma explícita funciona.
#[tokio::test]
async fn writes_and_exists_take_the_explicit_form() {
    let Fixture { g, .. } = fixture().await;
    ambiguous(g.execute_nql("update (n:Entity {label: 'Acme'}) set n.nombre = 'z'").await, "label");
    ambiguous(g.execute_nql("delete (n:Entity {id: 'propio'})").await, "id");
    ambiguous(g.execute_nql("delete (x)-[r:REL {type: 'otro'}]->(y)").await, "type");
    ambiguous(
        g.execute_nql("find n.nombre from (n:Entity) where exists((n)-[:REL {type: 'otro'}]->())").await,
        "type",
    );
    ambiguous(g.execute_nql("explain find n.id from (n:Entity {label: 'Acme'})").await, "label");

    run(&g, "update (n:Entity) set n.nombre = 'z' where prop(n, 'label') = 'Acme'").await;
    let r = run(&g, "find n.nombre from (n:Entity) where prop(n, 'id') = 'propio'").await;
    assert_eq!(col(&r, "n.nombre"), [Some(s("z"))]);

    // `set` que lee la propiedad homónima.
    run(&g, "update (n:Entity) set n.copia = prop(n, 'label') where prop(n, 'id') = 'propio'").await;
    let r = run(&g, "find n.copia from (n:Entity) where n.nombre = 'z'").await;
    assert_eq!(col(&r, "n.copia"), [Some(s("Acme"))]);

    run(&g, "delete (n:Entity) where prop(n, 'id') = 'propio'").await;
    let r = run(&g, "find n.nombre from (n:Entity)").await;
    assert_eq!(col(&r, "n.nombre"), [Some(s("b"))]);
}

/// `add` y `upsert` escriben su literal: las claves reservadas son
/// propiedades.
#[tokio::test]
async fn add_and_upsert_write_the_literal() {
    let g = Graph::in_memory().await.unwrap();
    run(&g, "add (n:Entity {id: 'ext-1', label: 'Uno', nombre: 'u'})").await;
    let r = run(&g, "find prop(n, 'id'), prop(n, 'label'), n.label from (n:Entity)").await;
    assert_eq!(col(&r, "prop(n, 'id')"), [Some(s("ext-1"))]);
    assert_eq!(col(&r, "prop(n, 'label')"), [Some(s("Uno"))]);
    assert_eq!(col(&r, "n.label"), [Some(s("Entity"))]);

    // Una clave única llamada `id`: upsert la usa como identidad.
    run(&g, "create unique index on Entity(id)").await;
    let write = |r: nopaldb::Result<NqlResult>| match r {
        Ok(NqlResult::Write(w)) => w,
        other => panic!("expected a write, got {other:?}"),
    };
    let w = write(g.execute_statement("upsert (n:Entity {id: 'ext-1', nombre: 'u'}) set n.nombre = 'u2'").await);
    assert_eq!((w.nodes_updated, w.nodes_created), (1, 0));
    let w = write(g.execute_statement("upsert (n:Entity {id: 'ext-2', nombre: 'd'})").await);
    assert_eq!((w.nodes_updated, w.nodes_created), (0, 1));
    let r = run(&g, "find n.nombre from (n:Entity) order by n.nombre").await;
    assert_eq!(col(&r, "n.nombre"), [Some(s("d")), Some(s("u2"))]);
}
