# Quickstart: Apache Arrow en NopalDB

## ⚡ 5 Minutos para Empezar

Este tutorial te enseña a usar Arrow en NopalDB en menos de 5 minutos.

## 📋 Prerequisitos
```toml
# Cargo.toml
[dependencies]
nopaldb = { version = "0.11", features = ["analytics"] }
tokio = { version = "1", features = ["full"] }
arrow = "59"   # solo si lees columnas (traits AsArray / Array)
```

¿Usas Python? La wheel de PyPI ya trae Arrow; ve directo a
[Desde Python](#desde-python).

## 🚀 Ejemplo Básico

### Paso 1: Crear Grafo con Datos
```rust
use nopaldb::{Graph, Node, PropertyValue};

#[tokio::main]
async fn main() -> nopaldb::Result<()> {
    // Crear grafo
    let graph = Graph::in_memory().await?;
    
    // Agregar nodos
    let mut tx = graph.begin_transaction().await?;
    
    for i in 0..100 {
        let node = Node::new("Person")
            .with_property("name", PropertyValue::String(format!("User{}", i)))
            .with_property("age", PropertyValue::Int(20 + (i % 50)))
            .with_property("active", PropertyValue::Bool(i % 2 == 0));
        
        tx.add_node(node).await?;
    }
    
    tx.commit().await?;
    
    println!("✅ Created 100 nodes");
    
    Ok(())
}
```

### Paso 2: Export a Arrow
```rust
// Export todo el grafo a formato columnar
let batch = graph.to_arrow().await?;

println!("📦 Arrow RecordBatch:");
println!("   Rows: {}", batch.num_rows());
println!("   Columns: {}", batch.num_columns());

// Output:
// 📦 Arrow RecordBatch:
//    Rows: 100
//    Columns: 3
```

### Paso 3: Inspeccionar Schema
```rust
let schema = batch.schema();

println!("\n📋 Schema:");
for field in schema.fields() {
    println!("   - {}: {:?}", field.name(), field.data_type());
}

// Output:
// 📋 Schema:
//    - id: Utf8
//    - label: Utf8
//    - property_count: Int64
```

### Paso 4: Acceder a Columnas
```rust
use arrow::array::AsArray;

// Acceder a columna específica (requiere `arrow` en tu Cargo.toml)
let labels = batch.column(1).as_string::<i32>();

println!("\n🏷️  Labels:");
for i in 0..5 {
    println!("   {}: {}", i, labels.value(i));
}

// Output:
// 🏷️  Labels:
//    0: Person
//    1: Person
//    2: Person
//    3: Person
//    4: Person
```

## 💾 Export a Parquet
```rust
// Guardar en archivo Parquet
graph.export_parquet("snapshot.parquet").await?;

println!("✅ Exported to Parquet: snapshot.parquet");

// Verificar tamaño
let metadata = std::fs::metadata("snapshot.parquet")?;
println!("   File size: {} bytes", metadata.len());

// Output:
// ✅ Exported to Parquet: snapshot.parquet
//    File size: 2048 bytes
```

**Qué lleva y qué no.** `export_parquet` escribe **metadatos**: una fila por
nodo con `id`, `label` y `property_count`. No incluye propiedades, aristas,
historia ni embeddings, así que no es un respaldo ni un intercambio completo
del grafo. Para mover el grafo entero (propiedades tipadas y aristas) está el
**paquete de grafo**, `export_package` / `import_package`
([ARROW_EXPORT.md](../python/ARROW_EXPORT.md#paquete-de-grafo-export_package--import_package));
para un respaldo, [BACKUP_AND_READ_ONLY.md](../BACKUP_AND_READ_ONLY.md).
Para analítica con las propiedades, usa `to_arrow_with_label(Some("Person"))`.

`import_parquet` lee ese formato y crea nodos sin propiedades
(`id` + `label`):

```rust
let otro = Graph::open("./otra_base").await?;
otro.import_parquet("snapshot.parquet").await?;   // Result<()>
```

Valida el archivo entero **antes de escribir** y escribe en una sola
transacción: entra todo o nada. Da error, sin escribir, en estos casos:

- una columna distinta de `id`, `label` o `property_count`, porque se
  perdería;
- `id` o `label` con nulos o que no sean texto;
- un `id` que no sea UUID o que se repita;
- un `id` que ya exista en el grafo, porque importarlo encima borraría sus
  propiedades.

Lee todos los lotes del archivo, no solo el primero, que es lo que hacía
hasta 0.8.4.

## ⏰ MVCC: Export Historia
```rust
// Crear nodo con versiones
let node_id = {
    let mut tx = graph.begin_transaction().await?;
    let node = Node::new("Counter")
        .with_property("value", PropertyValue::Int(0));
    let id = tx.add_node(node).await?;
    tx.commit().await?;
    id
};

// Update (crea v2)
tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
{
    let mut tx = graph.begin_transaction().await?;
    let mut node = graph.get_node(node_id).await?;
    node.properties.insert("value".into(), PropertyValue::Int(100));
    tx.add_node(node).await?;
    tx.commit().await?;
}

// Update (crea v3)
tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
{
    let mut tx = graph.begin_transaction().await?;
    let mut node = graph.get_node(node_id).await?;
    node.properties.insert("value".into(), PropertyValue::Int(200));
    tx.add_node(node).await?;
    tx.commit().await?;
}

// Export historial completo
let history_batch = graph.history_to_arrow().await?;

println!("\n📜 History RecordBatch:");
println!("   Versions: {}", history_batch.num_rows());
println!("   Columns: {}", history_batch.num_columns());

// Output (en un grafo que solo tiene este nodo; cada nodo
// escrito en una transacción aporta sus versiones):
// 📜 History RecordBatch:
//    Versions: 3
//    Columns: 7
```

## 🐍 Interoperabilidad con Python

### Rust: Export a Parquet
```rust
// En Rust
graph.export_parquet("my_graph.parquet").await?;
```

### Python: Import y Análisis
```python
import pyarrow.parquet as pq
import pandas as pd

# Leer Parquet (descomprime a memoria de Arrow)
table = pq.read_table('my_graph.parquet')
df = table.to_pandas()

# Análisis
print(df.head())
print(df.describe())

# Filtrar
active_users = df[df['label'] == 'Person']
print(f"Total persons: {len(active_users)}")
```

### Desde Python

Sin pasar por un archivo: el wrapper devuelve streams Arrow IPC (bytes) que
`pyarrow` lee directamente. Es una copia (Rust → bytes de Python), no
zero-copy, pero no hay conversión fila por fila:

```python
import pyarrow as pa
import nopaldb

graph = nopaldb.Graph.open("./mi_grafo")
nodes_ipc, edges_ipc = graph.to_arrow_complete("Person")   # con columnas de propiedades
nodes = pa.ipc.open_stream(nodes_ipc).read_all()
edges = pa.ipc.open_stream(edges_ipc).read_all()           # id, source, target, edge_type
df = nodes.to_pandas()
```

Detalle en [docs/python/ARROW_EXPORT.md](../python/ARROW_EXPORT.md).

## 📊 Ejemplo Completo
```rust
use nopaldb::{Graph, Node, PropertyValue};

#[tokio::main]
async fn main() -> nopaldb::Result<()> {
    // 1. Crear grafo
    let graph = Graph::in_memory().await?;
    
    // 2. Insertar datos
    let mut tx = graph.begin_transaction().await?;
    for i in 0..1000 {
        let node = Node::new("User")
            .with_property("id", PropertyValue::Int(i))
            .with_property("score", PropertyValue::Int(i * 10));
        tx.add_node(node).await?;
    }
    tx.commit().await?;
    println!("✅ Inserted 1000 nodes");
    
    // 3. Export a Arrow
    let batch = graph.to_arrow().await?;
    println!("📦 Exported to Arrow: {} rows", batch.num_rows());
    
    // 4. Export a Parquet
    graph.export_parquet("users.parquet").await?;
    println!("💾 Saved to Parquet: users.parquet");
    
    // 5. Verificar
    let metadata = std::fs::metadata("users.parquet")?;
    println!("   Size: {} bytes", metadata.len());
    
    Ok(())
}
```

### Output Esperado
```
✅ Inserted 1000 nodes
📦 Exported to Arrow: 1000 rows
💾 Saved to Parquet: users.parquet
   Size: <depende de los datos> bytes
```

## 🎯 Casos de Uso Rápidos

### Analytics: Contar por Label
```rust
use arrow::array::{Array, AsArray};

let batch = graph.to_arrow().await?;
let labels = batch.column(1).as_string::<i32>();

let mut counts = std::collections::HashMap::new();
for i in 0..labels.len() {
    let label = labels.value(i);
    *counts.entry(label).or_insert(0) += 1;
}

println!("📊 Label counts:");
for (label, count) in counts {
    println!("   {}: {}", label, count);
}
```

### Time-Travel: Ver Cambios
```rust
use arrow::array::{Array, AsArray};

// `timestamp` es el reloj lógico del grafo (monótono, avanza con cada
// transacción), no segundos.
let history = graph.history_to_arrow().await?;
let versions = history.column(2).as_primitive::<arrow::datatypes::UInt64Type>();
let timestamps = history.column(3).as_primitive::<arrow::datatypes::UInt64Type>();

println!("⏰ Version timeline:");
for i in 0..versions.len() {
    println!(
        "   v{} at commit {}",
        versions.value(i),
        timestamps.value(i)
    );
}
```

### Snapshot: Guardar Estado
```rust
use std::time::{SystemTime, UNIX_EPOCH};

let timestamp = SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .unwrap()
    .as_secs();

let filename = format!("snapshot_{}.parquet", timestamp);
graph.export_parquet(&filename).await?;

println!("📸 Snapshot saved: {}", filename);
```

## 🚨 Errores Comunes

### Error 1: Feature no habilitada
```toml
# ❌ INCORRECTO
[dependencies]
nopaldb = "0.11"

# ✅ CORRECTO
[dependencies]
nopaldb = { version = "0.11", features = ["analytics"] }
```

### Error 2: Grafo vacío
```rust
let graph = Graph::in_memory().await?;

// ❌ Error: Cannot convert empty node list
let batch = graph.to_arrow().await?;

// ✅ Primero agregar nodos
let mut tx = graph.begin_transaction().await?;
tx.add_node(Node::new("Test")).await?;
tx.commit().await?;

let batch = graph.to_arrow().await?; // OK
```

### Error 3: Historial sin versiones
```rust
// ❌ Error: No versioned nodes found
let history = graph.history_to_arrow().await?;

// ✅ Primero crear versiones con transactions
let mut tx = graph.begin_transaction().await?;
// ... add/update nodes ...
tx.commit().await?;
```

## 🔧 Compilación
```bash
# Compilar con Arrow
cargo build --release --features analytics

# Tests
cargo test --features analytics
```

## 📚 Siguiente Paso

- [Technical Details](03-TECHNICAL.md) - Detalles profundos
- [Examples](04-EXAMPLES.md) - Casos de uso avanzados
- [ML Integration](05-ML-INTEGRATION.md) - PyTorch y TensorFlow

## 💡 Tips

1. **Use Parquet para persistencia**: Más eficiente que JSON
2. **Export por lotes**: Para grafos grandes (>1M nodos)
3. **Combine con MVCC**: Time-travel analytics poderoso
4. **Desde Python, usa `pyarrow`**: `to_arrow_complete()` + `pa.ipc.open_stream` evita convertir fila por fila (no es zero-copy)

---

**¿Listo para más?** 🚀

Continúa con los [detalles técnicos](03-TECHNICAL.md) para entender cómo funciona Arrow internamente.

---

**Creado con 🦀 Rust & ❤️ en 🇲🇽**