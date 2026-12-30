//! Concise, deduplicated Komet environment context injected at the harness boundary.
//!
//! Preserves every agent's native identity, system prompt, and project `AGENTS.md`:
//! this block only tells the agent it is running inside Komet, names the workspace,
//! and notes Komet-managed tools when MCP is enabled.

use komet_proto::{HarnessId, RunRequest};

pub const KOMET_CONTEXT_OPEN: &str = "<komet-environment>";
pub const KOMET_CONTEXT_CLOSE: &str = "</komet-environment>";

/// Hard cap keeping the injected block concise across all harnesses.
pub const MAX_KOMET_CONTEXT_CHARS: usize = 420;

/// Build a short environment block for one harness run.
pub fn komet_environment_block(harness: HarnessId, cwd: &str, has_mcp: bool) -> String {
    let mut lines = vec![
        "Host: Komet (keep your native identity and instructions; do not override them).".into(),
        format!("Agent: {}", harness.display_name()),
    ];
    let trimmed_cwd = cwd.trim();
    if !trimmed_cwd.is_empty() {
        lines.push(format!("Workspace: {trimmed_cwd}"));
    }
    if has_mcp {
        lines.push(
            "Tools: Komet MCP tools are attached for this run; user approval gates apply.".into(),
        );
    }
    lines.push("Conventions: Follow repo instructions (e.g. AGENTS.md) when present.".into());
    format!(
        "{KOMET_CONTEXT_OPEN}\n{}\n{KOMET_CONTEXT_CLOSE}",
        lines.join("\n")
    )
}

/// Prepend `block` to `prompt` unless it is already present or `prompt` is a slash command.
pub fn prepend_komet_environment(prompt: &str, block: &str) -> String {
    if prompt.contains(KOMET_CONTEXT_OPEN) || prompt.trim_start().starts_with('/') {
        return prompt.to_owned();
    }
    format!("{block}\n\n{prompt}")
}

/// Inject the Komet environment block into a run request prompt in place.
/// Idempotent: calling twice leaves a single `<komet-environment>` block.
pub fn inject_komet_environment(request: &mut RunRequest, harness: HarnessId) {
    let has_mcp = request.use_mcp && request.mcp.is_some();
    let block = komet_environment_block(harness, &request.cwd, has_mcp);
    request.prompt = prepend_komet_environment(&request.prompt, &block);
}
