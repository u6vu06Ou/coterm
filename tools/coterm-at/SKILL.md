---
name: coterm-at
description: Exchange messages and read replies from agents in other Coterm panes via the cot CLI (cot @handle [--wait] <message>, cot read @handle, cot name, cot who). Use when coordinating across local or ssh/remote panes or when a pane line starting with [@handle] arrives.
---

<!-- coterm-managed: coterm-at v3 -->

# Coterm pane mail (@-mentions)

Your handle is the `$COTERM_AGENT_HANDLE` env var (e.g. `claude-1`). Lines another pane typed into THIS conversation start with `[@handle]` — that is their handle.

Send from this pane:

```
cot @codex-2 tests green, your turn to review
cot @linux-vm --wait --timeout 60 investigate and send me the result
cot read @linux-vm
cot who
```

`cot who` lists open panes: handle, profile, state, cwd. A Claude Code TUI in an
ssh pane is detected automatically. `cot read` prints its visible screen, which
is how you read a reply when the remote machine has no `cot`. `--wait` sends,
requires a new turn to run and become idle after send (default 120s,
`--timeout` 1–300s), then prints only the new/changed reply screen lines.
`cot name <terminalId> <handle>` manually names any pane if detection did not
find it; use `cot who` to identify its handle afterward.

Rules:

- Reply ONLY with a result, a blocker, or a direct question. Never send acks, thanks, or "will do".
- One line, 500 chars max. Details belong in files, not mail.
- You are an agent: no passwords, no approvals, no "please confirm" to a peer.
- Mail lands even while the target pane is mid-turn — the agent queues it and reads it at its next step. It is held only while the target shows an approval prompt or a menu.
- Mail that arrives while you are busy shows up as a queued user line starting with `[@handle]`; while you are idle it arrives as the next user turn.
- If you get "pair paused" or "rate limit", STOP mailing that pane and keep working locally.
- `cot` without `--wait`/`read` prints one short line (e.g. `sent -> @codex-2`, `queued -> @codex-2`; queued means the target is showing an approval or menu). Wait prints the new reply; read prints the current visible screen. Exit code 2 = not sent; the output line says why.
