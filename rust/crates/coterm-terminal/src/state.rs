use coterm_contracts::dto::{PtyState, PtyStateSource};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegacyPtyState {
    Idle,
    ShellReady,
    LlmRunning,
}

pub fn is_attention_state(state: PtyState) -> bool {
    matches!(
        state,
        PtyState::WaitingInput | PtyState::ApprovalRequired | PtyState::Blocked | PtyState::Error
    )
}

pub fn pty_state_source_authority(source: PtyStateSource) -> u8 {
    match source {
        PtyStateSource::Heuristic => 0,
        PtyStateSource::Screen | PtyStateSource::Jev => 1,
        PtyStateSource::Osc => 2,
        PtyStateSource::Broker | PtyStateSource::Provider | PtyStateSource::Process => 3,
    }
}

/// Attention has stronger retention than ordinary state changes. In particular,
/// ambiguous terminal activity must not erase a question, approval or hard error.
pub fn can_transition_to(
    current: Option<PtyState>,
    candidate: PtyState,
    source: PtyStateSource,
    current_source: Option<PtyStateSource>,
) -> bool {
    let Some(current) = current else {
        return true;
    };
    if current == candidate {
        return false;
    }
    if is_attention_state(current) {
        let soft = |source| matches!(source, PtyStateSource::Screen | PtyStateSource::Heuristic);
        if current == PtyState::Error && current_source.is_some_and(soft) && soft(source) {
            return true;
        }
        if matches!(
            source,
            PtyStateSource::Heuristic | PtyStateSource::Screen | PtyStateSource::Jev
        ) {
            return false;
        }
        if current_source.is_some_and(|current_source| {
            pty_state_source_authority(source) < pty_state_source_authority(current_source)
        }) {
            return false;
        }
    }
    true
}

pub fn to_legacy_pty_state(state: Option<PtyState>) -> LegacyPtyState {
    match state {
        Some(PtyState::Starting | PtyState::Running) => LegacyPtyState::LlmRunning,
        Some(
            PtyState::WaitingInput
            | PtyState::ApprovalRequired
            | PtyState::Blocked
            | PtyState::Error,
        ) => LegacyPtyState::LlmRunning,
        Some(PtyState::Done) | None => LegacyPtyState::Idle,
        // Reserved for the canonical shell-ready state; currently no such enum
        // value exists, so every non-agent canonical state maps exactly as above.
    }
}

pub fn is_interruptible(state: Option<PtyState>) -> bool {
    state == Some(PtyState::Running)
}

pub fn is_agent_working(state: Option<PtyState>) -> bool {
    matches!(state, Some(PtyState::Starting | PtyState::Running))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc_state_activity_transition_authority_protects_attention() {
        for source in [
            PtyStateSource::Heuristic,
            PtyStateSource::Screen,
            PtyStateSource::Jev,
        ] {
            for current in [
                PtyState::WaitingInput,
                PtyState::ApprovalRequired,
                PtyState::Blocked,
                PtyState::Error,
            ] {
                assert!(!can_transition_to(
                    Some(current),
                    PtyState::Running,
                    source,
                    Some(PtyStateSource::Provider),
                ));
            }
        }
        assert!(!can_transition_to(
            Some(PtyState::ApprovalRequired),
            PtyState::Done,
            PtyStateSource::Osc,
            Some(PtyStateSource::Broker),
        ));
        assert!(can_transition_to(
            Some(PtyState::ApprovalRequired),
            PtyState::Done,
            PtyStateSource::Provider,
            Some(PtyStateSource::Broker),
        ));
        assert!(can_transition_to(
            Some(PtyState::Error),
            PtyState::Running,
            PtyStateSource::Heuristic,
            Some(PtyStateSource::Screen),
        ));
        assert!(!can_transition_to(
            Some(PtyState::Error),
            PtyState::Running,
            PtyStateSource::Osc,
            Some(PtyStateSource::Process),
        ));
        assert!(!can_transition_to(
            Some(PtyState::Running),
            PtyState::Running,
            PtyStateSource::Provider,
            Some(PtyStateSource::Provider),
        ));
    }

    #[test]
    fn osc_state_activity_legacy_mapping_and_interrupt_guards_match_contract() {
        assert_eq!(to_legacy_pty_state(None), LegacyPtyState::Idle);
        for state in [PtyState::Starting, PtyState::Running] {
            assert_eq!(to_legacy_pty_state(Some(state)), LegacyPtyState::LlmRunning);
            assert!(is_agent_working(Some(state)));
        }
        for state in [
            PtyState::WaitingInput,
            PtyState::ApprovalRequired,
            PtyState::Blocked,
            PtyState::Error,
        ] {
            assert_eq!(to_legacy_pty_state(Some(state)), LegacyPtyState::LlmRunning);
            assert!(is_attention_state(state));
            assert!(!is_interruptible(Some(state)));
            assert!(!is_agent_working(Some(state)));
        }
        assert_eq!(
            to_legacy_pty_state(Some(PtyState::Done)),
            LegacyPtyState::Idle
        );
        assert!(is_interruptible(Some(PtyState::Running)));
        assert!(!is_interruptible(Some(PtyState::Starting)));
    }
}
