# Remote access

The computer running Verre hosts every agent session. Open **Settings → Remote access** on the host and pick a connection method. Paired browsers can browse threads, send or steer prompts, answer approval requests, view read-only diffs and files inside known project folders, and remove a manually added project that has no sessions.

Agent sign-in, launch configuration, external apps, voice model setup and managing pairings stay on the host. On a headless host, do them [through an SSH tunnel](#managing-a-headless-host). See [SECURITY.md](../SECURITY.md) for the full boundary list.

## Basics

- **Host sign-in:** if an agent asks for sign-in, complete it on the host and click **Check now** in the remote browser.
- **Persistent vs. one-tab pairing:** leave **Remember this browser** checked to reconnect from new tabs, or uncheck it on a shared device to keep the session in the current tab only. Give each device its own pairing so you can revoke one without affecting others.
- **Disconnect resilience:** drafts, file mentions, and pending send receipts stay intact across page reloads; images remain in the current page. If a send cannot be confirmed after a host restart or drop, Verre avoids duplicate sends and offers **Send anyway**.
- **Background host:** in the desktop app, under **Settings → General**, enable **Keep running when the window closes** so closing the window keeps the core online for paired devices, and **Start at sign-in** to have Verre waiting in the tray after the computer starts. Use **Quit** in the tray or menu bar to shut down.
- **Resume at launch:** remote access starts turned off. Turn on **Resume remote access at launch** under Settings → Remote access to have Verre restart it the same way when it was on as Verre last quit. Right after sign-in Verre retries for about a minute while Tailscale or Wi-Fi comes up; if it still fails, the reason appears under the switch. Stopping remote access yourself means it stays off next time.

## Tailscale Serve

Tailscale puts your devices on a private network (a *tailnet*) that works across Wi-Fi, mobile data, and NAT without opening router ports. The free personal plan is enough. Settings → Remote access shows these steps until it detects the first two are done, and rechecks when you switch back to Verre.

1. **Both devices on one tailnet.** Install Tailscale from [tailscale.com/download](https://tailscale.com/download) on the computer running Verre and on your phone (App Store or Google Play), and sign in to the same account on both. Keep the phone's Tailscale VPN switched on while you use Verre remotely.
2. **HTTPS certificates.** In the [admin console's DNS page](https://login.tailscale.com/admin/dns), turn on **MagicDNS** (on by default for new tailnets) and, under **HTTPS Certificates**, click **Enable HTTPS**. This is a one-time setting for the tailnet; it publishes your machine names in the public certificate transparency log. *(If you prefer not to enable MagicDNS or HTTPS certificates, you can still reach Verre over your Tailscale `100.x.x.x` IP directly via [Local or private network](#local-or-private-network) below, over plain HTTP without mobile voice input or push notifications.)*
3. **Start and pair.** In Verre, click **Start Tailscale Serve**, then **Pair a device**. On the phone, scan the QR code (or open the copied link, or visit the shown `https://<machine>.<tailnet>.ts.net:8443` address and enter the code). The code works once and expires in 10 minutes.

Verre serves over HTTPS port `8443` and leaves any existing service on that port untouched. Stopping remote access or quitting Verre tears down its Serve entry. Previously paired devices reconnect automatically once Serve is started again.

If pairing times out while the host already enrolled the device, click **Connect** again with the same code and device name to recover the session.

## Local or private network

For a phone on the same Wi-Fi, Ethernet, or a private overlay VPN such as Tailscale (without MagicDNS) or ZeroTier. When more than one private/VPN interface is available, pick the interface you want next to **Local or private network**, click **Start**, then **Pair a device**, and scan the code with the phone.

- The connection is plain HTTP and **not encrypted by Verre**: use it only on networks you trust (such as home Wi-Fi or a private encrypted VPN like Tailscale/ZeroTier). The pairing code still keeps other devices from taking control.
- Phone browsers allow the microphone and Web Push only over HTTPS, so voice input and push notifications are unavailable over plain HTTP.
- Verre lists only active private RFC 1918 (`10.x`, `172.16–31.x`, `192.168.x`) and recognized VPN overlay (`100.64.0.0/10` on Tailscale/ZeroTier/WireGuard) IPv4 interfaces and binds only the single chosen address (never `0.0.0.0`, a public IP, or an unrecognized carrier CGNAT address; same port as the desktop app when free). Windows asks about the firewall the first time; allow private networks.
- If the computer's address changes (another Wi-Fi network, a new DHCP lease), stop and start access again on the new interface, and reopen the new address on the phone. **Resume remote access at launch** brings access back only at the exact address it was turned on at.
- A phone paired over plain HTTP works only there. To use Tailscale Serve or an HTTPS reverse proxy from it, pair it again over that connection.

## Your own HTTPS reverse proxy

Point a private DNS name with a trusted TLS certificate at your reverse proxy, and forward HTTP plus WebSocket upgrades (`/api/ws`) to the loopback address shown in Settings. Keep the browser's `Host` header intact and let the proxy set `X-Forwarded-For`.

Minimal Caddy config:

```caddyfile
verre.example.net {
    tls /path/to/fullchain.pem /path/to/key.pem
    reverse_proxy 127.0.0.1:47600
}
```

Enter `https://verre.example.net` under **HTTPS reverse proxy**, click **Start**, and pair your client.

For unattended or headless use:

```sh
verre serve --port 47600 --remote-url https://verre.example.net
```

The Linux CLI on the Releases page is statically linked (`verre-cli-linux-x64`, `verre-cli-linux-arm64`), so the same file runs on Debian, Ubuntu, RHEL, Alpine and minimal container images. Install the system CA certificates (`apk add ca-certificates` on Alpine) so the update check can reach GitHub. Voice input is not available in this build.

To keep the desktop app on a fixed loopback port across restarts, set `"port": 47600` in `~/.verre/config.json`. Desktop launches start with remote access turned off; once you click **Start** again with the same URL, already paired devices reconnect.

## Connect from another desktop

In **Settings → Remote access → Connect to another Verre host**, enter the trusted host's HTTPS address, including its port. Omit the pairing code, URL path and any credentials. Click **Connect** and enter the pairing code in the separate window. Your local window stays open. Recent addresses are suggested on this device. The remote page has no access to the local desktop commands.

For regular chat, use **Pair a device**. To allow more access, on the host expand **Host management** under pairing and deliberately generate a management code. Give it only to a trusted device. It can browse host directories, add projects, enable or disable agents and change idle time and notifications. Adding a project makes it available to **all** paired devices. Management requires HTTPS. Existing pairings keep their original permissions. To change permissions, revoke the pairing and pair again with a new code.

## Connect from the desktop over SSH

1. Run `verre serve --port 47600` on the remote machine. Keep it running independently of the SSH login, for example as a systemd service. A user service configured to stop at logout will not keep work running. For a systemd user service that should survive the last logout, enable lingering if your host's policy allows it.
2. Set up and verify your remote host with the system OpenSSH client once. Verre uses existing OpenSSH configuration and non-interactive authentication (such as an SSH agent or an already usable key). It requires a trusted host key and never accepts an unknown or changed key. Configure a nonstandard SSH port, jump host, or IPv6 destination using an alias in your SSH config.
3. In the local desktop app, go to **Settings → Remote access → Connect over SSH**. Enter an SSH host or alias (for example, `alice@build`) and the remote **Verre** port (not the SSH port). For automatic sign-in, leave the token blank and enable the Linux option below. For an older server or a restricted SSH account, paste the token after `#token=` in the server's startup link. Treat it as a password. Recent host entries remember only the SSH destination and Verre port.

### Automatic sign-in on a Linux host

Run the updated server with `verre serve --port 47600 --ssh-login`. If you use a service manager, add the flag to its start command and apply it when it is safe to restart; restarting may interrupt work. Sign in over SSH as the same Linux user running Verre, with the `verre` CLI on that user's non-interactive SSH PATH and permission to run its helper command. If the service sets `VERRE_HOME`, the helper must see that same setting in the SSH login environment. No public listener is needed.

When the token is blank, the desktop uses the authenticated SSH connection to request a server-issued login ticket. The ticket is specific to that running Verre server, expires after 60 seconds and works once. It gives the same Verre access as a manual login. Neither the ticket nor the startup token is remembered by the desktop. The ticket lifetime does not limit the authenticated session or the running Agent task. The desktop opens the remote window only after authenticating. It tries one fresh ticket if the first is rejected or the reply is lost; it never retries the same ticket. If automatic sign-in is unavailable, the desktop reports it and you can supply the startup token instead. If the server cannot initialize its optional SSH login socket, it warns and continues serving manual login.

**Choose from SSH config** lists explicit `Host` aliases from the local desktop user's `~/.ssh/config` (on Windows, `%USERPROFILE%/.ssh/config`). It also follows supported `Include` entries inside that user's `.ssh` directory (wildcard includes only pick up `*.conf`, `config`, and `ssh_config` files). The list skips patterns such as `Host *.example.com`, exclusions, and system-wide configuration; enter any unlisted destination manually. The picker only fills the destination. It does not start SSH, apply `Match` rules, follow `IdentityFile` directives, read shell history, or replace the Verre token. OpenSSH still resolves the actual settings when you connect.

Verre opens a separate desktop window using the same conversation UI as the host. The desktop accepts connections only on a temporary local loopback listener; OpenSSH forwards each stream to the Verre port on remote loopback. The remote window does not get the local desktop's privileged commands. No public port, HTTPS pairing, or external browser is required for this connection.

In an SSH window, paste or drop local files into the composer, or select them
with the attachment picker. The files stay in the browser draft until you
press **Send**. Supported images still use inline image input; other files
travel over the existing authenticated SSH connection into the remote
`VERRE_HOME/attachments` directory, not into the project. The agent receives a
reference to the uploaded file. Ordinary files stream straight to disk without
a fixed per-file size limit, with up to eight per message. The store accepts one
upload at a time and by default holds up to 16 GiB total and up to 4096
attachments. When a completed upload would exceed either limit, Verre removes
the oldest stored attachments first (not other project files or files already
uploaded for the same draft). Set `VERRE_ATTACHMENT_QUOTA_GIB` on the remote
**service** to an integer to change its total byte quota; `0` removes the
configured byte quota, but the host still reserves 512 MiB of free disk
space. A new upload needs enough temporary disk space to finish before any old
attachments are removed. A slow active upload can continue beyond a minute;
an upload with no new data for
90 seconds is cancelled. Interrupted partial files are discarded, and the
next upload also recovers leftovers after a server crash.

The default remote location is `~/.verre/attachments`; with the desktop's
one-click install it is `~/.local/share/verre-desktop-managed/v1/state/attachments`.
Use `du -sh <attachment-directory>` to inspect usage on the host. Evicted
attachments are no longer available from old chats; keep a copy elsewhere if
you need it. HTTPS-paired browsers cannot use this upload route.

If the network drops while the window is open, Verre reconnects to the same local listener, which opens a fresh SSH stream. The chat resyncs with the remote core; it does not automatically resend an unconfirmed prompt. Closing the window closes its local tunnel only. To return after closing the app, select the saved host and the original conversation. If you are using manual sign-in, re-enter the token. Stopping or rebooting the remote host is different: ongoing work is not guaranteed to survive a remote service restart.

For a read-only handoff on the Linux host itself, see [local control and
result handoff](local-control.md). Its opt-in permissions are independent of
desktop SSH login; running a waiter never owns or keeps an Agent task alive.

## Managing a headless host

A browser on the host's own loopback address counts as the computer running Verre, so an SSH tunnel to the port given to `verre serve --port` gives a laptop the host-only actions as well:

```sh
ssh -L 47600:127.0.0.1:47600 you@host
```

Then open the link that `verre serve` printed at startup (`http://127.0.0.1:47600/#token=…`) in the laptop's browser; with a different local port, change only the port. The token stays the same across restarts, so a service manager's log keeps a working copy. Treat the link like a password: it grants full local access.

## Installing it as an app

Over Tailscale Serve or your own HTTPS proxy, a phone can install Verre as an app that opens full screen without the browser bar: in Safari tap **Share → Add to Home Screen**; in Chrome on Android tap **⋮ → Add to Home screen** (or **Install app**).

- The icon opens the same paired session in Chrome. On iPhone and iPad the home-screen app keeps its own storage, so pair it once more from inside the app.
- Over the plain-HTTP local network connection, browsers only add a shortcut that opens in the browser.
- On a laptop, Chrome and Edge install the same page as an app (**⋮ → Install** or the install icon in the address bar), with its own window and push notifications. The desktop app can also [open a remote host](#connect-from-another-desktop).

### Notifications on the phone

Turn on **Settings → Notifications → Notifications on this device** on the phone to hear about threads that finish, need you or fail while Verre is not open there. On iPhone and iPad this works only in the home-screen app (iOS 16.4 or later). Which events count follows the notification settings on the computer.

- Messages travel through the browser's own push service (Apple, Google, Mozilla or Microsoft). Each one is encrypted for that browser, so the service sees only that a message was sent, when, and its size. It contains the thread title and a short status.
- A device that has Verre on screen receives nothing. Turning the switch off, revoking the device, or blocking notifications in the browser stops them.
- The local network connection cannot use push, because browsers require HTTPS for it.

## Disconnecting devices

- **Stop remote access** closes active remote sessions and invalidates the current pairing code, while keeping paired devices registered.
- **Revoke** deletes a device's session token so it must pair again (a remote browser can also revoke itself).
- Verre binds `127.0.0.1`, plus the private LAN address only while local network access is on; reachability otherwise stays bounded by your tailnet or private proxy ACLs.

### First-time installation from an SSH preview build

Preview builds with bundled Linux x86-64 or arm64 CLI binaries can help set up a
remote host. Connect to a known SSH host first. If SSH succeeds but the Verre
loopback port refuses the connection, choose **Install and start Verre**. The
desktop will not install or start anything as part of an ordinary connection.

The SSH account must be a non-root user with a running systemd user manager and
lingering already enabled (verify with `loginctl show-user "$USER" -p Linger`).
An administrator can choose whether to enable that policy. Without it, use a
separately supervised `verre serve --port 47600 --ssh-login` instead.

The preview sends the bundled binary over SSH, verifies its SHA-256 on the
remote host, and creates an isolated install at
`~/.local/share/verre-desktop-managed/v1`. It never uses sudo, changes login
policy, or replaces an existing binary. The user service is temporary for the
current boot, survives SSH disconnection with lingering, and can be stopped
with `systemctl --user stop verre-desktop-managed.service`. One managed instance
is supported per Linux account; its data remains on the server. Normal SSH login,
host key checking and forwarding requirements still apply.
