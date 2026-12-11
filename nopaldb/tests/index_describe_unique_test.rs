// tests/index_describe_unique_test.rs
//
// `describe_index` con `entries` y `created_at`, y pasar a único un índice
// que ya existe sin borrarlo (#496): mismas entradas, una sola escritura del
// catálogo, y con duplicados falla sin tocar nada. El test de caída mata al
// proceso mientras promueve y comprueba que el índice nunca falta.

use nopaldb::index::IndexType;
use nopaldb::{Graph, Node, NopalError, PropertyValue, Result};

fn libro(isbn: &str) -> Node {
    Node::new("Libro").with_property("isbn", isbn)
}

#[tokio::test]
async fn describe_reports_entries_and_creation_time() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let created_at;
    {
        let g = Graph::open(&path).await?;
        let a = g.add_node(libro("a")).await?;
        let b = g.add_node(libro("b")).await?;
        g.add_node(libro("b")).await?; // valor repetido: dos entradas, una clave
        g.add_node(Node::new("Libro")).await?; // sin la propiedad: no se indexa
        g.add_node(Node::new("Revista").with_property("isbn", "z")).await?; // otra etiqueta

        let before = chrono::Utc::now();
        let name = g.create_index("Libro", "isbn", IndexType::Hash).await?;
        let info = g.describe_index(&name).await.expect("index");
        assert_eq!(info.entries, 3);
        assert!(info.metadata.created_at <= chrono::Utc::now());
        assert!(info.metadata.created_at.timestamp() >= before.timestamp());
        created_at = info.metadata.created_at;

        // Cambiar el valor no suma; quitar la propiedad y borrar restan.
        g.add_node(Node::with_id(a, "Libro").with_property("isbn", "a2")).await?;
        assert_eq!(g.describe_index(&name).await.unwrap().entries, 3);
        g.add_node(Node::with_id(a, "Libro")).await?;
        assert_eq!(g.describe_index(&name).await.unwrap().entries, 2);
        g.delete_node(b).await?;
        assert_eq!(g.describe_index(&name).await.unwrap().entries, 1);

        // B-tree: también cuenta nodos, no claves.
        let bt = g.create_index("Revista", "isbn", IndexType::BTree).await?;
        g.add_node(Node::new("Revista").with_property("isbn", "z")).await?;
        assert_eq!(g.describe_index(&bt).await.unwrap().entries, 2);
        g.close().await?;
    }
    let g = Graph::open(&path).await?;
    let info = g.describe_index("Libro_isbn").await.expect("index after reopen");
    assert_eq!(info.entries, 1);
    assert_eq!(info.metadata.created_at, created_at, "created_at is stable across reopens");
    Ok(())
}

#[tokio::test]
async fn an_existing_index_becomes_unique_in_place() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    {
        let g = Graph::open(&path).await?;
        for isbn in ["a", "b", "c"] {
            g.add_node(libro(isbn)).await?;
        }
        let plain = g.create_index("Libro", "isbn", IndexType::Hash).await?;
        let created_at = g.describe_index(&plain).await.unwrap().metadata.created_at;

        let name = g.create_unique_index("Libro", "isbn", IndexType::Hash).await?;
        assert_eq!(name, plain, "same index, not a new one");
        let info = g.describe_index(&name).await.unwrap();
        assert!(info.metadata.unique);
        assert_eq!(info.entries, 3);
        assert_eq!(info.metadata.created_at, created_at);
        assert_eq!(g.list_indexes().await.len(), 1);

        assert!(matches!(g.add_node(libro("a")).await, Err(NopalError::UniqueViolation(_))));
        g.add_node(libro("d")).await?;

        // Ya único: se dice, no se crea otro.
        let again = g.create_unique_index("Libro", "isbn", IndexType::Hash).await;
        assert!(matches!(again, Err(NopalError::IndexError(ref m)) if m.contains("already unique")), "{again:?}");
        g.close().await?;
    }
    let g = Graph::open(&path).await?;
    let info = g.describe_index("Libro_isbn").await.expect("index after reopen");
    assert!(info.metadata.unique, "the flag survives reopening");
    assert_eq!(info.entries, 4);
    assert!(matches!(g.add_node(libro("b")).await, Err(NopalError::UniqueViolation(_))));
    Ok(())
}

#[tokio::test]
async fn with_duplicates_the_index_stays_as_it_was() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    {
        let g = Graph::open(&path).await?;
        for isbn in ["a", "b", "b"] {
            g.add_node(libro(isbn)).await?;
        }
        g.add_node(Node::new("Libro").with_property("isbn", PropertyValue::Null)).await?;
        g.add_node(Node::new("Libro").with_property("isbn", PropertyValue::Null)).await?;
        let name = g.create_index("Libro", "isbn", IndexType::BTree).await?;

        let r = g.create_unique_index("Libro", "isbn", IndexType::BTree).await;
        match r {
            Err(NopalError::UniqueViolation(m)) => assert!(m.contains("\"b\"") || m.contains("String(\"b\")"), "{m}"),
            other => panic!("expected UniqueViolation, got {other:?}"),
        }
        let info = g.describe_index(&name).await.expect("still there");
        assert!(!info.metadata.unique);
        assert_eq!(info.entries, 5);
        g.add_node(libro("b")).await?; // sigue sin restricción
        g.close().await?;
    }
    let g = Graph::open(&path).await?;
    let info = g.describe_index("Libro_isbn").await.expect("index after reopen");
    assert!(!info.metadata.unique);
    assert_eq!(info.entries, 6);
    Ok(())
}

#[tokio::test]
async fn a_different_type_is_a_different_index() -> Result<()> {
    // Un hash existente no se convierte en btree único: el índice es
    // (etiqueta, propiedad, tipo), y el btree único se crea aparte.
    let g = Graph::in_memory().await?;
    g.add_node(libro("a")).await?;
    let hash = g.create_index("Libro", "isbn", IndexType::Hash).await?;
    let bt = g.create_unique_index("Libro", "isbn", IndexType::BTree).await?;
    assert_ne!(hash, bt);
    assert!(!g.describe_index(&hash).await.unwrap().metadata.unique);
    assert!(g.describe_index(&bt).await.unwrap().metadata.unique);
    Ok(())
}

#[tokio::test]
async fn nql_create_unique_index_promotes_an_existing_one() -> Result<()> {
    let g = Graph::in_memory().await?;
    g.add_node(libro("a")).await?;
    g.add_node(libro("b")).await?;
    g.execute_statement("create index on Libro(isbn)").await?;
    g.execute_statement("create unique index on Libro(isbn)").await?;
    let indexes = g.list_indexes().await;
    assert_eq!(indexes.len(), 1);
    let info = g.describe_index(&indexes[0].name).await.unwrap();
    assert!(info.metadata.unique);
    assert_eq!(info.entries, 2);
    Ok(())
}

// ── Caída durante la promoción ───────────────────────────────────────────
//
// Patrón self-exec (como `crash_commit_test.rs`): el padre relanza este
// binario filtrando el hijo, espera a que el hijo anote k promociones (k
// cambia por ronda, 0 incluido) y lo mata con SIGKILL. El kill sigue al
// progreso, no a un reloj, así que un runner lento no lo adelanta ni lo
// retrasa. Solo unix (SIGKILL).

#[cfg(unix)]
mod crash {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use nopaldb::index::IndexType;
    use nopaldb::{Graph, Node, Result};

    const ENV_DB_DIR: &str = "NOPAL_PROMOTE_CRASH_DIR";
    /// Propiedades indexadas: el hijo las promueve una tras otra.
    const PROPS: usize = 12;
    const NODES: usize = 40;
    const DONE_FILE: &str = "promoted.log";
    /// El hijo escribe este archivo al abrir la base, antes de promover.
    const READY_FILE: &str = "ready";

    fn prop(i: usize) -> String {
        format!("p{i}")
    }

    fn acked(dir: &std::path::Path) -> Vec<usize> {
        std::fs::read_to_string(dir.join(DONE_FILE))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.parse().ok())
            .collect()
    }

    /// Hijo: promueve cada índice y anota la promoción después de que
    /// vuelve. Solo corre relanzado por el padre.
    #[tokio::test]
    #[ignore = "solo corre como proceso hijo del test de caída"]
    async fn promote_crash_child() {
        let Some(dir) = std::env::var_os(ENV_DB_DIR) else { return };
        let dir = std::path::PathBuf::from(dir);
        let g = Graph::open(dir.join("db")).await.expect("open");
        std::fs::write(dir.join(READY_FILE), b"").expect("ready");
        let mut log =
            std::fs::OpenOptions::new().create(true).append(true).open(dir.join(DONE_FILE)).expect("log");
        for i in 0..PROPS {
            g.create_unique_index("Libro", &prop(i), IndexType::Hash).await.expect("promote");
            use std::io::Write;
            writeln!(log, "{i}").expect("log");
        }
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_crash_while_promoting_never_leaves_the_index_missing() -> Result<()> {
        let exe = std::env::current_exe().expect("current_exe");
        let rounds = 8;
        for round in 0..rounds {
            let dir = tempfile::tempdir().unwrap();
            {
                let g = Graph::open(dir.path().join("db")).await?;
                for n in 0..NODES {
                    let mut node = Node::new("Libro");
                    for i in 0..PROPS {
                        node = node.with_property(&prop(i), format!("v{i}-{n}"));
                    }
                    g.add_node(node).await?;
                }
                for i in 0..PROPS {
                    g.create_index("Libro", &prop(i), IndexType::Hash).await?;
                }
                g.close().await?;
            }

            let mut child = Command::new(&exe)
                .args(["crash::promote_crash_child", "--ignored", "--exact", "--nocapture"])
                .env(ENV_DB_DIR, dir.path())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn child");

            // Matar tras k promociones anotadas; con k = 0, en cuanto abre.
            let k = (round * 5) % PROPS;
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let ready = dir.path().join(READY_FILE).exists();
                if ready && acked(dir.path()).len() >= k {
                    break;
                }
                if let Ok(Some(status)) = child.try_wait() {
                    panic!("round {round}: child exited early ({status})");
                }
                assert!(Instant::now() < deadline, "round {round}: child made no progress");
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            child.kill().expect("SIGKILL child");
            let _ = child.wait();

            let acked = acked(dir.path());
            let g = Graph::open(dir.path().join("db")).await?;
            let mut unique = 0;
            for i in 0..PROPS {
                let name = format!("Libro_{}", prop(i));
                let info =
                    g.describe_index(&name).await.unwrap_or_else(|| panic!("round {round}: {name} is missing"));
                assert_eq!(info.entries, NODES, "round {round}: {name} lost entries");
                if acked.contains(&i) {
                    assert!(info.metadata.unique, "round {round}: {name} was promoted before the kill");
                }
                unique += usize::from(info.metadata.unique);
            }
            eprintln!("round {round}: kill after {k}, {} acked, {unique} unique", acked.len());
            g.close().await?;
        }
        Ok(())
    }
}
