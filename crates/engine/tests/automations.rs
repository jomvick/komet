//! Automation RPC persistence and owner-engine boundaries.

use std::sync::Arc;

use komet_engine::{EngineCore, HarnessRegistry};
use komet_proto::{
    HarnessId,
    automation::{Automation, AutomationTarget, AutomationTrigger},
};
use komet_rpc::{memory_client, methods};

fn assemble(dir: &std::path::Path) -> EngineCore {
    std::fs::create_dir_all(dir).expect("create data dir");
    EngineCore::assemble(dir, Arc::new(HarnessRegistry::new()), HarnessId::Mock, None)
        .expect("engine assembles")
}

#[tokio::test]
async fn automations_are_durable_and_run_requests_are_idempotent() {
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
    let rpc = memory_client(core.rpc_service());
    let automation = Automation {
        id: "automation-1".into(),
        version: 1,
        name: "Daily review".into(),
        instructions: "Review the project tasks.".into(),
        owner_environment_id: "local".into(),
        harness: HarnessId::Mock,
        model: None,
        targets: vec![AutomationTarget {
            environment_id: "local".into(),
            space_id: "space-1".into(),
        }],
        trigger: AutomationTrigger::Once {
            at: chrono::Utc::now() + chrono::Duration::hours(1),
        },
        enabled: true,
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
    assert_eq!(first_run[0]["status"], "running");
    assert_eq!(first_run[0]["targets"][0]["status"], "running");
    let chat_id = first_run[0]["targets"][0]["chatId"]
        .as_str()
        .expect("session chat link");
    let chat = core
        .workspace
        .chat(chat_id)
        .expect("read chat")
        .expect("automation chat");
    assert_eq!(chat.space_id.as_deref(), Some("space-1"));
    let doc = core.doc_host.open(chat_id).expect("open run doc");
    assert!(doc.doc().read_commands().expect("queued commands").iter().any(|cmd|
        matches!(&cmd.payload, komet_doc::SessionCommandPayload::Run { request, .. }
            if request.prompt == "Review the project tasks." && request.harness == Some(HarnessId::Mock))
    ));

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
