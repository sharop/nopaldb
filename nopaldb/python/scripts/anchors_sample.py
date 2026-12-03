#!/usr/bin/env python3
"""Anclas desde un texto: `resolve_anchors` (0.11.11).

Guardia de la wheel: resuelve las entidades que nombra un texto con un corte
sobre el BM25, reporta las candidatas descartadas con su razón, y las anclas
sirven tal cual como semillas de `neighborhood`. Una etiqueta sin índice
full-text es un error que la nombra; un texto vacío da listas vacías.
Gazetteer ficticio. Se ejecuta en CI (job python-stubs) tras `maturin develop`.
"""

import os
import tempfile

import nopaldb

PLACES = ["Almendra", "Río Almendra", "Almendra Alta", "Almendra Baja", "Puerto Almendra", "Coyal", "Laguna Coyal"]

with tempfile.TemporaryDirectory() as tmp:
    g = nopaldb.Graph.open(os.path.join(tmp, "anclas"))
    tx = g.begin_transaction()
    ids = {name: tx.add_node("Lugar", {"nombre": name}) for name in PLACES}
    tx.add_node("Rio", {"nombre": "Almendra"})
    tx.add_edge(ids["Puerto Almendra"], ids["Río Almendra"], "SOBRE")
    tx.commit()
    g.create_index("Lugar", "nombre", "fulltext")
    name_of = {v: k for k, v in ids.items()}

    r = g.resolve_anchors("el puerto sobre el río Almendra", "Lugar")
    got = {name_of[a["node_id"]] for a in r["anchors"]}
    assert got == {"Puerto Almendra", "Río Almendra"}, r
    assert r["cutoff"] == {"rule": "top", "n": 2}, r["cutoff"]
    assert len(r["discarded"]) == 3 and all(d["reason"] == "below_cutoff" for d in r["discarded"]), r
    scores = [a["text_score"] for a in r["anchors"] + r["discarded"]]
    assert scores == sorted(scores, reverse=True), scores

    # The cap comes after the cutoff.
    r = g.resolve_anchors("Almendra", "Lugar", n=4, max_anchors=1)
    assert len(r["anchors"]) == 1
    assert [d["reason"] for d in r["discarded"]][:3] == ["over_max_anchors"] * 3, r

    r = g.resolve_anchors("Laguna Coyal", "Lugar", cutoff="relative", ratio=0.9)
    assert [name_of[a["node_id"]] for a in r["anchors"]] == ["Laguna Coyal"], r

    # The anchors are the seeds of a walk.
    nb = g.neighborhood([a["node_id"] for a in g.resolve_anchors("puerto Almendra", "Lugar", n=1)["anchors"]])
    assert ids["Río Almendra"] in {n["id"] for n in nb["nodes"]}, nb

    assert g.resolve_anchors("   ", "Lugar")["anchors"] == []
    for bad in (dict(cutoff="gap"), dict(cutoff="otro"), dict(n=0)):
        try:
            g.resolve_anchors("Almendra", "Lugar", **bad)
        except Exception:
            pass
        else:
            raise AssertionError(f"{bad} should raise")
    try:
        g.resolve_anchors("Almendra", "Rio")
    except Exception as e:
        assert "Rio" in str(e), e
    else:
        raise AssertionError("a label without a full-text index should raise")

print("anchors_sample: ok")
