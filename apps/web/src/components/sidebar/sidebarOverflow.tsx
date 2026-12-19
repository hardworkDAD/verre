import {
  Component,
  createContext,
  type ErrorInfo,
  type ReactNode,
  type RefObject,
  useCallback,
  useContext,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { createPortal } from "react-dom";
import { recordAppError } from "~/components/AppErrorBoundary";
import { cn, overlayOpen } from "~/lib/utils";

export const SIDEBAR_OVERFLOW_MAX_EXTRA_PX = 260;
export const SIDEBAR_OVERFLOW_VIEWPORT_MARGIN_PX = 16;
export const SIDEBAR_OVERFLOW_MIN_GAIN_PX = 4;
const EXIT_DURATION_MS = 150;

export interface RowRect {
  left: number;
  top: number;
  width: number;
  height: number;
}

export interface ExpandedPillLayout {
  expanded: boolean;
  width: number;
  clipped: boolean;
}

/** Pure width calculation for a hovered sidebar row that expands past the sidebar's right border. */
export function computeExpandedPillLayout({
  baseLeft,
  baseWidth,
  intrinsicWidth,
  viewportWidth,
  maxExtra = SIDEBAR_OVERFLOW_MAX_EXTRA_PX,
  viewportMargin = SIDEBAR_OVERFLOW_VIEWPORT_MARGIN_PX,
}: {
  baseLeft: number;
  baseWidth: number;
  intrinsicWidth: number;
  viewportWidth: number;
  maxExtra?: number;
  viewportMargin?: number;
}): ExpandedPillLayout {
  if (baseWidth <= 0 || viewportWidth <= 0) {
    return { expanded: false, width: Math.max(0, baseWidth), clipped: false };
  }
  const available = Math.floor(viewportWidth - baseLeft - viewportMargin);
  const maxAllowed = Math.max(baseWidth, Math.min(Math.round(baseWidth + maxExtra), available));
  const needed = Math.ceil(intrinsicWidth);
  if (needed <= baseWidth + SIDEBAR_OVERFLOW_MIN_GAIN_PX || maxAllowed <= baseWidth + SIDEBAR_OVERFLOW_MIN_GAIN_PX) {
    return { expanded: false, width: baseWidth, clipped: false };
  }
  const width = Math.min(needed, maxAllowed);
  return {
    expanded: true,
    width,
    clipped: needed > width + 1,
  };
}

export function isElementTruncated(element: HTMLElement | null): boolean {
  if (!element) return false;
  return element.scrollWidth > element.clientWidth + 1;
}

interface ActiveOverflow {
  id: string;
  rect: RowRect;
  pinned: boolean;
}

interface ExitingOverflow {
  id: string;
  rect: RowRect;
  width: number;
  clipped: boolean;
}

interface SidebarOverflowState {
  active: ActiveOverflow | null;
  exiting: ExitingOverflow | null;
}

interface SidebarOverflowActions {
  isActive: (id: string) => boolean;
  activate: (id: string, target: HTMLElement) => void;
  deactivate: (id: string, measuredWidth: number, clipped: boolean) => void;
  cancel: (id: string) => void;
  reject: (id: string) => void;
  setPinned: (id: string, pinned: boolean) => void;
  release: (id: string) => void;
  forwardWheel: (deltaY: number, deltaX: number) => void;
}

const SidebarOverflowWidthContext = createContext<number>(0);
const SidebarOverflowStateContext = createContext<SidebarOverflowState | null>(null);
const SidebarOverflowActionsContext = createContext<SidebarOverflowActions | null>(null);
const SidebarOverflowMeasuredContext = createContext<RefObject<Map<string, { width: number; clipped: boolean }>> | null>(null);

export function SidebarOverflowProvider({
  scrollerRef,
  listWidth,
  children,
}: {
  scrollerRef: RefObject<HTMLDivElement | null>;
  listWidth: number;
  children: ReactNode;
}) {
  const [active, setActive] = useState<ActiveOverflow | null>(null);
  const [exiting, setExiting] = useState<ExitingOverflow | null>(null);
  const activeRef = useRef<ActiveOverflow | null>(null);
  activeRef.current = active;
  const listWidthRef = useRef(listWidth);
  listWidthRef.current = listWidth;
  const measuredWidthsRef = useRef<Map<string, { width: number; clipped: boolean }>>(new Map());
  const rejectedRef = useRef<Map<string, number>>(new Map());
  const exitTimerRef = useRef<number | null>(null);

  const clearExitTimer = useCallback(() => {
    if (exitTimerRef.current !== null) {
      window.clearTimeout(exitTimerRef.current);
      exitTimerRef.current = null;
    }
  }, []);

  const clearAll = useCallback(() => {
    clearExitTimer();
    setActive(null);
    setExiting(null);
  }, [clearExitTimer]);

  const scheduleExit = useCallback(
    (entry: ExitingOverflow) => {
      clearExitTimer();
      setExiting(entry);
      exitTimerRef.current = window.setTimeout(() => {
        exitTimerRef.current = null;
        setExiting((current) => (current?.id === entry.id ? null : current));
      }, EXIT_DURATION_MS);
    },
    [clearExitTimer],
  );

  useEffect(() => {
    rejectedRef.current.clear();
    clearAll();
  }, [listWidth, clearAll]);

  useEffect(() => {
    const scroller = scrollerRef.current;
    const onScroll = () => clearAll();
    const onResize = () => clearAll();
    const onBlur = () => clearAll();
    scroller?.addEventListener("scroll", onScroll, { passive: true });
    window.addEventListener("resize", onResize);
    window.addEventListener("blur", onBlur);
    return () => {
      scroller?.removeEventListener("scroll", onScroll);
      window.removeEventListener("resize", onResize);
      window.removeEventListener("blur", onBlur);
      clearExitTimer();
    };
  }, [scrollerRef, clearAll, clearExitTimer]);

  const isActive = useCallback((id: string) => activeRef.current?.id === id, []);

  const activate = useCallback(
    (id: string, target: HTMLElement) => {
      const scroller = scrollerRef.current;
      if (!scroller || !scroller.closest("[data-app-sidebar]") || overlayOpen()) return;
      if (rejectedRef.current.get(id) === listWidthRef.current) return;
      const box = target.getBoundingClientRect();
      if (box.width <= 0 || box.height <= 0) return;
      const rect: RowRect = { left: box.left, top: box.top, width: box.width, height: box.height };
      const previous = activeRef.current;
      if (previous && previous.id === id) {
        setActive({ id, rect, pinned: previous.pinned });
        return;
      }
      if (previous && previous.pinned) return;
      if (previous && previous.id !== id) {
        const last = measuredWidthsRef.current.get(previous.id);
        if (last && last.width > previous.rect.width + SIDEBAR_OVERFLOW_MIN_GAIN_PX) {
          scheduleExit({
            id: previous.id,
            rect: previous.rect,
            width: last.width,
            clipped: last.clipped,
          });
        }
      }
      setActive({ id, rect, pinned: false });
    },
    [scrollerRef, scheduleExit],
  );

  const deactivate = useCallback(
    (id: string, measuredWidth: number, clipped: boolean) => {
      const current = activeRef.current;
      if (!current || current.id !== id || current.pinned) return;
      setActive(null);
      if (measuredWidth > current.rect.width + SIDEBAR_OVERFLOW_MIN_GAIN_PX) {
        scheduleExit({ id, rect: current.rect, width: measuredWidth, clipped });
      }
    },
    [scheduleExit],
  );

  const cancel = useCallback(
    (id: string) => {
      setActive((current) => (current?.id === id && !current.pinned ? null : current));
    },
    [],
  );

  const reject = useCallback((id: string) => {
    rejectedRef.current.set(id, listWidthRef.current);
    setActive((current) => (current?.id === id && !current.pinned ? null : current));
  }, []);

  const setPinned = useCallback((id: string, pinned: boolean) => {
    setActive((current) => {
      if (!current || current.id !== id) return current;
      if (current.pinned === pinned) return current;
      return { ...current, pinned };
    });
  }, []);

  const release = useCallback((id: string) => {
    measuredWidthsRef.current.delete(id);
    rejectedRef.current.delete(id);
    setActive((current) => (current?.id === id ? null : current));
    setExiting((current) => (current?.id === id ? null : current));
  }, []);

  const forwardWheel = useCallback(
    (deltaY: number, deltaX: number) => {
      const scroller = scrollerRef.current;
      if (scroller) {
        scroller.scrollTop += deltaY;
        scroller.scrollLeft += deltaX;
      }
      clearAll();
    },
    [scrollerRef, clearAll],
  );

  const actions = useMemo<SidebarOverflowActions>(
    () => ({
      isActive,
      activate,
      deactivate,
      cancel,
      reject,
      setPinned,
      release,
      forwardWheel,
    }),
    [isActive, activate, deactivate, cancel, reject, setPinned, release, forwardWheel],
  );

  const state = useMemo<SidebarOverflowState>(() => ({ active, exiting }), [active, exiting]);

  return (
    <SidebarOverflowMeasuredContext value={measuredWidthsRef}>
      <SidebarOverflowActionsContext value={actions}>
        <SidebarOverflowWidthContext value={listWidth}>
          <SidebarOverflowStateContext value={state}>{children}</SidebarOverflowStateContext>
        </SidebarOverflowWidthContext>
      </SidebarOverflowActionsContext>
    </SidebarOverflowMeasuredContext>
  );
}

export function useSidebarOverflowActions() {
  return useContext(SidebarOverflowActionsContext);
}

/** Measures whether a sidebar label currently overflows its inline box; re-checks only when label text or sidebar width changes. */
export function useTruncatedLabel(ref: RefObject<HTMLElement | null>, deps: readonly unknown[]): boolean {
  const listWidth = useContext(SidebarOverflowWidthContext);
  const [truncated, setTruncated] = useState(false);
  useLayoutEffect(() => {
    const next = isElementTruncated(ref.current);
    setTruncated((prev) => (prev === next ? prev : next));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [listWidth, ...deps]);
  return truncated;
}

/** Handles pointer leave from an underlying sidebar row without cancelling when the pointer hands off to its portal pill. */
export function shouldCancelOnRowLeave(relatedTarget: EventTarget | null): boolean {
  if (relatedTarget instanceof Element && relatedTarget.closest("[data-sidebar-overflow-pill]")) {
    return false;
  }
  return true;
}

export interface SidebarOverflowRenderState {
  clipped: boolean;
  measuring: boolean;
  setPinned: (pinned: boolean) => void;
  dismiss: () => void;
}

export function SidebarOverflowPortal({
  rowKey,
  measureKey,
  activeHighlight,
  radiusClass,
  children,
}: {
  rowKey: string;
  measureKey: string;
  activeHighlight?: boolean;
  radiusClass: string;
  children: (state: SidebarOverflowRenderState) => ReactNode;
}) {
  const state = useContext(SidebarOverflowStateContext);
  const actions = useContext(SidebarOverflowActionsContext);
  const measuredMapRef = useContext(SidebarOverflowMeasuredContext);
  const release = actions?.release;

  useEffect(() => {
    return () => {
      release?.(rowKey);
    };
  }, [release, rowKey]);

  const isActive = state?.active?.id === rowKey;
  const isExiting = !isActive && state?.exiting?.id === rowKey;

  if (!state || !actions || (!isActive && !isExiting)) return null;

  if (isActive && state.active) {
    return (
      <OverflowPillGuard onError={() => actions.release(rowKey)}>
        <ActiveOverflowPill
          rowKey={rowKey}
          measureKey={measureKey}
          rect={state.active.rect}
          pinned={state.active.pinned}
          activeHighlight={!!activeHighlight}
          radiusClass={radiusClass}
          measuredMapRef={measuredMapRef}
          onReject={actions.reject}
          onDeactivate={actions.deactivate}
          onSetPinned={actions.setPinned}
          onForwardWheel={actions.forwardWheel}
        >
          {children}
        </ActiveOverflowPill>
      </OverflowPillGuard>
    );
  }

  if (isExiting && state.exiting) {
    return (
      <OverflowPillGuard onError={() => actions.release(rowKey)}>
        <ExitingOverflowPill
          rect={state.exiting.rect}
          initialWidth={state.exiting.width}
          clipped={state.exiting.clipped}
          activeHighlight={!!activeHighlight}
          radiusClass={radiusClass}
        >
          {children}
        </ExitingOverflowPill>
      </OverflowPillGuard>
    );
  }

  return null;
}

class OverflowPillGuard extends Component<{ onError: () => void; children: ReactNode }, { failed: boolean }> {
  state = { failed: false };
  static getDerivedStateFromError() {
    return { failed: true };
  }
  componentDidCatch(error: Error, info: ErrorInfo) {
    recordAppError("sidebar-overflow", error, info.componentStack ?? undefined);
    console.error("[Verre SidebarOverflow]", error, info.componentStack);
    this.props.onError();
  }
  render() {
    return this.state.failed ? null : this.props.children;
  }
}

function ActiveOverflowPill({
  rowKey,
  measureKey,
  rect,
  pinned,
  activeHighlight,
  radiusClass,
  measuredMapRef,
  onReject,
  onDeactivate,
  onSetPinned,
  onForwardWheel,
  children,
}: {
  rowKey: string;
  measureKey: string;
  rect: RowRect;
  pinned: boolean;
  activeHighlight: boolean;
  radiusClass: string;
  measuredMapRef: RefObject<Map<string, { width: number; clipped: boolean }>> | null;
  onReject: (id: string) => void;
  onDeactivate: (id: string, width: number, clipped: boolean) => void;
  onSetPinned: (id: string, pinned: boolean) => void;
  onForwardWheel: (deltaY: number, deltaX: number) => void;
  children: (state: SidebarOverflowRenderState) => ReactNode;
}) {
  const pillRef = useRef<HTMLDivElement>(null);
  const measureRef = useRef<HTMLDivElement>(null);
  const [measured, setMeasured] = useState<{ key: string; layout: ExpandedPillLayout } | null>(null);
  const [expanded, setExpanded] = useState(false);
  const needsMeasure = measured?.key !== measureKey;
  const layout = measured?.layout ?? null;
  const layoutRef = useRef<ExpandedPillLayout | null>(null);
  layoutRef.current = layout;

  useLayoutEffect(() => {
    if (!needsMeasure) return;
    const measureEl = measureRef.current;
    if (!measureEl) return;
    const intrinsicWidth = measureEl.getBoundingClientRect().width;
    const computed = computeExpandedPillLayout({
      baseLeft: rect.left,
      baseWidth: rect.width,
      intrinsicWidth,
      viewportWidth: window.innerWidth,
    });
    if (!computed.expanded) {
      onReject(rowKey);
      return;
    }
    measuredMapRef?.current.set(rowKey, { width: computed.width, clipped: computed.clipped });
    setMeasured({ key: measureKey, layout: computed });
  }, [needsMeasure, measureKey, rowKey, rect.left, rect.width, measuredMapRef, onReject]);

  // Expand on the frame after baseWidth has committed so the CSS width transition runs smoothly.
  useEffect(() => {
    if (!layout) return;
    let frame2 = 0;
    const frame1 = window.requestAnimationFrame(() => {
      frame2 = window.requestAnimationFrame(() => setExpanded(true));
    });
    return () => {
      window.cancelAnimationFrame(frame1);
      window.cancelAnimationFrame(frame2);
    };
  }, [layout]);

  const prevPinnedRef = useRef(pinned);
  useEffect(() => {
    const wasPinned = prevPinnedRef.current;
    prevPinnedRef.current = pinned;
    if (wasPinned && !pinned && !pillRef.current?.matches(":hover")) {
      const current = layoutRef.current;
      onDeactivate(rowKey, current?.width ?? rect.width, current?.clipped ?? false);
    }
  }, [pinned, rowKey, rect.width, onDeactivate]);

  const setPinned = useCallback((next: boolean) => onSetPinned(rowKey, next), [onSetPinned, rowKey]);
  const dismiss = useCallback(() => {
    const current = layoutRef.current;
    onDeactivate(rowKey, current?.width ?? rect.width, current?.clipped ?? false);
  }, [onDeactivate, rowKey, rect.width]);

  const renderState = useMemo<SidebarOverflowRenderState>(
    () => ({ clipped: layout?.clipped ?? false, measuring: false, setPinned, dismiss }),
    [layout?.clipped, setPinned, dismiss],
  );

  useEffect(() => {
    const node = pillRef.current;
    if (!node) return;
    const onWheel = (event: WheelEvent) => {
      event.preventDefault();
      onForwardWheel(event.deltaY, event.deltaX);
    };
    node.addEventListener("wheel", onWheel, { passive: false });
    return () => node.removeEventListener("wheel", onWheel);
  }, [onForwardWheel]);

  const currentWidth = expanded && layout ? layout.width : rect.width;

  return createPortal(
    <>
      {needsMeasure ? (
        <div
          aria-hidden
          inert
          ref={measureRef}
          style={{ height: rect.height }}
          className="pointer-events-none fixed top-[-9999px] left-[-9999px] inline-flex w-max items-center whitespace-nowrap opacity-0"
        >
          {children({ clipped: false, measuring: true, setPinned: noop, dismiss: noop })}
        </div>
      ) : null}
      <div
        ref={pillRef}
        data-sidebar-overflow-pill
        data-active={activeHighlight ? "true" : undefined}
        data-expanded={expanded ? "true" : undefined}
        style={{
          left: rect.left,
          top: rect.top,
          width: currentWidth,
          height: rect.height,
          opacity: layout ? 1 : 0,
        }}
        onPointerLeave={() => {
          if (!pinned) {
            const current = layoutRef.current;
            onDeactivate(rowKey, current?.width ?? rect.width, current?.clipped ?? false);
          }
        }}
        className={cn(
          "sidebar-overflow-pill fixed z-30 flex items-center overflow-hidden text-sidebar-foreground",
          radiusClass,
          !layout && "pointer-events-none",
        )}
      >
        {layout ? children(renderState) : null}
      </div>
    </>,
    document.body,
  );
}

function ExitingOverflowPill({
  rect,
  initialWidth,
  clipped,
  activeHighlight,
  radiusClass,
  children,
}: {
  rect: RowRect;
  initialWidth: number;
  clipped: boolean;
  activeHighlight: boolean;
  radiusClass: string;
  children: (state: SidebarOverflowRenderState) => ReactNode;
}) {
  const [fading, setFading] = useState(false);

  useEffect(() => {
    const frame = window.requestAnimationFrame(() => setFading(true));
    return () => window.cancelAnimationFrame(frame);
  }, []);

  const renderState = useMemo<SidebarOverflowRenderState>(
    () => ({ clipped, measuring: true, setPinned: noop, dismiss: noop }),
    [clipped],
  );

  return createPortal(
    <div
      aria-hidden
      inert
      data-sidebar-overflow-exiting
      data-active={activeHighlight ? "true" : undefined}
      data-expanded={!fading ? "true" : undefined}
      style={{
        left: rect.left,
        top: rect.top,
        width: fading ? Math.max(rect.width, initialWidth - 16) : initialWidth,
        height: rect.height,
        opacity: fading ? 0 : 1,
      }}
      className={cn(
        "sidebar-overflow-pill pointer-events-none fixed z-29 flex items-center overflow-hidden text-sidebar-foreground",
        radiusClass,
      )}
    >
      {children(renderState)}
    </div>,
    document.body,
  );
}

function noop() {}
