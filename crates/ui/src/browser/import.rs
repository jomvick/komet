//! Import explicite de l'historique et des cookies des profils Chrome/Firefox.
//!
//! Les bases source sont ouvertes en lecture seule. Les cookies Firefox sont
//! lisibles dans `cookies.sqlite`; Chromium chiffre généralement leur valeur
//! avec le trousseau de l'OS, donc seules ses valeurs déjà en clair sont
//! importées. Aucun profil source n'est modifié.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

use super::history::{HistoryEntry, is_recordable_url};

const MAX_IMPORTED_HISTORY: usize = 20_000;
const MAX_IMPORTED_COOKIES: usize = 10_000;
const WEBKIT_EPOCH_MS: i64 = 11_644_473_600_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserSource {
    pub id: String,
    pub label: String,
    history_db: PathBuf,
    cookie_db: Option<PathBuf>,
    kind: SourceKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceKind {
    Chromium,
    Firefox,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedCookie {
    pub domain: String,
    pub name: String,
    pub value: String,
    pub path: String,
    pub expires: Option<i64>,
    pub secure: bool,
    pub http_only: bool,
    pub same_site: Option<&'static str>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportResult {
    pub history: Vec<HistoryEntry>,
    pub cookies: Vec<ImportedCookie>,
    pub skipped_encrypted_cookies: usize,
}

pub fn available_sources() -> Vec<BrowserSource> {
    let mut sources = Vec::new();
    for (name, root) in chromium_roots() {
        if !root.is_dir() {
            continue;
        }
        for profile in chromium_profiles(&root) {
            let history_db = profile.join("History");
            if !history_db.is_file() {
                continue;
            }
            let cookie_db = [profile.join("Network/Cookies"), profile.join("Cookies")]
                .into_iter()
                .find(|path| path.is_file());
            let profile_name = profile
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("Default");
            sources.push(BrowserSource {
                id: format!("chromium:{name}:{profile_name}"),
                label: format!("{name} · {profile_name}"),
                history_db,
                cookie_db,
                kind: SourceKind::Chromium,
            });
        }
    }
    for profile in firefox_profiles() {
        let history_db = profile.join("places.sqlite");
        if !history_db.is_file() {
            continue;
        }
        let cookie_db = profile.join("cookies.sqlite");
        let name = profile
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("Firefox");
        sources.push(BrowserSource {
            id: format!("firefox:{name}"),
            label: format!("Firefox · {name}"),
            history_db,
            cookie_db: cookie_db.is_file().then_some(cookie_db),
            kind: SourceKind::Firefox,
        });
    }
    sources.sort_by(|a, b| a.label.cmp(&b.label));
    sources
}

pub fn import_source(id: &str) -> Result<ImportResult, String> {
    let source = available_sources()
        .into_iter()
        .find(|source| source.id == id)
        .ok_or_else(|| "Ce profil de navigateur n'est plus disponible.".to_owned())?;
    import_profile(&source)
}

pub fn import_profile(source: &BrowserSource) -> Result<ImportResult, String> {
    let history = match source.kind {
        SourceKind::Chromium => import_chromium_history(&source.history_db)?,
        SourceKind::Firefox => import_firefox_history(&source.history_db)?,
    };
    let (cookies, skipped_encrypted_cookies) = match (&source.kind, &source.cookie_db) {
        (SourceKind::Chromium, Some(path)) => import_chromium_cookies(path)?,
        (SourceKind::Firefox, Some(path)) => (import_firefox_cookies(path)?, 0),
        (_, None) => (Vec::new(), 0),
    };
    Ok(ImportResult {
        history,
        cookies,
        skipped_encrypted_cookies,
    })
}

fn with_snapshot<T>(
    path: &Path,
    read: impl FnOnce(&Path) -> Result<T, String>,
) -> Result<T, String> {
    // SQLite may try to create a rollback journal beside the database even
    // when the main database is read-only. Copy only the selected store to a
    // private temporary directory so the source profile remains untouched.
    let temp = tempfile::Builder::new()
        .prefix("komet-browser-import-")
        .tempdir()
        .map_err(|error| error.to_string())?;
    let snapshot = temp.path().join("source.sqlite");
    std::fs::copy(path, &snapshot).map_err(|error| {
        format!(
            "Impossible de préparer la lecture de {} : {error}",
            path.display()
        )
    })?;
    for suffix in ["-wal", "-shm"] {
        let sidecar = PathBuf::from(format!("{}{suffix}", path.display()));
        if sidecar.is_file() {
            let dest = PathBuf::from(format!("{}{suffix}", snapshot.display()));
            std::fs::copy(&sidecar, &dest).map_err(|error| {
                format!(
                    "Impossible de lire le journal SQLite {} : {error}",
                    sidecar.display()
                )
            })?;
        }
    }
    read(&snapshot)
}

fn open_read_only(path: &Path) -> Result<Connection, String> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("Impossible de lire {} : {error}", path.display()))?;
    connection
        .busy_timeout(std::time::Duration::from_secs(2))
        .map_err(|error| error.to_string())?;
    Ok(connection)
}

fn import_chromium_history(path: &Path) -> Result<Vec<HistoryEntry>, String> {
    with_snapshot(path, |snapshot| {
        let connection = open_read_only(snapshot)?;
        let mut statement = connection
            .prepare(
                "SELECT url, COALESCE(title, ''), last_visit_time, visit_count \
                 FROM urls WHERE hidden = 0 ORDER BY last_visit_time DESC LIMIT ?1",
            )
            .map_err(|error| format!("Historique Chromium illisible : {error}"))?;
        let rows = statement
            .query_map([MAX_IMPORTED_HISTORY as i64], |row| {
                let url: String = row.get(0)?;
                let title: String = row.get(1)?;
                let webkit_time: i64 = row.get(2)?;
                let visit_count: i64 = row.get(3)?;
                Ok(HistoryEntry {
                    url,
                    title,
                    last_visit: webkit_time / 1_000 - WEBKIT_EPOCH_MS,
                    visit_count: visit_count.clamp(1, u32::MAX as i64) as u32,
                })
            })
            .map_err(|error| error.to_string())?;
        let mut entries = Vec::new();
        for row in rows {
            let entry = row.map_err(|error| error.to_string())?;
            if is_recordable_url(&entry.url) {
                entries.push(entry);
            }
        }
        Ok(entries)
    })
}

fn import_firefox_history(path: &Path) -> Result<Vec<HistoryEntry>, String> {
    with_snapshot(path, |snapshot| {
        let connection = open_read_only(snapshot)?;
        let mut statement = connection
            .prepare(
                "SELECT url, COALESCE(title, ''), last_visit_date, visit_count \
                 FROM moz_places WHERE last_visit_date IS NOT NULL AND visit_count > 0 \
                 ORDER BY last_visit_date DESC LIMIT ?1",
            )
            .map_err(|error| format!("Historique Firefox illisible : {error}"))?;
        let rows = statement
            .query_map([MAX_IMPORTED_HISTORY as i64], |row| {
                let url: String = row.get(0)?;
                let title: String = row.get(1)?;
                let visit_time: i64 = row.get(2)?;
                let visit_count: i64 = row.get(3)?;
                Ok(HistoryEntry {
                    url,
                    title,
                    last_visit: visit_time / 1_000,
                    visit_count: visit_count.clamp(1, u32::MAX as i64) as u32,
                })
            })
            .map_err(|error| error.to_string())?;
        let mut entries = Vec::new();
        for row in rows {
            let entry = row.map_err(|error| error.to_string())?;
            if is_recordable_url(&entry.url) {
                entries.push(entry);
            }
        }
        Ok(entries)
    })
}

fn import_firefox_cookies(path: &Path) -> Result<Vec<ImportedCookie>, String> {
    with_snapshot(path, |snapshot| {
        let connection = open_read_only(snapshot)?;
        let mut statement = connection
            .prepare(
                "SELECT host, name, value, path, expiry, isSecure, isHttpOnly, sameSite \
                 FROM moz_cookies WHERE name IS NOT NULL ORDER BY lastAccessed DESC LIMIT ?1",
            )
            .map_err(|error| format!("Cookies Firefox illisibles : {error}"))?;
        let rows = statement
            .query_map([MAX_IMPORTED_COOKIES as i64], |row| {
                let same_site: i64 = row.get(7)?;
                let expires: i64 = row.get(4)?;
                Ok(ImportedCookie {
                    domain: row.get(0)?,
                    name: row.get(1)?,
                    value: row.get(2)?,
                    path: row.get(3)?,
                    expires: (expires > 0).then_some(expires),
                    secure: row.get::<_, i64>(5)? != 0,
                    http_only: row.get::<_, i64>(6)? != 0,
                    same_site: match same_site {
                        1 => Some("Lax"),
                        2 => Some("Strict"),
                        _ => None,
                    },
                })
            })
            .map_err(|error| error.to_string())?;
        rows.map(|row| row.map_err(|error| error.to_string()))
            .take(MAX_IMPORTED_COOKIES)
            .collect()
    })
}

fn import_chromium_cookies(path: &Path) -> Result<(Vec<ImportedCookie>, usize), String> {
    with_snapshot(path, |snapshot| {
        let connection = open_read_only(snapshot)?;
        let mut statement = connection
            .prepare(
                "SELECT host_key, name, value, path, expires_utc, is_secure, is_httponly, \
                 samesite, encrypted_value FROM cookies WHERE name IS NOT NULL \
                 ORDER BY last_access_utc DESC LIMIT ?1",
            )
            .map_err(|error| format!("Cookies Chromium illisibles : {error}"))?;
        let rows = statement
            .query_map([MAX_IMPORTED_COOKIES as i64], |row| {
                let webkit_time: i64 = row.get(4)?;
                let same_site: i64 = row.get(7)?;
                let encrypted: Vec<u8> = row.get(8)?;
                Ok((
                    ImportedCookie {
                        domain: row.get(0)?,
                        name: row.get(1)?,
                        value: row.get(2)?,
                        path: row.get(3)?,
                        expires: (webkit_time > 0)
                            .then_some(webkit_time / 1_000_000 - WEBKIT_EPOCH_MS / 1_000),
                        secure: row.get::<_, i64>(5)? != 0,
                        http_only: row.get::<_, i64>(6)? != 0,
                        same_site: match same_site {
                            1 => Some("None"),
                            2 => Some("Strict"),
                            _ => None,
                        },
                    },
                    row.get::<_, String>(2)?.is_empty() && !encrypted.is_empty(),
                ))
            })
            .map_err(|error| format!("Cookies Chromium illisibles : {error}"))?;
        let mut cookies = Vec::new();
        let mut skipped = 0;
        for row in rows {
            let (cookie, encrypted) = row.map_err(|error| error.to_string())?;
            if encrypted {
                skipped += 1;
            } else if !cookie.name.is_empty() {
                cookies.push(cookie);
            }
        }
        Ok((cookies, skipped))
    })
}

fn chromium_roots() -> Vec<(&'static str, PathBuf)> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    #[cfg(target_os = "linux")]
    let roots = vec![
        ("Google Chrome", home.join(".config/google-chrome")),
        (
            "Google Chrome (Flatpak)",
            home.join(".var/app/com.google.Chrome/config/google-chrome"),
        ),
    ];
    #[cfg(target_os = "macos")]
    let roots = vec![(
        "Google Chrome",
        home.join("Library/Application Support/Google/Chrome"),
    )];
    #[cfg(target_os = "windows")]
    let roots = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|local| vec![("Google Chrome", local.join("Google/Chrome/User Data"))])
        .unwrap_or_default();
    roots
}

fn chromium_profiles(root: &Path) -> Vec<PathBuf> {
    let mut profiles = vec![root.join("Default")];
    if let Ok(entries) = std::fs::read_dir(root) {
        profiles.extend(entries.flatten().map(|entry| entry.path()).filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("Profile "))
                && path.is_dir()
        }));
    }
    profiles
}

fn firefox_profiles() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    #[cfg(target_os = "linux")]
    let roots = vec![home.join(".mozilla/firefox")];
    #[cfg(target_os = "macos")]
    let roots = vec![home.join("Library/Application Support/Firefox")];
    #[cfg(target_os = "windows")]
    let roots = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .map(|roaming| vec![roaming.join("Mozilla/Firefox")])
        .unwrap_or_default();

    roots
        .into_iter()
        .filter(|root| root.is_dir())
        .flat_map(|root| read_firefox_profiles(&root))
        .collect()
}

fn read_firefox_profiles(root: &Path) -> Vec<PathBuf> {
    let Ok(contents) = std::fs::read_to_string(root.join("profiles.ini")) else {
        return Vec::new();
    };
    let mut profiles = Vec::new();
    let mut is_profile = false;
    let mut path = None;
    let mut relative = true;
    let mut flush = |is_profile: bool, path: Option<String>, relative: bool| {
        if is_profile && let Some(path) = path {
            let path = PathBuf::from(path);
            let path = if relative { root.join(path) } else { path };
            if path.is_dir() {
                profiles.push(path);
            }
        }
    };
    for line in contents.lines().map(str::trim) {
        if line.starts_with('[') && line.ends_with(']') {
            flush(is_profile, path.take(), relative);
            is_profile = line.starts_with("[Profile");
            relative = true;
        } else if let Some(value) = line.strip_prefix("Path=") {
            path = Some(value.to_owned());
        } else if let Some(value) = line.strip_prefix("IsRelative=") {
            relative = value == "1";
        }
    }
    flush(is_profile, path, relative);
    profiles
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(name: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        (dir, path)
    }

    #[test]
    fn imports_chromium_history_and_converts_webkit_timestamp() {
        let (_dir, path) = temp_db("History");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE urls(url TEXT, title TEXT, last_visit_time INTEGER, \
                 visit_count INTEGER, hidden INTEGER); \
                 INSERT INTO urls VALUES ('https://example.com', 'Example', \
                 13348540800000000, 4, 0), ('file:///tmp/x', 'Local', 0, 1, 0);",
            )
            .unwrap();
        drop(connection);

        let history = import_chromium_history(&path).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].url, "https://example.com");
        assert_eq!(history[0].title, "Example");
        assert_eq!(history[0].visit_count, 4);
        assert_eq!(history[0].last_visit, 1_704_067_200_000);
    }

    #[test]
    fn imports_firefox_history_and_cookies_without_modifying_source() {
        let (_dir, path) = temp_db("places.sqlite");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE moz_places(url TEXT, title TEXT, last_visit_date INTEGER, visit_count INTEGER); \
                 INSERT INTO moz_places VALUES ('https://mozilla.org', 'Mozilla', 1700000000000000, 2);",
            )
            .unwrap();
        drop(connection);
        let history = import_firefox_history(&path).unwrap();
        assert_eq!(history[0].last_visit, 1_700_000_000_000);
        assert_eq!(history[0].visit_count, 2);

        let cookie_path = path.with_file_name("cookies.sqlite");
        let connection = Connection::open(&cookie_path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE moz_cookies(host TEXT, name TEXT, value TEXT, path TEXT, expiry INTEGER, \
                 isSecure INTEGER, isHttpOnly INTEGER, sameSite INTEGER, lastAccessed INTEGER); \
                 INSERT INTO moz_cookies VALUES ('.mozilla.org', 'session', 'secret', '/', 0, 1, 1, 2, 1);",
            )
            .unwrap();
        drop(connection);
        let cookies = import_firefox_cookies(&cookie_path).unwrap();
        assert_eq!(cookies.len(), 1);
        assert_eq!(cookies[0].domain, ".mozilla.org");
        assert_eq!(cookies[0].value, "secret");
        assert!(cookies[0].secure && cookies[0].http_only);
        assert_eq!(cookies[0].same_site, Some("Strict"));
    }

    #[test]
    fn encrypted_chromium_cookie_is_reported_not_falsely_imported() {
        let (_dir, path) = temp_db("Cookies");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE cookies(host_key TEXT, name TEXT, value TEXT, path TEXT, expires_utc INTEGER, \
                 is_secure INTEGER, is_httponly INTEGER, samesite INTEGER, encrypted_value BLOB, last_access_utc INTEGER); \
                 INSERT INTO cookies VALUES ('.example.com', 'sid', '', '/', 0, 1, 1, 2, x'7631300102', 1);",
            )
            .unwrap();
        drop(connection);
        let (cookies, skipped) = import_chromium_cookies(&path).unwrap();
        assert!(cookies.is_empty());
        assert_eq!(skipped, 1);
    }

    #[test]
    fn reads_firefox_profiles_from_profiles_ini_without_touching_other_sections() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("one")).unwrap();
        std::fs::write(
            dir.path().join("profiles.ini"),
            "[General]\nPath=ignored\n[Profile0]\nName=default\nIsRelative=1\nPath=one\n",
        )
        .unwrap();
        assert_eq!(
            read_firefox_profiles(dir.path()),
            vec![dir.path().join("one")]
        );
    }
}
