# Graph Algorithms in NopalDB

NopalDB includes 8 built-in graph algorithms, all callable from the NQL query
language (shortest path only returns the distance in NQL; the path itself
needs the Rust API).

---

## 🎯 Available Algorithms

| Algorithm | Complexity | Use Case | NQL Function |
|-----------|-----------|----------|--------------|
| **PageRank** | O(E·k) | Importance ranking | `pagerank(n)` |
| **Betweenness** | O(V·E) | Bridge detection | `betweenness(n)` |
| **Clustering** | O(V·d²) | Community cohesion | `clustering(n)` |
| **Degree** | O(E) | Connectivity | `degree(n)` |
| **Shortest Path** | O(E·log V) | Path finding | `shortestPath("src-uuid", "dst-uuid")` (distance); `path(a, b)` / `shortestPath(a, b)` over variables (0.11.4) |
| **Community (Louvain)** | O(E·log² V) | Community detection | `community(n)` |
| **Community (Leiden)** | ~O(E · levels · iterations) | Well-connected communities, hierarchy | `leiden(n)` |
| **Structural holes** | O(Σ d·min(d, d′)·log d) | Brokers between groups | `constraint(n)`, `effective_size(n)` |

*k = iterations, d = avg degree, V = nodes, E = edges, iter = outer loop count*

---

## 📊 1. PageRank

**Purpose**: Measure global importance/influence of nodes

### Example
```sql
// Find most influential people
find n.name, pagerank(n) as rank
from (n:Person)
order by rank desc
limit 10
```

### Parameters
- **Damping**: 0.85 (default)
- **Iterations**: 100 (default)
- **Tolerance**: 1e-6 (default)

### Output
- Score between 0 and 1
- Higher = more influential

### Best For
- Social network analysis
- Web page ranking
- Citation networks
- Fraud detection (find key players)

---

## 🌉 2. Betweenness Centrality

**Purpose**: Identify bridges and bottlenecks in networks

### Example
```sql
// Find critical connectors
find n.name, betweenness(n) as bc
from (n:Person)
where betweenness(n) > 0.5
order by bc desc
```

> Filter with the function itself (`where betweenness(n) > 0.5`). Filtering by
> the projected alias (`where bc > 0.5`) returns no rows up to 0.9.3; from
> 0.9.4 an alias in WHERE stands for its expression (#294).

### Algorithm
- Brandes' algorithm
- Counts shortest paths through each node
- Normalized by (n-1)(n-2)

### Output
- Score between 0 and 1
- High score = important bridge

### Best For
- Find key intermediaries
- Identify choke points
- Detect money launderers
- Network vulnerability analysis

---

## 🔺 3. Clustering Coefficient

**Purpose**: Measure local cohesion and community density

### Example
```sql
// Find tightly-knit groups
find n.community, avg(clustering(n)) as cohesion
from (n:Person)
group by n.community
```

### Formula
```
C(v) = 2·T(v) / (k(v)·(k(v)-1))
```
- T(v) = triangles containing v
- k(v) = degree of v

### Output
- Score between 0 and 1
- 1.0 = all neighbors connected (clique)
- 0.0 = no neighbors connected

### Best For
- Detect fraud rings
- Find close-knit communities
- Measure network cohesion
- Identify echo chambers

---

## 📈 4. Degree Centrality

**Purpose**: Simple connectivity measure

### Example
```sql
// Find most connected nodes
find n.name, degree(n) as connections
from (n:Person)
order by connections desc
limit 10
```

### Variants
- **Total Degree**: In + Out (default)
- **In-Degree**: Incoming edges only
- **Out-Degree**: Outgoing edges only

### Output
- Count of connections (NQL returns it as a float, e.g. `3.0`)
- NQL computes total degree, not normalized; in/out degree and
  normalization are options of the Rust `DegreeConfig`

### Best For
- Quick connectivity analysis
- Hub detection
- Baseline metric
- Network statistics

---

## 🛤️ 5. Shortest Path

**Purpose**: Find optimal paths between nodes

### Example (Rust API)
```rust
use nopaldb::algorithms::shortest_path::{ShortestPath, ShortestPathConfig};

// Unweighted (BFS)
let sp = ShortestPath::with_defaults();
let result = sp.find_path(&graph, source, target).await?;

// Weighted (Dijkstra)
let config = ShortestPathConfig {
    weight_property: Some("weight".to_string()),
    max_length: None,
};
let sp = ShortestPath::new(config);
let result = sp.find_path(&graph, source, target).await?;

if let Some(path) = result {
    println!("Path: {:?}", path.path);
    println!("Distance: {}", path.distance);
}
```

### Example (NQL)
```sql
// Distance only (hops, or summed weight); -1.0 when there is no path.
// Both arguments must be node UUID string literals.
find shortestPath("<source-uuid>", "<target-uuid>") as dist
from (n)
limit 1
```

### Algorithms
- **BFS**: Unweighted graphs, O(V+E)
- **Dijkstra**: Weighted graphs, O(E·log V)

### Output
```rust
PathResult {
    path: Vec<NodeId>,    // Node sequence
    distance: f64,        // Total cost
}
```

### Best For
- Route planning
- Dependency analysis
- Transaction tracing
- Relationship paths

---

## 🏘️ 6. Community Detection (Louvain)

**Purpose**: Detect densely connected groups using modularity optimization.

### Example (Rust API)
```rust
use nopaldb::algorithms::community::{LouvainCommunity, CommunityConfig};

let config = CommunityConfig {
    resolution: 1.0,      // Higher = more communities
    max_iterations: 100,
    min_gain: 0.0001,
};

let louvain = LouvainCommunity::new(config);
let communities = louvain.detect(&graph).await?;

// communities: HashMap<NodeId, usize>
// Maps each node to its community ID (0, 1, 2, ...)
```

### Example (NQL)
```sql
find n.name, community(n) as cluster
from (n)
order by cluster
limit 25
```

### Algorithm
- Louvain method
- Modularity optimization
- Known limitation: can produce internally disconnected communities

### Output
- Community ID per node (0-indexed; NQL returns it as a float, e.g. `2.0`)
- Result cached per topology version
- Deterministic: nodes are processed in node-id order

### Best For
- Fraud ring detection
- Market segmentation
- Social group discovery
- Network partitioning

---

## 🏘️ 7. Community Detection (Leiden)

**Purpose**: Detect well-connected communities using the Constant Potts Model (CPM).
Leiden is a direct improvement over Louvain that **guarantees internally connected communities**.

> Traag, V.A., Waltman, L. & van Eck, N.J. (2019).
> *From Louvain to Leiden: guaranteeing well-connected communities.*
> Scientific Reports, 9, 5233. https://doi.org/10.1038/s41598-019-41695-z

### Key Differences vs Louvain

| Property | Louvain | Leiden |
|----------|---------|--------|
| Quality function | Modularity | CPM (Constant Potts Model) |
| Well-connected guarantee | ❌ No | ✅ Yes |
| Resolution limit | Present | Absent (CPM avoids it) |
| Deterministic | ✅ (node-id order) | ✅ (sorted iteration) |
| Separate cache | — | ✅ Independent of community() |
| NQL function | `community(n)` | `leiden(n)` |

### CPM Quality Function

```
H(P) = Σ_C [ e_C − γ · n_C · (n_C − 1) / 2 ]
```

- `e_C` = sum of edge weights inside community C
- `n_C` = number of nodes in C
- `γ` (gamma) = resolution parameter (higher → more, smaller communities)

**Interpretation of γ**: two nodes end up in the same community if and only if the edge density between them exceeds γ. Unlike modularity, γ has a direct density interpretation and is comparable across graphs.

### Phase 1 — Local Moving (CPM gain)

Nodes carry a **size** (1 for an original node; the number of members for an
aggregated one, see Phase 3). Moving node v (size s) from community S to T:
```
ΔH(v: S→T) = e(v, C_T) − e(v, C_S\{v}) − γ · s · (‖C_T‖ − (‖C_S‖ − s))
```
where ‖C‖ is the total size of C. With s = 1 this is the usual
`e(v,C_t) − e(v,C_s\{v}) + γ·(|C_s| − 1 − |C_t|)`. A node may also move to an
empty community. Nodes are processed through a queue (initially in node-id
order); when one moves, its neighbours in other communities are re-queued.

### Phase 2 — Refinement (well-connectedness guarantee)

Within each community C from Phase 1, restarts from singletons and applies restricted merges:
- Node v is **eligible** only if: `e(v, C\{v}) ≥ γ · (|C| − 1)`
- Subset R is **well-connected** in C if: `e(R, C\R) ≥ γ · |R| · (|C| − |R|)`
- Node v can join R only if it is still a singleton AND R is well-connected

This refinement step is the key contribution of the paper — it prevents the disconnected-community pathology of Louvain. The refined partition is **not** the result: it only decides how to aggregate (Phase 3).

### Phase 3 — Aggregation (since 0.6.11, #194)

Each refined part becomes a node whose size is its number of members, with
edge weights summed between parts; the Phase 1 partition is the starting
partition of the aggregated graph. Phases 1–3 repeat until Phase 1 groups
nothing. This is what lets whole communities merge: moving nodes one at a
time cannot join two halves of a dense group, because the first node to move
leaves its own neighbours behind. The result is the Phase 1 partition,
projected to the original nodes. The whole procedure is then iterated from
its own result until it no longer changes (at most `max_iterations` times).

**Until 0.6.10 the implementation was flat and broken** (#194): it reused
community ids across iterations (a community size could go below zero: a
panic in debug builds, silently corrupted results in release), the refinement
*replaced* the partition, and there was no aggregation. On graphs with planted
50-node communities it returned ~17× more communities than blocks and a much
lower CPM quality than the planted partition itself:

| graph | partition | communities | CPM quality (γ = 0.1) |
|---|---|---|---|
| 2k nodes, 40 dense blocks (p = 0.3) | planted | 40 | 9 718 |
| | ≤ 0.6.10 | 362 | 3 927 |
| | 0.6.11 | 40 | 9 718 |
| 10k nodes, 200 sparse blocks (~4 in-block edges per node) | planted | 200 | 12 031 |
| | ≤ 0.6.10 | 3 451 | 7 401 |
| | 0.6.11 | 632 | 14 290 |

On the sparse graph the in-block density (≈ 0.155) is close to γ, random
fluctuations form denser subgroups, and splitting a block genuinely raises
the CPM quality — hence more communities than blocks, and a quality above the
planted partition. `leiden(n)` results therefore change in 0.6.11: fewer,
larger communities with a higher CPM quality.

It is also faster (release build, sparse planted blocks, Apple Silicon):

| nodes | ≤ 0.6.10 | 0.6.11 |
|---|---|---|
| 10 000 | 1 340 ms | 58 ms |
| 100 000 | 18 067 ms | 761 ms |

Dense `Vec` indices replace per-node hash maps, and each aggregation level
works on far fewer nodes than the one before.

### Example (Rust API)

```rust
use nopaldb::algorithms::community::{LeidenCommunity, LeidenConfig};

// Default gamma = 0.1
let leiden = LeidenCommunity::with_defaults();

// Custom gamma
let leiden = LeidenCommunity::with_gamma(0.05);

// Full config
let leiden = LeidenCommunity::new(LeidenConfig {
    gamma: 0.1,           // CPM resolution — higher = more communities
    max_iterations: 10,   // outer loop limit
    min_gain: 1e-9,       // minimum CPM gain to accept a move
    // 0.6.11 (#190): scope and weight
    labels: Some(vec!["Entity".into()]),        // only these node labels
    edge_types: Some(vec!["RELATED".into()]),   // only these edge types
    weight_property: Some("w".into()),          // numeric edge property
});

let communities = leiden.detect(&graph).await?;
// HashMap<NodeId, usize> — 0-indexed community IDs
```

### Scope and weight (0.6.11)

- **`labels` / `edge_types`:** only nodes with those labels and edges of those
  types take part; an edge with an endpoint outside the scope is dropped. In a
  GraphRAG this keeps text chunks and their `MENTIONS` edges out of the
  entity partition. A node outside the scope has no community (`null` in
  NQL).
- **`weight`:** a numeric edge property. The weight of a connected pair is
  the **sum** of its edges (an edge without the property weighs 1), so
  repeated co-occurrences add up. If your graph stores each relation in both
  directions, keep the weight on one of them or filter with `edge_types`.
  Weights must be finite and ≥ 0. Without `weight`, every connected pair
  weighs 1, as before.
- **`gamma` with weights** compares against weight density: if your weights
  are not around 1, scale `gamma` accordingly.
- The partition does not depend on edge insertion order: neighbours are
  summed in node-id order.
- NQL: one `leiden(...)` configuration per query (the same options may repeat
  across FIND, WHERE, HAVING and ORDER BY). The cache is keyed by topology
  and options, so consecutive queries with different options do not reuse
  each other's partition. Python: `graph.leiden(labels=…, edge_types=…,
  weight=…, gamma=…)` returns `{node_id: community}` and shares that cache.
- Since 0.6.11 the aggregation phase merges whole communities (#194).

### Hierarchy (0.6.11, #190 b)

`detect_hierarchy` returns the community levels, **coarsest first**. Level 0
is exactly `detect()`. For level L+1, every community of level L with more
than `max_cluster_size` nodes is split again by Leiden on its own subgraph,
with `gamma · resolution_factor^(L+1)`; smaller ones carry over unchanged.
It stops when nothing splits, or at `max_levels`. This is the scheme of the
reference GraphRAG (hierarchical Leiden with a maximum cluster size).

- **Nested by construction:** every community of level L+1 lies inside one
  community of level L; `parent(level, community)` returns it.
- **Each level is CPM-optimal at its own resolution.** CPM has no resolution
  limit, so splitting a community's subgraph gives what the whole graph would
  give at that `gamma`.
- **Why not the aggregation levels?** The refined partitions the core
  aggregates internally come for free, but they are refinement fragments,
  not sub-communities. On 200 dense 50-node blocks with no inner structure
  they would add 1 917 and 247 "communities" below the 202 real ones, and
  never a level above the result.

```rust
use nopaldb::algorithms::community::{LeidenCommunity, LeidenConfig, LeidenHierarchyOptions};

let h = LeidenCommunity::new(LeidenConfig::default())
    .detect_hierarchy(&graph, &LeidenHierarchyOptions {
        max_cluster_size: 10,    // split communities larger than this (default 10)
        resolution_factor: 2.0,  // gamma multiplier per level (> 1, default 2)
        max_levels: 8,           // including level 0 (default 8)
    })
    .await?;
for (level, partition) in h.levels.iter().enumerate() {
    // partition: HashMap<NodeId, usize>; level 0 == detect()
}
let up = h.parent(1, 3); // community of level 0 that contains community 3 of level 1
```

Python: `graph.leiden_hierarchy(labels=…, edge_types=…, weight=…, gamma=…,
max_cluster_size=10, resolution_factor=2.0, max_levels=8)` returns a list of
`{node_id: community}`, coarsest first. Not cached; NQL keeps `leiden(n)`,
which is level 0.

Cost (release, Apple Silicon, default options): about 1.1–1.4× `detect()`.

### Persisted communities with stable keys (0.6.11, #190 c)

`Graph::materialize_communities(&levels, &CommunityMaterializeOptions)` stores
a hierarchy (e.g. `detect_hierarchy(...).levels`) in the graph:

```
(:Community {partition, level, key, size})
(member)-[:IN_COMMUNITY]->(:Community)          one edge per level
(:Community level L)-[:PARENT_OF]->(:Community level L+1)
```

- **Desired-state upsert in one transaction:** it reads what `partition`
  already holds, computes the diff and writes only that, atomically.
  Re-running on an unchanged partition writes nothing.
- **Stable keys:** a new community that overlaps a previous one of the same
  level by Jaccard ≥ `min_jaccard` (default 0.5) inherits its `key` *and its
  node id*, so anything attached to it (a community report) stays attached.
  With `min_jaccard > 0.5` the pairing is unique; below, it is assigned by
  descending Jaccard with deterministic tie-breaks. An unpaired community gets
  `partition/L<level>/<hash of its sorted member ids>`: the same partition
  gives the same keys regardless of insertion order.
- **Several partitions coexist** (`partition` = a name per gamma or scope);
  materializing one never touches another.
- Python: `graph.materialize_communities(levels, partition="leiden",
  min_jaccard=0.5)` takes what `leiden_hierarchy` returns and returns the
  counts. The communities are ordinary nodes: `find c.key from (c:Community)
  where c.level = 0`.

Key retention after adding 1% random edges (2k nodes, 3 seeds): 100% on the
hierarchical planted graph (its partition does not change), and 87–92% of
nodes per level on the sparse one, where 89–92% of communities are paired.

Cost (release, on disk, sparse planted graph, 3 levels):

| nodes | communities | first materialization | re-run, unchanged |
|---|---|---|---|
| 10 000 | 4 204 | 1.0 s | 42 ms |
| 100 000 | 41 806 | 21 s | 0.45 s |

Before #197 (property index with one entry per node), the first
materialization at 100k took 44 s: `partition` and `level`, shared by every
community, made those writes quadratic. What remains is committing ~380k
writes (42k nodes, 335k edges) in one transaction.

| graph | `detect()` | `detect_hierarchy` | communities per level |
|---|---|---|---|
| 10k, sparse 50-node blocks | 58 ms | 72 ms | 638 · 1 668 · 1 898 |
| 10k, 50-node blocks of 5 × 10 | 31 ms | 47 ms | 201 · 831 · 1 032 · 1 093 |
| 100k, sparse 50-node blocks | 782 ms | 872 ms | 6 317 · 16 744 · 18 745 |
| 100k, 50-node blocks of 5 × 10 | 396 ms | 546 ms | 2 024 · 8 478 · 10 317 · 10 836 |

### Example (NQL)

```sql
// Basic
find n.name, leiden(n) as cluster
from (n)
order by cluster
limit 25

// Scoped and weighted (0.6.11): only entities and their RELATED edges,
// weighted by the edge property `w`, with another resolution
find n.name, leiden(n, labels = ["Entity"], edge_types = ["RELATED"], weight = "w", gamma = 0.2) as cluster
from (n:Entity)
order by cluster

// With gamma guidance via EXPLAIN
explain find leiden(n) from (n)

// Compare Louvain vs Leiden (independent caches, single query)
find n.name,
     community(n) as louvain,
     leiden(n)    as leiden_comm
from (n)
order by leiden_comm
limit 20
```

### Gamma Selection Guide

| Graph type | Recommended γ |
|------------|--------------|
| Social / fraud networks | 0.05 – 0.15 |
| Financial transactions | 0.1 – 0.3 |
| Knowledge graphs | 0.05 – 0.1 |
| GNN clustering (dense) | 0.3 – 0.5 |
| Highly fragmented desired | 0.5 – 1.0 |

### Output
- Community ID per node (0-indexed, contiguous after renumbering; NQL returns it as a float)
- Separate topology-versioned cache from `community()` / Louvain
- Deterministic: same topology always produces the same partition

### Best For
- GNN pipelines where disconnected communities contaminate neighborhood embeddings
- Fraud ring detection requiring structural guarantees
- Any use case where Louvain community quality is suspect
- Research / comparison against Louvain baseline

---

## 🕳️ 8. Structural Holes (Burt)

**Purpose**: Find the brokers. A *structural hole* is the absence of a tie
between two contacts of the same node. A node next to many holes links groups
that do not touch each other: it gets non-redundant information and controls
what passes between them (Burt, 1992). Unlike betweenness, which looks at
every shortest path of the graph, both measures look only at the node's ego
network (its contacts and the ties among them).

### Example (NQL)
```sql
// The notes that join otherwise separate topics
find n.title, constraint(n, edge_types = ["MENTIONS"]) as c,
     effective_size(n, edge_types = ["MENTIONS"]) as e
from (n:Note)
where e > 3
order by c
limit 10
```

### Example (Rust API)
```rust
use nopaldb::algorithms::{StructuralHoles, StructuralHolesConfig};

let config = StructuralHolesConfig {
    edge_types: Some(vec!["KNOWS".into()]),
    weight_property: Some("weight".into()),
    ..Default::default()
};
let scores = StructuralHoles::new(config).compute(&graph).await?;
for (node, s) in &scores {
    println!("{node}: constraint {:.3}, effective size {:.2}, efficiency {:.2}",
             s.constraint, s.effective_size, s.efficiency);
}
```

In Python: `graph.structural_holes(labels=None, edge_types=None, weight=None)`
returns `{node_id: {"constraint", "effective_size", "efficiency"}}`.

### Definitions

$a(u,v) = w(u \to v) + w(v \to u)$ is the mutual weight of a pair, and $N(u)$
the contacts of $u$ in either direction.

- **Proportional tie strength:** $p_{uv} = a(u,v) / \sum_{k \in N(u)} a(u,k)$
- **Constraint:** $c(u) = \sum_{v \in N(u)} \big(p_{uv} + \sum_{q \in N(u)} p_{uq}\,p_{qv}\big)^2$.
  Low = many holes. It can exceed 1 in small dense networks, as Burt defined it.
- **Effective size:** $e(u) = \sum_{v \in N(u)} \big(1 - \sum_{q \in N(u)} p_{uq}\,m_{vq}\big)$
  with $m_{vq} = a(v,q) / \max_k a(v,k)$. Without weights or direction it is
  $n - 2t/n$ (Borgatti 1997): $n$ contacts, $t$ ties among them.
- **Efficiency** (Rust and Python): effective size over the number of contacts.

The values are those of NetworkX (`nx.constraint`, `nx.effective_size`) on a
`DiGraph` whose weights are the sums of the parallel edges. One exception: NetworkX 3.7
returns NaN for a node whose edges are all incoming, because its isolation
check looks at successors only; NopalDB gives the value its formula yields
over the contacts in both directions, as NetworkX 3.6 did.

### Worked values (undirected, unweighted)

| Graph | Node | Constraint | Effective size |
|---|---|---|---|
| Star of 3 leaves | centre | 0.3333 | 3.0 |
| Star of 3 leaves | leaf | 1.0000 | 1.0 |
| Triangles a-b-c and d-e-f, p tied to c and d | p (the bridge) | 0.5000 | 2.0 |
| same | c, d (the gates) | 0.6111 | 2.3333 |
| same | a, b, e, f | 1.0069 | 1.0 |
| Complete group of 4 | any | 0.9259 | 1.0 |

### Semantics
- **Direction:** contacts are predecessors and successors; a pair with
  `a→b` and `b→a` weighs 2, and parallel edges add up. (Leiden counts a
  connected pair once: it only needs to know whether a pair is tied.)
- **Options:** `labels`, `edge_types`, `weight`, as in `leiden`. An edge
  without the weight property weighs 1; a non-numeric, negative or
  non-finite weight is an error that names the edge. Every call in one
  query uses the same options: one pass serves both functions.
- **Scope:** the whole graph (or the scope of the options), not the nodes the
  query matched: the measure of a node depends on all its contacts. In a
  one-hop pattern, `constraint(b)` is the value of `b` in the graph, not in
  the matched pairs.
- **No contacts:** `null`, not 0. Self-loops are ignored. Averages over a
  group (`avg(constraint(n))`, `group by`) count only the nodes with a value.
- **Cost:** for each tie, the common contacts are found by walking the
  shorter of the two contact lists, so a hub with k leaves costs about k, not
  k². Not cached: each query computes it. Measured on an Apple M-series
  laptop, release build: 100,000 nodes and 400,000 edges, with 10 hubs of
  20,000 random contacts each, take about 0.25 s for every node.

### Best For
- Second-brain vaults: the note that bridges two topics (a MOC candidate)
- Social and economic networks: the broker between communities
- Fraud: the account that is the only link between two groups

---

## 🔄 Combining Algorithms

You can combine multiple algorithms in a single query:

```sql
find n.name,
      degree(n) as connections,
      pagerank(n) as importance,
      betweenness(n) as bridge_score,
      clustering(n) as cohesion
from (n:Person)
where degree(n) > 10
order by importance desc
limit 20
```

---

## 🎓 Algorithm Selection Guide

| Your Goal | Best Algorithm | Why |
|-----------|---------------|-----|
| Find influencers | PageRank | Global importance |
| Detect bottlenecks | Betweenness | Path dependency |
| Find tight groups | Clustering | Local density |
| Quick connectivity | Degree | Fast & simple |
| Optimal routing | Shortest Path | Minimal cost |
| Fast community exploration | community_fast | Label propagation (3 rounds) over the matched nodes only; approximate |
| Community detection (standard) | community / Louvain | Modularity optimization |
| Community detection (quality) | leiden / Leiden | CPM + well-connected guarantee |
| GNN neighborhood features | leiden | Disconnected communities break embeddings |

---

## ⚡ Performance Tips

### 1. Use GROUP BY for Aggregations
```sql
// In a group, aggregate the algorithm: avg, min, max or sum
find n.city, avg(pagerank(n)) as avg_rank
from (n:Person)
group by n.city
```

### 2. Filter Before Computing
```sql
// ✅ GOOD: Filter first
find betweenness(n) as bc
from (n:Person)
where n.age > 18

// ❌ BAD: Compute then filter in Python
```

### 3. Use Appropriate Algorithm
```sql
// ✅ GOOD: Degree for simple connectivity
find degree(n) as connections
from (n:Person)

// ❌ BAD: Betweenness for simple connectivity
// (10-100x slower than degree)
```

### 4. Batch Operations
```python
# ✅ GOOD: One query, multiple algorithms
result = graph.execute_nql("""
    find n.type,
          avg(degree(n)) as deg,
          avg(pagerank(n)) as pr,
          avg(clustering(n)) as cc
    from (n)
    group by n.type
""")

# ❌ BAD: Multiple queries
degrees = graph.execute_nql("find degree(n) from (n)")
ranks = graph.execute_nql("find pagerank(n) from (n)")
```

---

## 🧪 Testing

All algorithms include comprehensive test suites:

```bash
# Test individual algorithms
cargo test --lib pagerank
cargo test --lib betweenness
cargo test --lib clustering
cargo test --lib degree
cargo test --lib shortest_path
cargo test --lib community
cargo test leiden   # Leiden-specific tests

# Test all algorithms
cargo test --lib algorithms

# Python integration tests
python examples/test_all_algorithms.py
```

---

## 📚 References

### Academic Papers
- **PageRank**: Page, L., et al. "The PageRank Citation Ranking" (1999)
- **Betweenness**: Brandes, U. "A Faster Algorithm for Betweenness Centrality" (2001)
- **Clustering**: Watts, D.J., Strogatz, S.H. "Collective dynamics of 'small-world' networks" (1998)
- **Louvain**: Blondel, V.D., et al. "Fast unfolding of communities in large networks" (2008)
- **Structural holes**: Burt, R.S. *Structural Holes: The Social Structure of Competition* (1992), Harvard University Press; Burt, R.S. "Structural Holes and Good Ideas" (2004), *American Journal of Sociology* 110(2), 349–399, https://doi.org/10.1086/421787; Borgatti, S.P. "Structural Holes: Unpacking Burt's Redundancy Measures" (1997), *Connections* 20(1), 35–38; Everett, M.G. & Borgatti, S.P. "Unpacking Burt's Constraint Measure" (2020), https://uknowledge.uky.edu/management_facpub/4; NetworkX, *Structural holes*, https://networkx.org/documentation/latest/reference/algorithms/structuralholes.html
- **Leiden**: Traag, V.A., Waltman, L. & van Eck, N.J. "From Louvain to Leiden: guaranteeing well-connected communities" (2019). Scientific Reports, 9, 5233. https://doi.org/10.1038/s41598-019-41695-z

### Implementation Notes
- All algorithms are **async** for non-blocking execution
- **Caching** is used where appropriate
- **Memory-efficient** adjacency list construction
- **Configurable** parameters for all algorithms

---

## 🚀 Roadmap

Nothing is scheduled here; open an issue if you need another algorithm.

---

## 💡 Contributing

Want to add a new algorithm? Check out:
1. `src/algorithms/pagerank.rs` - Simplest example
2. `src/algorithms/betweenness.rs` - Advanced example
3. Follow the pattern: Config struct → Algorithm struct → `compute()` method
4. Add tests in the same file
5. Integrate into NQL via `aggregations.rs`

---

**Questions?** Open an issue on GitHub!  
**Examples?** Check `examples/test_*.py` files!
