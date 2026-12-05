# Automations — Design

## Intent

Add an Automations destination between New session and Extensions, inspired by IDE background-agent automations. Users can save reusable agent instructions and have Komet run them either on a schedule or in response to supported Komet/project events. One automation is independent of any single project and can target several projects hosted by different Komet environments, including already-paired remote machines/VMs.

The existing screenshot establishes the visual direction: compact Automations sidebar row with a small outlined-window mark, and a quiet empty state with a centered explanation and a Create Automation action. Extensions receives the plug mark shown in the supplied reference.

## Goals

- Add an Automations page and create/edit popup matching Komet's native GPUI patterns.
- Configure name, description/instructions, agent/model, trigger, trigger-specific time settings, and one or more target projects.
- Support one-time and recurring schedules, plus a first useful set of internal event triggers.
- Let the user choose an already-running Komet engine to own each automation: the local engine or a paired remote environment engine (which may run on a persistent VM). That existing engine schedules and fans executions to the selected projects it can route to; no per-automation engine is provisioned.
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

- Fields: Name (required), Description/instructions (required, multiline), Agent, Model, Projects, Trigger, and Time.
- Agent/model are chosen from the existing enabled harness/model catalogs. Validate that the chosen pair exists on every selected target environment; show unavailable targets and require the user to resolve them rather than silently substituting a model.
- Projects is a multi-select grouped by Komet environment, including local and already-paired remote environments. A project can be on any number of automations; deleting/renaming a project must not silently delete an automation.
- Trigger and Time occupy one horizontal row at ordinary dialog width. Trigger choices: Once, Recurring, and Event. The Time control adapts to the trigger: date/time for Once; cadence, time, and timezone for Recurring; event-specific filter and optional quiet/debounce window for Event. At narrow widths, controls stack without clipping.
- Event choices in the first release: a Komet session completes for a selected project, and project files change. File changes are debounced; one event batch produces at most one run per target project. Events caused by an automation's own run do not recursively trigger that same automation.
- A scheduled automation starts one run per selected project at its due time. Recurring uses the saved IANA timezone and skips missed occurrences while the controller engine was stopped; it does not replay a backlog on restart. Once is marked missed if the controller was stopped past its due time; the user may run it manually or reschedule.
- If the selected execution host is unavailable, schedules cannot fire until that engine returns. Missed one-time occurrences are marked Missed; recurring occurrences are skipped instead of replayed as a backlog. If a target environment is offline while the selected host is available, keep the due run as Waiting for environment and dispatch when routable; never fall back to a different project path or machine. Deleting or pausing the automation cancels queued, not-yet-started work.
- Once a target run has started, closing the UI does not stop it, and Komet must not normally stop its owning engine while it is active. It runs until completion or until the user explicitly interrupts it or Komet/the owning target engine fails/is explicitly stopped. After engine restart, unfinished runs are marked Interrupted and surfaced; never claim success or silently duplicate side effects.
- Event notifications must be durable/idempotent at the engine owning the target project, or visibly reported as missed after its restart. Do not claim guaranteed event delivery without persistence.

### Execution and history

- The user selects an existing Komet engine to own the automation: the current local engine by default, or an already-paired remote Komet environment. No engine or VM is created per automation. The selected engine owns definitions, schedule calculation, enabled/paused state, and run records in a private, versioned local store under its data directory. Definitions are not synced as workspace entities; the selected runtime remains authoritative.
- The scheduler runs in the selected existing Komet engine, not the UI process. While any automation run is active, Komet keeps the owning engine process alive; UI closure or normal idle shutdown must not stop it. The target engine also stays alive until its active run completes. Runs end on objective completion, explicit user interruption, or engine/process/host failure; a failure is recorded as Interrupted/Failed rather than treated as success.
- An enabled recurring automation requires its owning engine to remain available between runs so it can observe due times/events. Closing the app window does not stop a persistent engine. A local automation runs while the local engine is available; an automation owned by a remote persistent environment/VM can continue while the user's computer/UI is offline. Komet cannot prevent host sleep, OS shutdown, network loss, or an explicit engine stop; these are surfaced and schedules follow the missed-occurrence rules.
- Target projects are independent from the selected execution host and may span multiple projects/environments. The selected host dispatches one explicit run request per target through Komet's environment routing, containing automation id, run id, target project/space identity, prompt, harness/model, and source trigger; no credentials are embedded in definitions or logs.
- Each target run uses the engine/environment hosting that project, its project cwd, enabled harness, and existing model-validation/permission behavior. Komet never changes an external agent's MCP configuration as part of automation setup.
- Current Komet environments are isolated workspaces with no shared registry. Only offer cross-environment targets that the selected execution host can actually route to; otherwise show the target as unavailable. Do not imply universal reachability.
- A target run creates a normal Komet session/transcript so existing activity, output, and history views remain reusable. Automation details link to each resulting session.
- Offline target at dispatch: retain the due run as Waiting for environment and dispatch when that paired environment reconnects; never fall back to another machine or project path. Manual pause/delete cancels not-yet-dispatched items.
- Concurrent triggers for the same automation/target coalesce while a run is active; no overlapping runs for the same target. Other targets can run independently.
- Runs are unattended and pick an access mode per automation (decision 2026-12-05, supersedes "never auto-approve"):
  - **Read-only** (default): `ReadOnly` sandbox with the provider read-only tables, `auto_approve` on. Restricted harnesses (Claude) still route prompts to the permission bridge rather than bypassing the sandbox.
  - **Can edit**: a fresh `komet/<name>` worktree off the project's current branch, `WorkspaceWrite`, `auto_approve` on. The user's checkout is never written.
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

- Validate nonblank bounded name/instructions, at least one target, supported trigger configuration, valid timezone, and model/harness availability on each target.
- Show distinct states: Scheduled, Running, Waiting for environment, Needs attention, Succeeded, Failed, Paused, and Missed.
- A deleted/missing project target is retained as an explicit unavailable target in the editor/history until the user removes it; never retarget by matching folder name.
- No secret values or environment pairing tokens are copied into automation records, run prompts, or diagnostics.

## Approaches considered

1. **User-selected existing Komet engine owns the automation (recommended).** The automation is created in the UI but its scheduler/runtime is explicitly local or on an already-paired remote Komet environment. That engine remains responsible while it is running, and fans out to project targets it can route to. No dedicated engine per automation and no newly provisioned VM. This matches the user's correction and local-or-remote execution requirement.
2. **One automation database/scheduler per target environment.** Scatters a single multi-project automation's schedule and state, making cross-environment pause/edit/history difficult. Rejected.
3. **Cloud orchestrator plus newly provisioned VM per run.** Most like some cloud IDE automation products, but adds external service/account/provisioning requirements and is not the selected orchestration model. Rejected for this scope.

## Decisions left to implementation

- Use existing project/environment selection conventions and stable ids; do not add an alternative target model.
- The form must select the existing Komet engine that owns the automation separately from its multi-project targets. Default to the current local engine and explain that it must remain available while an automation is enabled or running; allow a paired remote environment/VM as owner for unattended operation. The active run holds the engine alive until completion unless explicitly interrupted or a failure occurs.
- Existing Komet environments are isolated; prove that the selected owner engine can route to every selected project before presenting it as a valid target. If not, explain the limitation rather than silently splitting ownership.
- Prefer a private SQLite store if an existing engine-owned database/migration facility is appropriate; otherwise use an atomic versioned JSON store with the same no-secret and durability rules. The implementation plan must settle this after inspecting engine persistence conventions.
- Use explicit trigger-specific form state and validation rather than accepting malformed JSON payloads.
- Use the supplied visual references for the sidebar marks and empty state, while matching Komet theme tokens and typography.
