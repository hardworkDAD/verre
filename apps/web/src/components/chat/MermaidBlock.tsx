import { CodeIcon, WorkflowIcon } from "lucide-react";
import type { DiagramType } from "pele/lazy";
import { memo, useEffect, useMemo, useRef, useState } from "react";
import { useT } from "~/i18n";
import { actions } from "~/state/store";
import { Tip } from "../ui/overlay";
import { CopyCodeButton } from "./CopyCodeButton";
import { useHighlighter } from "./highlight";

type PeleModule = typeof import("pele/lazy");
type DomPurifyModule = typeof import("dompurify");

let corePromise: Promise<[PeleModule, DomPurifyModule["default"]]> | null = null;
const typeLoads = new Map<DiagramType, Promise<void>>();

function loadPele(): Promise<[PeleModule, DomPurifyModule["default"]]> {
  corePromise ??= Promise.all([import("pele/lazy"), import("dompurify").then((mod) => mod.default)]).catch((error) => {
    corePromise = null;
    throw error;
  });
  return corePromise;
}

function loadDiagramType(pele: PeleModule, type: DiagramType): Promise<void> {
  const existing = typeLoads.get(type);
  if (existing) return existing;
  const promise = pele
    .load(type)
    .then(() => undefined)
    .catch((error) => {
      typeLoads.delete(type);
      throw error;
    });
  typeLoads.set(type, promise);
  return promise;
}

function makeSanitizer(purify: DomPurifyModule["default"]) {
  return (svg: string): Node =>
    purify.sanitize(svg, {
      FORBID_ATTR: ["href", "xlink:href", "src", "srcset"],
      FORBID_TAGS: ["a", "image", "img", "foreignObject", "script", "style"],
      USE_PROFILES: { svg: true, svgFilters: true },
      RETURN_DOM_FRAGMENT: true,
    }) ?? document.createDocumentFragment();
}

const PELE_VARS = [
  "--pele-bg",
  "--pele-fg",
  "--pele-muted",
  "--pele-line",
  "--pele-surface",
  "--pele-surface-alt",
  "--pele-border",
  "--pele-accent",
  "--pele-critical",
  ...Array.from({ length: 8 }, (_, index) => `--pele-series-${index + 1}`),
];

function svgToBlobUrl(svg: SVGSVGElement): string {
  const clone = svg.cloneNode(true) as SVGSVGElement;
  const computed = getComputedStyle(svg);
  for (const name of PELE_VARS) {
    const value = computed.getPropertyValue(name).trim();
    if (value) clone.style.setProperty(name, value);
  }
  clone.style.maxWidth = "none";
  clone.style.backgroundColor = getComputedStyle(document.body).backgroundColor;
  const xml = new XMLSerializer().serializeToString(clone);
  return URL.createObjectURL(new Blob([xml], { type: "image/svg+xml" }));
}

export const MermaidBlock = memo(function MermaidBlock({ code, streaming }: { code: string; streaming?: boolean }) {
  const t = useT();
  const [showCode, setShowCode] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [ready, setReady] = useState(false);
  const containerRef = useRef<HTMLDivElement>(null);
  const highlight = useHighlighter();
  const trimmed = code.trim();
  const renderDiagram = !showCode && !streaming && trimmed.length > 0;
  const highlighted = useMemo(() => (renderDiagram ? null : (highlight?.(code, "mermaid") ?? null)), [renderDiagram, highlight, code]);

  useEffect(() => {
    if (!renderDiagram) {
      setError(null);
      setReady(false);
      return;
    }
    let cancelled = false;
    let mounted: { destroy: () => void } | null = null;
    setError(null);
    setReady(false);

    void (async () => {
      try {
        const [pele, purify] = await loadPele();
        if (cancelled) return;
        const type = pele.detectType(trimmed);
        if (type) await loadDiagramType(pele, type);
        if (cancelled || !containerRef.current) return;
        mounted = pele.mount(containerRef.current, trimmed, {
          links: false,
          images: false,
          zoom: false,
          autoDirection: false,
          sanitize: makeSanitizer(purify),
          onRender: () => {
            if (!cancelled) {
              setError(null);
              setReady(true);
            }
          },
          onError: (err) => {
            if (!cancelled) {
              setReady(false);
              setError(err instanceof Error ? err.message : t("mermaid.failed"));
            }
          },
        });
      } catch (err) {
        if (!cancelled) {
          setReady(false);
          setError(err instanceof Error ? err.message : t("mermaid.failed"));
        }
      }
    })();

    return () => {
      cancelled = true;
      mounted?.destroy();
    };
  }, [renderDiagram, trimmed, t]);

  const toggleLabel = showCode ? t("mermaid.showDiagram") : t("mermaid.showCode");

  return (
    <div className="chat-markdown-codeblock group/code relative">
      <div className="flex h-8 items-center justify-between border-b ps-3 pe-1 text-muted-foreground text-xs select-none">
        <span className="font-mono">mermaid</span>
        <div className="flex items-center gap-0.5">
          {!streaming ? (
            <Tip label={toggleLabel}>
              <button
                type="button"
                aria-label={toggleLabel}
                onClick={() => setShowCode((value) => !value)}
                className="inline-flex size-6 cursor-pointer items-center justify-center rounded-md opacity-70 hover:bg-accent hover:opacity-100"
              >
                {showCode ? <WorkflowIcon className="size-3.5" /> : <CodeIcon className="size-3.5" />}
              </button>
            </Tip>
          ) : null}
          <CopyCodeButton code={code} />
        </div>
      </div>
      {renderDiagram ? (
        <div className="chat-mermaid-body p-3">
          {error ? (
            <div>
              <p className="mb-2 text-xs text-destructive-foreground">{error}</p>
              <pre>
                <code>{code}</code>
              </pre>
            </div>
          ) : (
            <button
              type="button"
              aria-label={t("image.expand")}
              onClick={() => {
                const svg = containerRef.current?.querySelector("svg");
                if (!svg) return;
                actions.openLightbox({
                  src: svgToBlobUrl(svg),
                  alt: "Mermaid diagram",
                  filename: "diagram.svg",
                  revokeOnClose: true,
                });
              }}
              className="block w-full cursor-zoom-in overflow-x-auto rounded-md text-left outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              <div ref={containerRef} className="chat-mermaid-canvas flex w-full justify-center" />
              {!ready ? (
                <pre className="invisible h-0 overflow-hidden" aria-hidden>
                  {code}
                </pre>
              ) : null}
            </button>
          )}
        </div>
      ) : (
        <pre>{highlighted ? <code dangerouslySetInnerHTML={{ __html: highlighted }} /> : <code>{code}</code>}</pre>
      )}
    </div>
  );
});
