"""Guard: Graph.export_package / Graph.import_package.

Exports a graph with every kind of value to a package directory, checks the
manifest and that pyarrow reads each Parquet table as it is, imports it into
an empty graph and compares every node, edge and property. Then the conflict
modes: a second "error" import fails and writes nothing, "skip_identical" is
a no-op, "new_ids" makes a copy; and an altered file is refused.
"""
import math
import os
import tempfile

import pyarrow.parquet as pq

import nopaldb


def same(a, b) -> bool:
    if isinstance(a, float) and isinstance(b, float) and math.isnan(a):
        return math.isnan(b)
    if isinstance(a, list):
        return isinstance(b, list) and len(a) == len(b) and all(same(x, y) for x, y in zip(a, b))
    if isinstance(a, dict):
        return isinstance(b, dict) and a.keys() == b.keys() and all(same(a[k], b[k]) for k in a)
    return type(a) is type(b) and a == b


def snapshot(g: "nopaldb.Graph") -> tuple[dict, dict]:
    nodes = {n["id"]: n for n in g.export_graph()["nodes"]}
    edges = {e["id"]: e for e in g.export_graph()["edges"]}
    return nodes, edges


src = nopaldb.Graph.in_memory()
tx = src.begin_transaction()
a = tx.add_node("Ave", {
    "nombre": "Ñandú",
    "edad": 7,
    "peso": float("nan"),
    "seudonimo": None,
    "foto": b"\x00\xff",
    "tags": [1, 2.5, "x", None],
    "ficha": {"z": 1, "a": {"b": float("inf")}},
})
b = tx.add_node("Ave", {"nombre": "Kiwi"})
tx.add_node("Lugar", {})
tx.add_edge(a, b, "VE", {"desde": 2020})
tx.add_edge(a, a, "MISMA", {})
tx.commit()

with tempfile.TemporaryDirectory() as tmp:
    path = os.path.join(tmp, "aves.nopal")
    m = src.export_package(path)
    assert m["profile"] == "graph-exchange" and m["package_version"] == 1, m
    assert {k: t["rows"] for k, t in m["tables"].items()} == {
        "nodes": 3, "edges": 2, "node_properties": 8, "edge_properties": 1,
    }, m["tables"]
    for t in m["tables"].values():
        assert pq.read_table(os.path.join(path, t["file"])).num_rows == t["rows"]
    try:
        src.export_package(path)
        raise AssertionError("an existing path must not be overwritten")
    except RuntimeError as e:
        assert "already exists" in str(e), e

    dst = nopaldb.Graph.in_memory()
    r = dst.import_package(path)
    assert (r["nodes"], r["edges"]) == (3, 2), r
    want_nodes, want_edges = snapshot(src)
    got_nodes, got_edges = snapshot(dst)
    assert got_nodes.keys() == want_nodes.keys()
    for i, n in want_nodes.items():
        assert got_nodes[i]["label"] == n["label"]
        assert same(got_nodes[i]["properties"], n["properties"]), (got_nodes[i], n)
    assert got_edges.keys() == want_edges.keys()
    for i, e in want_edges.items():
        g = got_edges[i]
        assert (g["source"], g["target"], g["type"]) == (e["source"], e["target"], e["type"])
        assert same(g["properties"], e["properties"])

    try:
        dst.import_package(path)
        raise AssertionError("a second import with on_conflict='error' must fail")
    except RuntimeError as e:
        assert "nothing was imported" in str(e), e
    r = dst.import_package(path, on_conflict="skip_identical")
    assert (r["nodes"], r["skipped_nodes"], r["skipped_edges"]) == (0, 3, 2), r
    r = dst.import_package(path, on_conflict="new_ids")
    assert r["nodes"] == 3 and len(r["node_ids"]) == 3 and dst.node_count() == 6, r
    try:
        dst.import_package(path, on_conflict="replace")  # type: ignore[arg-type]
        raise AssertionError("unknown mode must fail")
    except ValueError:
        pass

    with open(os.path.join(path, "edges.parquet"), "r+b") as f:
        f.truncate(os.path.getsize(f.name) // 2)
    empty = nopaldb.Graph.in_memory()
    try:
        empty.import_package(path)
        raise AssertionError("an altered package must be refused")
    except RuntimeError as e:
        assert "does not match its hash" in str(e), e
    assert empty.node_count() == 0

print("graph_package: OK")
