use std::fmt;

/// A validated request name in the existing `namespace:action[:detail]` form.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct InvokeName(&'static str);

impl InvokeName {
    /// Constructs a name from a backend-owned string literal.
    ///
    /// Invalid literals panic at compile time when used in an associated
    /// constant. Renderer input is never used to construct command names.
    pub const fn new(value: &'static str) -> Self {
        assert!(is_valid_wire_name(value), "invalid invoke name");
        Self(value)
    }

    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

impl fmt::Display for InvokeName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}

/// A validated main-to-renderer event channel name.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct EventName(&'static str);

impl EventName {
    /// Constructs an event name with the same syntax rules as invoke names.
    pub const fn new(value: &'static str) -> Self {
        assert!(is_valid_wire_name(value), "invalid event name");
        Self(value)
    }

    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

impl fmt::Display for EventName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}

const fn is_valid_wire_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() {
        return false;
    }

    let mut index = 0;
    let mut saw_separator = false;
    let mut at_segment_start = true;
    while index < bytes.len() {
        let byte = bytes[index];
        if at_segment_start {
            if !byte.is_ascii_lowercase() {
                return false;
            }
            at_segment_start = false;
        } else if byte == b':' {
            saw_separator = true;
            at_segment_start = true;
        } else if byte.is_ascii_lowercase() || byte.is_ascii_digit() {
            // Ordinary segment character.
        } else if byte == b'-' {
            if index + 1 == bytes.len() || bytes[index + 1] == b':' {
                return false;
            }
        } else {
            return false;
        }
        index += 1;
    }

    saw_separator && !at_segment_start
}

#[cfg(test)]
mod tests {
    use super::{EventName, InvokeName};

    const BOOTSTRAP: InvokeName = InvokeName::new("app:bootstrap");
    const STREAM_EVENT: EventName = EventName::new("stream:event");

    #[test]
    fn static_names_preserve_the_electron_wire_names() {
        assert_eq!(BOOTSTRAP.as_str(), "app:bootstrap");
        assert_eq!(STREAM_EVENT.as_str(), "stream:event");
        assert_eq!(BOOTSTRAP.to_string(), "app:bootstrap");
    }

    #[test]
    fn invalid_dynamic_names_are_rejected() {
        let invalid = [
            "",
            "bootstrap",
            "App:bootstrap",
            "app:Bootstrap",
            "app::bootstrap",
            ":bootstrap",
            "app:",
            "app:bootstrap_again",
            "app:diagnostics:",
            "app:bad-",
            "app:bad--",
        ];
        for value in invalid {
            assert!(
                !super::is_valid_wire_name(value),
                "unexpectedly accepted {value:?}"
            );
        }
        assert!(super::is_valid_wire_name("app:diagnostics:export"));
        assert!(super::is_valid_wire_name("user-input:resolve"));
    }
}
