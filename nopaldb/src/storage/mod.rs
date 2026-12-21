// src/storage/mod.rs

pub mod backend;

use std::sync::Arc;
use std::path::Path;
use std::collections::{HashMap, HashSet};
use crate::error::{NopalError, Result};
use crate::types::{Node, Edge, NodeId, EdgeId, PropertyValue};
use crate::mvcc::{VersionedNode, VersionedEdge};
pub use backend::{DirectWriteDurability, StorageEngine, StorageOptions, StorageProfile, StorageTuning, DEFAULT_WAL_CHECKPOINT_BYTES};
pub use kv::migrate::{IndexSummary, MigrationReport, SidecarReport};

/// Nombre meta con la cota superior persistida del reloj lógico de
/// timestamps. Vive en el keyspace `catalog` (clave `m|next_timestamp`,
/// F5.4); en bases v1 era `meta:next_timestamp` en el tree default (solo
/// lo lee la migración F5.5).
pub const META_NEXT_TIMESTAMP: &str = "next_timestamp";

/// Versión del formato del índice de propiedades en disco. Ausente = formato
/// legado v1 (`idx:prop:{name}:{value_str}` en el tree default); `2` = claves
/// tipadas order-preserving en el tree `prop_idx_v2`. La migración corre en
/// `Graph::open_with_options` (ver `migrate_property_index_if_needed`).
/// El sentinel vive en `catalog` para bases nuevas (F5.4); el legacy
/// `meta:prop_idx_format` del tree default lo leerá F5.5.
///
/// Desde 0.6.11 (#197) este sentinel solo lo escriben versiones ≤ 0.6.10: su
/// presencia significa "una versión anterior (re)construyó el índice en el
/// formato v2" y fuerza la migración a v3. Ver `META_PROP_IDX_ENTRIES`.
pub const META_PROP_IDX_FORMAT: &str = "prop_idx_format";

/// Sentinel del formato v3 del índice de propiedades (#197): una entrada por
/// nodo. Va en una clave NUEVA a propósito: si v3 subiera
/// `META_PROP_IDX_FORMAT` a 3, una versión ≤ 0.6.10 vería `3 >= 2`, no
/// migraría y buscaría blobs que ya no existen (búsquedas vacías en
/// silencio, upserts duplicados). Con la clave nueva, esa versión no ve su
/// sentinel, reconstruye el índice en v2 y lo escribe; al volver a abrir con
/// esta versión, el sentinel viejo presente fuerza la reconstrucción en v3.
pub const META_PROP_IDX_ENTRIES: &str = "prop_idx_entries";

/// Valor actual de `META_PROP_IDX_ENTRIES`.
pub const PROP_IDX_FORMAT_CURRENT: u64 = 3;

/// Formato del índice de etiquetas (#207) en `catalog`. Ausente = la base
/// no lo tiene (creada o escrita por ≤ 0.6.11): el open lo construye.
pub const META_LABEL_IDX_ENTRIES: &str = "label_idx_entries";

/// Valor actual de `META_LABEL_IDX_ENTRIES`.
pub const LABEL_IDX_FORMAT_CURRENT: u64 = 1;

/// Hasta qué `next_timestamp` el índice de etiquetas está completo. Lo
/// escribe `Graph::persist_clocks` junto al reloj. Una versión ≤ 0.6.11 que
/// escriba en la base avanza el reloj sin tocar esta marca, así que al
/// volver `next_timestamp > label_idx_synced_ts` dice "hay nodos que el
/// índice no vio" y el open lo reconstruye. Ver
/// `Graph::migrate_label_index_if_needed`.
pub const META_LABEL_IDX_SYNCED_TS: &str = "label_idx_synced_ts";

/// Nombre del keyspace del índice de propiedades. Conserva el nombre del v2:
/// el v3 vive en el mismo keyspace (la migración lo vacía y lo reconstruye).
const PROP_IDX_TREE: &str = "prop_idx_v2";
/// Nombre del keyspace del índice de etiquetas (#207): una clave
/// `label_index_entry_key` por nodo, valor vacío.
const LABEL_IDX_TREE: &str = "label_idx";
/// Nombre del keyspace de aristas (registro current por EdgeId).
const EDGES_TREE: &str = "edges";
/// Nombre del keyspace de adyacencia v2 (F5): dos claves de 53 bytes por
/// arista (`keys::v2`), valor vacío.
const ADJACENCY_TREE: &str = "adjacency";
/// Nombre del keyspace de entidades v2 (F5.4): registro base de nodos,
/// clave `n|{uuid16}` (`keys::v2::node_key_v2`).
const ENTITIES_TREE: &str = "entities";
/// Nombre del keyspace de historia MVCC de nodos v2 (F5.4): versiones
/// (`v|`), puntero current (`c|`) y lista de versiones (`l|`).
const HISTORY_TREE: &str = "history";
/// Nombre del keyspace de índices derivados v2 (F5.4): hoy solo el índice
/// ts des-blobeado (`t|{ts8 BE}|{uuid16}|{ver8 BE}`, valor vacío).
const INDEXES_TREE: &str = "indexes";
/// Nombre del keyspace de catálogo v2 (F5): metas (`m|`) + interning de
/// edge-types (`et*`).
const CATALOG_TREE: &str = "catalog";
const VERSIONED_EDGES_TREE: &str = "versioned_edges";
const VERSIONED_EDGES_CURRENT_TREE: &str = "versioned_edges_current";
/// Embeddings de nodo (`{uuid}:{model}`) y de arista (`e:{uuid}:{model}`).
/// Cacheado como los demás desde #224: pedirlo bajo demanda costaba, en
/// redb, una transacción de escritura y la invalidación de todas las
/// tablas de lectura cacheadas por cada consulta que leía un embedding.
const EMBEDDINGS_TREE: &str = "embeddings";
/// Referencias de path embedding (E-8).
const PATH_REF_EMBEDDINGS_TREE: &str = "path_ref_embeddings";
/// Nombre meta con la cota superior persistida del contador de transaction
/// ids. Vive en `catalog` (F5.4); legacy: `meta:next_tx_id` (F5.5).
pub const META_NEXT_TX_ID: &str = "next_tx_id";
/// Marca de progreso del redo del WAL (#65): todo commit con timestamp
/// lógico ≤ este valor ya quedó totalmente aplicado (o abortado con registro
/// `Abort`), así que el replay del open solo procesa el sufijo posterior.
/// Vive en `catalog` con semántica de máximo (`put_meta_u64_max`).
///
/// Es un TIMESTAMP de commit y no una posición en bytes del archivo a
/// propósito: `truncate_after_checkpoint` reescribe el WAL desde cero (las
/// posiciones no sobreviven al truncado), mientras que los timestamps de
/// commit son estables y crecen en orden-de-log (el applier los asigna
/// FIFO, y orden-de-log == orden-de-apply). Bases sin la clave (WAL escrito
/// por binarios previos a la marca): replay completo con las guardas
/// heurísticas históricas de `replay_wal`.
pub const META_WAL_APPLIED_UPTO: &str = "wal_applied_upto";

/// Horizonte de GC persistido: el mayor `valid_to` de las versiones que un
/// GC borró de verdad (no dry-run). Una lectura de viaje en el tiempo a un
/// `ts` menor puede encontrar historia incompleta; en `ts >= horizonte`
/// ninguna versión borrada era visible (lo era en `valid_from <= ts <
/// valid_to`). Siempre es `<=` que el corte lógico aplicado, y es exacto
/// aunque el corte pedido fuera `u64::MAX` (guardar el corte haría inútil el
/// horizonte justo en el caso "borra todo lo cerrado"). Semántica de máximo
/// (`put_meta_u64_max`); se escribe ANTES de borrar las versiones de cada
/// nodo, así que un crash a mitad deja el horizonte por delante de lo
/// borrado, nunca por detrás.
pub const META_GC_HORIZON: &str = "gc_horizon";

/// Esquema derivado persistido (`schema::SchemaSnapshot`, MessagePack con
/// versión de formato). Lo escribe `checkpoint_locked` cuando el esquema en
/// memoria es válido y lo borra la PRIMERA escritura posterior (antes del
/// dato), así que su presencia en `open` significa "nada cambió desde el
/// último checkpoint". Ausente o ilegible ⇒ el esquema se reconstruye
/// perezosamente, nunca es un error de apertura.
pub const META_SCHEMA_SNAPSHOT: &str = "schema_snapshot";

/// Capa KV: el contrato `KvEngine`/`KvKeyspace` y las implementaciones por
/// motor de almacenamiento. Vive en su propio módulo para no sombrear los
/// crates de los motores (`mod sled` aquí ocultaría al crate `sled`).
pub(crate) mod kv;

/// Codec de claves compuestas en disco: el codec binario del layout v2 en
/// `keys::v2` (F5) + versiones de aristas + la sección LEGACY del keyspace
/// default (`node:`/`idx:`/`ts:`/`meta:`, solo para la migración F5.5). Ver
/// la advertencia de formato en la cabecera del módulo.
mod keys;
#[cfg(feature = "owl-import")]
pub(crate) use keys::v2::{META_RDF_PREFIXES, META_RDF_PROPERTIES};

/// Marcas reloj-de-pared → reloj-lógico para los cortes de GC por
/// antigüedad (`GCConfig::older_than_ms`).
pub(crate) mod clock_marks;

/// Interning de tipos de arista string↔u32 (layout v2, F5), persistido en el
/// keyspace `catalog`. Consumidor: la adyacencia v2 — el tipo viaja como
/// u32 BE dentro de la clave de 53 bytes (`keys::v2`).
mod interner;
pub(crate) use interner::EdgeTypeInterner;

/// Migración automática del layout v1→v2 (F5.5): mueve la fuente de verdad
/// del tree `default` a los keyspaces v2 con la máquina copy → verify →
/// rebuild → activate → cleanup. La orquesta `Graph::open_with_options`.
mod layout_migrate;

/// Capa de dominio del storage (MVCC, adyacencia, índices) sobre el contrato
/// KV (motor según feature).
///
/// Los motores embebidos soportados son thread-safe internamente
/// (Send + Sync). No requiere locking externo — todas las operaciones son
/// concurrentes.
///
/// # Layout v2 (F5.4): el keyspace `default` no tiene escritores
///
/// Para bases NUEVAS, cada dato vive en su keyspace con claves binarias de
/// `keys::v2`: nodos en `entities`, historia MVCC en `history`, índice ts en
/// `indexes`, metas + interning en `catalog`, adyacencia en `adjacency` (las
/// aristas ya vivían en `edges`/`versioned_edges*`). NINGÚN path de runtime
/// escribe ya en `default` — el único código que lo toca es
/// `clear_legacy_property_index` (solo borra claves v1) y lo tocará la
/// migración de layout F5.5 (sección legacy de `keys.rs`), que moverá las
/// bases v1 existentes a este layout.
/// Embeddings por transacción en [`Storage::save_node_embeddings`]: acota la
/// memoria del lote (10k vectores de 384 dims ≈ 15 MB serializados).
#[cfg(feature = "embeddings")]
pub const EMBEDDING_WRITE_CHUNK: usize = 10_000;

/// Adopción de historia de bases anteriores al versionado total (0.10.1):
/// pasada única al abrir. Ver la cabecera del módulo.
mod history_adoption;
/// El grafo válido en un timestamp, para NQL `at timestamp` (#298).
mod graph_at;
pub use history_adoption::{META_HISTORY_ADOPTED, META_HISTORY_ADOPTION_TS};

/// Marca de una entidad (nodo o arista) SIN cadena de versiones (0.10.1).
///
/// INVARIANTE: una entidad sin cadena y con marca tiene exactamente UNA
/// versión implícita = su registro actual, válida desde la marca. Todo
/// camino que cambie o borre ese registro escribe ANTES la v1 desde el
/// registro (`valid_from` = marca, `valid_to` = el ts nuevo) en el MISMO
/// `apply_multi`, y sigue como siempre; al materializarla se borra la marca
/// de nacimiento ("hay cadena" gana). Un suelo, en cambio, persiste aunque
/// ya haya cadena: sigue acotando las lecturas por debajo de F.
///
/// Precedencia de las lecturas en un timestamp `ts`:
///
/// | estado                         | `ts` < marca            | `ts` ≥ marca          |
/// |--------------------------------|-------------------------|-----------------------|
/// | hay cadena                     | la cadena (con suelo F: `HistoryUnavailable` bajo F) | la cadena |
/// | sin cadena, NACIMIENTO T       | `NodeNotFound`          | el registro actual    |
/// | sin cadena, SUELO F            | `HistoryUnavailable`    | el registro actual    |
/// | sin cadena, sin marca          | `HistoryUnavailable`    | `HistoryUnavailable`  |
///
/// Sin cadena y con las dos marcas, gana el nacimiento: solo se escribe con
/// el registro ausente, así que es posterior a cualquier suelo. Sin cadena,
/// con marca y sin registro (lo deja una primitiva de bajo nivel que borra
/// sin versionar), desde la marca es `HistoryUnavailable`.
///
/// Por qué existe: copiar cada nodo del `BulkLoader` en su v1 costaba +62 %
/// de disco (200k nodos × 5 propiedades: 204 → 331 MiB) para guardar dos
/// veces los mismos bytes; la marca son 8 bytes y la copia se paga solo si
/// el nodo cambia. La adopción de bases anteriores usa el suelo por lo mismo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stamp {
    /// Nació en ese ts (bulk de un id nuevo): antes no existía.
    Birth(u64),
    /// Adoptada en ese ts (base anterior a 0.10.1): antes, desconocido.
    Floor(u64),
}

impl Stamp {
    pub(crate) fn ts(self) -> u64 {
        match self {
            Stamp::Birth(t) | Stamp::Floor(t) => t,
        }
    }
}

/// Resultado de buscar la versión de un nodo en un timestamp lógico
/// ([`Storage::node_version_at`]); la tabla de precedencia está en [`Stamp`].
pub(crate) enum NodeVersionAt {
    /// La versión válida en ese timestamp (real o implícita).
    Found(VersionedNode),
    /// El nodo no tiene cadena ni marca (nunca la tuvo, o el GC la vació).
    NoHistory,
    /// Tiene cadena, pero ninguna versión es válida en ese timestamp.
    NotValidAt,
    /// Sin cadena, con nacimiento posterior a ese timestamp: no existía.
    /// Nada suyo pudo recogerlo el GC, así que no depende del horizonte.
    NotBorn,
    /// Su estado entonces no se conoce (bajo el suelo, o marca sin registro).
    Unknown(String),
}

/// Write-set de versión de un nodo ([`Storage::plan_node_version`]).
pub(crate) struct NodeVersionWrite {
    /// La versión vigente cerrada en el ts de la escritura (`None` sin
    /// cadena ni marca, o si la última ya estaba cerrada por un borrado).
    pub prev: Option<VersionedNode>,
    pub new: VersionedNode,
    /// `prev` es la v1 implícita de una marca, materializada ahora: no
    /// existe en disco (necesita su entrada del índice ts y de la lista).
    pub materialized: bool,
    /// No había puntero `c|`: la lista `l|` no existe y no se lee.
    pub fresh_chain: bool,
    /// Borrar la marca de nacimiento en el mismo lote.
    pub drop_birth: bool,
}

/// Qué versión deja una escritura de nodo ([`Storage::plan_node_version`]).
///
/// Sin `Box` en `Write` a propósito (clippy `large_enum_variant`): el plan
/// vive lo que dura una escritura, nunca en colecciones, y `Write` es el
/// caso de siempre; boxear sería una asignación más por escritura.
#[allow(clippy::large_enum_variant)]
pub(crate) enum NodeVersionPlan {
    /// La cadena (o la marca) ya tiene una versión con timestamp `>=` al de
    /// la escritura: ya se aplicó (redo del WAL) o la supera otra posterior.
    /// No se escribe nada, ni el registro: registro y versión van juntos.
    Superseded,
    Write(NodeVersionWrite),
}

/// Write-set de versión de una arista ([`Storage::plan_edge_version`]).
pub(crate) struct EdgeVersionWrite {
    /// La versión vigente cerrada en el ts de la escritura, o la v1
    /// implícita de una marca materializada ahora (`None` sin versión ni
    /// marca, o si la última ya estaba cerrada).
    pub prev: Option<VersionedEdge>,
    pub new: VersionedEdge,
    pub drop_birth: bool,
}

/// Qué versión deja una escritura de arista ([`Storage::plan_edge_version`]).
/// Sin `Box`, por lo mismo que [`NodeVersionPlan`].
#[allow(clippy::large_enum_variant)]
pub(crate) enum EdgeVersionPlan {
    /// Ver [`NodeVersionPlan::Superseded`].
    Superseded,
    Write(EdgeVersionWrite),
}

/// Lotes del write-set de versión de nodos, por keyspace, para un
/// `apply_multi`.
#[derive(Default)]
struct NodeWriteBatches {
    history: kv::WriteBatch,
    indexes: kv::WriteBatch,
    entities: kv::WriteBatch,
    labels: kv::WriteBatch,
}

impl NodeWriteBatches {
    fn into_multi(self) -> Vec<(String, kv::WriteBatch)> {
        vec![
            (HISTORY_TREE.to_string(), self.history),
            (INDEXES_TREE.to_string(), self.indexes),
            (ENTITIES_TREE.to_string(), self.entities),
            (LABEL_IDX_TREE.to_string(), self.labels),
        ]
    }
}

pub struct Storage {
    engine: Arc<dyn kv::KvEngine>,
    /// Tree `default`: SIN escritores desde F5.4 (ver el doc del struct).
    /// Se conserva para leer/limpiar bases v1 (prop-idx legacy hoy, F5.5
    /// mañana).
    default_ks: Arc<dyn kv::KvKeyspace>,
    edges_ks: Arc<dyn kv::KvKeyspace>,
    versioned_edges_ks: Arc<dyn kv::KvKeyspace>,
    versioned_edges_current_ks: Arc<dyn kv::KvKeyspace>,
    prop_idx_ks: Arc<dyn kv::KvKeyspace>,
    /// Índice de etiquetas (#207). Solo se lee con `label_index_ready`.
    label_idx_ks: Arc<dyn kv::KvKeyspace>,
    /// `true` cuando el índice de etiquetas está completo (lo decide
    /// `Graph::migrate_label_index_if_needed` al abrir). En `false` las
    /// lecturas por etiqueta recorren `entities`, como antes de #207; las
    /// escrituras lo mantienen siempre.
    label_index_ready: std::sync::atomic::AtomicBool,
    // Keyspaces del layout v2 (F5) — todos con consumidores de runtime:
    // catalog/adjacency desde F5.3, entities/history/indexes desde F5.4.
    catalog_ks: Arc<dyn kv::KvKeyspace>,
    entities_ks: Arc<dyn kv::KvKeyspace>,
    history_ks: Arc<dyn kv::KvKeyspace>,
    adjacency_ks: Arc<dyn kv::KvKeyspace>,
    indexes_ks: Arc<dyn kv::KvKeyspace>,
    /// `embeddings` y `path_ref_embeddings`, cacheados al abrir (#224). Las
    /// tablas se crean siempre (los nombres están en `ALL_KEYSPACES` y una
    /// tabla vacía no cuesta nada); los handles solo se guardan cuando hay
    /// quien los lea.
    #[cfg(feature = "embeddings")]
    embeddings_ks: Arc<dyn kv::KvKeyspace>,
    #[cfg(feature = "embeddings")]
    path_ref_embeddings_ks: Arc<dyn kv::KvKeyspace>,
    /// Interning nombre↔u32 de tipos de arista (RAM, respaldado por
    /// `catalog_ks`), cargado completo al abrir.
    interner: EdgeTypeInterner,
    profile: StorageProfile,
}

fn serialize<T: serde::Serialize + ?Sized>(value: &T) -> Result<Vec<u8>> {
    rmp_serde::to_vec(value)
        .map_err(|e| NopalError::SerializationError(format!("MessagePack serialize error: {}", e)))
}

fn deserialize<'a, T: serde::de::Deserialize<'a>>(bytes: &'a [u8]) -> Result<T> {
    rmp_serde::from_slice(bytes)
        .map_err(|e| NopalError::SerializationError(format!("MessagePack deserialize error: {}", e)))
}

/// Valor de las claves de adyacencia y del índice ts v2: vacío por contrato
/// (toda la información viaja en la clave).
const EMPTY_VALUE: &[u8] = &[];

/// Cota de operaciones por `WriteBatch` en el rebuild de adyacencia
/// (memoria acotada; el rebuild es reparación idempotente, no necesita ser
/// una sola transacción).
const REBUILD_BATCH_OPS: usize = 10_000;

/// Error de clave malformada dentro de un keyspace v2: nada más que este
/// módulo escribe ahí, así que un parser que rechaza es bug o corrupción
/// externa y falla FUERTE.
fn malformed_key(keyspace: &str, key: &[u8]) -> NopalError {
    crate::error::StorageError::new(
        crate::error::StorageErrorKind::InvalidData,
        format!(
            "clave malformada en el keyspace {keyspace} ({} bytes: {:02x?})",
            key.len(),
            key
        ),
    )
    .into()
}

/// Prefijo del índice de etiquetas para `label`: `u16 BE len | label`. La
/// longitud va delante para que el prefijo de `PER` no abarque a `PERSON`.
fn label_index_prefix(label: &str) -> Vec<u8> {
    let bytes = label.as_bytes();
    let len = u16::try_from(bytes.len()).unwrap_or(u16::MAX);
    let mut key = Vec::with_capacity(2 + bytes.len() + 16);
    key.extend_from_slice(&len.to_be_bytes());
    key.extend_from_slice(&bytes[..len as usize]);
    key
}

/// Clave del índice de etiquetas: prefijo de `label` + `node_id` (16 B).
fn label_index_entry_key(label: &str, node_id: NodeId) -> Vec<u8> {
    let mut key = label_index_prefix(label);
    key.extend_from_slice(node_id.as_bytes());
    key
}

/// Parser de clave de adyacencia con semántica de corrupción (ver
/// `malformed_key`).
fn parse_adj_key_strict(
    key: &[u8],
) -> Result<(keys::v2::AdjDir, NodeId, u32, NodeId, EdgeId)> {
    keys::v2::parse_adj_key(key).ok_or_else(|| malformed_key(ADJACENCY_TREE, key))
}

/// Parser estricto de una entrada del índice ts (keyspace `indexes`).
fn parse_ts_index_key_strict(key: &[u8]) -> Result<(u64, NodeId, u64)> {
    keys::v2::parse_ts_index_key(key).ok_or_else(|| malformed_key(INDEXES_TREE, key))
}

/// Parser estricto de una clave de lista de versiones (`l|{uuid16}`,
/// keyspace `history`).
fn parse_history_versions_key_strict(key: &[u8]) -> Result<NodeId> {
    keys::v2::parse_history_versions_key(key).ok_or_else(|| malformed_key(HISTORY_TREE, key))
}

// ─── Codificación de claves del índice de propiedades (formato v2) ──────────
//
// ⚠️ FORMATO EN DISCO — cambiarlo requiere bump de PROP_IDX_FORMAT_CURRENT y
// lógica de migración. Única fn de encode (el v1 tenía el match triplicado
// con drift entre las tres copias).
//
// Layout: [len(prop): u16 BE][prop utf8][type_tag: u8][valor canónico]
// - El length-prefix elimina la inyección de separador del v1 (prop `a` +
//   valor `b:c` colisionaba con prop `a:b` + valor `c`).
// - El type tag elimina las colisiones de tipo del v1 (Int(1), Float(1.0) y
//   String("1") compartían clave).
// - El valor se codifica order-preserving (orden numérico == orden de bytes),
//   dejando listos los range scans en disco sin costo extra hoy.
//
// v3 (#197): una ENTRADA por nodo, `[clave v2][node_id: 16 bytes]` con valor
// vacío, en lugar de un `Vec<NodeId>` serializado por clave. El v2 leía,
// deserializaba, buscaba linealmente y reescribía la lista entera en cada
// alta y baja: O(n) por escritura y cuadrático en total para valores
// compartidos por muchos nodos (`type`, `status`, `level`). Con entradas,
// alta y baja son un put o un delete; la búsqueda es un scan del prefijo.
// La codificación de `String` no lleva terminador, así que el prefijo de
// "PER" también abarca las entradas de "PERSON": la búsqueda se queda solo
// con las claves de longitud exacta `prefijo + 16`.

const TAG_NULL: u8 = 0x00;
const TAG_BOOL: u8 = 0x01;
const TAG_INT: u8 = 0x02;
const TAG_FLOAT: u8 = 0x03;
const TAG_STRING: u8 = 0x04;

/// Clave v2 para `(property, value)`, o `None` si la variante no se indexa
/// (Bytes/List/Object — decisión F2 conservada) o el nombre excede u16.
/// `true` si `prop_idx_v2` indexa valores de este tipo (todo salvo `Bytes`,
/// `List` y `Object`, que `encode_property_index_key` no codifica).
pub(crate) fn property_value_is_indexable(value: &PropertyValue) -> bool {
    !matches!(
        value,
        PropertyValue::Bytes(_) | PropertyValue::List(_) | PropertyValue::Object(_)
    )
}

pub(crate) fn encode_property_index_key(property: &str, value: &PropertyValue) -> Option<Vec<u8>> {
    let prop_bytes = property.as_bytes();
    let prop_len = u16::try_from(prop_bytes.len()).ok()?;

    let mut key = Vec::with_capacity(2 + prop_bytes.len() + 1 + 8);
    key.extend_from_slice(&prop_len.to_be_bytes());
    key.extend_from_slice(prop_bytes);

    match value {
        PropertyValue::Null => key.push(TAG_NULL),
        PropertyValue::Bool(b) => {
            key.push(TAG_BOOL);
            key.push(u8::from(*b));
        }
        PropertyValue::Int(i) => {
            // BE con el bit de signo invertido: los negativos ordenan antes.
            key.push(TAG_INT);
            key.extend_from_slice(&((*i as u64) ^ (1u64 << 63)).to_be_bytes());
        }
        PropertyValue::Float(f) => {
            // Canonicalización: -0.0 == 0.0 y todo NaN colapsa a uno solo.
            let f = if *f == 0.0 {
                0.0
            } else if f.is_nan() {
                f64::NAN
            } else {
                *f
            };
            // Transform IEEE754 total-order: orden numérico == orden de bytes.
            let bits = f.to_bits();
            let ordered = if bits >> 63 == 1 { !bits } else { bits | (1u64 << 63) };
            key.push(TAG_FLOAT);
            key.extend_from_slice(&ordered.to_be_bytes());
        }
        PropertyValue::String(s) => {
            key.push(TAG_STRING);
            key.extend_from_slice(s.as_bytes());
        }
        PropertyValue::Bytes(_) | PropertyValue::List(_) | PropertyValue::Object(_) => {
            return None;
        }
    }

    Some(key)
}

/// Entrada v3 del índice de propiedades: clave de `(property, value)` más el
/// `node_id` (#197).
fn property_index_entry_key(property: &str, value: &PropertyValue, node_id: NodeId) -> Option<Vec<u8>> {
    let mut key = encode_property_index_key(property, value)?;
    key.extend_from_slice(node_id.as_bytes());
    Some(key)
}

impl Storage {
    /// Handle cacheado del keyspace de embeddings. Devuelve `Result` para
    /// que los llamadores no cambien; ya no puede fallar.
    #[cfg(feature = "embeddings")]
    fn open_embeddings_tree_sync(&self) -> Result<Arc<dyn kv::KvKeyspace>> {
        Ok(Arc::clone(&self.embeddings_ks))
    }

    /// Construye la capa de dominio sobre un engine ya abierto, cacheando los
    /// handles de TODOS los keyspaces que se usan en caliente. Los de
    /// embeddings se abrían bajo demanda hasta #224: en redb cada apertura
    /// era una transacción de escritura más la invalidación de las tablas
    /// de lectura cacheadas, pagada por cada consulta que leía un vector.
    fn from_engine(engine: Arc<dyn kv::KvEngine>, profile: StorageProfile) -> Result<Self> {
        // Los trece keyspaces en una llamada: un motor que crea tablas por
        // transacción (redb) lo hace en una sola.
        let mut ks = engine
            .keyspaces(&[
                kv::DEFAULT_KEYSPACE,
                EDGES_TREE,
                VERSIONED_EDGES_TREE,
                VERSIONED_EDGES_CURRENT_TREE,
                PROP_IDX_TREE,
                CATALOG_TREE,
                ENTITIES_TREE,
                HISTORY_TREE,
                ADJACENCY_TREE,
                INDEXES_TREE,
                LABEL_IDX_TREE,
                EMBEDDINGS_TREE,
                PATH_REF_EMBEDDINGS_TREE,
            ])?
            .into_iter();
        let mut next = || ks.next().expect("keyspaces devuelve uno por nombre");
        let default_ks = next();
        let edges_ks = next();
        let versioned_edges_ks = next();
        let versioned_edges_current_ks = next();
        let prop_idx_ks = next();
        let catalog_ks = next();
        let entities_ks = next();
        let history_ks = next();
        let adjacency_ks = next();
        let indexes_ks = next();
        let label_idx_ks = next();
        let embeddings_ks = next();
        let path_ref_embeddings_ks = next();
        #[cfg(not(feature = "embeddings"))]
        drop((embeddings_ks, path_ref_embeddings_ks));
        let interner = EdgeTypeInterner::load(&catalog_ks)?;

        Ok(Self {
            engine,
            default_ks,
            edges_ks,
            versioned_edges_ks,
            versioned_edges_current_ks,
            prop_idx_ks,
            label_idx_ks,
            label_index_ready: std::sync::atomic::AtomicBool::new(false),
            catalog_ks,
            entities_ks,
            history_ks,
            adjacency_ks,
            indexes_ks,
            #[cfg(feature = "embeddings")]
            embeddings_ks,
            #[cfg(feature = "embeddings")]
            path_ref_embeddings_ks,
            interner,
            profile,
        })
    }

    /// Copia una base COMPLETA entre motores (p. ej. sled → redb), verificada.
    ///
    /// Copia byte a byte TODOS los keyspaces (la lista canónica es
    /// `kv::migrate::ALL_KEYSPACES`: nodos, versiones MVCC, aristas,
    /// adyacencia, índices, relojes, embeddings, y los del layout v2 aunque
    /// estén vacíos) — el time-travel y los
    /// índices sobreviven intactos porque nada se reinterpreta. Verifica con
    /// conteo + checksum por keyspace re-escaneando el DESTINO; si la
    /// verificación falla devuelve error y el destino no debe usarse.
    ///
    /// Precondiciones: ambos directorios CERRADOS (los locks de motor lo
    /// imponen para otros procesos); el origen debe haberse abierto y
    /// cerrado limpio con `Graph` para aplicar su WAL. El destino debe
    /// estar vacío — la migración jamás mezcla bases. Requiere compilar las
    /// features de ambos motores involucrados.
    pub async fn copy_database(
        src_dir: impl AsRef<Path>,
        src_opts: StorageOptions,
        dst_dir: impl AsRef<Path>,
        dst_opts: StorageOptions,
    ) -> Result<MigrationReport> {
        kv::migrate::copy_database_dirs(src_dir.as_ref(), src_opts, dst_dir.as_ref(), dst_opts)
    }

    /// Crea una nueva instancia de storage
    pub async fn new(path: impl AsRef<Path>) -> Result<Self> {
        Self::new_with_options(path, StorageOptions::default()).await
    }

    /// Crea una nueva instancia de storage con opciones explícitas.
    pub async fn new_with_options(
        path: impl AsRef<Path>,
        options: StorageOptions,
    ) -> Result<Self> {
        let engine = kv::open_engine(path.as_ref(), options.profile, &options)?;
        Self::from_engine(engine, options.profile)
    }

    /// Como `new_with_options`, pero con un sello de solo-lectura que el
    /// llamador cierra cuando la inicialización termina.
    ///
    /// El sello nace ABIERTO porque abrir la base escribe (crea tablas,
    /// migra layout, reproduce el WAL). Devuelve el `Storage` y el sello;
    /// quien lo cierre decide a partir de qué momento la base es inmutable.
    pub(crate) async fn new_sealable(
        path: impl AsRef<Path>,
        options: StorageOptions,
    ) -> Result<(Self, kv::WriteSeal)> {
        let engine = kv::open_engine(path.as_ref(), options.profile, &options)?;
        let seal = kv::WriteSeal::open();
        let engine: Arc<dyn kv::KvEngine> =
            Arc::new(kv::SealedEngine::new(engine, seal.clone()));
        Ok((Self::from_engine(engine, options.profile)?, seal))
    }

    /// Crea una nueva instancia de storage con perfil de tuning.
    pub async fn new_with_profile(path: impl AsRef<Path>, profile: StorageProfile) -> Result<Self> {
        let options = StorageOptions {
            profile,
            ..StorageOptions::default()
        };
        Self::new_with_options(path, options).await
    }

    /// Crea storage en memoria (útil para tests)
    pub async fn in_memory() -> Result<Self> {
        Self::in_memory_with_options(StorageOptions::default()).await
    }

    /// Crea storage en memoria con opciones explícitas.
    pub async fn in_memory_with_options(options: StorageOptions) -> Result<Self> {
        let engine = kv::open_in_memory(options.profile, &options)?;
        Self::from_engine(engine, options.profile)
    }

    /// Crea storage en memoria con perfil de tuning.
    pub async fn in_memory_with_profile(profile: StorageProfile) -> Result<Self> {
        let options = StorageOptions {
            profile,
            ..StorageOptions::default()
        };
        Self::in_memory_with_options(options).await
    }

    pub fn backend_name(&self) -> &'static str {
        self.engine.engine_name()
    }

    /// Perfil de tuning con el que se abrió este storage. Los knobs derivados
    /// se consultan vía `StorageProfile::tuning()`.
    pub fn profile(&self) -> StorageProfile {
        self.profile
    }

    // ─── Relojes lógicos persistidos ─────────────────────────────────────────
    //
    // `next_timestamp` y `next_tx_id` viven como atomics en `Graph`, pero deben
    // sobrevivir reinicios: si se reinician, los `valid_from`/`valid_to` nuevos
    // colisionan con versiones ya guardadas y el time-travel deja de ser fiable.
    // Se persisten como cotas superiores en el keyspace `catalog` (claves
    // `m|{nombre}` de `keys::v2::catalog_meta_key`, F5.4) con semántica de
    // máximo (nunca retroceden), codificadas como u64 big-endian.

    fn decode_meta_u64(bytes: &[u8]) -> u64 {
        let mut buf = [0u8; 8];
        let n = bytes.len().min(8);
        buf[8 - n..].copy_from_slice(&bytes[..n]);
        u64::from_be_bytes(buf)
    }

    /// Registra `value` como cota del reloj `name` solo si supera la
    /// almacenada. Atómico (RMW del motor sobre `catalog`), seguro ante
    /// escritores concurrentes.
    fn bump_clock(&self, name: &str, value: u64) -> Result<()> {
        self.catalog_ks.rmw(&keys::v2::catalog_meta_key(name), &mut |old| {
            let current = old.map(Self::decode_meta_u64).unwrap_or(0);
            Some(current.max(value).to_be_bytes().to_vec())
        })?;
        Ok(())
    }

    /// Persiste `value` como cota del reloj lógico `key` (solo crece).
    pub async fn put_meta_u64_max(&self, key: &str, value: u64) -> Result<()> {
        self.bump_clock(key, value)
    }

    pub(crate) fn get_meta_u64_sync(&self, key: &str) -> Result<Option<u64>> {
        Ok(self
            .catalog_ks
            .get(&keys::v2::catalog_meta_key(key))?
            .map(|v| Self::decode_meta_u64(&v)))
    }

    /// Lee una cota de reloj lógico persistida.
    pub async fn get_meta_u64(&self, key: &str) -> Result<Option<u64>> {
        self.get_meta_u64_sync(key)
    }

    /// Escribe una meta opaca (bytes) en el catálogo. Las metas anteriores son
    /// todas u64 con semántica de máximo; esta es un reemplazo plano, para
    /// documentos pequeños (el catálogo de prefijos RDF) que el llamador
    /// serializa como quiera.
    pub async fn put_meta_bytes(&self, key: &str, value: &[u8]) -> Result<()> {
        self.catalog_ks.insert(&keys::v2::catalog_meta_key(key), value)?;
        Ok(())
    }

    /// Lee una meta opaca escrita con [`Self::put_meta_bytes`].
    pub async fn get_meta_bytes(&self, key: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.catalog_ks.get(&keys::v2::catalog_meta_key(key))?.map(|v| v.to_vec()))
    }

    /// Registra la marca de reloj `(unix_ms, ts)` (ver `clock_marks`): "todo
    /// timestamp lógico < `ts` se asignó a más tardar en `unix_ms`". El
    /// llamador lee el reloj lógico ANTES que el de pared. RMW atómico sobre
    /// `catalog`.
    pub(crate) fn record_clock_mark(&self, unix_ms: u64, ts: u64) -> Result<()> {
        self.catalog_ks.rmw(
            &keys::v2::catalog_meta_key(clock_marks::META_CLOCK_MARKS),
            &mut |old| {
                let mut marks = old.map(clock_marks::decode).unwrap_or_default();
                clock_marks::push(&mut marks, unix_ms, ts);
                Some(clock_marks::encode(&marks))
            },
        )
    }

    /// Corte lógico efectivo de una configuración de GC: el menor entre
    /// `cutoff_timestamp` y la traducción de `min_age_ms` con las marcas de
    /// reloj persistidas (0 si ninguna marca es tan vieja: no se borra nada).
    pub(crate) fn resolve_gc_cutoff(&self, config: &crate::mvcc::GCConfig) -> Result<u64> {
        let Some(age_ms) = config.min_age_ms else {
            return Ok(config.cutoff_timestamp);
        };
        let wall_cutoff = crate::graph::stats::unix_ms_now().saturating_sub(age_ms);
        let marks = self
            .catalog_ks
            .get(&keys::v2::catalog_meta_key(clock_marks::META_CLOCK_MARKS))?
            .map(|v| clock_marks::decode(&v))
            .unwrap_or_default();
        Ok(config.cutoff_timestamp.min(clock_marks::logical_cutoff(&marks, wall_cutoff)))
    }

    /// Horizonte de GC persistido (`META_GC_HORIZON`); 0 si nunca borró.
    pub(crate) fn gc_horizon(&self) -> Result<u64> {
        Ok(self.get_meta_u64_sync(META_GC_HORIZON)?.unwrap_or(0))
    }

    /// Elimina una key meta. Existe para pruebas de migración (simular una base
    /// creada antes de que los relojes se persistieran).
    pub async fn delete_meta(&self, key: &str) -> Result<()> {
        self.catalog_ks.remove(&keys::v2::catalog_meta_key(key))?;
        Ok(())
    }

    /// Escaneo de migración: máximo timestamp presente en versiones ya
    /// persistidas (nodos vía el índice ts del keyspace `indexes`, aristas
    /// vía el tree MVCC). Solo se usa al abrir una base que aún no tiene la
    /// meta del reloj.
    pub async fn max_persisted_timestamp(&self) -> Result<u64> {
        let mut max_ts = 0u64;

        // El ts va BE al inicio de la clave: bastaría la última entrada,
        // pero el contrato KV no expone reverse scan — se recorre completo
        // (path de migración, no de runtime).
        for item in self.indexes_ks.scan_prefix(&[keys::v2::TS_TAG]) {
            let (key, _) = item?;
            let (ts, _, _) = parse_ts_index_key_strict(&key)?;
            max_ts = max_ts.max(ts);
        }

        for item in self.versioned_edges_ks.iter() {
            let (_, value) = item?;
            if let Ok(versioned) = deserialize::<VersionedEdge>(&value) {
                max_ts = max_ts.max(versioned.timestamp);
                if let Some(valid_to) = versioned.valid_to {
                    max_ts = max_ts.max(valid_to);
                }
            }
        }

        Ok(max_ts)
    }

    /// Inserta un nodo (registro base, keyspace `entities`)
    ///
    /// La entrada del índice de etiquetas va ANTES que el registro: un crash
    /// entre las dos deja una entrada de más (las lecturas comprueban la
    /// etiqueta del nodo y la descartan), nunca un nodo sin entrada.
    ///
    /// Primitiva sin historia: no versiona. Si pisa un nodo SIN cadena con
    /// marca de nacimiento o suelo (0.10.1, ver [`Stamp`]), retira la marca
    /// en el mismo lote que el registro: si no, la versión implícita del
    /// nodo pasaría a ser los datos nuevos desde la marca, un pasado
    /// inventado. Sin marca queda "sin historia" (`HistoryUnavailable`). Se
    /// descartó restringirla a `pub(crate)`: es API pública desde siempre (y
    /// la usan los tests para fabricar bases sin versionar), y quitarla en
    /// un parche rompería a quien la llame.
    pub async fn insert_node(&self, node: &Node) -> Result<()> {
        let key = keys::v2::node_key_v2(node.id);
        let value = serialize(node)?;

        self.label_idx_ks.insert(&label_index_entry_key(&node.label, node.id), EMPTY_VALUE)?;
        let mut entities = kv::WriteBatch::default();
        entities.insert(key, value);
        let mut history = kv::WriteBatch::default();
        self.stage_unstamp_node(node.id, &mut history)?;
        self.engine.apply_multi(vec![
            (ENTITIES_TREE.to_string(), entities),
            (HISTORY_TREE.to_string(), history),
        ])
    }

    /// La etiqueta de cada nodo de `ids`, en el mismo orden (`None` si el
    /// nodo no existe), leída del registro sin decodificar sus propiedades.
    ///
    /// Es lo que necesita confirmar un filtro de solo etiqueta sobre un
    /// conjunto de candidatos: decodificar el nodo entero (con su texto)
    /// para mirar la etiqueta era casi todo el coste. Se descartaron dos
    /// alternativas. Leer los nodos completos en lote (`get_many`) ahorra
    /// la consulta por clave, que no era lo caro. El índice de etiquetas
    /// evitaría leer el registro, pero puede tener entradas de más (un
    /// cambio de etiqueta retira la vieja DESPUÉS de escribir el nodo, y
    /// `insert_node` no la retira): una entrada vieja dejaría pasar un nodo
    /// que ya no tiene la etiqueta.
    ///
    /// El registro es el `Node` en MessagePack como arreglo (`id`, `label`,
    /// …): se decodifica la etiqueta y el resto se salta sin construirlo.
    /// Lee también el formato de mapa y tolera campos añadidos después de
    /// `label`.
    #[cfg(feature = "embeddings-index")]
    pub(crate) fn node_labels(&self, ids: &[NodeId]) -> Result<Vec<Option<String>>> {
        /// The `label` of a serialized `Node`, every other field skipped.
        struct Label(String);
        impl<'de> serde::Deserialize<'de> for Label {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
                struct Visitor;
                impl<'de> serde::de::Visitor<'de> for Visitor {
                    type Value = Label;
                    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                        f.write_str("a serialized Node")
                    }
                    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Label, A::Error> {
                        use serde::de::{Error, IgnoredAny};
                        seq.next_element::<IgnoredAny>()?.ok_or_else(|| A::Error::invalid_length(0, &self))?;
                        let label: String = seq.next_element()?.ok_or_else(|| A::Error::invalid_length(1, &self))?;
                        while seq.next_element::<IgnoredAny>()?.is_some() {}
                        Ok(Label(label))
                    }
                    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> std::result::Result<Label, A::Error> {
                        use serde::de::{Error, IgnoredAny};
                        let mut label = None;
                        while let Some(key) = map.next_key::<String>()? {
                            if key == "label" {
                                label = Some(map.next_value()?);
                            } else {
                                map.next_value::<IgnoredAny>()?;
                            }
                        }
                        label.map(Label).ok_or_else(|| A::Error::missing_field("label"))
                    }
                }
                d.deserialize_struct("Node", &["id", "label", "properties", "kind"], Visitor)
            }
        }
        let keys: Vec<_> = ids.iter().map(|id| keys::v2::node_key_v2(*id)).collect();
        let refs: Vec<&[u8]> = keys.iter().map(|k| k.as_slice()).collect();
        self.entities_ks
            .get_many(&refs)?
            .into_iter()
            .map(|value| value.map(|v| deserialize::<Label>(&v).map(|l| l.0)).transpose())
            .collect()
    }

    /// Obtiene un nodo por ID
    pub async fn get_node(&self, id: NodeId) -> Result<Node> {
        let key = keys::v2::node_key_v2(id);

        let value = self.entities_ks.get(&key)?
            .ok_or_else(|| NopalError::NodeNotFound(id.to_string()))?;

        let node: Node = deserialize(&value)?;

        Ok(node)
    }

    /// Elimina un nodo
    ///
    /// Primitiva de bajo nivel: no toca la historia MVCC. El borrado del
    /// grafo usa [`Self::delete_node_at`], que además cierra la versión.
    pub async fn delete_node(&self, id: NodeId) -> Result<()> {
        let key = keys::v2::node_key_v2(id);

        // El contrato KV no devuelve el valor previo en `remove`; la
        // existencia se verifica antes (mismo error observable que el
        // `remove` de sled devolviendo `None`).
        // Se lee el registro para conocer la etiqueta: la entrada del índice
        // se borra DESPUÉS del registro (un crash entre las dos deja una
        // entrada de más, que las lecturas descartan).
        let Some(value) = self.entities_ks.get(&key)? else {
            return Err(NopalError::NodeNotFound(id.to_string()));
        };
        let label = deserialize::<Node>(&value).map(|n| n.label).ok();
        self.entities_ks.remove(&key)?;
        if let Some(label) = label {
            self.label_idx_ks.remove(&label_index_entry_key(&label, id))?;
        }

        Ok(())
    }

    /// Borra un nodo cerrando su versión MVCC vigente con `timestamp`, en
    /// UN `apply_multi`: el registro (`entities`), su entrada del índice de
    /// etiquetas y la versión reescrita con `valid_to = timestamp`. Un crash
    /// no puede dejar el nodo borrado con la historia abierta (ni al revés):
    /// o se aplica todo, o el nodo sigue vivo y el redo del WAL repite el
    /// borrado.
    ///
    /// La historia se CONSERVA (`v|`, `l|`): el pasado sigue legible con
    /// `as_of`/`get_node_at_strict`. El puntero current `c|` sigue apuntando
    /// a la última versión, ahora cerrada: `c|` significa "última versión
    /// de la cadena", no "versión viva" — la vida la da `valid_to`. Se
    /// descartó borrarlo (como hace la arista con su current) porque el
    /// commit y el redo usan `c|` para encadenar: sin él, recrear el nodo
    /// con el mismo id empezaría otra vez en v1 y PISARÍA la historia, y el
    /// redo perdería la guarda de idempotencia por timestamp.
    ///
    /// Un nodo sin cadena con marca de nacimiento o suelo (0.10.1, ver
    /// [`Stamp`]) materializa en el mismo lote su v1 implícita ya cerrada
    /// (`valid_from` = marca, `valid_to` = `timestamp`). Uno sin cadena ni
    /// marca (escrito por una versión ≤ 0.10.0 o una primitiva sin historia)
    /// se borra igual, sin nada que cerrar. Una versión ya cerrada no se
    /// reabre ni se re-fecha.
    pub async fn delete_node_at(&self, id: NodeId, timestamp: u64) -> Result<()> {
        let key = keys::v2::node_key_v2(id);
        let Some(value) = self.entities_ks.get(&key)? else {
            return Err(NopalError::NodeNotFound(id.to_string()));
        };
        let label = deserialize::<Node>(&value).map(|n| n.label).ok();

        let mut entities_batch = kv::WriteBatch::default();
        entities_batch.remove(key);
        let mut label_batch = kv::WriteBatch::default();
        if let Some(label) = label {
            label_batch.remove(label_index_entry_key(&label, id));
        }
        let mut history_batch = kv::WriteBatch::default();
        let mut indexes_batch = kv::WriteBatch::default();
        if let Some(raw) = self.history_ks.get(&keys::v2::history_current_key(id))? {
            let version = u64::from_le_bytes(
                raw.as_slice()
                    .try_into()
                    .map_err(|_| NopalError::Custom("Invalid version format".into()))?,
            );
            // Un puntero sin versión (GC agresivo) no impide el borrado.
            if let Some(v) = self.history_ks.get(&keys::v2::history_version_key(id, version))? {
                let mut current: VersionedNode = deserialize(&v)?;
                if current.valid_to.is_none() {
                    current.invalidate(timestamp);
                    history_batch.insert(keys::v2::history_version_key(id, version), serialize(&current)?);
                }
            }
        } else if let Some(stamp) = self.node_stamp(id)?
            && stamp.ts() < timestamp
        {
            // Sin cadena y con marca (ver [`Stamp`]): la v1 implícita se
            // materializa YA cerrada, desde el registro que este mismo lote
            // borra, con su lista, su puntero y su entrada del índice ts.
            let mut v1 = VersionedNode::new(deserialize::<Node>(&value)?, stamp.ts());
            v1.invalidate(timestamp);
            history_batch.insert(keys::v2::history_version_key(id, 1), serialize(&v1)?);
            history_batch.insert(keys::v2::history_current_key(id), 1u64.to_le_bytes().as_ref());
            history_batch.insert(keys::v2::history_versions_key(id), serialize(&vec![1u64])?);
            indexes_batch.insert(keys::v2::ts_index_key(v1.timestamp, id, 1), EMPTY_VALUE);
            if matches!(stamp, Stamp::Birth(_)) {
                history_batch.remove(keys::v2::history_node_birth_key(id));
            }
        }

        self.engine.apply_multi(vec![
            (ENTITIES_TREE.to_string(), entities_batch),
            (LABEL_IDX_TREE.to_string(), label_batch),
            (HISTORY_TREE.to_string(), history_batch),
            (INDEXES_TREE.to_string(), indexes_batch),
        ])
    }

    /// Inserta una arista
    ///
    /// Primitiva sin historia; retira la marca de una arista sin versiones
    /// como [`Self::insert_node`].
    pub async fn insert_edge(&self, edge: &Edge) -> Result<()> {
        let mut edges = kv::WriteBatch::default();
        edges.insert(edge.id.to_string().as_bytes(), serialize(edge)?);
        let mut history = kv::WriteBatch::default();
        self.stage_unstamp_edge(edge.id, &mut history)?;
        self.engine.apply_multi(vec![
            (EDGES_TREE.to_string(), edges),
            (HISTORY_TREE.to_string(), history),
        ])
    }

    /// Obtiene una arista por ID
    pub async fn get_edge(&self, id: EdgeId) -> Result<Edge> {
        let key = id.to_string();

        let value = self.edges_ks.get(key.as_bytes())?
            .ok_or_else(|| NopalError::EdgeNotFound(id.to_string()))?;

        let edge: Edge = deserialize(&value)?;
        Ok(edge)
    }

    pub async fn node_exists(&self, id: NodeId) -> Result<bool> {
        let key = keys::v2::node_key_v2(id);

        self.entities_ks.contains_key(&key)
    }

    /// Verifica si una arista existe
    pub async fn edge_exists(&self, id: EdgeId) -> Result<bool> {
        let key = id.to_string();

        self.edges_ks.contains_key(key.as_bytes())
    }

    /// Elimina una arista del storage
    pub async fn delete_edge(&self, id: EdgeId) -> Result<()> {
        let key = id.to_string();

        self.edges_ks.remove(key.as_bytes())?;

        Ok(())
    }

    // ═══════════════════════════════════════════════════════════════════════
    // VERSIONED EDGES — MVCC para aristas
    // Tree "versioned_edges": key = "{edge_id}:v{version}", value = VersionedEdge (MessagePack)
    // Tree "versioned_edges_current": key = edge_id, value = current VersionedEdge
    // ═══════════════════════════════════════════════════════════════════════

    /// Inserta la primera versión de una arista en el historial MVCC.
    /// Debe llamarse justo después de `insert_edge()`.
    pub async fn insert_versioned_edge(&self, edge: &Edge, timestamp: u64) -> Result<()> {
        let versioned = VersionedEdge::new(edge.clone(), timestamp);
        let key = keys::edge_version_key(edge.id, versioned.version);
        let value = serialize(&versioned)?;
        let current_value = serialize(&versioned)?;

        self.versioned_edges_ks.insert(key.as_bytes(), &value)?;

        self.versioned_edges_current_ks
            .insert(edge.id.to_string().as_bytes(), &current_value)?;

        // Avanzar la cota persistida del reloj lógico (nunca retrocede)
        self.bump_clock(META_NEXT_TIMESTAMP, timestamp.saturating_add(1))?;

        Ok(())
    }

    /// Obtiene la versión actual de una arista del historial MVCC.
    pub async fn get_current_versioned_edge(&self, id: EdgeId) -> Result<VersionedEdge> {
        let value = self
            .versioned_edges_current_ks
            .get(id.to_string().as_bytes())?
            .ok_or_else(|| NopalError::EdgeNotFound(id.to_string()))?;
        let versioned: VersionedEdge = deserialize(&value)?;
        Ok(versioned)
    }

    /// Marca una arista como eliminada: cierra su valid_to en la versión actual.
    /// Debe llamarse justo antes de `delete_edge()`.
    pub async fn mark_edge_deleted(&self, id: EdgeId, timestamp: u64) -> Result<()> {
        let current = self.get_current_versioned_edge(id).await?;
        // Reescribir la entrada del historial con valid_to
        let closed = current.with_valid_to(timestamp);
        let key = keys::edge_version_key(id, closed.version);
        let value = serialize(&closed)?;

        self.versioned_edges_ks.insert(key.as_bytes(), &value)?;

        // Eliminar la entrada current (la arista ya no está activa)
        self.versioned_edges_current_ks
            .remove(id.to_string().as_bytes())?;

        Ok(())
    }

    /// Retorna todas las versiones de una arista, ordenadas de más antigua a
    /// más reciente. Una arista sin versiones con marca devuelve su versión
    /// implícita (ver [`Stamp`]).
    pub async fn get_edge_history(&self, id: EdgeId) -> Result<Vec<VersionedEdge>> {
        let prefix = keys::edge_versions_prefix(id);

        let mut versions: Vec<VersionedEdge> = self
            .versioned_edges_ks
            .scan_prefix(prefix.as_bytes())
            .filter_map(|r| r.ok())
            .filter_map(|(_, v)| deserialize::<VersionedEdge>(&v).ok())
            .collect();
        if versions.is_empty() {
            return Ok(self.implicit_edge(id)?.map(|(_, v)| v).into_iter().collect());
        }

        versions.sort_by_key(|v| v.version);
        Ok(versions)
    }

    /// Retorna todas las aristas de un tipo específico válidas en `timestamp`.
    /// Escanea el historial MVCC completo — O(total versioned edges) — más
    /// las marcas de las aristas sin versiones (las del bulk y las adoptadas
    /// tienen una versión implícita, ver [`Stamp`]: sin esto desaparecerían
    /// de toda lectura en el pasado).
    ///
    /// `HistoryUnavailable` si alguna arista de ese tipo tiene su suelo de
    /// historia ([`Self::edge_history_floor`]) por encima de `timestamp`: la
    /// adopción la marcó en F, así que omitirla (o incluirla) en ese pasado
    /// sería inventar la respuesta.
    pub async fn get_versioned_edges_of_type_at(
        &self,
        edge_type: &str,
        timestamp: u64,
    ) -> Result<Vec<Edge>> {
        // Track seen edge_ids to only include the best (latest valid) version per edge
        let mut best: HashMap<EdgeId, VersionedEdge> = HashMap::new();
        let mut of_type: HashSet<EdgeId> = HashSet::new();

        for result in self.versioned_edges_ks.iter() {
            let (_, v) = result?;
            let Ok(ve) = deserialize::<VersionedEdge>(&v) else { continue };
            if ve.edge_data.edge_type != edge_type {
                continue;
            }
            of_type.insert(ve.id);
            if ve.is_valid_at(timestamp) {
                let entry = best.entry(ve.id).or_insert_with(|| ve.clone());
                if ve.version > entry.version {
                    *entry = ve;
                }
            }
        }

        let below_floor = |id: EdgeId, floor: u64| {
            NopalError::HistoryUnavailable(format!(
                "edge {id} ({edge_type}) at timestamp {timestamp}: its history starts at {floor} \
                 (it was written without a version before 0.10.1)"
            ))
        };
        for &id in &of_type {
            if let Some(floor) = self.edge_history_floor(id)?
                && timestamp < floor
            {
                return Err(below_floor(id, floor));
            }
        }

        // Aristas sin versiones con marca: su versión implícita.
        let mut stamped: HashSet<EdgeId> = HashSet::new();
        for tag in [keys::v2::HISTORY_EDGE_BIRTH_TAG, keys::v2::HISTORY_EDGE_FLOOR_TAG] {
            for item in self.history_ks.scan_prefix(&[tag]) {
                let (key, _) = item?;
                let id = keys::v2::parse_history_stamp_key(&key).ok_or_else(|| malformed_key(HISTORY_TREE, &key))?;
                if !of_type.contains(&id) {
                    stamped.insert(id);
                }
            }
        }
        for id in stamped {
            if self.versioned_edges_ks.contains_key(keys::edge_version_key(id, 1).as_bytes())? {
                continue; // tiene cadena (de otro tipo): ya se miró arriba
            }
            let Some((stamp, implicit)) = self.implicit_edge(id)? else {
                continue; // sin registro: no se sabe ni de qué tipo era
            };
            if implicit.edge_data.edge_type != edge_type {
                continue;
            }
            match stamp {
                _ if timestamp >= stamp.ts() => {
                    best.insert(id, implicit);
                }
                Stamp::Birth(_) => {}
                Stamp::Floor(f) => return Err(below_floor(id, f)),
            }
        }

        Ok(best.into_values().map(|ve| ve.edge_data).collect())
    }

    // ─── Adyacencia v2 (F5.3): arista-por-clave tipada, keyspace `adjacency` ──
    //
    // Cada arista son exactamente DOS claves de 53 bytes con valor vacío
    // (`O|src|etype|tgt|edge` + espejo `I|tgt|etype|src|edge`, codec en
    // `keys::v2`), escritas/borradas en el MISMO `apply_multi` que su
    // registro del keyspace `edges`. La invariante "jamás edges sin sus O/I,
    // ni O sin su espejo I" la garantiza la atomicidad cross-keyspace del
    // contrato KV (F5.1) — no una convención de callers. Costo por operación:
    // O(1) puts/removes (el v1 reescribía la lista completa del nodo: O(deg)).

    /// Interner nombre↔u32 de tipos de arista, cargado del catalog al abrir.
    pub(crate) fn edge_type_interner(&self) -> &EdgeTypeInterner {
        &self.interner
    }

    /// Id internado del tipo, asignando uno nuevo si no existía (batch
    /// atómico sobre el catalog). Toda ASIGNACIÓN debe correr bajo el
    /// write_gate del `Graph` — el mismo régimen serializado del resto de
    /// las escrituras; para tipos ya internados es un lookup RAM O(1).
    pub(crate) fn intern_edge_type(&self, name: &str) -> Result<u32> {
        self.edge_type_interner().intern(&self.catalog_ks, name)
    }

    /// Nombre de un tipo de arista internado, o `None` si el id no existe.
    pub(crate) fn resolve_edge_type(&self, id: u32) -> Option<String> {
        self.edge_type_interner().resolve(id)
    }

    /// Inserta una arista Y sus dos claves de adyacencia (O + espejo I) como
    /// UNA transacción cross-keyspace (`apply_multi`): o se ve todo, o nada.
    /// Idempotente (puts): el redo del WAL puede re-aplicarla sin duplicar.
    pub async fn insert_edge_with_adjacency(&self, edge: &Edge, etype_id: u32) -> Result<()> {
        let mut edges_batch = kv::WriteBatch::default();
        edges_batch.insert(edge.id.to_string().as_bytes(), serialize(edge)?);

        let mut adj_batch = kv::WriteBatch::default();
        adj_batch.insert(keys::v2::adj_out_key(edge.source, etype_id, edge.target, edge.id), EMPTY_VALUE);
        adj_batch.insert(keys::v2::adj_in_key(edge.source, etype_id, edge.target, edge.id), EMPTY_VALUE);

        // Primitiva sin historia: retira la marca (ver `insert_node`).
        let mut history_batch = kv::WriteBatch::default();
        self.stage_unstamp_edge(edge.id, &mut history_batch)?;

        self.engine.apply_multi(vec![
            (EDGES_TREE.to_string(), edges_batch),
            (ADJACENCY_TREE.to_string(), adj_batch),
            (HISTORY_TREE.to_string(), history_batch),
        ])
    }

    /// Todo lo que persiste una arista nueva, en UN `apply_multi`: el
    /// registro (`edges`), sus dos claves de adyacencia, su primera versión
    /// MVCC y el puntero current (`versioned_edges*`) y la cota del reloj
    /// lógico (`catalog`). Es `insert_edge_with_adjacency` +
    /// `insert_versioned_edge` fundidos.
    ///
    /// Por qué existe: como cuatro llamadas eran cuatro commits del motor
    /// (apply_multi + insert + insert + rmw del reloj). En sled un commit
    /// es memoria; en redb cada uno escribe páginas al archivo, y esos
    /// cuatro sumaban ~118 µs por arista frente a ~23 µs en sled: era la
    /// componente entera de `reads_64_with_writer` en el gate del flip. Un
    /// commit deja además la arista y su versión atómicas entre sí, que
    /// antes no lo eran.
    ///
    /// Solo debe llamarse bajo el single-writer apply: el reloj se lee y
    /// se escribe sin RMW, así que el escritor tiene que ser único.
    ///
    /// Desde 0.10.1 la versión CONTINÚA la cadena de la arista (ver
    /// [`Self::plan_edge_version`]): re-escribir un id existente cierra la
    /// vigente y escribe v+1, y recrear una arista borrada sigue desde su
    /// versión más alta. Hasta 0.10.0 escribía siempre la v1, pisando la
    /// historia. Si la cadena ya tiene una versión en `>= timestamp` (redo
    /// del WAL de algo ya aplicado) no escribe nada.
    pub async fn insert_edge_full(&self, edge: &Edge, etype_id: u32, timestamp: u64) -> Result<()> {
        let plan = self.plan_edge_version(edge, timestamp)?;
        self.insert_edge_planned(edge, etype_id, timestamp, plan)
    }

    /// Cuerpo de [`Self::insert_edge_full`] con el plan ya calculado (el
    /// apply del grafo lo consulta antes para no tocar esquema ni RAM si la
    /// escritura está superada).
    pub(crate) fn insert_edge_planned(
        &self,
        edge: &Edge,
        etype_id: u32,
        timestamp: u64,
        plan: EdgeVersionPlan,
    ) -> Result<()> {
        let EdgeVersionPlan::Write(write) = plan else {
            return Ok(());
        };
        let mut edges_batch = kv::WriteBatch::default();
        edges_batch.insert(edge.id.to_string().as_bytes(), serialize(edge)?);

        let mut adj_batch = kv::WriteBatch::default();
        adj_batch.insert(keys::v2::adj_out_key(edge.source, etype_id, edge.target, edge.id), EMPTY_VALUE);
        adj_batch.insert(keys::v2::adj_in_key(edge.source, etype_id, edge.target, edge.id), EMPTY_VALUE);

        let mut versions_batch = kv::WriteBatch::default();
        let mut current_batch = kv::WriteBatch::default();
        let mut history_batch = kv::WriteBatch::default();
        Self::stage_edge_version(&write, &mut versions_batch, &mut current_batch, &mut history_batch)?;

        let mut catalog_batch = kv::WriteBatch::default();
        self.stage_clock_bump(timestamp, &mut catalog_batch)?;

        self.engine.apply_multi(vec![
            (EDGES_TREE.to_string(), edges_batch),
            (ADJACENCY_TREE.to_string(), adj_batch),
            (VERSIONED_EDGES_TREE.to_string(), versions_batch),
            (VERSIONED_EDGES_CURRENT_TREE.to_string(), current_batch),
            (HISTORY_TREE.to_string(), history_batch),
            (CATALOG_TREE.to_string(), catalog_batch),
        ])
    }

    /// Qué versión deja una escritura de `edge` en `timestamp`:
    ///
    /// - con puntero current (arista viva): la vigente se cierra en
    ///   `timestamp` y la nueva es v+1;
    /// - sin current pero con versiones (arista borrada que se recrea): v+1
    ///   de la más alta, sin re-fechar su cierre. Una versión más alta que
    ///   siguiera abierta sin current (estado que ningún camino actual deja)
    ///   se cierra aquí;
    /// - sin versiones, con marca y registro (ver [`Stamp`]): se materializa
    ///   la v1 implícita (`valid_from` = marca, `valid_to` = `timestamp`) y
    ///   la nueva es v2; la marca de nacimiento se borra en el mismo lote;
    /// - sin versiones ni marca: v1.
    ///
    /// [`EdgeVersionPlan::Superseded`] si la versión más reciente (o la
    /// marca) tiene timestamp `>= timestamp`: la guarda de idempotencia del
    /// redo, la misma que la de los nodos. Se descartó comparar por
    /// contenido (como hace `replay_edge_property_update` para decidir si
    /// re-aplicar): con la cadena, un redo repetido escribiría versiones
    /// duplicadas. Límite declarado: `add_edge` toma su timestamp antes de
    /// encolarse, así que dos altas concurrentes del MISMO id pueden
    /// aplicarse fuera de orden; la de timestamp menor llega superada y no se
    /// escribe (gana la de mayor timestamp, y registro e historia siguen de
    /// acuerdo).
    pub(crate) fn plan_edge_version(&self, edge: &Edge, timestamp: u64) -> Result<EdgeVersionPlan> {
        let write = |prev, new, drop_birth| Ok(EdgeVersionPlan::Write(EdgeVersionWrite { prev, new, drop_birth }));
        if let Some(raw) = self.versioned_edges_current_ks.get(edge.id.to_string().as_bytes())? {
            let current: VersionedEdge = deserialize(&raw)?;
            if current.timestamp >= timestamp {
                return Ok(EdgeVersionPlan::Superseded);
            }
            let new = VersionedEdge::new_version(&current, edge.clone(), timestamp);
            let prev = current.valid_to.is_none().then(|| current.with_valid_to(timestamp));
            return write(prev, new, false);
        }
        match self.highest_edge_version(edge.id)? {
            Some(h) if h.timestamp >= timestamp => Ok(EdgeVersionPlan::Superseded),
            Some(h) => {
                let new = VersionedEdge::new_version(&h, edge.clone(), timestamp);
                let prev = h.valid_to.is_none().then(|| h.with_valid_to(timestamp));
                write(prev, new, false)
            }
            None => {
                // El registro primero: sin él, una marca no tiene versión
                // implícita que materializar (una de nacimiento huérfana,
                // que solo deja una primitiva de bajo nivel, queda inerte
                // bajo la cadena que nace aquí). Así una arista nueva — el
                // caso de siempre — no paga la lectura de las marcas.
                let Some(record) = self.edges_ks.get(edge.id.to_string().as_bytes())? else {
                    return write(None, VersionedEdge::new(edge.clone(), timestamp), false);
                };
                let Some(stamp) = self.edge_stamp(edge.id)? else {
                    return write(None, VersionedEdge::new(edge.clone(), timestamp), false);
                };
                if stamp.ts() >= timestamp {
                    return Ok(EdgeVersionPlan::Superseded);
                }
                let v1 = Self::implicit_edge_version(deserialize(&record)?, stamp).with_valid_to(timestamp);
                let new = VersionedEdge::new_version(&v1, edge.clone(), timestamp);
                write(Some(v1), new, matches!(stamp, Stamp::Birth(_)))
            }
        }
    }

    /// La versión de número más alto de una arista, por lecturas puntuales:
    /// las versiones de una arista son contiguas desde v1 (el GC no las
    /// borra y toda escritura añade v+1), así que basta sondear v1 y, si
    /// existe, buscar el final con saltos exponenciales y bisección —
    /// O(log versiones) `get`s; una arista nueva paga uno.
    ///
    /// Se descartó el scan por prefijo `{id}:v`: en redb todo scan publica
    /// antes la ventana de escritura pendiente (un commit con escritura de
    /// páginas), y hacerlo por cada arista nueva multiplicaba por ~9 el
    /// coste de `add_edge` (bench `writes_direct_concurrent`).
    fn highest_edge_version(&self, id: EdgeId) -> Result<Option<VersionedEdge>> {
        let get = |v: u64| self.versioned_edges_ks.get(keys::edge_version_key(id, v).as_bytes());
        let Some(first) = get(1)? else {
            return Ok(None);
        };
        // `lo` existe; se busca un `hi` que no exista.
        let (mut lo, mut lo_value) = (1u64, first);
        let mut hi = 2u64;
        while let Some(v) = get(hi)? {
            lo = hi;
            lo_value = v;
            hi = hi.saturating_mul(2);
        }
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            match get(mid)? {
                Some(v) => {
                    lo = mid;
                    lo_value = v;
                }
                None => hi = mid,
            }
        }
        deserialize::<VersionedEdge>(&lo_value).map(Some)
    }

    /// Añade a los lotes una versión nueva de arista (y el cierre de la
    /// anterior, o la v1 implícita materializada, si lo hay), con el puntero
    /// current apuntando a la nueva y, si toca, la marca de nacimiento fuera.
    fn stage_edge_version(
        write: &EdgeVersionWrite,
        versions_batch: &mut kv::WriteBatch,
        current_batch: &mut kv::WriteBatch,
        history_batch: &mut kv::WriteBatch,
    ) -> Result<()> {
        if let Some(prev) = &write.prev {
            versions_batch.insert(keys::edge_version_key(prev.id, prev.version).as_bytes(), serialize(prev)?);
        }
        let new = &write.new;
        let value = serialize(new)?;
        versions_batch.insert(keys::edge_version_key(new.id, new.version).as_bytes(), value.clone());
        current_batch.insert(new.id.to_string().as_bytes(), value);
        if write.drop_birth {
            history_batch.remove(keys::v2::history_edge_birth_key(new.id));
        }
        Ok(())
    }

    /// `true` si `id` es una arista NUEVA de verdad para el bulk: sin
    /// versiones y sin marca (el llamador ya sabe que no tiene registro).
    /// Basta sondear la v1: las versiones son contiguas desde 1.
    pub(crate) fn edge_is_unborn(&self, id: EdgeId) -> Result<bool> {
        if self.versioned_edges_ks.contains_key(keys::edge_version_key(id, 1).as_bytes())? {
            return Ok(false);
        }
        Ok(self.edge_stamp(id)?.is_none())
    }

    /// Alta de un LOTE de aristas con adyacencia, todas con el mismo
    /// `timestamp`, en UN `apply_multi` con la cota del reloj. Los ids deben
    /// venir deduplicados (el plan de cada una lee su cadena del disco). Las
    /// de `newborn[i] == true` (sin registro, versiones ni marca: ver
    /// [`Self::edge_is_unborn`]) llevan solo su marca de NACIMIENTO, sin
    /// copia en una v1 (ver [`Stamp`]); el resto pasa por el plan versionado.
    /// Devuelve, por posición, cuáles se escribieron (las superadas no). La
    /// primitiva pública [`Self::insert_edges_batch`] sigue sin historia.
    pub(crate) async fn insert_edges_batch_versioned(
        &self,
        edges: &[&Edge],
        newborn: &[bool],
        timestamp: u64,
    ) -> Result<Vec<bool>> {
        let mut edges_batch = kv::WriteBatch::default();
        let mut adj_batch = kv::WriteBatch::default();
        let mut versions_batch = kv::WriteBatch::default();
        let mut current_batch = kv::WriteBatch::default();
        let mut history_batch = kv::WriteBatch::default();
        let mut written = Vec::with_capacity(edges.len());
        let stamp = timestamp.to_be_bytes();

        for (edge, &born) in edges.iter().zip(newborn) {
            if born {
                history_batch.insert(keys::v2::history_edge_birth_key(edge.id), stamp.as_ref());
            } else {
                let EdgeVersionPlan::Write(write) = self.plan_edge_version(edge, timestamp)? else {
                    written.push(false);
                    continue;
                };
                Self::stage_edge_version(&write, &mut versions_batch, &mut current_batch, &mut history_batch)?;
            }
            let etype_id = self.intern_edge_type(&edge.edge_type)?;
            edges_batch.insert(edge.id.to_string().as_bytes(), serialize(edge)?);
            adj_batch.insert(keys::v2::adj_out_key(edge.source, etype_id, edge.target, edge.id), EMPTY_VALUE);
            adj_batch.insert(keys::v2::adj_in_key(edge.source, etype_id, edge.target, edge.id), EMPTY_VALUE);
            written.push(true);
        }

        let mut catalog_batch = kv::WriteBatch::default();
        self.stage_clock_bump(timestamp, &mut catalog_batch)?;
        self.engine.apply_multi(vec![
            (EDGES_TREE.to_string(), edges_batch),
            (ADJACENCY_TREE.to_string(), adj_batch),
            (VERSIONED_EDGES_TREE.to_string(), versions_batch),
            (VERSIONED_EDGES_CURRENT_TREE.to_string(), current_batch),
            (HISTORY_TREE.to_string(), history_batch),
            (CATALOG_TREE.to_string(), catalog_batch),
        ])?;
        log::debug!("Batch inserted {} edges at ts {}", edges.len(), timestamp);
        Ok(written)
    }

    /// Elimina una arista Y sus dos claves de adyacencia — el espejo exacto
    /// de `insert_edge_with_adjacency`: 3 removes en un `apply_multi`.
    ///
    /// No toca la historia MVCC de la arista; el borrado del grafo usa
    /// [`Self::remove_edge_closing_version`], que la cierra en el mismo lote.
    pub async fn remove_edge_with_adjacency(&self, edge: &Edge, etype_id: u32) -> Result<()> {
        self.remove_edge_batches(edge, etype_id, None)
    }

    /// Como [`Self::remove_edge_with_adjacency`], pero cerrando ADEMÁS la
    /// versión MVCC vigente de la arista (`valid_to = timestamp`, fuera el
    /// puntero current) en el MISMO `apply_multi`. Antes el cierre
    /// (`mark_edge_deleted`) era un commit aparte: un crash entre los dos
    /// dejaba la arista viva con su historia ya cerrada, y el time-travel
    /// la daba por borrada mientras el grafo actual la seguía mostrando.
    /// Una arista sin versión (anterior al versionado) se borra igual; con
    /// marca, su v1 implícita se materializa cerrada (ver [`Stamp`]).
    pub async fn remove_edge_closing_version(
        &self,
        edge: &Edge,
        etype_id: u32,
        timestamp: u64,
    ) -> Result<()> {
        self.remove_edge_batches(edge, etype_id, Some(timestamp))
    }

    fn remove_edge_batches(&self, edge: &Edge, etype_id: u32, close_at: Option<u64>) -> Result<()> {
        let mut edges_batch = kv::WriteBatch::default();
        edges_batch.remove(edge.id.to_string().as_bytes());

        let mut adj_batch = kv::WriteBatch::default();
        adj_batch.remove(keys::v2::adj_out_key(edge.source, etype_id, edge.target, edge.id));
        adj_batch.remove(keys::v2::adj_in_key(edge.source, etype_id, edge.target, edge.id));

        let mut batches = vec![
            (EDGES_TREE.to_string(), edges_batch),
            (ADJACENCY_TREE.to_string(), adj_batch),
        ];
        if let Some(timestamp) = close_at {
            let mut versions_batch = kv::WriteBatch::default();
            let mut current_batch = kv::WriteBatch::default();
            let mut history_batch = kv::WriteBatch::default();
            self.stage_edge_version_close(
                edge.id,
                timestamp,
                &mut versions_batch,
                &mut current_batch,
                &mut history_batch,
            )?;
            batches.push((VERSIONED_EDGES_TREE.to_string(), versions_batch));
            batches.push((VERSIONED_EDGES_CURRENT_TREE.to_string(), current_batch));
            batches.push((HISTORY_TREE.to_string(), history_batch));
        }
        self.engine.apply_multi(batches)
    }

    /// Añade a los lotes el cierre de la versión vigente de una arista:
    /// la versión reescrita con `valid_to = timestamp` y el borrado de su
    /// puntero current. Sin current ni versiones pero con marca (ver
    /// [`Stamp`]), materializa la v1 implícita YA cerrada (`valid_from` =
    /// marca, `valid_to` = `timestamp`) y retira la marca de nacimiento; lee
    /// el registro, así que va antes de borrarlo en el mismo lote. Sin nada
    /// de eso (arista anterior al versionado, o ya cerrada por un intento
    /// previo) no añade nada: idempotente.
    fn stage_edge_version_close(
        &self,
        id: EdgeId,
        timestamp: u64,
        versions_batch: &mut kv::WriteBatch,
        current_batch: &mut kv::WriteBatch,
        history_batch: &mut kv::WriteBatch,
    ) -> Result<()> {
        let Some(value) = self.versioned_edges_current_ks.get(id.to_string().as_bytes())? else {
            if self.highest_edge_version(id)?.is_some() {
                return Ok(());
            }
            if let Some((stamp, v1)) = self.implicit_edge(id)?
                && stamp.ts() < timestamp
            {
                let closed = v1.with_valid_to(timestamp);
                versions_batch.insert(keys::edge_version_key(id, 1).as_bytes(), serialize(&closed)?);
                if matches!(stamp, Stamp::Birth(_)) {
                    history_batch.remove(keys::v2::history_edge_birth_key(id));
                }
            }
            return Ok(());
        };
        let closed = deserialize::<VersionedEdge>(&value)?.with_valid_to(timestamp);
        versions_batch.insert(keys::edge_version_key(id, closed.version).as_bytes(), serialize(&closed)?);
        current_batch.remove(id.to_string().as_bytes());
        Ok(())
    }

    /// Adyacencia saliente de un nodo leída de DISCO: `(etype, target,
    /// edge)` en orden (etype, target, edge) — prefix scan O(deg del nodo).
    pub async fn scan_adjacency_out(&self, node: NodeId) -> Result<Vec<(u32, NodeId, EdgeId)>> {
        self.scan_adjacency_dir(keys::v2::adj_out_prefix(node))
    }

    /// Adyacencia entrante de un nodo leída de DISCO: `(etype, source, edge)`.
    pub async fn scan_adjacency_in(&self, node: NodeId) -> Result<Vec<(u32, NodeId, EdgeId)>> {
        self.scan_adjacency_dir(keys::v2::adj_in_prefix(node))
    }

    fn scan_adjacency_dir(&self, prefix: [u8; 17]) -> Result<Vec<(u32, NodeId, EdgeId)>> {
        let mut entries = Vec::new();
        for item in self.adjacency_ks.scan_prefix(&prefix) {
            let (key, _) = item?;
            let (_dir, _own, etype, other, edge) = parse_adj_key_strict(&key)?;
            entries.push((etype, other, edge));
        }
        Ok(entries)
    }

    /// Reconstruye los dos HashMaps RAM de adyacencia con un scan COMPLETO
    /// del keyspace `adjacency` (solo claves: el valor es vacío por
    /// contrato). Sustituye a `load_all_adjacency_indices` del layout v1.
    /// Un nodo sin aristas simplemente no aparece (v1 persistía listas
    /// vacías; en v2 ausencia == vacío).
    pub async fn load_all_adjacency_v2(&self) -> Result<(
        HashMap<NodeId, Vec<EdgeId>>,  // adjacency_out
        HashMap<NodeId, Vec<EdgeId>>,  // adjacency_in
    )> {
        let mut adjacency_out: HashMap<NodeId, Vec<EdgeId>> = HashMap::new();
        let mut adjacency_in: HashMap<NodeId, Vec<EdgeId>> = HashMap::new();

        for item in self.adjacency_ks.iter() {
            let (key, _) = item?;
            let (dir, own, _etype, _other, edge) = parse_adj_key_strict(&key)?;
            match dir {
                keys::v2::AdjDir::Out => adjacency_out.entry(own).or_default().push(edge),
                keys::v2::AdjDir::In => adjacency_in.entry(own).or_default().push(edge),
            }
        }

        Ok((adjacency_out, adjacency_in))
    }

    /// Purga hasta `max_edges` aristas incidentes a `node`: por cada una,
    /// su registro en `edges` + su clave O/I propia + el ESPEJO del otro
    /// extremo, todo en UN `apply_multi` atómico. Retorna `(saliente?, id del
    /// tipo internado, otro extremo, edge)` por arista purgada (el tipo lo
    /// necesita el esquema para descontar cada arista; se resuelve con
    /// [`Self::resolve_edge_type`]); vacío = no queda adyacencia del
    /// nodo en disco. Idempotente: cada chunk re-escanea desde el prefijo y
    /// las claves ya purgadas no reaparecen — un crash intermedio deja
    /// aristas completas de menos, jamás pares rotos.
    ///
    /// En el mismo lote se CIERRA la versión MVCC vigente de cada arista
    /// purgada con `close_at` (el timestamp del borrado del nodo): una
    /// arista purgada nunca queda con su historia abierta, y el time-travel
    /// posterior al borrado no la ve viva. Antes la purga no tocaba la
    /// historia y `as_of` mostraba las aristas del nodo borrado para siempre.
    pub(crate) async fn purge_node_adjacency_chunk(
        &self,
        node: NodeId,
        max_edges: usize,
        close_at: u64,
    ) -> Result<Vec<(bool, u32, NodeId, EdgeId)>> {
        debug_assert!(max_edges > 0);
        // (saliente?, etype, otro, edge)
        let mut entries: Vec<(bool, u32, NodeId, EdgeId)> = Vec::new();
        for (is_out, prefix) in [
            (true, keys::v2::adj_out_prefix(node)),
            (false, keys::v2::adj_in_prefix(node)),
        ] {
            for item in self.adjacency_ks.scan_prefix(&prefix) {
                if entries.len() >= max_edges {
                    break;
                }
                let (key, _) = item?;
                let (_dir, _own, etype, other, edge) = parse_adj_key_strict(&key)?;
                entries.push((is_out, etype, other, edge));
            }
            if entries.len() >= max_edges {
                break;
            }
        }
        if entries.is_empty() {
            return Ok(Vec::new());
        }

        let mut edges_batch = kv::WriteBatch::default();
        let mut adj_batch = kv::WriteBatch::default();
        let mut versions_batch = kv::WriteBatch::default();
        let mut current_batch = kv::WriteBatch::default();
        let mut history_batch = kv::WriteBatch::default();
        // Un auto-lazo aparece dos veces (O e I del mismo nodo): su versión
        // se cierra una sola vez.
        let mut closed: HashSet<EdgeId> = HashSet::with_capacity(entries.len());
        for &(is_out, etype, other, edge) in &entries {
            edges_batch.remove(edge.to_string().as_bytes());
            // Los constructores reciben SIEMPRE (src, etype, tgt, edge) y
            // voltean solos el lado I — aquí solo se decide quién es src.
            let (src, tgt) = if is_out { (node, other) } else { (other, node) };
            adj_batch.remove(keys::v2::adj_out_key(src, etype, tgt, edge));
            adj_batch.remove(keys::v2::adj_in_key(src, etype, tgt, edge));
            if closed.insert(edge) {
                // Con marca y sin versiones, materializa la v1 implícita
                // cerrada (lee el registro antes de que el lote lo borre).
                self.stage_edge_version_close(
                    edge,
                    close_at,
                    &mut versions_batch,
                    &mut current_batch,
                    &mut history_batch,
                )?;
            }
        }
        self.engine.apply_multi(vec![
            (EDGES_TREE.to_string(), edges_batch),
            (ADJACENCY_TREE.to_string(), adj_batch),
            (VERSIONED_EDGES_TREE.to_string(), versions_batch),
            (VERSIONED_EDGES_CURRENT_TREE.to_string(), current_batch),
            (HISTORY_TREE.to_string(), history_batch),
        ])?;

        Ok(entries)
    }

    /// Reconstruye la adyacencia COMPLETA desde el keyspace `edges` (la
    /// fuente de verdad): interna los tipos, REESCRIBE las claves v2 en disco
    /// (clear + batches acotados) y devuelve los HashMaps para la RAM.
    /// Es el reparador canónico: cualquier clave O/I faltante o huérfana
    /// queda corregida. Idempotente.
    pub async fn rebuild_indices(&self) -> Result<(
        HashMap<NodeId, Vec<EdgeId>>,
        HashMap<NodeId, Vec<EdgeId>>,
    )> {
        let mut adjacency_out: HashMap<NodeId, Vec<EdgeId>> = HashMap::new();
        let mut adjacency_in: HashMap<NodeId, Vec<EdgeId>> = HashMap::new();

        self.adjacency_ks.clear()?;

        let mut batch = kv::WriteBatch::default();
        let mut pending_ops = 0usize;
        for item in self.edges_ks.iter() {
            let (_, value) = item?;
            let edge: Edge = deserialize(&value)?;
            let etype_id = self.intern_edge_type(&edge.edge_type)?;

            batch.insert(keys::v2::adj_out_key(edge.source, etype_id, edge.target, edge.id), EMPTY_VALUE);
            batch.insert(keys::v2::adj_in_key(edge.source, etype_id, edge.target, edge.id), EMPTY_VALUE);
            pending_ops += 2;
            if pending_ops >= REBUILD_BATCH_OPS {
                self.adjacency_ks.apply_batch(std::mem::take(&mut batch))?;
                pending_ops = 0;
            }

            adjacency_out.entry(edge.source).or_default().push(edge.id);
            adjacency_in.entry(edge.target).or_default().push(edge.id);
        }
        if pending_ops > 0 {
            self.adjacency_ks.apply_batch(batch)?;
        }

        Ok((adjacency_out, adjacency_in))
    }
    /// Agrega `node_id` al índice de `(property, value)`: una entrada, sin
    /// leer nada (v3, #197). Idempotente.
    ///
    /// ⚠️ FORMATO EN DISCO: la clave la define `encode_property_index_key`
    /// (tipada) más el `node_id`. NO usar `Display`/`to_display_string` aquí.
    pub async fn save_property_index(&self, property: &str, value: &PropertyValue, node_id: NodeId) -> Result<()> {
        let Some(key) = property_index_entry_key(property, value, node_id) else {
            return Ok(()); // Variante no indexable (Bytes/List/Object, F2)
        };
        self.prop_idx_ks.insert(&key, EMPTY_VALUE)
    }

    /// Remueve un NodeId de un índice de propiedad
    pub async fn remove_from_property_index(
        &self,
        property: &str,
        value: &PropertyValue,
        node_id: NodeId,
    ) -> Result<()> {
        let Some(key) = property_index_entry_key(property, value, node_id) else {
            return Ok(());
        };
        self.prop_idx_ks.remove(&key)
    }

    /// Obtiene lista de nodos que tienen una propiedad con cierto valor.
    ///
    /// Lookup TIPADO: `Int(1)`, `Float(1.0)` y `String("1")` son claves
    /// distintas (en el v1 colisionaban en la misma entrada).
    ///
    /// Los ids salen en orden de `NodeId` (con UUID v7, ≈ orden de creación).
    pub async fn get_nodes_by_property(&self, property: &str, value: &PropertyValue) -> Result<Vec<NodeId>> {
        let Some(prefix) = encode_property_index_key(property, value) else {
            return Ok(Vec::new());
        };
        let mut nodes = Vec::new();
        for item in self.prop_idx_ks.scan_prefix(&prefix) {
            let (key, _) = item?;
            // Solo las claves de ESTE valor: "PER" no abarca a "PERSON".
            if key.len() != prefix.len() + 16 {
                continue;
            }
            let id = NodeId::from_slice(&key[prefix.len()..])
                .map_err(|_| malformed_key(PROP_IDX_TREE, &key))?;
            nodes.push(id);
        }
        Ok(nodes)
    }

    /// [`Self::get_nodes_by_property`] que deja de leer al pasar de `limit`:
    /// `Some(ids)` si hay a lo sumo `limit`, `None` si hay más. Es la sonda
    /// del planificador de filtros (#214 fase 2): saber si un predicado es
    /// selectivo cuesta como mucho `limit + 1` claves, no la lista entera.
    pub async fn get_nodes_by_property_up_to(
        &self,
        property: &str,
        value: &PropertyValue,
        limit: usize,
    ) -> Result<Option<Vec<NodeId>>> {
        let Some(prefix) = encode_property_index_key(property, value) else {
            return Ok(Some(Vec::new()));
        };
        let mut nodes = Vec::new();
        for item in self.prop_idx_ks.scan_prefix(&prefix) {
            let (key, _) = item?;
            if key.len() != prefix.len() + 16 {
                continue;
            }
            if nodes.len() == limit {
                return Ok(None);
            }
            let id = NodeId::from_slice(&key[prefix.len()..])
                .map_err(|_| malformed_key(PROP_IDX_TREE, &key))?;
            nodes.push(id);
        }
        Ok(Some(nodes))
    }

    // ─── Índice de etiquetas (#207) ────────────────────────────────────────

    /// `true` si las lecturas por etiqueta pueden usar el índice.
    pub(crate) fn label_index_ready(&self) -> bool {
        self.label_index_ready.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Lo fija `Graph` al abrir, tras comprobar o reconstruir el índice.
    pub(crate) fn set_label_index_ready(&self, ready: bool) {
        self.label_index_ready.store(ready, std::sync::atomic::Ordering::Release);
    }

    /// Retira la entrada de `(label, node_id)`. La usa el cambio de etiqueta
    /// de un upsert, DESPUÉS de escribir el nodo con la etiqueta nueva.
    pub(crate) async fn remove_label_index_entry(&self, label: &str, node_id: NodeId) -> Result<()> {
        self.label_idx_ks.remove(&label_index_entry_key(label, node_id))
    }

    /// Ids con entrada para `label`, en orden de `NodeId`, empezando después
    /// de `start_after` y como mucho `limit` (`usize::MAX` = todos). Puede
    /// incluir entradas de más (un crash entre la entrada y el registro, o un
    /// cambio de etiqueta a medias): quien lea los nodos comprueba la
    /// etiqueta.
    fn label_index_ids(&self, label: &str, start_after: Option<NodeId>, limit: usize) -> Result<Vec<NodeId>> {
        let prefix = label_index_prefix(label);
        let start = match start_after {
            Some(id) => label_index_entry_key(label, id),
            None => prefix.clone(),
        };
        let mut ids = Vec::new();
        for item in self.label_idx_ks.range_from(&start) {
            let (key, _) = item?;
            if !key.starts_with(&prefix) {
                break;
            }
            if key.len() != prefix.len() + 16 {
                continue; // otra etiqueta con el mismo prefijo de bytes
            }
            let id = NodeId::from_slice(&key[prefix.len()..])
                .map_err(|_| malformed_key(LABEL_IDX_TREE, &key))?;
            if Some(id) == start_after {
                continue; // range_from es inclusivo
            }
            ids.push(id);
            if ids.len() >= limit {
                break;
            }
        }
        Ok(ids)
    }

    /// Lee los nodos de `ids` que existen y tienen `label`; descarta las
    /// entradas de más del índice.
    fn nodes_with_label(&self, ids: &[NodeId], label: &str) -> Result<Vec<Node>> {
        let mut nodes = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(value) = self.entities_ks.get(&keys::v2::node_key_v2(*id))? {
                let node: Node = deserialize(&value)?;
                if node.label == label {
                    nodes.push(node);
                }
            }
        }
        Ok(nodes)
    }

    /// Nodos con `label`. Con el índice listo lee solo esos nodos; si no,
    /// recorre `entities` (el comportamiento anterior a #207).
    pub async fn get_nodes_by_label(&self, label: &str) -> Result<Vec<Node>> {
        if self.label_index_ready() {
            let ids = self.label_index_ids(label, None, usize::MAX)?;
            return self.nodes_with_label(&ids, label);
        }
        let mut nodes = Vec::new();
        for item in self.entities_ks.scan_prefix(&[keys::v2::ENTITY_TAG]) {
            let (_, value) = item?;
            let node: Node = deserialize(&value)?;
            if node.label == label {
                nodes.push(node);
            }
        }
        Ok(nodes)
    }

    /// Reconstruye el índice de etiquetas desde `entities`: lo vacía y
    /// escribe una entrada por nodo, en lotes. Idempotente. Devuelve los
    /// nodos indexados.
    pub(crate) async fn rebuild_label_index(&self) -> Result<usize> {
        self.label_idx_ks.clear()?;
        let mut batch = kv::WriteBatch::default();
        let mut count = 0usize;
        for item in self.entities_ks.scan_prefix(&[keys::v2::ENTITY_TAG]) {
            let (key, value) = item?;
            let id = keys::v2::parse_node_key_v2(&key).ok_or_else(|| malformed_key(ENTITIES_TREE, &key))?;
            let node: Node = deserialize(&value)?;
            batch.insert(label_index_entry_key(&node.label, id), EMPTY_VALUE);
            count += 1;
            if batch.ops().len() >= REBUILD_BATCH_OPS {
                self.label_idx_ks.apply_batch(std::mem::take(&mut batch))?;
            }
        }
        if !batch.ops().is_empty() {
            self.label_idx_ks.apply_batch(batch)?;
        }
        Ok(count)
    }

    /// Borra las claves del formato LEGADO v1 (`idx:prop:*` en el tree
    /// default). Idempotente; parte de la migración a v2.
    pub(crate) async fn clear_legacy_property_index(&self) -> Result<usize> {
        let mut removed = 0usize;
        let keys: Vec<Vec<u8>> = self
            .default_ks
            .scan_prefix(keys::LEGACY_PROP_IDX_PREFIX)
            .map(|item| item.map(|(k, _)| k))
            .collect::<Result<Vec<_>>>()?;
        for key in keys {
            self.default_ks.remove(&key)?;
            removed += 1;
        }
        Ok(removed)
    }

    /// Vacía el índice v2 completo (para rebuild). Idempotente.
    pub(crate) async fn clear_property_index_v2(&self) -> Result<()> {
        self.prop_idx_ks.clear()?;
        Ok(())
    }

    // ═════════════════════════════════════════════════════════
    // ✅ MÉTODOS DE EMBEDDINGS
    // ═════════════════════════════════════════════════════════

    /// Comprueba (de forma síncrona) si existe un embedding para `node_id` y `model`.
    #[cfg(feature = "embeddings")]
    pub fn node_embedding_exists_sync(&self, node_id: crate::types::NodeId, model: &str) -> bool {
        self.try_node_embedding_exists_sync(node_id, model).unwrap_or(false)
    }

    /// Comprueba (sync, con semántica estricta) si existe un embedding para `node_id` y `model`.
    #[cfg(feature = "embeddings")]
    pub fn try_node_embedding_exists_sync(
        &self,
        node_id: crate::types::NodeId,
        model: &str,
    ) -> Result<bool> {
        let key = format!("{}:{}", node_id, model);
        let tree = self.open_embeddings_tree_sync()?;
        tree.contains_key(key.as_bytes())
    }

    /// Carga (sync) el embedding de `node_id` y `model`.
    #[cfg(feature = "embeddings")]
    pub fn load_node_embedding_sync(
        &self,
        node_id: NodeId,
        model: &str,
    ) -> Result<crate::embeddings::Embedding> {
        let key = format!("{}:{}", node_id, model);
        let tree = self.open_embeddings_tree_sync()?;
        let value = tree
            .get(key.as_bytes())?
            .ok_or_else(|| NopalError::custom(format!("Embedding not found for node {} model {}", node_id, model)))?;
        let embedding: crate::embeddings::Embedding = deserialize(&value)?;
        Ok(embedding)
    }

    /// Comprueba (sync, con semántica estricta) si existe un embedding para `edge_id` y `model`.
    #[cfg(feature = "embeddings")]
    pub fn try_edge_embedding_exists_sync(
        &self,
        edge_id: EdgeId,
        model: &str,
    ) -> Result<bool> {
        let key = format!("e:{}:{}", edge_id, model);
        let tree = self.open_embeddings_tree_sync()?;
        tree.contains_key(key.as_bytes())
    }

    /// Carga (sync, estricta) el embedding de `edge_id` y `model`.
    #[cfg(feature = "embeddings")]
    pub fn load_edge_embedding_sync(
        &self,
        edge_id: EdgeId,
        model: &str,
    ) -> Result<crate::embeddings::EdgeEmbedding> {
        let key = format!("e:{}:{}", edge_id, model);
        let tree = self.open_embeddings_tree_sync()?;
        let value = tree
            .get(key.as_bytes())?
            .ok_or_else(|| NopalError::custom(format!("Embedding not found for edge {} model {}", edge_id, model)))?;
        let embedding: crate::embeddings::EdgeEmbedding = deserialize(&value)?;
        Ok(embedding)
    }

    #[cfg(feature = "embeddings")]
    pub async fn save_node_embedding(&self, embedding: &crate::embeddings::Embedding) -> Result<()> {
        let key = format!("{}:{}", embedding.node_id, embedding.model);
        let value = serialize(embedding)?;

        let tree = self.open_embeddings_tree_sync()?;
        tree.insert(key.as_bytes(), &value)?;
        Ok(())
    }

    /// Guarda varios embeddings en lotes de [`EMBEDDING_WRITE_CHUNK`] por
    /// transacción del motor (#175). Uno por uno era una transacción por
    /// embedding. Cada bloque es atómico; los bloques, no entre sí (el
    /// llamador valida antes de escribir, así que solo un error de IO puede
    /// dejar el lote a medias).
    #[cfg(feature = "embeddings")]
    pub async fn save_node_embeddings(&self, embeddings: &[crate::embeddings::Embedding]) -> Result<()> {
        let tree = self.open_embeddings_tree_sync()?;
        for chunk in embeddings.chunks(EMBEDDING_WRITE_CHUNK) {
            let mut batch = kv::WriteBatch::default();
            for embedding in chunk {
                let key = format!("{}:{}", embedding.node_id, embedding.model);
                batch.insert(key.into_bytes(), serialize(embedding)?);
            }
            tree.apply_batch(batch)?;
        }
        Ok(())
    }

    #[cfg(feature = "embeddings")]
    pub async fn load_node_embedding(&self, node_id: NodeId, model: &str) -> Result<crate::embeddings::Embedding> {
        let key = format!("{}:{}", node_id, model);

        let tree = self.open_embeddings_tree_sync()?;
        let value = tree.get(key.as_bytes())?
            .ok_or_else(|| NopalError::custom(format!("Embedding not found for node {} model {}", node_id, model)))?;
        let embedding: crate::embeddings::Embedding = deserialize(&value)?;
        Ok(embedding)
    }

    /// Carga los embeddings de `model` para un conjunto ACOTADO de nodos,
    /// omitiendo en silencio los que no tienen uno.
    ///
    /// A diferencia de [`Self::load_node_embedding`], la ausencia no es error:
    /// el llamador típico es un camino de búsqueda sobre un conjunto de nodos
    /// que pasaron un filtro de grafo, donde tener embedding es opcional.
    /// A diferencia de [`Self::load_all_node_embeddings_for_model`], no
    /// escanea el keyspace: resuelve las claves en un solo `get_many` (una
    /// tabla de lectura, una toma del overlay, #224), así que el costo lo
    /// acota el llamador y no el tamaño del índice.
    #[cfg(feature = "embeddings")]
    pub async fn load_node_embeddings_for(
        &self,
        node_ids: impl IntoIterator<Item = NodeId>,
        model: &str,
    ) -> Result<Vec<crate::embeddings::Embedding>> {
        let tree = self.open_embeddings_tree_sync()?;
        let keys: Vec<Vec<u8>> = node_ids
            .into_iter()
            .map(|node_id| format!("{}:{}", node_id, model).into_bytes())
            .collect();
        let refs: Vec<&[u8]> = keys.iter().map(|k| k.as_slice()).collect();
        let mut out = Vec::with_capacity(refs.len());
        for value in tree.get_many(&refs)?.into_iter().flatten() {
            out.push(deserialize::<crate::embeddings::Embedding>(&value)?);
        }
        Ok(out)
    }

    /// Borra TODOS los embeddings de un nodo (todos los modelos). Devuelve
    /// cuántos borró.
    ///
    /// Sin esto, borrar un nodo dejaba su vector en el keyspace para siempre —
    /// y como el índice HNSW se reconstruye desde ahí, el nodo borrado
    /// **reaparecía** en la búsqueda vectorial tras el siguiente rebuild.
    ///
    /// Las claves de nodo son `{node_id}:{model}` y las de arista
    /// `e:{edge_id}:{model}`, así que el prefijo `{node_id}:` no puede
    /// alcanzar aristas (un UUID nunca empieza con "e:").
    #[cfg(feature = "embeddings")]
    pub async fn delete_node_embeddings(&self, node_id: NodeId) -> Result<usize> {
        let prefix = format!("{}:", node_id);
        let tree = self.open_embeddings_tree_sync()?;

        let mut keys: Vec<Vec<u8>> = Vec::new();
        for item in tree.scan_prefix(prefix.as_bytes()) {
            let (key_bytes, _) = item?;
            keys.push(key_bytes.to_vec());
        }

        for key in &keys {
            tree.remove(key)?;
        }
        Ok(keys.len())
    }

    #[cfg(feature = "embeddings")]
    pub async fn save_edge_embedding(&self, embedding: &crate::embeddings::EdgeEmbedding) -> Result<()> {
        // Prefijo "e:" distingue aristas de nodos en el mismo keyspace
        let key = format!("e:{}:{}", embedding.edge_id, embedding.model);
        let value = serialize(embedding)?;

        let tree = self.open_embeddings_tree_sync()?;
        tree.insert(key.as_bytes(), &value)?;
        Ok(())
    }

    #[cfg(feature = "embeddings")]
    pub async fn load_edge_embedding(&self, edge_id: EdgeId, model: &str) -> Result<crate::embeddings::EdgeEmbedding> {
        let key = format!("e:{}:{}", edge_id, model);

        let tree = self.open_embeddings_tree_sync()?;
        let value = tree.get(key.as_bytes())?
            .ok_or_else(|| NopalError::custom(format!("Embedding not found for edge {} model {}", edge_id, model)))?;
        let embedding: crate::embeddings::EdgeEmbedding = deserialize(&value)?;
        Ok(embedding)
    }

    // ───────────────────────────────────────────────────────────
    // E-8: PathReferenceEmbedding — árbol "path_ref_embeddings"
    // ───────────────────────────────────────────────────────────

    #[cfg(feature = "embeddings")]
    fn open_path_ref_tree_sync(&self) -> Result<Arc<dyn kv::KvKeyspace>> {
        Ok(Arc::clone(&self.path_ref_embeddings_ks))
    }

    /// Persiste una referencia de path embedding (E-8).
    #[cfg(feature = "embeddings")]
    pub async fn save_path_reference_embedding(
        &self,
        emb: &crate::embeddings::PathReferenceEmbedding,
    ) -> Result<()> {
        emb.validate()?;
        let key = crate::embeddings::PathReferenceEmbedding::storage_key(
            &emb.name, &emb.node_model, &emb.edge_model,
        );
        let value = serialize(emb)?;

        let tree = self.open_path_ref_tree_sync()?;
        tree.insert(key.as_bytes(), &value)?;
        Ok(())
    }

    /// Carga (sync) una referencia de path embedding por (name, node_model, edge_model).
    #[cfg(feature = "embeddings")]
    pub fn load_path_reference_embedding_sync(
        &self,
        name: &str,
        node_model: &str,
        edge_model: &str,
    ) -> Result<crate::embeddings::PathReferenceEmbedding> {
        let key = crate::embeddings::PathReferenceEmbedding::storage_key(name, node_model, edge_model);
        let tree = self.open_path_ref_tree_sync()?;
        match tree.get(key.as_bytes())? {
            Some(bytes) => {
                let emb: crate::embeddings::PathReferenceEmbedding = deserialize(&bytes)?;
                Ok(emb)
            }
            None => Err(NopalError::QueryExecutionError(format!(
                "PathReferenceEmbedding '{}' (node_model={}, edge_model={}) not found",
                name, node_model, edge_model
            ))),
        }
    }

    /// Comprueba (sync) si existe una referencia de path embedding.
    #[cfg(feature = "embeddings")]
    pub fn path_reference_embedding_exists_sync(
        &self,
        name: &str,
        node_model: &str,
        edge_model: &str,
    ) -> Result<bool> {
        let key = crate::embeddings::PathReferenceEmbedding::storage_key(name, node_model, edge_model);
        let tree = self.open_path_ref_tree_sync()?;
        tree.contains_key(key.as_bytes())
    }

    /// Carga (sync) todas las PathReferenceEmbedding para el par (node_model, edge_model).
    /// Itera el árbol completo y filtra por la clave "name\x00node_model\x00edge_model".
    /// Retorna lista vacía si no hay referencias para ese par de modelos.
    #[cfg(feature = "embeddings")]
    pub fn load_all_path_references_for_models_sync(
        &self,
        node_model: &str,
        edge_model: &str,
    ) -> Result<Vec<crate::embeddings::PathReferenceEmbedding>> {
        let tree = self.open_path_ref_tree_sync()?;
        let mut results = Vec::new();
        for item in tree.iter() {
            let (key_bytes, val_bytes) = item?;
            let key = std::str::from_utf8(&key_bytes)
                .map_err(|e| NopalError::custom(e.to_string()))?;
            // Clave: "name\x00node_model\x00edge_model"
            let parts: Vec<&str> = key.splitn(3, '\x00').collect();
            if parts.len() == 3 && parts[1] == node_model && parts[2] == edge_model {
                let emb: crate::embeddings::PathReferenceEmbedding = deserialize(&val_bytes)?;
                results.push(emb);
            }
        }
        Ok(results)
    }

    /// Retorna todos los embeddings de nodo que pertenecen al modelo `model`.
    /// Las claves de nodo tienen formato `{uuid}:{model}` (sin prefijo `e:`).
    #[cfg(feature = "embeddings")]
    pub async fn load_all_node_embeddings_for_model(
        &self,
        model: &str,
    ) -> Result<Vec<crate::embeddings::Embedding>> {
        let suffix = format!(":{}", model);

        let tree = self.open_embeddings_tree_sync()?;
        let mut result = Vec::new();
        for item in tree.iter() {
            let (key_bytes, val_bytes) = item?;
            let key = std::str::from_utf8(&key_bytes)
                .map_err(|e| NopalError::custom(e.to_string()))?;
            // Excluir aristas (prefijo "e:") y filtrar por modelo
            if !key.starts_with("e:") && key.ends_with(&suffix) {
                let emb: crate::embeddings::Embedding = deserialize(&val_bytes)?;
                result.push(emb);
            }
        }
        Ok(result)
    }

    /// Huella del conjunto de embeddings de nodo de `model` tal como está en
    /// storage: cuántos hay y un FNV-1a de sus claves y valores en orden de
    /// clave. Es lo que un dump del índice HNSW guarda para saber, al
    /// reabrir, si sigue describiendo estos embeddings
    /// ([`crate::embeddings::persistence`]).
    ///
    /// Recorre valores completos a propósito: `Embedding::version` no cambia
    /// al reemplazar un vector, así que una huella solo de claves no vería
    /// un vector sustituido. Un contador de generación en storage sería O(1)
    /// pero exigiría escribirlo atómicamente con cada embedding; la huella
    /// sobre los datos no depende de que ningún escritor coopere.
    #[cfg(feature = "embeddings-index")]
    pub fn node_embeddings_digest_for_model_sync(
        &self,
        model: &str,
    ) -> Result<crate::embeddings::persistence::EmbeddingsDigest> {
        use crate::embeddings::persistence::Fnv1a;
        let suffix = format!(":{}", model);
        let tree = self.open_embeddings_tree_sync()?;
        let mut hasher = Fnv1a::new();
        let mut count = 0usize;
        for item in tree.iter() {
            let (key_bytes, val_bytes) = item?;
            let key = std::str::from_utf8(&key_bytes)
                .map_err(|e| NopalError::custom(e.to_string()))?;
            if !key.starts_with("e:") && key.ends_with(&suffix) {
                hasher.write(&key_bytes);
                hasher.write(&val_bytes);
                count += 1;
            }
        }
        Ok(crate::embeddings::persistence::EmbeddingsDigest { count, hash: hasher.finish() })
    }

    // ═════════════════════════════════════════════════════════
    // ✅ MÉTODOS MVCC
    // ═════════════════════════════════════════════════════════

    /// Inserta una versión de nodo (MVCC) en UN `apply_multi`: versión,
    /// puntero current (si es la vigente), lista de versiones y entrada del
    /// índice por timestamp; la cota del reloj va aparte con CAS-max.
    ///
    /// Camino legado y de bajo nivel: el commit transaccional usa
    /// [`Self::commit_node_version_atomic`], que además escribe el registro
    /// del nodo. Hasta 0.6.0 esto eran cinco commits del motor no atómicos:
    /// un crash a medias dejaba una versión sin puntero current o sin su
    /// entrada en el índice (#143).
    pub async fn insert_node_version(&self, versioned: &VersionedNode) -> Result<()> {
        let mut history_batch = kv::WriteBatch::default();
        let mut indexes_batch = kv::WriteBatch::default();

        history_batch.insert(
            keys::v2::history_version_key(versioned.id, versioned.version),
            serialize(versioned)?,
        );
        if versioned.valid_to.is_none() {
            history_batch.insert(
                keys::v2::history_current_key(versioned.id),
                versioned.version.to_le_bytes().as_ref(),
            );
        }
        let versions_key = keys::v2::history_versions_key(versioned.id);
        let mut versions: Vec<u64> = match self.history_ks.get(&versions_key)? {
            Some(v) => deserialize(&v)?,
            None => Vec::new(),
        };
        if !versions.contains(&versioned.version) {
            versions.push(versioned.version);
            versions.sort_unstable();
            versions.reverse(); // Más reciente primero
        }
        history_batch.insert(versions_key, serialize(&versions)?);
        indexes_batch.insert(
            keys::v2::ts_index_key(versioned.timestamp, versioned.id, versioned.version),
            EMPTY_VALUE,
        );

        self.engine.apply_multi(vec![
            (HISTORY_TREE.to_string(), history_batch),
            (INDEXES_TREE.to_string(), indexes_batch),
        ])?;
        self.bump_clock(META_NEXT_TIMESTAMP, versioned.timestamp.saturating_add(1))?;

        log::debug!("Inserted node version: {} v{}", versioned.id, versioned.version);
        Ok(())
    }

    /// Aplica ATÓMICAMENTE el write-set de versión de un nodo commiteado:
    ///   - la versión anterior invalidada (si es update) — `history`
    ///   - la versión nueva + puntero current + lista de versiones — `history`
    ///   - la entrada del índice ts — `indexes`
    ///   - el registro base del nodo — `entities`
    ///
    /// Antes esto eran 5+ escrituras independientes: un crash a la mitad dejaba
    /// al nodo sin versión current o con la cadena rota. En v1 todo cabía en un
    /// `WriteBatch` del tree default; con el layout v2 el write-set CRUZA tres
    /// keyspaces, así que la atomicidad la da `apply_multi` (contrato F5.1):
    /// o se aplica todo o no se aplica nada (el WAL redo cubre el caso "nada").
    ///
    /// PRECONDICIÓN: el caller serializa los commits (commit lock); las listas
    /// se leen-modifican-escriben aquí sin coordinación adicional.
    pub async fn commit_node_version_atomic(
        &self,
        node: &Node,
        invalidated_prev: Option<&VersionedNode>,
        new_version: &VersionedNode,
    ) -> Result<()> {
        // Primitiva pública: no confía en que el llamador haya planeado la
        // versión, así que la lista `l|` se lee siempre y no toca marcas.
        let write = NodeVersionWrite {
            prev: invalidated_prev.cloned(),
            new: new_version.clone(),
            materialized: false,
            fresh_chain: false,
            drop_birth: false,
        };
        self.commit_node_write(node, &write)
    }

    /// [`Self::commit_node_version_atomic`] con el write-set que devolvió
    /// [`Self::plan_node_version`] (incluida, si toca, la v1 implícita de
    /// una marca y el borrado de la marca de nacimiento). Es el camino de
    /// toda escritura de nodo: `add_node` directo, commit, redo del WAL.
    pub(crate) fn commit_node_write(&self, node: &Node, write: &NodeVersionWrite) -> Result<()> {
        let mut batches = NodeWriteBatches::default();
        self.stage_node_version(node, write, &mut batches)?;
        self.engine.apply_multi(batches.into_multi())?;

        // Cota del reloj: fuera del batch, con CAS-max (los escritores directos
        // concurrentes también la avanzan; un put plano podría retrocederla).
        // Si crasheamos antes de esto, el open la deriva del máximo del WAL.
        self.bump_clock(META_NEXT_TIMESTAMP, write.new.timestamp.saturating_add(1))?;

        log::debug!("Committed node {} v{} atomically", node.id, write.new.version);
        Ok(())
    }

    /// Añade a los lotes el write-set de versión de UN nodo (ver
    /// [`Self::commit_node_version_atomic`]): versión anterior invalidada,
    /// versión nueva, puntero current, lista de versiones, entrada del
    /// índice ts, registro base y entrada del índice de etiquetas.
    ///
    /// La lista `l|` se lee aquí (RMW bajo el single-writer apply): un lote
    /// con dos versiones del MISMO nodo leería la lista vieja dos veces, así
    /// que los llamadores por lotes deduplican antes (último gana).
    fn stage_node_version(
        &self,
        node: &Node,
        write: &NodeVersionWrite,
        batches: &mut NodeWriteBatches,
    ) -> Result<()> {
        self.stage_node_history(write, batches)?;

        // 6. Registro base del nodo (keyspace `entities`)
        batches.entities.insert(keys::v2::node_key_v2(node.id), serialize(node)?);

        // 7. Entrada del índice de etiquetas (#207), en el mismo lote
        batches.labels.insert(label_index_entry_key(&node.label, node.id), EMPTY_VALUE);
        Ok(())
    }

    /// Pasos 1–5 de [`Self::stage_node_version`]: solo la historia y su
    /// índice ts, sin tocar el registro (la adopción versiona registros que
    /// ya están escritos).
    fn stage_node_history(&self, write: &NodeVersionWrite, batches: &mut NodeWriteBatches) -> Result<()> {
        let new_version = &write.new;
        let id = new_version.id;

        // 1. Versión anterior invalidada (update), o la v1 implícita de una
        //    marca materializada ahora (con su entrada del índice ts).
        if let Some(prev) = &write.prev {
            batches.history.insert(keys::v2::history_version_key(id, prev.version), serialize(prev)?);
            if write.materialized {
                batches
                    .indexes
                    .insert(keys::v2::ts_index_key(prev.timestamp, id, prev.version), EMPTY_VALUE);
            }
        }
        if write.drop_birth {
            batches.history.remove(keys::v2::history_node_birth_key(id));
        }

        // 2. Versión nueva
        batches
            .history
            .insert(keys::v2::history_version_key(id, new_version.version), serialize(new_version)?);

        // 3. Puntero current
        batches
            .history
            .insert(keys::v2::history_current_key(id), new_version.version.to_le_bytes().as_ref());

        // 4. Lista de versiones (RMW bajo commit lock). Con `fresh_chain`
        // (el plan no encontró puntero `c|`: el nodo no tiene cadena; el GC
        // borra `c|` y `l|` juntos) la lista no existe y no se lee.
        let versions_key = keys::v2::history_versions_key(id);
        let mut versions: Vec<u64> = match write.fresh_chain {
            true => Vec::new(),
            false => match self.history_ks.get(&versions_key)? {
                Some(v) => deserialize(&v)?,
                None => Vec::new(),
            },
        };
        let materialized = write.materialized.then(|| write.prev.as_ref().map(|p| p.version)).flatten();
        for v in materialized.into_iter().chain([new_version.version]) {
            if !versions.contains(&v) {
                versions.push(v);
            }
        }
        versions.sort_unstable();
        versions.reverse();
        batches.history.insert(versions_key, serialize(&versions)?);

        // 5. Índice por timestamp — des-blobeado: un put con valor vacío
        // (adiós al RMW del Vec<NodeId> bajo commit lock).
        batches.indexes.insert(
            keys::v2::ts_index_key(new_version.timestamp, id, new_version.version),
            EMPTY_VALUE,
        );
        Ok(())
    }

    /// Marca del nodo (ver [`Stamp`]): el nacimiento gana sobre el suelo.
    pub(crate) fn node_stamp(&self, id: NodeId) -> Result<Option<Stamp>> {
        let birth = keys::v2::history_node_birth_key(id);
        let floor = keys::v2::history_node_floor_key(id);
        let got = self.history_ks.get_many(&[&birth[..], &floor[..]])?;
        Ok(match (&got[0], &got[1]) {
            (Some(b), _) => Some(Stamp::Birth(Self::decode_meta_u64(b))),
            (None, Some(f)) => Some(Stamp::Floor(Self::decode_meta_u64(f))),
            (None, None) => None,
        })
    }

    /// Marca de la arista; ver [`Self::node_stamp`].
    pub(crate) fn edge_stamp(&self, id: EdgeId) -> Result<Option<Stamp>> {
        let birth = keys::v2::history_edge_birth_key(id);
        let floor = keys::v2::history_edge_floor_key(id);
        let got = self.history_ks.get_many(&[&birth[..], &floor[..]])?;
        Ok(match (&got[0], &got[1]) {
            (Some(b), _) => Some(Stamp::Birth(Self::decode_meta_u64(b))),
            (None, Some(f)) => Some(Stamp::Floor(Self::decode_meta_u64(f))),
            (None, None) => None,
        })
    }

    /// La versión implícita de un nodo sin cadena con marca: su registro,
    /// válido desde la marca (ver [`Stamp`]).
    fn implicit_node_version(node: Node, stamp: Stamp) -> VersionedNode {
        VersionedNode::new(node, stamp.ts())
    }

    /// La versión implícita de una arista sin versiones con marca.
    fn implicit_edge_version(edge: Edge, stamp: Stamp) -> VersionedEdge {
        VersionedEdge::new(edge, stamp.ts())
    }

    /// Si `id` no tiene cadena pero sí marca y registro: su versión
    /// implícita. Lo que leen `history`, la exportación y las lecturas en un
    /// timestamp, y lo que los escritores materializan.
    fn implicit_node(&self, id: NodeId) -> Result<Option<(Stamp, VersionedNode)>> {
        let Some(stamp) = self.node_stamp(id)? else {
            return Ok(None);
        };
        let Some(raw) = self.entities_ks.get(&keys::v2::node_key_v2(id))? else {
            return Ok(None);
        };
        Ok(Some((stamp, Self::implicit_node_version(deserialize(&raw)?, stamp))))
    }

    /// Versión implícita de una arista sin versiones (ver [`Self::implicit_node`]).
    fn implicit_edge(&self, id: EdgeId) -> Result<Option<(Stamp, VersionedEdge)>> {
        let Some(stamp) = self.edge_stamp(id)? else {
            return Ok(None);
        };
        let Some(raw) = self.edges_ks.get(id.to_string().as_bytes())? else {
            return Ok(None);
        };
        Ok(Some((stamp, Self::implicit_edge_version(deserialize(&raw)?, stamp))))
    }

    /// Qué versión deja una escritura de `node` en `timestamp`, leyendo su
    /// cadena: la primera (sin cadena), la siguiente cerrando la vigente
    /// (update) o la siguiente sin re-fechar el cierre (recrear un nodo
    /// borrado). Sin cadena pero con marca y registro, MATERIALIZA la v1
    /// implícita (`valid_from` = marca, `valid_to` = `timestamp`) y escribe
    /// la v2 (ver [`Stamp`]). [`NodeVersionPlan::Superseded`] si la cadena —
    /// o la marca — ya tiene una versión con timestamp `>= timestamp`: es la
    /// guarda de idempotencia del redo del WAL.
    ///
    /// Un puntero `c|` cuya versión ya no está (estado que el GC actual no
    /// deja: borra `c|` con la última versión) continúa la numeración igual,
    /// por defensa: la cadena no reutiliza un número de versión que aún
    /// pudiera estar referenciado.
    pub(crate) fn plan_node_version(&self, node: &Node, timestamp: u64) -> Result<NodeVersionPlan> {
        let id = node.id;
        let Some(raw) = self.history_ks.get(&keys::v2::history_current_key(id))? else {
            // El registro primero: sin él no hay versión implícita que
            // materializar, y un nodo nuevo (el caso de siempre) no paga la
            // lectura de las marcas. Una marca de nacimiento huérfana (sin
            // registro: solo la deja una primitiva de bajo nivel) queda
            // inerte bajo la cadena que nace aquí.
            let record = self.entities_ks.get(&keys::v2::node_key_v2(id))?;
            let stamp = match &record {
                Some(_) => self.node_stamp(id)?,
                None => None,
            };
            let drop_birth = matches!(stamp, Some(Stamp::Birth(_)));
            if let Some(stamp) = stamp
                && let Some(record) = record
            {
                if stamp.ts() >= timestamp {
                    return Ok(NodeVersionPlan::Superseded);
                }
                let mut v1 = Self::implicit_node_version(deserialize(&record)?, stamp);
                v1.invalidate(timestamp);
                let new = VersionedNode::new_version(&v1, node.clone(), timestamp);
                return Ok(NodeVersionPlan::Write(NodeVersionWrite {
                    prev: Some(v1),
                    new,
                    materialized: true,
                    fresh_chain: true,
                    drop_birth,
                }));
            }
            return Ok(NodeVersionPlan::Write(NodeVersionWrite {
                prev: None,
                new: VersionedNode::new(node.clone(), timestamp),
                materialized: false,
                fresh_chain: true,
                drop_birth,
            }));
        };
        let current_num = u64::from_le_bytes(
            raw.as_slice()
                .try_into()
                .map_err(|_| NopalError::Custom("Invalid version format".into()))?,
        );
        let Some(value) = self.history_ks.get(&keys::v2::history_version_key(id, current_num))? else {
            return Ok(NodeVersionPlan::Write(NodeVersionWrite {
                prev: None,
                new: VersionedNode {
                    id,
                    version: current_num + 1,
                    timestamp,
                    node_data: node.clone(),
                    prev_version: Some(current_num),
                    valid_from: timestamp,
                    valid_to: None,
                },
                materialized: false,
                fresh_chain: false,
                drop_birth: false,
            }));
        };
        let current: VersionedNode = deserialize(&value)?;
        if current.timestamp >= timestamp {
            return Ok(NodeVersionPlan::Superseded);
        }
        let new = VersionedNode::new_version(&current, node.clone(), timestamp);
        // Última versión ya cerrada = el nodo fue borrado y se recrea con el
        // mismo id: la cadena continúa (v+1) sin re-fechar el cierre.
        let prev = current.valid_to.is_none().then(|| {
            let mut closed = current;
            closed.invalidate(timestamp);
            closed
        });
        Ok(NodeVersionPlan::Write(NodeVersionWrite {
            prev,
            new,
            materialized: false,
            fresh_chain: false,
            drop_birth: false,
        }))
    }

    /// `true` si `id` es un nodo NUEVO de verdad para el bulk: sin cadena y
    /// sin marca (el llamador ya sabe que no tiene registro). Una sola
    /// consulta `get_many` sobre `history` (`c|`, `b|`, `f|`).
    pub(crate) fn node_is_unborn(&self, id: NodeId) -> Result<bool> {
        let c = keys::v2::history_current_key(id);
        let b = keys::v2::history_node_birth_key(id);
        let f = keys::v2::history_node_floor_key(id);
        Ok(self.history_ks.get_many(&[&c[..], &b[..], &f[..]])?.iter().all(Option::is_none))
    }

    /// Alta/sobrescritura de un LOTE de nodos, todos con el mismo
    /// `timestamp` (uno por lote del `BulkLoader`), en UN `apply_multi` junto
    /// con la cota del reloj. Los ids deben venir deduplicados (ver
    /// [`Self::stage_node_version`]).
    ///
    /// Los nodos con `newborn[i] == true` (sin registro, cadena ni marca:
    /// lo decide el llamador con [`Self::node_is_unborn`]) se escriben con
    /// su marca de NACIMIENTO y sin copia en una v1 (ver [`Stamp`]); el resto
    /// pasa por el plan versionado normal. Los superados no se escriben; el
    /// resultado dice, por posición, cuáles se escribieron.
    ///
    /// La primitiva pública [`Self::insert_nodes_batch`] sigue sin historia:
    /// es la capa de bajo nivel, como [`Self::insert_node`].
    pub(crate) async fn insert_nodes_batch_versioned(
        &self,
        nodes: &[&Node],
        newborn: &[bool],
        timestamp: u64,
    ) -> Result<Vec<bool>> {
        let mut batches = NodeWriteBatches::default();
        let mut written = Vec::with_capacity(nodes.len());
        let stamp = timestamp.to_be_bytes();
        for (node, &born) in nodes.iter().zip(newborn) {
            if born {
                batches.entities.insert(keys::v2::node_key_v2(node.id), serialize(node)?);
                batches.labels.insert(label_index_entry_key(&node.label, node.id), EMPTY_VALUE);
                batches.history.insert(keys::v2::history_node_birth_key(node.id), stamp.as_ref());
                written.push(true);
                continue;
            }
            match self.plan_node_version(node, timestamp)? {
                NodeVersionPlan::Superseded => written.push(false),
                NodeVersionPlan::Write(write) => {
                    self.stage_node_version(node, &write, &mut batches)?;
                    written.push(true);
                }
            }
        }
        let mut multi = batches.into_multi();
        let mut catalog_batch = kv::WriteBatch::default();
        self.stage_clock_bump(timestamp, &mut catalog_batch)?;
        multi.push((CATALOG_TREE.to_string(), catalog_batch));
        self.engine.apply_multi(multi)?;
        log::debug!("Batch inserted {} nodes at ts {}", nodes.len(), timestamp);
        Ok(written)
    }

    /// Cota del reloj (nunca retrocede) dentro de un lote ajeno: mismo
    /// cálculo que `bump_clock`, sin su transacción propia. Solo bajo el
    /// single-writer apply (lee y escribe sin RMW).
    fn stage_clock_bump(&self, timestamp: u64, catalog_batch: &mut kv::WriteBatch) -> Result<()> {
        let clock_key = keys::v2::catalog_meta_key(META_NEXT_TIMESTAMP);
        let current_clock = self.catalog_ks.get(&clock_key)?.map(|v| Self::decode_meta_u64(&v)).unwrap_or(0);
        catalog_batch.insert(
            clock_key,
            current_clock.max(timestamp.saturating_add(1)).to_be_bytes().to_vec(),
        );
        Ok(())
    }

    /// Suelo de historia de un nodo (0.10.1): antes de ese timestamp lógico
    /// su historia no se conoce. Solo lo tienen los nodos de una base
    /// anterior que la adopción tuvo que marcar (escritos sin versión),
    /// versionar (cadena desincronizada) o cerrar; `None` = su historia es
    /// completa (salvo GC). Persiste aunque luego tengan cadena.
    pub fn node_history_floor(&self, id: NodeId) -> Result<Option<u64>> {
        Ok(self
            .history_ks
            .get(&keys::v2::history_node_floor_key(id))?
            .map(|v| Self::decode_meta_u64(&v)))
    }

    /// `true` si la versión vigente del nodo (o su marca, sin cadena) es de
    /// `timestamp` o posterior: una escritura con ese timestamp (un borrado
    /// del redo) ya quedó superada. Sin cadena ni marca, `false`.
    pub(crate) fn node_written_since(&self, id: NodeId, timestamp: u64) -> Result<bool> {
        let Some(raw) = self.history_ks.get(&keys::v2::history_current_key(id))? else {
            return Ok(self.node_stamp(id)?.is_some_and(|s| s.ts() >= timestamp));
        };
        let Ok(bytes) = <[u8; 8]>::try_from(raw.as_slice()) else {
            return Ok(false);
        };
        let version = u64::from_le_bytes(bytes);
        let Some(value) = self.history_ks.get(&keys::v2::history_version_key(id, version))? else {
            return Ok(false);
        };
        Ok(deserialize::<VersionedNode>(&value)?.timestamp >= timestamp)
    }

    /// Como [`Self::node_written_since`], para la versión vigente de una
    /// arista.
    pub(crate) fn edge_written_since(&self, id: EdgeId, timestamp: u64) -> Result<bool> {
        let Some(raw) = self.versioned_edges_current_ks.get(id.to_string().as_bytes())? else {
            if self.highest_edge_version(id)?.is_some() {
                return Ok(false);
            }
            return Ok(self.edge_stamp(id)?.is_some_and(|s| s.ts() >= timestamp));
        };
        Ok(deserialize::<VersionedEdge>(&raw)?.timestamp >= timestamp)
    }

    /// Suelo de historia de una arista; ver [`Self::node_history_floor`].
    pub fn edge_history_floor(&self, id: EdgeId) -> Result<Option<u64>> {
        Ok(self
            .history_ks
            .get(&keys::v2::history_edge_floor_key(id))?
            .map(|v| Self::decode_meta_u64(&v)))
    }

    /// Las primitivas públicas sin historia (`insert_node`,
    /// `insert_nodes_batch`, `insert_edge`, …) que pisan un registro con
    /// marca y SIN cadena convertirían en silencio su v1 implícita en los
    /// datos nuevos desde la marca. Para que eso no pase, retiran la marca
    /// en el mismo lote (el nodo queda "sin historia": `HistoryUnavailable`,
    /// que es la verdad). Con cadena, la marca de nacimiento ya no existe y
    /// el suelo se conserva: sigue acotando las lecturas bajo F.
    fn stage_unstamp_node(&self, id: NodeId, history: &mut kv::WriteBatch) -> Result<()> {
        if self.history_ks.contains_key(&keys::v2::history_current_key(id))? {
            return Ok(());
        }
        history.remove(keys::v2::history_node_birth_key(id));
        history.remove(keys::v2::history_node_floor_key(id));
        Ok(())
    }

    /// Ver [`Self::stage_unstamp_node`], para aristas (con versiones, nada).
    fn stage_unstamp_edge(&self, id: EdgeId, history: &mut kv::WriteBatch) -> Result<()> {
        if self.versioned_edges_ks.contains_key(keys::edge_version_key(id, 1).as_bytes())? {
            return Ok(());
        }
        history.remove(keys::v2::history_edge_birth_key(id));
        history.remove(keys::v2::history_edge_floor_key(id));
        Ok(())
    }

    /// Obtiene la versión actual de un nodo
    pub async fn get_current_version(&self, id: NodeId) -> Result<u64> {
        let current_key = keys::v2::history_current_key(id);

        let value = self.history_ks.get(&current_key)?
            .ok_or_else(|| NopalError::NodeNotFound(id.to_string()))?;

        let version = u64::from_le_bytes(
            value.as_slice().try_into()
                .map_err(|_| NopalError::Custom("Invalid version format".into()))?
        );

        Ok(version)
    }

    /// Obtiene una versión específica de un nodo
    pub async fn get_node_version(&self, id: NodeId, version: u64) -> Result<VersionedNode> {
        let version_key = keys::v2::history_version_key(id, version);

        let value = self.history_ks.get(&version_key)?
            .ok_or_else(|| NopalError::NodeNotFound(
                format!("{}:v{}", id, version)
            ))?;

        let versioned: VersionedNode = deserialize(&value)?;

        Ok(versioned)
    }

    /// Obtiene nodo en un timestamp específico (MVCC as_of)
    ///
    /// Errores: `NodeNotFound` si el nodo no tiene cadena de versiones;
    /// `Custom` si la tiene pero ninguna versión es válida en `timestamp`.
    /// `Graph::get_node_at` distingue esos casos con [`Self::node_version_at`].
    pub async fn get_node_at_timestamp(&self, id: NodeId, timestamp: u64) -> Result<VersionedNode> {
        match self.node_version_at(id, timestamp).await? {
            NodeVersionAt::Found(versioned) => Ok(versioned),
            NodeVersionAt::NoHistory => Err(NopalError::NodeNotFound(id.to_string())),
            NodeVersionAt::NotValidAt | NodeVersionAt::NotBorn => Err(NopalError::Custom(format!(
                "No version of node {} valid at timestamp {}",
                id, timestamp
            ))),
            NodeVersionAt::Unknown(why) => Err(NopalError::HistoryUnavailable(why)),
        }
    }

    /// Busca la versión de `id` válida en `timestamp` sin convertir los
    /// "no está" en errores: el llamador decide qué significa cada caso.
    /// Aplica la tabla de precedencia de [`Stamp`] (versión implícita de un
    /// nodo sin cadena con marca, suelo), así que todos los lectores en un
    /// timestamp la heredan.
    pub(crate) async fn node_version_at(&self, id: NodeId, timestamp: u64) -> Result<NodeVersionAt> {
        let versions_key = keys::v2::history_versions_key(id);

        let versions: Vec<u64> = match self.history_ks.get(&versions_key)? {
            Some(v) => deserialize(&v)?,
            None => Vec::new(),
        };
        if versions.is_empty() {
            // Sin cadena: la marca decide.
            let Some(stamp) = self.node_stamp(id)? else {
                return Ok(NodeVersionAt::NoHistory);
            };
            if timestamp < stamp.ts() {
                return Ok(match stamp {
                    Stamp::Birth(_) => NodeVersionAt::NotBorn,
                    Stamp::Floor(f) => NodeVersionAt::Unknown(format!(
                        "node {id} at timestamp {timestamp}: its history starts at {f} \
                         (written without a version before 0.10.1, adopted when the database was opened)"
                    )),
                });
            }
            return Ok(match self.entities_ks.get(&keys::v2::node_key_v2(id))? {
                Some(raw) => NodeVersionAt::Found(Self::implicit_node_version(deserialize(&raw)?, stamp)),
                None => NodeVersionAt::Unknown(format!(
                    "node {id} at timestamp {timestamp}: its record was removed without a version \
                     (low-level Storage primitive), so its state then is unknown"
                )),
            });
        }

        // Con cadena, el suelo sigue acotando por debajo.
        if let Some(floor) = self.node_history_floor(id)?
            && timestamp < floor
        {
            return Ok(NodeVersionAt::Unknown(format!(
                "node {id} at timestamp {timestamp}: its history starts at {floor} \
                 (written without a version before 0.10.1, adopted when the database was opened)"
            )));
        }

        // Buscar versión válida en timestamp (más reciente primero)
        for &version in &versions {
            let versioned = self.get_node_version(id, version).await?;
            if versioned.is_valid_at(timestamp) {
                return Ok(NodeVersionAt::Found(versioned));
            }
        }
        Ok(NodeVersionAt::NotValidAt)
    }

    /// Obtiene historial completo de un nodo (más reciente primero). Un nodo
    /// sin cadena con marca devuelve su versión implícita (ver [`Stamp`]).
    pub async fn get_node_history(&self, id: NodeId) -> Result<Vec<VersionedNode>> {
        let versions_key = keys::v2::history_versions_key(id);

        let versions: Vec<u64> = match self.history_ks.get(&versions_key)? {
            Some(v) => deserialize(&v)?,
            None => Vec::new(),
        };
        if versions.is_empty() {
            return Ok(self.implicit_node(id)?.map(|(_, v)| v).into_iter().collect());
        }

        let mut history = Vec::new();

        for &version in &versions {
            let versioned = self.get_node_version(id, version).await?;
            history.push(versioned);
        }

        Ok(history)
    }

    /// Invalida la versión actual de un nodo
    pub async fn invalidate_current_version(&self, id: NodeId, timestamp: u64) -> Result<()> {
        let current_version = self.get_current_version(id).await?;
        let mut versioned = self.get_node_version(id, current_version).await?;

        versioned.invalidate(timestamp);

        // Guardar versión invalidada
        let version_key = keys::v2::history_version_key(id, current_version);
        let version_value = serialize(&versioned)?;

        self.history_ks.insert(&version_key, &version_value)?;

        Ok(())
    }

    // ═══════════════════════════════════════════════════════════════════════
    // GARBAGE COLLECTION - Clean up old MVCC versions
    // ═══════════════════════════════════════════════════════════════════════

    /// Elimina versiones antiguas de nodos según la configuración de GC.
    ///
    /// # Arguments
    /// * `config` - Configuración del garbage collector
    ///
    /// # Returns
    /// Estadísticas de la operación de GC
    ///
    /// Con borrados reales avanza el horizonte persistido
    /// (`META_GC_HORIZON`) al mayor `valid_to` borrado.
    ///
    /// # Example
    /// ```ignore
    /// // Eliminar versiones cerradas hace más de 7 días
    /// let config = GCConfig::older_than_days(7);
    /// let stats = storage.gc_old_versions(&config).await?;
    /// println!("Deleted {} versions", stats.versions_deleted);
    /// ```
    pub async fn gc_old_versions(&self, config: &crate::mvcc::GCConfig) -> Result<crate::mvcc::GCStats> {
        use crate::mvcc::GCStats;

        let start = std::time::Instant::now();
        let mut stats = GCStats::default();

        // 0. Corte lógico efectivo: `cutoff_timestamp` y, si la config pide
        // antigüedad de pared, su traducción con las marcas de reloj. Se
        // resuelve AQUÍ y no solo en `Graph::gc` para que quien llame al
        // storage directamente tampoco compare milisegundos Unix con
        // timestamps lógicos (el bug de ≤ 0.9.4).
        let cutoff = self.resolve_gc_cutoff(config)?;
        let mut horizon_noted = 0u64;

        // 1. Encontrar todos los nodos con versiones: el namespace `l|` del
        // keyspace `history` ES esa lista (una clave `l|{uuid16}` por nodo
        // con historia). En v1 esto era filtrar sufijos `:versions` de la
        // sopa del tree default.
        let mut node_ids_with_versions: Vec<NodeId> = Vec::new();

        for item in self.history_ks.scan_prefix(&[keys::v2::HISTORY_VERSIONS_TAG]) {
            let (key, _) = item?;
            node_ids_with_versions.push(parse_history_versions_key_strict(&key)?);
        }


        log::debug!("GC: Found {} nodes with versions", node_ids_with_versions.len());

        // 2. Aplicar límite de nodos por ciclo
        let nodes_to_process = if config.max_nodes_per_cycle > 0 {
            node_ids_with_versions.into_iter()
                .take(config.max_nodes_per_cycle)
                .collect::<Vec<_>>()
        } else {
            node_ids_with_versions
        };

        // 3. Para cada nodo, identificar y eliminar versiones elegibles
        for node_id in nodes_to_process {
            stats.nodes_scanned += 1;

            let history = self.get_node_history(node_id).await?;

            if history.len() <= config.min_versions_to_keep {
                // No hay suficientes versiones para eliminar
                continue;
            }

            // Identificar versiones a eliminar (mantener las más recientes)
            let versions_to_keep = config.min_versions_to_keep;
            let mut versions_to_delete: Vec<u64> = Vec::new();
            let mut max_valid_to = 0u64;

            for (idx, versioned) in history.iter().enumerate() {
                // Siempre mantener las N versiones más recientes
                if idx < versions_to_keep {
                    continue;
                }

                // Verificar si es elegible para GC
                if versioned.is_gc_eligible(cutoff) {
                    versions_to_delete.push(versioned.version);
                    max_valid_to = max_valid_to.max(versioned.valid_to.unwrap_or(0));
                }
            }

            if versions_to_delete.is_empty() {
                continue;
            }

            log::debug!(
                "GC: Node {} - deleting {} versions: {:?}",
                node_id, versions_to_delete.len(), versions_to_delete
            );

            if !config.dry_run {
                // Horizonte ANTES de borrar (ver `META_GC_HORIZON`); solo se
                // escribe cuando sube.
                if max_valid_to > horizon_noted {
                    self.bump_clock(META_GC_HORIZON, max_valid_to)?;
                    horizon_noted = max_valid_to;
                }
                // Eliminar las versiones
                let (deleted, bytes_freed) =
                    self.delete_node_versions(node_id, &versions_to_delete).await?;
                stats.versions_deleted += deleted;
                stats.bytes_freed += bytes_freed;
            } else {
                stats.versions_deleted += versions_to_delete.len();
            }
        }

        stats.duration_ms = start.elapsed().as_millis() as u64;

        log::info!(
            "GC complete: scanned {} nodes, deleted {} versions in {}ms{}",
            stats.nodes_scanned,
            stats.versions_deleted,
            stats.duration_ms,
            if config.dry_run { " (DRY RUN)" } else { "" }
        );

        Ok(stats)
    }

    /// Elimina versiones específicas de un nodo.
    ///
    /// Dos fases: LECTURA (los `get` por versión para contabilizar
    /// deleted/bytes_freed — el contrato KV no devuelve el valor previo en
    /// `remove` — más el RMW de la lista `:versions`; el GC corre
    /// serializado, sin carrera) y ESCRITURA: un solo `WriteBatch` con todos
    /// los removes de versiones + el update/remove de la lista, aplicado de
    /// una vez. El borrado por versión anterior era N syscalls/N entradas de
    /// árbol y bloqueaba el write_gate más tiempo; el batch es una sola
    /// aplicación atómica — preparación honesta para medir GC entre engines
    /// (los removals masivos son la debilidad declarada de redb).
    async fn delete_node_versions(&self, node_id: NodeId, versions: &[u64]) -> Result<(usize, usize)> {
        let mut deleted = 0;
        let mut bytes_freed = 0;
        let mut batch = kv::WriteBatch::default();

        // Fase de lectura 1: versiones a borrar (solo cuentan las existentes)
        for &version in versions {
            let version_key = keys::v2::history_version_key(node_id, version);
            if let Some(value) = self.history_ks.get(&version_key)? {
                batch.remove(version_key);
                deleted += 1;
                bytes_freed += value.len();
            }
        }

        // Fase de lectura 2: lista de versiones filtrada. Si queda vacía se
        // borra la clave; si no, se reescribe (misma semántica que el borrado
        // por versión que reemplazó este batch).
        //
        // Las entradas `t|ts|nodo|versión` del índice ts NO se tocan — misma
        // semántica que el v1, que tampoco limpiaba su blob `ts:{n}` (su
        // único lector, `max_persisted_timestamp`, solo quiere el máximo).
        let versions_key = keys::v2::history_versions_key(node_id);
        if let Some(value) = self.history_ks.get(&versions_key)? {
            let mut version_list: Vec<u64> = deserialize(&value)?;

            version_list.retain(|v| !versions.contains(v));

            if version_list.is_empty() {
                batch.remove(versions_key);
                // Sin versiones, el puntero current colgaría: el siguiente
                // commit del mismo id lo seguiría y fallaría al leer la
                // versión. Solo pasa con un nodo borrado (su última versión
                // está cerrada) y `min_versions_to_keep = 0`.
                batch.remove(keys::v2::history_current_key(node_id));
            } else {
                batch.insert(versions_key, serialize(&version_list)?);
            }
        }

        // Fase de escritura: todo el write-set en una sola aplicación atómica.
        self.history_ks.apply_batch(batch)?;

        Ok((deleted, bytes_freed))
    }

    /// Get all edges (for query executor)
    pub async fn get_all_edges(&self) -> Result<Vec<Edge>> {
        let mut edges = Vec::new();

        for result in self.edges_ks.iter() {
            let (_, value) = result?;
            let edge: Edge = deserialize(&value)
                .map_err(|e| NopalError::SerializationError(format!("{}", e)))?;
            edges.push(edge);
        }

        Ok(edges)
    }
    /// Obtiene todos los nodos del storage (para export)
    ///
    /// Scan PLANO del keyspace `entities`: es homogéneo por construcción
    /// (solo registros base `n|{uuid16}`), así que el filtro estructural del
    /// v1 (`is_base_node_key` para apartar `:v{n}`/`:current`/`:versions` de
    /// la sopa del tree default) ya no existe — la separación la da el
    /// keyspace, no un predicado.
    pub async fn get_all_nodes(&self) -> Result<Vec<Node>> {
        let mut nodes = Vec::new();

        for item in self.entities_ks.iter() {
            let (_, value) = item?;
            let node: Node = deserialize(&value)?;

            nodes.push(node);
        }

        log::debug!("Retrieved {} nodes for export", nodes.len());

        Ok(nodes)
    }

    /// Número de nodos: una clave del keyspace `entities` por nodo vivo, sin
    /// deserializar ninguna. O(N) en claves pero sin `Vec<Node>`; es lo que
    /// `node_count` necesita (hasta 0.6.5 materializaba todos los nodos).
    pub async fn count_nodes(&self) -> Result<usize> {
        let mut n = 0usize;
        for item in self.entities_ks.iter() {
            item?;
            n += 1;
        }
        Ok(n)
    }

    /// `true` si no hay ni un nodo ni una arista: una base recién creada.
    /// O(1): mira el primer item de cada keyspace.
    pub async fn is_empty(&self) -> Result<bool> {
        if let Some(item) = self.entities_ks.iter().next() {
            item?;
            return Ok(false);
        }
        if let Some(item) = self.edges_ks.iter().next() {
            item?;
            return Ok(false);
        }
        Ok(true)
    }

    /// Número de aristas: una clave del keyspace `edges` por arista viva.
    pub async fn count_edges(&self) -> Result<usize> {
        let mut n = 0usize;
        for item in self.edges_ks.iter() {
            item?;
            n += 1;
        }
        Ok(n)
    }

    /// Scan nodes in key order using a cursor and bounded batch size.
    ///
    /// This enables pull-based execution without materializing all nodes in memory.
    /// Returns `(nodes, next_cursor)`.
    ///
    /// Cursor (opaco para los callers, que solo lo devuelven tal cual): el
    /// uuid en string del último nodo entregado — se traduce a su clave
    /// binaria `n|{uuid16}` y el `range_from` sobre `entities` arranca ahí
    /// (inclusivo; la propia clave del cursor se filtra). El loop corre
    /// hasta juntar `limit` MATCHES de label o agotar el keyspace;
    /// `next_cursor == None` significa scan completo, nunca corte.
    pub async fn scan_nodes_batch(
        &self,
        label: Option<&str>,
        start_after: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<Node>, Option<String>)> {
        if limit == 0 {
            return Ok((Vec::new(), start_after.map(|s| s.to_string())));
        }

        if let Some(label) = label
            && self.label_index_ready()
        {
            return self.scan_label_batch(label, start_after, limit);
        }

        let start: Vec<u8> = match start_after {
            Some(cursor) => {
                let id = uuid::Uuid::parse_str(cursor).map_err(|_| {
                    crate::error::StorageError::new(
                        crate::error::StorageErrorKind::InvalidData,
                        format!("cursor de scan_nodes_batch inválido (se espera uuid): {cursor:?}"),
                    )
                })?;
                keys::v2::node_key_v2(id).to_vec()
            }
            // `n` (ENTITY_TAG) es <= que toda clave del keyspace homogéneo.
            None => vec![keys::v2::ENTITY_TAG],
        };

        let mut nodes = Vec::with_capacity(limit);
        let mut last_seen: Option<NodeId> = None;

        for item in self.entities_ks.range_from(&start) {
            let (key, value) = item?;

            // range_from es inclusivo: saltar la clave del propio cursor.
            if start_after.is_some() && key.as_slice() == start.as_slice() {
                continue;
            }

            let node: Node = deserialize(&value)?;
            last_seen = Some(node.id);

            if let Some(expected_label) = label
                && node.label != expected_label {
                    continue;
            }

            nodes.push(node);
            if nodes.len() >= limit {
                break;
            }
        }

        let next_cursor = if nodes.len() >= limit {
            last_seen.map(|id| id.to_string())
        } else {
            None
        };

        Ok((nodes, next_cursor))
    }

    /// `scan_nodes_batch` con etiqueta sobre el índice (#207): mismo cursor
    /// (uuid del último nodo entregado) y mismo orden (por `NodeId`), sin
    /// leer los nodos de otras etiquetas.
    fn scan_label_batch(
        &self,
        label: &str,
        start_after: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<Node>, Option<String>)> {
        let mut cursor = match start_after {
            Some(c) => Some(uuid::Uuid::parse_str(c).map_err(|_| {
                crate::error::StorageError::new(
                    crate::error::StorageErrorKind::InvalidData,
                    format!("cursor de scan_nodes_batch inválido (se espera uuid): {c:?}"),
                )
            })?),
            None => None,
        };
        let mut nodes = Vec::with_capacity(limit);
        // Las entradas de más se descartan al leer: se piden más ids hasta
        // juntar `limit` nodos o agotar la etiqueta.
        loop {
            let want = limit - nodes.len();
            let ids = self.label_index_ids(label, cursor, want)?;
            let exhausted = ids.len() < want;
            if let Some(last) = ids.last() {
                cursor = Some(*last);
            }
            nodes.extend(self.nodes_with_label(&ids, label)?);
            if exhausted || nodes.len() >= limit {
                break;
            }
        }
        let next_cursor = if nodes.len() >= limit {
            nodes.last().map(|n| n.id.to_string())
        } else {
            None
        };
        Ok((nodes, next_cursor))
    }

    /// Obtiene todos los nodos versionados del storage (para MVCC export)
    ///
    /// Scan del namespace `v|` del keyspace `history`: el tag discrimina por
    /// estructura (las listas `l|` y punteros `c|` viven bajo otros tags),
    /// así que el clasificador string del v1 (`is_version_node_key` sobre la
    /// sopa `node:*`) ya no hace falta.
    pub async fn get_all_versioned_nodes(&self) -> Result<Vec<crate::mvcc::VersionedNode>> {
        let mut versioned_nodes = Vec::new();

        for item in self.history_ks.scan_prefix(&[keys::v2::HISTORY_VERSION_TAG]) {
            let (_, value) = item?;
            let versioned: crate::mvcc::VersionedNode = deserialize(&value)?;

            versioned_nodes.push(versioned);
        }

        // Más la versión implícita de cada nodo sin cadena con marca (ver
        // [`Stamp`]): un nodo cargado por el bulk tiene historia aunque no
        // tenga copia en `v|`.
        let mut stamped: HashSet<NodeId> = HashSet::new();
        for tag in [keys::v2::HISTORY_NODE_BIRTH_TAG, keys::v2::HISTORY_NODE_FLOOR_TAG] {
            for item in self.history_ks.scan_prefix(&[tag]) {
                let (key, _) = item?;
                stamped.insert(
                    keys::v2::parse_history_stamp_key(&key).ok_or_else(|| malformed_key(HISTORY_TREE, &key))?,
                );
            }
        }
        for id in stamped {
            if self.history_ks.contains_key(&keys::v2::history_versions_key(id))? {
                continue; // con cadena: sus versiones ya están arriba
            }
            if let Some((_, implicit)) = self.implicit_node(id)? {
                versioned_nodes.push(implicit);
            }
        }

        log::debug!("Retrieved {} versioned nodes for export", versioned_nodes.len());

        Ok(versioned_nodes)
    }

    // ═══════════════════════════════════════════════════════════════════════
    // BATCH OPERATIONS - High Performance Bulk Insert
    // ═══════════════════════════════════════════════════════════════════════

    /// Inserta múltiples nodos en una sola operación atómica.
    ///
    /// **IMPORTANTE**: Esta es la forma recomendada para cargas masivas.
    /// Es 100-1000x más rápido que insertar nodos uno por uno.
    pub async fn insert_nodes_batch(&self, nodes: &[Node]) -> Result<Vec<NodeId>> {
        if nodes.is_empty() {
            return Ok(Vec::new());
        }

        let mut batch = kv::WriteBatch::default();
        let mut labels = kv::WriteBatch::default();
        let mut ids = Vec::with_capacity(nodes.len());

        // Primitiva sin historia: retira las marcas de los nodos sin cadena
        // que pisa (ver `insert_node`), en el mismo lote.
        let mut history = kv::WriteBatch::default();
        for node in nodes {
            let value = serialize(node)?;
            batch.insert(keys::v2::node_key_v2(node.id), value);
            labels.insert(label_index_entry_key(&node.label, node.id), EMPTY_VALUE);
            self.stage_unstamp_node(node.id, &mut history)?;
            ids.push(node.id);
        }

        // Una sola operación de disco para todos los nodos y sus entradas
        // del índice de etiquetas (#207)
        self.engine.apply_multi(vec![
            (LABEL_IDX_TREE.to_string(), labels),
            (ENTITIES_TREE.to_string(), batch),
            (HISTORY_TREE.to_string(), history),
        ])?;

        log::debug!("Batch inserted {} nodes", ids.len());
        Ok(ids)
    }

    /// Inserta múltiples aristas CON su adyacencia v2 en UNA aplicación
    /// atómica cross-keyspace. Cierra el hueco histórico del bulk: antes las
    /// aristas entraban sin adyacencia persistida y dependían de un
    /// `flush_indices` posterior que alguien tenía que acordarse de llamar.
    ///
    /// Los tipos se internan ANTES del `apply_multi` (cada asignación es su
    /// propio batch atómico del catalog): un crash entre medias deja a lo
    /// sumo tipos internados sin aristas, que es inocuo — los ids jamás se
    /// reciclan. Debe llamarse bajo el write_gate (los bulk paths del Graph
    /// ya lo toman).
    pub async fn insert_edges_batch(&self, edges: &[Edge]) -> Result<Vec<EdgeId>> {
        if edges.is_empty() {
            return Ok(Vec::new());
        }

        let mut edges_batch = kv::WriteBatch::default();
        let mut adj_batch = kv::WriteBatch::default();
        let mut history_batch = kv::WriteBatch::default();
        let mut ids = Vec::with_capacity(edges.len());

        for edge in edges {
            let etype_id = self.intern_edge_type(&edge.edge_type)?;
            edges_batch.insert(edge.id.to_string().as_bytes(), serialize(edge)?);
            adj_batch.insert(keys::v2::adj_out_key(edge.source, etype_id, edge.target, edge.id), EMPTY_VALUE);
            adj_batch.insert(keys::v2::adj_in_key(edge.source, etype_id, edge.target, edge.id), EMPTY_VALUE);
            // Primitiva sin historia: retira la marca (ver `insert_node`).
            self.stage_unstamp_edge(edge.id, &mut history_batch)?;
            ids.push(edge.id);
        }

        self.engine.apply_multi(vec![
            (EDGES_TREE.to_string(), edges_batch),
            (ADJACENCY_TREE.to_string(), adj_batch),
            (HISTORY_TREE.to_string(), history_batch),
        ])?;

        log::debug!("Batch inserted {} edges (+ adjacency v2) atomically", ids.len());
        Ok(ids)
    }

    /// Flush all pending writes to disk
    ///
    /// Forces the underlying storage engine to persist all buffered data.
    pub async fn flush(&self) -> Result<()> {
        self.engine.flush()
    }

    /// Qué motor dejó la base que ya hay en `dir`, por sus archivos
    /// (`nopal.redb` ⇒ redb; `conf` + `db` ⇒ sled); `None` si no hay base.
    /// Es lo que `StorageEngine::Auto` consulta al abrir, expuesto para
    /// herramientas (`nopaldb engine <dir>`) y para quien quiera decidir
    /// antes de abrir.
    pub fn detect_engine(dir: impl AsRef<Path>) -> Option<StorageEngine> {
        kv::detect_engine(dir.as_ref())
    }

    /// Vacía el keyspace `adjacency` en disco. SOLO para tests: fabrica el
    /// estado "adyacencia perdida" que `Graph::open` debe reparar
    /// reconstruyéndola desde las aristas, con cualquier motor (antes el
    /// único test abría el árbol de sled en crudo, #143). No hay motivo
    /// legítimo para llamarlo en producción.
    #[doc(hidden)]
    pub async fn debug_clear_adjacency(&self) -> Result<()> {
        self.adjacency_ks.clear()?;
        self.engine.flush()
    }

    // ─── Seams crudas SOLO para tests de migración ──────────────────────────
    //
    // No son API: existen para que los tests de integración de la migración
    // de layout (tests/layout_v2_migration_test.rs) puedan FABRICAR bases v1
    // byte a byte y simular crashes/corrupción por fase — cosas imposibles
    // desde la API pública precisamente porque el runtime ya no escribe el
    // layout v1. Ocultas de la doc; pueden cambiar o desaparecer sin aviso.
    // (Mismo precedente que los easter eggs #[doc(hidden)] del Graph.)

    /// Escritura cruda en un keyspace por nombre. SOLO tests de migración.
    #[doc(hidden)]
    pub fn debug_raw_insert(&self, keyspace: &str, key: &[u8], value: &[u8]) -> Result<()> {
        self.engine.keyspace(keyspace)?.insert(key, value)
    }

    /// Borrado crudo en un keyspace por nombre. SOLO tests de migración.
    #[doc(hidden)]
    pub fn debug_raw_remove(&self, keyspace: &str, key: &[u8]) -> Result<()> {
        self.engine.keyspace(keyspace)?.remove(key)
    }

    /// Lectura cruda de un keyspace por nombre. SOLO tests de migración.
    #[doc(hidden)]
    pub fn debug_raw_get(&self, keyspace: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.engine.keyspace(keyspace)?.get(key)
    }

    /// Todas las claves de un keyspace, en orden. SOLO tests de migración.
    #[doc(hidden)]
    pub fn debug_raw_keys(&self, keyspace: &str) -> Result<Vec<Vec<u8>>> {
        self.engine
            .keyspace(keyspace)?
            .iter()
            .map(|item| item.map(|(k, _)| k))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PropertyValue;
    use crate::mvcc::VersionedNode;

    #[cfg(feature = "embeddings-index")]
    #[tokio::test]
    async fn node_labels_reads_only_the_label_of_each_record() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).await.unwrap();
        let plain = Node::new("Nota");
        let rich = Node::new("Libro")
            .with_property("titulo", PropertyValue::String("El huerto del nopal".repeat(50)))
            .with_property("paginas", PropertyValue::Int(312))
            .with_property("temas", PropertyValue::List(vec![PropertyValue::String("cactus".into())]));
        storage.insert_node(&plain).await.unwrap();
        storage.insert_node(&rich).await.unwrap();
        let missing = NodeId::new_v4();

        let labels = storage.node_labels(&[rich.id, missing, plain.id, rich.id]).unwrap();
        assert_eq!(labels, vec![Some("Libro".into()), None, Some("Nota".into()), Some("Libro".into())]);
        for id in [plain.id, rich.id] {
            assert_eq!(storage.node_labels(&[id]).unwrap()[0].as_deref(), Some(storage.get_node(id).await.unwrap().label.as_str()));
        }
        assert!(storage.node_labels(&[]).unwrap().is_empty());

        // Un registro en forma de mapa y uno con un campo añadido al final.
        let named = Node::new("Mapa").with_property("x", PropertyValue::Int(1));
        let value = rmp_serde::to_vec_named(&named).unwrap();
        storage.debug_raw_insert(ENTITIES_TREE, &keys::v2::node_key_v2(named.id), &value).unwrap();
        let longer = Node::new("Largo");
        let value = rmp_serde::to_vec(&(&longer.id, &longer.label, &longer.properties, &longer.kind, 7u8)).unwrap();
        storage.debug_raw_insert(ENTITIES_TREE, &keys::v2::node_key_v2(longer.id), &value).unwrap();
        let labels = storage.node_labels(&[named.id, longer.id]).unwrap();
        assert_eq!(labels, vec![Some("Mapa".into()), Some("Largo".into())]);
    }

    #[test]
    fn test_encode_v2_type_tags_are_disjoint() {
        // Las colisiones de tipo del v1: Int(1), Float(1.0) y String("1")
        // compartían clave. En v2 son claves distintas.
        let k_int = encode_property_index_key("age", &PropertyValue::Int(1)).unwrap();
        let k_float = encode_property_index_key("age", &PropertyValue::Float(1.0)).unwrap();
        let k_str = encode_property_index_key("age", &PropertyValue::String("1".into())).unwrap();
        assert_ne!(k_int, k_float);
        assert_ne!(k_int, k_str);
        assert_ne!(k_float, k_str);

        // Ídem Bool(true) vs String("true") y Null vs String("null")
        assert_ne!(
            encode_property_index_key("x", &PropertyValue::Bool(true)).unwrap(),
            encode_property_index_key("x", &PropertyValue::String("true".into())).unwrap()
        );
        assert_ne!(
            encode_property_index_key("x", &PropertyValue::Null).unwrap(),
            encode_property_index_key("x", &PropertyValue::String("null".into())).unwrap()
        );
    }

    #[test]
    fn test_encode_v2_no_separator_injection() {
        // v1: prop `a` + valor `b:c` colisionaba con prop `a:b` + valor `c`
        let k1 = encode_property_index_key("a", &PropertyValue::String("b:c".into())).unwrap();
        let k2 = encode_property_index_key("a:b", &PropertyValue::String("c".into())).unwrap();
        assert_ne!(k1, k2);
    }

    #[test]
    fn test_encode_v2_order_preserving() {
        let enc = |v: i64| encode_property_index_key("n", &PropertyValue::Int(v)).unwrap();
        assert!(enc(-5) < enc(-1));
        assert!(enc(-1) < enc(0));
        assert!(enc(0) < enc(3));
        assert!(enc(3) < enc(i64::MAX));
        assert!(enc(i64::MIN) < enc(-5));

        let encf = |v: f64| encode_property_index_key("x", &PropertyValue::Float(v)).unwrap();
        assert!(encf(-2.5) < encf(-0.5));
        assert!(encf(-0.5) < encf(0.5));
        assert!(encf(0.5) < encf(2.5));
        assert!(encf(f64::NEG_INFINITY) < encf(-2.5));
        assert!(encf(2.5) < encf(f64::INFINITY));
    }

    #[test]
    fn test_encode_v2_float_canonicalization() {
        let encf = |v: f64| encode_property_index_key("x", &PropertyValue::Float(v)).unwrap();
        // -0.0 y 0.0 son la MISMA clave (v1: "-0" ≠ "0")
        assert_eq!(encf(-0.0), encf(0.0));
        // Todo NaN colapsa a un NaN canónico único
        let nan_a = f64::NAN;
        let nan_b = f64::from_bits(0x7ff8_0000_0000_0001);
        assert_eq!(encf(nan_a), encf(nan_b));
    }

    #[test]
    fn test_encode_v2_non_indexable_variants() {
        assert!(encode_property_index_key("b", &PropertyValue::Bytes(vec![1])).is_none());
        assert!(encode_property_index_key("l", &PropertyValue::List(vec![])).is_none());
        assert!(encode_property_index_key("o", &PropertyValue::Object(vec![])).is_none());
    }

    #[tokio::test]
    async fn test_prop_index_migration_from_legacy() {
        // DB persistente con: nodos + claves LEGADAS v1 fabricadas + sin
        // sentinel → al abrir el Graph, la migración borra el legado,
        // reconstruye v2 desde los nodos y escribe el sentinel.
        //
        // Nota F5.4: fabricar `idx:prop:*` en el tree default sigue siendo
        // EXACTAMENTE lo que esta sub-migración limpia (una base v1 tiene el
        // legado ahí); lo que cambió es dónde vive el sentinel (catalog) y de
        // dónde se reconstruye el v2 (nodos en `entities`). La migración de
        // TODO el layout v1 (nodos/historia/meta en default) es F5.5.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mig_db");

        let node_id;
        {
            let storage = Storage::new(&path).await.unwrap();
            let node = Node::new("P")
                .with_property("name", PropertyValue::String("Ana".into()))
                .with_property("edad", PropertyValue::Int(1));
            node_id = node.id;
            storage.insert_node(&node).await.unwrap();

            // Claves v1 fabricadas, incluida la COLISIÓN clásica: Int(1) y
            // String("1") compartiendo entrada.
            let legacy = serialize(&vec![node_id]).unwrap();
            storage.default_ks.insert(b"idx:prop:edad:1", &legacy).unwrap();
            storage.default_ks.insert(b"idx:prop:name:Ana", &legacy).unwrap();
            storage.engine.flush().unwrap();
        }

        let graph = crate::Graph::open(&path).await.unwrap();

        // Sentinel v3 escrito; el viejo no existe
        assert_eq!(
            graph.storage().get_meta_u64(META_PROP_IDX_ENTRIES).await.unwrap(),
            Some(PROP_IDX_FORMAT_CURRENT)
        );
        assert_eq!(graph.storage().get_meta_u64(META_PROP_IDX_FORMAT).await.unwrap(), None);
        // Legado eliminado
        assert_eq!(
            graph.storage().default_ks.scan_prefix(keys::LEGACY_PROP_IDX_PREFIX).count(),
            0
        );
        // Lookups tipados correctos desde el v2 reconstruido
        let hits = graph
            .storage()
            .get_nodes_by_property("edad", &PropertyValue::Int(1))
            .await
            .unwrap();
        assert_eq!(hits, vec![node_id]);
        // La colisión quedó resuelta: buscar el STRING "1" ya no encuentra al Int
        let hits = graph
            .storage()
            .get_nodes_by_property("edad", &PropertyValue::String("1".into()))
            .await
            .unwrap();
        assert!(hits.is_empty());

        // Reabrir: idempotente, sin re-migración destructiva
        drop(graph);
        let graph = crate::Graph::open(&path).await.unwrap();
        let hits = graph
            .storage()
            .get_nodes_by_property("name", &PropertyValue::String("Ana".into()))
            .await
            .unwrap();
        assert_eq!(hits, vec![node_id]);
    }

    #[tokio::test]
    async fn test_prop_index_migration_is_crash_safe() {
        // Simula un crash a mitad de migración: legado ya borrado, v2 a
        // medias, SIN sentinel. El próximo open debe completar el rebuild.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crash_db");

        let node_id;
        {
            let graph = crate::Graph::open(&path).await.unwrap();
            let node = Node::new("P").with_property("k", PropertyValue::Int(7));
            node_id = graph.add_node(node).await.unwrap();
            // Fabricar el estado post-crash: borrar sentinel y vaciar el índice
            graph.storage().delete_meta(META_PROP_IDX_ENTRIES).await.unwrap();
            graph.storage().clear_property_index_v2().await.unwrap();
        }

        let graph = crate::Graph::open(&path).await.unwrap();
        assert_eq!(
            graph.storage().get_meta_u64(META_PROP_IDX_ENTRIES).await.unwrap(),
            Some(PROP_IDX_FORMAT_CURRENT)
        );
        let hits = graph
            .storage()
            .get_nodes_by_property("k", &PropertyValue::Int(7))
            .await
            .unwrap();
        assert_eq!(hits, vec![node_id]);
    }

    /// Estado que deja una versión ≤ 0.6.10: blobs v2 (`Vec<NodeId>` bajo la
    /// clave tipada) y el sentinel viejo en 2.
    async fn fabricate_v2_index(graph: &crate::Graph, entries: &[(&str, PropertyValue, Vec<NodeId>)]) {
        let storage = graph.storage();
        storage.clear_property_index_v2().await.unwrap();
        for (prop, value, ids) in entries {
            let key = encode_property_index_key(prop, value).unwrap();
            storage.prop_idx_ks.insert(&key, &serialize(ids).unwrap()).unwrap();
        }
        storage.put_meta_u64_max(META_PROP_IDX_FORMAT, 2).await.unwrap();
    }

    #[tokio::test]
    async fn test_prop_index_v2_blobs_migrate_to_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v2_db");
        let (a, b);
        {
            let graph = crate::Graph::open(&path).await.unwrap();
            a = graph.add_node(Node::new("P").with_property("type", "PERSON")).await.unwrap();
            b = graph.add_node(Node::new("P").with_property("type", "PERSON")).await.unwrap();
            fabricate_v2_index(&graph, &[("type", PropertyValue::String("PERSON".into()), vec![a, b])]).await;
            graph.close().await.unwrap();
        }
        let graph = crate::Graph::open(&path).await.unwrap();
        assert_eq!(graph.storage().get_meta_u64(META_PROP_IDX_FORMAT).await.unwrap(), None);
        assert_eq!(
            graph.storage().get_meta_u64(META_PROP_IDX_ENTRIES).await.unwrap(),
            Some(PROP_IDX_FORMAT_CURRENT)
        );
        let mut hits = graph
            .storage()
            .get_nodes_by_property("type", &PropertyValue::String("PERSON".into()))
            .await
            .unwrap();
        hits.sort();
        let mut want = vec![a, b];
        want.sort();
        assert_eq!(hits, want);
        // Ningún blob v2 sobrevive: toda clave es una entrada (prefijo + 16).
        let prefix = encode_property_index_key("type", &PropertyValue::String("PERSON".into())).unwrap();
        for item in graph.storage().prop_idx_ks.iter() {
            let (key, value) = item.unwrap();
            assert!(value.is_empty(), "entrada con valor: {key:?}");
            assert_ne!(key, prefix, "blob v2 sobreviviente");
        }
    }

    /// Bajar a ≤ 0.6.10 y volver: la versión vieja no ve su sentinel,
    /// reconstruye en v2 y escribe `prop_idx_format = 2` (con altas que el
    /// índice v3 no tiene). Al volver, ese sentinel fuerza la reconstrucción.
    #[tokio::test]
    async fn test_prop_index_rebuilds_after_an_older_version_wrote_v2() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("downgrade_db");
        let (a, b);
        {
            let graph = crate::Graph::open(&path).await.unwrap();
            a = graph.add_node(Node::new("P").with_property("k", 1i64)).await.unwrap();
            // Lo que haría la versión vieja: un nodo nuevo, indexado solo en
            // su blob v2 (el sentinel v3 quedó intacto, no lo conoce).
            b = Node::new("P").with_property("k", 1i64).id;
            graph.storage().insert_node(&Node::with_id(b, "P").with_property("k", 1i64)).await.unwrap();
            fabricate_v2_index(&graph, &[("k", PropertyValue::Int(1), vec![a, b])]).await;
            assert_eq!(
                graph.storage().get_meta_u64(META_PROP_IDX_ENTRIES).await.unwrap(),
                Some(PROP_IDX_FORMAT_CURRENT)
            );
            graph.close().await.unwrap();
        }
        let graph = crate::Graph::open(&path).await.unwrap();
        let mut hits = graph.storage().get_nodes_by_property("k", &PropertyValue::Int(1)).await.unwrap();
        hits.sort();
        let mut want = vec![a, b];
        want.sort();
        assert_eq!(hits, want, "el nodo que escribió la versión vieja aparece");
        assert_eq!(graph.storage().get_meta_u64(META_PROP_IDX_FORMAT).await.unwrap(), None);
    }

    #[tokio::test]
    async fn test_prop_index_from_a_newer_version_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("newer_db");
        {
            let graph = crate::Graph::open(&path).await.unwrap();
            graph.storage().put_meta_u64_max(META_PROP_IDX_ENTRIES, PROP_IDX_FORMAT_CURRENT + 1).await.unwrap();
            graph.close().await.unwrap();
        }
        let err = crate::Graph::open(&path).await.err().expect("open must fail").to_string();
        assert!(err.contains("newer than this NopalDB"), "{err}");
    }

    fn label_ids(nodes: Vec<Node>) -> Vec<NodeId> {
        let mut ids: Vec<NodeId> = nodes.into_iter().map(|n| n.id).collect();
        ids.sort();
        ids
    }

    /// Lo que haría una versión ≤ 0.6.11: escribir el nodo sin entrada en
    /// el índice de etiquetas y avanzar el reloj.
    async fn write_like_an_older_version(storage: &Storage, node: &Node, clock: u64) {
        storage.entities_ks.insert(&keys::v2::node_key_v2(node.id), &serialize(node).unwrap()).unwrap();
        storage.put_meta_u64_max(META_NEXT_TIMESTAMP, clock).await.unwrap();
    }

    /// #207: una versión anterior escribió en la base después de esta. Su
    /// nodo no tiene entrada en el índice; el reloj avanzó sin la marca, así
    /// que el open reconstruye y el nodo aparece.
    #[tokio::test]
    async fn test_label_index_rebuilds_after_an_older_version_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("older_wrote_db");
        let a = {
            let graph = crate::Graph::open(&path).await.unwrap();
            let a = graph.add_node(Node::new("P")).await.unwrap();
            graph.close().await.unwrap();
            a
        };
        let b = Node::new("P");
        {
            let storage = Storage::new(&path).await.unwrap();
            let clock = storage.get_meta_u64(META_NEXT_TIMESTAMP).await.unwrap().unwrap_or(0);
            write_like_an_older_version(&storage, &b, clock + 5).await;
            storage.flush().await.unwrap();
        }
        let graph = crate::Graph::open(&path).await.unwrap();
        let mut want = vec![a, b.id];
        want.sort();
        assert_eq!(label_ids(graph.get_nodes_by_label("P").await.unwrap()), want);
        let synced = graph.storage().get_meta_u64(META_LABEL_IDX_SYNCED_TS).await.unwrap().unwrap();
        let clock = graph.storage().get_meta_u64(META_NEXT_TIMESTAMP).await.unwrap().unwrap();
        assert!(synced >= clock, "la marca alcanza al reloj tras reconstruir");
    }

    /// Una base de ≤ 0.6.11 no tiene índice de etiquetas: el primer open lo
    /// construye con todos sus nodos.
    #[tokio::test]
    async fn test_label_index_is_built_for_a_database_without_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("no_label_idx_db");
        let ids = {
            let graph = crate::Graph::open(&path).await.unwrap();
            let mut ids = Vec::new();
            for _ in 0..5 {
                ids.push(graph.add_node(Node::new("Q")).await.unwrap());
            }
            graph.close().await.unwrap();
            ids.sort();
            ids
        };
        {
            let storage = Storage::new(&path).await.unwrap();
            storage.label_idx_ks.clear().unwrap();
            storage.delete_meta(META_LABEL_IDX_ENTRIES).await.unwrap();
            storage.delete_meta(META_LABEL_IDX_SYNCED_TS).await.unwrap();
            storage.flush().await.unwrap();
        }
        let graph = crate::Graph::open(&path).await.unwrap();
        assert_eq!(label_ids(graph.get_nodes_by_label("Q").await.unwrap()), ids);
        assert_eq!(
            graph.storage().get_meta_u64(META_LABEL_IDX_ENTRIES).await.unwrap(),
            Some(LABEL_IDX_FORMAT_CURRENT)
        );
    }

    #[tokio::test]
    async fn test_label_index_from_a_newer_version_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("newer_label_db");
        {
            let graph = crate::Graph::open(&path).await.unwrap();
            graph.storage().put_meta_u64_max(META_LABEL_IDX_ENTRIES, LABEL_IDX_FORMAT_CURRENT + 1).await.unwrap();
            graph.close().await.unwrap();
        }
        let err = crate::Graph::open(&path).await.err().expect("open must fail").to_string();
        assert!(err.contains("label index format"), "{err}");
    }

    /// Las entradas de más (un crash entre la entrada y el registro, o un
    /// cambio de etiqueta a medias) no aparecen en las lecturas, y la
    /// paginación no se corta por ellas.
    #[tokio::test]
    async fn test_label_index_skips_entries_without_a_matching_node() {
        let graph = crate::Graph::in_memory().await.unwrap();
        let storage = graph.storage();
        let mut real = Vec::new();
        for i in 0..6i64 {
            real.push(graph.add_node(Node::new("R").with_property("i", i)).await.unwrap());
            // Una entrada sin nodo y otra de un nodo con otra etiqueta.
            storage.label_idx_ks.insert(&label_index_entry_key("R", NodeId::new_v4()), EMPTY_VALUE).unwrap();
            let other = graph.add_node(Node::new("S")).await.unwrap();
            storage.label_idx_ks.insert(&label_index_entry_key("R", other), EMPTY_VALUE).unwrap();
        }
        real.sort();
        assert_eq!(label_ids(graph.get_nodes_by_label("R").await.unwrap()), real);

        let mut paged = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let (nodes, next) = storage.scan_nodes_batch(Some("R"), cursor.as_deref(), 2).await.unwrap();
            assert!(nodes.len() <= 2);
            paged.extend(nodes.into_iter().map(|n| n.id));
            match next {
                Some(c) => cursor = Some(c),
                None => break,
            }
        }
        paged.sort();
        assert_eq!(paged, real);
    }

    /// Con el índice sin confirmar, las lecturas recorren `entities`.
    #[tokio::test]
    async fn test_label_reads_fall_back_to_a_scan_when_the_index_is_not_ready() {
        let graph = crate::Graph::in_memory().await.unwrap();
        let id = graph.add_node(Node::new("T")).await.unwrap();
        let storage = graph.storage();
        storage.label_idx_ks.clear().unwrap();
        storage.set_label_index_ready(false);
        assert_eq!(label_ids(graph.get_nodes_by_label("T").await.unwrap()), vec![id]);
        let (nodes, _) = storage.scan_nodes_batch(Some("T"), None, 10).await.unwrap();
        assert_eq!(label_ids(nodes), vec![id]);
    }

    #[tokio::test]
    async fn test_prop_index_lookup_is_exact_and_typed() {
        let graph = crate::Graph::in_memory().await.unwrap();
        let per = graph.add_node(Node::new("P").with_property("t", "PER")).await.unwrap();
        let person = graph.add_node(Node::new("P").with_property("t", "PERSON")).await.unwrap();
        let one = graph.add_node(Node::new("P").with_property("t", 1i64)).await.unwrap();
        let get = |v: PropertyValue| {
            let storage = graph.storage();
            async move { storage.get_nodes_by_property("t", &v).await.unwrap() }
        };
        assert_eq!(get(PropertyValue::String("PER".into())).await, vec![per], "PER no abarca a PERSON");
        assert_eq!(get(PropertyValue::String("PERSON".into())).await, vec![person]);
        assert_eq!(get(PropertyValue::Int(1)).await, vec![one]);
        assert!(get(PropertyValue::Float(1.0)).await.is_empty());
        assert!(get(PropertyValue::String("1".into())).await.is_empty());
        // Baja: sobrescribir retira la entrada vieja.
        graph.add_node(Node::with_id(person, "P").with_property("t", "ORG")).await.unwrap();
        assert!(get(PropertyValue::String("PERSON".into())).await.is_empty());
        assert_eq!(get(PropertyValue::String("ORG".into())).await, vec![person]);
    }

    #[tokio::test]
    async fn test_scan_nodes_batch_sparse_label_loses_nothing() {
        // Regresión: un label esparcido entre muchos nodos de otro label
        // debe recuperarse COMPLETO paginando con el cursor (next_cursor ==
        // None significa scan terminado, nunca corte).
        let storage = Storage::in_memory().await.unwrap();

        let mut raros = 0;
        for i in 0..500 {
            let label = if i % 100 == 0 { "Raro" } else { "Comun" };
            if label == "Raro" {
                raros += 1;
            }
            storage
                .insert_node(&Node::new(label).with_property("i", PropertyValue::Int(i)))
                .await
                .unwrap();
        }

        let mut found = 0;
        let mut cursor: Option<String> = None;
        loop {
            let (batch, next) = storage
                .scan_nodes_batch(Some("Raro"), cursor.as_deref(), 2)
                .await
                .unwrap();
            found += batch.len();
            match next {
                Some(c) => cursor = Some(c),
                None => break,
            }
        }
        assert_eq!(found, raros);
    }

    #[tokio::test]
    async fn test_insert_and_get_node() {
        let storage = Storage::in_memory().await.unwrap();

        let node = Node::new("Person")
            .with_property("name", PropertyValue::String("Alice".to_string()))
            .with_property("age", PropertyValue::Int(30));

        storage.insert_node(&node).await.unwrap();

        let retrieved = storage.get_node(node.id).await.unwrap();

        assert_eq!(retrieved.id, node.id);
        assert_eq!(retrieved.label, "Person");
        assert_eq!(retrieved.properties.get("name"), Some(&PropertyValue::String("Alice".to_string())));
    }

    #[tokio::test]
    async fn test_storage_profile_mobile_on_in_memory() {
        // Motor por defecto (redb); lo probado es el perfil.
        let options = StorageOptions {
            profile: StorageProfile::Mobile,
            ..StorageOptions::default()
        };
        let storage = Storage::in_memory_with_options(options).await.unwrap();
        assert_eq!(storage.backend_name(), "redb");
        assert_eq!(storage.profile(), StorageProfile::Mobile);
        assert_eq!(storage.profile().tuning().cache_capacity_bytes, Some(16 * 1024 * 1024));
    }

    #[tokio::test]
    async fn test_delete_node() {
        let storage = Storage::in_memory().await.unwrap();

        let node = Node::new("Test");
        storage.insert_node(&node).await.unwrap();

        storage.delete_node(node.id).await.unwrap();

        let result = storage.get_node(node.id).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_insert_and_get_edge() {
        let storage = Storage::in_memory().await.unwrap();

        let node1 = Node::new("Person")
            .with_property("name", PropertyValue::String("German".to_string()))
            .with_property("rol", PropertyValue::String("Assasin".to_string()));

        let node2 = Node::new("Person")
            .with_property("name", PropertyValue::String("Volga".to_string()))
            .with_property("rol", PropertyValue::String("Deidad".to_string()));

        storage.insert_node(&node1).await.unwrap();
        storage.insert_node(&node2).await.unwrap();

        let edge = Edge::new(node1.id, node2.id, "Enemy of".to_string())
            .with_property("damage", PropertyValue::Int(10));

        storage.insert_edge(&edge).await.unwrap();

        let retrieved = storage.get_edge(edge.id).await.unwrap();

        assert_eq!(retrieved.id, edge.id);
        assert_eq!(retrieved.edge_type, "Enemy of".to_string());
        assert_eq!(retrieved.properties.get("damage"), Some(&PropertyValue::Int(10)));
    }

    #[tokio::test]
    async fn test_adjacency_v2_roundtrip_insert_scan_remove() {
        let storage = Storage::in_memory().await.unwrap();

        let a = uuid::Uuid::new_v4();
        let b = uuid::Uuid::new_v4();
        let edge = Edge::new(a, b, "LINKS");
        let et = storage.intern_edge_type("LINKS").unwrap();

        storage.insert_edge_with_adjacency(&edge, et).await.unwrap();

        // Registro + espejo O/I consistente: la O de `a` y la I de `b` ven la
        // MISMA tripleta; los lados que no tocan quedan vacíos.
        assert!(storage.edge_exists(edge.id).await.unwrap());
        assert_eq!(storage.scan_adjacency_out(a).await.unwrap(), vec![(et, b, edge.id)]);
        assert_eq!(storage.scan_adjacency_in(b).await.unwrap(), vec![(et, a, edge.id)]);
        assert!(storage.scan_adjacency_out(b).await.unwrap().is_empty());
        assert!(storage.scan_adjacency_in(a).await.unwrap().is_empty());

        // load_all reconstruye ambos mapas desde las claves.
        let (out, inn) = storage.load_all_adjacency_v2().await.unwrap();
        assert_eq!(out.get(&a), Some(&vec![edge.id]));
        assert_eq!(inn.get(&b), Some(&vec![edge.id]));
        assert_eq!(out.len(), 1);
        assert_eq!(inn.len(), 1);

        // Remove espejo: las 3 claves fuera, nada residual.
        storage.remove_edge_with_adjacency(&edge, et).await.unwrap();
        assert!(!storage.edge_exists(edge.id).await.unwrap());
        assert!(storage.scan_adjacency_out(a).await.unwrap().is_empty());
        assert!(storage.scan_adjacency_in(b).await.unwrap().is_empty());
        let (out, inn) = storage.load_all_adjacency_v2().await.unwrap();
        assert!(out.is_empty());
        assert!(inn.is_empty());
    }

    #[tokio::test]
    async fn test_adjacency_v2_rebuild_repara_clave_perdida() {
        // La invariante de pares la garantiza apply_multi (probado en la
        // conformance del contrato KV); esto simula corrupción EXTERNA:
        // borrar a mano UNA de las dos claves y verificar que rebuild —
        // que deriva de edges, la fuente de verdad — repara ambas.
        let storage = Storage::in_memory().await.unwrap();

        let a = uuid::Uuid::new_v4();
        let b = uuid::Uuid::new_v4();
        let edge = Edge::new(a, b, "LINKS");
        let et = storage.intern_edge_type("LINKS").unwrap();
        storage.insert_edge_with_adjacency(&edge, et).await.unwrap();

        let in_key = keys::v2::adj_in_key(a, et, b, edge.id);
        storage.adjacency_ks.remove(&in_key).unwrap();
        assert!(storage.scan_adjacency_in(b).await.unwrap().is_empty(), "clave I perdida");

        let (out, inn) = storage.rebuild_indices().await.unwrap();
        assert_eq!(out.get(&a), Some(&vec![edge.id]));
        assert_eq!(inn.get(&b), Some(&vec![edge.id]));
        assert_eq!(storage.scan_adjacency_out(a).await.unwrap(), vec![(et, b, edge.id)]);
        assert_eq!(storage.scan_adjacency_in(b).await.unwrap(), vec![(et, a, edge.id)]);
    }
    #[tokio::test]
    async fn test_mvcc_insert_and_get() {
        let storage = Storage::in_memory().await.unwrap();

        let node = Node::new("Person")
            .with_property("name", PropertyValue::String("Alice".into()))
            .with_property("age", PropertyValue::Int(25));

        let v1 = VersionedNode::new(node, 100);

        storage.insert_node_version(&v1).await.unwrap();

        // Get current version
        let current = storage.get_current_version(v1.id).await.unwrap();
        assert_eq!(current, 1);

        // Get specific version
        let retrieved = storage.get_node_version(v1.id, 1).await.unwrap();
        assert_eq!(retrieved.version, 1);
        assert_eq!(retrieved.timestamp, 100);
    }

    #[tokio::test]
    async fn test_mvcc_version_chain() {
        let storage = Storage::in_memory().await.unwrap();

        // Version 1
        let node1 = Node::new("Person")
            .with_property("age", PropertyValue::Int(25));
        let v1 = VersionedNode::new(node1, 100);
        storage.insert_node_version(&v1).await.unwrap();

        // Invalidate v1
        storage.invalidate_current_version(v1.id, 200).await.unwrap();

        // Version 2
        let node2 = Node::new("Person")
            .with_property("age", PropertyValue::Int(30));
        let v2 = VersionedNode::new_version(&v1, node2, 200);
        storage.insert_node_version(&v2).await.unwrap();

        // Get at different timestamps
        let at_150 = storage.get_node_at_timestamp(v1.id, 150).await.unwrap();
        assert_eq!(at_150.version, 1);

        let at_250 = storage.get_node_at_timestamp(v1.id, 250).await.unwrap();
        assert_eq!(at_250.version, 2);

        // Get history
        let history = storage.get_node_history(v1.id).await.unwrap();
        assert_eq!(history.len(), 2);
    }

    #[tokio::test]
    async fn test_mvcc_time_travel() {
        let storage = Storage::in_memory().await.unwrap();

        let node_id = uuid::Uuid::new_v4();

        // t=100: Create (age=25)
        let n1 = Node::with_id(node_id, "Person")
            .with_property("age", PropertyValue::Int(25));
        let v1 = VersionedNode::new(n1, 100);
        storage.insert_node_version(&v1).await.unwrap();

        // t=200: Update (age=30)
        storage.invalidate_current_version(node_id, 200).await.unwrap();
        let n2 = Node::with_id(node_id, "Person")
            .with_property("age", PropertyValue::Int(30));
        let v2 = VersionedNode::new_version(&v1, n2, 200);
        storage.insert_node_version(&v2).await.unwrap();

        // t=300: Update (age=35)
        storage.invalidate_current_version(node_id, 300).await.unwrap();
        let n3 = Node::with_id(node_id, "Person")
            .with_property("age", PropertyValue::Int(35));
        let v3 = VersionedNode::new_version(&v2, n3, 300);
        storage.insert_node_version(&v3).await.unwrap();

        // Time travel queries
        let at_150 = storage.get_node_at_timestamp(node_id, 150).await.unwrap();
        assert_eq!(
            at_150.node_data.properties.get("age"),
            Some(&PropertyValue::Int(25))
        );

        let at_250 = storage.get_node_at_timestamp(node_id, 250).await.unwrap();
        assert_eq!(
            at_250.node_data.properties.get("age"),
            Some(&PropertyValue::Int(30))
        );

        let at_350 = storage.get_node_at_timestamp(node_id, 350).await.unwrap();
        assert_eq!(
            at_350.node_data.properties.get("age"),
            Some(&PropertyValue::Int(35))
        );
    }

    #[tokio::test]
    async fn test_layout_v2_base_nueva_default_sin_escritores() {
        // Pin de F5.4: en una base NUEVA todo vive en los keyspaces v2 y el
        // tree default queda VACÍO. Si algún path vuelve a escribir claves
        // legacy (`node:`/`idx:`/`ts:`/`meta:`), el conteo final lo delata.
        // El reopen verifica además que nodos, historia, time-travel y
        // relojes se leen íntegros de entities/history/indexes/catalog.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v2_db");

        let node_id;
        let other_id;
        let (ts_v1, ts_v2);
        {
            let graph = crate::Graph::open(&path).await.unwrap();

            let mut tx = graph.begin_transaction().await.unwrap();
            node_id = tx
                .add_node(Node::new("Person").with_property("edad", PropertyValue::Int(25)))
                .await
                .unwrap();
            other_id = tx.add_node(Node::new("Person")).await.unwrap();
            tx.commit().await.unwrap();

            // Segunda versión (update) → historia + time-travel reales.
            let mut tx = graph.begin_transaction().await.unwrap();
            let mut node = graph.get_node(node_id).await.unwrap();
            node.properties.insert("edad".into(), PropertyValue::Int(30));
            tx.add_node(node).await.unwrap();
            tx.commit().await.unwrap();

            // Una arista: en v1 la adyacencia también ensuciaba el default.
            graph
                .add_edge(crate::types::Edge::new(node_id, other_id, "CONOCE"))
                .await
                .unwrap();

            let history = graph.storage().get_node_history(node_id).await.unwrap();
            assert_eq!(history.len(), 2);
            ts_v1 = history.iter().find(|v| v.version == 1).unwrap().timestamp;
            ts_v2 = history.iter().find(|v| v.version == 2).unwrap().timestamp;
            assert!(ts_v2 > ts_v1);
        }

        let graph = crate::Graph::open(&path).await.unwrap();
        let storage = graph.storage();

        // Nodo current desde `entities`.
        let node = storage.get_node(node_id).await.unwrap();
        assert_eq!(node.properties.get("edad"), Some(&PropertyValue::Int(30)));

        // Historia completa y puntero current desde `history`.
        assert_eq!(storage.get_current_version(node_id).await.unwrap(), 2);
        assert_eq!(storage.get_node_history(node_id).await.unwrap().len(), 2);

        // Time-travel intacto tras el reopen.
        let at_v1 = storage.get_node_at_timestamp(node_id, ts_v1).await.unwrap();
        assert_eq!(at_v1.node_data.properties.get("edad"), Some(&PropertyValue::Int(25)));
        let at_v2 = storage.get_node_at_timestamp(node_id, ts_v2).await.unwrap();
        assert_eq!(at_v2.node_data.properties.get("edad"), Some(&PropertyValue::Int(30)));

        // Relojes desde `catalog` (persistidos en cada commit) y el índice
        // ts des-blobeado desde `indexes`.
        let clock = storage.get_meta_u64(META_NEXT_TIMESTAMP).await.unwrap().unwrap();
        assert!(clock > ts_v2, "la cota del reloj supera el último ts escrito");
        assert!(storage.get_meta_u64(META_NEXT_TX_ID).await.unwrap().is_some());
        assert!(storage.max_persisted_timestamp().await.unwrap() >= ts_v2);

        // Cada keyspace v2 tiene lo suyo…
        assert!(storage.entities_ks.iter().count() >= 2, "entities: registros base");
        assert!(storage.history_ks.iter().count() > 0, "history: v|/c|/l|");
        assert!(storage.indexes_ks.iter().count() > 0, "indexes: t| des-blobeado");
        assert!(storage.catalog_ks.iter().count() > 0, "catalog: metas + interning");
        assert!(storage.adjacency_ks.iter().count() == 2, "adjacency: O + espejo I");

        // …y el default quedó VACÍO: cero escritores legacy en bases nuevas.
        assert_eq!(
            storage.default_ks.iter().count(),
            0,
            "el tree default no debe recibir NINGUNA clave en una base nueva"
        );
    }

    // Note: The 4 contention tests (test_try_node_embedding_exists_sync_reports_busy_*,
    // test_load_*_sync_reports_busy_under_contention) were removed as part of the
    // P0 RwLock removal. The KV engine is thread-safe internally and needs no
    // external RwLock, so contention-based "busy" errors no longer occur.
}
