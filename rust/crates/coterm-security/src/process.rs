//! Process creation flags shared by synchronous and asynchronous child spawns.

/// Adds `CREATE_NO_WINDOW` on Windows and leaves the command unchanged elsewhere.
///
/// Use [`NoConsoleWindow::no_console_window_with_flags`] when the child also needs
/// flags such as `CREATE_NEW_PROCESS_GROUP`; the flag sets are OR-ed rather than
/// replacing one another. ConPTY children are intentionally excluded because the
/// pseudoconsole owns their console attachment.
pub trait NoConsoleWindow: Sized {
    #[must_use]
    fn no_console_window(self) -> Self {
        self.no_console_window_with_flags(0)
    }

    #[must_use]
    fn no_console_window_with_flags(self, creation_flags: u32) -> Self;
}

#[cfg(any(windows, test))]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(any(windows, test))]
const fn with_no_console_window(creation_flags: u32) -> u32 {
    creation_flags | CREATE_NO_WINDOW
}

impl NoConsoleWindow for std::process::Command {
    #[cfg_attr(not(windows), allow(unused_mut))]
    fn no_console_window_with_flags(mut self, creation_flags: u32) -> Self {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            self.creation_flags(with_no_console_window(creation_flags));
        }
        #[cfg(not(windows))]
        let _ = creation_flags;
        self
    }
}

impl NoConsoleWindow for tokio::process::Command {
    #[cfg_attr(not(windows), allow(unused_mut))]
    fn no_console_window_with_flags(mut self, creation_flags: u32) -> Self {
        #[cfg(windows)]
        self.creation_flags(with_no_console_window(creation_flags));
        #[cfg(not(windows))]
        let _ = creation_flags;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(windows))]
    #[test]
    fn non_windows_commands_are_unchanged() {
        let command = std::process::Command::new("coterm-test").no_console_window();
        assert_eq!(command.get_program(), "coterm-test");

        let command = tokio::process::Command::new("coterm-test").no_console_window();
        assert_eq!(command.as_std().get_program(), "coterm-test");
    }

    #[test]
    fn no_console_window_preserves_additional_windows_flags() {
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        let existing = CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS;
        assert_eq!(
            with_no_console_window(existing),
            existing | CREATE_NO_WINDOW
        );
        assert_eq!(
            with_no_console_window(existing) & existing,
            existing,
            "existing creation flags must not be clobbered"
        );

        #[cfg(windows)]
        {
            let _ = std::process::Command::new("cmd")
                .no_console_window_with_flags(CREATE_NEW_PROCESS_GROUP);
            let _ = tokio::process::Command::new("cmd")
                .no_console_window_with_flags(CREATE_NEW_PROCESS_GROUP);
        }
    }
}
