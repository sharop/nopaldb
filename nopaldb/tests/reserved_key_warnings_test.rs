//! Aviso al escribir una propiedad con nombre de clave reservada (#495,
//! punto 4): un `log::warn!` por clave y por operación, nunca por nodo.
//!
//! Un solo test: el logger es global al binario y los casos cuentan los
//! avisos entre uno y otro.

use std::sync::Mutex;

use nopaldb::types::{Edge, Node, PropertyValue};
use nopaldb::{Graph, LinkSpec, UpsertRequest};

static CAPTURED: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Capture;

impl log::Log for Capture {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Warn
    }
    fn log(&self, record: &log::Record) {
        let text = record.args().to_string();
        if record.level() == log::Level::Warn && text.contains("read it with prop(") {
            CAPTURED.lock().unwrap().push(text);
        }
    }
    fn flush(&self) {}
}

static LOGGER: Capture = Capture;

/// Avisos emitidos desde la llamada anterior.
fn take() -> Vec<String> {
    std::mem::take(&mut *CAPTURED.lock().unwrap())
}

fn s(v: &str) -> PropertyValue {
    PropertyValue::String(v.into())
}

async fn run(g: &Graph, q: &str) {
    g.execute_statement(q).await.unwrap_or_else(|e| panic!("{q}: {e}"));
}

#[tokio::test]
async fn one_warning_per_key_and_operation() {
    log::set_logger(&LOGGER).unwrap();
    log::set_max_level(log::LevelFilter::Warn);
    let g = Graph::in_memory().await.unwrap();

    // Un lote de 50 nodos con `id`: un aviso, no 50.
    let nodes: Vec<Node> = (0..50)
        .map(|i| Node::new("Producto").with_property("id", s(&format!("sku-{i}"))))
        .collect();
    let ids = g.add_nodes_batch(nodes).await.unwrap();
    let w = take();
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("node property `id`") && w[0].contains("prop(n, 'id')"), "{w:?}");

    // Sin claves reservadas, nada.
    g.add_node(Node::new("Producto").with_property("nombre", s("x"))).await.unwrap();
    assert!(take().is_empty());

    // Aristas: `type` es reservada en una arista, no en un nodo.
    g.add_node(Node::new("Producto").with_property("type", s("x"))).await.unwrap();
    assert!(take().is_empty());
    g.add_edge(Edge::new(ids[0], ids[1], "REL").with_property("type", s("otro"))).await.unwrap();
    let w = take();
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("relationship property `type`") && w[0].contains("prop(r, 'type')"), "{w:?}");

    // Una carga: un aviso por clave para toda la carga.
    let mut loader = g.bulk_loader(10);
    for i in 0..35 {
        let node = Node::new("Producto")
            .with_property("id", s(&format!("carga-{i}")))
            .with_property("label", s("Oferta"));
        loader.add_node(node).await.unwrap();
    }
    loader.finish().await.unwrap();
    assert_eq!(take().len(), 2);

    // NQL: el literal de `add`, una vez por clave.
    run(&g, "add (a:Producto {id: 'n-1', nombre: 'a'})-[:REL {edge_type: 'x'}]->(b:Producto {nombre: 'b'})").await;
    let w = take();
    assert_eq!(w.len(), 2, "{w:?}");

    // `update` que no toca la clave: nada, aunque el nodo la tenga.
    run(&g, "update (n:Producto) set n.precio = 1 where prop(n, 'id') = 'n-1'").await;
    assert!(take().is_empty());
    // `update` que la escribe: un aviso, aunque cambie muchos nodos.
    run(&g, "update (n:Producto) set n.id = 'otro' where n.nombre = 'x'").await;
    assert_eq!(take().len(), 1);
    // En una arista la decide la variable del patrón.
    run(&g, "update (a)-[r:REL]->(b) set r.type = 'y'").await;
    let w = take();
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("relationship property `type`"), "{w:?}");

    // Leer no avisa, tampoco en el pasado (`at timestamp` copia el grafo).
    let ts = g.last_commit_timestamp();
    run(&g, &format!("find prop(n, 'id') from (n:Producto) at timestamp {ts}")).await;
    run(&g, "find prop(n, 'id') from (n:Producto)").await;
    assert!(take().is_empty());

    // Upsert: la clave de la petición, una vez por lote.
    let reqs: Vec<UpsertRequest> = (0..5)
        .map(|i| UpsertRequest {
            label: "Cliente".into(),
            key: "id".into(),
            props: [("id".to_string(), s(&format!("c-{i}")))].into_iter().collect(),
            embedding: None,
            links: Vec::new(),
        })
        .collect();
    g.upsert_batch(reqs).await.unwrap();
    assert_eq!(take().len(), 1);

    // Una transacción de Rust: un aviso por clave en toda la transacción.
    let mut tx = g.begin_transaction().await.unwrap();
    let mut tx_ids = Vec::new();
    for i in 0..3 {
        tx_ids.push(tx.add_node(Node::new("Pieza").with_property("id", s(&format!("t-{i}")))).await.unwrap());
    }
    for pair in tx_ids.windows(2) {
        tx.add_edge(Edge::new(pair[0], pair[1], "REL").with_property("edge_type", s("x"))).unwrap();
    }
    tx.commit().await.unwrap();
    let w = take();
    assert_eq!(w.len(), 2, "{w:?}");

    // `upsert` de NQL: el literal y el `set`, una vez por clave (no dos: el
    // camino interno no vuelve a avisar).
    run(&g, "create unique index on Cliente(id)").await;
    run(&g, "upsert (n:Cliente {id: 'c-9'}) set n.label = 'vip', n.nombre = 'x'").await;
    let w = take();
    assert_eq!(w.len(), 2, "{w:?}");
    run(&g, "upsert (n:Cliente {id: 'c-9'}) set n.nombre = 'y'").await;
    assert_eq!(take().len(), 1);

    // `upsert_node` con un enlace: la propiedad de la arista y la clave del
    // stub que crearía.
    let req = UpsertRequest {
        label: "Pedido".into(),
        key: "folio".into(),
        props: [("folio".to_string(), s("p-1"))].into_iter().collect(),
        embedding: None,
        links: vec![LinkSpec {
            edge_type: "DE".into(),
            target_label: "Cuenta".into(),
            target_key: "id".into(),
            target_key_value: s("k-1"),
            props: [("type".to_string(), s("x"))].into_iter().collect(),
            create_target_stub: true,
        }],
    };
    g.upsert_node(req).await.unwrap();
    let w = take();
    assert_eq!(w.len(), 2, "{w:?}");
    assert!(w.iter().any(|m| m.contains("node property `id`")), "{w:?}");
    assert!(w.iter().any(|m| m.contains("relationship property `type`")), "{w:?}");

    // Un import RDF: un aviso por import, y también en su reporte.
    #[cfg(feature = "owl-import")]
    {
        let ttl = "@prefix ex: <http://example.org/> .\n\
                   ex:a a ex:Pieza ; ex:id \"p-1\" .\n\
                   ex:b a ex:Pieza ; ex:id \"p-2\" .\n\
                   ex:c a ex:Pieza ; ex:id \"p-3\" .\n";
        let report = g.import_turtle(ttl).await.unwrap();
        assert_eq!(take().len(), 1);
        assert!(report.warnings.iter().any(|w| w.contains("prop(n, 'id')")), "{:?}", report.warnings);
    }
}
