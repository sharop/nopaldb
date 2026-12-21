// src/index/mod.rs
//
// Index management system for NopalDB

pub mod analyzer;
pub mod hash;
pub mod btree;
#[cfg(feature = "fulltext")]
pub mod fulltext;
pub mod storage;
pub mod taxonomy;

use crate::error::Result;
use crate::types::{NodeId, PropertyValue};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::RwLock;

pub use analyzer::FullTextAnalyzer;
pub use hash::HashIndex;
pub use btree::BTreeIndex;
#[cfg(feature = "fulltext")]
pub use fulltext::FullTextIndex;
pub use taxonomy::TaxonomyIndex;

/// Index type
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum IndexType {
    /// Hash index for equality lookups (O(1))
    Hash,
    /// B-Tree index for range queries (O(log N))
    BTree,
    /// Full-text search index
    FullText,
    /// OWL subClassOf DAG with transitive closure (BFS incremental)
    Taxonomy,
}

impl IndexType {
    /// The lowercase word NQL uses for the type, also the suffix of an
    /// index name that `<Label>_<property>` alone would repeat.
    pub fn suffix(&self) -> &'static str {
        match self {
            IndexType::Hash => "hash",
            IndexType::BTree => "btree",
            IndexType::FullText => "fulltext",
            IndexType::Taxonomy => "taxonomy",
        }
    }
}

/// Index query operations
#[derive(Debug, Clone)]
pub enum IndexQuery {
    /// Exact match: property = value
    Equals(PropertyValue),

    /// Range: property > value
    GreaterThan(PropertyValue),

    /// Range: property >= value
    GreaterThanOrEqual(PropertyValue),

    /// Range: property < value
    LessThan(PropertyValue),

    /// Range: property <= value
    LessThanOrEqual(PropertyValue),

    /// Range: value1 <= property <= value2
    Between(PropertyValue, PropertyValue),

    /// Full-text search
    FullText(String),
}

/// Generic index trait
pub trait Index: Send + Sync {
    /// Insert a value into the index
    fn insert(&mut self, value: PropertyValue, node_id: NodeId) -> Result<()>;

    /// Remove a value from the index
    fn remove(&mut self, value: &PropertyValue, node_id: NodeId) -> Result<()>;

    /// Query the index
    fn query(&self, query: &IndexQuery) -> Result<Vec<NodeId>>;

    /// Query returning each hit's raw relevance score, when the index has one.
    ///
    /// Only scoring indexes (full-text) override this; for the rest the
    /// default returns the same ids with `None`, because "no score" is the
    /// honest answer for an exact-match index — not a zero, and not a
    /// fabricated rank-derived number.
    ///
    /// Kept separate from [`Index::query`] so the ordinary path stays free of
    /// an `Option` nobody reads: scores exist for explaining a result, not for
    /// producing it.
    fn query_scored(&self, query: &IndexQuery) -> Result<Vec<(NodeId, Option<f32>)>> {
        Ok(self.query(query)?.into_iter().map(|id| (id, None)).collect())
    }

    /// Like [`Index::query_scored`], keeping only the best `limit` hits.
    ///
    /// The full-text index overrides it so the engine itself stops at
    /// `limit`: its `query_scored` asks tantivy for the top 1000 and reads
    /// the stored `node_id` of each, which is most of the cost of a hybrid
    /// search when the caller wants 40 (#174). For the rest, truncating is
    /// all there is to do.
    fn query_scored_top(&self, query: &IndexQuery, limit: usize) -> Result<Vec<(NodeId, Option<f32>)>> {
        let mut hits = self.query_scored(query)?;
        hits.truncate(limit);
        Ok(hits)
    }

    /// Like [`Index::query_scored_top`], but ranking **only** the nodes in
    /// `allowed` (#213). A selective filter is applied inside the engine, so
    /// the result is complete for any filter cardinality instead of being
    /// whatever of the allowed set happened to fall inside a global top-N.
    ///
    /// The full-text index overrides it with a native set query; the default
    /// filters the scored hits, which is correct but bounded by the cap of
    /// `query_scored` — the non-scoring indexes never go through the hybrid
    /// text branch anyway.
    fn query_scored_in(
        &self,
        query: &IndexQuery,
        allowed: &std::collections::HashSet<NodeId>,
        limit: usize,
    ) -> Result<Vec<(NodeId, Option<f32>)>> {
        let mut hits = self.query_scored(query)?;
        hits.retain(|(id, _)| allowed.contains(id));
        hits.truncate(limit);
        Ok(hits)
    }

    /// Clear all entries
    fn clear(&mut self) -> Result<()>;

    /// Whether `insert` of a node REPLACES that node's previous entry, so an
    /// overwrite needs no `remove` first.
    ///
    /// True only for the full-text index, whose document is identified by
    /// node (its `insert` deletes by node id and adds, in one call). For it,
    /// skipping the separate `remove` on an overwrite is what keeps the node
    /// visible throughout: with remove + insert as two calls a commit could
    /// land between them (#178). Value-keyed indexes (hash, btree) must
    /// remove the old value: their default is `false`.
    fn replaces_on_insert(&self) -> bool {
        false
    }

    /// Publish buffered writes so queries see them.
    ///
    /// Only the full-text index buffers (#178): its `insert`/`remove` do not
    /// commit, because a tantivy commit is an fsync plus a new segment and
    /// one per document made indexing O(N) fsyncs. In-memory indexes apply
    /// each write immediately, so the default is a no-op.
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }

    /// Publish buffered writes **and stop the index's background work**, so
    /// that when this returns nothing of the index touches the disk any more.
    ///
    /// [`Index::flush`] is not enough for the full-text index: a tantivy
    /// commit may start merges on threads of its own, and those threads keep
    /// writing segment files after the commit (and after the writer is
    /// dropped). `Graph::close` promised "closed" while they were still at
    /// it, so a caller that deletes or moves the directory right after
    /// `close()` raced them (Python's `TemporaryDirectory` cleanup failed with
    /// "Directory not empty"). In-memory indexes have no background work, so
    /// the default is `flush`.
    fn close(&mut self) -> Result<()> {
        self.flush()
    }

    /// Get index size (number of entries)
    fn size(&self) -> usize;

    /// Add a directed relationship between two nodes.
    /// Only meaningful for `TaxonomyIndex` (subClassOf edge: source → child).
    /// All other index types return `Ok(())` by default.
    fn add_relationship(&mut self, source: NodeId, target: NodeId) -> Result<()> {
        let _ = (source, target);
        Ok(())
    }

    /// Downcast to `TaxonomyIndex` for synchronous ontology queries.
    ///
    /// Only `TaxonomyIndex` returns `Some`; all other implementations return `None`.
    fn as_taxonomy(&self) -> Option<&TaxonomyIndex> {
        None
    }

    /// The analyzer a full-text index tokenizes with; `None` for every other
    /// index type. Lets `describe_index` report it without downcasting.
    fn fulltext_analyzer(&self) -> Option<&FullTextAnalyzer> {
        None
    }

    /// Values held by more than one node, with those nodes. Only the
    /// value-keyed indexes (hash, btree) can back a unique index, so only
    /// they answer; the rest return nothing.
    fn duplicate_values(&self) -> Vec<(PropertyValue, Vec<NodeId>)> {
        Vec::new()
    }

    /// How many entries the index holds: one per indexed node. `size` counts
    /// distinct keys in the value-keyed indexes (hash, btree), which
    /// override this; for the rest both are the same.
    fn entries(&self) -> usize {
        self.size()
    }
}

/// Options for [`IndexManager::create_index_with`]. Today only full-text
/// indexes have any: the analyzer (#74). Hash, B-tree and taxonomy indexes
/// reject a non-default value instead of ignoring it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexOptions {
    /// Analyzer for a `FullText` index. `None` = the default analyzer.
    pub analyzer: Option<FullTextAnalyzer>,
}

/// One index as `describe_index` reports it: its metadata (with the
/// creation time in `metadata.created_at`), the number of entries and the
/// analyzer when it is a full-text index.
#[derive(Debug, Clone)]
pub struct IndexInfo {
    pub metadata: IndexMetadata,
    /// The analyzer of a full-text index (always `Some` for one, even when
    /// default); `None` for the other types.
    pub analyzer: Option<FullTextAnalyzer>,
    /// Entries the index holds now: one per indexed node (a taxonomy index
    /// counts its classes). Read from the index itself, not from
    /// `metadata.size`, a running counter that drifts between reopens.
    pub entries: usize,
}

/// Index metadata
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct IndexMetadata {
    pub name: String,
    pub label: String,
    pub property: String,
    pub index_type: IndexType,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub size: usize,
    /// No two nodes of `label` may hold the same value of `property`.
    ///
    /// Not serialized: `metadata.bin` keeps the shape every earlier version
    /// reads. A version that failed to read it would start with no indexes
    /// and rewrite the file on the next `create_index`, losing every index
    /// definition. The flag lives in the storage catalog instead
    /// (`unique_indexes`) and is set on load.
    #[serde(skip)]
    pub unique: bool,
}

/// Index manager - coordinates all indexes
pub struct IndexManager {
    /// All indexes by name
    indexes: Arc<RwLock<HashMap<String, Box<dyn Index>>>>,

    /// Index metadata
    metadata: Arc<RwLock<HashMap<String, IndexMetadata>>>,

    /// Base path for persistent indexes
    base_path: Option<String>,

    /// Some index has writes that [`IndexManager::flush`] has not published
    /// yet (#178). Set by `insert`/`remove` while they hold the write lock,
    /// cleared by `flush` before it takes the lock: a write that lands in
    /// between leaves it set and costs one extra, empty flush, never a lost
    /// one.
    pending: Arc<AtomicBool>,

    /// Some index is unique. Lets the commit path skip the unique check
    /// without taking the metadata lock when there is none (the common case).
    has_unique: Arc<AtomicBool>,
}

impl IndexManager {
    /// Create new index manager
    pub fn new(base_path: Option<String>) -> Self {
        // Ensure directory exists if path is provided
        if let Some(path) = &base_path
            && let Err(e) = std::fs::create_dir_all(path)
        {
            log::warn!("Failed to create index directory {}: {}", path, e);
        }

        IndexManager {
            indexes: Arc::new(RwLock::new(HashMap::new())),
            metadata: Arc::new(RwLock::new(HashMap::new())),
            base_path,
            pending: Arc::new(AtomicBool::new(false)),
            has_unique: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Load indices from disk and rebuild them, then mark the unique ones
    /// from the storage catalog. A name in the catalog whose index is gone
    /// (dropped by a version that did not know about unique indexes) is
    /// pruned from the catalog.
    pub async fn load_indices(&self, storage: &crate::storage::Storage) -> Result<()> {
        self.load_index_definitions(storage).await?;
        let names = load_unique_names(storage).await?;
        let mut kept = Vec::with_capacity(names.len());
        {
            let mut metadata = self.metadata.write().await;
            for meta in metadata.values_mut() {
                meta.unique = false;
            }
            for name in &names {
                match metadata.get_mut(name) {
                    Some(meta) => {
                        meta.unique = true;
                        kept.push(name.clone());
                    }
                    None => log::warn!("unique index {name} has no definition any more; forgetting it"),
                }
            }
        }
        if kept.len() != names.len() {
            save_unique_names(storage, &kept).await?;
        }
        self.has_unique.store(!kept.is_empty(), Ordering::Release);
        Ok(())
    }

    async fn load_index_definitions(&self, storage: &crate::storage::Storage) -> Result<()> {
        if let Some(base_path) = &self.base_path {
            let metadata_path = std::path::Path::new(base_path).join("metadata.bin");

            if metadata_path.exists() {
                log::info!("Loading index metadata from {:?}", metadata_path);
                match storage::load_metadata(&metadata_path) {
                    Ok(loaded_metadata) => {
                        // Step 1: verify + repair malformed/duplicated metadata before rebuilding.
                        let mut repaired = false;
                        let mut unique_metadata: HashMap<String, IndexMetadata> = HashMap::new();

                        for meta in loaded_metadata {
                            if meta.name.trim().is_empty()
                                || meta.label.trim().is_empty()
                                || meta.property.trim().is_empty()
                            {
                                repaired = true;
                                log::warn!("Skipping malformed index metadata entry: {:?}", meta);
                                continue;
                            }

                            match unique_metadata.get(&meta.name) {
                                None => {
                                    unique_metadata.insert(meta.name.clone(), meta);
                                }
                                Some(prev) => {
                                    repaired = true;
                                    // Keep latest by created_at as repair strategy.
                                    if meta.created_at > prev.created_at {
                                        unique_metadata.insert(meta.name.clone(), meta);
                                    }
                                }
                            }
                        }

                        if unique_metadata.is_empty() {
                            log::warn!("No valid index metadata entries after repair");
                            if repaired {
                                self.save_metadata_internal(&unique_metadata)?;
                            }
                            return Ok(());
                        }

                        // Step 2: create empty runtime indexes.
                        let mut rebuilt_indexes: HashMap<String, Box<dyn Index>> = HashMap::new();
                        let mut rebuilt_meta: HashMap<String, IndexMetadata> = HashMap::new();
                        let mut indexes_by_label: HashMap<String, Vec<(String, String)>> = HashMap::new();
                        // Track taxonomy index names for the post-loop rebuild pass.
                        let mut taxonomy_names: Vec<String> = Vec::new();

                        for (index_name, meta) in &unique_metadata {
                            let index: Box<dyn Index> = match meta.index_type {
                                IndexType::Hash => Box::new(HashIndex::new()),
                                IndexType::BTree => Box::new(BTreeIndex::new()),
                                IndexType::FullText => {
                                    #[cfg(feature = "fulltext")]
                                    {
                                        // The analyzer comes from the sidecar next to the
                                        // tantivy files; no sidecar = created before 0.5.13 = default.
                                        let path = format!("{}/fulltext_{}", base_path, index_name);
                                        Box::new(FullTextIndex::open_existing(path)?)
                                    }
                                    #[cfg(not(feature = "fulltext"))]
                                    {
                                        return Err(crate::error::NopalError::index_error(
                                            "Full-text indexes require the `fulltext` Cargo feature".to_string()
                                        ));
                                    }
                                }
                                IndexType::Taxonomy => {
                                    taxonomy_names.push(index_name.clone());
                                    Box::new(TaxonomyIndex::new())
                                }
                            };

                            rebuilt_indexes.insert(index_name.clone(), index);
                            rebuilt_meta.insert(index_name.clone(), meta.clone());

                            // Taxonomy uses its own rebuild pass; skip the label-property map.
                            if meta.index_type != IndexType::Taxonomy {
                                indexes_by_label
                                    .entry(meta.label.clone())
                                    .or_default()
                                    .push((index_name.clone(), meta.property.clone()));
                            }
                        }

                        // Step 3: single-pass rebuild across all nodes (incremental by label/property).
                        let nodes = storage.get_all_nodes().await?;
                        let mut counts: HashMap<String, usize> = HashMap::new();
                        for node in &nodes {
                            if let Some(indexes_for_label) = indexes_by_label.get(&node.label) {
                                for (index_name, property) in indexes_for_label {
                                    if let Some(value) = node.properties.get(property)
                                        && let Some(index) = rebuilt_indexes.get_mut(index_name) {
                                            index.insert(value.clone(), node.id)?;
                                            *counts.entry(index_name.clone()).or_insert(0) += 1;
                                    }
                                }
                            }
                        }

                        // Step 3b: rebuild taxonomy indexes (separate pass over nodes + edges).
                        if !taxonomy_names.is_empty() {
                            let all_edges = storage.get_all_edges().await?;
                            for tax_name in &taxonomy_names {
                                if let Some(meta) = unique_metadata.get(tax_name) {
                                    let label = &meta.label;
                                    let edge_type = &meta.property;
                                    // Register all Class nodes.
                                    for node in &nodes {
                                        if &node.label == label
                                            && let Some(idx) = rebuilt_indexes.get_mut(tax_name)
                                        {
                                            idx.insert(
                                                PropertyValue::String(node.label.clone()),
                                                node.id,
                                            )?;
                                            *counts.entry(tax_name.clone()).or_insert(0) += 1;
                                        }
                                    }
                                    // Wire subClassOf edges.
                                    for edge in &all_edges {
                                        if &edge.edge_type == edge_type
                                            && let Some(idx) = rebuilt_indexes.get_mut(tax_name)
                                        {
                                            idx.add_relationship(edge.source, edge.target)?;
                                        }
                                    }
                                    log::info!(
                                        "Rebuilt taxonomy index {} (label={}, edge_type={})",
                                        tax_name, label, edge_type
                                    );
                                }
                            }
                        }

                        // Step 3c: publish what step 3 buffered — one commit per
                        // index instead of one per node (#178). Before, reopening
                        // a base with a 10k-node full-text index took 20 min.
                        for index in rebuilt_indexes.values_mut() {
                            index.flush()?;
                        }

                        // Step 4: repair metadata sizes and persist if needed.
                        for (index_name, meta) in &mut rebuilt_meta {
                            let count = counts.get(index_name).copied().unwrap_or(0);
                            if meta.size != count {
                                repaired = true;
                                meta.size = count;
                            }
                            log::info!("Rebuilt index {} with {} entries", index_name, count);
                        }

                        {
                            let mut indexes = self.indexes.write().await;
                            let mut metadata = self.metadata.write().await;
                            *indexes = rebuilt_indexes;
                            *metadata = rebuilt_meta.clone();
                        }

                        if repaired {
                            log::info!("Persisting repaired index metadata");
                            self.save_metadata_internal(&rebuilt_meta)?;
                        }
                    }
                    Err(e) => {
                        log::error!("Failed to load index metadata: {}", e);
                        // Don't fail the whole startup, just start with empty indices
                    }
                }
            }
        }
        Ok(())
    }

    /// Create a new index with default options.
    pub async fn create_index(
        &self,
        label: &str,
        property: &str,
        index_type: IndexType,
    ) -> Result<String> {
        self.create_index_with(label, property, index_type, IndexOptions::default()).await
    }

    /// Create a new index. `options.analyzer` configures a full-text index
    /// (see [`FullTextAnalyzer`]); any other type rejects it.
    pub async fn create_index_with(
        &self,
        label: &str,
        property: &str,
        index_type: IndexType,
        options: IndexOptions,
    ) -> Result<String> {
        if options.analyzer.is_some() && index_type != IndexType::FullText {
            return Err(crate::error::NopalError::index_error(format!(
                "Index on {}.{}: an analyzer only applies to full-text indexes, not {:?}",
                label, property, index_type
            )));
        }

        // An index is (label, property, type); the name is only a handle.
        let existing_name = self
            .metadata
            .read()
            .await
            .values()
            .find(|m| m.label == label && m.property == property && m.index_type == index_type)
            .map(|m| m.name.clone());
        let index_name = match &existing_name {
            Some(name) => name.clone(),
            None => self.free_name(label, property, &index_type).await,
        };

        let indexes = self.indexes.read().await;
        if existing_name.is_some() {
            let hint = match indexes.get(&index_name).and_then(|i| i.fulltext_analyzer()) {
                Some(_) => format!(
                    "; to change its analyzer, `drop index {}` and create it again (the tokens on disk \
                     were produced by the current analyzer, so there is no in-place change)",
                    index_name
                ),
                None => String::new(),
            };
            return Err(crate::error::NopalError::index_error(format!(
                "Index {} already exists ({:?} on {}.{}){}",
                index_name, index_type, label, property, hint
            )));
        }
        drop(indexes);

        // Create the index
        let index: Box<dyn Index> = match index_type {
            IndexType::Hash => Box::new(HashIndex::new()),
            IndexType::BTree => Box::new(BTreeIndex::new()),
            IndexType::FullText => {
                #[cfg(feature = "fulltext")]
                {
                    let path = self.base_path.as_ref()
                        .map(|p| format!("{}/fulltext_{}", p, index_name));
                    // A directory left behind by an earlier index of the same
                    // name (dropped before 0.5.13, when `drop_index` did not
                    // remove it) would be reopened with its old schema and
                    // analyzer. A new index starts from an empty directory.
                    if let Some(p) = &path
                        && Path::new(p).exists()
                    {
                        std::fs::remove_dir_all(p).map_err(|e| {
                            crate::error::NopalError::index_error(format!(
                                "Failed to clear stale index directory {}: {}", p, e
                            ))
                        })?;
                    }
                    Box::new(FullTextIndex::with_analyzer(path, options.analyzer.unwrap_or_default())?)
                }
                #[cfg(not(feature = "fulltext"))]
                {
                    return Err(crate::error::NopalError::index_error(
                        "Full-text indexes require the `fulltext` Cargo feature".to_string(),
                    ));
                }
            }
            IndexType::Taxonomy => Box::new(TaxonomyIndex::new()),
        };

        // If we are creating an index on an existing graph, we should populate it?
        // Current implementation of CREATE INDEX in executor typically handles population?
        // Actually, executor calls create_index then populates.
        // But here we just create it empty. The executor is responsible for population if it's a new index on existing data.
        // WAIT: The executor logic for CREATE INDEX currently calls `executor.execute_create_index`.
        // Let's check executor logic later. For now, we assume this creates an empty index ready to be populated.

        // Store metadata
        let metadata = IndexMetadata {
            name: index_name.clone(),
            label: label.to_string(),
            property: property.to_string(),
            index_type: index_type.clone(),
            // Whole seconds: `metadata.bin` keeps seconds, so the value read
            // back after a reopen is the one reported now.
            created_at: chrono::SubsecRound::trunc_subsecs(chrono::Utc::now(), 0),
            size: 0,
            unique: false,
        };

        let mut indexes = self.indexes.write().await;
        let mut meta = self.metadata.write().await;
        // Another create between `free_name` and here took the name or the
        // same (label, property, type).
        if indexes.contains_key(&index_name)
            || meta.values().any(|m| {
                m.name == index_name
                    || (m.label == label && m.property == property && m.index_type == index_type)
            })
        {
            return Err(crate::error::NopalError::index_error(format!(
                "Index {index_name} was created concurrently; retry"
            )));
        }

        indexes.insert(index_name.clone(), index);
        meta.insert(index_name.clone(), metadata.clone());

        // Drop locks before saving to avoid deadlock if save is slow (though it's sync file IO)
        drop(indexes);
        // We need metadata map to save
        self.save_metadata_internal(&meta)?;
        drop(meta);

        log::info!("Created {:?} index: {}", index_type, index_name);

        Ok(index_name)
    }

    /// Drop an index. A full-text index also loses its directory on disk:
    /// until 0.5.13 it stayed behind, so dropping and re-creating the index
    /// reopened the old tokens (and, with another analyzer, the old schema).
    pub async fn drop_index(&self, index_name: &str) -> Result<()> {
        let mut indexes = self.indexes.write().await;
        let mut metadata = self.metadata.write().await;

        let removed = indexes.remove(index_name);
        let meta = metadata.remove(index_name);

        self.save_metadata_internal(&metadata)?;
        self.has_unique.store(metadata.values().any(|m| m.unique), Ordering::Release);

        // Release the writer (its lock file) before removing the directory.
        drop(removed);
        if let (Some(meta), Some(base_path)) = (meta, &self.base_path)
            && meta.index_type == IndexType::FullText
        {
            let dir = format!("{}/fulltext_{}", base_path, index_name);
            if Path::new(&dir).exists() {
                std::fs::remove_dir_all(&dir).map_err(|e| {
                    crate::error::NopalError::index_error(format!("Failed to remove index directory {}: {}", dir, e))
                })?;
            }
        }

        log::info!("Dropped index: {}", index_name);
        Ok(())
    }

    /// Internal helper to save metadata
    fn save_metadata_internal(&self, metadata: &HashMap<String, IndexMetadata>) -> Result<()> {
        if let Some(base_path) = &self.base_path {
            let metadata_path = std::path::Path::new(base_path).join("metadata.bin");
            let meta_vec: Vec<IndexMetadata> = metadata.values().cloned().collect();
            storage::save_metadata(&metadata_path, &meta_vec)?;
        }
        Ok(())
    }

    /// Insert into index
    pub async fn insert(
        &self,
        index_name: &str,
        value: PropertyValue,
        node_id: NodeId,
    ) -> Result<()> {
        let mut indexes = self.indexes.write().await;

        if let Some(index) = indexes.get_mut(index_name) {
            index.insert(value, node_id)?;
            self.pending.store(true, Ordering::Release);

            // Update metadata size
            drop(indexes);
            let mut metadata = self.metadata.write().await;
            if let Some(meta) = metadata.get_mut(index_name) {
                meta.size = meta.size.saturating_add(1);
                // Note: We don't save metadata on every insert for performance
                // We rely on rebuild at startup to get correct size/content
            }
        }

        Ok(())
    }

    /// Remove from index
    pub async fn remove(
        &self,
        index_name: &str,
        value: &PropertyValue,
        node_id: NodeId,
    ) -> Result<()> {
        let mut indexes = self.indexes.write().await;

        if let Some(index) = indexes.get_mut(index_name) {
            index.remove(value, node_id)?;
            self.pending.store(true, Ordering::Release);

            // Update metadata size
            drop(indexes);
            let mut metadata = self.metadata.write().await;
            if let Some(meta) = metadata.get_mut(index_name) {
                meta.size = meta.size.saturating_sub(1);
            }
        }

        Ok(())
    }

    /// Retract an overwritten entry, unless the index will replace it anyway.
    ///
    /// `new_value` is what the node carries for the property after the
    /// write (`None` = the property is gone). When the index replaces on
    /// insert (full-text) and the new value is one it will index (a string),
    /// the coming `insert` swaps the document atomically, so the `remove` is
    /// skipped (see [`Index::replaces_on_insert`]).
    pub async fn remove_overwritten(
        &self,
        index_name: &str,
        old_value: &PropertyValue,
        new_value: Option<&PropertyValue>,
        node_id: NodeId,
    ) -> Result<()> {
        let replaced = {
            let indexes = self.indexes.read().await;
            indexes
                .get(index_name)
                .is_some_and(|i| i.replaces_on_insert())
                && matches!(new_value, Some(PropertyValue::String(_)))
        };
        if replaced {
            return Ok(());
        }
        self.remove(index_name, old_value, node_id).await
    }

    /// Add a directed relationship between two nodes in a named index.
    /// Meaningful only for `IndexType::Taxonomy`; other index types ignore the call.
    pub async fn add_relationship(
        &self,
        index_name: &str,
        source: NodeId,
        target: NodeId,
    ) -> Result<()> {
        let mut indexes = self.indexes.write().await;
        if let Some(index) = indexes.get_mut(index_name) {
            index.add_relationship(source, target)?;
        }
        Ok(())
    }

    /// Publish every index's buffered writes in one commit each (#178).
    ///
    /// The writers call it when a batch ends — the applier after each group
    /// commit, `create_index` and the rebuild on open after populating — so
    /// the commit cost is paid per batch and outside the read path. A no-op
    /// when nothing is pending. If a commit fails the mark is restored and
    /// the next flush (or query) retries.
    pub async fn flush(&self) -> Result<()> {
        if !self.pending.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        let mut indexes = self.indexes.write().await;
        for index in indexes.values_mut() {
            if let Err(e) = index.flush() {
                self.pending.store(true, Ordering::Release);
                return Err(e);
            }
        }
        Ok(())
    }

    /// [`Self::flush`] plus [`Index::close`] on every index: when this returns
    /// no index writes to disk any more (the full-text merges are joined).
    /// Terminal: the graph is closing. Runs on every index even when nothing
    /// is pending, because merges started by an earlier flush may still run.
    pub async fn close(&self) -> Result<()> {
        self.pending.store(false, Ordering::Release);
        let mut indexes = self.indexes.write().await;
        for index in indexes.values_mut() {
            index.close()?;
        }
        Ok(())
    }

    /// Whether some index has writes not yet published by [`Self::flush`].
    /// Only the full-text index buffers, so only its tests ask.
    #[cfg(all(test, feature = "fulltext"))]
    pub(crate) fn has_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }

    /// Safety net for read-your-writes: a write path that did not flush
    /// (an inline fallback, a bulk path, a future caller) is published here,
    /// before the read, instead of staying invisible. In the normal case the
    /// writer already flushed and this is one atomic load.
    async fn flush_before_read(&self) -> Result<()> {
        if self.pending.load(Ordering::Acquire) {
            self.flush().await?;
        }
        Ok(())
    }

    /// Query an index
    pub async fn query(
        &self,
        index_name: &str,
        query: &IndexQuery,
    ) -> Result<Vec<NodeId>> {
        self.flush_before_read().await?;
        let indexes = self.indexes.read().await;

        if let Some(index) = indexes.get(index_name) {
            index.query(query)
        } else {
            Err(crate::error::NopalError::index_error(
                format!("Index not found: {}", index_name)
            ))
        }
    }

    /// Como [`IndexManager::query`], pero conservando el score crudo de los
    /// índices que puntúan (full-text). Ver [`Index::query_scored`].
    pub async fn query_scored(
        &self,
        index_name: &str,
        query: &IndexQuery,
    ) -> Result<Vec<(NodeId, Option<f32>)>> {
        self.flush_before_read().await?;
        let indexes = self.indexes.read().await;

        if let Some(index) = indexes.get(index_name) {
            index.query_scored(query)
        } else {
            Err(crate::error::NopalError::index_error(format!(
                "Index not found: {}",
                index_name
            )))
        }
    }

    /// Como [`IndexManager::query_scored_top`], puntuando solo los nodos de
    /// `allowed` (ver [`Index::query_scored_in`], #213).
    pub async fn query_scored_in(
        &self,
        index_name: &str,
        query: &IndexQuery,
        allowed: &std::collections::HashSet<NodeId>,
        limit: usize,
    ) -> Result<Vec<(NodeId, Option<f32>)>> {
        self.flush_before_read().await?;
        let indexes = self.indexes.read().await;

        if let Some(index) = indexes.get(index_name) {
            index.query_scored_in(query, allowed, limit)
        } else {
            Err(crate::error::NopalError::index_error(format!(
                "Index not found: {}",
                index_name
            )))
        }
    }

    /// Como [`IndexManager::query_scored`], quedándose con los `limit`
    /// mejores (ver [`Index::query_scored_top`]).
    pub async fn query_scored_top(
        &self,
        index_name: &str,
        query: &IndexQuery,
        limit: usize,
    ) -> Result<Vec<(NodeId, Option<f32>)>> {
        self.flush_before_read().await?;
        let indexes = self.indexes.read().await;

        if let Some(index) = indexes.get(index_name) {
            index.query_scored_top(query, limit)
        } else {
            Err(crate::error::NopalError::index_error(format!(
                "Index not found: {}",
                index_name
            )))
        }
    }

    /// Get all indexes for a label
    pub async fn get_indexes_for_label(&self, label: &str) -> Vec<String> {
        let metadata = self.metadata.read().await;
        metadata.values()
            .filter(|m| m.label == label)
            .map(|m| m.name.clone())
            .collect()
    }

    /// Get index metadata
    pub async fn get_metadata(&self, index_name: &str) -> Option<IndexMetadata> {
        let metadata = self.metadata.read().await;
        metadata.get(index_name).cloned()
    }

    /// Entries the index holds now (see [`IndexInfo::entries`]), or `None`
    /// if it does not exist. Like `describe_index` without cloning the
    /// metadata, and without flushing pending writes: a size hint, not a
    /// count to rely on.
    #[cfg(feature = "hybrid")]
    pub(crate) async fn entries(&self, index_name: &str) -> Option<usize> {
        self.indexes.read().await.get(index_name).map(|i| i.entries())
    }

    /// Everything known about one index, or `None` if it does not exist.
    pub async fn describe_index(&self, index_name: &str) -> Option<IndexInfo> {
        let metadata = self.metadata.read().await.get(index_name).cloned()?;
        let indexes = self.indexes.read().await;
        let index = indexes.get(index_name);
        let analyzer = index.and_then(|i| i.fulltext_analyzer().cloned());
        let entries = index.map_or(0, |i| i.entries());
        Some(IndexInfo { metadata, analyzer, entries })
    }

    /// The index on `label.property` of exactly `index_type`, if any.
    pub(crate) async fn find_exact(&self, label: &str, property: &str, index_type: &IndexType) -> Option<IndexMetadata> {
        self.metadata
            .read()
            .await
            .values()
            .find(|m| m.label == label && m.property == property && &m.index_type == index_type)
            .cloned()
    }

    /// Mark `index_name` unique (or not) in memory. The caller persists the
    /// catalog with [`save_unique_names`].
    pub(crate) async fn set_unique(&self, index_name: &str, unique: bool) -> Result<()> {
        let mut metadata = self.metadata.write().await;
        let meta = metadata.get_mut(index_name).ok_or_else(|| {
            crate::error::NopalError::index_error(format!("Index {index_name} does not exist"))
        })?;
        meta.unique = unique;
        self.has_unique.store(metadata.values().any(|m| m.unique), Ordering::Release);
        Ok(())
    }

    /// Names of the unique indexes, sorted.
    pub(crate) async fn unique_names(&self) -> Vec<String> {
        let metadata = self.metadata.read().await;
        let mut names: Vec<String> =
            metadata.values().filter(|m| m.unique).map(|m| m.name.clone()).collect();
        names.sort();
        names
    }

    /// `(index name, property)` of every unique index on `label`. Empty
    /// without touching the lock when no index is unique.
    pub(crate) async fn unique_properties(&self, label: &str) -> Vec<(String, String)> {
        if !self.has_unique.load(Ordering::Acquire) {
            return Vec::new();
        }
        let metadata = self.metadata.read().await;
        metadata
            .values()
            .filter(|m| m.unique && m.label == label)
            .map(|m| (m.name.clone(), m.property.clone()))
            .collect()
    }

    /// Whether some index is unique.
    pub(crate) fn has_unique(&self) -> bool {
        self.has_unique.load(Ordering::Acquire)
    }

    /// Nodes the index holds for `value`.
    pub(crate) async fn lookup(&self, index_name: &str, value: &PropertyValue) -> Result<Vec<NodeId>> {
        let indexes = self.indexes.read().await;
        match indexes.get(index_name) {
            Some(index) => index.query(&IndexQuery::Equals(value.clone())),
            None => Ok(Vec::new()),
        }
    }

    /// Values of `index_name` held by more than one node.
    pub(crate) async fn duplicate_values(&self, index_name: &str) -> Vec<(PropertyValue, Vec<NodeId>)> {
        let indexes = self.indexes.read().await;
        indexes.get(index_name).map(|i| i.duplicate_values()).unwrap_or_default()
    }

    /// List all indexes
    pub async fn list_indexes(&self) -> Vec<IndexMetadata> {
        let metadata = self.metadata.read().await;
        metadata.values().cloned().collect()
    }

    /// The name for a new index on `label.property`: `<Label>_<property>`
    /// when it is free, else `<Label>_<property>_<type>` (`Doc_title_fulltext`),
    /// else that with `_2`, `_3`, … The name is a handle for `drop index` and
    /// `list_indexes`, not the identity: two labels can spell the same
    /// `Label_property` (`Doc_a.b` and `Doc.a_b`), and since 0.11.13 one
    /// property can carry an equality and a full-text index. Indexes are
    /// found by `(label, property, type)` ([`Self::find_equality_index`],
    /// [`Self::find_fulltext_index`]), never by rebuilding a name.
    ///
    /// Not a separator that cannot appear in an identifier: an existing
    /// base keeps its `Label_property` names, `drop index` takes a bare
    /// identifier, and the full-text directory is `fulltext_<name>`.
    async fn free_name(&self, label: &str, property: &str, index_type: &IndexType) -> String {
        let indexes = self.indexes.read().await;
        let metadata = self.metadata.read().await;
        let taken = |n: &str| indexes.contains_key(n) || metadata.contains_key(n);
        let base = format!("{label}_{property}");
        if !taken(&base) {
            return base;
        }
        let typed = format!("{base}_{}", index_type.suffix());
        if !taken(&typed) {
            return typed;
        }
        (2..).map(|i| format!("{typed}_{i}")).find(|n| !taken(n)).expect("an unbounded range has a free name")
    }

    /// The index on `label.property` and its type, `(label, property, type)`
    /// being an index's identity: the equality index if there is one, else
    /// the full-text one. `None` without either. A taxonomy index is not
    /// returned: its "property" is an edge type.
    ///
    /// Until 0.11.12 this rebuilt the name `<Label>_<property>` and returned
    /// whatever index had it, so a full-text index came back to callers that
    /// meant equality, and `Doc_a.b` answered for `Doc.a_b`. Prefer
    /// [`Self::find_equality_index`] or [`Self::find_fulltext_index`].
    pub async fn find_index(&self, label: &str, property: &str) -> Option<String> {
        match self.find_equality_index(label, property).await {
            Some(name) => Some(name),
            None => self.find_fulltext_index(label, property).await,
        }
    }

    /// The index an equality on `label.property` uses: hash, else btree.
    pub async fn find_equality_index(&self, label: &str, property: &str) -> Option<String> {
        let metadata = self.metadata.read().await;
        [IndexType::Hash, IndexType::BTree].iter().find_map(|ty| {
            metadata
                .values()
                .find(|m| m.label == label && m.property == property && &m.index_type == ty)
                .map(|m| m.name.clone())
        })
    }

    /// The full-text index on `label.property`, if any.
    pub async fn find_fulltext_index(&self, label: &str, property: &str) -> Option<String> {
        let metadata = self.metadata.read().await;
        metadata
            .values()
            .find(|m| m.label == label && m.property == property && m.index_type == IndexType::FullText)
            .map(|m| m.name.clone())
    }

    /// Every index a write to a node of `label` keeps up to date, as
    /// `(name, property)`: all of them but taxonomies, which follow edges.
    /// A property can have several (an equality and a full-text index), and
    /// each must see every write, or one goes stale without an error.
    pub(crate) async fn maintained_for_label(&self, label: &str) -> Vec<(String, String)> {
        let metadata = self.metadata.read().await;
        let mut out: Vec<(String, String)> = metadata
            .values()
            .filter(|m| m.label == label && m.index_type != IndexType::Taxonomy)
            .map(|m| (m.name.clone(), m.property.clone()))
            .collect();
        out.sort();
        out
    }

    /// Return a cloned snapshot of the first [`TaxonomyIndex`] found, for
    /// synchronous use in query evaluation (e.g. `instanceOf` / `subClassOf`).
    ///
    /// Uses `try_read()` to avoid blocking; returns `None` if no taxonomy index
    /// exists or if the lock is momentarily contended.
    pub fn get_taxonomy_sync(&self) -> Option<TaxonomyIndex> {
        let indexes = self.indexes.try_read().ok()?;
        for index in indexes.values() {
            if let Some(tax) = index.as_taxonomy() {
                return Some(tax.clone());
            }
        }
        None
    }

    /// Return a cloned [`TaxonomyIndex`] if one exists, or an empty one if not.
    ///
    /// Used by `Graph::import_turtle()` to obtain a mutable taxonomy to update
    /// during import, before calling [`set_taxonomy`] to persist the result.
    pub fn get_or_create_taxonomy(&self) -> TaxonomyIndex {
        self.get_taxonomy_sync().unwrap_or_default()
    }

    /// Store (or replace) the given [`TaxonomyIndex`] in the manager under the
    /// reserved key `"_taxonomy"`.
    ///
    /// This does not persist metadata to disk — taxonomy content is rebuilt from
    /// graph data on startup via `load_indices`.
    pub async fn set_taxonomy(&self, taxonomy: TaxonomyIndex) {
        let mut indexes = self.indexes.write().await;
        indexes.insert("_taxonomy".to_string(), Box::new(taxonomy));
    }
}


/// Catalog entry with the names of the unique indexes (JSON list).
const META_UNIQUE_INDEXES: &str = "unique_indexes";

pub(crate) async fn load_unique_names(storage: &crate::storage::Storage) -> Result<Vec<String>> {
    match storage.get_meta_bytes(META_UNIQUE_INDEXES).await? {
        None => Ok(Vec::new()),
        Some(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
            crate::error::NopalError::serialization(format!("unique index catalog: {e}"))
        }),
    }
}

pub(crate) async fn save_unique_names(storage: &crate::storage::Storage, names: &[String]) -> Result<()> {
    let bytes = serde_json::to_vec(names)
        .map_err(|e| crate::error::NopalError::serialization(format!("unique index catalog: {e}")))?;
    storage.put_meta_bytes(META_UNIQUE_INDEXES, &bytes).await?;
    // The catalog is not under the WAL: without a flush the change waits
    // for the engine's next durable commit, and a crash before it would
    // undo a `create_unique_index` that already returned (#496).
    storage.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_index_manager_create() {
        let manager = IndexManager::new(None);

        // Create hash index
        let index_name = manager.create_index("Person", "name", IndexType::Hash)
            .await
            .unwrap();

        assert_eq!(index_name, "Person_name");

        // Verify metadata
        let meta = manager.get_metadata(&index_name).await.unwrap();
        assert_eq!(meta.label, "Person");
        assert_eq!(meta.property, "name");
        assert_eq!(meta.index_type, IndexType::Hash);
    }

    #[tokio::test]
    async fn test_index_manager_duplicate() {
        let manager = IndexManager::new(None);

        manager.create_index("Person", "name", IndexType::Hash)
            .await
            .unwrap();

        // Try to create duplicate
        let result = manager.create_index("Person", "name", IndexType::Hash).await;
        assert!(result.is_err());
    }
}
