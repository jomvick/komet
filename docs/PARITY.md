# Parity checklist

Status of the native rewrite against `docs/research/feature-inventory.md`
(§1–§8), audited against the tree after M6. Legend: **done** (implemented and
tested), **partial** (core in place, listed gaps), **deferred** (intentionally
not built yet).

## §1 Desktop app

| Item | Status | Notes |
| --- | --- | --- |
| 1.1 Window shell | partial | gpui window, always-dark theme, external links via OS browser. Deferred: frameless-inset/traffic-light chrome (macOS packaging not executed), single-instance lock, dev-vs-packaged port split (env vars instead). |
| 1.2 App phases | done | Local-first shell with engine failure state and boot splash with fade-out cap (`ui/src/shell.rs`). |
| 1.3 Shell layout | done | Collapsible drag-resizable sidebar (208–400), right Changes pane (360–760, 52% cap), header variants, widths persisted to `ui-settings.json`. Titlebar GitHub control (GitHub mark + chevron left of the right-pane toggle, only with a GitHub remote): dropdown with branch (open repo/branch), the branch's PR with checks (opens in browser; "Create pull request" compare link otherwise), recent commits (open their diff tab), and Changes `+/-` (focus the Git diff tab) — `ui/src/shell/github.rs`. |
| 1.4 Keyboard shortcuts | done | Customizable keymap, click-to-record with conflict detection, per-row reset (`ui/src/settings/shortcuts.rs`); persisted with UI settings. |
| 1.5 Routes | partial | Native navigation instead of URL routes; settings pages: devices / providers / appearance / files / notifications / shortcuts / archived / sync / security. Profile page (heatmap) is an §8 exclusion. |
| 1.6 Sidebar | done | Device switcher, project filters and grouped project sessions, independently collapsible Project and Threads sections (collapse states persisted), Threads with a dedicated no-project session action, status dots (staleness-checked), row context menu (rename/archive/delete), resort glide. |
| 1.7 Composer | done | Send/Steer/Stop morph, compact↔expanded flip, per-chat drafts, optimistic echo with failure return-to-draft, QuestionPanel (paged, auto-advance, number keys), all four pickers (harness/model, traits, repo with folder browser + clone/create, branch with worktree toggle), image attachments (paste/drop/picker → strip → chunked upload to host device → `withAttachments` refs in prompt text + inline image blocks for the Claude harness; per-chat stash, failure hand-back, lightbox — `ui/src/attachments.rs`). |
| 1.8 Transcript | done | Doc-projection source, virtualized, markdown + syntax highlight, tool folding (ToolGroup/ToolChip), input/error chips, stick-to-bottom band, MessageRail minimap (hover preview, hidden < 48rem), user-bubble attachment thumbnails (112×80, read-back from owning device, 2s→15s retry ladder, seeded cache, click-to-expand lightbox). |
| 1.8a Files preview | done | Tree/search/open, text editor with syntax highlighting, and a read-only image viewer for PNG/JPEG/GIF/WebP/BMP. `ReadWorkspaceFile` classifies image vs text vs binary/unsupported/too-large and reuses the conversation image decoder (8 MiB cap); the viewer shows name, dimensions and size with fit-to-window. Editing is never offered for images. |
| 1.8b Git context | done | `GetGitCheckoutState` distinguishes a ready checkout (root, branch or detached HEAD, changed files, insertions/deletions), a non-repository folder, and a Git read error. The Changes pane renders those as explicit states and offers Retry; a failed probe never looks like a clean repo. Existing branch/worktree/PR/checks entry points keep the repo/worktree/device association. |
| 1.8c Memory handoff | done | On a fresh session or agent switch, the engine injects a delimited project-memory briefing into the run prompt (never persisted as message text) and records a provenance-only handoff card on the transcript: source labels/sizes, memory chars, transcript replay, and preparation failures. Raw memory and secrets never enter the synced doc. Empty memory resumes from transcript replay; corrections/pinning/forgetting live in Settings → Memory. |
| 1.9 Providers settings | done | One expandable card per agent: enable toggle, CLI install/version/update state, Connect; expanded body lists saved accounts (Active, Switch/Forget), Add account (paste-code and browser-poll flows), or the CLI sign-in command for agents without an in-app login. Isolated GitHub CLI device login and per-account Copilot token injection. Device switcher (`targetDeviceId`). Account mode and identity/usage capability come from `capabilities::capabilities` (one matrix, no parallel lists): Multi keeps saved slots and switches; Mono (Copilot, OpenCode, Pi) labels the action “Replace account” and explains that signing in replaces the current login. Identity status is typed — Detected, Not connected, Not exposed, or Read error — so a credential-read failure is never rendered as “not connected”. Usage meters live in Settings → Usage, not here. |
| 1.10 Terminal panel | done | Session-scoped tabs, drag-reorder, middle-click close, height drag, replay-then-tail streams, input coalescing, ANSI emulator: grid paint + theme over `komet-term`, the gpui-free shared core (`crates/term/`, `ui/src/terminal/`). |
| 1.11 Changes viewer | done | Patch → file/hunk/line rows, per-file collapse, ±gutters, time-sliced highlighting, preparing/clean/error states, checkout_id → device+cwd resolution. |
| 1.12 Motion catalog | partial | Motion kit (cubic-bezier curves, fade-in/quick, splash-out, pulse/gradient spinners, menu/dialog-in, resort glide). Core motion paths honor gpui's reduced-motion flag (loaders, hover fades, scroll and pane tweens); there is no Komet-specific preference control. |
| 1.13 State & connection | done | All subscriptions (SyncStatus, WatchDevices/Chats/Sessions/CheckoutDiffs, per-chat WatchDocMessages, LocalDevice probe); bounded backoff reconnect (500ms→10s, ±20% jitter, 6 attempts) with `Reconnecting`/`Degraded`/`Failed{retryable}` states, last frame and optimistic echoes kept across the gap, sends fired while down parked in a local outbox, ephemeral `RunPhase` frames naming the live wait. |
| 1.14 Engine lifetime | done | The headed app starts a detached `komet engine` child when no engine is listening; sessions survive window/app close. `komet engine stop` gracefully stops it; startup falls back to embedded mode if the child fails to attach. |
| 1.15 Agent shell panel | done | Right-panel « Shell agent » (`ui/src/agent_shell.rs`) showing what Claude/Codex report about their own CLI tool calls: `Exec` chip commands + harness progress tails. Read-only transcript projection — no PTY wiring, nothing journaled (see `docs/security.md`). |
| 1.16 Appearance & wallpaper | done | Light/dark/system theme, accent, terminal chrome. Wallpaper over the whole window or the main panel, imported under `{data_dir}/wallpapers/`. Background effect `None` / `ASCII`: a single choice with no configuration — picking ASCII runs a fixed recipe (120 glyph columns, classic ramp, image colours, 35 % opacity) that turns the image into a glyph grid, rasterised once off the UI thread into one RGBA texture, cached at `{data_dir}/wallpaper-cache/{sha256}.png` per (image, params, 256 px size bucket). ASCII reads PNG/JPEG only; WebP/GIF keep working under `None`. `ui/src/settings/wallpaper/` |
| 1.16a First-run onboarding | done | Guided agent install/sign-in via Providers, theme selection, optional VPS setup and pairing, permissions, and a setup summary. VPS pairing can be skipped and remains available in Settings (`ui/src/onboarding.rs`, `ui/src/settings/sync.rs`). |
| 1.17 Built-in browser | done (human surface) | Right-panel Browser tab on a system Chromium-family binary (`ui/src/browser/`): discovery order `CHROME_PATH` / `KOMET_BROWSER_BIN`, then PATH (`google-chrome-stable`, `google-chrome`, `chromium-browser`, `chromium`, `brave-browser`, `brave`, `microsoft-edge-stable`, `microsoft-edge`, `obscura`), then per-OS paths (macOS: `/Applications` and `~/Applications`). Launched headless (`--headless=new --ozone-platform=headless --remote-debugging-port=0`, `--allow-insecure-localhost`, real-version UA) with a persistent per-panel profile under `{data_dir}/komet/browser-profiles/{sha256(panel_key)}`. Chromium is pooled per profile and refcounted; a keeper thread owns the child and `PR_SET_PDEATHSIG` kills it with Komet. Rendering is `Page.startScreencast` + per-frame `Page.screencastFrameAck` (flow control), not polling; the viewport follows the panel size via `Emulation.setDeviceMetricsOverride` (device scale included). Fidelity: frames are converted to gpui's BGRA, Chrome runs with `--force-color-profile=srgb` and `--force-device-scale-factor=2` (full-resolution HiDPI frames), Komet's appearance is forwarded as `prefers-color-scheme`, and a lossless PNG replaces the JPEG frame once the page has been idle 250 ms. Each surface of a shared profile gets its own Chrome window (a background tab would stop painting); a renderer crash (`Inspector.targetCrashed`) or lost browser shows an error with Retry. Live regression tests against a real Chromium: `cargo test -p komet-ui --lib browser::live_tests -- --ignored` (Linux). Address bar (URL + search, history suggestions, localhost/private IP on `http://`, `:PORT` shorthand), back/forward/reload/stop, find-in-page (JS highlight, match count), zoom, device/touch emulation presets, screenshot to `capture_dir` (default Downloads), element-select mode with labelled `CSS.highlights` and “Add to chat”, Console drawer (`Runtime.consoleAPICalled` / `Runtime.exceptionThrown`, level filters, `Runtime.evaluate` REPL), History, Favorites, **Downloads** (CDP `Browser.setDownloadBehavior` + `downloadWillBegin`/`downloadProgress` — progress bar, Open/Reveal via gpui, configurable folder) and **Network** tabs (`Network.enable`: request/response/error rows; canceled ≠ failed; `ERR_CERT_*` flagged; local host / http / https labeled), clear-browsing-data dialog (`Storage.clearDataForOrigin`, `Network.clearBrowserCookies`, `Network.clearBrowserCache`). Gaps: no request/response bodies view; restore reopens the panel's last page only (`UiSettings.browserUrls`), not a set of tabs. Agent control of the surface: see 3.6. |
| 1.18 Browser settings | done | Settings → Browser (`ui/src/settings/browser.rs`, persisted in `ui-settings.json` as `BrowserPrefs`): search preset or custom `{q}` template, home page, history on/off + retention (30/90/365 days/forever), default zoom, remember zoom per host, screenshot directory, downloads directory (`Browser.setDownloadBehavior` re-applied live via `SetDownloadDir`), default emulation preset, Clear history / Clear browsing data. The default search is Google; at load time an exact legacy DuckDuckGo default migrates to Google while any explicit choice is kept (`BrowserPrefs::migrate`, tested). `KOMET_SEARCH_URL` overrides both. |

## §2 Control plane

| Item | Status | Notes |
| --- | --- | --- |
| ListHarnesses / ListModels | done | Relay-forwardable. |
| Run/Subscribe/Interrupt/Steer/RespondInput RPCs | done (changed shape) | Deliberate redesign: these ride the durable doc command queue (`QueueCommand {run|steer|interrupt|respondInput}`) instead of device-addressed RPCs — same capability, offline-tolerant. |
| Repos/folders/worktrees RPCs | done | Relay-forwardable, including `GetGitHubStatus` (GitHub remote → repo URL, branch PR + checks via the user's `gh` CLI, recent commits, diff stats). |
| Uploads / ReadAttachmentChunk | done | Chunked staging → durable file; path-jailed reads; attachments live only on the host device. |
| Terminals RPCs | done | Open/Subscribe/Write/Resize/Close, forwardable. |
| Agent-account RPCs | done | Full login/activate/forget/poll surface, forwardable. |
| LocalDevice | done | `{deviceId}`; IPC-only (never forwarded). |
| DataRpc watches + QueueCommand | done | — |
| Mutate ops | done | createChat/renameChat/setChatArchived/deleteChat/renameDevice done; markChatSeen accepted as a no-op (unseen markers UI-local); `SetChatConfig` exposed as a Mutate op dispatching to `set_chat_config` (`engine/src/rpc.rs`). |
| Sync authentication | done | Self-hosted sync uses the shared bearer configured by the operator. |
| Wire types | done | `komet-proto`: AgentEvent, ToolCall kinds, models/options, entities, SyncStatus. |

## §3 Backend engine

| Item | Status | Notes |
| --- | --- | --- |
| 3.1 Lifecycle | partial | Device registration, presence heartbeat (ephemeral, 15s), stale-session recovery, host-only doc executor with steer→new-turn fallback, single-instance data-dir lock, crash shield (process-wide panic hook: logs payload + location, leaves a `last-crash.log` marker reported and cleared at next boot; journal stamping stays with boot-time `recover_stale`). `komet status` reports sync configuration and engine liveness; `komet daemon install/start/stop/restart/status/uninstall` manages launchd / systemd `--user` units (install-time PATH and sync token captured into the unit). Gaps: login-shell PATH capture for the headed app, parent-PID watchdog. |
| 3.2 Sessions engine | done | Run journal on disk with crash recovery (aborted stamps), steering mailbox at step boundaries, doc hooks at boundaries, streamed part folding at STREAM_COMMIT_MS, idle reaper (parked sessions end clean as `Idle` after 30min, no aborted stamp). Every non-completed `Done` is preceded by `RunOutcome` (cause, message, bounded detail, exit code), folded into the transcript and journal; boot recovery emits `EngineRestart`, user Stop emits `Cancelled`, crashes/timeouts keep their own cause. Turn-quiesce watchdog parks only a silent turn whose fold shows completed output with no unresolved tool/input; it never fails the turn. **No hard per-turn stall timeout**: agents may legitimately be quiet for minutes, and blocked-vs-active is carried by unresolved tool/input parts plus the 45s freshness gate (`engine/src/sessions.rs`). |
| 3.3 Session-docs host | done | docs.sqlite snapshots + processed-command ledger, mark-BEFORE-execute, room join per open chat, diff sidecar publish, cold-chat delivery both directions (nudge POST on queue for remote-hosted chats + warm-open on nudge receipt). Gap (minor): no boot-time warm-open of recent chats (14d/30) — cold chats rely on nudges. |
| 3.4 Terminals | done | PTYs, 1MB bounded replay + `afterSeq` resume, 32 max, exited 30-min TTL, live shells survive detach. Text mirror via `komet-term` on every terminal; agents can list/read any Komet terminal through the MCP `terminal_list`/`terminal_read` tools but cannot write, open, close or run commands (`engine/src/terminals.rs`, `engine/src/mcp/`, rules in `docs/security.md`). |
| 3.5 Repos/diffs | done | list/add/clone/create, branches, worktrees, checkout identity; CheckoutDiffSync (fs watchers + repair pass, name-status+numstat+patch incl. untracked, 3MiB cap, sha256, sidecar publish); chat.branch upkeep from HEAD watch; folder listing with timeout. |
| 3.6 Browser tools for agents | done (v1) | Typed MCP tools drive the **visible** Browser surface (spec `2026-11-24-browser-agent-tools-design.md`): `browser_navigate/snapshot/click/fill/press_key/wait/screenshot/console/annotations` on the internal `komet` server, routed through a job bridge in the engine (`browser_bridge.rs`, awaited with a 30 s timeout) to the UI executor (`shell/browser_agent.rs`, polls `PollBrowserJobs` only while a surface is open, posts `BrowserJobResult`). Snapshot uids are valid for one generation (`elements_seq`); clicks use real CDP mouse events at the element box; `fill` runs a JSON-escaped focus+value+events script. Writes are gated by the existing MCP policy (`Decision::Ask`); no surface → explicit error, never a spawned browser; `PollBrowserJobs`/`BrowserJobResult` are IPC-only `LOCAL_ONLY` and never relay-forwarded; the `agent:` profile namespace (`process::agent_profile_key`) is reserved for agent-only sessions. Phase 4 annotation loop: elements the user picks in select mode ("Add to chat") are also queued as annotations; `browser_annotations` drains them with a fresh screenshot path (empty reply = nothing pending, never invented). Deferred: request/response bodies over the tools. |
| 3.7 Sync / uploads / agent accounts / device-room | done | Shared bearer + self-hosted sync; chunked uploads; host relay (virtual sockets over `{s,k,to,from}` frames) + peer link cache. Account swap covers Claude, Codex, Antigravity, Cursor, Qoder, Devin, Grok, Muse, Cline and Hermes; Copilot is replace-only; OpenCode/Pi are CLI-managed mono. Usage has three explicit states per agent (`Available` with source+date, `NotReported` with reason, `RetrievalError` with retry) — provider quota, CLI local logs and Komet-measured turns stay labeled and separate. |
| 3.8 Automations | done (local scope) | Settings → Automations configures manual, one-time UTC, recurring IANA-timezone, session-completion and project-file-change triggers; definitions and run history persist locally in the owning engine. The local harness and model catalogs power explicit agent/model cycling (or the agent default); unavailable models are surfaced instead of silently substituted. Each run uses a fresh writable worktree; per-automation Composio allowlists expose and pre-authorize only selected tools, while unselected Komet-injected MCP tools are denied and unavailable selections fail closed. Custom MCP tool-level filtering is deferred; a worktree is not an OS isolation boundary (see `docs/security.md`). Durable occurrence/event ids, debounce/coalescing, per-target claims/outcomes, session links, watcher coverage-gap reporting, and explicit automation-origin tracking prevent duplicate or recursive runs. Target routability is validated on save and dispatch; each project gets its own normal Komet session. Graceful engine shutdown drains active automation runs, and interrupting a linked session settles its target. Deferred: remote owner selection and cross-environment routing/waiting. |


## §4 Harness

| Item | Status | Notes |
| --- | --- | --- |
| Claude Code adapter | done | stream-json, model discovery/effort ladders, AskUserQuestion → requestInput, steering via persistent input, init dedup, subagent filtering, background Bash settles through `task_notification` as a final `ToolProgress` snapshot (no partial stdout on the 2.1.x wire — declared, not simulated). **Live-verified against the real `claude` CLI 2.1.215**: doc-queued run → host executor → subprocess → streamed reply landed complete in the doc. |
| Codex adapter | done | `codex app-server` JSON-RPC (thread/start/resume, sandbox policy), command output streams via `outputDelta` and closes with the settled `aggregatedOutput` + exit-code snapshot. |
| Cursor (SDK shim) | done | PINNED `@cursor/sdk@1.0.28` driven through Komet's own `shim.mjs` (JSONL over stdio), **not** ACP: Cursor's ACP surface strips nested subagent transcripts. `askQuestion` is disallowed at agent creation — the SDK exposes no answer channel, so a question would block the run forever — declared `QuestionSurface::None` (no reply affordance in the UI). Subagents arrive as tagged `taskUpdate` frames, compaction is boundary-only (`summary-completed`), tool progress is `Final` (no partial content mapped). SDK credentials are separate from `cursor-agent login` (`CURSOR_API_KEY`). |
| Sandbox / permissions (Paseo parity) | done (gaps) | Provider-native `SandboxOptions` (Codex/Claude/OpenCode, serde-strict) + `validate_run_request` fail-fast + options-win-over-level precedence + OpenCode `OPENCODE_CONFIG_CONTENT` overlay with merge semantics live-verified (`docs/superpowers/plans/2026-08-27-paseo-parity-sandbox.md`; `engine/tests/sandbox_validation.rs`). Non-sandbox providers reject non-empty options. Known gaps (OpenCode): no runtime check that `ask` patterns actually prompt through ACP; `read` defaults to `allow` with no sensitive-file deny list; no OS-level isolation (upstream sandbox-runtime plugin not integrated) — see `2026-08-28-sandbox-access-improvement-plan.md` tracks C1–C5. |
| Grok (ACP) | done | Shared `AcpHarness` spec; `grok agent stdio`, turn-boundary steering. |
| Hermes (ACP) | done | Shared `AcpHarness` spec; `hermes acp` (Nous Research's native ACP server), turn-boundary steering, no effort ladder yet. |
| Pi (ACP) | done | Shared `AcpHarness` spec; community `pi-acp` adapter (pinned 0.0.33, npx fallback), turn-boundary steering, minimal→max thinking ladder. |
| Devin (ACP) | done | Native `devin acp` server, turn-boundary steering, descriptor/surface test. |
| GitHub Copilot (ACP) | done | Native `copilot --acp` server, turn-boundary steering, descriptor/surface test. |
| Qoder (ACP) | done | Shared `AcpHarness` spec; `qoder --acp` (Alibaba's native ACP server), turn-boundary steering, no effort ladder (models configured in Qoder settings), self-update via `qoder update` with npm fallback, descriptor/surface test. |
| Custom ACP agents | done | One generic `AcpHarness` router over the device-local `custom-acp-agents.json` manifest; each entry is an executable + argv (no shell interpretation), models are probed live and encoded as `custom-acp:<agent>/<model>`, and the selected profile is resolved again at run time so a removed/disabled agent fails explicitly. Managed from Settings → Providers or the `add_custom_acp_agent` MCP tool; no external CLI config is written. |
| Muse Code (MSP) | done | Native `muse serve` JSON-RPC driver; the picker uses every Meta model and per-model effort variant advertised by live `model/list`, default first. The persisted catalog is refreshed from the CLI at engine and UI startup (and on picker open), retaining known rows if a live probe fails. Workspace sandbox, permissions, resume, steering, cancellation, and unsupported MCP notices are covered by protocol-fixture tests. |
| Mock harness | done | Scripted event replay; powers tests + the e2e smoke. |
| Compaction surface | done (ACP agents pending) | `MessagePart::Compaction` per cycle with status, trigger, tokens and `summary_bytes`; the text stays journal-only by default (`KOMET_COMPACTION_SUMMARY_IN_DOC` opts into ≤8 KiB in the doc) and is fetched with `GetCompactionSummary` on the host, else a typed `unavailable`. One id per compaction, never per run; two cycles give two parts. Claude (status + boundary + summary), Codex/Cursor (boundary only), Muse (item) emit it; Antigravity has no observed signal and the eight ACP agents stay `None` until Gate B evidence lands in `docs/research/acp.md`. |
| Subagent transcripts | done (live per-agent verification pending) | Host-local projection of the run journal (`WatchSubagent`: subscribe-then-replay, deduped by `seq`); no child doc, nothing synced. The parent chip keeps status plus a single terminal write of duration/tool count, and the journal is discarded with the chat. A remote viewer sees the status and "transcript not available on this device" — never a silent blank. |
| Questions | done (ACP elicitation gated) | `MessagePart::Input` keeps every answer append-only with source and device; a concurrent answer is kept as a displayed conflict (`applied: false`) and never replayed into the prompt. Claude and Muse are native, the ACP family uses the permission-shaped fallback (draft `elicitation.form` behind a per-agent allowlist, none enrolled), Antigravity and Cursor declare `None`. `secret` answers are capped, masked in the UI and never exported. |

## §5 Session doc schema

| Item | Status | Notes |
| --- | --- | --- |
| Containers (meta/messages/commands), LoroText bodies | done | Shape-compatible with TS `packages/session-doc`; `tokens` dropped per §8. |
| Command rules (append-only, host outcome writer, evaluateCommand) | done | Processed-ledger dedupe, TTL, supersede rules. |
| Continuation splitting / joining (MSG_INLINE_MAX 256KB) | done | `split at part boundaries`, `root#cN`, render-time join. |
| Render-parts privacy policy | done | WriteFile content / Edit bodies / etc. stripped; full inputs only in the host journal. |
| Sidecars (tail, diff) + constants | done | — |
| Provider switching | done | Provider-owned session ids, transcript replay after each provider watermark, and visible switch markers in the transcript. |

## §6 Sync (self-hosted)

Sync is Loro CRDT docs through the self-hosted `komet-sync-server` (SQLite rooms,
filesystem blobs, bearer auth; `docs/self-hosted-sync.md`).

| Item | Status | Notes |
| --- | --- | --- |
| Sync rooms (sessions/devices) | done | Loro rooms via `komet-sync-server`; `KOMET_EDGE_URL` + `KOMET_SYNC_TOKEN` seams. |
| Auth at sync | done | Bearer shared secret; dev mode `user@org` bearers. |
| Durable nudges / sidecars | done | Replay on join (cap), sidecar slots — reimplemented sync-side. |
| Reprise réseau | done (Linux/macOS; Windows pending) | Happy-eyeballs dialing for every socket (`dial::connect_ws`); suspend/resume detector (`wake::subscribe`) cuts reconnect backoffs; backoff waits consume `subscribe_online` and park (60 s safety) while the OS reports no path; path monitors: macOS NWPathMonitor, Linux `/proc/net/route` poll — Windows `NotifyNetworkConnectivityHintChange` FFI still to do. E2e proven by `scripts/e2e-smoke.sh` scenarios (`restart`, `wake`, `cut`). |
| Server hardening (phase 1 of the sync plan) | done | Atomic blob uploads (temp + rename), shared SQLite pragmas (`open_conn`), dead `frames` table gone from registry rooms, idle-room eviction (10-min TTL, 512-room ceiling, memory only — SQLite keeps the data). |
| Workspaces par machine | done | Mémoire de navigation et filtre par workspace, badge libellé+hôte, libellés uniques, réglages machine relayés (`targetDeviceId`), import de projet (clone git ou archive chunkée), « open in file manager » local-only, compteur d'activité par workspace (`docs/workspaces.md`). |

## §7 Server → sync

| Item | Status | Notes |
| --- | --- | --- |
| Hosted account and organization service | removed | Sync access is configured with the self-hosted server URL and shared bearer. |
| Postgres/signaling dropped | done | Nothing depends on them. |

## §8 Exclusions

| Item | Status | Notes |
| --- | --- | --- |
| Token-usage display dropped | done (narrowed) | No `WatchUsage`, no doc `tokens`, no profile heatmap, no per-message token columns in the CRDT transcript. Settings → Usage still shows provider quota and CLI-log-derived tokens locally, with the source and sample date; those values are not synced and are not provider billing. |

## Deferred (cross-cutting)

- **Mobile app** — out of scope for the native rewrite so far.
- **E2EE** — transport is TLS + sync bearer tokens; end-to-end encryption of doc
  contents not designed.
- **macOS packaging execution** — config + steps in `dist/` only (needs a Mac).
- **Browser: network request/response bodies over the agent tools** — the visible surface
  is agent-drivable (3.6, annotations included); bodies remain (Phase 4 remainder).
- **Engine hardening**: boot warm-open of recent chats. (Parent-PID watchdog,
  single-instance data-dir lock and crash shield are done — see 3.1; no per-turn
  stall watchdog by design — see 3.2.)

## Summary

Table rows above: **62 done · 4 partial**, 1 removed, plus the cross-cutting deferrals (mobile,
E2EE, macOS packaging execution, browser annotations/network bodies, engine hardening, and the
remaining automation remote-routing gaps) — the last overlaps the named gaps in the partial rows.
The "done" bucket includes the qualified variants ("done (human surface)", "done, one intentional
deferral", …).
