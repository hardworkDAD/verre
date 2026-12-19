import { afterEach, describe, expect, it, vi } from "vitest";

interface StubEnvOptions {
  desktop?: Record<string, unknown>;
  hostDesktop?: Record<string, unknown>;
  invoke?: (cmd: string, args?: Record<string, unknown> | ArrayBuffer) => Promise<unknown>;
}

async function loadDesktopChrome(options: StubEnvOptions = {}) {
  vi.resetModules();
  const listeners = new Map<string, Set<(event: Event) => void>>();
  const dataset: Record<string, string> = {};
  const styleProps = new Map<string, string>();
  const fakeWindow = {
    __VERRE_DESKTOP__: options.desktop,
    __VERRE_HOST_DESKTOP__: options.hostDesktop,
    __TAURI_INTERNALS__: options.invoke
      ? {
          invoke: options.invoke,
          transformCallback: () => 1,
        }
      : undefined,
    addEventListener(type: string, listener: (event: Event) => void) {
      let set = listeners.get(type);
      if (!set) {
        set = new Set();
        listeners.set(type, set);
      }
      set.add(listener);
    },
    dispatchEvent(event: { type: string; detail?: unknown }) {
      for (const listener of listeners.get(event.type) ?? []) {
        listener(event as unknown as Event);
      }
    },
  };
  vi.stubGlobal("window", fakeWindow);
  vi.stubGlobal("location", { search: "" });
  vi.stubGlobal("document", {
    documentElement: {
      dataset,
      style: {
        setProperty(name: string, value: string) {
          styleProps.set(name, value);
        },
      },
    },
  });
  const mod = await import("./desktopChrome");
  return { mod, fakeWindow, dataset, styleProps };
}

describe("desktopChrome", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("uses unified self-window controls and local desktop capabilities in the main window", async () => {
    const calls: Array<{ cmd: string; args: unknown }> = [];
    const { mod, dataset } = await loadDesktopChrome({
      desktop: { platform: "windows", chrome: "custom", embeddedCore: true, sshInstall: true },
      invoke: async (cmd, args) => {
        calls.push({ cmd, args });
        return cmd === "window_control" && (args as { action?: string })?.action === "is_maximized" ? true : undefined;
      },
    });

    expect(dataset.chrome).toBe("custom");
    expect(mod.getDesktopChrome()).toMatchObject({
      platform: "windows",
      chrome: "custom",
      embeddedCore: true,
      sshInstall: true,
      hostWindow: false,
      hostTitle: null,
    });
    expect(mod.isLocalDesktopChrome()).toBe(true);
    expect(mod.canPickSystemFolder()).toBe(true);
    expect(mod.canOpenRemoteHost()).toBe(true);

    await mod.signalDesktopReady();
    await mod.signalDesktopReady();
    await mod.minimizeWindow();
    await mod.toggleMaximizeWindow();
    await mod.startWindowResize("north");
    expect(calls).toEqual([
      { cmd: "window_control", args: { action: "ready" } },
      { cmd: "window_control", args: { action: "minimize" } },
      { cmd: "window_control", args: { action: "toggle_maximize" } },
      { cmd: "window_control", args: { action: "resize_north" } },
    ]);
  });

  it("isolates secondary host windows to self-frame controls while revealing custom chrome cleanly", async () => {
    const calls: Array<{ cmd: string; args: unknown }> = [];
    const { mod, fakeWindow, dataset } = await loadDesktopChrome({
      hostDesktop: { platform: "windows", chrome: "custom", hostTitle: "SSH · ggwk:47600" },
      invoke: async (cmd, args) => {
        calls.push({ cmd, args });
        if (cmd === "window_control" && (args as { action?: string })?.action === "ready") {
          return true;
        }
        return undefined;
      },
    });
    await mod.signalDesktopReady();

    expect(dataset.chrome).toBe("custom");
    expect(mod.getDesktopChrome()).toMatchObject({
      platform: "windows",
      chrome: "custom",
      hostWindow: true,
      hostTitle: "SSH · ggwk:47600",
      maximized: true,
      embeddedCore: false,
      sshInstall: false,
    });
    expect(mod.isLocalDesktopChrome()).toBe(false);
    expect(mod.canPickSystemFolder()).toBe(false);
    expect(mod.canOpenRemoteHost()).toBe(false);
    expect(mod.listenFileDrops(() => {})).toBeNull();
    await expect(mod.pickSystemFolder()).resolves.toBeNull();
    await expect(mod.pickSystemFiles()).resolves.toEqual([]);
    await expect(mod.listSystemFontFamilies()).resolves.toEqual([]);
    await expect(mod.getLaunchAtLogin()).resolves.toBeNull();
    await expect(mod.setDesktopZoom(1.2)).resolves.toBe(false);

    await mod.startWindowDragging();
    await mod.startWindowResize("north_east");
    await mod.minimizeWindow();
    await mod.toggleMaximizeWindow();
    await mod.closeWindow();
    expect(calls).toEqual([
      { cmd: "window_control", args: { action: "ready" } },
      { cmd: "window_control", args: { action: "start_dragging" } },
      { cmd: "window_control", args: { action: "resize_north_east" } },
      { cmd: "window_control", args: { action: "minimize" } },
      { cmd: "window_control", args: { action: "toggle_maximize" } },
      { cmd: "window_control", args: { action: "close" } },
    ]);

    fakeWindow.dispatchEvent({ type: "verre:window-state", detail: { maximized: false } });
    expect(mod.getDesktopChrome().maximized).toBe(false);
  });

  it("stays in web mode when neither desktop bridge is present", async () => {
    const { mod, dataset } = await loadDesktopChrome();
    expect(dataset.chrome).toBe("web");
    expect(mod.isLocalDesktopChrome()).toBe(false);
    expect(mod.canPickSystemFolder()).toBe(false);
    expect(mod.canOpenRemoteHost()).toBe(false);
    expect(mod.getDesktopChrome().hostWindow).toBe(false);
  });
});
