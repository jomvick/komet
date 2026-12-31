//! komet-memory — local-first, per-device project memory (issue #78).
//!
//! Stores an allow-listed projection of the run journal (event metadata only —
//! never prompts, message text, tool arguments, command strings, diffs, or
//! file contents) in a per-device SQLite database under
//! `<data_dir>/memory/`, outside session/workspace sync. Provides FTS5/BM25
//! search, per-project enable/exclusions, forget operations, and a
//! deterministic handoff briefing injected at the harness boundary.
//!
//! The engine feeds it through a bounded queue + single writer thread; the
//! run journal stays the authoritative source and catch-up replays gaps
//! idempotently (`UNIQUE(project_id, chat_id, source_seq)`).

mod briefing;
mod compact;
pub mod config;
mod coord;
mod facts;
mod graph;
mod policy;
mod record;
mod retrieval;
mod store;

pub use briefing::{append_predictive_context, build as build_briefing};
pub use compact::{
    CompactionPolicy, CompactionReport, DEFAULT_ROLLUP_AFTER_MS, DEFAULT_STALE_FACT_TTL_MS,
    DEFAULT_SUPERSEDED_FACT_TTL_MS, MemoryRollup,
};
pub use config::{MemoryConfig, RETENTION_DAYS};
pub use coord::{
    AgentMessage, ClaimConflict, ClaimMode, NewAgentMessage, PersistedClaim, normalize_scope_path,
    overlapping_paths, paths_overlap,
};
pub use facts::{FactKind, FactScope, FactSource, MemoryFact, NewMemoryFact};
pub use graph::{GraphNeighbor, MemorySymbol};
pub use policy::{
    canonical_cwd, contains_secret_value, is_default_excluded, project_id_for, project_relative,
    project_root_for, user_excluded,
};
pub use record::{
    AgentDigest, BriefingDigest, ChatCursor, FactDigest, FailureDigest, FileTouch, MemoryEvent,
    MemoryItem, MemoryRecord,
};
pub use retrieval::{
    CHARS_PER_TOKEN, ClaimIndexEntry, DEFAULT_MAX_TOKENS, HARD_MAX_TOKENS, HitKind, MemoryHit,
    ProjectIndex, RetrievalOptions, RetrievalResult, SessionIndexEntry, clamp_budget,
    estimate_tokens, path_matches_active, rank_dedup_and_pack, recency_boost, truncate_excerpt,
};
pub use store::{
    BRIEFING_WINDOW_MS, MemoryError, MemoryService, MemoryStats, MemoryUsageStats,
    ObsidianExportReport, ProjectInfo, QUEUE_CAPACITY, RETENTION_MS,
};

/// Lowercase hex of raw bytes (same shape as `repos::hex` in the engine).
pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}
