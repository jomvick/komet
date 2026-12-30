//! Device-local planner/executor defaults, edited from the model picker's
//! Orchestrator tab.

use komet_proto::{HarnessId, OrchestratorConfig, OrchestratorMode, OrchestratorRoleConfig};

use crate::icons;

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OrchestratorPrefs {
    pub config: OrchestratorConfig,
}

impl Default for OrchestratorPrefs {
    fn default() -> Self {
        let role = OrchestratorRoleConfig {
            harness: HarnessId::Codex,
            model: String::new(),
            account_id: None,
            reasoning: None,
        };
        Self {
            config: OrchestratorConfig {
                enabled: false,
                mode: OrchestratorMode::SameProvider,
                planner: role.clone(),
                executor: role,
                fallback_executor: None,
                require_plan_approval: false,
                max_attempts: 5,
                max_tokens: None,
                max_duration_ms: Some(1_800_000),
            },
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum RoleSlot {
    Planner,
    Executor,
}

impl RoleSlot {
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::Planner => "Planner",
            Self::Executor => "Executor",
        }
    }

    pub(crate) fn icon(&self) -> &'static str {
        match self {
            Self::Planner => icons::THINKING,
            Self::Executor => icons::WIDGET,
        }
    }
}
