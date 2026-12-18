# Desktop SSH recovery gate

Run the two gates separately. The Linux test checks the service boundary. Only the Windows + Linux run checks native OpenSSH, WebView2, app quit, and the system clipboard. Neither uses a model or tests recovery from a **server** restart.

## Automated service regression (Linux)

From the checkout, with Node 24 and the Rust toolchain:

```sh
cargo build --locked -p verre-cli --features acp
VERRE_TEST_CLI="$PWD/target/debug/verre" node --test scripts/ssh-recovery/recovery.test.mjs
```

The test starts the actual CLI in a disposable home, registers one synthetic ACP adapter, and keeps its two sessions busy. A loopback relay drops the connection, then is replaced to model a fresh client. Both times, the turns finish **without a client**. A new connection checks the original thread IDs, all four user messages and matching fenced replies, and one successful turn end per message. Separate fixture receipts count actual ACP prompts so a duplicate hidden by the UI cannot pass. No SSH keys or paid tools are needed. An ordinary disconnect here is not a Windows native pass.

## Native acceptance (Windows desktop + Linux host)

Use a disposable Linux test account with Node 24 and **no live Agent CLIs or credentials**, and an isolated Windows test machine/VM. Build the production web bundle and an ACP-enabled Linux CLI from the revision under test. The CLI must serve the real web bundle (or set `VERRE_WEB_DIR` to its built `apps/web/dist`); use the Windows desktop built from the same revision. Keep the Linux service independent of the Windows client, with a separate host console from which to operate the test.

1. On Linux, from the checkout, create a fixture at a **new** path:

   ```sh
   export FIXTURE="$HOME/verre-ssh-acceptance"
   node scripts/ssh-recovery/fixture.mjs prepare "$FIXTURE"
   export VERRE_HOME="$FIXTURE/verre"
   verre serve --port 47610 --ssh-login
   ```

   The fixture does not start SSH or edit a real account's SSH configuration. Use the host's normal trusted SSH alias/key, with the same `VERRE_HOME` and `verre` on the noninteractive test user's PATH. Check the server has not warned about disabling SSH login. Keep the startup URL private. A manual-token fallback, a browser tab, and an SSH terminal do not count as a native automatic-login pass.

2. In Windows Verre, **Settings → Remote access → Connect over SSH**, select that alias, enter Verre port `47610`, and leave the token blank. On the remote window, open two *different* chats using **SSH Recovery Fixture**, in the fixture's `project` folder. Send exactly `drop-A` in one and `drop-B` in the other. In the separate Linux console:

   ```sh
   node scripts/ssh-recovery/fixture.mjs waiting "$FIXTURE" drop
   ```

   It must exit zero before you disconnect. In each phase, release within five minutes. The fixture never interprets prompts as commands.

3. Leave the Windows app open. Disconnect **only the test VM's** network path and wait for Verre to show the lost connection. Keep it disconnected while running the following from the Linux console:

   ```sh
   node scripts/ssh-recovery/fixture.mjs release "$FIXTURE" drop
   node scripts/ssh-recovery/fixture.mjs check "$FIXTURE" drop
   ```

   If completion is still pending, rerun **check**, not release. Reconnect the test VM. Without resending, open A and B. Each must show one reply, as a rendered code block. Use each block's **Copy** button and paste into a blank local editor. Expect exactly `VERRE:drop-A` or `VERRE:drop-B`, with no fences or neighboring prose.

4. In the **same** A and B conversations, send `quit-A` and `quit-B` respectively. Run `waiting "$FIXTURE" quit` as above. Use **Quit** to close the Windows process (not just the window or tray). Do not stop Linux Verre. While Windows Verre is not running, run `release "$FIXTURE" quit`, then `check "$FIXTURE" quit`. Start Windows Verre again, reconnect to the saved alias without a token, and select the original conversations. Each should show its two prompts and two matching replies. Copy the new blocks and verify `VERRE:quit-A` and `VERRE:quit-B`. Run the final `check "$FIXTURE" quit` again after reconnecting.

5. Record the tested commit, Windows/OpenSSH/WebView2 versions, and separate pass/fail results for disconnect, quit, reconnect, and copied text. Note whether selection was manual or automatic. Do not include startup URLs, tickets, keys, clipboard dumps, or logs containing credentials. Stop only the disposable test service; remove its fixture directory when done. For a new run use a fresh directory.
