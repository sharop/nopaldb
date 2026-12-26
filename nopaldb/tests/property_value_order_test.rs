// tests/property_value_order_test.rs
//
// The order of `PropertyValue` between integers and decimals (#538, #539).
// NQL's `=`, `<`, `order by`, `min`/`max` and the btree index all read it.
// Until 0.11.19 an integer was compared with a decimal as `a as f64`, which
// rounds past 2^53 (2^53 + 1 came out equal to `2^53.0`, like 2^53), and a
// `NaN` came out equal to every integer while it was greater than every
// decimal: the order was not transitive.
//
// The reference compares in `i128`, by the floor of the decimal, which is a
// different route from the engine's (the truncation in `i64`).

use std::cmp::Ordering;

use nopaldb::types::PropertyValue;
use proptest::prelude::*;

const TWO_53: i64 = 1 << 53;

/// `a` against `b` exactly: a `NaN` is greater than every number.
fn reference(a: i64, b: f64) -> Ordering {
    if b.is_nan() || b == f64::INFINITY {
        return Ordering::Less;
    }
    if b == f64::NEG_INFINITY {
        return Ordering::Greater;
    }
    // Every `i64` lies within ±2^127; a finite `f64` beyond it has no
    // fraction and no `i128`.
    if b.abs() >= 2f64.powi(127) {
        return if b > 0.0 { Ordering::Less } else { Ordering::Greater };
    }
    let floor = b.floor();
    match (a as i128).cmp(&(floor as i128)) {
        Ordering::Equal if b > floor => Ordering::Less,
        other => other,
    }
}

fn edge_ints() -> Vec<i64> {
    vec![0, 1, -1, 3, TWO_53 - 1, TWO_53, TWO_53 + 1, -TWO_53 - 1, i64::MAX, i64::MAX - 1, i64::MIN, i64::MIN + 1]
}

fn edge_floats() -> Vec<f64> {
    vec![
        0.0,
        -0.0,
        3.0,
        3.5,
        -3.5,
        TWO_53 as f64,
        (TWO_53 as f64) * 2.0,
        9_223_372_036_854_775_808.0, // 2^63, one past i64::MAX
        -9_223_372_036_854_775_808.0, // -2^63 = i64::MIN
        9_223_372_036_854_774_784.0, // the largest f64 below 2^63
        f64::MAX,
        f64::MIN,
        f64::MIN_POSITIVE,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
        f64::from_bits(0x7ff8_0000_0000_0001), // another NaN
    ]
}

fn int() -> impl Strategy<Value = i64> {
    prop_oneof![
        prop::sample::select(edge_ints()),
        any::<i64>(),
        (-1000i64..1000).prop_map(|d| TWO_53 + d),
        -50i64..50,
    ]
}

fn float() -> impl Strategy<Value = f64> {
    prop_oneof![
        prop::sample::select(edge_floats()),
        any::<f64>(),
        (-1000i64..1000).prop_map(|d| (TWO_53 + d) as f64),
        (-200i64..200).prop_map(|d| d as f64 / 4.0),
        any::<i64>().prop_map(|i| i as f64),
    ]
}

fn number() -> impl Strategy<Value = PropertyValue> {
    prop_oneof![int().prop_map(PropertyValue::Int), float().prop_map(PropertyValue::Float)]
}

#[test]
fn edge_cases_compare_exactly() {
    for a in edge_ints() {
        for b in edge_floats() {
            let (i, f) = (PropertyValue::Int(a), PropertyValue::Float(b));
            assert_eq!(i.cmp(&f), reference(a, b), "{a} against {b:?}");
            assert_eq!(f.cmp(&i), reference(a, b).reverse(), "{b:?} against {a}");
        }
    }
    let i = PropertyValue::Int;
    let f = PropertyValue::Float;
    // #539: 2^53 + 1 is greater than 2^53.0; 2^53 is equal to it.
    assert_eq!(i(TWO_53 + 1).cmp(&f(TWO_53 as f64)), Ordering::Greater);
    assert_eq!(i(TWO_53).cmp(&f(TWO_53 as f64)), Ordering::Equal);
    assert_eq!(i(i64::MAX).cmp(&f(i64::MAX as f64)), Ordering::Less);
    assert_eq!(i(i64::MIN).cmp(&f(i64::MIN as f64)), Ordering::Equal);
    // #538: a NaN is greater than every integer and equal to no number.
    assert_eq!(i(3).cmp(&f(f64::NAN)), Ordering::Less);
    assert_eq!(i(i64::MAX).cmp(&f(f64::NAN)), Ordering::Less);
    assert_eq!(f(f64::NAN).cmp(&f(f64::NAN)), Ordering::Equal);
    assert_eq!(f(f64::INFINITY).cmp(&f(f64::NAN)), Ordering::Less);
    // `3 = 3.0` and `0 = -0.0` stay true.
    assert_eq!(i(3).cmp(&f(3.0)), Ordering::Equal);
    assert_eq!(i(0).cmp(&f(-0.0)), Ordering::Equal);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4096))]

    #[test]
    fn an_integer_and_a_decimal_compare_exactly(a in int(), b in float()) {
        let (i, f) = (PropertyValue::Int(a), PropertyValue::Float(b));
        prop_assert_eq!(i.cmp(&f), reference(a, b), "{} against {:?}", a, b);
        prop_assert_eq!(f.cmp(&i), reference(a, b).reverse(), "{:?} against {}", b, a);
    }

    #[test]
    fn the_order_of_numbers_is_total(x in number(), y in number(), z in number()) {
        prop_assert_eq!(x.cmp(&y), y.cmp(&x).reverse(), "{:?} {:?}", x, y);
        if x <= y && y <= z {
            prop_assert!(x <= z, "{:?} <= {:?} <= {:?} but not {:?} <= {:?}", x, y, z, x, z);
        }
        if x.cmp(&y) == Ordering::Equal && y.cmp(&z) == Ordering::Equal {
            prop_assert_eq!(x.cmp(&z), Ordering::Equal, "{:?} = {:?} = {:?}", x, y, z);
        }
    }

    /// Sorting a mix gives the order of the reference: integers and
    /// decimals by value, every `NaN` last.
    #[test]
    fn sorting_a_mix_puts_every_nan_last(mut xs in prop::collection::vec(number(), 0..40)) {
        xs.sort();
        let nan = |v: &PropertyValue| matches!(v, PropertyValue::Float(f) if f.is_nan());
        let first_nan = xs.iter().position(nan).unwrap_or(xs.len());
        prop_assert!(xs[first_nan..].iter().all(nan), "{:?}", xs);
        for w in xs.windows(2) {
            prop_assert!(w[0] <= w[1], "{:?}", w);
        }
    }
}
