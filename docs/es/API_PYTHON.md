# Referencia de API Python

Esta referencia resume la API Python real expuesta por el wrapper PyO3. La
referencia en inglés vive en [API_REFERENCE.md](../python/API_REFERENCE.md), y
todas las firmas, una por línea, en el
[cheat sheet](../python/API_CHEATSHEET.md) (comprobado en CI contra el stub
`nopaldb.pyi`).

## Build

```bash
# Libreria Rust
cargo build -p nopaldb --release --features full

# Wrapper Python
make build-wheel

# Desarrollo local Python (desde la raíz del repo, con un virtualenv activo)
cd nopaldb
maturin develop --release   # las features (python-full) salen de pyproject.toml
```

`cargo build --features full` no genera el wrapper Python; para Python usa
`maturin`.

## Graph

Constructores:

```python
graph = nopaldb.Graph.open("data/mi_grafo.db")
graph = nopaldb.Graph.open_with_profile("data/mi_grafo.db", "default")
graph = nopaldb.Graph.open_with_options(
    "data/mi_grafo.db",
    engine="redb",
    profile="default",
)

graph = nopaldb.Graph.in_memory()
graph = nopaldb.Graph.in_memory_with_profile("default")
graph = nopaldb.Graph.in_memory_with_options(engine="redb", profile="default")
```

Consultas:

```python
res = graph.execute_nql("""
    find p.nombre, p.edad
    from (p:Persona)
    where p.edad >= 18
""")

for fila in res.query:
    print(fila["p.nombre"])
```

Transacciones:

```python
tx = graph.begin_transaction()
ana_id = tx.add_node("Persona", {"nombre": "Ana"})
beto_id = tx.add_node("Persona", {"nombre": "Beto"})
tx.add_edge(ana_id, beto_id, "CONOCE", {"desde": 2024})
tx.commit()
```

La transaccion Python expone `add_node`, `add_edge`, `commit` y `rollback`.
`add_node(label, propiedades)` exige las propiedades (`{}` si no hay). Los
valores pueden ser `str`, `int`, `float`, `bool`, `bytes`, `None` (se guarda
como null) y `list` / `tuple` / `dict` anidados.

El nivel de aislamiento se elige al abrirla: `graph.begin_transaction()` es
Read Committed; también acepta `"read_uncommitted"`, `"read_committed"`,
`"repeatable_read"` y `"serializable"` (otro texto es `ValueError`). Ver
[CONFIGURACION.md](CONFIGURACION.md).

Para borrar datos desde Python usa NQL `delete`
(`graph.execute_nql('delete (p:Persona) where p.nombre = "Beto"')`, que también
borra las aristas del nodo) o `graph.delete("Persona", "nombre", "Beto")`, que
borra el nodo cuya propiedad coincide y devuelve su id (`None` si no hay).

## Arrow

```python
nodes_bytes = graph.to_arrow(label="Persona")    # id, label + propiedades de Persona
edges_bytes = graph.edges_to_arrow()
nodes_bytes, edges_bytes = graph.to_arrow_complete()
```

Son streams Arrow IPC (`pyarrow.ipc.open_stream(b).read_all()`). `to_arrow()`
sin label solo trae `id`, `label` y `property_count`. Columnas y casos vacíos:
[ARROW_EXPORT.md](../python/ARROW_EXPORT.md).

Para leer el grafo de vuelta sin pérdida, `graph.to_arrow_exchange(label=None)`
devuelve el perfil tipado y versionado `graph-exchange`: un dict con cuatro
streams (`nodes`, `edges`, `node_properties`, `edge_properties`). Distingue una
propiedad que falta de `None`, conserva el tipo de cada valor y el `kind` de los
nodos, y su esquema no depende de los datos. Formato:
[ARROW_EXPORT.md](../python/ARROW_EXPORT.md#intercambio-tipado-graph-exchange).

Para mover el grafo entre bases o a disco, `graph.export_package(ruta)` escribe
un **paquete de grafo**: un directorio con esas cuatro tablas en Parquet y un
`manifest.json` con versiones, conteos y SHA-256 de cada archivo. Lo importa
`otro.import_package(ruta, on_conflict="error")`, todo o nada; `on_conflict` es
`"error"`, `"skip_identical"` (reintento sin efecto) o `"new_ids"` (copia con ids
nuevos). Detalle: [ARROW_EXPORT.md](../python/ARROW_EXPORT.md#paquete-de-grafo-export_package--import_package).

## Schema

```python
labels = graph.get_labels()
edge_types = graph.get_edge_types()
schema = graph.get_schema()

props = graph.get_label_properties("Persona")
count = graph.get_label_count("Persona")

edge_props = graph.get_edge_type_properties("CONOCE")
edge_count = graph.get_edge_type_count("CONOCE")

graph.rebuild_schema()
```

## Indices

```python
index_name = graph.create_index("Persona", "email", "hash")
graph.create_index("Persona", "edad", "btree")
graph.create_index("Nota", "cuerpo", "fulltext", analyzer={"language": "spanish"})  # stemming + stopwords + acentos
graph.describe_index("Nota_cuerpo")   # {'name', 'label', 'property', 'type', 'unique',
                                      #  'entries', 'created_at', 'analyzer': {...}}

# Índice único (hash o btree): rechaza dos Persona con la misma curp
graph.create_index("Persona", "curp", unique=True)

# Sobre un índice que ya existe lo pasa a único sin borrarlo: mismas
# entradas, y si hay valores repetidos falla y lo deja como estaba.
graph.create_index("Persona", "email", unique=True)

for name, label, prop, index_type in graph.list_indexes():
    print(name, label, prop, index_type)

graph.drop_index(index_name)
```

## Anclas desde un texto

`resolve_anchors` (0.11.11) busca en el índice full-text de una etiqueta las
entidades que nombra un texto. Un corte sobre el BM25 decide cuántas
candidatas pasan a ser anclas, y las demás vuelven en `discarded` con su
razón (`"below_cutoff"` o `"over_max_anchors"`). Las anclas sirven como
semillas de `neighborhood`.

```python
graph.create_index("Lugar", "nombre", "fulltext")
r = graph.resolve_anchors("el puerto sobre el río Almendra", "Lugar")          # las 2 primeras (default)
r = graph.resolve_anchors("Laguna Coyal", "Lugar", cutoff="relative", ratio=0.8)  # BM25 ≥ 0.8 × el primero
r = graph.resolve_anchors("Laguna Coyal", "Lugar", cutoff="gap", ratio=0.8)       # corta en la primera caída
vecindad = graph.neighborhood([a["node_id"] for a in r["anchors"]], depth=2, direction="both")
```

El corte usa el BM25 crudo y no el score fusionado de `search_hybrid`, que
sale de los rangos y es casi plano. `n=2` se ajustó con preguntas que nombran
una o dos entidades; `"relative"` y `"gap"` dan menos anclas y más limpias,
no mejores. Detalle en [Hybrid search](../HYBRID_SEARCH.md#anchors-from-a-text).

## Un salto con reporte

`run_step` (0.11.16) recorre un salto desde `ids` por los tipos de relación
dados y dice qué no recorrió. Cada arista viene como `{"source", "target",
"edge"}`; los destinos distintos son los `ids` del paso siguiente, y
`sources` dice por origen si se expandió, cuántas aristas pasaron, cuántas
llegaron a un destino aceptado y cuántos ids dejó sin examinar
`max_edges_per_node`. A diferencia de `neighborhood(ids, depth=1)`, un
destino que también es origen cuenta.

```python
paso = graph.run_step([l1, l2], ["CITA"])                         # L1 -CITA-> L2: L2 es destino
autores = graph.run_step([n["id"] for n in paso["targets"]], ["ESCRITO_POR"])
paso = graph.run_step(ids, ["CITA"], target_labels=["Libro"], within=universo,
                      edge_where={"fuente": ["f1"]}, max_targets=200, max_edges_per_node=64)
paso["missing_sources"], paso["rejected_by_label"], paso["rejected_by_within"], paso["truncated"]
```

`edge_types` no puede ir vacío. Con un filtro de tipo o de propiedad,
`ids_unread` no dice cuántas de esas aristas habrían pasado: saberlo
obligaría a leerlas, que es lo que el tope evita.

## Una consulta NQL dentro de un subconjunto

Desde 0.11.16, `execute_nql` recibe los mismos `within`, `edge_ids` y
`edge_where` que `neighborhood`. La consulta responde como si el grafo solo
tuviera esos nodos y esas aristas (una arista necesita sus dos extremos en
`within`), así que «sin acta» quiere decir «sin acta dentro de mi subconjunto»:

```python
sin_acta = graph.execute_nql(
    "find c.nombre from (c:Coleccion) "
    "where not exists((c)-[:CONTIENE]->(:Documento {tipo: 'Acta'}))",
    within=mis_ids, edge_where={"fuente": ["f1"]},
)
```

Una colección fuera de `within` no aparece. Desde 0.11.17 los algoritmos
(`degree`, `pagerank`, `community`…) corren sobre el universo y las búsquedas
(`hybrid`, `similar_to`) ordenan dentro de él. Las escrituras, la ontología,
`in_community` y `knn_nodes` con universo dan `RuntimeError` con su nombre.
Detalle en
[SEMANTICA_NQL.md § Universo de la sentencia](SEMANTICA_NQL.md#universo-de-la-sentencia).

## Qué relaciones rodean a un conjunto

`probe` (0.11.16) dice qué tipos de relación tocan a un conjunto de nodos:
una fila por tipo y dirección (`"out"` o `"in"`; por defecto las dos) con
cuántas aristas hay, desde cuántos de los nodos y hacia cuántos vecinos
distintos. `get_schema()` da los tipos de todo el grafo; `probe`, los que
vale la pena pedirle a `run_step`.

```python
alrededor = graph.probe([l1, l2], neighbor_labels=True)   # neighbor_labels lee cada vecino
# [{"type": "CITA", "direction": "out", "edges": 3, "sources": 2, "neighbors": 2,
#   "neighbor_labels": {"Libro": 2}}, ...]
paso = graph.run_step([l1, l2], ["ESCRITO_POR"])           # el tipo elegido
```

Para conocer el tipo de una arista hay que leerla: `probe` lee todas las
aristas de cada nodo. Con `max_edges_per_node` los conteos son cotas
inferiores y `truncated` lo dice.

## Stats y ciclo de vida

```python
stats = graph.get_stats()   # dict anidado: graph, storage, wal, recovery, indexes, hnsw, gc
stats["recovery"]["operations_replayed"], stats["wal"]["bytes"], stats["indexes"]
graph.set_progress_callback(lambda e: print(e["phase"], e["done"], e["total"]))
count = graph.node_count()   # exacto; recorre claves sin deserializar (también edge_count())
graph.close()
```

Carga masiva con propiedades en nodos y aristas (mismos tipos que en una
transacción; `None` se guarda como null):

```python
with graph.bulk_loader(10_000) as loader:
    a = loader.add_node("Planta", {"nombre": "nopal", "usos": ["comida", "cerca"]})
    b = loader.add_node("Planta", {"nombre": "maguey"})
    loader.add_edge(a, b, "VECINA", {"desde": 2020})   # devuelve el id de la arista
```

Qué mirar en `get_stats()` para cada síntoma (open lento, ingesta lenta, WAL
que crece, full-text sin resultados): [OPERATIONS.md](../OPERATIONS.md).

Tambien se puede usar como context manager:

```python
with nopaldb.Graph.open("data/mi_grafo.db") as graph:
    print(graph.node_count())
```

## APIs bajo `python-full`

Embeddings:

```python
graph.add_node_embedding(node_id, [0.1, 0.2, 0.3], "modelo")
vector = graph.get_node_embedding(node_id, "modelo")
matches = graph.knn_nodes([0.1, 0.2, 0.3], 10, "modelo")
```

OWL:

```python
stats = graph.import_turtle(open("ontology.ttl").read())   # recibe el TEXTO Turtle, no la ruta
stats = graph.import_jsonld(texto_json, context=contexto)    # JSON-LD; contexto ya compuesto (dict, list o texto JSON)
stats = graph.import_yamlld(frontmatter, context=contexto)   # YAML-LD; un contexto remoto es error, nada se descarga
stats = graph.import_turtle(editado, replace=[iri])         # el documento reemplaza al sujeto: lo que ya no dice se quita
ttl, report = graph.export_turtle()        # texto Turtle + reporte; report["skipped"] == [] ⇒ export fiel
report = graph.export_owl_file("salida.ttl")   # mismo reporte, escribe el archivo
prefixes = graph.rdf_prefixes()              # {prefijo: namespace} de los documentos importados
```

Reasoner:

```python
reasoner = nopaldb.ELReasoner()

disease_id = "550e8400-e29b-41d4-a716-446655440000"
infection_id = "550e8400-e29b-41d4-a716-446655440001"

reasoner.register_class(disease_id, "Disease")
reasoner.register_class(infection_id, "Infection")
reasoner.assert_subclass(infection_id, disease_id)
reasoner.classify_all()
print(reasoner.is_subclass_of(infection_id, disease_id))
```

Clases disjuntas y ⊥ (`owl:Nothing`, `ELReasoner.NOTHING`): una clase debajo
de dos clases disjuntas es insatisfacible.

```python
reasoner.assert_disjoint([receta_id, utensilio_id])   # owl:disjointWith / AllDisjointClasses
reasoner.assert_subclass(hibrido_id, receta_id)
reasoner.assert_subclass(hibrido_id, utensilio_id)
reasoner.unsatisfiable_classes()        # [hibrido_id]
reasoner.is_satisfiable(hibrido_id)     # False
reasoner.why_unsatisfiable(hibrido_id)  # {'cause': 'disjoint', 'rule': 'CR2', 'classes': [...]}

# Desde un grafo importado de Turtle (subClassOf + disjointWith):
reasoner = nopaldb.ELReasoner.from_graph(graph)
```

## Resultados

`NqlResult` expone `kind`, `query`, `write`, `explain`, `profile`, `message`,
`summary` y, desde 0.9.4, `data`: el contenido de un `export` (el texto
CSV/JSON, o la ruta escrita en Arrow/Parquet). Una consulta que no parsea o no
valida lanza `RuntimeError`.

`QueryResult` soporta `len(result)`, iteracion, acceso por indice y `columns`.

`ProfileResult` expone `plan`, `statement_type`, `execution_ms`,
`rows_returned`, `columns`, `path_query` y `path_metrics`.
