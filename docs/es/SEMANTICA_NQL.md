# Semántica de NQL

> English: [docs/NQL_SEMANTICS.md](../NQL_SEMANTICS.md). Sintaxis y lista completa de cláusulas: [referencia NQL](NQL_REFERENCIA.md).

Esta página dice qué **significa** una consulta NQL: qué produce un patrón, qué filas ordena una búsqueda, en qué orden se aplican las cláusulas y qué tiene que preservar toda optimización. Los ejecutores y las optimizaciones pueden cambiar; estos contratos no. Cada uno cita los tests que lo comprueban. Un cambio que rompe uno de esos tests cambia el significado de las consultas: es un cambio incompatible, no una optimización.

## 1. Modelo de datos: las filas son vinculaciones, una por camino

Un patrón `(a:L1)-[r:T]->(b:L2)` produce una **vinculación** por cada coincidencia. Una vinculación es una fila que asigna a cada variable un nodo o una arista. Las filas forman un **multiconjunto** (bag), no un conjunto:

- Dos caminos distintos dan dos filas, aunque terminen en el mismo nodo. `c1 -MENTIONS-> e1 -RELATED-> f` y `c1 -MENTIONS-> e2 -RELATED-> f` son dos filas `(c1, f)`.
- Las aristas paralelas dan una fila cada una.
- Dos variables de un patrón pueden ligar la misma arista: un patrón casa aristas, no aristas distintas. `(a)-[:T]->(m)<-[:T]-(z)` da una fila con `a` y `z` en el mismo nodo por la misma arista, así que un nodo con tres aristas `T` hacia `m` se empareja consigo mismo 3 × 3 = 9 veces. Para emparejar nodos distintos escribe `where a.name < z.name` (o `a.id < z.id`), que además deja cada par sin orden una sola vez. Eso vale para los saltos fijos de un patrón y para los patrones de un `from`. Un salto cuantificado (`-[:T]->{1,3}`) es distinto: sigue caminos simples, que nunca pasan dos veces por un nodo, así que tampoco usan dos veces una arista. Cypher no liga una relación dos veces en un `MATCH`; el traductor de Cypher agrega `r1.id <> r2.id` para eso (#545, `docs/CYPHER.md`). Lo prueban `nql_pattern_properties_test::shared_node_two_hops_match_brute_force` y `parallel_edges_into_a_shared_node_count_every_pair_of_edges`.
- `distinct` quita filas **proyectadas** repetidas. Compara las columnas del `find`, no los nodos que hay detrás.
- Una fila tiene exactamente las columnas del `find` (desde 0.10.3, #331): el alias cuando lo hay (`find n.nombre as j` es solo la columna `j`), `var.id`, `var.label` y cada propiedad con `all(var)`, todas las claves con `*`. Hasta 0.10.2 una propiedad con alias conservaba también su clave original, `group by` y los algoritmos por nodo añadían `n.id`, y `all(n)` en una consulta de un solo nodo daba filas vacías. Lo prueba `nql_projection_columns_test`.
- El esquema (nombres, orden, columnas de `*`) sale del `find`, no de la ruta que ejecuta la consulta (#335): una columna por proyección en su orden, con el alias o el texto de la expresión como nombre (`count(*)`, `degree(n)`), `*` expandido a `var.id`, `var.label` y las propiedades ordenadas; un nombre repetido, una columna fuera del `group by` y un agregado en `order by` que no se proyecta son errores. Hasta 0.10.3 `count(*)` era la columna `count`, `group by` reordenaba las columnas, y un alias repetido o una columna sin agrupar se perdían sin error. Lo prueba `nql_result_schema_test`, que compara las columnas con y sin índice y con `at timestamp`.
- La aritmética (`+ - * / %`, menos unario) y la negación (`not`, `!`) significan lo mismo en toda cláusula y por toda ruta (#269): una sola definición de los operadores (`executor::value_ops`) para condiciones, `having`, columnas calculadas, `order by` y `set`. Los enteros siguen enteros (`7 / 2` es `3`); el desbordamiento o la división entre cero son errores con nombre; los números se comparan por valor (`3 = 3.0`); `not` es de dos valores. Una columna calculada (`r.p * 2 as d`) se evalúa una vez a partir de sus hojas, después de que la ruta las da. Hasta 0.10.4 eran un error de parseo, porque casi todos los evaluadores leían `!(…)` como verdadero y la aritmética como sin valor. Lo prueba `nql_arithmetic_test`, también con y sin índice y con `at timestamp`.
- Varios patrones en el `from` se unen por sus variables comunes; los que no comparten ninguna dan el producto cruzado, por cualquier ruta (#345). Hasta 0.10.4 un `from` de patrones de un solo nodo tomaba la ruta de un nodo, que lee solo el primer patrón: `from (a:X), (b:Y)` daba las filas de `a` con `b` vacío, y `count(*)` contaba `a`. Lo prueba `nql_disconnected_patterns_test`, también con índice y con `at timestamp`.
- Las agregaciones sobre varios patrones y sobre un patrón de varios saltos agregan las filas de la unión que cumplen el `where` (#362), con la semántica de la agregación de un salto, que es la de SQL: `count(*)` cuenta filas, `count(x)` los valores presentes, `sum` y `avg` los números (`avg` sin ninguno es nulo), `min` y `max` comparan como el `order by` y sin valores son nulos. Los grupos salen en el orden en que aparecen por primera vez; `limit` cuenta grupos, así que la unión no se corta antes, y aplica `Graph::max_join_rows`. Hasta 0.10.9 las dos eran errores con nombre. Desde 0.11.21 (#549), un patrón de varios saltos cuyo último salto es fijo, en una consulta sin `path(a, b)`, suma a su grupo cada camino que cumple el `where` mientras expande, y no lo guarda: cada grupo lleva un valor en curso por agregación (una cuenta, una suma, el mejor valor hasta ahí; `count(distinct x)`, los valores distintos), así que la memoria crece con los grupos, no con los caminos, salvo en una cadena que se lee como unión (#551), que guarda sus dos mitades. Con el último salto cuantificado, con `path(a, b)` o con varios patrones, los caminos se guardan y pasan por los mismos valores en curso. Las filas, su orden y los errores son los de guardar los caminos: una agregación que solo lee el `having` falla solo si el `and`/`or` del `having` llega a ella. Lo prueba `nql_pattern_aggregations_test`, también con índice, con la unión reordenada y con `at timestamp`, y `nql_pattern_aggregation_stream_test`, contra los caminos enumerados en Rust y contra la misma consulta con el último salto cuantificado, que sí los guarda.
- La agregación tiene una sola semántica por todos los caminos, incluido el de nodos (#364): la misma pregunta sobre las mismas filas da los mismos valores y los mismos grupos en el mismo orden, sea cual sea la forma del `from`. Sin `order by` los grupos salen en el orden en que aparecen por primera vez, y una clave es su valor (un número sigue siendo número; una clave que falta es un grupo `null`). Hasta 0.10.10 el camino de nodos contaba todos los nodos en `count(x)`, dividía `avg(x)` entre todos, fallaba en `min`/`max` sin valores, solo aceptaba una propiedad como argumento y ordenaba los grupos por el texto de la clave (`10` antes que `9`), con las claves como texto; el camino de un salto dejaba indefinido el orden de los grupos. Sin filas, los agregados sin claves dan una fila (`count` 0, `sum` 0, los demás nulos) y con claves ninguna, por todos los caminos; hasta 0.11.19 el camino de un salto no daba ninguna fila sin claves. Lo prueba `nql_aggregation_semantics_test`, que hace cada pregunta por los tres caminos (`no_rows_give_one_row_without_keys_by_every_path` suma dos saltos).
- Un literal de texto vale lo que dice con sus escapes interpretados (#372): `\"`, `\'`, `\\`, `\n`, `\r` y `\t`, los que acepta la gramática, en propiedades, `where`, `set` y las opciones y rutas de `export`. Hasta 0.10.11 el parser solo quitaba las comillas y el valor se quedaba con la barra. Lo prueba `nql_string_escapes_test`.
- La unión de varios patrones aplica cada parte del `where` en cuanto sus variables están ligadas, nunca antes (#349): una parte que lee una variable de un patrón posterior la espera, así que una variable sin ligar nunca se lee como `false` antes de tiempo. Las filas son las mismas que filtrando el producto entero al final; las que cumplen el `where` cuentan para `Graph::max_join_rows`, y al pasarlo la consulta es un error con nombre. Una unión por hash (una variable común, o una igualdad con un lado en cada patrón) da las mismas filas en el mismo orden que el ciclo anidado: la clave solo agrupa, cada par del grupo pasa igual por el `where`, los números se agrupan por su valor (`3 = 3.0`, `0 = -0.0`), y todo `NaN` va a un mismo grupo. Hasta 0.11.19 un `NaN`, que `=` daba por igual a cualquier entero, devolvía la unión al ciclo anidado. Cuando los patrones se unen en otro orden (uno sin relación con los anteriores espera), las filas se rearman y se ordenan en la secuencia del ciclo anidado sobre el orden del `from`, caminos incluidos. Lo prueba `nql_join_limits_test`. Desde 0.11.21 (#551), un patrón de dos saltos fijos `(a)-[e]-(m)-[f]-(b)` cuyo `and` raíz tiene una igualdad entre un lado que lee `a` o `e` y otro que lee `f` o `b` (`b.n = a.n + 1`) se lee como los dos patrones `(a)-[e]-(m), (m)-[f]-(b)` unidos por hash en `m` y esa igualdad: primero los caminos `(a)-[e]-(m)`, después `(m)-[f]-(b)` desde cada `m` al que llegan, una vez. Las filas, su orden y los errores son los de expandir la cadena. A diferencia de la unión de varios patrones no tiene `Graph::max_join_rows`, una clave que falla agrupa solo por `m`, y un nodo de en medio sin variable recibe una que nunca llega a las filas. Guarda los caminos `(a)-[e]-(m)` y los `(m)-[f]-(b)` de cada `m` al que llega, así que su memoria crece con las aristas que lee, también cuando agrega. Se expanden las cadenas con un cuantificador, con tres saltos o más, con una variable repetida, con `path(a, b)`, funciones de camino, búsquedas o `return`. `explain` lo muestra como *Chain join*. Lo prueba `nql_chain_join_test`, contra la misma consulta con la igualdad escrita `(…) = true`, que se expande, y contra los caminos enumerados en Rust.
- Solo `count`, `sum`, `avg`, `min`, `max` y `group by` juntan filas. Un algoritmo por nodo (`degree(n)`, `pagerank(n)`, `community(n)`…) da una fila por nodo (desde 0.10.3, #336; hasta 0.10.2 `find degree(n)` daba una fila para todo el grafo, y con una propiedad agrupaba por ella). Lo prueba `nql_algorithm_rows_test`.
- Un *conjunto de nodos*, donde cada nodo aparece una vez a su profundidad mínima, es otra operación: `Graph.neighborhood(...)` / `Graph::neighborhood`. NQL no convierte caminos en vecindad de forma implícita.
- Una semilla sin expansiones válidas no produce filas. Los patrones son *inner joins*; no hay `OPTIONAL`.

Lo comprueban: `nql_two_hops_test::k_bounds_the_seeds_and_limit_the_expanded_rows` (una fila por camino, `distinct` deduplica), `nql_pattern_properties_test::two_hops_with_predicates_match_brute_force` (el multiconjunto de caminos es igual a una enumeración por fuerza bruta).

## 2. Búsqueda: universo, restricciones de semilla y de expansión

`hybrid(v, …)` y `similar_to(v, …)` en el `where` ordenan los nodos de `v` y siembran el patrón desde ellos. El ranking se calcula **dentro de un universo**:

```text
TopK( Filtro(nodos de v, restricciones de semilla), consulta )   -- lo que calcula NQL
Filtro( TopK(nodos de v, consulta), restricciones de semilla )   -- lo que no calcula
```

No son equivalentes. La primera da `k` resultados dentro del filtro siempre que existan suficientes. La segunda puede dar menos, o ninguno.

- **Restricciones de semilla**: definen el universo.
  - la etiqueta de `v`;
  - las igualdades y listas `in` sobre `v` en el `and` raíz del `where` (`v.tenant = "t7"`, `v.kind in ["a", "b"]`, `v.id = "…"`, `v.id in […]`);
  - las propiedades inline del nodo `v`;
  - `in_community(v, key[, via = "T"])`: los miembros de una comunidad materializada, o los nodos con una arista `T` hacia uno de ellos. Es el mismo universo, como conjunto, que el patrón explícito por `IN_COMMUNITY`.
  - desde #384, **los demás patrones del `from`** que llegan a `v`, directo o por variables que comparten entre ellos, con las partes del `and` raíz cuyas variables están todas en ellos y que leen una variable distinta de `v`: `v` tiene que tener una fila de esos patrones que cumpla esas partes. Los predicados que solo leen `v` siguen las reglas de esta lista (un rango sobre `v` sigue filtrando las filas; no pasa al universo porque otro patrón mencione `v`). Los patrones que se unen al primero por otra variable son restricciones de expansión.

  `score(v)`, `rank(v)` y los scores crudos se calculan en ese universo.
- **Restricciones de expansión**: predicados sobre las otras variables del patrón (`e.kind = "lugar"`). Filtran las filas expandidas y **nunca cambian qué semillas elige la búsqueda**: `k` cuenta semillas. Una semilla cuyas expansiones fallan todas no produce filas, así que una consulta puede devolver menos de `k` semillas.
- Todo lo demás se aplica a las filas de la búsqueda y nunca amplía el universo: rangos, `!=`, `not in`, `null`, funciones, predicados sobre otras variables y condiciones bajo `or`.
- `k = N` acota las semillas. En un patrón, `LIMIT` acota las filas expandidas. Sin `k`, una consulta de un nodo usa su `LIMIT` y un patrón usa 10.
- La búsqueda tiene que ser una condición del `and` raíz. Bajo `or` o una negación da error.
- **Con varios patrones, el primero expande desde las semillas y los demás restringen dónde se busca** (#384). `v` tiene que ser el primer nodo del primer patrón. Las filas son la unión de todos los patrones, como sin búsqueda, en el orden de las semillas. Por eso el orden de los patrones importa cuando hay búsqueda, y la misma forma escrita como un patrón o como dos puede dar otras semillas:

  ```text
  from (r:Receta)-[:USA]->(i:Ingrediente) where similar_to(r, …, k = 5) and i.temporada = "invierno"
      -- las 5 recetas más cercanas; las que no usan un ingrediente de invierno no dan filas
  from (r:Receta), (r)-[:USA]->(i:Ingrediente) where similar_to(r, …, k = 5) and i.temporada = "invierno"
      -- las 5 recetas más cercanas entre las que usan un ingrediente de invierno
  ```

Lo comprueban:
- `nql_where_candidates_test::hybrid_returns_k_rows_inside_the_tenant`, `similar_to_returns_the_exact_top_k_inside_the_tenant`, `ids_are_the_universe_and_intersect`, `residual_predicates_still_filter_and_are_never_widened`, `a_search_must_be_a_root_conjunct` y `a_seeded_pattern_pushes_on_the_seed`;
- `nql_vector_literal_test::explicit_k_wins_over_limit_and_limit_still_caps_rows`;
- `nql_parens_and_literals_test::hybrid_and_a_parenthesised_or`;
- `nql_in_community_test::the_universe_equals_the_explicit_pattern_as_a_set` e `in_community_intersects_with_id_lists`;
- `candidate_set_test` (el universo de `search_hybrid(candidates=…)`);
- `nql_search_several_patterns_test` (los demás patrones del `from` como universo: fuerza bruta, `|semillas| = min(k, |universo|)`, un patrón contra dos, los predicados solo sobre `v`, patrones que no llegan a `v`, el mismo conjunto que `in_community`, orden de semillas con la unión reordenada, agregaciones).

## 3. Orden de evaluación

Una consulta se evalúa como si siguiera este orden:

1. **Semillas**: la búsqueda (dentro de su universo) o el recorrido del primer nodo del patrón.
2. **Expansión**: los saltos del patrón, con dirección, tipo de arista y propiedades inline de nodos y aristas.
3. **`where`**: la condición entera, sobre cada fila.
4. **Proyección** de las columnas del `find`, con `score(...)` pegado a la fila de su semilla.
5. **`distinct`**.
6. **`order by`**. Sin él, las filas conservan el orden de las semillas: primero la mejor, en una búsqueda.
7. **`limit` / `offset`**, que cuentan filas después de `distinct`.

Un ejecutor puede adelantar pasos cuando eso no puede cambiar el resultado. Por ejemplo, aplica las conjunciones del `where` al expandir (contrato 5b), o deja de leer antes cuando hay `limit` y no hay ni `distinct` ni `order by`.

**Errores.** El orden en que se evalúan las conjunciones del `where` no está especificado, como en SQL. Una conjunción puede fallar (`p.x / 0`, un desbordamiento, `"3" + 1`), y eso es un error con nombre. Lo que se garantiza:

- Si al evaluar el `and` de primer nivel de cada fila de izquierda a derecha, parando en la primera conjunción falsa, no se llega a ningún fallo, la consulta no falla.
- Si una fila tiene una conjunción que falla y ninguna falsa, la consulta falla, salvo que deje de leer antes de esa fila (un `limit` sin `distinct` ni `order by`, como arriba).
- Si cada fila que llega a un fallo de izquierda a derecha tiene además una conjunción falsa, la consulta puede fallar o dar las filas que pasan: un ejecutor que aplica primero la conjunción falsa descarta la fila antes del fallo. Así, una optimización puede hacer desaparecer un error, nunca aparecer.

Lo prueban `nql_pattern_properties_test::errors_never_appear_where_left_to_right_succeeds`, que calcula los tres resultados por fila sobre una cadena, dos patrones y tres, y `a_deferred_failure_does_not_shorten_limit`.

Qué es exacto y qué es aproximado se informa, no se oculta. `search_hybrid_explain` y las columnas de explicación dicen qué rama vectorial corrió (`exact_over_allowed`, `exact_index`, `hnsw_filtered`, `label_checked`, `unfiltered`) y si fue exacta (`vector_exact`). Ver [HYBRID_SEARCH.md § How the vector path applies the filter](../HYBRID_SEARCH.md#how-the-vector-path-applies-the-filter).

Lo comprueban:
- `nql_pattern_expansion_test::one_hop_distinct_then_limit` y `single_node_distinct_then_limit` (`limit` después de `distinct`);
- `p2_order_by_non_projected_test` (`order by` antes de `limit`);
- `nql_two_hops_test::hybrid_two_hops_equals_search_hybrid_plus_expansion` (el orden de semillas y los scores viajan con las filas).

## 4. Un patrón, un significado

La dirección, el tipo de arista, las propiedades inline y la multiplicidad significan lo mismo en todos los sitios donde aparece un patrón: lectura y escritura, uno o varios saltos, con o sin búsqueda.

- `->` sigue las aristas salientes, `<-` las entrantes y `<->` ambas, igual que `-[:T]-` y `--`. `(a)-[:T]->(b)` y `(b)<-[:T]-(a)` describen las mismas aristas y dan las mismas filas. Puntas encontradas (`->[]<-`, `->[]-`, `-[]<-`) son error de parseo.
- `add` crea cada arista en el sentido de su flecha: `(a)<-[:T]-(b)` crea b → a. Un patrón sin un solo sentido (`-[:T]-`, `<-[:T]->`) es error en `add`.
- `-[:T {w: 1}]->` solo deja las aristas cuyo `w` vale 1. `(b {x: 2})` solo deja los nodos cuyo `x` vale 2.
- `delete` y `update` con patrón cambian exactamente las aristas (o sus extremos) que devuelve `find` con el mismo patrón. Admiten un salto. Un patrón más largo o un cuantificador es un error.

Lo comprueban:
- `nql_pattern_properties_test::direction_is_symmetric` y `delete_with_a_pattern_deletes_what_find_returns`;
- `nql_pattern_expansion_test::one_hop_honours_the_direction`, `two_hops_honour_inline_edge_properties` y `write_patterns_honour_direction_and_inline_properties`.

## 5. Contrato de corrección: lo que toda optimización preserva

a. **Seguridad del filtro.** Toda fila cumple el `where` entero, y ningún resultado de una búsqueda queda fuera de su universo, con cualquier selectividad.
b. **Invariancia del empuje y de la poda.** Adelantar un predicado cambia el coste, nunca las filas ni su multiplicidad. Eso incluye empujarlo al universo de una búsqueda (restricciones de semilla), aplicarlo al expandir (restricciones de expansión) y usarlo como clave de una unión. Lo único que puede cambiar es si la consulta falla, y solo en un sentido: puede descartar una fila antes de que llegue a una conjunción que falla, nunca hacer fallar una consulta que de izquierda a derecha termina bien (sección 3, *Errores*). Desde 0.11.20, la unión de varios patrones cumple esto: una parte del `where` que falla en un par no lo descarta, solo una falsa, y el `where` completo, que se vuelve a aplicar al final, da el error si la fila llega a él; una clave de unión que falla devuelve la unión al ciclo anidado. Hasta 0.11.19 el primer fallo era la respuesta, también con filas que descarta una parte que espera a un patrón posterior. Desde 0.11.21, un patrón de varios saltos evalúa las conjunciones de varias variables (`c.seq = b.seq + 1`, `r1.w < r2.w`), y las de una variable con aritmética o `not`, en el salto fijo que liga la última de sus variables, con la misma regla: ahí solo una conjunción falsa descarta el camino. Esperan al `where` final la conjunción con una función, `exists`, una búsqueda o `path.*`, la que termina de ligar un salto con cuantificador y la que tiene variables de otro patrón del `from`. `explain` las lista en *Expansion filters* (`at c: …`). El contador `bindings_examined` de `profile` cuenta los caminos que llegan al `where` final, así que baja cuando estas conjunciones podan.
c. **Exactitud cuando se promete.** Una rama que se declara exacta devuelve el mismo top-k que la fuerza bruta sobre el universo. Una rama aproximada lo dice.
d. **Simetría de la dirección.** Ver el contrato 4.
e. **Nada en silencio.** Lo que NQL no evalúa es un error con nombre, nunca una condición que pasa o falla sin avisar. Eso incluye una búsqueda bajo `or` o `not`, una expresión que un evaluador no sabe calcular y un patrón de escritura de más de un salto. La aritmética `+ - * / %` y la negación `!` / `not` estuvieron en esta lista hasta 0.10.4 (hasta 0.8.2 se descartaban: `x * 2 = 6` se ejecutaba como `x = 6`); desde [#269](https://github.com/sharop/nopaldb/issues/269) se evalúan.

   Desde 0.9.4 también: una propiedad, variable o literal suelto como condición de `where`/`having` es un error con nombre (escribe `p.activo = true`, no `p.activo`); un alias de la proyección en `where`/`having` vale por su expresión (`find degree(n) as dg … where dg > 1`), salvo que se llame como una variable del patrón; un extremo anónimo nunca toma un nombre del patrón; una variable repetida tiene que ser el mismo nodo (`(a)-[:F]->(b)-[:F]->(a)` son los ciclos de 2, `(a)-[:F]->(a)` los self-loops); una opción desconocida de `export` es un error que lista las válidas; `sketch` / `commit` por `execute_statement` son un error. Hasta 0.9.3 cada uno daba filas equivocadas, o una respuesta OK, sin error.

   Desde 0.10.3 también: una función que NQL no conoce es un error con nombre en toda cláusula, incluidos `delete`/`update` y `explain` (`id(n)` remite a `n.id`), y los nombres de las funciones conocidas no distinguen mayúsculas (`COUNT(*)` es `count(*)`). Hasta 0.10.2 una función desconocida, o una conocida escrita con otras mayúsculas, se descartaba: su columna desaparecía, `where foo(n)` dejaba pasar todas las filas, `order by foo(n)` no hacía nada. El valor de `update … set var.prop = <valor>` debe ser un literal (#330): hasta 0.10.2 `set n.x = n.nombre` respondía OK y no actualizaba nada.
f. **El viaje en el tiempo lee un grafo pasado.** `find … at timestamp <ts>` (desde 0.10.2, #298) responde lo que la misma consulta sin la cláusula habría respondido sobre el grafo válido en `ts`: cada nodo y arista en la versión válida entonces, nada de lo creado después, lo borrado todavía presente. En el último commit, o después, es el estado actual. Cuando el grafo en `ts` no se conoce entero es `HistoryUnavailable`, nunca una respuesta parcial: `ts` bajo el horizonte del GC, o bajo el suelo de historia de datos escritos sin versión antes de 0.10.1. Las funciones que leen datos sin historia (`similar_to`, `hybrid`, `in_community`, los scores de búsqueda, `has_embedding` y las funciones de embeddings de caminos y patrones) son un error con nombre con `at timestamp`.

Lo comprueban:
- (a) `nql_where_candidates_test::residual_predicates_still_filter_and_are_never_widened`, `candidate_set_test::results_lie_in_the_set_and_fill_k_when_the_set_allows` (test de propiedades), `hybrid_selective_filter_test`;
- (b) `nql_pattern_properties_test::two_hops_with_predicates_match_brute_force`, `shared_node_two_hops_match_brute_force` (dos saltos por un nodo compartido, como cadena y como dos patrones, con enteros y decimales del mismo valor), `errors_never_appear_where_left_to_right_succeeds`, `a_join_key_that_fails_on_rows_the_where_drops_is_not_an_error` y `partitioning_the_where_adds_up` (las filas sin filtro son las de `P` más las de su complemento, el oráculo de partición de consultas), `nql_pattern_expansion_test::explain_names_the_expansion_filters`;
- (c) `knn_exact_test::exact_matches_brute_force_reference`, `nql_where_candidates_test::similar_to_returns_the_exact_top_k_inside_the_tenant` y el test unitario `graph::hybrid::tests::allowed_set_over_1024_small_for_its_index_ranks_exactly`;
- (d) el contrato 4;
- (e) `nql_arithmetic_test::overflow_and_division_by_zero_are_named_errors`, `nql_where_candidates_test::a_search_must_be_a_root_conjunct`, `nql_unknown_functions_test::an_unknown_function_is_a_named_error_in_every_clause`, `nql_unknown_functions_test::writes_with_an_unknown_function_are_errors_and_change_nothing`, `nql_unknown_functions_test::known_functions_are_matched_without_case`, `nql_update_set_values_test::a_value_it_cannot_evaluate_is_an_error_and_writes_nothing`;
- (f) `mvcc_stamp_model_proptest` (un patrón de nodos y uno de aristas en cada timestamp contra un modelo de fuerza bruta, también tras reabrir), `nql_at_timestamp_test::en_el_ultimo_commit_es_el_presente`, `nql_at_timestamp_test::bajo_el_horizonte_del_gc`, `nql_at_timestamp_test::bajo_el_suelo_de_una_base_adoptada`, `nql_at_timestamp_test::funciones_sin_historia_rechazadas`.

## Universo de la sentencia

Desde 0.11.16 ([#494](https://github.com/sharop/nopaldb/issues/494)), una consulta puede correr dentro de una parte del grafo: un conjunto de nodos (`within`) y un filtro de aristas (por ids, o por una propiedad en un conjunto de valores). Python: `execute_nql(query, within=[ids], edge_ids=[ids], edge_where={"clave": [valores]})`. Rust: `Graph::execute_statement_scoped(nql, &QueryScope { within, edge_filter })`. No es el universo de búsqueda de la sección 2, que solo acota dónde ordenan `hybrid`/`similar_to`.

- La consulta responde lo que respondería sobre el grafo del que se borraron los nodos fuera de `within` y las aristas que no pasan el filtro o tienen un extremo fuera de `within`.
- Vale para los nodos de cada patrón del `from`, con salto o sin él (un nodo fuera de `within` no aparece en ningún lado, tampoco por los caminos rápidos por id o por índice), para los saltos (uno, varios, cuantificados, varios patrones, agregados), para `exists(…)`/`not exists(…)` (`not exists` quiere decir «ninguno dentro del universo») y para `path(a, b)`/`shortestPath(a, b)` entre variables, que reciben el mismo `within` y filtro que `shortest_path`.
- Una lista vacía no deja pasar nada; sin argumento (`None`) no se restringe. Un filtro de aristas solo oculta aristas, no nodos.
- `explain` muestra una línea `Statement universe: N nodes; …` con el tamaño del conjunto y las condiciones de arista, sin sus valores.
- Con `at timestamp` el universo se aplica al grafo del pasado, que conserva los ids.
- Desde 0.11.17, los **algoritmos** corren sobre el universo, no sobre el grafo entero: `degree`, `pagerank`, `betweenness`, `clustering`, `community`, `community_fast`, `leiden`, `constraint` y `effective_size`, en la proyección, el `where`, un salto y un agregado. Cada uno da lo que da sobre el subgrafo. Las particiones de comunidades en caché son del grafo entero, así que una consulta con universo no las lee ni las escribe.
- Desde 0.11.17, **`similar_to` e `hybrid`** calculan su top-k dentro de `within`, así que `k` se llena con el universo; `score`, `rank`, `text_score` y `vector_score` salen de esa búsqueda, y `has_embedding` lee solo su nodo. Un nodo de referencia dado por nombre fuera de `within` no se encuentra. `similar_to` da lo que da sobre el subgrafo. `hybrid` es la excepción a «como sobre el subgrafo»: su BM25 usa las estadísticas del índice full-text entero, así que da lo que da `search_hybrid` con `candidates = within`, y `text_score` (a veces el orden) difiere de un grafo que solo tiene esos documentos. Un filtro de aristas no cambia una búsqueda, que ordena nodos.
- `explain` agrega `Algorithms: computed over the statement universe` y `Search: top-k computed inside the universe's nodes` cuando aplican.
- Dan un error que nombra la parte, nunca un resultado que ignore el universo: las escrituras (`add`, `update`, `delete`, `upsert`) y las sentencias de índices; `in_community`, `knn_nodes`, `embedding_similarity`, el `shortestPath("…", "…")` con literales, la ontología (`instanceOf`, `subClassOf` y sus formas de camino) y las funciones de embeddings de caminos y patrones. Leen o escriben fuera del universo.

Lo prueba `nql_universe_test` (un proptest contra el subgrafo con los mismos ids, en todos los caminos de ejecución; un grafo sembrado a escala; el grafo entero como universo; conjuntos vacíos; `path` contra `shortest_path_between`; los errores; `explain`; `at timestamp`; desde 0.11.17 cada algoritmo contra el subgrafo, las comunidades como particiones, en un proptest y a escala; la caché de comunidades; `similar_to` contra el subgrafo con `k` lleno; `hybrid` contra `search_hybrid` con `candidates`; un nodo de referencia fuera; una búsqueda con otro patrón).

## Claves reservadas

Desde 0.11.16 ([#495](https://github.com/sharop/nopaldb/issues/495)), `id` y `label` en un nodo, e `id`, `type` y `edge_type` en una relación, significan lo mismo en toda la consulta: el id, la etiqueta y el tipo del sistema.

- `n.id`, `n.label`, `r.type` y `r.edge_type` leen los valores del sistema en la proyección, `where`, `group by`, `order by`, `set` y `explain`, nunca una propiedad guardada con ese nombre.
- `prop(n, 'label')` lee la propiedad guardada `label`, también en la proyección, `where`, `group by`, `order by`, `update`/`delete` y dentro de `set`. Su columna es `prop(n, 'label')`, con cualquier tipo de comillas. Para una clave no reservada es lo mismo que `n.clave`. Un índice sobre la propiedad guardada sirve a `prop(n, 'label') = …`; `n.label = …` nunca va a él.
- `all(n)` y `*` dan los valores del sistema en `n.id` y `n.label` (`r.id`, `r.type`), y una propiedad guardada con nombre reservado en la columna `prop(n, 'label')`. Hasta 0.11.15 el valor guardado pisaba `n.id` y `n.label` sin avisar.
- En línea, una clave reservada es un error en `find`, `update`, `delete`, `explain` y `exists(…)`: `(n {label: 'x'})` leía la propiedad guardada mientras `n.label` leía la etiqueta. El mensaje indica `where prop(n, 'label') = …`. No pasó a leer el valor del sistema porque una consulta que hoy funciona devolvería 0 filas sin avisar. Las claves en línea no reservadas no cambian, y el conjunto depende del tipo: `(n:Doc {type: 'pdf'})` y `-[r {label: 'x'}]->` son propiedades comunes.
- `add` y `upsert` escriben su literal, así que ahí una clave reservada se guarda como propiedad; un `upsert` cuya clave es un índice único sobre una propiedad `id` sigue funcionando.
- Cypher: `{id: 'x'}` en un mapa de patrón se traduce a `where prop(n, 'id') = 'x'`, que es lo que significa en Cypher; sin variable es un error que la pide.

- Escribir una propiedad con nombre reservado da un aviso, una vez por clave y por operación (una llamada, un lote, una carga de `BulkLoader`, una transacción, una sentencia NQL, un `upsert_many`, un import RDF), nunca una vez por nodo. Desde Rust es un `log::warn!`. Desde Python además es un `UserWarning`, emitido antes de escribir, así que con `-W error` no se escribe nada; la excepción son los imports RDF: sus claves se conocen solo al analizar el documento, así que dan el log y una entrada en `report.warnings`, no un `UserWarning`. Sale cuando la escritura nombra la clave: una propiedad que recibe un alta o un upsert, o el destino de un `set`. Un `update` que cambia otra propiedad de un nodo que ya tiene `id` no avisa.

Lo prueban `nql_reserved_keys_test`, `reserved_key_warnings_test` y `cypher_read_only_test::reserved_keys_in_a_pattern_map_read_the_property`.

## Comparaciones y valores

Comportamiento actual, fijado por los tests:

- Una comparación sobre una propiedad que el nodo no tiene es **falsa**, también con `!=`. `r.p != 3` no devuelve los nodos sin `p`.
- `= null` no encuentra nada, ni siquiera los nodos sin la propiedad.
- `=` compara los números por su valor desde [#269](https://github.com/sharop/nopaldb/issues/269): `3 = 3.0` es verdadero, en condiciones y en claves de unión. `"3"` no es `3`. `<`, `>`, `<=` y `>=` también comparan enteros y decimales por su valor. La comparación es exacta (#539): `9007199254740993` (2^53 + 1) es mayor que `9007199254740992.0`; hasta 0.11.19 el entero se redondeaba antes a decimal y los dos salían iguales. Un `NaN` (NQL no puede producirlo, `0.0 / 0` es un error, pero puede guardarse por la API o en una importación) solo es igual a otro `NaN` y es mayor que todo número, como en PostgreSQL (#538); `order by` lo pone al final. Hasta 0.11.19 salía igual a todo entero, así que el orden no era total y un `order by` sobre una mezcla podía ponerlo en cualquier lugar. Lo prueban `nql_pattern_properties_test::consecutive_values_through_a_shared_node`, `nql_number_order_test` y `property_value_order_test`, que compara el orden con una referencia exacta y comprueba que es total.
- Toda forma de escribir una igualdad es ese `=` ([#540](https://github.com/sharop/nopaldb/issues/540)): `where x = 3`, `where 3 = x`, `where x in [3]`, el mapa en línea `{x: 3}` de un nodo o de una arista (lecturas, `update`, `delete`, `exists(…)`), el universo de una búsqueda (`similar_to(…) and x = 3`), los índices de igualdad y únicos y la clave de `upsert`. Así `x = 3` encuentra los nodos con `3.0`, `{x: 0}` los que tienen `-0.0` y `{x: [1, 2]}` los que tienen `[1.0, 2.0]`, con índice o sin él. Un índice único admite un nodo por valor: `3.0` junto a `3` es un duplicado. Una base escrita antes de 0.11.20 puede tener los dos bajo un índice único; abre, la auditoría los registra en el log, `Graph::unique_index_duplicates` los lista y los duplicados nuevos se rechazan. Hasta 0.11.19 esas formas comparaban por tipo, y la respuesta dependía de los datos (`x = 3` perdía `3.0` solo si algún nodo tenía `3`) y del índice (uno btree comparaba por valor; uno hash y el recorrido, por tipo); `update` y `delete` con `{x: 3}` no tocaban los nodos con `3.0`, y `upsert` con la clave `3` creaba un nodo junto al que tenía `3.0`. Lo prueban `nql_equality_by_value_test`, que compara cada forma por todos los caminos, sin índice, con hash y con btree, contra fuerza bruta, y `nql_equality_by_value_search_test`.
- Los números negativos son literales: `-5`, `-2.5`, en `where`, `set`, listas y argumentos de función.
- `and` liga más que `or`, y los paréntesis agrupan: `a and (b or c)`.
- `exists(P)` se cumple exactamente para los nodos que devuelve `find distinct a from P`, y `not exists(P)` para el resto de los nodos de la variable, incluidos los que no tienen aristas; igual en todos los caminos de ejecución y con `at timestamp` (`nql_exists_test::exists_is_distinct_find_over_the_pattern`, `nql_exists_test::exists_in_patterns_and_aggregates`, `nql_exists_test::exists_reads_the_graph_at_the_timestamp`). Una forma que no es un salto desde una variable ligada es un error, nunca un resultado vacío (`nql_exists_test::shapes_outside_the_first_version_are_errors`).

## Fuera del alcance actual

Todo esto da un error con nombre, nunca un resultado distinto:

- Sembrar desde una búsqueda una cadena de más de dos saltos.
- Patrones `OPTIONAL`.
- `distinct` con una columna calculada (`r.p * 2`) o con `order by` de una expresión (#269).
- Con un universo de la sentencia: las escrituras, `in_community`, `knn_nodes`, `embedding_similarity`, la ontología y las funciones de embeddings de caminos (ver [Universo de la sentencia](#universo-de-la-sentencia)).
- Con `at timestamp`: las búsquedas vectoriales y de texto completo, las comunidades guardadas y los embeddings, que no tienen historia (contrato 5f, [referencia NQL § Viaje en el tiempo](NQL_REFERENCIA.md#viaje-en-el-tiempo-at-timestamp)).
