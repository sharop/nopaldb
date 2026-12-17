# GraphRAG on NopalDB: the retrieval cycle

A GraphRAG answers a question in four steps: search (vector, full-text or
both), hydrate the hits, expand their neighbourhood, and hand the resulting
subgraph to the model as context. Since 0.6.8 each step is one call, from
Python or from NQL, and none of them scans the graph.

## In Python

```python
import nopaldb

g = nopaldb.Graph.open("data/kb.db")
q = embed(question)                                   # your embedding model

# 1. Search: full-text + vector fused with RRF, each hit with its node.
hits = g.search_hybrid(text=question, vector=q, model="m", k=10, hydrate=True)
chunks = [h["node"] for h in hits if h["node"]]

# 2. Expand: entities mentioned by the hits and what they relate to.
ctx = g.neighborhood([h["node_id"] for h in hits], depth=2,
                     edge_types=["MENTIONS", "RELATED"], labels=["Entity"],
                     max_nodes=200, max_edges_per_node=50)

# 3. Context: chunks + entity subgraph.
context = render(chunks, ctx["nodes"], ctx["edges"])
```

- `search_hybrid(..., hydrate=True)` and `knn_nodes(..., hydrate=True)` read
  the hit nodes in the same call. Without `hydrate` the shapes are the 0.6.x
  ones (dicts with `node_id`/`score`, tuples `(id, distance)`).
- `get_node(id)`, `get_nodes(ids)`, `get_edge(id)`, `get_edges(ids)` are
  point reads: `{"id", "label", "properties"}` / `{"id", "source", "target",
  "type", "properties"}`, `None` where an id does not exist, input order kept.
- `neighborhood(ids, depth, direction, edge_types, labels, max_nodes,
  max_edges_per_node)` is a BFS by node with a global visited set: a node
  reachable by several paths appears once, at its minimum depth; edges are
  filtered by type before their target is read; a node whose label is
  filtered out is neither returned nor expanded; `max_nodes` caps the result
  (`truncated` tells you) and `max_edges_per_node` is the brake on a
  super-node: it counts the first edges, in adjacency order, that pass the
  edge filters (until 0.11.15 it cut before the type filter). `neighbors(id)`
  and `degree(id)` are the one-hop shortcuts.
- **Filtering edges (0.11.16):** `within=ids` restricts nodes, not edges: an
  edge between two nodes of `within` is returned. When each relation records
  where it came from (the source it was extracted from, say), walk only some
  of them with `edge_where={"source": ["s1", "s2"]}` (the property must have
  one of the values; an edge without it does not pass) or
  `edge_ids=[...]`. The filter applies during the walk, so a node reached
  only through excluded edges is not returned, and PPR scores come from the
  filtered subgraph. An empty list lets nothing through. `shortest_path`
  takes the same `edge_ids`/`edge_where` and also `within`, endpoints
  included.
- **A query inside a subset (0.11.16):** `execute_nql(query, within=ids,
  edge_where={"source": ["s1"]})` runs an NQL query as if the graph had only
  those nodes and edges, so `not exists((c)-[:CONTAINS]->(:Doc {kind: 'x'}))`
  means "none inside my subset". Since 0.11.17 algorithms run on the subset
  and `hybrid`/`similar_to` rank inside it; what is not covered yet (the
  ontology, `in_community`, `knn_nodes`, writes) raises an error that names
  it (docs/NQL_SEMANTICS.md § Statement universe).
- **One step at a time (0.11.16):** `run_step(ids, edge_types)` walks one
  hop and reports what it did not walk. Each traversed edge comes as
  `{"source", "target", "edge"}`, the distinct targets are the `ids` of the
  next step, and `sources` says, per source, whether it was expanded, how
  many edges passed, how many reached a kept target and how many edge ids
  `max_edges_per_node` left unexamined. Unlike `neighborhood(ids, depth=1)`,
  a target that is also one of `ids` counts. Targets dropped by
  `target_labels` or `within` and ids that do not exist are listed apart.

  ```python
  step = g.run_step(anchor_ids, ["DIRECTED_BY"], direction="out", max_edges_per_node=64)
  born = g.run_step([n["id"] for n in step["targets"]], ["BORN_IN"])
  dead_ends = [s["source"] for s in step["sources"] if s["expanded"] and s["edges_passed"] == 0]
  ```
- **What is around a set (0.11.16):** `probe(ids)` says which relation
  types touch a set of nodes: one row per type and direction ("out" or "in";
  both by default) with how many edges, from how many of the nodes and to
  how many distinct neighbours. `get_schema()` gives the types of the whole
  graph; `probe` gives the ones worth asking `run_step` for.
  `neighbor_labels=True` also counts the neighbours' labels (it reads each
  of them). Edge types are not in the in-memory adjacency, so every edge
  touching a node is read; with `max_edges_per_node` the counts are lower
  bounds and `truncated` says so.

  ```python
  around = g.probe(anchor_ids, neighbor_labels=True)
  # [{"type": "DIRECTED_BY", "direction": "out", "edges": 3, "sources": 2,
  #   "neighbors": 2, "neighbor_labels": {"Person": 2}}, ...]
  ```
- **Ranking the expansion (0.6.10):** with `max_nodes` cutting, BFS keeps
  whatever comes first in level order. `rank="ppr"` keeps the most relevant
  nodes instead: the BFS gathers up to `candidate_factor × max_nodes`
  candidates (5× by default), a Personalized PageRank seeded at the hits runs
  over them in memory, and the best by score are kept (seeds always stay,
  ties break by node id). A node two hops away that several hits point to can
  then beat one hop away that only one hit points to. Pass the search score
  as `seed_weights` to favour the best hits; `ctx["score"]` has each node's
  score.

  ```python
  ctx = g.neighborhood([h["node_id"] for h in hits], depth=2, direction="both",
                       max_nodes=50, rank="ppr",
                       seed_weights={h["node_id"]: h["score"] for h in hits})
  ```

## In NQL

```sql
// search and expand in ONE query: the question's vector is written in it (0.6.9)
find c.text, e.name from (c:Chunk)-[:MENTIONS]->(e:Entity)
where similar_to(c, vector = [0.12, -0.03, ...], model = "minilm", k = 10)

// two hops: chunk → entity → related entity, with the chunk's score on each row (0.6.19)
find c.text, f.name, score(c) from (c:Chunk)-[:MENTIONS]->(e:Entity)-[:RELATED]->(f:Entity)
where hybrid(c, text = "drip irrigation", vector = [...], model = "minilm", k = 10)

find c.text from (c:Chunk)
where hybrid(c, text = "drip irrigation", vector = [...], model = "minilm", k = 10)

find c.text from (c:Chunk) where c.id in ["<uuid>", "<uuid>"]
find e.name, e.kind from (c:Chunk)-[:MENTIONS]->(e:Entity) where c.id = "<uuid>"
find e.name from (e:Entity) where e.name in ["ana", "beto"]     // uses the hash index
```

`similar_to(var, vector = [...], model = "…", k = N)` and
`hybrid(var, text = "…", vector = [...], model = "…", k = N)` take the
question's embedding as a list literal (integers and `1e-05` parse; the
length must match the model's index). The candidates come out best first and,
in a pattern of one or two hops, they **seed the pipeline**: only the top-K
chunks are expanded (`EXPLAIN` says `PATTERN PIPELINE (seed: SIMILAR_TO,
hops: 2)` and a `Seeds:` line). Give `k` explicitly in a pattern query: there
`LIMIT` caps the expanded rows. `score(c)`, `rank(c)` and the raw scores
travel with every expanded row, so the two-hop context of GraphRAG comes
with its cut-off in one query (before 0.6.19 it needed `search_hybrid` +
`neighborhood` from Python); the other `where` predicates apply after the
expansion. The search must be on the first node of a single linear pattern
of at most two hops; other shapes are validation errors (before 0.6.9 they
silently returned the whole graph).
This is what an agent behind the MCP server uses: one round trip.
The whole flow, from the indexes to the context budget, is the
[recipe](#recipe-end-to-end) below.

`where var.id = "…"` and `where var.id in [...]` resolve by point read: no
scan, and a missing id is zero rows (`EXPLAIN` says `ID LOOKUP`). In a
pattern query the same condition on the source node seeds the pipeline with
those nodes instead of scanning the label (`EXPLAIN` says `PATTERN PIPELINE
(seed: ID LOOKUP)`). `in` /
`not in` take a list literal; with a user index on the property, `EXPLAIN`
says `INDEX SEEK (IN)`. Equality is strict, as with `=`: `1` is not `1.0`.
A root `AND` seeds the candidates with its indexed side and applies the rest
as a predicate.

## Recipe: end to end

The pieces above, as the one flow people ask an assistant for (and the one
it invents when it is not written down): indexes, idempotent ingestion of
chunks with their entities and relations, hybrid retrieval that seeds the
pattern, multi-hop, a context cut, and a search inside a community. **The code is
`nopaldb/python/scripts/graphrag_sample.py` § recipe**, which runs in CI
against the compiled extension; `scripts/check_graphrag_recipe.py` fails when
these blocks and the sample diverge, so what you read is what runs. The corpus
is a fictional nopal farm (three documents × four chunks, six entities); in
the sample `embed` is a bag of words, in yours it is the embedding model.
`path` is the database directory and `question` the user's question.

### 1. Indexes

<!-- recipe:indexes:start -->
```python
g = nopaldb.Graph.open(path)
g.create_index("Chunk", "text", "fulltext", analyzer={"language": "spanish"})  # BM25 branch of hybrid()
g.create_index("Entity", "name", "hash")                                        # `where e.name in [...]` without a scan
# Nothing to call for the vector index: HNSW is built on the first search and persisted.
```
<!-- recipe:indexes:end -->

`hybrid()` needs a full-text index on the property it searches (one per
property; the analyzer stems and folds accents, see
[INDEXING_DOCS.MD](INDEXING_DOCS.MD)). Create it before ingesting or after:
every write path feeds it. The hash index is what makes `where e.name in
[...]` an index seek. There is no call for the vector index: the HNSW index
is built on the first search over a model and persisted from then on.

### 2. Idempotent ingestion

<!-- recipe:ingest:start -->
```python
def ingest(doc: dict) -> dict[str, str]:
    """One document → chunks, entities and relations, in one idempotent batch."""
    rows = []
    for i, ch in enumerate(doc["chunks"]):
        rows.append({
            "label": "Chunk", "key": "key",
            "props": {"key": f'{doc["id"]}#{i}', "doc": doc["id"], "text": ch["text"]},
            "vector": embed(ch["text"]), "model": "m",
            "links": [{"type": "MENTIONS", "target_label": "Entity", "target_key": "name",
                       "target_key_value": e, "stub": True} for e in ch["entities"]],
        })
    for a, b in doc["relations"]:
        rows.append({
            "label": "Entity", "key": "name", "props": {"name": a},
            "links": [{"type": "RELATED", "target_label": "Entity", "target_key": "name",
                       "target_key_value": b, "stub": True}],
        })
    outcomes = g.upsert_many(rows)                    # [(outcome, node_id), ...], one per row
    return {row["props"]["key" if row["label"] == "Chunk" else "name"]: nid for row, (_, nid) in zip(rows, outcomes)}

ids = {}
for doc in CORPUS:
    ids.update(ingest(doc))
```
<!-- recipe:ingest:end -->

One row per chunk carries its properties, its embedding (`vector` +
`model`) and its edges (`links`): chunk, entities and relations land in one
call. An entity that does not exist yet is created as a **stub** by the link
(`"stub": True`, a node `{name: …}`) and filled by a later upsert under the
same node id; a relation is an upsert of the source entity with a `RELATED`
link. `doc#i` is the business key, so re-chunking a document rewrites its
chunks in place, and re-running the ingestion over unchanged data returns
`unchanged` for every row and writes nothing. `upsert_many` commits one
transaction per 1 024 rows. Semantics and limits (links are additive, one
key per label) in [UPSERT.md](UPSERT.md); the shape of `links` is in the
[cheat sheet](python/API_CHEATSHEET.md#write).

### 3. Retrieval

<!-- recipe:retrieve:start -->
```python
q = embed(question)
lit = "[" + ", ".join(repr(x) for x in q) + "]"      # the vector goes inside the query (0.6.9)
rows = list(g.execute_nql(
    f"find c.text, e.name, rank(c), vector_score(c), text_score(c), score(c) "
    f"from (c:Chunk)-[:MENTIONS]->(e:Entity) "
    f'where hybrid(c, text = "{question}", vector = {lit}, model = "m", k = 4)'))
# Cut by `vector_score` (a cosine in [0, 1]) or by `rank`, never by `score`: an RRF
# score is at most 2/rrf_k (0.033 by default), so a cosine-style threshold keeps nothing.
kept = [r for r in rows if r["rank(c)"] < 3 and (r["vector_score(c)"] or 0.0) >= 0.3]

# When the caller fixes the universe (an ACL, the document the user selected),
# pass it as `candidates`: ranking happens inside it, on both branches.
allowed = [nid for key, nid in ids.items() if key.startswith("riego#")]
hits = g.search_hybrid(text=question, vector=q, model="m", k=4, candidates=allowed, hydrate=True)
```
<!-- recipe:retrieve:end -->

The search **seeds** the pattern: only the `k` best chunks are expanded, best
first, and every expanded row carries the chunk's `rank`, raw scores and
fused `score`. Mind the scales before cutting: the
[score table](en/NQL_REFERENCE.md#vector-and-hybrid-search-in-where) says
what each column holds with `similar_to`, with `hybrid` and with both.
`vector_score`/`text_score` are `null` on a row that only the other branch
ranked, hence the `or 0.0`. `vector_score` is `1 − cosine distance`, i.e. the
cosine similarity, not clamped: it lies in `[-1, 1]`, and in `[0, 1]` only
when the vectors have no negative components (the "[0, 1]" in the recipe
comment assumes that). `candidates` is the
[candidate set](HYBRID_SEARCH.md#candidate-set): both branches rank inside
it, so a chunk that is far down globally is still found inside the selected
document; `label`/`props` can only narrow it. From NQL the same universe is
written in the `where` itself: since 0.7.0 `c.id in [...]`, `c.doc = "…"`
and the other equalities on the searched variable are pushed into the search
(#214 phase 2), so `k` is the top-k inside them; the `where` predicates on
the expanded nodes still apply after the expansion.

### 4. Multi-hop and the context budget

<!-- recipe:expand:start -->
```python
# (a) Two hops in the same query (0.6.19): chunk → entity → related entity, the chunk's
#     score on every row. One row per path; `distinct` collapses them.
two = list(g.execute_nql(
    f"find distinct c.text, f.name, score(c) "
    f"from (c:Chunk)-[:MENTIONS]->(e:Entity)-[:RELATED]->(f:Entity) "
    f'where hybrid(c, text = "{question}", vector = {lit}, model = "m", k = 4)'))

# (b) The neighbourhood as a SET with a budget: each node once, at its minimum depth,
#     ranked by Personalized PageRank from the hits, `max_nodes` as the cap.
seeds = [h["node_id"] for h in hits]
ctx = g.neighborhood(seeds, depth=2, direction="both", labels=["Entity"], max_nodes=20,
                     rank="ppr", seed_weights={h["node_id"]: h["score"] for h in hits})

# Context budget: hits first (best first), then the ranked subgraph, until it fills.
budget, context = 600, []
for piece in [h["node"]["properties"]["text"] for h in hits] + \
             [n["properties"]["name"] for n in ctx["nodes"] if n["label"] == "Entity"]:
    if budget - len(piece) < 0:
        break
    budget -= len(piece)
    context.append(piece)
```
<!-- recipe:expand:end -->

Two ways to go further than one hop, for two needs. **(a)** is one round
trip with the scores on the rows: the right one for an agent behind the MCP
server, and for a cut by `rank`/`vector_score` on the two-hop rows. It
returns one row per path (`EXPLAIN` says `hops: 2`); three hops or a
quantifier are validation errors. **(b)** is the neighbourhood as a set:
each node once at its minimum depth, the seeds first, then by PPR score,
`max_nodes` as the hard cap (`ctx["truncated"]` says if it hit); the seeds
are kept even when `labels` filters their label out. The loop at the end is
the budget: `len` stands for your tokenizer, the order is the ranking, and
the first thing that does not fit ends it.

### 5. Search inside a community

<!-- recipe:community:start -->
```python
# Communities are computed on entities; the search runs on chunks. Materialize the
# Leiden partition once, then search INSIDE one community: the chunks that mention
# one of its entities are the universe, and ranking happens inside it (#214).
g.materialize_communities([g.leiden(labels=["Entity"], edge_types=["RELATED"])])
key = next(iter(g.execute_nql(
    'find k.key from (e:Entity)-[:IN_COMMUNITY]->(k:Community) where e.name = "Nopal"')))["k.key"]
local = g.community_members(key, via="MENTIONS")       # chunk ids, each once
inside = g.search_hybrid(text=question, vector=q, model="m", k=3, candidates=local, hydrate=True)
```
<!-- recipe:community:end -->

A community is a universe like any other: `community_members(key)` gives its
members, and with `via="MENTIONS"` the nodes that point at one of them (here,
the chunks that mention one of its entities). The search ranks **inside** that
set, on both branches, so it returns `k` hits whenever the community has `k`
chunks; it is not a global search filtered afterwards. Both calls read only
the edges of that community and of its members. The universe equals, as a
set, what the pattern
`(c:Chunk)-[:MENTIONS]->(e:Entity)-[:IN_COMMUNITY]->(k:Community {key})`
returns; the pattern gives one row per path. For a neighbourhood as the
universe, pass the ids of `neighborhood(...)["nodes"]` as `candidates`;
`neighborhood(..., within=ids)` restricts a walk to a set the same way.

In NQL the same search is one condition:
`where hybrid(c, …) and in_community(c, key, via = "MENTIONS")`. It ranks
inside the same universe, it combines with the rest of the `where`, and it can
seed a pattern ([NQL reference](en/NQL_REFERENCE.md#vector-and-hybrid-search-in-where)).

See also the [Python cheat sheet](python/API_CHEATSHEET.md) (one line per
call, the names assistants invent and the real ones),
[UPSERT.md](UPSERT.md), [HYBRID_SEARCH.md](HYBRID_SEARCH.md) and the
[NQL reference](en/NQL_REFERENCE.md#vector-and-hybrid-search-in-where).

## Global search (0.6.11)

The local cycle answers questions about specific entities. A global question
("what are the main topics?", "how do we organize irrigation?") needs a view
of the whole corpus: GraphRAG answers it with **community reports**. You
detect communities, have the LLM summarize each one, and at query time run a
map-reduce over the relevant summaries. NopalDB does not call the LLM: it
stores the communities and the reports, tells you which reports are stale,
and searches them.

```python
import nopaldb

g = nopaldb.Graph.open("data/kb.db")

# 1. Communities: hierarchy (level 0 = coarsest) persisted with stable keys.
levels = g.leiden_hierarchy(labels=["Entity"], edge_types=["RELATED"], max_cluster_size=10)
g.materialize_communities(levels)          # (:Community {partition, level, key, size})

# 2. Reports: only for communities without one, or whose content changed.
for s in g.stale_reports():                # [{"status", "community_key", "level", ...}]
    if s["status"] == "orphan":            # its community no longer exists
        g.delete("Report", "community_key", s["community_key"])
        continue
    members = g.execute_nql(
        f'find e.name, e.description from (e:Entity)-[:IN_COMMUNITY]->(c:Community) '
        f'where c.key = "{s["community_key"]}"')
    title, summary, rating = llm_summarize(members)                 # your LLM
    g.upsert_community_report(s["community_key"], title, summary, rating=rating,
                              vector=embed(summary), model="m")    # your embedder

# 3. Global search over one level: retrieve, map, reduce.
q = embed(question)
hits = g.search_hybrid(vector=q, model="m", k=20, label="Report",
                       props={"level": 1}, hydrate=True)
partials = [llm_partial_answer(question, h["node"]["properties"]) for h in hits]   # map
answer = llm_combine(question, sorted(partials, key=lambda p: -p.score))          # reduce
```

The same retrieval in NQL, with the question's vector as a literal (an agent
behind the MCP server does this in one round trip):

```sql
find r.title, r.summary, r.rating, r.level from (r:Report)
where similar_to(r, vector = [0.12, -0.03, ...], model = "m", k = 20)

// members of a community, to write its report
find e.name from (e:Entity)-[:IN_COMMUNITY]->(c:Community) where c.key = "leiden/L1/..."
```

`similar_to` takes the K nearest reports of every level; keep the level you
want on the client, or use `search_hybrid(..., props={"level": L})` to filter
before ranking.

**The schema** (a convention; `upsert_community_report` writes it for you):

```
(:Community {partition, level, key, size})
(member)-[:IN_COMMUNITY]->(:Community)                  one edge per level
(:Community level L)-[:PARENT_OF]->(:Community level L+1)
(:Report {community_key, partition, level, title, summary, rating,
          generated_at, source_version})-[:SUMMARIZES]->(:Community)
```

- **One report per community**, keyed by `community_key`. Rewriting replaces
  it; the report keeps its node id and its embedding is refreshed.
- **Stable keys:** recomputing the communities keeps the key (and node id) of
  every community that overlaps a previous one by Jaccard ≥ 0.5, so its
  report stays attached. See [ALGORITHMS.md](ALGORITHMS.md#persisted-communities-with-stable-keys-0611-190-c).
- **`source_version`** is the community's **fingerprint**
  (`community_fingerprint(key)`): a hash of its members (label and properties)
  and of the edges between them (type and properties). Not only the member
  set: a new edge inside a community may not move it to another partition,
  yet it changes what its report should say.
- **`stale_reports(partition, level)`** lists `missing` (no report), `stale`
  (fingerprint changed) and `orphan` (the report's community no longer
  exists), sorted by level and key. An edge inside community C is also inside
  every ancestor of C, so C and its ancestors become stale and its siblings
  do not.
- Higher levels can be summarized from the reports of their children (follow
  `PARENT_OF`), as the reference GraphRAG does for large communities.

`python/scripts/global_search_sample.py` runs this end to end with a fake LLM
and embedder in `make check-python`.

## Measured

Python, 100k `Chunk` nodes with 64-dimension vectors, 20k `Entity`, 260k
edges, release wheel, same machine (`benches/retrieval.rs` reproduces it in
Rust; `python/scripts/graphrag_sample.py` is the functional guard).

| step | 0.6.7 | 0.6.8 |
|---|---|---|
| hybrid search k=10 (text + vector) | 0.20 ms | 0.20 ms; 0.21 ms with `hydrate=True` |
| KNN k=10 | 0.11 ms | 0.11 ms |
| fetch one hit by id | 327 ms (NQL `where c.id`, label scan) | 0.002 ms (`get_node`); 0.013 ms (NQL) |
| fetch the 10 hits | 3.3 s (10 NQL queries) | 0.016 ms (`get_nodes`); 0.031 ms (NQL `in`) |
| 1-hop expansion from one hit | 590 ms (NQL pattern) | 0.007 ms (`neighborhood`); 0.01 ms (NQL pattern seeded by id) |
| 1-hop expansion from the 10 hits | 5.9 s | 0.056 ms |
| 2-hop expansion from the 10 hits, both directions | ~17 s | 0.41 ms |
| whole cycle: hybrid k=10 hydrated + 1 hop of the 10 hits | ~9 s | 0.27 ms |
| **search + expand in ONE NQL query** (`similar_to` with the vector literal, k=10, 1 hop) | not possible | 0.35 ms (0.6.9) |
| same with `hybrid(text, vector)` in NQL | not possible | 132 ms (0.6.9): the pattern's label reached the hybrid filter as a label scan. Since 0.6.10 the label is checked on each branch's candidates: 0.99 ms at 100k chunks since the full-text branch asks tantivy only for the hits it uses (2.42 ms before; 16.2 ms → 0.89 ms at 10k). The rest is BM25 over every matching chunk: the bench matches ~57k of 100k on purpose |
| **two hops in ONE NQL query** (`hybrid` k=10, chunk → entity → related entity, `score(c)` on each row) | not possible | 1.35 ms at 100k chunks (0.6.19; one hop 1.11 ms in the same run): the second hop costs ~0.25 ms for ~60 rows |

These were measured with `ef_search` 30, the default until 0.10.12; the
default is now 100, about 1 ms more per vector search at 384 dimensions.
Fill in the exact numbers for your data with `make bench BENCH=retrieval`.

### Real embedding sizes: 384 and 1024 dimensions (0.6.11)

The table above uses 64 dimensions. Text embedders produce 384 (small
sentence models) or 1024 (large ones), so the vector index is measured
again at those sizes: `HnswIndex` alone, KNN k=10, 200 queries, recall@10
against an exact scan of the same vectors. Apple M3 Max (16 cores, 128 GB),
release build, 9 October 2026; `make bench BENCH=retrieval_dims` reproduces
it (`NOPALDB_BENCH_DIMS`, `NOPALDB_BENCH_SCALES` and `NOPALDB_BENCH_QUERIES`
change the grid).

The vectors are synthetic and clustered: 100 clusters with a 16-dimension
spread plus noise, normalized. That is how embeddings of real text behave
(nearby texts, nearby vectors), but real text scores lower: see
[Real text](#real-text-2wikimultihopqa) below.

| dims | vectors | build | orphans | index memory | p95, `ef_search` 30 | p95, `ef_search` 100 | exact scan | recall@10, ef 30 / 100 |
|---|---|---|---|---|---|---|---|---|
| 384 | 10k | 3.4 s | 78 (0.8%) | 35 MiB | 0.28 ms | 0.68 ms | 3.0 ms | 0.998 / 0.999 |
| 384 | 100k | 32 s | 864 (0.9%) | 317 MiB | 0.67 ms | 0.89 ms | 31 ms | 0.994 / 0.999 |
| 1024 | 10k | 9.9 s | 51 (0.5%) | 59 MiB | 0.72 ms | 1.9 ms | 8.9 ms | 0.997 / 0.997 |
| 1024 | 100k | 72 s | 810 (0.8%) | 565 MiB | 1.3 ms | 1.9 ms | 82 ms | 0.989 / 0.998 |

- At 100k, the index answers 35–60× faster than the exact scan and finds
  99% of the true top 10 or more. `ef_search` 100 buys the last point of
  recall for 1.3–1.5× the latency.
- *Orphans* are the points the graph cannot reach; every search compares
  them directly, so they are never lost (see
  [EMBEDDINGS.md](EMBEDDINGS.md)). They stay under 1% at both sizes.
- Memory is the index alone (vectors plus graph): 2.2× the raw vectors at
  384 dimensions (100k × 384 × 4 bytes = 147 MiB) and 1.45× at 1024
  (391 MiB), since the graph costs the same whatever the size of the
  vector. Budget it per embedding model loaded. Up to 0.6.11 a fresh build
  also held ~3.4 KB per point that the HNSW library reserved and never used
  (650 and 897 MiB at 100k; #206); an index reopened from disk did not.
- Building is the slow part: 72 s for 100k × 1024, paid once; the index is
  persisted, so reopening the database does not rebuild it.

**Uniform random vectors** are the worst case for any HNSW index: with no
structure, all points are almost equally far apart. The bench measures them
too, as a floor, not as a reference. At 100k, recall@10 is 0.11 / 0.24 at
384 dimensions and 0.08 / 0.18 at 1024, with 2.4% and 3.5% orphans and a
build of 119 s and 243 s. If your vectors look like that (hashes, random
projections), use the exact scan instead.

### Real text: 2WikiMultiHopQA

The synthetic recall above is optimistic. Measured on embeddings of real
text, `ef_search` 30, the default until 0.10.12, finds about 90% of the true
top 10, not 99%. That is why the default is now 100.

The corpus is the 54,957 distinct paragraphs of the `dev` split of
[2WikiMultiHopQA](https://github.com/Alab-NII/2wikimultihop), embedded with
two open models. The queries are 200 of its questions, embedded with the same
model, and recall@10 is again measured against an exact scan of the same
vectors. Three builds per row: HNSW builds in parallel and no two builds are
equal, so each figure is the range over the three. Apple M3 Max (16 cores,
128 GB), release build of 0.10.12, 2 November 2026.

| model (dims) | build | orphans | index memory | `ef_search` | p95 | recall@10 |
|---|---|---|---|---|---|---|
| all-MiniLM-L6-v2 (384) | 27–30 s | 1.0–1.1% | 220 MiB | 30 | 0.8 ms | 0.895–0.910 |
| | | | | 50 | 1.0–1.3 ms | 0.946–0.952 |
| | | | | 100 (default) | 1.7–2.1 ms | 0.978–0.981 |
| | | | | 200 | 2.8–3.1 ms | 0.990–0.994 |
| bge-large-en-v1.5 (1024) | 50–67 s | 1.1–1.2% | 353 MiB | 30 | 1.9–2.0 ms | 0.862–0.874 |
| | | | | 50 | 2.5–2.8 ms | 0.911–0.921 |
| | | | | 100 (default) | 3.9–4.7 ms | 0.957–0.964 |
| | | | | 200 | 6.3–6.5 ms | 0.985–0.989 |

The exact scan takes 15 ms at 384 dimensions and 43 ms at 1024.

- **100, the default, finds 96–98% of the true top 10** for 2–5 ms, still
  about 10× faster than the exact scan. Use 200 when missing a neighbour is
  costly (≥ 98.5%, still 5–7× faster), or 30 to trade recall for speed.
  Pass it per call: `knn_nodes(..., ef_search=200)` in Python,
  `ef_search = 200` in NQL `hybrid(...)` and `similar_to(...)`.
- The larger model loses more at the same `ef_search`. Its vectors are
  harder to search, not worse at retrieval: this table says nothing about
  which model finds the answer, only how much of the exact top 10 the index
  returns.
- Why lower than the synthetic data: a question is not a point of the same
  distribution as the paragraphs (it is shorter and phrased differently),
  and text embeddings spread over more directions than the 16 of each
  synthetic cluster.

To reproduce, prepare the data outside the repository and point the bench at
it:

```bash
python -m venv ~/.venvs/nopaldb-212 && ~/.venvs/nopaldb-212/bin/pip install sentence-transformers
~/.venvs/nopaldb-212/bin/python -I nopaldb/python/scripts/prepare_2wiki.py \
    --cache ~/.cache/nopaldb-212 --out ~/nopaldb-212
NOPALDB_BENCH_DATA=~/nopaldb-212 NOPALDB_BENCH_EF=30,50,100,200 \
    make bench BENCH=retrieval_dims
```

The script downloads the dataset (259 MB) and checks its sha256, pins each
model to a revision, and writes the paragraphs, questions and vectors with a
manifest of versions. Preparing both models took 23 minutes on the GPU of the
machine above (bge-large most of it). Licences: the 2WikiMultiHopQA
repository is Apache-2.0, its paragraphs are Wikipedia text (CC BY-SA), and
neither they nor their vectors are in this repository; all-MiniLM-L6-v2 is
Apache-2.0 and bge-large-en-v1.5 is MIT.

### Retrieval quality: does it find the answer?

The tables above measure whether the index returns the exact nearest
neighbours. This one measures whether retrieval finds **the paragraphs that
answer the question**, and how much expanding through the graph adds.

Same corpus: the 54,957 paragraphs of 2WikiMultiHopQA `dev`, with a
full-text index and the embeddings of each model. 1000 of its questions
(seeded sample), each with 2 or 4 supporting paragraphs (the gold).
recall@k is the share of the gold in the top k; MRR is 1 / the position of
the first gold paragraph in the top 10. Three builds per model, ranges over
the three. Same machine, 0.10.12 with the fix of #377 (before it, 31% of
these questions were a full-text syntax error).

**The graph comes from the dataset's triples, not from an extractor.** Each
paragraph is a `Chunk` linked by `ABOUT` to the `Entity` of its title; each
(subject, relation, object) triple of the dataset is an edge between
entities. Those triples are the reasoning steps of the questions, so two
graphs are measured:

- **complete graph:** every triple. It holds the path of every evaluated
  question: the ceiling of what expansion can add with a perfect graph.
- **graph without the sample:** only the triples that also appear in
  questions outside the evaluated 1000. No evaluated path leaks; what is
  left is what the rest of the dataset knows about the same entities (24%
  of the sample's triples).

Strategies: `vector` (KNN of the question), `hybrid` (`search_hybrid` with
the question's text and vector), and `hybrid + graph`: the top 5 of the
hybrid search as seeds, in their order, then the paragraphs of their
neighbourhood (depth 3, both directions, 200 nodes, 64 edges per node), then
the rest of the hybrid top 10. The top 5 is the hybrid's by construction;
the graph fills places 6 to 10.

| model | strategy | `ef_search` | recall@5 | recall@10 | MRR |
|---|---|---|---|---|---|
| MiniLM (384) | vector | 30 | 0.496–0.498 | 0.541–0.544 | 0.819–0.821 |
| | | 100 | 0.522–0.526 | 0.567–0.573 | 0.842–0.850 |
| | hybrid | 30 | 0.600–0.608 | 0.669–0.670 | 0.891 |
| | | 100 | 0.616–0.618 | 0.676–0.677 | 0.907–0.912 |
| | hybrid + complete graph | 100 | 0.616–0.618 | 0.895–0.896 | 0.906–0.912 |
| | hybrid + graph without the sample | 100 | 0.616–0.618 | 0.712–0.713 | 0.906–0.912 |
| bge-large (1024) | vector | 30 | 0.585–0.598 | 0.609–0.620 | 0.873–0.875 |
| | | 100 | 0.651–0.659 | 0.676–0.683 | 0.933–0.938 |
| | hybrid | 30 | 0.650–0.656 | 0.712–0.713 | 0.886–0.889 |
| | | 100 | 0.672–0.675 | 0.723–0.724 | 0.920–0.923 |
| | hybrid + complete graph | 100 | 0.672–0.675 | 0.927–0.928 | 0.920–0.922 |
| | hybrid + graph without the sample | 100 | 0.672–0.675 | 0.755–0.756 | 0.920–0.922 |

recall@10 by type of question (MiniLM, `ef_search` 100):

| type | share of `dev` | hybrid | + complete graph | + graph without the sample |
|---|---|---|---|---|
| compositional (A's B's C) | 42% | 0.62 | 0.91 | 0.66 |
| comparison (A or B, which is older?) | 24% | 0.93 | 0.93 | 0.93 |
| inference (A's grandparent) | 12% | 0.70 | 0.84 | 0.74 |
| bridge comparison (whose director is older?) | 22% | 0.49 | 0.85 | 0.55 |

- **Hybrid beats vector** by 0.04–0.13 of recall@10. With bge-large at
  `ef_search` 100, vector alone has the best MRR (0.93): the full-text
  branch adds paragraphs the question names, not always the first answer.
- **The graph adds what the graph knows.** With every reasoning step in it,
  recall@10 goes from 0.68 to 0.90 (MiniLM) and from 0.72 to 0.93
  (bge-large), most of it on the questions that need a hop (bridge
  comparison 0.49 → 0.85). With only what the rest of the dataset knows,
  +0.03. A graph built by your own extractor will land between the two,
  closer to whichever its coverage resembles. Comparison questions name both
  paragraphs and gain nothing.
- **BFS or PPR to order the expansion makes no difference here** (within
  0.004). Keep the seeds in search order: `neighborhood` already returns
  them first. Sorting the whole result by `ctx["score"]`, seeds included,
  with the hybrid scores as `seed_weights` drops MRR from 0.91–0.92 to
  0.47–0.51:
  RRF scores are almost equal (1/(60 + rank)) and do not keep the seeds
  apart.
- **`ef_search` 100 helps end to end, little for hybrid:** +0.01 recall@10
  and +0.02–0.03 MRR for hybrid; +0.03–0.07 recall@10 and +0.03–0.06 MRR
  for vector alone.

To reproduce, with the data of the previous section:

```bash
NOPALDB_BENCH_DATA=~/nopaldb-212 NOPALDB_BENCH_MODEL=minilm \
    make bench BENCH=retrieval_quality
```

`NOPALDB_BENCH_QUESTIONS` (default 1000), `NOPALDB_BENCH_SEEDS` (5) and
`NOPALDB_BENCH_EF` (`30,100`) change the run; the bench also prints a PPR row
and the recall@10 of every type for each graph.

Three more rows measure retrieval from entities and a planning idea:

- `plan oráculo` walks only `ABOUT` and the relations of the question's
  evidences, from the same seeds. It is not a shipped feature.
- `anclas por texto + BFS` starts from entities instead of paragraphs: the
  two entities `resolve_anchors` finds in a full-text index on `Entity.name`
  (`Top(2)`, see [Hybrid search](HYBRID_SEARCH.md#anchors-from-a-text)).
- `anclas por texto + plan oráculo` combines both.

Every top 10 is filled with the hybrid, so for each row the bench also
prints the context set: the paragraphs the strategy hands over before the
filling, with its size, precision and recall.

### Regression gate

The `retrieval-quality` workflow runs this bench every night, and on every
pull request that touches the bench, `prepare_2wiki.py` or the baseline:
full corpus, the same 1000 questions, MiniLM computed on CPU, `ef_search`
100. It fails when the recall@10 of any row drops more than 0.02 below
[`nopaldb/benches/retrieval_quality_baseline.json`](../nopaldb/benches/retrieval_quality_baseline.json),
and when a row is missing on either side. Three runs on the same data
differ by up to 0.007 (the parallel HNSW build is not deterministic), and
vectors computed on CPU or on a GPU by up to 0.004, so 0.02 is about three
times the noise. The baseline holds aggregate numbers only.

A change that moves the numbers on purpose updates the baseline in the same
pull request: run the bench with `NOPALDB_BENCH_EF=100
NOPALDB_BENCH_JSON=<file>` (or take the `retrieval-quality` artifact of the
pull request's run) and copy that file over the baseline. A row that rises
more than the tolerance prints a notice to raise it. Give both files as
absolute paths: `cargo bench` runs from `nopaldb/`.

```bash
NOPALDB_BENCH_DATA=~/nopaldb-212 NOPALDB_BENCH_EF=100 \
NOPALDB_BENCH_BASELINE=$PWD/nopaldb/benches/retrieval_quality_baseline.json \
    make bench BENCH=retrieval_quality
```

## Limits, and what comes next

- Edges are still read one by one from storage during expansion (the
  in-memory adjacency holds edge ids only). A typed adjacency that would
  remove those reads is an idea, not scheduled work.
- Since 0.6.10, `search_hybrid(label=...)` and NQL `hybrid()` no longer scan
  the label: each branch checks the label on its candidates (see
  [HYBRID_SEARCH.md](HYBRID_SEARCH.md#filter)). A label that is very rare among
  the nearest neighbours, and a filter with properties (`props=`), build an
  allowed set from the label's nodes; since 0.6.12 that set comes from the
  label index and reads only the label's nodes (#207).
- Since 0.6.12 every lookup by label reads a label index instead of every
  node: `get_nodes_by_label`, NQL `from (n:Label)`, the `labels=` scope of
  Leiden and the community reports. At 100k nodes, a label with 1 000 nodes
  takes 0.64 ms instead of 41.7 ms, and one with 10 nodes 0.006 ms
  (`make bench BENCH=graph_ops`, `label_lookup_100k`).
- NQL `similar_to` does not scan either: it asks the index for 4·K neighbours
  and keeps the first K of the label, escalating ×4 while short and falling
  back to the label's own nodes when the label is rare among the neighbours.
  Since 0.6.10 it returns K rows whenever the label has K embedded nodes
  (before, embeddings spread over several labels could leave it short).
- Since 0.6.10 NQL rows can carry the score: `score(c)` in FIND (cosine
  similarity with `similar_to`, RRF with `hybrid`). Mind the scale before
  cutting at a threshold: a cosine lives in `[-1, 1]` (`[0, 1]` for vectors
  without negative components), an RRF score is at most
  `2/rrf_k` (0.033 by default), so a cosine-style threshold on `hybrid` keeps
  nothing. Since 0.6.17 `rank(c)`, `text_score(c)` and `vector_score(c)`
  expose the raw pieces (#228): cut by `vector_score` or `rank` with `hybrid`,
  by `score` with `similar_to`. See the NQL reference § score.
- A seeded pattern is at most two hops (0.6.19, #231). The equalities and
  `in` lists on the searched variable are its universe (0.7.0, #214 phase
  2). The `where` predicates on the expanded nodes are expansion
  constraints: they never change which seeds the search picks (`k` counts
  seeds), so they can leave fewer than `k` rows, and since 0.8.4 they prune
  while expanding ([NQL semantics](NQL_SEMANTICS.md)). Searching with several
  patterns in the
  `FROM` is rejected by name.

See also [HYBRID_SEARCH.md](HYBRID_SEARCH.md), [EMBEDDINGS.md](EMBEDDINGS.md)
and the Python [API reference](python/API_REFERENCE.md).
