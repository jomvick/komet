//! Device-local definitions for user supplied ACP agents.
//!
//! Definitions are intentionally separate from HarnessId: a user may configure
//! any number of ACP processes without changing the built-in harness catalog.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

pub use komet_proto::{CustomAcpAccount, CustomAcpAgent, CustomAcpCommand};
use serde::{Deserialize, Serialize};
use std::time::Duration;

const FILE_NAME: &str = "custom-acp-agents.json";
const MAX_AGENTS: usize = 32;
const MAX_ARGS: usize = 64;
const MAX_ENV: usize = 32;
const ACCOUNT_LIST_TIMEOUT: Duration = Duration::from_secs(10);
const ACCOUNT_LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct AgentFile {
    agents: Vec<CustomAcpAgent>,
}

pub struct CustomAcpStore {
    path: PathBuf,
    agents: Mutex<Vec<CustomAcpAgent>>,
}

impl CustomAcpStore {
    pub fn load_default() -> Self {
        let dir = std::env::var_os("KOMET_DATA_DIR")
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|home| home.join(".komet")))
            .unwrap_or_else(std::env::temp_dir);
        Self::load(&dir)
    }

    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join(FILE_NAME);
        let agents = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<AgentFile>(&bytes).ok())
            .map(|file| {
                file.agents
                    .into_iter()
                    .filter(|agent| validate(agent).is_ok())
                    .take(MAX_AGENTS)
                    .collect()
            })
            .unwrap_or_default();
        Self {
            path,
            agents: Mutex::new(agents),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<CustomAcpAgent>> {
        self.agents.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn list(&self) -> Vec<CustomAcpAgent> {
        self.lock().clone()
    }

    pub async fn list_accounts(&self, id: &str) -> Result<Vec<CustomAcpAccount>, String> {
        let agent = self
            .list()
            .into_iter()
            .find(|agent| agent.id == id)
            .ok_or_else(|| format!("custom ACP agent {id:?} was not found"))?;
        let command = agent
            .account_list_command
            .as_ref()
            .ok_or_else(|| "no account-list command is configured for this agent".to_owned())?;
        let output = run_account_command(command, ACCOUNT_LIST_TIMEOUT).await?;
        if !output.status.success() {
            return Err(command_failure("account-list", &output));
        }
        let accounts: Vec<CustomAcpAccount> = serde_json::from_slice(&output.stdout)
            .map_err(|error| format!("account-list command returned invalid JSON: {error}"))?;
        let mut ids = std::collections::HashSet::new();
        if accounts.iter().any(|account| {
            account.id.trim().is_empty()
                || account.name.trim().is_empty()
                || !ids.insert(account.id.as_str())
        }) {
            return Err(
                "account-list JSON must contain unique, non-empty id and name fields".into(),
            );
        }
        Ok(accounts)
    }

    pub async fn add_account(&self, id: &str) -> Result<Vec<CustomAcpAccount>, String> {
        let agent = self
            .list()
            .into_iter()
            .find(|agent| agent.id == id)
            .ok_or_else(|| format!("custom ACP agent {id:?} was not found"))?;
        let command = agent
            .account_login_command
            .as_ref()
            .ok_or_else(|| "no account-login command is configured for this agent".to_owned())?;
        let output = run_account_command(command, ACCOUNT_LOGIN_TIMEOUT).await?;
        if !output.status.success() {
            return Err(command_failure("account-login", &output));
        }
        self.list_accounts(id).await
    }

    pub fn save(&self, agent: CustomAcpAgent) -> Result<Vec<CustomAcpAgent>, String> {
        validate(&agent)?;
        let mut agents = self.lock();
        if !agents.iter().any(|existing| existing.id == agent.id) && agents.len() >= MAX_AGENTS {
            return Err(format!(
                "at most {MAX_AGENTS} custom ACP agents can be configured"
            ));
        }
        if let Some(existing) = agents.iter_mut().find(|existing| existing.id == agent.id) {
            *existing = agent;
        } else {
            agents.push(agent);
        }
        self.persist(&agents)?;
        Ok(agents.clone())
    }

    pub fn remove(&self, id: &str) -> Result<Vec<CustomAcpAgent>, String> {
        let mut agents = self.lock();
        agents.retain(|agent| agent.id != id);
        self.persist(&agents)?;
        Ok(agents.clone())
    }

    fn persist(&self, agents: &[CustomAcpAgent]) -> Result<(), String> {
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let bytes = serde_json::to_vec_pretty(&AgentFile {
            agents: agents.to_vec(),
        })
        .map_err(|e| e.to_string())?;
        let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            temp.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|e| e.to_string())?;
        }
        std::io::Write::write_all(&mut temp, &bytes).map_err(|e| e.to_string())?;
        temp.as_file().sync_all().map_err(|e| e.to_string())?;
        temp.persist(&self.path).map_err(|e| e.error.to_string())?;
        Ok(())
    }
}

fn validate(agent: &CustomAcpAgent) -> Result<(), String> {
    let id = agent.id.trim();
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err("agent id must be 1–64 lowercase letters, digits, or hyphens".into());
    }
    if agent.name.trim().is_empty() || agent.name.len() > 80 {
        return Err("agent name must be between 1 and 80 characters".into());
    }
    let command = agent.command.trim();
    if command.is_empty() || command.len() > 4096 || command.contains('\0') {
        return Err("command must be a non-empty executable path or name".into());
    }
    if agent.args.len() > MAX_ARGS
        || agent
            .args
            .iter()
            .any(|arg| arg.len() > 4096 || arg.contains('\0'))
    {
        return Err(format!(
            "arguments must be at most {MAX_ARGS} entries, each at most 4096 characters"
        ));
    }
    if agent.env_names.len() > MAX_ENV || agent.env_names.iter().any(|name| !valid_env_name(name)) {
        return Err(format!(
            "environment variable names must be valid and at most {MAX_ENV} entries"
        ));
    }
    for (label, command) in [
        ("account-list", agent.account_list_command.as_ref()),
        ("account-login", agent.account_login_command.as_ref()),
    ] {
        if let Some(command) = command {
            if command.command.trim().is_empty()
                || command.command.len() > 4096
                || command.command.contains('\0')
            {
                return Err(format!("{label} command must be a non-empty executable"));
            }
            if command.args.len() > MAX_ARGS
                || command
                    .args
                    .iter()
                    .any(|arg| arg.len() > 4096 || arg.contains('\0'))
            {
                return Err(format!(
                    "{label} arguments must be at most {MAX_ARGS} entries, each at most 4096 characters"
                ));
            }
        }
    }
    Ok(())
}

async fn run_account_command(
    command: &CustomAcpCommand,
    timeout: Duration,
) -> Result<std::process::Output, String> {
    let mut process = tokio::process::Command::new(&command.command);
    process
        .args(&command.args)
        .kill_on_drop(true)
        .env("NO_COLOR", "1");
    tokio::time::timeout(timeout, process.output())
        .await
        .map_err(|_| {
            format!(
                "{} timed out after {} seconds",
                command.command,
                timeout.as_secs()
            )
        })?
        .map_err(|error| format!("could not run {}: {error}", command.command))
}

fn command_failure(action: &str, output: &std::process::Output) -> String {
    let code = output.status.code().map_or_else(
        || "terminated by signal".to_owned(),
        |code| format!("exit code {code}"),
    );
    format!("{action} command failed ({code}); rerun it locally to inspect its output")
}

fn valid_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b == b'_' || b.is_ascii_alphabetic())
        && bytes.all(|b| b == b'_' || b.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(id: &str) -> CustomAcpAgent {
        CustomAcpAgent {
            id: id.into(),
            name: "Test".into(),
            command: "/usr/bin/true".into(),
            args: vec![],
            env_names: vec!["OPENAI_API_KEY".into()],
            account_list_command: None,
            account_login_command: None,
            enabled: true,
        }
    }

    #[test]
    fn save_list_remove_roundtrip_and_rejects_invalid_definitions() {
        let dir = tempfile::tempdir().unwrap();
        let store = CustomAcpStore::load(dir.path());
        store.save(agent("my-agent")).unwrap();
        assert_eq!(CustomAcpStore::load(dir.path()).list().len(), 1);
        assert!(store.save(agent("../escape")).is_err());
        let mut bad_env = agent("bad-env");
        bad_env.env_names = vec!["NOT A NAME".into()];
        assert!(store.save(bad_env).is_err());
        let mut bad_account_command = agent("bad-account-command");
        bad_account_command.account_list_command = Some(CustomAcpCommand {
            command: String::new(),
            args: vec![],
        });
        assert!(store.save(bad_account_command).is_err());
        store.remove("my-agent").unwrap();
        assert!(store.list().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn account_list_command_reads_local_accounts() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("list-accounts");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s\\n' '[{\"id\":\"one\",\"name\":\"user@example.com\",\"active\":true}]'\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let login_marker = dir.path().join("login-ran");
        let login = dir.path().join("login");
        std::fs::write(
            &login,
            format!("#!/bin/sh\nprintf done > '{}'\n", login_marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&login, std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = CustomAcpStore::load(dir.path());
        let mut configured = agent("custom");
        configured.account_list_command = Some(CustomAcpCommand {
            command: script.to_string_lossy().into_owned(),
            args: vec![],
        });
        configured.account_login_command = Some(CustomAcpCommand {
            command: login.to_string_lossy().into_owned(),
            args: vec![],
        });
        store.save(configured).unwrap();

        let accounts = store.add_account("custom").await.unwrap();

        assert!(login_marker.is_file());
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].name, "user@example.com");
        assert!(accounts[0].active);
    }
}
