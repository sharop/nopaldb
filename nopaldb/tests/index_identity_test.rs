// tests/index_identity_test.rs
//
// An index is `(label, property, type)`; its name is only a handle (#474).
// Until 0.11.12 the name `<Label>_<property>` was also the identity, so a
// property could not carry an equality and a full-text index, `Doc_a.b`
// blocked `Doc.a_b`, and the write paths kept only one index per property.

use nopaldb::index::IndexType;
use nopaldb::types::{Node, NodeId, PropertyValue};
use nopaldb::{Graph, HybridQuery, NqlResult, Result};

fn s(v: &str) -> PropertyValue {
    PropertyValue::String(v.to_string())
}

fn names(mut v: Vec<nopaldb::index::IndexMetadata>) -> Vec<(String, String, String, IndexType)> {
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v.into_iter().map(|m| (m.name, m.label, m.property, m.index_type)).collect()
}

fn ids(nodes: Vec<Node>) -> Vec<NodeId> {
    let mut v: Vec<NodeId> = nodes.into_iter().map(|n| n.id).collect();
    v.sort();
    v
}

/// Nodes the full-text index `index` returns for `text`, sorted.
async fn text_hits(g: &Graph, index: &str, text: &str) -> Vec<NodeId> {
    let mut q = HybridQuery::new();
    q.text = Some(text.into());
    q.text_index = Some(index.into());
    q.k = 50;
    let mut v: Vec<NodeId> = g.search_hybrid(q).await.unwrap().into_iter().map(|h| h.node_id).collect();
    v.sort();
    v
}

async fn equality(g: &Graph, label: &str, property: &str, value: &str) -> Vec<NodeId> {
    ids(g.find_nodes_indexed(label, property, s(value)).await.unwrap())
}

#[tokio::test]
async fn an_equality_and_a_fulltext_index_share_a_property() -> Result<()> {
    let g = Graph::in_memory().await?;
    let a = g.add_node(Node::new("Doc").with_property("title", s("nopal en flor"))).await?;
    let b = g.add_node(Node::new("Doc").with_property("title", s("maguey"))).await?;

    let r = g.execute_statement("create index on Doc(title) type hash").await?;
    assert!(matches!(&r, NqlResult::Index(m) if m == "Index created: Doc_title"), "{r:?}");
    let r = g.execute_statement("create index on Doc(title) type fulltext").await?;
    assert!(matches!(&r, NqlResult::Index(m) if m == "Index created: Doc_title_fulltext"), "{r:?}");

    // The same (label, property, type) twice is still an error, naming the index.
    let e = g.execute_statement("create index on Doc(title) type fulltext").await.unwrap_err();
    assert!(e.to_string().contains("Doc_title_fulltext already exists"), "{e}");

    assert_eq!(
        names(g.list_indexes().await),
        vec![
            ("Doc_title".into(), "Doc".into(), "title".into(), IndexType::Hash),
            ("Doc_title_fulltext".into(), "Doc".into(), "title".into(), IndexType::FullText),
        ]
    );

    // Equality takes the hash, the text search the full-text.
    assert_eq!(equality(&g, "Doc", "title", "maguey").await, vec![b]);
    assert_eq!(text_hits(&g, "Doc_title_fulltext", "nopal").await, vec![a]);
    let plan = g.execute_statement(r#"explain find d from (d:Doc) where d.title = "maguey""#).await?;
    let plan = format!("{plan:?}");
    assert!(plan.contains("INDEX SEEK") && plan.contains("Doc_title (tipo Hash)"), "{plan}");

    // Without a label, the text search finds the only full-text index.
    let mut q = HybridQuery::new();
    q.text = Some("maguey".into());
    q.k = 5;
    let hits: Vec<NodeId> = g.search_hybrid(q).await?.into_iter().map(|h| h.node_id).collect();
    assert_eq!(hits, vec![b]);
    Ok(())
}

#[tokio::test]
async fn every_index_of_a_property_follows_every_write() -> Result<()> {
    let g = Graph::in_memory().await?;
    g.create_index("Doc", "title", IndexType::Hash).await?;
    g.create_index("Doc", "title", IndexType::FullText).await?;

    // Insert.
    let mut doc = Node::new("Doc").with_property("title", s("nopal"));
    let id = g.add_node(doc.clone()).await?;
    doc.id = id;
    assert_eq!(equality(&g, "Doc", "title", "nopal").await, vec![id]);
    assert_eq!(text_hits(&g, "Doc_title_fulltext", "nopal").await, vec![id]);

    // Overwrite: the old value leaves both indexes.
    doc.properties.insert("title".into(), s("maguey"));
    g.add_node(doc.clone()).await?;
    assert!(equality(&g, "Doc", "title", "nopal").await.is_empty());
    assert!(text_hits(&g, "Doc_title_fulltext", "nopal").await.is_empty());
    assert_eq!(equality(&g, "Doc", "title", "maguey").await, vec![id]);
    assert_eq!(text_hits(&g, "Doc_title_fulltext", "maguey").await, vec![id]);

    // Transaction and NQL take the same path.
    let mut tx = g.begin_transaction().await?;
    let t = tx.add_node(Node::new("Doc").with_property("title", s("pino"))).await?;
    tx.commit().await?;
    g.execute_statement(r#"add (d:Doc {title: "helecho"})"#).await?;
    assert_eq!(equality(&g, "Doc", "title", "pino").await, vec![t]);
    assert_eq!(text_hits(&g, "Doc_title_fulltext", "pino").await, vec![t]);
    assert_eq!(equality(&g, "Doc", "title", "helecho").await.len(), 1);
    assert_eq!(text_hits(&g, "Doc_title_fulltext", "helecho").await.len(), 1);

    // Delete: gone from both.
    g.delete_node(id).await?;
    assert!(equality(&g, "Doc", "title", "maguey").await.is_empty());
    assert!(text_hits(&g, "Doc_title_fulltext", "maguey").await.is_empty());
    Ok(())
}

#[tokio::test]
async fn labels_that_spell_the_same_name_do_not_collide() -> Result<()> {
    let g = Graph::in_memory().await?;
    let x = g.add_node(Node::new("Doc_a").with_property("b", s("uno"))).await?;
    let y = g.add_node(Node::new("Doc").with_property("a_b", s("uno"))).await?;

    let r = g.execute_statement("create index on Doc_a(b) type hash").await?;
    assert!(matches!(&r, NqlResult::Index(m) if m == "Index created: Doc_a_b"), "{r:?}");
    let r = g.execute_statement("create index on Doc(a_b) type hash").await?;
    assert!(matches!(&r, NqlResult::Index(m) if m == "Index created: Doc_a_b_hash"), "{r:?}");

    // Each index answers for its own label and property only.
    assert_eq!(equality(&g, "Doc_a", "b", "uno").await, vec![x]);
    assert_eq!(equality(&g, "Doc", "a_b", "uno").await, vec![y]);
    let z = g.add_node(Node::new("Doc").with_property("a_b", s("dos"))).await?;
    assert_eq!(equality(&g, "Doc", "a_b", "dos").await, vec![z]);
    assert!(equality(&g, "Doc_a", "b", "dos").await.is_empty());

    // A name the suffix would repeat gets a number: `Doc(title_fulltext)`
    // holds `Doc_title_fulltext` before the full-text index on `title`.
    g.create_index("Doc", "title_fulltext", IndexType::Hash).await?;
    g.create_index("Doc", "title", IndexType::Hash).await?;
    let name = g.create_index("Doc", "title", IndexType::FullText).await?;
    assert_eq!(name, "Doc_title_fulltext_2");
    Ok(())
}

#[tokio::test]
async fn equality_ignores_a_lone_fulltext_index() -> Result<()> {
    let g = Graph::in_memory().await?;
    let a = g.add_node(Node::new("Nota").with_property("titulo", s("hola mundo"))).await?;
    g.create_index("Nota", "titulo", IndexType::FullText).await?;
    // It used to fail with "Full-text index only supports full-text queries".
    assert_eq!(equality(&g, "Nota", "titulo", "hola mundo").await, vec![a]);
    let in_ = g.find_nodes_indexed_in("Nota", "titulo", &[s("hola mundo"), s("otro")]).await?;
    assert_eq!(ids(in_), vec![a]);
    let plan = format!("{:?}", g.execute_statement(r#"explain find n from (n:Nota) where n.titulo = "hola mundo""#).await?);
    assert!(plan.contains("LABEL SCAN"), "{plan}");
    Ok(())
}

#[tokio::test]
async fn drop_removes_only_the_named_index() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let g = Graph::open(&path).await?;
    let a = g.add_node(Node::new("Doc").with_property("title", s("nopal"))).await?;
    g.create_index("Doc", "title", IndexType::Hash).await?;
    g.create_index("Doc", "title", IndexType::FullText).await?;
    let ft_dir = path.join("indexes/fulltext_Doc_title_fulltext");
    assert!(ft_dir.exists());

    g.execute_statement("drop index Doc_title").await?;
    assert_eq!(names(g.list_indexes().await).len(), 1);
    assert!(ft_dir.exists(), "the other index's directory stays");
    assert_eq!(text_hits(&g, "Doc_title_fulltext", "nopal").await, vec![a]);
    assert_eq!(equality(&g, "Doc", "title", "nopal").await, vec![a], "scan");

    g.execute_statement("drop index Doc_title_fulltext").await?;
    assert!(g.list_indexes().await.is_empty());
    assert!(!ft_dir.exists(), "its directory goes with it");
    Ok(())
}

/// A base written before 0.11.13 has only `<Label>_<property>` names in
/// `metadata.bin`, one per property (the format did not change; the first
/// index of a property still gets that name). It opens with them, lists them, uses
/// them without a reindex, and gains a second index on the same property.
#[tokio::test]
async fn a_catalog_from_before_opens_and_grows() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let (a, x);
    {
        let g = Graph::open(&path).await?;
        a = g.add_node(Node::new("Doc").with_property("title", s("nopal en flor"))).await?;
        x = g.add_node(Node::new("Doc_a").with_property("b", s("uno"))).await?;
        g.create_index("Doc", "title", IndexType::FullText).await?;
        g.create_index("Doc_a", "b", IndexType::Hash).await?;
        g.close().await?;
    }
    // The catalog keeps the shape an older version reads: the same entries,
    // `name` among them, no new field.
    let catalog = std::fs::read(path.join("indexes/metadata.bin")).unwrap();
    for name in ["Doc_title", "Doc_a_b"] {
        assert!(catalog.windows(name.len()).any(|w| w == name.as_bytes()), "{name}");
    }

    let g = Graph::open(&path).await?;
    assert_eq!(
        names(g.list_indexes().await),
        vec![
            ("Doc_a_b".into(), "Doc_a".into(), "b".into(), IndexType::Hash),
            ("Doc_title".into(), "Doc".into(), "title".into(), IndexType::FullText),
        ]
    );
    assert_eq!(text_hits(&g, "Doc_title", "nopal").await, vec![a]);
    assert_eq!(equality(&g, "Doc_a", "b", "uno").await, vec![x]);

    // The equality index arrives next to the old full-text one, and the
    // colliding spelling next to `Doc_a_b`; both survive a reopen.
    assert_eq!(g.create_index("Doc", "title", IndexType::Hash).await?, "Doc_title_hash");
    assert_eq!(g.create_index("Doc", "a_b", IndexType::Hash).await?, "Doc_a_b_hash");
    g.close().await?;
    drop(g);

    let g = Graph::open(&path).await?;
    assert_eq!(g.list_indexes().await.len(), 4);
    assert_eq!(equality(&g, "Doc", "title", "nopal en flor").await, vec![a]);
    assert_eq!(text_hits(&g, "Doc_title", "flor").await, vec![a]);
    let b = g.add_node(Node::new("Doc").with_property("title", s("maguey"))).await?;
    assert_eq!(equality(&g, "Doc", "title", "maguey").await, vec![b]);
    assert_eq!(text_hits(&g, "Doc_title", "maguey").await, vec![b]);
    // `drop index <old name>` still works.
    g.drop_index("Doc_title").await?;
    assert_eq!(g.list_indexes().await.len(), 3);
    Ok(())
}
