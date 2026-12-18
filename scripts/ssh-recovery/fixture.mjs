import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { appendFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";

const self = fileURLToPath(import.meta.url);
export const agentId = "ssh-recovery-fixture";
const labels = ["A", "B"];
const phases = ["drop", "quit"];
const phasesBefore = (phase) => phases.slice(0, phases.indexOf(phase));
const marker = (phase, label) => `${phase}-${label}`;
export const answer = (key) => `Fixture result\n\n\`\`\`text\nVERRE:${key}\n\`\`\``;

export function prepare(root) {
  // Fresh directories only: never replace real settings or reuse a release from a previous run.
  mkdirSync(root, { mode: 0o700 });
  const home = join(root, "verre");
  mkdirSync(home, { mode: 0o700 });
  mkdirSync(join(root, "project"));
  writeFileSync(join(home, "config.json"), JSON.stringify({
    autoTitle: false,
    idleReleaseMinutes: 0,
    customAcpAgents: [{
      id: agentId, name: "SSH Recovery Fixture", command: process.execPath,
      args: [self, "agent", root],
    }],
  }));
  writeFileSync(join(root, "receipts.jsonl"), "");
}

function records(root) {
  const lines = readFileSync(join(root, "receipts.jsonl"), "utf8").trim();
  return lines ? lines.split("\n").map((line) => JSON.parse(line)) : [];
}

export function check(root, phase, finished) {
  assert(phases.includes(phase), "expected phase: drop or quit");
  const rows = records(root);
  const ids = labels.map((label) => {
    const key = marker(phase, label);
    const started = rows.filter((r) => r.key === key && r.state === "started");
    const done = rows.filter((r) => r.key === key && r.state === "finished");
    assert.equal(started.length, 1, `${key}: expected exactly one prompt`);
    assert.equal(done.length, Number(finished), `${key}: unexpected completion count`);
    const id = started[0].session;
    if (finished) assert.equal(done[0].session, id, `${key}: completion changed session`);
    for (const prior of phasesBefore(phase)) {
      const previous = rows.filter((r) => r.key === marker(prior, label) && r.state === "started");
      assert.equal(previous.length, 1, "missing or duplicate previous turn");
      assert.equal(previous[0].session, id, `${key}: not the original session`);
    }
    return id;
  });
  assert.notEqual(ids[0], ids[1], "A and B must be different native sessions");
}

export function release(root, phase) {
  for (const prior of phasesBefore(phase)) check(root, prior, true);
  check(root, phase, false);
  writeFileSync(join(root, `release-${phase}`), "", { flag: "wx" });
}

async function serveAgent(root) {
  const sessions = new Set();
  const emit = (msg, flushed) => process.stdout.write(JSON.stringify({ jsonrpc: "2.0", ...msg }) + "\n", flushed);
  const receipt = (key, session, state) =>
    appendFileSync(join(root, "receipts.jsonl"), JSON.stringify({ key, session, state }) + "\n");
  const handle = async ({ id, method, params }) => {
    if (id === undefined) return;
    let result;
    if (method === "initialize") {
      result = { protocolVersion: 1, agentInfo: { name: "ssh-recovery", version: "1" }, agentCapabilities: {} };
    } else if (method === "session/new") {
      const sessionId = randomUUID();
      sessions.add(sessionId);
      result = { sessionId };
    } else if (method === "session/prompt") {
      const { sessionId, prompt } = params;
      const key = prompt?.length === 1 && prompt[0].type === "text" && prompt[0].text;
      if (!sessions.has(sessionId) || !/^(drop|quit)-[AB]$/.test(key)) {
        throw new Error("Use the two fixture sessions and the exact synthetic prompts");
      }
      receipt(key, sessionId, "started");
      const gate = join(root, `release-${key.split("-")[0]}`);
      const deadline = Date.now() + 5 * 60_000;
      while (!existsSync(gate)) {
        if (Date.now() >= deadline) throw new Error("Fixture gate was not released within five minutes");
        await delay(75);
      }
      emit({ method: "session/update", params: { sessionId, update: {
        sessionUpdate: "agent_message_chunk", content: { type: "text", text: answer(key) },
      } } });
      emit({ id, result: { stopReason: "end_turn" } }, () => receipt(key, sessionId, "finished"));
      return;
    } else {
      emit({ id, error: { code: -32601, message: "Unsupported fixture method" } });
      return;
    }
    emit({ id, result });
  };
  // Two sessions can share the ACP process, so a waiting prompt cannot block stdin.
  const lines = createInterface({ input: process.stdin });
  for await (const line of lines) {
    const request = JSON.parse(line);
    handle(request).catch((error) => emit({ id: request.id, error: { code: -32602, message: error.message } }));
  }
}

if (process.argv[1] && resolve(process.argv[1]) === self) {
  const [cmd, directory, phase] = process.argv.slice(2);
  assert(directory, "Usage: node fixture.mjs prepare|waiting|release|check DIR [drop|quit]");
  const root = resolve(directory);
  if (cmd === "agent") await serveAgent(root);
  else if (cmd === "prepare") prepare(root);
  else if (cmd === "waiting") check(root, phase, false);
  else if (cmd === "release") release(root, phase);
  else if (cmd === "check") {
    for (const prior of phasesBefore(phase)) check(root, prior, true);
    check(root, phase, true);
  } else throw new Error("Expected prepare, waiting, release or check");
}
