# Composio key and catalog refresh Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A valid saved Composio Platform key stays recognized when the app catalog fails to load, and blank searches do not cause a Composio 400.

**Architecture:** Keep the current device-local credential and Komet internal MCP design. Omit blank toolkit search filters in the engine; keep configured state separate from catalog-load success in both UI entry points, with useful sanitized HTTP diagnostics.

**Tech Stack:** Rust, reqwest, serde_json, GPUI, cargo tests.

**Spec:** `docs/superpowers/specs/2026-12-02-composio-key-catalog-design.md`

## Global Constraints

- Use Composio REST v3.1; omit optional `search` when blank.
- Never expose the Platform API key in error messages, logs, or UI.
- Preserve the current Komet-only internal connector architecture and existing uncommitted work.
- Do not redesign the Composio setup or Extensions screens.

## Review Focus

- Whitespace-only query should behave as an unfiltered catalog request — pin with a query-parameter unit test in Task 1.
- Nonblank query should still be trimmed and sent as the search filter — pin alongside the blank-query test in Task 1.
- An API error body that includes request ID and an echoed key must show useful diagnostics without the key — test sanitization in Task 1.
- A configured key with catalog-load error should keep the configured screen in Settings and Extensions — test the shared UI refresh-state mapping in Task 2.
- No key configured should continue to show the setup flow without a catalog error — test the same state mapping in Task 2.

---

### Task 1: Correct Composio toolkit requests and preserve safe API diagnostics

**Files:**
- Modify: `crates/engine/src/composio.rs`
- Test: unit tests in `crates/engine/src/composio.rs`

**Interfaces:**
- `ComposioApi::search_toolkits(query)` remains unchanged to callers.
- Add private testable query construction and Composio HTTP-error formatting helpers.

- [x] **Step 1: Write failing tests** for blank/whitespace query omission, trimmed nonblank search, and safe formatting of API error body message/request ID while redacting the configured key.
- [x] **Step 2: Run `cargo test -p komet-engine composio::tests::`**; the missing behavior was confirmed before implementation.
- [x] **Step 3: Implement minimal behavior**: omit `search` when the trimmed query is empty; extract only safe message/request-ID fields for non-success responses and redact the active API key. Keep response bodies out of generic logs.
- [x] **Step 4: Re-run `cargo test -p komet-engine composio::tests::`**; all 7 Composio unit tests pass.

### Task 2: Keep key configuration independent from catalog availability

**Files:**
- Modify: `crates/ui/src/settings/integrations.rs`
- Modify: `crates/ui/src/settings/extensions.rs`
- Test: unit tests in `crates/ui/src/settings/integrations.rs`

**Interfaces:**
- Add `ComposioRefreshState::from_results(configured: Result<bool, String>, apps: Result<Vec<IntegrationApp>, String>, accounts: Result<Vec<ConnectedAccount>, String>) -> ComposioRefreshState` in `integrations.rs`. It exposes `configured: Option<bool>`, optional successful `apps` and `accounts` payloads, and an optional combined error string. `Ok(false)` means configured=false and empty successful payloads; `Ok(true)` preserves true even when either catalog/account request fails; a status error leaves configured as `None`.
- Both pages consume this mapper. Keep RPC methods, navigation, connector categories, and connect/disconnect actions unchanged.

- [x] **Step 1: Write failing tests** for `Ok(true)` with a catalog error retaining `Some(true)` and reporting the error, `Ok(false)` returning empty catalog/account lists, and status failure leaving configured `None`.
- [x] **Step 2: Run `cargo test -p komet-ui settings::integrations::tests::`**; the missing mapper behavior was confirmed before implementation.
- [x] **Step 3: Implement the shared mapper** and update `IntegrationsPage::refresh` plus `ExtensionsPage::refresh` to apply key status separately from catalog/account payloads, retain existing data when an individual list fails, surface errors, and use their existing retry controls.
- [x] **Step 4: Run UI tests and `cargo check -p komet-ui`**; all 821 UI unit tests pass and the UI crate compiles.
