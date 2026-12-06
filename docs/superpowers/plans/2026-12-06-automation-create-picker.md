# Automation Creation Picker Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Rebuild the automation creation popup's project/agent section around one selected project and compact composer-inspired selectors.

**Architecture:** Keep automation wire/storage compatibility by representing the chosen project as a one-element targets vector. Replace the visible multi-select rows and cycling agent control with stateful dropdown menus, grouped alongside the existing automation instructions input in a composer-like layout.

**Tech Stack:** Rust 2024, GPUI, komet-proto, existing UI popover/menu primitives.

**Spec:** `docs/superpowers/specs/2026-12-03-automations-design.md` (Create/edit popup).

## Global Constraints

- The UI lists local projects only; remote owner selection and cross-environment routing remain deferred.
- A target is identified by `(environment_id, space_id)`; do not store or route by a project path alone.
- Keep the selected project's wire representation as one `AutomationTarget` in the existing vector.
- Agent/model choices use the local engine catalog; no silent fallback for an explicitly unavailable model.
- Preserve the current name, trigger, schedule/event, permissions, save, cancel, and history behavior except where layout changes require moving fields.
- Use existing theme tokens and native GPUI popover conventions.

## Review Focus

- No available projects: show an explanatory empty/disabled project selector and refuse save.
- Project removed while popup is open: save still validates routability and shows the existing engine error.
- Long project or agent names: selector label truncates without changing the selected id.
- Agent menu has one item or none: selection remains stable and disabled/error state is clear.
- Opening one menu then another does not leave overlapping menus or stale selection.

---

### Task 1: Single-project selection and form validation

**Files:**
- Modify: `crates/ui/src/settings/automations.rs`
- Test: `crates/ui/src/settings/automations.rs`

**Interfaces:**
- Consumes existing `Automation.targets: Vec<AutomationTarget>` and local `Space` catalog.
- Produces a helper/state invariant that keeps at most one selected local space id and serializes it as the existing one-element target vector.

- [ ] **Step 1: Write a failing test** named `automation_form_accepts_exactly_one_target` asserting empty targets and two targets are invalid while one target is valid.
- [ ] **Step 2: Run `cargo test -p komet-ui --lib automation_form_accepts_exactly_one_target`** and verify it fails because multi-target form validation currently succeeds.
- [ ] **Step 3: Implement single-target form validation and update the selection action to replace the selected id instead of toggling a list.**
- [ ] **Step 4: Verify the focused test and existing automation form tests pass.**

### Task 2: Composer-inspired creation popup layout and selectors

**Files:**
- Modify: `crates/ui/src/settings/automations.rs`

**Interfaces:**
- Uses Task 1's single-target selection invariant.
- Consumes `Space`, `HarnessId`, existing local catalog loading, `popover::menu_row`, `popover::menu`, and `ComposerInput`.
- Produces compact Project and Agent selector controls, each with an open/closed menu, within the creation popup.

- [ ] **Step 1: Inspect and test any extracted pure selector-state helpers**, ensuring project choice replaces the prior selection and closes the menu.
- [ ] **Step 2: Rebuild the popup's top area** so Project and Agent selectors share a compact horizontal row, the Name remains visible, and the Instructions composer is a prominent tall multiline field below them.
- [ ] **Step 3: Replace the agent cycling control with a menu of enabled local harnesses; selecting one closes the menu and reloads its model catalog.**
- [ ] **Step 4: Add selected project/agent labels, truncation, empty states, and click-outside/menu-close behavior using existing theme and popover conventions.
- [ ] **Step 5: Run `cargo test -p komet-ui --lib automations` and `cargo check -p komet-ui`.**

### Task 3: Final verification

**Files:**
- Verify: `crates/ui/src/settings/automations.rs`
- Verify: `docs/superpowers/specs/2026-12-03-automations-design.md`

- [ ] **Step 1: Run `cargo fmt --all -- --check` and `git diff --check`.**
- [ ] **Step 2: Run the UI test suite with `cargo test -p komet-ui --lib`; record unrelated baseline failures if any.**
- [ ] **Step 3: Review the popup source and states against the supplied composer screenshot and confirm single-project selection plus trigger controls remain discoverable.**
