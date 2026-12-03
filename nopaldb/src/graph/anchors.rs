// Anchor resolution: from a text query to the entities it names.
//
// A retrieval pipeline over a knowledge graph starts from a few entities and
// walks from them (`neighborhood`). Picking those entities is a full-text
// search over their names, plus a decision: how many to keep. This module
// makes that decision explicit and reports what it dropped, so the caller
// (or a model) can revise it.
//
// It delegates to `search_hybrid_explain` instead of searching on its own,
// so it cannot drift from the hybrid search: the same index resolution, the
// same label filter, the same universe (`CandidateSet`).

use crate::error::{NopalError, Result};
use crate::types::NodeId;

use super::candidate_set::CandidateSet;
use super::hybrid::{HybridFilter, HybridQuery};
use super::Graph;

/// How many of the fetched candidates become anchors.
///
/// The relative rules work on the raw BM25 score of each candidate, not on
/// the fused RRF score of `search_hybrid`: RRF is a sum of reciprocal
/// *ranks* (`1/(60 + rank)`), nearly flat over the first ranks, so it says
/// nothing about how far the second candidate is from the first. BM25 is not
/// comparable across queries either, which is why no rule uses an absolute
/// threshold: they compare candidates of the same query.
///
/// The default, `Top(2)`, was fitted on a multi-hop question set where a
/// question names one or two entities. Measured there, no score rule beat
/// it: BM25 scores the second right entity like a near-homonym, so a
/// relative cut trades how many anchors for how clean they are without doing
/// better than a fixed count. The relative rules are other operating points
/// (fewer, cleaner anchors), not improvements. With a different kind of text
/// the right count is different; the report's `discarded` is there to revise
/// it.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum AnchorCutoff {
    /// The first `n` candidates by BM25. `n ≥ 1`.
    Top(usize),
    /// The candidates whose BM25 is at least `ratio ×` the first one's.
    /// `ratio` in `(0, 1]`.
    RelativeToTop(f32),
    /// Stops at the first drop: candidate `i + 1` is kept while its BM25 is
    /// at least `ratio ×` that of candidate `i`. `ratio` in `(0, 1]`.
    Gap(f32),
}

impl Default for AnchorCutoff {
    fn default() -> Self {
        AnchorCutoff::Top(2)
    }
}

impl AnchorCutoff {
    fn validate(self) -> Result<()> {
        let ratio_ok = |r: f32| r.is_finite() && r > 0.0 && r <= 1.0;
        match self {
            AnchorCutoff::Top(0) => Err(NopalError::custom("resolve_anchors: `Top(n)` needs n ≥ 1")),
            AnchorCutoff::Top(_) => Ok(()),
            AnchorCutoff::RelativeToTop(r) | AnchorCutoff::Gap(r) if !ratio_ok(r) => Err(NopalError::custom(format!(
                "resolve_anchors: the ratio of {self:?} must be in (0, 1]"
            ))),
            _ => Ok(()),
        }
    }

    /// How many of `scores` (sorted, highest first, non-empty) the rule keeps.
    fn keep(self, scores: &[f32]) -> usize {
        match self {
            AnchorCutoff::Top(n) => n.min(scores.len()),
            AnchorCutoff::RelativeToTop(r) => scores.iter().take_while(|s| **s >= r * scores[0]).count(),
            AnchorCutoff::Gap(r) => {
                let mut n = 1;
                while n < scores.len() && scores[n] >= r * scores[n - 1] {
                    n += 1;
                }
                n
            }
        }
    }
}

/// A request to [`Graph::resolve_anchors`]. Build it with
/// [`AnchorQuery::new`] and set the fields to change; new fields get a
/// default, so code that builds it this way keeps compiling.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct AnchorQuery {
    /// The text that names the entities (a question, a sentence). Searched
    /// with the analyzer of the full-text index: no typo correction, aliases
    /// or coreference beyond what the index does.
    pub text: String,
    /// The label of the entities. Its full-text index is resolved as in
    /// `search_hybrid` (the label's only one), or named with `text_index`.
    pub label: String,
    /// The full-text index, when the label has several.
    pub text_index: Option<String>,
    /// The universe to resolve in, as in `search_hybrid`. `All` by default.
    pub candidates: CandidateSet,
    /// Hard cap on anchors, applied after the cutoff. Default 5.
    pub max_anchors: usize,
    /// Candidates fetched and judged, the anchors and the discarded ones
    /// together. Raised to `max_anchors` if smaller. Default 10.
    pub pool: usize,
    /// How many candidates become anchors. Default `Top(2)`.
    pub cutoff: AnchorCutoff,
}

impl AnchorQuery {
    pub fn new(text: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            label: label.into(),
            text_index: None,
            candidates: CandidateSet::All,
            max_anchors: 5,
            pool: 10,
            cutoff: AnchorCutoff::default(),
        }
    }
}

/// One candidate entity and the evidence for it.
#[derive(Debug, Clone, PartialEq)]
pub struct Anchor {
    pub node_id: NodeId,
    /// Raw BM25 score.
    pub text_score: f32,
    /// 0-based position by BM25 among the candidates.
    pub rank: usize,
}

/// Why a candidate did not become an anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DiscardReason {
    /// The cutoff rule left it out.
    BelowCutoff,
    /// The cutoff kept it, but `max_anchors` were already taken.
    OverMaxAnchors,
}

/// What [`Graph::resolve_anchors`] decided.
#[derive(Debug, Clone)]
pub struct AnchorReport {
    /// The anchors, highest BM25 first.
    pub anchors: Vec<Anchor>,
    /// The other fetched candidates, highest BM25 first. Only the fetched
    /// pool: entities the search did not return are not listed.
    pub discarded: Vec<(Anchor, DiscardReason)>,
    /// The rule that was applied.
    pub cutoff: AnchorCutoff,
    /// The full-text index searched.
    pub text_index: String,
}

impl Graph {
    /// Resolves the entities a text names: a full-text search over the
    /// entities of `q.label`, then `q.cutoff` decides how many of the
    /// candidates become anchors, capped at `q.max_anchors`. The rest of the
    /// fetched candidates come back in `discarded`, with the reason.
    ///
    /// A text with no words gives an empty report. Errors: the label has no
    /// full-text index or several (the error names them, as in
    /// `search_hybrid`), `max_anchors` is 0, or the cutoff is out of range.
    /// The index is checked before the text, so a misconfigured label fails
    /// even for an empty text.
    pub async fn resolve_anchors(&self, q: AnchorQuery) -> Result<AnchorReport> {
        q.cutoff.validate()?;
        if q.max_anchors == 0 {
            return Err(NopalError::custom("resolve_anchors: `max_anchors` must be at least 1"));
        }
        let text_index = self.resolve_fulltext_index(q.text_index.as_deref(), Some(&q.label)).await?;
        let mut report = AnchorReport {
            anchors: Vec::new(),
            discarded: Vec::new(),
            cutoff: q.cutoff,
            text_index: text_index.clone(),
        };
        if q.text.trim().is_empty() {
            return Ok(report);
        }

        let mut hq = HybridQuery::new();
        hq.text = Some(q.text);
        hq.text_index = Some(text_index);
        hq.k = q.pool.max(q.max_anchors);
        hq.filter = Some(HybridFilter { label: Some(q.label), props: Vec::new() });
        hq.candidates = q.candidates;
        let explain = self.search_hybrid_explain(hq).await?;

        // Text only, so every hit has a BM25 score; sorted explicitly (with
        // the text rank breaking ties) instead of trusting the fused order.
        let mut scored: Vec<(NodeId, f32, usize)> = explain
            .hits
            .iter()
            .filter_map(|h| Some((h.node_id, h.text_score?, h.text_rank?)))
            .collect();
        scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.2.cmp(&b.2)));
        if scored.is_empty() {
            return Ok(report);
        }

        let scores: Vec<f32> = scored.iter().map(|s| s.1).collect();
        let kept = q.cutoff.keep(&scores);
        for (rank, (node_id, text_score, _)) in scored.into_iter().enumerate() {
            let anchor = Anchor { node_id, text_score, rank };
            if rank >= kept {
                report.discarded.push((anchor, DiscardReason::BelowCutoff));
            } else if rank >= q.max_anchors {
                report.discarded.push((anchor, DiscardReason::OverMaxAnchors));
            } else {
                report.anchors.push(anchor);
            }
        }
        Ok(report)
    }
}
