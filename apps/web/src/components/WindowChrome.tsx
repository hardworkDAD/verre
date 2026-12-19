import type * as React from "react";
import { useT } from "~/i18n";
import { closeWindow, minimizeWindow, startWindowDragging, startWindowResize, toggleMaximizeWindow, useDesktopChrome } from "~/lib/desktopChrome";
import { cn } from "~/lib/utils";
import { usePrefs } from "~/state/prefs";
import { useStore } from "~/state/store";
import { useMediaQuery } from "./hooks";

const INTERACTIVE =
  'button, a, input, textarea, select, label, [contenteditable], [role="button"], [role="menuitem"], [role="menuitemcheckbox"], [role="menuitemradio"], [role="option"], [role="combobox"], [role="switch"], [role="tab"], [role="checkbox"], [role="radio"], [data-no-drag]';

const captionClass =
  "inline-flex h-full w-[46px] items-center justify-center text-foreground/80 outline-none transition-colors duration-150 ease-out focus-visible:bg-foreground/[0.08] [&_svg]:pointer-events-none [&_svg]:transition-[scale] [&_svg]:duration-100 active:[&_svg]:scale-90";

/** Windows caption buttons and top-edge resize strip for the frameless desktop window. Renders nothing anywhere else. */
export function WindowControls() {
  const t = useT();
  const { chrome, maximized } = useDesktopChrome();
  if (chrome !== "custom") return null;
  return (
    <>
      {!maximized ? (
        <div className="fixed inset-x-0 top-0 z-[70] flex h-[5px] select-none" data-no-drag>
          <div
            className="h-full w-2.5 shrink-0 cursor-nwse-resize"
            onMouseDown={(event) => {
              if (event.button === 0) void startWindowResize("north_west");
            }}
          />
          <div
            className="h-full flex-1 cursor-ns-resize"
            onMouseDown={(event) => {
              if (event.button === 0) void startWindowResize("north");
            }}
          />
          <div
            className="h-full w-2.5 shrink-0 cursor-nesw-resize"
            onMouseDown={(event) => {
              if (event.button === 0) void startWindowResize("north_east");
            }}
          />
        </div>
      ) : null}
      <div className="fixed top-0 right-0 z-[65] flex h-(--workspace-topbar-height) items-stretch select-none" data-no-drag>
        <span aria-hidden className="my-auto me-0.5 h-4 w-px bg-border/80" />
        <button type="button" tabIndex={-1} aria-label={t("window.minimize")} title={t("window.minimize")} onClick={() => void minimizeWindow()} className={cn(captionClass, "hover:bg-foreground/[0.08] active:bg-foreground/[0.12]")}>
          <svg width="10" height="10" viewBox="0 0 10 10" aria-hidden shapeRendering="crispEdges">
            <path d="M0 5.5h10" stroke="currentColor" strokeWidth="1" />
          </svg>
        </button>
        <button
          type="button"
          tabIndex={-1}
          aria-label={maximized ? t("window.restore") : t("window.maximize")}
          title={maximized ? t("window.restore") : t("window.maximize")}
          onClick={() => void toggleMaximizeWindow()}
          className={cn(captionClass, "hover:bg-foreground/[0.08] active:bg-foreground/[0.12]")}
        >
          {maximized ? (
            <svg width="10" height="10" viewBox="0 0 10 10" aria-hidden shapeRendering="crispEdges" fill="none" stroke="currentColor" strokeWidth="1">
              <rect x="0.5" y="2.5" width="7" height="7" />
              <path d="M2.5 2.5V0.5h7v7h-2" />
            </svg>
          ) : (
            <svg width="10" height="10" viewBox="0 0 10 10" aria-hidden shapeRendering="crispEdges" fill="none" stroke="currentColor" strokeWidth="1">
              <rect x="0.5" y="0.5" width="9" height="9" />
            </svg>
          )}
        </button>
        <button type="button" tabIndex={-1} aria-label={t("window.close")} title={t("window.close")} onClick={() => void closeWindow()} className={cn(captionClass, "hover:bg-[#e81123] hover:text-white active:bg-[#f1707a] active:text-white")}>
          <svg width="10" height="10" viewBox="0 0 10 10" aria-hidden fill="none" stroke="currentColor" strokeWidth="1" strokeLinecap="square">
            <path d="M0.5 0.5l9 9M9.5 0.5l-9 9" />
          </svg>
        </button>
      </div>
    </>
  );
}

function shouldIgnoreDrag(event: React.MouseEvent<HTMLElement>) {
  if (event.defaultPrevented || !(event.target instanceof Element)) return true;
  // React bubbles synthetic events out of Portals (menus, popovers, dialogs) mounted inside a
  // header; ignore anything outside the header's own DOM subtree.
  if (!event.currentTarget.contains(event.target)) return true;
  return event.target.closest(INTERACTIVE) !== null;
}

type DragProps = Pick<React.HTMLAttributes<HTMLElement>, "onMouseDown" | "onDoubleClick"> & { "data-window-drag-region"?: "" };

/** Lets empty parts of a top bar move the window (and double-click maximise it) on desktop shells
 * that draw their own title bar. Clicks on controls inside the bar are left alone.
 *
 * Deliberately not `data-tauri-drag-region`: Tauri's built-in drag script would handle the same
 * mouse events, and a second toggle_maximize on double-click undoes the first. */
export function useWindowDragProps(): DragProps {
  const { chrome } = useDesktopChrome();
  if (chrome !== "custom" && chrome !== "overlay") return {};
  return {
    "data-window-drag-region": "",
    onMouseDown: (event) => {
      if (event.button !== 0 || event.detail !== 1 || shouldIgnoreDrag(event)) return;
      void startWindowDragging();
    },
    onDoubleClick: (event) => {
      if (event.button !== 0 || shouldIgnoreDrag(event)) return;
      void toggleMaximizeWindow();
    },
  };
}

const TRAFFIC_LIGHTS = "ps-(--traffic-lights-inset)";
const CAPTION_BUTTONS = "pe-[152px]";

/** Padding that keeps a top bar's own controls clear of the traffic lights or caption buttons.
 * `main` is the thread header beside an optional right drawer; `main-full` spans to the window edge. */
export function useHeaderChromeClass(slot: "sidebar" | "main" | "main-full" | "drawer"): string {
  const { chrome, fullscreen } = useDesktopChrome();
  const collapsed = usePrefs((s) => s.sidebarCollapsed);
  const drawerOpen = useStore((s) => Boolean(s.rightDrawer));
  const desktop = useMediaQuery("(min-width: 48rem)");
  if (chrome === "overlay") {
    if (fullscreen || slot === "drawer") return "";
    if (slot === "sidebar") return TRAFFIC_LIGHTS;
    return collapsed ? TRAFFIC_LIGHTS : "max-md:ps-(--traffic-lights-inset)";
  }
  if (chrome !== "custom" || slot === "sidebar") return "";
  if (slot === "main" && drawerOpen && desktop) return "";
  return CAPTION_BUTTONS;
}

/** True when the window has no native title bar, so every view needs a draggable top strip. */
export function useIntegratedTitleBar() {
  const { chrome } = useDesktopChrome();
  return chrome === "custom" || chrome === "overlay";
}

/** Whether the sidebar's title row shows the Verre name. macOS already names the app in the menu
 * bar, so there the row keeps only the traffic lights and the sidebar toggle, like the system's own
 * apps, with the toggle where the expand button sits once the sidebar is collapsed. */
export function useSidebarBrand() {
  return useDesktopChrome().chrome !== "overlay";
}
