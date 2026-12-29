# NQL semantics

> Español: [docs/es/SEMANTICA_NQL.md](es/SEMANTICA_NQL.md). Syntax and the full list of clauses: [NQL reference](en/NQL_REFERENCE.md).

This page states what an NQL query **means**: what a pattern produces, which rows a search ranks, in which order the clauses apply, and what every optimization must preserve. Executors and optimizations are free to change; these contracts are not. Each one cites the tests that check it. A change that breaks a test here changes the meaning of queries, so it is a breaking change, not an optimization.

## 1. Data model: rows are bindings, one per path

A pattern `(a:L1)-[r:T]->(b:L2)` produces one **binding** per match. A binding is a row that maps each variable to one node or edge. Rows form a **multiset** (a bag), not a set:

- Two different paths give two rows, even if they end on the same node. `c1 -MENTIONS-> e1 -RELATED-> f` and `c1 -MENTIONS-> e2 -RELATED-> f` are two rows `(c1, f)`.
- Parallel edges give one row each.
- Two variables of a pattern can bind the same edge: a pattern matches edges, not distinct edges. `(a)-[:T]->(m)<-[:T]-(z)` gives a row with `a` and `z` on the same node through the same edge, so a node with three `T` edges into `m` pairs with itself 3 × 3 = 9 times. To pair distinct nodes write `where a.name < z.name` (or `a.id < z.id`), which also keeps each unordered pair once. That holds for the fixed hops of a pattern and for the patterns of a `from`. A quantified hop (`-[:T]->{1,3}`) is different: it follows simple paths, which never visit a node twice, so it never uses an edge twice either. Cypher does not bind one relationship twice in a `MATCH`; the Cypher translator adds `r1.id <> r2.id` for that (#545, `docs/CYPHER.md`). Tested by `nql_pattern_properties_test::shared_node_two_hops_match_brute_force` and `parallel_edges_into_a_shared_node_count_every_pair_of_edges`.
- `distinct` removes duplicate **projected** rows. It compares the columns of `find`, not the nodes behind them.
- A row has exactly the columns of `find` (since 0.10.3, #331): the alias when there is one (`find n.name as j` is the column `j` alone), `var.id`, `var.label` and each property for `all(var)`, every key for `*`. Until 0.10.2 an aliased property kept its original key too, `group by` and per-node algorithms added `n.id`, and `all(n)` on a single-node query gave empty rows. Tested by `nql_projection_columns_test`.
- The schema (names, order, columns of `*`) comes from `find`, not from the path that runs the query (#335): one column per projection in its order, the alias or the text of the expression as name (`count(*)`, `degree(n)`), `*` expanded to `var.id`, `var.label` and the properties sorted; a repeated name, a column outside `group by` and an aggregate in `order by` that is not projected are errors. Until 0.10.3 `count(*)` was the column `count`, `group by` reordered the columns, and a repeated alias or a non-grouped column was lost without an error. Tested by `nql_result_schema_test`, which compares the columns with and without an index and `at timestamp`.
- Arithmetic (`+ - * / %`, unary minus) and negation (`not`, `!`) mean the same in every clause and every path (#269): one definition of the operators (`executor::value_ops`) for conditions, `having`, computed columns, `order by` and `set`. Integers stay integers (`7 / 2` is `3`); an overflow or a division by zero is a named error; numbers compare by value (`3 = 3.0`); `not` is two-valued. A computed column (`r.p * 2 as d`) is evaluated once from its leaves, after the path gives them. Until 0.10.4 they were a parse error, because most evaluators read `!(…)` as true and arithmetic as no value. Tested by `nql_arithmetic_test`, also with and without an index and `at timestamp`.
- Several patterns in `from` are joined by their shared variables; patterns that share none give the cross product, by every path (#345). Until 0.10.4 a `from` of single-node patterns took the single-node path, which reads only the first pattern: `from (a:X), (b:Y)` gave the rows of `a` with `b` empty, and `count(*)` counted `a`. Tested by `nql_disconnected_patterns_test`, also with an index and `at timestamp`.
- Aggregations over several patterns and over a multi-hop pattern aggregate the rows of the join that pass the `where` (#362), with the semantics of the one-hop aggregation, which are SQL's: `count(*)` counts rows, `count(x)` the values present, `sum` and `avg` the numbers (`avg` of none is null), `min` and `max` order as `order by` does and are null with no values. The groups come in the order they first appear; `limit` counts groups, so the join does not stop early, and `Graph::max_join_rows` applies. Until 0.10.9 both were named errors. Since 0.11.21 (#549), a multi-hop pattern whose last hop is fixed, in a query without `path(a, b)`, adds each path that passes the `where` to its group as it expands, and does not keep it: each group keeps one running value per aggregate (a count, a sum, the best value so far; `count(distinct x)` the distinct values), so the memory grows with the groups, not with the paths, except in a chain read as a join (#551), which keeps both halves. With a quantified last hop, `path(a, b)` or several patterns the paths are kept and go through the same running values. The rows, their order and the errors are those of keeping the paths: an aggregate that only `having` reads fails only if the `and`/`or` of `having` reaches it. Tested by `nql_pattern_aggregations_test`, also with an index, a reordered join and `at timestamp`, and by `nql_pattern_aggregation_stream_test`, against the paths enumerated in Rust and against the same query with its last hop quantified, which keeps them.
- Aggregation has one semantics by every path, the node path included (#364): the same question over the same rows gives the same values and the same groups in the same order whatever the shape of `from`. Without `order by` the groups come in the order they first appear, and a key is its value (a number stays a number; a missing key is a `null` group). Until 0.10.10 the node path counted every node in `count(x)`, divided `avg(x)` by every node, failed `min`/`max` with no values, took only a property as argument and ordered the groups by the text of the key (`10` before `9`), giving the keys as text; the one-hop path left the order of the groups undefined. With no rows, aggregates without keys give one row (`count` 0, `sum` 0, the others null) and with keys no row, by every path; until 0.11.19 the one-hop path gave no row without keys. Tested by `nql_aggregation_semantics_test`, which asks each question by the three paths (`no_rows_give_one_row_without_keys_by_every_path` adds two hops).
- A string literal stands for its value with the escapes read (#372): `\"`, `\'`, `\\`, `\n`, `\r` and `\t`, the ones the grammar accepts, in properties, `where`, `set` and the options and paths of `export`. Until 0.10.11 the parser only removed the quotes and the value kept the backslash. Tested by `nql_string_escapes_test`.
- The join of several patterns applies each part of the `where` as soon as its variables are bound, never before (#349): a part that reads a variable of a later pattern waits for it, so a missing variable is never read as `false` early. The rows are the same as filtering the whole product at the end; the rows that pass count toward `Graph::max_join_rows`, and past it the query is a named error. A join by hash (a shared variable, or an equality with one side in each pattern) gives the same rows in the same order as the nested loop: the key only groups, every pair of a group still passes the `where`, numbers are grouped by value (`3 = 3.0`, `0 = -0.0`), and every `NaN` goes to one group. Until 0.11.19 a `NaN`, which `=` gave equal to every integer, sent the join back to the nested loop. When the patterns are joined in another order (one not related to the ones before it waits), the rows are rebuilt and sorted back into the sequence of the nested loop over the order of `from`, paths included. Tested by `nql_join_limits_test`. Since 0.11.21 (#551), a pattern of two fixed hops `(a)-[e]-(m)-[f]-(b)` whose root `and` has an equality between a side that reads `a` or `e` and one that reads `f` or `b` (`b.n = a.n + 1`) is read as the two patterns `(a)-[e]-(m), (m)-[f]-(b)` joined by hash on `m` and that equality: first the paths `(a)-[e]-(m)`, then `(m)-[f]-(b)` from each `m` they reach, once. The rows, their order and the errors are those of expanding the chain. Unlike the join of several patterns it has no `Graph::max_join_rows`, a key that fails groups by `m` alone, and a middle node without a variable gets one that never reaches the rows. It keeps the paths `(a)-[e]-(m)` and those `(m)-[f]-(b)` of each `m` it reaches, so its memory grows with the edges it reads, also when it aggregates. Chains with a quantifier, three or more hops, a repeated variable, `path(a, b)`, path functions, searches or `return` are expanded. `explain` shows it as *Chain join*. Tested by `nql_chain_join_test`, against the same query with the equality written `(…) = true`, which is expanded, and against the paths enumerated in Rust.
- Only `count`, `sum`, `avg`, `min`, `max` and `group by` merge rows. A per-node algorithm (`degree(n)`, `pagerank(n)`, `community(n)`…) gives one row per node (since 0.10.3, #336; until 0.10.2 `find degree(n)` gave one row for the whole graph, and with a property it grouped by it). Tested by `nql_algorithm_rows_test`.
- A *set of nodes*, where each node appears once at its minimum depth, is a different operation: `Graph.neighborhood(...)` / `Graph::neighborhood`. NQL does not turn paths into a neighbourhood implicitly.
- A seed with no valid expansion produces no row. Patterns are inner joins; there is no `OPTIONAL`.

Tested by: `nql_two_hops_test::k_bounds_the_seeds_and_limit_the_expanded_rows` (one row per path, `distinct` dedups), `nql_pattern_properties_test::two_hops_with_predicates_match_brute_force` (the bag of paths equals a brute-force enumeration).

## 2. Search: the universe, seed constraints and expansion constraints

`hybrid(v, …)` and `similar_to(v, …)` in the `where` rank the nodes of `v` and seed the pattern from them. The ranking is computed **inside a universe**:

```text
TopK( Filter(nodes of v, seed constraints), query )        -- what NQL computes
Filter( TopK(nodes of v, query), seed constraints )        -- what it does not compute
```

These are not equivalent. The first gives `k` results inside the filter whenever enough of them exist. The second can give fewer, or none.

- **Seed constraints** define the universe:
  - the label of `v`;
  - the equalities and `in` lists on `v` in the top-level `and` of the `where` (`v.tenant = "t7"`, `v.kind in ["a", "b"]`, `v.id = "…"`, `v.id in […]`);
  - inline properties of `v`'s node pattern;
  - `in_community(v, key[, via = "T"])`: the members of a materialized community, or the nodes with a `T` edge to one of them. It is the same universe, as a set, as the explicit pattern through `IN_COMMUNITY`.
  - since #384, the **other patterns of the `from`** that reach `v`, directly or through variables they share with each other, with the parts of the top-level `and` whose variables are all in them and that read a variable other than `v`: `v` must have a row of those patterns that passes those parts. The predicates that only read `v` keep the rules of this list (a range on `v` still filters the rows, it does not become part of the universe because another pattern mentions `v`). Patterns that join the first pattern through another variable are expansion constraints.

  `score(v)`, `rank(v)` and the raw scores are computed in that universe.
- **Expansion constraints** are predicates on the other variables of the pattern (`e.kind = "lugar"`). They filter the expanded rows and **never change which seeds the search picks**: `k` counts seeds. A seed whose expansions all fail produces no row, so a query can return fewer than `k` seeds.
- Everything else is applied to the rows of the search and never widens the universe: ranges, `!=`, `not in`, `null`, functions, predicates on other variables, and conditions under `or`.
- `k = N` bounds the seeds. In a pattern, `LIMIT` bounds the expanded rows. Without `k`, a single-node query uses its `LIMIT` and a pattern uses 10.
- The search must be a condition of the top-level `and`. Under `or` or a negation it is an error.
- **With several patterns, the first one expands from the seeds and the others restrict where the search looks** (#384). `v` must be the first node of the first pattern. The rows are the join of every pattern, as without a search, in seed order. So the order of the patterns matters when there is a search, and the same shape written as one pattern or as two can give different seeds:

  ```text
  from (r:Receta)-[:USA]->(i:Ingrediente) where similar_to(r, …, k = 5) and i.temporada = "invierno"
      -- the 5 nearest recipes; those without a winter ingredient give no row
  from (r:Receta), (r)-[:USA]->(i:Ingrediente) where similar_to(r, …, k = 5) and i.temporada = "invierno"
      -- the 5 nearest recipes among those that use a winter ingredient
  ```

Tested by:
- `nql_where_candidates_test::hybrid_returns_k_rows_inside_the_tenant`, `similar_to_returns_the_exact_top_k_inside_the_tenant`, `ids_are_the_universe_and_intersect`, `residual_predicates_still_filter_and_are_never_widened`, `a_search_must_be_a_root_conjunct` and `a_seeded_pattern_pushes_on_the_seed`;
- `nql_vector_literal_test::explicit_k_wins_over_limit_and_limit_still_caps_rows`;
- `nql_parens_and_literals_test::hybrid_and_a_parenthesised_or`;
- `nql_in_community_test::the_universe_equals_the_explicit_pattern_as_a_set` and `in_community_intersects_with_id_lists`;
- `candidate_set_test` (the universe for `search_hybrid(candidates=…)`);
- `nql_search_several_patterns_test` (the other patterns of the `from` as the universe: brute force, `|seeds| = min(k, |universe|)`, one pattern against two, the predicates on `v` alone, patterns that do not reach `v`, the same set as `in_community`, seed order through a reordered join, aggregations).

## 3. Order of evaluation

A query is evaluated as if in this order:

1. **Seeds**: the search (inside its universe) or the scan of the first node pattern.
2. **Expansion**: the hops of the pattern, with direction, edge type, and the inline properties of nodes and edges.
3. **`where`**: the whole condition, on every row.
4. **Projection** of the `find` columns, with `score(...)` attached to the row of its seed.
5. **`distinct`**.
6. **`order by`**. Without it, rows keep the seed order: best first for a search.
7. **`limit` / `offset`**, which count rows after `distinct`.

An executor may do steps earlier when that cannot change the result. For example, it applies the conjuncts of the `where` while expanding (contract 5b), or stops reading early when there is a `limit` and neither `distinct` nor `order by`.

**Errors.** The order in which the conjuncts of the `where` are evaluated is not specified, as in SQL. A conjunct can fail (`p.x / 0`, an overflow, `"3" + 1`), and that is a named error. What is guaranteed:

- If evaluating the top-level `and` of every row from left to right, stopping at the first false conjunct, reaches no failure, the query does not fail.
- If a row has a failing conjunct and none that is false, the query fails, unless it stops reading before that row (a `limit` without `distinct` or `order by`, as above).
- If every row that reaches a failure left to right also has a false conjunct, the query may fail, or give the rows that pass: an executor that applies the false conjunct first drops the row before the failure. So an optimization can make an error disappear, never appear.

Tested by `nql_pattern_properties_test::errors_never_appear_where_left_to_right_succeeds`, which computes the three outcomes per row over one chain, two patterns and three, and `a_deferred_failure_does_not_shorten_limit`.

What is exact and what is approximate is reported, not hidden. `search_hybrid_explain` and the explain columns say which vector branch ran (`exact_over_allowed`, `exact_index`, `hnsw_filtered`, `label_checked`, `unfiltered`) and whether it was exact (`vector_exact`). See [HYBRID_SEARCH.md § How the vector path applies the filter](HYBRID_SEARCH.md#how-the-vector-path-applies-the-filter).

Tested by:
- `nql_pattern_expansion_test::one_hop_distinct_then_limit` and `single_node_distinct_then_limit` (`limit` after `distinct`);
- `p2_order_by_non_projected_test` (`order by` before `limit`);
- `nql_two_hops_test::hybrid_two_hops_equals_search_hybrid_plus_expansion` (seed order and scores travel with the rows).

## 4. One pattern, one meaning

Direction, edge type, inline properties and multiplicity mean the same thing in every place a pattern appears: reads and writes, one hop or several, with or without a search.

- `->` follows outgoing edges, `<-` incoming ones, and `<->` both; so do `-[:T]-` and `--`. `(a)-[:T]->(b)` and `(b)<-[:T]-(a)` describe the same edges and give the same rows. Arrowheads that point against each other (`->[]<-`, `->[]-`, `-[]<-`) are parse errors.
- `add` creates each edge in the direction of its arrow, so `(a)<-[:T]-(b)` creates b → a. A pattern without a single direction (`-[:T]-`, `<-[:T]->`) is an error in `add`.
- `-[:T {w: 1}]->` keeps only the edges whose `w` equals 1. `(b {x: 2})` keeps only the nodes whose `x` equals 2.
- `delete` and `update` with a pattern change exactly the edges (or their endpoints) that `find` with the same pattern returns. They support one hop. A longer pattern or a quantifier is an error.

Tested by:
- `nql_pattern_properties_test::direction_is_symmetric` and `delete_with_a_pattern_deletes_what_find_returns`;
- `nql_pattern_expansion_test::one_hop_honours_the_direction`, `two_hops_honour_inline_edge_properties` and `write_patterns_honour_direction_and_inline_properties`.

## 5. Correctness contract: what every optimization preserves

a. **Filter safety.** Every row satisfies the whole `where`, and no search result lies outside its universe, at any selectivity.
b. **Pushdown and pruning invariance.** Moving a predicate earlier changes the cost, never the rows or their multiplicity. That covers pushing it into a search universe (seed constraints), applying it while expanding (expansion constraints) and using it as a join key. The one thing it may change is whether a query fails, and only in one direction: it can drop a row before that row reaches a failing conjunct, never make a query fail that succeeds left to right (section 3, *Errors*). Since 0.11.20, the join of several patterns follows this: a part of the `where` that fails on a pair does not drop it, only a false one does, and the whole `where`, applied again at the end, gives the error if the row reaches it; a join key that fails sends the join back to the nested loop. Until 0.11.19 the first failure was the answer, even for rows that a part waiting for a later pattern drops. Since 0.11.21, a pattern with several hops evaluates the conjuncts over several variables (`c.seq = b.seq + 1`, `r1.w < r2.w`), and those over one variable with arithmetic or `not`, at the fixed hop that binds the last of their variables, with the same rule: only a false conjunct drops the path there. A conjunct with a function, `exists`, a search or `path.*`, one whose last variable is bound by a quantified hop, and one with variables of another pattern of the `from` wait for the final `where`. `explain` lists them under *Expansion filters* (`at c: …`). The `profile` counter `bindings_examined` counts the paths that reach the final `where`, so it is smaller when these conjuncts prune.
c. **Exactness when promised.** A branch that reports itself exact returns the same top-k as brute force over the universe. An approximate branch says so.
d. **Direction symmetry.** See contract 4.
e. **No silent fallbacks.** What NQL does not evaluate is a named error, never a condition that silently passes or fails. That includes a search under `or` or `not`, an expression an evaluator cannot compute, and a write pattern of more than one hop. Arithmetic `+ - * / %` and negation `!` / `not` were in this list until 0.10.4 (until 0.8.2 they were dropped: `x * 2 = 6` ran as `x = 6`); since [#269](https://github.com/sharop/nopaldb/issues/269) they are evaluated.

   Since 0.9.4 also: a bare property, variable or literal as a `where`/`having` condition is a named error (write `p.active = true`, not `p.active`); a projection alias in `where`/`having` stands for its expression (`find degree(n) as dg … where dg > 1`), unless it has the name of a pattern variable; an anonymous endpoint never takes a name of the pattern; a repeated variable must be the same node (`(a)-[:F]->(b)-[:F]->(a)` are the 2-cycles, `(a)-[:F]->(a)` the self-loops); an unknown `export` option is an error that lists the valid ones; `sketch` / `commit` through `execute_statement` are an error. Until 0.9.3 each of these gave wrong rows, or an OK answer, without an error.

   Since 0.10.3 also: a function NQL does not know is a named error in every clause, including `delete`/`update` and `explain` (`id(n)` points to `n.id`), and known function names are matched without case (`COUNT(*)` is `count(*)`). Until 0.10.2 an unknown function, or a known one in other case, was dropped: its column vanished, `where foo(n)` let every row through, `order by foo(n)` did nothing. The value of `update … set var.prop = <value>` must be a literal (#330): until 0.10.2 `set n.x = n.name` answered OK and updated nothing.
f. **Time travel reads one past graph.** `find … at timestamp <ts>` (since 0.10.2, #298) answers as the same query without the clause would have answered on the graph valid at `ts`: every node and edge in the version valid then, nothing created later, deleted ones still there. At the latest commit, or later, it is the current state. When the graph at `ts` is not fully known it is `HistoryUnavailable`, never a partial answer: `ts` below the GC horizon, or below the history floor of data written without a version before 0.10.1. Functions that read data with no history (`similar_to`, `hybrid`, `in_community`, the search scores, `has_embedding` and the path and pattern embedding functions) are a named error with `at timestamp`.

Tested by:
- (a) `nql_where_candidates_test::residual_predicates_still_filter_and_are_never_widened`, `candidate_set_test::results_lie_in_the_set_and_fill_k_when_the_set_allows` (property test), `hybrid_selective_filter_test`;
- (b) `nql_pattern_properties_test::two_hops_with_predicates_match_brute_force`, `shared_node_two_hops_match_brute_force` (two hops through a shared node, as a chain and as two patterns, with integers and floats of the same value), `errors_never_appear_where_left_to_right_succeeds`, `a_join_key_that_fails_on_rows_the_where_drops_is_not_an_error` and `partitioning_the_where_adds_up` (the rows without a filter are the rows of `P` plus the rows of its complement, the query-partitioning oracle), `nql_pattern_expansion_test::explain_names_the_expansion_filters`;
- (c) `knn_exact_test::exact_matches_brute_force_reference`, `nql_where_candidates_test::similar_to_returns_the_exact_top_k_inside_the_tenant`, and the unit test `graph::hybrid::tests::allowed_set_over_1024_small_for_its_index_ranks_exactly`;
- (d) contract 4;
- (e) `nql_arithmetic_test::overflow_and_division_by_zero_are_named_errors`, `nql_where_candidates_test::a_search_must_be_a_root_conjunct`, `nql_unknown_functions_test::an_unknown_function_is_a_named_error_in_every_clause`, `nql_unknown_functions_test::writes_with_an_unknown_function_are_errors_and_change_nothing`, `nql_unknown_functions_test::known_functions_are_matched_without_case`, `nql_update_set_values_test::a_value_it_cannot_evaluate_is_an_error_and_writes_nothing`;
- (f) `mvcc_stamp_model_proptest` (a node pattern and an edge pattern at every timestamp against a brute-force model, also after reopening), `nql_at_timestamp_test::en_el_ultimo_commit_es_el_presente`, `nql_at_timestamp_test::bajo_el_horizonte_del_gc`, `nql_at_timestamp_test::bajo_el_suelo_de_una_base_adoptada`, `nql_at_timestamp_test::funciones_sin_historia_rechazadas`.

## Statement universe

Since 0.11.16 ([#494](https://github.com/sharop/nopaldb/issues/494)), a query can run inside a part of the graph: a set of nodes (`within`) and an edge filter (by ids, or by a property in a set of values). Python: `execute_nql(query, within=[ids], edge_ids=[ids], edge_where={"key": [values]})`. Rust: `Graph::execute_statement_scoped(nql, &QueryScope { within, edge_filter })`. This is not the search universe of section 2, which only bounds where `hybrid`/`similar_to` rank.

- The query answers what it would answer on the graph where the nodes outside `within`, and the edges that fail the filter or have an end outside `within`, were deleted.
- That holds for the nodes of every pattern of the `from`, with a hop or without one (a node outside `within` appears nowhere, also through the fast paths by id or by index), for the hops (one, several, quantified, several patterns, aggregates), for `exists(…)`/`not exists(…)` (`not exists` means "none inside the universe"), and for `path(a, b)`/`shortestPath(a, b)` between variables, which get the same `within` and filter as `shortest_path`.
- An empty list lets nothing through; no argument (`None`) does not restrict. An edge filter alone hides edges, not nodes.
- `explain` shows a line `Statement universe: N nodes; …` with the size of the set and the edge conditions, not their values.
- With `at timestamp` the universe applies to the past graph, which keeps the ids.
- Since 0.11.17, the **algorithms** run on the universe, not on the whole graph: `degree`, `pagerank`, `betweenness`, `clustering`, `community`, `community_fast`, `leiden`, `constraint` and `effective_size`, in the projection, the `where`, a hop and an aggregate. Each gives what it gives on the subgraph. The cached community partitions belong to the whole graph, so a query with a universe neither reads nor writes them.
- Since 0.11.17, **`similar_to` and `hybrid`** compute their top-k inside `within`, so `k` is filled from the universe; `score`, `rank`, `text_score` and `vector_score` come from that search, and `has_embedding` reads only its node. A reference node given by name outside `within` is not found. `similar_to` gives what it gives on the subgraph. `hybrid` is the exception to "as on the subgraph": its BM25 uses the statistics of the whole full-text index, so it gives what `search_hybrid` gives with `candidates = within`, and `text_score` (sometimes the order) differs from a graph that has only those documents. An edge filter does not change a search, which ranks nodes.
- `explain` adds `Algorithms: computed over the statement universe` and `Search: top-k computed inside the universe's nodes` when they apply.
- Errors that name the part, never a result that ignores the universe: writes (`add`, `update`, `delete`, `upsert`) and index statements; `in_community`, `knn_nodes`, `embedding_similarity`, the literal `shortestPath("…", "…")`, the ontology (`instanceOf`, `subClassOf` and their path forms) and the embedding functions of paths and patterns. They read or write outside the universe.

Tested by `nql_universe_test` (a proptest against the subgraph with the same ids, over every execution path; a seeded graph at scale; the whole graph as universe; empty sets; `path` against `shortest_path_between`; the errors; `explain`; `at timestamp`; since 0.11.17 each algorithm against the subgraph, communities as partitions, in a proptest and at scale; the community cache; `similar_to` against the subgraph with `k` filled; `hybrid` against `search_hybrid` with `candidates`; a reference node outside; a search with another pattern).

## Reserved keys

Since 0.11.16 ([#495](https://github.com/sharop/nopaldb/issues/495)), `id` and `label` on a node, and `id`, `type` and `edge_type` on a relationship, mean the same thing in every clause: the system's id, label and type.

- `n.id`, `n.label`, `r.type` and `r.edge_type` read the system values in projection, `where`, `group by`, `order by`, `set` and `explain`, never a stored property with that name.
- `prop(n, 'label')` reads the stored property `label`, also in projection, `where`, `group by`, `order by`, `update`/`delete` and inside `set`. Its column is `prop(n, 'label')`, with either kind of quote. For a key that is not reserved it is the same as `n.key`. An index on the stored property serves `prop(n, 'label') = …`; `n.label = …` never goes to it.
- `all(n)` and `*` give the system values in `n.id` and `n.label` (`r.id`, `r.type`), and a stored property with a reserved name in the column `prop(n, 'label')`. Until 0.11.15 the stored value overwrote `n.id` and `n.label` without a word.
- Inline, a reserved key is an error in `find`, `update`, `delete`, `explain` and `exists(…)`: `(n {label: 'x'})` read the stored property while `n.label` read the system label. The message points to `where prop(n, 'label') = …`. It did not change to read the system value, because a query that works today would then return no rows without warning. Inline keys that are not reserved are unchanged, and the set depends on the kind: `(n:Doc {type: 'pdf'})` and `-[r {label: 'x'}]->` are ordinary properties.
- `add` and `upsert` write their literal, so a reserved key there is stored as a property; an `upsert` keyed on a unique index over a property named `id` keeps working.
- Cypher: `{id: 'x'}` in a pattern map is translated to `where prop(n, 'id') = 'x'`, the meaning it has in Cypher; without a variable it is an error that asks for one.

- Writing a property with a reserved name gives a warning, once per key and per operation (a call, a batch, a `BulkLoader` load, a transaction, an NQL statement, an `upsert_many`, an RDF import), never once per node. From Rust it is a `log::warn!`. From Python it is also a `UserWarning`, raised before the write, so with `-W error` nothing is written; RDF imports are the exception: their keys are known only after parsing, so they give the log and an entry in `report.warnings`, not a `UserWarning`. It is given when the write names the key: a property passed to an add or an upsert, or the target of a `set`. An `update` that changes another property of a node that already has `id` gives no warning.

Tested by `nql_reserved_keys_test`, `reserved_key_warnings_test` and `cypher_read_only_test::reserved_keys_in_a_pattern_map_read_the_property`.

## Comparisons and values

Current behaviour, which the tests pin down:

- A comparison on a property the node does not have is **false**, for `!=` too. `r.p != 3` does not return nodes without `p`.
- `= null` matches nothing, not even nodes without the property. `x is null` matches both a missing property and a stored `null`, and `x is not null` is `x != null`; the parser writes them as `!(x != null)` and `x != null`, the forms the Cypher translator already produced.
- `contains`, `starts with` and `ends with` compare strings, case-sensitive; any other value on either side makes them false.
- `=` compares numbers by value since [#269](https://github.com/sharop/nopaldb/issues/269): `3 = 3.0` is true, in conditions and join keys alike. `"3"` is not `3`. `<`, `>`, `<=` and `>=` compare integers and floats numerically too. The comparison is exact (#539): `9007199254740993` (2^53 + 1) is greater than `9007199254740992.0`; until 0.11.19 the integer was rounded to a float first and the two came out equal. A `NaN` (NQL cannot produce one, `0.0 / 0` is an error, but it can be stored through the API or an import) is equal only to a `NaN` and greater than every number, as in PostgreSQL (#538); `order by` puts it last. Until 0.11.19 it came out equal to every integer, so the order was not total and `order by` over a mix could put it anywhere. Tested by `nql_pattern_properties_test::consecutive_values_through_a_shared_node`, `nql_number_order_test` and `property_value_order_test`, which checks the order against an exact reference and that it is total.
- Every spelling of an equality is that `=` ([#540](https://github.com/sharop/nopaldb/issues/540)): `where x = 3`, `where 3 = x`, `where x in [3]`, the inline map `{x: 3}` of a node or an edge (reads, `update`, `delete`, `exists(…)`), the universe of a search (`similar_to(…) and x = 3`), the equality and unique indexes and `upsert`'s key. So `x = 3` finds the nodes with `3.0`, `{x: 0}` the ones with `-0.0`, and `{x: [1, 2]}` the ones with `[1.0, 2.0]`, with or without an index. A unique index holds one node per value by value: `3.0` next to `3` is a duplicate. A base written before 0.11.20 may hold both under a unique index; it opens, the audit logs them and `Graph::unique_index_duplicates` lists them, and new duplicates are refused. Until 0.11.19 those spellings compared by type, and the answer depended on the data (`x = 3` lost `3.0` only when some node had `3`) and on the index (a btree index compared by value, a hash index and the scan by type); `update` and `delete` with `{x: 3}` left the nodes with `3.0` alone, and `upsert` with the key `3` created a node next to the one with `3.0`. Tested by `nql_equality_by_value_test`, which checks each spelling by every path with no index, hash and btree against brute force, and `nql_equality_by_value_search_test`.
- Negative numbers are literals: `-5`, `-2.5`, in `where`, `set`, lists and function arguments.
- `and` binds tighter than `or`, and parentheses group: `a and (b or c)`.
- `exists(P)` holds for exactly the nodes `find distinct a from P` returns, and `not exists(P)` for the rest of the variable's nodes, nodes without edges included; the same in every execution path and with `at timestamp` (`nql_exists_test::exists_is_distinct_find_over_the_pattern`, `nql_exists_test::exists_in_patterns_and_aggregates`, `nql_exists_test::exists_reads_the_graph_at_the_timestamp`). A shape outside one hop from a bound variable is an error, never an empty result (`nql_exists_test::shapes_outside_the_first_version_are_errors`).

## Out of scope today

These are named errors, never a different result:

- Seeding a chain longer than two hops from a search.
- `OPTIONAL` patterns.
- `distinct` with a computed column (`r.p * 2`) or with `order by` an expression (#269).
- With a statement universe: writes, `in_community`, `knn_nodes`, `embedding_similarity`, the ontology and the embedding functions of paths (see [Statement universe](#statement-universe)).
- With `at timestamp`: vector and full-text searches, saved communities and embeddings, which have no history (contract 5f, [NQL reference § Time travel](en/NQL_REFERENCE.md#time-travel-at-timestamp)).
