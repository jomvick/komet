# AGENTS.md

Komet: Rust workspace (edition 2024, stable toolchain) — gpui UI + engine in one binary,
local-first with optional self-hosted sync. Read `ARCHITECTURE.md` for the design;
`docs/PARITY.md` has the per-feature status. Do not re-derive crate roles from filenames —
the crate table in `ARCHITECTURE.md` §3 is authoritative.

## Commands

- Prefer `forge` (installed at `~/.forge/bin`) for build/test/run/clippy when available: it
  wraps Cargo with a shared build store and makes repeated checks and warm rebuilds much faster.
  Use the same subcommands and arguments as Cargo. Fall back to `cargo` if `forge` is unavailable
  or a workflow specifically requires Cargo. Do not alternate `cargo` and `forge` for the same
  build/test work unnecessarily; their `target/` fingerprints are separate.
- Build/run (two binaries, so `--bin` is required — plain `cargo run` fails):
  `cargo run --bin komet` (headed; `headless` subcommand = engine only),
  `cargo run --bin komet-sync-server`.
- Verify before a PR: `cargo check --workspace --all-targets`,
  `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all`, `cargo test --workspace`.
- One crate / one test (prefer this over the full workspace — gpui builds are slow):
  `cargo test -p komet-engine <testname>`, `cargo test -p komet-harness --test acp <testname>`.
  `forge test --fast -p <crate>` runs each test in its own process, in parallel.
- Integration tests live in `crates/{engine,harness,rpc,sync,syntax}/tests/`; `crates/ui` has
  only lib unit tests (verify UI changes with `cargo check -p komet-ui`).
- Many tests are `#[ignore]`d because they need a live server or a real agent CLI. Run them with
  `cargo test -p <crate> -- --ignored` after setting `KOMET_EDGE_WS` (e.g. `ws://127.0.0.1:8787`).
- Offline UI demo with a seeded mock engine: `scripts/dev-demo.sh` (`--slow` paces streaming).

## Toolchain gotchas

- gpui-component comes from our fork jomvick/gpui-component, whose gpui deps point
  at jomvick/zed. When bumping gpui, bump the rev in the gpui-component fork first, then every
  jomvick/zed rev and the gpui-base rev in the root Cargo.toml together. Never use Zed's GPL crates
  (`markdown`, `ui`, `theme`, `editor`) — markdown/theme/components are Komet's own.
- Linux builds need gpui system libs (`libxkbcommon`, `libwayland`, `libx11-xcb`, `libfontconfig`,
  `libfreetype`, `libasound2`, `libvulkan`, `cmake`, `libfuse2`). The exact apt line is in
  `.github/workflows/release.yml`.
- Workspace dependencies and `version` are declared once in the root `Cargo.toml`; crate manifests
  reference them with `.workspace = true`. Add deps there first.

## Runtime / env

- `KOMET_DATA_DIR`, `KOMET_IPC_PORT`, `KOMET_HARNESS=mock` control local runs (used by the scripts).
- Sync is off by default. Enable with `KOMET_EDGE_URL` + `KOMET_SYNC_TOKEN`; the canonical token var
  is `KOMET_SYNC_TOKEN` — `KOMET_EDGE_TOKEN` is only the dev-bearer shortcut in `crates/engine`.
- Store roots differ by profile: local → `{data_dir}/profiles/local/`, synced/development →
  `{data_dir}/orgs/{org_id}/{user_id}/` (see `ARCHITECTURE.md` §"Local-first workspace profiles").

## Known traps

- `scripts/e2e-smoke.sh` runs the two-device smoke against the local self-hosted
  `komet-sync-server`. It builds
  `komet`, `komet-sync-server` and the `komet-rpc` `e2e_driver` example, so expect a warm target;
  prebuilt binaries can be supplied with `KOMET_E2E_KOMET_BIN` / `KOMET_E2E_DRIVER_BIN` /
  `KOMET_E2E_SYNC_BIN`. For an offline UI demo without sync, use `scripts/dev-demo.sh`.
- A new agent harness must declare its sandbox branch in the `ARCHITECTURE.md` §6 matrix **and** its
  interaction-surface row in `crates/harness/src/capabilities.rs` (golden-tested by
  `crates/harness/tests/surfaces.rs`; sandbox test pattern:
  `cline_descriptor_surface_matches_registry_expectations` in `crates/harness/tests/acp.rs`), plus a
  fixture per signal family it claims. A silent no-op must not ship.
- komet sandbox settings constrain the *agent CLI's* own permissions, not an OS boundary — see
  `docs/security.md` before touching sandbox/permission code.
- Do not run the release packaging scripts for verification; CI (`.github/workflows/release.yml`)
  owns packaging. Release signing vars/secrets are required for tagged builds.

## Conventions

- Conventional Commits with a scope, e.g. `fix(models): ...` (see `git log`).
- `CONTRIBUTING.md`: no internal API freeze; prefer small PRs and discuss large refactors first.
- Docs mix French and English — match the language of the file you edit.
- The parent repo `AGENTS.md` (`../AGENTS.md`) mandates the Superpowers skill workflow
  (brainstorm → plan → TDD → verify). `.clinerules/workflows/` holds the check/fmt/test/PR recipes.
