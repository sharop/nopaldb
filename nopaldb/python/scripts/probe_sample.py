#!/usr/bin/env python3
"""Qué tipos de relación rodean a un conjunto de nodos: `probe` (#500, 0.11.16).

`probe(ids)` devuelve una fila por (tipo, dirección) con cuántas aristas hay,
desde cuántos de los nodos y hacia cuántos vecinos distintos. Sirve para
elegir los `edge_types` de `run_step` mirando lo que hay alrededor, sin
enumerar todo el esquema (`get_schema` da los tipos de todo el grafo). Por
defecto mira las dos direcciones. Datos ficticios. Se ejecuta en CI (job
python-stubs) tras `maturin develop`.
"""

import os
import tempfile

import nopaldb

with tempfile.TemporaryDirectory() as tmp:
    g = nopaldb.Graph.open(os.path.join(tmp, "biblioteca"))
    with g.bulk_loader(100) as l:
        l1, l2, l3 = (l.add_node("Libro", {"titulo": t}) for t in ("L1", "L2", "L3"))
        autora = l.add_node("Autor", {"nombre": "A1"})
        l.add_edge(l1, l2, "CITA", {"fuente": "f1"})
        l.add_edge(l1, l3, "CITA", {"fuente": "f2"})
        l.add_edge(l2, l3, "CITA", {"fuente": "f1"})
        l.add_edge(l2, autora, "ESCRITO_POR")
        l.add_edge(l3, autora, "ESCRITO_POR")

    def rows(p):
        return [(r["type"], r["direction"], r["edges"], r["sources"], r["neighbors"]) for r in p["relations"]]

    # Alrededor de L2: sale una cita y una autoría, entra una cita.
    p = g.probe([l2])
    assert rows(p) == [("CITA", "out", 1, 1, 1), ("CITA", "in", 1, 1, 1), ("ESCRITO_POR", "out", 1, 1, 1)], p
    assert not p["truncated"]

    # Etiquetas de los vecinos (lee cada vecino distinto; opcional).
    p = g.probe([l1, l2], direction="out", neighbor_labels=True)
    by_type = {r["type"]: r for r in p["relations"]}
    assert by_type["CITA"]["neighbor_labels"] == {"Libro": 2}
    assert by_type["ESCRITO_POR"]["neighbor_labels"] == {"Autor": 1}

    # Del resumen al salto: el tipo elegido se recorre con run_step.
    step = g.run_step([l1, l2], ["ESCRITO_POR"])
    assert [n["id"] for n in step["targets"]] == [autora]

    # Filtro de aristas (#493) y tope: con tope los conteos son cotas
    # inferiores y truncated lo dice.
    assert rows(g.probe([l1], edge_where={"fuente": ["f1"]})) == [("CITA", "out", 1, 1, 1)]
    p = g.probe([l1], max_edges_per_node=1)
    assert p["truncated"] and p["sources"][0]["ids_unread"] == 1

    # Un id inexistente se reporta aparte.
    fantasma = "00000000-0000-0000-0000-000000000001"
    assert g.probe([fantasma])["missing_sources"] == [fantasma]

    g.close()

print("probe_sample: OK")
