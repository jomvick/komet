# Automations — Design

## Intent

Add an Automations destination between New session and Extensions, inspired by IDE background-agent automations. Users can save reusable agent instructions and have Komet run them either on a schedule or in response to supported Komet/project events. One automation is independent of any single project and can target several projects reachable by its selected owner engine. In the first implementation, the UI and engine support the local owner and local routable projects; paired remote owners and cross-environment fan-out remain unavailable until the existing environment registry can prove that route.

The existing screenshot establishes the visual direction: compact Automations sidebar row with a small outlined-window mark, and a quiet empty state with a centered explanation and a Create Automation action. Extensions receives the plug mark shown in the supplied reference.

## Goals

- Add an Automations page and create/edit popup matching Komet's native GPUI patterns.
- Configure name, description/instructions, agent/model, trigger, trigger-specific time settings, and one or more target projects.
- Support one-time and recurring schedules, plus a first useful set of internal event triggers.
- Let an already-running Komet engine own each automation. The current UI exposes the local engine only; remote owner selection is deferred until the UI and routing APIs can prove reachability. No per-automation engine is provisioned.
- Keep per-target run status/history visible and provide pause, resume, edit, run-now, and delete actions.
- Use existing harness and model catalogs and existing Komet RPC/session execution paths.
- Preserve the existing Extensions route and replace only its sidebar mark.

## Non-goals

- Provisioning, booting, or tearing down new VMs. An existing Komet environment may itself run on a VM and can be selected as the automation's execution host.
- GitHub, Slack, webhook, or other external-event integrations in the first release.
- One agent process spanning projects on different machines. A fan-out creates an independent run per target project.
- Replacing agent-native sandbox controls with a claim of OS isolation. Komet's current permission modes are not a host boundary.

## User-facing behavior

### Sidebar and page

- Insert `Automations` after `New session` and before `Extensions`, using the supplied window/list glyph in both the row and page heading.
- Replace the Extensions checklist glyph with the supplied plug glyph.
- Automations has an empty state with the reference copy/layout direction, a visible Create Automation button, and a list when definitions exist.
- Each automation row shows name, enabled/paused state, trigger summary, target count, last result, and next scheduled run when applicable. Row actions: Run now, Pause/Resume, Edit, Delete. Selecting a row opens its run history/details.

### Create/edit popup

- Fields: Name (required), Agent, Model, one Project, Trigger, and Time; instructions use a large multiline composer-style field.
- Agent and model are chosen from the local engine's enabled harness/model catalogs; omitting a model deliberately uses that harness's default. The project picker lists local projects only; the engine validates that the chosen target is still reachable before saving and dispatching. A stale explicit model is surfaced as unavailable rather than silently substituted.
- Each automation targets exactly one routable local project in the current UI. The existing wire/storage representation remains a targets array containing exactly one target; cross-environment targets remain deferred. A project can be used by any number of automations; deleting/renaming a project must not silently retarget an automation.
- The creation popup places compact Project and Agent selectors together above the large instructions composer, following the supplied composer screenshot. The required name and trigger/time controls remain in the popup below/above this core row as space allows. Trigger and Time occupy one horizontal row at ordinary dialog width; at narrow widths, controls stack without clipping. Trigger choices: Once, Recurring, and Event. The Time control adapts to the trigger: date/time for Once; cadence, time, and timezone for Recurring; event-specific filter and optional quiet/debounce window for Event.
- Event choices in the first release: a Komet session completes for a selected project, and project files change. File changes are debounced; one event batch produces at most one run per target project. Events caused by an automation's own run do not recursively trigger that same automation.
- A scheduled automation starts one run per selected project at its due time. Recurring uses the saved IANA timezone and skips missed occurrences while the controller engine was stopped; it does not replay a backlog on restart. Once is marked missed if the controller was stopped past its due time; the user may run it manually or reschedule.
- If the selected execution host is unavailable, schedules cannot fire until that engine returns. Missed one-time occurrences are marked Missed; recurring occurrences are skipped instead of replayed as a backlog. A target that is no longer routable is recorded as unavailable/failed; never fall back to a different project path or machine. Deleting or pausing the automation cancels queued, not-yet-started work. Waiting for an offline remote target is not currently exposed because remote routing is not implemented.
- Once a target run has started, closing the UI does not stop it, and Komet must not normally stop its owning engine while it is active. It runs until completion or until the user explicitly interrupts it or Komet/the owning target engine fails/is explicitly stopped. After engine restart, unfinished runs are marked Interrupted and surfaced; never claim success or silently duplicate side effects.
- Event notifications must be durable/idempotent at the engine owning the target project, or visibly reported as missed after its restart. Do not claim guaranteed event delivery without persistence.

### Execution and history

- The automation is owned by the existing local Komet engine. The current UI does not yet allow selecting a paired remote owner. No engine or VM is created per automation. The owner engine stores definitions, schedule calculation, enabled/paused state, and run records in a private, versioned local store under its data directory. Definitions are not synced as workspace entities; the selected runtime remains authoritative.
- The scheduler runs in the selected existing Komet engine, not the UI process. While any automation run is active, Komet keeps the owning engine process alive; UI closure or normal idle shutdown must not stop it. The target engine also stays alive until its active run completes. Runs end on objective completion, explicit user interruption, or engine/process/host failure; a failure is recorded as Interrupted/Failed rather than treated as success.
- An enabled recurring automation requires its owning engine to remain available between runs so it can observe due times/events. Closing the app window does not stop a persistent engine. In this implementation, a local automation runs while the local engine is available. Remote persistent owner operation while the user's computer/UI is offline is deferred. Komet cannot prevent host sleep, OS shutdown, network loss, or an explicit engine stop; these are surfaced and schedules follow the missed-occurrence rules.
- Target projects are independent from the selected execution host and may span multiple projects reachable by that host. Current implementation validates local routability and dispatches one explicit run request per target with automation/run ids, target space identity, prompt, harness/model, and source trigger; no credentials are embedded in definitions or logs. Cross-environment routing is deferred.
- Each target run uses the engine/environment hosting that project, its project cwd, enabled harness, and existing model-validation/permission behavior. Komet never changes an external agent's MCP configuration as part of automation setup.
- Current Komet environments are isolated workspaces with no shared registry. Only offer cross-environment targets that the selected execution host can actually route to; otherwise show the target as unavailable. Do not imply universal reachability.
- A target run creates a normal Komet session/transcript so existing activity, output, and history views remain reusable. Automation details link to each resulting session.
- An unreachable or removed target at dispatch is retained as an explicit target outcome; never fall back to another machine or project path. Manual pause/delete cancels not-yet-dispatched items. Durable waiting/retry for an offline paired environment is deferred with cross-environment routing.
- Concurrent triggers for the same automation/target coalesce while a run is active; no overlapping runs for the same target. Other targets can run independently.
- Runs are unattended. Every automation uses a fresh `komet/<name>` worktree and `WorkspaceWrite`; the former Read-only / Can edit selector is removed. A worktree protects the checked-out project branch from direct writes, but it is not an OS isolation boundary.
- Each automation may allowlist Composio tools individually. Only those selected tools are injected and pre-authorized; all other Komet-injected MCP tools are denied. A run fails closed if a selected tool is unavailable, the Composio session cannot be created, or the harness lacks dynamic MCP support. Komet internal tools and configured external MCP servers are not injected for automation runs. Custom MCP per-tool filtering and allowlisting native agent tools are not implemented.
- Any prompt or question that still reaches the user shows the run as Needs attention; unanswered permission prompts auto-deny after 10 minutes so a run can't hang forever.
- A run that fails on one target does not prevent other target runs and is reported per target.
- Run outcome comes from the session: `Done` Completed → Succeeded, Errored → Failed (with the error as detail), Interrupted → Interrupted; a rejected/expired run command → Failed. The run status is derived from its targets in the same store write.

## Architecture direction

- Add an `Automations` shell route, page entity and popup using existing GPUI navigation, history, and popup patterns.
- Add an engine-owned automation store and scheduler, with typed RPC methods for list/create/update/pause/delete/run-now/watch as appropriate. Store is device/controller-local and separate from session/workspace CRDT entities.
- Represent targets by stable `(environment_id, space_id)` identity, never a path alone. Resolve the live path and device on the owning environment at dispatch time; fail visibly if a target was removed or moved.
- Reuse the existing typed harness/model catalogs, validation, session creation, run journal, and environment forwarding. Add the smallest internal event bridge needed for session completion and project file changes; no external integrations in this scope.
- All retries/idempotency must key on `(automation_id, occurrence_or_event_id, target_space_id)` so reconnects cannot duplicate work.

## Safety and failure states

- Validate nonblank bounded name/instructions, at least one target, supported trigger configuration, valid timezone, and local model/harness availability. Since v1 targets are local only, cross-environment catalog validation is deferred alongside remote routing.
- Show distinct states: Scheduled, Running, Waiting for environment, Needs attention, Succeeded, Failed, Paused, and Missed.
- A deleted/missing project target is retained as an explicit unavailable target in the editor/history until the user removes it; never retarget by matching folder name.
- No secret values or environment pairing tokens are copied into automation records, run prompts, or diagnostics.

## Approaches considered

1. **An existing local Komet engine owns the automation (v1).** The local engine owns the schedule/runtime and fans out to selected local projects it can route to. No dedicated engine per automation and no newly provisioned VM. Remote owner selection and cross-environment fan-out are deferred until the routing registry supports proving reachability.
2. **One automation database/scheduler per target environment.** Scatters a single multi-project automation's schedule and state, making cross-environment pause/edit/history difficult. Rejected.
3. **Cloud orchestrator plus newly provisioned VM per run.** Most like some cloud IDE automation products, but adds external service/account/provisioning requirements and is not the selected orchestration model. Rejected for this scope.

## Implementation status and remaining limitations

- Definitions use stable project/environment identities and the versioned local JSON store; credentials are never persisted with automation records.
- The local engine owns schedules and runs. Remote owner selection and cross-environment routing remain deferred; do not imply either is supported until the registry, RPC routing and UI can prove reachability end-to-end. The active run holds its owner engine alive until completion unless interrupted or a failure occurs.
- Existing Komet environments are isolated. The implementation fails closed when the owner cannot route to a target; it never silently splits ownership or falls back to a matching path.
- Trigger-specific form state is validated before RPC persistence, and the supplied references guide the sidebar marks and empty state using Komet theme tokens.
