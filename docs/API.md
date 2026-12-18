# UI protocol

Types are defined in `crates/verre-proto` and generated for TypeScript into `apps/web/src/api/bindings` (`cargo test -p verre-proto`). This file is the method catalogue.

## Transport

- `GET /api/health` -> `{ "ok": true, "version": "..." }` (no auth).
- `POST /api/auth/local` `{ "token": "..." }` -> `AuthSession`. Loopback only; used by the desktop window and by `verre serve`'s printed link, which carry the local token in the URL fragment (`/#token=...`); the page removes it from the address bar.
  On Linux with `verre serve --ssh-login`, this same endpoint also accepts the instance's one-use, 60-second SSH login ticket. Tickets are issued only over the local Linux IPC socket to the same OS user; there is no HTTP ticket-issuance endpoint.
- `POST /api/auth/pair` `{ "code": "...", "deviceName": "...", "proposedSession": "..." }` -> `AuthSession` for a new or recovered device. `proposedSession` is optional. Clients that supply it must use cryptographically random 16-byte and 32-byte values for the ID and secret, respectively, written as lowercase hexadecimal and separated by a dot. Keep it private like any session credential. Clients that omit it receive a server-generated session.
- `GET /api/auth/session` with `Authorization: Bearer <session>` -> `200 { "authenticated": true, "remoteClient": bool }` or `401`.
- `GET /api/workspace/file?cwd=...&path=...` with `Authorization: Bearer <session>` -> streams a validated PDF file (up to 16 MiB, `%PDF-` header checked) with `Content-Type: application/pdf` and `Cache-Control: private, no-store`. Enforces the same known-project root and no-link rules as `workspace.readFile` for paired devices.
- `GET /api/ws` -> WebSocket, JSON text frames (remote clients may declare `compression: ["gzip"]` in `app.hello` so the server can send large outbound JSON payloads as gzip-compressed binary frames):
  - request `{ "id": 1, "method": "threads.list", "params": { ... } }`
  - response `{ "id": 1, "result": { ... } }` or `{ "id": 1, "error": { "code": "not_found", "message": "..." } }`
  - event `{ "event": "thread.event", "data": { ... } }`

**No cookies.** The client presents its `session` string in `app.hello` on the WebSocket and as a bearer token on HTTP. Local sessions use `sessionStorage`. When the user keeps **Remember this browser** selected during HTTPS pairing, the web client uses origin-scoped `localStorage` so a new tab can reconnect. A temporary pairing uses `sessionStorage`. Both modes can fall back to memory if browser storage is unavailable. The client drops a rejected credential after HTTP `401`. A WebSocket must complete a valid `app.hello` within a few seconds, and every other method is refused until then. `Origin` and `Host` are still checked on every request and upgrade.

The web client gives each authentication request 15 seconds, including reading the response body. The local retry action keeps the launch token available across temporary errors. The pairing form keeps the code, device name and proposed session after a timeout. The first successful pairing consumes the code. Repeating the same proposal can recover that device while its session is valid, and a different proposal still needs a valid unused code. The host persists the device ID and a hash of its secret.

After `app.hello`, requests can complete out of order while events continue to arrive. A bounded number of interrupt requests can be admitted independently of ordinary requests. Match responses by `id`. If the server sends `{"event":"app.resync","data":{}}`, reload lists and reopen open threads.

Supply a unique `clientMessageId` on `threads.start` and `threads.send`. IDs are scoped to the originating device and, for `threads.send`, to the thread. After a lost response, repeat the request with the original ID and `recoverOnly: true` to check the result. A confirmed start returns the original thread. A confirmed send returns the original acknowledgement. The host retains up to 256 start attempts and 256 accepted sends per retained thread in memory. If a receipt is missing, including after a host restart, recovery returns `delivery_unknown` without creating a session or submitting a message. Check the thread history before sending again. Use a fresh ID for each new message, including repeated text.

Unknown fields must be ignored by both sides. Timestamps are milliseconds since the Unix epoch.

`app.hello` includes `builtinAgentIds`, the host’s reserved adapter and preset IDs for custom agent settings. It carries `indexError` when the search index on disk could not open and the core runs on one in memory; clients say so, since search and the session list are then rebuilt on every launch.

## Methods

| Method | Params | Result | Notes |
|---|---|---|---|
| `app.hello` | `HelloParams` | `AppInfo` | First call on every connection. |
| `app.ping` | `Empty` | `Empty` | Checks that an authenticated connection can still receive replies. |
| `agents.list` | `Empty` | `AgentsResult` | Cached detection. |
| `agents.refresh` | `Empty` | `AgentsResult` | Re-detect binaries, versions and auth state, and refresh official rate limits where available. |
| `agents.authenticate` | `AuthenticateParams` | `AuthenticateResult` | Runs the agent's own sign-in method. A result with a URL or code requires a follow-up step. The local client checks the agent's sign-in status when the window regains focus. |
| `agents.mentions` | `AgentMentionsParams` | `AgentMentionsResult` | Entries of the agent's own catalogue for the composer's `@` menu, such as Codex skills, when `capabilities.mentionTargets` is true. Each carries the text to insert, written in the agent's own syntax. The list is what the agent offers in that folder, including its user-level entries. Remote clients are limited to known project roots. |
| `agents.options` | `AgentOptionsParams` | `AgentOptionsResult` | Options and slash commands for a new thread, from Verre's versioned cache of the native options. A response with `needsSession: true` may contain partial options. An explicit `prepare: true` refreshes the options and may prepare a session for the next start only if the agent has a native cleanup method. A slash command marked `native` requires exact case and text only, with arguments allowed only when it has an input hint. A cached answer for an agent that reads its options without starting anything is checked again in the background, at most every ten minutes per cache key; a change is cached and announced with `agents.optionsChanged`. A failed or incomplete read is an error and is not cached. |
| `projects.list` | `Empty` | `ProjectsResult` | Includes hidden projects. Missing directories sort last. |
| `projects.add` | `ProjectAddParams` | `Project` | Local or HTTPS management device. Adds a folder to Verre's list. |
| `projects.remove` | `ProjectAddParams` | `Empty` | Removes a manually added folder that no session points at; paired devices may call it, since it only narrows what they reach. Projects discovered from sessions can only be hidden. |
| `projects.update` | `ProjectUpdateParams` | `Project` | Verre-local name, pin, hide. |
| `threads.list` | `ThreadsListParams` | `ThreadsListResult` | Newest first, paged. Linked children appear when `includeChildren` is true or `parentId` is supplied. Automated/internal sessions (`internal: true`) are omitted unless `includeInternal` is true. |
| `threads.active` | `{}` | `ThreadsListResult` | Running root threads, roots awaiting input, and attached roots with an unreviewed failure, independent of history filters and pagination. |
| `threads.open` | `ThreadOpenParams` | `ThreadOpenResult` | Loads the newest page of items (bounded by both `limit` and a per-page byte budget, always returning at least one item when non-empty) and subscribes to `thread.event`. A detached thread also gets its cached options, commands and saved choices. |
| `threads.close` | `ThreadIdParams` | `Empty` | Unsubscribes. Does not stop the agent. |
| `threads.items` | `ThreadItemsParams` | `ThreadItemsResult` | Read backwards before `before`, or supply `after` to read forward between the two exclusive cursors, bounded by both `limit` and the per-page byte budget (always returning at least one item when any match). `hasMore` refers to the requested direction within the bounds. |
| `threads.find` | `ThreadFindParams` | `ThreadFindResult` | Literal, case-insensitive find over plain user text and visible Markdown text of agent messages of one thread, including history the client has not loaded yet. Returns the matching item IDs and ordinals, oldest first, with an occurrence count each. |
| `threads.turns` | `ThreadIdParams` | `ThreadTurnsResult` | Every user turn of one thread, oldest first, including history the client has not loaded yet: the user message ID and ordinal, the start of its text, and the start of the turn's last agent message. Feeds the turn rail and previous/next turn. |
| `threads.start` | `ThreadStartParams` | `ThreadResult` | Creates the native session, sends the first message, subscribes. |
| `threads.fork` | `ThreadForkParams` | `ThreadResult` | Forks an idle native session and subscribes to the new one. The new session reports its own effective options. A checkpoint requires native support. |
| `threads.send` | `ThreadSendParams` | `Empty` | Resumes the native session if needed. During a running turn: steers when the agent supports it, otherwise queues. |
| `threads.cancelQueued` | `ThreadQueueCancelParams` | `ThreadQueueCancelResult` | Removes a queued message if it has not already started and returns it in `cancelled`. |
| `threads.interrupt` | `ThreadInterruptParams` | `Empty` | Interrupts the foreground turn by default. With `backgroundOnly: true`, stops supported native background tasks in that thread without interrupting a foreground turn or clearing its queued messages. An acknowledgement is not a completion event. |
| `threads.setOption` | `ThreadSetOptionParams` | `OptionsResult` | Model, mode, thinking level, ... |
| `threads.respond` | `ThreadRespondParams` | `Empty` | Answers a permission request or question. |
| `projects.archiveThreads` | `ProjectArchiveParams` | `ProjectArchiveResult` | Archives idle unpinned roots. Optional `threadIds` restricts retries to still eligible threads. Returns only successful IDs for undo and a map of failed IDs to reasons. Native refusals leave those threads visible. |
| `threads.update` | `ThreadUpdateParams` | `ThreadResult` | Title, archive and pin. A non-empty title goes to the agent's own rename when `capabilities.sessionManagement.rename` is true, and `archived` to its own archive when `sessionManagement.archive` is true, before Verre records them; archiving always releases the session first, and both update the index without retaining a local override. Renaming also releases the session if the agent cannot rename an attached session. Release fails with `busy` or `background_work` while it is working. For agents without native rename, Verre keeps the agent's title from the moment of renaming so a later rename in the agent's own app wins. An empty title clears Verre's name. Pins stay in Verre. |
| `threads.deletePreview` | `ThreadIdParams` | `string[]` | Host managers only. Sorted IDs of exact, internal child sessions of the same agent to include in the confirmation. |
| `threads.delete` | `ThreadDeleteParams` | `Empty` | Host managers only. Checks confirmed `childIds` against the preview and releases sessions before deleting. Removes children before the parent, reporting each success through `threads.removed`. On failure stops and returns an error. Already deleted records cannot be restored. |
| `threads.acknowledgeFailure` | `ThreadAcknowledgeFailureParams` | `ThreadResult` | Clears the reminder if the supplied failure ID still matches the thread. The runtime status and conversation are preserved. |
| `threads.detach` | `ThreadDetachParams` | `Empty` | Detaches this native session and releases its runtime once no other live session or agent operation needs it. Fails with `background_work` while the runtime has live descendants that appeared after it began processing prompts, unless `force` is `true`. |
| `threads.rollback` | `ThreadRollbackParams` | `ThreadOpenResult` | Requires a resumable, idle thread with `historyEdit.rollbackConversation` support and the last user message ID visible when confirming the edit. If releasing the session might end background work, returns `background_work`. Retry with `allowBackgroundRelease: true` only after the user confirms that risk. The same activity and history checks still apply. Excludes the specified native turn and all later turns from the conversation. Returns a fresh snapshot and subscribes the caller. Other views refresh on `app.resync`. |
| `threads.sideQuestion` | `ThreadSideQuestionParams` | `ThreadSideQuestionResult` | Sends one question through the native side-question capability and returns its answer outside the main thread. Requires a resumable thread and `sideQuestion` support. |
| `threads.rewindFiles` | `ThreadRewindFilesParams` | `RewindFilesResult` | Requires a resumable, idle thread and a native user-message checkpoint UUID. `dryRun: true` previews the changes. Applying restores tracked files through the agent; `skippedLinks` counts files it left alone because a link made restoring them unsafe (always 0 in a preview). Check `historyEdit.rewindFiles` and `historyEdit.previewRewindFiles` for support. |
| `threads.raw` | `ThreadRawParams` | `ThreadRawResult` | Per-thread wire log. The limit preserves launch and handshake entries. |
| `search.threads` | `SearchParams` | `SearchResult` | Case-insensitive full-text search over titles and user and agent messages. Every space-separated term must match from the start of a word; quoted text matches as an exact phrase. Chinese and Japanese text matches as substrings. Returns one hit per thread, ranked by relevance with title matches and recent threads weighted up and archived threads weighted down, with a matching snippet and, when a message matched, its `itemId`. Automated sessions are left out unless `includeInternal`, and threads of hidden projects unless `includeHidden`. Snippet text is HTML-escaped and matches use `<mark>` tags. |
| `fs.list` | `FsListParams` | `FsListResult` | Read-only folder picker. Remote clients are limited to known project roots. |
| `fs.find` | `FsFindParams` | `FsFindResult` | Read-only file mentions. File-name matches rank first. Inside a Git repository hidden entries are listed and `.gitignore` decides what is left out; elsewhere hidden entries are skipped. `.git` is never listed, and a search stops after 100,000 entries that pass those rules. Remote clients are limited to known project roots. |
| `workspace.gitStatus` | `WorkspacePathParams` | `GitStatusResult` | Read-only Git branch and changed-file summary (`--no-optional-locks`). Remote clients are limited to known project roots. |
| `workspace.gitDiff` | `GitDiffParams` | `GitDiffResult` | Read-only Git diff for one changed file. Remote clients are limited to known project roots. |
| `workspace.readFile` | `WorkspaceFileParams` | `WorkspaceFileResult` | Read-only preview of a regular file. A folder returns content `directory`: the desktop opens it in the file manager, and paired devices say it is a folder. UTF-8 source (including SVG) is capped at 256 KiB. Supported raster images are capped at 4 MiB. Valid PDF files up to 16 MiB return content `pdf`, which clients stream via `GET /api/workspace/file`. Remote clients supply a known workspace and relative file path and receive relative paths. On desktop, an empty `cwd` allows an absolute or `~`-expanded path. Automatic previews set `workspaceOnly: true` to require a workspace, relative path and link containment checks even on desktop. This flag cannot weaken remote checks. |
| `workspace.worktrees` | `WorkspacePathParams` | `WorktreesResult` | Read-only list of registered Git worktrees. Remote clients are limited to known project roots for the requested checkout. |
| `workspace.openExternal` | `OpenExternalParams` | `Empty` | Desktop local client only. Opens a workspace folder, terminal, or file in the user's configured external app. |
| `app.notify` | `NotifyParams` | `Empty` | Desktop local client only. Requests a native OS desktop notification when enabled in settings. |
| `app.setBadge` | `BadgeParams` | `Empty` | Desktop local client only. Updates the taskbar overlay or Dock/launcher badge count. |
| `app.presence` | `PresenceParams` | `Empty` | Reports whether this connection's page is on screen. Clients send it after `app.hello` and on every visibility change; the desktop page also reports itself hidden while its window is in the tray. A connection that has not reported yet counts as on screen for background work but never holds back a push, and one that sent nothing for 75 seconds counts as neither until it is heard from again. Background history refreshes that would launch an agent wait for a visible client, and while none is on screen, other apps' writes to an agent's store are picked up by the once-a-minute scan instead of right away. Push notifications skip devices that have a visible client. |
| `push.status` | `Empty` | `PushStatus` | Web Push for the calling device. `available` only for paired devices on an HTTPS connection; includes the host's application server key. |
| `push.subscribe` | `PushSubscribeParams` | `PushStatus` | Stores this device's browser push subscription and the notification text in its language. Only endpoints of the Apple, Google, Mozilla and Microsoft push services are accepted. A new endpoint receives one confirmation message. |
| `push.unsubscribe` | `Empty` | `PushStatus` | Removes this device's subscription. Revoking the device removes it too. |
| `app.checkUpdate` | `Empty` | `UpdateCheckResult` | Checks for newer Verre desktop releases (signed Tauri manifest or GitHub Releases). |
| `app.installUpdate` | `UpdateInstallParams` | `UpdateInstallResult` | Desktop local client only. Fails with `background_work` if sessions or background work are active unless `force` is `true`. Installs a signed desktop update with `update.progress` events and restarts, or opens the release page. |
| `settings.get` | `Empty` | `Settings` | |
| `settings.update` | `SettingsUpdateParams` | `Settings` | Local. HTTPS management devices may patch only agent enabled flags, notifications and idle release minutes. |
| `prefs.get` | `Empty` | `Prefs` | UI preferences of the calling device, stored by the core so they survive a WebView without persistent storage. |
| `prefs.set` | `Prefs` | `Empty` | |
| `remote.status` | `Empty` | `RemoteStatus` | A remote client sees its own device. Only local clients see the pending pairing expiry and available private/VPN interfaces (`lanInterfaces`). |
| `remote.set` | `RemoteSetParams` | `RemoteStatus` | Local client only. Enable with exactly one of `tailscaleServe: true`, `externalUrl` set to an HTTPS origin, or `lan: true` (plain HTTP on a selected private/VPN IPv4 address via optional `lanAddress`, or the preferred available interface when omitted, reported as `lanUrl`). Disable with `enabled: false`. The last method and chosen `lanAddress` started this way are kept in `state.json` for `remoteResume`. |
| `remote.createPairing` | `PairingParams` | `Pairing` | Local only. `manageHost` defaults to false and requires HTTPS. The grant is bound to the one-use code. `app.hello` and device listings report `manageHost`. |
| `remote.revokeDevice` | `RemoteRevokeParams` | `RemoteStatus` | Remote clients can revoke their own device. |
| `voice.warmup` | `VoiceWarmupParams` | `Empty` | Preloads the configured local voice model (matching optional `contextTerms` so hotword-backed models stay cached) and, when built-in local polishing is enabled, preloads the local polishing model in memory when recording begins. |
| `voice.cleanup` | `VoiceCleanupParams` | `VoiceCleanupResult` | Polishes a completed transcript when `voice.cleanupMode` is `clean` or `polish` (or legacy `voice.cleanupUrl` is set), using either the built-in local `Qwen3-4B Instruct` model (`cleanupProvider: "local"`) or the OpenAI-compatible chat endpoint in `voice.cleanupUrl` (`cleanupProvider: "endpoint"`). Implicit `contextTerms` are passed only to the built-in local model when `developerTerms` is enabled and are never sent to external endpoints. Returns `changed` and an optional `fallbackReason` when heuristic safety checks keep the original text. Clients call it once after recording stops when `VoiceStatus.cleanup` is true. |
| `storage.status` | `Empty` | `StorageStatus` | The folders Verre writes to and the size of the files in each, without following links. `dataParts` splits the data folder into the search index, diagnostics (wire logs and `core.log`), the desktop window's browser data and the rest. |
| `storage.clearDiagnostics` | `Empty` | `StorageStatus` | Desktop client only. Removes wire logs and both application log files. |
| `storage.set` | `StorageSetParams` | `StorageStatus` | Desktop client only. Moves quick chats (`quick_chats`) or voice models (`voice`) to an absolute folder, or back to the default inside the data folder when `path` is omitted. The folder must be empty or missing and must not be inside a folder Verre uses; quick chats may also return to an earlier folder. Fails with `bad_request` otherwise. Quick chats already started stay where they are and keep running there, and `AppInfo.quickChatDirs` keeps listing their folder. Voice models move with the folder, with `voice.progress` events (stage `moving`) when they are copied to another drive; the call fails with `busy` while voice files are in use. |

## Events

`ServerEvent` in `verre-proto`:

- `thread.event`: for opened threads only; `seq` increases by one per thread. `ThreadEvent` is `item_added`, `item_updated`, `text_delta`, `summary`, `options`, `commands` or `usage`.
- `thread.completed`: the native runtime confirmed a live turn ended with a normal stop reason. Emitted once per turn and never inferred from history, idle status, or startup events. Carries `{ thread: ThreadSummary }` and reaches all connections.
- `threads.upserted` / `threads.removed`: the thread list changed (new session, title, status, link, history refresh). Sent to every connection.
- `agents.changed`: a single agent with a newly observed official rate-limit snapshot. The core also broadcasts the updated agent list via `agents.updated`.
- `agents.optionsChanged`: `{ agentId }`. A background read found other options than the cached ones `agents.options` returned; clients showing that agent's options ask again.
- `agents.updated`, `projects.updated`, `index.progress`, `remote.updated`, `voice.progress`, `update.progress`.
- `storage.updated`: `storage.set` changed a folder. Carries the new `StorageStatus`; clients update `AppInfo.quickChatDirs` from it.
- `app.navigate`: the desktop shell asks its window to show a thread, for example after a notification click. Only local clients receive it.
- `app.resync`: replace cached lists and snapshots of open threads after a history replacement or missed events.

Listings and searches use the local index immediately. During a rebuild its initial results can be incomplete. `index.progress` reports a scan per agent. `done` means the scan ended, including sessions whose transcripts require sign-in. `threads.upserted` carries newly indexed summaries and changes to links. Open history threads receive item events as their native transcripts change.

## Content rules

- A `text` block is what the user typed, unchanged, including `@path` mentions and `/commands`. When an agent's own interface offers a slash command as a method rather than text, its adapter lists the command and a message that is exactly that command runs the method (Codex `/compact` and `/review`). Clients say when a message starts with a `/command` the agent did not report, because it goes out as typed.
- `file` blocks accompany a mention as a hint. Adapters map them to the agent's native file mention when one exists and ignore them otherwise; a message is never rejected because of them.
- A chosen mention target is inserted into the text, so it reaches the agent as typed and needs no block of its own.
- `projects.list` returns hidden projects too; clients filter on `hidden`. A hidden project hides the threads whose `cwd` is that folder, not threads in its subfolders, which are other projects.

## Client rules

- After `threads.open`, apply only events with `seq` greater than the returned `seq`. On a gap or a reconnect, open the thread again and replace the local copy.
- `text_delta` appends to the `text` of an `agent_message` or `reasoning` item whose `streaming` is true; the final text arrives with `item_updated` and `streaming: false`.
- Items are ordered by `ordinal`. An `item_updated` for an unknown id is treated as `item_added`.
- A `request` item with `resolution: null` is pending; the thread status is `awaiting_input` while any is pending.
- A thread whose `cwd` is one of `AppInfo.quickChatDirs` or inside one is a Verre quick chat. After `storage.set` or `storage.updated`, the list is `quickChats.path` followed by the `earlierQuickChats` paths of the status.
