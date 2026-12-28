# Cypher de solo lectura

> Versión en inglés: [../CYPHER.md](../CYPHER.md)

El lenguaje de consulta de NopalDB es NQL ([referencia](NQL_REFERENCIA.md)).
Con la feature opcional `cypher` (apagada por defecto; no forma parte de
`full`) también lee un subconjunto pequeño de openCypher: `MATCH … WHERE …
RETURN … ORDER BY … SKIP … LIMIT`. La consulta Cypher se lee con
[`open-cypher`](https://crates.io/crates/open-cypher) 0.5.0 y se traduce a
texto NQL, que luego corre como cualquier consulta NQL, con el mismo
validador y el mismo ejecutor.

```toml
nopaldb = { version = "0.11", features = ["cypher"] }
```

```rust
// El NQL en que se convierte:
let nql = nopaldb::query::cypher::to_nql(
    "MATCH (c:Cuidador)-[:CUIDA]->(a) WHERE a.edad > 3 RETURN a.nombre ORDER BY a.nombre",
)?;
assert_eq!(nql, "find a.nombre from (c:Cuidador)-[:CUIDA]->(a) where a.edad > 3 order by a.nombre");

// O ejecutarla directamente:
let resultado = graph.execute_cypher("MATCH (a:Animal) RETURN a.zona, count(*) AS n").await?;
```

Lo que queda fuera del subconjunto es un error que nombra la parte
rechazada. Nada se aproxima ni se descarta.

Desde Python (la wheel trae `cypher` desde 0.11.6):

```python
nql = nopaldb.Graph.cypher_to_nql("MATCH (a:Animal) WHERE a.edad > 3 RETURN a.nombre")
for fila in graph.execute_cypher("MATCH (a:Animal) RETURN a.zona, count(*) AS n"):
    print(fila["a.zona"], fila["n"])
```

En Python una consulta rechazada lanza `RuntimeError`. El servidor MCP
[nopaldb-mcp](https://github.com/Anxious-Mind-Group/nopaldb-mcp) la expone
como la tool `cypher_query`, que además devuelve el NQL que corrió.

## Qué se acepta

Cada fila se comprueba en `nopaldb/tests/cypher_read_only_test.rs`: el NQL es
lo que devuelve `to_nql`, y el test lo ejecuta sobre un grafo pequeño.

| Cypher | NQL |
| --- | --- |
| `MATCH (a:Animal) WHERE a.edad > 3 RETURN a.nombre` | `find a.nombre from (a:Animal) where a.edad > 3` |
| `MATCH (c:Cuidador)-[:CUIDA]->(a) RETURN a.nombre ORDER BY a.nombre` | `find a.nombre from (c:Cuidador)-[:CUIDA]->(a) order by a.nombre` |
| `MATCH (a:Animal) RETURN a.zona, count(*) AS n ORDER BY n DESC` | `find a.zona, count(*) as n from (a:Animal) order by n desc` |
| `MATCH (a:Animal {nombre: 'michi'})-[:JUEGA_CON*1..2]->(b) RETURN b.nombre` | `find b.nombre from (a:Animal {nombre: "michi"})-[:JUEGA_CON]->{1,2}(b)` |
| `MATCH (a:Animal {nombre: 'tom'})-[:JUEGA_CON]-(b) RETURN b.nombre` | `find b.nombre from (a:Animal {nombre: "tom"})-[:JUEGA_CON]-(b)` |
| `MATCH (a:Animal)<-[:CUIDA]-(c) RETURN DISTINCT c.nombre` | `find distinct c.nombre from (a:Animal)<-[:CUIDA]-(c)` |
| `MATCH (c:Cuidador) MATCH (c)-[:CUIDA]->(a) WHERE a.especie = 'ave' RETURN c.nombre, a.nombre` | `find c.nombre, a.nombre from (c:Cuidador), (c)-[:CUIDA]->(a) where a.especie = "ave"` |
| `MATCH (a:Animal) RETURN a.nombre ORDER BY a.edad DESC, a.nombre SKIP 1 LIMIT 2` | `find a.nombre from (a:Animal) order by a.edad desc, a.nombre limit 2 offset 1` |
| `MATCH (a:Animal) WHERE a.especie IN ['ave', 'reptil'] OR a.edad <> 3 RETURN a.nombre` | `find a.nombre from (a:Animal) where (a.especie in ["ave", "reptil"]) or (a.edad != 3)` |
| `MATCH (a:Animal) RETURN min(a.edad) AS menor, max(a.edad) AS mayor, sum(a.edad) AS total` | `find min(a.edad) as menor, max(a.edad) as mayor, sum(a.edad) as total from (a:Animal)` |
| `MATCH (a:Animal WHERE a.zona = 'norte')-[r:JUEGA_CON]->(b) RETURN type(r) AS t, b.nombre` | `find r.type as t, b.nombre from (a:Animal)-[r:JUEGA_CON]->(b) where a.zona = "norte"` |
| `MATCH (a:Animal) WHERE a.edad IS NULL RETURN a.nombre` | `find a.nombre from (a:Animal) where !(a.edad != null)` |
| `MATCH (a:Animal) WHERE a.nombre CONTAINS 'o' AND NOT a.nombre STARTS WITH 'l' RETURN a.nombre` | `find a.nombre from (a:Animal) where (a.nombre contains "o") and !(a.nombre starts with "l")` |
| `MATCH (a:Animal) WHERE a.nombre ENDS WITH 'a' RETURN a.nombre` | `find a.nombre from (a:Animal) where a.nombre ends with "a"` |
| `MATCH (a:Animal) WHERE NOT (:Cuidador)-[:CUIDA]->(a) RETURN a.nombre` | `find a.nombre from (a:Animal) where !(exists((:Cuidador)-[:CUIDA]->(a)))` |
| `MATCH (a:Animal) WHERE EXISTS { (a)<-[:JUEGA_CON]-() } RETURN a.nombre` | `find a.nombre from (a:Animal) where exists((a)<-[:JUEGA_CON]-())` |
| `MATCH (c:Cuidador)-[:CUIDA]->(a) RETURN c.nombre, count(DISTINCT a.zona) AS zonas` | `find c.nombre, count(distinct a.zona) as zonas from (c:Cuidador)-[:CUIDA]->(a)` |
| `MATCH (a:Cuidador) RETURN a, id(a) AS i` | `find all(a), a.id as i from (a:Cuidador)` |

En detalle:

- **Patrones:** un nodo con cero o una etiqueta y un mapa de propiedades
  literales; relaciones `->`, `<-` y `-` sin dirección, con un tipo o una
  unión `:A|B`; largo variable con las dos cotas (`*2`, `*1..3`, `*..3`);
  varios patrones y varios `MATCH`, que comparten variables. Un `WHERE`
  dentro de un patrón se suma al `WHERE` de la consulta.
- **Relaciones distintas (0.11.21):** como en Cypher, un `MATCH` no liga la
  misma relación dos veces. En NQL dos saltos pueden compartir arista, así
  que por cada par de saltos fijos de un `MATCH` que podrían casar la misma
  arista (tipos que se cruzan, o un salto sin tipo) la traducción agrega
  `r1.id <> r2.id`, y nombra `r1`, `r2`, … a las relaciones sin variable
  (un nombre que no aparece en la consulta).
  `MATCH (x)-[:CUIDA]->(m)<-[:CUIDA]-(y)` queda
  `find … from (x)-[r1:CUIDA]->(m)<-[r2:CUIDA]-(y) where r1.id <> r2.id`.
  Los saltos de tipos disjuntos se traducen como antes. Dos cláusulas
  `MATCH` sí pueden ligar la misma relación, como en Cypher. `RETURN *`
  lista solo tus variables (`all(x), all(m), …`). Una variable de relación
  repetida en un `MATCH` es un error.
- **Expresiones:** literales (strings, enteros en cualquier base, flotantes,
  booleanos, `null`, listas), `n.prop`, `= <> < <= > >=`, `AND OR NOT`, `IN`
  con una lista literal, `STARTS WITH`, `ENDS WITH`, `CONTAINS`,
  `+ - * / %`, `IS [NOT] NULL`, y las funciones `count` (también `count(*)`
  y `count(DISTINCT x)`), `sum`, `avg`, `min`, `max`, `id`/`elementId`
  y `type`.
- **Condiciones de patrón:** `WHERE (a)-[:R]->(:L)`, `WHERE NOT (a)-[:R]->()`,
  `EXISTS { (a)-[:R]->() }` (también con `MATCH` dentro) y
  `exists((a)-[:R]->())` pasan a `exists(…)` de NQL: un salto desde una
  variable del `MATCH`, con el otro extremo anónimo.
- **Proyección:** `RETURN [DISTINCT]` con alias `AS` o `*`; `ORDER BY` con
  `ASC`/`DESC`; `SKIP`/`OFFSET` con `LIMIT`. Los agregados agrupan por las
  demás columnas, como en Cypher.

## Qué se rechaza

| Cypher | Por qué |
| --- | --- |
| `CREATE`, `MERGE`, `SET`, `DELETE`, `REMOVE`, `FOREACH`, `LOAD CSV` | solo lectura; las escrituras son `add`, `upsert`, `update`, `delete` de NQL |
| `OPTIONAL MATCH`, `WITH`, `UNWIND`, `UNION`, `CALL` | sin equivalente en NQL por ahora |
| `$param` | sin parámetros; el valor va en la consulta |
| `=~`, `XOR`, `^`, `\|\|` | sin operador en NQL |
| `DISTINCT` en un agregado que no es `count`, `collect`, `size`, `labels`, `coalesce`, `toUpper`, … | sin función en NQL |
| `(n:A:B)`, `(n:!A)`, `(n:%)` | en NopalDB un nodo tiene una etiqueta |
| `p = (a)-->(b)`, `shortestPath(…)` | sin valores de camino; para el más corto NQL tiene `find path(a, b) from (a), (b) where …` |
| `-[*]->`, `-[*0..2]->`, `-[*2..]->`, `-[r*1..2]->` | NQL pide al menos un salto y una cota superior, y no liga la lista de aristas |
| `SKIP` sin `LIMIT`, `SKIP`/`LIMIT` no literales | el `offset` de NQL va con `limit` |
| `RETURN n AS m`, `RETURN n, count(*)` | un nodo entero no lleva alias en NQL; agrupa por sus propiedades |
| `` `un nombre` `` con espacios o símbolos | en NQL los nombres son letras, dígitos y `_` |
| `EXPLAIN`, `PROFILE` | traducir con `to_nql` y correr `explain <nql>` |
| `COUNT { … }`, `COLLECT { … }`; `EXISTS { … }` con `WHERE`, `RETURN` o varios patrones; una condición de patrón de dos saltos o con el otro extremo con nombre | el `exists` de NQL comprueba un salto desde una variable ligada |

## Dónde el resultado difiere de Cypher

- **`RETURN n`** da las columnas de `all(n)`: `n.id`, `n.label` y una por
  propiedad, no un objeto nodo.
- **Nombres de columna** de funciones siguen a NQL: `type(r)` es la columna
  `r.type` e `id(n)` es `n.id`. Con `AS` se nombran.
- **Propiedades ausentes.** NQL usa lógica de dos valores: comparar con una
  propiedad ausente es falso, no `null`. Así, `NOT a.edad = 3` conserva los
  nodos sin `edad`, que Cypher descarta. Para el resultado de Cypher:
  `a.edad IS NOT NULL AND NOT a.edad = 3`.
- **`sum` de enteros** es flotante (`8.0`, no `8`).
- **Relaciones de largo variable** siguen caminos simples en NQL, que no
  pasan dos veces por un nodo; Cypher solo prohíbe usar dos veces una
  relación. En un ciclo `a→b→c→a`, `MATCH (x {n: 'a'})-[*3]->(y)` da `a` en
  Cypher y ninguna fila aquí, y `*1..3` da `b, c` en vez de `b, c, a`. Un
  salto de largo variable y uno fijo del mismo `MATCH` también pueden usar
  aquí la misma arista: NQL no tiene cómo pedir lo contrario.
- **Nodos de clase.** Desde 0.11.5 `(n:Etiqueta)` no admite nodos de clase
  (`NodeKind::Class`, p. ej. un `owl:Class` importado); en NQL se piden con
  `is_class(n)`.
- **Ids** son los de NopalDB (strings UUID), no enteros.
- **`id`, `label`, `type` como nombres de propiedad.** En un mapa de patrón,
  `(n {id: 'x'})` es la propiedad guardada, como en Cypher: se traduce a
  `where prop(n, 'id') = 'x'` y pide una variable en ese nodo o relación
  (0.11.16). Fuera del mapa, `n.id` es el id de NopalDB y `n.label` la
  etiqueta, como en NQL; en NQL la propiedad guardada es `prop(n, 'id')`.

Los null se ordenan como en Cypher: al final con `ASC`, al principio con
`DESC`.

## Cobertura

Contado antes de las condiciones de patrón (0.11.15): de las 994 consultas de lectura del TCK de openCypher 2024.3 que empiezan
con `MATCH`, 237 se traducen y 231 de ellas corren en NQL. Las otras seis
fallan con un error de NQL, por ejemplo un agregado en `ORDER BY` que no es
columna. Los rechazos más comunes son `WITH` (284 consultas) y las variables
de camino (193). Es un corpus de sintaxis: dice qué formas de consulta
pasan, no que las filas coincidan con las de Cypher (eso lo comprueban los
tests de arriba).
