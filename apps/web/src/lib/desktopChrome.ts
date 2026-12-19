import { useEffect, useSyncExternalStore } from "react";

export type DesktopPlatform = "windows" | "macos" | "linux" | "web";
/** `custom`: frameless window, Verre draws the caption buttons. `overlay`: native traffic lights
 * over the web content. `native`: the OS title bar. `web`: a browser or a paired device. */
export type DesktopChromeMode = "custom" | "overlay" | "native" | "web";

export interface DesktopChromeState {
  platform: DesktopPlatform;
  chrome: DesktopChromeMode;
  maximized: boolean;
  /** macOS full screen, where the traffic lights leave the title strip. */
  fullscreen: boolean;
  embeddedCore: boolean;
  sshInstall: boolean;
  /** True inside a secondary remote/SSH host window opened by the desktop shell. */
  hostWindow: boolean;
  /** Host label displayed in the integrated title bar when a host window hides the OS caption bar. */
  hostTitle: string | null;
  /** The desktop window is hidden in the tray, which the WebView may not report as hidden. */
  hidden: boolean;
}

declare global {
  interface Window {
    __VERRE_DESKTOP__?: { platform?: string; chrome?: string; maximized?: boolean; fullscreen?: boolean; embeddedCore?: boolean; sshInstall?: boolean };
    __VERRE_HOST_DESKTOP__?: { platform?: string; chrome?: string; maximized?: boolean; fullscreen?: boolean; hostTitle?: string };
    __TAURI_INTERNALS__?: {
      invoke?: (cmd: string, args?: Record<string, unknown> | ArrayBuffer) => Promise<unknown>;
      transformCallback?: (callback: (event: { payload: unknown }) => void, once?: boolean) => number;
    };
  }
}

const WEB: DesktopChromeState = {
  platform: "web",
  chrome: "web",
  maximized: false,
  fullscreen: false,
  embeddedCore: false,
  sshInstall: false,
  hostWindow: false,
  hostTitle: null,
  hidden: false,
};

function detect(): DesktopChromeState {
  const injected = window.__VERRE_DESKTOP__;
  if (injected) {
    const platform = injected.platform === "windows" || injected.platform === "macos" ? injected.platform : "linux";
    const chrome = injected.chrome === "custom" || injected.chrome === "overlay" ? injected.chrome : "native";
    return {
      platform,
      chrome,
      maximized: injected.maximized === true,
      fullscreen: injected.fullscreen === true,
      embeddedCore: injected.embeddedCore === true,
      sshInstall: injected.sshInstall === true,
      hostWindow: false,
      hostTitle: null,
      hidden: false,
    };
  }
  const host = window.__VERRE_HOST_DESKTOP__;
  if (host) {
    const platform = host.platform === "windows" || host.platform === "macos" ? host.platform : "linux";
    const chrome = host.chrome === "custom" || host.chrome === "overlay" ? host.chrome : "native";
    const title = typeof host.hostTitle === "string" && host.hostTitle.trim() ? host.hostTitle.trim() : null;
    return {
      platform,
      chrome,
      maximized: host.maximized === true,
      fullscreen: host.fullscreen === true,
      embeddedCore: false,
      sshInstall: false,
      hostWindow: true,
      hostTitle: title,
      hidden: false,
    };
  }
  const params = new URLSearchParams(location.search);
  if (import.meta.env.DEV || import.meta.env.VITE_MOCK === "1" || params.get("mock") === "1") {
    const preview = params.get("chrome");
    if (preview === "windows") return { ...WEB, platform: "windows", chrome: "custom" };
    if (preview === "macos") return { ...WEB, platform: "macos", chrome: "overlay" };
  }
  return WEB;
}

let state = detect();
const listeners = new Set<() => void>();
document.documentElement.dataset.chrome = state.chrome;

/** True only in the primary local Verre desktop window (never in browsers or remote/SSH host windows). */
export function isLocalDesktopChrome(chrome: DesktopChromeState = state): boolean {
  return chrome.chrome !== "web" && !chrome.hostWindow;
}

function setWindowState(patch: Partial<Pick<DesktopChromeState, "maximized" | "fullscreen" | "hidden">>) {
  const next = { ...state, ...patch };
  if (next.maximized === state.maximized && next.fullscreen === state.fullscreen && next.hidden === state.hidden) return;
  state = next;
  for (const listener of listeners) listener();
}

window.addEventListener("verre:window-state", (event) => {
  const detail = (event as CustomEvent<{ maximized?: unknown; fullscreen?: unknown; hidden?: unknown }>).detail;
  if (typeof detail?.maximized === "boolean") setWindowState({ maximized: detail.maximized });
  if (typeof detail?.fullscreen === "boolean") setWindowState({ fullscreen: detail.fullscreen });
  if (typeof detail?.hidden === "boolean") setWindowState({ hidden: detail.hidden });
});

export function subscribeDesktopChrome(listener: () => void) {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function getDesktopChrome(): DesktopChromeState {
  return state;
}

async function invokeWindow(cmd: string): Promise<unknown> {
  if (state.chrome === "web") return undefined;
  const invoke = window.__TAURI_INTERNALS__?.invoke;
  if (!invoke) return undefined;
  try {
    return await invoke("window_control", { action: cmd });
  } catch {
    return undefined;
  }
}

let readySignaled = false;

/** Tells the Windows frameless desktop shell that the first themed frame has mounted so it can
 * reveal the window cleanly without a blank startup flash. Safe to call multiple times. */
export function signalDesktopReady(): Promise<void> {
  if (readySignaled || state.chrome !== "custom") return Promise.resolve();
  readySignaled = true;
  return invokeWindow("ready").then((maximized) => {
    if (typeof maximized === "boolean") setWindowState({ maximized });
  });
}

export const startWindowDragging = () => invokeWindow("start_dragging");
export const startWindowResize = (edge: "north" | "north_west" | "north_east") => invokeWindow(`resize_${edge}`);
export const minimizeWindow = () => invokeWindow("minimize");
export const toggleMaximizeWindow = () => invokeWindow("toggle_maximize");
export const closeWindow = () => invokeWindow("close");

let lastAppliedZoom: number | null = null;

export async function setDesktopZoom(factor: number): Promise<boolean> {
  if (!isLocalDesktopChrome()) return false;
  if (lastAppliedZoom === factor) return true;
  const invoke = window.__TAURI_INTERNALS__?.invoke;
  if (!invoke) return false;
  try {
    await invoke("plugin:webview|set_webview_zoom", { label: "main", value: factor });
    lastAppliedZoom = factor;
    document.documentElement.style.setProperty("--desktop-zoom", String(factor));
    return true;
  } catch {
    return false;
  }
}

let fontFamilies: Promise<string[]> | null = null;

export function listSystemFontFamilies(): Promise<string[]> {
  if (!isLocalDesktopChrome()) return Promise.resolve([]);
  const invoke = window.__TAURI_INTERNALS__?.invoke;
  if (!invoke) return Promise.resolve([]);
  fontFamilies ??= invoke("list_font_families").then(
    (result) => (Array.isArray(result) ? result.filter((family): family is string => typeof family === "string") : []),
    (error: unknown) => {
      fontFamilies = null;
      throw error;
    },
  );
  return fontFamilies;
}

/** Whether the desktop app starts in the tray at sign-in; null outside the desktop shell. */
export async function getLaunchAtLogin(): Promise<boolean | null> {
  if (!isLocalDesktopChrome()) return null;
  const invoke = window.__TAURI_INTERNALS__?.invoke;
  if (!invoke) return null;
  try {
    const result = await invoke("launch_at_login");
    return typeof result === "boolean" ? result : null;
  } catch {
    return null;
  }
}

/** Returns the state the system reports after the change. */
export async function setLaunchAtLogin(enabled: boolean): Promise<boolean> {
  const invoke = window.__TAURI_INTERNALS__?.invoke;
  if (!isLocalDesktopChrome() || !invoke) throw new Error("Only available in the desktop app");
  return (await invoke("set_launch_at_login", { enabled })) === true;
}

export function canPickSystemFolder() {
  return isLocalDesktopChrome() && !!window.__TAURI_INTERNALS__?.invoke;
}

export function canOpenRemoteHost() {
  return isLocalDesktopChrome() && !!window.__TAURI_INTERNALS__?.invoke;
}

export async function pickSystemFolder(defaultPath?: string): Promise<string | null> {
  if (!isLocalDesktopChrome()) return null;
  const invoke = window.__TAURI_INTERNALS__?.invoke;
  if (!invoke) return null;
  try {
    const result = await invoke("plugin:dialog|open", {
      options: {
        directory: true,
        multiple: false,
        ...(defaultPath ? { defaultPath } : {}),
      },
    });
    if (typeof result === "string" && result.trim()) return result;
    if (Array.isArray(result) && typeof result[0] === "string" && result[0].trim()) return result[0];
    return null;
  } catch {
    return null;
  }
}

/** Absolute paths chosen in the system file dialog. Empty outside the desktop shell. */
export async function pickSystemFiles(): Promise<string[]> {
  if (!isLocalDesktopChrome()) return [];
  const invoke = window.__TAURI_INTERNALS__?.invoke;
  if (!invoke) return [];
  try {
    const result = await invoke("plugin:dialog|open", { options: { multiple: true } });
    const paths = Array.isArray(result) ? result : [result];
    return paths.filter((path): path is string => typeof path === "string" && path.trim() !== "");
  } catch {
    return [];
  }
}

export type FileDropEvent = { kind: "over" } | { kind: "leave" } | { kind: "drop"; paths: string[] };

/**
 * The desktop webview handles file drops natively and reports absolute paths; HTML drop
 * events carry no paths there. Returns an unsubscribe function, or null outside the shell.
 */
export function listenFileDrops(handler: (event: FileDropEvent) => void): (() => void) | null {
  if (!isLocalDesktopChrome()) return null;
  const internals = window.__TAURI_INTERNALS__;
  const invoke = internals?.invoke;
  const transform = internals?.transformCallback;
  if (!invoke || !transform) return null;
  let listening = true;
  const subscriptions = (
    [
      ["tauri://drag-enter", () => handler({ kind: "over" })],
      ["tauri://drag-over", () => handler({ kind: "over" })],
      ["tauri://drag-leave", () => handler({ kind: "leave" })],
      [
        "tauri://drag-drop",
        (payload: unknown) => {
          const paths = (payload as { paths?: unknown } | null)?.paths;
          handler({ kind: "drop", paths: Array.isArray(paths) ? paths.filter((path): path is string => typeof path === "string") : [] });
        },
      ],
    ] as const
  ).map(([event, callback]) => {
    const id = transform((message) => {
      if (listening) callback(message.payload);
    });
    return invoke("plugin:event|listen", { event, target: { kind: "Any" }, handler: id })
      .then((eventId) => ({ event, eventId }))
      .catch(() => null);
  });
  return () => {
    listening = false;
    for (const subscription of subscriptions) {
      void subscription.then((active) => {
        if (active) void invoke("plugin:event|unlisten", { event: active.event, eventId: active.eventId }).catch(() => {});
      });
    }
  };
}

async function queryWindowFlag(command: "is_maximized" | "is_fullscreen"): Promise<boolean | undefined> {
  const result = await invokeWindow(command);
  return typeof result === "boolean" ? result : undefined;
}

export function useDesktopChrome(): DesktopChromeState {
  const current = useSyncExternalStore(subscribeDesktopChrome, getDesktopChrome);
  const chrome = current.chrome;
  useEffect(() => {
    if (chrome === "custom") {
      void queryWindowFlag("is_maximized").then((maximized) => {
        if (maximized !== undefined) setWindowState({ maximized });
      });
    } else if (chrome === "overlay") {
      void queryWindowFlag("is_fullscreen").then((fullscreen) => {
        if (fullscreen !== undefined) setWindowState({ fullscreen });
      });
    }
  }, [chrome]);
  return current;
}
