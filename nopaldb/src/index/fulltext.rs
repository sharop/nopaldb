// src/index/fulltext.rs
//
// Full-text search index using Tantivy

use crate::error::{NopalError, Result};
use crate::index::analyzer::FullTextAnalyzer;
use crate::types::{NodeId, PropertyValue};
use crate::index::{Index, IndexQuery};
use tantivy::*;
use tantivy::schema::*;
use tantivy::query::{BooleanQuery, BoostQuery, Occur, Query, QueryParser, TermSetQuery};
use tantivy::collector::TopDocs;
use tantivy::tokenizer::{
    AsciiFoldingFilter, Language, LowerCaser, RemoveLongFilter, SimpleTokenizer, Stemmer, StopWordFilter, TextAnalyzer,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// File next to the tantivy directory that records the index's analyzer.
///
/// Why a sidecar and not a field in `IndexMetadata`: the metadata file is
/// bincode (not self-describing) and a metadata that fails to load is
/// swallowed into "start with no indexes" (`IndexManager::load_indices`).
/// Adding a field there would silently delete every index of every existing
/// database on upgrade. A file that lives with the directory it describes
/// costs nothing to read and its absence means "default", which is what every
/// index created before 0.5.13 is.
pub const ANALYZER_FILE: &str = "analyzer.json";

/// Hits a plain `query`/`query_scored` returns: the cap every full-text
/// query had before `query_scored_top` existed.
pub const QUERY_DEFAULT_LIMIT: usize = 1000;

/// Full-text search index powered by Tantivy
pub struct FullTextIndex {
    index: tantivy::Index,
    reader: IndexReader,
    writer: Option<IndexWriter>,
    node_id_field: Field,
    content_field: Field,
    analyzer: FullTextAnalyzer,
    /// Cambios en el writer que todavía no se commitearon. `insert` y
    /// `remove` solo los acumulan; [`Index::flush`] los publica en UN commit
    /// (#178). Ver la nota en `insert`.
    pending: bool,
}

impl FullTextIndex {
    /// Create a new full-text index with the default analyzer (tantivy's
    /// `default` tokenizer, as every index before 0.5.13).
    pub fn new(path: Option<String>) -> Result<Self> {
        Self::with_analyzer(path, FullTextAnalyzer::default())
    }

    /// Create a new full-text index whose documents and queries go through
    /// `analyzer`. With a `path`, the analyzer is recorded in
    /// [`ANALYZER_FILE`] so [`Self::open_existing`] rebuilds the same chain.
    pub fn with_analyzer(path: Option<String>, analyzer: FullTextAnalyzer) -> Result<Self> {
        analyzer.validate()?;
        if let Some(p) = &path {
            std::fs::create_dir_all(p)
                .map_err(|e| NopalError::index_error(format!("Failed to create index directory: {}", e)))?;
            let bytes = serde_json::to_vec_pretty(&analyzer)
                .map_err(|e| NopalError::index_error(format!("Failed to encode analyzer: {}", e)))?;
            std::fs::write(Path::new(p).join(ANALYZER_FILE), bytes)
                .map_err(|e| NopalError::index_error(format!("Failed to write {}: {}", ANALYZER_FILE, e)))?;
        }
        Self::open(path, analyzer)
    }

    /// Open the index stored at `path`, with the analyzer it was created with
    /// (default when there is no [`ANALYZER_FILE`]: the index predates 0.5.13).
    pub fn open_existing(path: String) -> Result<Self> {
        let analyzer = Self::read_analyzer(Path::new(&path))?.unwrap_or_default();
        Self::open(Some(path), analyzer)
    }

    /// The analyzer recorded for the index at `path`, if any.
    pub fn read_analyzer(path: &Path) -> Result<Option<FullTextAnalyzer>> {
        let file = path.join(ANALYZER_FILE);
        if !file.exists() {
            return Ok(None);
        }
        let bytes = std::fs::read(&file)
            .map_err(|e| NopalError::index_error(format!("Failed to read {}: {}", file.display(), e)))?;
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| NopalError::index_error(format!("{} is not a valid analyzer: {}", file.display(), e)))
    }

    /// The analyzer this index tokenizes with.
    pub fn analyzer(&self) -> &FullTextAnalyzer {
        &self.analyzer
    }

    fn open(path: Option<String>, analyzer: FullTextAnalyzer) -> Result<Self> {
        // Build schema. The `content` field names its tokenizer explicitly;
        // for the default analyzer that name is tantivy's own `default`, so
        // the schema is identical to what earlier versions wrote and an old
        // directory opens unchanged.
        let mut schema_builder = Schema::builder();

        let node_id_field = schema_builder.add_text_field("node_id", STRING | STORED);
        let content_options = TextOptions::default().set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer(&analyzer.tokenizer_name())
                .set_index_option(IndexRecordOption::WithFreqsAndPositions),
        );
        let content_field = schema_builder.add_text_field("content", content_options);

        let schema = schema_builder.build();

        // Create or open the index. `create_in_dir` fails if a tantivy index
        // already exists on disk, which broke reopening a persisted database
        // (the index is rebuilt from metadata on every open). `open_or_create`
        // opens the existing index when present and creates it otherwise.
        let index = if let Some(path) = path {
            let path = PathBuf::from(path);
            std::fs::create_dir_all(&path)
                .map_err(|e| NopalError::index_error(format!("Failed to create index directory: {}", e)))?;
            let dir = tantivy::directory::MmapDirectory::open(&path)
                .map_err(|e| NopalError::index_error(format!("Failed to open index directory: {}", e)))?;
            tantivy::Index::open_or_create(dir, schema.clone()).map_err(|e| {
                NopalError::index_error(format!(
                    "Failed to open or create index: {}. If the analyzer changed, drop the index and create it again: \
                     the tokens on disk were produced by the previous analyzer",
                    e
                ))
            })?
        } else {
            tantivy::Index::create_in_ram(schema.clone())
        };

        // The analyzer must be registered on the index before anything reads
        // or writes: `QueryParser::for_index` resolves the field's tokenizer
        // from here, which is what makes a query analyzed exactly like the
        // documents without a second code path.
        if !analyzer.is_default() {
            index.tokenizers().register(&analyzer.tokenizer_name(), build_text_analyzer(&analyzer)?);
        }

        // Reload is manual: `commit` reloads the reader right after writing,
        // and this writer is the only one. `OnCommitWithDelay` was discarded:
        // it spawns a thread that opens `meta.json` every 500 ms, and on
        // Windows the commit, which replaces `meta.json` with a rename, fails
        // with "Access is denied (os error 5)" when it finds the file open.
        let reader = index.reader_builder()
            .reload_policy(tantivy::ReloadPolicy::Manual)
            .try_into()
            .map_err(|e| NopalError::index_error(format!("Failed to create reader: {}", e)))?;

        // Create writer (50MB heap)
        let writer = index.writer(50_000_000)
            .map_err(|e| NopalError::index_error(format!("Failed to create writer: {}", e)))?;

        Ok(FullTextIndex {
            index,
            reader,
            writer: Some(writer),
            node_id_field,
            content_field,
            analyzer,
            pending: false,
        })
    }

    /// Commit pending changes
    fn commit(&mut self) -> Result<()> {
        if let Some(writer) = &mut self.writer {
            writer.commit()
                .map_err(|e| NopalError::index_error(format!("Failed to commit: {}", e)))?;
            // Reload reader so queries see the committed documents immediately
            self.reader.reload()
                .map_err(|e| NopalError::index_error(format!("Failed to reload reader: {}", e)))?;
        }
        self.pending = false;
        Ok(())
    }
}

/// `text` as words with no query syntax: every character that is not a
/// letter or a digit becomes a space, and the text is lowercased so `AND`,
/// `OR` and `NOT` are words, not operators. The analyzers split on those
/// characters and lowercase anyway, so the terms are the ones the text has.
fn plain_words(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .to_lowercase()
}

impl FullTextIndex {
    /// Parse the text of a `FullText` query against the content field.
    ///
    /// Valid tantivy syntax is a query (`salsa AND "mole negro"`). Text that
    /// is not, such as a question in natural language (`the chef's mother`:
    /// the apostrophe opens a phrase), is searched as plain words: until #377
    /// it was a syntax error, 31% of the questions of 2WikiMultiHopQA.
    /// `parse_query_lenient` was discarded: on natural text it reads the
    /// operators and drops words without saying (`… AND OR NOT house?`
    /// excludes `house`).
    fn parse_text_query(&self, query: &IndexQuery) -> Result<Box<dyn Query>> {
        let query_text = match query {
            IndexQuery::FullText(text) => text,
            _ => return Err(NopalError::index_error(
                "Full-text index only supports full-text queries".to_string()
            )),
        };
        let query_parser = QueryParser::for_index(&self.index, vec![self.content_field]);
        query_parser
            .parse_query(query_text)
            .or_else(|_| query_parser.parse_query(&plain_words(query_text)))
            .map_err(|e| NopalError::index_error(format!("Failed to parse query: {}", e)))
    }

    /// Run `query`, keep the top `limit` by score and read each hit's stored
    /// `node_id`. Shared by the global and the allowed-set queries so the two
    /// cannot diverge in how they rank or decode a hit.
    fn collect_top(&self, query: &dyn Query, limit: usize) -> Result<Vec<(NodeId, Option<f32>)>> {
        let searcher = self.reader.searcher();
        let top_docs = searcher.search(query, &TopDocs::with_limit(limit.max(1)).order_by_score())
            .map_err(|e| NopalError::index_error(format!("Search failed: {}", e)))?;

        let mut node_ids = Vec::with_capacity(top_docs.len());
        for (score, doc_address) in top_docs {
            let retrieved_doc = searcher.doc::<tantivy::TantivyDocument>(doc_address)
                .map_err(|e| NopalError::index_error(format!("Failed to retrieve document: {}", e)))?;
            // Solo hay un valor de node_id por documento.
            for field_value in retrieved_doc.get_all(self.node_id_field) {
                if let Some(text) = field_value.as_str()
                    && let Ok(node_id) = uuid::Uuid::parse_str(text) {
                        node_ids.push((node_id, Some(score)));
                        break;
                }
            }
        }
        Ok(node_ids)
    }
}

impl Index for FullTextIndex {
    fn insert(&mut self, value: PropertyValue, node_id: NodeId) -> Result<()> {
        // Only index string values
        let text = match value {
            PropertyValue::String(s) => s,
            _ => return Err(NopalError::index_error(
                "Full-text index only supports string values".to_string()
            )),
        };

        if let Some(writer) = &mut self.writer {
            // Un nodo tiene UN documento en este índice: el índice es por
            // (label, propiedad), así que hay un solo valor por nodo — y
            // `remove` ya borra por node_id ignorando el valor, es decir, ya
            // trata el documento como identificado por el nodo.
            //
            // Sin este delete previo, reindexar un nodo (re-ingesta de la
            // misma fuente, corrección de un texto) AÑADE un segundo
            // documento: el texto viejo sigue matcheando y el índice crece
            // sin techo. El delete y el add se publican en el mismo commit
            // (el siguiente `flush`), así que una consulta nunca ve los dos.
            let term = Term::from_field_text(self.node_id_field, &node_id.to_string());
            writer.delete_term(term);

            // Create document using tantivy's doc! macro
            let doc = doc!(
                self.node_id_field => node_id.to_string(),
                self.content_field => text
            );

            writer.add_document(doc)
                .map_err(|e| NopalError::index_error(format!("Failed to add document: {}", e)))?;

            // Sin commit aquí (#178): cada commit de tantivy hace fsync y
            // crea un segmento, y con uno por documento poblar 10k nodos
            // tardaba 16 min y CADA `open` (que reconstruye el índice)
            // 20 min. Quien escribe llama `flush` al terminar su lote: el
            // applier al cerrar cada lote, `create_index` y el rebuild al
            // abrir al terminar de poblar. El fsync por documento no
            // compraba durabilidad: este directorio se reconstruye desde
            // storage en cada `open`.
            self.pending = true;
        }

        Ok(())
    }

    fn remove(&mut self, _value: &PropertyValue, node_id: NodeId) -> Result<()> {
        if let Some(writer) = &mut self.writer {
            let term = Term::from_field_text(self.node_id_field, &node_id.to_string());
            writer.delete_term(term);
            // Mismo contrato que `insert`: se publica en el próximo `flush`.
            // Un remove + insert del mismo nodo (sobrescritura de su texto)
            // van así en un solo commit, sin un instante en que una consulta
            // no lo encuentre por ninguno de los dos textos.
            self.pending = true;
        }
        Ok(())
    }

    /// One document per node: `insert` deletes by node id and adds.
    fn replaces_on_insert(&self) -> bool {
        true
    }

    fn flush(&mut self) -> Result<()> {
        if self.pending {
            self.commit()?;
        }
        Ok(())
    }

    /// Commit what is pending and **join tantivy's merge threads**, consuming
    /// the writer: when this returns, no thread of this index writes to its
    /// directory any more. Dropping the writer would not do it (tantivy's
    /// `Drop` leaves the merges running, by design); only
    /// `wait_merging_threads` does. Terminal: a later `insert` finds no
    /// writer and is dropped, like after `clear` on a closed index; the graph
    /// that owns this index is closing anyway.
    fn close(&mut self) -> Result<()> {
        self.flush()?;
        if let Some(writer) = self.writer.take() {
            writer.wait_merging_threads()
                .map_err(|e| NopalError::index_error(format!("Failed to join merge threads: {}", e)))?;
        }
        Ok(())
    }

    fn query(&self, query: &IndexQuery) -> Result<Vec<NodeId>> {
        Ok(self
            .query_scored(query)?
            .into_iter()
            .map(|(id, _)| id)
            .collect())
    }

    /// Igual que `query`, conservando el score BM25 que tantivy ya calcula.
    ///
    /// El ranking se ordenaba por score y luego se tiraba el número, así que
    /// quien quisiera saber POR QUÉ un documento quedó arriba tenía que
    /// reconstruirlo por fuera. `query` delega aquí para que no existan dos
    /// recorridos del índice que puedan divergir.
    fn query_scored(&self, query: &IndexQuery) -> Result<Vec<(NodeId, Option<f32>)>> {
        self.query_scored_top(query, QUERY_DEFAULT_LIMIT)
    }

    /// Top `limit` hits by BM25. Tantivy collects only `limit` documents and
    /// only those get their stored `node_id` read, so asking for 40 instead of
    /// 1000 is what takes a hybrid search at 100k chunks from ~2 ms to the
    /// cost of the 40 (#174).
    fn query_scored_top(&self, query: &IndexQuery, limit: usize) -> Result<Vec<(NodeId, Option<f32>)>> {
        let query = self.parse_text_query(query)?;
        self.collect_top(&*query, limit)
    }

    /// Top `limit` hits by BM25 **among `allowed` only** (#213).
    ///
    /// The node ids are sent to tantivy as a `TermSetQuery` over the
    /// `node_id` field (indexed as one exact token, so no schema change) and
    /// AND-ed with the text query: tantivy scores just the allowed documents
    /// that match, and a selective filter can no longer lose a hit behind
    /// the global top-N. The set clause is wrapped in a `BoostQuery(0.0)`
    /// because a `TermSetQuery` scores every hit with a constant 1.0
    /// (`AutomatonWeight` → `ConstScorer`); with the boost at zero the sum of
    /// the boolean query is the BM25 of the text clause alone, so a hit gets
    /// the same score here as in `query_scored_top` — the IDF is index-wide
    /// in both.
    ///
    /// Cost is proportional to `allowed.len()` (one term lookup each), not to
    /// the number of documents that contain the text, which is why the hybrid
    /// planner takes this path for small sets and keeps the global top-N for
    /// large ones.
    fn query_scored_in(
        &self,
        query: &IndexQuery,
        allowed: &HashSet<NodeId>,
        limit: usize,
    ) -> Result<Vec<(NodeId, Option<f32>)>> {
        if allowed.is_empty() {
            return Ok(Vec::new());
        }
        let text = self.parse_text_query(query)?;
        let terms = allowed
            .iter()
            .map(|id| Term::from_field_text(self.node_id_field, &id.to_string()));
        let set: Box<dyn Query> = Box::new(BoostQuery::new(Box::new(TermSetQuery::new(terms)), 0.0));
        let query = BooleanQuery::new(vec![(Occur::Must, text), (Occur::Must, set)]);
        self.collect_top(&query, limit)
    }

    fn clear(&mut self) -> Result<()> {
        if let Some(writer) = &mut self.writer {
            writer.delete_all_documents()
                .map_err(|e| NopalError::index_error(format!("Failed to clear: {}", e)))?;
            self.commit()?;
        }
        Ok(())
    }

    fn size(&self) -> usize {
        let searcher = self.reader.searcher();
        searcher.num_docs() as usize
    }

    fn fulltext_analyzer(&self) -> Option<&FullTextAnalyzer> {
        Some(&self.analyzer)
    }
}

/// tantivy's `Language` for one of [`FullTextAnalyzer::LANGUAGES`].
fn language_of(name: &str) -> Result<Language> {
    Ok(match name {
        "arabic" => Language::Arabic,
        "danish" => Language::Danish,
        "dutch" => Language::Dutch,
        "english" => Language::English,
        "finnish" => Language::Finnish,
        "french" => Language::French,
        "german" => Language::German,
        "greek" => Language::Greek,
        "hungarian" => Language::Hungarian,
        "italian" => Language::Italian,
        "norwegian" => Language::Norwegian,
        "portuguese" => Language::Portuguese,
        "romanian" => Language::Romanian,
        "russian" => Language::Russian,
        "spanish" => Language::Spanish,
        "swedish" => Language::Swedish,
        "tamil" => Language::Tamil,
        "turkish" => Language::Turkish,
        other => return Err(NopalError::index_error(format!("full-text analyzer: unknown language `{other}`"))),
    })
}

/// Build the tantivy chain for `analyzer`. Only called for non-default
/// analyzers; the default keeps tantivy's built-in `default`.
///
/// Order matters and was chosen for the accent case:
/// tokenize → drop long tokens → lowercase → **stop words** → **fold accents**
/// → **stem**. Stop words go before folding because tantivy's lists carry the
/// accented forms (`más`, `él`, `está`): folded first, they would slip through.
/// Folding goes before stemming, not after, because the Snowball stemmers key
/// on accented suffixes (`-ción`): stemming `clasificación` and the unaccented
/// `clasificacion` the user typed gives two different stems, and the query
/// misses. Folding both first makes document and query identical before the
/// stemmer sees them, which is the property a search index needs; the stem
/// itself being a little less linguistic is not.
fn build_text_analyzer(analyzer: &FullTextAnalyzer) -> Result<TextAnalyzer> {
    let mut builder = TextAnalyzer::builder(SimpleTokenizer::default())
        .filter_dynamic(RemoveLongFilter::limit(40))
        .filter_dynamic(LowerCaser);
    let language = analyzer.language.as_deref().map(language_of).transpose()?;
    if analyzer.stopwords {
        let lang = language.ok_or_else(|| {
            NopalError::index_error("full-text analyzer: stopwords need a language".to_string())
        })?;
        let filter = StopWordFilter::new(lang).ok_or_else(|| {
            NopalError::index_error(format!(
                "full-text analyzer: tantivy has no stop-word list for `{}`",
                analyzer.language.as_deref().unwrap_or_default()
            ))
        })?;
        builder = builder.filter_dynamic(filter);
    }
    if analyzer.ascii_folding {
        builder = builder.filter_dynamic(AsciiFoldingFilter);
    }
    if analyzer.stemming {
        let lang = language.ok_or_else(|| {
            NopalError::index_error("full-text analyzer: stemming needs a language".to_string())
        })?;
        builder = builder.filter_dynamic(Stemmer::new(lang));
    }
    Ok(builder.build())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fulltext_index_basic() {
        let mut index = FullTextIndex::new(None).unwrap();

        let node1 = uuid::Uuid::new_v4();
        let node2 = uuid::Uuid::new_v4();
        let node3 = uuid::Uuid::new_v4();

        // Insert documents
        index.insert(
            PropertyValue::String("fraud detection in financial networks".to_string()),
            node1
        ).unwrap();

        index.insert(
            PropertyValue::String("machine learning for anomaly detection".to_string()),
            node2
        ).unwrap();

        index.insert(
            PropertyValue::String("harbor cay investigation".to_string()),
            node3
        ).unwrap();

        // Search — Tantivy uses OR by default for multi-word queries
        // "fraud detection" matches docs containing "fraud" OR "detection"
        index.flush().unwrap();
        let results = index.query(&IndexQuery::FullText("fraud detection".to_string())).unwrap();
        assert_eq!(results.len(), 2); // Both doc1 (fraud detection) and doc2 (anomaly detection)
        assert!(results.contains(&node1));
        assert!(results.contains(&node2));

        // Single word search
        index.flush().unwrap();
        let results = index.query(&IndexQuery::FullText("detection".to_string())).unwrap();
        assert_eq!(results.len(), 2); // Both fraud detection and anomaly detection

        // Use AND for exact phrase matching: +fraud +detection
        index.flush().unwrap();
        let results = index.query(&IndexQuery::FullText("+fraud +detection".to_string())).unwrap();
        assert_eq!(results.len(), 1);
        assert!(results.contains(&node1));

        index.flush().unwrap();

        let results = index.query(&IndexQuery::FullText("harbor".to_string())).unwrap();
        assert_eq!(results.len(), 1);
        assert!(results.contains(&node3));
    }

    #[test]
    fn test_fulltext_index_boolean() {
        let mut index = FullTextIndex::new(None).unwrap();

        let node1 = uuid::Uuid::new_v4();
        let node2 = uuid::Uuid::new_v4();

        index.insert(
            PropertyValue::String("fraud detection algorithms".to_string()),
            node1
        ).unwrap();

        index.insert(
            PropertyValue::String("fraud prevention systems".to_string()),
            node2
        ).unwrap();

        // Boolean AND
        index.flush().unwrap();
        let results = index.query(&IndexQuery::FullText("fraud AND detection".to_string())).unwrap();
        assert_eq!(results.len(), 1);
        assert!(results.contains(&node1));

        // Boolean OR
        index.flush().unwrap();
        let results = index.query(&IndexQuery::FullText("detection OR prevention".to_string())).unwrap();
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn test_fulltext_index_remove() {
        let mut index = FullTextIndex::new(None).unwrap();

        let node1 = uuid::Uuid::new_v4();
        let value = PropertyValue::String("test document".to_string());

        index.insert(value.clone(), node1).unwrap();

        index.flush().unwrap();

        let results = index.query(&IndexQuery::FullText("test".to_string())).unwrap();
        assert_eq!(results.len(), 1);

        // Remove
        index.remove(&value, node1).unwrap();

        index.flush().unwrap();

        let results = index.query(&IndexQuery::FullText("test".to_string())).unwrap();
        assert_eq!(results.len(), 0);
    }

    /// Reindexar un nodo REEMPLAZA su documento en vez de añadir otro.
    ///
    /// Se afirma sobre `size()` (los documentos que tantivy realmente guarda)
    /// y no sobre `query()`: los llamadores de arriba deduplican por NodeId,
    /// así que una consulta devuelve un solo hit tenga el índice uno o cinco
    /// documentos — el crecimiento sería invisible hasta que el disco lo grite.
    #[test]
    fn reindexing_a_node_replaces_its_document() {
        let mut index = FullTextIndex::new(None).unwrap();
        let node = uuid::Uuid::new_v4();

        for i in 0..5 {
            index
                .insert(PropertyValue::String(format!("revision {i} del texto")), node)
                .unwrap();
            index.flush().unwrap();
            assert_eq!(index.size(), 1, "tras {} escrituras debe haber 1 documento", i + 1);
        }

        // Solo la última revisión matchea.
        assert_eq!(
            index.query(&IndexQuery::FullText("4".to_string())).unwrap().len(),
            1
        );
        assert_eq!(
            index.query(&IndexQuery::FullText("0".to_string())).unwrap().len(),
            0,
            "el texto de una revisión anterior no puede seguir matcheando"
        );
    }

    /// Dos nodos distintos conviven: el delete previo del reindexado borra por
    /// node_id, así que no puede llevarse por delante el documento de otro.
    #[test]
    fn reindexing_one_node_does_not_touch_another() {
        let mut index = FullTextIndex::new(None).unwrap();
        let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());

        index.insert(PropertyValue::String("alfa comun".into()), a).unwrap();
        index.insert(PropertyValue::String("beta comun".into()), b).unwrap();
        index.insert(PropertyValue::String("gamma comun".into()), a).unwrap();
        index.flush().unwrap();

        assert_eq!(index.size(), 2, "un documento por nodo");
        assert_eq!(
            index.query(&IndexQuery::FullText("comun".to_string())).unwrap().len(),
            2
        );
        assert_eq!(
            index.query(&IndexQuery::FullText("beta".to_string())).unwrap(),
            vec![b],
            "el documento del otro nodo sigue intacto"
        );
    }

    /// Sin `flush` nada es visible; con UN `flush` se publica todo el lote,
    /// en un solo commit (#178).
    #[test]
    fn writes_are_published_by_flush_in_one_commit() {
        let mut index = FullTextIndex::new(None).unwrap();
        let ids: Vec<NodeId> = (0..200).map(|_| uuid::Uuid::new_v4()).collect();
        for id in &ids {
            index.insert(PropertyValue::String("nopal maguey".into()), *id).unwrap();
        }
        assert_eq!(index.size(), 0, "antes del flush no hay nada publicado");
        index.flush().unwrap();
        assert_eq!(index.size(), 200);
        // Un commit deja como mucho un segmento por hilo de indexación del
        // writer (tantivy usa hasta 8); con un commit por documento serían
        // del orden de 200 antes de los merges.
        let segments = index.reader.searcher().segment_readers().len();
        assert!(segments <= 8, "un lote = un commit, pero hay {segments} segmentos");
        // Un flush sin cambios no hace nada (ni commit ni segmento nuevo).
        index.flush().unwrap();
        assert_eq!(index.reader.searcher().segment_readers().len(), segments);
    }

    /// `close` deja el directorio quieto: tras varios commits tantivy arranca
    /// merges en hilos propios que escribían segmentos DESPUÉS de que
    /// `Graph::close` retornara (quien borraba el directorio justo después
    /// fallaba con "Directory not empty"). `close` los espera; el listado del
    /// directorio justo después y un rato más tarde es el mismo.
    #[test]
    fn close_waits_for_the_merge_threads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap().to_string();
        let mut index = FullTextIndex::new(Some(path.clone())).unwrap();
        // Doce commits = doce lotes de segmentos: más que los 8 a partir de
        // los que la política de merge de tantivy junta segmentos.
        for round in 0..12u32 {
            for i in 0..50u32 {
                let text = format!("nopal riego goteo lote {round} fila {i}");
                index.insert(PropertyValue::String(text), uuid::Uuid::new_v4()).unwrap();
            }
            index.flush().unwrap();
        }
        index.close().unwrap();
        assert!(index.writer.is_none(), "close consume el writer");
        let listing = || {
            let mut names: Vec<String> = std::fs::read_dir(&path)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        let right_after = listing();
        std::thread::sleep(std::time::Duration::from_millis(700));
        assert_eq!(listing(), right_after, "nada escribe en el índice después de close");
        // Y lo escrito sigue siendo legible por quien reabra.
        assert_eq!(index.size(), 600);
        drop(index);
        let reopened = FullTextIndex::open_existing(path).unwrap();
        assert_eq!(reopened.size(), 600);
    }

    /// Un índice en disco no lanza el hilo de tantivy que vigila
    /// `meta.json` (`ReloadPolicy::OnCommitWithDelay`). Ese hilo lo abre cada
    /// 500 ms, y en Windows el commit, que reemplaza `meta.json` con un
    /// rename, falla con "Access is denied (os error 5)" si lo pilla abierto:
    /// un test distinto fallaba al azar en la CI de Windows. El nombre del
    /// hilo se lee en `/proc`, por eso la guardia corre en Linux; el hilo es
    /// el mismo en todos los sistemas.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_index_on_disk_does_not_watch_its_meta_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = FullTextIndex::new(Some(dir.path().to_string_lossy().into_owned())).unwrap();
        index.insert(PropertyValue::String("nopal".to_string()), uuid::Uuid::new_v4()).unwrap();
        index.flush().unwrap();
        // `comm` se trunca a 15 bytes: "thread-tantivy-meta-file-watcher"
        // queda en "thread-tantivy-" (los hilos de indexado son "thrd-…").
        let watchers: Vec<_> = std::fs::read_dir("/proc/self/task")
            .unwrap()
            .filter_map(|t| std::fs::read_to_string(t.ok()?.path().join("comm")).ok())
            .filter(|name| name.trim_end() == "thread-tantivy-")
            .collect();
        assert!(watchers.is_empty(), "hilos que vigilan meta.json: {}", watchers.len());
        index.close().unwrap();
    }

    /// Varias revisiones del mismo nodo DENTRO de un lote dejan un solo
    /// documento: el delete de cada `insert` alcanza a los add anteriores del
    /// mismo lote, no solo a lo ya commiteado.
    #[test]
    fn reindexing_within_one_batch_keeps_one_document() {
        let mut index = FullTextIndex::new(None).unwrap();
        let node = uuid::Uuid::new_v4();
        for i in 0..5 {
            index.insert(PropertyValue::String(format!("revision {i} del texto")), node).unwrap();
        }
        index.flush().unwrap();
        assert_eq!(index.size(), 1);
        assert_eq!(index.query(&IndexQuery::FullText("4".to_string())).unwrap(), vec![node]);
        assert!(index.query(&IndexQuery::FullText("0".to_string())).unwrap().is_empty());
    }

    /// Remove + insert del mismo nodo en un lote: tras el flush el nodo está
    /// con el texto nuevo, y el viejo ya no matchea.
    #[test]
    fn remove_then_insert_in_one_batch_replaces_the_text() {
        let mut index = FullTextIndex::new(None).unwrap();
        let node = uuid::Uuid::new_v4();
        index.insert(PropertyValue::String("alfa".into()), node).unwrap();
        index.flush().unwrap();
        index.remove(&PropertyValue::String("alfa".into()), node).unwrap();
        index.insert(PropertyValue::String("beta".into()), node).unwrap();
        // Antes del flush la consulta sigue viendo el estado commiteado.
        assert_eq!(index.query(&IndexQuery::FullText("alfa".to_string())).unwrap(), vec![node]);
        index.flush().unwrap();
        assert!(index.query(&IndexQuery::FullText("alfa".to_string())).unwrap().is_empty());
        assert_eq!(index.query(&IndexQuery::FullText("beta".to_string())).unwrap(), vec![node]);
    }

    /// `query_scored_top(limit)` es el prefijo de `query_scored`: mismos
    /// documentos, mismo orden, mismos scores (#174). Con textos de longitud
    /// distinta los scores BM25 difieren, así que el orden importa.
    #[test]
    fn query_scored_top_is_the_prefix_of_query_scored() {
        let mut index = FullTextIndex::new(None).unwrap();
        for i in 0..300 {
            let text = format!("nopal {}", "relleno ".repeat(i % 37));
            index.insert(PropertyValue::String(text), uuid::Uuid::new_v4()).unwrap();
        }
        index.flush().unwrap();
        let q = IndexQuery::FullText("nopal".to_string());
        let all = index.query_scored(&q).unwrap();
        assert_eq!(all.len(), 300);
        for limit in [1, 7, 40, 299, 300, 5000] {
            let top = index.query_scored_top(&q, limit).unwrap();
            assert_eq!(top, all[..limit.min(300)].to_vec(), "limit {limit}");
        }
    }

    /// `query_scored_in` devuelve los permitidos que matchean, en orden BM25
    /// y con el MISMO score que tendrían en la consulta global (#213): el
    /// `TermSetQuery` va con boost 0.0, así que no suma nada. Incluye el caso
    /// del reporte: un permitido detrás de más de 1000 ajenos por BM25.
    #[test]
    fn query_scored_in_ranks_only_the_allowed_with_global_scores() {
        let mut index = FullTextIndex::new(None).unwrap();
        // 1200 documentos con "nopal"; los permitidos son los más largos,
        // es decir, los de PEOR BM25: quedan fuera del top-1000 global.
        let mut allowed = HashSet::new();
        let mut all = Vec::new();
        for i in 0..1200 {
            let id = uuid::Uuid::new_v4();
            let text = format!("nopal {}", "relleno ".repeat(i % 50 + 1));
            if i % 50 == 49 {
                allowed.insert(id);
            }
            index.insert(PropertyValue::String(text), id).unwrap();
            all.push(id);
        }
        index.flush().unwrap();
        let q = IndexQuery::FullText("nopal".to_string());

        let global = index.query_scored_top(&q, 1200).unwrap();
        assert_eq!(global.len(), 1200);
        let expected: Vec<(NodeId, Option<f32>)> =
            global.iter().filter(|(id, _)| allowed.contains(id)).cloned().collect();
        assert_eq!(expected.len(), 24);
        // Todos los permitidos están detrás del puesto 1000 del ranking global.
        let first_allowed = global.iter().position(|(id, _)| allowed.contains(id)).unwrap();
        assert!(first_allowed >= 1000, "el fixture debe dejar a los permitidos fuera del top-1000, primero en {first_allowed}");

        let hits = index.query_scored_in(&q, &allowed, 100).unwrap();
        assert_eq!(hits, expected, "mismos documentos, mismo orden, mismos scores");
        assert_eq!(index.query_scored_in(&q, &allowed, 5).unwrap(), expected[..5].to_vec());

        // Conjunto vacío = nada; permitidos que no contienen el término = nada.
        assert!(index.query_scored_in(&q, &HashSet::new(), 10).unwrap().is_empty());
        let other = IndexQuery::FullText("maguey".to_string());
        assert!(index.query_scored_in(&other, &allowed, 10).unwrap().is_empty());
        // Ids que no están en el índice no rompen nada.
        let foreign: HashSet<NodeId> = (0..3).map(|_| uuid::Uuid::new_v4()).collect();
        assert!(index.query_scored_in(&q, &foreign, 10).unwrap().is_empty());
    }
}
