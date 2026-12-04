//! Per-project terminal workspace snapshots, including bounded scrollback.

use chrono::{SecondsFormat, Utc};
use coterm_contracts::dto::ShellProfile;
use coterm_security::redact_egress;
use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::{Repository, Result, StorageError};

const SCROLLBACK_CAP_UTF16: usize = 250_000;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TerminalWorkspaceSplit {
    #[default]
    Single,
    Vertical,
    Horizontal,
    Grid,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalWorkspaceLayout {
    pub split: TerminalWorkspaceSplit,
    pub active_index: Option<i64>,
    pub secondary_index: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalPaneSnapshot {
    /// Required when saving. Persisted workspace rows intentionally do not expose
    /// it on load: a cold restore gets a fresh process/terminal identity.
    pub id: String,
    pub profile: ShellProfile,
    pub title: String,
    pub cwd: String,
    pub cols: u32,
    pub rows: u32,
    pub scrollback: String,
    pub started_at: Option<String>,
    pub closed_at: Option<String>,
    pub last_exit_code: Option<i64>,
    pub is_agent: bool,
    pub agent_profile: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredTerminalWorkspace {
    pub layout: TerminalWorkspaceLayout,
    pub panes: Vec<TerminalPaneSnapshot>,
}

impl Repository {
    pub fn load_terminal_workspace(
        &self,
        project_id: &str,
    ) -> Result<Option<StoredTerminalWorkspace>> {
        let layout_json = self
            .database()
            .connection()
            .query_row(
                "SELECT layout_json FROM terminal_workspaces WHERE project_id = ?1",
                params![project_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        let Some(layout_json) = layout_json else {
            return Ok(None);
        };
        let layout = serde_json::from_str(&layout_json)?;
        let mut statement = self.database().connection().prepare(
            "SELECT profile, title, cwd, cols, rows, scrollback,
                    started_at, closed_at, last_exit_code, is_agent, agent_profile
             FROM terminal_panes WHERE project_id = ?1 ORDER BY position ASC",
        )?;
        let panes = statement
            .query_map(params![project_id], map_pane)?
            .collect::<std::result::Result<Vec<_>, rusqlite::Error>>()?;
        Ok(Some(StoredTerminalWorkspace { layout, panes }))
    }

    pub fn save_terminal_workspace(
        &mut self,
        project_id: &str,
        layout: &TerminalWorkspaceLayout,
        panes: &[TerminalPaneSnapshot],
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        self.database_mut().transaction(|transaction| {
            let layout_json = serde_json::to_string(layout)?;
            transaction.execute(
                "INSERT INTO terminal_workspaces(project_id, layout_json, updated_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(project_id) DO UPDATE SET
                   layout_json = excluded.layout_json,
                   updated_at = excluded.updated_at",
                params![project_id, layout_json, now],
            )?;
            transaction.execute(
                "DELETE FROM terminal_panes WHERE project_id = ?1",
                params![project_id],
            )?;
            for (position, pane) in panes.iter().enumerate() {
                let cwd = redact_egress(&pane.cwd);
                let scrollback = utf16_tail(&redact_egress(&pane.scrollback), SCROLLBACK_CAP_UTF16);
                transaction.execute(
                    "INSERT INTO terminal_panes(
                        id, project_id, profile, title, cwd, cols, rows, scrollback,
                        updated_at, position, started_at, closed_at, last_exit_code,
                        is_agent, agent_profile
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                    params![
                        pane.id,
                        project_id,
                        profile_name(pane.profile),
                        pane.title,
                        cwd,
                        pane.cols,
                        pane.rows,
                        scrollback,
                        now,
                        position as i64,
                        pane.started_at,
                        pane.closed_at,
                        pane.last_exit_code,
                        pane.is_agent,
                        pane.agent_profile,
                    ],
                )?;
            }
            Ok(())
        })
    }
}

fn map_pane(row: &Row<'_>) -> rusqlite::Result<TerminalPaneSnapshot> {
    let profile: String = row.get(0)?;
    let is_agent: i64 = row.get(9)?;
    Ok(TerminalPaneSnapshot {
        id: String::new(),
        profile: parse_profile(&profile).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                Box::new(StorageError::InvalidInput(
                    "Unknown terminal shell profile.",
                )),
            )
        })?,
        title: row.get(1)?,
        cwd: row.get(2)?,
        cols: row.get(3)?,
        rows: row.get(4)?,
        scrollback: row.get(5)?,
        started_at: row.get(6)?,
        closed_at: row.get(7)?,
        last_exit_code: row.get(8)?,
        is_agent: is_agent != 0,
        agent_profile: row.get(10)?,
    })
}

fn parse_profile(value: &str) -> Option<ShellProfile> {
    Some(match value {
        "powershell" => ShellProfile::Powershell,
        "cmd" => ShellProfile::Cmd,
        "wsl" => ShellProfile::Wsl,
        "pwsh" => ShellProfile::Pwsh,
        "zsh" => ShellProfile::Zsh,
        "bash" => ShellProfile::Bash,
        _ => return None,
    })
}

fn profile_name(profile: ShellProfile) -> &'static str {
    match profile {
        ShellProfile::Powershell => "powershell",
        ShellProfile::Cmd => "cmd",
        ShellProfile::Wsl => "wsl",
        ShellProfile::Pwsh => "pwsh",
        ShellProfile::Zsh => "zsh",
        ShellProfile::Bash => "bash",
    }
}

fn utf16_tail(value: &str, maximum: usize) -> String {
    let mut units = 0;
    value
        .chars()
        .rev()
        .take_while(|character| {
            units += character.len_utf16();
            units <= maximum
        })
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

#[cfg(test)]
mod tests {
    use coterm_contracts::dto::CreateProjectInput;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn workspace_session_snapshot_round_trip_is_ordered_bounded_and_redacted() {
        let root = TempDir::new().unwrap();
        let mut repository = Repository::open(root.path().join("ledger.sqlite")).unwrap();
        let project = repository
            .create_project(CreateProjectInput {
                name: "Workspace".to_owned(),
                workspace_path: root.path().to_string_lossy().into_owned(),
            })
            .unwrap();
        let old = "x".repeat(SCROLLBACK_CAP_UTF16 + 10);
        let pane = TerminalPaneSnapshot {
            id: "pane-one".to_owned(),
            profile: ShellProfile::Bash,
            title: "中文 terminal".to_owned(),
            cwd: root.path().to_string_lossy().into_owned(),
            cols: 120,
            rows: 40,
            scrollback: format!("footer token=abc123 {old}"),
            started_at: Some("2026-11-19T00:00:00.000Z".to_owned()),
            closed_at: None,
            last_exit_code: None,
            is_agent: true,
            agent_profile: Some("claude-official".to_owned()),
        };
        repository
            .save_terminal_workspace(
                &project.id,
                &TerminalWorkspaceLayout {
                    split: TerminalWorkspaceSplit::Vertical,
                    active_index: Some(0),
                    secondary_index: Some(-1),
                },
                std::slice::from_ref(&pane),
            )
            .unwrap();
        let loaded = repository
            .load_terminal_workspace(&project.id)
            .unwrap()
            .unwrap();
        assert_eq!(loaded.layout.active_index, Some(0));
        assert_eq!(loaded.layout.secondary_index, Some(-1));
        assert_eq!(loaded.panes.len(), 1);
        assert_eq!(loaded.panes[0].title, pane.title);
        assert_eq!(loaded.panes[0].cols, 120);
        assert_eq!(
            loaded.panes[0].scrollback.encode_utf16().count(),
            SCROLLBACK_CAP_UTF16
        );
        assert!(!loaded.panes[0].scrollback.contains("abc123"));

        // An empty save is authoritative: exited panes cannot revive next boot.
        repository
            .save_terminal_workspace(
                &project.id,
                &TerminalWorkspaceLayout {
                    split: TerminalWorkspaceSplit::Single,
                    active_index: None,
                    secondary_index: None,
                },
                &[],
            )
            .unwrap();
        assert!(
            repository
                .load_terminal_workspace(&project.id)
                .unwrap()
                .unwrap()
                .panes
                .is_empty()
        );
    }
}
