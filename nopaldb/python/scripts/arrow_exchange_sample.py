"""Guard: Graph.to_arrow_exchange, the typed graph-exchange profile.

Four Arrow IPC streams that pyarrow reads with the advertised schema and
profile metadata. A missing property has no row and an explicit None is a
row of type "null"; scalars keep their Arrow type, bytes are Binary, and
lists and dicts are tagged JSON in `nested`. Every value is checked against
get_node; an empty graph gives the same four schemas with no rows.
"""
import json
import math

import pyarrow as pa

import nopaldb


def read(blob: bytes) -> pa.Table:
    return pa.ipc.open_stream(blob).read_all()


def untag(v):
    t = v["t"]
    if t == "null":
        return None
    if t == "float":
        return float(v["v"])
    if t == "bytes":
        return bytes(v["v"])
    if t == "list":
        return [untag(x) for x in v["v"]]
    if t == "object":
        return {k: untag(x) for k, x in v["v"]}
    return v["v"]


def same(a, b) -> bool:
    if isinstance(a, float) and isinstance(b, float) and math.isnan(a):
        return math.isnan(b)
    if isinstance(a, list):
        return isinstance(b, list) and len(a) == len(b) and all(same(x, y) for x, y in zip(a, b))
    if isinstance(a, dict):
        return isinstance(b, dict) and a.keys() == b.keys() and all(same(a[k], b[k]) for k in a)
    return type(a) is type(b) and a == b


g = nopaldb.Graph.in_memory()
props = {
    "nombre": "Ñandú",
    "edad": 7,
    "peso": float("nan"),
    "activo": True,
    "seudonimo": None,
    "foto": b"\x00\xff",
    "tags": [1, 2.5, "x", None],
    "ficha": {"z": 1, "a": {"b": float("inf")}},
}
tx = g.begin_transaction()
a = tx.add_node("Ave", props)
b = tx.add_node("Ave", {"nombre": "Kiwi"})
tx.add_node("Lugar", {})
e = tx.add_edge(a, b, "VE", {"desde": 2020})
tx.commit()

x = g.to_arrow_exchange()
assert sorted(x) == ["edge_properties", "edges", "node_properties", "nodes"], sorted(x)
tables = {name: read(blob) for name, blob in x.items()}
for name, t in tables.items():
    meta = t.schema.metadata
    assert meta[b"nopaldb.profile"] == b"graph-exchange", (name, meta)
    assert meta[b"nopaldb.profile_version"] == b"1", (name, meta)

nodes = tables["nodes"]
assert nodes.num_rows == 3
assert nodes.column("id").to_pylist() == sorted(nodes.column("id").to_pylist())
assert set(nodes.column("kind").to_pylist()) == {"Individual"}
assert tables["edges"].to_pylist() == [{"id": e, "source": a, "target": b, "edge_type": "VE"}]

np = tables["node_properties"]
assert np.schema.field("bytes").type == pa.binary()
assert np.schema.field("int").type == pa.int64()
rows = [r for r in np.to_pylist() if r["owner_id"] == a]
assert [r["key"] for r in rows] == sorted(props), [r["key"] for r in rows]

stored = g.get_node(a)["properties"]
for r in rows:
    t = r["type"]
    if t == "null":
        value = None
    elif t in ("list", "object"):
        value = untag(json.loads(r["nested"]))
    else:
        value = r[t]
    assert same(value, stored[r["key"]]), (r["key"], value, stored[r["key"]])
    filled = [c for c in ("bool", "int", "float", "string", "bytes", "nested") if r[c] is not None]
    assert filled == ([] if t == "null" else ["nested" if t in ("list", "object") else t]), r

# "seudonimo" is an explicit None on a, and missing on b: one row, not two.
assert [(r["owner_id"], r["type"]) for r in np.to_pylist() if r["key"] == "seudonimo"] == [(a, "null")]
assert tables["edge_properties"].to_pylist()[0]["int"] == 2020

# Label scope: the induced subgraph.
scoped = {n: read(blob) for n, blob in g.to_arrow_exchange(label="Lugar").items()}
assert scoped["nodes"].num_rows == 1 and scoped["edges"].num_rows == 0

# Empty graph: same schemas, no rows.
empty = {n: read(blob) for n, blob in nopaldb.Graph.in_memory().to_arrow_exchange().items()}
for name in tables:
    assert empty[name].schema.equals(tables[name].schema, check_metadata=True), name
    assert empty[name].num_rows == 0, name

print("arrow_exchange: OK")
