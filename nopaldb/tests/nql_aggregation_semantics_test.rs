// tests/nql_aggregation_semantics_test.rs
//
// One semantics of aggregation for the three paths of NQL (#364): the nodes
// of one pattern, a one-hop pattern, and several patterns. Until 0.10.10
// the same question gave different numbers depending on the shape of
// `from`: in the node path `count(x)` counted every node, `avg(x)` divided
// by every node, `min`/`max` with no values failed, the argument could only
// be a property, and the groups came ordered by the text of their key
// (`10` before `9`), with the keys as text (`"4"` for 4).
//
// The same rows reach the three paths: every recipe goes to the one
// kitchen (`-[:EN]->(c:Cocina)` and `, (c:Cocina)` give one row per recipe).
//
// Fictional domain: a kitchen. Recipes with a region, a heat level that
// some do not have, and servings.

use nopaldb::types::{Edge, Node, PropertyValue};
use nopaldb::Graph;

fn s(v: &str) -> PropertyValue {
    PropertyValue::String(v.to_string())
}

/// (name, region, heat, servings). Regions first appear as sur, norte,
/// centro, 10, 9 (the last two are numbers, to see the order of numbers).
const RECIPES: [(&str, Region, Option<i64>, i64); 7] = [
    ("mole", Region::Text("sur"), Some(3), 6),
    ("tamal", Region::Text("norte"), None, 3),
    ("pozole", Region::Text("centro"), Some(2), 4),
    ("sopa", Region::Text("sur"), None, 2),
    ("chile", Region::Text("centro"), Some(5), 1),
    ("atole", Region::Number(10), None, 2),
    ("elote", Region::Number(9), Some(1), 1),
];

#[derive(Clone, Copy)]
enum Region {
    Text(&'static str),
    Number(i64),
}

impl Region {
    fn value(self) -> PropertyValue {
        match self {
            Region::Text(t) => s(t),
            Region::Number(n) => PropertyValue::Int(n),
        }
    }
}

async fn kitchen() -> Graph {
    let g = Graph::in_memory().await.unwrap();
    let kitchen = g.add_node(Node::new("Cocina").with_property("nombre", s("casa"))).await.unwrap();
    for (name, region, heat, servings) in RECIPES {
        let mut n = Node::new("Receta")
            .with_property("nombre", s(name))
            .with_property("region", region.value())
            .with_property("porciones", PropertyValue::Int(servings));
        if let Some(h) = heat {
            n = n.with_property("picante", PropertyValue::Int(h));
        }
        let id = g.add_node(n).await.unwrap();
        g.add_edge(Edge::new(id, kitchen, "EN")).await.unwrap();
    }
    g
}

/// The `from` of each path, with the same rows.
const PATHS: [(&str, &str); 3] = [
    ("nodes", "(r:Receta)"),
    ("one hop", "(r:Receta)-[:EN]->(c:Cocina)"),
    ("several patterns", "(r:Receta), (c:Cocina)"),
];

async fn values(g: &Graph, q: &str) -> Vec<Vec<PropertyValue>> {
    let r = g.execute_nql(q).await.unwrap_or_else(|e| panic!("{q}\n{e}"));
    r.rows()
        .iter()
        .map(|row| r.columns.iter().map(|c| row.get(c).cloned().unwrap_or(PropertyValue::Null)).collect())
        .collect()
}

#[tokio::test]
async fn the_aggregates_give_the_same_by_every_path() {
    let g = kitchen().await;
    let heats: Vec<i64> = RECIPES.iter().filter_map(|r| r.2).collect();
    let expected = vec![vec![
        PropertyValue::Int(RECIPES.len() as i64),
        PropertyValue::Int(heats.len() as i64),
        PropertyValue::Float(heats.iter().sum::<i64>() as f64),
        PropertyValue::Float(heats.iter().sum::<i64>() as f64 / heats.len() as f64),
        PropertyValue::Int(*heats.iter().min().unwrap()),
        PropertyValue::Int(*heats.iter().max().unwrap()),
        PropertyValue::Float(heats.iter().map(|h| h * 2).sum::<i64>() as f64),
    ]];
    for (path, from) in PATHS {
        let q = format!(
            "find count(*), count(r.picante), sum(r.picante), avg(r.picante), min(r.picante), max(r.picante), \
             sum(r.picante * 2) from {from}"
        );
        assert_eq!(values(&g, &q).await, expected, "{path}");
    }
}

#[tokio::test]
async fn no_values_give_null_by_every_path() {
    let g = kitchen().await;
    for (path, from) in PATHS {
        // No recipe has `dulce`: present values, none.
        let q = format!("find count(r.dulce), sum(r.dulce), avg(r.dulce), min(r.dulce), max(r.dulce) from {from}");
        assert_eq!(
            values(&g, &q).await,
            [[PropertyValue::Int(0), PropertyValue::Float(0.0), PropertyValue::Null, PropertyValue::Null, PropertyValue::Null]],
            "{path}"
        );
    }
}

/// With no rows, SQL's way: aggregates without keys give one row (count 0,
/// sum 0, the rest null); with keys, no group and no row. Until 0.11.20 the
/// one-hop path gave no row without keys.
#[tokio::test]
async fn no_rows_give_one_row_without_keys_by_every_path() {
    let g = kitchen().await;
    let two_hops = ("two hops", "(r:Receta)-[:EN]->(c:Cocina)<-[:EN]-(o:Receta)");
    let one_row = vec![vec![
        PropertyValue::Int(0),
        PropertyValue::Int(0),
        PropertyValue::Float(0.0),
        PropertyValue::Null,
        PropertyValue::Null,
        PropertyValue::Null,
    ]];
    for (path, from) in PATHS.into_iter().chain([two_hops]) {
        // No recipe serves more than 100; and no node is a `Postre`.
        let empty = from.replacen("(r:Receta)", "(r:Postre)", 1);
        for (q, why) in [
            (format!("{from} where r.porciones > 100"), "where"),
            (empty, "no match"),
        ] {
            let aggregates = format!(
                "find count(*), count(r.picante), sum(r.picante), avg(r.picante), min(r.picante), max(r.picante) from {q}"
            );
            assert_eq!(values(&g, &aggregates).await, one_row, "{path}, {why}");
            let alias = format!("find count(*) as n from {q}");
            assert_eq!(values(&g, &alias).await, [[PropertyValue::Int(0)]], "{path}, {why}, alias");
            let grouped = format!("find r.region, count(*) from {q} group by r.region");
            assert!(values(&g, &grouped).await.is_empty(), "{path}, {why}, group by");
            let implicit = format!("find r.region, count(*) from {q}");
            assert!(values(&g, &implicit).await.is_empty(), "{path}, {why}, implicit keys");
        }
    }
}

#[tokio::test]
async fn groups_come_in_the_order_they_first_appear_by_every_path() {
    let g = kitchen().await;
    // The order of the rows is the order in which a pattern of one node
    // reads the recipes; the groups follow it.
    let scan = values(&g, "find r.region, r.picante from (r:Receta)").await;
    let mut expected: Vec<(PropertyValue, i64, i64)> = Vec::new();
    for row in &scan {
        let present = i64::from(row[1] != PropertyValue::Null);
        match expected.iter_mut().find(|(k, _, _)| *k == row[0]) {
            Some(e) => {
                e.1 += 1;
                e.2 += present;
            }
            None => expected.push((row[0].clone(), 1, present)),
        }
    }
    let expected: Vec<Vec<PropertyValue>> = expected
        .into_iter()
        .map(|(k, n, present)| vec![k, PropertyValue::Int(n), PropertyValue::Int(present)])
        .collect();
    // The numeric keys are numbers, not text.
    assert!(expected.iter().any(|row| row[0] == PropertyValue::Int(10)));
    for (path, from) in PATHS {
        let q = format!("find r.region, count(*), count(r.picante) from {from} group by r.region");
        assert_eq!(values(&g, &q).await, expected, "{path}");
    }
}

#[tokio::test]
async fn a_missing_key_is_a_null_group_by_every_path() {
    let g = kitchen().await;
    for (path, from) in PATHS {
        let q = format!("find r.picante, count(*) from {from} group by r.picante");
        let rows = values(&g, &q).await;
        let missing = RECIPES.iter().filter(|r| r.2.is_none()).count() as i64;
        assert!(rows.contains(&vec![PropertyValue::Null, PropertyValue::Int(missing)]), "{path}: {rows:?}");
    }
}

#[tokio::test]
async fn properties_next_to_an_aggregate_group_without_group_by_by_every_path() {
    let g = kitchen().await;
    for (path, from) in PATHS {
        let explicit = values(&g, &format!("find r.region, count(*), sum(r.porciones) from {from} group by r.region")).await;
        let implicit = values(&g, &format!("find r.region, count(*), sum(r.porciones) from {from}")).await;
        assert_eq!(implicit, explicit, "{path}");
        assert_eq!(implicit.len(), 5, "{path}: one row per region");
    }
}

// Implicit grouping with the key on either side of a hop. Until 0.11.10 the
// one-hop path without `group by` put every match in one group and returned
// one row: the key of the first match next to the total.
//
// Fictional domain: authors of an invented country and the cities they live
// in. Some authors live nowhere; some cities have no authors.

use proptest::prelude::*;
use std::collections::BTreeMap;

const CITIES: [&str; 6] = ["Aurel", "Bresca", "Coyal", "Dunas", "Esmer", "Fresno"];
const GENRES: [&str; 3] = ["novela", "poesía", "ensayo"];

/// One author per entry: (city it lives in, if any; genre; year).
async fn authors(people: &[(Option<usize>, usize, i64)]) -> Graph {
    let g = Graph::in_memory().await.unwrap();
    let mut cities = Vec::new();
    for c in CITIES {
        cities.push(g.add_node(Node::new("Ciudad").with_property("nombre", s(c))).await.unwrap());
    }
    for (i, (city, genre, year)) in people.iter().enumerate() {
        let a = g
            .add_node(
                Node::new("Autor")
                    .with_property("nombre", s(&format!("autor{i}")))
                    .with_property("genero", s(GENRES[*genre]))
                    .with_property("anio", PropertyValue::Int(*year)),
            )
            .await
            .unwrap();
        if let Some(c) = city {
            g.add_edge(Edge::new(a, cities[*c], "VIVE_EN")).await.unwrap();
        }
    }
    g
}

/// The rows as `key|n|max` strings, sorted, for comparing as sets.
async fn keyed(g: &Graph, q: &str) -> Vec<String> {
    let mut out: Vec<String> = values(g, q)
        .await
        .into_iter()
        .map(|row| {
            row.iter()
                .map(|v| match v {
                    PropertyValue::String(t) => t.clone(),
                    PropertyValue::Int(i) => i.to_string(),
                    other => format!("{other:?}"),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect();
    out.sort();
    out
}

/// What each grouping must give, counted in Rust over the same data.
fn expected(people: &[(Option<usize>, usize, i64)], by_city: bool, min_count: i64) -> Vec<String> {
    let mut groups: BTreeMap<&str, (i64, i64)> = BTreeMap::new();
    for (city, genre, year) in people {
        let Some(c) = city else { continue };
        let key = if by_city { CITIES[*c] } else { GENRES[*genre] };
        let e = groups.entry(key).or_insert((0, i64::MIN));
        e.0 += 1;
        e.1 = e.1.max(*year);
    }
    let mut out: Vec<String> = groups
        .into_iter()
        .filter(|(_, (n, _))| *n >= min_count)
        .map(|(k, (n, max))| format!("{k}|{n}|{max}"))
        .collect();
    out.sort();
    out
}

/// The `from` of each path; every one gives one row per author with a city.
const HOP_PATHS: [(&str, &str); 3] = [
    ("one hop", "(a:Autor)-[:VIVE_EN]->(c:Ciudad)"),
    ("one hop, reversed", "(c:Ciudad)<-[:VIVE_EN]-(a:Autor)"),
    ("several patterns", "(a:Autor), (a)-[:VIVE_EN]->(c:Ciudad)"),
];

async fn check_grouping(people: &[(Option<usize>, usize, i64)]) {
    let g = authors(people).await;
    for (path, from) in HOP_PATHS {
        for (key, by_city) in [("c.nombre", true), ("a.genero", false)] {
            let want = expected(people, by_city, 1);
            let implicit = keyed(&g, &format!("find {key}, count(a), max(a.anio) from {from}")).await;
            let explicit = keyed(&g, &format!("find {key}, count(a), max(a.anio) from {from} group by {key}")).await;
            assert_eq!(implicit, want, "{path}, {key}, implicit");
            assert_eq!(explicit, want, "{path}, {key}, explicit");
            let having = keyed(&g, &format!("find {key}, count(a), max(a.anio) from {from} group by {key} having count(a) >= 2")).await;
            assert_eq!(having, expected(people, by_city, 2), "{path}, {key}, having");
        }
    }
}

#[tokio::test]
async fn implicit_grouping_keys_on_either_side_of_a_hop() {
    // Aurel 3, Bresca 2, Coyal 1, Dunas and Esmer none; one author with no city.
    let people = [
        (Some(0), 0, 1990),
        (Some(0), 1, 2001),
        (Some(1), 0, 1985),
        (Some(0), 2, 1979),
        (None, 1, 2010),
        (Some(1), 2, 1999),
        (Some(2), 0, 2005),
    ];
    check_grouping(&people).await;
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]

    /// ∀ data: grouping without `group by` gives what the explicit
    /// `group by` gives, and both give the groups counted by hand.
    #[test]
    fn implicit_grouping_matches_the_explicit_one_and_a_count_by_hand(
        people in proptest::collection::vec(
            (proptest::option::weighted(0.85, 0usize..CITIES.len()), 0usize..GENRES.len(), 1950i64..2020),
            0..60,
        ),
    ) {
        tokio::runtime::Runtime::new().unwrap().block_on(check_grouping(&people));
    }
}
