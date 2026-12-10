#!/usr/bin/env python3
"""Un salto con reporte de lo no recorrido: `run_step` (#498, 0.11.16).

`run_step(ids, edge_types)` recorre un salto desde `ids` y devuelve cada
arista con su origen y su destino, los destinos distintos (el `ids` del paso
siguiente) y, por origen, qué pasó: si se expandió, cuántas aristas pasaron,
cuántas llegaron a un destino aceptado y cuántos ids dejó sin examinar el
tope por nodo. A diferencia de `neighborhood(ids, depth=1)`, un destino que
también es origen cuenta. Datos ficticios. Se ejecuta en CI (job
python-stubs) tras `maturin develop`.
"""

import os
import tempfile

import nopaldb

with tempfile.TemporaryDirectory() as tmp:
    g = nopaldb.Graph.open(os.path.join(tmp, "biblioteca"))
    with g.bulk_loader(100) as l:
        l1, l2, l3, l4 = (l.add_node("Libro", {"titulo": t}) for t in ("L1", "L2", "L3", "L4"))
        autora = l.add_node("Autor", {"nombre": "A1"})
        l.add_edge(l1, l2, "CITA", {"fuente": "f1"})
        l.add_edge(l1, l3, "CITA", {"fuente": "f2"})
        l.add_edge(l2, l3, "CITA", {"fuente": "f1"})
        l.add_edge(l3, autora, "ESCRITO_POR")
        l.add_edge(l2, autora, "ESCRITO_POR")

    def pairs(step):
        return [(e["source"], e["target"]) for e in step["edges"]]

    # L2 es origen y destino: cuenta (neighborhood no lo listaría).
    step = g.run_step([l1, l2], ["CITA"])
    assert pairs(step) == [(l1, l2), (l1, l3), (l2, l3)], step
    assert [n["id"] for n in step["targets"]] == [l2, l3]

    # Encadenar: los destinos de un paso son los orígenes del siguiente.
    autores = g.run_step([n["id"] for n in step["targets"]], ["ESCRITO_POR"])
    assert [n["id"] for n in autores["targets"]] == [autora]

    # El reporte dice por qué un paso salió corto.
    fantasma = "00000000-0000-0000-0000-000000000001"
    step = g.run_step([l4, fantasma, l1], ["CITA"], target_labels=["Autor"])
    assert step["missing_sources"] == [fantasma]
    l4_out, l1_out = step["sources"]
    assert (l4_out["edges_passed"], l1_out["edges_passed"], l1_out["edges_kept"]) == (0, 2, 0)
    assert step["rejected_by_label"] == [l2, l3] and step["edges"] == []

    # Filtro de aristas (#493) y tope por nodo: ids_unread cuenta lo que el
    # tope dejó sin examinar.
    step = g.run_step([l1], ["CITA"], edge_where={"fuente": ["f1"]})
    assert pairs(step) == [(l1, l2)]
    step = g.run_step([l1], ["CITA"], max_edges_per_node=1)
    assert step["sources"][0]["ids_unread"] == 1

    # max_targets: los orígenes que no alcanzan a expandirse quedan marcados.
    step = g.run_step([l1, l2], ["CITA"], max_targets=1)
    assert step["truncated"] and [s["expanded"] for s in step["sources"]] == [True, False]

    # edge_types vacío es un error: enumerar tipos no es un salto.
    try:
        g.run_step([l1], [])
        raise AssertionError("expected an error")
    except RuntimeError:
        pass

    g.close()

print("run_step_sample: OK")
