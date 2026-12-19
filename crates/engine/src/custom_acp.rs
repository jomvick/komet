//! Device-local definitions for user supplied ACP agents.
//!
//! Definitions are intentionally separate from HarnessId: a user may configure
//! any number of ACP processes without changing the built-in harness catalog.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

pub use komet_proto::CustomAcpAgent;
use serde::{Deserialize, Serialize};

const FILE_NAME: &str = "custom-acp-agents.json";
const MAX_AGENTS: usize = 32;
const MAX_ARGS: usize = 64;
const MAX_ENV: usize = 32;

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
    Ok(())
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
        store.remove("my-agent").unwrap();
        assert!(store.list().is_empty());
    }
}
