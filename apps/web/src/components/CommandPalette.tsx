import { Dialog as DialogPrimitive } from "@base-ui/react/dialog";
import {
  ArchiveIcon,
  ArchiveRestoreIcon,
  ArrowLeftIcon,
  ArrowRightIcon,
  CodeIcon,
  CopyIcon,
  CornerDownLeftIcon,
  DownloadIcon,
  FileDiffIcon,
  FolderOpenIcon,
  MoonIcon,
  PaletteIcon,
  PanelLeftIcon,
  PinIcon,
  PinOffIcon,
  ScrollTextIcon,
  SearchIcon,
  SettingsIcon,
  SquarePenIcon,
  SquareTerminalIcon,
  SunIcon,
  UnplugIcon,
} from "lucide-react";
import { type ReactNode, useEffect, useMemo, useRef, useState } from "react";
import { client } from "~/api/client";
import type { SearchHit, ThreadSummary } from "~/api/types";
import { ensureLocale, loadedTranslations, useT } from "~/i18n";
import { copyThreadAsMarkdown, exportThreadAsMarkdown } from "~/lib/exportThread";
import { relativeTime, samePath } from "~/lib/format";
import { binding, formatShortcut } from "~/lib/keyboard";
import { cn } from "~/lib/utils";
import { setTheme, setThemeId, usePrefs } from "~/state/prefs";
import { BUILT_IN_THEMES, type BuiltInTheme, type CustomTheme, resolveTheme } from "~/styles/themes";
import { actions, hiddenProjectKeys, isCatalogStub, isExcludedCodexThread, useHiddenFilter, useIsLocalDesktop, useStore } from "~/state/store";
import { errorMessage, toast } from "~/state/toast";
import { AgentIcon } from "./AgentIcon";
import { ThemeSwatchDot, themeDisplayName, usePreviewMode } from "./settings/ThemeStudio";
import { isQuickChatFolder } from "./sidebar/Sidebar";
import { Kbd, Spinner } from "./ui/primitives";

const THEME_WORDS = [
  "theme",
  "themes",
  "palette",
  "color",
  "colour",
  "appearance",
  "主题",
  "配色",
  "颜色",
  "外观",
  "皮肤",
  "主題",
  "顏色",
  "外觀",
  "テーマ",
  "外観",
  "테마",
  "외관",
  "tema",
  "apariencia",
  "thema",
  "design",
  "thème",
  "apparence",
];
const PAPER_WORDS = ["paper", "warm", "parchment", "sepia", "yellow", "纸", "暖", "黄", "护眼", "书", "紙", "和紙", "종이", "papel", "papier"];

/** What to find inside a thread opened from a search: a quoted phrase, else the longest word. */
function findTerm(query: string) {
  const phrase = /"([^"]+)"?/.exec(query)?.[1]?.trim();
  if (phrase) return phrase;
  return query.split(/\s+/).reduce((best, word) => (word.length > best.length ? word : best), "");
}

function normalizeQuery(text: string) {
  return text.trim().toLowerCase();
}

/** Themes whose name (in English or any loaded locale), id or category matches the query. */
function matchThemes(query: string, themes: (BuiltInTheme | CustomTheme)[]) {
  const words = normalizeQuery(query).split(/\s+/);
  const themePrefix = THEME_WORDS.includes(words[0] ?? "");
  const q = (themePrefix ? words.slice(1) : words).join(" ");
  if (themePrefix && !q) return themes;
  if (!q || (q.length < 2 && /^[\x20-\x7e]+$/.test(q))) return [];
  const paperQuery = PAPER_WORDS.some((word) => q.includes(word));
  return themes.filter((theme) => {
    const names = "nameKey" in theme ? loadedTranslations(theme.nameKey) : [theme.name];
    if (names.some((name) => name.toLowerCase().includes(q)) || theme.id.includes(q)) return true;
    return paperQuery && "category" in theme && theme.category === "paper";
  });
}

type Entry = { key: string; icon: ReactNode; title: ReactNode; detail?: ReactNode; context?: string; meta?: string; keywords?: string; run: () => void };

const ENTITIES: Record<string, string> = { "&amp;": "&", "&lt;": "<", "&gt;": ">", "&quot;": '"', "&#39;": "'", "&#x27;": "'" };
const decode = (text: string) => text.replace(/&(?:amp|lt|gt|quot|#39|#x27);/g, (entity) => ENTITIES[entity] ?? entity);

/** The core escapes snippet text and wraps matches in <mark>; nothing else is markup. */
function Snippet({ html }: { html: string }) {
  const parts = html.split(/(<mark>[\s\S]*?<\/mark>)/g);
  return (
    <span className="search-snippet">
      {parts.map((part, index) =>
        part.startsWith("<mark>") ? <mark key={index}>{decode(part.slice(6, -7))}</mark> : <span key={index}>{decode(part)}</span>,
      )}
    </span>
  );
}

export function CommandPalette() {
  const t = useT();
  const open = useStore((s) => s.paletteOpen);
  const threads = useStore((s) => s.threads);
  const openThreads = useStore((s) => s.open);
  const route = useStore((s) => s.route);
  const local = useIsLocalDesktop();
  const agents = useStore((s) => s.agents);
  const projects = useStore((s) => s.projects);
  const app = useStore((s) => s.app);
  const visible = useHiddenFilter();
  const showHidden = useStore((s) => s.filters.showHidden);
  const showInternal = useStore((s) => s.filters.showInternal);
  /** Another device can hide or show a project while the palette is open; the results follow. */
  const hiddenKey = useMemo(() => [...hiddenProjectKeys(projects)].sort().join("\n"), [projects]);
  const themeId = usePrefs((s) => s.themeId);
  const customThemes = usePrefs((s) => s.customThemes);
  const previewMode = usePreviewMode();
  const [query, setQuery] = useState("");
  const commandsOnly = /^[>＞]/.test(query.trimStart());
  const search = open && !commandsOnly ? query.trim() : "";
  const searchKey = search && JSON.stringify([search, showHidden, showInternal, hiddenKey]);
  const [results, setResults] = useState<{ key: string; hits: SearchHit[]; error?: string } | null>(null);
  const currentResults = results?.key === searchKey ? results : null;
  const hits = currentResults?.hits;
  const searching = !!search && !currentResults;
  const [active, setActive] = useState(0);
  const listRef = useRef<HTMLDivElement>(null);

  const close = () => useStore.setState({ paletteOpen: false });

  useEffect(() => {
    if (!open) {
      setQuery("");
      setResults(null);
      setActive(0);
    }
  }, [open]);

  useEffect(() => {
    if (commandsOnly && /[\u4e00-\u9fff]/.test(query)) {
      void ensureLocale("zh");
      void ensureLocale("zh-Hant");
    }
  }, [commandsOnly, query]);

  useEffect(() => {
    if (!search) return;
    let cancelled = false;
    const handle = setTimeout(() => {
      client()
        .request("search.threads", { query: search, limit: 30, includeHidden: showHidden, includeInternal: showInternal })
        .then((result) => {
          if (!cancelled) setResults({ key: searchKey, hits: result.hits.filter((hit) => !isExcludedCodexThread(hit.thread)) });
        })
        .catch((error) => {
          if (!cancelled) setResults({ key: searchKey, hits: [], error: errorMessage(error) });
        });
    }, 120);
    return () => {
      cancelled = true;
      clearTimeout(handle);
    };
  }, [search, searchKey, showHidden, showInternal]);

  const openThread = (thread: ThreadSummary, itemId?: string) => {
    close();
    actions.navigate({ view: "thread", threadId: thread.id });
    const term = itemId ? findTerm(search) : "";
    if (itemId && term) actions.openFind(thread.id, term, itemId);
  };

  const sections = useMemo(() => {
    const where = (thread: ThreadSummary) => {
      const agent = agents.find((a) => a.id === thread.agentId)?.name ?? thread.agentId;
      const matched = thread.cwd ? projects.find((p) => samePath(p.path, thread.cwd)) : undefined;
      const place =
        isQuickChatFolder(thread.cwd, projects, app)
          ? t("sidebar.quickChats")
          : (matched?.name ?? thread.cwd?.split(/[\\/]/).filter(Boolean).at(-1));
      return [agent, place, thread.archived ? t("sidebar.archived") : null].filter(Boolean).join(" · ");
    };
    const threadEntry = (thread: ThreadSummary, detail?: ReactNode, itemId?: string): Entry => ({
      key: thread.id,
      icon: <AgentIcon agentId={thread.agentId} />,
      title: thread.title,
      detail,
      context: where(thread),
      meta: relativeTime(thread.updatedAt, t),
      run: () => openThread(thread, itemId),
    });
    if (search) {
      return [
        {
          label: t("palette.results"),
          entries: (hits ?? []).flatMap((hit) => {
            const thread = threads[hit.thread.id] ?? hit.thread;
            return visible(thread) ? [threadEntry(thread, <Snippet html={hit.snippet} />, hit.itemId)] : [];
          }),
        },
      ];
    }
    const activeTheme = resolveTheme(themeId, customThemes).theme.id;
    const themeEntry = (theme: BuiltInTheme | CustomTheme): Entry => ({
      key: `theme:${theme.id}`,
      icon: <ThemeSwatchDot theme={theme} mode={previewMode} />,
      title: themeDisplayName(theme, t),
      meta: theme.id === activeTheme ? t("palette.current") : undefined,
      run: () => {
        setThemeId(theme.id);
        close();
      },
    });
    const dark = document.documentElement.classList.contains("dark");
    const activeThreadId = route.view === "thread" ? route.threadId : null;
    const activeOpen = activeThreadId ? openThreads[activeThreadId] : undefined;
    const activeSummary = activeThreadId ? (threads[activeThreadId] ?? activeOpen?.summary) : undefined;
    const activeAgent = activeSummary ? agents.find((a) => a.id === activeSummary.agentId) : undefined;
    const activeCwd = activeSummary?.cwd?.trim() ? activeSummary.cwd : null;

    const commands: Entry[] = [
      {
        key: "new",
        icon: <SquarePenIcon className="size-4 text-muted-foreground" />,
        title: t("sidebar.newThread"),
        keywords: "new chat thread start 新建 对话",
        meta: formatShortcut(binding("newThread")) || undefined,
        run: () => {
          close();
          actions.navigate({ view: "new", projectPath: null, agentId: null });
        },
      },
      {
        key: "sidebar",
        icon: <PanelLeftIcon className="size-4 text-muted-foreground" />,
        title: t("sidebar.toggle"),
        keywords: "sidebar toggle 侧栏 侧边栏",
        meta: formatShortcut(binding("sidebar")) || undefined,
        run: () => {
          actions.toggleSidebar();
          close();
        },
      },
      ...(actions.canGoBack()
        ? [
            {
              key: "navBack",
              icon: <ArrowLeftIcon className="size-4 text-muted-foreground" />,
              title: t("keys.navBack"),
              keywords: "back previous history 后退 返回 上一个",
              meta: formatShortcut(binding("navBack")) || undefined,
              run: () => {
                close();
                actions.goBack();
              },
            },
          ]
        : []),
      ...(actions.canGoForward()
        ? [
            {
              key: "navForward",
              icon: <ArrowRightIcon className="size-4 text-muted-foreground" />,
              title: t("keys.navForward"),
              keywords: "forward next history 前进 下一个",
              meta: formatShortcut(binding("navForward")) || undefined,
              run: () => {
                close();
                actions.goForward();
              },
            },
          ]
        : []),
      ...(activeThreadId && activeSummary
        ? [
            {
              key: "changes",
              icon: <FileDiffIcon className="size-4 text-muted-foreground" />,
              title: t("changes.title"),
              keywords: "changes diff git 变更 改动 差异",
              meta: formatShortcut(binding("changes")) || undefined,
              run: () => {
                close();
                actions.toggleChangesDrawer();
              },
            },
            {
              key: "rawLog",
              icon: <ScrollTextIcon className="size-4 text-muted-foreground" />,
              title: t("thread.rawLog"),
              keywords: "raw wire log protocol 原始 日志 报文",
              meta: formatShortcut(binding("rawLog")) || undefined,
              run: () => {
                close();
                actions.toggleRawDrawer();
              },
            },
            {
              key: "pin",
              icon: activeSummary.pinned ? <PinOffIcon className="size-4 text-muted-foreground" /> : <PinIcon className="size-4 text-muted-foreground" />,
              title: activeSummary.pinned ? t("thread.unpin") : t("thread.pin"),
              keywords: "pin unpin 置顶 取消置顶",
              run: () => {
                close();
                void actions.updateThread(activeThreadId, { pinned: !activeSummary.pinned });
              },
            },
            {
              key: "archive",
              icon: activeSummary.archived ? <ArchiveRestoreIcon className="size-4 text-muted-foreground" /> : <ArchiveIcon className="size-4 text-muted-foreground" />,
              title: activeSummary.archived ? t("thread.unarchive") : t("thread.archive"),
              keywords: "archive unarchive 归档 取消归档",
              run: () => {
                close();
                const next = !activeSummary.archived;
                void actions.updateThread(activeThreadId, { archived: next }).then((ok) => {
                  if (ok && next) {
                    toast.info(t("thread.archivedToast"), {
                      label: t("common.undo"),
                      onClick: () => void actions.updateThread(activeThreadId, { archived: false }),
                    });
                  }
                });
              },
            },
            ...(activeOpen && activeOpen.items.length > 0
              ? [
                  {
                    key: "copyMd",
                    icon: <CopyIcon className="size-4 text-muted-foreground" />,
                    title: t("thread.copyMarkdown"),
                    keywords: "copy markdown transcript conversation 复制 对话 导出",
                    run: () => {
                      close();
                      void copyThreadAsMarkdown(activeSummary, activeAgent?.name ?? activeSummary.agentId)
                        .then((ok) => ok && toast.success(t("common.copied")))
                        .catch((error) => toast.error(errorMessage(error)));
                    },
                  },
                  {
                    key: "exportMd",
                    icon: <DownloadIcon className="size-4 text-muted-foreground" />,
                    title: t("thread.exportMarkdown"),
                    keywords: "export save download markdown conversation 导出 保存 对话",
                    run: () => {
                      close();
                      void exportThreadAsMarkdown(activeSummary, activeAgent?.name ?? activeSummary.agentId).catch((error) =>
                        toast.error(errorMessage(error)),
                      );
                    },
                  },
                ]
              : []),
            ...(local && activeCwd
              ? [
                  {
                    key: "openEditor",
                    icon: <CodeIcon className="size-4 text-muted-foreground" />,
                    title: t("open.editor"),
                    keywords: "open editor vscode ide 编辑器 打开",
                    run: () => {
                      close();
                      void actions.openExternal(activeCwd, "editor");
                    },
                  },
                  {
                    key: "openTerminal",
                    icon: <SquareTerminalIcon className="size-4 text-muted-foreground" />,
                    title: t("open.terminal"),
                    keywords: "open terminal shell 终端 打开",
                    run: () => {
                      close();
                      void actions.openExternal(activeCwd, "terminal");
                    },
                  },
                  {
                    key: "openFolder",
                    icon: <FolderOpenIcon className="size-4 text-muted-foreground" />,
                    title: t("open.folder"),
                    keywords: "open folder finder explorer 文件夹 目录 打开",
                    run: () => {
                      close();
                      void actions.openExternal(activeCwd, "folder");
                    },
                  },
                ]
              : []),
            ...(activeSummary.live
              ? [
                  {
                    key: "detach",
                    icon: <UnplugIcon className="size-4 text-muted-foreground" />,
                    title: t("thread.detach"),
                    keywords: "detach release process 释放 进程",
                    run: () => {
                      close();
                      void actions.detach(activeThreadId).then((done) => done && toast.info(t("thread.detached")));
                    },
                  },
                ]
              : []),
          ]
        : []),
      {
        key: "settings",
        icon: <SettingsIcon className="size-4 text-muted-foreground" />,
        title: t("sidebar.settings"),
        keywords: "settings preferences 设置 偏好",
        run: () => {
          close();
          actions.navigate({ view: "settings", section: "general" });
        },
      },
      {
        key: "theme",
        icon: dark ? <SunIcon className="size-4 text-muted-foreground" /> : <MoonIcon className="size-4 text-muted-foreground" />,
        title: `${t("settings.theme")}: ${dark ? t("settings.themeLight") : t("settings.themeDark")}`,
        keywords: "theme dark light mode 主题 深色 浅色 暗黑",
        run: () => {
          setTheme(dark ? "light" : "dark");
          close();
        },
      },
      {
        key: "themes",
        icon: <PaletteIcon className="size-4 text-muted-foreground" />,
        title: t("palette.browseThemes"),
        keywords: "themes appearance palette 主题 外观 配色",
        run: () => {
          close();
          actions.navigate({ view: "settings", section: "appearance" });
        },
      },
    ];

    if (commandsOnly) {
      const q = normalizeQuery(query.trimStart().slice(1));
      const themeMatches = matchThemes(q, [...BUILT_IN_THEMES, ...customThemes]).map(themeEntry);
      const actionMatches = commands.filter((entry) => {
        const hay = `${typeof entry.title === "string" ? entry.title : ""} ${entry.keywords ?? ""}`.toLowerCase();
        return q.split(/\s+/).every((part) => hay.includes(part));
      });
      return [
        { label: t("palette.actions"), entries: actionMatches },
        { label: t("palette.themes"), entries: themeMatches },
      ];
    }
    const recent = Object.values(threads)
      .filter((thread) => !thread.parent && !thread.archived && !isCatalogStub(thread) && (showInternal || !thread.internal) && visible(thread))
      .sort((a, b) => b.updatedAt - a.updatedAt)
      .slice(0, 8)
      .map((thread) => threadEntry(thread));
    return [
      { label: t("palette.recent"), entries: recent },
      { label: t("palette.actions"), entries: commands },
    ];
  }, [search, commandsOnly, hits, threads, openThreads, route, local, t, visible, showInternal, agents, projects, app, query, themeId, customThemes, previewMode]);

  const flat = sections.flatMap((section) => section.entries);
  const selectedIndex = flat.length === 0 ? 0 : Math.min(active, flat.length - 1);
  useEffect(() => {
    listRef.current?.querySelector(`[data-index="${selectedIndex}"]`)?.scrollIntoView({ block: "nearest" });
  }, [selectedIndex, query, hits]);

  let index = -1;
  return (
    <DialogPrimitive.Root open={open} onOpenChange={(next) => useStore.setState({ paletteOpen: next })}>
      <DialogPrimitive.Portal>
        <DialogPrimitive.Backdrop className="dialog-backdrop fixed inset-0 z-50 transition-opacity duration-180 ease-out data-ending-style:opacity-0 data-starting-style:opacity-0" />
        <div className="pointer-events-none fixed inset-0 z-50 flex items-start justify-center px-3 pt-[max(1rem,12vh)]">
          <DialogPrimitive.Popup className="dialog-glass pointer-events-auto flex max-h-[min(34rem,76vh)] w-full max-w-xl flex-col overflow-hidden rounded-2xl border outline-none transition-[scale,translate,opacity] duration-180 ease-(--ease-out-expo) data-ending-style:scale-[0.98] data-ending-style:opacity-0 data-starting-style:translate-y-1.5 data-starting-style:scale-[0.97] data-starting-style:opacity-0">
            <DialogPrimitive.Title className="sr-only">{t("sidebar.search")}</DialogPrimitive.Title>
            <div className="flex items-center gap-2.5 border-b px-4">
              {searching ? <Spinner className="size-4 text-muted-foreground" /> : <SearchIcon className="size-4 text-muted-foreground" />}
              <input
                autoFocus
                value={query}
                onChange={(event) => {
                  setQuery(event.target.value);
                  setActive(0);
                }}
                placeholder={t("palette.placeholder")}
                onKeyDown={(event) => {
                  if (event.nativeEvent.isComposing || event.keyCode === 229) return;
                  if (event.key === "ArrowDown" || event.key === "ArrowUp") {
                    event.preventDefault();
                    const delta = event.key === "ArrowDown" ? 1 : -1;
                    setActive((selectedIndex + delta + flat.length) % Math.max(1, flat.length));
                  } else if (event.key === "Enter") {
                    event.preventDefault();
                    if (!event.repeat) flat[selectedIndex]?.run();
                  }
                }}
                className="h-12 min-w-0 flex-1 bg-transparent text-base outline-none placeholder:text-placeholder sm:text-sm"
              />
              <Kbd className="max-sm:hidden">Esc</Kbd>
            </div>
            <div ref={listRef} className="min-h-0 overflow-y-auto p-2">
              {flat.length === 0 ? (
                <div role="status" className="px-3 py-8 text-center text-sm wrap-anywhere text-muted-foreground">
                  {currentResults?.error ?? t(searching ? "common.loading" : commandsOnly ? "palette.noActions" : "palette.empty")}
                </div>
              ) : (
                sections.map((section) =>
                  section.entries.length === 0 ? null : (
                    <div key={section.label} className="mb-1">
                      <div className="px-2 pt-1.5 pb-1 text-xs font-medium text-muted-foreground">{section.label}</div>
                      {section.entries.map((entry) => {
                        index += 1;
                        const current = index;
                        return (
                          <button
                            key={entry.key}
                            type="button"
                            data-index={current}
                            onMouseMove={() => setActive(current)}
                            onClick={entry.run}
                            className={cn("flex w-full min-w-0 items-center gap-3 rounded-lg px-2 py-2 text-left", selectedIndex === current && "bg-accent")}
                          >
                            <span className="flex size-5 shrink-0 items-center justify-center">{entry.icon}</span>
                            <span className="flex min-w-0 flex-1 flex-col">
                              <span className="flex min-w-0 items-baseline gap-2">
                                <span className="truncate text-sm text-foreground">{entry.title}</span>
                                {entry.context ? <span title={entry.context} className="max-w-1/2 shrink-0 truncate text-xs text-muted-foreground">{entry.context}</span> : null}
                              </span>
                              {entry.detail ? <span className="line-clamp-2 text-xs text-muted-foreground">{entry.detail}</span> : null}
                            </span>
                            {entry.meta ? <span className="shrink-0 text-xs tabular-nums text-muted-foreground">{entry.meta}</span> : null}
                            {selectedIndex === current ? <CornerDownLeftIcon className="size-3.5 shrink-0 text-muted-foreground" /> : null}
                          </button>
                        );
                      })}
                    </div>
                  ),
                )
              )}
            </div>
          </DialogPrimitive.Popup>
        </div>
      </DialogPrimitive.Portal>
    </DialogPrimitive.Root>
  );
}
