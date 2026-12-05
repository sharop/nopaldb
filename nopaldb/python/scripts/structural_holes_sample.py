"""Guard: structural holes (Graph.structural_holes) against NetworkX.

A seeded directed graph with hubs, dense pockets, edges both ways, parallel
edges, self-loops, zero weights and isolated nodes. NetworkX is the oracle:
the graph is exported with nopaldb.networkx, collapsed to a DiGraph whose
weights are the sums of the parallel edges (an edge without `w` weighs 1),
without self-loops, and measured with nx.constraint and nx.effective_size.
Same values, weighted and not; isolated nodes are absent in NopalDB and NaN
in NetworkX. NetworkX 3.7 also gives NaN to a node with only incoming edges;
for those the sample rebuilds the value from NetworkX's own local_constraint
and normalized_mutual_weight. NQL constraint(n) gives the same numbers.
"""
import math
import random

import networkx as nx

import nopaldb
from nopaldb.networkx import to_networkx

rnd = random.Random(20261203)
N, M = 250, 900

g = nopaldb.Graph.in_memory()
tx = g.begin_transaction()
ids = [tx.add_node("Persona", {"i": i}) for i in range(N)]
for i in range(N, N + 3):
    tx.add_node("Persona", {"i": i})                          # isolated
for _ in range(M):
    a = rnd.randrange(N)
    roll = rnd.randrange(10)
    if roll < 3:
        b = rnd.randrange(4)                                  # hubs
    elif roll < 6:
        b = min(N - 1, a // 8 * 8 + rnd.randrange(8))         # pocket of 8
    elif roll == 6:
        b = a                                                 # self-loop
    else:
        b = rnd.randrange(N)
    props = {} if rnd.randrange(5) == 0 else {"w": rnd.choice([0, 0.5, 1, 2, 3.25])}
    tx.add_edge(ids[a], ids[b], "CONOCE", props)
    if rnd.randrange(4) == 0:
        x, y = (a, b) if rnd.randrange(2) else (b, a)
        tx.add_edge(ids[x], ids[y], "CONOCE", {})             # parallel or reverse
tx.commit()


def collapsed(weighted: bool) -> nx.DiGraph:
    D = nx.DiGraph()
    M_ = to_networkx(g)
    D.add_nodes_from(M_.nodes)
    for u, v, data in M_.edges(data=True):
        if u == v:
            continue
        w = data.get("w", 1) if weighted else 1
        D.add_edge(u, v, w=D.get_edge_data(u, v, {"w": 0})["w"] + w)
    return D


for weighted in (False, True):
    D = collapsed(weighted)
    # `nodes=` takes NetworkX's per-node formula, the one 3.4 and earlier
    # always used. Without it, NetworkX >= 3.5 with scipy installed takes a
    # sparse-matrix path that disagrees with that formula on this graph: it
    # drops contacts whose mutual weight is 0 (`w: 0` edges) and, for
    # effective_size, normalizes by the maximum along the wrong axis
    # (3.6.1: constraint differs on 8 / 56 nodes, effective_size on 114 /
    # 191, unweighted / weighted). NopalDB matches the per-node formula.
    want_c = nx.constraint(D, nodes=list(D), weight="w")
    want_e = nx.effective_size(D, nodes=list(D), weight="w")
    got = g.structural_holes(weight="w" if weighted else None)
    isolated = {n for n in D if D.degree(n) == 0}
    assert isolated, "the sample keeps isolated nodes"
    assert set(got) == set(D) - isolated, (len(got), len(D), len(isolated))
    for n in isolated:
        assert math.isnan(want_c[n]) and math.isnan(want_e[n])
    w = "w"
    for n, s in got.items():
        if math.isnan(want_c[n]) or math.isnan(want_e[n]):
            # NetworkX 3.7 tests `len(G[n]) == 0`, the successors only, so a
            # node with only incoming edges comes out as isolated, although
            # its own formula walks the contacts in both directions (3.6 gave
            # the value). Same formula, from NetworkX's public pieces.
            assert D.in_degree(n) > 0 and D.out_degree(n) == 0, n
            nbrs = set(nx.all_neighbors(D, n))
            nmw = nx.algorithms.structuralholes.normalized_mutual_weight
            want_c[n] = sum(nx.local_constraint(D, n, v, weight=w) for v in nbrs)
            want_e[n] = sum(
                1 - sum(nmw(D, n, q, weight=w) * nmw(D, v, q, norm=max, weight=w) for q in nbrs) for v in nbrs
            )
        assert math.isclose(s["constraint"], want_c[n], rel_tol=1e-9, abs_tol=1e-12), (n, s, want_c[n])
        assert math.isclose(s["effective_size"], want_e[n], rel_tol=1e-9, abs_tol=1e-12), (n, s, want_e[n])
        degree = len(set(D.predecessors(n)) | set(D.successors(n)))
        assert math.isclose(s["efficiency"], s["effective_size"] / degree, rel_tol=1e-12)

# NQL gives the same numbers, and null for a node without contacts.
got = g.structural_holes()
rows = list(g.execute_nql("find n.i as i, n.id as id, constraint(n) as c, effective_size(n) as e from (n:Persona)"))
assert len(rows) == N + 3
for r in rows:
    s = got.get(r["id"])
    if s is None:
        assert r.get("c") is None and r.get("e") is None, r
    else:
        assert math.isclose(r["c"], s["constraint"], rel_tol=1e-12) and math.isclose(r["e"], s["effective_size"], rel_tol=1e-12), r

brokers = sorted(got, key=lambda n: got[n]["constraint"])[:3]
print(f"structural holes: {len(got)} nodes with contacts, brokers {[round(got[b]['constraint'], 3) for b in brokers]}; NetworkX agrees")
