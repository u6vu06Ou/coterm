// Input protocols belong to the foreground TUI, not to the pane's lifetime.
// Keep this byte-for-byte aligned with coterm-terminal::dec_modes::
// SHELL_INPUT_MODES_RESET. These sequences are written to xterm only, never to
// the PTY, after a shell prompt and at the end of every authoritative replay.
export const SHELL_INPUT_MODES_RESET =
  "\x1b[?1000l" + // X11 click tracking
  "\x1b[?1002l" + // drag tracking
  "\x1b[?1003l" + // any-event tracking
  "\x1b[?1004l" + // focus reporting
  "\x1b[?1005l" + // UTF-8 coordinates
  "\x1b[?1006l" + // SGR coordinates
  "\x1b[?1015l" + // urxvt coordinates
  "\x1b[?2004l"; // bracketed paste

/** Append the reset to the same ordered write as replay so live output cannot
 * slip between restored TUI modes and the shell-safe boundary. */
export function withTerminalInputSafetyReset(data: string): string {
  return data + SHELL_INPUT_MODES_RESET;
}
