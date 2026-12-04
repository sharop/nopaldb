# Exportación a Arrow/Pandas 📊

Integración con PyArrow, Pandas y frameworks de ML. Cada método devuelve
`bytes` con un stream Arrow IPC: Python recibe una copia en formato columnar y
PyArrow la lee sin parsear fila por fila.

---

## 🧭 Qué devuelve cada método

| método | nodos | aristas | grafo vacío |
|---|---|---|---|
| `to_arrow()` | `id`, `label`, `property_count` (sin propiedades) | — | `RuntimeError` |
| `to_arrow(label)` | `id`, `label` + una columna por propiedad de ese label | — | batch vacío (`id`, `label`) |
| `edges_to_arrow()` | — | `id`, `source`, `target`, `edge_type` + propiedades | batch vacío (`id`, `source`, `target`, `edge_type`) |
| `to_arrow_complete()` | `id`, `label` + propiedades de todos los nodos | igual que `edges_to_arrow()` | dos batches vacíos |
| `to_arrow_complete(label)` | los nodos de ese label | solo las aristas con **los dos extremos** de ese label (subgrafo inducido) | dos batches vacíos |

`to_arrow_complete(label)` lee nodos y aristas como un único estado
consistente: los escritores esperan mientras lee, así que una arista nunca
aparece sin sus extremos. Una propiedad que se llama como una columna
estructural (`id`, `label`, …) sale como `property.<nombre>`.

Estos métodos son una **vista analítica**: cómoda para pandas, pero con
pérdida. No distinguen una propiedad que falta de `None`, pasan a texto los
tipos mezclados, las listas, los objetos y los bytes, no llevan el `kind` de los
nodos y su esquema depende de los datos. Para mover el grafo y leerlo de vuelta
igual está `to_arrow_exchange()`.

---

## Intercambio tipado: `graph-exchange`

`graph.to_arrow_exchange(label=None)` (en Rust,
`arrow_export::exchange::export`) devuelve el perfil `graph-exchange`, versión
1: cuatro tablas de esquema fijo, en un dict de streams Arrow IPC. Con `label`,
el subgrafo inducido, leído en un único estado consistente como
`to_arrow_complete(label)`.

| tabla | columnas | orden de filas |
|---|---|---|
| `nodes` | `id`, `label`, `kind` (Utf8) | por `id` |
| `edges` | `id`, `source`, `target`, `edge_type` (Utf8) | por `id` |
| `node_properties`, `edge_properties` | `owner_id`, `key`, `type` (Utf8); `bool` Boolean, `int` Int64, `float` Float64, `string` Utf8, `bytes` Binary, `nested` Utf8 | por (`owner_id`, `key`) |

- **Falta frente a `None`:** una propiedad que falta no tiene fila; `None` es
  una fila con `type = "null"` y todas las columnas de valor nulas.
- **Una columna por tipo:** cada fila llena solo la columna que nombra su
  `type` (`bool`, `int`, `float`, `string`, `bytes`); `list` y `object` llenan
  `nested`. Una clave con tipos distintos en cada nodo no pierde nada, y los
  `float` conservan NaN, ±inf y −0.
- **Listas y objetos:** `nested` es JSON **etiquetado**, en el que cada valor
  dice su tipo: `{"t":"int","v":3}`, `{"t":"float","v":"0.5"}` (el float como
  texto, para que NaN e infinitos vuelvan exactos), `{"t":"bytes","v":[1,2]}`,
  `{"t":"null"}`, `{"t":"list","v":[…]}`, `{"t":"object","v":[["clave",…],…]}`.
  Un objeto es una lista de pares: conserva el orden de las claves y las
  repetidas, que un objeto JSON plano reordenaría o juntaría.
- **`kind`:** `Individual`, `Class`, `ObjectProperty`, `DataProperty`,
  `Restriction` o `AnnotationProperty`.
- **Versión:** cada tabla lleva `nopaldb.profile = graph-exchange` y
  `nopaldb.profile_version = 1` en los metadatos del esquema. En Rust,
  `exchange::decode` devuelve los nodos y aristas, y rechaza otra versión, ids
  repetidos, aristas con un extremo que no está en `nodes` y filas cuyo `type`
  no corresponde a la columna llena.
  La carga por lotes de Rust (`Graph::add_edges_batch`) no comprueba que los
  extremos existan; si un grafo tiene una arista a un nodo inexistente, la
  exportación la incluye tal cual (no la descarta en silencio) y `decode` la
  rechaza nombrándola.
- **Orden:** las filas van por id; con ids UUID v7 es más o menos el orden de
  creación. Sirve para mapear id ↔ índice de fila.

```python
import json
import pyarrow as pa

t = {name: pa.ipc.open_stream(b).read_all() for name, b in graph.to_arrow_exchange().items()}
props = t["node_properties"].to_pandas()
edad = props[props.key == "edad"][["owner_id", "int"]]      # una columna tipada
anidados = props[props.nested.notna()].nested.map(json.loads)
```

No es un respaldo: no lleva historia MVCC, índices, embeddings ni restricciones
de esquema, y `decode` no escribe en el grafo.

---

## Paquete de grafo: `export_package` / `import_package`

Las cuatro tablas de `graph-exchange` en disco, para mover un grafo entre
bases o abrirlo con pandas, Polars o DuckDB tal cual:

```
aves.nopal/
  manifest.json
  nodes.parquet  edges.parquet  node_properties.parquet  edge_properties.parquet
```

`manifest.json` lleva `profile`, `profile_version`, `package_version` (1), la
versión de nopaldb que lo escribió, `label` (el alcance o `null`) y, por tabla,
`file`, `rows` y `sha256`.

```python
m = graph.export_package("aves.nopal")             # dict: el manifest
r = otro.import_package("aves.nopal")              # dict: lo que escribió
```

En Rust: `graph.export_package(path, label)` y
`graph.import_package(path, OnConflict::Error)` (`arrow_export::package`);
`package::read_package(path)` valida y decodifica sin tocar ningún grafo.

**Export.** Una lectura consistente, escrita en un directorio temporal junto al
destino y renombrada al final: un export interrumpido nunca deja un paquete a
medias con el nombre final. Si la ruta existe, es un error; nunca se
sobrescribe.

**Import, todo o nada.** Antes de escribir nada comprueba el manifest
(perfil y versiones), el hash y el número de filas de cada archivo, todo lo
que comprueba `decode` (ids repetidos, aristas con un extremo fuera del
paquete, tipos) y los conflictos con el grafo. Luego escribe nodos (con su id
y `kind`) y aristas en **una transacción**, por el camino normal: WAL,
historia, índices e índices únicos. Si algo falla, una violación de índice
único incluida, no se escribe nada. La transacción tiene en memoria todo lo
importado.

| `on_conflict` | un id que ya existe | para qué |
|---|---|---|
| `"error"` (por defecto) | error que lista los ids; no escribe nada | importar a un grafo vacío |
| `"skip_identical"` | se salta si es idéntico (etiqueta, `kind`, extremos, tipo y propiedades); si difiere, error | reintentar sin duplicar |
| `"new_ids"` | todo entra con ids nuevos; `node_ids` da la correspondencia | copiar un subgrafo dentro del mismo grafo |

No hay modo que reemplace un nodo existente. El reporte trae `nodes` y `edges`
escritos, `skipped_nodes`, `skipped_edges` y `node_ids`.

No es un respaldo: no lleva historia MVCC, definiciones de índices, embeddings
ni restricciones de esquema; para un respaldo, ver
[BACKUP_AND_READ_ONLY.md](../BACKUP_AND_READ_ONLY.md). `export_parquet` /
`import_parquet` siguen igual: un solo archivo con metadatos de nodos (`id`,
`label`, `property_count`), sin propiedades ni aristas.

---

## 🎯 Export Básico

### Grafo Completo

```python
import pyarrow as pa
import pandas as pd

# Exportar
nodes_bytes, edges_bytes = graph.to_arrow_complete()

# A Pandas (read_all lee todos los batches del stream)
nodes_df = pa.ipc.open_stream(nodes_bytes).read_all().to_pandas()
edges_df = pa.ipc.open_stream(edges_bytes).read_all().to_pandas()

print(f"Nodos: {len(nodes_df)}")
print(f"Edges: {len(edges_df)}")
```

Un helper para el resto de la página:

```python
def export_to_pandas(graph, label=None):
    """(nodes_df, edges_df) del grafo, o del subgrafo inducido por `label`."""
    nodes_bytes, edges_bytes = graph.to_arrow_complete(label)
    return (
        pa.ipc.open_stream(nodes_bytes).read_all().to_pandas(),
        pa.ipc.open_stream(edges_bytes).read_all().to_pandas(),
    )
```

### Solo Nodos

```python
# Sin label: solo id, label y property_count. Con label: sus propiedades.
people_df = pa.ipc.open_stream(graph.to_arrow("Person")).read_all().to_pandas()
```

### Solo Edges

```python
edges_bytes = graph.edges_to_arrow()
edges_df = pa.ipc.open_stream(edges_bytes).read_all().to_pandas()
```

### Filtrado por Label

```python
nodes_bytes, edges_bytes = graph.to_arrow_complete(label="Person")
```

---

## 🤖 Integración con PyTorch Geometric

### Crear Graph Dataset

```python
import torch
from torch_geometric.data import Data

# Export (subgrafo de un label, para que todas las filas tengan las mismas columnas)
nodes_df, edges_df = export_to_pandas(graph, label="Person")

# Los ids son UUID en texto: PyG quiere índices enteros 0..N-1
index = {node_id: i for i, node_id in enumerate(nodes_df["id"])}
src = edges_df["source"].map(index).tolist()
dst = edges_df["target"].map(index).tolist()

# Tensores: características numéricas reales del nodo
x = torch.tensor(nodes_df[["age"]].fillna(0).values, dtype=torch.float)
edge_index = torch.tensor([src, dst], dtype=torch.long)

# PyG Data
data = Data(x=x, edge_index=edge_index)
```

---

## 📊 Análisis con Pandas

### Estadísticas Básicas

```python
nodes_df, edges_df = export_to_pandas(graph)

print(nodes_df['label'].value_counts())
print(edges_df['edge_type'].value_counts())
```

### Joins y Agregaciones

```python
# Join nodos con edges
df = edges_df.merge(
    nodes_df[['id', 'name']],
    left_on='source',
    right_on='id'
)

# Análisis
connections = df.groupby('name').size()
print(connections.sort_values(ascending=False).head(10))
```

---

## 🚀 Performance

- **Una copia, sin parseo por fila**: el stream IPC llega como `bytes` y PyArrow lo mapea a columnas
- **Columnar**: Eficiente para ML
- **Parallel**: Compatible con Dask/Ray

---

Ver: [API_REFERENCE.md](API_REFERENCE.md) | [EXAMPLES.md](EXAMPLES.md) | [NETWORKX.md](NETWORKX.md)
