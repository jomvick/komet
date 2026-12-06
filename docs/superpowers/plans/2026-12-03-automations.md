# Automations Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [x]`) syntax for tracking.

**Goal:** Add a Komet Automations page and durable local orchestration for scheduled and internal-event agent runs across projects reachable by a selected existing Komet engine, keeping that engine alive while runs execute.

**Architecture:** A user-selected existing Komet engine (local by default, or a paired persistent remote environment) owns versioned automation definitions, schedules, pending target runs, and history in a private local store. It schedules and fans out idempotent per-project executions through Komet's existing engine/session/RPC paths; it does not provision an engine/VM. GPUI adds a route, list/empty state, and create/edit popup, and reuses existing agent/model catalogs.

**Tech Stack:** Rust 2024 workspace, serde, chrono + IANA timezone support, tokio, rusqlite only if the engine's inspected storage conventions justify it (otherwise atomic versioned JSON), komet-proto typed RPC, GPUI.

**Spec:** `docs/superpowers/specs/2026-12-03-automations-design.md`

## Global Constraints

- Keep execution on an existing Komet engine; never provision a VM or one engine per automation.
- The UI may close without stopping work; graceful engine shutdown waits until active automation runs finish. Explicit run interruption and process/host failure remain interruptions.
- A definition is owned by one selected engine; targets are stable `(environment_id, space_id)` identities and only routable targets are accepted.
- One independent run is created per target project; no parallel cross-project agent process or implicit fallback path.
- Preserve current MCP ownership/configuration and permission behavior; never auto-approve actions or expose secrets/tokens.
- One-time past-due schedules are Missed; recurring schedules skip missed occurrences, never backfill a burst.
- Event sources in scope are Komet session completion and project file changes; debounce/coalesce and suppress self-recursion.
- Preserve the supplied visual references and existing Komet design tokens; Extensions gets the supplied plug mark and Automations sits after New session, before Extensions.

## Review Focus

- Engine shutdown requested during automation run: test that graceful stop waits for run completion and explicit interruption still exits.
- Restart across a due time or in-flight dispatch: test missed/Interrupted states and prove no duplicate target run.
- Target moved, removed, or on an unreachable environment: test visible failure and no path-based fallback.
- Event bursts or automation-authored file changes: test debounce and recursion suppression.
- Selected harness/model unavailable on one target, or permission requested mid-run: test visible per-target unavailable/Needs attention state and no silent substitution/approval.

---

### Task 1: Navigation and reference-matched Automations surface

**Files:**
- Modify: `crates/ui/src/shell/navigation.rs`
- Modify: `crates/ui/src/shell/spaces/rows.rs`
- Modify: `crates/ui/src/shell/content.rs`
- Modify: `crates/ui/src/shell/titlebar.rs`
- Modify: `crates/ui/src/shell.rs`
- Modify: `crates/ui/src/icons.rs`
- Create: `crates/ui/assets/icons/automation-mark.svg`
- Test: `crates/ui/src/shell/tests.rs`

**Interfaces:**
- Produces: `Route::Automations`, `NavEntry::Automations`, open/apply-navigation paths, and a shell-owned `AutomationsPage` entity.
- Consumes: existing `ExtensionsPage`, GPUI route/history conventions, shared icon asset registry.

- [x] **Step 1: Write a failing route/history test** proving Automations can be pushed, navigated back/forward, and restored as the current route.
- [x] **Step 2: Run the focused test** with `cargo test -p komet-ui --lib automations_route` and confirm it fails because the route does not exist.
- [x] **Step 3: Add the Automations route** to the shell outlet/titlebar/deep-link switch and add the sidebar row between New session and Extensions. Use the supplied outlined calendar/list glyph for the row and page heading; replace the Extensions icon with the supplied plug mark, without moving unrelated controls.
- [x] **Step 4: Implement the empty state** matching the screenshot's restrained centered message and Create Automation action, using Komet theme tokens and current GPUI dimensions.
- [x] **Step 5: Run `cargo test -p komet-ui --lib automations_route` and `cargo check -p komet-ui`;** confirm route test and UI compile pass.

### Task 2: Typed automation definitions and trigger validation

**Files:**
- Modify: `crates/proto/src/lib.rs` (module exports if needed)
- Create: `crates/proto/src/automation.rs`
- Modify: `Cargo.toml` (workspace timezone dependency only if required)
- Test: `crates/proto/src/automation.rs`

**Interfaces:**
- Produces: serde wire types `Automation`, `AutomationTarget { environment_id, space_id }`, `AutomationTrigger::{Once, Recurring, Event}`, recurrence/timezone fields, `AutomationEventKind`, run/target statuses, and pure validation/next-occurrence helpers.
- Consumes: existing `HarnessId`, `Model`, `SandboxLevel`, `Space` identities and the approved design doc.

- [x] **Step 1: Write failing tests** for blank/oversize fields, empty/duplicate targets, malformed once/recurring/event settings, timezone validation, one-time due state, and recurring missed-occurrence skipping.
- [x] **Step 2: Run `cargo test -p komet-proto automation`** and confirm the missing types/helpers fail to compile.
- [x] **Step 3: Define additive serializable automation types** with explicit defaults/serde names and stable ids; make target identity use environment + space ids, not paths.
- [x] **Step 4: Implement pure validation and schedule derivation** with an IANA timezone dependency if the workspace has no existing equivalent. Do not parse cron-like free-form text in the first version; use typed cadence/time fields.
- [x] **Step 5: Run focused proto tests and `cargo check -p komet-proto`;** confirm serialization round-trips and schedule edge cases pass.

### Task 3: Durable engine-owned automation store and RPC surface

**Files:**
- Create: `crates/engine/src/automation_store.rs`
- Modify: `crates/engine/src/lib.rs`
- Modify: `crates/engine/src/rpc.rs`
- Modify: `crates/rpc/src/lib.rs`
- Test: `crates/engine/src/automation_store.rs`
- Test: `crates/engine/tests/automations.rs`

**Interfaces:**
- Produces: engine service operations to list, create/update, pause/resume, delete, request run-now, and read/watch run records; store transactions enforce idempotency key `(automation_id, occurrence_or_event_id, target_space_id)`.
- Consumes: proto automation types from Task 2, engine data directory, established RPC local/relay routing boundaries.

- [x] **Step 1: Write failing store tests** for atomic create/update/delete, versioned reload, duplicate occurrence idempotency, pause persistence, interrupted-run recovery, and no secret fields.
- [x] **Step 2: Run `cargo test -p komet-engine automation_store`** and confirm missing store behavior fails.
- [x] **Step 3: Inspect final engine storage conventions and implement a private durable store** under the automation-owning engine's data root; prefer existing SQLite patterns only if they provide a clear migration/transaction convention, otherwise use atomic versioned JSON. Never persist environment tokens or credentials.
- [x] **Step 4: Add typed RPC method constants and validated handlers** for automation CRUD/run-now/watch. Keep definitions local to the selected owning engine; route only execution requests to target hosts.
- [x] **Step 5: Add RPC integration tests** exercising CRUD and idempotent duplicate dispatch through the real in-process service.
- [x] **Step 6: Run `cargo test -p komet-engine automation_store`, the new integration test, and `cargo check -p komet-engine -p komet-rpc`;** confirm recovery and RPC behavior pass.

### Task 4: Scheduler, internal events, and engine-lifetime guard

**Files:**
- Create: `crates/engine/src/automations.rs`
- Modify: `crates/engine/src/lib.rs`
- Modify: `crates/engine/src/rpc.rs`
- Modify: `crates/engine/src/workspace_files.rs`
- Modify: `crates/engine/src/sessions.rs`
- Test: `crates/engine/src/automations.rs`
- Test: `crates/engine/tests/automations.rs`

**Interfaces:**
- Produces: engine-owned scheduler handle with durable `start`, `pause`, `resume`, event ingestion, `run_now`, and `active_run_count` operations; graceful-shutdown wait guard.
- Consumes: typed records/store from Task 3, file/session completion signals, existing engine shutdown and active-session lifecycles.

- [x] **Step 1: Write failing paused-time tests** for once/recurring triggers, missed intervals, same-target overlap coalescing, per-target independence, event debounce, self-event suppression, and graceful stop waiting for active runs.
- [x] **Step 2: Run `cargo test -p komet-engine automation_scheduler`** and confirm expected missing scheduler APIs fail.
- [x] **Step 3: Implement a persistent-engine scheduler loop** using tokio timers and durable occurrence claims; startup recovery marks interrupted work and applies skip/missed rules rather than replaying occurrences.
- [x] **Step 4: Bridge Komet session completion and project file changes** into typed internal events. Debounce file changes, persist event idempotency, and tag automation-originated writes so they cannot recursively trigger their source automation.
- [x] **Step 5: Integrate graceful shutdown and update quiescence** so ordinary engine stop/service update waits while an automation run is active; expose explicit run cancellation separately. Hard OS/process failure remains a recorded interruption.
- [x] **Step 6: Run the focused scheduler tests and engine integration tests;** prove shutdown waits, cancellation exits, and duplicate event/due notifications start no duplicate runs.

### Task 5: Per-target execution and routability validation

**Files:**
- Modify: `crates/engine/src/automations.rs`
- Modify: `crates/engine/src/rpc.rs`
- Modify: `crates/engine/src/env_hosts.rs`
- Modify: `crates/engine/src/workspace_host.rs`
- Modify: `crates/proto/src/automation.rs`
- Test: `crates/engine/tests/automations.rs`

**Interfaces:**
- Produces: validation that proves a selected owner engine can route each `(environment_id, space_id)` target; one durable run record and ordinary Komet session per routable target; per-target outcome links.
- Consumes: existing CreateChat/QueueCommand or equivalent host-owned dispatch path, harness/model validation, environment/device forwarding.

- [x] **Step 1: Write failing tests** that route one automation to multiple spaces, reject removed/unreachable targets without fallback, isolate a failure to its target, and record a run-to-chat link.
- [x] **Step 2: Run `cargo test -p komet-engine automations_fan_out`** and confirm current routing cannot satisfy the behavior.
- [x] **Step 3: Implement one idempotent per-target dispatch** using stable ids and the existing chat/session command path; use the chosen target engine's cwd, harness, model and existing permission policies. Prompt/instructions are copied into the run, not credentials.
- [x] **Step 4: Validate environment boundaries before save and again before dispatch.** Given current isolated environment registries, fail closed for cross-environment targets the owner cannot route to; report exact unavailable targets and never silently split automation ownership.
- [x] **Step 5: Track Running/Waiting/NeedsAttention/Succeeded/Failed/Interrupted per target**, preserve normal session transcripts, and retain results independently when a sibling target fails.
- [x] **Step 6: Run the engine fan-out integration suite** and verify reconnect deduplication, target deletion, model mismatch, and no permission auto-approval.

### Task 6: Automation list, popup, selectors, and run history

**Files:**
- Create: `crates/ui/src/settings/automations.rs`
- Modify: `crates/ui/src/settings.rs`
- Modify: `crates/ui/src/shell.rs`
- Modify: `crates/ui/src/shell/navigation.rs`
- Modify: `crates/ui/src/shell/content.rs`
- Modify: `crates/ui/src/shell/spaces/rows.rs`
- Modify: `crates/ui/src/pickers.rs` (reuse/share selector primitives only where clean)
- Test: `crates/ui/src/shell/tests.rs`
- Test: `crates/ui/src/settings/automations.rs`

**Interfaces:**
- Produces: `AutomationsPage` list and empty state; create/edit form with name, instructions, local engine ownership, harness/model selection (including the harness default), local multi-project targets, trigger-specific time/filter controls; run history and pause/resume/run-now/edit/delete actions. Remote owner selection and cross-environment targets are deferred because current routing cannot prove reachability.
- Consumes: Task 3 RPC and Task 5 reachable local target/catalog data. Explicit models come from the local engine's actual catalog; stale models fail visibly and are never silently substituted.

- [x] **Step 1: Write UI logic tests** for form validity, local-project selection, trigger-specific fields, and model cycling/default behavior; engine integration tests cover target reachability and unavailable outcomes.
- [x] **Step 2: Run `cargo test -p komet-ui --lib automations`** and verify the page/form logic.
- [x] **Step 3: Implement the empty/list page** matching supplied image 3 and the sidebar icon/label from images 1–2; keep rows scannable and all states visible.
- [x] **Step 4: Implement the create/edit popup** with required Name/Instructions, local engine ownership, harness/model selection (including the default-model choice), local multi-select projects, and trigger-specific controls for Once date/time, Recurring cadence/timezone, or supported Event/debounce. Remote owner/environment grouping stays deferred until route proof exists.
- [x] **Step 5: Wire persistence and actions to RPC** with pending/error states, validation feedback, and explicit unreachable-target guidance. Expand an automation's per-target history and open its linked session; remote offline waiting remains deferred.
- [x] **Step 6: Run all UI unit tests and `cargo check -p komet-ui`;** review route/form states and create/edit rendering in code/tests. Headed screenshot inspection is optional when a GUI display is available.

### Task 7: End-to-end verification and docs

**Files:**
- Modify: `docs/superpowers/specs/2026-12-03-automations-design.md`
- Modify: `docs/PARITY.md` if it owns feature status
- Test: `crates/engine/tests/automations.rs`
- Test: existing UI/engine tests

- [x] **Step 1: Add an end-to-end test** that creates one recurring automation with two local targets, fires one occurrence, observes two independent Komet sessions, restarts/reloads state without duplicate runs, and pauses the automation.
- [x] **Step 2: Add a lifecycle test** that requests graceful engine stop during active automation work and verifies the engine exits only after completion; the existing scheduler-drain and `wait_for_idle_blocks_until_active_target_settles` tests cover the graceful-drain guard, and the ordinary session interrupt path settles automation targets.
- [x] **Step 3: Verify offline/remote limitation wording** against actual environment routing; revise the design to state local-only ownership/targets and fail-closed unavailable targets, with remote routing/waiting deferred.
- [x] **Step 4: Run `cargo test -p komet-proto automation`, focused `cargo test -p komet-engine automations`, `cargo test -p komet-ui --lib automations`, `cargo check -p komet-ui`, `cargo fmt --all -- --check`, and `git diff --check`**; report any unrelated baseline failure by name.

## Execution order

Tasks 1–2 can proceed in parallel only after independent ownership is coordinated; Task 3 follows Task 2; Task 4 follows Task 3; Task 5 follows Tasks 3–4; Task 6 follows the stable proto/RPC interface from Tasks 2–5; Task 7 closes the vertical slice. Do not implement cross-environment routing that current Komet isolation cannot prove.
