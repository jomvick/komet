//! Persistent multi-agent coordination types: normalized path claims,
//! overlap/collision detection, and direct agent-to-agent messages.

use serde::{Deserialize, Serialize};

/// Claim coordination mode.
///
/// Komet alerts both agents immediately on overlap; `Exclusive` signals an
/// explicit request that other runs avoid editing the same paths until
/// released or expired.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ClaimMode {
    #[default]
    Advisory,
    Exclusive,
}

impl ClaimMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Advisory => "advisory",
            Self::Exclusive => "exclusive",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "exclusive" => Self::Exclusive,
            _ => Self::Advisory,
        }
    }
}

/// A durable, run-scoped coordination claim persisted in SQLite so active
/// awareness survives restarts and is shared across tools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedClaim {
    pub project_id: String,
    pub run_id: String,
    pub chat_id: String,
    pub agent: String,
    pub key: String,
    pub paths: Vec<String>,
    pub intent: String,
    pub mode: ClaimMode,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub expires_at_ms: i64,
}

/// A collision detected between an incoming claim/edit and another active run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimConflict {
    pub key: String,
    pub run_id: String,
    pub chat_id: String,
    pub agent: String,
    pub paths: Vec<String>,
    pub overlap_paths: Vec<String>,
    pub intent: String,
    pub mode: ClaimMode,
    pub since_ms: i64,
}

/// A direct or broadcast message between parallel agents on the same project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentMessage {
    pub id: i64,
    pub project_id: String,
    pub from_run_id: String,
    pub from_agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_run_id: Option<String>,
    pub kind: String,
    pub paths: Vec<String>,
    pub body: String,
    pub created_at_ms: i64,
    pub expires_at_ms: i64,
}

/// Input for posting an [`AgentMessage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAgentMessage {
    pub project_id: String,
    pub from_run_id: String,
    pub from_agent: String,
    pub to_agent: Option<String>,
    pub to_run_id: Option<String>,
    pub kind: String,
    pub paths: Vec<String>,
    pub body: String,
    pub created_at_ms: i64,
    pub expires_at_ms: i64,
}

/// Normalize a project-relative path for overlap comparisons.
pub fn normalize_scope_path(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    while s.ends_with('/') && s.len() > 1 {
        s.pop();
    }
    s
}

/// Return `true` when two normalized project-relative path scopes overlap
/// (exact match or parent/child directory containment).
pub fn paths_overlap(a: &str, b: &str) -> bool {
    let a = normalize_scope_path(a);
    let b = normalize_scope_path(b);
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    if a == "." || b == "." {
        return true;
    }
    // Directory prefix containment: `src/ui` overlaps `src/ui/state.rs`
    // but NOT `src/ui_helpers.rs`.
    let a_prefix = format!("{a}/");
    let b_prefix = format!("{b}/");
    b.starts_with(&a_prefix) || a.starts_with(&b_prefix)
}

/// Collect overlapping paths between `incoming` and `existing`.
pub fn overlapping_paths(incoming: &[String], existing: &[String]) -> Vec<String> {
    let mut overlaps = Vec::new();
    for a in incoming {
        for b in existing {
            if paths_overlap(a, b) {
                let norm = normalize_scope_path(a);
                if !overlaps.contains(&norm) {
                    overlaps.push(norm);
                }
            }
        }
    }
    overlaps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_overlap_handles_exact_and_directory_containment() {
        assert!(paths_overlap("src/ui/state.rs", "./src/ui/state.rs"));
        assert!(paths_overlap("crates/ui/src", "crates/ui/src/state.rs"));
        assert!(paths_overlap("crates/ui/src/state.rs", "crates/ui/src/"));
        assert!(!paths_overlap("crates/ui/src", "crates/ui_extra/src/a.rs"));
        assert!(!paths_overlap(
            "crates/engine/src/a.rs",
            "crates/ui/src/a.rs"
        ));
    }

    #[test]
    fn overlapping_paths_deduplicates_hits() {
        let overlaps = overlapping_paths(
            &["./crates/ui/src/".into(), "README.md".into()],
            &["crates/ui/src/a.rs".into(), "crates/ui/src/b.rs".into()],
        );
        assert_eq!(overlaps, vec!["crates/ui/src".to_string()]);
    }
}
