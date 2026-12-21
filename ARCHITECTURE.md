# komet — Architecture

> Fork of [zeronsh/comet](https://github.com/zeronsh/comet) — MIT, Copyright Wing. See `LICENSE` and `THIRD_PARTY_NOTICES.md`.

A native controller for coding agents (Claude Code, Codex, Cursor, Grok, Hermes, OpenCode, Pi, Cline, Devin, GitHub Copilot, Muse Code, Qoder) —
Rust engine + gpui UI, single binary. **100% local by default**: no sync configuration
or network calls are required. Multi-device sync is built (Loro CRDT docs through the self-hosted
`komet-sync` server) but **disabled by default** — see "Multi-device sync" in the README.

**Pillars:**
- Local-first: every device runs a small engine that stores sessions on that device; the same
  Loro CRDT docs persist locally when sync is disabled.
- Optional sync uses Loro CRDT docs (loro-mirror model) through the self-hosted `komet-sync`
  server (`crates/sync-server`: Rust + SQLite rooms + FS blobs, bearer-token auth).
- Everything device-side is Rust; no TypeScript services remain.
- Usage accounting stays outside the CRDT chat doc (`WatchUsage`, per-message token columns, profile heatmap remain excluded). Settings → Usage combines local agent-log and Komet-measured tokens, known-model API-equivalent cost estimates, provider quota, and measured run duration locally; records are clearly sourced and never synced into chat docs.
- Frontend is **gpui** (pinned Zed rev). Virtualization + markdown techniques ported from
  **mugen + pretext** (`docs/research/mugen-pretext.md`).
- One binary, **headed or headless**. Smooth transitions/animations
  (catalog in `docs/research/feature-inventory.md` §1.12).

## 1. Topology (unchanged shape, new materials)

```
gpui UI ─ in-proc/localhost RPC ─ engine A ══ device-room relay ══ engine B ─ RPC ─ gpui UI
                     │     optional komet-sync server: rooms, blobs, auth           │
                     └── optional Loro sync ─ session/registry rooms (per chat) ────┘
                                           └─ Workspace registry room ─────────────┘
```

- **Engine = backend** (was `@komet/backend`): runs agents, owns sync credentials, terminals, repos/worktrees,
  diff sync, doc hosting. Pure Rust daemon, fully functional headless.
- **UI = viewport** (was Electron): gpui app rendering engine state. Talks the same typed RPC whether the engine is in-process or a separate daemon. Organized around **spaces** — (device, folder) pairs, local or synced according to the active profile. The sidebar is the data: an attention-sorted Sessions list, filtered by a searchable spaces dropdown ("All spaces" included) that also hosts space management. The horizontal tabs are a **device-local viewport** onto that list (`ui-settings.json` `openTabs`, cross-space): closing a tab is local-only — archiving is an explicit sidebar action — and a sidebar click (re)opens a session as a tab. The new-session canvas carries a space picker (defaulting to the sidebar filter, else the last selected space); new sessions are minted onto the picked space's device via relay-forwardable RPCs.
- **Sync server (`komet-sync-server`)**: self-hosted Rust service (VPS via Docker or any PC).
  SQLite per room (frames), blobs on the filesystem, and the operator-configured
  shared bearer token (`KOMET_SYNC_TOKEN`) for standalone sync deployments.
- **Remote environments (`komet serve`)**: an isolated sync server plus an engine
  on the remote machine. Pairing uses version-2, single-use invitations (15-minute
  expiry) exchanged for per-controller credentials; credentials are stored hashed
  server-side and can be individually listed or revoked with `komet access`.
  `komet access migrate` explicitly rotates existing shared-bearer `serve.json`
  configurations and requires controllers to pair again. This is separate from the
  standalone sync-server `KOMET_SYNC_TOKEN` configuration.

### Headed / headless
Single binary `komet`:
- `komet` — headed. If an engine is already listening on the IPC port, connect to it; otherwise
  start a detached `komet engine` child and attach over localhost IPC. It survives the window and
  app closing, so sessions continue without a service-manager installation. `komet engine stop`
  requests a graceful shutdown. If the child cannot start or become ready, fall back to an engine
  **in-process** (RPC over an in-memory duplex — same protocol, zero serialization shortcuts, so
  the boundary stays honest) and serve that engine on the IPC port. Binding remains best-effort.
- `komet headless` — engine only. It serves the local profile over localhost IPC. When `KOMET_EDGE_URL` and `KOMET_SYNC_TOKEN` are configured, it also joins the self-hosted sync server and hosts its DeviceRoom for remote control. A VPS can run this while a laptop's UI drives it.

### Local-first workspace profiles

Workspace selection is an immutable storage boundary captured at engine startup:

- `WorkspaceScope` is the immutable storage boundary captured once at engine startup: `Local`, `Synced`, or `Development`.
- Sync transport requires both a server URL and the shared bearer token. A token alone does not enable network access.

| Startup condition | `WorkspaceScope` | Online transports |
| --- | --- | --- |
| No sync URL or shared bearer configured | `Development` | Disabled |
| Sync URL and shared bearer configured | `Development` | Enabled |
| Explicit compatibility profile (migration/import paths) | `Synced` | Enabled when URL and bearer are available |

Sync transport activates only when `KOMET_EDGE_URL` and `KOMET_SYNC_TOKEN` are configured.

The headed app starts its engine as a detached process using the same binary and inherited runtime
configuration. It does not install or enable a system service. `komet engine stop` is the explicit
graceful stop for that engine; service-managed deployments continue to use `komet daemon`.

**Current default (local-only):** no sync server ships preconfigured (`KOMET_EDGE_URL` unset),
so every start resolves to the local-development profile with online transports disabled. To enable
sync, deploy `komet-sync-server` (see `docs/self-hosted-sync.md`) and set `KOMET_EDGE_URL` and
`KOMET_SYNC_TOKEN` on each device.

The resolved profile selects the session snapshots, registry snapshot, run journals, and attachment cache that may contain workspace data:

| Scope | Store and journals | Uploads |
| --- | --- | --- |
| `Local` | `{data_dir}/profiles/local/` | `{data_dir}/profiles/local/uploads/` |
| `Synced` (legacy) | `{data_dir}/orgs/{org_id}/{user_id}/` | `{data_dir}/orgs/{org_id}/{user_id}/uploads/` |
| `Development` | `{data_dir}/orgs/{org_id}/{user_id}/` (compatibility path) | `{data_dir}/orgs/{org_id}/{user_id}/uploads/` |

The development store root preserves the historical on-disk layout for upgrade compatibility. Local identity lives in `{data_dir}/local-profile.json`; its UUID is stable across restarts and separate from sync credentials.

Older releases wrote synced and development attachments to `{data_dir}/uploads/`, and persisted those absolute paths in transcripts. Existing compatibility readers retain access to the legacy cache while new staging and commits use the active profile's uploads root.

Device identity and machine resources remain device-scoped under the common data directory: `device-id`, repository registration, managed worktrees, agent credentials/accounts, and UI settings. They are available across profiles, but they do not contain or expose another profile's transcripts or attachments.

#### Privacy boundary and follow-ups

Local and synced profiles keep separate data roots. The UI offers an explicit one-time import when switching local work into a configured synced profile; local attachments remain jailed under their profile's upload root.

The following product work is intentionally deferred:

1. Explicit session selection and copy between local and synced profiles, including attachment copying, provenance, and conflict behavior.
2. Browsing both scopes simultaneously or switching the visible scope without restarting the engine.
3. A supported self-hosted backend contract covering authentication modes, room APIs, authorization, persistence, and blob storage. Current endpoint and bearer overrides remain development/deployment seams, not a promised compatibility surface.

## 2. Data model — all Loro

Two persistent doc kinds. When sync is enabled they share one loro-protocol room protocol over WebSocket; local-only profiles persist the same docs without joining rooms:

1. **Session doc** (per chat) — the transcript + durable command queue. Schema is a Rust port of
   `packages/session-doc` (same container names/shapes so the sync tail materializer keeps working): `meta` map, `messages` list (parts as list-of-maps with **LoroText bodies** — the
   measured 1.03× oplog shape; never LWW value rewrites), `commands` list with ledger rules 1–3
   (append-only per-device entries; host-only outcomes; dedupe/TTL/supersede evaluation).
   Continuation splitting at 256KB, render-only tool parts (full inputs stay in the host's local
   run journal), tail/diff sidecars. Constants carried over (`STREAM_COMMIT_MS=120`,
   `DO_FLUSH_MS=5s`, compaction at 8MB, retain 30d, tail 64).

2. **Workspace registry doc** (per profile) — the `registry1` snapshot stores spaces (id, deviceId, path, name?, gitDetected, checkoutId), the chats index (id, deviceId, title, archived, cwd, branch, checkoutId, spaceId, parentChatId, lastSeenAt, lastMessagePreview/At, config), devices, session-status rows, and checkout-diff summary pointers. A space is a device+folder pair in the active profile; the owning device's `SpacesSync` stamps git presence so branch pickers and the diff sidebar can gate without another RPC. Local scope keeps the registry entirely in its profile store. Synced and development scopes join `/registry/{orgId}/ws`, backed by the private per-user room `reg1/{orgId}/{userId}`; rows are never visible to every member of an organization.

   Writer discipline: each device writes its own device and session-status rows, rows for chats it hosts, and git stamps for spaces it owns. Creates, renames, archives, and seen marks are LWW sets accepted from any device. `deleteSpace` tombstones the space and every chat/session row in it in one commit. Presence uses ephemeral room frames rather than durable heartbeat writes.

   *Why one registry and not N tiny docs:* the sidebar needs one subscription for the whole list (grouping, resort animations, unseen markers). Its rows contain indexes rather than transcripts, so one local snapshot and, when enabled, one room connection remain bounded and cheap.

3. **Mirror layer** (`komet-doc` crate) — Rust equivalent of loro-mirror: typed structs for the
   schema, **incremental** application of `doc.subscribe` diffs into cached state (no full
   re-hydration per change — this is also what fixes komet's known O(transcript) re-projection
   inefficiency, remaining-work item 1a), and a diff-reconcile write path (evaluate `lorosurgeon`
   0.2.x as a dep; our schema is small enough to hand-roll if it doesn't fit). The UI renders
   mirror state directly with per-entry change notifications — the "endgame" the TS
   implementation documented but never reached.

### Command plane
Send/steer/interrupt/respondInput = durable command entries in the session doc (`QueueCommand`),
executed by the chat's **host** device (executor gated on chat ownership; mark-processed BEFORE
execute; steer with no live run dispatches as the next turn). Offline sends queue in the doc.
This is komet's proven design, kept verbatim.

Komet Pilot exposes explicit cross-provider task delegation through `delegate_task` and
`get_delegated_task`. Each accepted task is a separate child chat linked by `parentChatId`,
shown under its parent in the session list, and dispatched to a different enabled provider on
a fresh `komet/<name>` git worktree. The worktree starts from the parent's current committed
branch; dirty or untracked primary-checkout files are not copied or changed. Delegation is
approval-gated for each call, capped at eight direct children and 12,000 task characters, and
uses the `WorkspaceWrite` sandbox with auto-approval and internal MCP disabled. The parent
provider retrieves the child's status and up to 6,000 characters of result output with
`get_delegated_task`. This is a local-engine capability; remote-environment routing and
copying working-tree changes are deliberately not included.

## 3. Cargo workspace

```
komet/
  Cargo.toml                 # workspace
  crates/
    proto/        komet-proto    # wire types: AgentEvent, ToolCall, RunRequest, Model,
                                 # entities, RPC envelopes (serde; ndjson framing);
                                 # `view` = the pure derivations both frontends share
                                 # (sort orders, staleness gating, grouping, boot gate)
    doc/          komet-doc      # session-doc + workspace-registry schemas, mirror layer,
                                 # parts fold, continuations, command ledger, sidecars
    sync/         komet-sync     # loro room client (join/VV backfill/fragments/backoff),
                                 # ephemeral presence, DocsStore (SQLite snapshots +
                                 # processed-command ledger)
    harness/      komet-harness  # Harness trait over the ACP protocol (claude/codex/cursor/
                                 # grok/hermes/pi/opencode/cline/qoder/devin/copilot via
                                 # org-maintained adapters + managed npm install), mock;
                                 # steering mailbox, requestInput, models/reasoning/
                                 # options catalogs
    engine/       komet-engine   # sessions engine (pub/sub, run journal, recovery, stall
                                 # watchdog), doc host + command executor, repos/worktrees,
                                 # checkout-diff sync, terminals (portable-pty; text mirror
                                 # via komet-term on every terminal), uploads,
                                 # agent accounts (cred swap), sync bearer credentials,
                                 # device-room host/peers, identity, single-instance lock,
                                 # local project-memory integration and internal MCP tools
    memory/       komet-memory   # per-device SQLite activity/fact store, privacy filters,
                                 # bounded writer, FTS5/BM25 search, handoff briefings, code graph,
                                 # and one-way Obsidian export
                                 # (never session/workspace sync)
    rpc/          komet-rpc      # UiRpc/ControlRpc: typed req/resp/stream over WS (tokio-
                                 # tungstenite) + in-memory transport; device-room virtual
                                 # sockets ({s,k,to,from} frames)
    term/         komet-term     # gpui-free terminal emulator core (alacritty Term + vte):
                                 # grid/scrollback/selection/alt-screen/truecolour cells, mouse
                                 # report modes, titles + bell, and the plain-text reads an
                                 # engine needs (screen, tail, delta since seq). Shared by
                                 # komet-ui's panel and komet-engine's PTY pump.
    ui/           komet-ui       # gpui app: shell, sidebar, conversation, composer,
                                 # terminal view (paint + theme over komet-term), diff pane,
                                 # settings, animation kit
    syntax/       komet-syntax   # tree-sitter syntax highlighting contracts (paint-only
                                 # token runs; no UI/RPC/engine deps)
     update/       komet-update   # self-update: versioned dirs + `current` symlink, service
                                  # restart, macOS app-bundle staging (macOS + Linux only)
     sync-server/  komet-sync-server # self-hosted sync server (SQLite rooms, FS blobs, bearer auth)
   apps/
     komet/                       # the binary (headed default, `headless` and `engine` subcommands)
   docs/                          # this file + research reports
```

Engine async runtime: **tokio** throughout; the UI bridges via `gpui_tokio` (`Tokio::spawn`
futures surfaced as gpui `Task`s). In-process mode runs the engine on its own tokio runtime
thread; the UI never blocks on it.

## 4. UI plan (gpui) — parity + smoothness

Reference: `docs/research/gpui.md`, `docs/research/mugen-pretext.md`,
feature spec `docs/research/feature-inventory.md` §1.

- **Deps**: `gpui` + `gpui_platform` pinned to one Zed rev (Apache-2.0). **We do not use Zed's
  GPL crates** (`markdown`, `ui`, `theme`, `editor`) — markdown, components, and theme are ours.
- **Transcript**: gpui `list()` + `ListState::new(n, ListAlignment::Bottom, overdraw)` (sum-tree
  offsets, follow-tail). On top of it, port the mugen behaviors that gpui doesn't give us:
  - stick-to-bottom **spring** with feed-forward tracking of streaming growth; interrupt from
    *user input* (wheel-up / drag), re-engage within a 70px band; own-send re-engages + smooth
    scrolls;
  - **block-granularity rows** (one row = one markdown block / tool group, not one message) with
    stable ids `msgId#blockId`; live turn stays unsplit, re-splits on persist; optimistic echo
    rows share the client-minted id so persistence never flickers;
  - row height memoization keyed by (row id, content length, width) so a streamed token
    re-measures one row;
  - scroll-anchor absorption for above-viewport height changes.
- **Markdown** (`komet-ui::markdown`): `pulldown-cmark` parsing on `background_spawn` with
  coalescing (Zed's proven pattern), block-level incremental re-parse of the streaming tail
  (incremark's O(delta) idea: only re-parse from the last stable block boundary), monochrome
  theme where **numbers drive layout, colors are paint**. Code blocks: monospace, no wrap ⇒
  height = lines × line-height (layout independent of highlight); syntax highlighting via
  `synoptic`/`syntect`-class tokenizer run time-sliced in the background, colors applied as text
  runs (paint-only). Streaming **fade-in veil** on newly appended text via `with_animation`
  opacity (paint-layer, never affects layout). `prefers-reduced-motion` honored.
- **Composer**: hand-rolled gpui text input (start from Zed's `examples/input.rs`: IME, selection,
  clipboard, key actions), compact↔expanded auto-flip by measured text width, auto-grow 76–260px,
  Enter/Shift+Enter, Send→Steer→Stop morph, drafts + attachments per chat, drag-drop/paste
  images, QuestionPanel (paged, 1-9 keys, 220ms auto-advance) replacing the composer while input
  is requested. Pickers (harness/model, traits, repo w/ folder browser, branch w/ worktree
  toggle) as gpui popovers with `menu-in` scale/fade.
- **Terminal**: `alacritty_terminal` (vte state machine, MIT/Apache) wrapped by `komet-term`, a
  gpui-free emulator core shared by both sides — the UI paints its grid snapshots, the engine
  mirrors every terminal and answers screen/tail/delta-since-seq/last-command reads in clear text —
  agents may list and read any Komet terminal over MCP but never write to, open or close one; `portable-pty` on the engine side; custom
  gpui grid element; tabs w/ drag-reorder (150ms sliding transforms), height drag 160px–55vh, 12ms
  input coalescing / 80ms resize debounce, 1MB replay, detach ≠ close.
- **Diff pane**: unified-patch parser → virtualized file/hunk/line rows, per-file collapse
  (180ms height tween), time-sliced highlight, 200ms width transition on the pane itself.
- **Animation kit** (`komet-ui::motion`): small helpers over gpui `Animation` reproducing the
  komet catalog — `fade-in` (0.5s, cubic-bezier(0.16,1,0.3,1), translateY 4→0),
  `komet-pulse` staggered cell wave (loaders), `gradient-spin-pulse` matrix
  spinner (WorkingIndicator + rotating flavour word), `menu-in`/`dialog-in` scale-fades, 200ms
  ease-out width/height transitions for sidebar/panes, sidebar-resort **slide animation**
  (we own the list, so animate row positions directly — the View Transitions equivalent, 260ms
  cubic-bezier(0.22,1,0.36,1)), reduced-motion switch.
- **Theme**: always-dark monochrome, oklch-derived neutral scale precomputed to Hsla, hairline
  borders, Geist/Geist Mono bundled fonts.
- **Wallpaper** (`komet-ui::settings::wallpaper`): image imported under `{data_dir}/wallpapers/`,
  painted over the window or the main panel. Background effect `None` paints the image; `ASCII`
  rasterises it once — off the UI thread — into a single RGBA glyph-grid texture, cached on disk
  per (image, params, 256 px size bucket), so the paint path stays one image per frame.

## 5. Engine plan

Direct ports of komet behaviors (spec: feature-inventory §3):
- **Sessions engine**: per-session broadcast hub; on-disk run journal (resumable `seq` replay,
  crash auto-resume); persistent steerable sessions (steering mailbox at step/turn boundary; idle
  reaper; turn-quiesce watchdog that only parks a silent turn already showing completed output);
  recovery stamps `aborted`. There is no hard per-turn stall timeout: agents may legitimately be
  quiet for minutes, and terminal `RunOutcome` plus the 45 s freshness gate distinguish a failure
  from a slow turn. A silent turn is parked only after quiescence, never failed by a timeout.
- **Doc host**: per-chat handle (join room, VV backfill, write user entries + stream assistant
  segments at 120ms commits, drain commands host-only with processed-ledger idempotence, publish
  diff sidecar, presence); warm-open recent chats (14d/cap 30); nudge-driven cold open; SQLite
  snapshot store.
- **Harness** (`docs/research/harness.md`, protocol decision `docs/research/acp.md`): every
  agent speaks the **ACP protocol** through an org-maintained adapter (`claude-agent-acp`,
  `codex-acp`, `pi-acp`, …) — one shared `AcpHarness` with per-agent
  specs (executable, npm package, model/reasoning/option catalogs, steering mode, quiet-settle
  behavior). Adapters install once via npm, lazily on first use (`adapter_install.rs`), or
  resolve from PATH / npm global bins / login-shell PATH (`shell_env.rs`); a `mock` harness
  covers tests. The bespoke stream-json (Claude) and app-server JSON-RPC (Codex) harnesses
  were retired with the ACP conversion — those modules now hold static model catalogs.
- **Cross-harness delegation (planned)**: only an explicit user request may ask the primary
  chat's agent to delegate. The primary remains the coordinator: it selects a target harness
  and model, launches a child session in an isolated workspace, tracks its lifecycle, and
  receives the child's result before replying. The durable relationship must link the parent
  chat and originating tool-use id to the child chat; retries must be idempotent. Child
  sessions should reuse existing chat status and harness execution rather than inventing a
  second agent runtime. The session UI will render linked children as branches under the
  parent, with provider and live status. This is separate from native ACP subagents, which
  Komet currently observes inside one harness and one chat. The branch marker on those spawn
  chips is only the first visual cue: cross-provider launch, cancellation, recovery, and
  result handoff are not implemented yet, and no delegate tool should be advertised until
  those engine paths exist.
- **Repos/diffs**: git2 or `git` subprocess (subprocess — matches komet, avoids libgit2 edge
  cases); worktrees under `~/.komet/worktrees`; fs watchers (`notify`) + 2min repair; diff
  capture (patch + numstat + untracked, 3MiB cap, sha256) → workspace registry summary + diff
  sidecar. `GetGitCheckoutState` returns a typed checkout (`ready` with branch/root/dirty
  totals, `notRepository`, or `error`), so a failed probe never renders as a clean repo.
- **Files preview**: text, supported raster images (PNG/JPEG/GIF/WebP/BMP), and explicit
  binary/unsupported/too-large states. Images reuse the conversation decoder, are capped at
  8 MiB, and render read-only with name, dimensions, size and fit-to-window.
- **Memory handoff**: project memory is local per device. On a fresh session or agent switch,
  the engine appends a delimited briefing to the run prompt (never to the user's transcript)
  and records a provenance-only `ContextHandoff` on the switch marker: source labels and
  sizes, memory-on/off, transcript replay, and preparation failures. The raw briefing and
  secrets stay out of the synced doc; an empty memory falls back to transcript replay.
- **Agent accounts**: credential-slot swap (macOS Keychain via `security-framework`, files
  elsewhere), plan labels, usage probes, paste-code/browser-poll OAuth flows.
- **Auth**: bearer shared secret (`KOMET_SYNC_TOKEN`) against the self-hosted `komet-sync`
  server; no third-party identity provider, no login screen. Default is **no sync server
  configured** ⇒ pure local scope; setting `KOMET_EDGE_URL` + `KOMET_SYNC_TOKEN`
  enables the synced profile.

## 6. Native-first access mapping

**Rule.** For every harness, each access control (sandbox level, permission,
approval behavior) must map through exactly one of three branches, chosen in
order:

1. **Native mechanism exists → use it.** If the agent exposes its own control
   (CLI flag, config file, ACP config option, permission request protocol),
   Komet must drive that mechanism — never a parallel reinvention.
2. **No native mechanism → a dedicated Komet-side fallback, documented as
   such.** Today that fallback is the ACP permission bridge
   (`acp_auto_permission`, `crates/harness/src/acp/mod.rs`): Full access
   auto-allows, Read only auto-denies `Command`/`FileWrite`, WorkspaceWrite
   defers to the user-facing permission bridge. A dropped resolver degrades
   to Deny — never a silent allow.
3. **Neither → leave it out, loudly.** Unsupported surfaces must be rejected
   (`ValidationError::ProviderOptionsRejected`) or hidden from the UI — never
   accepted and silently no-op'd.

Live reference matrix (branch + mechanism):

| Harness | Branch | Mechanism (all native unless noted) |
| --- | --- | --- |
| Codex | 1 | `sandbox_mode` / `approval_policy` / `writable_roots` / `network_access` (`CodexSandbox`) |
| Claude | 1 | sandbox settings: `filesystem` allow/deny, `allow_unsandboxed_commands` (`ClaudeSandbox`) |
| OpenCode | 1 | native permission config via `opencode.json` overlay (`OPENCODE_CONFIG_CONTENT`) + opt-in sandbox runtime |
| Grok | 1 | native CLI flags `--sandbox` / `--permission-mode` / `--always-approve` (`grok_args_for_sandbox`) |
| Antigravity | 1 | native CLI `--sandbox` + `--mode plan` (`crates/harness/src/antigravity/mod.rs`) |
| Cline | 1 (partial) | native `auto_approve` boolean on Full access + native `provider` select injection; ReadOnly/WorkspaceWrite rely on branch 2 |
| Devin / GitHub Copilot / Qoder | 2 | native ACP permission requests mapped through the engine permission bridge |
| Custom ACP | 2 | user-configured command gets the same native ACP permission bridge; Komet injects no CLI sandbox flags it cannot verify |
| Muse Code | 1 | native Muse Session Protocol permission requests and sandbox mode (`--disable-sandbox` only for Full access) |
| Cursor | 1 | `sandbox` passed through the shim into SDK params (`crates/harness/src/cursor/mod.rs`) |
| Hermes / Pi | 2 | documented "no CLI sandbox, so the ACP permission policy is their access control" (branch-2 fallback) |
| Any | 3 | `sandbox_options` for unsupported providers → `ProviderOptionsRejected` (`crates/proto/src/agent.rs`) |

A new harness must declare its branch explicitly (see the "sandbox surface"
declaration test, pattern of `cline_descriptor_surface_matches_registry_expectations`
in `crates/harness/tests/acp.rs`); a silent no-op must never ship unnoticed.

### Interaction surface (same rule, transparency columns)

The same "declare, don't paper over" rule applies to what Komet *shows* of a
run. The single source of truth is `capabilities::interaction_surface(HarnessId)`
in `crates/harness/src/capabilities.rs` (exhaustive `match`, no `_ =>` arm);
`HarnessDescriptor.surface` and Settings → Agents project that table instead of
declaring a second copy. `crates/harness/tests/surfaces.rs` fails when a
harness has no golden row or declares an all-`None` surface (a disguised
no-op).

| Harness | Questions | Compaction | Subagents | Plans | Tool progress |
| --- | --- | --- | --- | --- | --- |
| Claude Code | `Native` (`AskUserQuestion`) | `LifecycleWithSummary` | `Tagged` | `ToolChip` (`TodoWrite`) | `Final` (no partial tool stdout on the 2.1.x wire; a background Bash task's settled `task_notification` — status + the CLI's own one-line summary — reaches `ToolProgress` as a final snapshot) |
| Codex | `Native` (`item/tool/requestUserInput`) | `BoundaryOnly` | `Tagged` | `LivePanel` | `Streaming` (`outputDelta`, closed by a settled `aggregatedOutput` + exit-code snapshot) |
| Cursor | `None` (`askQuestion` has no answer channel in the SDK) | `BoundaryOnly` | `Tagged` (`taskUpdate`) | `ToolChip` | `Final` (the shim maps no partial content) |
| Grok / OpenCode | `PermissionShaped` | `None` (Gate B) | `NestedSession` | `ToolChip` | `Streaming` |
| Devin / GitHub Copilot / Hermes / Pi / Cline / Qoder / Custom ACP | `PermissionShaped` | `None` (Gate B) | `TaggedIfEmitted` | `ToolChip` | `Streaming` |
| Antigravity | `None` (one-shot NDJSON run: no way to answer in-run) | `None` (no signal observed) | `None` | `ToolChip` | `Final` |
| Muse Code | `Native` (`request_user_input`) | `Lifecycle` | `Tagged` (`subagent_spawn`) | `LivePanel` | `Streaming` |
| Mock | `Native` | `LifecycleWithSummary` | `Tagged` (recursive) | `LivePanel` | `Streaming` |

Each cell says what the **adapter maps**, never what a CLI is hoped to send: an
ACP `Streaming` row means intermediate content is carried, not that a given
agent was observed emitting it. The ACP draft capabilities (`elicitation.form`,
`session.compaction`) stay behind the per-`HarnessId` allowlists
`KOMET_ACP_ELICITATION` / `KOMET_ACP_COMPACTION` (comma-separated slugs, no
global `on`), and **no agent is enrolled** until `docs/research/acp.md` records
live evidence for it (Gate B). Until then every ACP agent keeps
`PermissionShaped` questions and `None` compaction, and the UI shows no
affordance it cannot honour — a harness that cannot answer a question renders
the question as a visible notice, never a reply field that goes nowhere.

### Accounts, identity and real usage

The Phase-0 capability matrix in `capabilities::capabilities(HarnessId)` is the
single source of truth for the three independent questions the reliability plan
asks. `HarnessDescriptor.capabilities`, Settings → Providers and Settings → Usage
project it; `crates/harness/tests/capabilities.rs` fails on a missing or drifted
row. `AccountMode` is about what **Komet** can keep and switch, not what the
provider allows. Each usage surface is separate: provider quota is never inferred
from Komet-measured turns, and a missing value is never rendered as zero.

| Harness | Accounts | Identity (source actually read) | Usage (real source) | Known limit / fallback |
| --- | --- | --- | --- | --- |
| Claude Code | Multi | Detectable: Claude config `oauthAccount` + Keychain credentials | Provider quota: Anthropic OAuth usage endpoint | Locked Keychain → identity `Error`; API-key login → `NotReported`, empty OAuth response → `RetrievalError` |
| Codex | Multi | Detectable: `auth.json` account claims | Provider quota: ChatGPT usage endpoint | API-key login has no ChatGPT quota → `NotReported` |
| Cursor | Multi | Detectable: `auth.json` + `state.vscdb` profile | Provider quota: Cursor usage endpoint | Offline → last persisted sample with its date; unreadable store → identity `Error` |
| Devin | Multi | Detectable: Devin CLI credential store | Komet-measured turns only | No quota endpoint and no readable counter |
| Grok | Multi | Detectable: Grok CLI auth store | Local logs: Grok CLI usage log | Log missing/partial → `NotReported` with reason |
| Hermes | Multi | Detectable: Hermes CLI auth store | Komet-measured turns only | No quota endpoint and no readable counter |
| Pi | Mono | Not exposed: `auth.json` carries a provider label, not a person | Local logs: Pi usage log | Adding a login replaces the active provider login |
| OpenCode | Mono | Detectable: OpenCode SQLite credential table | Local logs: OpenCode usage log | CLI-managed single credential; an unreadable SQLite store → identity `Error` |
| Cline | Multi | Detectable: Cline CLI credential store | Komet-measured turns only | No quota endpoint and no readable counter |
| Qoder | Multi | Not exposed: opaque credential file; slots are Komet labels | Komet-measured turns only | Can keep/switch slots, cannot name the person |
| Copilot | Mono | Detectable: GitHub Copilot token / user endpoint | Provider quota: GitHub Copilot quota endpoint | Replace-only: a new login replaces the single token slot |
| Custom ACP | Mono | Not exposed: provider-specific command | Komet-measured turns only | Komet does not manage credentials for arbitrary commands; the manifest stores env var names only, values stay in Komet's process environment |
| Antigravity | Multi | Detectable: keyring + Google userinfo, opaque fallback | Provider quota: Antigravity quota endpoint | Opaque key → identity `NotExposed`, never a fake email |
| Muse | Multi | Detectable: Muse CLI auth store | Local logs: Muse usage log | Counters absent → `NotReported`; attribution uses activation timeline |
| Mock | Mono | Not exposed: test double | Komet-measured turns only | Test harness, never advertised as real |

**Fallbacks.** A read failure yields `AgentIdentityStatus::Error` (retryable), never
`NotConnected`; an agent whose CLI exposes no identity yields `NotExposed` with a
message. Usage has exactly three states: `Available` (source + collection date),
`NotReported` (reason: no endpoint, no account, not collected, no token counter)
and `RetrievalError` (message + retry). A persisted last-known sample may be shown
during an error, but it keeps its collection date and is never rewritten to zero. Credentials stay in the local account store; RPC and UI carry only ids and
status.

## 7. Parity exclusions & deliberate changes

- **Excluded from the CRDT doc**: token-usage display (profile heatmap, lifetime stats,
  per-message token columns, `WatchUsage`). Rate-limit meters and the Settings → Usage view are
  *kept* as local, source-labeled data (provider quota, CLI logs, Komet-measured turns); they are
  not synced and never masquerade as provider billing.
- **Changed**: Postgres entity sync/server → workspace registry + self-hosted sync server; Electron/React/mugen → gpui with
  ported techniques; Node harness SDKs → ACP adapter protocols; WebRTC → device-room relay.
- **Kept verbatim**: session-doc schema shape + constants, command ledger rules, room design,
  render-parts privacy policy, UX behaviors and animation timings.

## 8. Milestones

Status legend: ✅ shipped · 🟡 shipped with named gaps (see `docs/PARITY.md`).

- ✅ **M0 Scaffold** — workspace builds; `proto`/`doc` crates with ledger + parts + continuation
  unit tests; gpui hello-window runs.
- ✅ **M1 Doc + sync core** — `komet-doc` mirror over loro 1.13; room client syncs with the
  self-hosted sync server; Rust⇄server⇄Rust convergence test (M1 exit: two Rust peers converge
  through a real session room, tail endpoint serves).
- ✅ **M2 Engine core** — Claude harness end-to-end headless: `komet headless` with local
  turn, journal + doc writes, recovery test.
- ✅ **M3 UI core** — shell (sidebar/panes/header), transcript (virtualized, markdown, streaming,
  stick-to-bottom), composer (send/steer/stop, question panel); local chat fully usable headed.
- ✅ **M4 Multi-device** — device-room host/client virtual sockets, remote device control, workspace
  registry sync, bearer auth, presence. Proven live by `scripts/e2e-smoke.sh`:
  two headless engines against a real sync server — B queues a run into the chat doc, the
  nudge wakes host A, A executes (mock harness), transcript + session status sync back to B.
- 🟡 **M5 Full surface** — terminals, diff pane, repo/branch/folder pickers + worktrees,
  agent accounts UI, settings (devices/shortcuts/archived), Codex + Cursor + Grok + Hermes +
  OpenCode + Pi + Cline harnesses. Gaps: composer attachment UI (engine upload RPCs exist).
- 🟡 **M6 Polish** — two-device e2e smoke, keyboard map, clippy/fmt sweep, Linux packaging
  (`scripts/package-linux.sh` + release profile), macOS bundling config (`dist/macos/`,
  not executed — needs a Mac). Gaps: Windows packaging —
  the workspace already cross-compiles for `x86_64-pc-windows-gnu`
  (UI included), but daemon, updater, credential ACLs and packaging are still unix-oriented.

## 9. Open questions (tracked, non-blocking)

1. ~~loro-protocol Rust client/server interoperability~~ — resolved by the Rust sync server
   (the frame protocol is small and we control both ends).
2. `lorosurgeon` fit for the mirror write path vs hand-rolled reconcile.
3. Cursor harness (komet has it; CLI surface for Rust TBD) — parity item, scheduled after Codex.
4. Text shaping performance for analytic row heights: gpui measures shaped text natively (Rust ⇒
   cheap), so we start with gpui `list()` measurement + memoization rather than porting pretext's
   full analytic kernel; revisit only if cold-open of huge transcripts measures slow.
