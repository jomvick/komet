//! Automation RPC persistence and owner-engine boundaries.

use std::sync::Arc;

use async_trait::async_trait;
use futures::{StreamExt, stream::BoxStream};
use komet_engine::{EngineCore, HarnessRegistry};
use komet_harness::{Harness, HarnessError, RunControls};
use komet_proto::{
    AgentEvent, DoneStatus, HarnessId, Model, ReasoningLevel, RunRequest, SandboxLevel,
    SteeringMode,
    automation::{
        Automation, AutomationEventKind, AutomationMode, AutomationRun, AutomationRunStatus,
        AutomationTarget, AutomationTargetRunStatus, AutomationTrigger,
    },
};
use komet_rpc::{memory_client, methods};

struct InterruptOnlyHarness;

#[async_trait]
impl Harness for InterruptOnlyHarness {
    fn id(&self) -> HarnessId {
        HarnessId::Mock
    }
    fn display_name(&self) -> &str {
        "Interrupt-only test harness"
    }
    fn supports_steering(&self) -> bool {
        false
    }
    fn steering_mode(&self) -> SteeringMode {
        SteeringMode::TurnBoundary
    }
    fn reasoning_levels(&self) -> &[ReasoningLevel] {
        &[]
    }
    async fn models(&self) -> Result<Vec<Model>, HarnessError> {
        Ok(Vec::new())
    }
    async fn run(
        &self,
        _request: RunRequest,
        controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        let interrupt = controls.interrupt;
        Ok(futures::stream::once(async move {
            interrupt.cancelled().await;
            Ok(AgentEvent::Done {
                status: DoneStatus::Interrupted,
                result: None,
                error: None,
                session_id: None,
                reason: None,
            })
        })
        .boxed())
    }
}

fn assemble(dir: &std::path::Path) -> EngineCore {
    std::fs::create_dir_all(dir).expect("create data dir");
    EngineCore::assemble(dir, Arc::new(HarnessRegistry::new()), HarnessId::Mock, None)
        .expect("engine assembles")
}

#[tokio::test]
async fn save_automation_requires_every_target_to_be_routable_by_owner_engine() {
    let dirs = tempfile::tempdir().expect("tempdir");
    let core = assemble(&dirs.path().join("engine"));
    let project_dir = dirs.path().join("project");
    std::fs::create_dir_all(&project_dir).expect("project dir");
    core.workspace
        .create_space(
            "space-1",
            &core.device_id,
            project_dir.to_str().unwrap(),
            Some("Project One".into()),
            false,
        )
        .expect("register project");
    core.workspace
        .create_space(
            "space-remote",
            "different-device",
            project_dir.to_str().unwrap(),
            Some("Remote Project".into()),
            false,
        )
        .expect("register remote project");
    let rpc = memory_client(core.rpc_service());
    let definition = |space_id: &str, environment_id: &str| Automation {
        id: "routing-validation".into(),
        version: 1,
        name: "Review".into(),
        instructions: "Review the project.".into(),
        owner_environment_id: "local".into(),
        harness: HarnessId::Mock,
        model: None,
        allowed_composio_tools: vec![],
        targets: vec![AutomationTarget {
            environment_id: environment_id.into(),
            space_id: space_id.into(),
        }],
        trigger: AutomationTrigger::Manual,
        enabled: true,
        mode: AutomationMode::ReadOnly,
        schedule_start_at: None,
    };

    for (automation, reason) in [
        (definition("space-missing", "local"), "space-missing"),
        (
            definition("space-1", "unreachable-environment"),
            "environment",
        ),
        (definition("space-remote", "local"), "different-device"),
    ] {
        let result: Result<Automation, _> = rpc
            .call_as(
                methods::SAVE_AUTOMATION,
                serde_json::json!({ "automation": automation }),
            )
            .await;
        let error = result.expect_err("unroutable target must be rejected at save");
        assert!(error.to_string().contains(reason), "{error}");
    }

    let saved: Automation = rpc
        .call_as(
            methods::SAVE_AUTOMATION,
            serde_json::json!({ "automation": definition("space-1", "local") }),
        )
        .await
        .expect("reachable local target is accepted");
    assert_eq!(saved.targets[0].space_id, "space-1");
    assert_eq!(core.automations.automations().len(), 1);
}

#[tokio::test]
async fn removed_target_fails_independently_without_path_fallback() {
    let dirs = tempfile::tempdir().expect("tempdir");
    let core = assemble(&dirs.path().join("engine"));
    for space_id in ["space-1", "space-2"] {
        let project_dir = dirs.path().join(space_id);
        init_test_repo(&project_dir);
        core.workspace
            .create_space(
                space_id,
                &core.device_id,
                project_dir.to_str().unwrap(),
                Some(space_id.into()),
                false,
            )
            .expect("register project");
    }
    let rpc = memory_client(core.rpc_service());
    let automation = Automation {
        id: "two-targets".into(),
        version: 1,
        name: "Two targets".into(),
        instructions: "Review both projects.".into(),
        owner_environment_id: "local".into(),
        harness: HarnessId::Mock,
        model: None,
        allowed_composio_tools: vec![],
        targets: ["space-1", "space-2"]
            .into_iter()
            .map(|space_id| AutomationTarget {
                environment_id: "local".into(),
                space_id: space_id.into(),
            })
            .collect(),
        trigger: AutomationTrigger::Manual,
        enabled: true,
        mode: AutomationMode::ReadOnly,
        schedule_start_at: None,
    };
    let saved: Automation = rpc
        .call_as(
            methods::SAVE_AUTOMATION,
            serde_json::json!({ "automation": automation }),
        )
        .await
        .expect("both targets are initially routable");
    let source_id = "manual:target-deleted";
    let run = match core
        .automations
        .request_run(&saved.id, source_id)
        .expect("record run")
    {
        komet_engine::RunRequestOutcome::Recorded(run) => run,
        _ => panic!("run should be new"),
    };
    let removed = core
        .workspace
        .delete_space("space-2")
        .expect("remove the second target");
    drop(removed);

    let result: Result<AutomationRun, _> = rpc
        .call_as(
            methods::DISPATCH_AUTOMATION_TARGET,
            serde_json::json!({
                "automationId": saved.id,
                "sourceId": source_id,
                "target": { "environmentId": "local", "spaceId": "space-2" }
            }),
        )
        .await;
    assert!(
        result.is_err(),
        "deleted target must not route by stale path"
    );
    let updated = core.automations.run(&run.id).expect("updated run");
    assert_eq!(updated.targets.len(), 2);
    assert_eq!(
        updated.targets[0].status,
        AutomationTargetRunStatus::Scheduled
    );
    assert_eq!(updated.targets[1].status, AutomationTargetRunStatus::Failed);
    assert!(updated.targets[1].chat_id.is_none());

    drop(rpc);
    core.shutdown().await;
}

#[tokio::test]
async fn run_now_keeps_routable_sibling_when_another_target_is_removed() {
    let dirs = tempfile::tempdir().expect("tempdir");
    let registry = Arc::new(HarnessRegistry::new());
    registry.register(Arc::new(komet_harness::mock::MockHarness {
        script: vec![AgentEvent::Done {
            status: DoneStatus::Completed,
            result: None,
            error: None,
            session_id: None,
            reason: None,
        }],
    }));
    let core = EngineCore::assemble(&dirs.path().join("engine"), registry, HarnessId::Mock, None)
        .expect("engine assembles");
    for space_id in ["space-1", "space-2"] {
        let project_dir = dirs.path().join(space_id);
        init_test_repo(&project_dir);
        core.workspace
            .create_space(
                space_id,
                &core.device_id,
                project_dir.to_str().unwrap(),
                Some(space_id.into()),
                false,
            )
            .expect("register project");
    }
    let rpc = memory_client(core.rpc_service());
    let automation = Automation {
        id: "partial-routing".into(),
        version: 1,
        name: "Review projects".into(),
        instructions: "Review each project.".into(),
        owner_environment_id: "local".into(),
        harness: HarnessId::Mock,
        model: None,
        allowed_composio_tools: vec![],
        targets: ["space-1", "space-2"]
            .into_iter()
            .map(|space_id| AutomationTarget {
                environment_id: "local".into(),
                space_id: space_id.into(),
            })
            .collect(),
        trigger: AutomationTrigger::Manual,
        enabled: true,
        mode: AutomationMode::ReadOnly,
        schedule_start_at: None,
    };
    let _: Automation = rpc
        .call_as(
            methods::SAVE_AUTOMATION,
            serde_json::json!({ "automation": automation }),
        )
        .await
        .expect("save both reachable targets");
    drop(
        core.workspace
            .delete_space("space-2")
            .expect("remove second target"),
    );

    let run: AutomationRun = rpc
        .call_as(
            methods::RUN_AUTOMATION_NOW,
            serde_json::json!({ "id": "partial-routing", "sourceId": "manual:partial" }),
        )
        .await
        .expect("one target failure must not fail the run-now request");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let updated = core.automations.run(&run.id).expect("run still exists");
            if updated
                .targets
                .iter()
                .any(|target| target.status == AutomationTargetRunStatus::Succeeded)
            {
                break updated;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("routable target finishes");
    let final_run = core.automations.run(&run.id).expect("final run");
    assert_eq!(final_run.targets.len(), 2);
    let good = final_run
        .targets
        .iter()
        .find(|target| target.target.space_id == "space-1")
        .unwrap();
    let removed = final_run
        .targets
        .iter()
        .find(|target| target.target.space_id == "space-2")
        .unwrap();
    assert_eq!(good.status, AutomationTargetRunStatus::Succeeded);
    assert!(
        good.chat_id.is_some(),
        "successful target links its session"
    );
    assert_eq!(removed.status, AutomationTargetRunStatus::Failed);
    assert!(
        removed.chat_id.is_none(),
        "stale path must not create a session"
    );

    drop(rpc);
    core.shutdown().await;
}

#[tokio::test]
async fn interrupting_linked_automation_session_releases_the_graceful_drain_guard() {
    let dirs = tempfile::tempdir().expect("tempdir");
    let engine_dir = dirs.path().join("engine");
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(InterruptOnlyHarness));
    let core = EngineCore::assemble(&engine_dir, Arc::new(registry), HarnessId::Mock, None)
        .expect("engine assembles");
    let project_dir = dirs.path().join("project");
    init_test_repo(&project_dir);
    core.workspace
        .create_space(
            "space-interrupt",
            &core.device_id,
            project_dir.to_str().unwrap(),
            Some("Interrupt project".into()),
            false,
        )
        .expect("register project");
    let automation = Automation {
        id: "interrupt-drain".into(),
        version: 1,
        name: "Interrupt drain test".into(),
        instructions: "Wait until interrupted.".into(),
        owner_environment_id: "local".into(),
        harness: HarnessId::Mock,
        model: None,
        allowed_composio_tools: vec![],
        targets: vec![AutomationTarget {
            environment_id: "local".into(),
            space_id: "space-interrupt".into(),
        }],
        trigger: AutomationTrigger::Manual,
        enabled: true,
        mode: AutomationMode::ReadOnly,
        schedule_start_at: None,
    };
    core.automations
        .upsert(automation)
        .expect("save definition");
    let rpc = memory_client(core.rpc_service());
    let run: AutomationRun = rpc
        .call_as(
            methods::RUN_AUTOMATION_NOW,
            serde_json::json!({ "id": "interrupt-drain", "sourceId": "manual:interrupt-drain" }),
        )
        .await
        .expect("start run");
    let chat_id = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some(target) = core
                .automations
                .run(&run.id)
                .and_then(|run| run.targets.into_iter().next())
                && target.status == AutomationTargetRunStatus::Running
                && let Some(chat_id) = target.chat_id
            {
                break chat_id;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("automation session starts");
    let mut drain = {
        let automations = core.automations.clone();
        tokio::spawn(async move { automations.wait_for_idle().await })
    };
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(25), &mut drain)
            .await
            .is_err(),
        "graceful drain waits while a target is active"
    );
    assert!(
        core.sessions
            .interrupt(&chat_id)
            .await
            .expect("interrupt session")
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), &mut drain)
        .await
        .expect("interrupted target releases the graceful drain guard")
        .expect("drain task joins");
    let interrupted = core
        .automations
        .run(&run.id)
        .expect("run outcome persisted");
    assert_eq!(interrupted.status, AutomationRunStatus::Interrupted);
    assert_eq!(
        interrupted.targets[0].status,
        AutomationTargetRunStatus::Interrupted
    );
    drop(rpc);
    core.shutdown().await;
}

#[tokio::test]
async fn two_target_run_survives_reload_without_duplicating_sessions_and_can_pause() {
    let dirs = tempfile::tempdir().expect("tempdir");
    let engine_dir = dirs.path().join("engine");
    let registry = Arc::new(HarnessRegistry::new());
    registry.register(Arc::new(komet_harness::mock::MockHarness {
        script: vec![AgentEvent::Done {
            status: DoneStatus::Completed,
            result: None,
            error: None,
            session_id: None,
            reason: None,
        }],
    }));
    let core = EngineCore::assemble(&engine_dir, registry, HarnessId::Mock, None)
        .expect("engine assembles");
    for space_id in ["space-1", "space-2"] {
        let project_dir = dirs.path().join(space_id);
        init_test_repo(&project_dir);
        core.workspace
            .create_space(
                space_id,
                &core.device_id,
                project_dir.to_str().unwrap(),
                Some(space_id.into()),
                false,
            )
            .expect("register project");
    }
    let rpc = memory_client(core.rpc_service());
    let automation = Automation {
        id: "two-target-reload".into(),
        version: 1,
        name: "Two-project review".into(),
        instructions: "Summarize each project.".into(),
        owner_environment_id: "local".into(),
        harness: HarnessId::Mock,
        model: None,
        allowed_composio_tools: vec![],
        targets: ["space-1", "space-2"]
            .into_iter()
            .map(|space_id| AutomationTarget {
                environment_id: "local".into(),
                space_id: space_id.into(),
            })
            .collect(),
        trigger: AutomationTrigger::Recurring {
            cadence: komet_proto::automation::RecurrenceCadence::EveryHours(6),
            timezone: "UTC".into(),
        },
        enabled: true,
        mode: AutomationMode::ReadOnly,
        schedule_start_at: None,
    };
    let _: Automation = rpc
        .call_as(
            methods::SAVE_AUTOMATION,
            serde_json::json!({ "automation": automation }),
        )
        .await
        .expect("save recurring definition");
    let source_id = "schedule:2030-01-01T06:00:00+00:00";
    let first: AutomationRun = rpc
        .call_as(
            methods::RUN_AUTOMATION_NOW,
            serde_json::json!({ "id": "two-target-reload", "sourceId": source_id }),
        )
        .await
        .expect("fire scheduled occurrence");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if core
                .automations
                .run(&first.id)
                .is_some_and(|run| run.status == AutomationRunStatus::Succeeded)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("both independent project sessions finish");
    let finished = core.automations.run(&first.id).expect("completed run");
    assert_eq!(finished.targets.len(), 2);
    assert!(finished.targets.iter().all(|target| {
        target.status == AutomationTargetRunStatus::Succeeded && target.chat_id.is_some()
    }));
    let chat_ids = finished
        .targets
        .iter()
        .filter_map(|target| target.chat_id.as_deref())
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(chat_ids.len(), 2, "each project gets its own Komet session");
    drop(rpc);
    core.shutdown().await;
    drop(core);

    let reloaded = assemble(&engine_dir);
    let rpc = memory_client(reloaded.rpc_service());
    let persisted = reloaded.automations.run(&first.id).expect("persisted run");
    assert_eq!(persisted.status, AutomationRunStatus::Succeeded);
    assert_eq!(persisted.targets.len(), 2);
    let duplicate: AutomationRun = rpc
        .call_as(
            methods::RUN_AUTOMATION_NOW,
            serde_json::json!({ "id": "two-target-reload", "sourceId": source_id }),
        )
        .await
        .expect("duplicate occurrence returns its existing record");
    assert_eq!(duplicate.id, first.id);
    assert_eq!(
        reloaded.automations.runs(Some(&automation.id), None).len(),
        1
    );
    let paused: Automation = rpc
        .call_as(
            methods::SET_AUTOMATION_ENABLED,
            serde_json::json!({ "id": automation.id, "enabled": false }),
        )
        .await
        .expect("pause automation");
    assert!(!paused.enabled);
    let paused_run: Result<AutomationRun, _> = rpc
        .call_as(
            methods::RUN_AUTOMATION_NOW,
            serde_json::json!({ "id": "two-target-reload", "sourceId": "manual:paused" }),
        )
        .await;
    assert!(paused_run.is_err());
    drop(rpc);
    reloaded.shutdown().await;
}

#[tokio::test]
async fn automations_are_durable_and_run_requests_are_idempotent() {
    let dirs = tempfile::tempdir().expect("tempdir");
    let core = assemble(&dirs.path().join("engine"));
    let project_dir = dirs.path().join("project");
    init_test_repo(&project_dir);
    core.workspace
        .create_space(
            "space-1",
            &core.device_id,
            project_dir.to_str().unwrap(),
            Some("Project One".into()),
            false,
        )
        .expect("register project");
    let rpc = memory_client(core.rpc_service());
    let automation = Automation {
        id: "automation-1".into(),
        version: 1,
        name: "Daily review".into(),
        instructions: "Review the project tasks.".into(),
        owner_environment_id: "local".into(),
        harness: HarnessId::ClaudeCode,
        model: None,
        allowed_composio_tools: vec![],
        targets: vec![AutomationTarget {
            environment_id: "local".into(),
            space_id: "space-1".into(),
        }],
        trigger: AutomationTrigger::Once {
            at: chrono::Utc::now() + chrono::Duration::hours(1),
        },
        enabled: true,
        mode: Default::default(),
        schedule_start_at: None,
    };
    let saved: Automation = rpc
        .call_as(
            methods::SAVE_AUTOMATION,
            serde_json::json!({ "automation": automation }),
        )
        .await
        .expect("save automation");
    assert_eq!(saved.id, "automation-1");

    let first: serde_json::Value = rpc
        .call(
            methods::RUN_AUTOMATION_NOW,
            serde_json::json!({
                "id": "automation-1", "sourceId": "manual:fixed"
            }),
        )
        .await
        .expect("record manual run");
    let second: serde_json::Value = rpc
        .call(
            methods::RUN_AUTOMATION_NOW,
            serde_json::json!({
                "id": "automation-1", "sourceId": "manual:fixed"
            }),
        )
        .await
        .expect("deduplicate manual run");
    assert_eq!(first["id"], second["id"]);
    let run_id = first["id"].as_str().expect("run id");
    let first_run: serde_json::Value = rpc
        .call(
            methods::LIST_AUTOMATION_RUNS,
            serde_json::json!({ "limit": 1 }),
        )
        .await
        .expect("read dispatched run");
    assert_eq!(first_run[0]["id"], run_id);
    let chat_id = first_run[0]["targets"][0]["chatId"]
        .as_str()
        .expect("session chat link");
    let chat = core
        .workspace
        .chat(chat_id)
        .expect("read chat")
        .expect("automation chat");
    assert!(chat.space_id.is_none());
    let run_cwd = chat.cwd.as_deref().expect("automation worktree path");
    assert_ne!(run_cwd, project_dir.to_str().unwrap());
    assert!(std::path::Path::new(run_cwd).join(".git").exists());
    let doc = core.doc_host.open(chat_id).expect("open run doc");
    assert!(
        doc.doc()
            .read_commands()
            .expect("queued commands")
            .iter()
            .any(
                |cmd| matches!(&cmd.payload, komet_doc::SessionCommandPayload::Run { request, .. }
                    if request.prompt == "Review the project tasks."
                        && request.harness == Some(HarnessId::ClaudeCode)
                        && request.sandbox == komet_proto::SandboxLevel::WorkspaceWrite
                        && request.sandbox_options.is_none()
                )
            )
    );

    let listed: Vec<Automation> = rpc
        .call_as(methods::LIST_AUTOMATIONS, serde_json::Value::Null)
        .await
        .expect("list automations");
    assert_eq!(listed.len(), 1);
    let runs: serde_json::Value = rpc
        .call(
            methods::LIST_AUTOMATION_RUNS,
            serde_json::json!({ "limit": 10 }),
        )
        .await
        .expect("list runs");
    assert_eq!(runs.as_array().map(Vec::len), Some(1));

    drop(rpc);
    drop(core);
    let reloaded = assemble(&dirs.path().join("engine"));
    assert_eq!(reloaded.automations.automations(), vec![saved]);
    assert_eq!(reloaded.automations.runs(None, None).len(), 1);
}

#[tokio::test]
async fn completed_session_is_persisted_as_one_debounced_automation_event() {
    let dirs = tempfile::tempdir().expect("tempdir");
    let project_dir = dirs.path().join("project");
    std::fs::create_dir_all(&project_dir).expect("project dir");
    let registry = Arc::new(HarnessRegistry::new());
    registry.register(Arc::new(komet_harness::mock::MockHarness {
        script: vec![AgentEvent::Done {
            status: DoneStatus::Completed,
            result: None,
            error: None,
            session_id: None,
            reason: None,
        }],
    }));
    let core = EngineCore::assemble(&dirs.path().join("engine"), registry, HarnessId::Mock, None)
        .expect("engine assembles");
    core.workspace
        .create_space(
            "space-1",
            &core.device_id,
            project_dir.to_str().unwrap(),
            Some("Project One".into()),
            false,
        )
        .expect("register project");
    core.workspace
        .create_chat("session-event-chat", Some("space-1"), None, None, None)
        .expect("create chat");
    let origin_target = AutomationTarget {
        environment_id: "local".into(),
        space_id: "space-1".into(),
    };
    let origin_automation = Automation {
        id: "origin-session-automation".into(),
        version: 1,
        name: "Origin automation".into(),
        instructions: "Origin run.".into(),
        owner_environment_id: "local".into(),
        harness: HarnessId::Mock,
        model: None,
        allowed_composio_tools: vec![],
        targets: vec![origin_target.clone()],
        trigger: AutomationTrigger::Event {
            kind: AutomationEventKind::SessionCompleted,
            debounce_seconds: 0,
            space_ids: Vec::new(),
        },
        enabled: true,
        mode: AutomationMode::ReadOnly,
        schedule_start_at: None,
    };
    let other_automation = Automation {
        id: "session-event-automation".into(),
        name: "After session".into(),
        instructions: "Review the project after a session.".into(),
        ..origin_automation.clone()
    };
    core.automations.upsert(origin_automation).unwrap();
    core.automations.upsert(other_automation).unwrap();
    core.sessions
        .set_automation_origin("session-event-chat", "origin-session-automation");

    let mut live = core.sessions.subscribe_live("session-event-chat");
    core.sessions
        .dispatch(
            "session-event-chat",
            HarnessId::Mock,
            RunRequest {
                prompt: "Complete the test run".into(),
                harness: Some(HarnessId::Mock),
                model: None,
                reasoning: None,
                model_options: Default::default(),
                cwd: project_dir.to_string_lossy().into_owned(),
                sandbox: SandboxLevel::ReadOnly,
                sandbox_options: None,
                auto_approve: true,
                attachments: Vec::new(),
                permission_timeout_ms: None,
                use_mcp: false,
                worktree: None,
                resume: None,
                mcp: None,
                mcp_external: Vec::new(),
            },
            None,
        )
        .await
        .expect("dispatch mock session");
    let done_sequence = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Ok(event) = live.recv().await
                && matches!(
                    event.event,
                    AgentEvent::Done {
                        status: DoneStatus::Completed,
                        ..
                    }
                )
            {
                break event.seq;
            }
        }
    })
    .await
    .expect("session completion event");
    assert!(done_sequence > 0, "Done must already be journaled");

    let runs = core
        .automations
        .flush_event_batches(chrono::Utc::now() + chrono::Duration::seconds(1))
        .unwrap();
    assert_eq!(runs.len(), 1, "the origin automation must not recurse");
    assert_eq!(runs[0].automation_id, "session-event-automation");
    assert_eq!(runs[0].targets.len(), 1);
    assert_eq!(runs[0].targets[0].target.space_id, "space-1");
    assert!(runs[0].source_id.starts_with("event-batch:"));
}

#[tokio::test]
async fn active_target_run_blocks_scheduled_overlap_until_it_finishes() {
    let dirs = tempfile::tempdir().expect("tempdir");
    let core = assemble(&dirs.path().join("engine"));
    let project_dir = dirs.path().join("project");
    init_test_repo(&project_dir);
    core.workspace
        .create_space(
            "space-1",
            &core.device_id,
            project_dir.to_str().unwrap(),
            Some("Project One".into()),
            false,
        )
        .expect("register project");
    let automation = Automation {
        id: "automation-overlap".into(),
        version: 1,
        name: "Overlap test".into(),
        instructions: "Review the project.".into(),
        owner_environment_id: "local".into(),
        harness: HarnessId::Mock,
        model: None,
        allowed_composio_tools: vec![],
        targets: vec![AutomationTarget {
            environment_id: "local".into(),
            space_id: "space-1".into(),
        }],
        trigger: AutomationTrigger::Manual,
        enabled: true,
        mode: AutomationMode::ReadOnly,
        schedule_start_at: None,
    };
    core.automations.upsert(automation).unwrap();
    let target = core.automations.get("automation-overlap").unwrap().targets[0].clone();
    let active = match core
        .automations
        .request_run("automation-overlap", "manual:active")
        .unwrap()
    {
        komet_engine::RunRequestOutcome::Recorded(run) => run,
        _ => panic!("first run should be recorded"),
    };
    core.automations
        .claim_target("automation-overlap", "manual:active", &target)
        .unwrap();
    let pending = match core
        .automations
        .request_run("automation-overlap", "schedule:2030-01-01T11:00:00+00:00")
        .unwrap()
    {
        komet_engine::RunRequestOutcome::Recorded(run) => run,
        _ => panic!("second run should be recorded"),
    };
    let rpc = memory_client(core.rpc_service());

    let blocked: AutomationRun = rpc
        .call_as(
            methods::DISPATCH_AUTOMATION_TARGET,
            serde_json::json!({
                "automationId": "automation-overlap",
                "sourceId": "schedule:2030-01-01T11:00:00+00:00",
                "target": target,
            }),
        )
        .await
        .expect("active run coalesces the scheduled target");
    assert_eq!(blocked.id, pending.id);
    assert_eq!(
        blocked.targets[0].status,
        AutomationTargetRunStatus::Scheduled
    );
    assert!(blocked.targets[0].chat_id.is_none());

    core.automations
        .record_target(
            &active.id,
            &target,
            AutomationTargetRunStatus::Succeeded,
            None,
            None,
        )
        .unwrap();
    core.automations
        .set_run_status(
            &active.id,
            AutomationRunStatus::Succeeded,
            Some(chrono::Utc::now()),
        )
        .unwrap();
    let started: AutomationRun = rpc
        .call_as(
            methods::DISPATCH_AUTOMATION_TARGET,
            serde_json::json!({
                "automationId": "automation-overlap",
                "sourceId": "schedule:2030-01-01T11:00:00+00:00",
                "target": target,
            }),
        )
        .await
        .expect("pending target starts after the active run settles");
    assert_eq!(started.id, pending.id);
    assert_eq!(
        started.targets[0].status,
        AutomationTargetRunStatus::Running
    );
    assert!(started.targets[0].chat_id.is_some());

    drop(rpc);
    core.shutdown().await;
}

fn assemble_with_mock(dir: &std::path::Path, script: Vec<AgentEvent>) -> EngineCore {
    std::fs::create_dir_all(dir).expect("create data dir");
    let registry = Arc::new(HarnessRegistry::new());
    registry.register(Arc::new(komet_harness::mock::MockHarness { script }));
    EngineCore::assemble(dir, registry, HarnessId::Mock, None).expect("engine assembles")
}

fn init_test_repo(path: &std::path::Path) {
    std::fs::create_dir_all(path).expect("create project dir");
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(path)
        .output()
        .expect("run git init");
    assert!(init.status.success(), "git init failed");
    std::fs::write(path.join("README.md"), b"automation test project\n")
        .expect("write project file");
    let add = std::process::Command::new("git")
        .args(["add", "README.md"])
        .current_dir(path)
        .output()
        .expect("run git add");
    assert!(add.status.success(), "git add failed");
    let commit = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "initial",
        ])
        .current_dir(path)
        .output()
        .expect("run git commit");
    assert!(commit.status.success(), "git commit failed");
}

fn done(status: DoneStatus, error: Option<&str>) -> AgentEvent {
    AgentEvent::Done {
        status,
        result: None,
        error: error.map(str::to_owned),
        session_id: None,
        reason: None,
    }
}

/// Saves a manual automation on one project, runs it and waits for
/// the run record to settle.
async fn run_to_completion(script: Vec<AgentEvent>) -> (AutomationRun, Automation) {
    let dirs = tempfile::tempdir().expect("tempdir");
    let core = assemble_with_mock(&dirs.path().join("engine"), script);
    let project_dir = dirs.path().join("project");
    init_test_repo(&project_dir);
    core.workspace
        .create_space(
            "space-1",
            &core.device_id,
            project_dir.to_str().unwrap(),
            Some("Project One".into()),
            false,
        )
        .expect("register project");
    let rpc = memory_client(core.rpc_service());
    let automation = Automation {
        id: "automation-1".into(),
        version: 1,
        name: "Review".into(),
        instructions: "Summarize the project.".into(),
        owner_environment_id: "local".into(),
        harness: HarnessId::Mock,
        model: None,
        allowed_composio_tools: vec![],
        targets: vec![AutomationTarget {
            environment_id: "local".into(),
            space_id: "space-1".into(),
        }],
        trigger: AutomationTrigger::Manual,
        enabled: true,
        mode: AutomationMode::ReadOnly,
        schedule_start_at: None,
    };
    let _: Automation = rpc
        .call_as(
            methods::SAVE_AUTOMATION,
            serde_json::json!({ "automation": automation }),
        )
        .await
        .expect("save automation");
    let started: AutomationRun = rpc
        .call_as(
            methods::RUN_AUTOMATION_NOW,
            serde_json::json!({ "id": "automation-1" }),
        )
        .await
        .expect("run automation");

    let chat_id = started.targets[0].chat_id.clone().expect("session link");
    let chat = core
        .workspace
        .chat(&chat_id)
        .expect("read run chat")
        .expect("run chat exists");
    assert!(
        chat.space_id.is_none(),
        "automation runs should appear in Threads, not under their target project"
    );
    let run_cwd = chat.cwd.as_deref().expect("automation worktree path");
    assert_ne!(run_cwd, project_dir.to_str().unwrap());
    assert!(std::path::Path::new(run_cwd).join(".git").exists());
    let doc = core.doc_host.open(&chat_id).expect("open run doc");
    let queued = doc.doc().read_commands().expect("queued commands");
    assert!(queued.iter().any(|cmd| matches!(
        &cmd.payload,
        komet_doc::SessionCommandPayload::Run { request, .. }
            if request.auto_approve
                && request.sandbox == komet_proto::SandboxLevel::WorkspaceWrite
                && request.permission_timeout_ms.is_some()
    )));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let run = core.automations.run(&started.id).expect("run record");
        if run.status.is_terminal() {
            core.shutdown().await;
            return (run, automation);
        }
        assert!(
            std::time::Instant::now() < deadline,
            "run never settled: {run:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn completed_session_marks_run_succeeded() {
    let (run, _) = run_to_completion(vec![
        AgentEvent::TextDelta {
            text: "All good.".into(),
        },
        done(DoneStatus::Completed, None),
    ])
    .await;
    assert_eq!(run.status, AutomationRunStatus::Succeeded);
    assert_eq!(run.targets[0].status, AutomationTargetRunStatus::Succeeded);
    assert!(run.finished_at.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn errored_session_marks_run_failed_with_reason() {
    let (run, _) = run_to_completion(vec![done(
        DoneStatus::Errored,
        Some("model quota exceeded"),
    )])
    .await;
    assert_eq!(run.status, AutomationRunStatus::Failed);
    assert_eq!(run.targets[0].status, AutomationTargetRunStatus::Failed);
    assert!(
        run.targets[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("quota")),
        "{run:?}"
    );
}
