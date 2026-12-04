//! NQL: `contains` / `starts with` / `ends with`, `<>`, `is null` /
//! `is not null` y `count(distinct x)`. Son las formas que un LLM escribe
//! primero al consultar un grafo; sin ellas reformula tras un error de
//! sintaxis. Se prueban en cada camino del ejecutor: un nodo, un salto (con
//! y sin `group by`), dos saltos, `having`, `order by` y escrituras.

use nopaldb::{Edge, Graph, Node, NodeId, PropertyValue};

fn s(v: &str) -> PropertyValue {
    PropertyValue::String(v.into())
}

/// Autores, libros, ciudades y editoriales ficticios.
///
/// - Ana Pardo (1963, seudónimo) y Nora Pardo (1963) escriben juntas "El Rio".
/// - Ana escribe además "La Sombra"; Joel Brisa (1960) y Lia Nogal (1975,
///   seudónimo) escriben "El Puente"; Lia escribe "Raiz", que no tiene páginas.
/// - Ana, Nora y Lia viven en Lumbre; Joel en Belmo.
/// - Libros Vela publica El Rio, La Sombra y El Puente; Papel Norte, Raiz.
async fn fixture() -> Graph {
    let g = Graph::in_memory().await.unwrap();
    let mut id = std::collections::HashMap::<&str, NodeId>::new();
    for (nombre, nac, seud) in [
        ("Ana Pardo", 1963, Some("La Parda")),
        ("Nora Pardo", 1963, None),
        ("Joel Brisa", 1960, None),
        ("Lia Nogal", 1975, Some("Nogalito")),
    ] {
        let mut n = Node::new("Autor").with_property("nombre", s(nombre)).with_property("nacimiento", PropertyValue::Int(nac));
        if let Some(x) = seud {
            n = n.with_property("seudonimo", s(x));
        }
        id.insert(nombre, g.add_node(n).await.unwrap());
    }
    for (titulo, genero, paginas) in
        [("El Rio", "novela", Some(300)), ("La Sombra", "poesia", Some(120)), ("El Puente", "novela", Some(450)), ("Raiz", "ensayo", None)]
    {
        let mut n = Node::new("Libro").with_property("titulo", s(titulo)).with_property("genero", s(genero));
        if let Some(p) = paginas {
            n = n.with_property("paginas", PropertyValue::Int(p));
        }
        id.insert(titulo, g.add_node(n).await.unwrap());
    }
    for c in ["Lumbre", "Belmo"] {
        id.insert(c, g.add_node(Node::new("Ciudad").with_property("nombre", s(c))).await.unwrap());
    }
    for e in ["Libros Vela", "Papel Norte"] {
        id.insert(e, g.add_node(Node::new("Editorial").with_property("nombre", s(e))).await.unwrap());
    }
    let edges = [
        ("Ana Pardo", "ESCRIBIO", "El Rio"),
        ("Nora Pardo", "ESCRIBIO", "El Rio"),
        ("Ana Pardo", "ESCRIBIO", "La Sombra"),
        ("Joel Brisa", "ESCRIBIO", "El Puente"),
        ("Lia Nogal", "ESCRIBIO", "El Puente"),
        ("Lia Nogal", "ESCRIBIO", "Raiz"),
        ("Ana Pardo", "VIVE_EN", "Lumbre"),
        ("Nora Pardo", "VIVE_EN", "Lumbre"),
        ("Lia Nogal", "VIVE_EN", "Lumbre"),
        ("Joel Brisa", "VIVE_EN", "Belmo"),
        ("Libros Vela", "PUBLICO", "El Rio"),
        ("Libros Vela", "PUBLICO", "La Sombra"),
        ("Libros Vela", "PUBLICO", "El Puente"),
        ("Papel Norte", "PUBLICO", "Raiz"),
    ];
    for (a, t, b) in edges {
        g.add_edge(Edge::new(id[a], id[b], t)).await.unwrap();
    }
    g
}

/// Los valores de `col` en las filas de `q`, ordenados.
async fn col(g: &Graph, q: &str, col: &str) -> Vec<String> {
    let r = g.execute_nql(q).await.unwrap_or_else(|e| panic!("{q}: {e}"));
    let mut out: Vec<String> = r
        .rows()
        .iter()
        .map(|row| row.get(col).unwrap_or_else(|| panic!("{q}: no column {col} in {row:?}")).to_display_string())
        .collect();
    out.sort();
    out
}

/// `(clave, número)` por fila, ordenado por clave.
async fn pairs(g: &Graph, q: &str, key: &str, value: &str) -> Vec<(String, i64)> {
    let r = g.execute_nql(q).await.unwrap_or_else(|e| panic!("{q}: {e}"));
    let mut out: Vec<(String, i64)> = r
        .rows()
        .iter()
        .map(|row| {
            let n = match row.get(value) {
                Some(PropertyValue::Int(i)) => *i,
                other => panic!("{q}: {value} = {other:?}"),
            };
            (row.get(key).unwrap().to_display_string(), n)
        })
        .collect();
    out.sort();
    out
}

async fn int(g: &Graph, q: &str, c: &str) -> i64 {
    let r = g.execute_nql(q).await.unwrap_or_else(|e| panic!("{q}: {e}"));
    assert_eq!(r.rows().len(), 1, "{q}: {:?}", r.rows());
    match r.rows()[0].get(c) {
        Some(PropertyValue::Int(i)) => *i,
        other => panic!("{q}: {c} = {other:?}"),
    }
}

async fn err(g: &Graph, q: &str) -> String {
    match g.execute_nql(q).await {
        Ok(r) => panic!("{q}: expected an error, got {:?}", r.rows()),
        Err(e) => e.to_string(),
    }
}

#[tokio::test]
async fn substring_operators_on_one_node() {
    let g = fixture().await;
    let q = |w: &str| format!("find a.nombre from (a:Autor) where {w}");
    assert_eq!(col(&g, &q("a.nombre contains \"Pardo\""), "a.nombre").await, ["Ana Pardo", "Nora Pardo"]);
    assert_eq!(col(&g, &q("a.nombre starts with \"Jo\""), "a.nombre").await, ["Joel Brisa"]);
    assert_eq!(col(&g, &q("a.nombre ends with 'Nogal'"), "a.nombre").await, ["Lia Nogal"]);
    // Las palabras clave no distinguen mayúsculas; el texto sí.
    assert_eq!(col(&g, &q("a.nombre CONTAINS \"Pardo\""), "a.nombre").await, ["Ana Pardo", "Nora Pardo"]);
    assert_eq!(col(&g, &q("a.nombre STARTS   WITH \"Ana\""), "a.nombre").await, ["Ana Pardo"]);
    assert!(col(&g, &q("a.nombre contains \"pardo\""), "a.nombre").await.is_empty());
    // Un número o una propiedad ausente no contiene nada, y no es un error.
    assert!(col(&g, &q("a.nacimiento contains \"19\""), "a.nombre").await.is_empty());
    assert_eq!(
        col(&g, &q("a.seudonimo contains \"a\" or a.nombre starts with \"Jo\""), "a.nombre").await,
        ["Ana Pardo", "Joel Brisa", "Lia Nogal"]
    );
    assert_eq!(col(&g, &q("not a.nombre contains \"Pardo\""), "a.nombre").await, ["Joel Brisa", "Lia Nogal"]);
    assert_eq!(col(&g, &q("a.nombre contains \"\""), "a.nombre").await.len(), 4);
    // Una propiedad que se llama como el operador sigue siendo una propiedad.
    let r = g.execute_nql("find a.contains from (a:Autor)").await;
    assert!(r.is_ok(), "{r:?}");
}

#[tokio::test]
async fn substring_operators_do_not_use_an_equality_index() {
    let g = fixture().await;
    g.create_index("Autor", "nombre", nopaldb::index::IndexType::Hash).await.unwrap();
    let q = "find a.nombre from (a:Autor) where a.nombre contains \"Pardo\"";
    assert_eq!(col(&g, q, "a.nombre").await, ["Ana Pardo", "Nora Pardo"]);
    let q = "find a.nombre from (a:Autor) where a.nombre = \"Ana Pardo\" and a.nombre ends with \"Pardo\"";
    assert_eq!(col(&g, q, "a.nombre").await, ["Ana Pardo"]);
}

#[tokio::test]
async fn substring_operators_across_hops_and_in_writes() {
    let g = fixture().await;
    let q = "find l.titulo from (a:Autor)-[:ESCRIBIO]->(l:Libro) where a.nombre ends with \"Pardo\"";
    assert_eq!(col(&g, q, "l.titulo").await, ["El Rio", "El Rio", "La Sombra"]);
    let q = "find distinct l.titulo from (a:Autor)-[:ESCRIBIO]->(l:Libro) where a.nombre ends with \"Pardo\"";
    assert_eq!(col(&g, q, "l.titulo").await, ["El Rio", "La Sombra"]);
    // Dos saltos: libros de Libros Vela escritos por alguien que vive en una
    // ciudad que empieza con "Lum".
    let q = "find distinct l.titulo from (e:Editorial)-[:PUBLICO]->(l:Libro)<-[:ESCRIBIO]-(a:Autor)-[:VIVE_EN]->(c:Ciudad) \
             where e.nombre starts with \"Libros\" and c.nombre starts with \"Lum\"";
    assert_eq!(col(&g, q, "l.titulo").await, ["El Puente", "El Rio", "La Sombra"]);

    g.execute_nql("update (a:Autor) set a.familia = true where a.nombre ends with \"Pardo\"").await.unwrap();
    assert_eq!(
        col(&g, "find a.nombre from (a:Autor) where a.familia = true", "a.nombre").await,
        ["Ana Pardo", "Nora Pardo"]
    );
    g.execute_nql("delete (l:Libro) where l.titulo contains \"Sombra\"").await.unwrap();
    assert_eq!(col(&g, "find l.titulo from (l:Libro)", "l.titulo").await, ["El Puente", "El Rio", "Raiz"]);
}

#[tokio::test]
async fn not_equal_spelled_sql_style() {
    let g = fixture().await;
    let q = "find a.nombre from (a:Autor) where a.nombre <> \"Ana Pardo\" and a.nacimiento <> 1960";
    assert_eq!(col(&g, q, "a.nombre").await, ["Lia Nogal", "Nora Pardo"]);
    // `<>` y `!=` son lo mismo, también entre coautores en un patrón.
    let q = "find distinct o.nombre from (a:Autor)-[:ESCRIBIO]->(l:Libro)<-[:ESCRIBIO]-(o:Autor) \
             where a.nombre = \"Ana Pardo\" and o.nombre <> \"Ana Pardo\"";
    assert_eq!(col(&g, q, "o.nombre").await, ["Nora Pardo"]);
    // `<=` y `<` siguen igual.
    let q = "find a.nombre from (a:Autor) where a.nacimiento <= 1960";
    assert_eq!(col(&g, q, "a.nombre").await, ["Joel Brisa"]);
}

#[tokio::test]
async fn is_null_finds_missing_properties() {
    let g = fixture().await;
    let q = |w: &str| format!("find a.nombre from (a:Autor) where {w}");
    assert_eq!(col(&g, &q("a.seudonimo is null"), "a.nombre").await, ["Joel Brisa", "Nora Pardo"]);
    assert_eq!(col(&g, &q("a.seudonimo IS NOT NULL"), "a.nombre").await, ["Ana Pardo", "Lia Nogal"]);
    assert_eq!(col(&g, &q("a.nacimiento > 1961 and a.seudonimo is null"), "a.nombre").await, ["Nora Pardo"]);
    assert_eq!(col(&g, &q("not a.seudonimo is null"), "a.nombre").await, ["Ana Pardo", "Lia Nogal"]);
    // `= null` no encuentra una propiedad ausente; `is null` sí.
    assert!(col(&g, &q("a.seudonimo = null"), "a.nombre").await.is_empty());
    // Un null guardado también es null.
    g.execute_nql("update (a:Autor) set a.seudonimo = null where a.nombre = \"Ana Pardo\"").await.unwrap();
    assert_eq!(col(&g, &q("a.seudonimo is null"), "a.nombre").await, ["Ana Pardo", "Joel Brisa", "Nora Pardo"]);

    let q = "find l.titulo from (e:Editorial)-[:PUBLICO]->(l:Libro) where l.paginas is not null order by l.paginas desc";
    let r = g.execute_nql(q).await.unwrap();
    let got: Vec<String> = r.rows().iter().map(|row| row.get("l.titulo").unwrap().to_display_string()).collect();
    assert_eq!(got, ["El Puente", "El Rio", "La Sombra"]);
    let q = "find a.nombre from (a:Autor)-[:ESCRIBIO]->(l:Libro) where l.paginas is null";
    assert_eq!(col(&g, q, "a.nombre").await, ["Lia Nogal"]);
}

#[tokio::test]
async fn count_distinct_on_every_path() {
    let g = fixture().await;
    // Un nodo: valores y nodos.
    assert_eq!(int(&g, "find count(distinct a.nacimiento) as n from (a:Autor)", "n").await, 3);
    assert_eq!(int(&g, "find count(a.nacimiento) as n from (a:Autor)", "n").await, 4);
    assert_eq!(int(&g, "find count(distinct a) as n from (a:Autor)", "n").await, 4);
    // Ausentes y nulls no cuentan.
    assert_eq!(int(&g, "find count(distinct a.seudonimo) as n from (a:Autor)", "n").await, 2);

    // Un salto, agrupado implícitamente por lo proyectado.
    let q = "find e.nombre, count(distinct l.titulo) as n from (e:Editorial)-[:PUBLICO]->(l:Libro)";
    assert_eq!(pairs(&g, q, "e.nombre", "n").await, [("Libros Vela".into(), 3), ("Papel Norte".into(), 1)]);
    // Un salto con group by, sobre el nodo entero.
    let q = "find c.nombre, count(distinct a) as n from (a:Autor)-[:VIVE_EN]->(c:Ciudad) group by c.nombre";
    assert_eq!(pairs(&g, q, "c.nombre", "n").await, [("Belmo".into(), 1), ("Lumbre".into(), 3)]);

    // Dos saltos: Ana aparece por dos libros; distinct la cuenta una vez.
    let q2 = |agg: &str| {
        format!(
            "find {agg} as n from (e:Editorial)-[:PUBLICO]->(l:Libro)<-[:ESCRIBIO]-(a:Autor) where e.nombre = \"Libros Vela\""
        )
    };
    assert_eq!(int(&g, &q2("count(a)"), "n").await, 5);
    assert_eq!(int(&g, &q2("count(distinct a)"), "n").await, 4);
    assert_eq!(int(&g, &q2("count(distinct a.nombre)"), "n").await, 4);

    // having y order by sobre el alias.
    let q = "find a.nombre, count(distinct l) as libros from (a:Autor)-[:ESCRIBIO]->(l:Libro) \
             group by a.nombre having count(distinct l) > 1";
    assert_eq!(pairs(&g, q, "a.nombre", "libros").await, [("Ana Pardo".into(), 2), ("Lia Nogal".into(), 2)]);
    let q = "find c.nombre, count(distinct a) as n from (a:Autor)-[:VIVE_EN]->(c:Ciudad) group by c.nombre order by n desc";
    let r = g.execute_nql(q).await.unwrap();
    let got: Vec<String> = r.rows().iter().map(|row| row.get("c.nombre").unwrap().to_display_string()).collect();
    assert_eq!(got, ["Lumbre", "Belmo"]);
}

#[tokio::test]
async fn distinct_outside_count_is_an_error() {
    let g = fixture().await;
    for q in [
        "find sum(distinct l.paginas) as s from (l:Libro)",
        "find avg(distinct l.paginas) as s from (l:Libro)",
        "find l.titulo from (l:Libro) where distinct(l.paginas) > 1",
    ] {
        let e = err(&g, q).await;
        assert!(e.contains("count(distinct x)"), "{q}: {e}");
    }
    // `distinct` como prefijo de un nombre no es la palabra clave.
    let e = err(&g, "find count(distinctivo) as n from (l:Libro)").await;
    assert!(!e.contains("count(distinct x)") && !e.to_lowercase().contains("parse"), "{e}");
}

#[tokio::test]
async fn count_distinct_uses_the_equality_of_find_distinct() {
    let g = Graph::in_memory().await.unwrap();
    for v in [PropertyValue::Int(3), PropertyValue::Float(3.0), PropertyValue::Int(3), PropertyValue::String("3".into())] {
        g.add_node(Node::new("X").with_property("v", v)).await.unwrap();
    }
    let n = int(&g, "find count(distinct x.v) as n from (x:X)", "n").await;
    let rows = g.execute_nql("find distinct x.v from (x:X)").await.unwrap().rows().len() as i64;
    // Como `find distinct` y las claves de `group by`: `3`, `3.0` y `"3"`
    // son tres valores.
    assert_eq!(n, 3);
    assert_eq!(n, rows, "count(distinct) and find distinct agree");
}
