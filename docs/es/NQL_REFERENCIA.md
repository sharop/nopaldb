# Lenguaje de Consultas NQL - Referencia Rápida

**NQL (NopalDB Query Language)** es un lenguaje de consultas para grafos intuitivo y poderoso, diseñado tanto para desarrolladores como para **científicos de datos, analistas y sociólogos**. Su sintaxis inspirada en Cypher optimiza la búsqueda de patrones y conexiones complejas en tus datos.

> Qué **significa** una consulta (filas por camino, qué filas ordena una búsqueda, orden de evaluación, qué es exacto) está en [Semántica de NQL](SEMANTICA_NQL.md). Esta página es la sintaxis.

> ¿Vienes de Cypher? Con la feature `cypher`, `Graph::execute_cypher` lee `MATCH … WHERE … RETURN …` y lo traduce a NQL: [Cypher de solo lectura](CYPHER.md) tiene la tabla de qué corresponde a qué.

---

## Tabla de Contenidos

- [Conceptos Básicos](#conceptos-básicos)
- [Sintaxis General](#sintaxis-general)
- [Búsqueda de Patrones (FROM)](#búsqueda-de-patrones-from)
- [Selección de Datos (FIND)](#selección-de-datos-find)
- [Filtrado (WHERE)](#filtrado-where)
- [Predicados de Ontología](#predicados-de-ontología-instanceof--subclassof)
- [Operaciones de Escritura (ADD/UPDATE/DELETE)](#operaciones-de-escritura-addupdatedelete)
- [Índices (CREATE INDEX / DROP INDEX)](#índices-create-index--drop-index)
- [Búsqueda vectorial e híbrida en WHERE](#búsqueda-vectorial-e-híbrida-en-where)
- [Agregaciones y Funciones](#agregaciones-y-funciones)
- [Exportación de Datos (EXPORT)](#exportación-de-datos-export)
- [Viaje en el tiempo (AT TIMESTAMP)](#viaje-en-el-tiempo-at-timestamp)
- [Operadores](#operadores)
- [Ejemplos por Disciplina](#ejemplos-por-disciplina)

---

## Conceptos Básicos

- **Nodos**: Las entidades de tus datos (Personas, Ciudades, Transacciones). Se representan entre paréntesis `(n:Persona)`.
- **Relaciones**: Cómo se conectan los nodos. Se representan con flechas `->`.
- **Propiedades**: Detalles de nodos o relaciones, como `{nombre: "Ana", edad: 30}`.

---

## Sintaxis General

La estructura base de una consulta NQL es sencilla:

```nql
FIND <qué_quieres_ver>
FROM <patrón_de_conexiones>
WHERE <condiciones_filtro>
LIMIT <número_resultados>
```

**Ejemplo simple:**
```nql
find p.nombre, p.edad
from (p:Persona)
where p.edad > 25
limit 10
```

---

## Búsqueda de Patrones (FROM)

La cláusula `FROM` define el "dibujo" o patrón que buscas en el grafo.

### Patrones de Nodos
- `(p:Persona)`: Busca nodos con la etiqueta "Persona" y llámalos `p`.
- `(n)`: Busca cualquier nodo.
- `(p:Persona {ciudad: "CDMX"})`: **¡Nuevo!** Busca nodos Persona que tengan la propiedad `ciudad` igual a "CDMX".
- `id` y `label` (en una relación `id`, `type` y `edge_type`) no van en línea: `n.id` y `n.label` son el id y la etiqueta del nodo, no propiedades. Para una propiedad guardada con ese nombre, `where prop(n, 'label') = "x"` (0.11.16, [#495](https://github.com/sharop/nopaldb/issues/495)). En `add` y `upsert` sí se escriben como propiedades.

### Patrones de Relaciones
Las relaciones conectan nodos. La dirección de la flecha importa.

- `->`: Relación saliente (cualquier tipo).
- `<-`: Relación entrante (cualquier tipo).
- `<->`: Relación bidireccional (cualquier dirección).
- `-[:AMIGO]->`: Relación saliente de tipo específico "AMIGO".
- `<-[:COMPRA]-`: Relación entrante de tipo "COMPRA".
- `<-[:COLABORA]->`: Relación de tipo "COLABORA" en cualquier dirección.
  Con corchetes la flecha se escribe `<-[...]->`; `<->` solo no lleva corchetes.
- `-[:COLABORA]-` y `--`: también cualquier dirección, como en Cypher.
- Las puntas no pueden encontrarse: `->[]<-`, `->[]-` y `-[]<-` son error de parseo. (`-> [:T] ->` y `<- [:T] <-` sí valen.)
- Longitud variable: un cuantificador después de la relación, `-[:CONOCE]->{1,3}` (de uno a tres saltos), `{2}` (exactamente dos). También va en la flecha corta, `->{1,3}`, `<->{1,3}` (0.11.1; antes solo con corchetes: `<-[]->{1,3}`). El límite superior es obligatorio. El `*1..3` de Cypher no es NQL; el error de parseo sugiere la forma NQL.
- Nodos de clase (0.11.5, #411): un patrón con etiqueta `(n:Felino)` no admite nodos de clase (`NodeKind::Class`, p. ej. un `owl:Class` de RDF importado como `Felino`, que comparte la etiqueta con sus instancias). Se piden con `is_class(n)` en el `where`: `find n.iri from (n:Felino) where is_class(n)` da la clase, `where is_class(n) or …` ambos tipos. `subClassOf(n, …)` también los pide, y `path_*_subClassOf(…)` en todas las variables. Sin etiqueta, `(n)` admite todo, como antes. Lo mismo vale en los patrones de `delete`/`update` y en `get_label_count`; `Graph::get_nodes_by_label` (Rust) es la lectura cruda y los incluye.
- Unión de tipos de arista: `-[:COME|PERSIGUE]->` sigue una arista de cualquiera de los tipos, con y sin cuantificador (`-[:COME|PERSIGUE]->{1,3}`); `-[r:COME|PERSIGUE]->` liga la arista y `r.type` dice cuál fue (0.11.3). Solo en lecturas: `add` y `upsert` la rechazan, porque una arista nueva tiene un tipo.

### Ejemplos de Conexiones
```nql
// A conoce a B
from (a:Persona) -> [:CONOCE] -> (b:Persona)

// Cadena de influencia: A influye en B, B influye en C
from (a:Persona) -> [:INFLUYE] -> (b:Persona) -> [:INFLUYE] -> (c:Persona)

// Colaboración mutua
from (autor1:Investigador)<-[:COLABORA]->(autor2:Investigador)
```

### Variables en un patrón (0.9.4)

- **Una variable repetida es el mismo nodo.** `(a)-[:SIGUE]->(b)-[:SIGUE]->(a)`
  devuelve los ciclos de 2 (`a` sigue a `b` y `b` sigue de vuelta a `a`), y
  `(a)-[:SIGUE]->(a)` devuelve los self-loops. Una variable de arista repetida
  es la misma arista. Hasta 0.9.3 la segunda `a` se volvía a ligar a cualquier
  nodo, así que el primer patrón también devolvía caminos que no cierran.
- **Un extremo anónimo nunca toma un nombre del patrón.** En
  `find u.nombre from ()-[:SIGUE]->(u)`, `u` es el destino y `()` sigue
  anónimo. Hasta 0.9.3 el nodo anónimo podía ligarse a `u`, y la consulta
  devolvía los orígenes.
- **Varios patrones se unen por sus variables comunes** (0.10.5).
  `from (r:Receta)-[:LLEVA]->(i), (o:Receta)-[:LLEVA]->(i)` da los pares de
  recetas que comparten un ingrediente. Los patrones sin variable común dan
  el producto cruzado, como `MATCH (a), (b)` en openCypher y `FROM a, b` en
  SQL: `from (a:Receta), (b:Receta) where a.porciones < b.porciones` compara
  cada par. El producto de N y M filas tiene N·M filas; relaciona los
  patrones en el `where` para acotarlo. Hasta 0.10.4 un `from` cuyos
  patrones eran todos nodos solos leía solo el primero (#345). Las
  agregaciones sobre varios patrones, y sobre un patrón de varios saltos,
  agregan las filas de la unión (#362): `find r.region, count(*),
  sum(r.porciones * i.gramos) from (r:Receta), (i:Ingrediente) where
  r.region = i.region group by r.region`. `count(x)` cuenta los valores
  presentes; `sum`/`avg` toman los números; `limit` cuenta grupos. Los
  algoritmos dentro de una agregación (`avg(degree(r))`) siguen siendo aquí
  un error con nombre.
- **La unión filtra mientras combina** (#349). Cada patrón lee solo los
  nodos que cumplen sus condiciones de una variable, cada parte del `where`
  se aplica en cuanto sus variables están ligadas, y sin `order by` ni
  `distinct` la unión se detiene en `limit`. Las filas que cumplen el
  `where` cuentan para `Graph::max_join_rows()` (400 000 por defecto,
  100 000 con el perfil `Mobile`, `set_max_join_rows` para cambiarlo); al
  pasarlo la consulta es un error con nombre. Cuenta cada unión. Los
  patrones se unen en el orden del `from`, salvo que uno sin relación con
  los ya unidos (ni una variable común ni una parte del `where` sobre los
  dos) espera al primero posterior que sí la tenga:
  `from (a), (b), (c) where a.k = c.k and b.k = c.k` une `a`, `c`, `b` en
  vez del producto entero de `a` y `b`. Las filas siguen saliendo en el
  orden del `from`; cuando el orden cambia, la unión no puede cortarse en
  `limit`. Una parte que lee tres patrones a la vez (`a.x + b.y = c.z`) no
  relaciona a ninguno de dos en dos: escribe primero los patrones que sus
  propias condiciones dejan pequeños, para que cada unión quede pequeña.
  Cuando los dos lados de una unión comparten una variable
  (`(a)-[:T]->(m), (b)-[:T]->(m)`) o el `where` tiene una igualdad con un
  lado en cada uno (`a.k = b.k`, también `a.x + 1 = b.y`), la unión agrupa
  por ella y cuesta L + R en vez de L × R; las filas y su orden no cambian.
  `explain` muestra qué aplica cada patrón y cada unión (`Join: …`,
  `joins by hash on …`, `order 1, 3, 2` cuando reordena).

---

## Selección de Datos (FIND)

Especifica qué información recuperar de los patrones encontrados.

### Sintaxis
- `find p.nombre`: Devuelve la propiedad `nombre` del nodo `p`.
- `find *`: Devuelve **todas** las propiedades de los elementos encontrados.
- `find all(p)`: Devuelve `p.id`, `p.label` y cada propiedad de `p`.
- `find p.nombre as nombre`: La columna es solo el alias (desde 0.10.3; hasta 0.10.2 la fila conservaba también `p.nombre`).
- `find count(*)`: Cuenta cuántos resultados coinciden.
- `find count(distinct a.ciudad)`: Cuenta los valores distintos, con la igualdad de `find distinct` (`3`, `3.0` y `"3"` son tres). `count(distinct a)` cuenta nodos distintos. `distinct` solo va dentro de `count`; `sum(distinct x)` es un error.

### Columnas del resultado

Las columnas salen del `find`, iguales sea cual sea la ruta que ejecuta la consulta (índice o recorrido, un nodo o un patrón, ahora o `at timestamp`) ([#335](https://github.com/sharop/nopaldb/issues/335)):

- Una columna por proyección, en el orden del `find`.
- El alias es el nombre. Sin alias, el nombre es el texto de la expresión: `count(*)`, `sum(n.edad)`, `degree(n)`, `n.nombre`.
- `*` y `all(p)` se expanden: por cada variable, `p.id`, `p.label` (`r.type` en una relación) y luego las propiedades ordenadas. Una propiedad guardada llamada `id` o `label` (`id`, `type` o `edge_type` en una relación) sale en la columna `prop(p, 'label')`, nunca en `p.label` (0.11.16).
- `prop(p, 'clave')` lee la propiedad guardada `clave` aunque se llame `id`, `label` o `type`; vale en `find`, `where`, `group by`, `order by`, `update`, `delete` y `set`, y su columna es `prop(p, 'clave')`.
- Un literal es una columna constante: `find n.nombre, 1 as uno`.
- Dos columnas con el mismo nombre son un error: `find n.a as x, n.b as x`.
- Con `group by`, cada columna es una clave del grupo o un agregado: `find n.edad, count(*) … group by n.ciudad` es un error, y también un algoritmo por nodo (`pagerank(n)`): escribe `avg(pagerank(n))`. `*` y `all(p)` no se pueden usar con `group by`.
- Sin `group by`, las propiedades junto a un agregado son las claves del grupo: `find c.nombre, count(a) from (a:Autor)-[:VIVE_EN]->(c:Ciudad)` da una fila por ciudad, por cualquier camino. `having` sigue pidiendo un `group by` explícito. Hasta 0.11.10 un patrón de un salto juntaba todo en un grupo y daba una fila, con la clave del primer match.
- `order by count(*)` ordena por la columna `count(*)` del `find`. Un agregado o algoritmo en `order by` que no está en el `find` es un error.

Hasta 0.10.3 los nombres, el orden y las columnas de `*` dependían de la ruta: `count(*)` era la columna `count`, `group by` ponía primero las claves del grupo, un alias repetido o una columna fuera del `group by` se perdían sin error, y `order by count(*)` no hacía nada.

### Ejemplos
```nql
find p.nombre, p.email
from (p:Cliente)
```

---

## Filtrado (WHERE)

Refina tu búsqueda con condiciones lógicas.

### Operadores
- **Comparación**: `=`, `!=` (también `<>`), `<`, `>`, `<=`, `>=`, `in [..]`, `not in [..]`
- **Texto**: `contains`, `starts with`, `ends with`:
  `where a.nombre contains "Pardo"`. Distinguen mayúsculas; con un valor que
  no es string (un número, una propiedad ausente) la condición es falsa, no un
  error. Leen cada candidato: un índice de igualdad no les sirve.
- **Valores ausentes**: `x is null` se cumple si la propiedad falta o está
  guardada como `null`; `x is not null`, si tiene valor. `x = null` no
  encuentra nada, ni siquiera una propiedad ausente: escribe `is null`.
- **Patrones**: `exists((a)-[:R]->(:L))` y `not exists(...)`: si un nodo tiene
  una arista que cumple un patrón. Ver [Condiciones de patrón](#condiciones-de-patrón-exists-01115).
- **Lógico**: `and`, `or`. `and` liga más que `or`: `a and b or c` es
  `(a and b) or c`. Los paréntesis agrupan: `a and (b or c)`.
- **Negación**: `not <condición>` y `!`. `not` liga menos que la
  comparación, como en SQL: `not r.region = "sur"` es `not (r.region = "sur")`.
  `!` liga más que todo: `!(r.region = "sur")` necesita los paréntesis.
- **Aritmética**: `+ - * / %` y el menos unario, en `where`, `having`, `find`,
  `order by` y `set` ([#269](https://github.com/sharop/nopaldb/issues/269)):
  `where r.porciones * 2 = 6`, `find r.porciones * 2 as doble`,
  `order by -r.porciones`, `having count(*) * 2 > 3`.
- **Literales**: cadenas, booleanos, enteros y decimales, también negativos
  (`-5`, `-2.5`), y listas (`[1, -2]`).

La aritmética es la misma en toda cláusula y por toda ruta de ejecución:
- Los enteros siguen enteros: `7 / 2` es `3` y `7 % 2` es `1` (truncado, como en
  SQL y Cypher). Un entero con un decimal da decimal: `7 / 2.0` es `3.5`.
- El desbordamiento de enteros y la división entre cero son errores que nombran
  la operación, nunca un valor que da la vuelta o infinito.
- `null` en aritmética da `null`; sobre una propiedad que no existe no hay
  valor, y una comparación con él es falsa.
- Los números se comparan por valor: `3 = 3.0` es verdadero, como ya lo era
  `3 <= 3.0`. La comparación es exacta, también por encima de 2^53 (0.11.20).
  Un `NaN` guardado solo es igual a otro `NaN` y es mayor que todo número. El
  mapa en línea `{x: 3}`, `x in [3]`, los índices y la clave de `upsert`
  comparan igual (0.11.20, [#540](https://github.com/sharop/nopaldb/issues/540)).
- `not` es de dos valores: `not r.region = "sur"` también es verdadero para una
  receta sin `region`.

Hasta 0.8.2 la aritmética y la negación se descartaban (`x * 2 = 6` se
ejecutaba como `x = 6`); de 0.8.3 a 0.10.4 eran un error de parseo que las
nombraba.

### Las condiciones son comparaciones (0.9.4)

Una propiedad, variable o literal suelto no es una condición: `where p.activo`
es un error con nombre que pide la comparación, `where p.activo = true`. Lo
mismo en `having`. Hasta 0.9.3 el `find` dejaba pasar todos los nodos y
`delete`/`update` no tocaban ninguno.

### Alias de la proyección en WHERE y HAVING (0.9.4)

Un alias del `find` vale por su expresión en `where` y `having`:

```nql
// Nodos con más de una arista
find n.nombre, degree(n) as dg from (n:Persona) where dg > 1

// Grupos cuyo peso promedio pasa de 0.5
find a.nombre, avg(r.w) as m from (a:Persona)-[r:CALIFICA]->(b:Receta)
group by a.nombre having m > 0.5
```

Un alias con el mismo nombre que una variable del patrón no se sustituye: el
nombre sigue siendo la variable. Hasta 0.9.3 el alias se leía como una
propiedad inexistente, así que las dos consultas de arriba no devolvían filas.

### Condiciones de patrón: `exists` (0.11.15)

`exists(patrón)` se cumple cuando el nodo de una variable ligada en el `from`
tiene al menos una arista que cumple el patrón; `not exists(patrón)`, cuando no
tiene ninguna.

```nql
// Autores que nunca ganaron un premio
find a.nombre from (a:Autor) where not exists((a)-[:GANO]->(:Premio))

// Escrito en cualquier sentido; tipos, propiedades y dirección como en el `from`
where exists((:Premio {pais: "MX"})<-[:GANO]-(a))
where exists((a)-[:ESCRIBIO|EDITO]-())
```

- Un salto: un extremo es la variable ligada y el otro es anónimo, `()` o
  `(:Etiqueta {prop: valor})`. La relación admite tipos, propiedades en línea
  y cualquier dirección, pero no variable ni cuantificador. Dos saltos, un
  extremo con nombre o una variable no ligada son errores que nombran el
  límite; los demás saltos van en el `from`.
- Solo en el `where` (de `find`, `update` y `delete`), en cualquier camino de
  ejecución: un nodo, uno o varios saltos, varios patrones, `group by`.
- Lee el grafo en que corre la consulta: con `at timestamp`, el del pasado.
- Costo: se calcula una vez por consulta, antes de las filas. Parte de los
  nodos de la etiqueta del otro extremo si la tiene; si no, de los de la
  etiqueta de la variable; si no, de todas las aristas.
- En Cypher, `WHERE (a)-[:R]->()`, `WHERE NOT (a)-[:R]->()`, `EXISTS { … }` y
  `exists(…)` se traducen a él (ver [Cypher](CYPHER.md)).

### Ejemplos
```nql
// Clientes de alto valor
where c.compras_totales > 50000

// Segmentación geográfica y demográfica
where (p.ciudad = "CDMX" or p.ciudad = "GDL") and p.edad < 30

// Exclusión
where p.estado != "Inactivo"

// Bajo cero
where m.temp < -1
```

La exclusión no devuelve los nodos sin `estado`: una comparación sobre una
propiedad que falta es falsa, también con `!=`. Ver
[Semántica de NQL § Comparaciones y valores](SEMANTICA_NQL.md#comparaciones-y-valores).

---

## Predicados de Ontología (instanceOf / subClassOf)

Cuando el grafo tiene una jerarquía de clases (importada de Turtle/OWL, o
construida con nodos `NodeKind::Class` y aristas `subClassOf`), dos predicados
del `where` consultan la taxonomía en vez de comparar labels:

- `instanceOf(n, "C")` — `n` es un individuo cuyo tipo declarado es `C` **o una
  subclase de `C`**, a cualquier profundidad. Cuentan todos sus tipos: un nodo
  importado con dos `rdf:type` cumple con cualquiera de los dos, no solo con el
  que se muestra como label.
- `subClassOf(c, "C")` — `c` es un nodo clase que es subclase estricta de `C`
  (una clase no es subclase de sí misma).

La clase se puede nombrar de tres formas; gana la primera que resuelve:

| Forma | Ejemplo | Se resuelve por |
|---|---|---|
| Label | `"Arbol"` | el label del nodo clase (la única forma en grafos construidos a mano) |
| Nombre con prefijo | `"flora:Arbol"` | el catálogo de prefijos de los documentos importados (`graph.rdf_prefixes()`); si el prefijo no existe se prueba como label, que es como el importer etiqueta una clase cuyo local name colisionó (`fauna:Rosa`); un prefijo que no está en el catálogo ni forma parte de un label es un error que lista los prefijos conocidos (0.11.0; hasta 0.10.18 no daba filas) |
| IRI completo | `"http://plantas.example/flora#Arbol"` | la propiedad `iri` del nodo clase |

```nql
// Todas las plantas: instancias directas y de subclases por igual
find n.label from (n) where instanceOf(n, "Planta")

// La misma clase, sin ambigüedad entre namespaces
find n.iri from (n) where instanceOf(n, "flora:Rosa")

// Solo las clases bajo Planta
find c.label from (c) where subClassOf(c, "Planta")
```

Las consultas de camino aplican la misma prueba sobre los nodos del camino:
`path_start_instanceOf("C")`, `path_end_instanceOf("C")`,
`path_any_instanceOf("C")`, `path_all_instanceOf("C")` y sus equivalentes con
`subClassOf`. Reciben solo el nombre de la clase, en cualquiera de las tres formas.

Sin taxonomía (sin nodos clase en el grafo) ambos predicados son `false` para
todos los nodos.

---

## Path Metadata y PROFILE (F2)

`F2` agrega metadata sobre el path completo del match lineal:

- `path.depth`
- `path.nodes`
- `path.edges`

Ejemplo:

```nql
find b.nombre, path.depth, path.nodes
from (a:Persona {nombre: "Ana"})-[:CONOCE]->{1,2}(b:Persona)
where path.depth >= 1
order by path.depth desc
```

Reglas:
- `path.depth` funciona en `FIND`, `WHERE` y `ORDER BY`
- `path.nodes` y `path.edges` funcionan solo en `FIND`
- `path.*` requiere un solo patrón lineal con al menos una relación

`PROFILE` ejecuta la consulta y devuelve sus tiempos. Desde Rust va por
`graph.execute_statement("profile …")` (el resultado es `NqlResult::Profile`;
`execute_nql` lo rechaza); desde Python, `graph.execute_nql("profile …")` y
los tiempos quedan en `result.profile`:

```nql
profile
find b.nombre, path.depth
from (a:Persona {nombre: "Ana"})-[:CONOCE]->{1,2}(b:Persona)
```

---

## Operaciones de Escritura (ADD/UPDATE/DELETE)

NQL ya soporta CRUD sobre el **contenido** del grafo:

- `ADD`: crea nodos y relaciones
- `UPDATE`: actualiza propiedades de nodos y aristas
- `UPSERT`: crea nodos y relaciones, o actualiza los que ya existen (por clave)
- `DELETE`: borra nodos o relaciones matched
- `CREATE INDEX` / `DROP INDEX`: administración de índices

Importante:
- NQL **no** crea el storage o base en sí. Eso se hace vía API con `Graph.open(...)` o `Graph.in_memory()`.
- NQL **no** soporta todavía `CREATE GRAPH`, `BEGIN`, `ROLLBACK` ni `MERGE` (`upsert` lo cubre, nodo por nodo). Cada `add`/`update`/`upsert`/`delete` corre en su propia transacción; las transacciones explícitas son de la API (`graph.begin_transaction()`).
- La gramática tiene `sketch <nombre> = <sentencia>` y `commit <nombre>` (cambios preparados), pero `execute_statement` (Rust) y `execute_nql` (Python) los rechazan con un error con nombre desde 0.9.4; los sketches son la API Rust `nopaldb::query::SketchManager`. Hasta 0.9.3 contestaban un mensaje OK sin hacer nada.
- Los patrones de escritura tienen un salto y respetan la dirección y las propiedades inline de nodos y aristas (0.8.4; el `delete`/`update` de un solo nodo las ignoraba hasta 0.10.17 y tocaba todos los nodos de la etiqueta): cambian exactamente lo que devuelve `find` con el mismo patrón. Un patrón de escritura más largo o con cuantificador es un error con nombre.

### ADD
```nql
add (a:Person {name: "Alice"})-[:KNOWS {since: 2020, strength: "high"}]->(b:Person {name: "Bob"})
```

La arista va hacia donde apunta la flecha: `add (a)<-[:KNOWS]-(b)` crea b → a. Una arista tiene un solo sentido, así que `add` rechaza `-[:T]-` y `<-[:T]->`.

### UPDATE
```nql
update (a:Person)-[r:KNOWS]->(b:Person)
set r.since = 2024, b.city = "CDMX"
where a.name = "Alice" and b.name = "Bob"
```

El valor de `set` es un literal, una propiedad de la misma variable o aritmética sobre ellos: `set r.porciones = r.porciones + 1` ([#269](https://github.com/sharop/nopaldb/issues/269)). Cada valor se lee del elemento como estaba antes del `update` (`set n.a = n.b, n.b = n.a` los intercambia), y la aritmética sobre una propiedad que no existe escribe `null`. Un error, como un desbordamiento, no escribe nada. Leer otra variable del patrón (`set b.city = a.city`) o llamar a una función es un error: un nodo puede estar en varias coincidencias. Hasta 0.10.4 solo se aceptaban literales; hasta 0.10.2 lo demás respondía OK y no actualizaba nada.

### UPSERT
```nql
create unique index on Persona(email)

upsert (p:Persona {email: "s@ejemplo.org", nombre: "Sergio", visitas: 0})
set p.visitas = p.visitas + 1
```

- **Identidad:** la propiedad del literal que tiene índice único en la
  etiqueta (aquí `email`). Sin índice, `upsert` es un error y el mensaje dice
  qué `create unique index` correr. La clave no puede ser `null`. Si el literal
  trae dos claves únicas, las dos deben llevar al mismo nodo (o a ninguno). La
  clave se busca por valor: `{email: 3}` encuentra el nodo con `3.0`, y un
  índice único rechaza `3.0` junto a `3` (0.11.20).
- **Se crea** si ningún nodo tiene la clave: con el literal y después `set`.
- **Si ya existe**, solo se aplica `set`, sobre las propiedades que tiene. El
  resto del literal (`nombre` arriba) se ignora y las demás propiedades se
  conservan. Si ningún valor cambia no se escribe nada, ni en el WAL.
- `set` sigue las reglas de `update` y solo toca el nodo del upsert, nunca su
  clave. La aritmética sobre una propiedad que no existe escribe `null`, así
  que el valor inicial va en el literal (`visitas: 0`).
- **Resultado:** `nodes_created` + `created_ids`, o `nodes_updated` /
  `nodes_unchanged` + `matched_ids`.
- **Concurrencia:** upserts simultáneos de la misma clave dejan un solo nodo,
  y cada `set` ve el resultado del anterior. Una escritura común (`add`,
  `update`) que compite con un upsert por la clave tampoco la duplica: el
  índice único rechaza el commit perdedor y el upsert reintenta.
- `explain upsert (...)` muestra qué índice único encuentra cada nodo.
- A diferencia de `upsert_node` de la API y `graph.upsert` de Python, cuyos
  `props` reemplazan todas las propiedades, `upsert` conserva lo que no toca.

**Con relaciones** — así conecta NQL dos nodos que ya existen (`add` siempre
crea sus nodos):

```nql
upsert (a:Persona {email: "a@ejemplo.org"})-[r:AMIGO_DE {desde: 2020}]->(b:Persona {email: "b@ejemplo.org"})
set r.visto = true
```

- Cada nodo se encuentra o se crea por separado, por su clave, y después cada
  arista por `(origen, tipo, destino)`. Una arista que falta entre dos nodos
  que existen crea esa arista, nunca una copia de los nodos (el `MERGE` de
  Cypher busca el patrón entero).
- Como un nodo, una arista se crea con su literal (`desde`) y `set`, y si ya
  existe solo se aplica `set`. Si ya hay varias aristas del tipo entre el par,
  es un error `AmbiguousUpsertKey`.
- Cada relación necesita tipo y dirección: `-[:T]->` o `<-[:T]-` (la flecha
  dice hacia dónde va la arista). `-[:T]-` y un cuantificador son error.
- Se pueden encadenar: `(a)-[:T]->(b)<-[:T]-(c)`. Una variable escrita de
  nuevo sola, `(a)`, es el mismo nodo; dos variables con la misma clave son
  un error.
- `set` puede tocar cualquier variable de nodo o de relación del patrón.
- Toda la sentencia es una transacción: se escribe completa o nada. El
  resultado suma `edges_created` / `edges_updated`.
- Upserts simultáneos de un patrón dejan una sola arista: cada uno toma los
  candados de las claves de todos sus nodos. Una arista no tiene índice
  único, así que un `add` que compite puede agregar una segunda.

### DELETE
```nql
// Borra solo la relación matched
delete (a:Person)-[:KNOWS]->(b:Person)
where a.name = "Alice" and b.name = "Bob"

// Borra nodos (y sus aristas incidentes)
delete (p:Person)
where p.name = "Bob"
```

Ejemplos completos en NQL, Rust y Python:
[NQL_WRITE_CRUD_HANDS_ON.md](../NQL_WRITE_CRUD_HANDS_ON.md).

---

## Índices (CREATE INDEX / DROP INDEX)

```nql
create index on Persona(email)                     // hash (default): búsquedas por igualdad
create index on Persona(edad) type btree           // rangos
create index on Articulo(cuerpo) type fulltext     // búsqueda de texto BM25, la usa hybrid()
create unique index on Persona(email)              // rechaza una segunda Persona con el mismo email
                                                   // (sobre un índice existente, lo pasa a único sin borrarlo)
drop index Persona_email                           // por nombre, el que devolvió `create index`
```

Un índice es su etiqueta, su propiedad y su tipo: una propiedad puede tener un
índice de igualdad (hash o btree) y uno full-text, y la igualdad usa el primero
mientras `hybrid()` usa el segundo. El nombre sirve para `drop index` y
`list_indexes`: `Label_propiedad` para el primer índice de una propiedad, luego
`Label_propiedad_<tipo>` (`Articulo_cuerpo_fulltext`), y luego eso con `_2`,
`_3`, … cuando otra etiqueta escribe el mismo nombre (`Doc_a(b)` y `Doc(a_b)`).
Hasta 0.11.13 el nombre era la identidad, así que el segundo índice de una
propiedad fallaba con `already exists`.

Un índice **único** (hash o btree) rechaza toda escritura — `add`, `update`,
una transacción, la carga masiva — que deje dos nodos de la etiqueta con el
mismo valor: la sentencia falla con una violación de índice único y no escribe
nada. Los nodos sin la propiedad, o con `null`, no cuentan. Crearlo sobre
datos que ya repiten un valor falla y lista las repeticiones. Ver
[Unique Index](../INDEXING_DOCS.MD#4-unique-index).

El texto de una búsqueda full-text (`hybrid(n, text = "…")`) se lee como
sintaxis de consulta de tantivy cuando es válida (`salsa AND "mole negro"`) y
como palabras sueltas cuando no, como una pregunta con apóstrofo o dos puntos
(#377).

### Analyzer full-text

Un índice full-text tokeniza sus documentos una vez, al indexar, y toda consulta
contra él pasa por el **mismo** analyzer. Por defecto es el tokenizer `default`
de tantivy: separar por no-alfanuméricos y pasar a minúsculas, nada más, así que
`clasificacion` no encuentra `clasificación` y `catálogos` no encuentra
`catálogo`. La cláusula `with (...)` configura el analyzer por índice:

```nql
// Todo activo para español: stemming, stopwords y plegado de acentos
create index on Nota(cuerpo) type fulltext with (language = "spanish")

// Cada interruptor se puede apagar (o encender sin idioma, solo el plegado)
create index on Nota(cuerpo) type fulltext with (language = "spanish", stopwords = false)
create index on Nota(cuerpo) type fulltext with (ascii_folding = true)
```

| Opción | Valores | Efecto |
|---|---|---|
| `language` | `"arabic"`, `"danish"`, `"dutch"`, `"english"`, `"finnish"`, `"french"`, `"german"`, `"greek"`, `"hungarian"`, `"italian"`, `"norwegian"`, `"portuguese"`, `"romanian"`, `"russian"`, `"spanish"`, `"swedish"`, `"tamil"`, `"turkish"` | Idioma del stemmer y de la lista de stopwords. Solo, activa los tres interruptores de abajo. |
| `stemming` | `true` / `false` | Reduce las palabras a su raíz (`catálogos`, `catálogo` → `catalog`). Requiere `language`. |
| `stopwords` | `true` / `false` | Descarta las stopwords del idioma (`de`, `la`, `el`). Requiere `language`; hay listas para danish, dutch, english, finnish, french, german, hungarian, italian, norwegian, portuguese, russian, spanish, swedish. |
| `ascii_folding` | `true` / `false` | Pliega acentos a ASCII (`clasificación` → `clasificacion`), así una consulta sin acentos encuentra. Funciona sin idioma. |

`with (...)` solo es válido con `type fulltext`; una opción desconocida o un
valor del tipo equivocado es error de parseo, nunca un ajuste ignorado en silencio.

**Cambiar el analyzer exige reindexar.** Los tokens en disco los produjo la
cadena anterior, así que no hay cambio en sitio: `drop index Nota_cuerpo` y
crearlo de nuevo (se repuebla desde los nodos). Crear un índice que ya existe te
lo dice exactamente así. El analyzer se guarda junto al índice y sobrevive a
reabrir la base; los índices creados antes de 0.5.13 conservan el default.

Rust: `graph.create_index_with(label, property, IndexType::FullText, IndexOptions { analyzer: Some(FullTextAnalyzer::for_language("spanish")) })` y `graph.describe_index(name)`. Python: `graph.create_index("Nota", "cuerpo", "fulltext", analyzer={"language": "spanish"})` y `graph.describe_index("Nota_cuerpo")`.

---

## Búsqueda vectorial e híbrida en WHERE

Con las features `embeddings-index` / `hybrid`, dos predicados convierten un
patrón en una búsqueda top-K en vez de un scan. El vector de consulta sale de
un **nodo de referencia** buscado por su propiedad `name` (forma posicional)
o, desde 0.6.9, de un **vector literal escrito en la consulta** (forma con
nombre): un agente de GraphRAG embebe la pregunta y busca con ella sin crear
ningún nodo. K es `k = N` si se da. Sin `k`, una consulta de un solo nodo usa
su `LIMIT` (10 si no hay) y un patrón usa 10, tenga el `LIMIT` que tenga. Las
filas salen mejor-primero salvo que haya `ORDER BY`.

```nql
// Vecinos más cercanos del nodo llamado "q" en el espacio de embeddings "minilm"
find n.titulo from (n:Articulo) where similar_to(n, "q", "minilm") limit 10

// Lo mismo con el vector de la pregunta dentro de la consulta
find n.titulo from (n:Articulo)
where similar_to(n, vector = [0.12, -0.03, 1e-05, …], model = "minilm", k = 10)

// Texto completo + vector, fusionados por Reciprocal Rank Fusion
find n.titulo from (n:Articulo) where hybrid(n, "memoria de grafo", "q", "minilm") limit 10
find n.titulo from (n:Articulo)
where hybrid(n, text = "memoria de grafo", vector = [...], model = "minilm", k = 10)

// Buscar y expandir en una sola consulta: la búsqueda siembra un patrón de un salto
find c.texto, e.nombre from (c:Chunk)-[:MENTIONS]->(e:Entity)
where similar_to(c, vector = [...], model = "minilm", k = 10)

// … o de dos (chunk → entidad → entidad relacionada), con el score del chunk en cada fila
find c.texto, f.nombre, score(c) from (c:Chunk)-[:MENTIONS]->(e:Entity)-[:RELATED]->(f:Entity)
where hybrid(c, text = "riego", vector = [...], model = "minilm", k = 10)

// Afinado: cada parámetro de HybridQuery es una opción con nombre
find n.titulo from (n:Articulo)
where hybrid(n, "memoria de grafo", "q", "minilm", rrf_k = 30, ef_search = 128, overfetch = 8, text_index = "Articulo_cuerpo")
limit 10
```

| Función | Formas | Notas |
|---|---|---|
| `similar_to(n, "ref_name"[, "modelo"][, k = N][, opciones…])` | nodo de referencia por `name` | k-NN por HNSW; exacto por debajo de 1024 vectores; el top-K se calcula dentro del label del patrón |
| `similar_to(n, vector = [...], model = "…"[, k = N][, opciones…])` | vector literal | igual, con el vector de la pregunta |
| `hybrid(n, "texto", "ref_name", "modelo"[, opciones…])` | nodo de referencia | RRF de texto y vector; el top-K se calcula dentro del label del patrón |
| `hybrid(n, text = "…", vector = [...], model = "…"[, k = N][, opciones…])` | con nombre; `text` y/o `vector` | se admite híbrida solo-texto o solo-vector |

Reglas: `vector` es una lista no vacía de números (se aceptan enteros y
`1e-05`) cuya longitud debe coincidir con el índice del modelo; `vector`
exige `model`; una llamada da o el nodo de referencia o el literal, no ambos.
Opciones con nombre de `hybrid`: `rrf_k` (número > 0, default 60), `ef_search`
(entero ≥ 1, default 100), `overfetch` (entero ≥ 1, default 4), `text_index`
(cadena; default: el índice full-text del label, que debe ser uno solo: ninguno o varios es un error que los nombra; hasta 0.11.9 se tomaba el primero). Una opción
desconocida, un valor del tipo equivocado o un número incorrecto de
posicionales es un error de validación que nombra el problema; ninguna otra
función acepta opciones con nombre.

Opciones con nombre de `similar_to`: `overfetch` (entero ≥ 1, default 4) y
`ef_search` (entero ≥ 1, default 100). Con un patrón con label se piden
`overfetch·k` vecinos al índice y se conservan los primeros `k` del label; si
quedan menos, la petición crece ×4 (hasta 4096), y si el label es tan escaso
entre los vecinos más cercanos se busca entre los propios nodos del label. Así
la consulta devuelve `k` filas siempre que el label tenga `k` nodos con
embedding (0.6.10; antes, un `4·k` fijo podía devolver menos filas, incluso
ninguna).

**`score(var)` en FIND (0.6.10).** El score de la búsqueda vectorial del WHERE
para el nodo de cada fila: similitud coseno (`1 - distancia`) con
`similar_to`, el score RRF con `hybrid` (con las dos, el de `similar_to`, que
es el orden de las filas). En ambos, mayor es mejor. Sirve para recortar el
contexto por umbral o repartir un presupuesto de tokens:

```nql
find c.text, score(c) as s from (c:Chunk)
where similar_to(c, vector = [...], model = "minilm", k = 10)
```

`score(var)` exige un `similar_to`/`hybrid` sobre esa misma variable, funciona
en patrones de uno y dos saltos (cada fila expandida lleva el score de su nodo
buscado) y solo es columna del FIND: las filas ya salen mejor-primero, así que
se rechaza en WHERE, ORDER BY, GROUP BY y HAVING, y junto a agregaciones.
EXPLAIN nombra su fuente (`Score: score(c) = cosine similarity of similar_to(c) …`).

**Lo que devuelve `score(var)` depende de la búsqueda, y con ello el umbral
que tiene sentido (#228).** Desde 0.6.17 las piezas crudas son columnas
propias, con las mismas reglas que `score`:

| columna | con `similar_to` | con `hybrid` | con ambas |
|---|---|---|---|
| `score(var)` | similitud coseno, en `[0, 1]` | score RRF `Σ 1/(rrf_k + rango)`: **como mucho `2/rrf_k`** (0.033 con el default 60) | el de `similar_to` (es el orden de las filas) |
| `rank(var)` | posición 0-based en la búsqueda | posición 0-based en el ranking fusionado | posición en `similar_to` |
| `text_score(var)` | `null` | BM25 crudo de la rama de texto; `null` si esa rama no puntuó el nodo | el de `hybrid` |
| `vector_score(var)` | similitud coseno (= `score`) | similitud coseno de la rama vectorial; `null` si esa rama no puntuó el nodo | coseno de `similar_to` |

Corta por umbral absoluto solo sobre un coseno: `score(c)` con `similar_to`,
o `vector_score(c)` con `hybrid`. Un score RRF es una mezcla de rangos, no
una similitud: un umbral como `s > 0.45` no deja pasar nada, nunca. Con
`hybrid`, corta por `rank(c)` o por `limit`, y usa `text_score` /
`vector_score` para ver qué rama trajo la fila:

```nql
find c.text, rank(c), text_score(c) as bm25, vector_score(c) as cos
from (c:Chunk)
where hybrid(c, text = "riego por goteo", vector = [...], model = "minilm", k = 10)
```

Dónde puede ir la búsqueda: un patrón de un solo nodo, o **un** patrón lineal
de uno o dos saltos `(a)-[:T1]->(b)[-[:T2]->(c)]` cuyo primer nodo es la
variable buscada (los candidatos siembran el pipeline: `k` acota las semillas
y `LIMIT` las filas expandidas, así que conviene dar `k`; `score(a)` y los
scores crudos viajan con cada fila expandida; los predicados del `where`
sobre las otras variables se aplican tras expandir). Dos saltos es el multi-hop de GraphRAG, "chunk → entidad →
entidad relacionada", en una consulta (0.6.19). Cadenas más largas,
cuantificadores o buscar una variable destino son errores de validación. Con
varios patrones en el `from` (#384), el primero tiene que empezar en la
variable buscada y expande desde las semillas; los demás restringen dónde se
busca (ver abajo). Antes de 0.6.9 esas
consultas, y cualquier `similar_to` mal formado, se ignoraban en silencio y
devolvían todas las filas. `explain` imprime los parámetros efectivos (líneas
`SimilarTo:` / `Hybrid:`, el vector como `<literal dim=N>`), la estrategia
(`VECTOR SEARCH (similar_to)`, `PATTERN PIPELINE (seed: HYBRID, hops: 2)`, …),
una línea `Search universe:` con los predicados empujados a la búsqueda y, en
un patrón, una línea `Seeds:` con `k`, los saltos y el `LIMIT`.

**El `where` es el universo de la búsqueda (0.7.0, #214 fase 2).** Los
predicados sobre la variable buscada que se pueden calcular antes de puntuar
se empujan a la búsqueda, así que `k` es el top-k *dentro* de ellos:

```nql
find c.texto, score(c) from (c:Chunk)
where hybrid(c, text = "riego", vector = [...], model = "minilm", k = 10)
  and c.tenant = "t7" and c.idioma in ["es", "pt"]
```

devuelve los 10 mejores chunks del tenant `t7` en español o portugués. Hasta
0.6.20 puntuaba la etiqueta entera y descartaba los otros tenants después, así
que podía devolver menos de 10 filas, o ninguna. Se empujan: `v.p = literal` y
`v.p in [literales]` con escalares no nulos (cadena, entero, flotante,
booleano; la igualdad es tipada, `1` no es `1.0`, como en todo NQL),
`v.id = "…"` / `v.id in [...]`, y las propiedades inline del patrón
`(c:Chunk {tipo: "x"})`. Todo lo demás — rangos, `!=`, `not in`, `null`,
valores lista u objeto, funciones, otras variables — se sigue aplicando a las
filas de la búsqueda, y el `where` entero se re-aplica siempre, así que
empujar nunca admite una fila que no lo cumpla. `rank(c)` y `score(c)` se
calculan en ese universo, igual que `search_hybrid(props=...)` desde Python:
una fila que ya salía puede subir de rango y de `score` RRF, y un umbral sobre
él deja pasar más filas que antes (el coseno de `similar_to` no cambia). La
búsqueda debe ser una condición del `and` raíz del `where`: bajo `or`,
una segunda búsqueda del mismo tipo o una búsqueda dentro de otra función son
errores de validación (hasta 0.6.20 `hybrid(...) or c.x = 1` devolvía en
silencio solo los hits de la búsqueda). `and` liga más que `or`.
Detalle y API Rust/Python: [HYBRID_SEARCH.md](../HYBRID_SEARCH.md), [EMBEDDINGS.md](../EMBEDDINGS.md),
[GRAPHRAG.md](../GRAPHRAG.md).

**Buscar dentro de una comunidad: `in_community` (#214 fase 2b).** Una
comunidad materializada (`materialize_communities`) también es un universo:

```nql
find c.text, score(c) from (c:Chunk)
where hybrid(c, text = "riego", vector = [...], model = "minilm", k = 10)
  and in_community(c, "leiden/L0/…", via = "MENTIONS")
```

ordena dentro de los chunks que tienen una arista `MENTIONS` hacia un miembro
de esa comunidad. Sin `via`, `in_community(e, key)` son los propios
miembros, para buscar entre las entidades. Es una restricción de semilla
([semántica de NQL](SEMANTICA_NQL.md)):
- se intersecta con los demás predicados empujados (`c.id in [...]`,
  propiedades);
- es el mismo universo que `community_members(key, via=…)` en Python;
- es igual, como conjunto, a lo que devuelve el patrón
  `(c)-[:MENTIONS]->(e)-[:IN_COMMUNITY]->(k:Community) where k.key = "…"`.

Solo vale como condición del `and` raíz, junto a `hybrid` o `similar_to`
sobre la misma variable. En otro sitio, con una opción desconocida o con una
clave inexistente, es un error con nombre. Para filtrar filas por comunidad
sin búsqueda, escribe ese patrón.

**Buscar con varios patrones (#384).** Con más de un patrón en el `from`, el
primero empieza en la variable buscada y expande desde las semillas; cada
uno de los demás patrones que llega a esa variable, directo o por variables
que comparte con otros patrones extra, restringe dónde se busca:

```nql
find r.nombre, i.nombre, score(r)
from (r:Receta), (r)-[:USA]->(i:Ingrediente)
where similar_to(r, vector = [...], model = "minilm", k = 5)
  and i.temporada = "invierno"
```

devuelve las 5 recetas más cercanas al vector **entre las que usan un
ingrediente de invierno**, una fila por cada uno de esos ingredientes. Las
partes del `where` cuyas variables están todas en esos patrones
(`i.temporada = "invierno"`) cuentan para el universo; las que solo leen `r`
siguen sus reglas de siempre (las igualdades e `in` están en el universo, un
rango sobre `r` filtra las filas). Escrita con un solo
patrón, `from (r:Receta)-[:USA]->(i:Ingrediente)`, el mismo `where` es una
restricción de expansión: las 5 recetas más cercanas, y las que no usan un
ingrediente de invierno no dan filas. Un patrón que se une al primero por
otra variable (`(i)-[:IN_COMMUNITY]->(k)`) solo filtra filas. Las filas
salen en el orden de las semillas con `score(r)` en cada una, las
agregaciones funcionan sobre ellas, y `explain` imprime una línea
`Search universe from patterns:` con los patrones y el tamaño del universo
(para saber el tamaño, `explain` lee esos patrones). Cada patrón extra se
lee una vez para el universo: desde su otro extremo cuando empieza en la
variable buscada, sus saltos son fijos y en una dirección, y ese extremo
tiene etiqueta y una igualdad o un `in` (`i.temporada = "invierno"`);
completo si no. Un patrón extra que empieza en la variable buscada y no tiene
cuantificadores se vuelve a leer desde las semillas para la unión (#388).
`explain` dice `Pattern N: read from i for the universe` y
`Pattern N: read again from the seeds for the join`. Las filas y su orden son
los mismos de las dos maneras. A la
unión de los patrones extra le aplica `Graph::max_join_rows`.

---

## Agregaciones y Funciones

NQL soporta funciones para resumir datos, ideales para análisis estadístico.

Los nombres de las funciones no distinguen mayúsculas (`COUNT(*)` es `count(*)`). Un nombre que no es una función de NQL es un error en toda cláusula (desde 0.10.3; hasta 0.10.2 se descartaba sin error). No hay `id(n)`: el id es la propiedad `n.id`.

- `count(*)`: Cuenta las filas (o las de cada grupo).
- `count(p.correo)`: Cuenta los valores presentes; una propiedad que falta o un nulo no cuentan.
- `sum(p.monto)`: Suma los números (`0.0` si no hay). El argumento puede ser una expresión: `sum(p.precio * p.cantidad)`.
- `avg(p.edad)`: El promedio de los números presentes; `null` si no hay.
- `min(p.score)`, `max(p.score)`: El valor menor y el mayor, comparados como en el `order by`; `null` sin valores.

Son iguales por cualquier camino, sea cual sea la forma del `from` (un nodo, un salto, varios patrones o varios saltos) (#364). Hasta 0.10.10 un patrón de un nodo contaba todos los nodos en `count(x)`, dividía `avg(x)` entre todos, fallaba en `min`/`max` sin valores y solo aceptaba una propiedad como argumento. Sin `order by`, los grupos de `group by` salen en el orden en que aparecen por primera vez, con las claves como sus valores (una clave que falta es un grupo `null`).
- `degree(n)`, `pagerank(n)`, `betweenness(n)`, `clustering(n)`: Analítica de grafos, un valor por nodo: `find n.nombre, degree(n) as d` da una fila por nodo. El promedio o los extremos son agregaciones sobre ellos: `avg(degree(n))`, `max(pagerank(n))`, también por grupo con `group by`. Hasta 0.10.2 `find degree(n)` sin agrupar daba una fila con el promedio.
- `community(n)`: Detección exacta global de comunidades (basada en Louvain).
- `community_fast(n)`: Detección aproximada local de comunidades para exploración de baja latencia.
- `leiden(n)`: Detección exacta global de comunidades con **Leiden / CPM** (Traag et al. 2019). Garantiza comunidades bien conectadas internamente. Usa un caché distinto al de `community()`, así que ambas pueden convivir en la misma consulta. Opciones (0.6.11): `leiden(n, labels = ["Entity"], edge_types = ["RELATED"], weight = "w", gamma = 0.2)` acota la partición a esas etiquetas y tipos de arista (los nodos de fuera reciben `null`), pondera cada par con la suma de la propiedad numérica `w` de sus aristas y fija la resolución CPM (0.1 por defecto). Una configuración por consulta; detalle en [ALGORITHMS.md](../ALGORITHMS.md).
- `constraint(n)`, `effective_size(n)`: Huecos estructurales de Burt, un valor por nodo. Un constraint bajo y un tamaño efectivo alto marcan al intermediario entre grupos que no se tocan. Opciones, como en `leiden`: `constraint(n, labels = ["Persona"], edge_types = ["CONOCE"], weight = "w")`; todas las llamadas de una consulta llevan las mismas opciones. Corren sobre el grafo entero (o el alcance de sus opciones), no sobre los nodos de la consulta. Un nodo sin contactos da `null`, y los promedios de un grupo cuentan solo los nodos con valor. Definiciones y valores resueltos en [ALGORITHMS.md](../ALGORITHMS.md).
- `shortestPath("uuid-origen", "uuid-destino")`: Distancia más corta entre dos nodos (regresa `-1.0` si no hay camino).
- `shortestPath(a, b)` y `path(a, b)` sobre dos variables de nodo del `from` (0.11.4): un valor por fila, para los dos nodos de esa fila. `shortestPath(a, b)` es la distancia en saltos (`-1.0` sin camino); `path(a, b)` es el camino mismo, `{"nodes": [{id, label}, …], "edges": [{id, type, source, target}, …], "length": n}` (`edges[i]` une `nodes[i]` y `nodes[i+1]`), o `null`. Con varias aristas entre un par, las aristas dicen por cuál se pasó. Opciones, como en Python: `path(a, b, edge_types = ["CONOCE"], direction = "both", max_depth = 4)`; `direction` es `"out"` (por omisión), `"in"` o `"both"`. Van solo en `find`, no en `where`, `order by` ni en agregaciones. Ejemplo: `find path(a, b) as p from (a:Persona {nombre: "Ana"}), (b:Persona {nombre: "Luis"})`. El mismo recorrido en Rust es `Graph::shortest_path_between` y en Python `graph.shortest_path(a, b)`.

`community(n)` y `leiden(n)` calculan particiones globales, por lo que `LIMIT` se aplica después de la agregación y no reduce su costo en primera ejecución.
Cada una reutiliza su propio caché versionado por topología; un cambio de nodos o aristas invalida ambos.

**Ejemplo de Análisis:**
```nql
find count(*), avg(p.edad)
from (p:Usuario)
where p.activo = true
```

```nql
// Exploración (rápido/aproximado)
find community_fast(n) as cluster_fast
from (n)
limit 1

// Resultado final/reporte (exacto, Louvain)
find community(n) as cluster
from (n)
limit 1

// Leiden (Traag et al. 2019): comunidades bien conectadas, determinista
find n.nombre, leiden(n) as cluster_leiden
from (n)
order by cluster_leiden
limit 20

// Comparar Louvain y Leiden en una sola consulta (cachés independientes)
find n.nombre, community(n) as louvain, leiden(n) as comunidad_leiden
from (n)
limit 10
```

---

## Exportación de Datos (EXPORT)

Exporta el resultado de un `find` a CSV, JSON, Arrow IPC o Parquet. `export`
va al final de la consulta, después de `limit`.

### Sintaxis
```nql
find p.nombre, p.edad
from (p:Persona)
export csv with path="ruta/al/archivo.csv", header=true, separator=","
```

```nql
find p.nombre, p.edad
from (p:Persona)
export json with path="ruta/al/archivo.json", pretty=true
```

```nql
// Sin ruta: el resultado vuelve inline, un objeto JSON por línea
find p.nombre, p.edad
from (p:Persona)
export json with jsonl=true
```

```nql
// Los formatos binarios siempre escriben un archivo
find p.nombre, p.edad from (p:Persona) export arrow with path="personas.arrow"
find p.nombre, p.edad from (p:Persona) export parquet "personas.parquet"
```

`export` antes de `find` no está soportado.

### Formatos y opciones

| Formato | Opciones | Sin ruta |
|---|---|---|
| `csv` | `path`, `separator` (default `","`), `header` (default `true`) | se devuelve inline |
| `json` | `path`, `pretty` (default `false`), `jsonl` (default `false`) | se devuelve inline |
| `arrow` | `path` (obligatoria): escribe un archivo Arrow IPC | error |
| `parquet` | ninguna: la ruta va en la sintaxis, `export parquet "archivo.parquet"` | — |

Las opciones se validan por formato (0.9.4). Una opción desconocida es un
error con nombre que lista las válidas: `export csv with delimiter=";"` falla
y dice que la opción es `separator`. `arrow` y `parquet` necesitan la feature
`analytics` (la wheel de Python la incluye); sin ella son un error con nombre.
Hasta 0.9.3 las opciones desconocidas se ignoraban, `export arrow` devolvía un
resumen de texto y `export parquet` respondía éxito sin escribir el archivo.

Export inline (csv y json sin `path`): en Rust,
`graph.execute_statement(q)` devuelve `NqlResult::Export { data, .. }` con el
texto; en Python, `graph.execute_nql(q).data` (nuevo en 0.9.4). Con ruta,
`data` lleva el mismo texto (csv/json) o la ruta escrita (arrow/parquet).

**Ejemplo (export CSV):**
```nql
find p.nombre, p.edad
from (p:Persona)
order by p.edad
export csv with path="./usuarios.csv", header=true
```

---

## Viaje en el tiempo (AT TIMESTAMP)

Desde 0.10.2 una consulta puede leer el grafo como era en un momento pasado.
`at timestamp <ts>` va después de `limit` y antes de `export`:

```nql
find p.nombre from (p:Persona) limit 10 at timestamp 42
find a.nombre, b.nombre from (a:Persona)-[k:CONOCE]->(b:Persona) where k.desde > 2020 at timestamp 42
```

`<ts>` es un valor del reloj lógico de la base, que crece con cada commit; no
es tiempo Unix. `graph.last_commit_timestamp()` (Rust y Python) da el
timestamp de la última escritura: guárdalo junto a lo que quieras volver a
leer después.

La consulta corre sobre el grafo válido en `ts`: cada nodo y arista en su
versión de ese momento, nada de lo creado después, y lo borrado después
todavía presente. Los patrones, el `where`, las agregaciones, `order by`, los
algoritmos de grafos (`degree`, `pagerank`, `community`…), `instanceOf` /
`subClassOf` y `export` funcionan sobre ese grafo. En el último commit, o
después, la respuesta es la actual. Es también la primera lectura en un
instante desde Python (`graph.execute_nql(...)`).

Lo que no puede responder:
- **`ts` bajo el horizonte del GC** (`graph.gc_horizon()`): el recolector ya
  borró esa historia. `HistoryUnavailable`.
- **`ts` bajo un suelo de historia**: lo escrito sin versión antes de 0.10.1
  tiene historia solo desde el suelo F que puso la primera apertura con
  0.10.1 ([ACTUALIZAR_0.10.md](ACTUALIZAR_0.10.md)). `HistoryUnavailable`,
  que nombra la entidad y F.
- **Datos sin historia**: `similar_to`, `hybrid`, `in_community`, los scores
  de búsqueda (`score`, `rank`, `text_score`, `vector_score`),
  `has_embedding` y las funciones de embeddings de caminos y patrones leen
  vectores, texto completo y comunidades guardadas, que solo existen en su
  estado actual. Con `at timestamp` son un error con nombre.

**Costo.** Cada consulta lee la historia entera y arma en memoria el grafo en
`ts` antes de correr: tiempo O(todas las versiones) y memoria para todo lo
válido en `ts`. `explain` lo muestra:

```
Time travel: graph materialized at timestamp 42 (1200 nodes, 3400 edges), reading the whole history; the plan below runs on that copy
```

Los índices creados con `create index` no se copian: sobre el grafo pasado la
consulta recorre. Para muchas lecturas de nodos sueltos la API de Rust es más
barata: `graph.get_node_at(id, ts)` y el snapshot `graph.as_of(ts)`. Hasta
0.10.1 `at timestamp` era un error con nombre, y hasta 0.9.3 leía el estado
actual sin aviso.

---

## Comentarios

```nql
// Comentario de una línea
/* Comentario en bloque */
```

---

## Tipos de Datos

| Tipo | Ejemplo | Nota |
|------|---------|------|
| String | `"Texto"` o `'Texto'` | Usa comillas dobles o simples. Escapes: `\"`, `\'`, `\\`, `\n`, `\r`, `\t` (una ruta de Windows es `"C:\\dir"` o `"C:/dir"`). |
| Int | `42` | Números enteros. |
| Float | `3.14` | Decimales. |
| Bool | `true`, `false` | Lógica booleana. |
| Null | `null` | Ausencia de valor. |
| Lista | `[1, -2]`, `["a", "b"]` | Listas literales, para `in [..]` y `vector = [...]`. |

---

## Ejemplos por Disciplina

### 🔬 Para Sociólogos: Análisis de Redes
Encontrar líderes de opinión en una comunidad.
```nql
// ¿Quién es "seguido" por personas que a su vez son muy seguidas?
find lider.nombre
from (lider:Persona) <- [:SIGUE] <- (seguidor:Persona) <- [:SIGUE] <- (fan:Persona)
limit 20
```

### 📊 Para Mercadólogos: Segmentación
Identificar clientes jóvenes que han comprado productos de tecnología.
```nql
find c.nombre, c.email
from (c:Cliente) -> [:COMPRO] -> (p:Producto)
where c.edad < 25 and p.categoria = "Tecnología"
```

### 🛡️ Para Analistas de Seguridad: Detección de Fraude
Detectar cadenas de transacciones sospechosas entre cuentas.
```nql
find a.id, b.id, c.id
from (a:Cuenta) -> [:TRANSFIERE] -> (b:Cuenta) -> [:TRANSFIERE] -> (c:Cuenta)
where a.flag_riesgo = true and c.flag_riesgo = true
```

### 💻 Para Desarrolladores: API Backend
Recuperar perfil de usuario y sus permisos.
```nql
find u.username, r.rol_nombre
from (u:Usuario {username: "ana"}) -> [:TIENE_ROL] -> (r:Rol)
```

---

## ¿Dudas?

- **Integración Python:** Consulta `NQL_TUTORIAL.md`.
- **Github:** [Repositorio NopalDB](https://github.com/sharop/nopaldb)

**NopalDB** - *Grafos para todos.* 🌵
