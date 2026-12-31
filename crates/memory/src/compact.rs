//! Memory compaction policy and report types (issue #123).
//!
//! Compaction keeps durable project knowledge (confirmed facts, active
//! decisions/conventions, recent unresolved bugs/failures, session boundaries)
//! while rolling up repetitive tool activity older than a short window and
//! pruning stale/superseded facts past their TTL.

use serde::{Deserialize, Serialize};

/// Default age after which repetitive tool events are eligible for rollup.
pub const DEFAULT_ROLLUP_AFTER_MS: i64 = 60 * 60 * 1000; // 1 hour
/// Default TTL for facts marked stale before compaction removes them.
pub const DEFAULT_STALE_FACT_TTL_MS: i64 = 14 * 24 * 60 * 60 * 1000; // 14 days
/// Default TTL for facts already superseded (`replaced_by IS NOT NULL`).
pub const DEFAULT_SUPERSEDED_FACT_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000; // 7 days

/// Policy controlling how [`crate::MemoryService::compact_project`] trims
/// redundant and stale entries without dropping essential project knowledge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionPolicy {
    /// Tool events older than `now_ms - rollup_after_ms` are eligible to be
    /// rolled up into `memory_rollups`.
    pub rollup_after_ms: i64,
    /// Stale facts older than `now_ms - stale_fact_ttl_ms` (and not
    /// `user_confirmed`) are removed.
    pub stale_fact_ttl_ms: i64,
    /// Superseded facts (`replaced_by IS NOT NULL`) whose replacement is older
    /// than `now_ms - superseded_fact_ttl_ms` are removed.
    pub superseded_fact_ttl_ms: i64,
    /// Raw events older than `now_ms - retention_ms` are removed after rollup.
    pub retention_ms: i64,
    /// Always keep at least this many most-recent raw events per rollup group.
    pub keep_latest_per_group: usize,
}

impl Default for CompactionPolicy {
    fn default() -> Self {
        Self {
            rollup_after_ms: DEFAULT_ROLLUP_AFTER_MS,
            stale_fact_ttl_ms: DEFAULT_STALE_FACT_TTL_MS,
            superseded_fact_ttl_ms: DEFAULT_SUPERSEDED_FACT_TTL_MS,
            retention_ms: crate::store::RETENTION_MS,
            keep_latest_per_group: 1,
        }
    }
}

/// Summary of one compaction run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionReport {
    pub project_id: String,
    pub events_before: usize,
    pub events_after: usize,
    pub events_compacted: usize,
    pub rollups_upserted: usize,
    pub facts_removed: usize,
    pub facts_kept: usize,
    pub expired_claims_removed: usize,
    pub expired_messages_removed: usize,
    pub duration_ms: u64,
}

/// One raw event row that compaction will fold into `memory_rollups`.
/// Named fields rather than a positional tuple: the SELECT below has twelve
/// columns and a tuple that wide is unreadable at both ends.
pub(crate) struct CompactionCandidate {
    pub id: i64,
    pub chat_id: String,
    pub agent: String,
    pub kind: String,
    pub tool_name: Option<String>,
    pub relative_path: Option<String>,
    pub occurred_at_ms: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub duration_ms: i64,
    pub is_error: i64,
    pub outcome: Option<String>,
}

/// Aggregated summary of compacted tool events stored in `memory_rollups`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryRollup {
    pub project_id: String,
    pub chat_id: String,
    pub agent: String,
    pub kind: String,
    pub tool_name: Option<String>,
    pub relative_path: Option<String>,
    pub bucket_day: i64,
    pub count: u64,
    pub error_count: u64,
    pub first_ms: i64,
    pub last_ms: i64,
    pub last_outcome: Option<String>,
    pub total_input_tokens: i64,
    pub total_output_tokens: i64,
    pub total_duration_ms: i64,
}
