#!/usr/bin/env python3
"""JSON-LD y YAML-LD → NopalDB desde Python.

Guardia de `import_jsonld` e `import_yamlld` en la wheel: el mismo
contenido en Turtle, JSON-LD y YAML-LD (este como frontmatter de un
markdown) da los mismos conteos, el contexto lo compone quien llama y se
pasa en línea, re-importar no escribe nada, las claves sin IRI se nombran
en `warnings` y un contexto remoto es un error sin tocar la red. Dominio
ficticio (recetario). Se ejecuta en CI (job python-stubs) tras
`maturin develop`.
"""

import json
import os
import tempfile

import nopaldb

TTL = """
@prefix owl:  <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd:  <http://www.w3.org/2001/XMLSchema#> .
@prefix :     <http://cocina.example/> .

:Bebida   a owl:Class .
:Infusion a owl:Class ; rdfs:subClassOf :Bebida .
:cafe_de_olla a :Infusion ; :nombre "Café de olla" ; :temperatura "85"^^xsd:integer .
"""

# El contexto que quien llama compone (de los `_context` de una carpeta,
# por ejemplo). Puede ser dict, list o texto JSON.
CONTEXT = {
    "@vocab": "http://cocina.example/",
    "@base": "http://cocina.example/",
    "owl": "http://www.w3.org/2002/07/owl#",
    "rdfs": "http://www.w3.org/2000/01/rdf-schema#",
    "id": "@id",
    "type": "@type",
    "subClassOf": {"@id": "rdfs:subClassOf", "@type": "@id"},
}

JSON = """{
  "@graph": [
    {"id": "Bebida", "type": "owl:Class"},
    {"id": "Infusion", "type": "owl:Class", "subClassOf": "Bebida"},
    {"id": "cafe_de_olla", "type": "Infusion", "nombre": "Café de olla", "temperatura": 85}
  ]
}"""

# Frontmatter de un markdown: el YAML entre las líneas `---`.
NOTE = """---
"@graph":
  - {id: Bebida, type: "owl:Class"}
  - {id: Infusion, type: "owl:Class", subClassOf: Bebida}
  - id: cafe_de_olla
    type: Infusion
    nombre: Café de olla
    temperatura: 85
---
# Café de olla

Canela, piloncillo y café de grano.
"""


def frontmatter(markdown: str) -> str:
    _, yaml, _ = markdown.split("---\n", 2)
    return yaml


def counts(report: dict) -> tuple:
    return (report["classes_added"], report["subclass_edges_added"],
            report["instances_added"], report["edges_created"])


def main() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        t = nopaldb.Graph.open(os.path.join(tmp, "ttl.db"))
        expected = counts(t.import_turtle(TTL))
        assert expected == (2, 1, 1, 1), expected
        t.close()

        j = nopaldb.Graph.open(os.path.join(tmp, "json.db"))
        report = j.import_jsonld(JSON, context=CONTEXT)
        assert counts(report) == expected and report["warnings"] == [], report
        again = j.import_jsonld(JSON, context=CONTEXT)
        assert counts(again) == (0, 0, 0, 0), again
        j.close()

        y = nopaldb.Graph.open(os.path.join(tmp, "yaml.db"))
        report = y.import_yamlld(frontmatter(NOTE), context=json.dumps(CONTEXT))
        assert counts(report) == expected and report["warnings"] == [], report

        # Sin `@vocab`, JSON-LD descarta las claves sin IRI; el reporte las nombra.
        loose = y.import_yamlld('titulo: Diario\n"@id": http://cocina.example/diario\n')
        assert any("titulo" in w for w in loose["warnings"]), loose

        try:
            y.import_jsonld('{"@context": "https://ejemplo.invalid/ctx.jsonld", "@id": "x"}')
        except RuntimeError as e:
            assert "https://ejemplo.invalid/ctx.jsonld" in str(e), e
        else:
            raise AssertionError("un contexto remoto debió fallar")
        y.close()
    print("json-ld / yaml-ld OK")


if __name__ == "__main__":
    main()
