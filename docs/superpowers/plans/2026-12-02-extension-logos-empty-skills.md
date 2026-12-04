# Extension Logos and Empty Skills Section Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Show recognizable local brand logos for MCP servers and Composio catalog apps, and keep Komet-installed skills visible and useful when the section is empty.

**Architecture:** Use bundled static SVG assets through Komet's existing GPUI icon registry. Add a deterministic MCP server brand resolver that recognizes known services and defaults to the existing plug for unknown/custom servers. Keep Komet skills as a separate section, always rendered on All and Skills tabs, with an empty-state message that directs users to Add skill.

**Tech Stack:** Rust 2024, GPUI, embedded SVG assets, cargo unit tests.

**Spec:** `docs/superpowers/specs/2026-12-02-extension-logos-empty-skills-design.md`

## Global Constraints

- Use locally embedded SVG assets; no runtime CDN requests or React dependency.
- Use authentic brand assets for recognizable services; unknown/custom MCPs use the generic plug mark.
- Preserve external-agent MCP configuration, connector execution, authentication, and existing worktree changes.
- Keep the “Installed in Komet” skills section visible on All and Skills tabs even when empty.

## Review Focus

- MCP entries may have a recognized brand in either ID or human-readable name; tests pin case-insensitive matching and generic fallback.
- Tool names can contain punctuation, spaces, or transport details; logo recognition must not rely on unsafe URL/command data.
- Existing catalog logos must remain available for Composio apps; test representative mappings and the current fallback.
- Empty skills list must not hide the section on All or Skills tab; other tabs and “Your skills” must remain unchanged.
- A successful skill install must become visible after refresh; check the install path and ensure it feeds the Komet-owned skills inventory.

---

### Task 1: Give recognized MCP servers authentic logos

**Files:**
- Modify: `crates/ui/src/settings/extensions.rs`
- Modify: `crates/ui/src/icons.rs`
- Add: `crates/ui/assets/icons/<brand>.svg` only for missing relevant official assets
- Test: `crates/ui/src/settings/extensions.rs` unit tests

**Interfaces:**
- Add a private pure resolver from MCP `id` and display `name` to an optional embedded static SVG path and optional brand tint.
- `render_agent_mcp_row` uses the resolved logo at the existing icon size, with `icons::PLUG` fallback.
- Existing Composio `composio_logo_tile` mapping remains the source for known catalog-app logos; extend the mapping/assets only when a catalog brand currently falls back.

- [x] **Step 1: Write failing tests** for known Browser Use / Chrome DevTools and Composio names/IDs, case-insensitive aliases, an available brand from the existing Composio catalog mapping, and generic fallback for an unknown MCP.
- [x] **Step 2: Run `cargo test -p komet-ui --lib settings::extensions::tests::`**; new tests failed before resolver implementation.
- [x] **Step 3: Implement the resolver and local asset registrations.** Use official static SVGs from Lobe Icons when that brand exists, and official vendor assets for brands not covered by Lobe Icons. Do not request logos at runtime.
- [x] **Step 4: Update the MCP row to render the resolved logo, retaining the existing generic plug fallback.**
- [x] **Step 5: Run the focused resolver/icon tests and `cargo check -p komet-ui`; all pass.

### Task 2: Keep the Komet-installed skills section visible and verify installs appear

**Files:**
- Modify: `crates/ui/src/settings/extensions.rs`
- Test: unit tests in `crates/ui/src/settings/extensions.rs`

**Interfaces:**
- The section is shown when `show_skills` is true, regardless of `komet_skills_total`.
- Non-empty sections retain the existing rows and Add skill behavior. Empty sections show concise text directing users to Add skill.

- [x] **Step 1: Write failing tests** pinning that an empty Komet skill section remains render-eligible on All and Skills tabs, and is not rendered on Connectors tab.
- [x] **Step 2: Run the focused Extensions tests**; visibility assertions failed before the section-render change.
- [x] **Step 3: Render the “Installed in Komet” header and a clear empty-state message when count is zero; preserve current populated rows and section pagination.**
- [x] **Step 4: Inspect `install_komet_skill`; a successful install closes the form, clears its inputs, calls `refresh`, and rebuilds the Komet skills cache from `LIST_HARNESS_EXTENSIONS`.**
- [x] **Step 5: Run `cargo test -p komet-ui --lib`, `cargo check -p komet-ui`, `cargo fmt --all -- --check`, and `git diff --check`; 825 tests passed, 5 ignored, all checks pass.
