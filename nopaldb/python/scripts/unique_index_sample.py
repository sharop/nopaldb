#!/usr/bin/env python3
"""Índices únicos desde Python (M1-8).

Guardia de la wheel: `create_index(..., unique=True)` existe, `describe_index`
y `get_stats()` reportan `"unique"`, una escritura (NQL o transacción) que
repite el valor falla y no escribe nada, `upsert` sobre la clave actualiza en
vez de fallar, NQL `upsert` crea, actualiza o no escribe nada (también con
relaciones entre nodos que ya existen), y la marca
sobrevive a reabrir. `describe_index` da `entries` y `created_at`, y
`unique=True` sobre un índice existente lo pasa a único sin borrarlo (#496). Datos ficticios. Se ejecuta en CI (job python-stubs)
tras `maturin develop`.
"""

import os
import tempfile
from datetime import datetime

import nopaldb


def personas(g):
    return sorted(r["p.email"] for r in g.execute_nql("find p.email from (p:Persona)"))


def main() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        path = os.path.join(tmp, "unique.db")
        g = nopaldb.Graph.open(path)
        name = g.create_index("Persona", "email", unique=True)
        assert name == "Persona_email", name
        assert g.describe_index(name)["unique"] is True
        assert [ix["unique"] for ix in g.get_stats()["indexes"]] == [True]

        add = 'add (p:Persona {email: "s@ejemplo.org"})'
        g.execute_nql(add)
        try:
            g.execute_nql(add)
            raise AssertionError("a repeated email must be refused")
        except RuntimeError as e:
            assert "Unique index violation" in str(e), e

        # La transacción entera se rechaza.
        tx = g.begin_transaction()
        tx.add_node("Persona", {"email": "j@ejemplo.org"})
        tx.add_node("Persona", {"email": "s@ejemplo.org"})
        try:
            tx.commit()
            raise AssertionError("the commit must be refused")
        except RuntimeError as e:
            assert "Unique index violation" in str(e), e
        assert personas(g) == ["s@ejemplo.org"], personas(g)

        status, sid = g.upsert("Persona", "email", {"email": "s@ejemplo.org", "nombre": "Sergio"})
        assert status == "updated", status

        # NQL `upsert`: el literal solo al crear, `set` siempre, nada si no cambia.
        q = 'upsert (p:Persona {email: "k@ejemplo.org", visitas: 0}) set p.visitas = p.visitas + 1'
        w = g.execute_nql(q).write
        assert w is not None and w["nodes_created"] == 1 and w["matched_ids"] == [], w
        kid = w["created_ids"][0]
        w = g.execute_nql(q).write
        assert w is not None and w["nodes_updated"] == 1 and w["matched_ids"] == [kid], w
        node = g.get_node(kid)
        assert node is not None and node["properties"]["visitas"] == 2, node
        w = g.execute_nql('upsert (p:Persona {email: "s@ejemplo.org"})').write
        assert w is not None and w["nodes_unchanged"] == 1 and w["matched_ids"] == [sid], w

        # Con relación: conecta dos nodos que ya existen, sin copiarlos.
        q = 'upsert (a:Persona {email: "s@ejemplo.org"})-[:CONOCE]->(b:Persona {email: "k@ejemplo.org"})'
        w = g.execute_nql(q).write
        assert w is not None and (w["nodes_created"], w["nodes_unchanged"], w["edges_created"]) == (0, 2, 1), w
        assert w["matched_ids"] == [sid, kid], w
        w = g.execute_nql(q).write
        assert w is not None and w["edges_created"] == 0 and w["nodes_unchanged"] == 2, w

        for bad in [
            lambda: g.create_index("Nota", "cuerpo", "fulltext", unique=True),
            lambda: g.create_index("Nota", "cuerpo", "hash", analyzer={"language": "spanish"}, unique=True),
        ]:
            try:
                bad()
                raise AssertionError("must be refused")
            except ValueError:
                pass

        # Un índice común sigue siendo común; describe_index da entradas y fecha.
        g.create_index("Persona", "nombre")
        info = g.describe_index("Persona_nombre")
        assert info["unique"] is False and info["entries"] == 1, info
        created_at = info["created_at"]
        assert datetime.fromisoformat(created_at).tzinfo is not None, created_at

        # Pasar a único en sitio: mismo índice, mismas entradas, sin borrarlo.
        assert g.create_index("Persona", "nombre", unique=True) == "Persona_nombre"
        info = g.describe_index("Persona_nombre")
        assert info["unique"] is True and info["entries"] == 1, info
        assert info["created_at"] == created_at, info

        # Con duplicados falla y el índice queda como estaba.
        g.create_index("Persona", "ciudad")
        g.execute_nql('add (p:Persona {email: "c1@ejemplo.org", ciudad: "Oaxaca"})')
        g.execute_nql('add (p:Persona {email: "c2@ejemplo.org", ciudad: "Oaxaca"})')
        try:
            g.create_index("Persona", "ciudad", unique=True)
            raise AssertionError("duplicates must refuse the promotion")
        except RuntimeError as e:
            assert "Unique index violation" in str(e), e
        info = g.describe_index("Persona_ciudad")
        assert info["unique"] is False and info["entries"] == 2, info
        g.close()

        g = nopaldb.Graph.open(path)
        assert g.describe_index("Persona_email")["unique"] is True
        info = g.describe_index("Persona_nombre")
        assert info["unique"] is True and info["created_at"] == created_at, info
        g.drop_index("Persona_email")
        g.execute_nql(add)
        g.close()
    print("unique_index: ok")


if __name__ == "__main__":
    main()
