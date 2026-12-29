//! The aggregation core that every path of NQL shares (#364): the SQL
//! aggregates over the rows of a group, and grouping in the order the groups
//! first appear.
//!
//! Until 0.10.10 each path had its own: the node path counted every node in
//! `count(x)`, divided `avg(x)` by every row, failed `min`/`max` with no
//! values, took only a property as argument and ordered the groups by the
//! text of the key (`10` before `9`), giving the keys back as text; the
//! one-hop path grouped with a `HashMap` (no order). A path only says how to
//! evaluate an expression over one of its rows.

use std::collections::HashMap;

use crate::error::{NopalError, Result};
use crate::query::nql::parser::ast::Expression;
use crate::types::PropertyValue;

/// `name(args)` over `rows`, SQL's way: `count(*)` counts rows and `count(x)`
/// the values present; `sum` and `avg` take the numbers (`sum` of none is 0,
/// `avg` of none is null); `min` and `max` order as `order by` does and are
/// null with no values. `None` if `name` is not one of them. A missing value
/// and a stored null are both absent. The rows go one by one through an
/// [`Accumulator`], the same one a pattern aggregation feeds as it expands.
pub(crate) fn sql_aggregate<R>(
    name: &str,
    args: &[Expression],
    rows: &[R],
    eval: &mut dyn FnMut(&R, &Expression) -> Result<Option<PropertyValue>>,
) -> Result<Option<PropertyValue>> {
    let spec = match AggregateSpec::of(name, args) {
        None => return Ok(None),
        Some(spec) => spec.map_err(NopalError::QueryExecutionError)?,
    };
    let mut acc = Accumulator::default();
    for row in rows {
        acc.feed(&spec, row, eval);
    }
    acc.value(&spec).map(Some)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AggregateKind {
    CountRows,
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

/// What one SQL aggregate call computes: its kind, its argument (none for
/// `count(*)`) and whether it is `count(distinct x)`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AggregateSpec<'e> {
    kind: AggregateKind,
    arg: Option<&'e Expression>,
    distinct: bool,
}

impl<'e> AggregateSpec<'e> {
    /// The aggregate `name(args)`: `None` if `name` is not one of the SQL
    /// aggregates, and the message of the error if the call is malformed.
    pub(crate) fn of(name: &str, args: &'e [Expression]) -> Option<std::result::Result<Self, String>> {
        let lower = name.to_lowercase();
        let kind = match lower.as_str() {
            "count" => AggregateKind::Count,
            "sum" => AggregateKind::Sum,
            "avg" => AggregateKind::Avg,
            "min" => AggregateKind::Min,
            "max" => AggregateKind::Max,
            _ => return None,
        };
        let star = args.is_empty() || matches!(args.first(), Some(Expression::Wildcard));
        if kind == AggregateKind::Count && star {
            return Some(Ok(Self { kind: AggregateKind::CountRows, arg: None, distinct: false }));
        }
        let arg = match args.first() {
            Some(a) if !star => a,
            _ => return Some(Err(format!("{name}() requires an argument"))),
        };
        // `count(distinct x)` llega como `count(distinct(x))`: cuenta los
        // valores distintos con la igualdad de `find distinct`.
        Some(match arg {
            Expression::FunctionCall { name: d, args: inner } if d == "distinct" => match inner.as_slice() {
                [x] if kind == AggregateKind::Count => Ok(Self { kind, arg: Some(x), distinct: true }),
                _ => Err("distinct inside a function is only supported as count(distinct x)".into()),
            },
            a => Ok(Self { kind, arg: Some(a), distinct: false }),
        })
    }
}

/// The running state of one aggregate over the rows of one group, fed one
/// row at a time: it keeps a count, a sum or the best value so far, not the
/// rows (`count(distinct x)` keeps the distinct values). The first error
/// evaluating the argument stops it, and [`Accumulator::value`] gives it
/// back: an aggregate that is never read never fails, as when its rows were
/// kept and it was computed on demand.
#[derive(Debug, Default)]
pub(crate) struct Accumulator {
    rows: i64,
    present: i64,
    seen: std::collections::HashSet<PropertyValue>,
    total: Option<f64>,
    numbers: usize,
    best: Option<PropertyValue>,
    error: Option<NopalError>,
}

impl Accumulator {
    /// Adds `row`, evaluating the argument of `spec` with `eval`.
    pub(crate) fn feed<R: ?Sized>(
        &mut self,
        spec: &AggregateSpec<'_>,
        row: &R,
        eval: &mut dyn FnMut(&R, &Expression) -> Result<Option<PropertyValue>>,
    ) {
        if self.error.is_some() {
            return;
        }
        let Some(arg) = spec.arg else {
            self.rows += 1;
            return;
        };
        let v = match eval(row, arg) {
            Err(e) => {
                self.error = Some(e);
                return;
            }
            Ok(None | Some(PropertyValue::Null)) => return,
            Ok(Some(v)) => v,
        };
        if spec.distinct && !self.seen.insert(v.clone()) {
            return;
        }
        self.present += 1;
        match spec.kind {
            AggregateKind::Sum | AggregateKind::Avg => {
                let x = match v {
                    PropertyValue::Int(i) => i as f64,
                    PropertyValue::Float(f) => f,
                    _ => return,
                };
                // The same additions, in the same order, as summing the
                // collected numbers with `Iterator::sum`.
                let total = self.total.get_or_insert_with(|| std::iter::empty::<f64>().sum());
                *total += x;
                self.numbers += 1;
            }
            // The first of the smallest (largest), as a strict comparison gives.
            AggregateKind::Min => {
                if self.best.as_ref().is_none_or(|best| v < *best) {
                    self.best = Some(v);
                }
            }
            AggregateKind::Max => {
                if self.best.as_ref().is_none_or(|best| v > *best) {
                    self.best = Some(v);
                }
            }
            AggregateKind::Count | AggregateKind::CountRows => {}
        }
    }

    /// The value of the aggregate over the rows fed so far, or the error
    /// that stopped it.
    pub(crate) fn value(&mut self, spec: &AggregateSpec<'_>) -> Result<PropertyValue> {
        if let Some(e) = self.error.take() {
            return Err(e);
        }
        let total = self.total.unwrap_or_else(|| std::iter::empty::<f64>().sum());
        Ok(match spec.kind {
            AggregateKind::CountRows => PropertyValue::Int(self.rows),
            AggregateKind::Count => PropertyValue::Int(self.present),
            AggregateKind::Sum => PropertyValue::Float(total),
            AggregateKind::Avg if self.numbers == 0 => PropertyValue::Null,
            AggregateKind::Avg => PropertyValue::Float(total / self.numbers as f64),
            AggregateKind::Min | AggregateKind::Max => self.best.clone().unwrap_or(PropertyValue::Null),
        })
    }
}

/// Which group the values of a key belong to, numbering the groups in the
/// order they first appear. Two keys are the same group when their values
/// are written the same (`Int(3)` and `Float(3.0)` are two groups, as
/// before); the text is written into a buffer kept between rows.
#[derive(Debug, Default)]
pub(crate) struct GroupIndex {
    index: HashMap<String, usize>,
    text: String,
}

impl GroupIndex {
    /// The number of the group of `values`, and whether it is new.
    pub(crate) fn group_of(&mut self, values: &[PropertyValue]) -> (usize, bool) {
        use std::fmt::Write;
        self.text.clear();
        for v in values {
            let _ = write!(self.text, "{v:?}\u{1f}");
        }
        if let Some(&i) = self.index.get(self.text.as_str()) {
            return (i, false);
        }
        let i = self.index.len();
        self.index.insert(self.text.clone(), i);
        (i, true)
    }
}

/// `rows` in groups by the values of `keys`, in the order each group first
/// appears, with the values of its key (a missing one is null), as
/// [`GroupIndex`] tells them apart.
pub(crate) fn group_rows<R>(
    rows: Vec<R>,
    keys: &[Expression],
    eval: &mut dyn FnMut(&R, &Expression) -> Result<Option<PropertyValue>>,
) -> Result<Vec<(Vec<PropertyValue>, Vec<R>)>> {
    let mut groups: Vec<(Vec<PropertyValue>, Vec<R>)> = Vec::new();
    let mut index = GroupIndex::default();
    for row in rows {
        let mut values = Vec::with_capacity(keys.len());
        for key in keys {
            values.push(eval(&row, key)?.unwrap_or(PropertyValue::Null));
        }
        match index.group_of(&values) {
            (i, false) => groups[i].1.push(row),
            (_, true) => groups.push((values, vec![row])),
        }
    }
    Ok(groups)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prop(p: &str) -> Expression {
        Expression::Property { variable: "n".into(), property: p.into() }
    }

    fn rows() -> Vec<Vec<(&'static str, PropertyValue)>> {
        vec![
            vec![("k", PropertyValue::String("b".into())), ("x", PropertyValue::Int(3))],
            vec![("k", PropertyValue::String("a".into())), ("x", PropertyValue::Float(1.5))],
            vec![("k", PropertyValue::String("b".into()))],
            vec![("k", PropertyValue::String("b".into())), ("x", PropertyValue::Null)],
            vec![("k", PropertyValue::String("a".into())), ("x", PropertyValue::String("t".into()))],
        ]
    }

    fn eval(row: &Vec<(&'static str, PropertyValue)>, e: &Expression) -> Result<Option<PropertyValue>> {
        let Expression::Property { property, .. } = e else { return Ok(None) };
        Ok(row.iter().find(|(k, _)| k == property).map(|(_, v)| v.clone()))
    }

    fn agg(name: &str, arg: Option<&str>) -> PropertyValue {
        let args: Vec<Expression> = arg.map(prop).into_iter().collect();
        sql_aggregate(name, &args, &rows(), &mut eval).unwrap().unwrap()
    }

    #[test]
    fn the_aggregates_are_sqls() {
        assert_eq!(agg("count", None), PropertyValue::Int(5));
        // Present values: 3, 1.5, "t" (a missing one and a null are absent).
        assert_eq!(agg("count", Some("x")), PropertyValue::Int(3));
        assert_eq!(agg("sum", Some("x")), PropertyValue::Float(4.5));
        assert_eq!(agg("avg", Some("x")), PropertyValue::Float(2.25));
        assert_eq!(agg("min", Some("x")), PropertyValue::Float(1.5));
        assert_eq!(agg("max", Some("x")), PropertyValue::String("t".into()));
        assert_eq!(agg("avg", Some("nada")), PropertyValue::Null);
        assert_eq!(agg("sum", Some("nada")), PropertyValue::Float(0.0));
        assert_eq!(agg("min", Some("nada")), PropertyValue::Null);
        assert!(sql_aggregate("degree", &[], &rows(), &mut eval).unwrap().is_none());
    }

    #[test]
    fn groups_come_in_the_order_they_first_appear() {
        let groups = group_rows(rows(), &[prop("k")], &mut eval).unwrap();
        let keys: Vec<_> = groups.iter().map(|(k, rows)| (k[0].clone(), rows.len())).collect();
        assert_eq!(keys, [(PropertyValue::String("b".into()), 3), (PropertyValue::String("a".into()), 2)]);
        // A missing key is a null group.
        let groups = group_rows(rows(), &[prop("x")], &mut eval).unwrap();
        assert!(groups.iter().any(|(k, rows)| k[0] == PropertyValue::Null && rows.len() == 2));
    }
}
