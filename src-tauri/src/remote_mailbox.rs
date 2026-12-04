//! Agent-mail bindings for terminals hosted by paired Coterm daemons.
//!
//! Remote output stays in memory only long enough to maintain the same bounded
//! VT screen used by local panes. Handles are process-local; no bearer token,
//! terminal output, or message body is persisted in machine metadata.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use coterm_contracts::dto::PtyState;
use coterm_core::{AgentMailbox, MailboxBindings, MailboxTerminalContext, SessionWaitCoordinator};
use coterm_remote::{RemoteError, RemoteEvent, RemoteHub, RemoteMachine, RemoteTerminalInfo};
use coterm_terminal::VtScreen;

use crate::terminal_bridge::TerminalBridge;

const ID_PREFIX: &str = "remote:";

struct RemotePane {
    machine_id: String,
    cwd: String,
    agent_profile: Option<String>,
    state: PtyState,
    screen_rule_id: Option<String>,
    cols: u16,
    rows: u16,
    screen: VtScreen,
}

impl RemotePane {
    fn new(info: &RemoteTerminalInfo) -> Self {
        Self {
            machine_id: info.machine_id.clone(),
            cwd: info.cwd.clone(),
            agent_profile: info.agent_profile.clone(),
            state: info.pty_state,
            screen_rule_id: info.screen_rule_id.clone(),
            cols: info.cols,
            rows: info.rows,
            screen: VtScreen::new(info.cols, info.rows),
        }
    }
}

pub struct RemoteMailbox {
    hub: RemoteHub,
    panes: Mutex<HashMap<String, RemotePane>>,
    machine_names: Mutex<HashMap<String, String>>,
    mailbox: Mutex<Option<Arc<AgentMailbox>>>,
    session_wait: Mutex<Option<Arc<SessionWaitCoordinator>>>,
}

impl RemoteMailbox {
    pub fn new(hub: RemoteHub) -> Arc<Self> {
        Arc::new(Self {
            hub,
            panes: Mutex::new(HashMap::new()),
            machine_names: Mutex::new(HashMap::new()),
            mailbox: Mutex::new(None),
            session_wait: Mutex::new(None),
        })
    }

    pub fn install(self: &Arc<Self>, bridge: &TerminalBridge) {
        self.install_with(&bridge.agent_mailbox(), &bridge.session_wait());
    }

    pub fn install_with(
        self: &Arc<Self>,
        mailbox: &Arc<AgentMailbox>,
        session_wait: &Arc<SessionWaitCoordinator>,
    ) {
        let mailbox = Arc::clone(mailbox);
        let session_wait = Arc::clone(session_wait);
        mailbox.add_bindings(Arc::clone(self) as Arc<dyn MailboxBindings>);
        let reader = Arc::clone(self);
        session_wait.add_state_reader(move |terminal_id| reader.state(terminal_id));
        *lock(&self.mailbox) = Some(Arc::clone(&mailbox));
        *lock(&self.session_wait) = Some(session_wait);

        let mut events = self.hub.subscribe();
        let listener = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(RemoteEvent::TerminalOutput { event }) => {
                        listener.output(
                            &event.machine_id,
                            &event.terminal_id,
                            &event.data,
                            event.reset,
                        );
                    }
                    Ok(RemoteEvent::TerminalPtyState { event }) => {
                        listener.state_changed(
                            &event.machine_id,
                            &event.terminal_id,
                            event.state,
                            event.agent_profile,
                            event.screen_rule_id,
                        );
                    }
                    Ok(RemoteEvent::RemoteMail { event }) => {
                        listener.receive_mail(
                            &event.machine_id,
                            &event.terminal_id,
                            &event.to,
                            &event.text,
                        );
                    }
                    Ok(RemoteEvent::TerminalState { event })
                        if matches!(
                            event.state,
                            coterm_remote::RemoteTerminalState::Exited
                                | coterm_remote::RemoteTerminalState::Lost
                        ) =>
                    {
                        listener.remove(&event.machine_id, &event.terminal_id);
                    }
                    Ok(RemoteEvent::MachineStatus { machine })
                        if machine.status == coterm_remote::RemoteMachineStatus::Offline =>
                    {
                        listener.remove_machine(&machine.id);
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // The next WebSocket resync replaces each VT screen. No
                        // terminal content is logged merely because a listener lagged.
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        let sync = Arc::clone(self);
        tauri::async_runtime::spawn(async move { sync.sync_all().await });
    }

    pub fn register(&self, info: RemoteTerminalInfo) -> String {
        let id = pane_id(&info.machine_id, &info.id);
        let inserted = {
            let mut panes = lock(&self.panes);
            match panes.get_mut(&id) {
                Some(pane) => {
                    pane.cwd = info.cwd;
                    pane.agent_profile = info.agent_profile.clone();
                    pane.state = info.pty_state;
                    pane.screen_rule_id = info.screen_rule_id;
                    pane.cols = info.cols;
                    pane.rows = info.rows;
                    pane.screen.resize(info.cols, info.rows);
                    false
                }
                None => {
                    panes.insert(id.clone(), RemotePane::new(&info));
                    true
                }
            }
        };
        if inserted && let Some(mailbox) = lock(&self.mailbox).clone() {
            mailbox.on_spawn(&id, info.agent_profile.as_deref());
        }
        id
    }

    pub fn note_machine(&self, machine: &RemoteMachine) {
        lock(&self.machine_names).insert(machine.id.clone(), machine.name.clone());
    }

    pub async fn sync_machine(&self, machine_id: &str) -> Result<(), RemoteError> {
        if let Some(machine) = self
            .hub
            .list_machines()
            .await
            .into_iter()
            .find(|machine| machine.id == machine_id)
        {
            self.note_machine(&machine);
        }
        let terminals = self.hub.list_terminals(machine_id).await?;
        let live_ids = terminals
            .iter()
            .filter(|info| info.alive)
            .map(|info| pane_id(machine_id, &info.id))
            .collect::<std::collections::HashSet<_>>();
        let stale = lock(&self.panes)
            .iter()
            .filter(|(id, pane)| pane.machine_id == machine_id && !live_ids.contains(*id))
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in stale {
            self.remove_id(&id);
        }
        for info in terminals.into_iter().filter(|info| info.alive) {
            self.register(info.clone());
            self.hub.attach_terminal(machine_id, &info.id).await?;
        }
        Ok(())
    }

    pub fn forget_machine(&self, machine_id: &str) {
        lock(&self.machine_names).remove(machine_id);
        self.remove_machine(machine_id);
    }

    pub fn remove_machine(&self, machine_id: &str) {
        let ids = lock(&self.panes)
            .iter()
            .filter(|(_, pane)| pane.machine_id == machine_id)
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in ids {
            self.remove_id(&id);
        }
    }

    pub async fn sync_all(&self) {
        for machine in self.hub.list_machines().await {
            if let Err(error) = self.sync_machine(&machine.id).await {
                tracing::debug!(
                    target = "coterm::remote",
                    machine_id = machine.id,
                    %error,
                    "Remote pane discovery is waiting for its machine"
                );
            }
        }
    }

    pub fn state(&self, id: &str) -> Option<PtyState> {
        lock(&self.panes).get(id).map(|pane| pane.state)
    }

    fn output(&self, machine_id: &str, terminal_id: &str, data: &str, reset: bool) {
        let id = pane_id(machine_id, terminal_id);
        {
            let mut panes = lock(&self.panes);
            let Some(pane) = panes.get_mut(&id) else {
                return;
            };
            if reset {
                pane.screen = VtScreen::new(pane.cols, pane.rows);
            }
            pane.screen.ingest(data);
        }
        if let Some(wait) = lock(&self.session_wait).clone() {
            wait.on_output_with_replace(&id, data, reset);
        }
        if let Some(mailbox) = lock(&self.mailbox).clone() {
            mailbox.refresh(&id);
        }
    }

    fn state_changed(
        &self,
        machine_id: &str,
        terminal_id: &str,
        state: PtyState,
        agent_profile: Option<String>,
        screen_rule_id: Option<String>,
    ) {
        let id = pane_id(machine_id, terminal_id);
        {
            let mut panes = lock(&self.panes);
            let Some(pane) = panes.get_mut(&id) else {
                return;
            };
            pane.state = state;
            pane.agent_profile = agent_profile.clone().or(pane.agent_profile.clone());
            pane.screen_rule_id = screen_rule_id;
        }
        if let Some(mailbox) = lock(&self.mailbox).clone() {
            if let Some(profile) = agent_profile {
                mailbox.on_marked_agent(&id, &profile);
            }
            mailbox.refresh(&id);
        }
        if let Some(wait) = lock(&self.session_wait).clone() {
            wait.on_state(&id, state);
        }
    }

    fn receive_mail(&self, machine_id: &str, terminal_id: &str, to: &str, text: &str) {
        let id = pane_id(machine_id, terminal_id);
        let Some(mailbox) = lock(&self.mailbox).clone() else {
            return;
        };
        let outcome = mailbox.send(&id, to, text);
        if !outcome.ok {
            tracing::warn!(
                target = "coterm::remote",
                machine_id,
                terminal_id,
                code = outcome.code.as_deref().unwrap_or("unknown"),
                "Remote reply could not enter the home mailbox"
            );
        }
    }

    fn remove(&self, machine_id: &str, terminal_id: &str) {
        self.remove_id(&pane_id(machine_id, terminal_id));
    }

    fn remove_id(&self, id: &str) {
        lock(&self.panes).remove(id);
        if let Some(wait) = lock(&self.session_wait).clone() {
            wait.on_exit(id);
        }
        if let Some(mailbox) = lock(&self.mailbox).clone() {
            mailbox.release(id);
        }
    }
}

impl MailboxBindings for RemoteMailbox {
    fn get_state(&self, terminal_id: &str) -> Option<PtyState> {
        self.state(terminal_id)
    }

    fn get_context(&self, terminal_id: &str) -> Option<MailboxTerminalContext> {
        lock(&self.panes)
            .get(terminal_id)
            .map(|pane| MailboxTerminalContext {
                agent_profile: Some(
                    pane.agent_profile
                        .clone()
                        .unwrap_or_else(|| "remote-shell".to_owned()),
                ),
                cwd: pane.cwd.clone(),
                project_id: format!("remote:{}", pane.machine_id),
            })
    }

    fn remote_machine_name(&self, terminal_id: &str) -> Option<String> {
        let machine_id = lock(&self.panes).get(terminal_id)?.machine_id.clone();
        Some(
            lock(&self.machine_names)
                .get(&machine_id)
                .cloned()
                .unwrap_or(machine_id),
        )
    }

    fn get_screen_rule_id(&self, terminal_id: &str) -> Option<String> {
        lock(&self.panes)
            .get(terminal_id)
            .and_then(|pane| pane.screen_rule_id.clone())
    }

    fn screen_text(&self, terminal_id: &str) -> Option<String> {
        lock(&self.panes)
            .get(terminal_id)
            .map(|pane| pane.screen.snapshot().text())
    }

    fn assign_agent(
        &self,
        terminal_id: &str,
        agent_profile: &str,
        _handle: &str,
    ) -> Result<(), String> {
        let mut panes = lock(&self.panes);
        let pane = panes
            .get_mut(terminal_id)
            .ok_or_else(|| "remote terminal unavailable".to_owned())?;
        pane.agent_profile = Some(agent_profile.to_owned());
        Ok(())
    }

    fn deliver(&self, terminal_id: &str, data: &str) -> bool {
        let Some((machine_id, remote_id)) = split_pane_id(terminal_id) else {
            return false;
        };
        self.hub
            .try_agent_mail(machine_id, remote_id, data.to_owned())
            .is_ok()
    }
}

pub fn pane_id(machine_id: &str, terminal_id: &str) -> String {
    format!("{ID_PREFIX}{machine_id}:{terminal_id}")
}

fn split_pane_id(id: &str) -> Option<(&str, &str)> {
    id.strip_prefix(ID_PREFIX)?.split_once(':')
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().expect("remote mailbox mutex poisoned")
}

#[cfg(test)]
mod tests {
    use super::{pane_id, split_pane_id};

    #[test]
    fn remote_ids_round_trip_without_confusing_local_uuids() {
        let id = pane_id("machine-1", "terminal-2");
        assert_eq!(id, "remote:machine-1:terminal-2");
        assert_eq!(split_pane_id(&id), Some(("machine-1", "terminal-2")));
        assert_eq!(split_pane_id("machine-1"), None);
    }
}
