//! In-process capabilities for the two-stage artifact preview data paths.
//!
//! Office model tokens and HTML directory grants deliberately have different
//! lifetimes. HTTP routing and response policy remain in `coterm-web`; this
//! module owns only validated model storage and directory-capability state.

use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::Value;
use uuid::Uuid;

const OFFICE_TTL_MS: i64 = 15 * 60 * 1000;
const MAX_OFFICE_MODELS: usize = 24;
const HTML_TTL_MS: i64 = 10 * 60 * 1000;
const MAX_HTML_GRANTS: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OfficePreviewKind {
    Spreadsheet,
    Presentation,
}

#[derive(Default)]
pub struct ArtifactPreviewStore {
    office: Mutex<OfficePreviewCache>,
    html: Mutex<HtmlPreviewGrants>,
}

#[derive(Default)]
struct OfficePreviewCache {
    entries: HashMap<String, OfficePreviewEntry>,
    insertion_order: VecDeque<String>,
}

struct OfficePreviewEntry {
    _project_id: String,
    _path: String,
    kind: OfficePreviewKind,
    model: Value,
    expires_at: i64,
}

#[derive(Default)]
struct HtmlPreviewGrants {
    entries: HashMap<String, HtmlPreviewGrant>,
    insertion_order: VecDeque<String>,
}

struct HtmlPreviewGrant {
    directory: PathBuf,
    expires_at: i64,
}

impl ArtifactPreviewStore {
    pub fn store_office(
        &self,
        project_id: &str,
        path: &str,
        kind: OfficePreviewKind,
        model: Value,
    ) -> String {
        self.store_office_at(project_id, path, kind, model, now_ms())
    }

    fn store_office_at(
        &self,
        project_id: &str,
        path: &str,
        kind: OfficePreviewKind,
        model: Value,
        now: i64,
    ) -> String {
        let mut cache = self.office.lock().expect("office preview cache");
        cache.entries.retain(|_, entry| entry.expires_at > now);
        let OfficePreviewCache {
            entries,
            insertion_order,
        } = &mut *cache;
        evict_oldest(entries, insertion_order, MAX_OFFICE_MODELS);
        let token = Uuid::new_v4().to_string();
        cache.entries.insert(
            token.clone(),
            OfficePreviewEntry {
                _project_id: project_id.to_owned(),
                _path: path.to_owned(),
                kind,
                model,
                expires_at: now + OFFICE_TTL_MS,
            },
        );
        cache.insertion_order.push_back(token.clone());
        token
    }

    /// A live model read is reusable and extends the Office TTL, without
    /// changing its insertion-oldest eviction position.
    pub fn read_office(&self, token: &str, kind: OfficePreviewKind) -> Option<Value> {
        self.read_office_at(token, kind, now_ms())
    }

    fn read_office_at(&self, token: &str, kind: OfficePreviewKind, now: i64) -> Option<Value> {
        let mut cache = self.office.lock().expect("office preview cache");
        let entry = cache.entries.get_mut(token)?;
        // Like the TypeScript map, an expired token does not refresh or get
        // removed until a later insertion performs a sweep.
        if entry.expires_at <= now || entry.kind != kind {
            return None;
        }
        entry.expires_at = now + OFFICE_TTL_MS;
        Some(entry.model.clone())
    }

    /// The parent directory must already have passed the shared path policy.
    pub fn mint_html_grant(&self, directory: PathBuf) -> String {
        self.mint_html_grant_at(directory, now_ms())
    }

    fn mint_html_grant_at(&self, directory: PathBuf, now: i64) -> String {
        let mut grants = self.html.lock().expect("HTML preview grants");
        grants.entries.retain(|_, grant| grant.expires_at > now);
        let HtmlPreviewGrants {
            entries,
            insertion_order,
        } = &mut *grants;
        evict_oldest(entries, insertion_order, MAX_HTML_GRANTS);
        let token = Uuid::new_v4().to_string();
        grants.entries.insert(
            token.clone(),
            HtmlPreviewGrant {
                directory,
                expires_at: now + HTML_TTL_MS,
            },
        );
        grants.insertion_order.push_back(token.clone());
        token
    }

    /// HTML grants are reusable for relative assets and never slide their TTL.
    pub fn resolve_html_grant(&self, token: &str) -> Option<PathBuf> {
        self.resolve_html_grant_at(token, now_ms())
    }

    fn resolve_html_grant_at(&self, token: &str, now: i64) -> Option<PathBuf> {
        let mut grants = self.html.lock().expect("HTML preview grants");
        if grants
            .entries
            .get(token)
            .is_some_and(|grant| grant.expires_at <= now)
        {
            grants.entries.remove(token);
            return None;
        }
        grants
            .entries
            .get(token)
            .map(|grant| grant.directory.clone())
    }

    pub fn clear_html_grants(&self) {
        let mut grants = self.html.lock().expect("HTML preview grants");
        grants.entries.clear();
        grants.insertion_order.clear();
    }
}

fn evict_oldest<T>(
    entries: &mut HashMap<String, T>,
    insertion_order: &mut VecDeque<String>,
    capacity: usize,
) {
    while entries.len() >= capacity {
        let Some(oldest) = insertion_order.pop_front() else {
            break;
        };
        entries.remove(&oldest);
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{ArtifactPreviewStore, OfficePreviewKind};

    #[test]
    fn workspace_files_office_tokens_slide_ttl_and_evict_insertion_oldest() {
        let store = ArtifactPreviewStore::default();
        let token = store.store_office_at(
            "project",
            "/tmp/data.csv",
            OfficePreviewKind::Spreadsheet,
            json!({"format":"csv","sheets":[]}),
            1_000,
        );
        assert!(
            store
                .read_office_at(&token, OfficePreviewKind::Presentation, 1_001)
                .is_none()
        );
        assert_eq!(
            store.read_office_at(&token, OfficePreviewKind::Spreadsheet, 800_000),
            Some(json!({"format":"csv","sheets":[]}))
        );
        // The previous successful read at 800,000 extended expiry to 1,700,000.
        assert!(
            store
                .read_office_at(&token, OfficePreviewKind::Spreadsheet, 1_100_000)
                .is_some()
        );
        assert!(
            store
                .read_office_at(&token, OfficePreviewKind::Spreadsheet, 1_600_000)
                .is_some()
        );
        assert!(
            store
                .read_office_at(&token, OfficePreviewKind::Spreadsheet, 2_500_000)
                .is_none()
        );
        assert!(
            store
                .read_office_at(
                    "00000000-0000-4000-8000-000000000000",
                    OfficePreviewKind::Spreadsheet,
                    1
                )
                .is_none()
        );

        let mut tokens = Vec::new();
        for index in 0..25 {
            let token = store.store_office_at(
                "project",
                &format!("/tmp/{index}.csv"),
                OfficePreviewKind::Spreadsheet,
                json!(index),
                2_000_000,
            );
            if index == 0 {
                assert!(
                    store
                        .read_office_at(&token, OfficePreviewKind::Spreadsheet, 2_000_001)
                        .is_some()
                );
            }
            tokens.push(token);
        }
        // Reading the oldest model does not make it newest for eviction.
        assert!(
            store
                .read_office_at(&tokens[0], OfficePreviewKind::Spreadsheet, 2_000_002)
                .is_none()
        );
        assert_eq!(
            store.read_office_at(&tokens[24], OfficePreviewKind::Spreadsheet, 2_000_002),
            Some(json!(24))
        );
        // Reopening the same source creates a distinct token.
        let reopened = store.store_office_at(
            "project",
            "/tmp/24.csv",
            OfficePreviewKind::Spreadsheet,
            json!(24),
            2_000_003,
        );
        assert_ne!(tokens[24], reopened);
    }

    #[test]
    fn workspace_files_html_grants_expire_fixed_and_cap_at_32() {
        let store = ArtifactPreviewStore::default();
        let directory = std::env::temp_dir().join("預覽 directory");
        let first = store.mint_html_grant_at(directory.clone(), 1_000);
        let second = store.mint_html_grant_at(directory.clone(), 1_001);
        assert_ne!(first, second);
        assert_eq!(
            store.resolve_html_grant_at(&first, 9 * 60 * 1000),
            Some(directory.clone())
        );
        // Resolution is reusable and does not extend the 10-minute deadline.
        assert_eq!(
            store.resolve_html_grant_at(&first, 9 * 60 * 1000),
            Some(directory.clone())
        );
        assert_eq!(store.resolve_html_grant_at(&first, 11 * 60 * 1000), None);
        assert_eq!(store.resolve_html_grant_at(&first, 1_001), None);
        assert!(store.resolve_html_grant_at("not-a-token", 1_001).is_none());

        let mut tokens = Vec::new();
        for index in 0..40 {
            tokens.push(store.mint_html_grant_at(
                std::env::temp_dir().join(format!("preview-{index}")),
                2_000_000 + index,
            ));
        }
        let live = tokens
            .iter()
            .filter(|token| store.resolve_html_grant_at(token, 2_000_100).is_some())
            .count();
        assert_eq!(live, 32);
        assert!(store.resolve_html_grant_at(&tokens[0], 2_000_100).is_none());
        assert!(
            store
                .resolve_html_grant_at(&tokens[39], 2_000_100)
                .is_some()
        );
        store.clear_html_grants();
        assert!(
            store
                .resolve_html_grant_at(&tokens[39], 2_000_100)
                .is_none()
        );
    }
}
