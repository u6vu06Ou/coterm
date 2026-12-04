# coterm-remote / coterm-headless

M1 paired-device daemon for remote login-shell PTYs. The default build has no
Tauri, keyring, GUI, or desktop database dependency. Terminals use
`coterm-terminal::PtyManager`, including its sanitized child environment and
bounded recovery scrollback.

## Run and stop

```sh
cargo run -p coterm-remote --bin coterm-headless -- serve \
  --port 18420 --data-dir "$HOME/.local/share/coterm-headless"
coterm-headless stop --data-dir "$HOME/.local/share/coterm-headless"
```

`serve` is the default subcommand. The listener is **127.0.0.1 only**, defaults
to port 18420, accepts 18000–18999, and always rejects 8787, 4003, 7681, 8799,
and 8800. Startup prints an eight-character, single-use pairing code and its
expiry (120 seconds). SIGINT/SIGTERM or `stop` closes sockets, kills PTYs, saves
hashed devices, removes runtime files, and exits zero.

On a Linux server, `scripts/remote/coterm-headless.sh {start|stop|status|pair|logs}`
provides a no-systemd wrapper. `start` builds the release binary when missing or
outdated and launches it with `nohup`. Set `COTERM_HEADLESS_PORT` or
`COTERM_HEADLESS_DATA_DIR` to override its defaults.

## Windows 11 (normal user, fully headless)

A remote Windows work PC needs **no OpenSSH Server, service, firewall change, machine-wide
install, or administrator rights**. Its built-in Windows OpenSSH client makes an
outbound connection through an existing SSH alias in `~/.ssh/config` (e.g. `my-server`, including any
Cloudflare Access `ProxyCommand` already configured there). The
daemon supervises this reverse forward and restarts it with 1-second exponential
backoff capped at 30 seconds:

```text
ssh -N -o ExitOnForwardFailure=yes -o ServerAliveInterval=15 `
    -o ServerAliveCountMax=3 -o BatchMode=yes `
    -R 127.0.0.1:18421:127.0.0.1:18420 my-server
```

Your primary Coterm adds the machine using the same SSH relay alias (`my-server`) and sets `remotePort`
to **18421** (or whatever reverse port you chose). The M1 client already supports a per-machine remote port, so no
desktop change is needed. Port 18420 is reserved for the default headless daemon port and is
rejected as a reverse-bind port; reverse ports otherwise use 18000–18999.

Build both executables from the repository root. No Tauri, desktop session, or
administrator rights are required:

```powershell
cargo build --release -p coterm-remote --bins
# Or build through the wrapper:
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\remote\coterm-headless.ps1 build
```

Use the same wrapper with PowerShell 5.1 or `pwsh` 7. Substitute `pwsh` for
`powershell` below if desired. `-Port` defaults to 18420 and `-DataDir` defaults
to `%LOCALAPPDATA%\coterm-headless`; both parameters work with every subcommand.

```powershell
$wrapper = ".\scripts\remote\coterm-headless.ps1"
powershell -NoProfile -ExecutionPolicy Bypass -File $wrapper start -ReverseSsh my-server -ReversePort 18421
powershell -NoProfile -ExecutionPolicy Bypass -File $wrapper status
powershell -NoProfile -ExecutionPolicy Bypass -File $wrapper pair
powershell -NoProfile -ExecutionPolicy Bypass -File $wrapper devices
powershell -NoProfile -ExecutionPolicy Bypass -File $wrapper logs
powershell -NoProfile -ExecutionPolicy Bypass -File $wrapper stop
powershell -NoProfile -ExecutionPolicy Bypass -File $wrapper start -Port 18431 -DataDir "$env:LOCALAPPDATA\coterm-headless-test"
```

`start` builds missing executables, waits for loopback health metadata, and
prints a fresh short-lived pairing code. `-ReverseSsh` / `-ReversePort` are saved
in `reverse-tunnel.json` in the data directory, so later `start` and
`install-autostart` commands reuse them; pass `-ReverseSsh ''` to disable and
forget the reverse tunnel. `status` reports the supervisor phase, SSH pid,
restart delay, and redacted last error. The equivalent direct daemon options are
`coterm-headless serve --reverse-ssh my-server --reverse-port 18421` (also accepted by
`coterm-headlessw`; `--reverse-port` defaults to 18421 when the alias is given).
The wrapper launches the GUI-subsystem `coterm-headlessw.exe serve`, the
counterpart of `coterm-headless.exe`; it accepts only `serve` and its options
and writes redacted logs only
to the data directory. The GUI subsystem does **not** prevent ConPTY child
creation: portable-pty attaches each shell to its pseudoconsole and does not use
`CREATE_NEW_CONSOLE`, so neither a parent console nor a child console window is
needed. Terminal creation uses the same `resolve_shell` profiles as the desktop:
PowerShell 7 (`pwsh`) first, falling back to Windows PowerShell 5.1 if `pwsh`
cannot start. Ctrl-C, Ctrl-Break, console close/logoff/shutdown, and the admin
`stop` route all use the graceful shutdown path, which also terminates and reaps
the supervised reverse SSH child.

For automatic start in the current user's interactive logon session (not as a
service, and without storing a password or requesting elevation):

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File $wrapper install-autostart
powershell -NoProfile -ExecutionPolicy Bypass -File $wrapper uninstall-autostart
```

This registers or removes the `Coterm Headless Daemon` Task Scheduler entry with
an Interactive, limited-run-level current-user principal. If registration is
denied or Task Scheduler is unavailable, installation falls back to a shortcut
in that user's Startup folder that directly launches the GUI-subsystem binary;
uninstall removes either form. The daemon still binds
only `127.0.0.1`; expose it to another machine through SSH/Cloudflare Tunnel as
before, never by changing the bind address.

Data, hash-only device state, the stable `daemon-id`, `reverse-tunnel.json`,
runtime admin files, and `daemon.log` live under
`%LOCALAPPDATA%\coterm-headless` by default. New files
inherit the current-user profile ACL (there is no custom ACL or unsafe code);
runtime admin files are removed on clean shutdown. Use the wrapper's `logs`
subcommand to inspect the log.

## Pairing and administration

Run these on the daemon host; `--port` and `--data-dir` select a non-default instance:

```sh
coterm-headless pair                    # print a fresh code + Unix expiry
coterm-headless devices list           # id, name, created, last seen
coterm-headless devices revoke <deviceId>
coterm-headless stop
```

Redeem a code with unauthenticated `POST /pair/redeem` and
`{"code":"ABCD2345","deviceName":"home-pc"}`. The response's 256-bit bearer
`token` appears exactly once. Five wrong attempts lock the source for five
minutes and invalidate the offer; redemption also has a per-source request cap.
Use `Authorization: Bearer <token>` on REST and WebSocket upgrades, never a URL.

Routes: `GET /health`, `GET/POST /terminals`, `DELETE /terminals/{id}`,
`POST /devices/self/revoke`, and `GET /terminals/{id}/stream`. Terminal creation
accepts `cols`, `rows`, optional `cwd`/`title`. On Unix the default shell is the
remote user's `$SHELL`/passwd login shell (`-l`), not hardcoded bash. On Windows
it is `pwsh` 7 when it can start, otherwise Windows PowerShell 5.1.

Each WebSocket attach first receives `snapshot` with `seq`, then increasing-
`seq` `output`, and finally `exit`. PTYs survive disconnects and support multiple
readers. Slow sockets drop queued output and receive a fresh snapshot. The
server pings every 15 seconds. Revocation immediately denies requests and closes
that device's sockets with code 4401.

### Mirroring desktop sessions

The desktop composition root uses `start_daemon_with_manager` to share its existing
`PtyManager` only while the remote host service is running. `GET /terminals`
marks those entries with `"desktop": true` and reuses the same flushed snapshots
and PTY events as phone/browser mirroring. The standalone headless daemon does
not gain access to any desktop manager.

Desktop sessions support attach, snapshot/live output, input, and detach only.
The daemon rejects their `DELETE` with 403, and their WebSocket `resize` frames
are acknowledged without changing the PTY. **Size authority rule:** the work
machine's desktop keeps its size; home only renders the reported `cols`/`rows`.
Closing a home pane closes just its WebSocket attachment. Stopping sharing closes
all attachments but does not dispose the shared manager or kill desktop PTYs.

## Desktop client (`client` feature)


The Tauri backend enables `client`; the daemon binary leaves it disabled. Desktop
metadata lives in `<Coterm userData>/remote-machines.json` and contains no bearer
tokens. On Windows, tokens use the native Credential Manager through `keyring`
**3.6.3** with only its `windows-native` backend (service `coterm-remote`, account
= machine id). Other desktop platforms use one 0600 file per machine under
`<Coterm userData>/remote-secrets/` (directory 0700). This file-based store is the
intentional M1 gap, avoiding dbus/Secret Service build dependencies; it is not an
OS keychain. Tokens never enter SQLite, renderer events, or logs.

The client uses the system `ssh` with local forwarding and monitors `/health`.
`COTERM_REMOTE_SSH` overrides the executable for tests; `RemoteHub` also accepts
an explicit `TunnelOptions`, allowing integration tests to use a fake forwarder
without Tauri. Desktop shutdown and machine removal join and kill tunnel children.

## Data directory and security

Default: `$XDG_DATA_HOME/coterm-headless`, else `~/.local/share/coterm-headless`
(`%LOCALAPPDATA%\coterm-headless` on Windows). The directory is mode 0700 on
Unix; on Windows its inherited current-user profile ACL is retained.

- `daemon-id`: stable UUID returned by `/health`.
- `devices.json`: mode 0600 metadata and SHA-256 token hashes only.
- `admin-secret`: random 256-bit, mode 0600, regenerated at every start.
- `daemon.json` / `coterm-headless.pid`: local admin port and process id.
- `daemon.log`: redacted tracing; `daemon.stdout.log`: start-script console output.

The admin header is accepted only on loopback `/__admin/*` routes and is never a
device credential. Logs pass through `coterm-security` redaction and contain no
terminal content, raw tokens, or redeemed codes. Plain HTTP is intentional:
reach it through SSH forwarding or another protected tunnel, never a public bind.
