//! Modo `universes` de `retrieval_quality`: la búsqueda dentro de un conjunto
//! de candidatos frente a la búsqueda exhaustiva sobre ese conjunto.
//!
//! El modo por defecto mide la recuperación sobre el corpus entero. Este mide
//! lo que cambia cuando la búsqueda corre dentro de un universo (un conjunto
//! de candidatos, `CandidateSet::ids`), con texto y vectores reales:
//!
//! - **Rama vectorial.** Los 40 candidatos que entrega dentro del universo
//!   (k = 10, overfetch 4) contra `rank_exact` sobre los vectores del
//!   universo. Por debajo de `exact_over_allowed_limit` la ruta es exacta y
//!   tiene que dar los mismos ids en el mismo orden: si no, el bench se
//!   detiene, porque es un bug y no una cifra. Por encima, el recorrido
//!   filtrado del grafo HNSW, y se mide su recall: el de los ids y el que
//!   cuenta como acierto todo candidato a distancia no mayor que la del
//!   último exacto (los empates de un universo con duplicados no lo
//!   castigan). Y el recall@10 contra el oro de la ruta y de la exhaustiva.
//! - **Híbrida.** `search_hybrid` con `candidates` sobre el índice completo,
//!   frente a `search_hybrid` sin candidatos sobre un **índice proyectado**:
//!   un grafo aparte con solo los párrafos del universo (los mismos ids, el
//!   mismo texto y los mismos vectores). La rama de texto del primero puntúa
//!   con las estadísticas BM25 del corpus entero; la del segundo, con las
//!   del universo. Se comparan el recall@10 contra el oro y el solapamiento
//!   del top 10. Para separar el efecto de BM25 del de la rama vectorial
//!   también se mide la rama de texto sola, y la rama vectorial del índice
//!   proyectado contra la exhaustiva (encima de 1 024 puntos es un HNSW
//!   aproximado).
//!
//! **Universos.** Se construyen con el oro de las preguntas muestreadas y se
//! completan con párrafos elegidos por un hash del título. Para un tamaño
//! `U`, las preguntas se agrupan en universos disjuntos en el orden de la
//! muestra: una pregunta entra si el oro acumulado no pasa de `U / 2`. Así
//! un universo de 256 lleva unas 40 preguntas, y hacen falta varios para
//! llegar a `NOPALDB_BENCH_UNIVERSE_QUESTIONS` (default 300) por tamaño.
//! Tamaños: 256, 1 500, límite + 1 y 8 000, con el límite calculado en la
//! corrida a partir del tamaño del índice. Además:
//!
//! - **Revocación:** el universo de 8 000 sin el 20 % del relleno y sin un
//!   párrafo del oro de una de cada diez preguntas. Ningún id retirado puede
//!   aparecer en ningún resultado: si aparece, el bench se detiene.
//! - **Duplicados:** un universo de 2 000 (oro hasta 1 000) con cada párrafo
//!   copiado tres veces más, 8 000 miembros. Las copias se añaden al grafo
//!   al final, porque cambian el tamaño del índice (y su límite) y las
//!   estadísticas de texto; el límite se recalcula. Una copia cuenta como su
//!   original para el oro.
//!
//! **Salida.** Una tabla por celda en stdout y, con `NOPALDB_BENCH_JSON`, un
//! JSON con los valores por pregunta de cada celda (solo números: ni texto,
//! ni títulos, ni ids). No es el JSON del gate ni se compara con su línea
//! base. La construcción del HNSW en paralelo no es determinista: para ver
//! la dispersión, corre el modo varias veces con un JSON por corrida.
//!
//! Correr: `NOPALDB_BENCH_MODE=universes NOPALDB_BENCH_DATA=<dir> make bench
//! BENCH=retrieval_quality`. `NOPALDB_BENCH_EF` (default `30,100`),
//! `NOPALDB_BENCH_QUESTIONS` (la muestra, default 1000, semilla 212).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use nopaldb::embeddings::{exact_over_allowed_limit, rank_exact};
use nopaldb::types::{Node, NodeId};
use nopaldb::{CandidateSet, Graph, HybridFilter, HybridQuery, VectorPath};

use super::{build, env_or, env_usize, read_f32, read_jsonl, s, sample, Question, MODEL};

/// Fused results per query, and candidates per branch (`K × OVERFETCH`).
const K: usize = 10;
const OVERFETCH: usize = 4;
const BRANCH: usize = K * OVERFETCH;

/// FNV-1a over `bytes`, started from `seed`: the fill order of a universe.
fn hash(seed: u64, bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64 ^ seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// One universe: its members and the questions evaluated in it.
struct Universe {
    members: Vec<NodeId>,
    /// Indices into `questions`, with the gold that is still a member.
    questions: Vec<(usize, HashSet<NodeId>)>,
}

/// The corpus as the universes need it: ids, texts and vectors by row.
struct Rows {
    ids: Vec<NodeId>,
    titles: Vec<String>,
    texts: Vec<String>,
    vectors: Vec<Vec<f32>>,
    row_of: HashMap<NodeId, usize>,
}

/// Universes of `size` built from `picked` in order, until `want`
/// questions are covered.
fn universes(size: usize, picked: &[usize], gold_of: &dyn Fn(usize) -> HashSet<NodeId>, rows: &Rows, want: usize) -> Vec<Universe> {
    let budget = size / 2;
    let mut out = Vec::new();
    let mut gold: HashSet<NodeId> = HashSet::new();
    let mut qs: Vec<(usize, HashSet<NodeId>)> = Vec::new();
    let mut covered = 0;
    let close = |gold: &mut HashSet<NodeId>, qs: &mut Vec<(usize, HashSet<NodeId>)>, out: &mut Vec<Universe>| {
        let seed = (size as u64) << 16 | out.len() as u64;
        let mut fill: Vec<(u64, usize)> =
            (0..rows.ids.len()).filter(|r| !gold.contains(&rows.ids[*r])).map(|r| (hash(seed, rows.titles[r].as_bytes()), r)).collect();
        fill.sort_unstable();
        let mut members: Vec<NodeId> = gold.iter().copied().collect();
        members.sort();
        members.extend(fill.iter().take(size.saturating_sub(gold.len())).map(|(_, r)| rows.ids[*r]));
        out.push(Universe { members, questions: std::mem::take(qs) });
        gold.clear();
    };
    for &i in picked {
        if covered >= want {
            break;
        }
        let g = gold_of(i);
        if g.len() > budget {
            continue;
        }
        if gold.union(&g).count() > budget {
            close(&mut gold, &mut qs, &mut out);
        }
        gold.extend(g.iter().copied());
        qs.push((i, g));
        covered += 1;
    }
    if !qs.is_empty() {
        close(&mut gold, &mut qs, &mut out);
    }
    out
}

/// A graph with only `members`: the same ids, texts and vectors, its own
/// text statistics. The reference the candidate set is compared against.
async fn projected(members: &[NodeId], rows: &Rows, copy_of: &HashMap<NodeId, NodeId>) -> Graph {
    let g = Graph::in_memory().await.expect("in-memory graph");
    let row = |id: &NodeId| rows.row_of[copy_of.get(id).unwrap_or(id)];
    let nodes: Vec<Node> = members
        .iter()
        .map(|id| {
            let r = row(id);
            let mut n = Node::new("Chunk").with_property("title", s(&rows.titles[r])).with_property("text", s(&rows.texts[r]));
            n.id = *id;
            n
        })
        .collect();
    g.add_nodes_batch(nodes).await.expect("projected nodes");
    let items = members.iter().map(|id| (*id, rows.vectors[row(id)].clone())).collect();
    g.add_node_embeddings(MODEL, items).await.expect("projected embeddings");
    g.create_index("Chunk", "text", nopaldb::index::IndexType::FullText).await.expect("projected fulltext");
    g.get_or_build_embedding_index(MODEL).await.expect("projected hnsw");
    g
}

/// Per-question values of one cell.
#[derive(Default)]
struct Cell {
    /// Vector branch inside the universe against the exhaustive top 40.
    recall_ids: Vec<f64>,
    recall_dist: Vec<f64>,
    /// Recall@10 against the gold: the route's vector top 10, the exhaustive one.
    gold_vector: Vec<f64>,
    gold_exact: Vec<f64>,
    /// The projected index's vector branch against the exhaustive top 40.
    projected_vector: Vec<f64>,
    /// Hybrid recall@10 against the gold, and the top-10 overlap.
    hybrid_set: Vec<f64>,
    hybrid_projected: Vec<f64>,
    hybrid_overlap: Vec<f64>,
    /// The text branch alone, same comparison.
    text_set: Vec<f64>,
    text_projected: Vec<f64>,
    text_overlap: Vec<f64>,
    /// Hybrid latency, candidate set and projected index (informative).
    ms_set: Vec<f64>,
    ms_projected: Vec<f64>,
    paths: HashMap<String, usize>,
    rounds: Vec<usize>,
}

fn mean(v: &[f64]) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    v.iter().sum::<f64>() / v.len() as f64
}

fn median(v: &[f64]) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    s[s.len() / 2]
}

fn gold_recall(top: &[NodeId], gold: &HashSet<NodeId>, copy_of: &HashMap<NodeId, NodeId>) -> f64 {
    let found: HashSet<NodeId> =
        top.iter().take(K).map(|id| *copy_of.get(id).unwrap_or(id)).filter(|id| gold.contains(id)).collect();
    found.len() as f64 / gold.len() as f64
}

fn overlap(a: &[NodeId], b: &[NodeId]) -> f64 {
    let a: HashSet<&NodeId> = a.iter().take(K).collect();
    let n = b.iter().take(K).filter(|id| a.contains(id)).count();
    n as f64 / K.min(a.len().max(1)) as f64
}

fn path_name(p: Option<VectorPath>) -> String {
    p.map_or("none".into(), |p| format!("{p:?}"))
}

impl Cell {
    fn json(&self, name: &str, size: usize, ef: usize, universes: usize, limit: usize) -> serde_json::Value {
        serde_json::json!({
            "cell": name,
            "size": size,
            "ef": ef,
            "universes": universes,
            "limit": limit,
            "questions": self.recall_ids.len(),
            "paths": self.paths,
            "rounds": self.rounds,
            "recall_ids": self.recall_ids,
            "recall_dist": self.recall_dist,
            "gold_vector": self.gold_vector,
            "gold_exact": self.gold_exact,
            "projected_vector": self.projected_vector,
            "hybrid_set": self.hybrid_set,
            "hybrid_projected": self.hybrid_projected,
            "hybrid_overlap": self.hybrid_overlap,
            "text_set": self.text_set,
            "text_projected": self.text_projected,
            "text_overlap": self.text_overlap,
            "ms_set": self.ms_set,
            "ms_projected": self.ms_projected,
        })
    }

    fn row(&self, name: &str, size: usize, ef: usize, universes: usize) -> String {
        let low = self.recall_dist.iter().filter(|r| **r < 0.8).count() as f64 / self.recall_dist.len().max(1) as f64;
        let mut paths: Vec<String> = self.paths.iter().map(|(p, n)| format!("{p} {n}")).collect();
        paths.sort();
        format!(
            "| {name} | {size} | {ef} | {universes} | {} | {} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} | {:.2} | {:.2} |",
            self.recall_ids.len(),
            paths.join(", "),
            mean(&self.recall_ids),
            mean(&self.recall_dist),
            low,
            mean(&self.gold_vector),
            mean(&self.gold_exact),
            mean(&self.projected_vector),
            mean(&self.hybrid_set),
            mean(&self.hybrid_projected),
            mean(&self.hybrid_overlap),
            mean(&self.text_set),
            mean(&self.text_projected),
            median(&self.ms_set),
            median(&self.ms_projected),
        )
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// Recall of `got` against the exhaustive `exact`: by id, and counting any
/// candidate no farther than the last exact one (ties among duplicates).
fn recall(got: &[(NodeId, f32)], exact: &[(NodeId, f32)]) -> (f64, f64) {
    if exact.is_empty() {
        return (1.0, 1.0);
    }
    let want: HashSet<NodeId> = exact.iter().map(|(id, _)| *id).collect();
    let by_id = got.iter().filter(|(id, _)| want.contains(id)).count();
    let bound = exact.last().unwrap().1 + 1e-5;
    let by_dist = got.iter().take(exact.len()).filter(|(_, d)| *d <= bound).count();
    (by_id as f64 / exact.len() as f64, by_dist as f64 / exact.len() as f64)
}

/// The vector branch of `g` for `vector` (k = 40 fused results of a
/// vector-only query are its 40 candidates), with its route and rounds.
async fn vector_branch(
    g: &Graph,
    vector: &[f32],
    ef: usize,
    candidates: Option<&[NodeId]>,
) -> (Vec<(NodeId, f32)>, Option<VectorPath>, usize) {
    let mut q = HybridQuery::new();
    q.vector = Some((vector.to_vec(), MODEL.into()));
    q.k = BRANCH;
    q.overfetch = 1;
    q.ef_search = Some(ef);
    if let Some(c) = candidates {
        q.candidates = CandidateSet::ids(c.iter().copied());
    }
    let e = g.search_hybrid_explain(q).await.expect("vector branch");
    assert_eq!(e.candidates, BRANCH);
    let hits = e.hits.iter().map(|h| (h.node_id, h.vector_distance.expect("vector distance"))).collect();
    (hits, e.vector_path, e.vector_search.map_or(0, |v| v.rounds))
}

async fn fused(g: &Graph, text: &str, vector: Option<&[f32]>, ef: usize, candidates: Option<&[NodeId]>) -> Vec<NodeId> {
    let mut q = HybridQuery::new();
    q.text = Some(text.to_string());
    q.vector = vector.map(|v| (v.to_vec(), MODEL.into()));
    q.k = K;
    q.overfetch = OVERFETCH;
    q.ef_search = Some(ef);
    q.filter = Some(HybridFilter { label: Some("Chunk".into()), props: vec![] });
    if let Some(c) = candidates {
        q.candidates = CandidateSet::ids(c.iter().copied());
    }
    g.search_hybrid(q).await.unwrap_or_else(|e| panic!("hybrid: {e}")).into_iter().map(|h| h.node_id).collect()
}

struct Ctx<'a> {
    graph: &'a Graph,
    rows: &'a Rows,
    questions: &'a [Question],
    qvectors: &'a [Vec<f32>],
    copy_of: &'a HashMap<NodeId, NodeId>,
}

/// Measures every question of `us` at `ef`. `revoked` ids must never come
/// back from the candidate-set searches.
async fn measure(ctx: &Ctx<'_>, us: &[Universe], ef: usize, revoked: &HashSet<NodeId>) -> Cell {
    let mut cell = Cell::default();
    for u in us {
        let proj = projected(&u.members, ctx.rows, ctx.copy_of).await;
        let vectors: Vec<(NodeId, &[f32])> =
            u.members.iter().map(|id| (*id, ctx.rows.vectors[ctx.rows.row_of[ctx.copy_of.get(id).unwrap_or(id)]].as_slice())).collect();
        for (i, gold) in &u.questions {
            if gold.is_empty() {
                continue;
            }
            let qv = &ctx.qvectors[*i];
            let text = &ctx.questions[*i].text;
            let exact = rank_exact(qv, vectors.iter().map(|(id, v)| (*id, *v)), BRANCH);

            let (got, path, rounds) = vector_branch(ctx.graph, qv, ef, Some(&u.members)).await;
            if path == Some(VectorPath::ExactOverAllowed) {
                let ids: Vec<NodeId> = got.iter().map(|(id, _)| *id).collect();
                let want: Vec<NodeId> = exact.iter().map(|(id, _)| *id).collect();
                assert_eq!(ids, want, "BUG: the exact route differs from the exhaustive ranking");
                for ((_, a), (_, b)) in got.iter().zip(&exact) {
                    assert!((a - b).abs() < 1e-5, "BUG: exact route distance {a} vs {b}");
                }
            }
            assert!(got.iter().all(|(id, _)| !revoked.contains(id)), "BUG: a revoked id came back");
            let (by_id, by_dist) = recall(&got, &exact);
            cell.recall_ids.push(by_id);
            cell.recall_dist.push(by_dist);
            *cell.paths.entry(path_name(path)).or_default() += 1;
            cell.rounds.push(rounds);
            let route_top: Vec<NodeId> = got.iter().map(|(id, _)| *id).collect();
            let exact_top: Vec<NodeId> = exact.iter().map(|(id, _)| *id).collect();
            cell.gold_vector.push(gold_recall(&route_top, gold, ctx.copy_of));
            cell.gold_exact.push(gold_recall(&exact_top, gold, ctx.copy_of));

            let (pv, _, _) = vector_branch(&proj, qv, ef, None).await;
            cell.projected_vector.push(recall(&pv, &exact).1);

            let t = Instant::now();
            let hs = fused(ctx.graph, text, Some(qv), ef, Some(&u.members)).await;
            cell.ms_set.push(ms(t.elapsed()));
            let t = Instant::now();
            let hp = fused(&proj, text, Some(qv), ef, None).await;
            cell.ms_projected.push(ms(t.elapsed()));
            assert!(hs.iter().all(|id| !revoked.contains(id)), "BUG: a revoked id came back (hybrid)");
            cell.hybrid_set.push(gold_recall(&hs, gold, ctx.copy_of));
            cell.hybrid_projected.push(gold_recall(&hp, gold, ctx.copy_of));
            cell.hybrid_overlap.push(overlap(&hp, &hs));

            let ts = fused(ctx.graph, text, None, ef, Some(&u.members)).await;
            let tp = fused(&proj, text, None, ef, None).await;
            assert!(ts.iter().all(|id| !revoked.contains(id)), "BUG: a revoked id came back (text)");
            cell.text_set.push(gold_recall(&ts, gold, ctx.copy_of));
            cell.text_projected.push(gold_recall(&tp, gold, ctx.copy_of));
            cell.text_overlap.push(overlap(&tp, &ts));
        }
        proj.close().await.expect("close projected");
    }
    cell
}

pub(crate) fn run(dir: &Path) {
    let model = env_or("NOPALDB_BENCH_MODEL", "minilm");
    let n_questions = env_usize("NOPALDB_BENCH_QUESTIONS", 1000);
    let want = env_usize("NOPALDB_BENCH_UNIVERSE_QUESTIONS", 300);
    let efs: Vec<usize> = env_or("NOPALDB_BENCH_EF", "30,100").split(',').map(|x| x.trim().parse().expect("ef")).collect();

    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).expect("manifest.json")).expect("manifest");
    let dim = manifest["models"][&model]["dim"].as_u64().expect("model dim") as usize;
    let questions = super::read_questions(dir);
    let qvectors = read_f32(&dir.join(format!("{model}.questions.f32")), dim);
    assert_eq!(questions.len(), qvectors.len());
    let picked = sample(questions.len(), n_questions, 212);
    let evaluated: HashSet<usize> = picked.iter().copied().collect();

    let chunks = read_jsonl(&dir.join("chunks.jsonl"));
    let vectors = read_f32(&dir.join(format!("{model}.chunks.f32")), dim);

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let cells = rt.block_on(async {
        let c = build(dir, &model, &questions, &evaluated).await;
        let titles: Vec<String> = chunks.iter().map(|c| c["title"].as_str().unwrap().to_string()).collect();
        let ids: Vec<NodeId> = titles.iter().map(|t| c.chunk_of_title[t]).collect();
        let rows = Rows {
            row_of: ids.iter().enumerate().map(|(r, id)| (*id, r)).collect(),
            ids,
            titles,
            texts: chunks.iter().map(|c| c["text"].as_str().unwrap().to_string()).collect(),
            vectors,
        };
        let gold_of = |i: usize| -> HashSet<NodeId> { questions[i].gold.iter().map(|t| c.chunk_of_title[t]).collect() };
        let index = c.graph.get_or_build_embedding_index(MODEL).await.expect("hnsw");
        let limit = exact_over_allowed_limit(index.read().unwrap().len());
        eprintln!("index {} points, exact limit {limit}", index.read().unwrap().len());

        println!(
            "| celda | tamaño | ef | universos | preguntas | rutas | recall ids | recall dist | < 0.8 | oro r@10 ruta | oro r@10 exh. | vector proy. | híbrida conj. | híbrida proy. | solap. top10 | texto conj. | texto proy. | ms conj. | ms proy. |"
        );
        println!("|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|");
        let mut out = Vec::new();
        let none = HashSet::new();
        let no_copies = HashMap::new();
        let ctx = Ctx { graph: &c.graph, rows: &rows, questions: &questions, qvectors: &qvectors, copy_of: &no_copies };

        let sizes = [("tenant", 256), ("tenant", 1_500), ("limit+1", limit + 1), ("tenant", 8_000)];
        let mut big = Vec::new();
        for (name, size) in sizes {
            let us = universes(size, &picked, &gold_of, &rows, want);
            for &ef in &efs {
                let t = Instant::now();
                let cell = measure(&ctx, &us, ef, &none).await;
                eprintln!("{name} {size} ef {ef}: {} questions in {:.0} s", cell.recall_ids.len(), t.elapsed().as_secs_f64());
                println!("{}", cell.row(name, size, ef, us.len()));
                out.push(cell.json(name, size, ef, us.len(), limit));
            }
            if size == 8_000 {
                big = us;
            }
        }

        // Revocation: the 8 000 universe without 20 % of its fill and one
        // gold paragraph of every tenth question.
        let u = big.into_iter().next().expect("an 8 000 universe");
        let gold_all: HashSet<NodeId> = u.questions.iter().flat_map(|(_, g)| g.iter().copied()).collect();
        let mut revoked: HashSet<NodeId> = u
            .members
            .iter()
            .filter(|id| !gold_all.contains(id) && hash(515, id.as_bytes()).is_multiple_of(5))
            .copied()
            .collect();
        for (j, (_, g)) in u.questions.iter().enumerate() {
            if j % 10 == 0 {
                let mut g: Vec<NodeId> = g.iter().copied().collect();
                g.sort();
                revoked.insert(g[0]);
            }
        }
        let kept = Universe {
            members: u.members.iter().filter(|id| !revoked.contains(id)).copied().collect(),
            questions: u
                .questions
                .iter()
                .map(|(i, g)| (*i, g.iter().filter(|id| !revoked.contains(id)).copied().collect()))
                .collect(),
        };
        let size = kept.members.len();
        let kept = [kept];
        for &ef in &efs {
            let cell = measure(&ctx, &kept, ef, &revoked).await;
            println!("{}", cell.row("revocation", size, ef, 1));
            out.push(cell.json("revocation", size, ef, 1, limit));
        }

        // Duplicates: a 2 000 universe, each paragraph three more times.
        // Added last: the copies change the index size and the text stats.
        let base = universes(2_000, &picked, &gold_of, &rows, want).into_iter().next().expect("a 2 000 universe");
        let mut copy_of: HashMap<NodeId, NodeId> = HashMap::new();
        let mut copies = Vec::new();
        let mut items = Vec::new();
        for id in &base.members {
            let r = rows.row_of[id];
            for _ in 0..3 {
                let n = Node::new("Chunk").with_property("title", s(&rows.titles[r])).with_property("text", s(&rows.texts[r]));
                copy_of.insert(n.id, *id);
                items.push((n.id, rows.vectors[r].clone()));
                copies.push(n);
            }
        }
        let mut members = base.members.clone();
        members.extend(copies.iter().map(|n| n.id));
        c.graph.add_nodes_batch(copies).await.expect("copies");
        c.graph.add_node_embeddings(MODEL, items).await.expect("copy embeddings");
        let index = c.graph.get_or_build_embedding_index(MODEL).await.expect("hnsw");
        let limit = exact_over_allowed_limit(index.read().unwrap().len());
        eprintln!("with copies: index {} points, exact limit {limit}", index.read().unwrap().len());
        let dup = [Universe { members, questions: base.questions }];
        let ctx = Ctx { copy_of: &copy_of, ..ctx };
        for &ef in &efs {
            let cell = measure(&ctx, &dup, ef, &none).await;
            println!("{}", cell.row("duplicates x4", dup[0].members.len(), ef, 1));
            out.push(cell.json("duplicates x4", dup[0].members.len(), ef, 1, limit));
        }
        c.graph.close().await.expect("close");
        out
    });

    if let Ok(path) = std::env::var("NOPALDB_BENCH_JSON") {
        let report = serde_json::json!({ "mode": "universes", "model": model, "sample": picked.len(), "cells": cells });
        let text = serde_json::to_string(&report).expect("json") + "\n";
        std::fs::write(&path, text).unwrap_or_else(|e| panic!("{path}: {e}"));
    }
}
