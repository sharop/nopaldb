# Hybrid search

`search_hybrid` fuses the two retrieval paths NopalDB already has —full-text
(tantivy) and vector (HNSW)— with **Reciprocal Rank Fusion**, plus an optional
label/property filter. It is how you query a second brain that was written with
[`upsert`](UPSERT.md): text relevance and semantic similarity in one ranked list.

## How RRF works

Each path returns candidates in rank order. A document's fused score is:

```
score(d) = Σ_path 1 / (rrf_k + rank_path(d))        # rrf_k default 60
```

RRF is **rank-based**, which is what lets it fuse two branches whose numbers
are not comparable: a BM25 score and a cosine distance live on different
scales, but their rank orders do not. A node that ranks well in *both* paths
outranks one strong in only one. The raw scores are still available for
inspection — see [Explaining a result](#explaining-a-result).

## API

- **Rust:** `Graph::search_hybrid(HybridQuery) -> Vec<HybridHit>`.
- **Python:** `graph.search_hybrid(text=None, vector=None, model=None, k=10, ef=None, label=None, props=None, text_index=None, rrf_k=60.0, hydrate=False, candidates=None, labels=None)` → `list[dict]` of `{node_id, score, text_rank, vector_rank}` (`hydrate=True` adds each hit's node; `candidates` is a list of node ids that bounds the universe, see [Candidate set](#candidate-set); `labels` searches several labels with one ranking, see [Several labels](#several-labels)).
- **Rust:** `Graph::search_hybrid_labels(HybridQuery, &[String]) -> Vec<HybridHit>` — the same search over several labels.
- **Rust:** `Graph::search_hybrid_explain(HybridQuery) -> HybridExplain` — same search, plus why each hit ranked where it did.
- **Python:** `graph.search_hybrid_explain(...)` with the same arguments except `hydrate` → `dict`.
- **MCP:** the `search_hybrid` tool (read-only).
- **NQL:** `where hybrid(n, "text", "ref_name", "model")` — see below.

Provide `text`, `vector`, or both. `vector` requires `model`. The full-text path
needs an index created with `create index on <Label>(<property>) type fulltext`.
If `text_index` is omitted, the index is the one on the filter's label, or,
without a label, the only full-text index in the graph. When that leaves none
or several, the search fails with an error that names them; it never guesses.
Until 0.11.9 it took the first index in the list: without a label the other
labels were never searched, and a label with no index of its own got another
label's, whose hits the label filter then dropped (#413). The query text is analyzed with **that index's analyzer**
(language stemmer, stop words, accent folding, configured at `create index ...
with (...)`; see the NQL reference), so for a non-English corpus the BM25
branch keeps its recall instead of degrading the fusion to vector-only.

**The text is a query, or plain words.** Valid [tantivy query
syntax](https://docs.rs/tantivy/latest/tantivy/query/struct.QueryParser.html)
is read as a query: `salsa AND "mole negro"`, `kitchen -mole`. Text that is
not valid syntax, such as a question a user typed (`When did the chef's
mother open her kitchen?`: the apostrophe opens a phrase that never closes),
is searched as its words, with none dropped or excluded. Until 0.10.12 it
was a syntax error; on 2WikiMultiHopQA that was 31% of the questions (#377).
Valid syntax that happens to be natural text keeps its meaning as a query:
`What is NOT allowed?` excludes `allowed`.

```python
hits = graph.search_hybrid(
    text="graph memory", vector=[...], model="e5-large",
    k=10, label="Chunk", props={"kind": "book"},
)
for h in hits:
    print(h["node_id"], h["score"], h["text_rank"], h["vector_rank"])
```

## Several labels

`labels=["Articulo", "Nota", "Persona"]` (Rust: `search_hybrid_labels`)
returns one ranking over the three labels, each searched through its own
full-text index. `props` and `candidates` apply to every label, and
`candidates` is only reduced by the labels, never widened. Not combinable with
`label` or `text_index`; a label without a full-text index, or with several,
is an error when the query has `text`.

The two branches fuse differently, because only one of them can be compared
across labels:

- **Vector:** a cosine distance means the same in every label, so the branch
  is one ranking over the union. Each label returns its top `k × overfetch`
  inside itself and the union is re-ranked by distance.
- **Text:** a BM25 score does not. Each index has its own vocabulary and
  document statistics, so the same score means different things in two
  indexes. Each label's text ranking enters the fusion as a path of its own:
  a node's text contribution is `1 / (rrf_k + rank in its label)`, and its
  `text_rank` is that rank. The best text match of every label therefore
  starts with the same weight, whatever the size of its label.

This is not a global BM25 ranking; it is the order RRF gives to rankers that
cannot be compared by score. A global BM25 would need statistics shared
across the indexes, or one index covering several labels. The vector branch
runs once per label. `search_hybrid_explain` does not take `labels` yet.

```python
hits = graph.search_hybrid(
    text="nopal", vector=[...], model="e5-large",
    k=10, labels=["Articulo", "Nota", "Persona"],
)
```

## Filter

`filter = {label?, props: [equalities]}` (AND). v1 supports label + equality;
ranges/OR are a follow-up. A value the property index cannot key (a list, an
object) is checked on the nodes (until 0.6.20 it silently matched nothing).
An equality is NQL's `=`: `{"n": 3}` keeps the nodes with `3` and with `3.0`,
and `{"n": 0}` the ones with `-0.0` (0.11.20, #540; until 0.11.19 it compared
by type).

**A filter is checked on the candidates before any set is built** (label-only
since 0.6.10; with properties since 0.7.0, #214 phase 2). Each path checks the
filter on its own candidates as it reads them, in rank order, and keeps the
first `k × overfetch` that pass. The ranks are the ones the allowed-set would
give, because each path is still restricted *before* the fusion, so the top-k
is computed inside the filter. Building the set instead means reading every
member: 132 ms at 100k chunks for a label, 327 ms for a property 90 % of the
chunks carry — for 40 candidates.

With properties the path watches its own pass rate. A **broad** filter (most
candidates pass) stays on it and costs about what the label alone costs. A
**selective** one builds the allowed set as soon as the rate of the first
rounds says the cap would run out before `k × overfetch` pass, or that the set
is small enough to rank exactly (see [Cost](#cost)): property-index lookups intersected,
the members read once to confirm the label and the whole filter. Until 0.6.20
every property filter built the set up front, which is right for a selective
filter and ×200 too slow for a broad one. A property with at most 512 members
skips the checked path altogether: a bounded read of the property index (at
most 512 keys, ~0.04 ms) finds it, and the set is built at once, exactly as
before. A label-only filter keeps its 0.6.10 behaviour exactly. The path
names keep the `label_` prefix from when only a label took this path
(callers read them as strings).

Measured at 100k chunks (64 dims, `k = 10`, text + vector, release; medians
of 15, ±50 % between runs in the costly rows), `search_hybrid(label, props)`:

| property carried by | 0.6.20 | 0.7.0 |
|---:|---:|---:|
| 90 % | 767 ms | 2.3 ms |
| 50 % | 256 ms | 3.9 ms |
| 10 % | 66 ms | 13–22 ms |
| 2 % | 44 ms | 40 ms |
| 1 % | 13.6 ms | 14 ms |
| 0.5 % | 3.9 ms | 4.0 ms |
| 0.02 % | 0.27 ms | 0.27 ms |

The label alone costs 1.7 ms and no filter 1.4 ms, both unchanged. The band
around 1–5 % is the expensive one on both versions: the set was too big for
the exact vector branch (1024) and the filtered HNSW walk pays for its
selectivity (see [Cost](#cost)). Since 0.8.2 the exact branch's cutoff grows
with the index (4,642 at 100k), and the 2 % row drops to ~9 ms. The 5 % row
does not move: its set is above the cutoff, and most of its cost is building
the set, not ranking it.

- **Text path** (`text_path = "global_label_checked"`): a full-text index
  already belongs to one label, so with the index of the filter's label the
  check only confirms.
- **Vector path** (`vector_path = "label_checked"`): it asks the index for
  `k × overfetch` neighbours. When fewer of them pass, it asks again with 4×
  as many, up to 4096. If the filter is still that rare among the neighbours
  (or, with properties, predicted to be), it falls back to the allowed set and
  the exact branch below, so the result is never short because of the
  shortcut.

NQL `hybrid()` always passes the pattern's label as a filter, and since 0.7.0
the equalities and `in` lists of the `where` on the searched variable (see
[NQL `hybrid()`](#nql-hybrid)), so it takes this path too.

**Nothing outside the allowed-set is ever returned**, at any selectivity. That
is a hard guarantee, independent of how either path resolved the query.

## Candidate set

A filter says *which properties* a hit must have. Sometimes the caller already
knows *which nodes* are eligible — the chunks of the document the user
selected, an ACL, `tenant ∩ case ∩ authorized documents` resolved upstream —
and wants the ranking computed inside exactly that set. Since 0.6.15 (#214)
`search_hybrid` takes that set as `candidates`:

```python
hits = graph.search_hybrid(
    text="plazo de entrega", vector=q, model="e5-large", k=8,
    label="Fragment", props={"tenant_id": "B"},
    candidates=[chunk_id for chunk_id in authorized_chunks],
)
```

A candidate set is **not another filter: it is the definition of the universe
the retrieval runs in**. Two invariants hold, and both are tested
(`tests/candidate_set_test.rs`, including a property test over random subsets):

1. **It changes the scorable universe, never the score.** The result is
   `top-k(query, C)`, not `top-k(query, D) ∩ C`. The BM25 score and the cosine
   distance a node gets inside the set are the ones it gets without it: the
   text path scores the set in tantivy with the index-wide IDF
   (`term_set_over_allowed`), the vector path ranks the set's vectors exactly
   (`exact_over_allowed` / `exact_index`).
2. **It is never widened.** `label` and `props` can only keep or shrink the
   caller's set: every hit is a member of `candidates`. Ids that do not exist
   never score. That is what makes the set usable as an ACL.

Why it matters: the shape of #213 reappears on the caller's side whenever a
selection is applied *after* the search. One integrator's case: 65 fragments
in the same tenant and case, the only fragment of the selected document behind
64 closer distractors; asking for 32 inside the tenant filter and keeping the
document afterwards returned nothing, because the fragment was never in the
32. As a candidate set it comes back with a rank in both branches.

How the set is built, and what `search_hybrid_explain` reports as
`candidate_set = {source, caller_size, size}`:

| `candidates` | filter | universe | `source` |
|---|---|---|---|
| none | none | the whole graph | `unrestricted` |
| none | label only | the label, checked on each path's candidates (no set, `size = None`) | `filter` |
| none | with props | property index ∩ …, label confirmed on the survivors | `filter` |
| ids | none | the ids as given, unread: `size = caller_size` counts the distinct ids passed, not nodes confirmed to exist or to carry an embedding, so fewer hits than `size` here is not a filter effect | `ids` |
| ids | any | the ids are the seed of the same pipeline: property lookups intersect into them, the label is confirmed on what survives (`size ≤ caller_size`) | `ids_and_filter` |

`size` is the set both paths ran in, and `caller_size` the distinct ids the
caller passed (duplicates count once). A hit that is missing with
`size < caller_size` was left out when the set was built — by the filter — not
outranked; that is the question `allowed_set_size` alone could not answer.
Only a filter reads the ids: without one, an id that does not exist still
counts in `size` and simply never scores, so to confirm membership of a
caller set without a filter, pass `label` as well.

Cost is proportional to the set, not to the corpus. Measured on the
`retrieval` bench (100k chunks, 64 dims, release, k = 10, redb) with a set of
65 ids, what a tenant ∩ case leaves in one measured deployment; the second
column is 0.6.15, the third 0.6.16 (#224):

| query | 0.6.15 (ms) | 0.6.16 (ms) |
|---|---|---|
| text only, 65 candidates (term set) | 0.16 | 0.16 |
| vector only, 65 candidates (exact over the set) | 3.5 | 0.013 |
| text + vector, 65 candidates | 3.0 | 0.19 |
| text + vector, 65 candidates ∩ `{label, props}` (tenant lookup + label confirmed on the set) | 4.5 | 0.80 |
| text + vector, no set, no filter (reference) | 0.91 | 0.82 |

Until 0.6.15 the vector side dominated for two reasons that had nothing to do
with ranking: the exact path read each of the set's vectors from storage, and
opening the embeddings keyspace for that read was, on redb, a write
transaction per query that also dropped every cached read table (the
hydration that followed paid it again: 17 µs → 5.7 ms). Since 0.6.16 the
exact path takes the vectors from the index itself, which already holds them
in memory, and the embeddings keyspace is cached like the others. What is
left with a filter is the property lookup and the label confirmation on the
set. Since 0.11.18 (#519) a label-only filter confirms the label by reading
just the label of each member's record, without decoding the node (its
properties, its text): that decoding was most of a search over a set of
thousands of members, and grew with the set. A filter with properties still
reads the whole node, since it checks them on it. The record decides in both
cases, not the label index, which can hold an entry for a label the node no
longer has.

The NQL `where` restricts the universe since 0.7.0 (see [NQL
`hybrid()`](#nql-hybrid)). Since 0.9.0 (#214 phase 2b) a Leiden community
can be the universe too: `graph.community_members(key, via=…)` returns its
member ids for `candidates`, and NQL has `in_community(...)`; the ids of a
`neighborhood(...)` result (optionally bounded with `within=`) can be passed
as `candidates` the same way.

### How the text path applies the filter

The text path is **complete** under a filter: every allowed document that
matches the text is a candidate, whatever the selectivity. `text_path` in
`search_hybrid_explain` says how that was reached:

| Situation | `text_path` | Recall |
|---|---|---|
| no filter | `global`: top `k × overfetch` by BM25 | the top-N *is* the answer |
| label-only filter, or a broad property filter | `global_label_checked`: global top-N, filter checked in rank order, fetch escalated ×4 | complete |
| property filter, allowed-set ≤ 512 | `term_set_over_allowed`: tantivy scores **only the allowed ids** (a term set over the stored `node_id`, AND-ed with the text); no global query | complete |
| property filter or `candidates`, larger allowed-set, enough allowed documents inside the global top-N (fetch escalated to 1000, see below) | `global` | complete |
| property filter or `candidates`, larger allowed-set, the fetch reaches 1000 still short (or its pass rate says it would) | `global_then_term_set`: the allowed-set scored in chunks of 512 and merged | complete |

The question the branch answers is always *top-k of the text within the
allowed-set*; the global top-N is only an opportunistic way to compute it,
never a definition of the result. The scores are the same on every path —
the term set contributes 0 to the score, and BM25's IDF is index-wide — so a
document ranks where the global top-N would rank it; the filter only decides
which documents are looked at.
A short text branch under a filter therefore means *no more allowed documents
match the text*, which is what a RAG layer needs before it abstains.

**Cost.** The global top-N costs what BM25 over every matching document
costs (0.25 ms per request at 100k chunks that all match); the term set
costs ~4.3 µs per allowed id regardless of corpus size (8 ids → 0.09 ms,
128 → 0.68 ms, 512 → 2.2 ms, 1000 → 3.8 ms, 4000 → 12 ms; `text_filter`
bench, release). The 512 cutoff is where a term set costs about what the
escalation it replaces (128 → 512 → 1000 global hits, ~2 ms) costs; it is
also why small sets skip the global query altogether: that query's cost
grows with the documents that contain the term (corpus size), the term
set's does not. Queries
whose allowed-set is large *and* whose allowed documents all rank behind
1000 foreign ones pay both — the rare case, and the only one that was wrong
before. End to end at 100k chunks (`retrieval` bench, release): text-only
with a filter that leaves 20 chunks 0.23 ms, with one that leaves 1% (1000
chunks, the chunked fallback) 11.4 ms; the same searches with a vector too
2.4 ms and 17.5 ms; unfiltered 0.60 ms.

How the global fetch grows depends on what is known before it. A property
filter asks for twice the candidates first and then for what the measured
pass rate says is needed. Since 0.11.18 (#521), a caller set (`candidates`)
larger than 512 sizes its first fetch by the share of the index the set
holds: a set holding a tenth of the indexed documents asks for about ten
times the candidates, plus 25 %, up to 1000, instead of escalating ×4 from
the candidates over three or four rounds that read the same documents again.
From the second round on, the measured pass rate sizes each fetch, as with a
property filter. Unlike a property filter, it does not cut the escalation
short before the cap: the chunked term set that would follow grows with the
set, not with the cap, so a wrong cut would cost more than the rounds it
saves. The share assumes members spread at random over the index. For a set
whose members rank first by BM25, the first fetch is larger than needed, which
costs one bigger round, bounded by the cap. Members with no text in the index
make the share look larger, so the first fetch comes out short and the
measured rate takes over. The first fetch is not sized by the measured rate
alone, because a first round of `candidates` is too small a sample.

The cutoff is by set size only. A *rare* query term makes the global path
cheap (0.02 ms per request, 0.56 ms for the whole escalation at 1% document
frequency) while the term set still costs its 2.3 ms at 512 ids, so sets of
a few hundred with rare terms pay more than they could; choosing by term
frequency as well is not implemented. (Making a graph predicate — a
community, a neighbourhood, an id list — the candidate space of both branches
is the `CandidateSet` of #214, shipped through 0.9.0.)

The allowed-set itself starts from the property index (ids only) and the
label is confirmed on those candidates; until 0.6.12 it started from the
label, reading every node of it (197 ms for a 100k-node label, whatever the
filter left).

> **Changed in 0.6.13 (#213).** Before, the text path fetched a *global*
> top-N by BM25 (escalating to 1000) and filtered afterwards, treating the
> 1000 cap as "no more matches". With a selective filter the allowed
> documents could all sit behind 1000 foreign ones — 1 allowed fragment
> among 1024 that contain the term returned **0 hits** with
> `underfilled = true` — the same design the vector path had dropped in
> 0.5.5. Nothing disallowed ever leaked; the result was incomplete. Queries
> that filled their candidates before are unchanged (same documents, same
> order, same scores); the ones that came back short now come back complete,
> and in a text+vector search a document that only the vector branch found
> now carries its text rank too, so it can move up in the fusion.

### How the vector path applies the filter

Recall — *finding all the allowed neighbours that exist* — depends on which
branch runs. The planner picks one from the allowed-set cardinality and the
index size:

| Situation | Branch | Recall |
|---|---|---|
| index ≤ 1024 vectors | exact scan over every point, then filter | exact |
| allowed-set ≤ `100 × ∛N` (at least 1024) within a larger index of N vectors | exact cosine over just the allowed vectors | exact |
| larger allowed-set | HNSW walk with the predicate applied natively during traversal, escalating `ef_search` until `k` allowed hits are collected (capped) | approximate |

The middle row is the important one: with a selective filter, scoring the
allowed vectors directly is both exact *and* cheaper than walking a large
graph, so a narrow query does not pay for the index being big.

Only the last row is approximate. If it collects fewer than `k` allowed hits it
stops at the escalation cap rather than walking the whole index — so a result
shorter than `k` means "no more allowed neighbours were found", which is not
always the same as "no more exist".

### Cost

A filtered HNSW walk gets *more* expensive as the filter gets *more*
selective: fewer allowed points means the traversal explores further before its
result heap fills. The exact branch costs the opposite way: it reads and scores
every allowed vector, so it grows with the size of the set and does not care
how the set compares to the index. Measured with `benches/exact_threshold.rs`
on a 100k-vector index (clustered data, a random allowed set, 40 candidates =
`k × overfetch`, `ef_search = 30`, release; median of 40 queries):

| dims | allowed-set | share | exact | filtered walk | walk recall |
|---:|---:|---:|---:|---:|---:|
| 64 | 1,000 | 1 % | 0.37 ms | 18 ms | 0.998 |
| 64 | 5,000 | 5 % | 1.4 ms | 3.6 ms | 0.999 |
| 64 | 10,000 | 10 % | 1.9 ms | 1.9 ms | 0.998 |
| 64 | 50,000 | 50 % | 13 ms | 0.77 ms | 0.994 |
| 384 | 1,000 | 1 % | 0.99 ms | 33 ms | 0.994 |
| 384 | 5,000 | 5 % | 4.5 ms | 6.8 ms | 0.999 |
| 384 | 10,000 | 10 % | 9.1 ms | 3.7 ms | 0.999 |
| 1024 | 1,000 | 1 % | 1.7 ms | 56 ms | 0.991 |
| 1024 | 5,000 | 5 % | 8.5 ms | 12 ms | 0.999 |
| 1024 | 10,000 | 10 % | 17 ms | 6.8 ms | 0.999 |

So the crossover is not a fixed size: it moves with the index. Measured, the
exact branch stays cheaper up to ~4–7k allowed nodes on a 20k index, ~6–9k on
100k, and ~12k (384 dims) to ~17k (64 dims) on 1M; higher dimensions bring it
down. The planner uses **`100 × ∛N`** allowed nodes for an index of N vectors,
never less than 1024: 2,714 at 20k, 4,642 at 100k, 10,000 at 1M. It sits
under every measured crossover, so wherever the exact branch is chosen it is
also the cheaper one, and it is exact.

> **Changed in 0.8.2 (#254).** The cutoff was a fixed 1024, measured in 0.5.5
> when the exact branch read every vector from storage (~30 µs each). Since
> 0.6.16 it reads them from the in-memory index (#224), so it can afford far
> larger sets. On 100k chunks, `search_hybrid(label, props)` with a property
> carried by 2 % of them went from 34–36 ms to 8.4–9.4 ms (and became exact);
> no other selectivity moved (`benches/hybrid_props_band.rs`).

Queries whose allowed-set lands just over the cutoff on a very large index are
still the costliest case; partitioning the index by the filtering property is
the answer there.

> **Changed in 0.5.5.** Before, the vector path fetched `k × 4` *global*
> neighbours and filtered them afterwards. With a selective filter the allowed
> neighbours were often not among those candidates, so the search silently
> returned fewer results than it should have — measured recall dropped to
> **0** at ~1% selectivity while the exact answer had `k` hits available.
> Output was never wrong (nothing disallowed leaked), just incomplete.

## Explaining a result

The RRF score orders results but does not explain them. It is a sum of
reciprocal *ranks*, so it cannot tell you whether a document rose through
text, through vectors, or both — nor how strongly. `search_hybrid_explain`
runs the same search and keeps the raw numbers the fusion consumes and throws
away.

```python
e = graph.search_hybrid_explain(text="cactus", vector=[...], model="e5-large", k=5)

for h in e["hits"]:
    print(h["node_id"], h["text_rank"], h["text_score"], h["vector_rank"], h["vector_distance"])

print(e["vector_path"], e["text"], e["vector"])
```

Per hit: `text_score` is the raw BM25 score, `vector_distance` the cosine
distance (0 = identical). Each is `None` when the hit did not come through
that branch — "no score" rather than a zero that would read as "scored badly".

Globally it reports the configuration that was actually **used**, including
what you did not choose: the resolved `text_index`, the effective `ef_search`
(see *How hard the vector branch searched*),
`candidates` (= `k × overfetch`), `allowed_set_size` when the filter built
an allowed set (`None` with a label-only filter resolved as `label_checked`)
and `candidate_set = {source, caller_size, size}`: where the universe came
from and its size before and after the filter (see *Candidate set*).

Each branch reports `{requested, returned, underfilled}`. Underfill is the
question a short result cannot answer on its own. For the text branch,
`text_path` (0.6.13) names the path taken and every one of them is complete
under a filter — a short text branch means no more allowed documents match
the text. For the vector branch, read `vector_exact` (0.6.14, #218): `True`
means the branch had recall = 1, so a short result means there genuinely are
no more allowed vectors; `False` means the HNSW walk found no more, which is
not the same. It is resolved from `vector_path` and the index size, so the
caller does not need the table below, which is there to say *why*:

| `vector_path` | What ran | `vector_exact` |
|---|---|---|
| `exact_over_allowed` | small allowed set over a large index: exact cosine over just those vectors, read from the index itself (0.6.16, #224). "Small" counts the members with a vector: a large set with few vectors also takes this path (0.11.18) | `True` |
| `exact_index` | filter over an index of at most 1024 points: the index scans every point and applies the predicate | `True` |
| `hnsw_filtered` | HNSW walk with the predicate applied during traversal, `ef_search` escalated up to 4096 | `False` |
| `unfiltered` / `label_checked` | plain KNN on the index (the label checked on the candidates in rank order) | `True` while the index has at most 1024 points and reads exactly, else `False` |

Until 0.6.13, a filter over a small index was reported as `hnsw_filtered`
although the index had scanned it exactly, and `unfiltered` was documented as
exact at any size. A caller abstaining on a short result would read a
definitive answer as an uncertain one; the flag closes that gap.

### How hard the vector branch searched

`ef_search` is the `ef` the vector index actually used, and `ef_requested`
is the one asked for, from the call or the default. Since 0.11.18 (#511)
`vector_search` reports the whole trace:

| Key | Meaning |
|---|---|
| `ef_effective` | `None` on an exact scan (`exact_over_allowed`, `exact_index`, or a small index read whole), where `ef` does not apply. On `hnsw_filtered`, the value after the ×4 escalation, capped at 4096. On `unfiltered` and `label_checked`, at least the neighbours asked for. |
| `rounds` | Index searches of the route that resolved the branch. These are the escalation attempts on `hnsw_filtered` and the fetch rounds on `label_checked`; any other route takes one. |
| `index_underfilled` | That route returned fewer candidates than requested. |
| `stop` | `exact_scan`, `filled`, `ef_cap` (the escalation reached its cap and the branch is still short, so a short result may only mean the walk found no more), or `index_exhausted` (the walk covered the whole index). |
| `label_check` | `{rounds, last_fetch, fell_back}` when the `label_checked` attempt ran. It is kept when the attempt gave up and the allowed set resolved the branch: `vector_path` then names the final route. |

```python
e = g.search_hybrid_explain(vector=q, model="m", k=10, candidates=ids)
e["vector_path"]                    # "hnsw_filtered"
e["ef_requested"], e["ef_search"]   # 100, 4096
e["vector_search"]["stop"]          # "ef_cap": escalated to the cap, still short
```

Until 0.11.17, `ef_search` carried the requested value on every route, so an
exact scan reported 100 and a walk escalated to the cap reported the value it
started from.

One case to recognise: the route is chosen by the size of the allowed set,
not by how many of its members have a vector. A large `candidates` list with
few embedded members walks the graph and escalates to the cap (`ef_cap`),
where an exact scan of those few would have been enough. Pass only the
embedded ids when you know them.

`search_hybrid` is the same computation with the trace dropped — it delegates
to the explaining version rather than duplicating it, so asking for the
explanation cannot change the result.

## Anchors from a text

A retrieval over a knowledge graph often starts from the entities a
question names and walks from them. `resolve_anchors` (0.11.11) finds those
entities with a full-text search over the nodes of one label, then a
**cutoff** decides how many candidates become anchors. The candidates it
leaves out come back in `discarded`, each with the reason, so the caller (or
a model) can revise the decision.

```python
r = graph.resolve_anchors("Who directed the film the river port appears in?", "Entity")
seeds = [a["node_id"] for a in r["anchors"]]
context = graph.neighborhood(seeds, depth=2, direction="both")

for d in r["discarded"]:
    print(d["node_id"], d["text_score"], d["reason"])  # "below_cutoff" | "over_max_anchors"
```

```rust
use nopaldb::{AnchorCutoff, AnchorQuery};

let mut q = AnchorQuery::new("Who directed the film the river port appears in?", "Entity");
q.cutoff = AnchorCutoff::RelativeToTop(0.8);
let report = graph.resolve_anchors(q).await?;
```

| cutoff | keeps |
|---|---|
| `"top"`, `n` (`Top(n)`, default `n=2`) | the first `n` by BM25 |
| `"relative"`, `ratio` (`RelativeToTop`) | those with BM25 ≥ `ratio` × the first one's |
| `"gap"`, `ratio` (`Gap`) | candidates until the first drop below `ratio` × the previous one |

- **Why BM25 and not the fused score.** The RRF score is a sum of reciprocal
  ranks, nearly flat over the first ranks, so it cannot say how far the
  second candidate is from the first. The cutoff works on the raw BM25 of
  candidates of the *same* query. BM25 is not comparable across queries,
  which is why no rule has an absolute threshold.
- **Why `Top(2)` by default.** It was measured on a multi-hop question set
  (2WikiMultiHopQA) whose questions name one or two entities. There, no
  score rule beat it: BM25 scores the second right entity like a
  near-homonym, so a relative cut gives fewer, cleaner anchors
  (`RelativeToTop(0.8)`: 3.3 paragraphs at 0.83 precision against 3.9 at
  0.66), not a better trade. With other text the right count is different;
  that is what `discarded` is for.
- `max_anchors` (default 5) caps the anchors **after** the cutoff;
  candidates the cutoff kept beyond the cap are `over_max_anchors`.
  `pool` (default 10, raised to `max_anchors`) is how many candidates are
  fetched and judged. `discarded` covers that pool only, not the whole index.
- The label's full-text index is resolved as in `search_hybrid` (or named
  with `text_index`), and `candidates` restricts the universe the same way.
  A label with no full-text index is an error, even for an empty text; a
  text with no words gives an empty report.
- It is text-only. Typos, aliases and coreference are out of scope: the
  index's analyzer decides what matches.

`resolve_anchors` delegates to `search_hybrid_explain`, so it searches
exactly like the hybrid search.

## NQL `hybrid()`

`hybrid(n, "text", "ref_name", "model")` in a WHERE clause filters the pattern to
the top-K hybrid results, best first. The vector is the embedding of the
reference node resolved by its `name` property (the same convention as
`similar_to`), or — since 0.6.9 — a literal written in the query:
`hybrid(n, text = "…", vector = [0.1, -0.2, …], model = "m", k = 10)`, with
`text` and/or `vector`. K is `k = N`, else the query `LIMIT` (default 10). Since
0.6.17 the FIND can project `score(n)` (RRF, at most `2/rrf_k`), `rank(n)`,
`text_score(n)` and `vector_score(n)` (#228; see the NQL reference § score for
the scales and the right threshold for each). The
top-K is computed **inside the FROM pattern's label**: `(n:Chunk)` becomes the hybrid filter, so a better-matching
node of another label cannot push a `Chunk` out of the K (before 0.5.19 the
search ran over every label and the stream dropped the foreign hits afterwards,
which with `limit 1` could leave the query with zero rows).

Every parameter of `HybridQuery` is reachable through named options (after the
four positional arguments, or in the all-named form):

```nql
find n.name, n.body
from (n:Chunk)
where hybrid(n, "graph memory", "current_query", "e5-large",
             rrf_k = 30, ef_search = 128, overfetch = 8, text_index = "Chunk_body")
limit 10
```

| option | type | default | meaning |
|---|---|---|---|
| `rrf_k` | number > 0 | 60 | the RRF constant; lower makes rank 1 weigh more |
| `ef_search` | integer ≥ 1 | 100 | HNSW beam width for the vector branch (30 until 0.10.12) |
| `overfetch` | integer ≥ 1 | 4 | each branch fetches `K × overfetch` candidates before fusion |
| `text_index` | string | auto | full-text index name, as `create index` returned it (`Label_property`, or `Label_property_fulltext` when the property also has an equality index); auto picks the only full-text index of the label |

An unknown option, a value of the wrong kind, or a wrong number of positional
arguments is a validation error that names the problem. (Until 0.5.19 a
malformed `hybrid(...)` was silently ignored and the predicate passed every
node.) `explain find ...` prints the effective parameters, defaults included
(a literal vector shows as `<literal dim=N>`, never its components):

```
Hybrid: hybrid(n): text="graph memory" ref="current_query" model="e5-large" k=10 rrf_k=30 overfetch=8 ef_search=128 text_index=Chunk_body filter.label=Chunk
```

**The `where` is the universe (0.7.0, #214 phase 2).** The equalities and
`in` lists on the searched variable (`c.tenant = "t7"`, `c.lang in ["es",
"pt"]`, `c.id in [...]`, the pattern's inline properties) go into the filter,
so `k` is the top-k inside them, with the same planner as above; the rest of
the `where` applies to the rows and the whole `where` is re-applied, so a
pushed predicate never admits a row that fails it. `rank(n)` and `score(n)`
are computed in that universe (as `search_hybrid(props=...)` does). The search
must be a condition of the top-level `and`: under `or` it is a validation
error (until 0.6.20 the `or` branch was silently lost). EXPLAIN prints the
pushed predicates on a `Search universe:` line. Full rules in the
[NQL reference](en/NQL_REFERENCE.md#vector-and-hybrid-search-in-where).

`in_community(c, key[, via = "MENTIONS"])` (#214 phase 2b) adds a materialized
community to that universe: its members, or the nodes with a `via` edge to
one of them. The ids are read from the community's edges and passed to the
search as a candidate set, intersected with `c.id in [...]` and filtered by
the label and properties like any other set (see [Candidate set](#candidate-set)).

The search can also seed a pattern of one or two hops — search and expand in
one query, `score(c)` on every expanded row (`EXPLAIN` says `PATTERN PIPELINE
(seed: HYBRID, hops: 2)` and a `Seeds:` line with `k` and the `LIMIT`); see
[GRAPHRAG.md](GRAPHRAG.md) for the placement rules.

## Limits & notes (v1)

- The fusion itself uses rank, not score — that is what makes RRF work across
  two branches whose numbers are not comparable. The raw scores are still
  available for inspection via `search_hybrid_explain`. Choose the right
  property when creating the full-text index (it is per-property).
- `search_hybrid` sees **committed** state; a freshly added embedding is
  inserted into the cached HNSW index by `add_node_embedding` (0.5.19) and is
  visible to the next search.
- Follow-ups: per-path weights; range/OR filters. In NQL, the predicates on
  the *expanded* nodes of a one- or two-hop pattern are expansion
  constraints. They never change which seeds the search picks, so they can
  leave fewer than K rows. Since 0.8.4 they prune while expanding, with the
  same rows. Ranges and other non-equality predicates on the searched
  variable apply to its rows, with the same effect. Since #384, a search
  can also have several patterns in the `from`: the first one expands from
  the seeds and the others that reach the searched variable are its
  universe, so they do fill K. See [NQL
  semantics](NQL_SEMANTICS.md#2-search-the-universe-seed-constraints-and-expansion-constraints).
