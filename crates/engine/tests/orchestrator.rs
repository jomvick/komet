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

fn plan_task(id: &str, deps: &[&str]) -> komet_proto::OrchestratorTask {
    komet_proto::OrchestratorTask {
        id: id.into(),
        objective: format!("do {id}"),
        dependencies: deps.iter().map(|d| (*d).to_string()).collect(),
        context: Vec::new(),
        requested_permission: komet_proto::SandboxLevel::WorkspaceWrite,
        acceptance_criteria: vec!["done".into()],
    }
}

#[test]
fn execution_waves_groups_single_parallel_and_phased_plans() {
    use komet_engine::orchestrator::execution_waves;
    use komet_proto::OrchestratorPlan;

    // Simple task -> 1 wave, 1 executor.
    let single = OrchestratorPlan {
        tasks: vec![plan_task("only", &[])],
    };
    let waves = execution_waves(&single).expect("single wave");
    assert_eq!(waves.len(), 1);
    assert_eq!(waves[0].len(), 1);
    assert_eq!(waves[0][0].id, "only");

    // Independent tasks -> 1 parallel wave.
    let parallel = OrchestratorPlan {
        tasks: vec![
            plan_task("a", &[]),
            plan_task("b", &[]),
            plan_task("c", &[]),
        ],
    };
    let waves = execution_waves(&parallel).expect("parallel wave");
    assert_eq!(waves.len(), 1);
    assert_eq!(
        waves[0].iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
        vec!["a", "b", "c"]
    );

    // Out-of-order diamond -> Wave 0 [a, b], Wave 1 [c].
    let phased = OrchestratorPlan {
        tasks: vec![
            plan_task("c", &["a", "b"]),
            plan_task("a", &[]),
            plan_task("b", &[]),
        ],
    };
    let waves = execution_waves(&phased).expect("phased waves");
    assert_eq!(waves.len(), 2);
    assert_eq!(
        waves[0].iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
        vec!["a", "b"]
    );
    assert_eq!(
        waves[1].iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
        vec!["c"]
    );

    // Cycle is rejected.
    let cycle = OrchestratorPlan {
        tasks: vec![plan_task("x", &["y"]), plan_task("y", &["x"])],
    };
    assert!(execution_waves(&cycle).is_err());
}
