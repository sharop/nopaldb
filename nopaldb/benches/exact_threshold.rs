//! Exacto sobre el conjunto permitido vs HNSW filtrado (#254).
//!
//! La búsqueda híbrida con filtro elige entre dos caminos para la rama
//! vectorial (`Graph::vector_path`):
//!
//! - **exacto**: lee del índice los vectores de los ids permitidos
//!   (`HnswIndex::vectors_for`) y los puntúa todos (`rank_exact`);
//! - **filtrado**: recorre el grafo HNSW aplicando el filtro
//!   (`search_knn_filtered_explained`), aproximado, con escalada de `ef`.
//!
//! El umbral que los separa se midió en 0.5.5, cuando el exacto leía cada
//! vector del storage. Este bench mide los dos caminos tal como los llama la
//! búsqueda híbrida (k = 10 × overfetch 4 = 40 candidatos) sobre un índice
//! de `N` puntos, con conjuntos permitidos al azar de varios tamaños y en
//! 64, 384 y 1024 dimensiones. Imprime una tabla Markdown, la de
//! `docs/HYBRID_SEARCH.md` § Cost.
//!
//! Los datos son los "agrupados" de `retrieval_dims` (100 temas con
//! dimensión intrínseca baja). El filtro es un subconjunto al azar,
//! independiente de los temas: como un filtro por inquilino o por fecha.
//!
//! **Por consulta.** Cada consulta corre los dos caminos seguidos, así que
//! las columnas de cociente (filtrado / exacto) son pareadas: la mediana del
//! cociente por consulta y su intervalo del 95 % por bootstrap. Las rondas
//! son los intentos de la escalada de `ef`; "corto" es la fracción de
//! consultas que terminaron con menos de 40 candidatos (la escalada llegó al
//! tope). El recall es el de los 40 candidatos contra el exacto.
//!
//! **Conjuntos con miembros sin vector** (`NOPALDB_BENCH_SPARSE=1`). La ruta
//! se elige por el tamaño del conjunto, no por cuántos de sus miembros tienen
//! vector (#511). Esta fila toma `límite + 500` ids de los que solo 200 están
//! en el índice: el filtrado recorre el grafo y escala; el exacto puntúa los
//! 200. Junto a ella, lo que costaría contar los miembros con vector antes de
//! elegir la ruta, en un conjunto de `límite + 1` ids todos con vector
//! (`contains` por id, con salida temprana al pasar el límite), como
//! fracción de la mediana del filtrado en ese conjunto.
//!
//! Variables de entorno:
//!
//! - `NOPALDB_BENCH_N` (100000): uno o varios tamaños del índice.
//! - `NOPALDB_BENCH_DIMS` (64,384,1024).
//! - `NOPALDB_BENCH_SETS` (1000,2000,5000,10000,20000,50000): tamaños de los
//!   conjuntos. Acepta `limit-1`, `limit+1` y `2limit`, relativos a
//!   `exact_over_allowed_limit(N)`.
//! - `NOPALDB_BENCH_EFS` (el default de la búsqueda): uno o varios `ef`.
//! - `NOPALDB_BENCH_QUERIES` (40).
//! - `NOPALDB_BENCH_BUILDS` (1): construcciones del índice por tamaño y
//!   dimensión, con otro orden de inserción y otros ids.
//! - `NOPALDB_BENCH_SPARSE` (0): añade las dos filas de arriba.
//! - `NOPALDB_BENCH_JSON`: archivo donde escribir los tiempos y recalls por
//!   consulta de cada celda.
//!
//! ```text
//! cargo bench -p nopaldb --features embeddings-index --bench exact_threshold
//! ```

use std::collections::HashSet;
use std::time::{Duration, Instant};

use nopaldb::embeddings::{exact_over_allowed_limit, rank_exact, HnswIndex, DEFAULT_EF_SEARCH};
use nopaldb::types::NodeId;
use serde_json::json;

const CANDIDATES: usize = 40;
const CLUSTERS: usize = 100;
const CLUSTER_DIMS: usize = 16;
const NOISE: f32 = 0.6;
const ISOTROPIC: f32 = 0.05;
const BOOTSTRAP: usize = 2_000;
/// Miembros con vector de la fila de conjuntos dispersos.
const SPARSE_EMBEDDED: usize = 200;

fn env_list(name: &str, default: &[usize]) -> Vec<usize> {
    match std::env::var(name) {
        Ok(v) => v.split(',').map(|x| x.trim().parse().unwrap_or_else(|_| panic!("{name}: {x:?}"))).collect(),
        Err(_) => default.to_vec(),
    }
}

/// Un tamaño de conjunto: fijo o relativo al límite de la ruta exacta.
#[derive(Clone, Copy)]
enum SetSize {
    Fixed(usize),
    LimitMinus1,
    LimitPlus1,
    TwiceLimit,
}

impl SetSize {
    fn resolve(self, limit: usize) -> usize {
        match self {
            SetSize::Fixed(n) => n,
            SetSize::LimitMinus1 => limit - 1,
            SetSize::LimitPlus1 => limit + 1,
            SetSize::TwiceLimit => 2 * limit,
        }
    }
}

fn env_sets() -> Vec<SetSize> {
    let Ok(v) = std::env::var("NOPALDB_BENCH_SETS") else {
        return [1_000, 2_000, 5_000, 10_000, 20_000, 50_000].map(SetSize::Fixed).to_vec();
    };
    v.split(',')
        .map(|x| match x.trim() {
            "limit-1" => SetSize::LimitMinus1,
            "limit+1" => SetSize::LimitPlus1,
            "2limit" => SetSize::TwiceLimit,
            n => SetSize::Fixed(n.parse().unwrap_or_else(|_| panic!("NOPALDB_BENCH_SETS: {n:?}"))),
        })
        .collect()
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }
    fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn next_f32(&mut self) -> f32 {
        ((self.next_u64() >> 40) as f32 + 0.5) / (1u64 << 24) as f32
    }
    fn gauss(&mut self) -> f32 {
        let (u, v) = (self.next_f32(), self.next_f32());
        (-2.0 * u.ln()).sqrt() * (std::f32::consts::TAU * v).cos()
    }
    fn gauss_vec(&mut self, dim: usize) -> Vec<f32> {
        (0..dim).map(|_| self.gauss()).collect()
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
}

fn normalize(mut v: Vec<f32>) -> Vec<f32> {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-12);
    v.iter_mut().for_each(|x| *x /= n);
    v
}

/// `n` puntos agrupados y `q` consultas de la misma distribución.
fn generate(dim: usize, n: usize, q: usize, seed: u64) -> (Vec<Vec<f32>>, Vec<Vec<f32>>) {
    let mut rng = Rng::new(seed);
    let centroids: Vec<Vec<f32>> = (0..CLUSTERS).map(|_| normalize(rng.gauss_vec(dim))).collect();
    let bases: Vec<Vec<Vec<f32>>> = (0..CLUSTERS)
        .map(|_| (0..CLUSTER_DIMS).map(|_| normalize(rng.gauss_vec(dim))).collect())
        .collect();
    let along = NOISE / (CLUSTER_DIMS as f32).sqrt();
    let across = ISOTROPIC / (dim as f32).sqrt();
    let point = |rng: &mut Rng| {
        let c = (rng.next_u64() % CLUSTERS as u64) as usize;
        let mut v = centroids[c].clone();
        for base in &bases[c] {
            let z = along * rng.gauss();
            v.iter_mut().zip(base).for_each(|(x, b)| *x += z * b);
        }
        v.iter_mut().for_each(|x| *x += across * rng.gauss());
        normalize(v)
    };
    let data = (0..n).map(|_| point(&mut rng)).collect();
    let queries = (0..q).map(|_| point(&mut rng)).collect();
    (data, queries)
}

fn percentile(sorted: &[Duration], p: f64) -> Duration {
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

fn median(sorted: &[f64]) -> f64 {
    sorted[(sorted.len() - 1) / 2]
}

/// Mediana de `xs` y su intervalo del 95 % por bootstrap de percentiles.
fn median_ci(xs: &[f64], seed: u64) -> (f64, f64, f64) {
    let mut sorted = xs.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mut rng = Rng::new(seed);
    let mut meds: Vec<f64> = (0..BOOTSTRAP)
        .map(|_| {
            let mut s: Vec<f64> = (0..xs.len()).map(|_| xs[rng.below(xs.len())]).collect();
            s.sort_by(f64::total_cmp);
            median(&s)
        })
        .collect();
    meds.sort_by(f64::total_cmp);
    let at = |p: f64| meds[((BOOTSTRAP - 1) as f64 * p).round() as usize];
    (median(&sorted), at(0.025), at(0.975))
}

fn ms(d: Duration) -> String {
    let ms = d.as_secs_f64() * 1e3;
    if ms >= 10.0 {
        format!("{ms:.0}")
    } else if ms >= 1.0 {
        format!("{ms:.1}")
    } else {
        format!("{ms:.2}")
    }
}

/// El camino exacto, como `Graph::vector_path`.
fn exact(index: &HnswIndex, query: &[f32], set: &HashSet<NodeId>) -> Vec<(NodeId, f32)> {
    let vectors = index.vectors_for(set.iter().copied());
    rank_exact(query, vectors.iter().map(|(id, v)| (*id, v.as_slice())), CANDIDATES)
}

/// Cuántos miembros de `set` tienen vector, parando al pasar `limit`.
fn count_embedded(index: &HnswIndex, set: &HashSet<NodeId>, limit: usize) -> usize {
    let mut n = 0;
    for id in set {
        if index.contains(*id) {
            n += 1;
            if n > limit {
                break;
            }
        }
    }
    n
}

/// Lo medido en una celda, por consulta.
#[derive(Default)]
struct Cell {
    exact: Vec<Duration>,
    filtered: Vec<Duration>,
    recall: Vec<f64>,
    rounds: Vec<usize>,
    short: Vec<bool>,
    ef_final: Vec<usize>,
    count: Vec<Duration>,
}

impl Cell {
    fn run(index: &HnswIndex, queries: &[Vec<f32>], set: &HashSet<NodeId>, ef: usize, limit: usize) -> Self {
        let mut c = Cell::default();
        for query in queries {
            let t = Instant::now();
            let truth = exact(index, query, set);
            c.exact.push(t.elapsed());

            let t = Instant::now();
            let out = index.search_knn_filtered_explained(query, CANDIDATES, ef, |id| set.contains(id)).expect("filtered");
            c.filtered.push(t.elapsed());

            let t = Instant::now();
            std::hint::black_box(count_embedded(index, set, limit));
            c.count.push(t.elapsed());

            let want: HashSet<NodeId> = truth.iter().map(|(id, _)| *id).collect();
            let hit = out.hits.iter().filter(|(id, _)| want.contains(id)).count();
            c.recall.push(if want.is_empty() { 1.0 } else { hit as f64 / want.len() as f64 });
            c.rounds.push(out.attempts);
            c.short.push(out.underfilled);
            c.ef_final.push(out.ef_used.unwrap_or(0));
        }
        c
    }

    fn ratios(&self) -> Vec<f64> {
        self.filtered.iter().zip(&self.exact).map(|(f, e)| f.as_secs_f64() / e.as_secs_f64().max(1e-9)).collect()
    }

    fn row(&self, label: &str, seed: u64) -> String {
        let (mut e, mut f) = (self.exact.clone(), self.filtered.clone());
        e.sort();
        f.sort();
        let (r, lo, hi) = median_ci(&self.ratios(), seed);
        let mut rounds = self.rounds.clone();
        rounds.sort();
        let mut efs = self.ef_final.clone();
        efs.sort();
        let n = self.recall.len() as f64;
        format!(
            "| {label} | {} | {} | {} | {} | {r:.2} [{lo:.2}, {hi:.2}] | {:.3} | {:.1} % | {} | {:.1} % | {} |",
            ms(percentile(&e, 0.5)),
            ms(percentile(&e, 0.95)),
            ms(percentile(&f, 0.5)),
            ms(percentile(&f, 0.95)),
            self.recall.iter().sum::<f64>() / n,
            100.0 * self.recall.iter().filter(|r| **r < 0.8).count() as f64 / n,
            rounds[(rounds.len() - 1) / 2],
            100.0 * self.short.iter().filter(|s| **s).count() as f64 / n,
            efs[(efs.len() - 1) / 2],
        )
    }

    fn json(&self) -> serde_json::Value {
        let ns = |v: &[Duration]| v.iter().map(|d| d.as_nanos() as u64).collect::<Vec<_>>();
        json!({
            "exact_ns": ns(&self.exact),
            "filtered_ns": ns(&self.filtered),
            "count_ns": ns(&self.count),
            "recall": self.recall,
            "rounds": self.rounds,
            "short": self.short,
            "ef_final": self.ef_final,
        })
    }
}

/// `size` ids distintos de `ids`, al azar (Fisher-Yates parcial).
fn sample(ids: &[NodeId], size: usize, rng: &mut Rng) -> HashSet<NodeId> {
    let mut pool = ids.to_vec();
    let size = size.min(pool.len());
    for i in 0..size {
        let j = i + rng.below(pool.len() - i);
        pool.swap(i, j);
    }
    pool[..size].iter().copied().collect()
}

fn main() {
    let ns = env_list("NOPALDB_BENCH_N", &[100_000]);
    let dims = env_list("NOPALDB_BENCH_DIMS", &[64, 384, 1024]);
    let sets = env_sets();
    let efs = env_list("NOPALDB_BENCH_EFS", &[DEFAULT_EF_SEARCH]);
    let q = env_list("NOPALDB_BENCH_QUERIES", &[40])[0];
    let builds = env_list("NOPALDB_BENCH_BUILDS", &[1])[0];
    let sparse = env_list("NOPALDB_BENCH_SPARSE", &[0])[0] != 0;
    let json_path = std::env::var("NOPALDB_BENCH_JSON").ok();
    let mut cells = Vec::new();

    for &n in &ns {
        let limit = exact_over_allowed_limit(n);
        println!("\nN = {n} puntos (límite exacto {limit}), {q} consultas por celda, {CANDIDATES} candidatos, {builds} construcción(es)\n");
        println!("| dims | build | ef | permitidos | % del índice | exacto p50 | exacto p95 | filtrado p50 | filtrado p95 | filtrado / exacto (mediana [IC 95 %]) | recall | recall < 0.8 | rondas (mediana) | corto | ef final (mediana) |");
        println!("|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|");

        for &dim in &dims {
            let (data, queries) = generate(dim, n, q, 0x5EED + dim as u64);
            for build in 0..builds {
                // Otro orden de inserción y otros ids en cada construcción.
                let mut rng = Rng::new(0xB01D + build as u64 * 7919 + dim as u64);
                let mut order: Vec<usize> = (0..n).collect();
                for i in (1..n).rev() {
                    order.swap(i, rng.below(i + 1));
                }
                let ids: Vec<NodeId> = (0..n).map(|_| NodeId::new_v4()).collect();
                let items = order.iter().map(|&i| (ids[i], data[i].clone())).collect();
                let t = Instant::now();
                let index = HnswIndex::build_batch(items, "m", dim).expect("build");
                eprintln!("N {n}, dims {dim}, build {build}: {:.1} s", t.elapsed().as_secs_f64());

                let mut rng = Rng::new(7 + dim as u64 + build as u64);
                let mut measure = |label: String, kind: &str, size: usize, set: &HashSet<NodeId>, ef: usize| {
                    let cell = Cell::run(&index, &queries, set, ef, limit);
                    println!("{}", cell.row(&label, 11 + size as u64));
                    let mut v = cell.json();
                    v["n"] = json!(n);
                    v["dim"] = json!(dim);
                    v["build"] = json!(build);
                    v["ef"] = json!(ef);
                    v["set"] = json!(size);
                    v["limit"] = json!(limit);
                    v["kind"] = json!(kind);
                    cells.push(v);
                };
                for &size in &sets {
                    let size = size.resolve(limit).min(n);
                    let set = sample(&ids, size, &mut rng);
                    for &ef in &efs {
                        let label = format!("{dim} | {build} | {ef} | {size} | {:.1} %", 100.0 * size as f64 / n as f64);
                        measure(label, "random", size, &set, ef);
                    }
                }
                if sparse {
                    // límite + 500 ids, 200 con vector.
                    let mut set = sample(&ids, SPARSE_EMBEDDED, &mut rng);
                    set.extend((0..limit + 500 - SPARSE_EMBEDDED).map(|_| NodeId::new_v4()));
                    for &ef in &efs {
                        let label = format!("{dim} | {build} | {ef} | {} ({SPARSE_EMBEDDED} con vector) | –", set.len());
                        measure(label, "sparse", set.len(), &set, ef);
                    }
                }
            }
        }
    }

    if let Some(path) = json_path {
        let doc = json!({ "candidates": CANDIDATES, "queries": q, "builds": builds, "cells": cells });
        std::fs::write(&path, serde_json::to_string(&doc).unwrap()).expect("NOPALDB_BENCH_JSON");
        eprintln!("JSON: {path}");
    }
}
