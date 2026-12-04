# Remote machines M1 — shared contract

Single source of truth for the M1 teammates (daemon, desktop backend, renderer).
Change it only together with every side that uses it. Background: `docs/remote/DESIGN.md`.

## Topology

```
Windows desktop Coterm ──ssh -N -L <free local port>:127.0.0.1:<remotePort> <alias>──▶ VM sshd
        (client)          http://127.0.0.1:<local port>                           coterm-headless
                                                                                  127.0.0.1:<remotePort>
```

- Daemon binds `127.0.0.1` only. Default port 18420, configurable within 18000–18999;
  8787, 4003, 7681, 8799, 8800 are always rejected.
- SSH carries encryption; the daemon speaks plain HTTP/WS on loopback.
- Auth: per-machine bearer token from pairing. Daemon stores only SHA-256 hashes.

## Daemon HTTP API (JSON, camelCase)

| Method | Path | Auth | Body → Response |
|---|---|---|---|
| GET | `/health` | none | → `{ "ok": true, "version": "<crate version>", "daemonId": "<stable uuid>" }` |
| POST | `/pair/redeem` | none, rate-limited | `{ "code": "ABCD2345", "deviceName": "home-pc" }` → `{ "deviceId", "token" }` (token shown once) |
| GET | `/terminals` | bearer | → `[TerminalInfo]` |
| POST | `/terminals` | bearer | `{ "cols": 120, "rows": 32, "cwd"?: string, "title"?: string }` → `TerminalInfo` (shell = remote user's login shell) |
| DELETE | `/terminals/{id}` | bearer | → 204 |
| POST | `/devices/self/revoke` | bearer | → 204; the calling token stops working immediately |
| GET | `/terminals/{id}/stream` | bearer (Authorization header) | WebSocket upgrade, see below |

`TerminalInfo = { "id", "title", "cols", "rows", "alive": bool, "exitCode": number|null, "createdAt": RFC3339, "cwd": string, "agentProfile": string|null, "ptyState": PtyState, "screenRuleId": string|null }`

Errors: 401 missing/invalid/revoked token (WS closes with 4401 if revoked mid-stream),
404 unknown terminal, 429 pairing lockout, 400 bad input. Tokens never appear in URLs or logs.

Local admin (daemon host only): `coterm-headless pair` issues a new 8-char code (120 s,
single use, 5 wrong tries → lockout + code invalidated); `coterm-headless devices list|revoke <id>`.

## Terminal stream (WebSocket text frames, JSON)

Server → client:
- `{ "type": "snapshot", "data": "<recent scrollback, VT>", "seq": n }` — first frame on every
  (re)attach; renderer resets the screen and writes it.
- `{ "type": "output", "data": "...", "seq": n }` — `seq` strictly increasing per terminal.
- `{ "type": "state", "state": PtyState, "agentProfile": string|null, "screenRuleId": string|null }` — canonical agent state and newly detected Claude/Codex profile for shared `cot` handles.
- `{ "type": "exit", "exitCode": n }`
- `{ "type": "error", "message": "..." }`

Client → server:
- `{ "type": "input", "data": "..." }` (UTF-8 text, including pasted text)
- `{ "type": "resize", "cols": n, "rows": n }` (1..=1000)

Remote PTYs survive WebSocket disconnects; they end only on exit, DELETE, or daemon shutdown.
Server pings every 15 s. Client reconnect backoff: 1 s doubling to 30 s.
Backpressure: bounded per-socket queue; a client that falls behind gets a fresh `snapshot`
instead of unbounded buffering.

## Desktop side

- Machine list (non-secret: `id, name, sshAlias, remotePort, color`) lives in a JSON file under
  Coterm userData (`remote-machines.json`), not in SQLite.
- Per-machine token: Windows Credential Manager (`keyring` crate, Windows native store).
  Other desktop platforms: a 0600 file under userData (documented M1 gap). Never in logs or DB.
- Tunnel: system `ssh -N -o ExitOnForwardFailure=yes -o ServerAliveInterval=15
  -o BatchMode=yes -L 127.0.0.1:<free port>:127.0.0.1:<remotePort> <sshAlias>`; on Windows
  spawned with `CREATE_NO_WINDOW`; monitored, restarted with backoff 1 s → 30 s, killed on app exit.

## Renderer API (`AiTerminalApi.remote`, implemented in `src/renderer/src/api/tauri-api.ts`)

```ts
type RemoteMachineStatus = "connected" | "connecting" | "offline";
interface RemoteMachine {
  id: string; name: string; sshAlias: string; remotePort: number; color: string;
  status: RemoteMachineStatus; lastError: string | null;
}
interface RemoteTerminalInfo {
  id: string; machineId: string; title: string; alive: boolean; cols: number; rows: number;
}
type RemoteTerminalState = "attached" | "detached" | "exited" | "lost";
interface RemoteApi {
  listMachines(): Promise<RemoteMachine[]>;
  addMachine(input: { name: string; sshAlias: string; remotePort?: number; code: string }): Promise<RemoteMachine>;
  removeMachine(machineId: string): Promise<void>; // revoke on daemon if reachable, then forget locally
  listTerminals(machineId: string): Promise<RemoteTerminalInfo[]>;
  openTerminal(machineId: string, size: { cols: number; rows: number }): Promise<RemoteTerminalInfo>;
  attachTerminal(machineId: string, terminalId: string): Promise<void>; // snapshot arrives as output
  write(machineId: string, terminalId: string, data: string): Promise<void>;
  resize(machineId: string, terminalId: string, cols: number, rows: number): Promise<void>;
  closeTerminal(machineId: string, terminalId: string): Promise<void>;
  onMachineStatus(cb: (machine: RemoteMachine) => void): () => void;
  onTerminalOutput(cb: (e: { machineId: string; terminalId: string; data: string; reset: boolean }) => void): () => void;
  onTerminalState(cb: (e: { machineId: string; terminalId: string; state: RemoteTerminalState;
    exitCode: number | null; message: string | null }) => void): () => void;
}
```

`reset: true` marks a snapshot: clear the xterm screen before writing. State meanings:
`detached` = link down, keep the screen, block input, show a banner; `attached` = live again;
`lost` = the remote PTY no longer exists after reconnect; `exited` = shell exited.
The browser/mobile `AiTerminalApi` returns a typed "not supported" error for `remote` in M1.
