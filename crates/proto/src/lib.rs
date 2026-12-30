//! komet-proto — wire types shared by engine, UI, and RPC.
//!
//! Ported from komet's `packages/control/src/wire.ts` + `packages/harness/src/types.ts`.
//! Per-turn `Usage` stays a harness passthrough (never persisted into docs). Session context
//! window snapshots ride `ContextWindow` / `ContextUsageStats` and the live `Session` row.

pub mod agent;
pub mod automation;
pub mod entities;
pub mod environment;
pub mod mcp;
pub mod motion;
pub mod orchestrator;
pub mod view;
pub mod workspace;

pub use agent::*;
pub use entities::*;
pub use environment::{
    EnvError, Environment, Namespace, PAIR_SCHEME, PAIR_VERSION, PairPayload, decode_pair_link,
    encode_pair_link,
};
pub use mcp::{McpServerConfig, McpTransport, PublicMcpServerConfig, ResolvedMcpServer};
pub use orchestrator::*;
pub use workspace::*;

/// Parse "0.2.12" (tolerating a `-suffix`/`+build` tail on the last part)
/// into a comparable triple — the fleet feature-gate primitive (device rows
/// stamp `Device::version` at boot). `None` for anything that doesn't lead
/// with three dotted integers, and gates treat `None` as "too old".
pub fn version_triple(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.trim().splitn(3, '.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = parts.next()?.parse().ok()?;
    let patch = parts.next()?;
    let patch: u64 = patch
        .split(['-', '+'])
        .next()
        .unwrap_or(patch)
        .parse()
        .ok()?;
    Some((major, minor, patch))
}
