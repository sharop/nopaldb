// src/shacl/report.rs
//! Tipos de salida del validador SHACL Core.

use serde::Serialize;

use crate::types::{NodeId, PropertyValue};

/// Severidad de una violacion, segun la especificacion SHACL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Severity {
    /// sh:Violation — incumplimiento de un constraint obligatorio (default).
    Violation,
    /// sh:Warning — advertencia; no impide conformidad.
    Warning,
    /// sh:Info — informativo.
    Info,
}

/// Violacion individual de un constraint SHACL.
///
/// Además del mensaje trae lo que hace falta para actuar sin leerlo:
/// el componente que falló (`sh:MinCountConstraintComponent`, …), el path
/// y el valor concreto que lo violó (para constraints por valor).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConstraintViolation {
    /// Nodo que no paso la validacion (focus node en terminologia SHACL).
    pub focus_node: NodeId,
    /// ID del Shape que genero la violacion.
    pub shape_id: NodeId,
    /// Nombre del shape (`sh:name` o local name de su IRI).
    pub shape_name: String,
    /// Componente SHACL que falló, p.ej. `sh:MinCountConstraintComponent`.
    pub constraint: String,
    /// Predicado (propiedad o tipo de arista) del path, si aplica (PropertyShape).
    pub path: Option<String>,
    /// El valor que violó la constraint: el literal, o el `iri` del nodo
    /// destino (su id si no tiene). `None` para constraints de cardinalidad.
    pub value: Option<PropertyValue>,
    /// Mensaje legible con el motivo del fallo.
    pub message: String,
    /// Severidad de la violacion.
    pub severity: Severity,
    /// Para `sh:or`/`sh:xone`/`sh:and`/`sh:not`/`sh:node`: por qué falló cada
    /// rama o la shape referida, para que el reporte explique el combinador.
    pub nested: Vec<ConstraintViolation>,
}

impl ConstraintViolation {
    /// Crea una violacion con severidad Violation (el caso mas comun).
    pub fn violation(
        focus_node: NodeId,
        shape_id: NodeId,
        path: Option<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            focus_node,
            shape_id,
            shape_name: String::new(),
            constraint: String::new(),
            path,
            value: None,
            message: message.into(),
            severity: Severity::Violation,
            nested: vec![],
        }
    }

    /// Fija el valor que violó la constraint.
    pub fn with_value(mut self, value: PropertyValue) -> Self {
        self.value = Some(value);
        self
    }

    /// Fija la severidad.
    pub fn with_severity(mut self, severity: Severity) -> Self {
        self.severity = severity;
        self
    }
}

/// Reporte de validacion SHACL completo.
///
/// `conforms = true` solo si no hay violaciones de severidad `Violation`.
/// `conforms` no dice cuánto se comprobó: eso está en
/// [`coverage`](Self::coverage).
///
/// `#[non_exhaustive]` desde 0.11.19: fuera del crate se lee, y se construye
/// con [`from_violations`](Self::from_violations) o [`conforms()`](Self::conforms()).
#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct ValidationReport {
    /// `true` si todos los focus nodes conforman con todos los shapes.
    pub conforms: bool,
    /// Lista de violaciones encontradas.
    pub violations: Vec<ConstraintViolation>,
    /// Cosas que el validador no pudo hacer y no calla: un `sh:targetNode`
    /// que no resuelve a ningún nodo, por ejemplo.
    pub notes: Vec<String>,
    /// Cuánto alcanzó cada shape activa, en el orden en que se cargaron. Una
    /// shape desactivada no aparece, igual que no se valida.
    ///
    /// Distingue «nada que comprobar» de «todo pasó»: con `conforms = true`,
    /// una shape con `targets > 0` y `focus_nodes == 0` no validó ningún
    /// nodo. No es un aviso ni una violación (una clase vacía suele ser
    /// legítima); lo que se esperaba lo sabe quien llama.
    pub coverage: Vec<ShapeCoverage>,
}

/// Lo que una shape alcanzó en una validación ([`ValidationReport::coverage`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ShapeCoverage {
    /// Id de la shape, el mismo de [`ConstraintViolation::shape_id`] en las
    /// violaciones de nivel superior que produjo. Es la clave para cruzar
    /// cobertura y violaciones: el nombre se repite cuando dos shapes tienen
    /// el mismo local name en espacios distintos.
    ///
    /// Solo vale dentro del mismo informe: una shape cargada de Turtle recibe
    /// un id nuevo en cada carga. Las violaciones en `nested` de un combinador
    /// pueden llevar el id de una rama en línea, que no tiene entrada aquí.
    pub shape_id: NodeId,
    /// Nombre de la shape (`sh:name` o el local name de su IRI), el mismo de
    /// [`ConstraintViolation::shape_name`]. Legible, pero no único.
    pub shape: String,
    /// IRI de la shape, si se cargó de Turtle.
    pub iri: Option<String>,
    /// Targets declarados (`sh:targetClass`, `sh:targetNode`, …). Con cero,
    /// una shape cargada de Turtle solo existe para que otra la use
    /// (`sh:node`, `sh:or`) y no valida nada por sí misma; una armada con la
    /// API de Rust, sin IRI, valida todos los nodos.
    pub targets: usize,
    /// Focus nodes distintos que esos targets alcanzaron y que se validaron.
    pub focus_nodes: usize,
    /// Constraints de la shape: las de nodo, las de sus property shapes y las
    /// de las shapes en línea de sus combinadores (`sh:or ( [ … ] [ … ] )`),
    /// contadas igual que [`ShapesReport::constraints`]. Sumadas dan ese total
    /// menos las de las shapes desactivadas, que se cargan pero no se
    /// ejecutan: la diferencia es lo cargado y no ejecutado.
    pub constraints: usize,
}

impl ValidationReport {
    /// Construye el reporte a partir de las violaciones acumuladas.
    pub fn from_violations(violations: Vec<ConstraintViolation>) -> Self {
        let conforms = violations
            .iter()
            .all(|v| v.severity != Severity::Violation);
        Self { conforms, violations, notes: vec![], coverage: vec![] }
    }

    /// Reporte de conformidad total (sin violaciones).
    pub fn conforms() -> Self {
        Self { conforms: true, violations: vec![], notes: vec![], coverage: vec![] }
    }
}

/// Lo que dejó la carga de un documento de shapes: cuánto se cargó y, línea
/// por línea con razón, cada término `sh:*` que este validador no implementa
/// y por eso NO va a comprobar. Vacío `ignored` = las shapes se aplican
/// completas.
///
/// `#[non_exhaustive]` desde 0.11.19, como [`ValidationReport`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ShapesReport {
    /// `sh:NodeShape` cargados.
    pub shapes: usize,
    /// `sh:property` cargados.
    pub property_shapes: usize,
    /// Constraints cargadas: las de nodo, las de las property shapes y las de
    /// las shapes en línea de los combinadores, de las shapes que se
    /// conservaron (una property shape descartada no suma). Es la suma de
    /// [`ShapeCoverage::constraints`] más las de las shapes desactivadas.
    pub constraints: usize,
    /// Términos no soportados o mal formados, con razón.
    pub ignored: Vec<String>,
    /// Lo que el parser Turtle asumió (prefijo vacío, `@base`), igual que en
    /// `ImportReport::warnings`.
    pub warnings: Vec<String>,
}
