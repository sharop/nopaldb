#!/usr/bin/env python3
"""Filtro de aristas en `neighborhood` y `shortest_path` (#493, 0.11.16).

`within=[ids]` acota los nodos de un recorrido, no las aristas: una arista
entre dos nodos permitidos se devuelve igual. Cuando cada relación lleva el
dato de su origen (aquí, la fuente de la que se extrajo una cita), se pueden
recorrer solo algunas con `edge_where={"fuente": [...]}` o con
`edge_ids=[...]`. `shortest_path` acepta además `within`, con los extremos
incluidos. Un conjunto vacío no deja pasar nada. Datos ficticios. Se ejecuta
en CI (job python-stubs) tras `maturin develop`.
"""

import os
import tempfile

import nopaldb

with tempfile.TemporaryDirectory() as tmp:
    g = nopaldb.Graph.open(os.path.join(tmp, "biblioteca"))
    with g.bulk_loader(100) as l:
        a, b, c, d = (l.add_node("Autor", {"nombre": n}) for n in "ABCD")
        ab = l.add_edge(a, b, "CITA", {"fuente": "f1"})
        bc = l.add_edge(b, c, "CITA", {"fuente": "f2"})
        l.add_edge(a, d, "CITA", {"fuente": "f1"})
        l.add_edge(d, c, "CITA")  # sin fuente

    def node_ids(nb):
        return {n["id"] for n in nb["nodes"]}

    # within restringe nodos: la arista B-C sale igual.
    nb = g.neighborhood([a], depth=2, direction="both", within=[a, b, c])
    assert bc in {e["id"] for e in nb["edges"]}

    # Solo las citas de f1: C solo se alcanza por f2 o por una arista sin
    # fuente, así que no entra.
    nb = g.neighborhood([a], depth=3, edge_where={"fuente": ["f1"]})
    assert node_ids(nb) == {a, b, d}, nb
    assert all(e["properties"]["fuente"] == "f1" for e in nb["edges"])

    # Por ids, y combinado con la propiedad (AND).
    nb = g.neighborhood([a], depth=3, edge_ids=[ab, bc], edge_where={"fuente": ["f1"]})
    assert node_ids(nb) == {a, b}

    # Vacío = nada pasa (no "sin filtro").
    assert node_ids(g.neighborhood([a], depth=3, edge_ids=[])) == {a}
    assert node_ids(g.neighborhood([a], depth=3, edge_where={"fuente": []})) == {a}

    # Un escalar en edge_where es un error: debe ser una lista de valores.
    try:
        g.neighborhood([a], edge_where={"fuente": "f1"})  # type: ignore[dict-item]
        raise AssertionError("expected TypeError")
    except TypeError:
        pass

    # shortest_path: sin B en within, el camino pasa por D.
    p = g.shortest_path(a, c, within=[a, c, d])
    assert p is not None and [n["id"] for n in p["nodes"]] == [a, d, c], p
    # Un extremo fuera de within: no hay camino.
    assert g.shortest_path(a, c, within=[a, b]) is None
    # Con solo f1 no hay camino a C.
    assert g.shortest_path(a, c, edge_where={"fuente": ["f1"]}) is None
    p = g.shortest_path(a, b, edge_ids=[ab])
    assert p is not None and [e["id"] for e in p["edges"]] == [ab]

    g.close()

print("edge_filter_sample: OK")
