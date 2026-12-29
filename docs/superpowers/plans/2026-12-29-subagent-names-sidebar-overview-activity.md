# Subagent Names, Sidebar Cleanup, Collapsible Overview, Activity View Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Show task-derived subagent names, hide subagent rows in the sidebar once a session is no longer active, make the Overview subagents section collapsible, and turn the subagent transcript panel into a structured activity view.

**Architecture:** UI/proto-only changes over existing `WatchSubagent`/`WatchActivity` streams and `Transcript::subagent_rows_all`. Add pure helpers for title extraction, sidebar visibility, and panel metrics; refresh GPUI rendering in place. No engine, protocol, or doc-schema changes.

**Tech Stack:** Rust 2024 workspace, gpui, komet-proto, komet-ui.

**Spec:** `docs/superpowers/specs/2026-12-29-subagent-names-sidebar-overview-activity-design.md`

## Global Constraints

- No engine/protocol/doc migration; no new persisted fields.
- `SubagentPanel` live `WatchActivity` frame outranks the spawn snapshot for status/tool count/elapsed; sidebar/Overview/chips keep doc-first precedence.
- Sidebar subagent rows are hidden when the chat is not `Working`/`AwaitingInput` and no subagent is still `Running`.
- Overview subagents section is not filtered; it collapses/expands only. Default expanded.
- Messages in the activity timeline are labelled `Message` (journal does not distinguish initial prompt vs steer).
- Use `forge` for check/test/fmt.

## Review Focus

- Bare/malformed spawn names (`Agent`, `Agent:   `, `Mcp` spawn) must render a non-blank `Subagent` fallback, never `Tool` or an empty title.
- A subagent still `Running` while its parent chat is `Completed`/`Idle` must keep its sidebar rows visible.
- A panel opened while running must leave `Running` even if its captured spawn snapshot still says Running, once a `Done`/`Failed` live frame arrives.
- Toggling the Overview subagents header must not close the menu or navigate.
- Empty/waiting/settled activity feeds must not show invented counts, durations, or steps (`None` is not `0`).

---

### Task 1: Task-derived subagent title in `komet-proto`

**Files:**
- Modify: `crates/proto/src/agent.rs` (next to `is_subagent_spawn`/`subagent_model`)
- Modify: `crates/proto/src/view.rs` (`tool_chip_content_raw`)
- Test: `crates/proto/src/agent.rs`, `crates/proto/src/view.rs` test modules

**Interfaces:**
- Produces: `ToolCall::subagent_title(&self) -> Option<&str>`
- Produces: `tool_chip_content(&call)` returns `("Agent", "<title>")` for a titled spawn; unchanged otherwise.

- [ ] **Step 1: Write failing proto tests**

In `agent.rs` tests:
```rust
#[test]
fn subagent_title_reads_the_agent_description() {
    let unknown = |name: &str| ToolCall::Unknown { name: name.into(), input: None };
    assert_eq!(unknown("Agent: scan the repo").subagent_title(), Some("scan the repo"));
    assert_eq!(unknown("Agent:   spaced  ").subagent_title(), Some("spaced"));
    assert_eq!(unknown("Agent").subagent_title(), None);
    assert_eq!(unknown("Agent:   ").subagent_title(), None);
    assert_eq!(unknown("Bash").subagent_title(), None);
    assert_eq!(unknown("Bash: scan").subagent_title(), None);
    assert_eq!(
        ToolCall::Mcp { server: "s".into(), tool: "Agent: scan".into(), input: None }
            .subagent_title(),
        Some("scan")
    );
}
```

In `view.rs` tests:
```rust
#[test]
fn spawn_chip_uses_the_task_title() {
    let spawn = ToolCall::Unknown { name: "Agent: scan the repo".into(), input: None };
    assert_eq!(tool_chip_content(&spawn), ("Agent", "scan the repo".to_string()));
    let mcp = ToolCall::Mcp {
        server: "cursor".into(),
        tool: "Agent: review".into(),
        input: None,
    };
    assert_eq!(tool_chip_content(&mcp), ("Agent", "review".to_string()));
    let generic = ToolCall::Unknown { name: "Mystery".into(), input: None };
    assert_eq!(tool_chip_content(&generic), ("Tool", "Mystery".to_string()));
}
```

- [ ] **Step 2: Run tests and verify failure**
  Run: `forge test -p komet-proto subagent_title` and `forge test -p komet-proto spawn_chip_uses_the_task_title`
  Expected: compile/test failure (missing method; old `("Tool", ...)`/`("MCP", ...)` outputs).

- [ ] **Step 3: Implement**
  - `subagent_title`: gate on `self.is_subagent_spawn()`; read the spawn name from `Unknown { name }` / `Mcp { tool }`; `name.strip_prefix("Agent: ")`, trim, treat empty as `None`.
  - In `tool_chip_content_raw`, before the `match`, return `("Agent", title.to_owned())` when `call.subagent_title()` is `Some(title)`.
  - Leave `is_subagent_spawn`, `subagent_model`, and non-spawn labels untouched.

- [ ] **Step 4: Run tests**
  Run: `forge test -p komet-proto`
  Expected: all pass.

- [ ] **Step 5: Commit**
```bash
git add crates/proto/src/agent.rs crates/proto/src/view.rs
git commit -m "feat(proto): name subagent chip after its task"
```

---

### Task 2: Use task titles in all UI `SubagentSpawn` constructions

**Files:**
- Modify: `crates/ui/src/subagent.rs` (add `spawn_title`, use in nested spawn)
- Modify: `crates/ui/src/transcript.rs` (`subagent_row_data_in_doc_order`, spawn badge `SubagentSpawn`)
- Test: `crates/ui/src/transcript.rs` (`subagent_row_data_reads_spawn_chips_and_prefers_live` and new fallback assertion)

**Interfaces:**
- Consumes: `ToolCall::subagent_title` (Task 1)
- Produces: `pub(crate) fn spawn_title(call: &ToolCall) -> SharedString` in `subagent.rs`: task title or `"Subagent"`.

- [ ] **Step 1: Extend the failing UI test**
  In `subagent_row_data_reads_spawn_chips_and_prefers_live`, assert `out[0].spawn.title.as_ref() == "scan"` (spawn name is `"Agent: scan"`). Add a second spawn with `"Agent"` (no title) and assert its title is `"Subagent"`.

- [ ] **Step 2: Run test and verify failure**
  Run: `forge test -p komet-ui subagent_row_data_reads_spawn_chips_and_prefers_live`
  Expected: title assertion fails (`left: "Agent"` or old label, right: `"scan"`).

- [ ] **Step 3: Implement**
  - Add `spawn_title(call: &ToolCall) -> SharedString` returning `call.subagent_title()` or `"Subagent"`.
  - Replace every `SubagentSpawn.title` construction in `transcript.rs` (row data + spawn badge) and the nested spawn in `subagent.rs` with `spawn_title(&tool.call)` / `spawn_title(&tool.call)`.
  - Keep the tab title (`SubagentPanel::tab_title`) reading `open.spawn.title`.

- [ ] **Step 4: Run tests**
  Run: `forge test -p komet-ui subagent_row_data`
  Expected: pass, including titles.

- [ ] **Step 5: Commit**
```bash
git add crates/ui/src/subagent.rs crates/ui/src/transcript.rs
git commit -m "feat(ui): title subagent surfaces from their task"
```

---

### Task 3: Hide subagent rows in the sidebar when the session is done

**Files:**
- Modify: `crates/ui/src/shell/sidebar.rs` (helper + tests)
- Modify: `crates/ui/src/transcript.rs` (`SubagentRowData::is_running` visibility)
- Modify: `crates/ui/src/shell/spaces/rows.rs` (four render call sites: threads, active sessions, collapsed-project selected session, grouped projects)

**Interfaces:**
- Consumes: `SubagentRowData` (Task 2)
- Produces: `pub(super) fn sidebar_subagents_visible(status: ChatIndicator, rows: &[crate::transcript::SubagentRowData]) -> bool`
- Produces: `pub(crate) fn is_running(&self) -> bool` on `SubagentRowData`.

- [ ] **Step 1: Write failing helper tests** in `crates/ui/src/shell/sidebar.rs` tests:
```rust
#[test]
fn sidebar_subagents_hide_once_the_session_is_done() {
    let row = |status: Option<komet_doc::SubagentStatus>| {
        crate::transcript::SubagentRowData {
            spawn: crate::subagent::SubagentSpawn {
                parent_tool_use_id: "s".into(),
                title: "scan".into(),
                model: None,
                status,
                duration_ms: None,
                tool_count: None,
            },
            live: None,
            target_device_id: None,
        }
    };
    let done = vec![row(Some(komet_doc::SubagentStatus::Done))];
    assert!(!super::sidebar_subagents_visible(ChatIndicator::Completed, &done));
    assert!(!super::sidebar_subagents_visible(ChatIndicator::Idle, &done));
    assert!(!super::sidebar_subagents_visible(ChatIndicator::Errored, &done));
    assert!(super::sidebar_subagents_visible(ChatIndicator::Working, &done));
    assert!(super::sidebar_subagents_visible(ChatIndicator::AwaitingInput, &done));

    let running = vec![row(Some(komet_doc::SubagentStatus::Running))];
    assert!(super::sidebar_subagents_visible(ChatIndicator::Completed, &running));
    assert!(super::sidebar_subagents_visible(ChatIndicator::Idle, &running));
}
```

- [ ] **Step 2: Run test and verify failure**
  Run: `forge test -p komet-ui sidebar_subagents_hide_once_the_session_is_done`
  Expected: compile failure (missing helper).

- [ ] **Step 3: Implement**
  - `sidebar_subagents_visible` returns true when `matches!(status, ChatIndicator::Working | ChatIndicator::AwaitingInput)` or `rows.iter().any(SubagentRowData::is_running)`.
  - Make `SubagentRowData::is_running` `pub(crate)`.
  - In `spaces/rows.rs`, guard every subagent loop with `if super::sidebar_subagents_visible(status, &subagents)` (use the row's `ChatIndicator` at each site). Do not filter the `subagents` vec itself; other consumers remain unchanged.

- [ ] **Step 4: Run tests**
  Run: `forge test -p komet-ui sidebar_subagents_hide_once_the_session_is_done && forge check -p komet-ui`
  Expected: pass.

- [ ] **Step 5: Commit**
```bash
git add crates/ui/src/shell/sidebar.rs crates/ui/src/shell/spaces/rows.rs crates/ui/src/transcript.rs
git commit -m "feat(ui): hide settled subagent rows in sidebar"
```

---

### Task 4: Collapsible Subagents section in Overview

**Files:**
- Modify: `crates/ui/src/shell/overview.rs` (`GitHubHeader`, `render_overview_subagents`)

**Interfaces:**
- Consumes: `SubagentRowData` (Task 2)
- Produces: `GitHubHeader.subagents_collapsed: bool` (default `false`), toggled by header click.

- [ ] **Step 1: Write the failing default-state test**
  In `crates/ui/src/shell/overview.rs` tests:
```rust
#[test]
fn subagents_section_starts_expanded() {
    assert!(!GitHubHeader::default().subagents_collapsed);
}
```
- [ ] **Step 1b: Run test and verify failure**
  Run: `forge test -p komet-ui subagents_section_starts_expanded`
  Expected: compile failure (no field `subagents_collapsed`).

- [ ] **Step 2: Implement**
  - Add `subagents_collapsed: bool` to `GitHubHeader` (`#[derive(Default)]` gives `false`). It persists across menu opens unless reset intentionally; do not reset on retarget.
  - In `render_overview_subagents`, replace the `menu_heading` with a clickable `popover::menu_row(theme, false, "overview-subagents-toggle", cx.entity_id())`, id `overview-subagents-toggle`, `mx(px(4.0))`, `.mb(px(2.0))`, `.aria_expanded(!self.github.subagents_collapsed)`, click toggles the bool with `stop_propagation`.
  - Header children: styled uppercase label `popover::tracked_upper(&format!("Subagents · {}", rows.len()))` (10px medium `text_muted.opacity(0.6)`), `div().flex_1()`, and `chevron(!self.github.subagents_collapsed, theme)`.
  - When collapsed, return the header only (`section.into_any_element()`), no empty-state note and no rows. When expanded, keep the existing empty note and rows.

- [ ] **Step 3: Verify**
  Run: `forge check -p komet-ui`
  Expected: compiles cleanly.

- [ ] **Step 4: Commit**
```bash
git add crates/ui/src/shell/overview.rs
git commit -m "feat(ui): collapse Overview subagents section"
```

---

### Task 5: Redesigned subagent activity view

**Files:**
- Modify: `crates/ui/src/subagent.rs` (`render_header`, `render_row`, `render_chip`, `Render::render`, new metrics helper + tests)

**Interfaces:**
- Consumes: `SubagentSpawn`, `SubagentLive`, `RowKind`, `chip_header_row`, `detail_section`, `detail_body`, `subagent_status_label`
- Produces: `pub(crate) struct SubagentMetrics { status: Option<SubagentStatus>, duration_ms: Option<u64>, tool_count: Option<u64>, last_tool: Option<SharedString> }` and `pub(crate) fn subagent_metrics(spawn: &SubagentSpawn, live: Option<&SubagentLive>) -> SubagentMetrics`.

- [ ] **Step 1: Write failing metrics tests** in `crates/ui/src/subagent.rs` tests:
```rust
#[test]
fn panel_metrics_prefer_the_latest_live_frame() {
    let spawn = SubagentSpawn {
        parent_tool_use_id: "s".into(),
        title: "scan".into(),
        model: None,
        status: Some(SubagentStatus::Running),
        duration_ms: None,
        tool_count: Some(2),
    };
    let done = live(SubagentStatus::Done, 5, 12_400, Some("Read"));
    let m = subagent_metrics(&spawn, Some(&done));
    assert_eq!(m.status, Some(SubagentStatus::Done));
    assert_eq!(m.duration_ms, Some(12_400));
    assert_eq!(m.tool_count, Some(5));
    assert_eq!(m.last_tool, None, "a finished child has no current tool");

    let running = live(SubagentStatus::Running, 3, 800, Some("Run"));
    let m = subagent_metrics(&spawn, Some(&running));
    assert_eq!(m.status, Some(SubagentStatus::Running));
    assert_eq!(m.duration_ms, Some(800));
    assert_eq!(m.tool_count, Some(3));
    assert_eq!(m.last_tool.as_deref(), Some("Run"));

    let m = subagent_metrics(&spawn, None);
    assert_eq!(m.status, Some(SubagentStatus::Running));
    assert_eq!(m.duration_ms, None);
    assert_eq!(m.tool_count, Some(2));
    assert_eq!(m.last_tool, None);
}
```
(Use existing `live(...)` test helper; adapt its visibility if necessary.)

- [ ] **Step 2: Run test and verify failure**
  Run: `forge test -p komet-ui panel_metrics_prefer_the_latest_live_frame`
  Expected: compile failure (missing helper).

- [ ] **Step 3: Implement metrics**
  `subagent_metrics`: `status = live.map(|l| l.status).or(spawn.status)`; `duration_ms = live.map(|l| l.elapsed_ms).or(spawn.duration_ms)`; `tool_count = live.map(|l| l.tool_count).or(spawn.tool_count)`; `last_tool = live.filter(|_| status == Some(SubagentStatus::Running)).and_then(|l| l.last_tool.clone())`.

- [ ] **Step 4: Redesign rendering**
  - `render_header`: compute `subagent_metrics`; render a padded header with a status dot + task title (medium 13.5–14px, truncate), model and status pill on the right if present; second line with lifecycle word (`Running`/`Done`/`Failed`), elapsed (`transcript::format_elapsed(ms_to_secs(...))`), tool count (`1 tool` / `N tools`) and current tool when running, plus the faint provenance line. Omit absent metrics; never render 0 as placeholder.
  - Scroll body: `px(16.0)` horizontal, `py(12.0)`, column gap `10px`.
  - `render_row`:
    - `User`: full-width neutral card (`rounded(10)`, `border_1` hairline, subtle `ink(0.05)`/surface bg, `px(12) py(10)`) with a `Message` uppercase label (10px muted) above the text (12.5px, line-height 18px).
    - `Markdown`/`LiveMarkdown`: render as today, wrapped in `w_full().min_w_0()`.
    - `ToolGroup`: each tool goes through `render_chip`, now a card: rounded 8, border hairline (busy-tinted border + subtle busy wash while unresolved), `chip_header_row` inside, expandable `detail_section` Input/Output preserved. Nested spawn badge opens nested tab as today.
    - Error/Question/Permission/AgentSwitch/ModelSwitch/Compaction rows keep their components, wrapped `w_full().min_w_0()`.
  - Empty states/footer: keep honest waiting/unavailable/settled-empty strings; footer shows `Live activity · streaming…` / `End of activity` (subtle, centered or left) instead of bare `streaming…`/`end of feed`.

- [ ] **Step 5: Run tests and check**
  Run: `forge test -p komet-ui panel_metrics_prefer_the_latest_live_frame && forge test -p komet-ui && forge check -p komet-ui`
  Expected: pass.

- [ ] **Step 6: Commit**
```bash
git add crates/ui/src/subagent.rs
git commit -m "feat(ui): redesign subagent activity view"
```

---

### Task 6: Whole-branch verification

- [ ] **Step 1: Format and verify**
  Run: `forge fmt --all && forge fmt --all -- --check && forge check -p komet-ui && forge test -p komet-proto && forge test -p komet-ui`
  Expected: format clean; check clean; all tests pass.
- [ ] **Step 2: Update PR**
  Push branch `fix/bugs-117-118-121-130` to origin (PR #137) after committing spec+plan docs and code.

```bash
git add docs/superpowers/specs/2026-12-29-subagent-names-sidebar-overview-activity-design.md docs/superpowers/plans/2026-12-29-subagent-names-sidebar-overview-activity.md
git commit -m "docs(ui): spec and plan for subagent cleanup"
git push
```
