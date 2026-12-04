// Minimal stand-in for a bottom-pinned TUI (Claude Code behind Windows ConPTY):
// it keeps a 4-row prompt/status block on the PTY's LAST rows using absolute
// cursor addressing, and redraws it on every SIGWINCH and on a short timer.
// A viewer whose xterm grid differs from the PTY grid shows stale or clamped
// copies of that block, which is exactly the phone corruption this guards.
const out = process.stdout;
let tick = 0;
for (let i = 1; i <= 40; i += 1) out.write(`history line ${i}\r\n`);
const draw = () => {
  const rows = out.rows || 24;
  const cols = out.columns || 80;
  tick += 1;
  const rule = "-".repeat(Math.max(1, Math.min(cols, 40)));
  const lines = [rule, "> TUI_PROMPT", rule, `TUI_STATUS ${rows}x${cols}`];
  let frame = "\x1b7";
  lines.forEach((line, index) => {
    frame += `\x1b[${rows - lines.length + 1 + index};1H\x1b[2K${line}`;
  });
  frame += "\x1b8";
  out.write(frame);
};
// Like Claude Code, a resize clears the screen and repaints at the new size.
process.on("SIGWINCH", () => {
  out.write("\x1b[2J");
  draw();
});
draw();
setInterval(draw, 300);
setTimeout(() => process.exit(0), 120_000);
