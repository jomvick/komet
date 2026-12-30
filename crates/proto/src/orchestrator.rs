//! Typed configuration and wire contracts for sequential orchestration.

use serde::{Deserialize, Serialize};

use crate::{HarnessId, ReasoningLevel, SandboxLevel};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OrchestratorMode {
    #[default]
    SameProvider,
    CrossProvider,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrchestratorRoleConfig {
    pub harness: HarnessId,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// `None` means this provider/model does not expose a reasoning choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningLevel>,
}

impl Default for OrchestratorRoleConfig {
    fn default() -> Self {
        Self {
            harness: HarnessId::Codex,
            model: String::new(),
            account_id: None,
            reasoning: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OrchestratorConfig {
    #[serde(default)]
    pub enabled: bool,
    pub mode: OrchestratorMode,
    pub planner: OrchestratorRoleConfig,
    pub executor: OrchestratorRoleConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_executor: Option<OrchestratorRoleConfig>,
    #[serde(default)]
    pub require_plan_approval: bool,
    pub max_attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_duration_ms: Option<u64>,
}

impl Default for OrchestratorConfig {
    fn default() -> Self {
        let role = OrchestratorRoleConfig::default();
        Self {
            enabled: false,
            mode: OrchestratorMode::SameProvider,
            planner: role.clone(),
            executor: role,
            fallback_executor: None,
            require_plan_approval: false,
            max_attempts: 3,
            max_tokens: None,
            max_duration_ms: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrchestratorPlan {
    pub tasks: Vec<OrchestratorTask>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrchestratorTask {
    pub id: String,
    pub objective: String,
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub context: Vec<String>,
    pub requested_permission: SandboxLevel,
    pub acceptance_criteria: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OrchestratorTaskStatus {
    Pending,
    Blocked,
    Running,
    Verifying,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrchestratorTaskResult {
    pub summary: String,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OrchestratorRunStatus {
    Planning,
    AwaitingPlanApproval,
    Running,
    Blocked,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrchestratorStatus {
    pub run_id: String,
    pub chat_id: String,
    pub status: OrchestratorRunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<OrchestratorPlan>,
    #[serde(default)]
    pub tasks: Vec<OrchestratorTaskStatusEntry>,
    pub active_permission: SandboxLevel,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrchestratorTaskStatusEntry {
    pub task_id: String,
    pub status: OrchestratorTaskStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_chat_id: Option<String>,
    pub executor: OrchestratorRoleConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_cost: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<OrchestratorTaskResult>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartOrchestratorRequest {
    pub chat_id: String,
    /// Client-minted id shared with the optimistic parent transcript echo.
    #[serde(default)]
    pub message_id: String,
    pub prompt: String,
    pub config: OrchestratorConfig,
    pub active_permission: SandboxLevel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrchestratorPlanDecisionRequest {
    pub run_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetOrchestratorStatusRequest {
    pub run_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetOrchestratorPlannerRequest {
    pub chat_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planner: Option<OrchestratorRoleConfig>,
}
