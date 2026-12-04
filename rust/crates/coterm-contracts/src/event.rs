use crate::EventName;
use crate::dto::{NormalizedEvent, PtyStateChangedPayload, TerminalDataPayload};

/// Compile-time association between an existing IPC channel and its payload.
pub trait EventContract {
    const NAME: EventName;
    type Payload;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct StreamEvent;

impl EventContract for StreamEvent {
    const NAME: EventName = EventName::new("stream:event");
    type Payload = NormalizedEvent;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TerminalData;

impl EventContract for TerminalData {
    const NAME: EventName = EventName::new("terminal:data");
    type Payload = TerminalDataPayload;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct PtyStateChanged;

impl EventContract for PtyStateChanged {
    const NAME: EventName = EventName::new("terminal:pty-state-changed");
    type Payload = PtyStateChangedPayload;
}
