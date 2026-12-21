use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::ElementContext;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct AnnotationDraft {
    pub id: u64,
    pub context: ElementContext,
    #[serde(default)]
    pub selected: bool,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct StoredDrafts {
    #[serde(default)]
    pages: BTreeMap<String, Vec<AnnotationDraft>>,
}

pub(super) struct AnnotationDraftStore {
    path: PathBuf,
    stored: StoredDrafts,
}

pub(super) fn take_selected(drafts: &mut Vec<AnnotationDraft>) -> Vec<AnnotationDraft> {
    let mut selected = Vec::new();
    drafts.retain(|draft| {
        if draft.selected {
            selected.push(draft.clone());
            false
        } else {
            true
        }
    });
    selected
}

impl AnnotationDraftStore {
    pub fn load(data_dir: &Path) -> std::io::Result<Self> {
        let path = data_dir.join("browser").join("annotation-drafts.json");
        let stored = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(std::io::Error::other)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => StoredDrafts::default(),
            Err(error) => return Err(error),
        };
        Ok(Self { path, stored })
    }

    pub fn drafts(&self, page: &str) -> Vec<AnnotationDraft> {
        self.stored.pages.get(page).cloned().unwrap_or_default()
    }

    pub fn save_page(&mut self, page: &str, drafts: &[AnnotationDraft]) -> std::io::Result<()> {
        let mut stored = self.stored.clone();
        if drafts.is_empty() {
            stored.pages.remove(page);
        } else {
            stored.pages.insert(page.to_owned(), drafts.to_vec());
        }
        let Some(parent) = self.path.parent() else {
            return Ok(());
        };
        fs::create_dir_all(parent)?;
        let bytes = serde_json::to_vec_pretty(&stored).map_err(std::io::Error::other)?;
        let temp_path = self.path.with_extension("json.tmp");
        fs::write(&temp_path, bytes)?;
        fs::rename(temp_path, &self.path)?;
        self.stored = stored;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drafts_are_persisted_per_page_and_transfers_remove_only_selected_ids() {
        let root = std::env::current_dir()
            .expect("project directory")
            .join("target")
            .join(format!("annotation-store-{}", uuid::Uuid::new_v4()));
        let page = "https://example.test/page";
        let drafts = vec![
            AnnotationDraft {
                id: 1,
                context: ElementContext {
                    comment: "first".into(),
                    ..ElementContext::default()
                },
                selected: true,
            },
            AnnotationDraft {
                id: 2,
                context: ElementContext {
                    comment: "second".into(),
                    ..ElementContext::default()
                },
                selected: false,
            },
        ];
        let mut store = AnnotationDraftStore::load(&root).unwrap();
        store.save_page(page, &drafts).unwrap();
        let mut restored = AnnotationDraftStore::load(&root).unwrap();
        let mut page_drafts = restored.drafts(page);
        assert_eq!(page_drafts.len(), 2);
        let transferred = take_selected(&mut page_drafts);
        assert_eq!(transferred.len(), 1);
        assert_eq!(transferred[0].context.comment, "first");
        restored.save_page(page, &page_drafts).unwrap();
        let persisted = AnnotationDraftStore::load(&root).unwrap().drafts(page);
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].context.comment, "second");
        assert!(
            AnnotationDraftStore::load(&root)
                .unwrap()
                .drafts("https://example.test/other")
                .is_empty()
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn failed_persistence_does_not_change_the_in_memory_store() {
        let root =
            std::env::temp_dir().join(format!("annotation-store-blocked-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let mut store = AnnotationDraftStore::load(&root).unwrap();
        let draft = AnnotationDraft {
            id: 1,
            context: ElementContext::default(),
            selected: false,
        };
        store
            .save_page("https://example.test", std::slice::from_ref(&draft))
            .unwrap();
        fs::remove_dir_all(root.join("browser")).unwrap();
        fs::write(root.join("browser"), b"not a directory").unwrap();

        assert!(store.save_page("https://example.test", &[]).is_err());
        assert_eq!(store.drafts("https://example.test").len(), 1);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn corrupt_draft_storage_is_reported_instead_of_overwritten() {
        let root =
            std::env::temp_dir().join(format!("annotation-store-corrupt-{}", uuid::Uuid::new_v4()));
        let directory = root.join("browser");
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("annotation-drafts.json");
        fs::write(&path, b"{").unwrap();

        assert!(AnnotationDraftStore::load(&root).is_err());
        assert_eq!(fs::read(path).unwrap(), b"{");
        fs::remove_dir_all(root).unwrap();
    }
}
