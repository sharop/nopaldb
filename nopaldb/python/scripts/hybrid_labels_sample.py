#!/usr/bin/env python3
"""Búsqueda híbrida sobre varios labels con un solo ranking (#413).

Guardia de la wheel: `search_hybrid(labels=[...])` busca cada label con su
propio índice full-text y devuelve una sola lista, con el mejor resultado de
texto de cada label arriba aunque los labels tengan tamaños muy distintos.
Sin `labels` ni `text_index`, varios índices full-text son un error que los
nombra (hasta 0.11.9 se tomaba el primero y los demás labels no se
buscaban). Corpus sintético. Se ejecuta en CI (job python-stubs) tras
`maturin develop`.
"""

import os
import tempfile

import nopaldb

with tempfile.TemporaryDirectory() as tmp:
    g = nopaldb.Graph.open(os.path.join(tmp, "labels"))
    labels = {}
    # Muchos artículos con "nopal", una nota y una persona: con BM25 mezclado
    # entre índices los artículos se llevarían todo el top.
    requests = [
        {"label": "Articulo", "key": "key", "props": {"key": f"a{i}", "cuerpo": f"nopal huerta {i}"}}
        for i in range(40)
    ]
    requests.append({"label": "Nota", "key": "key", "props": {"key": "n0", "cuerpo": "nopal en la milpa"}})
    requests.append({"label": "Nota", "key": "key", "props": {"key": "n1", "cuerpo": "arroyo seco"}})
    requests.append({"label": "Persona", "key": "key", "props": {"key": "p0", "cuerpo": "vende nopal"}})
    for req, (_, node_id) in zip(requests, g.upsert_many(requests)):
        labels[node_id] = req["label"]
    for label in ("Articulo", "Nota", "Persona"):
        g.create_index(label, "cuerpo", "fulltext")

    hits = g.search_hybrid(text="nopal", k=3, labels=["Articulo", "Nota", "Persona"])
    assert sorted(labels[h["node_id"]] for h in hits) == ["Articulo", "Nota", "Persona"], hits
    assert all(h["text_rank"] == 0 for h in hits), hits

    try:
        g.search_hybrid(text="nopal")
        raise AssertionError("varios índices sin label deberían ser un error")
    except Exception as e:
        assert "several full-text indexes" in str(e), e

    try:
        g.search_hybrid(text="nopal", label="Nota", labels=["Persona"])
        raise AssertionError("`label` y `labels` juntos deberían ser un error")
    except ValueError as e:
        assert "not both" in str(e), e

    g.close()

print("hybrid_labels_sample: ok")
