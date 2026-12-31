use crate::mcp::catalog::{McpHost, SessionSummary, SpaceSummary, TerminalAngle, TerminalRead};
use crate::terminals::Terminals;
use crate::{SessionsEngine, WorkspaceHost};
use komet_proto::{TerminalInfo, automation::Automation};

#[derive(Clone)]
pub struct EngineMcpHost {
    sessions: SessionsEngine,
    workspace: WorkspaceHost,
    parent_chat_id: String,
}

impl EngineMcpHost {
    pub fn new(sessions: SessionsEngine, workspace: WorkspaceHost, parent_chat_id: String) -> Self {
        Self {
            sessions,
            workspace,
            parent_chat_id,
        }
    }

    fn session_summary(&self, chat_id: &str) -> Option<SessionSummary> {
        let chat = self.workspace.chat(chat_id).ok()??;
        let status = self
            .sessions
            .session_status(chat_id)
            .map(|session| format!("{:?}", session.status).to_lowercase())
            .unwrap_or_else(|| "idle".to_owned());
        Some(SessionSummary {
            id: chat.id,
            title: chat.title.unwrap_or_else(|| "Untitled session".to_owned()),
            status,
        })
    }

    /// The engine's terminal registry, or the loud message an agent gets
    /// instead of an empty result (a silent nothing is not an answer).
    fn terminals(&self) -> Result<Terminals, String> {
        self.sessions
            .terminals()
            .ok_or_else(|| String::from("No terminals are wired on this engine"))
    }
}

#[async_trait::async_trait]
impl McpHost for EngineMcpHost {
    async fn delegate_task(
        &self,
        provider: komet_proto::HarnessId,
        model: Option<&str>,
        task: &str,
    ) -> Result<serde_json::Value, String> {
        self.sessions
            .delegate_task(&self.parent_chat_id, provider, model, task)
            .await
            .and_then(|status| serde_json::to_value(status).map_err(|error| error.to_string()))
    }

    fn delegated_task_status(&self, task_id: &str) -> Result<serde_json::Value, String> {
        self.sessions
            .delegated_task_status(&self.parent_chat_id, task_id)
            .and_then(|status| serde_json::to_value(status).map_err(|error| error.to_string()))
    }

    fn add_komet_connector(
        &self,
        config: crate::mcp::McpServerConfig,
    ) -> Result<crate::mcp::PublicMcpServerConfig, String> {
        self.sessions.add_komet_connector(config)
    }

    fn install_komet_skill(
        &self,
        id: &str,
        name: &str,
        description: &str,
        content: &str,
    ) -> Result<(), String> {
        self.sessions
            .install_komet_skill(id, name, description, content)
    }

    fn list_automations(&self) -> Result<Vec<Automation>, String> {
        self.sessions
            .automation_service()
            .ok_or_else(|| "Komet automations are not wired on this engine".to_owned())
            .map(|service| service.automations())
    }

    fn create_automation(&self, automation: Automation) -> Result<Automation, String> {
        automation.validate().map_err(|error| error.to_string())?;
        if automation.owner_environment_id != crate::environments::LOCAL_ENV_ID {
            return Err(
                "Komet Pilot can only create automations owned by this local engine".into(),
            );
        }
        let spaces = self
            .workspace
            .read_spaces()
            .map_err(|error| error.to_string())?;
        for target in &automation.targets {
            if target.environment_id != crate::environments::LOCAL_ENV_ID {
                return Err(format!(
                    "Komet Pilot cannot route automation target {} outside this local engine",
                    target.space_id
                ));
            }
            if !spaces.iter().any(|space| {
                space.id == target.space_id && space.device_id == self.workspace.device_id()
            }) {
                return Err(format!(
                    "automation target project {} is not hosted by this local engine",
                    target.space_id
                ));
            }
        }
        self.sessions
            .automation_service()
            .ok_or_else(|| "Komet automations are not wired on this engine".to_owned())?
            .upsert(automation)
            .map_err(|error| error.to_string())
    }

    fn save_custom_acp_agent(
        &self,
        agent: crate::custom_acp::CustomAcpAgent,
    ) -> Result<Vec<crate::custom_acp::CustomAcpAgent>, String> {
        self.sessions.save_custom_acp_agent(agent)
    }

    fn list_sessions(&self) -> Vec<SessionSummary> {
        self.workspace
            .read_chats()
            .unwrap_or_default()
            .into_iter()
            .map(|chat| {
                let status = self
                    .sessions
                    .session_status(&chat.id)
                    .map(|session| format!("{:?}", session.status).to_lowercase())
                    .unwrap_or_else(|| "idle".to_owned());
                SessionSummary {
                    id: chat.id,
                    title: chat.title.unwrap_or_else(|| "Untitled session".to_owned()),
                    status,
                }
            })
            .collect()
    }

    fn session_status(&self, id: &str) -> Option<SessionSummary> {
        self.session_summary(id)
    }

    fn list_spaces(&self) -> Vec<SpaceSummary> {
        self.workspace
            .read_spaces()
            .unwrap_or_default()
            .into_iter()
            .map(|space| SpaceSummary {
                id: space.id,
                path: space.path,
                name: space.name,
            })
            .collect()
    }

    fn list_terminals_for_agents(&self) -> Vec<TerminalInfo> {
        self.terminals()
            .map(|terminals| terminals.list_terminals())
            .unwrap_or_default()
    }

    fn read_terminal_for_agents(
        &self,
        terminal_id: &str,
        angle: &TerminalAngle,
    ) -> Result<TerminalRead, String> {
        let terminals = self.terminals()?;
        match angle {
            TerminalAngle::Screen => terminals.screen_text(terminal_id).map(TerminalRead::Screen),
            TerminalAngle::Tail { lines } => terminals
                .tail_text(terminal_id, *lines)
                .map(TerminalRead::Tail),
            TerminalAngle::Delta { since_seq } => terminals
                .text_delta(terminal_id, *since_seq)
                .map(TerminalRead::Delta),
            // Refuses loudly when the shell never emitted OSC 133 markers.
            TerminalAngle::LastCommand => terminals
                .last_command(terminal_id)
                .map(TerminalRead::Command),
        }
        .map_err(|error| error.to_string())
    }

    async fn browser_tool(
        &self,
        tool: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let bridge = self
            .sessions
            .browser_bridge()
            .ok_or_else(|| "No visible Browser surface is wired to this engine".to_string())?;
        bridge.call(tool, args).await
    }

    async fn vault_tool(
        &self,
        tool: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        use crate::vault::VaultLoginInput;
        let vault = self
            .sessions
            .vault()
            .ok_or_else(|| "The credential vault is not wired on this engine".to_string())?;
        let arg = |key: &str| -> Result<String, String> {
            args.get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| format!("missing required argument: {key}"))
        };
        match tool {
            "vault_list_logins" => {
                let logins = match args.get("url").and_then(serde_json::Value::as_str) {
                    Some(url) if !url.is_empty() => vault.logins_for(url),
                    _ => vault.list(),
                }
                .map_err(|error| error.to_string())?;
                Ok(serde_json::json!({ "logins": logins }))
            }
            "vault_save_login" => {
                let input: VaultLoginInput = serde_json::from_value(args)
                    .map_err(|error| format!("invalid vault_save_login arguments: {error}"))?;
                let meta = vault.save_login(input).map_err(|error| error.to_string())?;
                Ok(serde_json::to_value(meta).map_err(|error| error.to_string())?)
            }
            "vault_login_secret" => {
                let id = arg("id")?;
                let url = arg("url")?;
                // `secret_for` re-vérifie la correspondance origine ↔ site :
                // le secret d'un autre domaine est structurellement impossible.
                let secret = vault
                    .secret_for(&id, &url)
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| {
                        format!("no vault login {id} matches {url} (check vault_list_logins)")
                    })?;
                Ok(serde_json::to_value(secret).map_err(|error| error.to_string())?)
            }
            other => Err(format!("unknown vault tool: {other}")),
        }
    }
}
