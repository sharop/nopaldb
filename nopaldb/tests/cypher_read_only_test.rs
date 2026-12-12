// tests/cypher_read_only_test.rs
//
// Cypher de solo lectura (feature `cypher`): `to_nql` da el NQL que se
// ejecuta, y `execute_cypher` da lo que Cypher daría. Cada caso fija las dos
// cosas: la traducción (la tabla de docs/en/CYPHER.md sale de aquí) y las
// filas.
//
// Dominio ficticio: un zoo.

use nopaldb::query::cypher::to_nql;
use nopaldb::types::{Node, PropertyValue};
use nopaldb::{Edge, Graph, Result};

fn s(v: &str) -> PropertyValue {
    PropertyValue::String(v.into())
}

async fn zoo() -> Result<Graph> {
    let g = Graph::in_memory().await?;
    let animal = |nombre: &str, especie: &str, zona: &str| {
        Node::new("Animal").with_property("nombre", s(nombre)).with_property("especie", s(especie)).with_property("zona", s(zona))
    };
    let michi = g.add_node(animal("michi", "felino", "norte").with_property("edad", PropertyValue::Int(3))).await?;
    let tom = g.add_node(animal("tom", "felino", "norte").with_property("edad", PropertyValue::Int(5))).await?;
    let lola = g.add_node(animal("lola", "ave", "sur")).await?;
    let ana = g.add_node(Node::new("Cuidador").with_property("nombre", s("ana"))).await?;
    g.add_edge(Edge::new(ana, michi, "CUIDA")).await?;
    g.add_edge(Edge::new(ana, lola, "CUIDA")).await?;
    g.add_edge(Edge::new(michi, tom, "JUEGA_CON")).await?;
    g.add_edge(Edge::new(tom, lola, "JUEGA_CON")).await?;
    Ok(g)
}

/// Las filas de `cypher`, una cadena por fila con las columnas `cols`
/// separadas por `|`; ordenadas salvo que la consulta tenga ORDER BY.
async fn rows(g: &Graph, cypher: &str, cols: &[&str]) -> Vec<String> {
    let r = g.execute_cypher(cypher).await.unwrap_or_else(|e| panic!("{cypher}: {e}"));
    let mut out: Vec<String> = r
        .rows()
        .iter()
        .map(|row| {
            cols.iter()
                .map(|c| match row.get(c) {
                    Some(PropertyValue::String(v)) => v.clone(),
                    Some(PropertyValue::Int(i)) => i.to_string(),
                    Some(v) => format!("{v:?}"),
                    None => "-".into(),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect();
    if !cypher.to_ascii_uppercase().contains("ORDER BY") {
        out.sort();
    }
    out
}

/// Las consultas de referencia: Cypher, el NQL que produce y sus filas.
#[tokio::test]
async fn canonical_queries_translate_and_run() -> Result<()> {
    let g = zoo().await?;
    let cases: &[(&str, &str, &[&str], &[&str])] = &[
        (
            "MATCH (a:Animal) WHERE a.edad > 3 RETURN a.nombre",
            "find a.nombre from (a:Animal) where a.edad > 3",
            &["a.nombre"],
            &["tom"],
        ),
        (
            "MATCH (c:Cuidador)-[:CUIDA]->(a) RETURN a.nombre ORDER BY a.nombre",
            "find a.nombre from (c:Cuidador)-[:CUIDA]->(a) order by a.nombre",
            &["a.nombre"],
            &["lola", "michi"],
        ),
        // Agrupación implícita: NQL agrupa por las columnas sin agregado.
        (
            "MATCH (a:Animal) RETURN a.zona, count(*) AS n ORDER BY n DESC",
            "find a.zona, count(*) as n from (a:Animal) order by n desc",
            &["a.zona", "n"],
            &["norte|2", "sur|1"],
        ),
        // También con la llave al otro lado de un salto. Hasta 0.11.10 daba
        // una sola fila: la zona del primer match junto al total.
        (
            "MATCH (a:Animal)-[:JUEGA_CON]->(b) RETURN b.zona, count(*) AS n ORDER BY b.zona",
            "find b.zona, count(*) as n from (a:Animal)-[:JUEGA_CON]->(b) order by b.zona",
            &["b.zona", "n"],
            &["norte|1", "sur|1"],
        ),
        (
            "MATCH (c:Cuidador)-[:CUIDA]->(a) RETURN a.zona, count(a) AS n ORDER BY a.zona",
            "find a.zona, count(a) as n from (c:Cuidador)-[:CUIDA]->(a) order by a.zona",
            &["a.zona", "n"],
            &["norte|1", "sur|1"],
        ),
        (
            "MATCH (a:Animal {nombre: 'michi'})-[:JUEGA_CON*1..2]->(b) RETURN b.nombre",
            "find b.nombre from (a:Animal {nombre: \"michi\"})-[:JUEGA_CON]->{1,2}(b)",
            &["b.nombre"],
            &["lola", "tom"],
        ),
        (
            "MATCH (a:Animal {nombre: 'tom'})-[:JUEGA_CON]-(b) RETURN b.nombre",
            "find b.nombre from (a:Animal {nombre: \"tom\"})-[:JUEGA_CON]-(b)",
            &["b.nombre"],
            &["lola", "michi"],
        ),
        (
            "MATCH (a:Animal)<-[:CUIDA]-(c) RETURN DISTINCT c.nombre",
            "find distinct c.nombre from (a:Animal)<-[:CUIDA]-(c)",
            &["c.nombre"],
            &["ana"],
        ),
        (
            "MATCH (c:Cuidador) MATCH (c)-[:CUIDA]->(a) WHERE a.especie = 'ave' RETURN c.nombre, a.nombre",
            "find c.nombre, a.nombre from (c:Cuidador), (c)-[:CUIDA]->(a) where a.especie = \"ave\"",
            &["c.nombre", "a.nombre"],
            &["ana|lola"],
        ),
        (
            "MATCH (a:Animal) RETURN a.nombre ORDER BY a.edad DESC, a.nombre SKIP 1 LIMIT 2",
            "find a.nombre from (a:Animal) order by a.edad desc, a.nombre limit 2 offset 1",
            &["a.nombre"],
            // Como en Cypher, los null van al final en ASC y al principio en
            // DESC: lola (sin edad), tom, michi.
            &["tom", "michi"],
        ),
        (
            "MATCH (a:Animal) WHERE a.especie IN ['ave', 'reptil'] OR a.edad <> 3 RETURN a.nombre",
            "find a.nombre from (a:Animal) where (a.especie in [\"ave\", \"reptil\"]) or (a.edad != 3)",
            &["a.nombre"],
            &["lola", "tom"],
        ),
        // Subcadenas: distinguen mayúsculas, como en Cypher.
        (
            "MATCH (a:Animal) WHERE a.nombre CONTAINS 'o' AND NOT a.nombre STARTS WITH 'l' RETURN a.nombre",
            "find a.nombre from (a:Animal) where (a.nombre contains \"o\") and !(a.nombre starts with \"l\")",
            &["a.nombre"],
            &["tom"],
        ),
        (
            "MATCH (a:Animal) WHERE a.nombre ENDS WITH 'a' RETURN a.nombre",
            "find a.nombre from (a:Animal) where a.nombre ends with \"a\"",
            &["a.nombre"],
            &["lola"],
        ),
        (
            "MATCH (c:Cuidador)-[:CUIDA]->(a) RETURN c.nombre, count(DISTINCT a.zona) AS zonas",
            "find c.nombre, count(distinct a.zona) as zonas from (c:Cuidador)-[:CUIDA]->(a)",
            &["c.nombre", "zonas"],
            &["ana|2"],
        ),
        (
            "MATCH (a:Animal) RETURN min(a.edad) AS menor, max(a.edad) AS mayor, sum(a.edad) AS total",
            "find min(a.edad) as menor, max(a.edad) as mayor, sum(a.edad) as total from (a:Animal)",
            &["menor", "mayor", "total"],
            // Diferencia con Cypher: `sum` de enteros da Float en NQL.
            &["3|5|Float(8.0)"],
        ),
        (
            "MATCH (a:Animal WHERE a.zona = 'norte')-[r:JUEGA_CON]->(b) RETURN type(r) AS t, b.nombre",
            "find r.type as t, b.nombre from (a:Animal)-[r:JUEGA_CON]->(b) where a.zona = \"norte\"",
            &["t", "b.nombre"],
            &["JUEGA_CON|lola", "JUEGA_CON|tom"],
        ),
    ];
    for (cypher, nql, cols, expected) in cases {
        assert_eq!(to_nql(cypher)?, *nql, "{cypher}");
        assert_eq!(rows(&g, cypher, cols).await, *expected, "{cypher}");
    }
    Ok(())
}

/// `IS NULL` cubre la propiedad ausente, como en Cypher; `IS NOT NULL` no.
#[tokio::test]
async fn is_null_covers_a_missing_property() -> Result<()> {
    let g = zoo().await?;
    assert_eq!(rows(&g, "MATCH (a:Animal) WHERE a.edad IS NULL RETURN a.nombre", &["a.nombre"]).await, ["lola"]);
    assert_eq!(
        rows(&g, "MATCH (a:Animal) WHERE a.edad IS NOT NULL RETURN a.nombre", &["a.nombre"]).await,
        ["michi", "tom"]
    );
    Ok(())
}

/// Diferencia documentada: NQL tiene lógica de dos valores. Con `edad`
/// ausente, Cypher evalúa `NOT a.edad = 3` a null y descarta a lola; NQL la
/// incluye. Para pedir lo de Cypher: `a.edad IS NOT NULL AND NOT a.edad = 3`.
#[tokio::test]
async fn not_over_a_missing_property_differs_from_cypher() -> Result<()> {
    let g = zoo().await?;
    let not = "MATCH (a:Animal) WHERE NOT a.edad = 3 RETURN a.nombre";
    assert_eq!(rows(&g, not, &["a.nombre"]).await, ["lola", "tom"]);
    let guarded = "MATCH (a:Animal) WHERE a.edad IS NOT NULL AND NOT a.edad = 3 RETURN a.nombre";
    assert_eq!(rows(&g, guarded, &["a.nombre"]).await, ["tom"]);
    Ok(())
}

/// `RETURN a` da las columnas de `all(a)`; `id(a)` da el id de NopalDB.
#[tokio::test]
async fn whole_nodes_and_ids() -> Result<()> {
    let g = zoo().await?;
    let r = g.execute_cypher("MATCH (a:Cuidador) RETURN a, id(a) AS i").await?;
    assert_eq!(to_nql("MATCH (a:Cuidador) RETURN a, id(a) AS i")?, "find all(a), a.id as i from (a:Cuidador)");
    let row = &r.rows()[0];
    assert_eq!(row.get("a.nombre"), Some(&s("ana")));
    assert_eq!(row.get("a.label"), Some(&s("Cuidador")));
    assert_eq!(row.get("a.id"), row.get("i"));
    Ok(())
}

/// Un string pasa a NQL con sus comillas, barras y saltos de línea.
#[tokio::test]
async fn strings_keep_their_characters() -> Result<()> {
    let g = Graph::in_memory().await?;
    let raro = "di \"hola\"\\ adiós\n\tñandú 'x'";
    g.add_node(Node::new("Nota").with_property("texto", s(raro))).await?;
    let cypher = r#"MATCH (n:Nota) WHERE n.texto = 'di "hola"\\ adiós\n\tñandú \'x\'' RETURN count(*) AS c"#;
    assert_eq!(rows(&g, cypher, &["c"]).await, ["1"]);
    Ok(())
}

/// Las demás formas aceptadas: la traducción, y que NQL la acepte.
#[tokio::test]
async fn other_accepted_forms() -> Result<()> {
    let g = zoo().await?;
    for (cypher, nql) in [
        ("MATCH (a)-[*..3]->(b) RETURN count(b)", "find count(b) from (a)-[]->{1,3}(b)"),
        ("MATCH (a)-[:R*2]-(b) RETURN avg(b.x) AS m", "find avg(b.x) as m from (a)-[:R]-{2,2}(b)"),
        ("MATCH (a)-[:A|:B]->(b) RETURN b.x", "find b.x from (a)-[:A|B]->(b)"),
        ("MATCH (a) WHERE a.x = 0x1F AND a.y = -2.5 RETURN elementId(a)", "find a.id from (a) where (a.x = 31) and (a.y = -2.5)"),
        ("MATCH (a) RETURN * OFFSET 3 LIMIT 1", "find * from (a) limit 1 offset 3"),
        ("MATCH (a) WHERE NOT (a.x > 1 OR a.y < 2) RETURN a.x * (a.y + 1) AS z", "find a.x * (a.y + 1) as z from (a) where !((a.x > 1) or (a.y < 2))"),
    ] {
        assert_eq!(to_nql(cypher)?, nql, "{cypher}");
        g.execute_cypher(cypher).await.unwrap_or_else(|e| panic!("{cypher}: {e}"));
    }
    Ok(())
}

/// Un patrón como condición (`WHERE (a)-[:R]->()`, `WHERE NOT …`,
/// `EXISTS { … }` y la función `exists(…)`) es `exists(…)` en NQL (#489).
#[tokio::test]
async fn pattern_conditions_are_exists() -> Result<()> {
    let g = zoo().await?;
    for (cypher, nql, want) in [
        (
            "MATCH (a:Animal) WHERE NOT (:Cuidador)-[:CUIDA]->(a) RETURN a.nombre",
            "find a.nombre from (a:Animal) where !(exists((:Cuidador)-[:CUIDA]->(a)))",
            vec!["tom"],
        ),
        (
            "MATCH (a:Animal) WHERE (a)-[:JUEGA_CON]->() RETURN a.nombre",
            "find a.nombre from (a:Animal) where exists((a)-[:JUEGA_CON]->())",
            vec!["michi", "tom"],
        ),
        (
            "MATCH (a:Animal) WHERE EXISTS { (a)<-[:JUEGA_CON]-() } RETURN a.nombre",
            "find a.nombre from (a:Animal) where exists((a)<-[:JUEGA_CON]-())",
            vec!["lola", "tom"],
        ),
        (
            "MATCH (a:Animal) WHERE EXISTS { MATCH (a)-[:JUEGA_CON]->(:Animal {zona: 'sur'}) } RETURN a.nombre",
            "find a.nombre from (a:Animal) where exists((a)-[:JUEGA_CON]->(:Animal {zona: \"sur\"}))",
            vec!["tom"],
        ),
        (
            "MATCH (a:Animal) WHERE exists((a)-[:JUEGA_CON]->()) AND a.zona = 'norte' RETURN a.nombre",
            "find a.nombre from (a:Animal) where exists((a)-[:JUEGA_CON]->()) and (a.zona = \"norte\")",
            vec!["michi", "tom"],
        ),
    ] {
        assert_eq!(to_nql(cypher)?, nql, "{cypher}");
        assert_eq!(rows(&g, cypher, &["a.nombre"]).await, want, "{cypher}");
    }
    // Lo que NQL no admite en `exists` se rechaza al ejecutar, con el límite.
    let err = g.execute_cypher("MATCH (a:Animal) WHERE (a)-[:JUEGA_CON]->()-[:JUEGA_CON]->() RETURN a.nombre").await;
    assert!(err.as_ref().is_err_and(|e| e.to_string().contains("one hop")), "{err:?}");
    Ok(())
}

/// Lo que no tiene equivalente es un error que lo nombra, nunca una
/// traducción aproximada.
#[test]
fn unsupported_cypher_is_an_error() {
    for (cypher, says) in [
        ("CREATE (n:Animal {nombre: 'rex'})", "read-only"),
        ("MATCH (n) SET n.x = 1 RETURN n", "read-only"),
        ("MATCH (n) DETACH DELETE n", "read-only"),
        ("MERGE (n:Animal {nombre: 'rex'})", "read-only"),
        ("OPTIONAL MATCH (n) RETURN n.x", "OPTIONAL MATCH"),
        ("MATCH (n) WITH n RETURN n.x", "WITH"),
        ("UNWIND [1, 2] AS x RETURN x", "UNWIND"),
        ("MATCH (n) RETURN n.x UNION MATCH (m) RETURN m.x", "UNION"),
        ("MATCH (n) WHERE n.x = $p RETURN n.x", "parameter"),
        ("MATCH (n) WHERE n.nombre =~ 'mi.*' RETURN n.x", "operator"),
        ("MATCH (n) RETURN sum(DISTINCT n.x)", "DISTINCT inside an aggregate other than count"),
        ("MATCH (n) RETURN toUpper(n.x)", "the function `toupper`"),
        ("MATCH (n:Animal:Felino) RETURN n.x", "several labels"),
        ("MATCH (n {x: 1 + 1}) RETURN n.x", "non-literal value"),
        ("MATCH p = (a)-[]->(b) RETURN a.x", "path variable"),
        ("MATCH (a)-[*]->(b) RETURN a.x", "at least 1 hop and an upper bound"),
        ("MATCH (a)-[*0..2]->(b) RETURN a.x", "at least 1 hop and an upper bound"),
        ("MATCH (a)-[*2..]->(b) RETURN a.x", "at least 1 hop and an upper bound"),
        ("MATCH (a)-[r*1..2]->(b) RETURN a.x", "variable-length"),
        ("MATCH (n) RETURN n.x SKIP 2", "SKIP without LIMIT"),
        ("MATCH (n) RETURN n AS m", "alias on a whole node"),
        ("MATCH (n) RETURN n, count(*)", "a whole node next to an aggregate"),
        ("MATCH (`un nodo`) RETURN `un nodo`.x", "this name"),
        ("MATCH (n)", "must end with RETURN"),
        ("MATCH (a), (b), shortestPath((a)-[*]-(b)) RETURN a.x", "path"),
        ("MATCH (a) WHERE COUNT { (a)-->() } > 1 RETURN a.x", "COUNT { … }"),
        ("MATCH (a) WHERE EXISTS { MATCH (a)-->(b) WHERE b.x = 1 } RETURN a.x", "WHERE inside EXISTS"),
        ("MATCH (a) WHERE EXISTS { MATCH (a)-->(b) RETURN b } RETURN a.x", "more than one clause"),
        ("MATCH (a) WHERE (a)-->(b WHERE b.x = 1) RETURN a.x", "WHERE inside a pattern"),
        ("MATCH (n RETURN n", "Cypher:"),
    ] {
        let err = to_nql(cypher).expect_err(cypher).to_string();
        assert!(err.contains(says), "{cypher}: {err}");
    }
}

/// En Cypher `{id: …}` en un patrón es la propiedad; en NQL esas claves en
/// línea son un error, así que salen como `prop(var, 'k')` en el WHERE
/// (#495). Sin variable no hay a quién nombrar: error.
#[tokio::test]
async fn reserved_keys_in_a_pattern_map_read_the_property() -> Result<()> {
    assert_eq!(
        to_nql("MATCH (n:Cuidador {id: 'c-1', nombre: 'Ana'}) RETURN n.nombre")?,
        "find n.nombre from (n:Cuidador {nombre: \"Ana\"}) where prop(n, 'id') = \"c-1\""
    );
    assert_eq!(
        to_nql("MATCH (a)-[r:CUIDA {type: 'diurno'}]->(b) RETURN b")?,
        "find all(b) from (a)-[r:CUIDA]->(b) where prop(r, 'type') = \"diurno\""
    );
    let err = to_nql("MATCH (:Cuidador {label: 'x'}) RETURN 1").expect_err("no variable").to_string();
    assert!(err.contains("needs a variable"), "{err}");

    let g = Graph::in_memory().await?;
    g.add_node(Node::new("Cuidador").with_property("id", s("c-1")).with_property("nombre", s("Ana"))).await?;
    g.add_node(Node::new("Cuidador").with_property("id", s("c-2")).with_property("nombre", s("Beto"))).await?;
    let r = g.execute_cypher("MATCH (n:Cuidador {id: 'c-2'}) RETURN n.nombre").await?;
    let names: Vec<_> = r.rows().iter().map(|row| row.values.get("n.nombre").cloned()).collect();
    assert_eq!(names, [Some(s("Beto"))]);
    Ok(())
}
