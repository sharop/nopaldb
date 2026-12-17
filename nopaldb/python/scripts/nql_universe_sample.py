#!/usr/bin/env python3
"""Universo de la sentencia en `execute_nql` (#494, 0.11.16).

`execute_nql(query, within=[ids], edge_ids=[ids], edge_where={...})` corre
una consulta como si el grafo solo tuviera esos nodos y esas aristas: una
arista necesita sus dos extremos en `within` y pasar el filtro. Así, en un
`not exists(...)`, «sin acta» quiere decir «sin acta dentro de mi
subconjunto», y una colección fuera del subconjunto no aparece. Desde
0.11.17 los algoritmos corren sobre el universo. Las escrituras, la ontología
e `in_community` con universo dan RuntimeError con su nombre. Datos
ficticios. Se ejecuta en CI (job python-stubs) tras
`maturin develop`.
"""

import os
import tempfile

import nopaldb

SIN_ACTA = (
    "find c.nombre from (c:Coleccion) "
    "where not exists((c)-[:CONTIENE]->(:Documento {tipo: 'Acta'}))"
)


def nombres(res: nopaldb.NqlResult) -> list[str]:
    return sorted(row["c.nombre"] for row in res)


with tempfile.TemporaryDirectory() as tmp:
    g = nopaldb.Graph.open(os.path.join(tmp, "archivo"))
    with g.bulk_loader(100) as l:
        norte = l.add_node("Coleccion", {"nombre": "norte"})
        sur = l.add_node("Coleccion", {"nombre": "sur"})
        acta = l.add_node("Documento", {"tipo": "Acta"})
        nota = l.add_node("Documento", {"tipo": "Nota"})
        l.add_edge(norte, acta, "CONTIENE", {"fuente": "f1"})
        l.add_edge(norte, nota, "CONTIENE", {"fuente": "f1"})
        l.add_edge(sur, nota, "CONTIENE", {"fuente": "f2"})

    # Sobre todo el grafo, solo "sur" no tiene acta.
    assert nombres(g.execute_nql(SIN_ACTA)) == ["sur"]

    # Dentro de un subconjunto sin el acta, "norte" tampoco la tiene; "sur",
    # fuera del subconjunto, no aparece.
    assert nombres(g.execute_nql(SIN_ACTA, within=[norte, nota])) == ["norte"]

    # Por la fuente de la relación: con solo f2, "norte" no contiene nada.
    assert nombres(g.execute_nql(SIN_ACTA, edge_where={"fuente": ["f2"]})) == ["norte", "sur"]

    # Los saltos también quedan dentro.
    filas = g.execute_nql(
        "find c.nombre, d.tipo from (c:Coleccion)-[:CONTIENE]->(d)", edge_ids=[]
    )
    assert len(filas) == 0

    # EXPLAIN dice el tamaño del universo, no sus valores.
    plan = g.execute_nql("explain " + SIN_ACTA, within=[norte, nota]).explain
    assert plan is not None and "Statement universe: 2 nodes" in plan, plan

    # Los algoritmos corren sobre el universo (0.11.17): sin la arista de f1
    # hacia el acta, "norte" tiene grado 1.
    grados = g.execute_nql(
        "find c.nombre, degree(c) as grado from (c:Coleccion)",
        within=[norte, sur, nota],
    )
    assert sorted((r["c.nombre"], r["grado"]) for r in grados) == [("norte", 1.0), ("sur", 1.0)]

    # Lo que todavía no respeta el universo es un error con nombre.
    for q, nombre in [
        ("find c.nombre from (c:Coleccion) where in_community(c, 'k')", "in_community"),
        ("add (c:Coleccion {nombre: 'este'})", "add"),
    ]:
        try:
            g.execute_nql(q, within=[norte])
            raise AssertionError(f"expected RuntimeError: {q}")
        except RuntimeError as e:
            assert nombre in str(e), e
    assert len(g.execute_nql("find c.nombre from (c:Coleccion)")) == 2

print("nql_universe_sample OK")
