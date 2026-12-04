//! Metadata-only, persistent attention inbox for canonical terminal states.

use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};

use chrono::{SecondsFormat, Utc};
use coterm_contracts::dto::{PtyState, PtyStateChangedPayload, PtyStateSource};
use coterm_storage::StorageError;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{AppEventBus, EventChannel, WorkspaceError, WorkspaceResult};

const MAX_NOTIFICATIONS: usize = 200;
const ATTENTION_INBOX_FILE: &str = "attention-inbox.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AttentionNotification {
    pub id: String,
    pub terminal_id: String,
    pub project_id: String,
    pub state: PtyState,
    pub source: PtyStateSource,
    pub created_at: String,
    pub resolved_at: Option<String>,
}

#[derive(Clone)]
pub struct AttentionCenter {
    inner: Arc<AttentionInner>,
}

struct AttentionInner {
    path: PathBuf,
    events: AppEventBus,
    state: Mutex<AttentionState>,
}

#[derive(Default)]
struct AttentionState {
    notifications: BTreeMap<String, AttentionNotification>,
    by_terminal: HashMap<String, String>,
    insertion_order: HashMap<String, u64>,
    next_order: u64,
}

#[derive(Deserialize)]
struct PersistedAttention {
    #[serde(default)]
    notifications: Vec<AttentionNotification>,
}

impl AttentionCenter {
    pub fn new(user_data_path: impl Into<PathBuf>, events: AppEventBus) -> Self {
        let path = user_data_path.into().join(ATTENTION_INBOX_FILE);
        let mut state = AttentionState::default();
        if let Ok(raw) = std::fs::read(&path)
            && let Ok(persisted) = serde_json::from_slice::<PersistedAttention>(&raw)
        {
            for notification in persisted.notifications {
                if notification.resolved_at.is_some()
                    || !is_attention_state(notification.state)
                    || !valid_notification(&notification)
                    || state.by_terminal.contains_key(&notification.terminal_id)
                    || state.notifications.len() >= MAX_NOTIFICATIONS
                {
                    continue;
                }
                state
                    .by_terminal
                    .insert(notification.terminal_id.clone(), notification.id.clone());
                state.next_order += 1;
                state
                    .insertion_order
                    .insert(notification.id.clone(), state.next_order);
                state
                    .notifications
                    .insert(notification.id.clone(), notification);
            }
        }
        Self {
            inner: Arc::new(AttentionInner {
                path,
                events,
                state: Mutex::new(state),
            }),
        }
    }

    pub fn list(&self) -> WorkspaceResult<Vec<AttentionNotification>> {
        let state = self.state()?;
        let mut notifications = state.notifications.values().cloned().collect::<Vec<_>>();
        notifications.sort_by(|left, right| {
            right.created_at.cmp(&left.created_at).then_with(|| {
                state.insertion_order[&right.id].cmp(&state.insertion_order[&left.id])
            })
        });
        Ok(notifications)
    }

    pub fn on_state_changed(&self, change: &PtyStateChangedPayload) {
        if is_attention_state(change.state) {
            if let Err(error) = self.file(change) {
                tracing::warn!(
                    target = "coterm::attention",
                    %error,
                    "Failed to update the attention inbox"
                );
            }
        } else if let Ok(existing) = self
            .state()
            .map(|state| state.by_terminal.get(&change.terminal_id).cloned())
            && let Some(id) = existing
            && let Err(error) = self.resolve(&id)
        {
            tracing::warn!(
                target = "coterm::attention",
                %error,
                "Failed to auto-resolve an attention notification"
            );
        }
    }

    pub fn file_external(&self, terminal_id: &str, project_id: &str) -> WorkspaceResult<()> {
        self.file(&PtyStateChangedPayload {
            terminal_id: terminal_id.to_owned(),
            project_id: project_id.to_owned(),
            state: PtyState::Blocked,
            previous_state: None,
            source: PtyStateSource::Heuristic,
        })
    }

    pub fn resolve(&self, notification_id: &str) -> WorkspaceResult<()> {
        let mut state = self.state()?;
        let Some(existing) = state.notifications.remove(notification_id) else {
            return Ok(());
        };
        state.by_terminal.remove(&existing.terminal_id);
        state.insertion_order.remove(notification_id);
        self.persist(&state)?;
        let resolved = AttentionNotification {
            resolved_at: Some(now()),
            ..existing
        };
        self.emit(&resolved)?;
        Ok(())
    }

    pub fn flush(&self) -> WorkspaceResult<()> {
        let state = self.state()?;
        self.persist(&state)
    }

    fn file(&self, change: &PtyStateChangedPayload) -> WorkspaceResult<()> {
        let mut state = self.state()?;
        let timestamp = now();
        let notification = if let Some(id) = state.by_terminal.get(&change.terminal_id).cloned() {
            let Some(existing) = state.notifications.get(&id) else {
                return Ok(());
            };
            if existing.state == change.state && existing.source == change.source {
                return Ok(());
            }
            AttentionNotification {
                project_id: change.project_id.clone(),
                state: change.state,
                source: change.source,
                created_at: timestamp,
                ..existing.clone()
            }
        } else {
            AttentionNotification {
                id: uuid::Uuid::new_v4().to_string(),
                terminal_id: change.terminal_id.clone(),
                project_id: change.project_id.clone(),
                state: change.state,
                source: change.source,
                created_at: timestamp,
                resolved_at: None,
            }
        };
        state
            .by_terminal
            .insert(notification.terminal_id.clone(), notification.id.clone());
        if !state.insertion_order.contains_key(&notification.id) {
            state.next_order += 1;
            let next_order = state.next_order;
            state
                .insertion_order
                .insert(notification.id.clone(), next_order);
        }
        state
            .notifications
            .insert(notification.id.clone(), notification.clone());
        let evicted = if state.notifications.len() > MAX_NOTIFICATIONS {
            let mut oldest = state.notifications.values().cloned().collect::<Vec<_>>();
            oldest.sort_by(|left, right| {
                left.created_at.cmp(&right.created_at).then_with(|| {
                    state.insertion_order[&left.id].cmp(&state.insertion_order[&right.id])
                })
            });
            let remove_count = state.notifications.len() - MAX_NOTIFICATIONS;
            oldest.truncate(remove_count);
            for old in &oldest {
                state.notifications.remove(&old.id);
                state.by_terminal.remove(&old.terminal_id);
                state.insertion_order.remove(&old.id);
            }
            oldest
        } else {
            Vec::new()
        };
        self.persist(&state)?;
        for old in evicted {
            self.emit(&AttentionNotification {
                resolved_at: Some(now()),
                ..old
            })?;
        }
        self.emit(&notification)?;
        Ok(())
    }

    fn state(&self) -> WorkspaceResult<MutexGuard<'_, AttentionState>> {
        self.inner
            .state
            .lock()
            .map_err(|_| WorkspaceError::InvalidInput("The attention inbox is unavailable."))
    }

    fn persist(&self, state: &AttentionState) -> WorkspaceResult<()> {
        let mut notifications = state.notifications.values().collect::<Vec<_>>();
        notifications.sort_by(|left, right| {
            left.created_at.cmp(&right.created_at).then_with(|| {
                state.insertion_order[&left.id].cmp(&state.insertion_order[&right.id])
            })
        });
        let bytes = serde_json::to_vec(&json!({ "notifications": notifications }))
            .map_err(StorageError::from)?;
        let parent = self
            .inner
            .path
            .parent()
            .ok_or(WorkspaceError::InvalidInput(
                "The attention inbox path is invalid.",
            ))?;
        std::fs::create_dir_all(parent).map_err(StorageError::from)?;
        let temp = self
            .inner
            .path
            .with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
        std::fs::write(&temp, bytes).map_err(StorageError::from)?;
        if std::fs::rename(&temp, &self.inner.path).is_err() {
            return Err(StorageError::Io(std::io::Error::other(
                "Failed to replace the attention inbox.",
            ))
            .into());
        }
        Ok(())
    }

    fn emit(&self, notification: &AttentionNotification) -> WorkspaceResult<()> {
        self.inner.events.emit(
            EventChannel::AttentionChanged,
            serde_json::to_value(notification)
                .map_err(|error| WorkspaceError::Storage(error.into()))?,
        );
        Ok(())
    }
}

pub fn is_attention_state(state: PtyState) -> bool {
    matches!(
        state,
        PtyState::WaitingInput | PtyState::ApprovalRequired | PtyState::Blocked | PtyState::Error
    )
}

fn valid_notification(notification: &AttentionNotification) -> bool {
    uuid::Uuid::parse_str(&notification.id).is_ok()
        && uuid::Uuid::parse_str(&notification.terminal_id).is_ok()
        && uuid::Uuid::parse_str(&notification.project_id).is_ok()
        && chrono::DateTime::parse_from_rfc3339(&notification.created_at).is_ok()
        && notification
            .resolved_at
            .as_ref()
            .is_none_or(|timestamp| chrono::DateTime::parse_from_rfc3339(timestamp).is_ok())
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tempfile::TempDir;

    use super::*;

    fn change(index: u128, state: PtyState) -> PtyStateChangedPayload {
        PtyStateChangedPayload {
            terminal_id: uuid::Uuid::from_u128(index).to_string(),
            project_id: uuid::Uuid::from_u128(9_000).to_string(),
            state,
            previous_state: Some(PtyState::Running),
            source: PtyStateSource::Screen,
        }
    }

    fn inbox(root: &Path) -> AttentionCenter {
        AttentionCenter::new(root.join("user-data"), AppEventBus::default())
    }

    #[test]
    fn workspace_session_attention_dedupes_updates_resolves_and_reloads() {
        let root = TempDir::new().unwrap();
        let center = inbox(root.path());
        center.on_state_changed(&change(1, PtyState::WaitingInput));
        center.on_state_changed(&change(1, PtyState::WaitingInput));
        assert_eq!(center.list().unwrap().len(), 1);
        center.on_state_changed(&change(1, PtyState::ApprovalRequired));
        let list = center.list().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].state, PtyState::ApprovalRequired);

        // Clean reload discards resolved rows, corrupt rows, and duplicate terminals.
        center.on_state_changed(&change(1, PtyState::Running));
        assert!(center.list().unwrap().is_empty());
        center.on_state_changed(&change(2, PtyState::Blocked));
        let loaded = inbox(root.path());
        assert_eq!(loaded.list().unwrap().len(), 1);
        loaded.resolve("missing").unwrap();
        loaded.on_state_changed(&change(2, PtyState::Done));
        assert!(inbox(root.path()).list().unwrap().is_empty());
    }

    #[test]
    fn workspace_session_attention_caps_at_200_and_never_persists_text() {
        let root = TempDir::new().unwrap();
        let center = inbox(root.path());
        for index in 1..=201 {
            center.on_state_changed(&change(index, PtyState::Error));
        }
        let list = center.list().unwrap();
        assert_eq!(list.len(), 200);
        assert_ne!(
            list.iter().map(|n| &n.terminal_id).min().unwrap(),
            &uuid::Uuid::from_u128(1).to_string()
        );
        let raw =
            std::fs::read_to_string(root.path().join("user-data/attention-inbox.json")).unwrap();
        assert!(!raw.contains("PTY output"));
        assert!(raw.contains("\"resolvedAt\":null"));
    }
}
