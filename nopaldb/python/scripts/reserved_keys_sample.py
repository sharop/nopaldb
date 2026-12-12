#!/usr/bin/env python3
"""Aviso al escribir una propiedad con nombre de clave reservada (#495, 0.11.16).

En NQL, `n.id` y `n.label` son el id y la etiqueta del nodo, y `r.id`,
`r.type` y `r.edge_type` los de la arista. Una propiedad guardada con uno
de esos nombres es legal, pero se lee con `prop(n, 'id')`. Quien la escribe
recibe un `UserWarning`, uno por clave y por operación (un lote, una carga,
una transacción, una sentencia), antes de escribir: con `-W error` la
escritura no ocurre. Los imports RDF no lo emiten (sus claves se conocen
después de analizar): lo dejan en `report.warnings`. Datos ficticios. Se ejecuta en CI (job python-stubs)
tras `maturin develop`.
"""

import os
import tempfile
import warnings

import nopaldb


def caught(fn):
    """Mensajes de los UserWarning que emite `fn()`, y su resultado."""
    with warnings.catch_warnings(record=True) as w:
        warnings.simplefilter("always")
        out = fn()
    return [str(x.message) for x in w if issubclass(x.category, UserWarning)], out


with tempfile.TemporaryDirectory() as tmp:
    g = nopaldb.Graph.open(os.path.join(tmp, "catalogo"))

    # Una carga: un aviso por clave para toda la carga, no uno por nodo.
    def carga():
        with g.bulk_loader(100) as l:
            for i in range(20):
                l.add_node("Producto", {"id": f"sku-{i}", "nombre": f"P{i}"})

    msgs, _ = caught(carga)
    assert len(msgs) == 1 and "prop(n, 'id')" in msgs[0], msgs

    # Sin claves reservadas, ningún aviso.
    msgs, _ = caught(lambda: g.execute_nql("add (n:Producto {nombre: 'otro'})"))
    assert msgs == [], msgs

    # Una sentencia: un aviso por clave que nombra.
    msgs, _ = caught(lambda: g.execute_nql("add (n:Producto {id: 'sku-x', label: 'Oferta'})"))
    assert len(msgs) == 2, msgs

    # Un `update` que no toca la clave no avisa, aunque el nodo la tenga.
    msgs, _ = caught(lambda: g.execute_nql("update (n:Producto) set n.precio = 10 where n.nombre = 'P1'"))
    assert msgs == [], msgs

    # La clave de un upsert, una vez por lote.
    reqs = [{"label": "Producto", "key": "id", "props": {"id": f"nuevo-{i}"}} for i in range(5)]
    msgs, _ = caught(lambda: g.upsert_many(reqs))
    assert len(msgs) == 1, msgs

    # Con -W error el aviso es una excepción y la escritura no ocurre.
    before = len(g.execute_nql("find n.nombre from (n:Producto)"))
    with warnings.catch_warnings():
        warnings.simplefilter("error")
        try:
            g.execute_nql("add (n:Producto {id: 'sku-y', nombre: 'no'})")
            raise AssertionError("expected a UserWarning")
        except UserWarning:
            pass
    assert len(g.execute_nql("find n.nombre from (n:Producto)")) == before

    # La propiedad se lee con prop().
    r = g.execute_nql("find prop(n, 'id') from (n:Producto) where n.nombre = 'P3'")
    assert r[0]["prop(n, 'id')"] == "sku-3", list(r)

print("reserved_keys_sample OK")
