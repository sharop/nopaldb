# Type stubs for the native `nopaldb.nopaldb` extension module (PyO3).
# Kept in sync with src/python/*.rs. Verified against the built extension by
# python/scripts/check_stubs.py (mypy stubtest; type-only names live in
# python/scripts/stubtest_allowlist.txt).
import os
from typing import Any, Callable, ClassVar, Iterator, Literal, Optional, TypedDict, final, overload

__version__: str
__author__: str

# Property values accepted/returned across the API. Lists, tuples and dicts
# nest (a tuple is stored as a list); None is stored as null.
Property = str | int | float | bool | bytes | None | list["Property"] | tuple["Property", ...] | dict[str, "Property"]
Props = dict[str, Property]

# What `NqlResult.write` reports for a write statement.
class WriteResult(TypedDict):
    nodes_created: int
    edges_created: int
    nodes_deleted: int
    edges_deleted: int
    nodes_updated: int
    edges_updated: int
    properties_changed: int
    created_ids: list[str]
    nodes_unchanged: int    # upsert: found by its key, nothing to write
    matched_ids: list[str]  # upsert: ids found by their key (updated or unchanged)

# A node / an edge as every retrieval call returns them (get_node(s),
# neighbors, neighborhood, and the `hydrate` option of the searches).
class NodeDict(TypedDict):
    id: str
    label: str
    properties: Props

class EdgeDict(TypedDict):
    id: str
    source: str
    target: str
    type: str
    properties: Props

# What `neighborhood()` returns: seeds first in `nodes`; `edges` only between
# returned nodes; `depth` = minimum hop count per node id.
class NeighborhoodResult(TypedDict):
    nodes: list[NodeDict]
    edges: list[EdgeDict]
    depth: dict[str, int]
    score: dict[str, float]
    truncated: bool

# `Graph.shortest_path` (0.11.4): edges[i] joins nodes[i] and nodes[i + 1].
class PathResult(TypedDict):
    nodes: list[NodeDict]
    edges: list[EdgeDict]
    length: int

# `Graph.run_step` (0.11.16): one traversed edge, oriented from the source.
class StepEdge(TypedDict):
    source: str
    target: str
    edge: EdgeDict

class StepSource(TypedDict):
    source: str
    expanded: bool
    edges_passed: int
    edges_kept: int
    ids_unread: int

class StepResult(TypedDict):
    edges: list[StepEdge]
    targets: list[NodeDict]
    sources: list[StepSource]
    missing_sources: list[str]
    rejected_by_label: list[str]
    rejected_by_within: list[str]
    truncated: bool

# `Graph.probe` (0.11.16): one relation type in one direction around a set.
class ProbeRelation(TypedDict):
    type: str
    direction: Literal["out", "in"]
    edges: int
    sources: int
    neighbors: int
    neighbor_labels: dict[str, int]

class ProbeSource(TypedDict):
    source: str
    edges_read: int
    ids_unread: int

class ProbeResult(TypedDict):
    relations: list[ProbeRelation]
    sources: list[ProbeSource]
    missing_sources: list[str]
    truncated: bool

# `Graph.resolve_anchors`: a candidate entity, by BM25 among the candidates.
class Anchor(TypedDict):
    node_id: str
    text_score: float
    rank: int

class DiscardedAnchor(Anchor):
    reason: Literal["below_cutoff", "over_max_anchors"]

class AnchorReport(TypedDict):
    anchors: list[Anchor]
    discarded: list[DiscardedAnchor]
    # {"rule": "top", "n": 2} or {"rule": "relative" | "gap", "ratio": float}
    cutoff: dict[str, Any]
    text_index: str

# `Graph.structural_holes`: Burt's measures of one node.
class HoleScores(TypedDict):
    constraint: float
    effective_size: float
    efficiency: float

# A KNN hit with `hydrate=True`.
class KnnHit(TypedDict):
    node_id: str
    distance: float
    node: NodeDict | None

# What `BulkLoader.finish()` returns.
class BulkLoadStats(TypedDict):
    nodes: int
    edges: int
    duration_secs: float
    nodes_per_second: float

# ── get_stats() (#158) ─────────────────────────────────────────────
# One event of the progress callback: `phase` is a stable name
# ("wal_replay", "adjacency_rebuild", "index_load", "index_build",
# "property_index_rebuild", "bulk_load", "upsert_batch"); `total` is None
# when unknown up front (a bulk load) and equals `done` on the last event.
class ProgressEvent(TypedDict):
    phase: str
    done: int
    total: int | None

ProgressCallback = Callable[[ProgressEvent], object]

class GraphStats(TypedDict):
    total_nodes: int
    total_edges: int
    avg_degree: float
    nodes_per_label: dict[str, int]
    edges_per_type: dict[str, int]

class StorageStats(TypedDict):
    engine: str            # "redb" (the only engine since 0.8.0)
    profile: str           # "default" | "mobile" | "server"
    data_dir: str | None   # None in memory
    read_only: bool

class WalStats(TypedDict):
    bytes: int                          # what the next open would replay
    checkpoint_threshold_bytes: int     # 0 = manual and close() only
    checkpoints_this_session: int
    last_checkpoint_unix_ms: int | None
    direct_write_durability: str        # "process_crash" | "immediate"

class OpenPhasesMs(TypedDict):
    storage: int
    wal_replay: int
    adjacency: int
    indexes: int
    total: int

class RecoveryStats(TypedDict):
    wal_records_read: int
    operations_replayed: int
    uncommitted_txs_discarded: int
    crash_recovery: bool
    adjacency_rebuilt: bool
    open_ms: OpenPhasesMs

class IndexStats(TypedDict):
    name: str
    label: str
    property: str
    type: str              # "Hash" | "BTree" | "FullText" | "Taxonomy"
    unique: bool           # refuses writes that repeat a value (hash/btree)
    size: int
    analyzer: str | None   # full-text only: "default" or "spanish+stemming+…"

class HnswStats(TypedDict):
    model: str
    size: int
    tombstones: int
    dimension: int
    needs_rebuild: bool
    persisted: bool
    loaded_from_disk_ms: int | None

class GcAutoStats(TypedDict):
    interval_secs: int
    cutoff_timestamp: int  # logical clock; 2**64-1 = no logical limit
    min_age_ms: int | None
    min_versions_to_keep: int
    max_nodes_per_cycle: int
    dry_run: bool
    use_active_horizon: bool

class GcRunStats(TypedDict):
    unix_ms: int
    nodes_scanned: int
    versions_removed: int
    bytes_freed: int
    duration_ms: int
    dry_run: bool

class GcStats(TypedDict):
    auto_running: bool
    auto: GcAutoStats | None
    last_run: GcRunStats | None
    horizon: int  # logical ts; 0 = GC never removed anything

class Stats(TypedDict):
    graph: GraphStats
    storage: StorageStats
    wal: WalStats
    recovery: RecoveryStats
    indexes: list[IndexStats]
    hnsw: list[HnswStats]
    gc: GcStats
    # Deprecated flat keys of 0.6.x, kept one more minor. Strings, as before.
    total_nodes: str
    total_edges: str
    avg_degree: str
    storage_engine: str
    wal_bytes: str

@final
class Graph:
    # ── Construction ────────────────────────────────────────────────
    @staticmethod
    def open(path: str) -> "Graph": ...
    @staticmethod
    def open_with_profile(path: str, profile: str = "default") -> "Graph": ...
    # `engine` is "auto" (default) or "redb", the only engine since 0.8.0.
    # "sled", or opening a sled database from 0.5.x, raises with the migration
    # recipe (migrate with nopaldb 0.7: `pip install "nopaldb==0.7.*"`).
    # `on_progress` receives the phases of this open (WAL replay, rebuilds)
    # and stays registered for later long operations (see set_progress_callback).
    @staticmethod
    def open_with_options(
        path: str,
        engine: str = "auto",
        profile: str = "default",
        on_progress: ProgressCallback | None = None,
    ) -> "Graph": ...
    @staticmethod
    def in_memory() -> "Graph": ...
    @staticmethod
    def in_memory_with_profile(profile: str = "default") -> "Graph": ...
    @staticmethod
    def in_memory_with_options(engine: str = "auto", profile: str = "default") -> "Graph": ...
    # Copy a closed database directory to another engine with verification;
    # returns {"keyspaces": [{"name", "pairs", "bytes"}, ...], "verified": bool}.
    @staticmethod
    def migrate(src: str, dst: str, src_engine: str = "auto", dst_engine: str = "auto", profile: str = "default") -> dict[str, Any]: ...

    # ── Queries & transactions ──────────────────────────────────────
    # Statement universe (#494): within = [node ids], edge_ids = [edge ids],
    # edge_where = {"key": [values]} limit a query to that part of the graph
    # (an edge needs both ends inside). [] lets nothing through; None = no limit.
    # Since 0.11.17 algorithms run on the universe and hybrid / similar_to rank
    # inside it. Writes, ontology, in_community and knn_nodes raise RuntimeError.
    def execute_nql(
        self,
        query: str,
        within: Optional[list[str]] = None,
        edge_ids: Optional[list[str]] = None,
        edge_where: Optional[dict[str, list[Property]]] = None,
    ) -> "NqlResult": ...
    # Read-only Cypher (MATCH … WHERE … RETURN …) translated to NQL; see docs/CYPHER.md.
    def execute_cypher(self, query: str) -> "NqlResult": ...
    @staticmethod
    def cypher_to_nql(query: str) -> str: ...
    def begin_transaction(self, isolation: Optional[str] = None) -> "Transaction": ...

    # ── Retrieval: fetch by id, expand the neighbourhood (GraphRAG) ──
    # Point reads, no scan; a non-UUID string raises ValueError.
    def get_node(self, id: str) -> NodeDict | None: ...
    def get_nodes(self, ids: list[str]) -> list[NodeDict | None]: ...
    def get_edge(self, id: str) -> EdgeDict | None: ...
    def get_edges(self, ids: list[str]) -> list[EdgeDict | None]: ...
    # direction: "out" | "in" | "both"
    def neighbors(self, id: str, direction: str = "out", edge_types: Optional[list[str]] = None) -> list[NodeDict]: ...
    def degree(self, id: str, direction: str = "both") -> int: ...
    # BFS by node with global visited set; edges filtered by type before the
    # target is read; `max_nodes` caps the result (then truncated=True);
    # `max_edges_per_node` is the brake on super-nodes. rank="ppr" keeps the
    # nodes with the best Personalized PageRank score (seeded at `ids`) when
    # the neighbourhood does not fit in `max_nodes`; "score" has them.
    # Leiden communities (CPM) as {node_id: community}; options as NQL leiden(n, ...).
    def leiden(
        self,
        labels: Optional[list[str]] = None,
        edge_types: Optional[list[str]] = None,
        weight: Optional[str] = None,
        gamma: float = 0.1,
    ) -> dict[str, int]: ...
    def structural_holes(
        self,
        labels: Optional[list[str]] = None,
        edge_types: Optional[list[str]] = None,
        weight: Optional[str] = None,
    ) -> dict[str, HoleScores]: ...
    def leiden_hierarchy(
        self,
        labels: Optional[list[str]] = None,
        edge_types: Optional[list[str]] = None,
        weight: Optional[str] = None,
        gamma: float = 0.1,
        max_cluster_size: int = 10,
        resolution_factor: float = 2.0,
        max_levels: int = 8,
    ) -> list[dict[str, int]]: ...
    def materialize_communities(
        self,
        levels: list[dict[str, int]],
        partition: str = "leiden",
        min_jaccard: float = 0.5,
    ) -> dict[str, int]: ...
    def community_members(self, community_key: str, via: Optional[str] = None) -> list[str]: ...
    def community_fingerprint(self, community_key: str) -> str: ...
    def upsert_community_report(
        self,
        community_key: str,
        title: str,
        summary: str,
        rating: Optional[float] = None,
        vector: Optional[list[float]] = None,
        model: Optional[str] = None,
    ) -> tuple[str, str]: ...
    def stale_reports(self, partition: str = "leiden", level: Optional[int] = None) -> list[dict[str, Any]]: ...
    def neighborhood(
        self,
        ids: list[str],
        depth: int = 1,
        direction: str = "out",
        edge_types: Optional[list[str]] = None,
        labels: Optional[list[str]] = None,
        max_nodes: int = 1000,
        max_edges_per_node: Optional[int] = None,
        rank: str = "bfs",
        alpha: float = 0.15,
        iterations: int = 20,
        candidate_factor: int = 5,
        seed_weights: Optional[dict[str, float]] = None,
        within: Optional[list[str]] = None,
        edge_ids: Optional[list[str]] = None,
        edge_where: Optional[dict[str, list[Property]]] = None,
    ) -> NeighborhoodResult: ...
    def run_step(
        self,
        ids: list[str],
        edge_types: list[str],
        direction: str = "out",
        target_labels: Optional[list[str]] = None,
        within: Optional[list[str]] = None,
        edge_ids: Optional[list[str]] = None,
        edge_where: Optional[dict[str, list[Property]]] = None,
        max_targets: int = 1000,
        max_edges_per_node: Optional[int] = None,
    ) -> StepResult: ...
    def probe(
        self,
        ids: list[str],
        direction: str = "both",
        edge_ids: Optional[list[str]] = None,
        edge_where: Optional[dict[str, list[Property]]] = None,
        max_edges_per_node: Optional[int] = None,
        neighbor_labels: bool = False,
    ) -> ProbeResult: ...
    def shortest_path(
        self,
        a: str,
        b: str,
        edge_types: Optional[list[str]] = None,
        direction: str = "out",
        max_depth: Optional[int] = None,
        within: Optional[list[str]] = None,
        edge_ids: Optional[list[str]] = None,
        edge_where: Optional[dict[str, list[Property]]] = None,
    ) -> Optional[PathResult]: ...

    # ── Idempotent upsert (M1-4) ────────────────────────────────────
    def upsert(
        self,
        label: str,
        key: str,
        props: Props,
        vector: Optional[list[float]] = None,
        model: Optional[str] = None,
        links: Optional[list[dict[str, Any]]] = None,
    ) -> tuple[str, str]: ...
    def upsert_many(self, requests: list[dict[str, Any]]) -> list[tuple[str, str]]: ...
    def delete(self, label: str, key: str, value: Property) -> Optional[str]: ...
    def search_hybrid(
        self,
        text: Optional[str] = None,
        vector: Optional[list[float]] = None,
        model: Optional[str] = None,
        k: int = 10,
        ef: Optional[int] = None,
        label: Optional[str] = None,
        props: Optional[Props] = None,
        text_index: Optional[str] = None,
        rrf_k: float = 60.0,
        hydrate: bool = False,
        candidates: Optional[list[str]] = None,
        labels: Optional[list[str]] = None,
    ) -> list[dict[str, Any]]: ...
    # Misma búsqueda que search_hybrid, más la traza de por qué cada hit
    # quedó donde quedó: scores crudos por rama, configuración efectiva,
    # underfill y el camino de cada rama (`vector_path`, `text_path`; con
    # filtro, la rama de texto es completa en todos sus caminos, #213) y
    # `vector_exact`: si la rama vectorial tuvo recall = 1, ya resuelto por
    # camino y tamaño del índice (#218). `candidate_set` = {source,
    # caller_size, size}: de dónde salió el universo de la búsqueda (#214).
    # `ef_search` es el ef que usó el índice (None en un scan exacto; el
    # escalado en "hnsw_filtered"); `ef_requested`, el pedido. `vector_search`
    # = {ef_requested, ef_effective, rounds, index_underfilled, stop,
    # label_check} (#511). Ver docs/HYBRID_SEARCH.md.
    def search_hybrid_explain(
        self,
        text: Optional[str] = None,
        vector: Optional[list[float]] = None,
        model: Optional[str] = None,
        k: int = 10,
        ef: Optional[int] = None,
        label: Optional[str] = None,
        props: Optional[Props] = None,
        text_index: Optional[str] = None,
        rrf_k: float = 60.0,
        candidates: Optional[list[str]] = None,
    ) -> dict[str, Any]: ...
    def resolve_anchors(
        self,
        text: str,
        label: str,
        cutoff: Literal["top", "relative", "gap"] = "top",
        n: int = 2,
        ratio: Optional[float] = None,
        max_anchors: int = 5,
        pool: int = 10,
        text_index: Optional[str] = None,
        candidates: Optional[list[str]] = None,
    ) -> AnchorReport: ...

    # ── Schema & stats ──────────────────────────────────────────────
    # Both count storage keys without deserializing: exact, O(N), allocation-free.
    def node_count(self) -> int: ...
    def edge_count(self) -> int: ...
    def get_labels(self) -> list[str]: ...
    def get_edge_types(self) -> list[str]: ...
    def get_schema(self) -> dict[str, Any]: ...
    def get_label_properties(self, label: str) -> list[str]: ...
    def get_label_count(self, label: str) -> int: ...
    def get_edge_type_properties(self, edge_type: str) -> list[str]: ...
    def get_edge_type_count(self, edge_type: str) -> int: ...
    def rebuild_schema(self) -> None: ...
    def rebuild_indexes(self) -> int: ...
    # Operational state in one call: see docs/OPERATIONS.md. The nested
    # sections carry native types; the flat keys are the 0.6.x strings.
    def get_stats(self) -> Stats: ...
    # Progress of create_index / upsert_many / BulkLoader (and of the open, when
    # opened with on_progress). Called from a worker thread every ~1000 items or
    # ~250 ms; keep it cheap and do not call the graph from it. None removes it.
    def set_progress_callback(self, callback: ProgressCallback | None) -> None: ...

    # ── Indexes ─────────────────────────────────────────────────────
    def create_index(
        self,
        label: str,
        property: str,
        index_type: str = "hash",
        analyzer: dict[str, Any] | None = None,
        unique: bool = False,
    ) -> str: ...
    def drop_index(self, index_name: str) -> None: ...
    def list_indexes(self) -> list[tuple[str, str, str, str]]: ...
    def describe_index(self, index_name: str) -> dict[str, Any] | None: ...

    # ── Arrow export ────────────────────────────────────────────────
    # Arrow IPC streams (pyarrow.ipc.open_stream). `label` filters nodes and
    # adds their property columns; without it only id/label/property_count.
    # edges_to_arrow on a graph without edges is an empty batch with columns
    # id/source/target/edge_type (same schema as to_arrow_complete's).
    def to_arrow(self, label: str | None = None) -> bytes: ...
    def edges_to_arrow(self) -> bytes: ...
    def export_graph(self, label: Optional[str] = None) -> dict[str, list[dict[str, Any]]]: ...
    def to_arrow_complete(self, label: str | None = None) -> tuple[bytes, bytes]: ...
    # Typed, versioned graph-exchange profile: IPC streams under the keys
    # nodes, edges, node_properties, edge_properties.
    def to_arrow_exchange(self, label: str | None = None) -> dict[str, bytes]: ...
    # Graph package: a directory with the four graph-exchange tables as Parquet
    # plus manifest.json. Import is all or nothing; on_conflict is "error",
    # "skip_identical" or "new_ids".
    def export_package(self, path: str | os.PathLike[str], label: str | None = None) -> dict[str, Any]: ...
    def import_package(
        self,
        path: str | os.PathLike[str],
        on_conflict: Literal["error", "skip_identical", "new_ids"] = "error",
    ) -> dict[str, Any]: ...
    def bulk_loader(self, batch_size: int) -> "BulkLoader": ...

    # ── Embeddings & vector search ──────────────────────────────────
    def add_node_embedding(self, node_id: str, vector: list[float], model: str) -> None: ...
    def add_node_embeddings(self, model: str, items: list[tuple[str, list[float]]]) -> int: ...
    def add_edge_embedding(self, edge_id: str, vector: list[float], model: str) -> None: ...
    def add_path_reference_embedding(
        self, name: str, node_model: str, edge_model: str, vector: list[float]
    ) -> None: ...
    def get_node_embedding(self, node_id: str, model: str) -> list[float]: ...
    @overload
    def knn_nodes(self, query_vector: list[float], k: int, model: str, ef_search: Optional[int] = None, hydrate: Literal[False] = False) -> list[tuple[str, float]]: ...
    @overload
    def knn_nodes(self, query_vector: list[float], k: int, model: str, ef_search: Optional[int] = None, *, hydrate: Literal[True]) -> list[KnnHit]: ...
    def embedding_index_stats(self, model: str) -> HnswStats | None: ...

    # ── Semantic layer ──────────────────────────────────────────────
    def import_turtle(self, ttl_source: str, replace: list[str] | None = None) -> dict[str, Any]: ...
    def import_jsonld(self, source: str, context: dict[str, Any] | list[Any] | str | None = None, replace: list[str] | None = None) -> dict[str, Any]: ...
    def import_yamlld(self, source: str, context: dict[str, Any] | list[Any] | str | None = None, replace: list[str] | None = None) -> dict[str, Any]: ...
    def export_turtle(self) -> tuple[str, dict[str, Any]]: ...
    def export_owl_file(self, path: str) -> dict[str, Any]: ...
    def rdf_prefixes(self) -> dict[str, str]: ...
    def rdf_properties(self) -> dict[str, str]: ...
    def validate_shapes(self, shapes_turtle: str) -> dict[str, Any]: ...

    # ── Lifecycle ───────────────────────────────────────────────────
    def storage_engine(self) -> str: ...
    def checkpoint(self) -> None: ...
    # Logical clock (MVCC timestamps), not Unix time.
    def last_commit_timestamp(self) -> int: ...
    def gc_horizon(self) -> int: ...
    # Row limit of the join of several patterns in an NQL `from` (0 = profile default).
    def max_join_rows(self) -> int: ...
    def set_max_join_rows(self, rows: int) -> None: ...
    def close(self) -> None: ...
    def __enter__(self) -> "Graph": ...
    def __exit__(self, exc_type: Any, exc_value: Any, traceback: Any) -> bool: ...
    def __repr__(self) -> str: ...

@final
class Transaction:
    def add_node(self, label: str, properties: Props) -> str: ...
    def add_edge(
        self, source: str, target: str, edge_type: str, properties: Optional[Props] = None
    ) -> str: ...
    def commit(self) -> None: ...
    def rollback(self) -> None: ...
    def __repr__(self) -> str: ...

@final
class QueryResult:
    @property
    def columns(self) -> list[str]: ...
    def __len__(self) -> int: ...
    def __iter__(self) -> Iterator[dict[str, Any]]: ...
    def __getitem__(self, index: int, /) -> dict[str, Any]: ...
    def __repr__(self) -> str: ...

@final
class ProfileResult:
    @property
    def plan(self) -> str: ...
    @property
    def statement_type(self) -> str: ...
    @property
    def execution_ms(self) -> float: ...
    @property
    def rows_returned(self) -> int: ...
    @property
    def columns(self) -> list[str]: ...
    @property
    def path_query(self) -> bool: ...
    @property
    def path_metrics(self) -> Optional[Any]: ...
    def __repr__(self) -> str: ...

@final
class NqlResult:
    @property
    def kind(self) -> str: ...
    @property
    def summary(self) -> str: ...
    @property
    def query(self) -> Optional[QueryResult]: ...
    @property
    def write(self) -> Optional[WriteResult]: ...
    @property
    def explain(self) -> Optional[str]: ...
    @property
    def profile(self) -> Optional[ProfileResult]: ...
    @property
    def message(self) -> Optional[str]: ...
    # Export content: the CSV/JSON text (also when written with path=), or
    # the written path for arrow/parquet (file only). None if not an export.
    @property
    def data(self) -> Optional[str]: ...
    def __len__(self) -> int: ...
    def __iter__(self) -> Iterator[dict[str, Any]]: ...
    def __getitem__(self, index: int, /) -> dict[str, Any]: ...
    def __repr__(self) -> str: ...

# graph.bulk_loader(batch_size). Property values as in Transaction (same
# converter): None is null, bytes/lists/dicts round-trip. Use as a context
# manager; finish() runs on exit.
@final
class BulkLoader:
    def add_node(self, label: str, properties: Props) -> str: ...
    def add_edge(
        self, source: str, target: str, edge_type: str, properties: Optional[Props] = None
    ) -> str: ...
    def finish(self) -> BulkLoadStats: ...
    def __enter__(self) -> "BulkLoader": ...
    def __exit__(self, exc_type: Any, exc_value: Any, traceback: Any) -> bool: ...
    def __repr__(self) -> str: ...

# ── Semantic reasoner (feature `python-reasoner`) ───────────────────
# In a build without the feature the `nopaldb` package sets both names to
# None (see __init__.py); the wheels on PyPI have them.
@final
class Inference:
    @property
    def sub(self) -> str: ...
    @property
    def super_class(self) -> str: ...
    @property
    def rule(self) -> str: ...
    def to_dict(self) -> dict[str, Any]: ...
    def __repr__(self) -> str: ...

@final
class ELReasoner:
    # ⊥ (owl:Nothing) as a UUID string; built in, no need to register it.
    NOTHING: ClassVar[str]
    def __init__(self) -> None: ...
    # Class nodes + subClassOf + disjointWith edges of the graph; does not classify.
    @staticmethod
    def from_graph(graph: Graph) -> ELReasoner: ...
    def register_class(self, node_id: str, label: str) -> None: ...
    def assert_subclass(self, sub: str, super_class: str) -> list[Inference]: ...
    # left ⊓ right ⊑ result
    def assert_conjunction(self, left: str, right: str, result: str) -> list[Inference]: ...
    def assert_existential(self, sub: str, role: str, filler: str) -> list[Inference]: ...
    # ∃role.filler ⊑ result
    def assert_existential_domain(self, role: str, filler: str, result: str) -> list[Inference]: ...
    # ci ⊓ cj ⊑ ⊥ for every pair (two or more distinct classes)
    def assert_disjoint(self, classes: list[str]) -> list[Inference]: ...
    def is_satisfiable(self, node: str) -> bool: ...
    def unsatisfiable_classes(self) -> list[str]: ...
    # {"cause": "disjoint" | "asserted" | "inherited" | "existential", "rule", …} or None
    def why_unsatisfiable(self, node: str) -> dict[str, Any] | None: ...
    def classify_all(self) -> list[Inference]: ...
    def is_subclass_of(self, sub: str, super_class: str) -> bool: ...
    def superclasses(self, node: str) -> list[str]: ...
    def subclasses(self, node: str) -> list[str]: ...
    def axiom_count(self) -> int: ...
    def derived_count(self) -> int: ...
    def derived_inferences(self) -> list[Inference]: ...
    def __repr__(self) -> str: ...
