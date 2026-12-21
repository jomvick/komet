use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, RwLock},
};

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use tokio::sync::watch;

const INVITATION_TTL_MS: i64 = 15 * 60 * 1000;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ClientAccess {
    pub id: String,
    pub name: String,
    pub paired_at_ms: i64,
    pub last_seen_ms: Option<i64>,
}

#[derive(Clone)]
pub struct ClientAuth {
    inner: Arc<AuthInner>,
}

struct AuthInner {
    db: Mutex<Connection>,
    active: RwLock<HashMap<String, ActiveToken>>,
}

#[derive(Clone)]
struct ActiveToken {
    id: String,
    revoked: watch::Sender<bool>,
}

pub struct AuthSession {
    pub client_id: Option<String>,
    pub(crate) revoked: Option<watch::Receiver<bool>>,
}

impl AuthSession {
    pub fn revoked(&self) -> Option<watch::Receiver<bool>> {
        self.revoked.clone()
    }
}

pub(crate) async fn wait_for_revocation(revoked: &mut Option<watch::Receiver<bool>>) {
    match revoked {
        Some(receiver) => {
            if *receiver.borrow() {
                return;
            }
            let _ = receiver.changed().await;
        }
        None => std::future::pending().await,
    }
}

impl ClientAuth {
    pub fn open(data_dir: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        let path = data_dir.join("client-access.sqlite");
        let db = Connection::open(&path)?;
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS invitations (
                 id TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
                 token_hash BLOB NOT NULL UNIQUE,
                 created_at_ms INTEGER NOT NULL,
                 expires_at_ms INTEGER NOT NULL,
                 used_at_ms INTEGER
             );
             CREATE TABLE IF NOT EXISTS clients (
                 id TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
                 token_hash BLOB NOT NULL UNIQUE,
                 paired_at_ms INTEGER NOT NULL,
                 last_seen_ms INTEGER,
                 revoked_at_ms INTEGER
             );",
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }

        let active = {
            let mut statement =
                db.prepare("SELECT id, token_hash FROM clients WHERE revoked_at_ms IS NULL")?;
            let rows = statement.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
            })?;
            let mut active = HashMap::new();
            for row in rows {
                let (id, hash) = row?;
                let (revoked, _) = watch::channel(false);
                active.insert(hex_hash(&hash), ActiveToken { id, revoked });
            }
            active
        };
        Ok(Self {
            inner: Arc::new(AuthInner {
                db: Mutex::new(db),
                active: RwLock::new(active),
            }),
        })
    }

    pub fn issue_invitation(&self, name: &str) -> anyhow::Result<String> {
        let name = normalized_name(name)?;
        let now = now_ms();
        let id = uuid::Uuid::new_v4().to_string();
        let token = fresh_token();
        let hash = hash_token(&token);
        self.inner
            .db
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .execute(
                "INSERT INTO invitations (id, name, token_hash, created_at_ms, expires_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, name, hash.as_slice(), now, now + INVITATION_TTL_MS],
            )?;
        Ok(token)
    }

    pub fn exchange_invitation(
        &self,
        invitation: &str,
        client_name: &str,
    ) -> anyhow::Result<Option<(ClientAccess, String)>> {
        let client_name = normalized_name(client_name)?;
        let now = now_ms();
        let invitation_hash = hash_token(invitation);
        let mut db = self.inner.db.lock().unwrap_or_else(|e| e.into_inner());
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let details = tx
            .query_row(
                "SELECT id FROM invitations
                 WHERE token_hash = ?1 AND used_at_ms IS NULL AND expires_at_ms > ?2",
                params![invitation_hash.as_slice(), now],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        let Some(invitation_id) = details else {
            return Ok(None);
        };
        let changed = tx.execute(
            "UPDATE invitations SET used_at_ms = ?1
             WHERE id = ?2 AND used_at_ms IS NULL AND expires_at_ms > ?1",
            params![now, invitation_id],
        )?;
        if changed != 1 {
            return Ok(None);
        }

        let id = uuid::Uuid::new_v4().to_string();
        let token = fresh_token();
        let hash = hash_token(&token);
        tx.execute(
            "INSERT INTO clients (id, name, token_hash, paired_at_ms)
             VALUES (?1, ?2, ?3, ?4)",
            params![id, client_name, hash.as_slice(), now],
        )?;
        tx.commit()?;

        let (revoked, _) = watch::channel(false);
        self.inner
            .active
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                hex_hash(&hash),
                ActiveToken {
                    id: id.clone(),
                    revoked,
                },
            );
        Ok(Some((
            ClientAccess {
                id,
                name: client_name,
                paired_at_ms: now,
                last_seen_ms: None,
            },
            token,
        )))
    }

    pub fn authorize(&self, token: &str) -> Option<AuthSession> {
        let hash = hash_token(token);
        let key = hex_hash(&hash);
        let active = self
            .inner
            .active
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned()?;
        let updated = match self
            .inner
            .db
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .execute(
                "UPDATE clients SET last_seen_ms = ?1
                 WHERE id = ?2 AND revoked_at_ms IS NULL",
                params![now_ms(), active.id],
            ) {
            Ok(updated) => updated,
            Err(error) => {
                tracing::error!(error = %error, "client activity update failed");
                return None;
            }
        };
        if updated != 1 {
            return None;
        }
        Some(AuthSession {
            client_id: Some(active.id),
            revoked: Some(active.revoked.subscribe()),
        })
    }

    pub fn revoke(&self, id: &str) -> anyhow::Result<bool> {
        let now = now_ms();
        let changed = self
            .inner
            .db
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .execute(
                "UPDATE clients SET revoked_at_ms = ?1
                 WHERE id = ?2 AND revoked_at_ms IS NULL",
                params![now, id],
            )?;
        if changed == 0 {
            return Ok(false);
        }
        let mut active = self.inner.active.write().unwrap_or_else(|e| e.into_inner());
        let key = active
            .iter()
            .find_map(|(key, value)| (value.id == id).then(|| key.clone()));
        if let Some(key) = key
            && let Some(token) = active.remove(&key)
        {
            let _ = token.revoked.send(true);
        }
        Ok(true)
    }

    pub fn list_clients(&self) -> anyhow::Result<Vec<ClientAccess>> {
        let db = self.inner.db.lock().unwrap_or_else(|e| e.into_inner());
        let mut statement = db.prepare(
            "SELECT id, name, paired_at_ms, last_seen_ms FROM clients
             WHERE revoked_at_ms IS NULL ORDER BY paired_at_ms",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(ClientAccess {
                id: row.get(0)?,
                name: row.get(1)?,
                paired_at_ms: row.get(2)?,
                last_seen_ms: row.get(3)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }
}

fn normalized_name(name: &str) -> anyhow::Result<String> {
    let name = name.trim();
    if name.is_empty() || name.len() > 128 {
        anyhow::bail!("client name must contain 1-128 characters");
    }
    Ok(name.to_string())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn fresh_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

fn hash_token(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

fn hex_hash(hash: &[u8]) -> String {
    use std::fmt::Write as _;
    hash.iter()
        .fold(String::with_capacity(hash.len() * 2), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invitation_is_single_use_and_revocation_is_isolated() {
        let dir = tempfile::tempdir().unwrap();
        let auth = ClientAuth::open(dir.path()).unwrap();

        let invite_a = auth.issue_invitation("Laptop").unwrap();
        let invite_b = auth.issue_invitation("Tablet").unwrap();
        let (client_a, token_a) = auth
            .exchange_invitation(&invite_a, "laptop-01")
            .unwrap()
            .unwrap();
        let (client_b, token_b) = auth
            .exchange_invitation(&invite_b, "tablet-01")
            .unwrap()
            .unwrap();

        assert!(
            auth.exchange_invitation(&invite_a, "replay")
                .unwrap()
                .is_none()
        );
        let session_a = auth.authorize(&token_a).unwrap();
        let session_b = auth.authorize(&token_b).unwrap();
        let mut revoked_a = session_a.revoked().unwrap();
        let mut revoked_b = session_b.revoked().unwrap();

        assert!(auth.revoke(&client_a.id).unwrap());
        assert_eq!(*revoked_a.borrow_and_update(), true);
        assert!(!*revoked_b.borrow_and_update());
        assert!(auth.authorize(&token_a).is_none());
        assert_eq!(
            auth.authorize(&token_b).unwrap().client_id.as_deref(),
            Some(client_b.id.as_str())
        );
        assert!(!auth.revoke(&client_a.id).unwrap());
    }

    #[test]
    fn access_database_does_not_store_plaintext_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let auth = ClientAuth::open(dir.path()).unwrap();
        let invite = auth.issue_invitation("Laptop").unwrap();
        let (_, client_token) = auth
            .exchange_invitation(&invite, "laptop-01")
            .unwrap()
            .unwrap();
        let bytes = std::fs::read(dir.path().join("client-access.sqlite")).unwrap();
        let data = String::from_utf8_lossy(&bytes);
        assert!(!data.contains(&invite));
        assert!(!data.contains(&client_token));
    }

    #[test]
    fn expired_invitations_cannot_be_redeemed() {
        let dir = tempfile::tempdir().unwrap();
        let auth = ClientAuth::open(dir.path()).unwrap();
        let invitation = auth.issue_invitation("Laptop").unwrap();
        auth.inner
            .db
            .lock()
            .unwrap()
            .execute("UPDATE invitations SET expires_at_ms = 0", [])
            .unwrap();

        assert!(
            auth.exchange_invitation(&invitation, "laptop-01")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn names_are_validated_without_echoing_secrets() {
        assert!(normalized_name("  laptop  ").unwrap() == "laptop");
        assert!(normalized_name("  ").is_err());
        assert!(normalized_name(&"x".repeat(129)).is_err());
    }
}
