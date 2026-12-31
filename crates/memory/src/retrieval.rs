//! Unified, token-budgeted agent retrieval and structured project index (issue #124).
//!
//! Combines FTS5/BM25 matches across facts, events, symbols, and active
//! coordination claims into a single ranked, deduplicated, source-linked list
//! strictly bounded by `max_tokens`.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

/// Conservative estimate used for budget enforcement (~4 chars per token).
pub const CHARS_PER_TOKEN: usize = 4;
/// Default token budget for agent-facing search/related/index calls.
pub const DEFAULT_MAX_TOKENS: usize = 600;
/// Hard ceiling so a single retrieval call cannot flood an agent context.
pub const HARD_MAX_TOKENS: usize = 2000;

/// Approximate token count of a string.
pub fn estimate_tokens(text: &str) -> usize {
    let chars = text.chars().count();
    if chars == 0 {
        0
    } else {
        chars.div_ceil(CHARS_PER_TOKEN)
    }
}

/// Clamp a requested token budget into a safe operational range.
pub fn clamp_budget(max_tokens: Option<usize>) -> usize {
    max_tokens
        .unwrap_or(DEFAULT_MAX_TOKENS)
        .clamp(64, HARD_MAX_TOKENS)
}

/// Options for [`crate::MemoryService::retrieve`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetrievalOptions {
    pub max_tokens: usize,
    pub limit: usize,
    pub include_events: bool,
    pub include_facts: bool,
    pub include_symbols: bool,
    pub include_claims: bool,
    /// Project-relative paths the caller is actively working on (boosted).
    pub active_paths: Vec<String>,
}

impl Default for RetrievalOptions {
    fn default() -> Self {
        Self {
            max_tokens: DEFAULT_MAX_TOKENS,
            limit: 16,
            include_events: true,
            include_facts: true,
            include_symbols: true,
            include_claims: true,
            active_paths: Vec::new(),
        }
    }
}

/// Kind of unified retrieval item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HitKind {
    Fact,
    Event,
    Symbol,
    Claim,
    Decision,
}

/// One concise, source-linked item returned by [`crate::MemoryService::retrieve`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryHit {
    pub kind: HitKind,
    pub score: f64,
    pub dedup_key: String,
    pub title: String,
    pub excerpt: String,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fact_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    pub stale: bool,
    pub timestamp_ms: i64,
}

impl MemoryHit {
    /// Approximate token footprint of this hit when serialized concisely.
    pub fn estimated_tokens(&self) -> usize {
        let path_len = self.path.as_deref().map_or(0, |s| s.len() + 8);
        let agent_len = self.agent.as_deref().map_or(0, |s| s.len() + 8);
        let total =
            self.title.len() + self.excerpt.len() + self.source.len() + path_len + agent_len + 24;
        total.div_ceil(CHARS_PER_TOKEN)
    }
}

/// Output of a unified, budgeted retrieval query.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetrievalResult {
    pub query: String,
    pub tokens_used: usize,
    pub max_tokens: usize,
    pub truncated: bool,
    pub omitted_count: usize,
    pub hits: Vec<MemoryHit>,
}

/// Concise, structured project index returned in one retrieval call (`memory.index`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectIndex {
    pub project_id: String,
    pub tokens_used: usize,
    pub max_tokens: usize,
    pub truncated: bool,
    pub omitted_count: usize,
    pub hot_files: Vec<String>,
    pub key_symbols: Vec<String>,
    pub active_decisions: Vec<MemoryHit>,
    pub conventions: Vec<MemoryHit>,
    pub recent_sessions: Vec<SessionIndexEntry>,
    pub active_claims: Vec<ClaimIndexEntry>,
}

/// Compact summary of one recent session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionIndexEntry {
    pub chat_id: String,
    pub agent: String,
    pub last_activity_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    pub modified_count: usize,
}

/// Compact summary of one active coordination claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimIndexEntry {
    pub agent: String,
    pub run_id: String,
    pub key: String,
    pub paths: Vec<String>,
    pub mode: String,
    pub intent: String,
}

/// Sort candidates by score descending (tie-broken by recency and title),
/// deduplicate by `dedup_key`, and pack into `max_tokens`.
pub fn rank_dedup_and_pack(
    query: &str,
    mut candidates: Vec<MemoryHit>,
    max_tokens: usize,
    limit: usize,
) -> RetrievalResult {
    candidates.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.timestamp_ms.cmp(&a.timestamp_ms))
            .then_with(|| a.dedup_key.cmp(&b.dedup_key))
    });

    let mut seen: HashSet<String> = HashSet::new();
    let mut hits: Vec<MemoryHit> = Vec::new();
    let mut tokens_used = 0usize;
    let mut omitted_count = 0usize;
    let mut truncated = false;
    let overhead = 16usize; // envelope tokens
    let budget = max_tokens.saturating_sub(overhead);

    for hit in candidates {
        if !seen.insert(hit.dedup_key.clone()) {
            continue;
        }
        if hits.len() >= limit {
            omitted_count += 1;
            truncated = true;
            continue;
        }
        let cost = hit.estimated_tokens();
        if !hits.is_empty() && tokens_used + cost > budget {
            omitted_count += 1;
            truncated = true;
            continue;
        }
        if hits.is_empty() && cost > budget {
            // Keep at least the single best hit, trimmed to budget.
            let mut trimmed = hit;
            let allowed_chars = budget.saturating_mul(CHARS_PER_TOKEN).saturating_sub(48);
            trimmed.excerpt = truncate_excerpt(&trimmed.excerpt, allowed_chars.max(40));
            tokens_used += trimmed.estimated_tokens();
            hits.push(trimmed);
            truncated = true;
            continue;
        }
        tokens_used += cost;
        hits.push(hit);
    }

    RetrievalResult {
        query: query.to_string(),
        tokens_used,
        max_tokens,
        truncated,
        omitted_count,
        hits,
    }
}

/// Truncate an excerpt cleanly on a UTF-8 char boundary.
pub fn truncate_excerpt(text: &str, max_chars: usize) -> String {
    let cleaned = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.chars().count() <= max_chars {
        return cleaned;
    }
    let mut out: String = cleaned.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Compute a normalized recency boost in `[0.0, 1.0]` (half-life ~7 days).
pub fn recency_boost(timestamp_ms: i64, now_ms: i64) -> f64 {
    let age_days = ((now_ms - timestamp_ms).max(0) as f64) / 86_400_000.0;
    1.0 / (1.0 + age_days / 7.0)
}

/// Returns `true` when `path` matches or overlaps any of `active_paths`.
pub fn path_matches_active(path: Option<&str>, active_paths: &[String]) -> bool {
    let Some(path) = path else {
        return false;
    };
    active_paths
        .iter()
        .any(|active| crate::coord::paths_overlap(path, active))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(key: &str, score: f64, excerpt_len: usize, ts: i64) -> MemoryHit {
        MemoryHit {
            kind: HitKind::Fact,
            score,
            dedup_key: key.into(),
            title: key.into(),
            excerpt: "x".repeat(excerpt_len),
            source: "observed".into(),
            agent: Some("codex".into()),
            path: Some("src/lib.rs".into()),
            chat_id: None,
            fact_id: None,
            confidence: Some(0.9),
            stale: false,
            timestamp_ms: ts,
        }
    }

    #[test]
    fn ranking_dedup_and_token_budget_are_enforced() {
        let candidates = vec![
            hit("low", 0.2, 80, 100),
            hit("top", 0.95, 200, 200),
            hit("top", 0.80, 200, 150), // duplicate key — lower score must drop
            hit("mid", 0.70, 240, 180),
            hit("overflow", 0.60, 400, 170),
        ];
        let res = rank_dedup_and_pack("lib", candidates, 140, 10);
        assert_eq!(res.hits[0].dedup_key, "top");
        assert!(res.tokens_used <= res.max_tokens);
        assert!(res.truncated);
        assert!(res.omitted_count >= 1);
        let keys: HashSet<_> = res.hits.iter().map(|h| h.dedup_key.as_str()).collect();
        assert_eq!(keys.len(), res.hits.len(), "duplicates must be eliminated");
    }

    #[test]
    fn single_huge_hit_is_trimmed_instead_of_dropping_everything() {
        let candidates = vec![hit("giant", 1.0, 4000, 100)];
        let res = rank_dedup_and_pack("giant", candidates, 80, 5);
        assert_eq!(res.hits.len(), 1);
        assert!(res.truncated);
        assert!(res.hits[0].excerpt.ends_with('…'));
    }
}
