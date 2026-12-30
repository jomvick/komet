//! Orchestrator start boundary: what the engine refuses before any worktree is
//! created, and what it accepts for a configured same-provider pair.

use std::path::Path;
use std::sync::Arc;

use komet_engine::{EngineCore, HarnessRegistry};
use komet_proto::{
    HarnessId, OrchestratorConfig, OrchestratorMode, OrchestratorRoleConfig,
    StartOrchestratorRequest,
};
use komet_rpc::methods;

fn assemble(dir: &Path) -> EngineCore {
    std::fs::create_dir_all(dir).expect("data dir");
    EngineCore::assemble(dir, Arc::new(HarnessRegistry::new()), HarnessId::Mock, None)
        .expect("engine assembles")
}

fn role(harness: HarnessId, model: &str) -> OrchestratorRoleConfig {
    OrchestratorRoleConfig {
        harness,
        model: model.into(),
        account_id: None,
        reasoning: None,
    }
}

fn config(planner: OrchestratorRoleConfig, executor: OrchestratorRoleConfig) -> OrchestratorConfig {
    OrchestratorConfig {
        enabled: true,
        mode: if planner.harness == executor.harness {
            OrchestratorMode::SameProvider
        } else {
            OrchestratorMode::CrossProvider
        },
        planner,
        executor,
        ..Default::default()
    }
}

fn request(chat_id: &str, config: OrchestratorConfig) -> StartOrchestratorRequest {
    StartOrchestratorRequest {
        chat_id: chat_id.into(),
        message_id: "msg-1".into(),
        prompt: "do the work".into(),
        config,
        active_permission: komet_proto::SandboxLevel::WorkspaceWrite,
    }
}

#[tokio::test]
async fn disabled_orchestrator_is_refused() {
    let dirs = tempfile::tempdir().expect("tempdir");
    let core = assemble(&dirs.path().join("engine"));
    let rpc = komet_rpc::memory_client(core.rpc_service());
    let cfg = config(
        role(HarnessId::Mock, "mock-1"),
        role(HarnessId::Mock, "mock-1"),
    );
    let mut disabled = cfg.clone();
    disabled.enabled = false;
    let error = rpc
        .call(
            methods::START_ORCHESTRATOR,
            serde_json::to_value(request("chat-1", disabled)).unwrap(),
        )
        .await
        .expect_err("disabled config must be refused");
    assert!(
        error.to_string().contains("orchestrator is disabled"),
        "{error}"
    );
}

#[tokio::test]
async fn provider_mode_mismatch_is_refused_before_any_dispatch() {
    let dirs = tempfile::tempdir().expect("tempdir");
    let core = assemble(&dirs.path().join("engine"));
    let rpc = komet_rpc::memory_client(core.rpc_service());
    let mut cfg = config(
        role(HarnessId::Mock, "mock-1"),
        role(HarnessId::Mock, "mock-1"),
    );
    // Same providers with CrossProvider mode is inconsistent.
    cfg.mode = OrchestratorMode::CrossProvider;
    let error = rpc
        .call(
            methods::START_ORCHESTRATOR,
            serde_json::to_value(request("chat-1", cfg)).unwrap(),
        )
        .await
        .expect_err("mode mismatch must be refused");
    assert!(
        error
            .to_string()
            .contains("do not match the selected orchestration mode"),
        "{error}"
    );
}

#[tokio::test]
async fn unavailable_role_provider_is_refused() {
    let dirs = tempfile::tempdir().expect("tempdir");
    let core = assemble(&dirs.path().join("engine"));
    let rpc = komet_rpc::memory_client(core.rpc_service());
    let cfg = config(
        role(HarnessId::Codex, "gpt-x"),
        role(HarnessId::Codex, "gpt-x"),
    );
    let error = rpc
        .call(
            methods::START_ORCHESTRATOR,
            serde_json::to_value(request("chat-1", cfg)).unwrap(),
        )
        .await
        .expect_err("unknown/uninstalled provider must be refused");
    let text = error.to_string();
    assert!(
        text.contains("unavailable") || text.contains("not installed") || text.contains("disabled"),
        "{text}"
    );
}

#[tokio::test]
async fn missing_parent_chat_is_refused() {
    let dirs = tempfile::tempdir().expect("tempdir");
    let core = assemble(&dirs.path().join("engine"));
    let rpc = komet_rpc::memory_client(core.rpc_service());
    let cfg = config(
        role(HarnessId::Mock, "mock-1"),
        role(HarnessId::Mock, "mock-1"),
    );
    let error = rpc
        .call(
            methods::START_ORCHESTRATOR,
            serde_json::to_value(request("missing-chat", cfg)).unwrap(),
        )
        .await
        .expect_err("unknown parent chat must be refused");
    assert!(
        error.to_string().contains("parent chat") || error.to_string().contains("provider"),
        "{error}"
    );
}
