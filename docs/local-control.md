# Local control and result handoff (Linux)

The running service owns the agents. A client may inspect or wait for a single
resident thread without attaching an agent, opening its history database,
holding it in memory, or sending it another prompt. Concurrent consumers do
not consume or acknowledge a result. Desktop clients and SSH tunnels own none
of this state.

Enable only the scope you need **at daemon startup**:

| Service flags | What a same-UID local process may do |
| --- | --- |
| none | No local control socket |
| `--local-control` | Status, completion metadata, bounded wait. No message content. |
| `--local-control --control-results` | Also read the last settled answer item for a selected completion. |

Enabling result text applies to **all** processes with that Linux user's access
to the private control socket, not just the current caller or one selected
agent. It is not a per-thread grant. Answer text can contain private data.
Neither capability enables SSH login, task execution, cancellation or approval.
No prompt, reasoning, tool payload or raw transcript field is returned.

## Using a handoff

```sh
verre control status                        # List up to 128 attached/active threads
verre control get "$thread"                 # Save completion.endId if present
verre control wait "$thread" --after "$last_end" --timeout 30
verre control read "$thread" "$finished_end"
```

Set `--port` on any control command if the service isn't on 47600. The client
must use the service's Linux account and VERRE_HOME. Existing scripts using
`verre control status --port N` and its v1 response work unchanged.

- `get` returns `threadId`, current `status`, and nullable `completion`.
  A completion contains the opaque `endId` and native `stopReason`.
- Without `--after`, `wait` follows a turn already running at first contact,
  returns a current approval or failure immediately, or returns the latest
  known completion of an idle thread. For known older work, pass its exact end ID
  to wait for the **first** subsequent completion; keep advancing the cursor
  to drain a series. If there is no previous end and more than one turn finishes
  before the first observation, the latest is returned. This is not a durable
  queue. Idle alone is never treated as completed.
- `wait` outputs JSON: exit 0 for `completed`; 2 for `awaiting_input`; 3 for
  `timed_out`; 4 for `failed`, `cancelled`, `refused`, or `max_tokens`. CLI,
  connection, unknown thread or stale cursor errors are nonzero; service errors
  exit 1 with a diagnostic on stderr. The completion's reason is distinct from
  the thread's current status. Completing normally is not proof of good output.
- `read` uses both IDs, never implicitly reads the "latest" answer, and
  returns the same target to multiple readers without replaying the work.
  `text` is the last identifiable, non-streaming assistant text item at that
  boundary, or null (not raw transcript and not a summary). Text is limited to
  16 KiB on a UTF-8 boundary; `truncated` is explicit. To inspect the full
  conversation, use the normal client.
- The service keeps at most 64 live completion references per resident thread,
  not another transcript. The last settled reply is bound in adapter event order;
  if a native item changes in place, a read fails rather than returning unrelated
  text for the old end ID. Successful-looking replay
  markers without a native live confirmation are not reported as completions.
  Cancellation and error boundaries remain distinguishable. Once the service
  restarts, a thread is evicted or a timeline is replaced, old cursors are
  invalid. They are scoped to this runtime timeline, even if the native agent
  later reuses the same item ID. No fallback to a different turn or automatic restart.
- Waiters poll metadata every 750 ms after the previous observation; each
  socket exchange has a three-second limit. Total wait is 1–300 seconds
  (default 30). A lost client has no effect on a running turn. The server
  handles bounded concurrent short requests, not one blocked socket per waiter.

The optional [read-only Skill](skills/verre-handoff/SKILL.md) documents this
interface. Verre never installs it in an agent's directories.
