//! `ForgetMemoryProject` must actually remove the project.
//!
//! The regression it guards: the project's settings row in `memory_projects`
//! used to survive a forget. `list_projects` seeds its output from that row,
//! so the project stayed listed in Settings → Memory with zero events —
//! "Forget this project" looked like it did nothing at all.

use std::sync::Arc;

use komet_engine::{EngineCore, EngineRpc};
use komet_proto::HarnessId;
use komet_rpc::{RpcError, RpcReply, RpcService, methods};
use tempfile::TempDir;

fn test_engine() -> (EngineCore, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let core = EngineCore::assemble(
        dir.path(),
        Arc::new(komet_engine::default_registry()),
        HarnessId::Mock,
        None,
    )
    .expect("engine core assembles");
    (core, dir)
}

async fn call(
    rpc: &EngineRpc,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, RpcError> {
    match rpc.handle(method, params).await? {
        RpcReply::Value(v) => Ok(v),
        RpcReply::Stream(_) => panic!("{method}: unexpected stream reply"),
    }
}

#[tokio::test]
async fn forget_project_removes_it_from_the_status_list() {
    let (core, dir) = test_engine();
    let rpc = core.rpc_service();
    let project = dir.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let cwd = project.to_string_lossy().to_string();
    let project_id = komet_memory::project_id_for(&cwd);

    let indexer = core.memory.as_ref().expect("memory indexer wired");
    // Make the project known the way a real session would: it needs a
    // settings row (the enable toggle writes one) and some activity.
    indexer
        .set_enabled(&project_id, true)
        .expect("enable project");
    indexer
        .service()
        .enqueue(komet_memory::MemoryItem::Record(Box::new(
            komet_memory::MemoryRecord {
                project_id: project_id.clone(),
                chat_id: "chat-forget".into(),
                source_seq: 1,
                agent: "mock".into(),
                model: None,
                kind: "session_start",
                occurred_at_ms: 1_000,
                tool_name: None,
                relative_path: None,
                outcome: None,
                input_tokens: None,
                cached_input_tokens: None,
                output_tokens: None,
                reasoning_tokens: None,
                duration_ms: None,
            },
        )))
        .expect("enqueue record");
    // The writer is async: wait for the event to land before reading status.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if indexer
            .list_projects()
            .unwrap()
            .iter()
            .any(|p| p.project_id == project_id && p.events == 1)
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "event never landed");
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }

    let before = call(&rpc, methods::GET_MEMORY_STATUS, serde_json::json!({}))
        .await
        .expect("status ok");
    assert!(
        before["projects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["projectId"] == project_id.as_str()),
        "project must be listed before the forget: {before}"
    );

    let removed = call(
        &rpc,
        methods::FORGET_MEMORY_PROJECT,
        serde_json::json!({ "projectId": project_id }),
    )
    .await
    .expect("forget ok");
    assert_eq!(removed["removed"], 1, "one event removed: {removed}");

    let after = call(&rpc, methods::GET_MEMORY_STATUS, serde_json::json!({}))
        .await
        .expect("status ok after forget");
    assert!(
        !after["projects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["projectId"] == project_id.as_str()),
        "forgotten project must disappear from the status list: {after}"
    );
    assert_eq!(after["events"], 0, "no events may remain: {after}");
}
