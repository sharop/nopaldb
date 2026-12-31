// src/graph/mod.rs

pub mod view;
pub mod upsert;
pub(crate) mod unique;
pub mod stats;
pub mod neighborhood;
pub mod path;
pub mod step;
pub mod probe;
pub mod edge_filter;
pub mod reserved_keys;
pub mod communities;
// Bajo `embeddings-index` y no solo `hybrid`: la ruta vectorial con filtro
// de etiqueta (`knn_in_filter`) la usa también `similar_to` (#174b). Lo que
// necesita full-text sigue con su propio `cfg(feature = "hybrid")`.
#[cfg(feature = "embeddings-index")]
pub mod hybrid;
#[cfg(feature = "hybrid")]
pub mod anchors;
pub mod candidate_set;
pub(crate) mod universe;
pub(crate) mod applier;
pub use view::{GraphView, Subgraph};
pub use upsert::{LinkSpec, UpsertOutcome, UpsertRequest, UPSERT_TX_ROWS};
pub use neighborhood::{ExpandOptions, Neighborhood, Rank};
pub use path::{GraphPath, PathOptions};
pub use step::{SourceOutcome, StepEdge, StepQuery, StepReport};
pub use probe::{ProbeQuery, ProbeReport, ProbeSource, RelationSummary};
pub use edge_filter::EdgeFilter;
pub use stats::{
    GcAutoSummary, GcRun, GcSection, GraphSection, IndexSection, OpenPhasesMs, Progress,
    ProgressCallback, RecoverySection, StatsReport, StorageSection, WalSection,
};
pub use candidate_set::{CandidateIds, CandidateSet};
#[cfg(feature = "hybrid")]
pub use hybrid::{
    BranchReport, CandidateSetReport, CandidateSource, ExplainedHit, HybridExplain, HybridFilter, HybridHit,
    HybridQuery, LabelCheckReport, TextPath, VectorPath, VectorSearchReport, VectorStop,
};
#[cfg(feature = "hybrid")]
pub use anchors::{Anchor, AnchorCutoff, AnchorQuery, AnchorReport, DiscardReason};

use std::collections::{HashMap, BinaryHeap, VecDeque, HashSet};
use std::cmp::Ordering;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use tokio::sync::{Mutex, RwLock, watch};
use tokio::task::JoinHandle;
use tokio::time::{Duration, MissedTickBehavior};
use std::time::Instant;
use crate::storage::Storage;
use crate::transaction::{Transaction, TransactionId, Timestamp};
use crate::error::{NopalError, Result};
use crate::traversal::{TraversalConfig, TraversalResult};
use crate::types::{Node, Edge, NodeId, EdgeId, PropertyValue};
use crate::mvcc::VersionedNode;
use crate::schema::{SchemaManager, SchemaInfo};
use crate::index::{IndexManager, IndexType, IndexQuery};
use crate::planner::{QueryPlanner, GraphStats};

#[cfg(feature = "full-isolation")]
use crate::lock_manager::LockManager;


use crate::wal::{WalManager, WalRecord};
// NQL parse is used inline via crate::query::nql::parse in execute_statement/execute_nql


/// Cota de aristas por chunk en la purga de `apply_delete_node`: cada arista
/// son 3 mutaciones (registro `edges` + clave O/I propia + espejo del otro
/// extremo), así que ≈10_000 mutaciones por `apply_multi` — transacciones
/// acotadas y memoria acotada para supernodos (F5 invariante 4).
const DELETE_NODE_CHUNK_EDGES: usize = 3_333;

/// Dirección de traversal en el grafo
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Aristas salientes (outgoing): A -> B
    Outgoing,
    /// Aristas entrantes (incoming): A <- B
    Incoming,
    /// Ambas direcciones
    Both,
}


/// Graph es la API principal de NopalDB
#[derive(Clone)]
pub struct Graph {
    storage: Arc<Storage>,
    adjacency_out: Arc<RwLock<HashMap<NodeId, Vec<EdgeId>>>>,
    adjacency_in: Arc<RwLock<HashMap<NodeId, Vec<EdgeId>>>>,
    next_tx_id: Arc<AtomicU64>,
    next_timestamp: Arc<AtomicU64>,
    /// Timestamp lógico de la última escritura APLICADA (commit o escritura
    /// directa registrada en el WAL). Ver [`Graph::last_commit_timestamp`].
    last_commit_ts: Arc<AtomicU64>,
    /// Reloj de pared (ms Unix) de la última marca de reloj registrada (ver
    /// `storage::clock_marks`). Solo en memoria: acota la frecuencia.
    last_clock_mark_ms: Arc<AtomicU64>,

    #[cfg(feature = "full-isolation")]
    last_modified: Arc<RwLock<HashMap<NodeId, u64>>>, // Mapa de última modificación por nodo

    #[cfg(feature = "full-isolation")]
    lock_manager: Arc<LockManager>,

    schema_manager: Arc<SchemaManager>,
    /// `true` mientras el snapshot del esquema en el keyspace de metadatos
    /// describe el esquema actual (se pone en cada checkpoint). La primera
    /// escritura posterior lo borra ANTES del dato y lo baja; así un `open`
    /// que lo encuentra sabe que nada cambió desde el último checkpoint.
    schema_snapshot_valid: Arc<AtomicBool>,

    wal: Arc<WalManager>,
    /// Cómo llegan al disco los registros WAL de las escrituras directas.
    direct_write_durability: crate::storage::DirectWriteDurability,
    /// Umbral del checkpoint automático del WAL (`0` = solo manual). Ver
    /// `StorageOptions::wal_checkpoint_bytes`.
    wal_checkpoint_bytes: u64,
    /// `true` mientras `replay_wal` reproduce el log al abrir: las
    /// escrituras que genera ya están en el WAL y el applier no las vuelve
    /// a registrar (si no, cada reapertura tras un crash duplicaría el
    /// sufijo reproducido).
    replaying: Arc<AtomicBool>,

    index_manager: Arc<IndexManager>,

    auto_gc_task: Arc<Mutex<Option<JoinHandle<()>>>>,
    /// Sello de solo-lectura. `None` en una apertura normal de escritura.
    read_only_seal: Option<crate::storage::kv::WriteSeal>,
    /// Directorio de la base (`None` en memoria). Lo usan los caches que
    /// persisten a disco fuera del motor KV, hoy solo el índice HNSW.
    #[cfg(feature = "embeddings-index")]
    data_dir: Option<std::path::PathBuf>,
    auto_gc_stop_tx: Arc<Mutex<Option<watch::Sender<bool>>>>,
    auto_gc_config: Arc<RwLock<Option<AutoGcConfig>>>,
    /// Lo que `open`, `checkpoint` y `gc` anotan para `stats()`, y el
    /// callback de progreso (#158). Compartido por todos los clones.
    ops: Arc<stats::OpsState>,

    /// Mutex de serialización para la fase de commit de transacciones.
    /// Previene condiciones de carrera en índices de adyacencia y lost updates MVCC.
    /// Write-gate del single-writer apply: serializa TODA aplicación física
    /// de escrituras (directas y de commit) para eliminar races RMW en
    /// adyacencia, índice de propiedades y versiones. Ver `graph/applier.rs`.
    write_gate: Arc<tokio::sync::Mutex<()>>,
    /// Canal hacia la task del applier (group commit + orden FIFO de applies).
    applier_tx: tokio::sync::mpsc::Sender<applier::ApplierMsg>,

    /// Mapa de transacciones activas: tx_id → timestamp de inicio.
    /// Usado por el GC para calcular el horizonte seguro de purga.
    /// Usa std::sync::Mutex para ser usable desde contextos sync (rollback).
    active_tx_timestamps: Arc<std::sync::Mutex<std::collections::HashMap<TransactionId, Timestamp>>>,

    /// Version monotónica de topología (nodos/aristas) para invalidar cachés analíticas.
    topology_version: Arc<AtomicU64>,
    /// Caché exacta de community detection (Louvain), política tamaño 1.
    #[cfg(feature = "algorithms")]
    community_partition_cache_exact: Arc<RwLock<Option<CommunityPartitionCache>>>,

    /// Caché exacta de community detection (Leiden), independiente de Louvain.
    /// Se invalida con el mismo mecanismo de topology_version pero se almacena
    /// separado porque ambos algoritmos producen asignaciones distintas.
    #[cfg(feature = "algorithms")]
    leiden_partition_cache: Arc<RwLock<Option<CommunityPartitionCache>>>,

    /// Caché en memoria de índices HNSW por modelo (evita reconstruir desde
    /// storage en cada query). Cada índice va bajo su propio `std::sync::RwLock`
    /// porque desde 0.5.19 los embeddings nuevos se INSERTAN en él en vez de
    /// tirarlo (#113); las búsquedas toman el read-lock, síncrono y sin
    /// `await` dentro.
    #[cfg(feature = "embeddings-index")]
    embedding_indices: Arc<RwLock<HashMap<String, SharedHnswIndex>>>,
}

/// Un índice HNSW compartido y mutable: `Arc<std::sync::RwLock<HnswIndex>>`.
/// Leer: `index.read().unwrap().search_knn(..)`; el `Graph` es quien escribe.
#[cfg(feature = "embeddings-index")]
pub type SharedHnswIndex = Arc<std::sync::RwLock<crate::embeddings::HnswIndex>>;

/// Estado del índice HNSW de un modelo, para introspección
/// (`Graph::embedding_index_stats` con `embeddings-index`, y la sección
/// `hnsw` de [`Graph::stats`] en cualquier build: por eso el tipo no lleva
/// `cfg`, solo quien lo rellena).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingIndexStats {
    pub model: String,
    /// Puntos vivos.
    pub size: usize,
    /// Puntos retirados que siguen en el grafo hasta el próximo rebuild.
    pub tombstones: usize,
    pub dimension: usize,
    /// `true` si la próxima búsqueda va a reconstruir (demasiados tombstones).
    pub needs_rebuild: bool,
    /// `true` si el estado actual del índice está escrito en disco
    /// (`<data_dir>/hnsw/`), es decir, si reabrir la base lo cargaría en vez
    /// de reconstruirlo. `false` en memoria, bajo el umbral de persistencia
    /// o con cambios desde el último dump (se escribe en `close`).
    pub persisted: bool,
    /// Milisegundos que tardó cargar el índice desde disco al construirlo;
    /// `None` si se reconstruyó desde los embeddings de storage.
    pub loaded_from_disk_ms: Option<u64>,
}

/// Estado de un nodo en el algoritmo de shortest path
#[derive(Copy, Clone, Eq, PartialEq)]
struct PathState {
    node_id: NodeId,
    cost: usize,
}

impl PartialOrd for PathState {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for PathState {
    fn cmp(&self, other: &Self) -> Ordering {
        other.cost.cmp(&self.cost) // Invertido para min-heap
    }
}

/// Snapshot del grafo en un timestamp específico (inmutable)
#[derive(Clone)]
pub struct GraphSnapshot {
    graph: Graph,
    timestamp: u64,
}

/// Configuración de GC automático (scheduler en background).
#[derive(Debug, Clone)]
pub struct AutoGcConfig {
    /// Intervalo entre ciclos de GC en segundos.
    pub interval_secs: u64,
    /// Configuración aplicada en cada ciclo.
    pub gc_config: crate::mvcc::GCConfig,
}

/// Estado del scheduler de GC automático.
#[derive(Debug, Clone)]
pub struct AutoGcStatus {
    pub running: bool,
    pub config: Option<AutoGcConfig>,
}

#[cfg(feature = "algorithms")]
#[derive(Debug, Clone)]
struct CommunityPartitionCache {
    topology_version: u64,
    /// Configuración del cálculo (`LeidenConfig::cache_key`, #190). Vacía
    /// para Louvain, que no tiene opciones.
    options_key: String,
    assignments: HashMap<NodeId, usize>,
}

impl GraphSnapshot {
    /// Obtiene un nodo del snapshot. Misma semántica (y errores) que
    /// [`Graph::get_node_at`]: sin fallback al estado actual.
    pub async fn get_node(&self, id: NodeId) -> Result<Node> {
        self.graph.get_node_at(id, self.timestamp).await
    }

    /// Obtiene múltiples nodos del snapshot. Omite los que no existían en
    /// el timestamp (`NodeNotFound`); cualquier otro error se propaga, en
    /// particular `HistoryUnavailable`: omitir en silencio un nodo cuya
    /// historia no se conoce daría un resultado incompleto que parece
    /// completo.
    pub async fn get_nodes(&self, ids: &[NodeId]) -> Result<Vec<Node>> {
        let mut nodes = Vec::new();

        for &id in ids {
            match self.get_node(id).await {
                Ok(node) => nodes.push(node),
                Err(NopalError::NodeNotFound(_)) => continue,
                Err(e) => return Err(e),
            }
        }

        Ok(nodes)
    }

    /// Timestamp del snapshot
    pub fn timestamp(&self) -> u64 {
        self.timestamp
    }
}

impl Graph {
    /// Expone el storage nativo para operaciones bulk
    pub fn storage(&self) -> Arc<Storage> {
        Arc::clone(&self.storage)
    }

    /// Crea un nuevo grafo con storage persistente (carga índices automáticamente).
    ///
    /// # Un escritor por directorio
    ///
    /// Abrir toma un lock exclusivo sobre el directorio, y ese lock vive
    /// **hasta que el `Graph` se suelta (drop)**, no hasta `close()`: `close`
    /// solo vacía índices, WAL y storage. Para reabrir la misma ruta en el
    /// mismo proceso, deja que el valor anterior salga de scope o llama
    /// `drop(graph)` antes; si no, la apertura falla de inmediato diciendo
    /// exactamente eso. Una base abierta por **otro** proceso también falla
    /// (tras un reintento breve), con su propio mensaje.
    pub async fn open(path: impl AsRef<std::path::Path>) -> Result<Self> {
        Self::open_with_options(path, crate::storage::StorageOptions::default()).await
    }

    /// Crea un nuevo grafo con storage persistente y perfil de tuning.
    pub async fn open_with_profile(
        path: impl AsRef<std::path::Path>,
        profile: crate::storage::StorageProfile,
    ) -> Result<Self> {
        let options = crate::storage::StorageOptions { profile, ..Default::default() };
        Self::open_with_options(path, options).await
    }

    /// Abre la base SIN permitir escrituras desde este handle.
    ///
    /// # Qué garantiza, y qué NO
    ///
    /// Garantiza que **este proceso no puede modificar los datos**: toda
    /// mutación falla con un error tipado en vez de escribir. Sirve para un
    /// explorador, un servidor de consultas o cualquier cosa que no deba
    /// tocar la base por accidente.
    ///
    /// **No permite abrir una base que otro proceso tiene abierta.** NopalDB
    /// es de un solo escritor por directorio y esto lo sigue siendo: toma el
    /// mismo lock exclusivo. No es un modo de acceso concurrente, y ningún
    /// motor embebido de los que soporta puede darlo hoy — sled no tiene
    /// modo de solo lectura, y el de redb tampoco convive con un escritor
    /// abierto. Para leer sin tocar la base viva, hacer un backup en frío
    /// (`Storage::copy_database`) y abrir la copia.
    ///
    /// La apertura sí escribe: se aplican migraciones pendientes y se
    /// reproduce el WAL, porque una base a medio recuperar no es legible de
    /// forma coherente. El sello se cierra en cuanto eso termina.
    pub async fn open_read_only(path: impl AsRef<std::path::Path>) -> Result<Self> {
        Self::open_read_only_with_options(path, crate::storage::StorageOptions::default()).await
    }

    /// [`Graph::open_read_only`] con opciones de storage explícitas.
    pub async fn open_read_only_with_options(
        path: impl AsRef<std::path::Path>,
        options: crate::storage::StorageOptions,
    ) -> Result<Self> {
        Self::open_read_only_with_progress(path, options, None).await
    }

    /// [`Graph::open_read_only_with_options`] informando del progreso del
    /// replay y las reconstrucciones del arranque (ver [`Graph::open_with_progress`]).
    pub async fn open_read_only_with_progress(
        path: impl AsRef<std::path::Path>,
        options: crate::storage::StorageOptions,
        progress: Option<ProgressCallback>,
    ) -> Result<Self> {
        let started = Instant::now();
        let (storage, seal) =
            Storage::new_sealable(path.as_ref(), options).await?;
        let mut graph = Self::init_from_storage(path.as_ref(), storage, options, started, progress).await?;
        // Sellar DESPUÉS del init: migraciones y replay del WAL ya corrieron.
        seal.close();
        graph.read_only_seal = Some(seal);
        Ok(graph)
    }

    /// `true` si este handle se abrió en modo solo-lectura.
    pub fn is_read_only(&self) -> bool {
        self.read_only_seal.as_ref().is_some_and(|s| s.is_sealed())
    }

    /// Rechaza una operación de escritura en modo solo-lectura.
    ///
    /// Hace falta explícitamente en las operaciones que NO pasan ni por el
    /// applier ni por la capa KV: los índices de usuario escriben su
    /// metadata y sus directorios de tantivy directo al filesystem, así que
    /// ninguno de los dos sellos los ve.
    fn deny_if_read_only(&self, que: &str) -> Result<()> {
        if self.is_read_only() {
            return Err(crate::error::StorageError::new(
                crate::error::StorageErrorKind::Unsupported,
                format!(
                    "esta base se abrió en modo solo-lectura; `{que}` no está \
                     permitido. Abrirla con `Graph::open` para escribir."
                ),
            )
            .into());
        }
        Ok(())
    }

    /// Crea un nuevo grafo con storage persistente y opciones completas.
    pub async fn open_with_options(
        path: impl AsRef<std::path::Path>,
        options: crate::storage::StorageOptions,
    ) -> Result<Self> {
        Self::open_with_progress(path, options, None).await
    }

    /// [`Graph::open_with_options`] con un callback de progreso que recibe
    /// las fases largas del arranque (`wal_replay`, `adjacency_rebuild`,
    /// `index_load`) mientras corren, y queda registrado en el grafo para
    /// las operaciones posteriores, igual que [`Graph::set_progress_callback`].
    ///
    /// El callback se llama desde el hilo que hace el trabajo, cada ~1000
    /// ítems o ~250 ms; debe ser barato y no bloquear. Sin callback (`None`)
    /// no cuesta nada: es [`Graph::open_with_options`].
    pub async fn open_with_progress(
        path: impl AsRef<std::path::Path>,
        options: crate::storage::StorageOptions,
        progress: Option<ProgressCallback>,
    ) -> Result<Self> {
        let started = Instant::now();
        let path_ref = path.as_ref();
        let storage = Storage::new_with_options(path_ref, options).await?;
        Self::init_from_storage(path_ref, storage, options, started, progress).await
    }

    /// Inicialización común del open: migraciones, WAL, índices, adyacencia
    /// y relojes. Compartida por la apertura normal y la de solo-lectura —
    /// ambas necesitan exactamente el mismo trabajo, y duplicarlo dejaría que
    /// una de las dos se quedara atrás.
    ///
    /// `started` es el instante en que empezó el `open` (antes de abrir el
    /// motor), para que la sección `recovery` de [`Graph::stats`] cuente el
    /// arranque completo y no solo esta función.
    async fn init_from_storage(
        path_ref: &std::path::Path,
        storage: Storage,
        options: crate::storage::StorageOptions,
        started: Instant,
        progress: Option<ProgressCallback>,
    ) -> Result<Self> {
        let _ = &options;
        let ms = |d: std::time::Duration| d.as_millis() as u64;
        let mut open_ms = OpenPhasesMs::default();

        // F5.5: migración automática del layout v1→v2. Corre ANTES que
        // cualquier otro lector del open — índices secundarios, adyacencia,
        // relojes lógicos y, sobre todo, el replay del WAL. El plan original
        // la colocaba post-replay (molde de la sub-migración prop-idx), pero
        // eso no se sostiene contra el código real: el redo del WAL decide su
        // idempotencia LEYENDO el estado actual (`replay_node_upsert` compara
        // contra la versión current en `history`; `edge_exists` contra
        // `edges`) y `close()` no trunca el WAL — una base v1 recién
        // actualizada trae registros commiteados casi siempre. Replay sobre
        // keyspaces v2 vacíos re-crearía cadenas MVCC truncadas al sufijo del
        // WAL (versiones renumeradas desde 1) que la copia posterior no puede
        // reconciliar. Migrar primero reproduce el mundo v1→v1: el replay
        // aplica el WAL sobre el estado completo ya migrado y se salta lo ya
        // aplicado. La verificación por identidad también lo exige: compara
        // legacy vs copia byte a byte, sin escrituras de terceros en medio.
        // La sub-migración del índice de propiedades (más abajo) queda
        // igualmente servida: su sentinel legacy `meta:prop_idx_format` ya
        // está reconciliado en `catalog` cuando ella lo lee.
        storage.migrate_layout_if_needed().await?;
        open_ms.storage = ms(started.elapsed());

        //Crear WAL
        let wal_path = path_ref.join("nopal.wal");
        let wal = WalManager::new(wal_path).await?;

        //Crear IndexManager
        let index_path = path_ref.join("indexes");
        let index_manager = IndexManager::new(Some(index_path.to_string_lossy().to_string()));

        // Cargar y reconstruir índices desde disco
        log::info!("Loading and rebuilding indices...");
        let phase = Instant::now();
        let reporter = stats::ProgressReporter::new(progress.clone(), "index_load", None);
        index_manager.load_indices(&storage).await?;
        reporter.finish(index_manager.list_indexes().await.len() as u64);
        open_ms.indexes = ms(phase.elapsed());

        //RECOVERY: Anlizar WAL y recuperar estado
        let phase = Instant::now();
        let recovery_info = wal.recover().await?;
        let mut wal_replay_ms = ms(phase.elapsed());

        if !recovery_info.uncommitted_txs.is_empty() {
            log::warn!(
                "Found {} uncommitted transactions, will be rolled back",
                recovery_info.uncommitted_txs.len()
            );
        }


        // Adyacencia v2 (F5.3): reconstruir la RAM desde el keyspace
        // `adjacency` (dos claves de 53 bytes por arista, solo se leen las
        // claves). Vacío puede ser base recién creada O adyacencia perdida:
        // rebuild desde edges (fuente de verdad) — en una base sin aristas
        // es un no-op.
        let phase = Instant::now();
        let (adjacency_out, adjacency_in) = storage.load_all_adjacency_v2().await?;

        let mut adjacency_rebuilt = false;
        let (adjacency_out, adjacency_in) = if adjacency_out.is_empty() && adjacency_in.is_empty() {
            log::info!("No adjacency entries found, rebuilding from edges...");
            let reporter = stats::ProgressReporter::new(progress.clone(), "adjacency_rebuild", None);
            let (out, inn) = storage.rebuild_indices().await?;
            reporter.finish(out.values().map(|v| v.len() as u64).sum());
            adjacency_rebuilt = !out.is_empty();
            (out, inn)
        } else {
            log::info!("Loaded adjacency for {} outgoing and {} incoming nodes",
                      adjacency_out.len(), adjacency_in.len());
            (adjacency_out, adjacency_in)
        };
        let mut adjacency_ms = ms(phase.elapsed());

        // Restaurar relojes lógicos persistidos. Sin esto, los timestamps se
        // reinician en 1 en cada open y los `valid_from/valid_to` nuevos
        // colisionan con versiones ya guardadas (time-travel corrupto).
        let next_timestamp_init = {
            let persisted = storage
                .get_meta_u64(crate::storage::META_NEXT_TIMESTAMP)
                .await?;
            let base = match persisted {
                Some(v) => v,
                // Migración: bases creadas antes de que los relojes se
                // persistieran — derivar del máximo timestamp ya escrito.
                None => storage.max_persisted_timestamp().await?.saturating_add(1),
            };
            base.max(recovery_info.max_timestamp.saturating_add(1)).max(1)
        };
        let next_tx_id_init = storage
            .get_meta_u64(crate::storage::META_NEXT_TX_ID)
            .await?
            .unwrap_or(1)
            .max(recovery_info.max_tx_id.saturating_add(1))
            .max(1);
        log::info!(
            "Logical clocks restored: next_timestamp={}, next_tx_id={}",
            next_timestamp_init,
            next_tx_id_init
        );

        // Esquema derivado (#164): cargar el snapshot persistido en el último
        // checkpoint. Si el WAL trae commits sin aplicar (crash recovery) el
        // snapshot describe un estado anterior: se borra y se reconstruye
        // perezosamente. Sin snapshot: base recién creada ⇒ esquema vacío y
        // válido; base anterior a 0.6.7 ⇒ una reconstrucción perezosa (y
        // `close` la persiste). Ilegible ⇒ como si no existiera.
        let crash_recovery = recovery_info.total_records > 0 && !recovery_info.committed_txs.is_empty();
        let (schema_manager, schema_from_snapshot) = if crash_recovery {
            storage.delete_meta(crate::storage::META_SCHEMA_SNAPSHOT).await?;
            (SchemaManager::new(), false)
        } else {
            match storage.get_meta_bytes(crate::storage::META_SCHEMA_SNAPSHOT).await? {
                Some(bytes) => match crate::schema::SchemaSnapshot::decode(&bytes) {
                    Ok(info) => (SchemaManager::from_persisted(info), true),
                    Err(e) => {
                        log::warn!("schema snapshot unreadable ({e}); the schema will be rebuilt on first read");
                        storage.delete_meta(crate::storage::META_SCHEMA_SNAPSHOT).await?;
                        (SchemaManager::new(), false)
                    }
                },
                None if storage.is_empty().await? => (SchemaManager::from_persisted(SchemaInfo::default()), false),
                None => (SchemaManager::new(), false),
            }
        };

        let graph = Self {
            storage: Arc::new(storage),
            adjacency_out: Arc::new(RwLock::new(adjacency_out)),
            adjacency_in: Arc::new(RwLock::new(adjacency_in)),
            next_tx_id: Arc::new(AtomicU64::new(next_tx_id_init)),
            next_timestamp: Arc::new(AtomicU64::new(next_timestamp_init)),
            // Al abrir no hay nada en vuelo: todo lo anterior al reloj
            // restaurado está aplicado (o descartado por el redo).
            last_commit_ts: Arc::new(AtomicU64::new(next_timestamp_init.saturating_sub(1))),
            last_clock_mark_ms: Arc::new(AtomicU64::new(0)),

            #[cfg(feature = "full-isolation")]
            last_modified: Arc::new(RwLock::new(HashMap::new())),

            #[cfg(feature = "full-isolation")]
            lock_manager: Arc::new(LockManager::new()),

            schema_manager: Arc::new(schema_manager),
            schema_snapshot_valid: Arc::new(AtomicBool::new(schema_from_snapshot)),

            wal: Arc::new(wal),
            direct_write_durability: options.direct_write_durability,
            wal_checkpoint_bytes: options.wal_checkpoint_bytes,
            replaying: Arc::new(AtomicBool::new(false)),

            index_manager: Arc::new(index_manager),

            auto_gc_task: Arc::new(Mutex::new(None)),
            read_only_seal: None,
            #[cfg(feature = "embeddings-index")]
            data_dir: Some(path_ref.to_path_buf()),
            auto_gc_stop_tx: Arc::new(Mutex::new(None)),
            auto_gc_config: Arc::new(RwLock::new(None)),
            ops: Arc::new(stats::OpsState {
                data_dir: Some(path_ref.to_path_buf()),
                progress: std::sync::RwLock::new(progress),
                ..Default::default()
            }),
            write_gate: Arc::new(tokio::sync::Mutex::new(())),
            applier_tx: applier::spawn_applier(),

            active_tx_timestamps: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            topology_version: Arc::new(AtomicU64::new(1)),
            #[cfg(feature = "algorithms")]
            community_partition_cache_exact: Arc::new(RwLock::new(None)),
            #[cfg(feature = "algorithms")]
            leiden_partition_cache: Arc::new(RwLock::new(None)),
            #[cfg(feature = "embeddings-index")]
            embedding_indices: Arc::new(RwLock::new(HashMap::new())),
        };

        // Sincronizador del WAL: con `ProcessCrash` los registros de las
        // escrituras directas se escriben sin fsync; este task los hace
        // durables cada `flush_every_ms` (y `close()` al cerrar).
        if options.direct_write_durability == crate::storage::DirectWriteDurability::ProcessCrash {
            let period = options.profile.tuning().flush_every_ms.unwrap_or(1000);
            crate::wal::spawn_syncer(
                Arc::downgrade(&graph.wal),
                std::time::Duration::from_millis(period),
            );
        }

        let mut operations_replayed = 0;
        if recovery_info.total_records>0 {
            log::info!("Replaying committed operations from WAL...");
            let phase = Instant::now();
            operations_replayed = graph.replay_wal().await?;
            wal_replay_ms += ms(phase.elapsed());

            // Tras un replay con transacciones commiteadas, la adyacencia
            // persistida puede haber quedado stale por un crash a mitad de
            // commit. Reconstruirla desde las aristas (fuente de verdad) en
            // lugar de confiar en los snapshots guardados.
            if crash_recovery {
                log::info!("Crash recovery detected: rebuilding adjacency from edges...");
                let phase = Instant::now();
                graph.rebuild_adjacency_from_edges().await?;
                adjacency_ms += ms(phase.elapsed());
                adjacency_rebuilt = true;
            }
        }
        // After the redo: the indexes now hold every committed write.
        graph.audit_unique_indexes().await;

        // Invariante del snapshot: cargado ⇒ sin crash recovery ⇒ nada que
        // reproducir. Si no se cumple, mejor una reconstrucción de más.
        if schema_from_snapshot && operations_replayed > 0 {
            debug_assert!(false, "schema snapshot loaded but {operations_replayed} operations were replayed");
            log::warn!("schema snapshot loaded but the WAL replayed {operations_replayed} operations; rebuilding");
            graph.schema_manager.mark_dirty();
        }

        // Migración del índice de propiedades a formato v2 (claves tipadas).
        // Después del WAL replay a propósito — ver el doc de la fn.
        graph.migrate_property_index_if_needed().await?;
        // Índice de etiquetas (#207): también después del replay, que lo
        // mantiene al reaplicar.
        graph.migrate_label_index_if_needed().await?;
        // Adopción de historia (0.10.1): DESPUÉS del replay a propósito —
        // el redo reconstruye con sus timestamps reales lo que el WAL tenga;
        // adoptar antes pondría F en su lugar y la guarda del redo saltaría
        // esas escrituras.
        graph.adopt_history_if_needed().await?;

        // Rebuild TaxonomyIndex from Class nodes + subClassOf edges (if any).
        // Needed when a DB was populated via import_turtle in a previous session.
        #[cfg(feature = "reasoner")]
        {
            if let Err(e) = graph.rebuild_taxonomy_from_graph().await {
                log::warn!("Taxonomy rebuild skipped: {}", e);
            }
        }

        if cfg!(debug_assertions) {
            log::info!("🌵 NopalDB v{} - ¡Dale que es mole de olla!", env!("CARGO_PKG_VERSION"));
        }

        if std::env::var("NOPALDB_FIRST_RUN").is_ok() {
            println!(r#"

    Welcome to NopalDB! 🌵

         |\__/,|   (`\
       _.|o o  |_   ) )
    -(((---(((--------

    Your graph database with:
    ✓ ACID Transactions
    ✓ MVCC Time-Travel
    ✓ Deadlock Detection
    ✓ WAL Durability

    Made with 🦀 Rust & ❤️
    VIVA MÉXICO! 🇲🇽

            "#);
        }

        open_ms.wal_replay = wal_replay_ms;
        open_ms.adjacency = adjacency_ms;
        open_ms.total = ms(started.elapsed());
        let _ = graph.ops.recovery.set(RecoverySection {
            wal_records_read: recovery_info.total_records,
            operations_replayed,
            uncommitted_txs_discarded: recovery_info.uncommitted_txs.len(),
            crash_recovery,
            adjacency_rebuilt,
            open_ms,
        });

        Ok(graph)
    }


    /// Persistencia de índices en checkpoint/close/bulk-finish.
    ///
    /// Desde el layout v2 (F5.3) es un NO-OP deliberado: la adyacencia se
    /// persiste POR OPERACIÓN — cada arista escribe/borra sus claves O/I en
    /// el mismo `apply_multi` que su registro — así que ya no existe un
    /// snapshot RAM que volcar ni una autoridad que "flushear" (la dirección
    /// es edges → adyacencia disco → RAM, jamás al revés). El método se
    /// conserva por compatibilidad de API y como punto de extensión de
    /// checkpoint.
    pub async fn flush_indices(&self) -> Result<()> {
        // La adyacencia se persiste por operación (v2); lo único que puede
        // quedar en búfer son las escrituras del full-text (#178).
        self.index_manager.flush().await
    }

    /// Agrega (o sobrescribe) un nodo, con indexación automática.
    ///
    /// Desde 0.10.1 versiona como una transacción: la escritura deja una
    /// versión MVCC con el timestamp que el applier le asigna (el mismo que
    /// va a su registro del WAL), así que `history`, `get_node_at` y `as_of`
    /// la ven; sobrescribir un id existente cierra la versión vigente y
    /// escribe la siguiente. Hasta 0.10.0 solo escribía el registro: el
    /// nodo no tenía historia, y sobrescribir uno que sí la tenía la dejaba
    /// desincronizada del registro.
    ///
    /// Una propiedad llamada `id` o `label` deja un `log::warn!`: NQL lee
    /// `n.id` y `n.label` del nodo, no de la propiedad (ver
    /// [`reserved_keys`]).
    pub async fn add_node(&self, node: Node) -> Result<NodeId> {
        let mut reserved = reserved_keys::ReservedKeyWrites::new();
        reserved.note_node(&node);
        reserved.log();
        self.add_node_internal(node, None).await
    }

    /// Metodo INTERNO: encola el alta en el single-writer apply. `timestamp`
    /// explícito solo para el redo del WAL (ver `WriteOp::AddNode`).
    pub(crate) async fn add_node_internal(
        &self,
        node: Node,
        timestamp: Option<u64>,
    ) -> Result<NodeId> {
        let node_id = node.id;
        self.submit_write(applier::WriteOp::AddNode { node, timestamp })
            .await?;
        Ok(node_id)
    }

    /// Aplicación física de AddNode. Solo el single-writer apply debe llamarla.
    ///
    /// Mismo write-set que un upsert del commit transaccional
    /// (`apply_commit_set`): retract de lo que la sobrescritura invalida,
    /// registro + versión en UN `apply_multi` (`commit_node_version_atomic`),
    /// índices después. Devuelve `false` si la cadena ya tenía una versión en
    /// `>= timestamp` (redo de algo ya aplicado): entonces no toca nada.
    async fn apply_add_node(&self, node: Node, timestamp: u64) -> Result<bool> {
        let node_id = node.id;
        // La guarda va ANTES del retract: retractar sobre un registro ya
        // superado borraría los valores VIGENTES.
        let crate::storage::NodeVersionPlan::Write(write) =
            self.storage.plan_node_version(&node, timestamp)?
        else {
            return Ok(false);
        };

        // El esquema y el retract comparten la única lectura del nodo viejo.
        let old = self.observe_node_upsert(&node).await?;
        let existed = old.is_some();

        // Retirar lo que la sobrescritura invalida, mientras el nodo viejo
        // todavía existe en storage.
        self.retract_overwritten_index_entries(old.as_ref(), &node).await?;

        // Registro + versión (y la v1 implícita de una marca, si toca),
        // atómicos entre sí.
        self.storage.commit_node_write(&node, &write)?;
        self.retire_old_label_entry(old.as_ref(), &node).await?;

        self.register_node_in_ram(node_id, existed).await;
        self.apply_index_node_properties(&node).await?;

        // Visibilidad para la validación Serializable: las escrituras directas
        // también cuentan como modificación (safety net para escritores que
        // no pasan por el LockManager).
        #[cfg(feature = "full-isolation")]
        self.mark_modified(node_id, timestamp).await?;

        Ok(true)
    }

    /// Cambio de etiqueta (#207): retira la entrada de la etiqueta vieja.
    /// Va DESPUÉS de escribir el nodo con la nueva (la entrada nueva ya
    /// existe), así que un crash entre medio deja una entrada de más, nunca
    /// un nodo sin entrada.
    async fn retire_old_label_entry(&self, old: Option<&Node>, written: &Node) -> Result<()> {
        match old {
            Some(old) if old.label != written.label => {
                self.storage.remove_label_index_entry(&old.label, old.id).await
            }
            _ => Ok(()),
        }
    }

    /// Lo que un nodo escrito en storage necesita en RAM: su entrada de
    /// adyacencia (sin borrar la existente: un upsert de un nodo con aristas
    /// NO debe perderlas, bug histórico) y la versión de topología si es
    /// nuevo. Compartido por la escritura directa (`apply_add_node`) y el
    /// commit transaccional, que ya escribió el registro del nodo dentro de
    /// `commit_node_version_atomic` y no debe escribirlo dos veces (#143).
    /// En disco no se persiste nada aquí: un nodo sin aristas no tiene claves
    /// en el keyspace `adjacency`.
    async fn register_node_in_ram(&self, node_id: NodeId, existed: bool) {
        let mut adj_out = self.adjacency_out.write().await;
        let mut adj_in = self.adjacency_in.write().await;
        adj_out.entry(node_id).or_default();
        adj_in.entry(node_id).or_default();
        drop(adj_out);
        drop(adj_in);
        if !existed {
            self.bump_topology_version();
        }
    }

    /// Indexa las propiedades de un nodo (uso interno)
    /// Aplicación física de la indexación. Solo el single-writer apply debe llamarla.
    ///
    /// Cubre las DOS capas de índice: el índice de propiedades del storage y
    /// los índices de usuario del `IndexManager` (hash/btree/full-text). Antes
    /// vivían en llamadores distintos, y el resultado fue que el camino
    /// transaccional poblaba solo la primera — un nodo creado por `tx`,
    /// `upsert_node` o NQL `CREATE` era invisible al full-text hasta reabrir
    /// la base.
    ///
    /// Una propiedad puede tener varios índices (igualdad y full-text, #474):
    /// la escritura alcanza a todos, o uno queda desactualizado sin error.
    async fn apply_index_node_properties(&self, node: &Node) -> Result<()> {
        for (key, value) in &node.properties {
            self.storage.save_property_index(key, value, node.id).await?;
        }
        for (index_name, property) in self.index_manager.maintained_for_label(&node.label).await {
            if let Some(value) = node.properties.get(&property) {
                self.index_manager.insert(&index_name, value.clone(), node.id).await?;
            }
        }
        Ok(())
    }

    // ─── Esquema derivado: un punto de verdad por clase de mutación ────────
    //
    // Cada cuerpo `apply_*` (bajo el write gate) pasa por uno de estos
    // `observe_*` ANTES de escribir. Aplican el delta al esquema en memoria
    // (no-op si está sucio: la próxima lectura reconstruye entero) y, en la
    // primera escritura tras un checkpoint, borran el snapshot persistido
    // antes que el dato. El replay del WAL re-entra por los mismos cuerpos y
    // corre siempre con el esquema sucio (crash recovery), así que no cuenta
    // doble. Ver `src/schema/mod.rs`.

    /// Primera escritura tras un checkpoint: el snapshot del esquema deja de
    /// describir la base; se borra antes de que el dato llegue al motor.
    async fn schema_snapshot_invalidate(&self) -> Result<()> {
        if self.schema_snapshot_valid.swap(false, AtomicOrdering::SeqCst)
            && let Err(e) = self.storage.delete_meta(crate::storage::META_SCHEMA_SNAPSHOT).await
        {
            self.schema_snapshot_valid.store(true, AtomicOrdering::SeqCst);
            return Err(e);
        }
        Ok(())
    }

    /// Lee el nodo viejo UNA vez, aplica el delta del esquema y devuelve el
    /// viejo para que el retract de índices no lo vuelva a leer. Bajo el
    /// write gate y ANTES de pisar el nodo en storage.
    async fn observe_node_upsert(&self, incoming: &Node) -> Result<Option<Node>> {
        self.schema_snapshot_invalidate().await?;
        let old = self.storage.get_node(incoming.id).await.ok();
        self.schema_manager
            .apply(|s| s.apply_node_upsert(old.as_ref(), incoming))
            .await;
        Ok(old)
    }

    async fn observe_node_delete(&self, node: &Node) -> Result<()> {
        self.schema_snapshot_invalidate().await?;
        self.schema_manager.apply(|s| s.apply_node_delete(node)).await;
        Ok(())
    }

    /// Lee la arista vieja solo si existe (una `edge_exists` O(1) en el caso
    /// común) y devuelve `Some` si la escritura es una sobrescritura.
    async fn observe_edge_upsert(&self, incoming: &Edge) -> Result<Option<Edge>> {
        self.schema_snapshot_invalidate().await?;
        let old = if self.storage.edge_exists(incoming.id).await? {
            self.storage.get_edge(incoming.id).await.ok()
        } else {
            None
        };
        self.schema_manager
            .apply(|s| s.apply_edge_upsert(old.as_ref(), incoming))
            .await;
        Ok(old)
    }

    async fn observe_edge_delete(&self, edge: &Edge) -> Result<()> {
        self.schema_snapshot_invalidate().await?;
        self.schema_manager.apply(|s| s.apply_edge_delete(edge)).await;
        Ok(())
    }

    /// Descuenta del esquema las aristas que la purga de un nodo retiró,
    /// por tipo internado. Un id sin nombre es corrupción del catálogo: el
    /// esquema pasa a sucio y la reconstrucción lo repara.
    async fn observe_edges_purged(&self, purged_types: &HashMap<u32, usize>) {
        if purged_types.is_empty() {
            return;
        }
        let names: Vec<(Option<String>, usize)> = purged_types
            .iter()
            .map(|(id, n)| (self.storage.resolve_edge_type(*id), *n))
            .collect();
        self.schema_manager
            .apply(|s| {
                names.iter().all(|(name, n)| match name {
                    Some(name) => (0..*n).all(|_| s.decrement_edge_count(name)),
                    None => false,
                })
            })
            .await;
    }

    /// Retira las entradas de índice que una sobrescritura deja inválidas.
    ///
    /// **Debe llamarse ANTES de que `incoming` pise al nodo viejo en storage**:
    /// esa es la única ventana en la que los valores viejos —los que hay que
    /// retirar— todavía existen. Después de la escritura ya no hay forma de
    /// saber qué había, y el índice queda con entradas que devuelven el nodo
    /// por un valor que ya no tiene.
    ///
    /// Retira solo lo que cambió o desapareció: una propiedad cuyo valor no se
    /// movió no se toca, así nunca hay un instante en que deje de estar
    /// indexada.
    ///
    /// `old` es el nodo que hay en storage antes de la escritura, tal como lo
    /// devolvió [`Self::observe_node_upsert`] (una sola lectura para el
    /// esquema y para esto); `None` = nodo nuevo, nada que retirar.
    async fn retract_overwritten_index_entries(&self, old: Option<&Node>, incoming: &Node) -> Result<()> {
        let Some(old) = old else {
            return Ok(()); // Nodo nuevo: nada que retirar.
        };

        // Un cambio de label mueve el nodo a otros índices de usuario (se
        // nombran por label), así que las entradas del label viejo quedan
        // colgadas aunque el valor no haya cambiado: se retiran todas.
        if old.label != incoming.label {
            return self
                .apply_retract_index_entries(&old.label, old.id, old.properties.iter(), None)
                .await;
        }

        let stale: Vec<(&String, &PropertyValue)> = old
            .properties
            .iter()
            .filter(|(k, v)| incoming.properties.get(*k) != Some(*v))
            .collect();
        if stale.is_empty() {
            return Ok(());
        }
        self.apply_retract_index_entries(&old.label, old.id, stale, Some(incoming))
            .await
    }

    /// Retira del índice las entradas `(propiedad, valor)` indicadas.
    ///
    /// Se le pasan pares explícitos —y no un nodo— porque los dos llamadores
    /// quieren cosas distintas: el borrado retira TODAS las propiedades del
    /// nodo, y la sobrescritura solo las que dejaron de ser válidas.
    ///
    /// Retira de las dos capas: una entrada que sobreviva en cualquiera de
    /// ellas sigue devolviendo el nodo por un valor que ya no tiene. Para los
    /// índices hash/btree el valor VIEJO es obligatorio (indexan por valor);
    /// el full-text lo ignora porque su documento se identifica por nodo.
    ///
    /// `incoming` es el nodo que se va a escribir cuando esto es una
    /// sobrescritura con la misma etiqueta (`None` en un borrado o un cambio
    /// de etiqueta). Con él, el full-text no retira un texto que el `insert`
    /// de después va a reemplazar: remove + insert eran dos pasos y un commit
    /// entre ellos dejaba el nodo sin documento (#178).
    async fn apply_retract_index_entries<'a, I>(
        &self,
        label: &str,
        node_id: NodeId,
        entries: I,
        incoming: Option<&Node>,
    ) -> Result<()>
    where
        I: IntoIterator<Item = (&'a String, &'a PropertyValue)>,
    {
        // Todos los índices de la propiedad, no uno (#474).
        let maintained = self.index_manager.maintained_for_label(label).await;
        for (key, value) in entries {
            self.storage
                .remove_from_property_index(key, value, node_id)
                .await?;

            for (index_name, _) in maintained.iter().filter(|(_, property)| property == key) {
                match incoming {
                    Some(node) => {
                        self.index_manager
                            .remove_overwritten(index_name, value, node.properties.get(key), node_id)
                            .await?
                    }
                    None => self.index_manager.remove(index_name, value, node_id).await?,
                }
            }
        }
        Ok(())
    }

    /// Reconstruye el índice de propiedades COMPLETO desde los nodos (fuente
    /// de verdad), en chunks de memoria acotada. Devuelve nodos procesados.
    ///
    /// Sirve para: (1) la migración de formato al abrir (v1→v2, v2→v3);
    /// (2) `REINDEX` explícito; (3) reparar un índice que quedó desalineado.
    /// Todos los caminos de escritura indexan, `add_nodes_batch`/`BulkLoader`
    /// incluidos.
    ///
    /// Ya NO es el remedio de las sobrescrituras: el applier retracta las
    /// entradas que un overwrite invalida antes de pisar el nodo viejo, en los
    /// tres caminos de escritura (directo, commit transaccional y redo del
    /// WAL).
    pub async fn rebuild_property_index(&self) -> Result<usize> {
        self.storage.clear_property_index_v2().await?;

        let mut processed = 0usize;
        let mut cursor: Option<String> = None;
        let mut reporter = self.ops.reporter("property_index_rebuild", None);
        loop {
            let (nodes, next) = self
                .storage
                .scan_nodes_batch(None, cursor.as_deref(), 1000)
                .await?;
            for node in &nodes {
                self.apply_index_node_properties(node).await?;
            }
            processed += nodes.len();
            reporter.tick(processed as u64);
            match next {
                Some(c) => {
                    log::info!("rebuild_property_index: {} nodos procesados…", processed);
                    cursor = Some(c);
                }
                None => break,
            }
        }
        // Lo que el recorrido dejó en el full-text, en un commit (#178).
        self.index_manager.flush().await?;
        reporter.finish(processed as u64);
        log::info!("rebuild_property_index: completado ({} nodos)", processed);
        Ok(processed)
    }

    /// Migración del índice de propiedades al formato actual (v3: una entrada
    /// por nodo, #197; v2 eran claves tipadas con un blob por valor).
    ///
    /// El índice está al día si `prop_idx_entries` ≥ actual y NO existe el
    /// sentinel viejo `prop_idx_format`: ese solo lo escriben versiones ≤
    /// 0.6.10, así que su presencia dice que una versión anterior abrió la
    /// base y reconstruyó el índice en v2 (ver `META_PROP_IDX_ENTRIES`).
    /// Un `prop_idx_entries` mayor que el actual es una base de una versión
    /// más nueva: error, en lugar de leer un formato desconocido.
    ///
    /// Idempotente y crash-safe: el sentinel nuevo se escribe AL FINAL, así
    /// que un crash a mitad repite la migración en el próximo open (borrado y
    /// rebuild son idempotentes; los índices de propiedades son datos
    /// DERIVADOS — los nodos jamás se tocan). DEBE correr después del WAL
    /// replay: el replay reindexa vía `apply_index_node_properties` y
    /// escribiría formato nuevo de todas formas; migrar antes dejaría un
    /// índice mixto.
    async fn migrate_property_index_if_needed(&self) -> Result<()> {
        use crate::storage::{META_PROP_IDX_ENTRIES, META_PROP_IDX_FORMAT, PROP_IDX_FORMAT_CURRENT};
        let legacy = self.storage.get_meta_u64(META_PROP_IDX_FORMAT).await?;
        let entries = self.storage.get_meta_u64(META_PROP_IDX_ENTRIES).await?.unwrap_or(0);
        if entries > PROP_IDX_FORMAT_CURRENT {
            return Err(NopalError::custom(format!(
                "property index format {entries} is newer than this NopalDB ({PROP_IDX_FORMAT_CURRENT}); open the database with a newer version"
            )));
        }
        if legacy.is_none() && entries == PROP_IDX_FORMAT_CURRENT {
            return Ok(());
        }

        log::info!(
            "Migrando índice de propiedades (formato {:?}/{}) → v{} (una entrada por nodo)…",
            legacy,
            entries,
            PROP_IDX_FORMAT_CURRENT
        );
        let removed = self.storage.clear_legacy_property_index().await?;
        let rebuilt = self.rebuild_property_index().await?;
        self.storage.delete_meta(META_PROP_IDX_FORMAT).await?;
        self.storage.put_meta_u64_max(META_PROP_IDX_ENTRIES, PROP_IDX_FORMAT_CURRENT).await?;
        log::info!(
            "Índice de propiedades migrado: {} claves legadas eliminadas, {} nodos reindexados",
            removed,
            rebuilt
        );
        Ok(())
    }

    /// Comprueba el índice de etiquetas (#207) al abrir y lo reconstruye si
    /// no se puede confiar en él.
    ///
    /// Se confía si el formato es el actual y `label_idx_synced_ts` ≥
    /// `next_timestamp`: esta versión escribe la marca junto al reloj
    /// (`persist_clocks`), así que solo queda atrás si alguien escribió sin
    /// mantener el índice (una versión ≤ 0.6.11) o si esta versión se cayó
    /// entre su última escritura y la marca. En los dos casos se reconstruye,
    /// una pasada O(n) sobre `entities`; lo segundo solo cuesta tiempo.
    /// Un formato mayor que el actual es una base de una versión más nueva:
    /// error, como el índice de propiedades.
    ///
    /// Crash-safe: el formato y la marca se escriben al final; un crash a
    /// mitad repite la reconstrucción, que es idempotente.
    async fn migrate_label_index_if_needed(&self) -> Result<()> {
        use crate::storage::{LABEL_IDX_FORMAT_CURRENT, META_LABEL_IDX_ENTRIES, META_LABEL_IDX_SYNCED_TS, META_NEXT_TIMESTAMP};
        let format = self.storage.get_meta_u64(META_LABEL_IDX_ENTRIES).await?.unwrap_or(0);
        if format > LABEL_IDX_FORMAT_CURRENT {
            return Err(NopalError::custom(format!(
                "label index format {format} is newer than this NopalDB ({LABEL_IDX_FORMAT_CURRENT}); open the database with a newer version"
            )));
        }
        let clock = self.storage.get_meta_u64(META_NEXT_TIMESTAMP).await?.unwrap_or(0);
        let synced = self.storage.get_meta_u64(META_LABEL_IDX_SYNCED_TS).await?;
        let trusted = format == LABEL_IDX_FORMAT_CURRENT && synced.is_some_and(|s| s >= clock);
        if !trusted {
            log::info!(
                "Construyendo el índice de etiquetas (formato {format}, marca {synced:?}, reloj {clock})…"
            );
            let started = std::time::Instant::now();
            let indexed = self.storage.rebuild_label_index().await?;
            self.storage.put_meta_u64_max(META_LABEL_IDX_ENTRIES, LABEL_IDX_FORMAT_CURRENT).await?;
            log::info!(
                "Índice de etiquetas listo: {indexed} nodos en {:.1?}",
                started.elapsed()
            );
        }
        self.storage.set_label_index_ready(true);
        // La marca alcanza al reloj actual (el replay pudo avanzarlo).
        self.persist_clocks().await
    }

    /// Adopción de historia, una vez por base (ver
    /// `storage::history_adoption`): versiona lo que una versión ≤ 0.10.0
    /// escribió sin versión y cierra las cadenas que dejó abiertas, con un
    /// suelo de historia por entidad. Mismo patrón que las migraciones de
    /// índices de arriba: O(nodos + aristas) la primera vez, una lectura de
    /// la marca las siguientes; una base nueva hace la pasada vacía y deja la
    /// marca. Se registra en el log (no hay campo para ella en
    /// `OpenPhasesMs`: cuenta en `total`).
    async fn adopt_history_if_needed(&self) -> Result<()> {
        if self.storage.history_adopted()? {
            return Ok(());
        }
        let started = Instant::now();
        let alloc = || self.next_logical_timestamp();
        let stats = self.storage.adopt_unversioned_history(&alloc)?;
        if let Some(f) = stats.floor_ts {
            // Lo adoptado es una escritura en F: `last_commit_timestamp`
            // debe alcanzarla o `as_of(last_commit_timestamp())` no la vería.
            self.note_applied_write(f);
            // F avanzó el reloj después de que la migración del índice de
            // etiquetas fijara su marca: sin re-persistir, la marca quedaría
            // por detrás del reloj y el próximo open (p. ej. tras un
            // `open_read_only`, que no escribe nada más) reconstruiría el
            // índice entero.
            self.persist_clocks().await?;
            log::info!(
                "Historia adoptada en ts {f}: {} nodos con suelo, {} nodos versionados, \
                 {} cadenas de nodo cerradas, {} aristas con suelo, {} aristas versionadas, \
                 {} versiones de arista cerradas, en {:.1?}",
                stats.nodes_floored,
                stats.nodes_versioned,
                stats.node_chains_closed,
                stats.edges_floored,
                stats.edges_versioned,
                stats.edge_versions_closed,
                started.elapsed()
            );
        } else {
            log::debug!("Adopción de historia: nada que adoptar ({:.1?})", started.elapsed());
        }
        Ok(())
    }

    /// Crea un grafo en memoria (útil para tests)
    pub async fn in_memory() -> Result<Self> {
        Self::in_memory_with_options(crate::storage::StorageOptions::default()).await
    }

    /// Crea un grafo en memoria con perfil de tuning.
    pub async fn in_memory_with_profile(profile: crate::storage::StorageProfile) -> Result<Self> {
        let options = crate::storage::StorageOptions { profile, ..Default::default() };
        Self::in_memory_with_options(options).await
    }

    /// Crea un grafo en memoria con opciones completas.
    pub async fn in_memory_with_options(options: crate::storage::StorageOptions) -> Result<Self> {
        let storage = Storage::in_memory_with_options(options).await?;

        //WAL en direcotrio temporal
        let temp_dir = std::env::temp_dir();
        let wal_path = temp_dir.join(format!("nopal--{}.wal", uuid::Uuid::new_v4()));
        let wal = WalManager::new(wal_path).await?;

        let _index_manager = IndexManager::new(None);

        let mut graph = Self::from_storage(storage, wal);
        // Base recién creada: el índice de etiquetas está completo (vacío).
        graph.storage.set_label_index_ready(true);

        graph.direct_write_durability = options.direct_write_durability;
        graph.wal_checkpoint_bytes = options.wal_checkpoint_bytes;

        Ok(graph)
    }

    /// Crea un grafo desde un storage existente
    fn from_storage(storage: Storage, wal: WalManager) -> Self {
        // Respetar relojes persistidos si el storage ya tiene datos
        // (para in-memory recién creado ambos parten de 1).
        let next_timestamp_init = storage
            .get_meta_u64_sync(crate::storage::META_NEXT_TIMESTAMP)
            .ok()
            .flatten()
            .unwrap_or(1)
            .max(1);
        let next_tx_id_init = storage
            .get_meta_u64_sync(crate::storage::META_NEXT_TX_ID)
            .ok()
            .flatten()
            .unwrap_or(1)
            .max(1);
        Self {
            storage: Arc::new(storage),
            adjacency_out: Arc::new(RwLock::new(HashMap::new())),
            adjacency_in: Arc::new(RwLock::new(HashMap::new())),
            next_tx_id: Arc::new(AtomicU64::new(next_tx_id_init)),
            next_timestamp: Arc::new(AtomicU64::new(next_timestamp_init)),
            // Al abrir no hay nada en vuelo: todo lo anterior al reloj
            // restaurado está aplicado (o descartado por el redo).
            last_commit_ts: Arc::new(AtomicU64::new(next_timestamp_init.saturating_sub(1))),
            last_clock_mark_ms: Arc::new(AtomicU64::new(0)),

            #[cfg(feature = "full-isolation")]
            last_modified: Arc::new(RwLock::new(HashMap::new())),

            #[cfg(feature = "full-isolation")]
            lock_manager: Arc::new(LockManager::new()),

            // Storage recién creado: esquema vacío y válido desde el principio.
            schema_manager: Arc::new(SchemaManager::from_persisted(SchemaInfo::default())),
            schema_snapshot_valid: Arc::new(AtomicBool::new(false)),

            index_manager: Arc::new(IndexManager::new(None)),

            wal: Arc::new(wal),
            direct_write_durability: Default::default(),
            wal_checkpoint_bytes: crate::storage::DEFAULT_WAL_CHECKPOINT_BYTES,
            replaying: Arc::new(AtomicBool::new(false)),

            auto_gc_task: Arc::new(Mutex::new(None)),
            read_only_seal: None,
            #[cfg(feature = "embeddings-index")]
            data_dir: None,
            auto_gc_stop_tx: Arc::new(Mutex::new(None)),
            auto_gc_config: Arc::new(RwLock::new(None)),
            ops: Arc::new(stats::OpsState::default()),
            write_gate: Arc::new(tokio::sync::Mutex::new(())),
            applier_tx: applier::spawn_applier(),

            active_tx_timestamps: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            topology_version: Arc::new(AtomicU64::new(1)),
            #[cfg(feature = "algorithms")]
            community_partition_cache_exact: Arc::new(RwLock::new(None)),
            #[cfg(feature = "algorithms")]
            leiden_partition_cache: Arc::new(RwLock::new(None)),
            #[cfg(feature = "embeddings-index")]
            embedding_indices: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    //Getter WAL manager
    pub(crate) fn wal(&self) -> Arc<WalManager> {
        Arc::clone(&self.wal)
    }

    //Obtener el lock manager
    #[cfg(feature = "full-isolation")]
    pub(crate) fn lock_manager(&self) -> Arc<LockManager> {
        Arc::clone(&self.lock_manager)
    }

    /// Write-gate del single-writer apply (lo toma la task del applier por lote).
    pub(crate) fn write_gate(&self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.write_gate)
    }


    /// Asigna el siguiente id de transacción (también para las transacciones
    /// automáticas con que el applier registra las escrituras directas).
    pub(crate) fn next_transaction_id(&self) -> TransactionId {
        self.next_tx_id.fetch_add(1, AtomicOrdering::SeqCst)
    }

    pub async fn begin_transaction(&self) -> Result<Transaction> {
        let tx_id = self.next_transaction_id();
        let timestamp = self.next_logical_timestamp();

        log::info!("Starting transaction {} at t={}", tx_id, timestamp);

        self.register_tx_timestamp_sync(tx_id, timestamp);

        Ok(Transaction::new(tx_id, timestamp, Arc::new(self.clone())))
    }

    /// Registra el timestamp de inicio de una transacción activa.
    pub(crate) fn register_tx_timestamp_sync(&self, tx_id: TransactionId, ts: Timestamp) {
        let mut map = self.active_tx_timestamps
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.insert(tx_id, ts);
    }

    /// Elimina una transacción del mapa de activas (al commit, rollback o drop).
    pub(crate) fn deregister_tx_timestamp_sync(&self, tx_id: TransactionId) {
        let mut map = self.active_tx_timestamps
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.remove(&tx_id);
    }

    /// Retorna el horizonte seguro de GC: el menor timestamp de todas las
    /// transacciones activas, o `next_timestamp` si no hay ninguna activa.
    /// El GC no debe purgar versiones con `valid_to > safe_gc_horizon()`.
    pub fn safe_gc_horizon(&self) -> u64 {
        let map = self.active_tx_timestamps
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if map.is_empty() {
            // No hay transacciones activas: el horizonte es el timestamp actual
            self.next_timestamp.load(AtomicOrdering::SeqCst)
        } else {
            *map.values().min().unwrap_or(&0)
        }
    }

    /// Allocates a monotonically increasing logical timestamp for MVCC/transactions.
    pub(crate) fn next_logical_timestamp(&self) -> u64 {
        self.next_timestamp.fetch_add(1, AtomicOrdering::SeqCst)
    }

    /// Timestamp lógico de la última escritura aplicada: el valor que hay que
    /// pasar a [`Graph::as_of`] / [`Graph::get_node_at`] para leer "el estado
    /// de ahora" más tarde.
    ///
    /// Qué cuenta como escritura: los commits de transacciones y las
    /// escrituras directas (`add_node`, `add_edge`, `delete_*`) que el
    /// applier registra en el WAL, una vez APLICADOS; desde 0.10.1 también
    /// cada lote del `BulkLoader` y la adopción de historia del open (su
    /// timestamp F, ver [`Graph::history_floor`]); no cuentan los
    /// commits rechazados, los rollbacks, ni los ticks que consumen
    /// `begin_transaction` o el commit de una transacción vacía. Toda escritura confirmada (con su `await`
    /// terminado) antes de llamar a este método tiene timestamp `<=` al
    /// devuelto. Justo después de abrir la base vale el reloj restaurado
    /// menos uno (todo lo anterior está aplicado); 0 en una base nueva.
    ///
    /// Se descartó devolver `next_timestamp - 1` sin más: incluye ticks de
    /// transacciones aún abiertas y de commits todavía en cola, así que una
    /// lectura `as_of` en ese valor podía cambiar al aplicarse el commit.
    /// Límite declarado: las aristas directas reciben su timestamp antes de
    /// encolarse (fuera del write-gate), así que con escritores concurrentes
    /// una arista con timestamp `<=` al devuelto puede aplicarse después; la
    /// historia de NODOS en ese timestamp es estable.
    pub fn last_commit_timestamp(&self) -> u64 {
        self.last_commit_ts.load(AtomicOrdering::SeqCst)
    }

    /// Anota una escritura aplicada con timestamp `ts` (ver
    /// [`Graph::last_commit_timestamp`]). Solo crece.
    pub(crate) fn note_applied_write(&self, ts: u64) {
        self.last_commit_ts.fetch_max(ts, AtomicOrdering::SeqCst);
    }

    /// Horizonte del GC: el mayor `valid_to` de las versiones que un GC
    /// borró en esta base, persistido (sobrevive a reinicios); 0 si el GC
    /// nunca borró nada. Una lectura de viaje en el tiempo a un timestamp
    /// MENOR puede no encontrar la versión que existía entonces, y
    /// [`Graph::get_node_at`] lo dice con `HistoryUnavailable` en vez de
    /// contestar otra cosa; desde el horizonte en adelante la historia está
    /// completa respecto del GC.
    pub fn gc_horizon(&self) -> Result<u64> {
        self.storage.gc_horizon()
    }

    /// Registra la marca de reloj pared → lógico `(ahora, ts)` (ver
    /// `storage::clock_marks`) si pasó `MARK_INTERVAL_MS` desde la última, o
    /// siempre con `force`. Contrato del llamador: `ts` se leyó del reloj
    /// lógico ANTES de llamar (lo que hace cierta la marca) y ya está
    /// persistido como cota (`META_NEXT_TIMESTAMP >= ts`). Sin lo segundo,
    /// un crash podía restaurar el reloj por debajo de la marca y los ticks
    /// nuevos parecerían viejos al GC. Best effort: perder una marca solo
    /// vuelve más conservador el GC por antigüedad.
    pub(crate) fn record_clock_mark(&self, ts: u64, force: bool) {
        if self.is_read_only() {
            return;
        }
        let now = stats::unix_ms_now();
        let last = self.last_clock_mark_ms.load(AtomicOrdering::SeqCst);
        if !force {
            if now < last.saturating_add(crate::storage::clock_marks::MARK_INTERVAL_MS) {
                return;
            }
            if self
                .last_clock_mark_ms
                .compare_exchange(last, now, AtomicOrdering::SeqCst, AtomicOrdering::SeqCst)
                .is_err()
            {
                return; // otro hilo la está registrando
            }
        } else {
            self.last_clock_mark_ms.fetch_max(now, AtomicOrdering::SeqCst);
        }
        if let Err(e) = self.storage.record_clock_mark(now, ts) {
            log::warn!("failed to record clock mark (age-based GC stays conservative): {}", e);
        }
    }

    // ─── Single-writer apply ────────────────────────────────────────────────
    //
    // Único punto de entrada para la aplicación física de escrituras. El
    // write-gate garantiza que cada operación compuesta (varias llamadas a
    // storage + índices) se aplica sin interleaving con otros escritores.
    // Las LECTURAS nunca pasan por aquí. Ver `graph/applier.rs`.

    /// Encola una operación de escritura en la task del applier (orden FIFO,
    /// serializada bajo el write-gate). Si la task murió (el runtime que abrió
    /// el Graph fue destruido), aplica inline bajo el gate — misma semántica,
    /// sin agrupamiento.
    pub(crate) async fn submit_write(&self, op: applier::WriteOp) -> Result<()> {
        // Rechazo temprano en modo solo-lectura, ANTES del applier.
        //
        // El sello del engine ya bloquearía la escritura, pero demasiado
        // tarde: el applier escribe el registro al WAL antes de aplicarlo al
        // KV, así que un commit rechazado abajo dejaría en el WAL una
        // operación que nunca se aplicó — y el redo del próximo open la
        // materializaría. Una base abierta para no tocarla no puede acabar
        // mutando por el camino de recuperación.
        if self.is_read_only() {
            return Err(crate::error::StorageError::new(
                crate::error::StorageErrorKind::Unsupported,
                "esta base se abrió en modo solo-lectura; la operación de escritura \
                 fue rechazada. Abrirla con `Graph::open` para escribir."
                    .to_string(),
            )
            .into());
        }
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        let msg = applier::ApplierMsg {
            graph: self.clone(),
            work: applier::Work::Op(op),
            ack: ack_tx,
        };
        match self.applier_tx.send(msg).await {
            Ok(()) => ack_rx.await.map_err(|_| {
                NopalError::ConcurrencyError("write applier dropped the operation".into())
            })?,
            Err(tokio::sync::mpsc::error::SendError(msg)) => {
                let applier::Work::Op(op) = msg.work else { unreachable!() };
                let _gate = self.write_gate.lock().await;
                self.apply_write_op(op, None).await
            }
        }
    }

    /// Encola el write-set de un commit. El applier asigna el timestamp de
    /// commit en orden de cola, agrupa el fsync del WAL con otros commits en
    /// vuelo (group commit) y aplica en orden FIFO. Fallback inline si la
    /// task murió: un fsync propio + apply bajo el gate (semántica de hoy).
    pub(crate) async fn submit_commit(&self, set: applier::CommitSet) -> Result<()> {
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        let msg = applier::ApplierMsg {
            graph: self.clone(),
            work: applier::Work::Commit(set),
            ack: ack_tx,
        };
        match self.applier_tx.send(msg).await {
            Ok(()) => ack_rx.await.map_err(|_| {
                NopalError::ConcurrencyError("write applier dropped the commit".into())
            })?,
            Err(tokio::sync::mpsc::error::SendError(msg)) => {
                let applier::Work::Commit(set) = msg.work else { unreachable!() };
                let _gate = self.write_gate.lock().await;

                // Misma semántica que el applier (#65): prevalidar ANTES del
                // WAL (H3) — un commit condenado jamás toca el log.
                let empty = std::collections::HashSet::new();
                applier::validate_commit_set(self, &set, &empty, &empty).await?;

                let commit_timestamp = self.next_logical_timestamp();
                self.wal().append_batch(&set.wal_records(commit_timestamp)).await?;
                match self.apply_commit_set(&set, commit_timestamp).await {
                    Ok(()) => {
                        if !set.writes_nothing() {
                            self.note_applied_write(commit_timestamp);
                        }
                        // Marca de progreso del redo (H4), best effort: si no
                        // se persiste, las guardas de `replay_wal` cubren.
                        if let Err(e) = self
                            .storage
                            .put_meta_u64_max(
                                crate::storage::META_WAL_APPLIED_UPTO,
                                commit_timestamp,
                            )
                            .await
                        {
                            log::warn!(
                                "inline commit: failed to advance WAL applied-upto marker: {}",
                                e
                            );
                        }
                        self.persist_clocks().await
                    }
                    Err(apply_err) => {
                        // Backstop H3 (ver `applier::process_batch`): sin el
                        // Abort, el redo materializaría un commit con Err.
                        match self.wal().append(WalRecord::Abort { tx_id: set.tx_id }).await {
                            Ok(_) => {
                                let _ = self
                                    .storage
                                    .put_meta_u64_max(
                                        crate::storage::META_WAL_APPLIED_UPTO,
                                        commit_timestamp,
                                    )
                                    .await;
                            }
                            Err(abort_err) => log::warn!(
                                "inline commit: apply failed for tx {} AND its Abort record could not be written ({}); \
                                 the next open's redo will retry the write-set",
                                set.tx_id,
                                abort_err
                            ),
                        }
                        let _ = self.persist_clocks().await;
                        Err(apply_err)
                    }
                }
            }
        }
    }

    /// Despacho de operaciones físicas. SOLO debe llamarse con el write-gate
    /// tomado (vía `submit_write`). Los cuerpos `apply_*` no deben volver a
    /// entrar al embudo (el Mutex no es reentrante).
    ///
    /// `logged_ts` = el timestamp con que el applier registró la op en el WAL
    /// (`None` si no la registró: redo, o el fallback inline sin applier).
    /// Un `AddNode` sin timestamp propio versiona con ese; sin ninguno de los
    /// dos (fallback inline) toma uno del reloj aquí, bajo el gate.
    async fn apply_write_op(&self, op: applier::WriteOp, logged_ts: Option<u64>) -> Result<()> {
        use applier::WriteOp;
        match op {
            WriteOp::AddNode { node, timestamp } => {
                let ts = timestamp
                    .or(logged_ts)
                    .unwrap_or_else(|| self.next_logical_timestamp());
                self.apply_add_node(node, ts).await.map(|_| ())
            }
            WriteOp::AddEdgeAt { edge, timestamp } => {
                self.apply_add_edge_at(edge, timestamp).await.map(|_| ())
            }
            WriteOp::DeleteNode { id, timestamp } => {
                self.apply_delete_node(id, timestamp).await
            }
            WriteOp::DeleteEdgeAt { id, timestamp } => {
                self.apply_delete_edge_at(id, timestamp).await
            }
            WriteOp::AddPropertyIndexEntry { property, value, node_id } => {
                self.storage.save_property_index(&property, &value, node_id).await
            }
            WriteOp::RemovePropertyIndexEntry { property, value, node_id } => {
                self.storage.remove_from_property_index(&property, &value, node_id).await
            }
        }
    }

    /// Persiste las cotas actuales de los relojes lógicos (`next_timestamp`,
    /// `next_tx_id`) para que sobrevivan reinicios. Las keys meta solo crecen,
    /// así que es seguro llamarlo desde varios puntos concurrentes.
    ///
    /// Con el índice de etiquetas listo, escribe también su marca de
    /// sincronización (#207) con el mismo valor, DESPUÉS del reloj: las
    /// escrituras de esta versión mantienen el índice antes que el dato, así
    /// que todo lo anterior a ese reloj ya tiene su entrada.
    pub(crate) async fn persist_clocks(&self) -> Result<()> {
        let next_timestamp = self.next_timestamp.load(AtomicOrdering::SeqCst);
        self.storage
            .put_meta_u64_max(crate::storage::META_NEXT_TIMESTAMP, next_timestamp)
            .await?;
        if self.storage.label_index_ready() {
            self.storage
                .put_meta_u64_max(crate::storage::META_LABEL_IDX_SYNCED_TS, next_timestamp)
                .await?;
        }
        self.storage
            .put_meta_u64_max(
                crate::storage::META_NEXT_TX_ID,
                self.next_tx_id.load(AtomicOrdering::SeqCst),
            )
            .await?;
        // Marca pared → lógico para el GC por antigüedad, como mucho una por
        // segundo, con el valor del reloj YA persistido arriba.
        self.record_clock_mark(next_timestamp, false);
        Ok(())
    }

    #[cfg(feature = "algorithms")]
    /// Topology version for analytics caches (structural node/edge mutations).
    pub(crate) fn topology_version(&self) -> u64 {
        self.topology_version.load(AtomicOrdering::SeqCst)
    }

    /// Bump topology version after structural mutations.
    pub(crate) fn bump_topology_version(&self) {
        self.topology_version.fetch_add(1, AtomicOrdering::SeqCst);
    }

    #[cfg(feature = "algorithms")]
    /// Return cached exact Louvain partition if available.
    pub(crate) async fn get_cached_community_partition_exact(
        &self,
    ) -> Option<(u64, HashMap<NodeId, usize>)> {
        self.community_partition_cache_exact
            .read()
            .await
            .as_ref()
            .map(|c| (c.topology_version, c.assignments.clone()))
    }

    #[cfg(feature = "algorithms")]
    /// Store exact Louvain partition cache (single entry).
    pub(crate) async fn set_cached_community_partition_exact(
        &self,
        topology_version: u64,
        assignments: HashMap<NodeId, usize>,
    ) {
        let mut cache = self.community_partition_cache_exact.write().await;
        *cache = Some(CommunityPartitionCache {
            topology_version,
            options_key: String::new(),
            assignments,
        });
    }

    #[cfg(feature = "algorithms")]
    /// Partición Leiden en caché con su versión de topología y la clave de
    /// su configuración (#190); el llamador compara las dos.
    pub(crate) async fn get_cached_leiden_partition(
        &self,
    ) -> Option<(u64, String, HashMap<NodeId, usize>)> {
        self.leiden_partition_cache
            .read()
            .await
            .as_ref()
            .map(|c| (c.topology_version, c.options_key.clone(), c.assignments.clone()))
    }

    #[cfg(feature = "algorithms")]
    /// Store Leiden partition cache (single entry, invalidada cuando cambia topology_version).
    /// Independiente de la caché de Louvain — ambos algoritmos coexisten.
    pub(crate) async fn set_cached_leiden_partition(
        &self,
        topology_version: u64,
        options_key: String,
        assignments: HashMap<NodeId, usize>,
    ) {
        let mut cache = self.leiden_partition_cache.write().await;
        *cache = Some(CommunityPartitionCache {
            topology_version,
            options_key,
            assignments,
        });
    }

    /// Return a cloned snapshot of the first [`TaxonomyIndex`] found in the
    /// index manager, for synchronous use in query evaluation.
    ///
    /// Uses non-blocking `try_read()` internally; returns `None` if no taxonomy
    /// index exists or if the lock is momentarily contended.
    pub(crate) fn get_taxonomy_sync(&self) -> Option<crate::index::TaxonomyIndex> {
        self.index_manager.get_taxonomy_sync()
    }

    /// Instala un snapshot de taxonomía para uso interno del crate.
    ///
    /// Se usa para tests y para flujos internos que necesitan exponer una
    /// taxonomía consistente al executor sin abrir una API pública nueva.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn install_taxonomy_snapshot(
        &self,
        taxonomy: crate::index::TaxonomyIndex,
    ) {
        self.index_manager.set_taxonomy(taxonomy).await;
    }


    /// Obtiene un nodo por ID
    pub async fn get_node(&self, id: NodeId) -> Result<Node> {
        self.storage.get_node(id).await
    }

    /// Lectura puntual en lote, en el orden de entrada; `None` donde el id no
    /// existe. Lee el registro vivo (`entities`), igual que [`Self::get_node`].
    /// Es la hidratación de los hits de una búsqueda: hasta 0.6.7 desde
    /// Python solo se podía por NQL `where n.id = "…"`, que hacía un scan
    /// completo por id (327 ms con 100k nodos).
    pub async fn get_nodes(&self, ids: &[NodeId]) -> Result<Vec<Option<Node>>> {
        let mut out = Vec::with_capacity(ids.len());
        for &id in ids {
            match self.storage.get_node(id).await {
                Ok(node) => out.push(Some(node)),
                Err(NopalError::NodeNotFound(_)) => out.push(None),
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    pub async fn get_node_by_property(&self, property: &str, value: &str) -> Result<Node> {
        // Asumimos búsqueda estricta de string
        let val = PropertyValue::String(value.to_string());
        let node_ids = self.storage.get_nodes_by_property(property, &val).await?;


        if let Some(id) = node_ids.first() {
            self.get_node(*id).await
        } else {
            Err(NopalError::NodeNotFound(format!("with property {}={}", property, value)))
        }
    }

    /// Obtiene TODOS los NodeIds con una propiedad específica
    pub async fn get_all_nodes_by_property(
        &self,
        property: &str,
        value: &PropertyValue,
    ) -> Result<Vec<NodeId>> {
        self.storage.get_nodes_by_property(property, value).await
    }


    // ═════════════════════════════════════════════════════════
    // PUBLIC API FOR QUERY EXECUTOR
    // ═════════════════════════════════════════════════════════

    /// Get all nodes (for query executor)
    pub async fn get_all_nodes(&self) -> Result<Vec<Node>> {
        self.storage.get_all_nodes().await
    }

    /// The nodes and edges of the graph, or of the subgraph induced by
    /// `label` (its nodes, and only the edges whose two endpoints are among
    /// them), read as **one consistent state**.
    ///
    /// It holds the write gate while it reads, so no write lands halfway:
    /// an edge never appears without its endpoints, nor a node without the
    /// edges written in the same transaction. Writers wait for the read to
    /// finish. This is what the Arrow and NetworkX exports use.
    pub async fn export_snapshot(&self, label: Option<&str>) -> Result<(Vec<Node>, Vec<Edge>)> {
        let _gate = self.write_gate.lock().await;
        let nodes = match label {
            Some(l) => self.get_nodes_by_label(l).await?,
            None => self.get_all_nodes().await?,
        };
        let mut edges = self.get_all_edges().await?;
        if label.is_some() {
            let included: HashSet<NodeId> = nodes.iter().map(|n| n.id).collect();
            edges.retain(|e| included.contains(&e.source) && included.contains(&e.target));
        }
        Ok((nodes, edges))
    }

    /// Scan nodes in bounded batches (internal use for streaming executor).
    pub(crate) async fn scan_nodes_batch(
        &self,
        label: Option<&str>,
        start_after: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<Node>, Option<String>)> {
        self.storage.scan_nodes_batch(label, start_after, limit).await
    }

    /// Re-insert a node (upsert). Desde 0.10.1 es exactamente
    /// [`Graph::add_node`]: registro en el WAL, versión MVCC e índices.
    ///
    /// Hasta 0.10.0 escribía directo en el motor, sin versión, sin WAL (no
    /// era durable hasta el siguiente checkpoint) y sin mantener los
    /// índices. Se descartó deprecarla en este parche: el nombre promete
    /// "upsert directo" y eso es lo que sigue haciendo, ahora sin agujeros;
    /// el código nuevo debería usar `add_node`, `upsert_node` o una
    /// transacción.
    pub async fn storage_insert_node(&self, node: &Node) -> Result<()> {
        self.add_node(node.clone()).await.map(|_| ())
    }

    /// Re-insert an edge (upsert). Desde 0.10.1 es exactamente
    /// [`Graph::add_edge`]: WAL, adyacencia, versión MVCC (continuando la
    /// cadena si el id ya existía). Hasta 0.10.0 escribía solo el registro
    /// de `edges` — ni adyacencia ni versión —, así que una arista nueva
    /// escrita así no aparecía entre los vecinos de sus extremos; ahora,
    /// como `add_edge`, falla con `NodeNotFound` si un extremo no existe.
    pub async fn storage_insert_edge(&self, edge: &Edge) -> Result<()> {
        self.add_edge(edge.clone()).await.map(|_| ())
    }

    /// Remove a property value from the property index.
    /// Vía single-writer apply: las listas `idx:prop:` se actualizan RMW.
    pub async fn storage_remove_property_index(&self, property: &str, value: &PropertyValue, node_id: NodeId) -> Result<()> {
        self.submit_write(applier::WriteOp::RemovePropertyIndexEntry {
            property: property.to_string(),
            value: value.clone(),
            node_id,
        })
        .await
    }

    /// Add a property value to the property index.
    /// Vía single-writer apply: las listas `idx:prop:` se actualizan RMW.
    pub async fn storage_add_property_index(&self, property: &str, value: &PropertyValue, node_id: NodeId) -> Result<()> {
        self.submit_write(applier::WriteOp::AddPropertyIndexEntry {
            property: property.to_string(),
            value: value.clone(),
            node_id,
        })
        .await
    }

    /// Get all nodes with label filter (for query executor)
    ///
    /// Usa el índice de etiquetas (#207): lee solo los nodos de `label`.
    /// Lectura cruda: incluye los nodos de clase, que `(n:Label)` en NQL y
    /// `get_label_count` dejan fuera (#411).
    pub async fn get_nodes_by_label(&self, label: &str) -> Result<Vec<Node>> {
        self.storage.get_nodes_by_label(label).await
    }

    // ═════════════════════════════════════════════════════════
    // PUBLIC API FOR PATTERN MATCHING
    // ═════════════════════════════════════════════════════════

    /// Get all edges (for query executor)
    pub async fn get_all_edges(&self) -> Result<Vec<Edge>> {
        self.storage.get_all_edges().await
    }

    /// Get edges by type/label
    pub async fn get_edges_by_label(&self, edge_type: &str) -> Result<Vec<Edge>> {
        let all_edges = self.storage.get_all_edges().await?;
        Ok(all_edges.into_iter()
            .filter(|e| e.edge_type == edge_type)
            .collect())
    }

    /// Get outgoing edges from a node
    pub async fn get_outgoing_edges(&self, node_id: NodeId) -> Result<Vec<Edge>> {
        // Lock adjacency map
        let adjacency = self.adjacency_out.read().await;

        // Get edge IDs for this node
        let edge_ids = if let Some(edge_set) = adjacency.get(&node_id) {
            edge_set.clone()
        } else {
            return Ok(vec![]);
        };

        // Get the actual edges
        let mut edges = Vec::new();
        for edge_id in edge_ids {
            if let Ok(edge) = self.storage.get_edge(edge_id).await {
                edges.push(edge);
            }
        }

        Ok(edges)
    }

    /// Get incoming edges to a node
    pub async fn get_incoming_edges(&self, node_id: NodeId) -> Result<Vec<Edge>> {
        // Lock adjacency map
        let adjacency = self.adjacency_in.read().await;

        // Get edge IDs for this node
        let edge_ids = if let Some(edge_set) = adjacency.get(&node_id) {
            edge_set.clone()
        } else {
            return Ok(vec![]);
        };

        // Get the actual edges
        let mut edges = Vec::new();
        for edge_id in edge_ids {
            if let Ok(edge) = self.storage.get_edge(edge_id).await {
                edges.push(edge);
            }
        }

        Ok(edges)
    }



    // ═════════════════════════════════════════════════════════
    // NQL QUERY EXECUTION
    // ═════════════════════════════════════════════════════════

    /// Execute any NQL statement (FIND, ADD, DELETE, UPDATE, CREATE INDEX, etc.)
    ///
    /// This is the unified entry point that handles all NQL statement types.
    /// Returns `NqlResult` which can be a query result, write result, etc.
    ///
    /// # Examples
    /// ```no_run
    /// # use nopaldb::Graph;
    /// # async fn example() -> nopaldb::Result<()> {
    /// let graph = Graph::in_memory().await?;
    ///
    /// // Query
    /// let result = graph.execute_statement("find p.name from (p:Person)").await?;
    ///
    /// // Write
    /// let result = graph.execute_statement("add (alice:Person {name: 'Alice'})").await?;
    ///
    /// // Index
    /// let result = graph.execute_statement("create index on Person(name) type hash").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn execute_statement(&self, nql: &str) -> Result<crate::query::nql::NqlResult> {
        self.execute_statement_with(nql, None).await
    }

    /// [`Graph::execute_statement`] limitado a un universo (#494, desde
    /// 0.11.16): la consulta responde lo mismo que sobre el grafo del que se
    /// borraron los nodos fuera de `scope.within` y las aristas que no pasan
    /// el filtro o tienen un extremo fuera. Ver
    /// [`QueryScope`](crate::QueryScope).
    ///
    /// Solo consultas (`find`, y su `explain`/`profile`): una escritura o un
    /// índice con universo es un error, como lo es una función que todavía
    /// no lo respeta (ontología, `in_community`, `knn_nodes`, embeddings de
    /// caminos). Desde 0.11.17 los algoritmos corren sobre el universo y
    /// `similar_to`/`hybrid` ordenan dentro de él. Un universo sin
    /// restricción es lo mismo que `execute_statement`.
    pub async fn execute_statement_scoped(
        &self,
        nql: &str,
        scope: &crate::query::nql::QueryScope,
    ) -> Result<crate::query::nql::NqlResult> {
        let scope = (!scope.is_unrestricted()).then(|| std::sync::Arc::new(scope.clone()));
        self.execute_statement_with(nql, scope).await
    }

    async fn execute_statement_with(
        &self,
        nql: &str,
        scope: Option<std::sync::Arc<crate::query::nql::QueryScope>>,
    ) -> Result<crate::query::nql::NqlResult> {
        use crate::query::nql::{parse, Executor, NqlResult};
        use crate::query::nql::parser::ast::Statement;
        use crate::query::nql::executor::result::{WriteResult, ProfileResult};

        let stmt = parse(nql)?;
        if scope.is_some() {
            let query_only = match &stmt {
                Statement::Query(_) => true,
                Statement::Explain(inner) | Statement::Profile(inner) => matches!(**inner, Statement::Query(_)),
                _ => false,
            };
            if !query_only {
                return Err(NopalError::QueryExecutionError(format!(
                    "a statement universe (within / edge filter) applies only to queries (find ...); \
                     `{}` with a universe is not supported",
                    stmt.to_string().to_lowercase()
                )));
            }
        }
        // Cada ejecutor de la sentencia (el del grafo, el del pasado con `at
        // timestamp`) lleva el universo: el pasado conserva los ids.
        fn scoped<'g>(graph: &'g Graph, scope: &Option<std::sync::Arc<crate::query::nql::QueryScope>>) -> Executor<'g> {
            Executor::new(graph).with_scope(scope.clone())
        }
        let executor = scoped(self, &scope);
        // `add`, `update` y `upsert` que escriben una propiedad `id`/`label`
        // (o `id`/`type`/`edge_type` en una arista): un aviso por clave y
        // sentencia (ver [`reserved_keys`]).
        crate::query::nql::reserved::reserved_writes(&stmt).log();

        match stmt {
            Statement::Query(mut q) => {
                let export_clause = q.export.clone();
                let past = self.past_graph_for(&mut q).await?;
                let result = match &past {
                    Some(p) => scoped(&p.graph, &scope).execute(q).await?,
                    None => executor.execute(q).await?,
                };

                // If query has EXPORT clause, convert result to requested format
                if let Some(export) = export_clause {
                    crate::query::nql::executor::export::execute_export(&result, &export)
                } else {
                    Ok(NqlResult::Query(result))
                }
            }
            Statement::Add(add) => {
                let mut tx = self.begin_transaction().await?;
                let result = executor.execute_add(&add, &mut tx).await?;
                tx.commit().await?;
                Ok(NqlResult::Write(WriteResult::from_add(&result)))
            }
            Statement::Delete(del) => {
                let mut tx = self.begin_transaction().await?;
                let result = executor.execute_delete(&del, &mut tx).await?;
                tx.commit().await?;
                Ok(NqlResult::Write(WriteResult::from_delete(&result)))
            }
            Statement::Update(upd) => {
                let mut tx = self.begin_transaction().await?;
                let result = executor.execute_update(&upd, &mut tx).await?;
                tx.commit().await?;
                Ok(NqlResult::Write(WriteResult::from_update(&result)))
            }
            Statement::Upsert(ups) => Ok(NqlResult::Write(executor.execute_upsert(&ups).await?)),
            Statement::CreateIndex(idx) => {
                let what = if idx.unique { "Unique index" } else { "Index" };
                let name = executor.execute_create_index(idx).await?;
                Ok(NqlResult::Index(format!("{what} created: {name}")))
            }
            Statement::DropIndex(idx) => {
                let name = idx.index_name.clone();
                executor.execute_drop_index(idx).await?;
                Ok(NqlResult::Index(format!("Index dropped: {}", name)))
            }
            Statement::Explain(inner) => {
                let plan = match *inner {
                    Statement::Query(mut q) => match self.past_graph_for(&mut q).await? {
                        Some(p) => {
                            let plan = scoped(&p.graph, &scope).execute_explain(Statement::Query(q)).await?;
                            format!("{}\n{plan}", p.explain_line())
                        }
                        None => executor.execute_explain(Statement::Query(q)).await?,
                    },
                    other => executor.execute_explain(other).await?,
                };
                Ok(NqlResult::Explain(plan))
            }
            Statement::Profile(inner) => match *inner {
                Statement::Query(mut q) => {
                    // La materialización cuenta en `execution_ms`: es parte
                    // del coste de la consulta (el EXPLAIN no).
                    let materialize_started = Instant::now();
                    let past = self.past_graph_for(&mut q).await?;
                    let materialize = materialize_started.elapsed();
                    let past_executor = past.as_ref().map(|p| scoped(&p.graph, &scope));
                    let executor = past_executor.as_ref().unwrap_or(&executor);
                    let mut plan = executor
                        .execute_explain(Statement::Query(q.clone()))
                        .await?;
                    if let Some(p) = &past {
                        plan = format!("{}\n{plan}", p.explain_line());
                    }
                    let started = Instant::now();
                    let result = executor.execute(q).await?;
                    let execution_ms = (started.elapsed() + materialize).as_secs_f64() * 1000.0;
                    let path_metrics = executor.take_path_profile_value();
                    let path_query = path_metrics.is_some();

                    Ok(NqlResult::Profile(ProfileResult {
                        plan,
                        statement_type: "query".to_string(),
                        execution_ms,
                        rows_returned: result.len() as i64,
                        columns: result.columns.clone(),
                        path_query,
                        path_metrics,
                    }))
                }
                other => Err(NopalError::QueryExecutionError(format!(
                    "PROFILE only supports queries in F2, got {:?}",
                    other
                ))),
            },
            // Error y no un mensaje OK: hasta 0.9.3 respondían "not yet
            // available" como éxito y quien no leía el texto creía que el
            // sketch existía. No se implementan aquí porque un sketch vive en
            // un `SketchManager` con estado propio y `execute_statement` no
            // guarda estado entre llamadas.
            Statement::Sketch(_) => Err(NopalError::QueryExecutionError(
                "SKETCH is not supported by execute_statement/execute_nql; \
                 from Rust use nopaldb::query::SketchManager".into(),
            )),
            Statement::Commit(_) => Err(NopalError::QueryExecutionError(
                "COMMIT <sketch> is not supported by execute_statement/execute_nql; \
                 from Rust use nopaldb::query::SketchManager".into(),
            )),
        }
    }

    /// NQL `find … at timestamp <ts>` (#298): si la consulta lleva la
    /// cláusula, la quita y devuelve el grafo válido en `ts` materializado en
    /// memoria, donde corre el ejecutor normal (patrones, agregaciones,
    /// algoritmos, export). Las funciones que leen datos sin versión
    /// (vectores, texto completo, comunidades guardadas) son un error con
    /// nombre: responderían con el estado actual.
    ///
    /// Se descartó enseñar a cada lector del ejecutor a leer en un
    /// timestamp: son decenas de caminos (índices de etiqueta y propiedades,
    /// adyacencia en RAM, `GraphView` de los algoritmos) y uno olvidado
    /// devolvería el presente sin aviso. Materializar cuesta O(historia) por
    /// consulta, y EXPLAIN lo dice.
    async fn past_graph_for(&self, query: &mut crate::query::nql::parser::ast::Query) -> Result<Option<PastGraph>> {
        let Some(clause) = query.time_travel.take() else {
            return Ok(None);
        };
        crate::query::nql::validator::check_time_travel_query(query)?;
        let timestamp = clause.timestamp;
        let at = self.storage.graph_at(timestamp).await?;
        let (nodes, edges) = (at.nodes.len(), at.edges.len());
        let graph = Graph::in_memory().await?;
        // Sin avisos: es una copia del pasado, no una escritura del usuario.
        graph.add_nodes_batch_unwarned(at.nodes).await?;
        graph.add_edges_batch_unwarned(at.edges).await?;
        // `instanceof`/`subclassof` leen la taxonomía en memoria: sin
        // reconstruirla aquí darían `false` en el pasado sin aviso. Los
        // prefijos RDF (para nombrar clases como `prefijo:Local`) no tienen
        // versión, pero el import solo los añade: los actuales sirven.
        // Solo el import de Turtle escribe prefijos: sin `owl-import` no hay
        // catálogo que copiar, y la constante no existe.
        #[cfg(feature = "owl-import")]
        {
            use crate::storage::META_RDF_PREFIXES;
            if let Some(bytes) = self.storage.get_meta_bytes(META_RDF_PREFIXES).await? {
                graph.storage.put_meta_bytes(META_RDF_PREFIXES, &bytes).await?;
            }
        }
        #[cfg(feature = "reasoner")]
        graph.rebuild_taxonomy_from_graph().await?;
        // El tope de la unión es del grafo que consulta, no del perfil del
        // grafo materializado en memoria.
        graph.set_max_join_rows(self.max_join_rows());
        Ok(Some(PastGraph { graph, timestamp, nodes, edges }))
    }

    /// Ejecuta una consulta Cypher de solo lectura (feature `cypher`).
    ///
    /// La traduce a NQL con [`crate::query::cypher::to_nql`] y la ejecuta
    /// con [`Graph::execute_nql`]; lo que Cypher tiene y NQL no (escrituras,
    /// `OPTIONAL MATCH`, `WITH`, parámetros…) es un error que lo nombra.
    #[cfg(feature = "cypher")]
    pub async fn execute_cypher(&self, cypher: &str) -> Result<crate::query::nql::QueryResult> {
        self.execute_nql(&crate::query::cypher::to_nql(cypher)?).await
    }

    /// Execute NQL query string (backward-compatible, FIND queries only)
    ///
    /// For full statement support (ADD, DELETE, UPDATE, CREATE INDEX, etc.),
    /// use `execute_statement()` instead.
    pub async fn execute_nql(&self, query_string: &str) -> Result<crate::query::nql::QueryResult> {
        use crate::query::nql::{parse, Executor};
        use crate::query::nql::parser::ast::Statement;
        use crate::types::PropertyValue;

        let stmt = parse(query_string)?;

        match stmt {
            Statement::Query(mut q) => {
                let export_clause = q.export.clone();
                let past = self.past_graph_for(&mut q).await?;
                let executor = Executor::new(past.as_ref().map_or(self, |p| &p.graph));
                let result = executor.execute(q).await?;

                // Backward-compatible behavior: execute_nql can return export summaries
                // as a QueryResult when EXPORT is present.
                if let Some(export) = export_clause {
                    let exported = crate::query::nql::executor::export::execute_export(&result, &export)?;

                    if let crate::query::nql::NqlResult::Export { format, data, rows_exported } = exported {
                        use crate::query::nql::parser::ast::ExportFormat;
                        // Arrow y Parquet siempre van a archivo: `data` es la ruta.
                        let written_to = match (&export.format, export.options.get("path")) {
                            (ExportFormat::Arrow | ExportFormat::Parquet(_), _) => Some(data.clone()),
                            (_, Some(PropertyValue::String(path))) => Some(path.clone()),
                            _ => None,
                        };
                        if let Some(path) = written_to {
                            let mut qr = crate::query::nql::QueryResult::new(vec![
                                "format".to_string(),
                                "exported_to".to_string(),
                                "rows".to_string(),
                            ]);
                            let mut row = crate::query::nql::Row::new();
                            row.set("format", PropertyValue::String(format));
                            row.set("exported_to", PropertyValue::String(path));
                            row.set("rows", PropertyValue::Int(rows_exported as i64));
                            qr.add_row(row);
                            Ok(qr)
                        } else {
                            let mut qr = crate::query::nql::QueryResult::new(vec![
                                "format".to_string(),
                                "data".to_string(),
                            ]);
                            let mut row = crate::query::nql::Row::new();
                            row.set("format", PropertyValue::String(format));
                            row.set("data", PropertyValue::String(data));
                            qr.add_row(row);
                            Ok(qr)
                        }
                    } else {
                        Ok(result)
                    }
                } else {
                    Ok(result)
                }
            }
            Statement::Profile(_) => Err(NopalError::QueryExecutionError(
                "PROFILE is only available via execute_statement() in Path Queries F2".into()
            )),
            _ => {
                // For non-query statements, route through execute_statement
                // and extract the summary as a single-row result for compatibility
                let result = self.execute_statement(query_string).await?;
                let mut qr = crate::query::nql::QueryResult::new(vec!["result".to_string()]);
                let mut row = crate::query::nql::Row::new();
                row.set("result", crate::types::PropertyValue::String(result.summary()));
                qr.add_row(row);
                Ok(qr)
            }
        }
    }


    /// Elimina un nodo (y sus aristas)
    ///
    /// El borrado tiene timestamp MVCC propio, como `delete_edge`: cierra la
    /// versión vigente del nodo y la de cada arista que cae en cascada, así
    /// que `as_of` posterior ya no los ve y el anterior sí.
    pub async fn delete_node(&self, id: NodeId) -> Result<()> {
        let timestamp = self.next_logical_timestamp();
        self.delete_node_at(id, timestamp).await
    }

    /// Variante interna: elimina un nodo con timestamp MVCC explícito (el
    /// redo del WAL reaplica con el timestamp registrado, no con uno nuevo).
    pub(crate) async fn delete_node_at(&self, id: NodeId, timestamp: u64) -> Result<()> {
        self.submit_write(applier::WriteOp::DeleteNode { id, timestamp })
            .await
    }

    /// Aplicación física de DeleteNode. Solo el single-writer apply debe llamarla.
    ///
    /// Orden de purga DELIBERADO (supernodo-safe, F5 invariante 4):
    ///   1. Aristas incidentes por CHUNKS idempotentes de ≤
    ///      `DELETE_NODE_CHUNK_EDGES` aristas (≈10k mutaciones por
    ///      `apply_multi`): el registro `edges`, la clave O/I propia y el
    ///      ESPEJO del otro extremo van en el MISMO batch atómico. O(deg) sí,
    ///      transacción gigante no.
    ///   2. El índice de propiedades del nodo.
    ///   3. La entidad del nodo AL FINAL, con su versión MVCC cerrada en el
    ///      mismo lote (`Storage::delete_node_at`).
    ///
    /// Todas las versiones se cierran con `timestamp`, el del borrado: el
    /// del applier en el borrado directo, el de commit en una transacción y
    /// el registrado en el WAL durante el redo. Cada chunk cierra las
    /// versiones de SUS aristas en su propio lote, así que un crash
    /// intermedio no deja aristas borradas con la historia abierta.
    ///
    /// Un crash intermedio deja un nodo VÁLIDO con menos aristas — jamás
    /// adyacencia colgante, pares O/I rotos ni huérfanas del v1 (las claves
    /// del nodo se purgan del keyspace, no quedan "para siempre") — y
    /// re-ejecutar el delete retoma la purga donde quedó.
    async fn apply_delete_node(&self, id: NodeId, timestamp: u64) -> Result<()> {
        // Obtener nodo antes de borrar (si no existe: NodeNotFound, como antes)
        let node = self.get_node(id).await?;
        self.observe_node_delete(&node).await?;

        // 1. Purga de aristas por chunks, escaneando el DISCO (no la RAM):
        //    idempotente ante re-runs y completo aunque la RAM esté stale.
        //    La RAM del OTRO extremo se limpia por chunk (memoria acotada).
        //    Los tipos de lo purgado se acumulan para descontarlos del esquema.
        let mut purged_types: HashMap<u32, usize> = HashMap::new();
        loop {
            let purged = self
                .storage
                .purge_node_adjacency_chunk(id, DELETE_NODE_CHUNK_EDGES, timestamp)
                .await?;
            if purged.is_empty() {
                break;
            }

            let mut adj_out = self.adjacency_out.write().await;
            let mut adj_in = self.adjacency_in.write().await;
            for (is_out, etype, other, edge_id) in &purged {
                *purged_types.entry(*etype).or_insert(0) += 1;
                let map_entry = if *is_out {
                    // Arista saliente nuestra ⇒ limpiar la lista IN del target
                    adj_in.get_mut(other)
                } else {
                    // Arista entrante ⇒ limpiar la lista OUT del source
                    adj_out.get_mut(other)
                };
                if let Some(edges) = map_entry {
                    edges.retain(|e| e != edge_id);
                }
            }
        }

        self.observe_edges_purged(&purged_types).await;

        // 2. Índices: después de las aristas — mientras el nodo exista debe
        //    seguir siendo consultable por sus propiedades. Cubre el índice de
        //    propiedades Y los índices de usuario (hash/btree/full-text);
        //    estos últimos no se limpiaban, así que un nodo borrado seguía
        //    apareciendo en búsquedas de texto hasta reabrir la base.
        self.apply_retract_index_entries(&node.label, id, node.properties.iter(), None)
            .await?;

        // 3. Embeddings del nodo. No es solo higiene de espacio: el índice
        //    HNSW se reconstruye desde este keyspace, así que un vector
        //    huérfano RESUCITA al nodo borrado en la búsqueda vectorial.
        #[cfg(feature = "embeddings")]
        {
            let purged = self.storage.delete_node_embeddings(id).await?;
            // Sin índice HNSW no hay caché que limpiar.
            #[cfg(not(feature = "embeddings-index"))]
            let _ = purged;
            #[cfg(feature = "embeddings-index")]
            if purged > 0 {
                // Retirar el punto de cada índice en caché (tombstone): la
                // búsqueda deja de devolverlo sin reconstruir nada (#113).
                let cache = self.embedding_indices.read().await;
                for index in cache.values() {
                    index.write().unwrap_or_else(|e| e.into_inner()).remove(id);
                }
            }
        }

        // 4. La entidad, al final, cerrando su versión en el mismo lote.
        self.storage.delete_node_at(id, timestamp).await?;

        #[cfg(feature = "full-isolation")]
        self.mark_modified(id, self.next_timestamp.load(AtomicOrdering::SeqCst))
            .await?;

        // Limpiar las entradas RAM del propio nodo (al final, como siempre)
        let mut adj_out = self.adjacency_out.write().await;
        let mut adj_in = self.adjacency_in.write().await;

        adj_out.remove(&id);
        adj_in.remove(&id);

        self.bump_topology_version();

        Ok(())
    }

    /// Agrega una arista al grafo.
    ///
    /// Una propiedad llamada `id`, `type` o `edge_type` deja un
    /// `log::warn!` (ver [`reserved_keys`]).
    pub async fn add_edge(&self, edge: Edge) -> Result<EdgeId> {
        let mut reserved = reserved_keys::ReservedKeyWrites::new();
        reserved.note_edge(&edge);
        reserved.log();
        self.add_edge_unwarned(edge).await
    }

    /// [`Graph::add_edge`] sin el aviso de claves reservadas: para quien
    /// junta los avisos de toda una operación y los emite una vez.
    pub(crate) async fn add_edge_unwarned(&self, edge: Edge) -> Result<EdgeId> {
        let timestamp = self.next_logical_timestamp();
        self.add_edge_at(edge, timestamp).await
    }

    /// Variante interna: inserta arista con timestamp MVCC explícito (usado en commit de tx).
    /// Encola la aplicación física en el single-writer apply.
    pub(crate) async fn add_edge_at(&self, edge: Edge, timestamp: u64) -> Result<EdgeId> {
        let edge_id = edge.id;
        self.submit_write(applier::WriteOp::AddEdgeAt { edge, timestamp })
            .await?;
        Ok(edge_id)
    }

    /// Aplicación física de AddEdgeAt. Solo el single-writer apply debe llamarla.
    async fn apply_add_edge_at(&self, edge: Edge, timestamp: u64) -> Result<EdgeId> {
        let edge_id = edge.id;
        let source = edge.source;
        let target = edge.target;

        // Verificar que los nodos existen
        if !self.storage.node_exists(source).await? {
            return Err(NopalError::NodeNotFound(source.to_string()));
        }
        if !self.storage.node_exists(target).await? {
            return Err(NopalError::NodeNotFound(target.to_string()));
        }

        // Versión que deja la escritura (continúa la cadena de la arista). Si
        // ya hay una en `>= timestamp` — redo de algo ya aplicado — no se
        // toca nada: ni esquema, ni disco, ni RAM.
        let plan = self.storage.plan_edge_version(&edge, timestamp)?;
        if matches!(plan, crate::storage::EdgeVersionPlan::Superseded) {
            return Ok(edge_id);
        }

        // Tipo internado (corre bajo el write_gate: quien asigna ids está
        // serializado; para tipos ya vistos es lookup RAM O(1)).
        let etype_id = self.storage.intern_edge_type(&edge.edge_type)?;

        // ¿Ya estaba? Solo pasa en el redo del WAL (una arista aplicada
        // antes del crash) o si el llamador reutiliza un id. En disco los
        // puts son idempotentes; en RAM decide si se añade a la adyacencia.
        // Es UNA lectura puntual O(1), frente al `Vec::contains` O(grado)
        // por arista que había antes (#143: cuadrático en un supernodo). La
        // hace el observador del esquema, que necesita la arista vieja si la hay.
        let already_present = self.observe_edge_upsert(&edge).await?.is_some();

        // Registro de la arista (keyspace "edges"), sus DOS claves de
        // adyacencia (O y espejo I), su versión MVCC y la cota del reloj en
        // UN apply_multi atómico: jamás edges sin su adyacencia ni sin su
        // versión, ni a medias tras un crash. Antes eran cuatro commits
        // (ver `Storage::insert_edge_full`).
        self.storage.insert_edge_planned(&edge, etype_id, timestamp, plan)?;

        // Actualizar índices RAM.
        let mut adj_out = self.adjacency_out.write().await;
        let mut adj_in = self.adjacency_in.write().await;

        // Idempotente: el WAL replay puede re-aplicar una arista ya aplicada
        // antes de un crash; no debe duplicar la entrada de adyacencia. La
        // pregunta la respondió `edge_exists` arriba, en O(1).
        if !already_present {
            adj_out.entry(source).or_insert_with(Vec::new).push(edge_id);
            adj_in.entry(target).or_insert_with(Vec::new).push(edge_id);
        } else {
            adj_out.entry(source).or_insert_with(Vec::new);
            adj_in.entry(target).or_insert_with(Vec::new);
        }

        drop(adj_out);
        drop(adj_in);

        // Los endpoints cuentan como modificados para validación Serializable
        #[cfg(feature = "full-isolation")]
        {
            self.mark_modified(source, timestamp).await?;
            self.mark_modified(target, timestamp).await?;
        }

        self.bump_topology_version();

        Ok(edge_id)
    }

    /// Obtiene una arista por ID
    pub async fn get_edge(&self, id: EdgeId) -> Result<Edge> {
        self.storage.get_edge(id).await
    }

    /// Lectura puntual en lote de aristas; ver [`Self::get_nodes`].
    pub async fn get_edges(&self, ids: &[EdgeId]) -> Result<Vec<Option<Edge>>> {
        let mut out = Vec::with_capacity(ids.len());
        for &id in ids {
            match self.storage.get_edge(id).await {
                Ok(edge) => out.push(Some(edge)),
                Err(NopalError::EdgeNotFound(_)) => out.push(None),
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    /// Elimina una arista del grafo
    ///
    /// Elimina la arista del storage y actualiza los índices de adyacencia.
    ///
    /// # Arguments
    /// * `id` - ID de la arista a eliminar
    ///
    /// # Example
    /// ```no_run
    /// # use nopaldb::{Graph, Node, Edge};
    /// # async fn example() -> nopaldb::Result<()> {
    /// let graph = Graph::in_memory().await?;
    /// let a = graph.add_node(Node::new("Person")).await?;
    /// let b = graph.add_node(Node::new("Person")).await?;
    /// let edge = Edge::new(a, b, "KNOWS");
    /// let edge_id = graph.add_edge(edge).await?;
    ///
    /// // Eliminar la arista
    /// graph.delete_edge(edge_id).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn delete_edge(&self, id: EdgeId) -> Result<()> {
        let timestamp = self.next_logical_timestamp();
        self.delete_edge_at(id, timestamp).await
    }

    /// Variante interna: elimina arista con timestamp MVCC explícito (usado en commit de tx).
    /// Encola la aplicación física en el single-writer apply.
    pub(crate) async fn delete_edge_at(&self, id: EdgeId, timestamp: u64) -> Result<()> {
        self.submit_write(applier::WriteOp::DeleteEdgeAt { id, timestamp })
            .await
    }

    /// Aplicación física de DeleteEdgeAt. Solo el single-writer apply debe llamarla.
    async fn apply_delete_edge_at(&self, id: EdgeId, timestamp: u64) -> Result<()> {
        // 1. Obtener la arista para saber source/target
        let edge = self.get_edge(id).await?;
        self.observe_edge_delete(&edge).await?;
        let source = edge.source;
        let target = edge.target;

        // 2-3. Disco: registro "edges" + ambas claves O/I + cierre de la
        // versión MVCC (valid_to = timestamp) en UN apply_multi atómico
        // (espejo exacto del alta). Una arista sin versión (anterior al
        // versionado) se borra igual. El tipo ya está internado — la arista
        // entró por el path v2 — así que intern es lookup O(1).
        let etype_id = self.storage.intern_edge_type(&edge.edge_type)?;
        self.storage
            .remove_edge_closing_version(&edge, etype_id, timestamp)
            .await?;

        // 4. Actualizar índices RAM.
        let mut adj_out = self.adjacency_out.write().await;
        let mut adj_in = self.adjacency_in.write().await;

        if let Some(edges) = adj_out.get_mut(&source) {
            edges.retain(|&e| e != id);
        }
        if let Some(edges) = adj_in.get_mut(&target) {
            edges.retain(|&e| e != id);
        }

        drop(adj_out);
        drop(adj_in);

        #[cfg(feature = "full-isolation")]
        {
            self.mark_modified(source, timestamp).await?;
            self.mark_modified(target, timestamp).await?;
        }

        self.bump_topology_version();

        log::debug!("Deleted edge {} ({} -> {})", id, source, target);

        Ok(())
    }

    // ═════════════════════════════════════════════════════════
    // ✅ MÉTODOS DE EMBEDDINGS
    // ═════════════════════════════════════════════════════════

    /// Comprueba (sync, no-bloqueante) si existe un embedding para `node_id` y `model`.
    /// Útil para predicados WHERE en el executor NQL donde el contexto es síncrono.
    #[cfg(feature = "embeddings")]
    pub fn node_embedding_exists_sync(&self, node_id: NodeId, model: &str) -> bool {
        self.storage.node_embedding_exists_sync(node_id, model)
    }

    /// Comprueba (sync, estricta) si existe un embedding para `node_id` y `model`.
    ///
    /// Retorna error si el storage sigue ocupado tras los reintentos acotados.
    #[cfg(feature = "embeddings")]
    pub fn try_node_embedding_exists_sync(
        &self,
        node_id: NodeId,
        model: &str,
    ) -> std::result::Result<bool, NopalError> {
        self.storage.try_node_embedding_exists_sync(node_id, model)
    }

    /// Carga (sync, no-bloqueante) el embedding de `node_id` y `model`.
    #[cfg(feature = "embeddings")]
    pub fn get_node_embedding_sync(
        &self,
        node_id: NodeId,
        model: &str,
    ) -> std::result::Result<crate::embeddings::Embedding, NopalError> {
        self.storage.load_node_embedding_sync(node_id, model)
    }

    /// Comprueba (sync, estricta) si existe un embedding para `edge_id` y `model`.
    ///
    /// Retorna error si el storage sigue ocupado tras los reintentos acotados.
    #[cfg(feature = "embeddings")]
    pub fn try_edge_embedding_exists_sync(
        &self,
        edge_id: EdgeId,
        model: &str,
    ) -> std::result::Result<bool, NopalError> {
        self.storage.try_edge_embedding_exists_sync(edge_id, model)
    }

    /// Carga (sync, estricta) el embedding de `edge_id` y `model`.
    #[cfg(feature = "embeddings")]
    pub fn get_edge_embedding_sync(
        &self,
        edge_id: EdgeId,
        model: &str,
    ) -> std::result::Result<crate::embeddings::EdgeEmbedding, NopalError> {
        self.storage.load_edge_embedding_sync(edge_id, model)
    }

    /// Asigna un embedding a un nodo específico
    #[cfg(feature = "embeddings")]
    pub async fn add_node_embedding(&self, node_id: NodeId, vector: Vec<f32>, model: &str) -> std::result::Result<(), NopalError> {
        if !self.storage.node_exists(node_id).await? {
            return Err(NopalError::NodeNotFound(node_id.to_string()));
        }
        let embedding = crate::embeddings::Embedding::new(node_id, vector, model);
        self.storage.save_node_embedding(&embedding).await?;
        // El índice en caché se actualiza en sitio (#113). Antes se tiraba y la
        // siguiente búsqueda pagaba un rebuild O(N): 2.4 s con 10k vectores,
        // 103 s con 100k, por cada embedding nuevo. Sin índice en caché no hay
        // nada que hacer: se construirá completo en la primera búsqueda.
        #[cfg(feature = "embeddings-index")]
        {
            let cache = self.embedding_indices.read().await;
            if let Some(index) = cache.get(model) {
                let mut idx = index.write().unwrap_or_else(|e| e.into_inner());
                if idx.contains(node_id) {
                    // Actualización: el punto viejo queda como tombstone.
                    idx.remove(node_id);
                }
                idx.insert(node_id, embedding.vector.clone())?;
            }
        }
        Ok(())
    }

    /// Guarda un lote de embeddings de `model` de una vez (#175).
    ///
    /// Equivale a llamar [`Self::add_node_embedding`] por cada par, pero:
    ///
    /// - **valida todo antes de escribir nada:** el lote no puede estar
    ///   vacío de vectores, todos tienen la misma dimensión (y la del
    ///   índice del modelo si ya está en caché), ningún nodo se repite y
    ///   todos existen; si algo falla no se escribe ningún embedding;
    /// - **escribe en storage por bloques** de 10k en una transacción cada
    ///   uno, en vez de una por embedding;
    /// - **si el índice HNSW del modelo está en caché, inserta el lote en
    ///   paralelo** (`HnswIndex::insert_batch`) fuera del runtime async. Era
    ///   lo caro: de uno en uno, cada embedding costaba ~4 ms en un índice
    ///   de 10k y ~9 ms en uno de 100k (384 dims). Sin índice en caché no
    ///   hay nada que insertar: se construye en la primera búsqueda.
    ///
    /// Devuelve cuántos embeddings escribió.
    #[cfg(feature = "embeddings")]
    pub async fn add_node_embeddings(
        &self,
        model: &str,
        items: Vec<(NodeId, Vec<f32>)>,
    ) -> std::result::Result<usize, NopalError> {
        if items.is_empty() {
            return Ok(0);
        }
        let dimension = items[0].1.len();
        let mut seen = HashSet::with_capacity(items.len());
        for (i, (node_id, vector)) in items.iter().enumerate() {
            if vector.is_empty() {
                return Err(NopalError::custom(format!(
                    "add_node_embeddings: item {i} (node {node_id}) has an empty vector"
                )));
            }
            if vector.len() != dimension {
                return Err(NopalError::custom(format!(
                    "add_node_embeddings: item {i} (node {node_id}) has dimension {}, the batch has {dimension}",
                    vector.len()
                )));
            }
            if !seen.insert(*node_id) {
                return Err(NopalError::custom(format!(
                    "add_node_embeddings: node {node_id} appears twice in the batch (item {i})"
                )));
            }
        }
        #[cfg(feature = "embeddings-index")]
        let cached = self.embedding_indices.read().await.get(model).cloned();
        #[cfg(feature = "embeddings-index")]
        if let Some(index) = &cached {
            let index_dim = index.read().unwrap_or_else(|e| e.into_inner()).dimension();
            if index_dim != dimension {
                return Err(NopalError::custom(format!(
                    "add_node_embeddings: the batch has dimension {dimension}, the index of model '{model}' has {index_dim}"
                )));
            }
        }
        for (node_id, _) in &items {
            if !self.storage.node_exists(*node_id).await? {
                return Err(NopalError::NodeNotFound(node_id.to_string()));
            }
        }

        let embeddings: Vec<crate::embeddings::Embedding> = items
            .iter()
            .map(|(node_id, vector)| crate::embeddings::Embedding::new(*node_id, vector.clone(), model))
            .collect();
        self.storage.save_node_embeddings(&embeddings).await?;
        let written = items.len();

        #[cfg(feature = "embeddings-index")]
        if let Some(index) = cached {
            tokio::task::spawn_blocking(move || {
                index.write().unwrap_or_else(|e| e.into_inner()).insert_batch(items)
            })
            .await
            .map_err(|e| NopalError::custom(format!("add_node_embeddings: index insert task failed: {e}")))??;
        }
        Ok(written)
    }

    /// Estado del índice HNSW en caché para `model`; `None` si todavía no se
    /// construyó (se construye en la primera búsqueda).
    #[cfg(feature = "embeddings-index")]
    pub async fn embedding_index_stats(&self, model: &str) -> Option<EmbeddingIndexStats> {
        let cache = self.embedding_indices.read().await;
        let index = cache.get(model)?;
        let idx = index.read().unwrap_or_else(|e| e.into_inner());
        Some(EmbeddingIndexStats {
            model: model.to_string(),
            size: idx.len(),
            tombstones: idx.tombstones(),
            dimension: idx.dimension(),
            needs_rebuild: idx.needs_rebuild(),
            persisted: self.data_dir.is_some() && !idx.is_dirty(),
            loaded_from_disk_ms: idx.loaded_in().map(|d| d.as_millis() as u64),
        })
    }

    /// Obtiene el embedding de un nodo
    #[cfg(feature = "embeddings")]
    pub async fn get_node_embedding(&self, node_id: NodeId, model: &str) -> std::result::Result<crate::embeddings::Embedding, NopalError> {
        self.storage.load_node_embedding(node_id, model).await
    }

    /// Asigna un embedding a una arista específica.
    /// Retorna `EdgeNotFound` si la arista no existe.
    #[cfg(feature = "embeddings")]
    pub async fn add_edge_embedding(&self, edge_id: EdgeId, vector: Vec<f32>, model: &str) -> std::result::Result<(), NopalError> {
        // Verificar existencia consultando storage directamente
        self.storage.get_edge(edge_id).await
            .map_err(|_| NopalError::EdgeNotFound(edge_id.to_string()))?;
        let embedding = crate::embeddings::EdgeEmbedding::new(edge_id, vector, model);
        self.storage.save_edge_embedding(&embedding).await?;
        Ok(())
    }

    /// Obtiene el embedding de una arista.
    /// Retorna `Custom` si no se encontró el embedding para ese modelo.
    #[cfg(feature = "embeddings")]
    pub async fn get_edge_embedding(&self, edge_id: EdgeId, model: &str) -> std::result::Result<crate::embeddings::EdgeEmbedding, NopalError> {
        self.storage.load_edge_embedding(edge_id, model).await
    }

    // ───────────────────────────────────────────────────────────
    // E-8: PathReferenceEmbedding
    // ───────────────────────────────────────────────────────────

    /// Persiste una referencia de path embedding para comparacion con `path_embedding_similarity`.
    #[cfg(feature = "embeddings")]
    pub async fn add_path_reference_embedding(
        &self,
        name: String,
        node_model: String,
        edge_model: String,
        vector: Vec<f32>,
    ) -> Result<()> {
        let emb = crate::embeddings::PathReferenceEmbedding::new(name, node_model, edge_model, vector);
        emb.validate()?;
        self.storage.save_path_reference_embedding(&emb).await
    }

    /// Carga (sync) una referencia de path embedding por (name, node_model, edge_model).
    #[cfg(feature = "embeddings")]
    pub fn get_path_reference_embedding_sync(
        &self,
        name: &str,
        node_model: &str,
        edge_model: &str,
    ) -> Result<crate::embeddings::PathReferenceEmbedding> {
        self.storage.load_path_reference_embedding_sync(name, node_model, edge_model)
    }

    /// Carga (sync) todas las PathReferenceEmbedding para el par (node_model, edge_model).
    #[cfg(feature = "embeddings")]
    pub fn get_all_path_references_for_models_sync(
        &self,
        node_model: &str,
        edge_model: &str,
    ) -> Result<Vec<crate::embeddings::PathReferenceEmbedding>> {
        self.storage.load_all_path_references_for_models_sync(node_model, edge_model)
    }

    /// Construye un `HnswIndex` HNSW en RAM para todos los nodos que tienen
    /// un embedding del modelo `model` persistido.
    ///
    /// Usa `build_batch` con parallel_insert para construcción eficiente.
    /// Retorna error si no hay embeddings para ese modelo.
    ///
    /// El índice devuelto puede usarse directamente para llamar `search_knn`.
    /// No modifica el estado del grafo — construir el índice es responsabilidad
    /// del llamador (por ejemplo, guardarlo en un `Arc<RwLock<HnswIndex>>`).
    #[cfg(feature = "embeddings-index")]
    pub async fn build_embedding_index(
        &self,
        model: &str,
    ) -> std::result::Result<crate::embeddings::HnswIndex, NopalError> {
        let embeddings = self.storage.load_all_node_embeddings_for_model(model).await?;
        if embeddings.is_empty() {
            return Err(NopalError::custom(format!(
                "build_embedding_index: no embeddings found for model '{}'",
                model
            )));
        }
        let dimension = embeddings[0].vector.len();
        let vectors: Vec<(crate::types::NodeId, Vec<f32>)> = embeddings
            .into_iter()
            .map(|emb| (emb.node_id, emb.vector))
            .collect();
        let model_owned = model.to_string();
        // build_batch usa parallel_insert internamente — wrap en spawn_blocking
        // para no bloquear el runtime de Tokio.
        tokio::task::spawn_blocking(move || {
            crate::embeddings::HnswIndex::build_batch(vectors, model_owned, dimension)
        })
        .await
        .map_err(|e| NopalError::custom(format!("build_embedding_index join error: {e}")))?
    }

    /// Devuelve el índice HNSW para `model` desde la caché en memoria,
    /// construyéndolo desde storage si no existe todavía.
    ///
    /// Cada llamada subsecuente para el mismo `model` retorna el índice ya
    /// construido sin tocar el storage. Un embedding nuevo o actualizado se
    /// inserta en él (`add_node_embedding`); un nodo borrado se retira. Solo
    /// cuando los tombstones superan la fracción de rebuild
    /// ([`crate::embeddings::REBUILD_TOMBSTONE_RATIO`]) se reconstruye desde
    /// storage, aquí, antes de devolverlo.
    ///
    /// Leer: `index.read().unwrap().search_knn(..)`.
    #[cfg(feature = "embeddings-index")]
    pub async fn get_or_build_embedding_index(
        &self,
        model: &str,
    ) -> std::result::Result<SharedHnswIndex, NopalError> {
        // Ruta rápida: leer con read-lock
        {
            let cache = self.embedding_indices.read().await;
            if let Some(idx) = cache.get(model) {
                let stale = idx.read().unwrap_or_else(|e| e.into_inner()).needs_rebuild();
                if !stale {
                    return Ok(Arc::clone(idx));
                }
            }
        }
        // Cargar de disco o construir (costoso) fuera del lock
        let idx = self.load_or_build_embedding_index(model).await?;
        let arc: SharedHnswIndex = Arc::new(std::sync::RwLock::new(idx));
        // Escribir en caché con write-lock
        self.embedding_indices
            .write()
            .await
            .insert(model.to_string(), Arc::clone(&arc));
        Ok(arc)
    }

    /// Carga el índice de `model` desde `<data_dir>/hnsw/` si el dump
    /// describe exactamente los embeddings que hay en storage; si no hay
    /// dump, está desfasado o no pasa la verificación, lo construye desde
    /// storage y, si es persistible, lo escribe. Ver
    /// [`crate::embeddings::persistence`].
    #[cfg(feature = "embeddings-index")]
    async fn load_or_build_embedding_index(
        &self,
        model: &str,
    ) -> std::result::Result<crate::embeddings::HnswIndex, NopalError> {
        use crate::embeddings::persistence::{self, LoadOutcome};

        let Some(data_dir) = self.data_dir.clone() else {
            return self.build_embedding_index(model).await;
        };
        let storage = Arc::clone(&self.storage);
        let model_owned = model.to_string();
        let (outcome, digest_before) = tokio::task::spawn_blocking(move || {
            let digest = storage.node_embeddings_digest_for_model_sync(&model_owned)?;
            Ok::<_, NopalError>((persistence::load(&model_owned, &data_dir, &digest), digest))
        })
        .await
        .map_err(|e| NopalError::custom(format!("load_or_build_embedding_index join error: {e}")))??;

        match outcome {
            LoadOutcome::Loaded(idx) => {
                log::info!(
                    "HNSW '{}': cargado de disco ({} puntos, {} tombstones) en {:?}",
                    model,
                    idx.len(),
                    idx.tombstones(),
                    idx.loaded_in().unwrap_or_default()
                );
                return Ok(*idx);
            }
            LoadOutcome::Missing => {}
            LoadOutcome::Stale(why) => log::info!("HNSW '{}': dump desfasado, se reconstruye ({why})", model),
            LoadOutcome::Corrupt(why) => {
                log::warn!("HNSW '{}': dump inutilizable, se reconstruye ({why})", model)
            }
        }

        let mut idx = self.build_embedding_index(model).await?;
        // Solo se certifica el dump si nadie escribió embeddings mientras se
        // construía: la huella de después tiene que ser la de antes.
        if !self.is_read_only() && persistence::is_persistable(idx.len()) {
            let storage = Arc::clone(&self.storage);
            let model_owned = model.to_string();
            let data_dir = self.data_dir.clone().expect("data_dir comprobado arriba");
            idx = tokio::task::spawn_blocking(move || {
                match storage.node_embeddings_digest_for_model_sync(&model_owned) {
                    Ok(after) if after == digest_before => {
                        if let Err(e) = persistence::dump(&mut idx, &data_dir, after) {
                            log::warn!("HNSW '{}': no se pudo escribir el dump ({e}); se reintenta en close()", model_owned);
                        }
                    }
                    Ok(_) => log::info!(
                        "HNSW '{}': embeddings escritos durante la construcción; el dump se escribe en close()",
                        model_owned
                    ),
                    Err(e) => log::warn!("HNSW '{}': huella de embeddings falló ({e}); sin dump", model_owned),
                }
                idx
            })
            .await
            .map_err(|e| NopalError::custom(format!("load_or_build_embedding_index join error: {e}")))?;
        }
        Ok(idx)
    }

    /// Escribe a disco los índices HNSW cacheados que cambiaron desde su
    /// último dump (o que nunca se escribieron), para que el próximo `open`
    /// los cargue en vez de reconstruirlos. `close()` lo llama; conviene
    /// llamarlo a mano tras una carga masiva en un proceso de larga vida.
    ///
    /// Devuelve los modelos escritos. No hace nada en memoria, en
    /// solo-lectura, ni con índices bajo el umbral de persistencia (a esos
    /// les borra un dump viejo si lo hubiera). Si storage recibió embeddings
    /// que el índice no tiene, ese modelo se salta con un aviso: un dump que
    /// certifique un estado que no describe sería peor que ninguno.
    #[cfg(feature = "embeddings-index")]
    pub async fn persist_embedding_indices(&self) -> std::result::Result<Vec<String>, NopalError> {
        use crate::embeddings::persistence;

        let Some(data_dir) = self.data_dir.clone() else { return Ok(vec![]) };
        if self.is_read_only() {
            return Ok(vec![]);
        }
        let snapshot: Vec<(String, SharedHnswIndex)> = {
            let cache = self.embedding_indices.read().await;
            cache.iter().map(|(m, idx)| (m.clone(), Arc::clone(idx))).collect()
        };
        let mut written = Vec::new();
        for (model, shared) in snapshot {
            let storage = Arc::clone(&self.storage);
            let data_dir = data_dir.clone();
            let model_for_task = model.clone();
            let wrote = tokio::task::spawn_blocking(move || -> std::result::Result<bool, NopalError> {
                let mut idx = shared.write().unwrap_or_else(|e| e.into_inner());
                if !persistence::is_persistable(idx.len()) {
                    persistence::remove(&model_for_task, &data_dir)?;
                    return Ok(false);
                }
                if !idx.is_dirty() {
                    return Ok(false);
                }
                let digest = storage.node_embeddings_digest_for_model_sync(&model_for_task)?;
                if digest.count != idx.len() {
                    log::warn!(
                        "HNSW '{}': storage tiene {} embeddings y el índice {} puntos; no se escribe el dump",
                        model_for_task,
                        digest.count,
                        idx.len()
                    );
                    return Ok(false);
                }
                persistence::dump(&mut idx, &data_dir, digest)?;
                Ok(true)
            })
            .await
            .map_err(|e| NopalError::custom(format!("persist_embedding_indices join error: {e}")))??;
            if wrote {
                written.push(model);
            }
        }
        Ok(written)
    }

    /// Obtiene los vecinos de un nodo
    pub async fn neighbors(&self, node_id: NodeId, direction: Direction) -> Result<Vec<NodeId>> {
        let edge_ids = match direction {
            Direction::Outgoing => {
                let adj = self.adjacency_out.read().await;
                adj.get(&node_id).cloned().unwrap_or_default()
            }
            Direction::Incoming => {
                let adj = self.adjacency_in.read().await;
                adj.get(&node_id).cloned().unwrap_or_default()
            }
            Direction::Both => {
                let adj_out = self.adjacency_out.read().await;
                let adj_in = self.adjacency_in.read().await;

                let mut combined = adj_out.get(&node_id).cloned().unwrap_or_default();
                combined.extend(adj_in.get(&node_id).cloned().unwrap_or_default());
                combined
            }
        };

        // Obtener los nodos destino de cada arista
        let mut neighbors = Vec::new();
        for edge_id in edge_ids {
            let edge = self.get_edge(edge_id).await?;
            let neighbor = match direction {
                Direction::Outgoing => edge.target,
                Direction::Incoming => edge.source,
                Direction::Both => {
                    if edge.source == node_id {
                        edge.target
                    } else {
                        edge.source
                    }
                }
            };
            neighbors.push(neighbor);
        }

        Ok(neighbors)
    }

    /// Obtiene el grado de un nodo
    pub async fn degree(&self, node_id: NodeId, direction: Direction) -> Result<usize> {
        let count = match direction {
            Direction::Outgoing => {
                let adj = self.adjacency_out.read().await;
                adj.get(&node_id).map(|v| v.len()).unwrap_or(0)
            }
            Direction::Incoming => {
                let adj = self.adjacency_in.read().await;
                adj.get(&node_id).map(|v| v.len()).unwrap_or(0)
            }
            Direction::Both => {
                let adj_out = self.adjacency_out.read().await;
                let adj_in = self.adjacency_in.read().await;

                let out_degree = adj_out.get(&node_id).map(|v| v.len()).unwrap_or(0);
                let in_degree = adj_in.get(&node_id).map(|v| v.len()).unwrap_or(0);

                out_degree + in_degree
            }
        };

        Ok(count)
    }

    /// Obtiene todas las aristas de un nodo
    pub async fn edges_of(&self, node_id: NodeId, direction: Direction) -> Result<Vec<Edge>> {
        let edge_ids = match direction {
            Direction::Outgoing => {
                let adj = self.adjacency_out.read().await;
                adj.get(&node_id).cloned().unwrap_or_default()
            }
            Direction::Incoming => {
                let adj = self.adjacency_in.read().await;
                adj.get(&node_id).cloned().unwrap_or_default()
            }
            Direction::Both => {
                let adj_out = self.adjacency_out.read().await;
                let adj_in = self.adjacency_in.read().await;

                let mut combined = adj_out.get(&node_id).cloned().unwrap_or_default();
                combined.extend(adj_in.get(&node_id).cloned().unwrap_or_default());
                combined
            }
        };

        let mut edges = Vec::new();
        for edge_id in edge_ids {
            edges.push(self.get_edge(edge_id).await?);
        }

        Ok(edges)
    }

    /// Breadth-First Search desde un nodo inicial
    pub async fn bfs(
        &self,
        start: NodeId,
        config: TraversalConfig
    ) -> Result<TraversalResult> {
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        let mut result_nodes = Vec::new();
        let mut distances = Vec::new();
        let mut truncated = false;

        queue.push_back((start, 0));
        visited.insert(start);

        while let Some((current_id, depth)) = queue.pop_front() {
            if let Some(max_depth) = config.max_depth
                && depth > max_depth {
                truncated = true;
                continue;
            }

            if let Some(max_nodes) = config.max_nodes
                && result_nodes.len() >= max_nodes {
                truncated = true;
                break;
            }

            let current_node = self.get_node(current_id).await?;

            if let Some(ref filter) = config.filter
                && !filter(&current_node) {
                continue;
            }

            result_nodes.push(current_id);
            distances.push(depth);

            let neighbors = self.neighbors(current_id, config.direction).await?;

            for neighbor_id in neighbors {
                if !visited.contains(&neighbor_id) {
                    visited.insert(neighbor_id);
                    queue.push_back((neighbor_id, depth + 1));
                }
            }
        }

        Ok(TraversalResult {
            nodes: result_nodes,
            distances: Some(distances),
            path: None,
            completed: !truncated,
        })
    }

    /// Depth-First Search desde un nodo inicial
    pub async fn dfs(
        &self,
        start: NodeId,
        config: TraversalConfig,
    ) -> Result<TraversalResult> {
        let mut visited = HashSet::new();
        let mut result_nodes = Vec::new();
        let mut truncated = false;

        self.dfs_recursive(
            start,
            0,
            &config,
            &mut visited,
            &mut result_nodes,
            &mut truncated,
        ).await?;

        Ok(TraversalResult {
            nodes: result_nodes,
            distances: None,
            path: None,
            completed: !truncated,
        })
    }

    /// Helper recursivo para DFS. La recursión async necesita un future en
    /// caja: se escribe a mano (`Pin<Box<dyn Future + Send>>`) en vez de con
    /// la macro `async_recursion`, que generaba exactamente esto.
    fn dfs_recursive<'a>(
        &'a self,
        current_id: NodeId,
        depth: usize,
        config: &'a TraversalConfig,
        visited: &'a mut HashSet<NodeId>,
        result: &'a mut Vec<NodeId>,
        truncated: &'a mut bool,
    ) -> crate::query::nql::executor::operators::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if let Some(max_depth) = config.max_depth
                && depth > max_depth {
                *truncated = true;
                return Ok(());
            }

            if let Some(max_nodes) = config.max_nodes
                && result.len() >= max_nodes {
                *truncated = true;
                return Ok(());
            }

            if !visited.insert(current_id) {
                return Ok(());
            }

            let current_node = self.get_node(current_id).await?;

            if let Some(ref filter) = config.filter
                && !filter(&current_node) {
                return Ok(());
            }

            result.push(current_id);

            let neighbors = self.neighbors(current_id, config.direction).await?;

            for neighbor_id in neighbors {
                if !visited.contains(&neighbor_id) {
                    self.dfs_recursive(
                        neighbor_id,
                        depth + 1,
                        config,
                        visited,
                        result,
                        truncated,
                    ).await?;
                }
            }

            Ok(())
        })
    }

    /// Encuentra el camino más corto entre dos nodos (Dijkstra)
    pub async fn shortest_path(
        &self,
        start: NodeId,
        target: NodeId,
        config: TraversalConfig,
    ) -> Result<Option<TraversalResult>> {
        let mut distances: HashMap<NodeId, usize> = HashMap::new();
        let mut previous: HashMap<NodeId, NodeId> = HashMap::new();
        let mut heap = BinaryHeap::new();

        distances.insert(start, 0);
        heap.push(PathState { node_id: start, cost: 0 });

        while let Some(PathState { node_id, cost }) = heap.pop() {
            if node_id == target {
                let mut path = Vec::new();
                let mut current = target;

                while current != start {
                    path.push(current);
                    match previous.get(&current) {
                        Some(&prev) => current = prev,
                        None => break, // Broken path chain, return what we have
                    }
                }
                path.push(start);
                path.reverse();

                return Ok(Some(TraversalResult {
                    nodes: path.clone(),
                    distances: None,
                    path: Some(path),
                    completed: true,
                }));
            }

            if let Some(&dist) = distances.get(&node_id)
                && cost > dist {
                continue;
            }

            let neighbors = self.neighbors(node_id, config.direction).await?;

            for neighbor_id in neighbors {
                let next_cost = cost + 1;

                let is_better = distances
                    .get(&neighbor_id)
                    .map(|&current| next_cost < current)
                    .unwrap_or(true);

                if is_better {
                    distances.insert(neighbor_id, next_cost);
                    previous.insert(neighbor_id, node_id);
                    heap.push(PathState {
                        node_id: neighbor_id,
                        cost: next_cost,
                    });
                }
            }
        }

        Ok(None)
    }

    /// Crea un traverse builder desde este grafo
    pub fn traverse(&self, start: NodeId) -> crate::query::TraverseBuilder {
        crate::query::TraverseBuilder::new(Arc::new(self.clone()), start)
    }

    // Método para registrar modificación
    #[cfg(feature = "full-isolation")]
    pub(crate) async fn mark_modified(&self, node_id: NodeId, timestamp: u64) -> Result<()> {
        let mut last_mod = self.last_modified.write().await;
        last_mod.insert(node_id, timestamp);
        Ok(())
    }

    // Método para obtener timestamp de última modificación
    #[cfg(feature = "full-isolation")]
    pub(crate) async fn get_last_modified(&self, node_id: NodeId) -> Option<u64> {
        let last_mod = self.last_modified.read().await;
        last_mod.get(&node_id).copied()
    }


    /// Replay operaciones desde WAL (recovery)
    /// Redo idempotente de un upsert de nodo commiteado, reconstruyendo la
    /// cadena MVCC con el timestamp original del commit. Retorna true si
    /// aplicó algo.
    ///
    /// Es el MISMO camino que la escritura original (`apply_add_node` con el
    /// timestamp registrado), así que un `add_node` directo y un upsert
    /// transaccional dejan tras el redo exactamente la historia que habían
    /// mostrado. Hasta 0.10.0 el `add_node` directo no versionaba pero su
    /// redo sí: la misma escritura tenía historia tras un crash y no sin él.
    /// La guarda de idempotencia (la cadena ya tiene una versión en `>=
    /// commit_ts`) la aplica el propio apply; aquí se consulta antes solo
    /// para contar lo reaplicado.
    async fn replay_node_upsert(&self, node: Node, commit_ts: u64) -> Result<bool> {
        if matches!(
            self.storage.plan_node_version(&node, commit_ts)?,
            crate::storage::NodeVersionPlan::Superseded
        ) {
            return Ok(false);
        }
        self.add_node_internal(node, Some(commit_ts)).await?;
        Ok(true)
    }

    /// Redo de una reescritura de propiedades de una arista que ya existe
    /// (NQL `update (a)-[r]->(b) set r.x = …`, o `tx.add_edge` con un id
    /// existente). Sin esto el brazo `InsertEdge` del redo veía la arista
    /// presente y se saltaba el registro: el cambio commiteado se perdía.
    ///
    /// Solo re-aplica si los extremos y el tipo coinciden (misma adyacencia)
    /// y las propiedades difieren; mover una arista de extremos con el mismo
    /// id no es una operación soportada y se sigue saltando como antes. Se
    /// compara por contenido y no por timestamp: el alta de la arista en el
    /// mismo sufijo del WAL se re-aplica con un ts nuevo, posterior al del
    /// commit de la reescritura. Los registros se reproducen en orden de log,
    /// así que el último en ganar es el último commiteado.
    async fn replay_edge_property_update(&self, edge: &Edge, commit_ts: u64) -> Result<bool> {
        let Ok(current) = self.storage.get_edge(edge.id).await else {
            return Ok(false);
        };
        let same_shape = current.source == edge.source
            && current.target == edge.target
            && current.edge_type == edge.edge_type;
        if !same_shape || current.properties == edge.properties {
            return Ok(false);
        }
        self.add_edge_at(edge.clone(), commit_ts).await?;
        Ok(true)
    }

    /// Reproduce lo commiteado del WAL. Devuelve cuántas operaciones hubo
    /// que volver a aplicar (las ya aplicadas se saltan y no cuentan).
    async fn replay_wal(&self) -> Result<usize> {
        self.replaying.store(true, AtomicOrdering::Release);
        let out = self.replay_wal_inner().await;
        self.replaying.store(false, AtomicOrdering::Release);
        out
    }

    async fn replay_wal_inner(&self) -> Result<usize> {
        let operations = self.wal.get_replay_operations_with_ts().await?;

        // Marca de progreso (H4, #65): todo commit con ts ≤ marca ya quedó
        // totalmente aplicado — el redo solo procesa el sufijo posterior.
        // Sin la marca, las guardas heurísticas de cada brazo (DeleteNode
        // "si existe" vs InsertNode "por timestamp de historia") deciden de
        // forma inconsistente sobre mundos mixtos directo/tx y pueden borrar
        // datos commiteados. Las guardas se CONSERVAN como defensa para el
        // sufijo no marcado (crash post-apply/pre-marca) y para bases cuyo
        // WAL es previo a la marca (clave ausente → 0 → replay completo,
        // comportamiento histórico). Ver `META_WAL_APPLIED_UPTO` para el
        // descarte de la alternativa por posición en bytes.
        let applied_upto = self
            .storage
            .get_meta_u64(crate::storage::META_WAL_APPLIED_UPTO)
            .await?
            .unwrap_or(0);

        let mut replayed = 0;
        let mut max_commit_ts = 0u64;
        let total_operations = operations.len() as u64;
        let mut reporter = self.ops.reporter("wal_replay", Some(total_operations));

        for (i, (operation, commit_ts)) in operations.into_iter().enumerate() {
            reporter.tick(i as u64);
            max_commit_ts = max_commit_ts.max(commit_ts);
            if commit_ts <= applied_upto {
                continue;
            }
            match operation {
                WalRecord::InsertNode { node, .. } => {
                    // Redo con cadena MVCC: un crash post-WAL/pre-apply deja el
                    // nodo sin versión current, y un update commiteado no
                    // aplicado debe reconstruirse — no saltarse.
                    if self.replay_node_upsert(node, commit_ts).await? {
                        replayed += 1;
                    }
                }

                // Los brazos de borrado y de arista reaplican con el
                // timestamp REGISTRADO del commit, no con uno nuevo del
                // reloj: si no, la historia MVCC reconstruida tras un crash
                // tendría `valid_from`/`valid_to` distintos de los que el
                // commit ya había mostrado.
                WalRecord::DeleteNode { node_id, .. } => {
                    // Solo borrar si existe y su versión vigente es ANTERIOR
                    // al borrado: si es del mismo ts o posterior, el nodo se
                    // recreó después (o en el mismo commit, tras el borrado)
                    // y este borrado ya está aplicado. Con solo la guarda de
                    // existencia, repetir el log entero borraba el nodo
                    // recreado (0.10.1: ahora toda escritura versiona y la
                    // guarda puede mirar el timestamp).
                    if self.storage.node_exists(node_id).await?
                        && !self.storage.node_written_since(node_id, commit_ts)?
                    {
                        self.delete_node_at(node_id, commit_ts).await?;
                        replayed += 1;
                    }
                }

                WalRecord::InsertEdge { edge, .. } => {
                    // Solo insertar si no existe. El redo debe tolerar estado
                    // posterior que NO pasó por el WAL: un delete directo pudo
                    // eliminar los endpoints después del commit registrado —
                    // en ese caso la arista quedó superseded y se omite (si
                    // fallara, la base no abriría).
                    if !self.storage.edge_exists(edge.id).await? {
                        let endpoints_exist = self.storage.node_exists(edge.source).await?
                            && self.storage.node_exists(edge.target).await?;
                        if endpoints_exist {
                            self.add_edge_at(edge, commit_ts).await?;
                            replayed += 1;
                        } else {
                            log::debug!(
                                "WAL replay: skipping edge {} — endpoint(s) removed by later non-WAL writes",
                                edge.id
                            );
                        }
                    } else if self.replay_edge_property_update(&edge, commit_ts).await? {
                        replayed += 1;
                    }
                }

                WalRecord::DeleteEdge { edge_id, .. } => {
                    // Solo borrar si existe y no se re-escribió desde el
                    // borrado (misma guarda que DeleteNode).
                    if self.storage.edge_exists(edge_id).await?
                        && !self.storage.edge_written_since(edge_id, commit_ts)?
                    {
                        self.delete_edge_at(edge_id, commit_ts).await?;
                        replayed += 1;
                    }
                }

                WalRecord::UpdateNode { node_id: _, new_node, .. } => {
                    if self.replay_node_upsert(new_node, commit_ts).await? {
                        replayed += 1;
                    }
                }

                _ => {}
            }
        }

        // Al terminar, TODO lo commiteado del log está aplicado: fijar la
        // marca para que un segundo open no re-decida con heurísticas.
        if max_commit_ts > applied_upto {
            self.storage
                .put_meta_u64_max(crate::storage::META_WAL_APPLIED_UPTO, max_commit_ts)
                .await?;
        }

        reporter.finish(total_operations);
        log::info!("Replayed {} operations from WAL", replayed);

        Ok(replayed)
    }

    /// Busca nodos por propiedad (público para tests)
    pub async fn find_nodes_by_property(
        &self,
        property: &str,
        value: &PropertyValue,
    ) -> Result<Vec<NodeId>> {
        self.storage.get_nodes_by_property(property, value).await
    }

    /// Checkpoint: hace durable en el motor todo lo aplicado y vacía el WAL.
    ///
    /// Es la única ruta que trunca el WAL. El applier la invoca sola cuando
    /// el log supera `StorageOptions::wal_checkpoint_bytes` (#150), y
    /// `close()` al cerrar; llamarla a mano solo acorta el replay del próximo
    /// `open`. Toma el write gate: mientras corre no hay ningún lote entre
    /// "escrito en el WAL" y "aplicado en el motor", que es lo que hace
    /// seguro truncar (ver [`Self::checkpoint_locked`]).
    pub async fn checkpoint(&self) -> Result<()> {
        self.deny_if_read_only("checkpoint")?;
        let _gate = self.write_gate.lock().await;
        self.checkpoint_locked().await
    }

    /// Cuerpo del checkpoint. El llamador SOSTIENE el write gate.
    ///
    /// Orden, y por qué no se puede alterar:
    /// 1. relojes lógicos a storage (para que el flush de abajo los lleve);
    /// 2. `storage.flush()`: el motor hace durable todo lo aplicado (redb:
    ///    commit de la ventana + `Durability::Immediate`; sled: `flush`);
    /// 3. el WAL se vacía. Hasta 0.6.3 se truncaba SIN el paso 2: el motor
    ///    podía tener lo aplicado solo en memoria, y un apagón después del
    ///    truncado perdía escrituras confirmadas que ya no estaban en ningún
    ///    sitio. Bajo el gate no hay lote a medio aplicar, así que "todo lo
    ///    del WAL está en el motor" es cierto en el instante del flush.
    pub(crate) async fn checkpoint_locked(&self) -> Result<()> {
        log::info!("Creating checkpoint...");
        self.flush_indices().await?;
        self.persist_clocks().await?;
        // Esquema derivado: se persiste junto a los relojes si es válido; si
        // está sucio se retira el snapshot viejo (describía otro estado).
        // Bajo el gate no hay apply en vuelo entre "clonar" y "flush".
        if !self.is_read_only() {
            match self.schema_manager.snapshot_if_clean().await {
                Some(info) => {
                    let bytes = crate::schema::SchemaSnapshot::encode(&info)?;
                    self.storage.put_meta_bytes(crate::storage::META_SCHEMA_SNAPSHOT, &bytes).await?;
                    self.schema_snapshot_valid.store(true, AtomicOrdering::SeqCst);
                }
                None => {
                    self.storage.delete_meta(crate::storage::META_SCHEMA_SNAPSHOT).await?;
                    self.schema_snapshot_valid.store(false, AtomicOrdering::SeqCst);
                }
            }
        }
        self.storage.flush().await?;
        let active_txs: Vec<TransactionId> = {
            let map = self.active_tx_timestamps
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.keys().cloned().collect()
        };
        self.wal.restart_with_checkpoint(active_txs).await?;
        self.ops.note_checkpoint();
        log::info!("Checkpoint completed");
        Ok(())
    }

    /// Bytes del WAL en disco ahora mismo: lo que el próximo `open` tendría
    /// que reproducir si el proceso muriera ya. Vuelve a ~100 B tras cada
    /// checkpoint.
    pub async fn wal_bytes(&self) -> u64 {
        self.wal.size_bytes().await
    }

    /// Umbral del checkpoint automático (`StorageOptions::wal_checkpoint_bytes`).
    pub(crate) fn wal_checkpoint_bytes(&self) -> u64 {
        self.wal_checkpoint_bytes
    }

    /// Ejecuta garbage collection de versiones MVCC antiguas.
    ///
    /// Elimina versiones cerradas (`valid_to`) antes del corte efectivo y
    /// siempre mantiene al menos `min_versions_to_keep` versiones por nodo.
    /// El corte efectivo es el menor entre:
    ///
    /// - `cutoff_timestamp` (reloj LÓGICO, ver [`GCConfig::before_timestamp`]);
    /// - la traducción de `min_age_ms` ([`GCConfig::older_than_ms`] y
    ///   familia): el mayor timestamp lógico que la base puede probar que se
    ///   asignó hace al menos esa edad, con las marcas de reloj que registra
    ///   al persistir sus relojes (una por segundo como mucho, más una al
    ///   empezar cada GC). Conservadora: sin marcas tan viejas no borra nada;
    /// - con `use_active_horizon`, [`Graph::safe_gc_horizon`].
    ///
    /// Con borrados reales avanza el horizonte persistido
    /// ([`Graph::gc_horizon`]).
    ///
    /// [`GCConfig::before_timestamp`]: crate::mvcc::GCConfig::before_timestamp
    /// [`GCConfig::older_than_ms`]: crate::mvcc::GCConfig::older_than_ms
    ///
    /// # Example
    /// ```ignore
    /// use nopaldb::mvcc::GCConfig;
    ///
    /// // Eliminar versiones cerradas hace más de 7 días
    /// let config = GCConfig::older_than_days(7);
    /// let stats = graph.gc(config).await?;
    /// println!("Freed {} versions", stats.versions_deleted);
    ///
    /// // Eliminar todo lo cerrado antes de un timestamp lógico conocido
    /// let ts = graph.last_commit_timestamp();
    /// let stats = graph.gc(GCConfig::before_timestamp(ts).dry_run()).await?;
    /// println!("Would delete {} versions", stats.versions_deleted);
    /// ```
    pub async fn gc(&self, mut config: crate::mvcc::GCConfig) -> Result<crate::mvcc::GCStats> {
        // Si se pide usar el horizonte activo, limitamos el cutoff al mínimo
        // timestamp de todas las transacciones en vuelo para no borrar versiones
        // que alguna tx aún necesita.
        if config.use_active_horizon {
            let horizon = self.safe_gc_horizon();
            if config.cutoff_timestamp > horizon {
                config.cutoff_timestamp = horizon;
            }
        }

        // Corte por antigüedad: una marca fresca de "ahora" antes de
        // traducir, para que `older_than_ms(0)` signifique "todo lo cerrado
        // hasta este instante" aunque la última marca periódica tenga un
        // segundo. El reloj se persiste antes (contrato de la marca).
        if config.min_age_ms.is_some() && !self.is_read_only() {
            let ts = self.next_timestamp.load(AtomicOrdering::SeqCst);
            self.storage
                .put_meta_u64_max(crate::storage::META_NEXT_TIMESTAMP, ts)
                .await?;
            self.record_clock_mark(ts, true);
        }

        log::info!(
            "Starting MVCC garbage collection (cutoff: {}, min_age_ms: {:?}, keep: {}, dry_run: {})",
            config.cutoff_timestamp,
            config.min_age_ms,
            config.min_versions_to_keep,
            config.dry_run
        );

        // Single-writer apply: el GC hace read-modify-write sobre las listas
        // de versiones y no debe interlevarse con commits ni escrituras
        // directas. Costo asumido: los escritores esperan mientras dura el
        // ciclo de GC (usar max_nodes_per_cycle para acotarlo).
        let _gate = self.write_gate.lock().await;
        let stats = self.storage.gc_old_versions(&config).await?;
        self.ops.note_gc(GcRun {
            unix_ms: stats::unix_ms_now(),
            nodes_scanned: stats.nodes_scanned,
            versions_removed: stats.versions_deleted,
            bytes_freed: stats.bytes_freed,
            duration_ms: stats.duration_ms,
            dry_run: config.dry_run,
        });
        Ok(stats)
    }

    /// Ejecuta garbage collection con configuración por defecto: versiones
    /// cerradas hace más de 7 días, sin tocar lo que vea una transacción en
    /// vuelo ([`Graph::safe_gc_horizon`]).
    ///
    /// Hasta 0.9.4 tomaba `min(safe_gc_horizon(), now - 7 días en ms Unix)`:
    /// el segundo término, comparado con timestamps lógicos, siempre era el
    /// mayor, así que el corte real era el horizonte y borraba TODA la
    /// historia cerrada.
    pub async fn gc_default(&self) -> Result<crate::mvcc::GCStats> {
        self.gc(crate::mvcc::GCConfig::older_than_days(7).with_active_horizon())
            .await
    }

    /// Inicia GC automático en background.
    ///
    /// Si ya hay un scheduler activo, se detiene y se reemplaza.
    pub async fn start_auto_gc(&self, config: AutoGcConfig) -> Result<()> {
        if config.interval_secs == 0 {
            return Err(NopalError::custom("Auto GC interval_secs must be > 0"));
        }

        let _ = self.stop_auto_gc().await?;

        let (stop_tx, mut stop_rx) = watch::channel(false);
        let graph = self.clone();
        let runtime_cfg = config.clone();

        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(runtime_cfg.interval_secs));
            ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
            ticker.tick().await; // consume immediate first tick

            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        match graph.gc(runtime_cfg.gc_config.clone()).await {
                            Ok(stats) => {
                                log::info!(
                                    "Auto GC cycle complete: scanned={}, deleted={}, bytes_freed={}, duration_ms={}",
                                    stats.nodes_scanned,
                                    stats.versions_deleted,
                                    stats.bytes_freed,
                                    stats.duration_ms
                                );
                            }
                            Err(err) => {
                                log::warn!("Auto GC cycle failed: {}", err);
                            }
                        }
                    }
                    changed = stop_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        if *stop_rx.borrow() {
                            break;
                        }
                    }
                }
            }
        });

        {
            let mut tx_slot = self.auto_gc_stop_tx.lock().await;
            *tx_slot = Some(stop_tx);
        }
        {
            let mut task_slot = self.auto_gc_task.lock().await;
            *task_slot = Some(handle);
        }
        {
            let mut cfg_slot = self.auto_gc_config.write().await;
            *cfg_slot = Some(config);
        }

        Ok(())
    }

    /// Detiene GC automático si está activo.
    ///
    /// Retorna `true` si había scheduler activo.
    pub async fn stop_auto_gc(&self) -> Result<bool> {
        let tx_opt = {
            let mut tx_slot = self.auto_gc_stop_tx.lock().await;
            tx_slot.take()
        };

        let mut was_running = false;

        if let Some(tx) = tx_opt {
            was_running = true;
            let _ = tx.send(true);
        }

        let handle_opt = {
            let mut task_slot = self.auto_gc_task.lock().await;
            task_slot.take()
        };

        if let Some(handle) = handle_opt {
            was_running = true;
            if let Err(err) = handle.await {
                log::warn!("Auto GC task join error: {}", err);
            }
        }

        if was_running {
            let mut cfg_slot = self.auto_gc_config.write().await;
            *cfg_slot = None;
        }

        Ok(was_running)
    }

    /// Estado actual del scheduler de GC automático.
    pub async fn auto_gc_status(&self) -> AutoGcStatus {
        let running = {
            let task_slot = self.auto_gc_task.lock().await;
            task_slot
                .as_ref()
                .map(|handle| !handle.is_finished())
                .unwrap_or(false)
        };
        let config = self.auto_gc_config.read().await.clone();
        AutoGcStatus { running, config }
    }

    // ═════════════════════════════════════════════════════════
    // METODOS MVCC - TIME TRAVEL
    // ═════════════════════════════════════════════════════════

    /// Obtiene un snapshot del grafo en un timestamp LÓGICO (Datomic-style).
    /// Para "el estado de ahora" usar [`Graph::last_commit_timestamp`]; las
    /// lecturas siguen [`Graph::get_node_at`].
    pub fn as_of(&self, timestamp: u64) -> GraphSnapshot {
        GraphSnapshot {
            graph: self.clone(),
            timestamp,
        }
    }

    /// Obtiene el historial completo de un nodo
    pub async fn history(&self, node_id: NodeId) -> Result<Vec<VersionedNode>> {
        self.storage.get_node_history(node_id).await
    }

    /// Suelo de historia de un nodo: el timestamp lógico desde el que su
    /// historia es completa, o `None` si lo es desde su creación (salvo lo
    /// que borre el GC, ver [`Graph::gc_horizon`]).
    ///
    /// Solo lo tienen los nodos de una base anterior a 0.10.1 que se
    /// escribieron sin versión (`add_node` directo, `BulkLoader`, la
    /// importación Turtle) o cuya cadena quedó desincronizada o abierta tras
    /// borrarlos: la adopción del primer open con 0.10.1 les puso el suelo
    /// (sin copiar el registro: desde el suelo su versión es implícita, ver
    /// `storage::Stamp`), o les escribió la siguiente versión, o cerró la
    /// abierta, en ese timestamp. Persiste aunque luego tengan cadena. Por
    /// debajo, [`Graph::get_node_at`] contesta `HistoryUnavailable`.
    pub async fn history_floor(&self, node_id: NodeId) -> Result<Option<u64>> {
        self.storage.node_history_floor(node_id)
    }

    /// Suelo de historia de una arista; ver [`Graph::history_floor`].
    /// [`Graph::edge_history`] no lo aplica (devuelve las versiones que
    /// hay): por debajo del suelo esas versiones no cuentan el pasado.
    pub async fn edge_history_floor(&self, edge_id: EdgeId) -> Result<Option<u64>> {
        self.storage.edge_history_floor(edge_id)
    }

    /// Return all `NodeKind::Class` nodes that were valid at `timestamp`.
    ///
    /// Uses the MVCC version chain: a node is considered valid at `timestamp`
    /// if its `valid_from <= timestamp < valid_to` (or `valid_to` is None).
    /// Same answers as [`Graph::get_node_at`] per class: a class that did not
    /// exist at `timestamp` is left out, and one whose state then is unknown
    /// (below its history floor or the GC horizon, or without history) makes
    /// the whole call fail with `HistoryUnavailable` — silently dropping it
    /// would give an incomplete taxonomy that looks complete.
    ///
    /// Until 0.10.0 a class without history (the Turtle import wrote them
    /// with a direct `add_node`, which did not version) fell back to its
    /// current state whatever `timestamp` said. Since 0.10.1 every write
    /// versions and opening an older database adopts the unversioned ones,
    /// so the fallback is gone.
    ///
    /// Known limit: it starts from the CURRENT nodes, so a class deleted
    /// after `timestamp` is missing.
    #[cfg(feature = "reasoner")]
    pub async fn get_class_nodes_at(&self, timestamp: u64) -> Result<Vec<crate::types::Node>> {
        use crate::types::NodeKind;

        // Collect all node IDs from current storage.
        let all_current = self.storage.get_all_nodes().await?;

        let mut class_nodes = Vec::new();
        for current_node in &all_current {
            // Skip non-Class nodes quickly using the current state as a hint.
            // Nodes don't change kind after creation, so this is safe.
            if current_node.kind != NodeKind::Class {
                continue;
            }
            match self.get_node_at(current_node.id, timestamp).await {
                Ok(node) => class_nodes.push(node),
                // Created later, or deleted then. Until 0.9.4 this case fell
                // into the fallback and the class appeared in the past.
                Err(NopalError::NodeNotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }

        Ok(class_nodes)
    }

    /// Return all edges of `edge_type` that were valid at `timestamp`.
    ///
    /// Since edges currently lack MVCC versioning in NopalDB, this method
    /// returns all edges of the given type from the current storage.
    /// Future: wire edge version chains when implemented.
    #[cfg(feature = "reasoner")]
    pub async fn get_edges_of_type_at(
        &self,
        edge_type: &str,
        timestamp: u64,
    ) -> Result<Vec<crate::types::Edge>> {
        self.storage
            .get_versioned_edges_of_type_at(edge_type, timestamp)
            .await
    }

    /// Retorna el historial MVCC completo de una arista, de más antigua a más reciente.
    pub async fn edge_history(&self, id: EdgeId) -> Result<Vec<crate::mvcc::VersionedEdge>> {
        self.storage.get_edge_history(id).await
    }

    // ═══════════════════════════════════════════════════════════════════════
    // OWL/TURTLE IMPORT API
    // ═══════════════════════════════════════════════════════════════════════

    /// Import a Turtle/OWL source string into the graph.
    ///
    /// Delegates to `crate::rdf_owl::importer::import_turtle`, using the
    /// `IndexManager` to obtain/update the shared `TaxonomyIndex`.
    ///
    /// Returns an `ImportReport` with counts of classes, edges, and instances added.
    #[cfg(feature = "owl-import")]
    pub async fn import_turtle(
        &self,
        turtle_source: &str,
    ) -> Result<crate::rdf_owl::importer::ImportReport> {
        self.import_turtle_with(turtle_source, &Default::default()).await
    }

    /// [`Graph::import_turtle`] with options. With
    /// [`RdfImportOptions::replace`](crate::rdf_owl::importer::RdfImportOptions::replace)
    /// the document is the whole truth about the subjects it names: what an
    /// earlier import wrote on them and the document no longer says is
    /// removed, instead of kept.
    #[cfg(feature = "owl-import")]
    pub async fn import_turtle_with(
        &self,
        turtle_source: &str,
        options: &crate::rdf_owl::importer::RdfImportOptions,
    ) -> Result<crate::rdf_owl::importer::ImportReport> {
        let mut taxonomy = self.index_manager.get_or_create_taxonomy();
        let report =
            crate::rdf_owl::importer::import_turtle_with(self, &mut taxonomy, turtle_source, options).await?;
        self.index_manager.set_taxonomy(taxonomy).await;
        Ok(report)
    }

    /// Import a JSON-LD document: the same import as [`Graph::import_turtle`]
    /// (identity by IRI, idempotent, same report), from JSON-LD text.
    ///
    /// `context` is an optional, already composed JSON-LD context (an
    /// object, an array of them, or anything a `@context` may hold). It is
    /// applied before the document's own `@context`, so the document wins
    /// where both define a term. Nothing is fetched: a remote context, in
    /// either, is [`NopalError::RdfRemoteContext`] and nothing is written.
    /// A named graph (`@graph` next to an `@id`) is an error too.
    ///
    /// JSON-LD drops keys that map to no IRI; the import names them in
    /// `warnings` (see [`crate::rdf_owl`], "JSON-LD and YAML-LD").
    #[cfg(feature = "json-ld")]
    pub async fn import_jsonld(
        &self,
        source: &str,
        context: Option<&serde_json::Value>,
    ) -> Result<crate::rdf_owl::importer::ImportReport> {
        self.import_jsonld_with(source, context, &Default::default()).await
    }

    /// [`Graph::import_jsonld`] with options (see [`Graph::import_turtle_with`]).
    #[cfg(feature = "json-ld")]
    pub async fn import_jsonld_with(
        &self,
        source: &str,
        context: Option<&serde_json::Value>,
        options: &crate::rdf_owl::importer::RdfImportOptions,
    ) -> Result<crate::rdf_owl::importer::ImportReport> {
        let doc = crate::rdf_owl::jsonld::parse_jsonld(source, context)?;
        self.import_parsed_rdf(&doc, options).await
    }

    /// Import a YAML-LD document (YAML 1.2 written as JSON-LD, such as the
    /// frontmatter of a markdown file). Converted to JSON and imported as in
    /// [`Graph::import_jsonld`], with the same `context`. An unquoted `80` or
    /// `true` is a number or a boolean, as YAML says; quote it to keep text.
    #[cfg(feature = "json-ld")]
    pub async fn import_yamlld(
        &self,
        source: &str,
        context: Option<&serde_json::Value>,
    ) -> Result<crate::rdf_owl::importer::ImportReport> {
        self.import_yamlld_with(source, context, &Default::default()).await
    }

    /// [`Graph::import_yamlld`] with options (see [`Graph::import_turtle_with`]).
    #[cfg(feature = "json-ld")]
    pub async fn import_yamlld_with(
        &self,
        source: &str,
        context: Option<&serde_json::Value>,
        options: &crate::rdf_owl::importer::RdfImportOptions,
    ) -> Result<crate::rdf_owl::importer::ImportReport> {
        let doc = crate::rdf_owl::jsonld::parse_yamlld(source, context)?;
        self.import_parsed_rdf(&doc, options).await
    }

    #[cfg(feature = "json-ld")]
    async fn import_parsed_rdf(
        &self,
        doc: &crate::rdf_owl::importer::ParsedDocument,
        options: &crate::rdf_owl::importer::RdfImportOptions,
    ) -> Result<crate::rdf_owl::importer::ImportReport> {
        let mut taxonomy = self.index_manager.get_or_create_taxonomy();
        let report = crate::rdf_owl::importer::import_parsed(self, &mut taxonomy, doc, options).await?;
        self.index_manager.set_taxonomy(taxonomy).await;
        Ok(report)
    }

    /// Prefixes declared by the Turtle documents imported into this graph
    /// (`prefix → namespace IRI`), merged across imports with the latest
    /// declaration winning. Empty for a graph that never imported Turtle.
    #[cfg(feature = "owl-import")]
    pub async fn rdf_prefixes(&self) -> Result<std::collections::BTreeMap<String, String>> {
        use crate::storage::META_RDF_PREFIXES;
        match self.storage.get_meta_bytes(META_RDF_PREFIXES).await? {
            Some(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| NopalError::SerializationError(format!("catálogo de prefijos RDF ilegible: {e}"))),
            None => Ok(Default::default()),
        }
    }

    /// Merge a document's prefixes into the catalog. Later declarations win
    /// per prefix, which is what a reader of the exported Turtle expects.
    #[cfg(feature = "owl-import")]
    pub(crate) async fn merge_rdf_prefixes(
        &self,
        prefixes: &std::collections::BTreeMap<String, String>,
    ) -> Result<()> {
        use crate::storage::META_RDF_PREFIXES;
        let mut merged = self.rdf_prefixes().await?;
        let before = merged.clone();
        for (p, ns) in prefixes {
            merged.insert(p.clone(), ns.clone());
        }
        if merged != before {
            let bytes = serde_json::to_vec(&merged)
                .map_err(|e| NopalError::SerializationError(format!("catálogo de prefijos RDF: {e}")))?;
            self.storage.put_meta_bytes(META_RDF_PREFIXES, &bytes).await?;
        }
        Ok(())
    }

    /// Which data predicate each property key holds (`key → predicate IRI`),
    /// recorded by `import_turtle` since 0.11.2. A key is owned by the first
    /// predicate that wrote it; a second predicate with the same local name
    /// gets a qualified key (`vet:fecha`) instead of sharing it. The exporter
    /// reads it to write each property with its original predicate. Empty for
    /// a graph that never imported Turtle, and it knows nothing about imports
    /// made before 0.11.2.
    #[cfg(feature = "owl-import")]
    pub async fn rdf_properties(&self) -> Result<std::collections::BTreeMap<String, String>> {
        use crate::storage::META_RDF_PROPERTIES;
        match self.storage.get_meta_bytes(META_RDF_PROPERTIES).await? {
            Some(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| NopalError::SerializationError(format!("catálogo de propiedades RDF ilegible: {e}"))),
            None => Ok(Default::default()),
        }
    }

    /// Add keys to the property catalog. A key never changes owner: the
    /// importer only adds keys it claimed, so an existing entry is kept.
    #[cfg(feature = "owl-import")]
    pub(crate) async fn merge_rdf_properties(
        &self,
        properties: &std::collections::BTreeMap<String, String>,
    ) -> Result<()> {
        use crate::storage::META_RDF_PROPERTIES;
        let mut merged = self.rdf_properties().await?;
        let before = merged.len();
        for (k, iri) in properties {
            merged.entry(k.clone()).or_insert_with(|| iri.clone());
        }
        if merged.len() != before {
            let bytes = serde_json::to_vec(&merged)
                .map_err(|e| NopalError::SerializationError(format!("catálogo de propiedades RDF: {e}")))?;
            self.storage.put_meta_bytes(META_RDF_PROPERTIES, &bytes).await?;
        }
        Ok(())
    }

    /// Validate the graph against SHACL shapes written in Turtle.
    ///
    /// Returns the [`ValidationReport`](crate::shacl::ValidationReport)
    /// (violations with component, path and value) and the
    /// [`ShapesReport`](crate::shacl::ShapesReport): what was loaded and every
    /// `sh:*` term this validator does not check, with the reason. Empty
    /// `ignored` means the shapes apply in full. Malformed Turtle is an error
    /// with line and column. The graph is never modified.
    #[cfg(feature = "shacl")]
    pub async fn validate_shapes(
        &self,
        shapes_turtle: &str,
    ) -> Result<(crate::shacl::ValidationReport, crate::shacl::ShapesReport)> {
        let (validator, shapes) = crate::shacl::ShaclValidator::from_turtle(shapes_turtle)?;
        let report = validator.validate(self).await?;
        Ok((report, shapes))
    }

    /// [`Self::validate_shapes`] reading the shapes from a `.ttl` file.
    #[cfg(feature = "shacl")]
    pub async fn validate_shapes_file(
        &self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<(crate::shacl::ValidationReport, crate::shacl::ShapesReport)> {
        let source = read_text_file(path.as_ref()).await?;
        self.validate_shapes(&source).await
    }

    /// Rebuild the TaxonomyIndex from Class nodes and `subClassOf` edges stored in the graph.
    ///
    /// Called automatically by `open_with_options` when `NodeKind::Class` nodes are detected,
    /// so that `instanceOf` / `subClassOf` NQL predicates work across process boundaries
    /// (e.g. when the MCP server opens a DB previously populated by `import_turtle`).
    ///
    /// Idempotent: safe to call multiple times; always rebuilds from current graph state.
    #[cfg(feature = "reasoner")]
    pub(crate) async fn rebuild_taxonomy_from_graph(&self) -> Result<()> {
        use crate::types::NodeKind;

        let nodes = self.storage.get_all_nodes().await?;
        let class_nodes: Vec<_> = nodes.into_iter().filter(|n| n.kind == NodeKind::Class).collect();
        if class_nodes.is_empty() {
            return Ok(());
        }

        let mut tax = crate::index::TaxonomyIndex::new();
        let class_ids: std::collections::HashSet<NodeId> = class_nodes.iter().map(|n| n.id).collect();
        for node in &class_nodes {
            tax.register_class(node.id, &node.label);
            if let Some(crate::types::PropertyValue::String(iri)) = node.properties.get("iri") {
                tax.register_class_iri(node.id, iri);
            }
        }

        // Edges stored by importer as source=child, target=parent.
        // add_subclass(parent, child) wires the hierarchy correctly.
        //
        // Only Class→Class edges count (same rule as the reasoner). The Turtle
        // importer writes an edge per user predicate, so a `subClassOf`-named
        // edge between two individuals is data, not taxonomy; feeding it here
        // would poison every `instanceOf` answer on the next open.
        //
        // `instanceOf` edges (one per `rdf:type`, written by the importer) are
        // mirrored into the snapshot so the NQL predicate answers for every
        // type of an individual; only edges into a Class count.
        let edges = self.storage.get_all_edges().await?;
        for edge in &edges {
            if edge.edge_type == "subClassOf"
                && class_ids.contains(&edge.source)
                && class_ids.contains(&edge.target)
            {
                let _ = tax.add_subclass(edge.target, edge.source);
            } else if edge.edge_type == "instanceOf"
                && class_ids.contains(&edge.target)
                && !class_ids.contains(&edge.source)
            {
                tax.register_instance(edge.source, edge.target);
            }
        }

        #[cfg(feature = "owl-import")]
        tax.set_prefixes(self.rdf_prefixes().await?);

        self.index_manager.set_taxonomy(tax).await;
        Ok(())
    }

    /// Import a Turtle/OWL file from disk into the graph.
    ///
    /// Reads the file asynchronously and delegates to [`Self::import_turtle`].
    #[cfg(feature = "owl-import")]
    pub async fn import_owl_file(
        &self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<crate::rdf_owl::importer::ImportReport> {
        let source = read_text_file(path.as_ref()).await?;
        self.import_turtle(&source).await
    }

    /// Export the RDF content of the graph as Turtle: classes, the hierarchy,
    /// individuals with every type, every edge between exported nodes as an
    /// object property, and typed literals, under the prefixes the imported
    /// documents declared. Returns the text and an
    /// [`ExportReport`](crate::rdf_owl::exporter::ExportReport) that lists
    /// what could not be written (`skipped` empty = faithful export).
    ///
    /// Nodes without an `iri` property (ordinary NopalDB data) are not exported,
    /// so a mixed graph produces clean RDF. See [`crate::rdf_owl`] for the
    /// full contract.
    #[cfg(feature = "owl-import")]
    pub async fn export_turtle(&self) -> Result<crate::rdf_owl::exporter::TurtleExport> {
        crate::rdf_owl::exporter::export_turtle(self).await
    }

    /// Export the RDF content of the graph to a Turtle (.ttl) file.
    ///
    /// Delegates to [`Self::export_turtle`], writes the text to `path` and
    /// returns the report.
    #[cfg(feature = "owl-import")]
    pub async fn export_owl_file(
        &self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<crate::rdf_owl::exporter::ExportReport> {
        let export = self.export_turtle().await?;
        let path = path.as_ref().to_path_buf();
        tokio::task::spawn_blocking(move || std::fs::write(path, export.turtle))
            .await
            .map_err(|e| NopalError::Custom(format!("file write task failed: {e}")))?
            .map_err(NopalError::IoError)?;
        Ok(export.report)
    }

    /// Obtiene un nodo tal como era en el timestamp LÓGICO `timestamp` (el
    /// reloj de `valid_from`/`valid_to`; ver
    /// [`Graph::last_commit_timestamp`]), leyendo su cadena de versiones.
    ///
    /// Nunca contesta con el estado actual en lugar del histórico:
    ///
    /// - `timestamp` anterior al suelo de historia del nodo
    ///   ([`Graph::history_floor`]) ⇒ `HistoryUnavailable`: la base es
    ///   anterior a 0.10.1 y el nodo se escribió sin versión; la adopción al
    ///   abrir le puso el suelo, y antes de eso no se sabe si existía ni cómo
    ///   era;
    /// - nodo sin cadena con marca de nacimiento (cargado por el
    ///   `BulkLoader`) y `timestamp` anterior a ella ⇒ `NodeNotFound`;
    /// - versión válida en `timestamp` ⇒ esa versión, real o implícita (un
    ///   nodo sin cadena con marca es su registro desde la marca; tabla de
    ///   precedencia completa en `storage::Stamp`); se devuelve antes de
    ///   mirar el horizonte del GC, que nunca recoge una versión implícita;
    /// - `timestamp` anterior a [`Graph::gc_horizon`] y sin versión ⇒
    ///   `HistoryUnavailable` (la de entonces pudo borrarla el GC);
    /// - el nodo tiene historia pero ninguna versión válida en `timestamp`
    ///   (se creó después, o ya estaba borrado) ⇒ `NodeNotFound`;
    /// - el nodo existe hoy pero no tiene historia ⇒ `HistoryUnavailable`.
    ///   Desde 0.10.1 toda escritura versiona y la adopción versiona lo
    ///   anterior, así que solo queda un nodo escrito por un binario ≤ 0.10.0
    ///   DESPUÉS de la adopción (o con las primitivas de bajo nivel de
    ///   `Storage`): devolver su estado actual sería inventar el pasado;
    /// - no existe ni tiene historia ⇒ `NodeNotFound`.
    ///
    /// Hasta 0.9.4, cualquiera de los "no hay versión" caía al estado
    /// ACTUAL (un nodo creado después aparecía en el pasado; uno con
    /// historia recolectada mostraba sus valores de hoy). Se descartó
    /// conservar ese fallback para los nodos sin historia: es la misma
    /// respuesta inventada, solo que más frecuente.
    pub async fn get_node_at(&self, node_id: NodeId, timestamp: u64) -> Result<Node> {
        use crate::storage::NodeVersionAt;
        // `node_version_at` aplica la tabla de precedencia de las marcas
        // (`storage::Stamp`): suelo, versión implícita de un nodo sin cadena.
        // Lo que decide va ANTES del horizonte del GC: una versión implícita
        // es la vigente (el GC no la recoge) y un nodo sin cadena aún no
        // nacido no tuvo nada que recoger.
        let found = self.storage.node_version_at(node_id, timestamp).await?;
        match found {
            NodeVersionAt::Found(versioned) => {
                log::debug!(
                    "Found node {} at t={} (version {})",
                    node_id, timestamp, versioned.version
                );
                return Ok(versioned.node_data);
            }
            NodeVersionAt::NotBorn => {
                return Err(NopalError::NodeNotFound(format!(
                    "{node_id} (created after timestamp {timestamp})"
                )));
            }
            NodeVersionAt::Unknown(why) => return Err(NopalError::HistoryUnavailable(why)),
            NodeVersionAt::NotValidAt | NodeVersionAt::NoHistory => {}
        }
        let horizon = self.storage.gc_horizon()?;
        if timestamp < horizon {
            return Err(NopalError::HistoryUnavailable(format!(
                "node {node_id} at timestamp {timestamp}: older than the GC horizon \
                 ({horizon}); the version valid then may have been garbage-collected"
            )));
        }
        match found {
            NodeVersionAt::NotValidAt => Err(NopalError::NodeNotFound(format!(
                "{node_id} (no version valid at timestamp {timestamp})"
            ))),
            _ if self.storage.node_exists(node_id).await? => {
                Err(NopalError::HistoryUnavailable(format!(
                    "node {node_id} has no version history (written without a version, \
                     by a NopalDB older than 0.10.1 or a low-level Storage primitive), \
                     so its state at timestamp {timestamp} is unknown"
                )))
            }
            _ => Err(NopalError::NodeNotFound(node_id.to_string())),
        }
    }

    /// Obtiene un nodo estrictamente desde MVCC en un timestamp específico.
    /// No hace fallback al estado actual, para preservar semántica de snapshot isolation.
    ///
    /// Tras 0.9.4 [`Graph::get_node_at`] tampoco hace fallback; esta variante
    /// queda para las lecturas de snapshot de `Transaction`, que no
    /// distinguen el motivo del "no está" (errores crudos del storage).
    ///
    /// Aplica la misma tabla de precedencia de las marcas que
    /// [`Graph::get_node_at`] (`storage::Stamp`; vive en el storage), así que
    /// una transacción RepeatableRead/Serializable ve un nodo del
    /// `BulkLoader` por su versión implícita. Bajo un suelo devuelve
    /// `HistoryUnavailable`.
    pub async fn get_node_at_strict(&self, node_id: NodeId, timestamp: u64) -> Result<Node> {
        let versioned = self.storage.get_node_at_timestamp(node_id, timestamp).await?;
        Ok(versioned.node_data)
    }

    // ═════════════════════════════════════════════════════════
    // MÉTODOS PÚBLICOS PARA MVCC (para Transaction)
    // ═════════════════════════════════════════════════════════

    /// Verifica si un nodo existe (público para Transaction)
    pub async fn node_exists(&self, id: NodeId) -> Result<bool> {
        self.storage.node_exists(id).await
    }

    /// Obtiene versión actual de un nodo (público para Transaction)
    pub async fn get_current_version(&self, id: NodeId) -> Result<u64> {
        self.storage.get_current_version(id).await
    }

    /// Obtiene versión específica de un nodo (público para Transaction)
    pub async fn get_node_version(&self, id: NodeId, version: u64) -> Result<VersionedNode> {
        self.storage.get_node_version(id, version).await
    }

    /// Invalida versión actual (público para Transaction)
    pub async fn invalidate_current_version(&self, id: NodeId, timestamp: u64) -> Result<()> {
        self.storage.invalidate_current_version(id, timestamp).await
    }

    /// Inserta versión de nodo (público para Transaction)
    pub async fn insert_node_version(&self, versioned: &VersionedNode) -> Result<()> {
        self.storage.insert_node_version(versioned).await
    }

    /// Reconstruye la adyacencia (en memoria y persistida) desde las aristas,
    /// que son la fuente de verdad. Usado tras un crash recovery: los
    /// snapshots de adyacencia guardados pueden haber quedado stale.
    pub(crate) async fn rebuild_adjacency_from_edges(&self) -> Result<()> {
        let _gate = self.write_gate.lock().await;
        // rebuild_indices (v2) interna los tipos y REESCRIBE las claves de
        // adyacencia en disco él mismo; aquí solo se instala la RAM.
        let reporter = self.ops.reporter("adjacency_rebuild", None);
        let (out, inn) = self.storage.rebuild_indices().await?;
        reporter.finish(out.values().map(|v| v.len() as u64).sum());
        {
            let mut adj_out = self.adjacency_out.write().await;
            let mut adj_in = self.adjacency_in.write().await;
            *adj_out = out;
            *adj_in = inn;
        }
        self.bump_topology_version();
        Ok(())
    }

    /// Aplica el write-set COMPLETO de un commit transaccional. SOLO debe
    /// llamarse con el write-gate tomado (task del applier o fallback inline):
    /// usa exclusivamente cuerpos `apply_*` y storage directo — nada que
    /// re-entre al canal ni al gate.
    pub(crate) async fn apply_commit_set(
        &self,
        set: &applier::CommitSet,
        commit_timestamp: u64,
    ) -> Result<()> {
        // 1. Borrados de nodos
        for (node_id, _node) in &set.deleted_nodes {
            self.apply_delete_node(*node_id, commit_timestamp).await?;
            #[cfg(feature = "full-isolation")]
            self.mark_modified(*node_id, commit_timestamp).await?;
        }

        // 1b. Borrados de aristas. Un Err en cualquier paso del apply aborta
        //     el commit DEFINITIVAMENTE (#65): el applier escribe el registro
        //     Abort (backstop H3) y el redo salta el write-set — commit() con
        //     Err = abortado, nunca "reintentable". Solo un crash a MEDIO
        //     apply (sin Err ni ack) deja el caso "committed but
        //     unacknowledged" de docs/DURABILITY.md: ahí el redo sí completa
        //     el set en el próximo open.
        for (edge_id, _edge) in &set.deleted_edges {
            self.apply_delete_edge_at(*edge_id, commit_timestamp).await?;
        }

        // 2. Upserts de nodos: cadena MVCC en un batch atómico de storage.
        //    La clasificación update/create mira la EXISTENCIA DE LA CADENA
        //    MVCC, no el registro base (`entities`): un nodo de una base aún
        //    sin adoptar (escrito con `add_node` directo ≤ 0.10.0) existe en
        //    `entities` sin cadena, y clasificarlo como update reventaba con
        //    NodeNotFound en el primer commit que lo tocaba.
        // 2a. Retractar el índice ANTES de escribir las versiones nuevas: el
        //     write de abajo pisa el nodo viejo, y con él la única fuente de
        //     qué valores había que retirar. La inserción de los nuevos va al
        //     final (paso 4, una sola vez para todo el commit).
        let mut olds = Vec::with_capacity(set.pending_nodes.len());
        for node in &set.pending_nodes {
            let old = self.observe_node_upsert(node).await?;
            self.retract_overwritten_index_entries(old.as_ref(), node).await?;
            olds.push(old);
        }

        for (node, old) in set.pending_nodes.iter().zip(&olds) {
            // Mismo plan que la escritura directa y el redo
            // (`Storage::plan_node_version`): sin cadena → v1 con el ts del
            // commit; viva → se cierra y sigue v+1; cerrada (nodo borrado que
            // se recrea con el mismo id) → v+1 sin re-fechar el cierre.
            // `existed` es el registro previo (`olds`), no la cadena: un nodo
            // de una base aún sin adoptar puede tener registro sin cadena.
            let existed = old.is_some();
            match self.storage.plan_node_version(node, commit_timestamp)? {
                crate::storage::NodeVersionPlan::Write(write) => {
                    self.storage.commit_node_write(node, &write)?;
                }
                // El commit toma su ts bajo el gate, después de todo lo
                // aplicado: una versión en `>=` ese ts solo puede venir de un
                // redo que ya lo aplicó (`replay_wal` no pasa por aquí, pero
                // la guarda es la misma para todos los caminos).
                crate::storage::NodeVersionPlan::Superseded => {
                    log::warn!(
                        "commit {}: node {} already has a version at or after ts {}; not rewritten",
                        set.tx_id, node.id, commit_timestamp
                    );
                }
            }

            self.retire_old_label_entry(old.as_ref(), node).await?;

            // El registro del nodo ya lo escribió el batch atómico de arriba;
            // aquí solo falta la RAM (antes se reescribía `entities`, #143).
            self.register_node_in_ram(node.id, existed).await;

            #[cfg(feature = "full-isolation")]
            self.mark_modified(node.id, commit_timestamp).await?;
        }

        // 3. Aristas con el timestamp MVCC del commit
        for edge in &set.pending_edges {
            self.apply_add_edge_at(edge.clone(), commit_timestamp).await?;
        }

        // 4. Indexación de propiedades (una sola vez)
        for node in &set.pending_nodes {
            self.apply_index_node_properties(node).await?;
        }

        Ok(())
    }

    /// Get complete schema information
    ///
    /// # Example
    /// ```no_run
    /// # use nopaldb::Graph;
    /// # async fn example() -> nopaldb::Result<()> {
    /// let graph = Graph::in_memory().await?;
    /// let schema = graph.get_schema().await?;
    /// println!("Labels: {:?}", schema.node_labels);
    /// println!("Edge types: {:?}", schema.edge_types);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Desde 0.6.7 (#164) el esquema se mantiene por operación (cada alta,
    /// baja o sobrescritura de nodo o arista lo actualiza en O(propiedades))
    /// y se persiste en cada checkpoint, de donde `open` lo carga: esta
    /// lectura es O(1) salvo tras una recuperación de crash o en la primera
    /// apertura de una base anterior a 0.6.7, donde se reconstruye una vez
    /// recorriendo nodos y aristas. Las propiedades por etiqueta o tipo son
    /// un superconjunto (no se retiran al borrar); `rebuild_schema` es la
    /// reparación exacta. `schema_rebuild_count` dice cuántas
    /// reconstrucciones hubo en esta sesión.
    pub async fn get_schema(&self) -> Result<SchemaInfo> {
        self.schema_manager.get_info(self).await
    }

    /// Número de nodos. O(1) desde el esquema mantenido por operación; si el
    /// esquema está pendiente de reconstrucción cuenta las claves del storage
    /// sin deserializar (O(N)). Exacto en ambos casos.
    pub async fn node_count(&self) -> Result<usize> {
        if let Some((n, _)) = self.schema_manager.cached_totals().await {
            return Ok(n);
        }
        self.storage.count_nodes().await
    }

    /// Número de aristas; ver [`Graph::node_count`].
    pub async fn edge_count(&self) -> Result<usize> {
        if let Some((_, e)) = self.schema_manager.cached_totals().await {
            return Ok(e);
        }
        self.storage.count_edges().await
    }

    /// Reconstrucciones completas del esquema en esta sesión: 0 en una base
    /// con snapshot y escrituras normales; 1 tras una recuperación de crash o
    /// en la primera apertura de una base anterior a 0.6.7.
    pub fn schema_rebuild_count(&self) -> u64 {
        self.schema_manager.rebuild_count()
    }

    /// Get all unique node labels
    ///
    /// # Example
    /// ```no_run
    /// # use nopaldb::Graph;
    /// # async fn example() -> nopaldb::Result<()> {
    /// let graph = Graph::in_memory().await?;
    /// let labels = graph.get_labels().await?;
    /// for label in labels {
    ///     println!("Label: {}", label);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn get_labels(&self) -> Result<Vec<String>> {
        self.schema_manager.with_info(self, |s| s.node_labels.clone()).await
    }

    /// Get all unique edge types
    ///
    /// # Example
    /// ```no_run
    /// # use nopaldb::Graph;
    /// # async fn example() -> nopaldb::Result<()> {
    /// let graph = Graph::in_memory().await?;
    /// let types = graph.get_edge_types().await?;
    /// println!("Edge types: {:?}", types);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn get_edge_types(&self) -> Result<Vec<String>> {
        self.schema_manager.with_info(self, |s| s.edge_types.clone()).await
    }

    /// Get all properties for a specific node label
    ///
    /// # Arguments
    /// * `label` - The node label to query
    ///
    /// # Example
    /// ```no_run
    /// # use nopaldb::Graph;
    /// # async fn example() -> nopaldb::Result<()> {
    /// let graph = Graph::in_memory().await?;
    /// let props = graph.get_label_properties("Person").await?;
    /// println!("Person properties: {:?}", props);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn get_label_properties(&self, label: &str) -> Result<Vec<String>> {
        self.schema_manager
            .with_info(self, |s| {
                s.node_properties.get(label).map(|set| set.iter().cloned().collect()).unwrap_or_default()
            })
            .await
    }

    /// Get node count for a specific label
    ///
    /// Since 0.11.5 (#411) class nodes (`NodeKind::Class`) are not counted:
    /// after an RDF import the class `zoo:Felino` has the label `Felino`, like
    /// its instances, and this is the count of `(n:Felino)`, the instances.
    ///
    /// # Arguments
    /// * `label` - The node label to count
    ///
    /// # Example
    /// ```no_run
    /// # use nopaldb::Graph;
    /// # async fn example() -> nopaldb::Result<()> {
    /// let graph = Graph::in_memory().await?;
    /// let count = graph.get_label_count("Person").await?;
    /// println!("Total Person nodes: {}", count);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn get_label_count(&self, label: &str) -> Result<usize> {
        self.schema_manager.with_info(self, |s| s.instance_count(label)).await
    }

    /// Get all properties for a specific edge type
    ///
    /// # Arguments
    /// * `edge_type` - The edge type to query
    ///
    /// # Example
    /// ```no_run
    /// # use nopaldb::Graph;
    /// # async fn example() -> nopaldb::Result<()> {
    /// let graph = Graph::in_memory().await?;
    /// let props = graph.get_edge_type_properties("KNOWS").await?;
    /// println!("KNOWS properties: {:?}", props);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn get_edge_type_properties(&self, edge_type: &str) -> Result<Vec<String>> {
        self.schema_manager
            .with_info(self, |s| {
                s.edge_properties.get(edge_type).map(|set| set.iter().cloned().collect()).unwrap_or_default()
            })
            .await
    }

    /// Get edge count for a specific type
    ///
    /// # Arguments
    /// * `edge_type` - The edge type to count
    ///
    /// # Example
    /// ```no_run
    /// # use nopaldb::Graph;
    /// # async fn example() -> nopaldb::Result<()> {
    /// let graph = Graph::in_memory().await?;
    /// let count = graph.get_edge_type_count("KNOWS").await?;
    /// println!("Total KNOWS edges: {}", count);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn get_edge_type_count(&self, edge_type: &str) -> Result<usize> {
        self.schema_manager.with_info(self, |s| s.edge_counts.get(edge_type).copied().unwrap_or(0)).await
    }

    /// Force rebuild of schema cache
    ///
    /// Useful after bulk imports or major changes.
    ///
    /// # Example
    /// ```no_run
    /// # use nopaldb::Graph;
    /// # async fn example() -> nopaldb::Result<()> {
    /// let graph = Graph::in_memory().await?;
    /// graph.rebuild_schema().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn rebuild_schema(&self) -> Result<()> {
        self.schema_manager.rebuild(self, true).await
    }

    /// Mark schema as dirty (will be rebuilt on next access)
    pub fn invalidate_schema(&self) {
        self.schema_manager.mark_dirty();
    }


    #[doc(hidden)]
    pub fn konami(&self) {
        crate::easter_eggs::konami_code();
    }

    /// 🎬 Show NopalDB credits
    #[doc(hidden)]
    pub fn credits(&self) {
        crate::easter_eggs::show_credits();
    }

    /// 💡 Get a random fun fact about NopalDB
    #[doc(hidden)]
    pub fn fun_fact(&self) {
        crate::easter_eggs::fun_facts();
    }

    /// 💪 Get motivational message
    #[doc(hidden)]
    pub fn motivate(&self) -> &'static str {
        crate::easter_eggs::motivational_message()
    }


    #[cfg(feature = "analytics")]
    /// Export all nodes to Apache Arrow RecordBatch (columnar format)
    ///
    /// This enables:
    /// - SIMD-optimized analytics
    /// - Zero-copy to Python/PyTorch
    /// - Parquet file export
    /// - DuckDB/Polars integration
    ///
    /// # Example
    /// ```no_run
    /// # use nopaldb::Graph;
    /// # async fn example() -> nopaldb::Result<()> {
    /// let graph = Graph::in_memory().await?;
    ///
    /// // Export to Arrow
    /// let batch = graph.to_arrow().await?;
    /// println!("Exported {} nodes", batch.num_rows());
    /// # Ok(())
    /// # }
    /// ```
    pub async fn to_arrow(&self) -> Result<arrow::record_batch::RecordBatch> {
        let nodes = self.storage.get_all_nodes().await?;
        crate::arrow_export::nodes_to_arrow(&nodes)
    }

    #[cfg(feature = "analytics")]
    /// Export versioned nodes (history) to Arrow (MVCC + Arrow)
    ///
    /// # Example
    /// ```no_run
    /// # use nopaldb::Graph;
    /// # async fn example() -> nopaldb::Result<()> {
    /// let graph = Graph::in_memory().await?;
    ///
    /// // Export full history
    /// let batch = graph.history_to_arrow().await?;
    /// println!("Exported {} versions", batch.num_rows());
    /// # Ok(())
    /// # }
    /// ```
    pub async fn history_to_arrow(&self) -> Result<arrow::record_batch::RecordBatch> {
        // Get all versioned nodes from storage
        let nodes = self.storage.get_all_versioned_nodes().await?;

        if nodes.is_empty() {
            return Err(NopalError::Custom(
                "No versioned nodes found in database".into()
            ));
        }

        crate::arrow_export::versioned_nodes_to_arrow(&nodes)
    }

    #[cfg(feature = "analytics")]
    /// Export the nodes' **metadata** to a Parquet file: one row per node with
    /// `id`, `label` and `property_count`. No properties, edges, history or
    /// embeddings, so it is not a backup or a full graph export; for
    /// analytics with properties use [`Self::to_arrow_with_label`]. Read it
    /// back with [`Self::import_parquet`].
    ///
    /// Parquet provides:
    /// - Efficient compression (SNAPPY)
    /// - Fast columnar queries
    /// - Industry standard format
    ///
    /// # Example
    /// ```no_run
    /// # use nopaldb::Graph;
    /// # async fn example() -> nopaldb::Result<()> {
    /// let graph = Graph::open("./data").await?;
    ///
    /// // Export to Parquet
    /// graph.export_parquet("snapshot.parquet").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn export_parquet(
        &self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<()> {
        let batch = self.to_arrow().await?;
        crate::arrow_export::write_parquet(&batch, path)?;

        Ok(())
    }

    #[cfg(feature = "analytics")]
    /// Import the nodes of a metadata Parquet file, as written by
    /// [`Self::export_parquet`]: one row per node, with columns `id` (UUID
    /// text), `label` and, optionally, `property_count`.
    ///
    /// **Metadata only.** That export carries no properties, edges, history or
    /// embeddings, so neither does this import: it creates bare nodes with
    /// their id and label (`NodeKind::Individual`). It is not a backup or a
    /// graph roundtrip; see `docs/BACKUP_AND_READ_ONLY.md` for those.
    ///
    /// The whole file is validated **before anything is written**, and the
    /// nodes are written in one transaction, so it imports every row or none:
    /// - only the columns `id`, `label` and `property_count` are accepted;
    ///   any other column is an error, since it would be silently dropped;
    /// - `id` and `label` must be text without nulls; every `id` must be a
    ///   UUID, and none may repeat;
    /// - no `id` may already exist in the graph: importing a bare node over
    ///   it would erase its properties.
    ///
    /// A file without rows imports nothing and succeeds. Until 0.8.4 it read
    /// only the first batch of the file, wrote row by row
    /// outside a transaction (a bad row left the previous ones written), and
    /// overwrote existing nodes with an empty one.
    pub async fn import_parquet(
        &self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<()> {
        use arrow::array::{Array, StringArray};

        let batch = crate::arrow_export::read_parquet(&path)?;
        let invalid = |msg: String| NopalError::Custom(format!("import_parquet: {msg}"));

        const ACCEPTED: [&str; 3] = ["id", "label", "property_count"];
        let extra: Vec<String> = batch
            .schema()
            .fields()
            .iter()
            .map(|f| f.name().clone())
            .filter(|n| !ACCEPTED.contains(&n.as_str()))
            .collect();
        if !extra.is_empty() {
            return Err(invalid(format!(
                "unsupported columns {extra:?}: only `id`, `label` and `property_count` (the \
                 metadata export) are imported, and other columns would be lost"
            )));
        }
        let text_column = |name: &str| -> Result<&StringArray> {
            let col = batch
                .column_by_name(name)
                .ok_or_else(|| invalid(format!("missing column `{name}`")))?;
            let col = col
                .as_any()
                .downcast_ref::<StringArray>()
                .ok_or_else(|| invalid(format!("column `{name}` must be text (Utf8)")))?;
            if col.null_count() > 0 {
                return Err(invalid(format!("column `{name}` has {} null values", col.null_count())));
            }
            Ok(col)
        };
        let ids = text_column("id")?;
        let labels = text_column("label")?;

        let mut nodes = Vec::with_capacity(batch.num_rows());
        let mut seen = HashSet::with_capacity(batch.num_rows());
        for i in 0..batch.num_rows() {
            let raw = ids.value(i);
            let id: NodeId = raw
                .parse()
                .map_err(|_| invalid(format!("row {i}: `{raw}` is not a UUID")))?;
            if !seen.insert(id) {
                return Err(invalid(format!("row {i}: id {id} appears more than once")));
            }
            nodes.push(Node {
                id,
                label: labels.value(i).to_string(),
                properties: std::collections::HashMap::new(),
                kind: crate::types::NodeKind::Individual,
            });
        }

        let existing: Vec<NodeId> = {
            let mut out = Vec::new();
            for node in &nodes {
                if self.storage.get_node(node.id).await.is_ok() {
                    out.push(node.id);
                }
            }
            out
        };
        if !existing.is_empty() {
            let shown: Vec<String> = existing.iter().take(5).map(|id| id.to_string()).collect();
            return Err(invalid(format!(
                "{} ids already exist in the graph ({}{}); importing would replace those nodes \
                 with bare ones and erase their properties",
                existing.len(),
                shown.join(", "),
                if existing.len() > 5 { ", …" } else { "" }
            )));
        }

        // Todo o nada: una transacción (WAL, historia MVCC, índices y
        // esquema como cualquier escritura).
        let imported = nodes.len();
        if imported > 0 {
            let mut tx = self.begin_transaction().await?;
            for node in nodes {
                tx.add_node(node).await?;
            }
            tx.commit().await?;
        }
        log::info!("Imported {imported} nodes (id and label only) from Parquet: {:?}", path.as_ref());
        Ok(())
    }

    #[cfg(feature = "analytics")]
    /// Export nodes to Arrow with properties
    ///
    /// When label is provided, exports only nodes of that label with their properties.
    /// Otherwise, exports metadata only.
    pub async fn to_arrow_with_label(&self, label: Option<&str>) -> Result<arrow::record_batch::RecordBatch> {
        let nodes = self.storage.get_all_nodes().await?;

        if let Some(label_filter) = label {
            crate::arrow_export::nodes_to_arrow_with_properties(&nodes, Some(label_filter))
        } else {
            crate::arrow_export::nodes_to_arrow(&nodes)
        }
    }

    // ═══════════════════════════════════════════════════════════════════════
    // BULK LOAD API - High Performance Data Import
    // ═══════════════════════════════════════════════════════════════════════

    /// Crea un BulkLoader para importación masiva de datos.
    ///
    /// **USO RECOMENDADO** para cargar grandes volúmenes de datos (>10K registros).
    /// Es 100-1000x más rápido que insertar uno por uno.
    pub fn bulk_loader(&self, batch_size: usize) -> BulkLoader {
        BulkLoader::new(self.clone(), batch_size)
    }

    /// Inserta múltiples nodos en batch, con indexación de propiedades.
    ///
    /// Hasta 0.6.2 el bulk NO alimentaba `prop_idx_v2` ni los índices de
    /// usuario: un nodo cargado por `BulkLoader` era invisible para
    /// `find_nodes_by_property`, para el planner y, desde #151, para la
    /// búsqueda de identidad de `upsert_node` (que ya no recorre la base sino
    /// que consulta el índice): una carga masiva seguida de upserts habría
    /// duplicado cada nodo. Indexar aquí cuesta una escritura por propiedad,
    /// lo mismo que el camino directo; el ahorro que daba saltárselo no
    /// compensa una base cuyos índices no dicen la verdad.
    ///
    /// Las propiedades con nombre de clave reservada dejan un `log::warn!`
    /// por clave para todo el lote (ver [`reserved_keys`]).
    pub async fn add_nodes_batch(&self, nodes: Vec<Node>) -> Result<Vec<NodeId>> {
        let mut reserved = reserved_keys::ReservedKeyWrites::new();
        for node in &nodes {
            reserved.note_node(node);
        }
        reserved.log();
        self.add_nodes_batch_unwarned(nodes).await
    }

    /// [`Graph::add_nodes_batch`] sin el aviso de claves reservadas.
    pub(crate) async fn add_nodes_batch_unwarned(&self, nodes: Vec<Node>) -> Result<Vec<NodeId>> {
        // Single-writer apply: los lotes mutan adyacencia y no deben
        // interlevarse con otras aplicaciones físicas.
        let _gate = self.write_gate.lock().await;
        if nodes.is_empty() {
            return Ok(Vec::new());
        }
        // Before any write: a batch that breaks a unique index writes nothing.
        unique::UniqueBatch::default().admit(self, &[], &nodes).await?;

        // 0. Un lote puede pisar ids existentes (batch-upsert): retirar las
        //    entradas de índice que la sobrescritura invalida mientras el
        //    nodo viejo todavía está en storage (mismo orden que
        //    `apply_add_node`). Un id repetido DENTRO del lote: el "viejo" de
        //    la segunda ocurrencia es la primera (último gana), así el
        //    esquema no cuenta dos nodos.
        let mut seen: HashMap<NodeId, usize> = HashMap::with_capacity(nodes.len());
        let mut old_labels: Vec<(NodeId, String)> = Vec::new();
        // Ids sin registro en la base (lo dice la lectura del esquema, que ya
        // se hacía): candidatos a marca de nacimiento.
        let mut no_record: HashSet<NodeId> = HashSet::new();
        for (i, node) in nodes.iter().enumerate() {
            let old = match seen.insert(node.id, i) {
                Some(j) => {
                    self.schema_snapshot_invalidate().await?;
                    self.schema_manager
                        .apply(|s| s.apply_node_upsert(Some(&nodes[j]), node))
                        .await;
                    Some(nodes[j].clone())
                }
                None => {
                    let old = self.observe_node_upsert(node).await?;
                    if old.is_none() {
                        no_record.insert(node.id);
                    }
                    old
                }
            };
            self.retract_overwritten_index_entries(old.as_ref(), node).await?;
            if let Some(old) = old {
                old_labels.push((old.id, old.label));
            }
        }

        // 1. Batch insert en storage, con historia (0.10.1): UN timestamp
        //    lógico para todo el lote, tomado bajo el gate, y UN
        //    `apply_multi` con registros, etiquetas, historia y la cota del
        //    reloj. Un id NUEVO de verdad (sin registro, cadena ni marca)
        //    lleva solo su marca de nacimiento: su versión implícita es el
        //    registro, sin copiarlo en una v1 (ver `storage::Stamp`; la copia
        //    costaba +62 % de disco). Un id existente pasa por el plan
        //    versionado normal. Un id repetido en el lote escribe una sola
        //    vez, su última aparición (la que gana en `entities`): dos
        //    versiones del mismo nodo con el mismo ts no tendrían orden.
        //    Hasta 0.10.0 el bulk no versionaba ni avanzaba el reloj: lo
        //    cargado no existía para `as_of`/`get_node_at`.
        let timestamp = self.next_logical_timestamp();
        let finals: Vec<&Node> = nodes
            .iter()
            .enumerate()
            .filter(|(i, node)| seen[&node.id] == *i)
            .map(|(_, node)| node)
            .collect();
        let mut newborn = Vec::with_capacity(finals.len());
        for node in &finals {
            newborn.push(no_record.contains(&node.id) && self.storage.node_is_unborn(node.id)?);
        }
        self.storage.insert_nodes_batch_versioned(&finals, &newborn, timestamp).await?;
        let ids: Vec<NodeId> = nodes.iter().map(|n| n.id).collect();

        // 1a. Cambios de etiqueta (#207): retirar las entradas de etiquetas
        //     que el nodo ya no tiene, con la etiqueta final de cada id.
        for (id, old_label) in &old_labels {
            if nodes[seen[id]].label != *old_label {
                self.storage.remove_label_index_entry(old_label, *id).await?;
            }
        }

        // 1b. Índice de propiedades + índices de usuario, como toda escritura.
        for node in &nodes {
            self.apply_index_node_properties(node).await?;
        }

        // 2. Inicializar índices de adyacencia en memoria SOLO si el nodo es
        //    nuevo (H1, #65): un batch-upsert sobre un id existente no debe
        //    pisar sus aristas RAM con Vec::new() — mismo patrón que
        //    `apply_add_node`. En disco no hay nada que escribir (v2): un
        //    nodo sin aristas no tiene claves en el keyspace `adjacency` —
        //    ausencia == lista vacía.
        {
            let mut adj_out = self.adjacency_out.write().await;
            let mut adj_in = self.adjacency_in.write().await;

            for node in &nodes {
                adj_out.entry(node.id).or_default();
                adj_in.entry(node.id).or_default();
            }
        }

        self.bump_topology_version();
        self.note_bulk_write(timestamp).await;

        Ok(ids)
    }

    /// Tras un lote del bulk con timestamp `ts`: cuenta para
    /// [`Graph::last_commit_timestamp`] y persiste los relojes (con su marca
    /// pared → lógico para el GC por antigüedad), como el applier hace tras
    /// cada lote suyo. El lote ya llevó la cota del reloj en su
    /// `apply_multi`; esto es lo demás (best effort, como en el applier).
    async fn note_bulk_write(&self, ts: u64) {
        self.note_applied_write(ts);
        if let Err(e) = self.persist_clocks().await {
            log::warn!("bulk load: failed to persist logical clocks after batch: {}", e);
        }
    }

    /// Inserta múltiples aristas en batch.
    ///
    /// Como [`Graph::add_edge`], cada extremo debe existir: si falta alguno
    /// devuelve [`NopalError::NodeNotFound`] y no escribe ninguna arista del
    /// lote.
    ///
    /// Las propiedades con nombre de clave reservada dejan un `log::warn!`
    /// por clave para todo el lote (ver [`reserved_keys`]).
    pub async fn add_edges_batch(&self, edges: Vec<Edge>) -> Result<Vec<EdgeId>> {
        let mut reserved = reserved_keys::ReservedKeyWrites::new();
        for edge in &edges {
            reserved.note_edge(edge);
        }
        reserved.log();
        self.add_edges_batch_unwarned(edges).await
    }

    /// [`Graph::add_edges_batch`] sin el aviso de claves reservadas.
    pub(crate) async fn add_edges_batch_unwarned(&self, edges: Vec<Edge>) -> Result<Vec<EdgeId>> {
        // Single-writer apply: los lotes mutan adyacencia y no deben
        // interlevarse con otras aplicaciones físicas.
        let _gate = self.write_gate.lock().await;
        if edges.is_empty() {
            return Ok(Vec::new());
        }

        // Extremos: el mismo contrato que `apply_add_edge_at` (#485). Va
        // antes de todo, esquema incluido, para que un lote con un extremo
        // inexistente falle entero sin dejar rastro. Una lectura puntual por
        // extremo distinto del lote.
        let mut checked: HashSet<NodeId> = HashSet::with_capacity(edges.len());
        for edge in &edges {
            for id in [edge.source, edge.target] {
                if checked.insert(id) && !self.storage.node_exists(id).await? {
                    return Err(NopalError::NodeNotFound(id.to_string()));
                }
            }
        }

        // 0. Esquema: una `edge_exists` por arista (espejo de la lectura por
        //    nodo del bulk de nodos); un id repetido dentro del lote cuenta una
        //    vez. `is_new[i]` = primera aparición en el lote Y no existía en
        //    la base: las únicas que estrenan entrada en la adyacencia RAM.
        let mut seen: HashMap<EdgeId, usize> = HashMap::with_capacity(edges.len());
        let mut is_new = vec![false; edges.len()];
        let mut first_seen: HashMap<EdgeId, usize> = HashMap::with_capacity(edges.len());
        for (i, edge) in edges.iter().enumerate() {
            first_seen.entry(edge.id).or_insert(i);
            match seen.insert(edge.id, i) {
                Some(j) => {
                    self.schema_snapshot_invalidate().await?;
                    self.schema_manager
                        .apply(|s| s.apply_edge_upsert(Some(&edges[j]), edge))
                        .await;
                }
                None => {
                    is_new[i] = self.observe_edge_upsert(edge).await?.is_none();
                }
            }
        }

        // 1. Batch insert en storage: aristas + adyacencia v2 + historia
        //    (0.10.1) + cota del reloj en el MISMO apply_multi (murió el
        //    hueco histórico "el bulk no persiste adyacencia y depende de un
        //    flush_indices posterior"). Un timestamp por lote y una escritura
        //    por id (su última aparición), como el bulk de nodos: una arista
        //    nueva de verdad lleva solo su marca de nacimiento; una existente
        //    continúa su cadena.
        let timestamp = self.next_logical_timestamp();
        let mut finals: Vec<&Edge> = Vec::with_capacity(seen.len());
        let mut newborn = Vec::with_capacity(seen.len());
        for (i, edge) in edges.iter().enumerate() {
            if seen[&edge.id] != i {
                continue;
            }
            // `is_new` lo tiene la PRIMERA aparición: sin registro previo.
            let no_record = is_new[*first_seen.get(&edge.id).unwrap_or(&i)];
            newborn.push(no_record && self.storage.edge_is_unborn(edge.id)?);
            finals.push(edge);
        }
        self.storage.insert_edges_batch_versioned(&finals, &newborn, timestamp).await?;
        let ids: Vec<EdgeId> = edges.iter().map(|e| e.id).collect();

        // 2. Adyacencia en memoria: solo las aristas nuevas, como hace
        //    `apply_add_edge_at` con `already_present`. Hasta 0.6.6 se hacía
        //    `push` por cada arista del lote: un id repetido (en el lote o ya
        //    en la base) dejaba la arista dos veces en la lista de vecinos
        //    hasta reabrir (en disco son claves y no duplican).
        {
            let mut adj_out = self.adjacency_out.write().await;
            let mut adj_in = self.adjacency_in.write().await;

            for (edge, new) in edges.iter().zip(&is_new) {
                if *new {
                    adj_out.entry(edge.source).or_default().push(edge.id);
                    adj_in.entry(edge.target).or_default().push(edge.id);
                } else {
                    adj_out.entry(edge.source).or_default();
                    adj_in.entry(edge.target).or_default();
                }
            }
        }

        self.bump_topology_version();
        self.note_bulk_write(timestamp).await;

        Ok(ids)
    }

    /// Create an index on a label's property with default options.
    pub async fn create_index(
        &self,
        label: &str,
        property: &str,
        index_type: IndexType,
    ) -> Result<String> {
        self.create_index_with(label, property, index_type, crate::index::IndexOptions::default()).await
    }

    /// Create an index on a label's property. For a full-text index,
    /// `options.analyzer` chooses the language, stemming, stop words and
    /// accent folding (see [`crate::index::FullTextAnalyzer`]); the same
    /// analyzer is applied to every query against that index.
    pub async fn create_index_with(
        &self,
        label: &str,
        property: &str,
        index_type: IndexType,
        options: crate::index::IndexOptions,
    ) -> Result<String> {
        self.deny_if_read_only("create_index")?;
        log::info!("Creating index on {}.{}", label, property);

        // Step 1: Create index metadata
        let index_name = self.index_manager.create_index_with(label, property, index_type.clone(), options).await?;
        log::debug!("Index metadata created: {}", index_name);

        // Taxonomy indexes require a two-phase population (nodes then edges).
        if index_type == IndexType::Taxonomy {
            log::info!("Populating taxonomy index {} (label={}, edge_type={})", index_name, label, property);

            // Phase A: register Class nodes.
            let nodes = self.get_nodes_by_label(label).await?;
            let mut node_count = 0;
            for node in &nodes {
                self.index_manager
                    .insert(&index_name, crate::types::PropertyValue::String(node.label.clone()), node.id)
                    .await?;
                node_count += 1;
            }

            // Phase B: wire subClassOf edges.
            let all_edges = self.storage.get_all_edges().await?;
            let mut edge_count = 0;
            for edge in &all_edges {
                if edge.edge_type == property {
                    self.index_manager
                        .add_relationship(&index_name, edge.source, edge.target)
                        .await?;
                    edge_count += 1;
                }
            }

            log::info!("✅ Taxonomy index {}: {} nodes, {} edges", index_name, node_count, edge_count);
            return Ok(index_name);
        }

        // Step 2: Populate index with existing nodes (hash / btree / fulltext).
        log::info!("Populating index with existing nodes...");

        let nodes = self.get_nodes_by_label(label).await?;
        log::debug!("Found {} nodes with label {}", nodes.len(), label);

        let total_nodes = nodes.len() as u64;
        let mut reporter = self.ops.reporter("index_build", Some(total_nodes));
        let mut indexed_count = 0;
        for (i, node) in nodes.into_iter().enumerate() {
            reporter.tick(i as u64);
            if let Some(value) = node.properties.get(property) {
                self.index_manager
                    .insert(&index_name, value.clone(), node.id)
                    .await?;
                indexed_count += 1;
            }
        }
        // Un solo commit para toda la población (#178): antes era uno por
        // nodo, 16 min para 10k nodos en un índice full-text.
        self.index_manager.flush().await?;
        reporter.finish(total_nodes);

        log::info!("✅ Indexed {} nodes in {}", indexed_count, index_name);

        Ok(index_name)
    }
    /// Drop an index
    pub async fn drop_index(&self, index_name: &str) -> Result<()> {
        self.deny_if_read_only("drop_index")?;
        let was_unique = self.index_manager.unique_names().await.iter().any(|n| n == index_name);
        if !was_unique {
            return self.index_manager.drop_index(index_name).await;
        }
        let gate = self.write_gate();
        let _gate = gate.lock().await;
        self.index_manager.drop_index(index_name).await?;
        self.forget_unique_index().await
    }
    /// Reconstruye los índices de usuario desde `<dir>/indexes/metadata.bin`
    /// y los nodos actuales, exactamente como lo hace `Graph::open`. Devuelve
    /// cuántos índices quedaron cargados.
    ///
    /// Para quien copia una base con herramientas propias (no con
    /// `Storage::copy_database`, que ya lleva el catálogo, #152): tras poner
    /// `indexes/` en su sitio, esto los levanta sin cerrar y reabrir. Si el
    /// catálogo no existe no hay nada que reconstruir y devuelve 0: los
    /// índices se declaran con `create_index`, no se infieren.
    pub async fn rebuild_indexes(&self) -> Result<usize> {
        self.deny_if_read_only("rebuild_indexes")?;
        self.index_manager.load_indices(&self.storage).await?;
        Ok(self.index_manager.list_indexes().await.len())
    }

    /// List all indexes
    pub async fn list_indexes(&self) -> Vec<crate::index::IndexMetadata> {
        self.index_manager.list_indexes().await
    }
    /// Metadata plus, for a full-text index, its analyzer. `None` if no index
    /// has that name.
    pub async fn describe_index(&self, index_name: &str) -> Option<crate::index::IndexInfo> {
        self.index_manager.describe_index(index_name).await
    }

    /// El índice de `{label}.{property}` que EXPLAIN reporta para una
    /// igualdad: el de igualdad (hash o btree) que usa `find_nodes_indexed`,
    /// y si no hay, el full-text, para que el plan diga por qué no sirve en
    /// vez de "no existe índice".
    pub(crate) async fn equality_index_info(
        &self,
        label: &str,
        property: &str,
    ) -> Option<(String, Option<crate::index::IndexType>)> {
        let name = self.index_manager.find_index(label, property).await?;
        let ty = self
            .index_manager
            .get_metadata(&name)
            .await
            .map(|m| m.index_type);
        Some((name, ty))
    }
    /// The nodes of `label` whose `property` is equal to `value` by value,
    /// with NQL's `=` ([`PropertyValue::same_value`]): `3` finds `3` and
    /// `3.0`. Uses the equality index (hash or btree) of `label.property` if
    /// there is one, else a scan of the label. Until 0.11.19 the scan and the
    /// hash index compared by type and the btree index by value, so the
    /// answer depended on the index (#540).
    pub async fn find_nodes_indexed(
        &self,
        label: &str,
        property: &str,
        value: PropertyValue,
    ) -> Result<Vec<Node>> {
        // Un índice de igualdad (hash o btree); un full-text no responde a
        // `Equals` y antes hacía fallar la llamada en vez de caer al scan (#474).
        if let Some(index_name) = self.index_manager.find_equality_index(label, property).await {
            log::debug!("🚀 Using index: {}", index_name);
            let node_ids = self.index_manager
                .query(&index_name, &IndexQuery::Equals(value))
                .await?;

            // Cargar nodos desde storage
            let mut nodes = Vec::new();
            for node_id in node_ids {
                if let Ok(node)= self.get_node(node_id).await {
                    nodes.push(node);
                }
            }
            Ok(nodes)
        } else {
            // Fallback: full scan — filter by label and property value
            log::warn!("⚠️  No index for {}.{}, using full scan", label, property);
            let all_nodes = self.get_nodes_by_label(label).await?;
            let nodes = all_nodes.into_iter()
                .filter(|n| n.properties.get(property).is_some_and(|p| p.same_value(&value)))
                .collect();
            Ok(nodes)
        }
    }

    /// El índice de igualdad (hash o btree) de `label.property` y los ids de
    /// los nodos cuyo valor es [`PropertyValue::same_value`] que alguno de
    /// `values`, ordenados y sin repetir; `None` si no hay tal índice. Es la
    /// semilla del pipeline de patrones (#555): en orden de id, los nodos
    /// salen en el mismo orden que el scan de la etiqueta, que recorre las
    /// claves del almacenamiento. Los ids pueden incluir nodos que ya no
    /// tienen la etiqueta o el valor: quien los usa los vuelve a comprobar.
    pub(crate) async fn equality_seed_ids(
        &self,
        label: &str,
        property: &str,
        values: &[PropertyValue],
    ) -> Result<Option<(String, Vec<NodeId>)>> {
        let Some(index_name) = self.index_manager.find_equality_index(label, property).await else {
            return Ok(None);
        };
        let mut ids = Vec::new();
        for value in values {
            ids.extend(self.index_manager.query(&index_name, &IndexQuery::Equals(value.clone())).await?);
        }
        ids.sort_unstable();
        ids.dedup();
        Ok(Some((index_name, ids)))
    }

    /// `find_nodes_indexed` para `prop IN [v1, …, vn]`: n consultas de
    /// igualdad al índice (ids deduplicados, en orden de primera aparición)
    /// e hidratación por lectura puntual; sin índice, scan de la etiqueta
    /// con el predicado. Igualdad por valor, como `=` (#540): `1` es `1.0`.
    pub async fn find_nodes_indexed_in(
        &self,
        label: &str,
        property: &str,
        values: &[PropertyValue],
    ) -> Result<Vec<Node>> {
        if let Some(index_name) = self.index_manager.find_equality_index(label, property).await {
            let mut seen: HashSet<NodeId> = HashSet::new();
            let mut ids: Vec<NodeId> = Vec::new();
            for value in values {
                for id in self.index_manager.query(&index_name, &IndexQuery::Equals(value.clone())).await? {
                    if seen.insert(id) {
                        ids.push(id);
                    }
                }
            }
            Ok(self.get_nodes(&ids).await?.into_iter().flatten().collect())
        } else {
            log::warn!("⚠️  No index for {}.{}, using full scan", label, property);
            Ok(self
                .get_nodes_by_label(label)
                .await?
                .into_iter()
                .filter(|n| n.properties.get(property).is_some_and(|p| values.iter().any(|v| p.same_value(v))))
                .collect())
        }
    }

    /// Flush all pending data: indexes, the WAL and the storage engine.
    ///
    /// What it does **not** do: release the directory lock. The lock belongs
    /// to the storage engine and is released when the `Graph` is dropped
    /// (every clone of it), so to reopen the same path in this process let
    /// the value go out of scope or `drop(graph)` explicitly after `close()`.
    /// Reopening while the old value is still alive fails immediately with a
    /// message that says so. The Graph instance should not be used after
    /// calling close().
    ///
    /// # Example
    /// ```no_run
    /// # use nopaldb::Graph;
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let graph = Graph::open("my.db").await?;
    /// // ... use graph ...
    /// graph.close().await?;
    /// drop(graph);                          // releases the directory lock
    /// let graph = Graph::open("my.db").await?; // reopen in the same process
    /// # let _ = graph;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn close(&self) -> Result<()> {
        log::info!("🔒 Closing NopalDB database...");

        // 1. Índices: la adyacencia se persiste por operación (v2); el
        // full-text publica lo pendiente Y se esperan sus hilos de merge, que
        // seguían escribiendo segmentos después de que `close()` retornaba
        // (quien borraba el directorio justo después chocaba con ellos).
        self.index_manager.close().await?;
        log::debug!("  ✓ Indices flushed and closed (full-text merges joined)");

        // 2-3. Checkpoint: motor durable y WAL vacío, así el próximo open no
        // reproduce nada. En solo-lectura no hay nada que truncar ni que
        // hacer durable: solo el sync del WAL (no-op) y el flush de cortesía.
        if self.read_only_seal.is_none() {
            let _gate = self.write_gate.lock().await;
            // Base anterior a 0.6.7 (o tras un crash) que nunca leyó el
            // esquema: construirlo una vez aquí para que el checkpoint lo
            // persista y el próximo `open` arranque con él.
            if self.schema_manager.is_dirty() {
                self.schema_manager.rebuild_locked(self).await?;
            }
            self.checkpoint_locked().await?;
            log::debug!("  ✓ Checkpoint (engine durable, WAL truncated)");
        } else {
            self.wal.sync().await?;
            self.storage.flush().await?;
            log::debug!("  ✓ WAL synced, storage flushed (read-only)");
        }

        // 4. Índices HNSW con cambios → disco (caché derivada: si falla, el
        // próximo open reconstruye; no es motivo para que close() falle).
        #[cfg(feature = "embeddings-index")]
        match self.persist_embedding_indices().await {
            Ok(models) if !models.is_empty() => log::debug!("  ✓ HNSW persisted: {models:?}"),
            Ok(_) => {}
            Err(e) => log::warn!("  ✗ HNSW dump failed: {e}"),
        }

        log::info!("✅ Database closed successfully");
        Ok(())
    }

    /// Get graph statistics for query planning
    ///
    /// Returns statistics used by the query planner to make optimization decisions.
    pub async fn get_stats(&self) -> Result<GraphStats> {
        // Una sola lectura bajo el lock del esquema (hasta 0.6.6 clonaba el
        // esquema entero una vez por etiqueta).
        self.schema_manager
            .with_info(self, |schema| {
                let mut stats = GraphStats::new();
                stats.total_nodes = schema.total_nodes;
                stats.total_edges = schema.total_edges;
                // Sin los nodos de clase, como `get_label_count` (#411).
                stats.nodes_per_label =
                    schema.node_counts.keys().map(|l| (l.clone(), schema.instance_count(l))).collect();
                stats.edges_per_type = schema.edge_counts.clone();
                if stats.total_nodes > 0 {
                    stats.avg_degree = stats.total_edges as f64 / stats.total_nodes as f64;
                }
                // Estimate property cardinality. Simple heuristic: assume 50%
                // unique values (TODO: track it properly).
                for (label, count) in &schema.node_counts {
                    if let Some(props) = schema.node_properties.get(label) {
                        for prop in props {
                            stats.property_cardinality.insert(format!("{}_{}", label, prop), count / 2);
                        }
                    }
                }
                stats
            })
            .await
    }

    /// Estado operativo completo de la base en una sola llamada (#158): el
    /// grafo, con qué se abrió, el WAL y sus checkpoints, lo que pasó en el
    /// último `open` (registros leídos, operaciones reproducidas, duración
    /// por fase), los índices de usuario con tamaño y analizador, los índices
    /// HNSW en caché y el estado del GC. Es lo que hay que mirar cuando algo
    /// va lento o parece parado; ver `docs/OPERATIONS.md`.
    ///
    /// Barato: no recorre datos. Lee contadores que `open`, `checkpoint` y
    /// `gc` ya dejan anotados y el catálogo de índices en memoria. Para el
    /// planificador de consultas sigue existiendo [`Graph::get_stats`].
    pub async fn stats(&self) -> Result<StatsReport> {
        let planner = self.get_stats().await?;
        let graph = GraphSection {
            total_nodes: planner.total_nodes,
            total_edges: planner.total_edges,
            avg_degree: planner.avg_degree,
            nodes_per_label: planner.nodes_per_label.into_iter().collect(),
            edges_per_type: planner.edges_per_type.into_iter().collect(),
        };

        let storage = StorageSection {
            engine: self.storage.backend_name(),
            profile: match self.storage.profile() {
                crate::storage::StorageProfile::Default => "default",
                crate::storage::StorageProfile::Mobile => "mobile",
                crate::storage::StorageProfile::Server => "server",
            },
            data_dir: self.ops.data_dir.clone(),
            read_only: self.is_read_only(),
        };

        let last_checkpoint = self.ops.last_checkpoint_unix_ms.load(AtomicOrdering::Relaxed);
        let wal = WalSection {
            bytes: self.wal.size_bytes().await,
            checkpoint_threshold_bytes: self.wal_checkpoint_bytes,
            checkpoints_this_session: self.ops.checkpoints.load(AtomicOrdering::Relaxed),
            last_checkpoint_unix_ms: (last_checkpoint > 0).then_some(last_checkpoint),
            direct_write_durability: match self.direct_write_durability {
                crate::storage::DirectWriteDurability::ProcessCrash => "process_crash",
                crate::storage::DirectWriteDurability::Immediate => "immediate",
            },
        };

        // En memoria no hay `open`: la sección queda en ceros.
        let recovery = self.ops.recovery.get().cloned().unwrap_or_default();

        let mut indexes = Vec::new();
        for meta in self.index_manager.list_indexes().await {
            let analyzer = if meta.index_type == IndexType::FullText {
                self.index_manager
                    .describe_index(&meta.name)
                    .await
                    .and_then(|info| info.analyzer)
                    .map(|a| a.describe())
            } else {
                None
            };
            indexes.push(IndexSection {
                name: meta.name,
                label: meta.label,
                property: meta.property,
                kind: format!("{:?}", meta.index_type),
                unique: meta.unique,
                size: meta.size,
                analyzer,
            });
        }
        indexes.sort_by(|a, b| a.name.cmp(&b.name));

        #[allow(unused_mut)]
        let mut hnsw = Vec::new();
        #[cfg(feature = "embeddings-index")]
        {
            let models: Vec<String> = self.embedding_indices.read().await.keys().cloned().collect();
            for model in models {
                if let Some(st) = self.embedding_index_stats(&model).await {
                    hnsw.push(st);
                }
            }
            hnsw.sort_by(|a, b| a.model.cmp(&b.model));
        }

        let auto = self.auto_gc_status().await;
        let gc = GcSection {
            auto_running: auto.running,
            auto: auto.config.as_ref().map(GcAutoSummary::from),
            last_run: self.ops.last_gc.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            horizon: self.storage.gc_horizon()?,
        };

        Ok(StatsReport { graph, storage, wal, recovery, indexes, hnsw, gc })
    }

    /// Registra (o sustituye) el callback de progreso de las operaciones
    /// largas: replay del WAL y reconstrucciones al abrir (solo si el grafo
    /// se abrió con [`Graph::open_with_progress`]), `create_index`,
    /// `rebuild_property_index`, `upsert_batch` y `BulkLoader`. Recibe un
    /// [`Progress`] cada ~1000 ítems o ~250 ms, desde el hilo que hace el
    /// trabajo: debe ser barato y no bloquear. Los `log::info!` de siempre
    /// se mantienen; esto los complementa para quien no lee logs.
    ///
    /// Sin callback registrado el coste es una comparación por lote.
    pub fn set_progress_callback(&self, callback: ProgressCallback) {
        *self.ops.progress.write().unwrap_or_else(|e| e.into_inner()) = Some(callback);
    }

    /// Retira el callback de progreso, si lo había.
    pub fn clear_progress_callback(&self) {
        *self.ops.progress.write().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Máximo de filas que puede dar la unión de varios patrones de un
    /// `from` NQL (`from (a:X), (b:Y)`) antes de proyectar (#349). Una
    /// consulta que lo pasa falla con un error con nombre en vez de agotar
    /// la memoria: hoy cada fila combinada ocupa unos 2.5 KB.
    ///
    /// Por defecto 400 000 filas (~1 GB), 100 000 (~250 MB) con el perfil
    /// `Mobile`. Cuentan las filas que cumplen el `where`, en cada unión y
    /// en el orden del `from`: una condición se aplica en cuanto sus
    /// variables están ligadas, así que en `from (a), (b), (c) where a.k =
    /// c.k` la unión de `a` y `b` es el producto entero. Relacionar cada
    /// patrón con los anteriores es la forma de quedar por debajo; `order
    /// by` y `distinct` impiden cortar la unión en `limit`.
    pub fn max_join_rows(&self) -> usize {
        match self.ops.max_join_rows.load(AtomicOrdering::Relaxed) {
            0 => match self.storage.profile() {
                crate::storage::StorageProfile::Mobile => 100_000,
                _ => 400_000,
            },
            n => n,
        }
    }

    /// Cambia el tope de [`Graph::max_join_rows`] para este grafo y sus
    /// clones. `0` vuelve al valor del perfil.
    pub fn set_max_join_rows(&self, rows: usize) {
        self.ops.max_join_rows.store(rows, AtomicOrdering::Relaxed);
    }

    /// Create a query planner instance
    ///
    /// The planner can be used to analyze and optimize queries.
    ///
    /// # Example
    /// ```no_run
    /// # use nopaldb::Graph;
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let graph = Graph::open("my.db").await?;
    /// let planner = graph.create_planner().await?;
    ///
    /// // Use planner to choose best plan
    /// let plan = planner.choose_best_plan("Person", Some("email"), true);
    /// println!("Plan: {:?}", plan);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn create_planner(&self) -> Result<QueryPlanner> {
        let stats = self.get_stats().await?;
        Ok(QueryPlanner::new(stats))
    }

}

/// El grafo de una consulta `at timestamp`, materializado en memoria.
struct PastGraph {
    graph: Graph,
    timestamp: u64,
    nodes: usize,
    edges: usize,
}

impl PastGraph {
    /// La línea de EXPLAIN/PROFILE que dice qué se materializó.
    fn explain_line(&self) -> String {
        format!(
            "Time travel: graph materialized at timestamp {} ({} nodes, {} edges), reading the whole \
             history; the plan below runs on that copy",
            self.timestamp, self.nodes, self.edges
        )
    }
}

/// BulkLoader - Cargador de alto rendimiento para importación masiva
pub struct BulkLoader {
    graph: Graph,
    pending_nodes: Vec<Node>,
    pending_edges: Vec<Edge>,
    batch_size: usize,
    nodes_inserted: usize,
    edges_inserted: usize,
    start_time: std::time::Instant,
    /// Fase `bulk_load`: `done` = nodos + aristas escritos; `total` se
    /// desconoce hasta `finish`.
    progress: stats::ProgressReporter,
    /// Claves reservadas ya avisadas: una vez por clave en toda la carga.
    reserved: reserved_keys::ReservedKeyWrites,
}

/// Estadísticas de una operación de bulk load
#[derive(Debug, Clone)]
pub struct BulkLoadStats {
    pub nodes_inserted: usize,
    pub edges_inserted: usize,
    pub duration: std::time::Duration,
    pub nodes_per_second: f64,
}

impl BulkLoader {
    fn new(graph: Graph, batch_size: usize) -> Self {
        let progress = graph.ops.reporter("bulk_load", None);
        Self {
            graph,
            pending_nodes: Vec::with_capacity(batch_size),
            pending_edges: Vec::with_capacity(batch_size),
            batch_size,
            nodes_inserted: 0,
            edges_inserted: 0,
            start_time: std::time::Instant::now(),
            progress,
            reserved: reserved_keys::ReservedKeyWrites::new(),
        }
    }

    /// Agrega un nodo al buffer. Una propiedad llamada `id` o `label` deja
    /// un `log::warn!` la primera vez en la carga (ver [`reserved_keys`]).
    pub async fn add_node(&mut self, node: Node) -> Result<()> {
        let mut reserved = reserved_keys::ReservedKeyWrites::new();
        reserved.note_node(&node);
        self.reserved.absorb(&reserved).log();
        self.pending_nodes.push(node);
        if self.pending_nodes.len() >= self.batch_size {
            self.flush_nodes().await?;
        }
        Ok(())
    }

    /// Agrega una arista al buffer. Una propiedad llamada `id`, `type` o
    /// `edge_type` deja un `log::warn!` la primera vez en la carga.
    pub async fn add_edge(&mut self, edge: Edge) -> Result<()> {
        let mut reserved = reserved_keys::ReservedKeyWrites::new();
        reserved.note_edge(&edge);
        self.reserved.absorb(&reserved).log();
        self.pending_edges.push(edge);
        if self.pending_edges.len() >= self.batch_size {
            self.flush_edges().await?;
        }
        Ok(())
    }

    async fn flush_nodes(&mut self) -> Result<()> {
        if self.pending_nodes.is_empty() {
            return Ok(());
        }
        let nodes = std::mem::take(&mut self.pending_nodes);
        let count = nodes.len();
        self.graph.add_nodes_batch_unwarned(nodes).await?;
        self.nodes_inserted += count;
        self.progress.tick((self.nodes_inserted + self.edges_inserted) as u64);
        log::debug!("Flushed {} nodes (total: {})", count, self.nodes_inserted);
        Ok(())
    }

    async fn flush_edges(&mut self) -> Result<()> {
        if self.pending_edges.is_empty() {
            return Ok(());
        }
        // Los nodos del mismo cargador primero: `add_edges_batch` exige que
        // los extremos existan (#485) y el búfer de aristas puede llenarse
        // antes que el de nodos.
        self.flush_nodes().await?;
        let edges = std::mem::take(&mut self.pending_edges);
        let count = edges.len();
        self.graph.add_edges_batch_unwarned(edges).await?;
        self.edges_inserted += count;
        self.progress.tick((self.nodes_inserted + self.edges_inserted) as u64);
        log::debug!("Flushed {} edges (total: {})", count, self.edges_inserted);
        Ok(())
    }

    /// Finaliza la carga, insertando todos los pendientes.
    pub async fn finish(mut self) -> Result<BulkLoadStats> {
        self.flush_nodes().await?;
        self.flush_edges().await?;
        self.graph.flush_indices().await?;
        // Checkpoint durable del motor: lo cargado no queda a merced del
        // flusher periódico (hasta `flush_every_ms`) ni de un `close()`
        // que alguien tiene que acordarse de llamar (#143). Los lotes del
        // bulk no pasan por el WAL, así que este es su único fsync.
        self.graph.storage.flush().await?;
        self.progress.finish((self.nodes_inserted + self.edges_inserted) as u64);

        let duration = self.start_time.elapsed();
        let nodes_per_second = if duration.as_secs_f64() > 0.0 {
            self.nodes_inserted as f64 / duration.as_secs_f64()
        } else {
            0.0
        };

        Ok(BulkLoadStats {
            nodes_inserted: self.nodes_inserted,
            edges_inserted: self.edges_inserted,
            duration,
            nodes_per_second,
        })
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PropertyValue;

    #[tokio::test]
    async fn test_add_node() {
        let graph = Graph::in_memory().await.unwrap();

        let node = Node::new("Person")
            .with_property("name", PropertyValue::String("Alice".to_string()));

        let node_id = graph.add_node(node.clone()).await.unwrap();

        let retrieved = graph.get_node(node_id).await.unwrap();
        assert_eq!(retrieved.label, "Person");
    }

    #[tokio::test]
    async fn test_add_edge_and_neighbors() {
        let graph = Graph::in_memory().await.unwrap();

        let alice = Node::new("Person")
            .with_property("name", PropertyValue::String("Alice".to_string()));
        let bob = Node::new("Person")
            .with_property("name", PropertyValue::String("Bob".to_string()));

        let alice_id = graph.add_node(alice).await.unwrap();
        let bob_id = graph.add_node(bob).await.unwrap();

        let edge = Edge::new(alice_id, bob_id, "KNOWS");
        graph.add_edge(edge).await.unwrap();

        let neighbors = graph.neighbors(alice_id, Direction::Outgoing).await.unwrap();
        assert_eq!(neighbors.len(), 1);
        assert_eq!(neighbors[0], bob_id);

        let neighbors = graph.neighbors(bob_id, Direction::Incoming).await.unwrap();
        assert_eq!(neighbors.len(), 1);
        assert_eq!(neighbors[0], alice_id);
    }

    #[tokio::test]
    async fn test_degree() {
        let graph = Graph::in_memory().await.unwrap();

        let a = graph.add_node(Node::new("Node")).await.unwrap();
        let b = graph.add_node(Node::new("Node")).await.unwrap();
        let c = graph.add_node(Node::new("Node")).await.unwrap();

        graph.add_edge(Edge::new(a, b, "CONNECTS")).await.unwrap();
        graph.add_edge(Edge::new(a, c, "CONNECTS")).await.unwrap();

        let degree = graph.degree(a, Direction::Outgoing).await.unwrap();
        assert_eq!(degree, 2);

        let degree = graph.degree(b, Direction::Incoming).await.unwrap();
        assert_eq!(degree, 1);
    }
    #[tokio::test]
    async fn test_get_node_by_property() {
        let graph = Graph::in_memory().await.unwrap();

        // Add node with property
        let node = Node::new("Person")
            .with_property("name", PropertyValue::String("Alice".to_string()))
            .with_property("age", PropertyValue::Int(30));

        let node_id = graph.add_node(node).await.unwrap();

        // Get by property
        let retrieved = graph.get_node_by_property("name", "Alice").await.unwrap();
        assert_eq!(retrieved.id, node_id);

        // Non-existent property
        let result = graph.get_node_by_property("name", "Bob").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_delete_edge() {
        let graph = Graph::in_memory().await.unwrap();

        // Crear nodos
        let alice = Node::new("Person")
            .with_property("name", PropertyValue::String("Alice".to_string()));
        let bob = Node::new("Person")
            .with_property("name", PropertyValue::String("Bob".to_string()));

        let alice_id = graph.add_node(alice).await.unwrap();
        let bob_id = graph.add_node(bob).await.unwrap();

        // Crear arista
        let edge = Edge::new(alice_id, bob_id, "KNOWS");
        let edge_id = edge.id;
        graph.add_edge(edge).await.unwrap();

        // Verificar que la arista existe
        assert!(graph.get_edge(edge_id).await.is_ok());
        assert_eq!(graph.degree(alice_id, Direction::Outgoing).await.unwrap(), 1);
        assert_eq!(graph.degree(bob_id, Direction::Incoming).await.unwrap(), 1);

        // Eliminar arista
        graph.delete_edge(edge_id).await.unwrap();

        // Verificar que la arista ya no existe
        assert!(graph.get_edge(edge_id).await.is_err());
        assert_eq!(graph.degree(alice_id, Direction::Outgoing).await.unwrap(), 0);
        assert_eq!(graph.degree(bob_id, Direction::Incoming).await.unwrap(), 0);

        // Los nodos deben seguir existiendo
        assert!(graph.get_node(alice_id).await.is_ok());
        assert!(graph.get_node(bob_id).await.is_ok());
    }

    #[tokio::test]
    async fn test_delete_edge_not_found() {
        let graph = Graph::in_memory().await.unwrap();

        // Intentar eliminar arista que no existe
        let fake_id = uuid::Uuid::new_v4();
        let result = graph.delete_edge(fake_id).await;

        assert!(result.is_err());
    }

    /// El applier publica el full-text al cerrar el lote, ANTES del ack
    /// (#178): quien recibe el ack de su escritura no depende de la red de
    /// seguridad de la consulta para encontrarla. Directo y transaccional.
    #[cfg(feature = "fulltext")]
    #[tokio::test]
    async fn applier_flushes_fulltext_before_the_ack() {
        let dir = tempfile::tempdir().unwrap();
        let graph = Graph::open(dir.path()).await.unwrap();
        graph
            .create_index("Doc", "body", crate::index::IndexType::FullText)
            .await
            .unwrap();
        assert!(!graph.index_manager.has_pending(), "create_index publica al terminar de poblar");

        graph
            .add_node(Node::new("Doc").with_property("body", PropertyValue::String("nopal".into())))
            .await
            .unwrap();
        assert!(!graph.index_manager.has_pending(), "escritura directa: publicada antes del ack");

        let mut tx = graph.begin_transaction().await.unwrap();
        tx.add_node(Node::new("Doc").with_property("body", PropertyValue::String("maguey".into())))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert!(!graph.index_manager.has_pending(), "commit transaccional: publicado antes del ack");
    }
}

/// Reads a whole text file off the async runtime. `std::fs` inside
/// `spawn_blocking` is what `tokio::fs` does internally; writing it here saves
/// the `fs` feature of tokio for three call sites.
#[cfg(feature = "owl-import")]
async fn read_text_file(path: &std::path::Path) -> Result<String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || std::fs::read_to_string(path))
        .await
        .map_err(|e| NopalError::Custom(format!("file read task failed: {e}")))?
        .map_err(NopalError::IoError)
}
