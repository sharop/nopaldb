// src/query/nql/parser/ast.rs
//
// Abstract Syntax Tree for NQL v0.2
//
// Major changes from v0.1:
// - Statement enum wrapper (Query/Sketch/Commit/Delete/Update/Add)
// - HAVING clause support
// - Extended Projection (*, all(), expressions)
// - SortOrder enum (Asc/Desc)
// - SKETCH/COMMIT for conceptual operations
// - DELETE/UPDATE/ADD statements

use crate::types::PropertyValue;
use std::collections::HashMap;

// ═══════════════════════════════════════════════════════════════
// TOP-LEVEL STATEMENT
// ═══════════════════════════════════════════════════════════════

/// Top-level NQL statement
///
/// NQL v0.2 supports multiple statement types:
/// - Query: Read operations (FIND ... FROM ...)
/// - Sketch: Conceptual operations (preview before execution)
/// - Commit: Execute a previously defined sketch
/// - Delete: Remove nodes/edges from the graph
/// - Update: Modify properties of nodes/edges
/// - Create: Add new nodes/edges to the graph
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum Statement {
    /// Read query (FIND ... FROM ...)
    Query(Query),

    /// Sketch definition (SKETCH name = statement)
    Sketch(SketchStmt),

    /// Commit a sketch (COMMIT sketch_name)
    Commit(CommitStmt),

    /// Delete nodes/edges (DELETE pattern WHERE ...)
    Delete(DeleteStmt),

    /// Update properties (UPDATE pattern SET ... WHERE ...)
    Update(UpdateStmt),

    /// Add nodes/edges (Add pattern)
    Add(AddStmt),

    Upsert(UpsertStmt),
    CreateIndex(CreateIndexStmt),
    DropIndex(DropIndexStmt),
    Explain(Box<Statement>),
    Profile(Box<Statement>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateIndexStmt {
    pub label: String,
    pub property: String,
    pub index_type: IndexType,
    /// The `with (...)` clause; `None` when absent. Only valid with `FullText`.
    pub options: Option<IndexOptionsAst>,
    /// `create unique index`: no two nodes of `label` may share a value of
    /// `property`. Only valid with `Hash` and `BTree`.
    pub unique: bool,
}

/// Full-text analyzer options as written in `create index ... with (...)`.
/// Every field is optional so the executor can apply the defaults
/// (`language` alone turns stemming, stop words and accent folding on).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct IndexOptionsAst {
    pub language: Option<String>,
    pub stemming: Option<bool>,
    pub stopwords: Option<bool>,
    pub ascii_folding: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum IndexType {
    Hash,
    BTree,
    FullText,
    Taxonomy,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DropIndexStmt {
    pub index_name: String,
}

// ═══════════════════════════════════════════════════════════════
// QUERY (READ) - Extended from v0.1
// ═══════════════════════════════════════════════════════════════

/// Query statement (read-only)
///
/// Syntax:
/// ```nql
/// [EXPORT arrow | parquet "file.parquet"]
/// FIND <projections>
/// FROM <pattern>
/// [WHERE <condition>]
/// [GROUP BY <expressions>]
/// [HAVING <condition>]
/// [ORDER BY <expression> [ASC|DESC], ...]
/// [LIMIT <n> [OFFSET <m>]]
/// [AT <timestamp>]
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct Query {
    pub export: Option<ExportClause>,
    pub find: FindClause,
    pub from: FromClause,
    pub filter: Option<WhereClause>,
    pub init: Vec<String>,
    pub gather: Vec<String>,
    pub return_expr: Option<String>,    // F4-C: return "..." evaluated once per path
    pub group_by: Option<GroupByClause>,
    pub having: Option<HavingClause>,        // NEW in v0.2
    pub order_by: Option<OrderByClause>,
    pub limit: Option<LimitClause>,
    pub time_travel: Option<TimeTravelClause>,
}

// ═══════════════════════════════════════════════════════════════
// SKETCH/COMMIT (Conceptual Operations)
// ═══════════════════════════════════════════════════════════════

/// Sketch statement - define operation without executing
///
/// Syntax:
/// ```nql
/// SKETCH <name> = <statement>
/// ```
///
/// Example:
/// ```nql
/// sketch cleanup =
///   delete (u:User)
///   where u.last_login < timestamp("2020-01-01")
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct SketchStmt {
    pub name: String,
    pub operation: Box<Statement>,
    pub description: Option<String>,
}

/// Commit statement - execute a sketch
///
/// Syntax:
/// ```nql
/// COMMIT <sketch_name>
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct CommitStmt {
    pub sketch_name: String,
}

// ═══════════════════════════════════════════════════════════════
// WRITE STATEMENTS (NEW in v0.2)
// ═══════════════════════════════════════════════════════════════

/// Delete statement - remove nodes/edges
///
/// Syntax:
/// ```nql
/// DELETE <pattern>
/// [WHERE <condition>]
/// [LIMIT <n>]
/// ```
///
/// Example:
/// ```nql
/// delete (u:User)
/// where u.last_login < timestamp("2020-01-01")
/// limit 1000
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct DeleteStmt {
    pub pattern: Pattern,
    pub filter: Option<WhereClause>,
    pub limit: Option<LimitClause>,
}

/// Update statement - modify properties
///
/// Syntax:
/// ```nql
/// UPDATE <pattern>
/// SET <variable>.<property> = <value>, ...
/// [WHERE <condition>]
/// [LIMIT <n>]
/// ```
///
/// Example:
/// ```nql
/// update (u:User)
/// set u.verified = true, u.verified_at = "2026-10-29"
/// where u.email_confirmed = true
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct UpdateStmt {
    pub pattern: Pattern,
    pub assignments: Vec<Assignment>,
    pub filter: Option<WhereClause>,
    pub limit: Option<LimitClause>,
}

/// Assignment in UPDATE statement
#[derive(Debug, Clone, PartialEq)]
pub struct Assignment {
    pub variable: String,
    pub property: String,
    pub value: Expression,
}

/// Create statement - add nodes/edges
///
/// Syntax:
/// ```nql
/// CREATE <pattern>
/// ```
///
/// Example:
/// ```nql
/// create (p:Person {name: "Alice", age: 30})
/// create (a:Person)-[:KNOWS {since: 2020}]->(b:Person)
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct AddStmt {
    pub pattern: Pattern,
}

/// Upsert statement - create or update nodes by their key, and the edges
/// between them (F2, F3)
///
/// Syntax:
/// ```nql
/// upsert (<var>:<Label> {<props>}) [-[<var>:<TYPE> {<props>}]-> (...)]... [set <var>.<prop> = <expr>, ...]
/// ```
///
/// Each node is found by the property of its literal under a unique index of
/// its label (`create unique index on Persona(email)`), and each edge by
/// `(source, type, target)`. What is not found is created with its literal
/// plus `set`; what is found gets only `set`, over its current properties.
/// Nothing is written if no value changes. Unlike `Graph::upsert_node`, the
/// existing properties are kept, not replaced. A variable written again later
/// in the pattern, bare (`(a)`), is the same node.
///
/// Example:
/// ```nql
/// upsert (p:Persona {email: "s@ejemplo.org", nombre: "Sergio"}) set p.visitas = p.visitas + 1
/// upsert (a:Persona {email: "a@ejemplo.org"})-[r:AMIGO_DE {desde: 2020}]->(b:Persona {email: "b@ejemplo.org"})
///   set r.visto = true
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct UpsertStmt {
    pub pattern: Pattern,
    pub assignments: Vec<Assignment>,
}

// ═══════════════════════════════════════════════════════════════
// CLAUSES
// ═══════════════════════════════════════════════════════════════

#[derive(Debug, Clone, PartialEq)]
pub struct ExportClause {
    pub format: ExportFormat,
    pub options: HashMap<String, PropertyValue>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExportFormat {
    Arrow,
    Csv,
    Json,
    Parquet(String), // file path
}

/// FIND clause - specify what to return
///
/// Supports:
/// - Wildcard: `find *`
/// - All function: `find all(p)`
/// - Property access: `find p.name, p.age`
/// - Expressions with alias: `find count(*) as total`
#[derive(Debug, Clone, PartialEq)]
pub struct FindClause {
    pub distinct: bool,
    pub projections: Vec<Projection>,
}

/// Projection in FIND clause
///
/// v0.2 supports multiple projection types for flexibility:
/// - Wildcard (*): All properties of all variables
/// - All(var): All properties of specific variable
/// - Expression: Property access, function call, etc.
#[derive(Debug, Clone, PartialEq)]
pub enum Projection {
    /// Wildcard (*) - all properties of all variables
    ///
    /// Example: `find *`
    Wildcard,

    /// All(variable) - all properties of specific variable
    ///
    /// Example: `find all(p), all(r)`
    All(String),

    /// Expression with optional alias
    ///
    /// Examples:
    /// - `find p.name`
    /// - `find count(*) as total`
    /// - `find p.age + 1 as next_age`
    Expression {
        expr: Expression,
        alias: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct FromClause {
    pub patterns: Vec<Pattern>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pattern {
    pub elements: Vec<PatternElement>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PatternElement {
    Node(NodePattern),
    Relationship(RelationshipPattern),
}

#[derive(Debug, Clone, PartialEq)]
pub struct NodePattern {
    pub variable: Option<String>,
    pub label: Option<String>,
    pub properties: HashMap<String, PropertyValue>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RelationshipPattern {
    pub variable: Option<String>,
    /// Tipos de arista: `-[:A]->` da `["A"]`, `-[:A|B]->` da `["A", "B"]`
    /// (una arista de cualquiera de ellos) y sin tipo queda vacío (cualquier
    /// tipo). Hasta 0.11.2 era `rel_type: Option<String>`.
    pub rel_types: Vec<String>,
    pub direction: Direction,
    pub quantifier: Option<Quantifier>,
    /// Filtros inline sobre propiedades de la arista, ej. -[r:TRANS {amount: 1000}]->
    pub properties: HashMap<String, PropertyValue>,
}

impl RelationshipPattern {
    /// Si una arista de tipo `edge_type` cumple el tipo del patrón.
    pub fn matches_type(&self, edge_type: &str) -> bool {
        self.rel_types.is_empty() || self.rel_types.iter().any(|t| t == edge_type)
    }

    /// El tipo cuando el patrón nombra exactamente uno; `None` sin tipo o
    /// con una unión (`-[:A|B]->`).
    pub fn single_type(&self) -> Option<&str> {
        match self.rel_types.as_slice() {
            [t] => Some(t),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Direction {
    Outgoing,      // ->
    Incoming,      // <-
    Bidirectional, // <->
}

#[derive(Debug, Clone, PartialEq)]
pub struct Quantifier {
    pub min: usize,
    pub max: Option<usize>, // None = unbounded
}

#[derive(Debug, Clone, PartialEq)]
pub struct VmAssignment {
    pub variable: String,
    pub expr: Expression,
}

/// WHERE clause - pre-aggregation filter
///
/// Applied BEFORE GROUP BY
#[derive(Debug, Clone, PartialEq)]
pub struct WhereClause {
    pub condition: Expression,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GroupByClause {
    pub expressions: Vec<Expression>,
}

/// HAVING clause - post-aggregation filter (NEW in v0.2)
///
/// Applied AFTER GROUP BY
///
/// Requirements:
/// - Can only be used with GROUP BY
/// - Can reference:
///   - Aggregation functions (count, sum, avg, min, max)
///   - Columns in GROUP BY clause
///
/// Example:
/// ```nql
/// find p.city, count(*) as total
/// from (p:Person)
/// group by p.city
/// having count(*) > 1000
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct HavingClause {
    pub condition: Expression,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderByClause {
    pub items: Vec<OrderByItem>,
}

/// ORDER BY item with explicit sort order (improved in v0.2)
///
/// v0.1 used `descending: bool`
/// v0.2 uses `order: SortOrder` for clarity
#[derive(Debug, Clone, PartialEq)]
pub struct OrderByItem {
    pub expression: Expression,
    pub order: SortOrder,
}

/// Sort order for ORDER BY
///
/// Syntax:
/// ```nql
/// order by p.age asc
/// order by p.age desc
/// order by p.age        -- default: Asc
/// ```
#[derive(Debug, Clone, PartialEq, Default)]
pub enum SortOrder {
    #[default]
    Asc,  // Ascending (default)
    Desc, // Descending
}

#[derive(Debug, Clone, PartialEq)]
pub struct LimitClause {
    pub limit: usize,
    pub offset: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TimeTravelClause {
    pub timestamp: u64,
}

// ═══════════════════════════════════════════════════════════════
// EXPRESSIONS
// ═══════════════════════════════════════════════════════════════

#[derive(Debug, Clone, PartialEq)]
pub enum Expression {
    // Literals
    Literal(PropertyValue),

    // Property access: node.property
    Property {
        variable: String,
        property: String,
    },

    // Binary operations
    BinaryOp {
        left: Box<Expression>,
        op: BinaryOperator,
        right: Box<Expression>,
    },

    // Unary operations
    UnaryOp {
        op: UnaryOperator,
        expr: Box<Expression>,
    },

    // Function call
    FunctionCall {
        name: String,
        args: Vec<Expression>,
    },

    // Wildcard * (used in function arguments like count(*))
    Wildcard,

    /// Argumento con nombre dentro de una llamada: `hybrid(n, "t", "ref", "m", rrf_k = 30)`.
    /// Solo vive en `FunctionCall.args`; el validador lo admite únicamente en
    /// `hybrid(...)`. `value` es siempre un `Literal`.
    NamedArg {
        name: String,
        value: Box<Expression>,
    },

    /// `exists((a)-[:R]->(:L))`: si el nodo ligado a `a` tiene al menos una
    /// arista que cumple el patrón. Solo en el `where`; un salto, con una
    /// variable ligada en el `from` y el otro extremo anónimo (#489).
    Exists(Box<ExistsPattern>),
}

/// El patrón de un `exists(...)` y, una vez resuelto, los nodos que lo cumplen.
///
/// El ejecutor lo resuelve una vez por consulta, antes de evaluar, sobre el
/// grafo en que corre la consulta (el pasado, con `at timestamp`): recorre las
/// aristas de los tipos del patrón y guarda el conjunto de nodos ancla que
/// tienen una. Así lo evalúa cualquier camino de ejecución que sepa leer
/// `a.id`, sin enseñar a cada uno a recorrer aristas. Se descartó evaluarlo
/// nodo a nodo con la adyacencia: los evaluadores son síncronos y la
/// adyacencia se lee de forma asíncrona. Sin resolver, evaluarlo es un error,
/// nunca `false`: `not exists(...)` daría todas las filas.
#[derive(Debug, Clone, PartialEq)]
pub struct ExistsPattern {
    pub pattern: Pattern,
    /// Los nodos ancla que cumplen el patrón; `None` hasta que el ejecutor lo resuelve.
    pub resolved: Option<std::sync::Arc<std::collections::HashSet<crate::types::NodeId>>>,
}

impl ExistsPattern {
    /// La variable ligada del patrón: la única con nombre entre sus extremos.
    pub fn anchor(&self) -> Option<&str> {
        let mut named = self.pattern.elements.iter().filter_map(|e| match e {
            PatternElement::Node(n) => n.variable.as_deref(),
            PatternElement::Relationship(_) => None,
        });
        let first = named.next();
        if named.next().is_some() { None } else { first }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum BinaryOperator {
    // Comparison
    Eq,    // =
    NotEq, // !=
    Lt,    // <
    Gt,    // >
    LtEq,  // <=
    GtEq,  // >=
    /// `x in [a, b]`: el RHS es `Literal(PropertyValue::List)`. Igualdad
    /// estricta elemento a elemento, como `=` (`Int(1)` no es `Float(1.0)`).
    In,
    NotIn,
    /// `x contains "s"`, `x starts with "s"`, `x ends with "s"`: subcadena
    /// de un string, distinguiendo mayúsculas. Si un lado no es string, el
    /// resultado es falso (como Cypher, que da null y descarta la fila).
    Contains,
    StartsWith,
    EndsWith,

    // Logical
    And,
    Or,

    // Arithmetic
    Add, // +
    Sub, // -
    Mul, // *
    Div, // /
    Mod, // %
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum UnaryOperator {
    Not, // !
    Neg, // -
}

// ═══════════════════════════════════════════════════════════════
// HELPERS & IMPLEMENTATIONS
// ═══════════════════════════════════════════════════════════════

impl Statement {
    /// Returns true if statement is read-only
    pub fn is_read_only(&self) -> bool {
        matches!(self, Statement::Query(_) | Statement::Sketch(_) | Statement::Explain(_) | Statement::Profile(_))
    }

    /// Returns true if statement modifies the graph
    pub fn is_write(&self) -> bool {
        matches!(
            self,
            Statement::Delete(_) | Statement::Update(_) | Statement::Add(_) | Statement::Upsert(_) | Statement::Commit(_)
        )
    }

    /// Returns true if statement requires confirmation
    pub fn requires_confirmation(&self) -> bool {
        match self {
            Statement::Delete(del) => del.filter.is_none() && del.limit.is_none(),
            Statement::Update(upd) => upd.filter.is_none() && upd.limit.is_none(),
            Statement::Commit(_) => true,
            _ => false,
        }
    }
}

impl Query {
    /// Returns true if query is read-only (always true for Query)
    pub fn is_read_only(&self) -> bool {
        true
    }

    /// Returns true if query requires time travel
    pub fn requires_time_travel(&self) -> bool {
        self.time_travel.is_some()
    }

    /// Returns true if query exports results
    pub fn is_export(&self) -> bool {
        self.export.is_some()
    }

    /// Returns true if query has aggregations
    pub fn has_aggregations(&self) -> bool {
        self.group_by.is_some()
    }

    /// Returns true if query has HAVING clause
    pub fn has_having(&self) -> bool {
        self.having.is_some()
    }
}

impl SketchStmt {
    /// Create a new sketch
    pub fn new(name: String, operation: Statement) -> Self {
        Self {
            name,
            operation: Box::new(operation),
            description: None,
        }
    }

    /// Create a sketch with description
    pub fn with_description(name: String, operation: Statement, description: String) -> Self {
        Self {
            name,
            operation: Box::new(operation),
            description: Some(description),
        }
    }
}

impl DeleteStmt {
    /// Returns estimated danger level
    /// - High: No WHERE, no LIMIT (deletes everything)
    /// - Medium: No WHERE but has LIMIT
    /// - Low: Has WHERE
    pub fn danger_level(&self) -> DangerLevel {
        match (&self.filter, &self.limit) {
            (None, None) => DangerLevel::High,
            (None, Some(_)) => DangerLevel::Medium,
            (Some(_), _) => DangerLevel::Low,
        }
    }
}

impl UpdateStmt {
    /// Returns estimated danger level
    pub fn danger_level(&self) -> DangerLevel {
        match (&self.filter, &self.limit) {
            (None, None) => DangerLevel::High,
            (None, Some(_)) => DangerLevel::Medium,
            (Some(_), _) => DangerLevel::Low,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DangerLevel {
    Low,    // Has WHERE clause
    Medium, // No WHERE but has LIMIT
    High,   // No WHERE, no LIMIT - affects ALL nodes
}

impl Pattern {
    /// Extract all variable names from pattern
    pub fn variables(&self) -> Vec<String> {
        let mut vars = Vec::new();

        for element in &self.elements {
            match element {
                PatternElement::Node(node) => {
                    if let Some(var) = &node.variable {
                        vars.push(var.clone());
                    }
                }
                PatternElement::Relationship(rel) => {
                    if let Some(var) = &rel.variable {
                        vars.push(var.clone());
                    }
                }
            }
        }

        vars
    }

    /// Returns true if pattern has any nodes
    pub fn has_nodes(&self) -> bool {
        self.elements.iter().any(|e| matches!(e, PatternElement::Node(_)))
    }

    /// Returns true if pattern has any relationships
    pub fn has_relationships(&self) -> bool {
        self.elements.iter().any(|e| matches!(e, PatternElement::Relationship(_)))
    }
}

impl Projection {
    /// Create a wildcard projection
    pub fn wildcard() -> Self {
        Projection::Wildcard
    }

    /// Create an all(var) projection
    pub fn all(variable: impl Into<String>) -> Self {
        Projection::All(variable.into())
    }

    /// Create a property projection
    pub fn property(variable: impl Into<String>, property: impl Into<String>) -> Self {
        Projection::Expression {
            expr: Expression::property_access(&variable.into(), &property.into()),
            alias: None,
        }
    }

    /// Create a property projection with alias
    pub fn property_as(
        variable: impl Into<String>,
        property: impl Into<String>,
        alias: impl Into<String>,
    ) -> Self {
        Projection::Expression {
            expr: Expression::property_access(&variable.into(), &property.into()),
            alias: Some(alias.into()),
        }
    }
}

impl Expression {
    /// Create a property access expression
    pub fn property_access(variable: &str, property: &str) -> Self {
        Expression::Property {
            variable: variable.to_string(),
            property: property.to_string(),
        }
    }

    /// Create a literal expression
    pub fn literal(value: PropertyValue) -> Self {
        Expression::Literal(value)
    }

    /// Create an equals expression
    pub fn equals(left: Expression, right: Expression) -> Self {
        Expression::BinaryOp {
            left: Box::new(left),
            op: BinaryOperator::Eq,
            right: Box::new(right),
        }
    }

    /// Create a function call expression
    pub fn function(name: impl Into<String>, args: Vec<Expression>) -> Self {
        Expression::FunctionCall {
            name: name.into(),
            args,
        }
    }

    /// Create a wildcard expression
    pub fn wildcard() -> Self {
        Expression::Wildcard
    }

    /// Returns true if expression is a TRUE aggregation function (combines N rows → 1).
    ///
    /// Solo `count`, `sum`, `avg`, `min`, `max`. Las funciones algorítmicas
    /// (`degree`, `pagerank`, `community`, etc.) son per-node y se identifican
    /// con `is_algorithm()` — no son agregaciones.
    pub fn is_aggregation(&self) -> bool {
        matches!(
            self,
            Expression::FunctionCall { name, .. }
                if matches!(name.to_lowercase().as_str(),
                    "count" | "sum" | "avg" | "min" | "max")
        )
    }

    /// Returns true if expression is a per-node algorithm function.
    ///
    /// Estas funciones (degree, pagerank, betweenness, clustering, community,
    /// leiden, community_fast, constraint, effective_size, shortestPath) computan un valor por nodo y se
    /// pre-calculan globalmente. Aunque comparten el path de pre-cómputo con
    /// agregaciones, semánticamente NO son agregaciones — son válidas en WHERE
    /// y en proyecciones non-aggregated.
    pub fn is_algorithm(&self) -> bool {
        !self.is_path_call()
            && matches!(
                self,
                Expression::FunctionCall { name, .. }
                    if matches!(name.to_lowercase().as_str(),
                        "pagerank" | "betweenness" | "clustering" | "degree"
                        | "community" | "community_fast" | "leiden" | "constraint"
                        | "effective_size" | "shortestpath")
            )
    }

    /// `path(a, b, …)` o `shortestPath(a, b, …)` sobre variables del `FROM`
    /// (#416, 0.11.4): un valor por fila, del camino entre los dos nodos de
    /// esa fila. `shortestPath("uuid", "uuid")` con literales sigue siendo el
    /// algoritmo de antes, que se calcula una vez para la consulta.
    pub fn is_path_call(&self) -> bool {
        match self {
            Expression::FunctionCall { name, args } => {
                name == "path"
                    || (name.eq_ignore_ascii_case("shortestpath")
                        && args.iter().any(|a| {
                            !matches!(a, Expression::Literal(PropertyValue::String(_)) | Expression::NamedArg { .. })
                        }))
            }
            _ => false,
        }
    }
}



/// Every function NQL knows, in its documented spelling (#328).
///
/// The parser rewrites a known name to this spelling whatever its case
/// (`COUNT(*)` → `count`), and the validator rejects any other name. Until
/// 0.10.2 an unknown name, or a known one in another case, was dropped
/// without an error: the column vanished, `where foo(n)` let every row
/// through, `order by foo(n)` did nothing.
///
/// One list here instead of a check in each evaluator: the names are matched
/// in a dozen places (aggregations, algorithms, path functions, search),
/// each with its own fallback, and a list per evaluator is what let unknown
/// names through. The list does not depend on features: a function whose
/// feature is off is still a known name, and its own check says what is
/// missing. `validator::tests` keeps it in sync with the evaluators.
///
/// `id(n)` is not here on purpose: the id is a property (`n.id`), and the
/// validator says so instead of adding a second spelling to every evaluator.
pub(crate) const NQL_FUNCTIONS: &[&str] = &[
    // Aggregations (N rows → 1).
    "count", "sum", "avg", "min", "max", "embedding_similarity", "knn_nodes",
    // Per-node algorithms.
    "pagerank", "betweenness", "clustering", "degree", "community", "community_fast", "leiden",
    // Structural holes (Burt): constraint and effective size.
    "constraint", "effective_size",
    "shortestPath",
    // Path between the two nodes of a row: `path(a, b)` (#416).
    "path",
    // Ontology.
    "instanceOf", "subClassOf",
    // Whether a node is a class (`NodeKind::Class`), and the switch that lets
    // `(n:Label)` match class nodes (#411).
    "is_class",
    // Search and communities.
    "similar_to", "hybrid", "in_community", "has_embedding", "score", "rank", "text_score",
    "vector_score",
    // Path queries.
    "path_sum", "path_min", "path_max", "path_avg", "path_eval",
    "path_start_instanceOf", "path_end_instanceOf", "path_any_instanceOf", "path_all_instanceOf",
    "path_start_subClassOf", "path_end_subClassOf", "path_any_subClassOf", "path_all_subClassOf",
    "path_has_embeddings", "path_embedding", "path_embedding_similarity", "path_knn_references",
    "path_anomaly_score", "pattern_has_embeddings", "pattern_embedding",
    "pattern_embedding_similarity",
    // Projection of every property of a variable: `find all(p)`.
    "all",
];

/// The documented spelling of a known NQL function, matched without case.
pub(crate) fn canonical_function_name(name: &str) -> Option<&'static str> {
    NQL_FUNCTIONS.iter().find(|f| f.eq_ignore_ascii_case(name)).copied()
}

// ═══════════════════════════════════════════════════════════════
// DISPLAY IMPLEMENTATIONS (for debugging and error messages)
// ═══════════════════════════════════════════════════════════════

impl std::fmt::Display for Statement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Statement::Query(_) => write!(f, "Query"),
            Statement::Sketch(s) => write!(f, "Sketch({})", s.name),
            Statement::Commit(c) => write!(f, "Commit({})", c.sketch_name),
            Statement::Delete(_) => write!(f, "Delete"),
            Statement::Update(_) => write!(f, "Update"),
            Statement::Add(_) => write!(f, "Add"),
            Statement::Upsert(_) => write!(f, "Upsert"),
            Statement::CreateIndex(_) => write!(f, "CreateIndex"),
            Statement::DropIndex(_) => write!(f, "DropIndex"),
            Statement::Explain(_) => write!(f, "Explain"),
            Statement::Profile(_) => write!(f, "Profile"),
        }
    }
}

impl std::fmt::Display for DangerLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DangerLevel::Low => write!(f, "low"),
            DangerLevel::Medium => write!(f, "medium"),
            DangerLevel::High => write!(f, "HIGH"),
        }
    }
}

/// The text of an expression in NQL, normalized: `count(*)`, `sum(n.peso)`,
/// `degree(n)`, `n.fruta`, `"mango"`. It is the default name of a column
/// (#335): the same in every execution path, because the paths no longer
/// pick a name of their own (`count`, `sum`, `degree` until 0.10.3).
///
/// Normalized means one spelling per expression, not the spelling the user
/// typed: function names in their documented case, one space around binary
/// operators, a nested binary operation in parentheses.
impl std::fmt::Display for Expression {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Expression::Literal(v) => write_literal(f, v),
            Expression::Property { variable, property } if property.is_empty() => write!(f, "{variable}"),
            Expression::Property { variable, property } => write!(f, "{variable}.{property}"),
            Expression::BinaryOp { left, op, right } => {
                let side = |e: &Expression| match e {
                    Expression::BinaryOp { .. } => format!("({e})"),
                    _ => e.to_string(),
                };
                write!(f, "{} {op} {}", side(left), side(right))
            }
            Expression::UnaryOp { op: UnaryOperator::Not, expr } => write!(f, "!{expr}"),
            Expression::UnaryOp { op: UnaryOperator::Neg, expr } => write!(f, "-{expr}"),
            // `count(distinct x)` se guarda como `count(distinct(x))`.
            Expression::FunctionCall { name, args } if name == "distinct" && args.len() == 1 => {
                write!(f, "distinct {}", args[0])
            }
            Expression::FunctionCall { name, args } => {
                write!(f, "{name}(")?;
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{a}")?;
                }
                write!(f, ")")
            }
            Expression::Wildcard => write!(f, "*"),
            Expression::NamedArg { name, value } => write!(f, "{name} = {value}"),
            Expression::Exists(e) => write!(f, "exists({})", e.pattern),
        }
    }
}

impl std::fmt::Display for Pattern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fn props(f: &mut std::fmt::Formatter<'_>, map: &HashMap<String, PropertyValue>) -> std::fmt::Result {
            if map.is_empty() {
                return Ok(());
            }
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            write!(f, " {{")?;
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    write!(f, ", ")?;
                }
                write!(f, "{k}: ")?;
                write_literal(f, &map[k])?;
            }
            write!(f, "}}")
        }
        for e in &self.elements {
            match e {
                PatternElement::Node(n) => {
                    write!(f, "({}", n.variable.as_deref().unwrap_or(""))?;
                    if let Some(l) = &n.label {
                        write!(f, ":{l}")?;
                    }
                    props(f, &n.properties)?;
                    write!(f, ")")?;
                }
                PatternElement::Relationship(r) => {
                    let (left, right) = match r.direction {
                        Direction::Outgoing => ("-", "->"),
                        Direction::Incoming => ("<-", "-"),
                        Direction::Bidirectional => ("-", "-"),
                    };
                    write!(f, "{left}[{}", r.variable.as_deref().unwrap_or(""))?;
                    if !r.rel_types.is_empty() {
                        write!(f, ":{}", r.rel_types.join("|"))?;
                    }
                    props(f, &r.properties)?;
                    write!(f, "]{right}")?;
                    if let Some(q) = &r.quantifier {
                        match q.max {
                            Some(max) => write!(f, "{{{},{max}}}", q.min)?,
                            None => write!(f, "{{{},}}", q.min)?,
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn write_literal(f: &mut std::fmt::Formatter<'_>, v: &PropertyValue) -> std::fmt::Result {
    match v {
        PropertyValue::Null => write!(f, "null"),
        PropertyValue::Bool(b) => write!(f, "{b}"),
        PropertyValue::Int(i) => write!(f, "{i}"),
        PropertyValue::Float(x) => write!(f, "{x:?}"),
        PropertyValue::String(s) => write!(f, "{s:?}"),
        PropertyValue::List(items) => {
            write!(f, "[")?;
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    write!(f, ", ")?;
                }
                write_literal(f, item)?;
            }
            write!(f, "]")
        }
        other => write!(f, "{other:?}"),
    }
}

impl std::fmt::Display for BinaryOperator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            BinaryOperator::Eq => "=",
            BinaryOperator::NotEq => "!=",
            BinaryOperator::Lt => "<",
            BinaryOperator::Gt => ">",
            BinaryOperator::LtEq => "<=",
            BinaryOperator::GtEq => ">=",
            BinaryOperator::In => "in",
            BinaryOperator::NotIn => "not in",
            BinaryOperator::Contains => "contains",
            BinaryOperator::StartsWith => "starts with",
            BinaryOperator::EndsWith => "ends with",
            BinaryOperator::And => "and",
            BinaryOperator::Or => "or",
            BinaryOperator::Add => "+",
            BinaryOperator::Sub => "-",
            BinaryOperator::Mul => "*",
            BinaryOperator::Div => "/",
            BinaryOperator::Mod => "%",
        };
        write!(f, "{s}")
    }
}

impl Projection {
    /// The name of the column this projection gives (#335): the alias, or
    /// the text of the expression. `None` for `*` and `all(var)`, which give
    /// one column per key of the variables and are expanded from the rows.
    pub fn column_name(&self) -> Option<String> {
        match self {
            Projection::Wildcard | Projection::All(_) => None,
            Projection::Expression { expr, .. } if expr.all_of_variable().is_some() => None,
            Projection::Expression { alias: Some(a), .. } => Some(a.clone()),
            Projection::Expression { expr, alias: None } => Some(expr.to_string()),
        }
    }
}

impl Expression {
    /// The variable of `all(var)`, if the expression is that.
    pub fn all_of_variable(&self) -> Option<&str> {
        match self {
            Expression::FunctionCall { name, args } if name == "all" => match args.as_slice() {
                [Expression::Property { variable, property }] if property.is_empty() => Some(variable.as_str()),
                _ => None,
            },
            _ => None,
        }
    }
}

impl std::fmt::Display for SortOrder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SortOrder::Asc => write!(f, "ASC"),
            SortOrder::Desc => write!(f, "DESC"),
        }
    }
}
