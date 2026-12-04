use coterm_contracts::EventName;
use serde_json::Value;
use tokio::sync::broadcast;

/// Main-process event channels. Cold-start timings stay internal; the other
/// channels retain their existing renderer wire names.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum EventChannel {
    Stream,
    TerminalData,
    TerminalExit,
    TerminalListChanged,
    TerminalGeometryChanged,
    TerminalCommand,
    PtyStateChanged,
    UsageChanged,
    BrowserArtifactSaved,
    ProfilesChanged,
    AttentionChanged,
    DockLayoutChanged,
    AgentApiWorldChanged,
    /// RemoteHub events use their existing direct Tauri forwarding on desktop;
    /// these internal channels additionally mirror them to authenticated /live.
    RemoteMachineStatus,
    RemoteTerminalOutput,
    RemoteTerminalState,
    RemoteTerminalOpened,
    ColdStartTiming,
}

impl EventChannel {
    /// Returns the public IPC event name, or `None` for internal-only events.
    pub const fn renderer_name(self) -> Option<EventName> {
        let name = match self {
            Self::Stream => "stream:event",
            Self::TerminalData => "terminal:data",
            Self::TerminalExit => "terminal:exit",
            Self::TerminalListChanged => "terminal:list-changed",
            Self::TerminalGeometryChanged => "terminal:geometry-changed",
            Self::TerminalCommand => "terminal:command-finished",
            Self::PtyStateChanged => "terminal:pty-state-changed",
            Self::UsageChanged => "usage:changed",
            Self::BrowserArtifactSaved => "browser-artifact:saved",
            Self::ProfilesChanged => "profiles:changed",
            Self::AttentionChanged => "attention:changed",
            Self::DockLayoutChanged => "dock:layout-changed",
            Self::AgentApiWorldChanged => "agentapi:world-changed",
            Self::RemoteMachineStatus
            | Self::RemoteTerminalOutput
            | Self::RemoteTerminalState
            | Self::RemoteTerminalOpened
            | Self::ColdStartTiming => return None,
        };
        Some(EventName::new(name))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AppEvent {
    pub channel: EventChannel,
    pub payload: Value,
}

#[derive(Clone, Debug)]
pub struct AppEventBus {
    sender: broadcast::Sender<AppEvent>,
}

impl Default for AppEventBus {
    fn default() -> Self {
        Self::new(1_024)
    }
}

impl AppEventBus {
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "event bus capacity must be positive");
        let (sender, _) = broadcast::channel(capacity);
        Self { sender }
    }

    /// Publishes to all current subscribers. As with Node's EventEmitter,
    /// publishing without subscribers is a successful no-op.
    pub fn emit(&self, channel: EventChannel, payload: Value) -> usize {
        if self.sender.receiver_count() == 0 {
            return 0;
        }
        self.sender.send(AppEvent { channel, payload }).unwrap_or(0)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<AppEvent> {
        self.sender.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::{AppEventBus, EventChannel};
    use serde_json::json;
    use tokio::sync::broadcast::error::RecvError;

    #[test]
    fn event_bus_maps_all_public_channels_and_keeps_cold_start_private() {
        let public = [
            (EventChannel::Stream, "stream:event"),
            (EventChannel::TerminalData, "terminal:data"),
            (EventChannel::TerminalExit, "terminal:exit"),
            (EventChannel::TerminalListChanged, "terminal:list-changed"),
            (
                EventChannel::TerminalGeometryChanged,
                "terminal:geometry-changed",
            ),
            (EventChannel::TerminalCommand, "terminal:command-finished"),
            (EventChannel::PtyStateChanged, "terminal:pty-state-changed"),
            (EventChannel::UsageChanged, "usage:changed"),
            (EventChannel::BrowserArtifactSaved, "browser-artifact:saved"),
            (EventChannel::ProfilesChanged, "profiles:changed"),
            (EventChannel::AttentionChanged, "attention:changed"),
            (EventChannel::DockLayoutChanged, "dock:layout-changed"),
            (EventChannel::AgentApiWorldChanged, "agentapi:world-changed"),
        ];
        for (channel, wire_name) in public {
            assert_eq!(channel.renderer_name().unwrap().as_str(), wire_name);
        }
        assert_eq!(EventChannel::ColdStartTiming.renderer_name(), None);
    }

    #[tokio::test]
    async fn event_bus_broadcasts_the_complete_payload_to_every_subscriber() {
        let bus = AppEventBus::default();
        let mut first = bus.subscribe();
        let mut second = bus.subscribe();
        let payload = json!({"terminalId":"terminal-1","data":"繁體中文 🦀","revision":3});

        assert_eq!(
            bus.emit(EventChannel::TerminalData, payload.clone()),
            2,
            "both subscribers should receive the event"
        );
        for receiver in [&mut first, &mut second] {
            let event = receiver.recv().await.unwrap();
            assert_eq!(event.channel, EventChannel::TerminalData);
            assert_eq!(event.payload, payload);
        }
        assert_eq!(bus.emit(EventChannel::Stream, json!({})), 2);
    }

    #[tokio::test]
    async fn event_bus_reports_lag_without_blocking_or_losing_the_latest_item() {
        let bus = AppEventBus::new(1);
        let mut receiver = bus.subscribe();
        bus.emit(EventChannel::ProfilesChanged, json!([{"id":"first"}]));
        bus.emit(EventChannel::ProfilesChanged, json!([{"id":"latest"}]));

        assert!(matches!(receiver.recv().await, Err(RecvError::Lagged(1))));
        let event = receiver.recv().await.unwrap();
        assert_eq!(event.payload, json!([{"id":"latest"}]));
    }

    #[test]
    fn event_bus_without_subscribers_is_a_noop() {
        let bus = AppEventBus::default();
        assert_eq!(bus.emit(EventChannel::AttentionChanged, json!({})), 0);
    }
}
