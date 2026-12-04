# Research: phone pairing and multi-machine control — herdr, Orca, MausBot

How three coding-agent workspaces do (1) phone login/pairing (QR or short code) and
(2) multi-machine control. Researched 2026-11-23. herdr was inspected locally from its
own help output and public docs (no server started, no config touched, no machine
connected). WebSearch was unavailable this session, so web claims come from fetched
docs/repository pages. Every claim carries its source in parentheses.

## herdr — `~/.local/bin/herdr` ("terminal workspace manager for AI coding agents")

- **Phone pairing: none.** The command surface has no phone/mobile/pair/QR feature
  (`herdr --help`). The docs index lists no mobile page and states remote coverage is
  "SSH, reattachment, saved machines, and remote attach" (https://herdr.dev/llms.txt).
  A strings scan of the binary finds only `mobile_width_threshold` — "Terminal width at
  or below which Herdr uses the mobile single-column layout" (strings of the herdr
  binary) — a narrow-window layout, not a companion app.
- **Multi-machine model:** saved SSH machines managed as `list/status/reconnect/add/
  rename/remove/enable/disable` (`herdr machine --help`). Pairing with a machine is a
  setup run, not an exchange of secrets: the user confirms plain SSH (`ssh workbox`),
  runs `herdr machine add workbox` locally, and Herdr installs/starts the remote server
  over SSH after confirmation; "no separate documented command to run on the remote
  host; installation and startup happen over SSH"
  (https://raw.githubusercontent.com/herdrdev/herdr/v0.9.5/docs/next/website/src/content/docs/connecting-machines.mdx).
- **What is saved:** each profile holds "an opaque ID, label, SSH target, explicit
  remote session, and enabled state"; Herdr "does not store passwords, private keys,
  agent tickets, or SSH control sockets in the catalog" (connecting-machines.mdx).
- **Auth:** "Herdr performs no app-level password, token, or key exchange" —
  authentication stays with OpenSSH, and "Host-key checking is unchanged; an unknown or
  changed host key remains Attention" (connecting-machines.mdx). With
  `remote.manage_ssh_config=true` the client reuses one approved OpenSSH connection
  with `ControlPersist 600`, an idle timeout that is "not MFA validity"
  (connecting-machines.mdx).
- **Remote attach:** `herdr --remote workbox` — "the remote server owns the running
  panes and sends their terminal content and session state over SSH" while the local
  client renders the UI (https://raw.githubusercontent.com/herdrdev/herdr/v0.9.5/docs/next/website/src/content/docs/persistence-remote.mdx).
  Local custom keybindings are omitted because "they would execute on the remote host"
  (persistence-remote.mdx).
- **Operations:** each machine "keeps its own Herdr server, sessions, and running
  processes"; one lost connection does not disconnect the others; switching is
  `prefix+w` in the sidebar. Non-TUI automation targets a saved profile directly:
  `herdr --machine <label-or-id> agent list` (connecting-machines.mdx). Named sessions
  each get "its own panes, tabs, workspaces, sockets, and runtime state"
  (`herdr session --help`; persistence-remote.mdx).
- **Other security choices:** Herdr "does not copy local command plugins, configuration,
  executables, or secrets to SSH hosts"; background connections "never answer prompts or
  install, update, restart, or hand off a server"; agent forwarding is opt-in — "Herdr
  does not enable forwarding for you" (connecting-machines.mdx).

## Orca — stablyai/orca (Electron agent IDE, docs at orca.dev)

The product about coding agents/terminals is Orca GUI at https://github.com/stablyai/orca
("Bots inside your agent IDE"; "Orca lets you run a fleet of bots with your own
subscription"; MIT, SignPath-signed Windows builds). Disambiguation: `lhjnano/orcatui` is
"a TUI port of Orca GUI"; a daemon-mode Orca owns "the PTYs + session state" and clients
are "GUI + terminal + mobile" (https://github.com/lhjnano/orcatui).

- **Pairing flow:** "On desktop, open Orca's pairing flow from the account / status
  menu" — "Orca shows a one-time pairing code"; on the phone "open the Orca companion
  app and choose **Pair**, then paste the code", or follow a deep link from the desktop
  into the mobile pairing screen (https://orca.dev/docs/mobile). A QR is generated for
  scanning; "An unused phone QR code expires after 10 minutes; generate a new one if
  needed" (https://orca.dev/docs/mobile).
- **Secret lifetime / reuse:** "Pairing codes expire after a few minutes"; the code is
  one-time and "stops working once the paired device saves its own sign-in"; the
  exchange "establishes a device token for that phone", a persistent bearer token —
  revocation means "the desktop no longer accepts this device token"
  (https://orca.dev/docs/mobile).
- **Device list / revoke:** revocation is desktop-led ("after desktop cleared paired
  devices"); "Existing paired devices are unaffected"; on the phone each host card has
  a **⋯** menu with **Remove**, **Edit**, **Connect** (https://orca.dev/docs/mobile).
- **Network path:** "phone and desktop must share a network path (LAN, Tailscale, or the
  pairing path you used)"; "Prefer **Orca Relay** for pairing when it is available —
  sign-in is required for Relay only"; "The local network address picker is optional on
  Relay". The paired desktop owns the work: "The paired desktop owns the agent
  sessions", and closing the desktop drops a direct/LAN session
  (https://orca.dev/docs/mobile).
- **Multi-machine:** "Remote Orca Servers are beta" — the server "keeps the projects,
  worktrees, terminals, tabs, provider accounts, and agent sessions" and "agents keep
  running when the client laptop sleeps or disconnects"; the laptop is only a viewer.
  A server is reachable over a private address (a Tailscale `100.x.y.z` IP), or headless
  via `orca serve --pairing-address <addr>` (https://orca.dev/docs/remote-servers).
  Also full-window SSH: "work on any SSH host, or give a worktree its own cloud VM"
  (https://github.com/stablyai/orca).
- **Remote-server auth:** the server prints an access link ("Treat it like a password")
  that the client pastes; "Orca creates a separate, revocable token for each paired
  client"; grants appear under **Shared Server Access**, the trash button revokes one
  and "Active clients using that grant are disconnected immediately"; "Generating
  another link replaces the previous **unused** link" (https://orca.dev/docs/remote-servers).
- **Security choices:** "Do not forward the Orca port directly to the public internet";
  acceptable transports are "Tailscale, WireGuard, a trusted LAN, SSH forwarding, or an
  authenticated tunnel"; "Do not select `127.0.0.1` for another computer"
  (https://orca.dev/docs/remote-servers).

## OpenMausBot / MausBot — milind-soni/OpenMausBot (Supamaus Software)

The coding-agent product named MausBot is "The open-source Grok Bot alternative: your
own team of AI bots, in a chat app", where each bot is "a real agent — Claude or Codex
running locally under the hood"; "Not affiliated with xAI, Meta, OpenAI or Manus"
(https://github.com/milind-soni/OpenMausBot). Official site www.mausbot.com; the phone
companion docs live at docs.openmausbot.com.

- **Pairing flow:** "The desktop opens a two-minute pairing window with a high-entropy
  QR credential and a six-digit manual fallback"; the phone scans the QR or types the
  code; "Redeeming either closes the window and returns a separate per-device token
  stored in iOS Keychain" (https://docs.openmausbot.com/docs/mobile/ios-companion).
- **Secret lifetime:** the credential window is two minutes; the computer stores "only a
  digest of the device token" (never the raw token); token expiry itself is unstated
  (https://docs.openmausbot.com/docs/mobile/ios-companion). No pairing link is used for
  the phone flow.
- **Device list / revoke:** no device-list screen is documented; "Revoking the phone
  from desktop Settings invalidates future requests"
  (https://docs.openmausbot.com/docs/mobile/ios-companion).
- **Web fallback:** "The web UI can also be installed from Safari or Chrome as a
  standalone phone app"; "A browser works on either phone. A phone cannot use a
  localhost link" (https://github.com/milind-soni/OpenMausBot).
- **Network path:** "Bonjour discovery and direct HTTP" on the same Wi-Fi; remote via
  "Tailscale on both devices with the computer's MagicDNS name"; hosted via a
  desktop email sign-in that provisions "a private Cloudflare Tunnel address" while the
  phone "still pairs to that specific computer"; "LAN and Tailscale remain available
  without a MausBot account" (https://docs.openmausbot.com/docs/mobile/ios-companion).
  The agent harness itself is local: "One small harness server on `127.0.0.1` owns every
  agent process" (https://github.com/milind-soni/OpenMausBot).
- **Desktop↔server pairing instead of phone pairing:** `serve` "prints one pairing
  link; paste it into the desktop app under **＋ → Connect to a server**", with entry
  methods `--public-url` (behind your own cloudflared/Caddy/nginx), `--domain`,
  `--tailscale`, `--lan`, or `--tunnel` for "a free MausBot web address"; "Phone access
  is optional and defaults to skipping"; `--no-pair` "suppresses phone prompts and
  invitations but does not disable a saved remote connection"
  (https://github.com/milind-soni/OpenMausBot).
- **Multi-machine:** "Any desktop build can also open the bots of another Windows,
  macOS, or Ubuntu computer over Tailscale" (https://github.com/milind-soni/OpenMausBot).
  Within a host, "Computer placement is explicit per bot and can be changed without
  changing its model": "This computer | None", "Local VM | Containerized desktop",
  "Boat cloud computer | Hosted remote desktop", "Self-hosted VPS | Hardened container
  over SSH"; the Screen panel can "show live frames while an agent works" and bots hand
  website sign-ins back via a **Sign in needed** card
  (https://docs.openmausbot.com/docs/computers).
- **Security choices:** "Transcripts, keys, and events live in `~/.openmausbot`, not a
  cloud"; "A permission broker turns every risky action into a decision you make";
  "Secrets are write-only: the UI only ever sees 'configured' flags"; CLI keys are
  "saved as plaintext, not encrypted" in private `config.json` (`0600` on Unix);
  Wayland host control stays disabled while an upstream issue is open — "the app never
  starts it and clears legacy opt-ins", a fail-closed choice
  (https://github.com/milind-soni/OpenMausBot). The phone-facing sidecar has a
  "default-deny route allowlist": "Provider keys, pairing administration, Local VM
  lifecycle, webhook secrets, team import/export" and internal peer-agent routes
  "remain unreachable from the phone"
  (https://docs.openmausbot.com/docs/mobile/ios-companion).

## Comparison

| Aspect | herdr | Orca | MausBot (OpenMausBot) |
|---|---|---|---|
| Phone companion app | None documented | Yes (iOS/Android store links) | iOS companion + PWA web UI |
| Pairing surface | — | One-time code / QR, deep link | Two-minute window: QR + 6-digit fallback |
| Pairing lifetime | — | Code/QR expires ~10 min; single-use | 2-minute window; closes on redemption |
| Long-lived credential | None (SSH keys only) | Per-phone device token (bearer) | Per-device token in iOS Keychain; server keeps digest only |
| Device list / revoke | — (nothing to revoke) | Desktop "cleared paired devices"; per-host Remove | Revoke in desktop Settings; no list screen documented |
| Network path (phone/desktop) | SSH only | LAN, Tailscale, Orca Relay (account sign-in) | Bonjour LAN HTTP, Tailscale MagicDNS, account Cloudflare Tunnel |
| Multi-machine model | Saved SSH machine catalog; per-machine server; sidebar switching; `--machine` one-shots | Remote Orca Server (beta) owns sessions; SSH hosts; per-worktree cloud VM | Per-bot machine modes (local/VM/cloud/VPS over SSH); open another computer's bots over Tailscale |
| Remote auth | OpenSSH; host-key checking unchanged | Access link "like a password" mints revocable per-client token | Pairing link pasted into desktop; pin-to-computer pairing |
| Notable security choice | No app-level auth; catalog stores no secrets; no copied plugins/secrets | "Do not forward the Orca port to the public internet"; private-network/tunnel only | Default-deny phone route allowlist; write-only secrets; fail-closed Wayland |

## Takeaways for Coterm

1. **The convergent pairing shape** (Orca + MausBot): a desktop-generated short-lived,
   single-use, high-entropy secret shown as QR *plus* a short-code fallback
   (6 digits), redeemed once, minting a long-lived per-device token. Coterm's existing
   authenticated `/api/rpc` + `/live` path and Access-token auth
   (`rust/crates/coterm-web`) are the natural place for such an exchange.
2. **Two-minute to ten-minute pairing windows** are the norm; the window closes on
   redemption, and a new code can be regenerated at will.
3. **Store only a digest** of the device token server-side (MausBot); device tokens live
   in the phone's Keychain. Revocation from desktop settings invalidates only that
   device ("Existing paired devices are unaffected" — Orca).
4. **Laundry-list of revocation UX:** device-scoped grants (Orca's Shared Server Access)
   that disconnect active clients immediately on revoke beat a global secret rotation.
5. **Decouple identity from transport:** both Orca and MausBot keep LAN and Tailscale
   paths usable without any account, adding an optional relay (Orca Relay / MausBot's
   Cloudflare Tunnel) where account sign-in is required. Coterm's localhost-first stance
   suits the same split.
6. **Wi-Fi pairing alone is fragile:** all three (two having it, herdr by omission)
   frame remote reachability first (Tailscale/overlay), with Bonjour/mDNS explicitly
   not crossing subnets. A Lan-only pairing gate plus Tailscale-first guidance matches.
7. **herdr's radical simplicity is also an option:** no app-level pairing at all — the
   saved machine catalog holds only label/target/session metadata, authentication stays
   with OpenSSH host-key checking, and no secrets enter the catalog. Cheapest to
   maintain, but permanently desktop-only.
8. **Keep pairing-admin out of the mobile API surface** (MausBot's default-deny
   allowlist) — the paired token should map to a minimal RPC whitelist, not control
   plane or credential routes.
9. **Fail-closed degradation** (MausBot disabling Wayland host control until an upstream
   fix lands; Orca blocking too-old mobile protocol versions "mobile blocks that host")
   fits Coterm's rule of never relaxing a security boundary to unblock a feature.
10. **Desktop stays the agent-session owner** in every model that has a phone; the phone
    monitors, replies, approves and interrupts only — a scope Coterm's approvals system
    could mirror with a read + approve permission tier.
