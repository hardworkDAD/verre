import { Component, type ErrorInfo, type ReactNode } from "react";

export const LAST_ERROR_STORAGE_KEY = "verre:last-error";
const MAX_STORED_ERROR_CHARS = 8_000;

export interface StoredAppError {
  source: string;
  message: string;
  stack?: string;
  componentStack?: string;
  route: string;
  at: string;
}

export function recordAppError(source: string, error: unknown, componentStack?: string): StoredAppError {
  const err = error instanceof Error ? error : new Error(typeof error === "string" ? error : String(error));
  const payload: StoredAppError = {
    source,
    message: err.message || err.name || "Unexpected UI error",
    stack: err.stack?.slice(0, 4_000),
    componentStack: componentStack?.slice(0, 2_500),
    route: typeof location !== "undefined" ? `${location.pathname}${location.search}` : "",
    at: new Date().toISOString(),
  };
  try {
    const serialized = JSON.stringify(payload);
    localStorage.setItem(LAST_ERROR_STORAGE_KEY, serialized.slice(0, MAX_STORED_ERROR_CHARS));
  } catch {
    // Storage may be unavailable or full; never throw from the error recorder.
  }
  return payload;
}

function isZhUi(): boolean {
  if (typeof document !== "undefined") {
    const lang = document.documentElement.lang.toLowerCase();
    if (lang.startsWith("zh")) return true;
  }
  if (typeof navigator !== "undefined") {
    return navigator.language.toLowerCase().startsWith("zh");
  }
  return false;
}

interface State {
  crash: StoredAppError | null;
  copied: boolean;
}

/** Root React error boundary so an uncaught render or effect error never leaves a blank screen. */
export class AppErrorBoundary extends Component<{ children: ReactNode }, State> {
  state: State = { crash: null, copied: false };

  static getDerivedStateFromError(error: Error): Partial<State> {
    return {
      crash: {
        source: "react",
        message: error.message || error.name || "Unexpected UI error",
        stack: error.stack,
        route: typeof location !== "undefined" ? `${location.pathname}${location.search}` : "",
        at: new Date().toISOString(),
      },
      copied: false,
    };
  }

  componentDidCatch(error: Error, info: ErrorInfo) {
    const recorded = recordAppError("react", error, info.componentStack ?? undefined);
    console.error("[Verre UI Crash]", error, info.componentStack);
    this.setState({ crash: recorded });
  }

  private copyDetails = () => {
    const { crash } = this.state;
    if (!crash) return;
    const text = [
      `Verre UI Error (${crash.at})`,
      `Route: ${crash.route}`,
      `Message: ${crash.message}`,
      crash.stack ? `\nStack:\n${crash.stack}` : "",
      crash.componentStack ? `\nComponent Stack:${crash.componentStack}` : "",
    ]
      .filter(Boolean)
      .join("\n");
    void navigator.clipboard?.writeText(text).then(
      () => this.setState({ copied: true }),
      () => undefined,
    );
  };

  render() {
    const { crash, copied } = this.state;
    if (!crash) return this.props.children;
    const zh = isZhUi();
    const details = [crash.stack, crash.componentStack].filter(Boolean).join("\n\n");
    return (
      <div className="flex h-dvh w-full items-center justify-center bg-background p-6 text-foreground select-text">
        <div className="flex w-full max-w-xl flex-col gap-4 rounded-xl border border-border bg-card p-6 shadow-sm">
          <div className="flex flex-col gap-1.5">
            <h1 className="text-base font-semibold text-foreground">
              {zh ? "界面渲染遇到异常" : "The interface hit an unexpected error"}
            </h1>
            <p className="text-sm text-muted-foreground">
              {zh
                ? "你的后台会话与数据未受影响。可点击重新加载恢复界面，或复制下方错误详情用于排查。"
                : "Your running sessions and data are unaffected. Reload to recover, or copy the error details below."}
            </p>
          </div>
          <div className="rounded-lg border border-border bg-muted/60 px-3 py-2 font-mono text-xs break-words text-error-foreground">
            {crash.message}
          </div>
          {details ? (
            <details className="rounded-lg border border-border bg-muted/40 p-2.5 text-xs text-muted-foreground">
              <summary className="cursor-pointer font-medium text-foreground/80 select-none">
                {zh ? "查看错误堆栈" : "Error stack"}
              </summary>
              <pre className="mt-2 max-h-56 overflow-auto whitespace-pre-wrap break-words font-mono text-[11px] leading-relaxed">
                {details}
              </pre>
            </details>
          ) : null}
          <div className="flex flex-wrap items-center justify-end gap-2">
            <button
              type="button"
              onClick={this.copyDetails}
              className="rounded-md border border-border bg-background px-3 py-1.5 text-xs font-medium text-foreground transition-colors hover:bg-accent"
            >
              {copied ? (zh ? "已复制" : "Copied") : zh ? "复制错误详情" : "Copy details"}
            </button>
            <button
              type="button"
              onClick={() => location.reload()}
              className="rounded-md bg-primary px-3.5 py-1.5 text-xs font-medium text-primary-foreground transition-opacity hover:opacity-90"
            >
              {zh ? "重新加载" : "Reload"}
            </button>
          </div>
        </div>
      </div>
    );
  }
}
