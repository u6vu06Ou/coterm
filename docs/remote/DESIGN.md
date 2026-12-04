# Coterm remote: device pairing and multi-machine control

Status: draft (2026-11-23). Decisions here rest on the closed-machine study in
`docs/remote/RESEARCH.md` (herdr / Orca / OpenMausBot); anchors below name today's code so
nothing invents an API. Coterm currently controls only the machine it runs on: a phone
reaches the mobile web UI over Tailscale by manually pasting a token, and there is no way
to reach another machine's panes. This design adds (1) QR pairing for phones and (2) a
herdr-style "Computers" sidebar over remote hosts.

## Q1 — Phone pairing

### Offer (desktop)

- **Settings → Pair a device** shows a QR of `https://<host>/pair#s=<secret>` plus an
  8-character fallback code (alphabet `ABCDEFGHJKLMNPQRSTUVWXYZ23456789` — no 0/O/1/I;
  prototype constant `CODE_ALPHABET`).
- The secret travels in the URL **fragment**, so it never hits server logs, intermediaries,
  or `Referer` headers; the phone reads it client-side only.
- Secret ≥128-bit (prototype: 256-bit random hex), **TTL 120 s**, **single-use**, **one
  outstanding offer at a time**; closing the dialog expires the offer.

### Redeem (phone → server)

- `POST /pair/redeem` (**new**): the phone posts the secret (or code) + device name and
  receives a long-lived **256-bit per-device token, returned exactly once**.
- Redemption holds the response (bounded ~60 s long-poll) while the desktop shows
  "**Phone X wants to pair — Allow?**". The token is issued only after Allow, so a
  shoulder-surfed QR redeemed from elsewhere mints nothing silently.
- Server storage: **SHA-256 hash of the token + device id/name/created/last_seen only** —
  the raw token is never persisted (MausBot's digest model, RESEARCH.md §MausBot).
- Phone side: the token is kept as an **`HttpOnly; Secure; SameSite=Strict` cookie**;
  PWA storage is the fallback (iOS Safari aggressively purges cookies — RESEARCH.md
  §MausBot).

### Store

- Prototype: offers in memory; devices in a version-1 JSON store of digests with `0600`
  perms (`PersistedDevices`, already implemented in `rust/crates/coterm-remote/src/pairing.rs`).
- Production: a **new SQLite table via a `coterm-storage` `Repository` migration** (v19;
  `CURRENT_SCHEMA_VERSION` is 18 today) — one ledger still owned by the composition root in
  `src-tauri/src/lib.rs`; no second DB owner, per the single-ledger rule.

### Permission tier

- Device tokens get a **read + reply + approve** tier: RPC reads, renderer-style pane input
  (the human-acknowledgement path, never `source:"automation"`), and approval answers.
- Explicitly excluded: pairing administration, `setSettings`, secrets/attachments writes.
- Implementation: a new device-scoped allowlist derived from the fixed `RPC_METHODS`
  whitelist (`rust/crates/coterm-web/src/rpc.rs`). The `/pair` routes live next to `/live`
  in `coterm-web`, **outside** the localhost `AGENT_PREFIX` gate in `agent_auth.rs` (the
  phone is remote by definition); Origin checks and the existing rate limiter still apply.

### Rate limiting

- **5 failed code attempts / 5 min per source → 5-minute lockout, and the outstanding code
  is invalidated** (already `PairingService::redeem_by_code`'s behavior).
- Plus a **global** failed-attempt cap per window, so one open offer is not ground down
  from rotating sources (new; rejects with the same 429 shape the server discloses).
- Failed secret attempts are also throttled: 128-bit entropy is not brute-forceable, but
  the endpoint should stay quiet under abuse.

### Network path

- Default **Tailscale**, the path the mobile UI already uses: WireGuard encryption, device
  ACLs as the outer gate, `tailscale serve` for HTTPS. Tailscale identity already has a
  first-class verifier (`TailscaleAccessVerifier` in `coterm-web`'s `access.rs`).
- LAN is optional and **off by default**. There is **no Coterm-hosted relay**.

### Threats

| Threat | Mitigation |
|---|---|
| QR shoulder-surfing | 120 s TTL + single-use + desktop **Allow** confirm before the token exists |
| Replay of the QR/secret | Redemption is one-time; the offer closes on first redeem; one outstanding offer |
| Token theft (phone lost) | Settings device list shows `last_seen`; **Revoke is immediate** and kills the live WS |
| Token theft (XSS in mobile UI) | `HttpOnly; Secure; SameSite=Strict` cookie keeps the token out of JS reach |
| Token theft (logs/egress) | Secret never leaves the fragment; server stores only the SHA-256; `redactEgress` already scrubs token-shaped values |
| Brute-forcing the short code | 5 fails/5 min per source → lockout + offer invalidated; global failed-attempt cap |
| Phishing QR (fake pairing page) | Phone displays and remembers the redeemed host and warns before redeeming a change; the token binds to the host named in the desktop Allow dialog |
| MITM on LAN | LAN is off by default; default path is WireGuard + `tailscale serve` TLS; the secret is never sent over clear HTTP |
| Stale devices | Banner in Settings for devices unseen 30+ days; explicit revoke remains the only destructive action |

## Q2 — "Computers / 工作機" sidebar

### Remote side: `coterm-headless`

- A Rust build **without the Tauri window**, reusing `coterm-terminal` (PTY lifecycle,
  250K recovery scrollback, OSC/DEC/`PtyState`) and `coterm-web` pieces (axum RPC +
  WebSocket); the prototype daemon grows in `rust/crates/coterm-remote/src/daemon.rs`.
- Binds **127.0.0.1 only**, port **18000–18999 (default 18420)**; its **own SQLite under
  its own userData directory** — a separate host means a separate ledger; it never opens
  the desktop's DB and vice versa.

### Link paths

- **Linux server / VM: Coterm manages an SSH local port-forward**
  (`ssh -N -L 18420:127.0.0.1:18420 my-server`), reusing the user's existing SSH config/keys on
  the **local** machine. Host-key checking stays OpenSSH's, unchanged (herdr's stance,
  RESEARCH.md §herdr).
- **Work Windows PC: reverse SSH or Cloudflare Tunnel + Cloudflare Access**, reached with
  `cloudflared access` TCP forwarding — the same verifier stack the desktop already
  supports (`cloudflare_access_verifier` in `access.rs`); Tailscale instead if installed.
- **Tailscale is the preferred alternative** when both ends have it (one overlay, no
  tunnel process to babysit).
- Invariant: **nothing from home is copied to the remote** — no API keys, SSH keys, or
  tokens; agents on the remote use the remote's own CLI logins (RESEARCH.md §herdr's
  no-copied-secrets rule, and the host-side credential boundary `coterm-security` keeps).

### Auth: pair a machine like a phone

- On the remote: `coterm-headless pair` prints a code + a QR URL.
- At home: **Settings → Computers → Add** → host + code → **explicit confirm**.
- Home stores the machine token in the **OS keychain (Windows Credential Manager)**; the
  remote stores only the SHA-256 hash — the same digest rule as phones.

### Protocol

- REST for the cheap control verbs: sessions list/create/close and agent state.
- **One WebSocket per machine** multiplexes per-pane output/input/resize.
- Every stream carries **sequence numbers**; on reconnect the client sends its last seq and
  the daemon **replays from the 250K recovery scrollback** it already keeps. This generalizes
  the replay-before-subscribe pattern of `live_socket.rs` to remote transports.
- Backpressure: **bounded per-pane queue**; a slow client **drops to a snapshot** of the
  pane instead of growing an unbounded buffer (same spirit as `MAX_BUFFERED_BYTES`).
- **Heartbeat ping every 15 s**; reconnect uses exponential backoff, **1 s → 30 s cap**.
- Latency budget: **keystroke → echo < 150 ms over VPN**, with **< 10 ms** local processing
  (ring replay + forward); the rest is network. Regression-test the local half.

### UI

- Sidebar section **"Computers"** with a status dot (connected / reconnecting / offline);
  each machine expands to its sessions (herdr's saved-machine catalog shape,
  RESEARCH.md §herdr).
- Remote panes carry a colored **machine badge** on the tab plus a border tint; the pane
  title is prefixed with the machine name (e.g. `my-server:`) so a lost terminal can never masquerade as local.
- On link drop the pane goes **read-only** with a **"Reconnecting…" banner** and keeps the
  last screen; **input is NOT buffered** — firing stale keystrokes into a half-reattached
  shell is worse than dropping them; the pane resumes automatically.

### Safety

Remote access is full shell access, so the posture is deliberately defensive: pairing is
explicit **on both ends**; **per-machine revoke** from Settings → Computers; an **audit log
of remote sessions on the remote** (`category:"audit"` lines, same logger conventions as
the desktop); and **approvals are still enforced remotely** — the remote host's own
`ApprovalBroker` answers on the remote machine, the desktop merely displays the prompt.

## Rejected options

- **Coterm-hosted relay** for phones or machines: we would have to run and trust a server;
  overlays already installed do the same job (Orca Relay needs account sign-in for exactly
  this — RESEARCH.md §Orca).
- **Exposing the daemon on 0.0.0.0 / the public internet**: puts the credential surface in
  reach of scanners and leans on app auth alone.
- **Raw router port-forward**: invisible to Coterm, bypasses Cloudflare Access / Tailscale
  identity, and silently rots with router changes.
- **Pure herdr model (no app-level pairing, SSH keys only)**: cheapest to maintain, but
  permanently desktop-only and gives the phone no path (RESEARCH.md §herdr).
- **MausBot-style hosted pairing web address behind email sign-in**: a new third-party
  account dependency for pairing we do not need (RESEARCH.md §MausBot).
- **Copying home secrets (API keys, SSH keys) to remotes**: contradicts the host-side
  credential boundary; every remote already has its own CLI logins.
- **6-digit numeric fallback code**: the entropy we can defend with rate limits alone;
  Orca gets away with ~10-min QRs and MausBot with 6 digits, but 8 unambiguous chars +
  120 s is strictly stronger (RESEARCH.md comparison table).
- **mDNS/Bonjour auto-discovery**: does not cross subnets (RESEARCH.md) and adds no
  security; Tailscale reachability already is the discovery mechanism.
- **Buffering user input during reconnect**: would replay stale keystrokes after the link
  recovers exactly when the user has stopped watching.

## Phased plan (one developer, working days)

| Phase | Scope | Effort | Verifiable exit check |
|---|---|---|---|
| **P1 Phone pairing** | Pairing routes + desktop confirm dialog + Settings device list/revoke + v19 `Repository` migration + scoped device tier + rate limits | **5–7 d** | Over Tailscale: phone scans QR → desktop Allow → token issued once and stored as a cookie; device listed with `last_seen`; revoke kills the live WS immediately; 5 wrong codes → lockout and offer invalidated; `cargo test -p` suites for the pairing routes pass |
| **P2 Headless daemon** | `coterm-headless` binary without Tauri; own userData SQLite; REST control; one multiplexed WS with seq replay, heartbeat, backoff | **7–10 d** | Integration test pairing → terminal → `echo hello` over WS; kill the `ssh -N -L` forward mid-stream → reconnect resumes from the last seq out of the 250K scrollback |
| **P3 Sidebar Computers + remote panes** | Computers section UI, machine badges/tinted tabs, read-only reconnect banner (no input buffering), machine token into Windows Credential Manager, per-machine revoke | **8–12 d** | `xvfb-run -a npm run test:tauri:e2e` drives home→VM: open a remote pane, drop the tunnel, banner shows with input locked, resume re-renders without lost output; measured keystroke→echo < 150 ms over VPN |
| **P4 Polish** | Windows service/autostart for the daemon, reconnect UX tuning, multi-hop reach (work PC, optionally via a relay host), remote-session audit log, docs | **5–8 d** | Windows box: daemon autostarts and survives re-login; remote audit lines visible on the remote; full `cargo test --workspace --all-features` + `npm run verify` green |

## Prototype status

`rust/crates/coterm-remote/` (deliberately unreferenced by the desktop composition root)
already carries the pairing module: `PairingService` with 120 s single-use offers, the
8-character code alphabet, SHA-256 JSON persistence with `0600` perms,
`redeem_by_secret` / `redeem_by_code`, source-scoped lockouts, `validate_token` /
`revoke_device`, and injectable clocks for tests. The `coterm-headless` binary and daemon
(`start_daemon` / `DaemonConfig`) and the integration test pairing → terminal →
`echo hello` over WebSocket are being built concurrently on this branch — the design above
is written to match that API. See crate README for details.

### Verification record (2026-11-23, Linux VM)

- `cargo test -p coterm-remote`: 18 unit + 1 integration pass (3 repeated runs). The
  integration test requires the shell's own `hello` output, not just the PTY echo of the
  typed command.
- `cargo test --workspace`: passes. In 2 of 6 full runs, one pre-existing timing-sensitive
  test in an untouched crate failed under parallel load (`coterm-providers`
  `codex_app_server_crash_and_turn_failure…`, `coterm-terminal`
  `osc_state_activity_notifications…`). Both pass 5/5 when run alone.
- `cargo check -p coterm-remote --target x86_64-pc-windows-gnu`: blocked by missing MinGW
  (`ring` build script: `failed to find tool "x86_64-w64-mingw32-gcc"`). Not verified on Windows.
