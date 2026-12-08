//! NQL `exists(patrón)` / `not exists(patrón)` en el `where` (#489):
//! un salto desde una variable ligada en el `from`, con el otro extremo
//! anónimo. Se prueba en cada camino del ejecutor (un nodo, un salto, dos
//! saltos, varios patrones, agregados, escrituras, `at timestamp`), los
//! errores de forma y una propiedad: `exists(P)` es `find distinct a from P`
//! y `not exists(P)` su complemento.

use std::collections::{BTreeSet, HashMap};

use nopaldb::{Edge, Graph, Node, NodeId, PropertyValue};

fn s(v: &str) -> PropertyValue {
    PropertyValue::String(v.into())
}

/// Autores, premios, libros y una ciudad ficticios.
///
/// - Ana ganó el Premio Faro (MX, 2001) y vive en Lumbre; escribió "El Rio".
/// - Nora ganó el Premio Brisa (AR, 2010) y vive en Lumbre; escribió "El Rio".
/// - Joel fue nominado al Faro; no ganó nada.
/// - Lia escribió "Raiz"; no ganó nada.
/// - Iker no tiene ninguna arista.
/// - El libro "El Rio" también ganó el Faro: un nodo de otra etiqueta con la
///   misma arista, que no debe colarse entre los autores.
async fn fixture() -> (Graph, HashMap<&'static str, NodeId>) {
    let g = Graph::in_memory().await.unwrap();
    let mut id = HashMap::new();
    for n in ["Ana", "Nora", "Joel", "Lia", "Iker"] {
        id.insert(n, g.add_node(Node::new("Autor").with_property("nombre", s(n))).await.unwrap());
    }
    for (n, pais) in [("Faro", "MX"), ("Brisa", "AR")] {
        let node = Node::new("Premio").with_property("nombre", s(n)).with_property("pais", s(pais));
        id.insert(n, g.add_node(node).await.unwrap());
    }
    for t in ["El Rio", "Raiz"] {
        id.insert(t, g.add_node(Node::new("Libro").with_property("titulo", s(t))).await.unwrap());
    }
    id.insert("Lumbre", g.add_node(Node::new("Ciudad").with_property("nombre", s("Lumbre"))).await.unwrap());
    let edges: [(&str, &str, &str, Option<i64>); 9] = [
        ("Ana", "GANO", "Faro", Some(2001)),
        ("Nora", "GANO", "Brisa", Some(2010)),
        ("Joel", "NOMINADO", "Faro", None),
        ("El Rio", "GANO", "Faro", Some(2002)),
        ("Ana", "ESCRIBIO", "El Rio", None),
        ("Nora", "ESCRIBIO", "El Rio", None),
        ("Lia", "ESCRIBIO", "Raiz", None),
        ("Ana", "VIVE_EN", "Lumbre", None),
        ("Nora", "VIVE_EN", "Lumbre", None),
    ];
    for (a, t, b, anio) in edges {
        let mut e = Edge::new(id[a], id[b], t);
        if let Some(y) = anio {
            e = e.with_property("anio", PropertyValue::Int(y));
        }
        g.add_edge(e).await.unwrap();
    }
    (g, id)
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

async fn err(g: &Graph, q: &str) -> String {
    match g.execute_nql(q).await {
        Ok(r) => panic!("{q}: expected an error, got {:?}", r.rows()),
        Err(e) => e.to_string(),
    }
}

fn autores(w: &str) -> String {
    format!("find a.nombre from (a:Autor) where {w}")
}

#[tokio::test]
async fn exists_and_not_exists_on_one_node() {
    let (g, _) = fixture().await;
    let ganaron = autores("exists((a)-[:GANO]->(:Premio))");
    assert_eq!(col(&g, &ganaron, "a.nombre").await, ["Ana", "Nora"]);
    let no = autores("not exists((a)-[:GANO]->(:Premio))");
    assert_eq!(col(&g, &no, "a.nombre").await, ["Iker", "Joel", "Lia"]);
    // `!` y la palabra en mayúsculas.
    assert_eq!(col(&g, &autores("!EXISTS((a)-[:GANO]->(:Premio))"), "a.nombre").await, ["Iker", "Joel", "Lia"]);
    // El mismo patrón escrito al revés.
    assert_eq!(col(&g, &autores("exists((:Premio)<-[:GANO]-(a))"), "a.nombre").await, ["Ana", "Nora"]);
    // Nadie recibe GANO.
    assert_eq!(col(&g, &autores("not exists((a)<-[:GANO]-(:Premio))"), "a.nombre").await.len(), 5);
    // Junto a otras condiciones.
    assert_eq!(
        col(&g, &autores("a.nombre starts with \"N\" or not exists((a)-[:GANO]->())"), "a.nombre").await,
        ["Iker", "Joel", "Lia", "Nora"]
    );
    assert_eq!(
        col(&g, &autores("exists((a)-[:GANO]->()) and exists((a)-[:VIVE_EN]->(:Ciudad))"), "a.nombre").await,
        ["Ana", "Nora"]
    );
}

#[tokio::test]
async fn the_other_end_and_the_relationship_filter() {
    let (g, _) = fixture().await;
    let q = |w: &str| autores(w);
    // Propiedades del otro extremo y de la arista.
    assert_eq!(col(&g, &q("exists((a)-[:GANO]->(:Premio {pais: \"MX\"}))"), "a.nombre").await, ["Ana"]);
    assert_eq!(col(&g, &q("exists((a)-[:GANO {anio: 2010}]->())"), "a.nombre").await, ["Nora"]);
    // Unión de tipos y cualquier tipo.
    assert_eq!(col(&g, &q("exists((a)-[:GANO|NOMINADO]->(:Premio))"), "a.nombre").await, ["Ana", "Joel", "Nora"]);
    assert_eq!(col(&g, &q("not exists((a)-[]->())"), "a.nombre").await, ["Iker"]);
    assert_eq!(col(&g, &q("not exists((a)->())"), "a.nombre").await, ["Iker"]);
    // Sin etiqueta en el otro extremo: parte de la etiqueta del `from`.
    assert_eq!(col(&g, &q("exists((a)-[:ESCRIBIO]->())"), "a.nombre").await, ["Ana", "Lia", "Nora"]);
    // Cualquier dirección.
    assert_eq!(col(&g, &q("exists((a)-[:ESCRIBIO]-(:Libro))"), "a.nombre").await, ["Ana", "Lia", "Nora"]);
    // Una etiqueta en el ancla del `exists` también filtra.
    assert_eq!(col(&g, &q("exists((a:Autor)-[:GANO]->())"), "a.nombre").await, ["Ana", "Nora"]);
    assert!(col(&g, &q("exists((a:Libro)-[:GANO]->())"), "a.nombre").await.is_empty());
    // Sin ninguna etiqueta: todas las aristas.
    let todos = "find n.nombre from (n) where exists((n)-[:VIVE_EN]->())";
    assert_eq!(col(&g, todos, "n.nombre").await, ["Ana", "Nora"]);
    // El libro que ganó el Faro no es un autor.
    let libros = "find l.titulo from (l:Libro) where exists((l)-[:GANO]->(:Premio))";
    assert_eq!(col(&g, libros, "l.titulo").await, ["El Rio"]);
}

#[tokio::test]
async fn exists_in_patterns_and_aggregates() {
    let (g, _) = fixture().await;
    // Un salto: sobre el origen y sobre el destino.
    let q = "find a.nombre, l.titulo from (a:Autor)-[:ESCRIBIO]->(l:Libro) where not exists((a)-[:GANO]->(:Premio))";
    assert_eq!(col(&g, q, "a.nombre").await, ["Lia"]);
    let q = "find a.nombre from (a:Autor)-[:ESCRIBIO]->(l:Libro) where exists((l)-[:GANO]->(:Premio))";
    assert_eq!(col(&g, q, "a.nombre").await, ["Ana", "Nora"]);
    // Dos saltos.
    let q = "find distinct b.nombre from (a:Autor {nombre: \"Ana\"})-[:ESCRIBIO]->(l:Libro)<-[:ESCRIBIO]-(b:Autor) \
             where exists((b)-[:GANO]->(:Premio {pais: \"AR\"}))";
    assert_eq!(col(&g, q, "b.nombre").await, ["Nora"]);
    // Varios patrones.
    let q = "find a.nombre, c.nombre from (a:Autor), (c:Ciudad) where not exists((a)-[:VIVE_EN]->())";
    assert_eq!(col(&g, q, "a.nombre").await, ["Iker", "Joel", "Lia"]);
    // Agregados, con y sin `group by`.
    let r = g.execute_nql("find count(a) as n from (a:Autor) where not exists((a)-[:GANO]->())").await.unwrap();
    assert_eq!(r.rows()[0].get("n"), Some(&PropertyValue::Int(3)));
    let q = "find c.nombre, count(a) as n from (a:Autor)-[:VIVE_EN]->(c:Ciudad) where exists((a)-[:GANO]->())";
    let r = g.execute_nql(q).await.unwrap();
    assert_eq!(r.rows().len(), 1, "{:?}", r.rows());
    assert_eq!(r.rows()[0].get("n"), Some(&PropertyValue::Int(2)));
    // EXPLAIN de una consulta con exists no falla.
    let plan = g.execute_statement("explain find a.nombre from (a:Autor) where not exists((a)-[:GANO]->())").await;
    assert!(plan.is_ok(), "{plan:?}");
}

/// `exists` sobre una variable mezclado con condiciones sobre otra, en cada
/// forma del `from`: la condición de cada variable se evalúa donde la ve.
#[tokio::test]
async fn exists_next_to_conditions_on_other_variables() {
    let (g, _) = fixture().await;
    // Un salto: exists sobre el destino, condición sobre el origen.
    let q = "find a.nombre, l.titulo from (a:Autor)-[:ESCRIBIO]->(l:Libro) \
             where a.nombre != \"Ana\" and exists((l)-[:GANO]->(:Premio))";
    assert_eq!(col(&g, q, "a.nombre").await, ["Nora"]);
    let q = "find a.nombre from (a:Autor)-[:ESCRIBIO]->(l:Libro) \
             where a.nombre = \"Lia\" or not exists((l)-[:GANO]->())";
    assert_eq!(col(&g, q, "a.nombre").await, ["Lia"]);
    let q = "find a.nombre from (a:Autor)-[:ESCRIBIO]->(l:Libro) \
             where not exists((a)-[:VIVE_EN]->()) or exists((l)-[:GANO]->())";
    assert_eq!(col(&g, q, "a.nombre").await, ["Ana", "Lia", "Nora"]);
    // Dos saltos: exists sobre el nodo de en medio.
    let q = "find a.nombre, b.nombre from (a:Autor)-[:ESCRIBIO]->(l:Libro)<-[:ESCRIBIO]-(b:Autor) \
             where a.nombre = \"Ana\" and not exists((l)-[:GANO]->(:Premio {pais: \"AR\"}))";
    assert_eq!(col(&g, q, "b.nombre").await, ["Ana", "Nora"]);
    // Varios patrones: exists sobre la variable de un patrón, condición sobre la del otro.
    let q = "find a.nombre, c.nombre from (a:Autor), (c:Ciudad) where c.nombre = \"Lumbre\" and exists((a)-[:GANO]->())";
    assert_eq!(col(&g, q, "a.nombre").await, ["Ana", "Nora"]);
    // Un salto con cuantificador en el `from`.
    let q = "find distinct b.titulo from (a:Autor)-[:ESCRIBIO]->{1,2}(b:Libro) where exists((b)-[:GANO]->())";
    assert_eq!(col(&g, q, "b.titulo").await, ["El Rio"]);
}

#[tokio::test]
async fn exists_in_writes() {
    let (g, _) = fixture().await;
    g.execute_nql("update (a:Autor) set a.premiado = false where not exists((a)-[:GANO]->(:Premio))").await.unwrap();
    assert_eq!(col(&g, &autores("a.premiado = false"), "a.nombre").await, ["Iker", "Joel", "Lia"]);
    g.execute_nql("delete (a:Autor) where not exists((a)-[]-())").await.unwrap();
    assert_eq!(col(&g, "find a.nombre from (a:Autor)", "a.nombre").await, ["Ana", "Joel", "Lia", "Nora"]);
}

#[tokio::test]
async fn exists_reads_the_graph_at_the_timestamp() {
    let (g, id) = fixture().await;
    let t0 = g.last_commit_timestamp();
    g.add_edge(Edge::new(id["Lia"], id["Brisa"], "GANO")).await.unwrap();
    let q = |at: &str| format!("find a.nombre from (a:Autor) where exists((a)-[:GANO]->(:Premio)){at}");
    assert_eq!(col(&g, &q(""), "a.nombre").await, ["Ana", "Lia", "Nora"]);
    assert_eq!(col(&g, &q(&format!(" at timestamp {t0}")), "a.nombre").await, ["Ana", "Nora"]);
}

#[tokio::test]
async fn shapes_outside_the_first_version_are_errors() {
    let (g, _) = fixture().await;
    for (w, want) in [
        ("exists((a)-[:ESCRIBIO]->(:Libro)-[:GANO]->(:Premio))", "one hop"),
        ("exists((a)-[:GANO]->{1,2}(:Premio))", "quantifier"),
        ("exists((a)-[r:GANO]->(:Premio))", "cannot be named"),
        ("exists((a)-[:GANO]->(p:Premio))", "only one end"),
        ("exists((:Autor)-[:GANO]->(:Premio))", "one end must be"),
        ("exists((x)-[:GANO]->(:Premio))", "not a node variable bound"),
        ("exists((a))", "one hop"),
    ] {
        let e = err(&g, &autores(w)).await;
        assert!(e.contains(want), "{w}: want {want:?} in {e}");
    }
    for q in [
        "find exists((a)-[:GANO]->()) from (a:Autor)",
        "find a.nombre from (a:Autor) order by exists((a)-[:GANO]->())",
        "find a.nombre, count(a) from (a:Autor) group by a.nombre having exists((a)-[:GANO]->())",
    ] {
        let e = err(&g, q).await;
        assert!(e.contains("goes in `where`"), "{q}: {e}");
    }
}

/// Generador congruencial: el mismo grafo en cada corrida.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }
}

/// `exists(P)` da los nodos de `find distinct a.id from P` y `not exists(P)`
/// el resto, para patrones con y sin etiqueta, en las tres direcciones y con
/// nodos sin aristas.
#[tokio::test]
async fn exists_is_distinct_find_over_the_pattern() {
    let labels = ["A", "B", "C"];
    let types = ["R", "S"];
    for seed in [1u64, 7, 42] {
        let g = Graph::in_memory().await.unwrap();
        let mut rng = Lcg(seed);
        let mut nodes = Vec::new();
        for i in 0..60 {
            let label = labels[rng.next(3) as usize];
            let n = Node::new(label).with_property("k", PropertyValue::Int((i % 4) as i64));
            nodes.push(g.add_node(n).await.unwrap());
        }
        for _ in 0..90 {
            let a = nodes[rng.next(60) as usize];
            let b = nodes[rng.next(60) as usize];
            let t = types[rng.next(2) as usize];
            g.add_edge(Edge::new(a, b, t)).await.unwrap();
        }
        let ids = |q: String| {
            let g = &g;
            async move {
                let r = g.execute_nql(&q).await.unwrap_or_else(|e| panic!("{q}: {e}"));
                r.rows().iter().map(|row| row.get("a.id").unwrap().to_display_string()).collect::<BTreeSet<_>>()
            }
        };
        // Con un `from` de un salto: exists sobre el destino, comparado con
        // el mismo `from` alargado por el patrón.
        for p in ["(b)-[:R]->(:B)", "(b)<-[:S]-()"] {
            let rows = |q: String| {
                let g = &g;
                async move {
                    let r = g.execute_nql(&q).await.unwrap_or_else(|e| panic!("{q}: {e}"));
                    r.rows()
                        .iter()
                        .map(|row| format!("{}>{}", row.get("a.id").unwrap().to_display_string(), row.get("b.id").unwrap().to_display_string()))
                        .collect::<BTreeSet<_>>()
                }
            };
            let from = "(a:A)-[:S]->(b)";
            let rest = p.trim_start_matches("(b)");
            let want = rows(format!("find distinct a.id, b.id from {from}{rest}")).await;
            let got = rows(format!("find distinct a.id, b.id from {from} where exists({p})")).await;
            assert_eq!(got, want, "seed {seed}, exists({p}) over {from}");
            let all = rows(format!("find distinct a.id, b.id from {from}")).await;
            let not: BTreeSet<_> = all.difference(&want).cloned().collect();
            let got = rows(format!("find distinct a.id, b.id from {from} where not exists({p})")).await;
            assert_eq!(got, not, "seed {seed}, not exists({p}) over {from}");
        }
        for from in ["(a:A)", "(a)"] {
            let all = ids(format!("find a.id from {from}")).await;
            for p in [
                "(a)-[:R]->(:B)",
                "(a)<-[:S]-(:C {k: 1})",
                "(a)-[:R]-()",
                "(a)-[:R|S]->()",
                "(:A)-[:S]->(a)",
                "(a)-[]->(:A)",
            ] {
                let anchor = from.trim_start_matches("(a").trim_end_matches(')');
                let direct = p.replacen("(a)", &format!("(a{anchor})"), 1);
                let want = ids(format!("find distinct a.id from {direct}")).await;
                let got = ids(format!("find a.id from {from} where exists({p})")).await;
                assert_eq!(got, want, "seed {seed}, from {from}, exists({p})");
                let not: BTreeSet<_> = all.difference(&want).cloned().collect();
                let got = ids(format!("find a.id from {from} where not exists({p})")).await;
                assert_eq!(got, not, "seed {seed}, from {from}, not exists({p})");
            }
        }
    }
}
