# NopalDB Query Planner

**Vigente para**: 0.9.x (revisado 2026-10-26). El plan que imprime `EXPLAIN` es el que se ejecuta ([test de honestidad](../nopaldb/tests/nql_explain_honesty_test.rs)); no hay hints de query.

---

## What it decides / Qué decide

For a `find` over a single node pattern, the executor picks **how the first
nodes are fetched**. There are three strategies:

| Strategy | When | Cost |
|---|---|---|
| `ID LOOKUP` | `where n.id = "<uuid>"` or `n.id in [...]` | point reads by id |
| `INDEX SEEK` / `INDEX SEEK (IN)` | `where n.prop = <literal>` or `n.prop in [...]` (alone or inside an `AND`) **and** a `Hash` or `BTree` index exists on `Label.prop` | index lookup, then the rest of the `where` on those rows |
| `LABEL SCAN` | anything else | reads every node of the label |

What it does **not** do:

- **No range seeks.** `n.age > 50`, `<=`, and `order by` never use an index,
  `BTree` included: they scan the label.
- **No join reordering.** A pattern with relationships runs as a
  `PATTERN PIPELINE` from its first node, in the order written. That first
  node is seeded by `similar_to`/`hybrid`, by an id lookup, or by an
  equality index (see [Patterns with relationships](#patterns-with-relationships--patrones-con-relaciones));
  it never starts from the last or a middle node.
- **No hints** (`USE INDEX` does not exist) and no SQL syntax: queries are NQL
  (`find … from (n:Label) where …`), see the [NQL reference](en/NQL_REFERENCE.md).

When an equality index exists it is always used; the cost model below only
adds an estimate (and a note when it would have preferred the scan).

### Patterns with relationships / Patrones con relaciones

Since #555, the first node of each pattern with relationships, and
each single-node pattern of a `from` with several patterns, starts from an
equality index when it has one:

- the node has a label, and a `Hash` or `BTree` index exists on
  `Label.prop`;
- the equality is `v.prop = <literal>` or `v.prop in [...]` on that node,
  alone or as a part of the root `and` of the `where`, or the inline map
  `(v:Label {prop: <literal>})`. The `where` comes first; then the inline
  keys, in alphabetical order. The first one with an index is used;
- the value is a scalar (number, text, boolean or `null`). Lists, objects,
  `id` and `label` keep the scan.

The index only proposes candidates. Each one still passes the label, the
class-node rule, the statement universe, the inline map and the whole
`where`, so the rows are the same as with the scan. They also come out in the
same order: the candidates are read in id order, which is the order of the
label scan. A value repeated in the `in` gives each node once. `3` and `3.0`
are the same value, as with `=` (#540).

It does not apply with `similar_to`/`hybrid` (the search fixes the
candidates), with that node's id in the `where` (point reads), with `or`, `not`, `not
in` or ranges, with `at timestamp` (the past has no user indexes), or, for
the `where` part, with the path VM (`return`, `init`/`gather`,
`path_eval`), whose `where` uses another evaluator. A value shared by half of
the label is not slower than the scan: the candidates are read in batches of
512, in id order. If the index gives no candidates, or fails, the pattern
scans the label, as the single-node `INDEX SEEK` does: the scan confirms the
zero (`Seed: LABEL SCAN; the index … gives no candidates, and the scan
confirms it`).

EXPLAIN says which index seeds the pattern, or why not when there is an
equality without an index:

```
Strategy: PATTERN PIPELINE
  Reason: el patrón tiene relaciones (pipeline de patrones)
  Seed: LABEL SCAN; no equality index (hash or btree) on Reader.code

Strategy: PATTERN PIPELINE (seed: INDEX SEEK)
  Reason: el patrón tiene relaciones (pipeline de patrones)
  Seed: INDEX SEEK (Reader_code) on Reader.code from the WHERE, candidates: 1, in id order
```

With several patterns there is a line per pattern
(`Pattern 2 seed: INDEX SEEK (…)`). A query with no such equality keeps its
plan text.

---

## EXPLAIN

```python
graph.create_index("Person", "email", "hash")
print(graph.execute_nql('explain find n.name from (n:Person) where n.email = "p1@example.org"').explain)
```

Real output (0.9.3):

```
Query Execution Plan
====================
Strategy: INDEX SEEK
  Index: Person_email (tipo Hash)
  Label: Person
  Predicate: email = p1@example.org
  Runtime fallback: label scan si el índice regresa vacío o falla.
Planner estimate: ~2 rows, cost 10.2
```

Without the index, or with a range:

```
Strategy: LABEL SCAN
  Label: Person
  Predicate: email = p1@example.org
  Reason: no existe índice para Person.email (crear con CREATE INDEX).

Strategy: LABEL SCAN
  Reason: la condición no es `var.prop = literal` ni `var.prop in [...]` (ni un AND que los contenga)
```

On a very small label the estimate can favour the scan; EXPLAIN then adds
`Cost note: el modelo de costos preferiría LABEL SCAN (label chico); la
ejecución usa el índice de todas formas.`

Other strategies you may see: `ID LOOKUP`, `INDEX SEEK (IN)`,
`PATTERN PIPELINE` (with `seed: SIMILAR_TO`, `HYBRID`, `ID LOOKUP` or
`INDEX SEEK` and the number of hops), and the vector/hybrid lines described in
[HYBRID_SEARCH.md](HYBRID_SEARCH.md).

---

## PROFILE

`profile <query>` runs the query and returns the same plan plus timing:

```python
r = graph.execute_nql('profile find n.name from (n:Person) where n.email = "p1@example.org"')
p = r.profile
print(p.plan)                    # same text as EXPLAIN
print(p.execution_ms, p.rows_returned, p.statement_type)   # e.g. 0.19 1 query
```

There is no slow-query log and no per-operator profile.

---

## Cost model / Modelo de costos

`QueryPlanner` (`nopaldb/src/planner/mod.rs`) compares an index seek with a
label scan using these constants:

| Constant | Value |
|---|---|
| `SCAN_COST_PER_NODE` | 1.0 |
| `INDEX_SEEK_BASE_COST` | 10.0 |
| `INDEX_SEEK_PER_ROW` | 0.1 |
| `FILTER_COST_PER_ROW` | 0.1 |
| `_EXPAND_COST_PER_EDGE` | 0.5 (unused) |

- label scan = `nodes_of_label × 1.0`
- index seek = `10 + 0.1 × (nodes_of_label / cardinality)`

The statistics come from `Graph::get_stats()` (Rust) → `GraphStats`:
`total_nodes`, `total_edges`, `nodes_per_label`, `edges_per_type`,
`avg_degree`, `property_cardinality`. The counts come from the schema
manager; `property_cardinality` is a heuristic (half the label's node count
per property), not a measured distinct count. `graph.create_planner()`
returns a planner built from them.

(Python's `graph.get_stats()` is a different thing: the operational state,
see [OPERATIONS.md](OPERATIONS.md).)

---

## Keeping it accurate / Mantenimiento

```python
graph.list_indexes()      # [(name, label, property, type), ...]
graph.rebuild_schema()    # recount labels / properties used by the statistics
graph.rebuild_indexes()   # rebuild user indexes from the nodes
```

### Query not using the index

1. `graph.list_indexes()`: is there an index on exactly that `Label.property`?
2. The predicate must be `n.prop = <literal>` or `n.prop in [...]` on the
   pattern variable (in a pattern with relationships, on its first node).
   Ranges, functions and `or` scan.
3. `FullText` indexes are never used for equality; text goes through
   `hybrid(...)` / `search_hybrid`.

---

**See Also / Ver También:**
- [Indexing Documentation](INDEXING_DOCS.MD)
- [NQL Reference](en/NQL_REFERENCE.md) · [Referencia NQL](es/NQL_REFERENCIA.md)
