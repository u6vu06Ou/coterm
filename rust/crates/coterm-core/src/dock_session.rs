//! Main-owned dock tabs and global cold session restoration.
//!
//! This is deliberately separate from SQLite terminal workspaces: the global
//! dock restores fresh shells and fractions, never old scrollback. Selection,
//! exclusive mode, process IDs, and agent launch commands are not persisted;
//! bounded agent/session identity is retained so P6 can rebuild trusted launches.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

use chrono::{SecondsFormat, Utc};
use coterm_contracts::dto::{
    DockLayout, DockTile, ShellProfile, TerminalCreateInput, TerminalInfo, TerminalLabel,
};
use coterm_storage::StorageError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{AppEventBus, EventChannel, WorkspaceError, WorkspaceResult};

pub const MAX_DOCK_TILES: usize = 12;
const DOCK_LAYOUT_FILE: &str = "dock-layout.json";
const SESSION_RESTORE_FILE: &str = "session-restore.json";

#[derive(Clone)]
pub struct DockSessionManager {
    inner: Arc<DockSessionInner>,
}

struct DockSessionInner {
    user_data_path: PathBuf,
    events: AppEventBus,
    state: Mutex<DockSessionState>,
}

#[derive(Clone, Default)]
struct DockSessionState {
    layout: DockLayout,
    live_panes: BTreeMap<String, RestoredPane>,
    saved_restore: Option<DockRestoreBatch>,
    restore_claimed: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoredPane {
    pub project_id: String,
    pub cwd: String,
    pub profile: ShellProfile,
    #[serde(default)]
    pub title: Option<String>,
    pub is_agent: bool,
    #[serde(default)]
    pub agent_profile: Option<String>,
    #[serde(default)]
    pub native_session_id: Option<String>,
    #[serde(default)]
    pub worktree_id: Option<String>,
    #[serde(default)]
    pub label: Option<TerminalLabel>,
}

impl RestoredPane {
    pub fn from_terminal(terminal: &TerminalInfo) -> Self {
        Self {
            project_id: terminal.project_id.clone(),
            cwd: terminal.cwd.clone(),
            profile: terminal.profile,
            title: Some(terminal.title.clone()),
            is_agent: terminal.is_agent,
            agent_profile: terminal.agent_profile.clone(),
            native_session_id: terminal.native_session_id.clone(),
            worktree_id: terminal.worktree_id.clone(),
            label: terminal.label.clone(),
        }
    }

    pub fn create_input(&self) -> TerminalCreateInput {
        TerminalCreateInput {
            project_id: self.project_id.clone(),
            profile: self.profile,
            cwd: self.cwd.clone(),
            title: self.title.clone(),
            is_agent: self.is_agent,
            agent_profile: self.agent_profile.clone(),
            agent_env: None,
            worktree_id: self.worktree_id.clone(),
            label: self.label.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DockRestoreBatch {
    pub panes: Vec<RestoredPane>,
    pub selected_index: Option<usize>,
    pub rows: Vec<f64>,
    pub cols: Vec<Vec<f64>>,
    pub pty_cols: u16,
    pub pty_rows: u16,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedDockLayout {
    #[serde(default)]
    rows: Vec<f64>,
    #[serde(default)]
    cols: Vec<Vec<f64>>,
    pty_cols: Option<u16>,
    pty_rows: Option<u16>,
}

impl DockSessionManager {
    pub fn new(user_data_path: impl Into<PathBuf>, events: AppEventBus) -> Self {
        let user_data_path = user_data_path.into();
        let structure = read_json::<PersistedDockLayout>(&user_data_path.join(DOCK_LAYOUT_FILE))
            .unwrap_or_default();
        let saved_restore = read_json::<Value>(&user_data_path.join(SESSION_RESTORE_FILE))
            .and_then(|raw| parse_restore_batch(&raw));
        let mut layout = DockLayout {
            rows: structure.rows,
            cols: structure.cols,
            pty_cols: valid_pty_cols(structure.pty_cols),
            pty_rows: valid_pty_rows(structure.pty_rows),
            ..DockLayout::default()
        };
        if let Some(saved) = &saved_restore {
            layout.rows = saved.rows.clone();
            layout.cols = saved.cols.clone();
            layout.pty_cols = saved.pty_cols;
            layout.pty_rows = saved.pty_rows;
        }
        Self {
            inner: Arc::new(DockSessionInner {
                user_data_path,
                events,
                state: Mutex::new(DockSessionState {
                    layout,
                    saved_restore,
                    ..DockSessionState::default()
                }),
            }),
        }
    }

    pub fn layout(&self) -> WorkspaceResult<DockLayout> {
        Ok(self.state()?.layout.clone())
    }

    /// Atomically claim startup restoration so concurrent boot/retry callers
    /// cannot spawn the same persisted pane twice.
    pub fn claim_restore(&self) -> WorkspaceResult<Option<DockRestoreBatch>> {
        let mut state = self.state()?;
        if state.restore_claimed {
            return Ok(None);
        }
        state.restore_claimed = true;
        Ok(state.saved_restore.take())
    }

    pub fn discard_restore(&self) -> WorkspaceResult<()> {
        let mut state = self.state()?;
        state.restore_claimed = true;
        state.saved_restore = None;
        Ok(())
    }

    /// Restore only successfully spawned panes. Failed candidates disappear;
    /// a non-empty dock is never clobbered by a late restore attempt.
    pub fn finish_restore(
        &self,
        batch: &DockRestoreBatch,
        replacements: &[Option<TerminalInfo>],
    ) -> WorkspaceResult<DockLayout> {
        let mut state = self.state()?;
        if !state.layout.tiles.is_empty() {
            self.broadcast(&state.layout)?;
            return Ok(state.layout.clone());
        }
        let mut next = state.clone();
        next.layout.exclusive_terminal_id = None;
        for info in replacements.iter().flatten() {
            next.layout.tiles.push(DockTile {
                terminal_id: info.id.clone(),
                project_id: info.project_id.clone(),
                weight: 1.0,
                agent_profile: info.agent_profile.clone(),
                label: info.label.clone(),
            });
            next.live_panes
                .insert(info.id.clone(), RestoredPane::from_terminal(info));
        }
        next.layout.selected_terminal_id = batch
            .selected_index
            .and_then(|index| next.layout.tiles.get(index))
            .or_else(|| next.layout.tiles.first())
            .map(|tile| tile.terminal_id.clone());
        next.layout.pty_cols = batch.pty_cols;
        next.layout.pty_rows = batch.pty_rows;
        if dock_shape_valid(&batch.rows, &batch.cols, next.layout.tiles.len()) {
            next.layout.rows = normalize_fractions(&batch.rows);
            next.layout.cols = batch
                .cols
                .iter()
                .map(|row| normalize_fractions(row))
                .collect();
        } else {
            recompute_even_split(&mut next.layout);
        }
        self.persist(&next)?;
        *state = next;
        self.broadcast(&state.layout)?;
        Ok(state.layout.clone())
    }

    pub fn open_tile(&self, terminal: &TerminalInfo) -> WorkspaceResult<DockLayout> {
        let mut state = self.state()?;
        if state.layout.tiles.len() >= MAX_DOCK_TILES {
            return Err(WorkspaceError::InvalidInput(
                "The dock is full (max 12 tiles).",
            ));
        }
        if terminal.cwd.is_empty() {
            return Err(WorkspaceError::InvalidInput("Invalid dock terminal."));
        }
        let mut next = state.clone();
        next.layout.tiles.push(DockTile {
            terminal_id: terminal.id.clone(),
            project_id: terminal.project_id.clone(),
            weight: 1.0,
            agent_profile: terminal.agent_profile.clone(),
            label: terminal.label.clone(),
        });
        next.live_panes
            .insert(terminal.id.clone(), RestoredPane::from_terminal(terminal));
        next.layout.selected_terminal_id = Some(terminal.id.clone());
        next.layout.exclusive_terminal_id = None;
        recompute_even_split(&mut next.layout);
        self.persist(&next)?;
        *state = next;
        self.broadcast(&state.layout)?;
        Ok(state.layout.clone())
    }

    pub fn close_tile(&self, terminal_id: &str) -> WorkspaceResult<DockLayout> {
        self.remove_tile(terminal_id, false)?.ok_or_else(|| {
            WorkspaceError::Storage(StorageError::NotFound("Tile not found in the dock."))
        })
    }

    pub fn handle_terminal_exit(&self, terminal_id: &str) -> WorkspaceResult<()> {
        self.remove_tile(terminal_id, true)?;
        Ok(())
    }

    fn remove_tile(
        &self,
        terminal_id: &str,
        idempotent: bool,
    ) -> WorkspaceResult<Option<DockLayout>> {
        let mut state = self.state()?;
        let Some(index) = state
            .layout
            .tiles
            .iter()
            .position(|tile| tile.terminal_id == terminal_id)
        else {
            return Ok(None);
        };
        let mut next = state.clone();
        next.layout.tiles.remove(index);
        next.live_panes.remove(terminal_id);
        next.layout.selected_terminal_id = next
            .layout
            .tiles
            .get(index)
            .or_else(|| {
                index
                    .checked_sub(1)
                    .and_then(|index| next.layout.tiles.get(index))
            })
            .or_else(|| next.layout.tiles.first())
            .map(|tile| tile.terminal_id.clone());
        next.layout.exclusive_terminal_id = next
            .layout
            .exclusive_terminal_id
            .take()
            .filter(|id| next.layout.tiles.iter().any(|tile| &tile.terminal_id == id));
        recompute_even_split(&mut next.layout);
        self.persist(&next)?;
        *state = next;
        self.broadcast(&state.layout)?;
        let _ = idempotent;
        Ok(Some(state.layout.clone()))
    }

    pub fn select_tile(&self, terminal_id: &str) -> WorkspaceResult<DockLayout> {
        let mut state = self.state()?;
        if !state
            .layout
            .tiles
            .iter()
            .any(|tile| tile.terminal_id == terminal_id)
        {
            return Err(WorkspaceError::Storage(StorageError::NotFound(
                "Tile not found in the dock.",
            )));
        }
        state.layout.selected_terminal_id = Some(terminal_id.to_owned());
        let layout = state.layout.clone();
        self.persist_current_and_broadcast(&state)?;
        Ok(layout)
    }

    pub fn set_exclusive(&self, terminal_id: Option<&str>) -> WorkspaceResult<DockLayout> {
        let mut state = self.state()?;
        if let Some(id) = terminal_id {
            if !state.layout.tiles.iter().any(|tile| tile.terminal_id == id) {
                return Err(WorkspaceError::Storage(StorageError::NotFound(
                    "Tile not found in the dock.",
                )));
            }
            state.layout.selected_terminal_id = Some(id.to_owned());
        }
        state.layout.exclusive_terminal_id = terminal_id.map(str::to_owned);
        let layout = state.layout.clone();
        self.broadcast(&layout)?;
        Ok(layout)
    }

    pub fn reorder_tile(&self, terminal_id: &str, to_index: usize) -> WorkspaceResult<DockLayout> {
        let mut state = self.state()?;
        let Some(index) = state
            .layout
            .tiles
            .iter()
            .position(|tile| tile.terminal_id == terminal_id)
        else {
            return Err(WorkspaceError::Storage(StorageError::NotFound(
                "Tile not found in the dock.",
            )));
        };
        if to_index < MAX_DOCK_TILES {
            let target = to_index.min(state.layout.tiles.len().saturating_sub(1));
            if target != index {
                let tile = state.layout.tiles.remove(index);
                state.layout.tiles.insert(target, tile);
            }
        }
        let layout = state.layout.clone();
        self.persist_current_and_broadcast(&state)?;
        Ok(layout)
    }

    pub fn set_split(&self, rows: Vec<f64>, cols: Vec<Vec<f64>>) -> WorkspaceResult<DockLayout> {
        let mut state = self.state()?;
        if !dock_shape_valid(&rows, &cols, state.layout.tiles.len()) {
            // A delayed resize from the previous tile shape must not erase tiles.
            self.broadcast(&state.layout)?;
            return Ok(state.layout.clone());
        }
        state.layout.rows = normalize_fractions(&rows);
        state.layout.cols = cols.iter().map(|row| normalize_fractions(row)).collect();
        let layout = state.layout.clone();
        self.persist_current_and_broadcast(&state)?;
        Ok(layout)
    }

    pub fn set_pty_geometry(&self, cols: u16, rows: u16) -> WorkspaceResult<DockLayout> {
        if !(2..=1_000).contains(&cols) || !(1..=500).contains(&rows) {
            return Err(WorkspaceError::InvalidInput("Invalid PTY geometry."));
        }
        let mut state = self.state()?;
        state.layout.pty_cols = cols;
        state.layout.pty_rows = rows;
        let layout = state.layout.clone();
        self.persist_current_and_broadcast(&state)?;
        Ok(layout)
    }

    pub fn record_terminal(&self, terminal: &TerminalInfo) -> WorkspaceResult<()> {
        let mut state = self.state()?;
        if state
            .layout
            .tiles
            .iter()
            .any(|tile| tile.terminal_id == terminal.id)
        {
            state
                .live_panes
                .insert(terminal.id.clone(), RestoredPane::from_terminal(terminal));
            self.persist(&state)?;
        }
        Ok(())
    }

    fn persist_current_and_broadcast(&self, state: &DockSessionState) -> WorkspaceResult<()> {
        self.persist(state)?;
        self.broadcast(&state.layout)?;
        Ok(())
    }

    fn state(&self) -> WorkspaceResult<MutexGuard<'_, DockSessionState>> {
        self.inner
            .state
            .lock()
            .map_err(|_| WorkspaceError::InvalidInput("The dock session state is unavailable."))
    }

    fn broadcast(&self, layout: &DockLayout) -> WorkspaceResult<()> {
        self.inner.events.emit(
            EventChannel::DockLayoutChanged,
            serde_json::to_value(layout).map_err(|error| WorkspaceError::Storage(error.into()))?,
        );
        Ok(())
    }

    fn persist(&self, state: &DockSessionState) -> WorkspaceResult<()> {
        persist_json(
            &self.inner.user_data_path.join(DOCK_LAYOUT_FILE),
            &json!({
                "rows": state.layout.rows,
                "cols": state.layout.cols,
                "ptyCols": state.layout.pty_cols,
                "ptyRows": state.layout.pty_rows,
            }),
        )?;
        let mut panes = Vec::new();
        let mut selected_index = None;
        for tile in &state.layout.tiles {
            let Some(pane) = state.live_panes.get(&tile.terminal_id) else {
                continue;
            };
            if state.layout.selected_terminal_id.as_deref() == Some(&tile.terminal_id) {
                selected_index = Some(panes.len());
            }
            panes.push(pane.clone());
        }
        persist_json(
            &self.inner.user_data_path.join(SESSION_RESTORE_FILE),
            &json!({
                "version": 1,
                "savedAt": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
                "panes": panes,
                "selectedIndex": selected_index,
                "rows": state.layout.rows,
                "cols": state.layout.cols,
                "ptyCols": state.layout.pty_cols,
                "ptyRows": state.layout.pty_rows,
            }),
        )?;
        Ok(())
    }
}

fn parse_restore_batch(raw: &Value) -> Option<DockRestoreBatch> {
    let record = raw.as_object()?;
    if record.get("version").and_then(Value::as_u64) != Some(1) {
        return None;
    }
    let values = record.get("panes")?.as_array()?;
    let mut panes = values
        .iter()
        .filter_map(|value| serde_json::from_value::<RestoredPane>(value.clone()).ok())
        .filter(valid_restored_pane)
        .take(MAX_DOCK_TILES)
        .collect::<Vec<_>>();
    // Extra fields such as old terminal IDs are intentionally irrelevant.
    panes.shrink_to_fit();
    let selected_index = record
        .get("selectedIndex")
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .filter(|index| *index < panes.len());
    let rows = fraction_array(record.get("rows"));
    let mut cols = record
        .get("cols")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .map(|row| fraction_array(Some(row)))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if rows.len() != cols.len() {
        cols.clear();
    }
    Some(DockRestoreBatch {
        panes,
        selected_index,
        rows,
        cols,
        pty_cols: record
            .get("ptyCols")
            .and_then(Value::as_u64)
            .and_then(|value| u16::try_from(value).ok())
            .filter(|cols| (2..=1_000).contains(cols))
            .unwrap_or(100),
        pty_rows: record
            .get("ptyRows")
            .and_then(Value::as_u64)
            .and_then(|value| u16::try_from(value).ok())
            .filter(|rows| (1..=500).contains(rows))
            .unwrap_or(28),
    })
}

fn valid_restored_pane(pane: &RestoredPane) -> bool {
    !pane.project_id.is_empty()
        && pane.project_id.encode_utf16().count() <= 200
        && !pane.cwd.is_empty()
        && pane.cwd.encode_utf16().count() <= 1_024
        && pane
            .agent_profile
            .as_ref()
            .is_none_or(|profile| !profile.is_empty() && profile.encode_utf16().count() <= 80)
        && pane
            .native_session_id
            .as_ref()
            .is_none_or(|id| !id.is_empty() && id.encode_utf16().count() <= 200)
        && pane
            .worktree_id
            .as_ref()
            .is_none_or(|id| !id.is_empty() && id.encode_utf16().count() <= 200)
}

pub fn dock_shape_valid(rows: &[f64], cols: &[Vec<f64>], tile_count: usize) -> bool {
    if tile_count == 0 {
        return rows.is_empty() && cols.is_empty();
    }
    rows.len() == cols.len()
        && valid_fractions(rows)
        && cols.iter().all(|row| valid_fractions(row))
        && cols.iter().map(Vec::len).sum::<usize>() == tile_count
}

fn valid_fractions(values: &[f64]) -> bool {
    !values.is_empty() && values.iter().all(|value| value.is_finite() && *value > 0.0)
}

fn normalize_fractions(values: &[f64]) -> Vec<f64> {
    let total = values.iter().sum::<f64>();
    values.iter().map(|value| value / total).collect()
}

fn fraction_array(value: Option<&Value>) -> Vec<f64> {
    value
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_f64)
                .filter(|value| value.is_finite() && *value > 0.0 && *value <= 1.0)
                .collect()
        })
        .unwrap_or_default()
}

fn valid_pty_cols(value: Option<u16>) -> u16 {
    value
        .filter(|cols| (2..=1_000).contains(cols))
        .unwrap_or(100)
}

fn valid_pty_rows(value: Option<u16>) -> u16 {
    value.filter(|rows| (1..=500).contains(rows)).unwrap_or(28)
}

fn recompute_even_split(layout: &mut DockLayout) {
    let count = layout.tiles.len();
    if count == 0 {
        layout.rows.clear();
        layout.cols.clear();
        layout.selected_terminal_id = None;
        layout.exclusive_terminal_id = None;
        return;
    }
    let columns = (count as f64).sqrt().ceil() as usize;
    let rows = count.div_ceil(columns);
    layout.rows = vec![1.0 / rows as f64; rows];
    layout.cols = (0..rows)
        .map(|row| {
            let remaining = count - row * columns;
            let width = columns.min(remaining);
            vec![1.0 / width as f64; width]
        })
        .collect();
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn persist_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> WorkspaceResult<()> {
    let parent = path.parent().ok_or(WorkspaceError::InvalidInput(
        "The session persistence path is invalid.",
    ))?;
    std::fs::create_dir_all(parent).map_err(StorageError::from)?;
    let bytes = serde_json::to_vec(value).map_err(StorageError::from)?;
    let temp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
    std::fs::write(&temp, &bytes).map_err(StorageError::from)?;
    if std::fs::rename(&temp, path).is_err() {
        std::fs::write(path, bytes).map_err(StorageError::from)?;
        let _ = std::fs::remove_file(temp);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use coterm_contracts::dto::{TerminalLabel, TerminalStatus};
    use tempfile::TempDir;

    use super::*;

    fn manager(root: &Path) -> DockSessionManager {
        DockSessionManager::new(root.join("user-data"), AppEventBus::default())
    }

    fn terminal(root: &Path, index: u8) -> TerminalInfo {
        TerminalInfo {
            id: uuid::Uuid::from_u128(index as u128 + 1).to_string(),
            project_id: uuid::Uuid::from_u128(100).to_string(),
            profile: ShellProfile::Bash,
            title: format!("Pane {index}"),
            cwd: root.to_string_lossy().into_owned(),
            cols: 100,
            rows: 28,
            status: TerminalStatus::Running,
            started_at: "2026-11-19T00:00:00.000Z".to_owned(),
            closed_at: None,
            last_exit_code: None,
            is_agent: false,
            agent_profile: None,
            owned_by_agent_api: false,
            pid: 42,
            native_session_id: None,
            agent_summary_title: None,
            agent_recap: None,
            worktree_id: None,
            context_usage: None,
            label: None,
            agent_handle: None,
        }
    }

    #[test]
    fn workspace_session_dock_routes_tabs_exit_and_cold_restore() {
        let root = TempDir::new().unwrap();
        let sessions = manager(root.path());
        let first = terminal(root.path(), 0);
        let second = terminal(root.path(), 1);
        sessions.open_tile(&first).unwrap();
        sessions.open_tile(&second).unwrap();
        assert_eq!(sessions.layout().unwrap().cols, vec![vec![0.5, 0.5]]);
        sessions.select_tile(&first.id).unwrap();
        sessions.reorder_tile(&first.id, 1).unwrap();
        let split = sessions.set_split(vec![4.0], vec![vec![1.0, 3.0]]).unwrap();
        assert_eq!(split.rows, vec![1.0]);
        assert_eq!(split.cols[0], vec![0.25, 0.75]);
        // Stale shape is ignored and authoritative state returned.
        assert_eq!(
            sessions.set_split(vec![1.0], vec![vec![1.0]]).unwrap(),
            split
        );
        let exclusive = sessions.set_exclusive(Some(&second.id)).unwrap();
        assert_eq!(
            exclusive.selected_terminal_id.as_deref(),
            Some(second.id.as_str())
        );

        let cold = manager(root.path());
        assert!(cold.layout().unwrap().tiles.is_empty());
        let batch = cold.claim_restore().unwrap().unwrap();
        assert_eq!(batch.panes.len(), 2);
        assert!(cold.claim_restore().unwrap().is_none());
        let restored = TerminalInfo {
            id: uuid::Uuid::from_u128(900).to_string(),
            ..first.clone()
        };
        let cold_layout = cold
            .finish_restore(&batch, &[Some(restored.clone()), None])
            .unwrap();
        assert_eq!(cold_layout.tiles.len(), 1);
        assert_eq!(cold_layout.tiles[0].terminal_id, restored.id);
        assert!(cold_layout.exclusive_terminal_id.is_none());
        // Exit is an idempotent reclamation path shared with close.
        cold.handle_terminal_exit("unknown").unwrap();
        cold.handle_terminal_exit(&restored.id).unwrap();
        cold.handle_terminal_exit(&restored.id).unwrap();
        assert!(cold.layout().unwrap().tiles.is_empty());
    }

    #[test]
    fn workspace_session_snapshot_round_trips_title_and_pane_metadata() {
        let root = TempDir::new().unwrap();
        let sessions = manager(root.path());
        let saved = TerminalInfo {
            profile: ShellProfile::Pwsh,
            title: "Saved 中文".to_owned(),
            is_agent: true,
            agent_profile: Some("claude-official".to_owned()),
            native_session_id: Some("saved-native-session".to_owned()),
            worktree_id: Some("saved-worktree".to_owned()),
            label: Some(TerminalLabel {
                room: "release".to_owned(),
                group: "windows".to_owned(),
            }),
            ..terminal(root.path(), 0)
        };
        let expected = RestoredPane::from_terminal(&saved);
        sessions.open_tile(&saved).unwrap();
        sessions.set_pty_geometry(120, 40).unwrap();

        let path = root.path().join("user-data/session-restore.json");
        let raw: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["panes"][0]["title"], "Saved 中文");
        assert_eq!(raw["panes"][0]["agentProfile"], "claude-official");
        assert_eq!(raw["panes"][0]["nativeSessionId"], "saved-native-session");
        assert_eq!(raw["panes"][0]["worktreeId"], "saved-worktree");
        assert_eq!(raw["panes"][0]["label"]["group"], "windows");

        let batch = manager(root.path()).claim_restore().unwrap().unwrap();
        assert_eq!(batch.panes, vec![expected]);
        assert_eq!(batch.selected_index, Some(0));
        assert_eq!(batch.rows, vec![1.0]);
        assert_eq!(batch.cols, vec![vec![1.0]]);
        assert_eq!(batch.pty_cols, 120);
        assert_eq!(batch.pty_rows, 40);
        let input = batch.panes[0].create_input();
        assert_eq!(input.title.as_deref(), Some("Saved 中文"));
        assert_eq!(input.profile, ShellProfile::Pwsh);
        assert_eq!(input.cwd, saved.cwd);
        assert_eq!(input.agent_profile, saved.agent_profile);
        assert_eq!(input.worktree_id, saved.worktree_id);
        assert_eq!(input.label, saved.label);
    }

    #[test]
    fn workspace_session_restore_reads_ts_snapshot_without_title() {
        let root = TempDir::new().unwrap();
        let user_data = root.path().join("user-data");
        std::fs::create_dir_all(&user_data).unwrap();
        let raw = json!({
            "version": 1,
            "savedAt": "2026-10-23T00:00:00.000Z",
            "panes": [{
                "projectId": uuid::Uuid::from_u128(100).to_string(),
                "cwd": root.path(),
                "profile": "powershell",
                "isAgent": false,
                "agentProfile": null,
                "nativeSessionId": null,
                "worktreeId": null,
                "label": null,
            }],
            "selectedIndex": 0,
            "rows": [1.0],
            "cols": [[1.0]],
            "ptyCols": 100,
            "ptyRows": 28,
        });
        assert!(raw["panes"][0].get("title").is_none());
        std::fs::write(
            user_data.join("session-restore.json"),
            serde_json::to_vec(&raw).unwrap(),
        )
        .unwrap();

        let batch = manager(root.path()).claim_restore().unwrap().unwrap();
        assert_eq!(batch.panes.len(), 1);
        assert_eq!(batch.panes[0].title, None);
        assert_eq!(batch.panes[0].create_input().title, None);
        assert_eq!(batch.panes[0].profile, ShellProfile::Powershell);
    }

    #[test]
    fn workspace_session_enforces_capacity_and_close_neighbor_selection() {
        let root = TempDir::new().unwrap();
        let sessions = manager(root.path());
        for index in 0..MAX_DOCK_TILES {
            sessions
                .open_tile(&terminal(root.path(), index as u8))
                .unwrap();
        }
        let before = sessions.layout().unwrap();
        assert!(
            sessions
                .open_tile(&terminal(root.path(), MAX_DOCK_TILES as u8))
                .is_err()
        );
        assert_eq!(sessions.layout().unwrap().tiles.len(), before.tiles.len());
        let first = before.tiles[0].terminal_id.clone();
        let third = before.tiles[2].terminal_id.clone();
        let fourth = before.tiles[3].terminal_id.clone();
        assert_eq!(
            sessions.close_tile(&third).unwrap().selected_terminal_id,
            Some(fourth)
        );
        assert_eq!(
            manager(root.path())
                .claim_restore()
                .unwrap()
                .unwrap()
                .panes
                .len(),
            11
        );
        assert!(first != third);
    }

    #[test]
    fn workspace_session_restore_parser_drops_bad_panes_and_reindexes_selection() {
        let root = TempDir::new().unwrap();
        let sessions = manager(root.path());
        sessions.open_tile(&terminal(root.path(), 0)).unwrap();
        let path = root.path().join("user-data/session-restore.json");
        let mut raw: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        raw["panes"]
            .as_array_mut()
            .unwrap()
            .insert(0, json!({ "cwd": 42 }));
        raw["selectedIndex"] = json!(0);
        std::fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        let reopened = manager(root.path());
        let batch = reopened.claim_restore().unwrap().unwrap();
        assert_eq!(batch.panes.len(), 1);
        assert_eq!(batch.selected_index, Some(0));
        assert_eq!(
            reopened
                .finish_restore(&batch, &[None])
                .unwrap()
                .tiles
                .len(),
            0
        );
        std::fs::write(&path, "{bad").unwrap();
        assert!(manager(root.path()).claim_restore().unwrap().is_none());
    }
}
