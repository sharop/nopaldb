# Adopting NopalDB

The fastest path into NopalDB for each kind of user, plus the operational rules
that are easy to miss. Everything here reflects what actually ships today.

## 1. Rust (5 minutes)

```toml
[dependencies]
nopaldb = { version = "0.11", features = ["core"] }
```

| Tier | What you get |
|------|--------------|
| *default* | Property graph + NQL + MVCC + WAL (redb storage; 0.5.x sled databases are migrated with 0.7) |
| `core` | + Arrow/Parquet export, graph algorithms, embeddings + HNSW, full-text and hybrid search, ML helpers, hypergraph types |
| `semantic` | + OWL-EL reasoner, Turtle import/export, SHACL validation |
| `full` | + `full-isolation`: isolation levels, per-node lock manager, deadlock detection |
| `cypher` (opt-in, not in `full`) | read-only Cypher `MATCH … RETURN` translated to NQL ([Read-only Cypher](CYPHER.md)) |

```rust
use nopaldb::{Edge, Graph, Node, PropertyValue};

#[tokio::main]
async fn main() -> nopaldb::Result<()> {
    let graph = Graph::open("./data.db").await?;

    let mut tx = graph.begin_transaction().await?;
    let a = tx.add_node(Node::new("Person")
        .with_property("name", PropertyValue::String("Alice".into()))).await?;
    let b = tx.add_node(Node::new("Person")
        .with_property("name", PropertyValue::String("Bob".into()))).await?;
    tx.add_edge(Edge::new(a, b, "KNOWS"))?;
    tx.commit().await?;

    let result = graph.execute_nql("find p.name from (p:Person)").await?;
    for row in result.rows() {
        println!("{:?}", row.get("p.name"));
    }
    Ok(())
}
```

With `full-isolation`: `graph.begin_transaction().await?.with_isolation(IsolationLevel::Serializable)`.

## 2. Python (5 minutes)

```bash
pip install nopaldb
```

Building a GraphRAG? The retrieval cycle (search with hydration, `get_nodes`,
`neighborhood`) is in [GRAPHRAG.md](GRAPHRAG.md).

Prebuilt wheels for Linux/macOS/Windows, CPython 3.10+. The bindings release
the GIL during database calls, so Python threads get real parallelism.

```python
import nopaldb

graph = nopaldb.Graph.open("./data.db")
tx = graph.begin_transaction(isolation="serializable")  # kwarg optional
alice = tx.add_node("Person", {"name": "Alice", "age": 30})
tx.commit()

for row in graph.execute_nql("find p.name from (p:Person)"):
    print(row["p.name"])
```

Arrow export for ML: `graph.to_arrow(label="Person")` → `pyarrow` → Pandas/Polars/PyTorch.
Building from source instead: `pip install maturin && maturin develop --release --features python-full` (from `nopaldb/`).

## 3. LLM agents via MCP (15 minutes)

The MCP server exposes the graph to Claude Desktop / Claude Code /
any MCP client — natural-language querying over your data, with a
`--readonly` mode that blocks write statements at the NQL level.

The server lives in its own repository: build/run instructions and client
configuration at https://github.com/Anxious-Mind-Group/nopaldb-mcp.

## 4. Exploring visually: NDBStudio

Local TUI/web workbench: schema tree, NQL editor, graph visualization,
session history.

NDBStudio lives in its own repository: build/run instructions at
https://github.com/Anxious-Mind-Group/ndbstudio.

## Operational rules (read before production)

1. **One process per data directory.** The storage engine holds a file lock;
   a second process opening the same path fails with an error naming the
   directory and what to do. Close the other consumer (app, MCP server,
   studio) first. To share one database across clients, put the MCP server
   (or your own service) in front.

   To read a database without disturbing its owner, take a cold backup and
   open the copy — and to make sure a process cannot write, open it with
   `Graph::open_read_only`. Both are covered in
   [BACKUP_AND_READ_ONLY.md](BACKUP_AND_READ_ONLY.md); note that read-only
   mode does **not** grant concurrent access.
2. **Within a process, share by cloning.** `Graph` is `Clone + Send + Sync`
   (cheap, `Arc`-backed): clone the handle into every thread/task. All writes
   are serialized through a single-writer applier; concurrent commits share
   WAL fsyncs (group commit).
3. **Durability:** committed transactions survive `SIGKILL` and power loss;
   direct (non-transactional) writes survive `SIGKILL` by default and power
   loss with `StorageOptions::direct_write_durability = Immediate` — see
   [DURABILITY.md](DURABILITY.md). Use transactions when several operations
   must land together.
4. **Isolation:** default is ReadCommitted. RepeatableRead (snapshot reads,
   no write-write detection) and Serializable (per-node locks, conflict
   detection and deadlock aborts) require the `full-isolation` feature, which
   the PyPI wheels include (`begin_transaction(isolation="serializable")`) —
   semantics in [ISOLATION_LEVELS.md](ISOLATION_LEVELS.md). On
   conflict (`TransactionConflict`/`Deadlock`/`ConcurrencyError`), retry the
   transaction.
5. **Bulk ingestion:** use `graph.bulk_loader(batch_size)` instead of
   per-item transactions.
6. **Update-heavy datasets:** enable MVCC garbage collection
   (`graph.start_auto_gc(config)`, Rust only: the Python bindings have no GC
   API), or old versions accumulate. GC never
   removes versions still readable by open transactions.
7. **When something is slow or seems stuck,** read `graph.get_stats()`
   (Python), `Graph::stats()` (Rust) or run `nopaldb stats <dir>`: what the
   last open replayed and how long each phase took, the WAL and its
   checkpoints, the user indexes with size and analyzer, the HNSW caches and
   the GC. Long operations can report progress through a callback. Symptom
   by symptom in [OPERATIONS.md](OPERATIONS.md).

## Interoperating with an RDF store: what the Turtle bridge keeps

`import_turtle` / `export_turtle` (feature `semantic`) materialize an
ontology and its data into the property graph. NopalDB is not an RDF store —
no triples, no SPARQL, no named graphs — so the useful shape is coexistence:
keep the triple store as the system of record and materialize here the
subgraph you want to query, reason over or embed. This is the contract; the
full version is in the `nopaldb::rdf_owl` module docs on docs.rs.

**Identity is the IRI.** Every imported node carries its absolute IRI in the
`iri` property; a class or individual with the same IRI is reused, never
duplicated, and importing the same document twice creates nothing. Labels,
edge types and property names are the local name of the term (`Disease`,
`treatedBy`), and never decide identity: two classes that share a local name
across namespaces become two nodes, the second labelled `prefix:Name`.

**Kept:**

- `owl:Class` declarations (one node each) and `rdfs:subClassOf` (one edge
  each, plus the taxonomy behind `instanceOf`/`subClassOf` in NQL).
- Individuals: one node, labelled by their **first** `rdf:type`, plus one
  `instanceOf` edge per type — so `from (x)-[:instanceOf]->(c)` sees every
  type, and `from (d:Disease)` keeps working.
- **Relationships**: `:x :p :y` is an edge of type `p` from `x` to `y`, with
  the predicate IRI on the edge. A `:y` that is never described becomes a
  placeholder node (`rdf_placeholder = true`), upgraded in place when a later
  file types it.
- Literal properties, typed by datatype (`"42"^^xsd:integer` → int, plain
  `"42"` → string, as RDF says); the same predicate twice → a list.
  `rdfs:label`/`rdfs:comment` land in `rdfs_label`/`rdfs_comment`.
- A class that is only named (`:x a :Z` without declaring `Z`) is created;
  nothing in a user namespace is dropped in silence. The prefixes of every
  imported document are kept in the graph (`graph.rdf_prefixes()`).

**Skipped** (counted in `triples_skipped` and listed one by one, with the
cause, in `skipped`): `owl:Ontology` headers, property declarations,
`rdfs:domain`/`rdfs:range`, `owl:equivalentClass` and the other OWL axioms.
Also reserved predicates on individuals (`owl:sameAs`, `rdfs:seeAlso`), extra
reserved types (`a :Invoice , owl:Thing`) and the cells of an RDF collection
(`( :a :b )`, a JSON-LD `@list`): the list's members do not reach the graph.

**Narrowed:** language tags (`"rosa"@es` lands as `rosa`), datatypes other
than integer/decimal/boolean (`xsd:date` lands as its text), and edge
properties (RDF has none; an imported edge carries only the predicate IRI).

**Parser:** a full Turtle grammar. Malformed input is an error with line and
column, and nothing is written. What the document did not say and the import
assumed — a missing `@prefix :`, a class used without being declared, a
label it had to qualify, nodes left by an import made before 0.5.10 — comes
back in `ImportReport.warnings`; empty means the file was taken as written.

**JSON-LD and YAML-LD** (feature `json-ld`): `import_jsonld` and
`import_yamlld` parse into the same triples and run the same import, so all
of the above holds. The JSON-LD context is passed in by the caller, already
composed; nothing is fetched (a remote `@context` is an error), a named graph
is an error, and a key JSON-LD drops for lack of a term or `@vocab` is named
in `warnings`.

**Edited documents:** the import only adds. To re-import a document that
was edited (a note, a regenerated file) and have what it no longer says
removed, pass the subjects it replaces: `import_turtle(text, replace=[iri])`
(also in `import_jsonld` / `import_yamlld`). The node, its id and the edges
into it stay; an empty document with `replace` deletes the subject.

**In NQL:** `instanceOf(n, "C")` reads those `instanceOf` edges, so every
type of a node counts, and the class can be named by label, `prefix:Local`
or full IRI (`"flora:Rosa"`, `"http://…#Rosa"`); see the NQL reference.

**Export:** the mirror of the import. `export_turtle` writes classes, the
hierarchy, individuals with every type, every edge between exported nodes as
an object property (with the predicate IRI the import kept), and typed
literals, under the prefixes your documents declared. It returns the text
and an `ExportReport`; its `skipped` list names, with a reason, whatever
Turtle cannot carry (bytes, nested objects, NaN, edge properties, edges to
nodes without `iri`). Empty `skipped` means import → export → import gives
the same graph back, which is what the round-trip test asserts. Python:
`ttl, report = graph.export_turtle()` and `graph.export_owl_file(path)`.

## Re-ingesting a source: keeping node, text and vector in step

The common shape for a derived, rebuildable index is: read a source, write one
node per item, re-run whenever the source changes. Two rules make that cheap
and correct.

**1. Address nodes by a business key, not by id.** `upsert_node` keys on
`(label, key_property, value)` — it creates when absent, updates when changed,
and does nothing when identical. Re-running over unchanged data costs zero
writes, so re-ingestion is safe to run on a timer.

**2. Tie the embedding to the content it came from.** The engine keeps the
node's properties, its full-text document and its vector consistent on every
overwrite and delete: a value the node no longer has is retracted from the
indexes, and a deleted node leaves nothing behind. What the engine cannot know
is whether a vector is still *semantically* current — it never re-runs your
embedding model. Record what was embedded:

```python
import hashlib

content = fragment.text
digest = hashlib.sha256(content.encode()).hexdigest()

outcome, node_id = graph.upsert(
    "Fragment", "ref",
    {
        "ref": fragment.ref,
        "body": content,
        "content_hash": digest,
        "embedded_hash": digest,        # what the stored vector was built from
        "embed_model": "e5-large-v2",   # and by which model
    },
    vector=embed(content), model="e5-large-v2",
)
# outcome is "created" | "updated" | "unchanged" — an unchanged re-run writes
# nothing at all, so you can skip embedding entirely when nothing moved.
```

On the next run, re-embed only when `content_hash != embedded_hash` or when
`embed_model` differs from the model you are using now — a plain property
lookup finds the stale ones. Both fields live on the node, so the check
survives a restart and needs no side table.

Changing the embedding model is the same operation with a different trigger:
write vectors under the new model name, and query with that name. Vectors are
stored per `(node, model)`, so both generations coexist until you drop the old
one.

**What the engine does not do:** it does not decide when your content changed,
and it does not re-embed. Everything else in the cycle — retracting stale index
entries on overwrite, replacing the full-text document rather than adding a
second one, purging a deleted node's vectors so a rebuilt HNSW index cannot
resurrect it — is the engine's job and happens on every write path, including
transactional commits and WAL replay after a crash.
