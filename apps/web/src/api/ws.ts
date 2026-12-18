import type { AuthSession } from "./bindings/AuthSession";
import type { HelloParams } from "./bindings/HelloParams";
import { clearSession, getSession, setSession } from "./session";
import type { AppInfo, ServerEvent } from "./types";
import {
  type AuthApi,
  type ConnectionStatus,
  type Method,
  type Params,
  type Result,
  RpcFailure,
  type StatusListener,
  type Transport,
} from "./protocol";

type Pending = { resolve: (value: unknown) => void; reject: (error: Error) => void; cleanup?: () => void };

const MAX_BACKOFF_MS = 15_000;
const STABLE_CONNECTION_MS = 15_000;
const CONNECT_TIMEOUT_MS = 12_000;
const HEARTBEAT_INTERVAL_MS = 25_000;
const HEARTBEAT_TIMEOUT_MS = 8_000;
const HEARTBEAT_ACTIVITY_GRACE_MS = 2_000;
const HEARTBEAT_TIMEOUT_CLOSE_CODE = 4000;
const AUTH_TIMEOUT_MS = 15_000;

function supportsGzipDecompression(): boolean {
  if (typeof DecompressionStream === "undefined") return false;
  try {
    new DecompressionStream("gzip");
    return true;
  } catch {
    return false;
  }
}

async function gunzipText(data: ArrayBuffer | Blob): Promise<string> {
  const bytes = data instanceof Blob ? new Uint8Array(await data.arrayBuffer()) : new Uint8Array(data);
  const stream = new DecompressionStream("gzip");
  const writer = stream.writable.getWriter();
  const write = writer.write(bytes).then(() => writer.close());
  const [text] = await Promise.all([new Response(stream.readable).text(), write]);
  return text;
}

/** One WebSocket to the core. `app.hello` goes first on every connection; requests made while
 * disconnected are queued and flushed after it. */
export class WsTransport implements Transport {
  private socket: WebSocket | null = null;
  private nextId = 1;
  private pending = new Map<number, Pending>();
  private queue: { id: number; frame: string }[] = [];
  private eventListeners = new Set<(event: ServerEvent) => void>();
  private statusListeners = new Set<StatusListener>();
  private current: ConnectionStatus = "closed";
  private attempts = 0;
  private everOpened = false;
  private retryTimer: ReturnType<typeof setTimeout> | null = null;
  private checkTimer: ReturnType<typeof setTimeout> | null = null;
  private stableTimer: ReturnType<typeof setTimeout> | null = null;
  private heartbeatId: number | null = null;
  private lastActivityAt = 0;
  private decoding: Promise<void> | null = null;
  private readonly gzip = supportsGzipDecompression();

  constructor(
    private readonly url: string,
    private readonly hello: () => HelloParams,
  ) {}

  start() {
    this.connect();
    window.addEventListener("online", () => this.checkConnection(true));
    window.addEventListener("pageshow", (event) => {
      if (event.persisted) this.checkConnection(false);
    });
    window.addEventListener("focus", () => this.checkConnection(false));
    document.addEventListener("visibilitychange", () => {
      if (document.visibilityState === "visible") this.checkConnection(false);
    });
  }

  status() {
    return this.current;
  }

  request<M extends Method>(method: M, params: Params<M>, options?: { signal?: AbortSignal }): Promise<Result<M>> {
    const signal = options?.signal;
    if (signal?.aborted) {
      return Promise.reject(new DOMException("Request aborted", "AbortError"));
    }
    const id = this.nextId++;
    const frame = JSON.stringify({ id, method, params: params ?? {} });
    return new Promise<Result<M>>((resolve, reject) => {
      const onAbort = () => {
        const entry = this.pending.get(id);
        if (!entry) return;
        this.pending.delete(id);
        this.queue = this.queue.filter((item) => item.id !== id);
        entry.cleanup?.();
        reject(new DOMException("Request aborted", "AbortError"));
      };
      const cleanup = signal ? () => signal.removeEventListener("abort", onAbort) : undefined;
      signal?.addEventListener("abort", onAbort, { once: true });
      this.pending.set(id, {
        resolve: (value) => {
          cleanup?.();
          resolve(value as Result<M>);
        },
        reject: (error) => {
          cleanup?.();
          reject(error);
        },
        cleanup,
      });
      if (this.current === "open" && this.socket) this.socket.send(frame);
      else this.queue.push({ id, frame });
    });
  }

  onEvent(listener: (event: ServerEvent) => void) {
    this.eventListeners.add(listener);
    return () => {
      this.eventListeners.delete(listener);
    };
  }

  onStatus(listener: StatusListener) {
    this.statusListeners.add(listener);
    return () => {
      this.statusListeners.delete(listener);
    };
  }

  private setStatus(status: ConnectionStatus, info: AppInfo | null = null, reconnected = false) {
    this.current = status;
    for (const listener of this.statusListeners) listener(status, { info, reconnected });
  }

  private checkConnection(resetBackoff: boolean) {
    if (this.current === "open" && this.socket) {
      if (resetBackoff || Date.now() - this.lastActivityAt > HEARTBEAT_ACTIVITY_GRACE_MS) {
        this.heartbeat(this.socket);
      }
      return;
    }
    if (this.current !== "closed") return;
    if (resetBackoff) {
      this.attempts = 0;
    } else if (this.attempts >= 2 && this.retryTimer !== null) {
      return;
    }
    if (this.retryTimer) {
      clearTimeout(this.retryTimer);
      this.retryTimer = null;
    }
    this.connect();
  }

  private setCheckTimer(callback: () => void, delay: number) {
    if (this.checkTimer !== null) clearTimeout(this.checkTimer);
    this.checkTimer = setTimeout(callback, delay);
  }

  private armHeartbeatTimeout(socket: WebSocket) {
    this.setCheckTimer(() => {
      console.warn("Verre WebSocket heartbeat timed out");
      this.disconnect(socket, HEARTBEAT_TIMEOUT_CLOSE_CODE);
    }, HEARTBEAT_TIMEOUT_MS);
  }

  private noteActivity(socket: WebSocket) {
    this.lastActivityAt = Date.now();
    if (this.current !== "open" || this.socket !== socket) return;
    if (this.heartbeatId === null) {
      this.setCheckTimer(() => this.heartbeat(socket), HEARTBEAT_INTERVAL_MS);
    } else {
      this.armHeartbeatTimeout(socket);
    }
  }

  private heartbeat(socket: WebSocket) {
    if (this.socket !== socket || this.heartbeatId !== null) return;
    if (socket.readyState !== WebSocket.OPEN) {
      this.disconnect(socket);
      return;
    }
    const id = this.nextId++;
    this.heartbeatId = id;
    this.armHeartbeatTimeout(socket);
    socket.send(JSON.stringify({ id, method: "app.ping", params: {} }));
  }

  private disconnect(socket: WebSocket, closeCode?: number) {
    if (this.socket !== socket) return;
    this.socket = null;
    this.heartbeatId = null;
    this.decoding = null;
    if (this.checkTimer !== null) clearTimeout(this.checkTimer);
    this.checkTimer = null;
    if (this.stableTimer !== null) clearTimeout(this.stableTimer);
    this.stableTimer = null;
    socket.close(closeCode);
    const delay = Math.min(MAX_BACKOFF_MS, 500 * 2 ** this.attempts++) * (0.75 + Math.random() / 2);
    this.retryTimer = setTimeout(() => this.connect(), delay);
    this.setStatus("closed");
    const queued = new Set(this.queue.map((entry) => entry.id));
    for (const [id, pending] of this.pending) {
      if (queued.has(id)) continue;
      pending.reject(new RpcFailure("disconnected", "Connection lost"));
      this.pending.delete(id);
    }
  }

  private connect() {
    this.retryTimer = null;
    this.setStatus("connecting");
    const socket = new WebSocket(this.url);
    socket.binaryType = "arraybuffer";
    this.socket = socket;
    this.setCheckTimer(() => this.disconnect(socket), CONNECT_TIMEOUT_MS);
    socket.onopen = () => {
      if (this.socket !== socket) return;
      const id = this.nextId++;
      this.pending.set(id, {
        resolve: (info) => {
          if (this.socket !== socket) return;
          if (this.stableTimer !== null) clearTimeout(this.stableTimer);
          this.stableTimer = setTimeout(() => {
            this.stableTimer = null;
            if (this.socket === socket && this.current === "open") this.attempts = 0;
          }, STABLE_CONNECTION_MS);
          const reconnected = this.everOpened;
          this.everOpened = true;
          const queued = this.queue;
          this.queue = [];
          this.current = "open";
          this.lastActivityAt = Date.now();
          this.setCheckTimer(() => this.heartbeat(socket), HEARTBEAT_INTERVAL_MS);
          this.setStatus("open", info as AppInfo, reconnected);
          for (const entry of queued) {
            if (this.socket !== socket || this.current !== "open") break;
            if (this.pending.has(entry.id)) socket.send(entry.frame);
          }
        },
        reject: () => this.disconnect(socket),
      });
      const helloParams = this.hello();
      const params: HelloParams = this.gzip
        ? { ...helloParams, compression: ["gzip"] }
        : helloParams;
      socket.send(JSON.stringify({ id, method: "app.hello", params }));
    };
    socket.onmessage = (message) => {
      if (this.socket !== socket) return;
      this.noteActivity(socket);
      const raw = message.data;
      if (typeof raw === "string" && this.decoding === null) {
        this.handle(raw, socket);
        return;
      }
      const prev = this.decoding ? this.decoding.catch(() => undefined) : Promise.resolve();
      const next = prev.then(async () => {
        if (this.socket !== socket) return;
        let text: string;
        if (typeof raw === "string") {
          text = raw;
        } else if (raw instanceof ArrayBuffer || raw instanceof Blob) {
          try {
            text = await gunzipText(raw);
          } catch (error) {
            console.warn("Verre WebSocket failed to decode frame", error);
            if (this.socket === socket) this.disconnect(socket);
            return;
          }
        } else {
          text = String(raw);
        }
        if (this.socket !== socket) return;
        try {
          this.handle(text, socket);
        } catch (error) {
          console.error("Verre WebSocket frame handler failed", error);
        }
      });
      this.decoding = next;
      void next.finally(() => {
        if (this.decoding === next) this.decoding = null;
      });
    };
    socket.onclose = (event) => {
      if (this.socket !== socket) return;
      console.warn(`Verre WebSocket closed (code ${event.code}, clean ${event.wasClean})`);
      this.disconnect(socket);
    };
  }

  private handle(text: string, socket: WebSocket) {
    let frame: {
      id?: number;
      result?: unknown;
      error?: { code: string; message: string };
      event?: string;
    };
    try {
      frame = JSON.parse(text);
    } catch {
      return;
    }
    if (typeof frame.id === "number") {
      if (frame.id === this.heartbeatId) {
        this.heartbeatId = null;
        this.setCheckTimer(() => this.heartbeat(socket), HEARTBEAT_INTERVAL_MS);
        return;
      }
      const pending = this.pending.get(frame.id);
      if (!pending) return;
      this.pending.delete(frame.id);
      if (frame.error) pending.reject(new RpcFailure(frame.error.code, frame.error.message));
      else pending.resolve(frame.result ?? {});
      return;
    }
    if (frame.event === "app.resync") {
      if (this.current === "open") this.setStatus("open", null, true);
      return;
    }
    if (typeof frame.event === "string") {
      for (const listener of this.eventListeners) listener(frame as unknown as ServerEvent);
    }
  }
}

export function wsUrl() {
  const scheme = location.protocol === "https:" ? "wss:" : "ws:";
  return `${scheme}//${location.host}/api/ws`;
}

export async function fetchWorkspacePdf(cwd: string, path: string, signal?: AbortSignal): Promise<Blob> {
  const query = new URLSearchParams({ cwd, path });
  const session = getSession();
  const response = await fetch(`/api/workspace/file?${query.toString()}`, {
    credentials: "same-origin",
    headers: session ? { authorization: `Bearer ${session}` } : {},
    signal,
  });
  if (!response.ok) {
    const text = await response.text().catch(() => "");
    throw new Error(text.trim() || `HTTP ${response.status}`);
  }
  return response.blob();
}

/** Only explicit sends call this; clipboard and drag/drop stay in the draft until then. */
export async function uploadLocalAttachment(file: File, keep: string[]): Promise<string> {
  const session = getSession();
  if (!session) throw new Error("Sign in before uploading a file");
  const query = new URLSearchParams({ name: file.name });
  const headers: Record<string, string> = { authorization: `Bearer ${session}`, "content-type": "application/octet-stream" };
  const protectedIds = keep.flatMap((path) => {
    const parent = path.split(/[/\\]/).at(-2);
    return parent && /^drop-[a-zA-Z0-9]{6}$/.test(parent) ? [parent] : [];
  });
  if (protectedIds.length) headers["x-verre-attachment-keep"] = protectedIds.join(",");
  const response = await fetch(`/api/workspace/attachment?${query}`, {
    method: "POST",
    credentials: "same-origin",
    headers,
    body: file,
  });
  if (!response.ok) {
    const text = await response.text().catch(() => "");
    throw new Error(text.trim() || `HTTP ${response.status}`);
  }
  const result = await response.json() as { path?: unknown };
  if (typeof result.path !== "string" || !result.path) throw new Error("Invalid upload response");
  return result.path;
}

async function authRequest<T>(path: string, init: RequestInit, read: (response: Response) => Promise<T>) {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), AUTH_TIMEOUT_MS);
  try {
    const response = await fetch(path, { ...init, credentials: "same-origin", signal: controller.signal });
    return await read(response);
  } catch (error) {
    if (controller.signal.aborted) throw new DOMException("Authentication request timed out", "TimeoutError");
    throw error;
  } finally {
    clearTimeout(timer);
  }
}

function postAuth<T>(path: string, body: unknown, read: (response: Response) => Promise<T>) {
  return authRequest(path, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  }, read);
}

async function optionalJson<T>(response: Response): Promise<T | null> {
  try {
    return await response.json() as T;
  } catch (error) {
    if (error instanceof SyntaxError) return null;
    throw error;
  }
}

async function keepSession(response: Response, rememberRemote = false) {
  const body = await optionalJson<Partial<AuthSession>>(response);
  if (body && typeof body.session === "string") setSession(body.session, rememberRemote && body.remoteClient === true);
  return body;
}

export const httpAuth: AuthApi = {
  async session() {
    const session = getSession();
    return authRequest("/api/auth/session", {
      headers: session ? { authorization: `Bearer ${session}` } : {},
    }, async (response) => {
      if (response.status === 401) {
        clearSession(session);
        return null;
      }
      if (!response.ok) throw new Error(`HTTP ${response.status}`);
      return response.json();
    });
  },
  local(token) {
    return postAuth("/api/auth/local", { token }, async (response) => {
      if (response.status === 429 || response.status >= 500) throw new Error(`HTTP ${response.status}`);
      if (!response.ok) return { ok: false };
      const body = await keepSession(response);
      return { ok: true, remoteClient: body?.remoteClient };
    });
  },
  pair(code, deviceName, proposedSession, remember) {
    return postAuth("/api/auth/pair", { code, deviceName, proposedSession }, async (response) => {
      if (response.ok) {
        const body = await keepSession(response, remember);
        return { ok: typeof body?.session === "string" };
      }
      const body = await optionalJson<{ error?: { message?: string }; message?: string }>(response);
      return { ok: false, status: response.status, message: body?.error?.message ?? body?.message };
    });
  },
};
