import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdirSync, mkdtempSync, rmSync } from "node:fs";
import { connect, createServer } from "node:net";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { agentId, answer, check, prepare, release } from "./fixture.mjs";

const deadline = () => AbortSignal.timeout(12_000);

async function until(check) {
  const end = Date.now() + 12_000;
  for (;;) {
    try { return await check(); }
    catch (err) {
      if (Date.now() >= end) throw err;
      await delay(75);
    }
  }
}

// Loopback transport with a deterministic cut; actual SSH and WebView2 are a separate native gate.
async function relay(endpoint) {
  const peers = new Set();
  let offline = false;
  const server = createServer((socket) => {
    if (offline) return socket.destroy();
    const upstream = connect(Number(endpoint.port), endpoint.hostname);
    peers.add(socket);
    const stop = () => { peers.delete(socket); socket.destroy(); upstream.destroy(); };
    socket.on("close", stop).on("error", stop);
    upstream.on("close", stop).on("error", stop);
    socket.pipe(upstream).pipe(socket);
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening", { signal: deadline() });
  const cut = () => { offline = true; for (const socket of peers) socket.destroy(); };
  return {
    origin: `http://127.0.0.1:${server.address().port}`, cut, resume: () => { offline = false; },
    close: () => { cut(); return new Promise((ok) => server.close(ok)); },
  };
}

async function login(origin, token) {
  const r = await fetch(`${origin}/api/auth/local`, {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ token }), signal: deadline(),
  });
  assert.equal(r.status, 200, "fixture login failed");
  const { session } = await r.json();
  assert.equal(typeof session, "string");
  return session;
}

async function client(origin, session) {
  const ws = new WebSocket(origin.replace("http:", "ws:") + "/api/ws");
  await once(ws, "open", { signal: deadline() });
  let id = 0;
  const pending = new Map();
  ws.addEventListener("message", ({ data }) => {
    const frame = JSON.parse(data);
    pending.get(frame.id)?.(frame);
  });
  const call = (method, params) => new Promise((ok, fail) => {
    const key = ++id;
    const timer = setTimeout(() => { pending.delete(key); fail(new Error(`Timeout: ${method}`)); }, 10_000);
    pending.set(key, (frame) => {
      clearTimeout(timer);
      pending.delete(key);
      if (frame.error) fail(new Error(`${method}: ${frame.error.message}`)); else ok(frame.result);
    });
    ws.send(JSON.stringify({ id: key, method, params }));
  });
  await call("app.hello", { session, clientName: "ssh-recovery-test", protocolVersion: 1 });
  return { ws, call };
}

test("two in-flight native sessions keep their original results across client loss", { timeout: 70_000 }, async (t) => {
  assert(process.env.VERRE_TEST_CLI, "Build with --features acp and set VERRE_TEST_CLI (see README.md)");
  const temporary = mkdtempSync(join(tmpdir(), "verre-recovery-"));
  t.after(() => rmSync(temporary, { recursive: true, force: true }));
  const root = join(temporary, "fixture");
  prepare(root);
  const noTools = join(root, "empty-path");
  mkdirSync(noTools);
  const daemon = spawn(resolve(process.env.VERRE_TEST_CLI), ["serve", "--port", "0"], {
    env: { HOME: temporary, PATH: noTools, VERRE_HOME: join(root, "verre") },
    stdio: ["ignore", "pipe", "inherit"],
  });
  const exited = once(daemon, "exit");
  let proxy, c;
  try {
    const lines = createInterface({ input: daemon.stdout });
    const [line] = await once(lines, "line", { signal: deadline() });
    const endpoint = new URL(line);
    assert.equal(endpoint.hostname, "127.0.0.1");
    const token = endpoint.hash.slice("#token=".length);
    proxy = await relay(endpoint);
    let session = await login(proxy.origin, token);
    const ids = new Map();
    for (const phase of ["drop", "quit"]) {
      c = await client(proxy.origin, session);
      for (const label of ["A", "B"]) {
        const text = `${phase}-${label}`;
        const params = { content: [{ type: "text", text }], clientMessageId: text };
        if (phase === "drop") {
          const { thread } = await c.call("threads.start", { ...params, agentId, cwd: join(root, "project") });
          ids.set(label, thread.id);
        } else {
          await c.call("threads.send", { ...params, threadId: ids.get(label) });
        }
      }
      await until(() => check(root, phase, false));
      const lost = once(c.ws, "close", { signal: deadline() });
      if (phase === "drop") proxy.cut();
      else await proxy.close();
      await lost;
      release(root, phase);
      await until(() => check(root, phase, true));
      if (phase === "drop") proxy.resume();
      else {
        proxy = await relay(endpoint);
        session = await login(proxy.origin, token);
      }
      c = await client(proxy.origin, session);
      for (const [label, threadId] of ids) {
        await until(async () => {
          const { thread, items } = await c.call("threads.open", { threadId });
          const keys = (phase === "drop" ? ["drop"] : ["drop", "quit"]).map((p) => `${p}-${label}`);
          assert.equal(thread.id, threadId);
          assert.deepEqual(items.filter((x) => x.type === "user_message").map((x) => x.content[0].text), keys);
          assert.deepEqual(items.filter((x) => x.type === "agent_message").map((x) => x.text), keys.map(answer));
          assert.deepEqual(items.filter((x) => x.type === "turn_end").map((x) => x.stopReason), keys.map(() => "end_turn"));
        });
      }
      check(root, phase, true);
      const closed = once(c.ws, "close", { signal: deadline() });
      c.ws.close();
      await closed;
    }
  } finally {
    c?.ws.close();
    await proxy?.close();
    if (daemon.exitCode === null && daemon.signalCode === null) daemon.kill();
    await exited;
  }
});
