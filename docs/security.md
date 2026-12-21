# Security notes

## Sandbox is not a host boundary

Komet's sandbox settings configure the **agent CLI's own permission and sandbox mechanisms** (Codex `sandbox_mode`/`approvalPolicy`, Claude Code permission modes and settings permissions, OpenCode permission patterns, Grok `--sandbox`/`--permission-mode`, Cursor SDK `mode`+`sandboxOptions`, Antigravity `--sandbox`/`--mode plan`). They are **not** an OS-level isolation layer. The composer access chip (`Read only` / `Sandboxed` / `Full access`) maps to `SandboxLevel` for every harness; Claude/Codex/OpenCode also receive a `SandboxOptions` table.

### What the sandbox constrains

- The flags/permissions passed to each agent CLI at spawn time.
- With explicit `SandboxOptions`, komet maps your choices to native provider options instead of escalating to full access.

### Full access is a delegation, not a missing prompt

`Full access` exists to give the agent total control: it acts without asking, and
komet writes **no permission row per auto-approved call**. That silence is the
contract of the level, not a dropped fact — the level itself is the authorisation
(the composer access chip, and `SandboxLevel` on the run request), and narrating
every auto-approved call would only bury the transcript in the consequences of a
choice the user already made. The same rule governs `Read only`'s auto-denials
(the refused tool call is still visible through its error).

What komet never allows silently is a decision that **contradicts** the level: an
implicit `AllowAlways` outside Full access, a deny overwritten by a later
resolution, or a dropped permission request degrading to an allow. See
`acp_auto_permission` (`crates/harness/src/acp/mod.rs`) and the deny-wins fold in
`crates/doc/src/parts.rs`.

### What it does NOT constrain

- There is **no container or VM isolation**. Agent processes run directly on the host with your user's privileges.
- Anything the agent CLI can reach despite its own restrictions is still reachable: your files, network, credentials in your environment.
- A misbehaving or compromised CLI that ignores or mishandles its own sandboxing offers no second line of defense from komet.

Run agents on machines/data you accept exposing to them. Use OS-level isolation (containers, VMs) if you need a real boundary.

### Precedence rule (`options wins`)

- If a run request carries `sandbox_options`, it takes precedence over the legacy global `sandbox` level; the legacy field is ignored for that run.
- Without `sandbox_options`, behavior falls back to the legacy `sandbox` level exactly as before — old clients keep working unchanged.
- Yolo/auto-approve mode does not silently override an explicit `SandboxOptions`: granular options stay in effect even when auto-approve is on.

### Fail-fast validation

Explicit `sandbox_options` are validated by the engine (`validate_run_request`) before any process spawns. Invalid combinations (e.g. writable roots outside the workspace without full access, an OpenCode bash pattern table lacking a `"*"` fallback, unknown permissions) fail immediately with a structured error rather than producing a partially-applied configuration at runtime.

### Known limitations

- **Claude Code:** some granular constraints cannot be expressed via command-line invocation alone (e.g. strict `fail_if_unavailable` enforcement); they rely on the CLI honoring its own settings.
  - Filesystem deny rules map as `Edit(path)` (deny write) and `Read(path)` (Paseo `denyRead`, e.g. `~/.ssh`, `~/.aws`); `allow*` entries and `additionalDirectories` merge into `additionalDirectories`.
   - `sandbox.enabled` and `network.strictAllowlist` ARE first-class komet fields now (`ClaudeSandbox.enabled: Option<bool>`, `NetworkSandbox.strict_allowlist: Option<bool>`); `enabled: false` turns the whole Claude sandbox translation off, `strictAllowlist` is forwarded to the settings sandbox `network.strictAllowlist` key.
    - **Filesystem enforcement is Bash-only:** `excluded_commands` maps to `Bash(cmd:*)`, `filesystem.deny`/`deny_read` map to `Edit(path)`/`Read(path)`, and `filesystem.allow` maps to `additionalDirectories`. The CLI enforces these on tool calls, not as an OS-level filesystem jail. A `Bash` tool invocation that bypasses the permission layer is not blocked by these rules.
   - **A5 sandbox-runtime (`SandboxEnvironment::Srt`) remains opt-in only** for unattended runs — not the default. No container/VM isolation is implied by the settings above.
  - The `settingsPermissions` passthrough merges last over the generated permissions map, so it can override sandbox-derived entries. Escalation-shaped values (a `defaultMode` other than `"default"`/`"acceptEdits"`, or an allow entry of `"*"`, bare `"Bash"`, or `"Bash(*…)"`) are rejected at validation time; other passthrough content is forwarded unvalidated.
- **Codex:** `approval_policy` now expresses every Paseo level (`never`/`untrusted`/`on-request`/`granular`). `web_search` is Paseo's `disabled|cached|indexed|live` enum with bool compatibility (`true`→`live`, `false`→`disabled`); the Codex wire only carries a bool, so anything non-`disabled` maps to `webSearch: true`. `features` is Paseo's object form (`name → true|false|policy object`); the mapper emits the object so `network_proxy`-style policies survive (input arrays of names are accepted for compatibility).
- **Grok / Hermes / Pi:** the access chip is native `SandboxLevel`. Grok gets `--sandbox read-only|workspace` plus `--permission-mode plan|acceptEdits|bypassPermissions` (and `--always-approve` on full access). Hermes and Pi have no CLI sandbox; ACP `session/request_permission` auto-denies writes/commands in Read only, auto-allows on Full access, and blocks on the permission bridge when Sandboxed.
- **Cursor:** `SandboxLevel` is forwarded to the SDK shim. Read only → `mode: "plan"` + `sandboxOptions.enabled`; Sandboxed → sandbox enabled in agent mode; Full access leaves both off. (`autoReview` is classifier auto-approve and is not used for Read only.)
- **Antigravity:** Read only → `--sandbox --mode plan`; Sandboxed → `--sandbox`; Full access omits both. Print mode still needs `--dangerously-skip-permissions` because agy cannot prompt over stdio.
- **OpenCode:** the access chip always produces an `OPENCODE_CONFIG_CONTENT` overlay (`SandboxOptions.opencode` when set, otherwise `from_level(sandbox)`). Komet generates a minimal `opencode.json` and passes its CONTENT through the env var (final-precedence), so the user's own config is not touched. Configured native MCP servers are disabled in that child process only; Komet-injected servers remain opt-in per prompt. The bare per-tool fields `read`, `edit`, `external_directory`, `webfetch`, `websearch` are emitted alongside the `bash` pattern map; a bare field set AND present in `unscoped_actions` wins (no duplicate key). **Merge semantics validated live against opencode CLI 1.18.23** (`opencode debug config`, 2026-08-28): (1) `OPENCODE_CONFIG_CONTENT` wins over a project `opencode.json` for the `"*"` fallback — the old `OPENCODE_CONFIG` file mechanism LOST to project config (a project `allow` overrode the overlay's `ask`, silently weakening it); (2) the merge is deep — project-specific pattern entries (e.g. `git commit: allow`) survive the overlay, so komet's AllowAlways pattern updates still compose with user config. Residual: a live behavioral check that an `ask` pattern actually prompts through the ACP session (config-level precedence is verified; the ACP permission-bridge covers the runtime side and is integration-tested against the harness fixture).
- **Sandbox `ask` (Paseo parity):** when an agent requests a tool permission at runtime (`session/request_permission`), komet surfaces it as a blocking `PermissionRequested` panel and only answers the agent after the user's decision; Deny also interrupts the run. Harnesses without an interactive permission surface (and decision races with a dead run) degrade to **Deny/cancelled — never a silent allow**.

### Automation tool permissions

Every automation run uses a fresh git worktree and `WorkspaceWrite`; the
automation editor no longer offers a Read-only / Read & edit toggle. Worktrees
keep the project's checked-out branch untouched, but they are **not** an OS
boundary and do not confine processes or tools to that directory. Agent CLIs
still run with the host user's privileges (see above).

Automations can be given an explicit allowlist of Composio tools. Komet exposes
only those selected Composio tools to that run, allows those exact calls without
a permission prompt, and denies every other Komet-injected MCP tool. Composio's
`multi_execute` meta-tool is also restricted so every nested slug must be on the
same allowlist. If a selected tool is unavailable, the Composio session cannot
be created, or the harness cannot accept dynamic MCP tools, the run fails
instead of continuing with broader or missing permissions. With no selected
tools, Komet does not inject MCP tools into the automation run.

The allowlist currently covers Composio only. Komet-configured external MCP
servers and Komet's internal MCP tools are not injected into automation runs;
per-tool mediation for custom MCP servers is not implemented. This is not a
general allowlist for native agent-CLI tools, filesystem access, or network
access. Do not treat it as a substitute for OS-level isolation or as a guarantee
that an unattended agent is confined to the worktree.

### Cross-provider delegated tasks

Komet Pilot's `delegate_task` is available only through the per-run internal MCP
surface and requires a fresh approval under the default policy. It accepts a
bounded task and an enabled, installed provider different from the parent
provider, then runs the child in a new linked git worktree based on the current
branch commit. The parent's dirty/untracked files are not copied or modified.
The child uses `WorkspaceWrite`, turns off auto-approval and does not inherit
internal or external MCP connectors. Its CLI still runs as the same OS user:
a git worktree is separation from the primary checkout, **not** a host security
boundary. The parent can retrieve only its own child sessions, with the result
capped to 6,000 characters. Child sessions and their `parentChatId` relationship
persist in Komet's session registry; cleanup and remote-provider routing are not
automatic in this initial slice.

### External MCP integrations

- Composio uses its current Platform REST API v3.1 session endpoints from the Rust engine; the official SDKs are Python and TypeScript, with no Rust SDK. Each user supplies a Composio Platform project API key. Komet validates it, stores it only in the device OS credential store, and scopes Composio sessions to the stable Komet device ID. The key is never serialized into sync documents, the MCP secret file, agent process arguments, logs, or RPC replies.
- Composio's connected-account credentials remain hosted by Composio and are scoped to that device ID; removing the local API key does not delete those remote accounts. OAuth authorization happens in the user's browser through a Composio Connect Link.
- Agent tool calls are exposed through Komet's per-run local MCP endpoint and Composio session execution API, not injected as a direct hosted Composio MCP connection. Komet disables Composio's connection manager, workbench, proxy execution, and Instant usage for these sessions. In automation runs, the selected per-automation allowlist is the authority; in interactive runs, known read-only action slugs can run without a prompt and mutating or unrecognized actions require Komet's permission panel. Automation `multi_execute` calls are accepted only when every nested slug is explicitly selected.
- On harnesses with dynamic MCP support, ordinary runs receive only Komet's `komet.add_connector` and `komet.install_skill` tools by default; both remain subject to Komet's per-tool permission prompt. This lets agents request a connector or install a skill without granting access to connected services. Broader Komet tools and configured external MCP servers are injected only when the user explicitly requests them with `/mcp <prompt>`; configured `always_load` servers remain subject to this per-prompt opt-in. For Copilot, Komet uses a temporary `COPILOT_HOME` that omits the user's native MCP file while preserving the other user config entries; for OpenCode and Devin, native OpenCode MCP entries are disabled in a per-process overlay unless their names match servers explicitly configured for that prompt in Komet. These changes do not modify CLI config files, so standalone CLI behavior is unchanged. Copilot workspace MCP files and Devin's Claude-compatible imported MCP config are not covered yet; other providers' native MCP configs remain outside this control.
- Other external MCP actions are not mediated by Komet's permission bridge, so per-action confirmation is not enforced for those servers. Review their tool calls and only connect accounts whose actions are appropriate for the selected agent.

## Remote environments (paired machines)

An environment is a workspace backed by another machine: `komet serve` runs a sync
server and an engine there, and a `komet://pair/…` link adds it to this desktop's
sidebar. The desktop is only a controller in that workspace, never a device of it
(`docs/environments.md`). The sandbox rules above apply unchanged on the remote host:
they constrain the agent CLI, not the machine.

### Environment pairing and client credentials

- A pairing link is `komet://pair/` followed by unpadded base64url JSON
  `{"v":2,"label","url","invitation"}`. It is not encrypted or signed. The
  invitation is a random, single-use credential that expires after 15 minutes;
  redemption atomically consumes it and returns a distinct random credential for
  that controller. Version-1 links are rejected.
- A paired controller can access the remote environment's session, terminal,
  workspace-file, repository, and agent surfaces as the user running
  `komet serve`. There is no per-room authorization boundary.
- `komet serve` stores separate server/admin credentials in
  `{data_dir}/serve.json` (0600 on Unix). The server stores only SHA-256 hashes
  of invitation and client credentials in `{data_dir}/client-access.sqlite`,
  along with client names and pairing/last-seen timestamps. The controller's
  client credential is stored with its environment record in
  `{data_dir}/environments.json` (0600 on Unix, written temp-file + rename).
  Windows currently relies on the data directory's inherited ACL; keep that
  directory private to the user account until the Windows ACL audit is complete.
- `komet access invite`, `list`, and `revoke` manage individual controllers.
  Revocation rejects future requests and closes active WebSocket connections for
  that controller without disconnecting other clients. Removing an environment
  from one controller does not revoke the server-side client; use `komet access
  revoke <id>` for that.
- For an existing server config using the old shared bearer, `komet access
  migrate` immediately rotates that bearer into separate server/admin secrets.
  Every controller must pair again. The old bearer and v1 pairing links are not
  accepted as a compatibility fallback. `KOMET_SYNC_TOKEN` is a separate,
  operator-configured path for standalone `komet-sync-server` deployments; this
  migration currently applies to `komet serve`.
- `komet serve` may print a fresh invitation to stdout on first setup, when the
  public URL or label changes, with `--print-link`, or with `--install-service`.
  A plain restart stays silent. Service managers and containers may capture
  stdout, so protect it until the invitation is redeemed or expires. The CLI
  never prints the reusable server/admin credentials.
- Environment listings and RPC replies redact client credentials. There is no
  longer a **Copy link** action that re-exports a reusable credential. If
  `environments.json` cannot be read, Komet boots with no environments and
  refuses writes rather than overwriting the stored credentials.

### Transport

- Plain HTTP is accepted without a prompt only for loopback (`localhost`, `127.0.0.1`,
  `::1`). A non-loopback `http://` link is refused by the pairing wizard until the
  plain-HTTP acknowledgement toggle is on (`needs_insecure_consent`); that consent
  gate lives in the UI, and the engine stores whatever URL the link carries.
- `komet serve --lan` fills in this machine's private address, binds the server on
  `0.0.0.0` (every interface, not just that address), and prints a plain-HTTP warning
  next to the invitation. Anything else is expected to sit behind a TLS reverse
  proxy; the controller opens every room and relay connection against that URL,
  presenting its client credential in the authorization header.
- `warn_if_insecure_sync_url` is informational: it logs one warning when the client
  resolves its sync URL at startup, and `KOMET_SYNC_ALLOW_INSECURE_HTTP=1` only
  changes the wording. It does not block a connection. The environment pairing path
  is gated by the UI consent above, not by that warning.
- TLS protects transit only. Certificate validation is the HTTP client's default;
  Komet does not pin the server certificate. Client credentials are sent in the
  HTTP `Authorization` header, not WebSocket query strings, so normal access logs
  do not record them unless a proxy is explicitly configured to log headers. The
  proxy and server operator still see traffic after TLS termination. An
  unredeemed invitation remains a secret until it is used or expires.

### The device relay

- Controllers drive an environment's engine over `/device/{deviceId}/ws`: the remote
  engine claims the host role, each controller connects as a client with a connection
  id, and the server routes frames between them. Device rooms live in memory only —
  nothing is persisted or replayed. (Document rooms — `/session`, `/chat2`,
  `/registry` — are the durable ones, by design.)
- The relay decodes only the frame header to route; payloads are opaque bytes. There
  is no end-to-end encryption: TLS ends at the reverse proxy in front of the sync
  server, which receives plaintext frames, so the hub process can read every RPC
  frame, and sees device ids, connection ids, frame sizes and timing.
- One host per room. A new `role=host` socket supersedes the previous one, which is
  closed; the real engine reconnects and supersedes back. Combined with the absent
  per-room ACL, any valid client credential can claim a room's host role and receive
  what controllers send to it.
- Disconnects fail fast instead of hanging: a client frame with no host gets
  `host_offline`, a host frame addressed to a departed client gets `client_gone`, and
  open peers get `host_closed` / `client_closed`. Keepalive `ping`/`pong` are answered
  by the server and never forwarded.

### Trust boundary on the remote machine

- `komet serve` runs an engine on that host as the user running it (for example a
  systemd `--user` or launchd service). Sessions, terminals, and the agent CLIs they
  spawn execute there with that user's privileges, on that user's files and network.
  There is no container, VM, or OS-level confinement from Komet — see
  [Sandbox is not a host boundary](#sandbox-is-not-a-host-boundary).
- A paired client receives the same RPC surface a local UI has, with no read-only
  mode. Anyone who redeems an invitation before its expiry can start work on that
  machine, not just watch it; run it under an account and data set you accept
  exposing to the invite recipient.
- The controller is not a device inside the environment: its runtime is opened with
  `register_device = false`, so it registers no device row and appears in no device
  list there. It does keep a local mirror under `{data_dir}/environments/{id}`.
- Environments are isolated by the network boundary: each has its own server,
  per-client credentials, registry and docs store, and adding the server this
  profile is already synced to is rejected, so two environments' rows cannot meet
  in one list.

### Unpairing and data

- **Remove** forgets the environment: its entry and token are deleted from
  `environments.json` and its sockets are torn down. The mirror under
  `{data_dir}/environments/{id}` is kept unless the purge checkbox is ticked; purge
  deletes that directory.
- The mirror can be the only copy of a remote chat — the server holds the live copy,
  and the remote machine may be gone. Export or copy it before purging.
- Removing on the controller does not stop the remote service, revoke its client
  credential, or delete its data. The controller can still reconnect until the
  server-side client is revoked; invitations already used or expired cannot be
  redeemed again. To retire a machine, follow the teardown in `docs/environments.md`
  (disable the service, remove its data directory), and remove the desktop side
  first if you want to keep the mirror.

## Agents reading Komet terminals (MCP read-only surface)

The Komet MCP server exposes two `terminal_*` tools (`crates/engine/src/mcp/catalog.rs`,
backed by `crates/engine/src/terminals.rs`): `terminal_list` and `terminal_read`
(`screen`, `tail`, `delta`, `last_command` angles). Both are `readonly: true`.

- **Agents can list and read every Komet terminal.** There is no per-terminal grant, no
  opt-in and no owner bound: the engine mirrors the text of every terminal it opens, and
  any run's agent may read it. Reads are capped (40,000 characters, tail ≤ 1,000 lines)
  and `last_command` refuses loudly when the shell emitted no OSC 133 markers. Treat
  anything printed in a Komet terminal (tokens, `env` output) as visible to agents.
- **Agents cannot write.** No MCP tool opens, closes, resizes, types into or runs a
  command in a terminal; input reaches a PTY only from the user's own UI (`WriteTerminal`
  RPC). Agents run commands in their CLI's own pty (see below), never in a Komet terminal.

As always in this file: this constrains the *agent's* reach into Komet-owned terminals,
it is not an OS isolation — the PTY runs the user's shell with the user's privileges (see
[Sandbox is not a host boundary](#sandbox-is-not-a-host-boundary)). Covered by
`crates/engine/tests/terminal_agent_reads.rs` and the catalog/server tests in
`crates/engine/src/mcp/`.

## Reading the agent's own shell (right-panel « Shell agent »)

Claude Code and Codex run their commands inside the CLI's **own** pty, never in a
Komet terminal. The right-panel « Shell agent » surface (`crates/ui/src/agent_shell.rs`)
shows what those harnesses report about their own tool calls: the command text from the
transcript's `Exec` chips, and the output the harness exposed on the ephemeral
`WatchActivity` progress channel (Codex streams `commandExecution/outputDelta` and settles
a final `aggregatedOutput` + exit-code snapshot; Claude settles only a background task's
status/summary and streams no partial stdout — see the matrix in `ARCHITECTURE.md` §6).

Security properties of that surface:

- **Read-only, by construction.** No `Input`, no key binding, no clickable path to a PTY
  or to any terminal write. It is a projection of the transcript, not a terminal, so it
  cannot become a write door wearing a terminal's face.
- **Nothing durable.** The output tails are render-local (`Transcript::shell_tails`): never
  journaled, never written to the doc, cleared on a chat switch, bounded to a window of
  recent commands. The durable record of a tool stays the doc's chip, whose
  success-output contract is unchanged.
- **No bearing on terminals.** A human reading their own agent's transcript grants
  nothing and bypasses nothing; Komet terminals stay read-only for agents regardless.
