//! Coffre d'identifiants local et chiffré (inspiré du modèle openbot, réécrit).
//!
//! Un fichier `{data_dir}/vault/vault.json` contient une enveloppe
//! `{version, record}` où `record` est le JSON des items chiffré en
//! AES-256-GCM (nonce aléatoire concaténé). La clé maître de 32 octets vit
//! dans le trousseau OS via `keyring` — jamais dans le fichier, jamais dans
//! les logs. Le fichier est réécrit atomiquement (tmp + rename) et le
//! répertoire est en 0700.
//!
//! Surface volontairement réduite par rapport à openbot : des **logins**
//! (site, identifiant, mot de passe, notes) avec une règle d'autofill
//! `site`/`exact`/`never`. Pas de cartes, de contacts ni de clés API pour
//! l'instant — le navigateur n'a besoin que des logins.
//!
//! Règle de sécurité : les listes exposées aux agents et à l'UI sont des
//! métadonnées (`VaultLoginMeta`, sans secret). Le mot de passe ne sort que
//! par [`VaultStore::secret_for`], qui re-vérifie que l'origine demandée
//! correspond au site enregistré — un agent ne peut pas aspirer le mot de
//! passe d'un autre domaine.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

const VAULT_DIR: &str = "vault";
const VAULT_FILE: &str = "vault.json";
const KEYRING_SERVICE: &str = "dev.komet.vault";
const KEYRING_ACCOUNT: &str = "master-key";
const NONCE_LEN: usize = 12;
const MAX_RECORD_BYTES: u64 = 4 * 1024 * 1024;

/// État du coffre, remonté tel quel à l'UI (bannière Settings → Vault).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VaultStatus {
    /// Clé disponible et fichier lisible (ou absent = coffre vide).
    Ready,
    /// Le trousseau OS n'a pas répondu : aucune crypto possible.
    Unavailable,
    /// Le fichier existe mais ne se déchiffre pas (autre machine, clé perdue).
    /// Seul l'utilisateur décide d'un éventuel reset — jamais automatique.
    Unreadable,
}

/// Portée d'autofill d'un login (concept openbot `VaultAutofill`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VaultAutofill {
    /// Sous-domaines inclus : `app.example.com` remplit `example.com`.
    #[default]
    Site,
    /// Hôte exact seulement (port ignoré, sous-domaines exclus).
    Exact,
    /// Jamais proposé : conservé pour un usage explicite uniquement.
    Never,
}

/// Login persisté (chiffré au repos). `password` n'est jamais listé.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultLogin {
    pub id: String,
    /// URL ou nom de domaine saisi par l'utilisateur.
    pub website: String,
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub autofill: VaultAutofill,
    pub created_at: String,
    pub updated_at: String,
}

/// Vue publique d'un login : métadonnées seules, aucun secret.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultLoginMeta {
    pub id: String,
    pub website: String,
    pub username: String,
    pub notes: String,
    pub autofill: VaultAutofill,
    pub created_at: String,
    pub updated_at: String,
}

impl VaultLogin {
    fn meta(&self) -> VaultLoginMeta {
        VaultLoginMeta {
            id: self.id.clone(),
            website: self.website.clone(),
            username: self.username.clone(),
            notes: self.notes.clone(),
            autofill: self.autofill,
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
        }
    }
}

/// Secret renvoyé uniquement par `secret_for` / `reveal`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultLoginSecret {
    pub username: String,
    pub password: String,
}

/// Entrée de création/mise à jour depuis l'UI ou un agent.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultLoginInput {
    /// `None`/absent = création ; `Some(id)` = mise à jour du mot de passe
    /// optionnellement remplacé.
    #[serde(default)]
    pub id: Option<String>,
    pub website: String,
    pub username: String,
    /// Requis à la création ; ignoré si absent lors d'une mise à jour.
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub autofill: Option<VaultAutofill>,
}

#[derive(Debug, thiserror::Error)]
pub enum VaultError {
    #[error("vault unavailable: OS credential store did not answer")]
    Unavailable,
    #[error("vault unreadable: file cannot be decrypted on this device")]
    Unreadable,
    #[error("vault login not found: {0}")]
    NotFound(String),
    #[error("vault login {0} does not match origin {1}")]
    OriginMismatch(String, String),
    #[error("vault storage error: {0}")]
    Io(#[from] std::io::Error),
    #[error("vault crypto error")]
    Crypto,
    #[error("invalid vault login: {0}")]
    Invalid(String),
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct VaultRecord {
    #[serde(default)]
    logins: Vec<VaultLogin>,
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    version: u32,
    /// base64(AES-256-GCM(nonce || ciphertext)) du JSON `VaultRecord`.
    record: String,
}

/// Store partagé : `Arc<VaultStore>` entre le RPC (UI Settings) et le
/// catalogue MCP (outils agent). Toutes les mutations passent par un mutex —
/// le fichier n'est jamais lu/écrit en concurrence.
pub struct VaultStore {
    path: PathBuf,
    /// `None` quand le trousseau OS n'a pas répondu (`Unavailable`).
    key: Option<LessSafeKey>,
    record: Mutex<VaultRecord>,
    status: VaultStatus,
}

impl std::fmt::Debug for VaultStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaultStore")
            .field("path", &self.path)
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

impl VaultStore {
    /// Ouvre (ou crée) le coffre sous `{data_dir}/vault/`. Ne bloque jamais :
    /// un trousseau muet donne `Unavailable`, un fichier corrompu `Unreadable`.
    pub fn open(data_dir: &Path) -> Self {
        let path = data_dir.join(VAULT_DIR).join(VAULT_FILE);
        let Ok(key_bytes) = vault_key() else {
            return Self {
                path,
                key: None,
                record: Mutex::new(VaultRecord::default()),
                status: VaultStatus::Unavailable,
            };
        };
        // 32 octets → AES-256-GCM, le `expect` ne peut pas échouer.
        let key =
            LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &key_bytes).expect("32-byte AES key"));
        let store = Self {
            path,
            key: Some(key),
            record: Mutex::new(VaultRecord::default()),
            status: VaultStatus::Unavailable,
        };
        let status = store.load();
        Self { status, ..store }
    }

    pub fn status(&self) -> VaultStatus {
        self.status
    }

    fn ready(&self) -> Result<(), VaultError> {
        match self.status {
            VaultStatus::Ready => Ok(()),
            VaultStatus::Unavailable => Err(VaultError::Unavailable),
            VaultStatus::Unreadable => Err(VaultError::Unreadable),
        }
    }

    /// Lit l'enveloppe et déchiffre le record. `Ready` aussi quand le fichier
    /// n'existe pas encore (coffre vide).
    fn load(&self) -> VaultStatus {
        let Ok(meta) = std::fs::metadata(&self.path) else {
            return VaultStatus::Ready;
        };
        if meta.len() > MAX_RECORD_BYTES {
            return VaultStatus::Unreadable;
        }
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return VaultStatus::Unreadable;
        };
        let Ok(envelope) = serde_json::from_str::<Envelope>(&text) else {
            return VaultStatus::Unreadable;
        };
        if envelope.version != 1 {
            return VaultStatus::Unreadable;
        }
        let Ok(blob) = B64.decode(&envelope.record) else {
            return VaultStatus::Unreadable;
        };
        let Some((nonce_bytes, ciphertext)) = blob.split_at_checked(NONCE_LEN) else {
            return VaultStatus::Unreadable;
        };
        let Some(key) = &self.key else {
            return VaultStatus::Unavailable;
        };
        let Ok(nonce) = Nonce::try_assume_unique_for_key(nonce_bytes) else {
            return VaultStatus::Unreadable;
        };
        let mut buf = ciphertext.to_vec();
        let Ok(plaintext) = key.open_in_place(nonce, Aad::empty(), &mut buf) else {
            return VaultStatus::Unreadable;
        };
        // `open_in_place` laisse le tag en queue de buffer : ne parser que le
        // slice retourné (longueur plaintext), pas `buf` entier.
        let plaintext = plaintext.to_vec();
        match serde_json::from_slice::<VaultRecord>(&plaintext) {
            Ok(record) => {
                *self.record.lock().expect("vault poisoned") = record;
                VaultStatus::Ready
            }
            Err(_) => VaultStatus::Unreadable,
        }
    }

    /// Liste les métadonnées, triées par site puis identifiant.
    pub fn list(&self) -> Result<Vec<VaultLoginMeta>, VaultError> {
        self.ready()?;
        let mut items: Vec<VaultLoginMeta> = self
            .record
            .lock()
            .expect("vault poisoned")
            .logins
            .iter()
            .map(VaultLogin::meta)
            .collect();
        items.sort_by(|a, b| {
            a.website
                .to_lowercase()
                .cmp(&b.website.to_lowercase())
                .then(a.username.cmp(&b.username))
        });
        Ok(items)
    }

    /// Logins dont le site correspond à `origin` (URL de la page), triés par
    /// précision de correspondance puis alphabétiquement.
    pub fn logins_for(&self, origin: &str) -> Result<Vec<VaultLoginMeta>, VaultError> {
        self.ready()?;
        let page = match Origin::parse(origin) {
            Some(origin) => origin,
            None => return Ok(Vec::new()),
        };
        let mut scored: Vec<(u8, VaultLoginMeta)> = self
            .record
            .lock()
            .expect("vault poisoned")
            .logins
            .iter()
            .filter_map(|login| {
                let saved = Origin::parse(&login.website)?;
                website_match_rank(saved, login.autofill, &page).map(|rank| (rank, login.meta()))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.website.cmp(&b.1.website)));
        Ok(scored.into_iter().map(|(_, meta)| meta).collect())
    }

    /// Le secret n'est libéré que si `origin` correspond au site enregistré.
    /// C'est le garde-fou qui empêche un agent de lire le mot de passe d'un
    /// domaine sans rapport avec la page visitée.
    pub fn secret_for(
        &self,
        id: &str,
        origin: &str,
    ) -> Result<Option<VaultLoginSecret>, VaultError> {
        self.ready()?;
        let page = match Origin::parse(origin) {
            Some(origin) => origin,
            None => return Ok(None),
        };
        let record = self.record.lock().expect("vault poisoned");
        let Some(login) = record.logins.iter().find(|login| login.id == id) else {
            return Ok(None);
        };
        let Some(saved) = Origin::parse(&login.website) else {
            return Ok(None);
        };
        if website_match_rank(saved, login.autofill, &page).is_none() {
            return Err(VaultError::OriginMismatch(
                login.website.clone(),
                origin.to_owned(),
            ));
        }
        Ok(Some(VaultLoginSecret {
            username: login.username.clone(),
            password: login.password.clone(),
        }))
    }

    /// Révélation explicite pour l'UI Settings (l'utilisateur regarde son
    /// propre coffre — pas de vérification d'origine).
    pub fn reveal(&self, id: &str) -> Result<VaultLoginSecret, VaultError> {
        self.ready()?;
        let record = self.record.lock().expect("vault poisoned");
        let login = record
            .logins
            .iter()
            .find(|login| login.id == id)
            .ok_or_else(|| VaultError::NotFound(id.to_owned()))?;
        Ok(VaultLoginSecret {
            username: login.username.clone(),
            password: login.password.clone(),
        })
    }

    /// Crée ou met à jour un login. `id` présent = mise à jour (le mot de
    /// passe n'est remplacé que s'il est fourni).
    pub fn save_login(&self, input: VaultLoginInput) -> Result<VaultLoginMeta, VaultError> {
        self.ready()?;
        let website = normalize_website(&input.website)
            .ok_or_else(|| VaultError::Invalid("website must be a domain or http(s) URL".into()))?;
        if input.username.trim().is_empty() {
            return Err(VaultError::Invalid("username is required".into()));
        }
        let autofill = input.autofill.unwrap_or_default();
        let now = chrono::Utc::now().to_rfc3339();
        let mut record = self.record.lock().expect("vault poisoned");
        let meta = if let Some(id) = input.id.as_deref() {
            let login = record
                .logins
                .iter_mut()
                .find(|login| login.id == id)
                .ok_or_else(|| VaultError::NotFound(id.to_owned()))?;
            login.website = website;
            login.username = input.username.trim().to_owned();
            if let Some(password) = input.password {
                if password.is_empty() {
                    return Err(VaultError::Invalid("password cannot be empty".into()));
                }
                login.password = password;
            }
            login.notes = input.notes.unwrap_or_default();
            login.autofill = autofill;
            login.updated_at = now;
            login.meta()
        } else {
            let password = input
                .password
                .filter(|password| !password.is_empty())
                .ok_or_else(|| VaultError::Invalid("password is required".into()))?;
            let login = VaultLogin {
                id: uuid::Uuid::new_v4().to_string(),
                website,
                username: input.username.trim().to_owned(),
                password,
                notes: input.notes.unwrap_or_default(),
                autofill,
                created_at: now.clone(),
                updated_at: now,
            };
            let meta = login.meta();
            record.logins.push(login);
            meta
        };
        self.persist(&record)?;
        Ok(meta)
    }

    pub fn delete_login(&self, id: &str) -> Result<bool, VaultError> {
        self.ready()?;
        let mut record = self.record.lock().expect("vault poisoned");
        let before = record.logins.len();
        record.logins.retain(|login| login.id != id);
        if record.logins.len() == before {
            return Ok(false);
        }
        self.persist(&record)?;
        Ok(true)
    }

    /// Réécrit l'enveloppe complète (le record est petit — pas de delta).
    fn persist(&self, record: &VaultRecord) -> Result<(), VaultError> {
        let plaintext = serde_json::to_vec(record).map_err(|_| VaultError::Crypto)?;
        let mut nonce_bytes = [0u8; NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce_bytes)
            .map_err(|_| VaultError::Crypto)?;
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let mut in_out = plaintext;
        let Some(key) = &self.key else {
            return Err(VaultError::Unavailable);
        };
        key.seal_in_place_append_tag(nonce, Aad::empty(), &mut in_out)
            .map_err(|_| VaultError::Crypto)?;
        let mut blob = nonce_bytes.to_vec();
        blob.extend_from_slice(&in_out);
        let envelope = Envelope {
            version: 1,
            record: B64.encode(&blob),
        };
        let text = serde_json::to_string(&envelope).map_err(|_| VaultError::Crypto)?;
        if let Some(dir) = self.path.parent() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::create_dir_all(dir)?;
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
            }
            #[cfg(not(unix))]
            std::fs::create_dir_all(dir)?;
        }
        // tmp + rename : un crash ne laisse jamais une enveloppe à moitié écrite.
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, text)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

/// Clé maître : lue du trousseau OS, générée et stockée au premier usage.
fn vault_key() -> Result<[u8; 32], ()> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_ACCOUNT).map_err(|_| ())?;
    match entry.get_password() {
        Ok(encoded) => B64
            .decode(encoded.trim())
            .ok()
            .and_then(|bytes| <[u8; 32]>::try_from(bytes.as_slice()).ok())
            .ok_or(()),
        Err(keyring::Error::NoEntry) => {
            let mut key = [0u8; 32];
            SystemRandom::new().fill(&mut key).map_err(|_| ())?;
            entry.set_password(&B64.encode(key)).map_err(|_| ())?;
            Ok(key)
        }
        Err(_) => Err(()),
    }
}

// ---------------------------------------------------------------------------
// Correspondance site ↔ origine (concept openbot `websiteMatchesOrigin`)
// ---------------------------------------------------------------------------

/// `scheme://hôte[:port]` normalisé — parsé à la main (pas de crate `url`
/// dans le workspace) avec les cas qui comptent : userinfo, IPv6, port
/// non-défaut, chemin ignorés.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Origin {
    /// `host` minuscule sans userinfo ; IPv6 entre crochets conservées.
    host: String,
    port: Option<u16>,
    secure: bool,
}

impl Origin {
    /// Accepte `https://user@hote:port/chemin`, `http://…` et les domaines nus
    /// (`example.com`, `example.com:8443`) traités en https implicite.
    fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        // Domaine nu (`example.com`, `example.com:8080/x`) = https implicite ;
        // l'autorité (hôte + port) est de toute façon re-découpée plus bas.
        let (scheme, rest) = match raw.split_once("://") {
            Some((scheme, rest)) => (scheme.to_ascii_lowercase(), rest),
            None => ("https".to_owned(), raw),
        };
        let secure = match scheme.as_str() {
            "https" | "wss" => true,
            "http" | "ws" => false,
            _ => return None,
        };
        // Autorité = jusqu'au premier `/`, `?` ou `#`.
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        // userinfo@hôte
        let hostport = authority.rsplit('@').next().unwrap_or("");
        if hostport.is_empty() {
            return None;
        }
        // IPv6 littéral entre crochets.
        let (host, port) = if let Some(inner) = hostport.strip_prefix('[') {
            let (addr, tail) = inner.split_once(']')?;
            let port = tail.strip_prefix(':').and_then(|p| p.parse::<u16>().ok());
            (format!("[{addr}]"), port)
        } else {
            match hostport.rsplit_once(':') {
                Some((host, port))
                    if !host.is_empty()
                        && !port.is_empty()
                        && port.chars().all(|c| c.is_ascii_digit()) =>
                {
                    (host.to_owned(), port.parse::<u16>().ok())
                }
                _ => (hostport.to_owned(), None),
            }
        };
        let host = host.to_lowercase();
        if host.is_empty()
            || host.contains(char::is_whitespace)
            || !(host.contains('.') || host == "localhost" || host.starts_with('['))
        {
            return None;
        }
        // Port par défaut → None (équivalence http://x:80 et http://x).
        let port = port.filter(|port| !(*port == 80 && !secure) && !(*port == 443 && secure));
        Some(Self { host, port, secure })
    }
}

/// Domaine « site » : les deux derniers labels, avec une courte liste de
/// suffixes seconds niveaux courants (`co.uk`, `com.au`…). Heuristique
/// assumée — `tldts` n'est pas dans le workspace ; `shortcut:` suffisant tant
/// que les sites exotiques restent rares, à remplacer par une vraie liste
/// PSL si un faux positif apparaît.
fn site_key(host: &str) -> String {
    const SECOND_LEVEL: &[&str] = &[
        "co.uk", "org.uk", "ac.uk", "gov.uk", "com.au", "net.au", "org.au", "co.jp", "or.jp",
        "ne.jp", "com.br", "com.cn", "com.mx", "co.in", "co.kr", "com.tr", "com.sg", "com.hk",
        "co.nz", "co.za", "com.ar",
    ];
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() <= 2 {
        return host.to_owned();
    }
    let tail2 = labels[labels.len() - 2..].join(".");
    if SECOND_LEVEL.contains(&tail2.as_str()) {
        // « app.example.co.uk » → site = example.co.uk
        return labels[labels.len() - 3..].join(".");
    }
    labels[labels.len() - 2..].join(".")
}

/// Rang de correspondance : `None` = pas de match. Plus le rang est haut,
/// plus la correspondance est précise (hôte+port > hôte > site).
fn website_match_rank(saved: Origin, autofill: VaultAutofill, page: &Origin) -> Option<u8> {
    if autofill == VaultAutofill::Never {
        return None;
    }
    // Un login http ne remplit jamais une page https (et inversement : http
    // peut être légitime pour un site http-only, on l'autorise).
    if page.secure && !saved.secure {
        // https page ← login enregistré en http : refusé (openbot idem :
        // un site http ne doit pas recevoir le mot de passe d'une page TLS).
        return None;
    }
    let same_host = saved.host == page.host;
    let same_port = saved.port == page.port;
    if same_host && same_port {
        return Some(3);
    }
    if same_host {
        // Même hôte, port différent ou implicite : correspondance forte.
        return Some(2);
    }
    if autofill == VaultAutofill::Site {
        let page_site = site_key(&page.host);
        let saved_site = site_key(&saved.host);
        if page_site == saved_site {
            return Some(1);
        }
    }
    None
}

/// Normalise la saisie utilisateur : « example.com » → « https://example.com ».
fn normalize_website(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("https://{trimmed}")
    };
    Origin::parse(&candidate).map(|_| candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("komet-vault-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn login(website: &str, autofill: VaultAutofill) -> VaultLoginInput {
        VaultLoginInput {
            id: None,
            website: website.into(),
            username: "me".into(),
            password: Some("s3cret".into()),
            notes: None,
            autofill: Some(autofill),
        }
    }

    #[test]
    fn roundtrip_persists_across_reopen() {
        let dir = temp_dir();
        let store = VaultStore::open(&dir);
        // La clé peut être indisponible en CI sans trousseau : on teste le
        // chemin logique quand elle l'est.
        if store.status() != VaultStatus::Ready {
            return;
        }
        let meta = store
            .save_login(login("github.com", VaultAutofill::Site))
            .unwrap();
        assert_eq!(meta.username, "me");
        let reopened = VaultStore::open(&dir);
        let metas = reopened.list().unwrap();
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].id, meta.id);
        // Le fichier ne contient jamais le mot de passe en clair.
        let raw = std::fs::read_to_string(dir.join(VAULT_DIR).join(VAULT_FILE)).unwrap();
        assert!(!raw.contains("s3cret"));
        assert!(!raw.contains("me\""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn secret_for_requires_an_origin_match() {
        let dir = temp_dir();
        let store = VaultStore::open(&dir);
        if store.status() != VaultStatus::Ready {
            return;
        }
        let meta = store
            .save_login(login("github.com", VaultAutofill::Site))
            .unwrap();
        let secret = store
            .secret_for(&meta.id, "https://github.com/login")
            .unwrap()
            .unwrap();
        assert_eq!(secret.password, "s3cret");
        // Sous-domaine couvert par « site ».
        assert!(
            store
                .secret_for(&meta.id, "https://gist.github.com/")
                .is_ok()
        );
        // Domaine étranger refusé.
        assert!(matches!(
            store.secret_for(&meta.id, "https://evil.example.com/"),
            Err(VaultError::OriginMismatch(_, _))
        ));
        // Id inconnu → None, pas d'erreur.
        assert!(
            store
                .secret_for("nope", "https://github.com/")
                .unwrap()
                .is_none()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn match_ranks_exact_above_site() {
        let page = Origin::parse("https://app.example.com:8443/x").unwrap();
        let site = Origin::parse("https://example.com").unwrap();
        assert_eq!(
            website_match_rank(site.clone(), VaultAutofill::Site, &page),
            Some(1)
        );
        assert_eq!(
            website_match_rank(site.clone(), VaultAutofill::Exact, &page),
            None
        );
        let exact = Origin::parse("https://app.example.com").unwrap();
        // port différent → hôte égal mais rang moindre
        assert_eq!(
            website_match_rank(exact, VaultAutofill::Site, &page),
            Some(2)
        );
        let never = Origin::parse("https://app.example.com").unwrap();
        assert_eq!(website_match_rank(never, VaultAutofill::Never, &page), None);
        // https page ← login http refusé
        let http = Origin::parse("http://app.example.com").unwrap();
        assert_eq!(website_match_rank(http, VaultAutofill::Site, &page), None);
    }

    #[test]
    fn second_level_suffixes_keep_their_parent_domain() {
        assert_eq!(site_key("example.co.uk"), "example.co.uk");
        assert_eq!(site_key("app.example.co.uk"), "example.co.uk");
        assert_eq!(site_key("github.com"), "github.com");
        assert_eq!(site_key("gist.github.com"), "github.com");
    }

    #[test]
    fn bare_domains_and_userinfo_parse() {
        let a = Origin::parse("example.com").unwrap();
        assert_eq!(a.host, "example.com");
        assert!(a.secure);
        let b = Origin::parse("https://user:pw@example.com:8443/p?q=1").unwrap();
        assert_eq!(b.host, "example.com");
        assert_eq!(b.port, Some(8443));
        let c = Origin::parse("http://example.com:80").unwrap();
        assert_eq!(c.port, None);
        assert!(Origin::parse("notaurl").is_none());
        assert!(Origin::parse("ftp://example.com").is_none());
    }
}
