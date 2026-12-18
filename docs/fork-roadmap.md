# Verre fork: durable desktop and Agent collaboration

Verre remains the desktop conversation client and the owner of its native Agent
sessions. Borrow [Herdr's local control and collaboration ideas](https://github.com/herdrdev/herdr/blob/master/skills/herdr/SKILL.md) without making
the desktop window a scheduler or requiring a terminal UI. This is the fork's
roadmap, not a claim about upstream Verre or completed features.

## 1. Make remote desktop reliable

- Keep the Linux Verre service independent of SSH and the desktop client.
- Use the trusted SSH transport and one-use login tickets; failed automatic
  authentication must not stop the Verre service or remove manual login.
- Before calling the desktop ready for daily use, run native Windows tests
  against a Linux Verre service: two simulated sessions, both a network drop
  and a full app close, reconnect to the same tasks, check one result per turn
  and working code-block copying. Test ticket rejection and lost login responses.
- Measure parallel request recovery before replacing per-stream SSH processes.
  Keep the existing window bound to its verified host; reopening should restore
  the prior thread using host-scoped metadata, never a cached bootstrap token.

## 2. Add a local control surface before workflow automation

The first operation is a read-only status snapshot for a running Linux daemon:

```sh
verre serve --port 47600 --local-control
# From the same Linux account, with the same VERRE_HOME:
verre control status --port 47600
```

The JSON v1 response contains the service version, at most 128 running,
awaiting-input, or attached sessions (including identifiers and status), and a
truncation flag. It does not contain prompts, transcripts, directory paths, or
credentials. This is not the full history list. The same-user control socket
is not a network API and is independent of the SSH sign-in socket. The CLI
queries the already running service without opening its database or starting
another Agent. No control operation can write or execute anything in this
milestone.

The [local control contract](local-control.md) now adds explicit completion
references, bounded waiting, and opt-in reading of one selected answer. The
[optional Skill](skills/verre-handoff/SKILL.md) documents them without injecting
anything. These are resident observations, not durable jobs. Next, add durable
receipts and recovery semantics before submission, cancellation, or any write
grant. Keep status-only deployments unable to read text.

## 3. Add a small, durable task runner

Make task IDs, state changes, result references and delivery receipts durable.
Use the existing native Agent adapters. Support bounded fan-out, explicit
cancellation, and worktree isolation for simultaneous writers. Separate
'awaiting user approval' from failures and completion. A desktop disconnect
must not affect ownership. After a daemon restart, reconcile interrupted
work rather than silently restarting it or claiming it is still running.

## 4. Add opt-in review loops and notifications

Start with one explicit workflow: a writer produces a specific diff, a
read-only reviewer returns structured findings, and the writer can fix and
resubmit. Limit iterations, time and concurrency; stop for approval or a
blocked test. Use fake adapters for tests, never a paid or live Agent by
default. Feed completion notifications from the service, not from terminal
output or a desktop window. Only widen the protocol when that workflow has
passed failure, resume, and duplicate-delivery tests.
