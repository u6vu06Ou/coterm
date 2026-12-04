use coterm_contracts::dto::{
    Conversation, CreateConversationInput, CreateProjectInput, NormalizedEvent, Project,
    PtyStateChangedPayload, TerminalDataPayload,
};
use coterm_contracts::event::{PtyStateChanged, StreamEvent, TerminalData};
use coterm_contracts::invoke::{CreateConversation, CreateProject};
use coterm_contracts::{EventContract, InvokeContract};

fn assert_invoke<C: InvokeContract>() {}
fn assert_event<E: EventContract>() {}

#[test]
fn invoke_markers_bind_names_to_their_input_and_output_dtos() {
    fn project<C: InvokeContract<Input = CreateProjectInput, Output = Project>>() {}
    fn conversation<C: InvokeContract<Input = CreateConversationInput, Output = Conversation>>() {}

    project::<CreateProject>();
    conversation::<CreateConversation>();
    assert_invoke::<CreateProject>();
    assert_invoke::<CreateConversation>();
    assert_eq!(CreateProject::NAME.as_str(), "projects:create");
    assert_eq!(CreateConversation::NAME.as_str(), "conversations:create");
}

#[test]
fn event_markers_bind_existing_channels_to_payload_dtos() {
    fn stream<E: EventContract<Payload = NormalizedEvent>>() {}
    fn terminal<E: EventContract<Payload = TerminalDataPayload>>() {}
    fn state<E: EventContract<Payload = PtyStateChangedPayload>>() {}

    stream::<StreamEvent>();
    terminal::<TerminalData>();
    state::<PtyStateChanged>();
    assert_event::<StreamEvent>();
    assert_event::<TerminalData>();
    assert_event::<PtyStateChanged>();
    assert_eq!(StreamEvent::NAME.as_str(), "stream:event");
    assert_eq!(TerminalData::NAME.as_str(), "terminal:data");
    assert_eq!(PtyStateChanged::NAME.as_str(), "terminal:pty-state-changed");
}
