# Security policy

## What Verre can access

Verre is a local process. It starts the coding-agent CLIs installed on your
machine (Claude Code, Codex, Kiro, Antigravity, Devin, and custom ACP agents) as
child processes with your own permissions, and it serves the UI on `127.0.0.1`.
Everything Verre stores goes under `~/.verre` (`VERRE_HOME` overrides it), except quick chats and voice models when the user picks another folder for them in Settings → Storage;
the agents' own session stores are opened read-only. Renaming or deleting a
conversation, which the user starts and confirms, runs the agent's own command
for it (for example Codex `thread/delete` or `agy conversations clean`), so the
agent changes its own records; only this computer and devices that manage it
can delete. Verre never silently writes
hidden config into project workspaces — only explicit, user-triggered actions
touch a workspace.

Verre never sees agent credentials: sign-in happens inside each agent's own
flow. Remote access is off until the user turns it on, and goes through one of:
the user's own Tailscale network (`tailscale serve`), a reverse proxy the user
runs, or a selected local/private network interface. Only local/private network access adds a listener: it binds
one chosen private RFC 1918 IPv4 interface or recognized VPN interface in `100.64.0.0/10` (such as Tailscale or ZeroTier; never `0.0.0.0`, a public address, or an unrecognized carrier CGNAT link),
serves plain HTTP, and is meant for trusted local networks or private VPNs only. Requests on that
listener are never treated as local, whatever their `Host` header says, and a
device paired there is accepted only there, because its session crossed the
network unencrypted. Every request requires the local token or a paired-device
bearer session token (`Authorization: Bearer` on HTTP and `app.hello` on
WebSocket; Verre sets no cookies). Remote access turns itself back on at launch
only when the user enabled **Resume remote access at launch** and it was on when
Verre last quit; local network access resumes only at the address it was turned
on at.

Voice input and optional built-in AI polishing stay completely offline on the
machine unless the user sets a custom transcription or cleanup endpoint under
Settings → Voice; Verre then sends only the recording or dictated transcript
(plus explicit user terms and extra instructions configured in Settings → Voice,
never implicit workspace or agent names) to that URL and nowhere else. Endpoint
URLs cannot carry credentials, and redirects from them are not followed.

Push notifications reach a paired device only after it turns them on for
itself. Verre then posts to that browser's push service, and only to the
services of Apple, Google, Mozilla and Microsoft. Each message is encrypted for
the subscribing browser (RFC 8291) and signed with a key Verre keeps in
`state.json` (RFC 8292); it carries the thread title and a short status.

Linux headless servers can opt in to desktop SSH sign-in with
`verre serve --ssh-login`. The CLI helper gets a one-time ticket through an
private Unix socket in the service data directory, with kernel-verified matching effective user IDs on
both ends. The ticket is valid for 60 seconds and can only be redeemed once
at that instance's existing local authentication endpoint. The server
keeps pending ticket hashes in memory and the desktop does not save the
ticket or request the startup token. Successful redemption grants a normal
local session, not the narrower paired-device permissions. Keep the flag
off if you do not want Verre login available to SSH users of the service
account. SSH users limited to port forwarding cannot request a ticket.

Linux `verre serve --local-control` enables a separate private Unix socket for
status and completion metadata. It checks the Linux user of each peer. Metadata
cannot return prompts, answers, logs, paths or credentials. The separate
`--control-results` flag also lets **any process with same-user socket access**
read a bounded assistant answer by thread and completion ID. That text is
user data and can contain secrets: do not enable this flag for a status-only
consumer. Neither mode can run commands, change a session or approve a request.
The socket is off by default, not exposed by the web API or desktop SSH tunnel,
and its initialization failure does not stop Verre. See [the exact scope and
retention](docs/local-control.md).

## Local data & raw wire logs (`~/.verre`)

- **`config.json`**: application settings (`Settings`), including agent paths,
  custom ACP commands, voice config, and notification preferences.
- **`state.json`**: local bootstrap token, SHA-256 hashes of local/paired
  session tokens (plaintext paired tokens are never stored), per-device UI
  preferences and push subscriptions, the push signing key, thread/project
  overlays, cached agent options, and rate-limit snapshots.
- **`desktop-recovery.json`**: the local desktop window's last thread ID, text drafts, file mentions and pending send IDs. Attachments stay in memory. The file is private to the host and unavailable through paired-device APIs.
- **`index.db`**: SQLite + FTS5 index of thread summaries, parent/child link
  evidence, and searchable message text. Disposable; deleting it rebuilds from
  the agents' native stores. Free pages are given back hourly once they reach
  64 MiB and a quarter of the file.
- **`raw/<sha256(thread_id)>.jsonl`**: wire log (`spawn`, `sent`, `received`,
  `stderr`) for sessions attached in Verre:
  - Kept in a 4 MiB per-session ring buffer in memory; oldest entries are
    dropped first while preserving the initial launch/handshake prefix.
    `threads.raw` defaults to 500 lines (max 5,000).
  - On disk only the logs changed in the last 7 days are kept, at most 32 MiB
    in total, newest first. Settings → Storage can clear them all. A session's
    log goes with the session when its agent no longer lists it.
  - **Redaction**: `spawn` entries replace all environment override values with
    `<redacted>`; Codex multiplexed `config/read` responses are replaced with
    `{"id": ..., "redacted": true}`. Regular prompts, agent replies, and tool
    payloads are recorded verbatim so you can verify zero injection.
- **`logs/core.log`**: diagnostic core log. At 256 KiB it is renamed to `core.log.1`, replacing the previous one. Voice transcriptions are logged by length, peak level and character count only; the recognised text is never written.
- On Unix, `~/.verre` directories use mode `0700` and files use mode `0600`.

## Paired-device (remote) boundaries

Paired remote browsers share the UI over HTTPS with strict host-only guards:

- **Allowed**: list/search/open/fork/rollback/rewind threads, send/steer/queue
  or interrupt turns, answer approvals/questions, inspect raw logs, view
  read-only Git status/diff/worktrees and file previews (capped at 256 KiB text /
  4 MiB raster image) **only inside known project roots**, save that device's
  own UI preferences, turn push notifications on or off for itself, revoke
  its own pairing, and remove a manually added project that has no sessions
  (`projects.remove`, which only narrows what remote devices can reach).
- **Optional HTTPS management pairing**: a separate, explicitly generated code grants directory listing, `projects.add`, and a limited `settings.update` (agent enabled flags, idle timeout and notifications). Adding a project expands what **all paired devices** can reach. Only use this with a device you trust to access the host. The API checks the grant against the stored device on each privileged call. Ordinary codes, existing pairings and LAN devices never receive this grant. Revoke the device to remove it.
- **Host-only (blocked remotely)**: reading files outside known projects, changing launch commands or environment variables,
  `agents.authenticate`, `workspace.openExternal`, `voice.install` /
  `voice.uninstall`, `remote.set` / `remote.createPairing`, `app.notify`,
  `app.setBadge`, and `app.installUpdate`. `settings.get` masks all agent
  environment variable values as `***`.

## Reporting a vulnerability

Please report vulnerabilities privately through GitHub Security Advisories on
this repository (the **Security** tab → **Report a vulnerability**). Do not
open a public issue for a vulnerability.

Include the Verre version, your OS, the agent(s) involved and steps to
reproduce. Remove tokens and personal paths from any logs you attach. The
project is volunteer-maintained; there is no bug bounty.

## Supported versions

Only the latest release receives security fixes.
