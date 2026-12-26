# NQL Query Language - Quick Reference

**NQL (NopalDB Query Language)** is an intuitive and powerful graph query language designed for developers, **data scientists, analysts, and sociologists**. Its Cypher-inspired syntax optimizes finding patterns and complex connections in your data.

> What a query **means** (rows per path, which rows a search ranks, order of evaluation, what is exact) is specified in [NQL semantics](../NQL_SEMANTICS.md). This page is the syntax.

> Coming from Cypher? With the `cypher` feature, `Graph::execute_cypher` reads `MATCH … WHERE … RETURN …` and translates it to NQL: [Read-only Cypher](../CYPHER.md) has the table of what maps to what.

---

## Table of Contents

- [Core Concepts](#core-concepts)
- [General Syntax](#general-syntax)
- [Pattern Matching (FROM)](#pattern-matching-from)
- [Data Selection (FIND)](#data-selection-find)
- [Filtering (WHERE)](#filtering-where)
- [Ontology Predicates](#ontology-predicates-instanceof--subclassof)
- [Write Operations (ADD/UPDATE/DELETE)](#write-operations-addupdatedelete)
- [Indexes (CREATE INDEX / DROP INDEX)](#indexes-create-index--drop-index)
- [Vector and hybrid search in WHERE](#vector-and-hybrid-search-in-where)
- [Aggregations & Functions](#aggregations--functions)
- [Data Export (EXPORT)](#data-export-export)
- [Time travel (AT TIMESTAMP)](#time-travel-at-timestamp)
- [Operators](#operators)
- [Examples by Discipline](#examples-by-discipline)

---

## Core Concepts

- **Nodes**: The entities in your data (People, Cities, Transactions). Represented in parentheses `(n:Person)`.
- **Relationships**: How nodes connect. Represented with arrows `->`.
- **Properties**: Details of nodes or relationships, like `{name: "Alice", age: 30}`.

---

## General Syntax

The basic structure of an NQL query is simple:

```nql
FIND <what_to_return>
FROM <connection_pattern>
WHERE <filter_conditions>
LIMIT <number_of_results>
```

**Simple Example:**
```nql
find p.name, p.age
from (p:Person)
where p.age > 25
limit 10
```

---

## Pattern Matching (FROM)

The `FROM` clause defines the "shape" or pattern you are looking for in the graph.

### Node Patterns
- `(p:Person)`: Matches nodes with label "Person" and calls them `p`.
- `(n)`: Matches any node.
- `(p:Person {city: "NYC"})`: **New!** Matches Person nodes having property `city` equal to "NYC".
- `id` and `label` (on a relationship `id`, `type` and `edge_type`) cannot go inline: `n.id` and `n.label` are the node's id and label, not properties. For a stored property with that name, write `where prop(n, 'label') = "x"` (0.11.16, [#495](https://github.com/sharop/nopaldb/issues/495)). `add` and `upsert` still write them as properties.

### Relationship Patterns
Relationships connect nodes. The arrow direction matters.

- `->`: Outgoing relationship (any type).
- `<-`: Incoming relationship (any type).
- `<->`: Bidirectional relationship (any direction).
- `-[:FRIEND]->`: Outgoing relationship of specific type "FRIEND".
- `<-[:PURCHASED]-`: Incoming relationship of type "PURCHASED".
- `<-[:COLLABORATES]->`: Relationship of type "COLLABORATES" in either direction.
  With brackets the arrow is written `<-[...]->`; `<->` alone takes no brackets.
- `-[:COLLABORATES]-` and `--`: also either direction, as in Cypher.
- Arrowheads must not point against each other: `->[]<-`, `->[]-` and `-[]<-` are parse errors. (`-> [:T] ->` and `<- [:T] <-` are fine.)
- Variable length: a quantifier after the relationship, `-[:KNOWS]->{1,3}` (one to three hops), `{2}` (exactly two). It also goes on a short arrow, `->{1,3}`, `<->{1,3}` (0.11.1; before, only with brackets: `<-[]->{1,3}`). The bound is required. The Cypher `*1..3` is not NQL; the parse error suggests the NQL form.
- Class nodes (0.11.5, #411): a labeled node pattern `(n:Felino)` does not match class nodes (`NodeKind::Class`, e.g. an RDF `owl:Class` imported as `Felino`, which shares its label with its instances). Ask for them with `is_class(n)` in `where`: `find n.iri from (n:Felino) where is_class(n)` gives the class, `where is_class(n) or …` both kinds. `subClassOf(n, …)` asks for them too, and `path_*_subClassOf(…)` for every variable. An unlabeled `(n)` matches everything, as before. The same holds in `delete`/`update` patterns and in `get_label_count`; `Graph::get_nodes_by_label` (Rust) is the raw read and includes them.
- Union of edge types: `-[:EATS|CHASES]->` follows an edge of either type, with or without a quantifier (`-[:EATS|CHASES]->{1,3}`); `-[r:EATS|CHASES]->` binds the edge, and `r.type` says which one it was (0.11.3). Reads only: `add` and `upsert` reject it, since a new edge has one type.

### Connection Examples
```nql
// A knows B
from (a:Person) -> [:KNOWS] -> (b:Person)

// Influence Chain: A influences B, B influences C
from (a:Person) -> [:INFLUENCES] -> (b:Person) -> [:INFLUENCES] -> (c:Person)

// Mutual Collaboration
from (author1:Researcher)<-[:COLLABORATES]->(author2:Researcher)
```

### Variables in a pattern (0.9.4)

- **A repeated variable is the same node.** `(a)-[:FOLLOWS]->(b)-[:FOLLOWS]->(a)`
  returns the 2-cycles (`a` follows `b` and `b` follows `a` back), and
  `(a)-[:FOLLOWS]->(a)` returns the self-loops. A repeated edge variable is the
  same edge. Until 0.9.3 the second `a` was bound again to any node, so the
  first pattern also returned paths that do not close.
- **An anonymous endpoint never takes a name of the pattern.** In
  `find u.name from ()-[:FOLLOWS]->(u)`, `u` is the target and `()` stays
  anonymous. Until 0.9.3 the anonymous node could be bound to `u`, and the
  query returned the sources.
- **Several patterns are joined by their shared variables** (0.10.5).
  `from (r:Recipe)-[:USES]->(i), (o:Recipe)-[:USES]->(i)` gives the pairs
  of recipes that share an ingredient. Patterns that share no variable give
  the cross product, as `MATCH (a), (b)` in openCypher and `FROM a, b` in
  SQL: `from (a:Recipe), (b:Recipe) where a.servings < b.servings` compares
  every pair. The product of N and M rows has N·M rows; relate the patterns
  in `where` to keep it small. Until 0.10.4 a `from` whose patterns were all
  single nodes read only the first one (#345). Aggregations over several
  patterns, and over a multi-hop pattern, aggregate the rows of the join
  (#362): `find r.region, count(*), sum(r.servings * i.grams) from
  (r:Recipe), (i:Ingredient) where r.region = i.region group by r.region`.
  `count(x)` counts the values present; `sum`/`avg` take the numbers;
  `limit` counts groups. Algorithms inside an aggregate (`avg(degree(r))`)
  are still a named error here.
- **The join filters while it combines** (#349). Each pattern reads only the
  nodes that pass its one-variable conditions, each part of the `where` is
  applied as soon as its variables are bound, and without `order by` or
  `distinct` the join stops at `limit`. The rows that pass the `where` count
  toward `Graph::max_join_rows()` (400 000 by default, 100 000 with the
  `Mobile` profile, `set_max_join_rows` to change it); past it the query is a
  named error. Every join counts. The patterns are joined in the order of
  `from`, except that a pattern not related to the ones already joined (no
  shared variable, no part of the `where` on both) waits for the first
  later one that is: `from (a), (b), (c) where a.k = c.k and b.k = c.k`
  joins `a`, `c`, `b` instead of the whole product of `a` and `b`. The rows
  still come in the order of `from`; when the order changes, the join cannot
  stop at `limit`. A part that reads three patterns at once (`a.x + b.y =
  c.z`) relates none of them two by two: write first the patterns that
  their own conditions make small, so each join stays small. When the two sides of a
  join share a variable (`(a)-[:T]->(m), (b)-[:T]->(m)`) or the `where` has
  an equality with one side in each (`a.k = b.k`, also `a.x + 1 = b.y`), the
  join groups by it and costs L + R instead of L × R; the rows and their
  order do not change. `explain` shows what each pattern and each join
  applies (`Join: …`, `joins by hash on …`, `order 1, 3, 2` when it reorders).

---

## Data Selection (FIND)

Specifies what information to retrieve from the matched patterns.

### Syntax
- `find p.name`: Returns property `name` of node `p`.
- `find *`: Returns **all** properties of matched elements.
- `find all(p)`: Returns `p.id`, `p.label` and every property of `p`.
- `find p.name as name`: The column is the alias alone (since 0.10.3; until 0.10.2 the row also kept `p.name`).
- `find count(*)`: Counts how many matches were found.
- `find count(distinct a.city)`: Counts the different values, with the equality of `find distinct` (`3`, `3.0` and `"3"` are three). `count(distinct a)` counts different nodes. `distinct` goes only inside `count`; `sum(distinct x)` is an error.

### Columns of the result

The columns come from `find`, the same whatever path runs the query (index or scan, one node or a pattern, now or `at timestamp`) ([#335](https://github.com/sharop/nopaldb/issues/335)):

- One column per projection, in the order of `find`.
- The alias is the name. Without one, the name is the text of the expression: `count(*)`, `sum(n.age)`, `degree(n)`, `n.name`.
- `*` and `all(p)` are expanded: for each variable, `p.id`, `p.label` (`r.type` for a relationship), then the properties sorted. A stored property named `id` or `label` (`id`, `type` or `edge_type` on a relationship) goes in the column `prop(p, 'label')`, never in `p.label` (0.11.16).
- `prop(p, 'key')` reads the stored property `key` even when it is named `id`, `label` or `type`; it works in `find`, `where`, `group by`, `order by`, `update`, `delete` and `set`, and its column is `prop(p, 'key')`.
- A literal is a constant column: `find n.name, 1 as one`.
- Two columns with one name are an error: `find n.a as x, n.b as x`.
- With `group by`, every column is a group key or an aggregate: `find n.age, count(*) … group by n.city` is an error, and so is a per-node algorithm (`pagerank(n)`): write `avg(pagerank(n))`. `*` and `all(p)` cannot be used with `group by`.
- Without `group by`, the properties next to an aggregate are the group keys: `find c.name, count(a) from (a:Author)-[:LIVES_IN]->(c:City)` gives one row per city, by every path. `having` still needs an explicit `group by`. Until 0.11.10 a pattern of one hop put every match in one group and gave one row, with the key of the first match.
- `order by count(*)` sorts by the column `count(*)` of `find`. An aggregate or algorithm in `order by` that is not in `find` is an error.

Until 0.10.3 the names, the order and the columns of `*` depended on the path: `count(*)` was the column `count`, `group by` put the group keys first, a repeated alias or a column outside `group by` was lost without an error, and `order by count(*)` did nothing.

### Examples
```nql
find p.name, p.email
from (p:Customer)
```

---

## Filtering (WHERE)

Refine your search with logical conditions.

### Operators
- **Comparison**: `=`, `!=` (also `<>`), `<`, `>`, `<=`, `>=`, `in [..]`, `not in [..]`
- **Text**: `contains`, `starts with`, `ends with`:
  `where a.name contains "Pardo"`. Case-sensitive; with a value that is not a
  string (a number, a missing property) the condition is false, not an error.
  They read every candidate: an equality index does not serve them.
- **Missing values**: `x is null` holds when the property is missing or
  stored as `null`; `x is not null`, when it has a value. `x = null` matches
  nothing, not even a missing property: write `is null`.
- **Patterns**: `exists((a)-[:R]->(:L))` and `not exists(...)`: whether a node
  has an edge that fits a pattern. See [Pattern conditions](#pattern-conditions-exists-01115).
- **Logical**: `and`, `or`. `and` binds tighter than `or`: `a and b or c` is
  `(a and b) or c`. Parentheses group: `a and (b or c)`.
- **Negation**: `not <condition>` and `!`. `not` binds looser than a
  comparison, as in SQL: `not r.region = "south"` is `not (r.region = "south")`.
  `!` binds tightest: `!(r.region = "south")` needs the parentheses.
- **Arithmetic**: `+ - * / %` and unary minus, in `where`, `having`, `find`,
  `order by` and `set` ([#269](https://github.com/sharop/nopaldb/issues/269)):
  `where r.servings * 2 = 6`, `find r.servings * 2 as double`,
  `order by -r.servings`, `having count(*) * 2 > 3`.
- **Literals**: strings, booleans, integers and floats, negative ones
  included (`-5`, `-2.5`), and lists (`[1, -2]`).

Arithmetic, the same in every clause and every execution path:
- Integers stay integers: `7 / 2` is `3`, `7 % 2` is `1` (truncated, as in SQL
  and Cypher). An integer and a float give a float: `7 / 2.0` is `3.5`.
- An integer overflow and a division by zero are errors that name the
  operation, never a wrapped or infinite value.
- `null` in arithmetic gives `null`; over a missing property there is no value,
  and a comparison with it is false.
- Numbers compare by value: `3 = 3.0` is true, as `3 <= 3.0` already was.
  The comparison is exact, also past 2^53 (0.11.20). A stored `NaN` is equal
  only to a `NaN` and greater than every number. The inline map `{x: 3}`,
  `x in [3]`, indexes and `upsert`'s key compare the same way (0.11.20,
  [#540](https://github.com/sharop/nopaldb/issues/540)).
- `not` is two-valued: `not r.region = "south"` is also true for a recipe
  without `region`.

Until 0.8.2 arithmetic and negation were dropped (`x * 2 = 6` ran as `x = 6`);
from 0.8.3 to 0.10.4 they were a parse error that named them.

### Conditions must be comparisons (0.9.4)

A bare property, variable or literal is not a condition: `where p.active` is a
named error that asks for the comparison, `where p.active = true`. The same in
`having`. Until 0.9.3 `find` let every node through and `delete`/`update`
touched none.

### Projection aliases in WHERE and HAVING (0.9.4)

An alias of the `find` stands for its expression in `where` and `having`:

```nql
// Nodes with more than one edge
find n.name, degree(n) as dg from (n:Person) where dg > 1

// Groups whose average weight is above 0.5
find a.name, avg(r.w) as m from (a:Person)-[r:RATES]->(b:Recipe)
group by a.name having m > 0.5
```

An alias with the same name as a pattern variable is not substituted: the
name keeps meaning the variable. Until 0.9.3 an alias was read as a property
that does not exist, so both queries above returned no rows.

### Pattern conditions: `exists` (0.11.15)

`exists(pattern)` holds when the node of a variable bound in `from` has at
least one edge that fits the pattern; `not exists(pattern)` when it has none.

```nql
// Authors who never won a prize
find a.name from (a:Author) where not exists((a)-[:WON]->(:Prize))

// Written either way round; types, properties and direction as in `from`
where exists((:Prize {country: "MX"})<-[:WON]-(a))
where exists((a)-[:WROTE|EDITED]-())
```

- One hop: one end is the bound variable and the other is anonymous, `()` or
  `(:Label {prop: value})`. The relationship takes types, inline properties
  and any direction, but no variable and no quantifier. Two hops, a named
  other end or an unbound variable are errors that name the limit; chain the
  other hops in `from` instead.
- Only in `where` (of `find`, `update` and `delete`), and in any execution
  path: one node, one or more hops, several patterns, `group by`.
- It reads the graph the query runs on: with `at timestamp`, the past one.
- Cost: it is worked out once per query, before the rows. It starts from the
  nodes of the other end's label if it has one, else from those of the
  variable's label, else from every edge.
- Cypher's `WHERE (a)-[:R]->()`, `WHERE NOT (a)-[:R]->()`, `EXISTS { … }` and
  `exists(…)` translate to it (see [Cypher](../CYPHER.md)).

### Examples
```nql
// High-value customers
where c.total_purchases > 50000

// Geographic and demographic segmentation
where (p.city = "NYC" or p.city = "SF") and p.age < 30

// Exclusion
where p.status != "Inactive"

// Below zero
where m.temp < -1
```

Nodes without `status` are not returned by the exclusion: a comparison on a
missing property is false, `!=` included. See
[NQL semantics § Comparisons and values](../NQL_SEMANTICS.md#comparisons-and-values).

---

## Ontology Predicates (instanceOf / subClassOf)

When the graph carries a class hierarchy (imported from Turtle/OWL, or built
with `NodeKind::Class` nodes and `subClassOf` edges), two predicates in `where`
ask the taxonomy instead of comparing labels:

- `instanceOf(n, "C")` — `n` is an individual whose declared type is `C` **or a
  subclass of `C`**, at any depth. Every declared type counts: a node imported
  with two `rdf:type` matches either of them, not only the one shown as its
  label.
- `subClassOf(c, "C")` — `c` is a class node that is a strict subclass of `C`
  (a class is not a subclass of itself).

The class can be named three ways; the first form that resolves wins:

| Form | Example | Resolved through |
|---|---|---|
| Label | `"Arbol"` | the class node's label (the only form for graphs built by hand) |
| Prefixed name | `"flora:Arbol"` | the prefix catalog of the imported documents (`graph.rdf_prefixes()`); an unknown prefix falls back to the label, which is how a class whose local name collided is labelled (`fauna:Rosa`); a prefix that is neither in the catalog nor part of a label is an error that lists the known prefixes (0.11.0; until 0.10.18 it gave no rows) |
| Full IRI | `"http://plantas.example/flora#Arbol"` | the class node's `iri` property |

```nql
// Every plant: direct instances and instances of subclasses alike
find n.label from (n) where instanceOf(n, "Planta")

// Same class, unambiguous across namespaces
find n.iri from (n) where instanceOf(n, "flora:Rosa")

// Only the classes under Planta
find c.label from (c) where subClassOf(c, "Planta")
```

Path queries run the same test over the nodes of a path:
`path_start_instanceOf("C")`, `path_end_instanceOf("C")`,
`path_any_instanceOf("C")`, `path_all_instanceOf("C")`, and the `subClassOf`
counterparts. They take the class name only, in any of the three forms.

Without a taxonomy (no class nodes in the graph) both predicates are `false`
for every node.

---

## Path Metadata and PROFILE (F2)

`F2` adds metadata over the full linear match:

- `path.depth`
- `path.nodes`
- `path.edges`

Example:

```nql
find b.name, path.depth, path.nodes
from (a:Person {name: "Alice"})-[:KNOWS]->{1,2}(b:Person)
where path.depth >= 1
order by path.depth desc
```

Rules:
- `path.depth` works in `FIND`, `WHERE`, and `ORDER BY`
- `path.nodes` and `path.edges` work only in `FIND`
- `path.*` requires a single linear pattern with at least one relationship

`PROFILE` runs the query and returns its timings. From Rust it goes through
`graph.execute_statement("profile …")` (the result is `NqlResult::Profile`;
`execute_nql` rejects it); from Python, `graph.execute_nql("profile …")` and
the timings are in `result.profile`:

```nql
profile
find b.name, path.depth
from (a:Person {name: "Alice"})-[:KNOWS]->{1,2}(b:Person)
```

---

## Write Operations (ADD/UPDATE/DELETE)

NQL supports CRUD for **graph content**:

- `ADD`: create nodes and relationships
- `UPDATE`: update node and edge properties
- `UPSERT`: create nodes and relationships, or update the ones that already exist (by key)
- `DELETE`: delete matched nodes or relationships
- `CREATE INDEX` / `DROP INDEX`: index management

Important:
- NQL does **not** create the storage/database container. That is done through the API with `Graph.open(...)` or `Graph.in_memory()`.
- NQL does **not** currently support `CREATE GRAPH`, `BEGIN`, `ROLLBACK`, or `MERGE` (`upsert` covers it, node by node). Each `add`/`update`/`upsert`/`delete` runs in its own transaction; explicit transactions are the API (`graph.begin_transaction()`).
- The grammar has `sketch <name> = <statement>` and `commit <name>` (staged changes), but `execute_statement` (Rust) and `execute_nql` (Python) reject them with a named error since 0.9.4; sketches are the Rust API `nopaldb::query::SketchManager`. Until 0.9.3 they answered an OK message without doing anything.
- Write patterns have one hop and honour the direction and the inline properties of nodes and edges (0.8.4; a single-node `delete`/`update` ignored them until 0.10.17 and touched every node of the label): they change exactly what `find` with the same pattern returns. A longer or quantified write pattern is a named error.

### ADD
```nql
add (a:Person {name: "Alice"})-[:KNOWS {since: 2020, strength: "high"}]->(b:Person {name: "Bob"})
```

The edge goes where the arrow points: `add (a)<-[:KNOWS]-(b)` creates b → a. An edge has one direction, so `-[:T]-` and `<-[:T]->` are rejected in `add`.

### UPDATE
```nql
update (a:Person)-[r:KNOWS]->(b:Person)
set r.since = 2024, b.city = "Mexico City"
where a.name = "Alice" and b.name = "Bob"
```

The value in `set` is a literal, a property of the same variable, or arithmetic over them: `set r.servings = r.servings + 1` ([#269](https://github.com/sharop/nopaldb/issues/269)). Every value is read from the element as it was before the `update` (`set n.a = n.b, n.b = n.a` swaps them), and arithmetic over a missing property writes `null`. An error, such as an overflow, writes nothing. Reading another variable of the pattern (`set b.city = a.city`) or calling a function is an error: one node can take part in several matches. Until 0.10.4 only literals were accepted; until 0.10.2 anything else answered OK and updated nothing.

### UPSERT
```nql
create unique index on Person(email)

upsert (p:Person {email: "s@example.org", name: "Sergio", visits: 0})
set p.visits = p.visits + 1
```

- **Identity:** the property of the literal that has a unique index on the
  label (`email` here). Without one, `upsert` is an error whose message gives
  the `create unique index` to run. The key cannot be `null`. If the literal
  holds two unique keys, both must lead to the same node (or to none). The
  key is found by value: `{email: 3}` finds the node with `3.0`, and a unique
  index refuses `3.0` next to `3` (0.11.20).
- **Created** when no node has the key: with the literal, then `set`.
- **Found:** only `set` is applied, over the node's current properties. The
  rest of the literal (`name` above) is ignored and the other properties are
  kept. If no value changes, nothing is written, not even to the WAL.
- `set` follows the rules of `update` and may only touch the upserted node,
  never its key. Arithmetic over a missing property writes `null`, so the
  initial value goes in the literal (`visits: 0`).
- **Result:** `nodes_created` + `created_ids`, or `nodes_updated` /
  `nodes_unchanged` + `matched_ids`.
- **Concurrency:** concurrent upserts of the same key leave one node, and
  each `set` sees the previous one's result. A plain write (`add`, `update`)
  that races an upsert on the key cannot duplicate it either: the unique
  index refuses the losing commit, and the upsert retries.
- `explain upsert (...)` shows which unique index finds each node.
- Unlike the API's `upsert_node` / Python `graph.upsert`, whose `props`
  replace the whole property map, `upsert` keeps what it does not set.

**With relationships** — this is how NQL connects two nodes that already
exist (`add` always creates its nodes):

```nql
upsert (a:Person {email: "a@example.org"})-[r:FRIEND_OF {since: 2020}]->(b:Person {email: "b@example.org"})
set r.seen = true
```

- Each node is found or created on its own by its key, and then each edge by
  `(source, type, target)`. A missing edge between two existing nodes creates
  that edge, never a copy of the nodes (Cypher's `MERGE` matches the pattern
  as a whole).
- Like a node, an edge is created with its literal (`since`) plus `set`, and
  when found only `set` applies. If several edges of the type already join
  the pair, it is an `AmbiguousUpsertKey` error.
- Each relationship needs a type and a direction: `-[:T]->` or `<-[:T]-`
  (the arrow says which way the edge goes). `-[:T]-` and a quantifier are
  errors.
- Chains work: `(a)-[:T]->(b)<-[:T]-(c)`. A variable written again bare,
  `(a)`, is the same node; two variables with the same key are an error.
- `set` may touch any node or relationship variable of the pattern.
- The whole statement is one transaction, written whole or not at all. The
  result adds `edges_created` / `edges_updated`.
- Concurrent upserts of one pattern leave one edge: each takes the locks of
  every node's key. An edge has no unique index, so a plain `add` that
  races it can still add a second one.

### DELETE
```nql
// Deletes only the matched relationship
delete (a:Person)-[:KNOWS]->(b:Person)
where a.name = "Alice" and b.name = "Bob"

// Deletes nodes (and their incident relationships)
delete (p:Person)
where p.name = "Bob"
```

End-to-end examples in NQL, Rust and Python:
[NQL_WRITE_CRUD_HANDS_ON.md](../NQL_WRITE_CRUD_HANDS_ON.md).

---

## Indexes (CREATE INDEX / DROP INDEX)

```nql
create index on Person(email)                      // hash (default): equality lookups
create index on Person(age) type btree             // range queries
create index on Article(body) type fulltext        // BM25 text search, used by hybrid()
create unique index on Person(email)               // refuses a second Person with the same email
                                                   // (on an existing index, makes it unique without dropping it)
drop index Person_email                            // by name, as `create index` returned it
```

An index is its label, property and type: one property can carry an equality
index (hash or btree) and a full-text one, and equality uses the first while
`hybrid()` uses the second. The name is a handle for `drop index` and
`list_indexes`: `Label_property` for the first index of a property, then
`Label_property_<type>` (`Article_body_fulltext`), then that with `_2`, `_3`, …
when a label spells the same name (`Doc_a(b)` and `Doc(a_b)`). Until 0.11.13
the name was the identity, so the second index on a property failed with
`already exists`.

A **unique** index (hash or btree) refuses any write — `add`, `update`, a
transaction, the bulk loader — that would leave two nodes of the label with
the same value; the statement fails with a unique-index violation and writes
nothing. Nodes without the property, or with `null`, are not constrained.
Creating it over data that already repeats a value fails and lists the
repeats. See [Unique Index](../INDEXING_DOCS.MD#4-unique-index).

The text of a full-text search (`hybrid(n, text = "…")`) is read as tantivy
query syntax when it is valid (`salsa AND "mole negro"`) and as plain words
when it is not, such as a question with an apostrophe or a colon (#377).

### Full-text analyzer

A full-text index tokenizes its documents once, at indexing time, and every
query against it goes through the **same** analyzer. By default that is
tantivy's `default` tokenizer: split on non-alphanumerics, lowercase, nothing
else, so `clasificacion` does not find `clasificación` and `catálogos` does not
find `catálogo`. The `with (...)` clause configures the analyzer per index:

```nql
// Everything on for Spanish: stemming, stop words, accent folding
create index on Nota(cuerpo) type fulltext with (language = "spanish")

// Each switch can be turned off (or on without a language, for folding only)
create index on Nota(cuerpo) type fulltext with (language = "spanish", stopwords = false)
create index on Nota(cuerpo) type fulltext with (ascii_folding = true)
```

| Option | Values | Effect |
|---|---|---|
| `language` | `"arabic"`, `"danish"`, `"dutch"`, `"english"`, `"finnish"`, `"french"`, `"german"`, `"greek"`, `"hungarian"`, `"italian"`, `"norwegian"`, `"portuguese"`, `"romanian"`, `"russian"`, `"spanish"`, `"swedish"`, `"tamil"`, `"turkish"` | Language of the stemmer and the stop-word list. Alone, it turns the three switches below on. |
| `stemming` | `true` / `false` | Reduce words to their stem (`catálogos`, `catálogo` → `catalog`). Needs `language`. |
| `stopwords` | `true` / `false` | Drop the language's stop words (`de`, `la`, `el`). Needs `language`; lists exist for danish, dutch, english, finnish, french, german, hungarian, italian, norwegian, portuguese, russian, spanish, swedish. |
| `ascii_folding` | `true` / `false` | Fold accents to ASCII (`clasificación` → `clasificacion`), so a query typed without accents matches. Works without a language. |

`with (...)` is only valid with `type fulltext`; an unknown option or a value of
the wrong kind is a parse error, never a silently ignored setting.

**Changing the analyzer requires reindexing.** The tokens on disk were produced
by the old chain, so there is no in-place change: `drop index Nota_cuerpo` and
create it again (it repopulates from the nodes). Creating an index that already
exists tells you exactly that. The analyzer is stored next to the index and
survives reopening the database; indexes created before 0.5.13 keep the default.

Rust: `graph.create_index_with(label, property, IndexType::FullText, IndexOptions { analyzer: Some(FullTextAnalyzer::for_language("spanish")) })` and `graph.describe_index(name)`. Python: `graph.create_index("Nota", "cuerpo", "fulltext", analyzer={"language": "spanish"})` and `graph.describe_index("Nota_cuerpo")`.

---

## Vector and hybrid search in WHERE

With the `embeddings-index` / `hybrid` features, two predicates turn a pattern
into a top-K search instead of a scan. The query vector comes either from a
**reference node** looked up by its `name` property (positional form) or,
since 0.6.9, from a **vector literal written in the query** (named form): a
GraphRAG agent embeds the question and searches with it, no node needed.
K is `k = N` when given. Without `k`, a single-node query uses its `LIMIT`
(10 if there is none) and a pattern uses 10, whatever its `LIMIT`. Rows come
out best first unless you `ORDER BY`.

```nql
// Nearest neighbours of the node named "q" in the "minilm" embedding space
find n.title from (n:Article) where similar_to(n, "q", "minilm") limit 10

// Same with the question's vector inside the query
find n.title from (n:Article)
where similar_to(n, vector = [0.12, -0.03, 1e-05, …], model = "minilm", k = 10)

// Full-text + vector, fused by Reciprocal Rank Fusion
find n.title from (n:Article) where hybrid(n, "graph memory", "q", "minilm") limit 10
find n.title from (n:Article)
where hybrid(n, text = "graph memory", vector = [...], model = "minilm", k = 10)

// Search and expand in one query: the search seeds a one-hop pattern
find c.text, e.name from (c:Chunk)-[:MENTIONS]->(e:Entity)
where similar_to(c, vector = [...], model = "minilm", k = 10)

// … or a two-hop one (chunk → entity → related entity), with the chunk's score on every row
find c.text, f.name, score(c) from (c:Chunk)-[:MENTIONS]->(e:Entity)-[:RELATED]->(f:Entity)
where hybrid(c, text = "riego", vector = [...], model = "minilm", k = 10)

// Tuned: every HybridQuery parameter is a named option
find n.title from (n:Article)
where hybrid(n, "graph memory", "q", "minilm", rrf_k = 30, ef_search = 128, overfetch = 8, text_index = "Article_body")
limit 10
```

| Function | Forms | Notes |
|---|---|---|
| `similar_to(n, "ref_name"[, "model"][, k = N][, options…])` | reference node by `name` | HNSW k-NN; exact below 1024 vectors; the top-K is computed inside the pattern's label |
| `similar_to(n, vector = [...], model = "…"[, k = N][, options…])` | vector literal | same, with the question's vector |
| `hybrid(n, "text", "ref_name", "model"[, options…])` | reference node | RRF of full-text and vector; the top-K is computed inside the pattern's label |
| `hybrid(n, text = "…", vector = [...], model = "…"[, k = N][, options…])` | named; `text` and/or `vector` | text-only or vector-only hybrid is allowed |

Rules: `vector` is a non-empty list of numbers (integers are accepted, and
`1e-05` parses) whose length must match the model's index; `vector` requires
`model`; a call gives either a reference node or a literal, not both. Named
options of `hybrid`: `rrf_k` (number > 0, default 60), `ef_search` (integer
≥ 1, default 100), `overfetch` (integer ≥ 1, default 4), `text_index` (string,
default: the label's full-text index, which must be the only one: none or several is an error that names them; until 0.11.9 the first one was taken). Unknown options, wrong
value kinds, or a wrong number of positional arguments are validation errors
that name the problem; no other function accepts named options.

Named options of `similar_to`: `overfetch` (integer ≥ 1, default 4) and
`ef_search` (integer ≥ 1, default 100). With a labelled pattern the index is
asked for `overfetch·k` neighbours and the first `k` of the label are kept; if
fewer carry the label the fetch grows ×4 (up to 4096), and if the label is that
rare among the nearest neighbours the label's own nodes are searched. So the
query returns `k` rows whenever the label has `k` nodes with an embedding
(0.6.10; before, a fixed `4·k` could return fewer rows, even none).

**`score(var)` in FIND (0.6.10).** The score of the WHERE's vector search for
the node of each row: cosine similarity (`1 - distance`) with `similar_to`,
the RRF score with `hybrid` (with both, the `similar_to` one, which is the row
order). Higher is better in both. Useful to cut the context at a threshold or
split a token budget:

```nql
find c.text, score(c) as s from (c:Chunk)
where similar_to(c, vector = [...], model = "minilm", k = 10)
```

`score(var)` needs a `similar_to`/`hybrid` on that same variable, works in
one- and two-hop patterns (each expanded row carries its searched node's score), and is
only a FIND column: rows already come best first, so it is rejected in WHERE,
ORDER BY, GROUP BY and HAVING, and next to aggregations. EXPLAIN names its
source (`Score: score(c) = cosine similarity of similar_to(c) …`).

**What `score(var)` returns depends on the search — and so does a sensible
threshold (#228).** Since 0.6.17 the raw pieces are columns of their own,
with the same rules as `score`:

| column | with `similar_to` | with `hybrid` | with both |
|---|---|---|---|
| `score(var)` | cosine similarity, in `[0, 1]` | RRF score `Σ 1/(rrf_k + rank)`: **at most `2/rrf_k`** (0.033 with the default 60) | the `similar_to` one (it is the row order) |
| `rank(var)` | 0-based position in the search | 0-based position in the fused ranking | position in `similar_to` |
| `text_score(var)` | `null` | raw BM25 of the text branch; `null` if that branch did not rank the node | the `hybrid` one |
| `vector_score(var)` | cosine similarity (= `score`) | cosine similarity of the vector branch; `null` if that branch did not rank the node | cosine of `similar_to` |

So cut by an absolute threshold only on a cosine: `score(c)` with
`similar_to`, or `vector_score(c)` with `hybrid`. An RRF score is a rank
blend, not a similarity: a threshold such as `s > 0.45` keeps nothing, ever.
With `hybrid`, cut by `rank(c)` or by `limit`, and use `text_score` /
`vector_score` to see which branch brought the row:

```nql
find c.text, rank(c), text_score(c) as bm25, vector_score(c) as cos
from (c:Chunk)
where hybrid(c, text = "riego por goteo", vector = [...], model = "minilm", k = 10)
```

Where the search may live: a single-node pattern, or **one** linear pattern
of one or two hops `(a)-[:T1]->(b)[-[:T2]->(c)]` whose first node is the
searched variable (the candidates seed the pipeline: `k` bounds the seeds and
`LIMIT` caps the expanded rows, so give `k` explicitly; `score(a)` and the
raw scores travel with every expanded row; the `where` predicates on the
other variables apply after the expansion). Two hops is the multi-hop of GraphRAG, "chunk → entity →
related entity", in one query (0.6.19). Longer chains, quantifiers or
searching a target variable are validation errors. With several patterns in
the `from` (#384), the first one must start at the searched variable and
expands from the seeds; the others restrict where the search looks (see
below). Before 0.6.9 such queries, and any
malformed `similar_to`, were silently ignored and returned every row.
`explain` prints the effective parameters (`SimilarTo:` / `Hybrid:` lines,
the vector shown as `<literal dim=N>`), the strategy (`VECTOR SEARCH
(similar_to)`, `PATTERN PIPELINE (seed: HYBRID, hops: 2)`, …), a `Search
universe:` line with the predicates pushed into the search and, in a
pattern, a `Seeds:` line with `k`, the hops and the `LIMIT`.

**The `where` is the universe of the search (0.7.0, #214 phase 2).** The
predicates on the searched variable that can be computed before ranking are
pushed into the search, so `k` is the top-k *inside* them:

```nql
find c.text, score(c) from (c:Chunk)
where hybrid(c, text = "riego", vector = [...], model = "minilm", k = 10)
  and c.tenant = "t7" and c.lang in ["es", "pt"]
```

returns the 10 best chunks of tenant `t7` in Spanish or Portuguese. Until
0.6.20 it ranked the whole label and dropped the other tenants afterwards, so
it could return fewer than 10 rows, or none. Pushed: `v.p = literal` and
`v.p in [literals]` with non-null scalars (string, integer, float, boolean;
equality is typed, `1` is not `1.0`, as everywhere in NQL), `v.id = "…"` /
`v.id in [...]`, and the pattern's inline properties `(c:Chunk {kind: "x"})`.
Everything else — ranges, `!=`, `not in`, `null`, list or object values,
functions, other variables — still applies to the search's rows, and the whole
`where` is always re-applied, so pushing never admits a row that fails it.
`rank(c)` and `score(c)` are computed in that universe, the same as
`search_hybrid(props=...)` from Python: a row that was already returned can get
a better rank and a higher RRF `score`, and a threshold on it keeps more rows
than before (a cosine from `similar_to` does not change). The search must be
a condition of the top-level `and` of the `where`: under `or`, a
second search of the same kind, or a search inside another function is a
validation error (until 0.6.20 `hybrid(...) or c.x = 1` silently returned only
the search hits). `and` binds tighter than `or`. Details and the
Rust/Python API: [HYBRID_SEARCH.md](../HYBRID_SEARCH.md), [EMBEDDINGS.md](../EMBEDDINGS.md),
[GRAPHRAG.md](../GRAPHRAG.md).

**Search inside a community: `in_community` (#214 phase 2b).** A materialized
community (`materialize_communities`) is a universe too:

```nql
find c.text, score(c) from (c:Chunk)
where hybrid(c, text = "riego", vector = [...], model = "minilm", k = 10)
  and in_community(c, "leiden/L0/…", via = "MENTIONS")
```

ranks inside the chunks that have a `MENTIONS` edge to a member of that
community. Without `via`, `in_community(e, key)` is the members themselves,
for a search over the entities. It is a seed constraint
([NQL semantics](../NQL_SEMANTICS.md#2-search-the-universe-seed-constraints-and-expansion-constraints)):
- it intersects with the other pushed predicates (`c.id in [...]`, properties);
- it is the same universe as Python `community_members(key, via=…)`;
- it equals, as a set, what the pattern
  `(c)-[:MENTIONS]->(e)-[:IN_COMMUNITY]->(k:Community) where k.key = "…"` returns.

It is only valid as a condition of the top-level `and`, next to `hybrid` or
`similar_to` on the same variable. Anywhere else, with an unknown option, or
with an unknown key, it is a named error. To filter rows by community without
a search, write that pattern.

**Search over several patterns (#384).** With more than one pattern in the
`from`, the first one starts at the searched variable and expands from the
seeds; every other pattern that reaches that variable, directly or through
variables shared with other extra patterns, restricts where the search looks:

```nql
find r.nombre, i.nombre, score(r)
from (r:Receta), (r)-[:USA]->(i:Ingrediente)
where similar_to(r, vector = [...], model = "minilm", k = 5)
  and i.temporada = "invierno"
```

returns the 5 recipes nearest to the vector **among those that use a winter
ingredient**, one row per such ingredient. The parts of the `where` whose
variables are all in those patterns (`i.temporada = "invierno"`) count for
the universe; the ones that only read `r` keep their usual rules (equalities
and `in` are in the universe, a range on `r` filters the rows). Written as one pattern, `from (r:Receta)-[:USA]->(i:Ingrediente)`,
the same `where` is an expansion constraint: the 5 nearest recipes, and those
without a winter ingredient give no row. A pattern that joins the first one
through another variable (`(i)-[:IN_COMMUNITY]->(k)`) only filters rows.
Rows come in seed order with `score(r)` in each, aggregations work over them,
and `explain` prints a `Search universe from patterns:` line with the
patterns and the size of the universe (to know the size, `explain` reads
those patterns). Each extra pattern is read once for the universe: from its
other end when it starts at the searched variable, its hops are fixed and in
one direction, and that end has a label and an equality or `in`
(`i.temporada = "invierno"`); in full otherwise. An extra pattern that starts
at the searched variable without quantifiers is read again from the seeds for
the join (#388). `explain` says `Pattern N: read from i for the universe` and
`Pattern N: read again from the seeds for the join`. The rows and their order
are the same either way.
`Graph::max_join_rows` applies to the join of the extra patterns.

---

## Aggregations & Functions

NQL supports functions for data summarization, ideal for statistical analysis.

Function names are matched without case (`COUNT(*)` is `count(*)`). A name that is not an NQL function is an error in every clause (since 0.10.3; until 0.10.2 it was dropped without one). There is no `id(n)`: the id is the property `n.id`.

- `count(*)`: Counts the rows (or the rows of each group).
- `count(p.email)`: Counts the values present; a missing property or a null does not count.
- `sum(p.amount)`: Sums the numbers (`0.0` with none). The argument can be an expression: `sum(p.price * p.qty)`.
- `avg(p.age)`: The average of the numbers present; `null` with none.
- `min(p.score)`, `max(p.score)`: The smallest and largest value, compared as `order by` does; `null` with no values.

These are the same by every path, whatever the shape of `from` (one node, one hop, several patterns or several hops) (#364). Until 0.10.10 a pattern of one node counted every node in `count(x)`, divided `avg(x)` by every node, failed `min`/`max` with no values and took only a property as argument. Without `order by`, the groups of `group by` come in the order they first appear, with the keys as their values (a missing key is a `null` group).
- `degree(n)`, `pagerank(n)`, `betweenness(n)`, `clustering(n)`: Graph analytics, one value per node: `find n.name, degree(n) as d` gives one row per node. The average or the extremes are aggregations over them: `avg(degree(n))`, `max(pagerank(n))`, also per group with `group by`. Until 0.10.2 `find degree(n)` without grouping gave one row with the average.
- `community(n)`: Exact global community detection (Louvain, modularity-based).
- `community_fast(n)`: Approximate local community detection for low-latency exploration.
- `leiden(n)`: Exact global community detection using **Leiden / CPM** (Traag et al. 2019). Guarantees internally well-connected communities. Uses a separate cache from `community()` — both can coexist in the same query. Options (0.6.11): `leiden(n, labels = ["Entity"], edge_types = ["RELATED"], weight = "w", gamma = 0.2)` — scope the partition to those labels and edge types (nodes outside get `null`), weight pairs by the sum of the numeric edge property `w`, and set the CPM resolution (default 0.1). One configuration per query; details in [ALGORITHMS.md](../ALGORITHMS.md).
- `constraint(n)`, `effective_size(n)`: Burt's structural holes, one value per node. A low constraint and a high effective size mark a broker between groups that do not touch. Options, as in `leiden`: `constraint(n, labels = ["Person"], edge_types = ["KNOWS"], weight = "w")`; every call in one query uses the same options. They run over the whole graph (or the scope of the options), not over the matched nodes. A node without contacts gives `null`, and averages over a group count only the nodes with a value. Definitions and worked values in [ALGORITHMS.md](../ALGORITHMS.md).
- `shortestPath("source-uuid", "target-uuid")`: Shortest distance between two nodes (returns `-1.0` when no path exists).
- `shortestPath(a, b)` and `path(a, b)` over two node variables of the `from` (0.11.4): one value per row, for the two nodes of that row. `shortestPath(a, b)` is the distance in hops (`-1.0` with no path); `path(a, b)` is the path itself, `{"nodes": [{id, label}, …], "edges": [{id, type, source, target}, …], "length": n}` (`edges[i]` joins `nodes[i]` and `nodes[i+1]`), or `null`. With several edges between a pair, the edges say which one the path took. Options, as in Python: `path(a, b, edge_types = ["KNOWS"], direction = "both", max_depth = 4)`; `direction` is `"out"` (default), `"in"` or `"both"`. They go only in `find`, not in `where`, `order by` or aggregations. Example: `find path(a, b) as p from (a:Person {name: "Ana"}), (b:Person {name: "Luis"})`. The same walk in Rust is `Graph::shortest_path_between`, in Python `graph.shortest_path(a, b)`.

`community(n)` and `leiden(n)` compute global partitions, so `LIMIT` is applied after aggregation and does not reduce first-run cost.
Both functions reuse topology-versioned caches independently — a topology change invalidates both.

**Analysis Example:**
```nql
find count(*), avg(p.age)
from (p:User)
where p.active = true
```

```nql
// Exploration (fast/approximate)
find community_fast(n) as cluster_fast
from (n)
limit 1

// Exact Louvain partition
find community(n) as cluster
from (n)
limit 1

// Leiden (Traag et al. 2019) — well-connected communities, deterministic
find n.name, leiden(n) as leiden_cluster
from (n)
order by leiden_cluster
limit 20

// Compare Louvain vs Leiden in one query (independent caches)
find n.name, community(n) as louvain, leiden(n) as leiden_comm
from (n)
limit 10
```

---

## Data Export (EXPORT)

Export the result of a `find` to CSV, JSON, Arrow IPC or Parquet. `export` goes
at the end of the query, after `limit`.

### Syntax
```nql
find p.name, p.age
from (p:Person)
export csv with path="path/to/file.csv", header=true, separator=","
```

```nql
find p.name, p.age
from (p:Person)
export json with path="path/to/file.json", pretty=true
```

```nql
// No path: the result comes back inline, one JSON object per line
find p.name, p.age
from (p:Person)
export json with jsonl=true
```

```nql
// Binary formats always write a file
find p.name, p.age from (p:Person) export arrow with path="people.arrow"
find p.name, p.age from (p:Person) export parquet "people.parquet"
```

`export` before `find` is not supported.

### Formats and options

| Format | Options | Without a path |
|---|---|---|
| `csv` | `path`, `separator` (default `","`), `header` (default `true`) | returned inline |
| `json` | `path`, `pretty` (default `false`), `jsonl` (default `false`) | returned inline |
| `arrow` | `path` (required): writes an Arrow IPC file | error |
| `parquet` | none: the path goes in the syntax, `export parquet "file.parquet"` | — |

Options are checked per format (0.9.4). An unknown option is a named error
that lists the valid ones: `export csv with delimiter=";"` fails and says the
option is `separator`. `arrow` and `parquet` need the `analytics` feature (the
Python wheel includes it); without it they are a named error. Until 0.9.3
unknown options were ignored, `export arrow` returned a text summary and
`export parquet` reported success without writing the file.

Inline export (csv and json without `path`): in Rust,
`graph.execute_statement(q)` returns `NqlResult::Export { data, .. }` with the
text; in Python, `graph.execute_nql(q).data` (new in 0.9.4). With a path,
`data` holds the same text (csv/json) or the written path (arrow/parquet).

**Example (CSV export):**
```nql
find p.name, p.age
from (p:Person)
order by p.age
export csv with path="./users.csv", header=true
```

---

## Time travel (AT TIMESTAMP)

Since 0.10.2 a query can read the graph as it was at a past moment.
`at timestamp <ts>` goes after `limit` and before `export`:

```nql
find p.name from (p:Person) limit 10 at timestamp 42
find a.name, b.name from (a:Person)-[k:KNOWS]->(b:Person) where k.since > 2020 at timestamp 42
```

`<ts>` is a value of the database's logical clock, which grows with every
commit; it is not Unix time. `graph.last_commit_timestamp()` (Rust and
Python) gives the timestamp of the latest write: keep it next to whatever you
want to read again later.

The query runs on the graph that was valid at `ts`: every node and edge in
its version of that moment, nothing created later, and nodes and edges
deleted later still present. Patterns, `where`, aggregations, `order by`,
graph algorithms (`degree`, `pagerank`, `community`…), `instanceOf` /
`subClassOf` and `export` all work on that graph. At the latest commit, or
later, the answer is the current one. This is also the first point-in-time
read in Python (`graph.execute_nql(...)`).

What it cannot answer:
- **`ts` below the GC horizon** (`graph.gc_horizon()`): the garbage collector
  removed that history. `HistoryUnavailable`.
- **`ts` below a history floor**: data written without a version before
  0.10.1 has history only from the floor F set the first time 0.10.1 opened
  the database ([UPGRADING_0.10.md](../UPGRADING_0.10.md)).
  `HistoryUnavailable`, which names the entity and F.
- **Data with no history**: `similar_to`, `hybrid`, `in_community`, the
  search scores (`score`, `rank`, `text_score`, `vector_score`),
  `has_embedding` and the path and pattern embedding functions read vectors,
  full-text and saved communities, which only exist in their current state.
  They are a named error with `at timestamp`.

**Cost.** Each query reads the whole history and builds the graph at `ts` in
memory before running: O(all versions) time, and memory for everything valid
at `ts`. `explain` shows it:

```
Time travel: graph materialized at timestamp 42 (1200 nodes, 3400 edges), reading the whole history; the plan below runs on that copy
```

Indexes created with `create index` are not copied: on the past graph the
query scans. For many reads of single nodes, the Rust API is cheaper:
`graph.get_node_at(id, ts)` and the snapshot `graph.as_of(ts)`. Until 0.10.1
`at timestamp` was a named error, and until 0.9.3 it read the current state
with no warning.

---

## Comments

```nql
// Single-line comment
/* Block comment */
```

---

## Data Types

| Type | Example | Note |
|------|---------|------|
| String | `"Text"` or `'Text'` | Use double or single quotes. Escapes: `\"`, `\'`, `\\`, `\n`, `\r`, `\t` (a Windows path is `"C:\\dir"` or `"C:/dir"`). |
| Int | `42` | Integers. |
| Float | `3.14` | Decimals. |
| Bool | `true`, `false` | Boolean logic. |
| Null | `null` | Absence of value. |
| List | `[1, -2]`, `["a", "b"]` | Literal lists, for `in [..]` and `vector = [...]`. |

---

## Examples by Discipline

### 🔬 For Sociologists: Network Analysis
Finding opinion leaders in a community.
```nql
// Who is "followed" by people who are themselves highly followed?
find leader.name
from (leader:Person) <- [:FOLLOWS] <- (follower:Person) <- [:FOLLOWS] <- (fan:Person)
limit 20
```

### 📊 For Marketers: Segmentation
Identify young customers who bought tech products.
```nql
find c.name, c.email
from (c:Customer) -> [:BOUGHT] -> (p:Product)
where c.age < 25 and p.category = "Technology"
```

### 🛡️ For Security Analysts: Fraud Detection
Detect suspicious transaction chains between accounts.
```nql
find a.id, b.id, c.id
from (a:Account) -> [:TRANSFERS] -> (b:Account) -> [:TRANSFERS] -> (c:Account)
where a.risk_flag = true and c.risk_flag = true
```

### 💻 For Developers: Backend API
Retrieve user profile and permissions.
```nql
find u.username, r.role_name
from (u:User {username: "ana"}) -> [:HAS_ROLE] -> (r:Role)
```

---

## Need Help?

- **Python Integration:** See `NQL_TUTORIAL.md`.
- **Github:** [NopalDB Repository](https://github.com/sharop/nopaldb)

**NopalDB** - *Graph data for everyone.* 🌵
