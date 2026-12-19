import { ArrowDownIcon, LayersIcon } from "lucide-react";
import { Fragment, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { ThreadTurn } from "~/api/bindings/ThreadTurn";
import type { ContentBlock, Item, ItemOf, RewindFilesResult } from "~/api/types";
import { type MessageKey, type Translate, useT } from "~/i18n";
import { formatDuration } from "~/lib/format";
import { cn } from "~/lib/utils";
import { actions, isCatalogStub, timelineThread, useStore } from "~/state/store";
import { errorMessage, toast } from "~/state/toast";
import { useNow } from "../hooks";
import { Button } from "../ui/button";
import { Dialog, DialogDescription, DialogPopup, DialogTitle } from "../ui/overlay";
import { Spinner } from "../ui/primitives";
import { ThreadCwdContext, UnobservedCallsContext } from "./threadContext";
import { AnswerFooter, AgentMessage, NoticeRow, PlanCard, Reasoning, RequestItem, ToolCallRow, TurnEnd, UserMessage, toolTitle } from "./Items";
import { SelectionActions } from "./SelectionActions";
import { answerMarkdown } from "./math";
import {
  type FollowMode,
  type VisibleAnchor,
  captureVisibleAnchor,
  clearInteractedScroller,
  findRowByItemId,
  hasScrollableHistory,
  isScrollbarHit,
  isTimelineScrollTarget,
  markInteractedScroller,
  timelineScrollKeyDirection,
  visibleRowRange,
} from "./timelineScroll";
import { type FindOccurrence, FindRevealContext, ThreadFindBar, collectFindRanges, useFindHighlights, useFindReveal } from "./threadFind";
import {
  TURN_RAIL_GUTTER,
  TURN_TARGET_OFFSET,
  TurnRail,
  type TurnView,
  stepTarget,
  turnView,
  useThreadTurns,
  useTurnStepper,
} from "./TurnRail";
import { WorkLogRow } from "./WorkLog";

/** The window counts rendered rows, not items: a long run of tool calls folds into one row. */
const INITIAL_ROWS = 60;
const PAGE_ROWS = 40;
const WINDOW_ROWS = INITIAL_ROWS + PAGE_ROWS;
/** Older history starts loading this far (or one screen, if taller) before the reader reaches it. */
const AUTO_LOAD_PX = 600;
const BOTTOM_SLACK = 48;
const USER_INTENT_MS = 320;
const TOUCH_DRAG_PX = 10;
const MAX_ANCHOR_BACKFILL_PAGES = 3;
/** Maximum folded-only pages `loadNewerHistory` walks through in one forward step. */
const MAX_NEWER_FOLDED_PAGES = 50;

interface ScrollMemory {
  following: boolean;
  top: number;
  anchorItemId: string | null;
  anchorOffset: number;
  start: number | null;
}

/** Where the reader left each thread, so coming back restores their reading position or stays pinned to the bottom. */
const scrollMemory = new Map<string, ScrollMemory>();
/** Preserves active-turn elapsed clock across WorkingRow hide/show within the same turn. */
const activeRunStarts = new Map<string, { turnKey: string; startedAt: number }>();

function resolveWorkingStart(threadId: string, turnKey: string, seedTs: number | null, remote: boolean) {
  const existing = activeRunStarts.get(threadId);
  if (existing && existing.turnKey === turnKey) return existing.startedAt;
  const now = Date.now();
  const startedAt = !remote && seedTs !== null && Math.abs(now - seedTs) < 3_600_000 ? Math.min(now, seedTs) : now;
  activeRunStarts.set(threadId, { turnKey, startedAt });
  return startedAt;
}

export function isPendingRequest(item: Item): item is ItemOf<"request"> {
  return item.type === "request" && item.resolution === null;
}

function isLogRow(item: Item) {
  return (
    item.type === "reasoning" ||
    item.type === "tool_call" ||
    item.type === "notice" ||
    (item.type === "request" && item.resolution !== null)
  );
}

function isStartupConfigNotice(text: string) {
  return (
    text.includes("unrecognized configuration setting") ||
    text.includes("Under-development features enabled:") ||
    text.includes("suppress_unstable_features_warning")
  );
}

/**
 * Intermediate agent narration superseded by later work in the same turn. While a turn runs its
 * narration stays on the timeline as progress; it folds once the turn has ended.
 */
export function foldedPreambleIds(items: Item[], running: boolean): Set<string> {
  const folded = new Set<string>();
  const spans: Item[][] = [];
  const seenTurnIds = new Set<string>();
  let current: Item[] = [];
  for (const item of items) {
    if (item.type === "user_message") {
      const opensTurn = !item.turnId || !seenTurnIds.has(item.turnId);
      if (item.turnId) seenTurnIds.add(item.turnId);
      if (opensTurn && current.length > 0) {
        spans.push(current);
        current = [item];
      } else {
        current.push(item);
      }
    } else {
      current.push(item);
      if (item.type === "turn_end") {
        spans.push(current);
        current = [];
      }
    }
  }
  if (current.length > 0) spans.push(current);

  for (let s = 0; s < spans.length; s += 1) {
    const span = spans[s]!;
    if (running && s === spans.length - 1 && !span.some((it) => it.type === "turn_end")) continue;
    let lastMsgIdx = -1;
    let lastWorkIdx = -1;
    for (let i = 0; i < span.length; i += 1) {
      const it = span[i]!;
      if (it.type === "agent_message" && (it.streaming || it.text.trim() !== "")) lastMsgIdx = i;
      else if (it.type === "reasoning" || it.type === "tool_call") lastWorkIdx = i;
    }
    for (let i = 0; i < span.length; i += 1) {
      const it = span[i]!;
      if (it.type === "agent_message" && !it.streaming && i < lastWorkIdx && i < lastMsgIdx) {
        folded.add(it.id);
      }
    }
  }
  return folded;
}

/** Intermediate work that folds into a group; everything else stays on the timeline. */
function isFoldable(item: Item, preambles: Set<string>) {
  switch (item.type) {
    case "agent_message":
      return preambles.has(item.id);
    case "reasoning":
      return true;
    case "tool_call":
      return item.childThreadIds.length === 0;
    case "notice":
      return item.level === "info" || (item.level === "warning" && isStartupConfigNotice(item.text));
    case "request":
      return item.resolution !== null;
    default:
      return false;
  }
}

type Segment = { kind: "item"; item: Item } | { kind: "group"; id: string; items: Item[]; live: boolean };

function segment(items: Item[], running: boolean, preambles: Set<string>): Segment[] {
  const segments: Segment[] = [];
  for (const item of items) {
    const last = segments.at(-1);
    if (!isFoldable(item, preambles)) segments.push({ kind: "item", item });
    else if (last?.kind === "group") last.items.push(item);
    else segments.push({ kind: "group", id: item.id, items: [item], live: false });
  }
  if (!running) return segments;
  // The group holding the latest step keeps one shape between steps, so that step stays in view
  // until the next one replaces it. Only a steer in the same turn may follow a live group.
  for (let index = segments.length - 1; index >= 0; index -= 1) {
    const current = segments[index]!;
    if (current.kind === "group") {
      const turnId = current.items.at(-1)!.turnId;
      current.live = segments
        .slice(index + 1)
        .every((entry) => entry.kind === "item" && entry.item.type === "user_message" && !!turnId && entry.item.turnId === turnId);
      break;
    }
    if (current.item.type !== "user_message") break;
  }
  return segments;
}

function isUnsettled(item: Item) {
  return (
    ((item.type === "agent_message" || item.type === "reasoning") && item.streaming) ||
    (item.type === "tool_call" && (item.status === "in_progress" || item.status === "pending")) ||
    isPendingRequest(item)
  );
}

/**
 * Answer text per turn. A real `turn_end` owns its answer; a turn that the native history
 * closed without one gets a copy-only footer on its last settled answer.
 */
function answersByTurn(items: Item[], running: boolean, preambles: Set<string>) {
  const ends = new Map<string, string>();
  const fallbacks = new Map<string, string>();
  const seenTurnIds = new Set<string>();
  let texts: string[] = [];
  let lastAnswer: string | null = null;
  let unsettled = false;
  const close = (final: boolean) => {
    if (lastAnswer && texts.length && !unsettled && !(final && running)) fallbacks.set(lastAnswer, texts.join("\n\n"));
    texts = [];
    lastAnswer = null;
    unsettled = false;
  };
  for (const item of items) {
    if (item.type === "user_message") {
      const opensTurn = !item.turnId || !seenTurnIds.has(item.turnId);
      if (item.turnId) seenTurnIds.add(item.turnId);
      if (opensTurn) close(false);
    } else if (item.type === "turn_end") {
      ends.set(item.id, texts.join("\n\n"));
      texts = [];
      lastAnswer = null;
      unsettled = false;
    } else {
      if (isUnsettled(item)) unsettled = true;
      if (item.type === "agent_message" && !item.streaming && !preambles.has(item.id) && item.text.trim()) {
        texts.push(answerMarkdown(item.text));
        lastAnswer = item.id;
      }
    }
  }
  close(true);
  return { ends, fallbacks };
}

function first(segment: Segment) {
  return segment.kind === "item" ? segment.item : segment.items[0]!;
}

function last(segment: Segment) {
  return segment.kind === "item" ? segment.item : segment.items.at(-1)!;
}

function spacing(previous: Segment | undefined, current: Segment) {
  if (!previous) return "";
  const before = last(previous);
  const item = first(current);
  if (item.type === "turn_end") return "mt-1.5";
  if (before.type === "turn_end") return "mt-6";
  if (item.type === "user_message") return "mt-6";
  const prevLog = previous.kind === "group" || isLogRow(before);
  const currLog = current.kind === "group" || isLogRow(item);
  if (prevLog && currLog) return "";
  if (currLog || prevLog) return "mt-2";
  return "mt-4";
}

interface RowModel {
  segments: Segment[];
  answers: ReturnType<typeof answersByTurn>;
  lastTurnEndId: string | null;
}

/** Folds every loaded item into rows once, so a row never depends on where the window starts. */
function buildRows(items: Item[], running: boolean, dockRequests: boolean): RowModel {
  const visibleItems = items.filter(
    (item) =>
      (item.type !== "agent_message" || item.streaming || item.text.trim() !== "") &&
      (item.type !== "reasoning" || item.streaming || item.text.trim() !== "") &&
      !(dockRequests && isPendingRequest(item)),
  );
  const preambles = foldedPreambleIds(visibleItems, running);
  const segments = segment(visibleItems, running, preambles);
  let lastTurnEndId: string | null = null;
  for (let index = segments.length - 1; index >= 0; index -= 1) {
    const entry = segments[index]!;
    if (entry.kind === "item" && entry.item.type === "turn_end") {
      lastTurnEndId = entry.item.id;
      break;
    }
  }
  return { segments, answers: answersByTurn(items, running, preambles), lastTurnEndId };
}

function rowContaining(segments: Segment[], itemId: string) {
  return segments.findIndex((entry) =>
    entry.kind === "item" ? entry.item.id === itemId : entry.items.some((item) => item.id === itemId),
  );
}

function isRunningStatus(status: string | undefined) {
  return status === "running" || status === "awaiting_input";
}

function ItemView({
  item,
  threadId,
  answerText,
  isLastTurn,
  onFork,
  forkLabel,
  onEdit,
  onRewindFiles,
}: {
  item: Item;
  threadId: string;
  answerText?: string;
  isLastTurn?: boolean;
  onFork?: () => void;
  forkLabel?: string;
  onEdit?: () => void;
  onRewindFiles?: () => void;
}) {
  switch (item.type) {
    case "user_message":
      return <UserMessage item={item} onEdit={onEdit} onRewindFiles={onRewindFiles} />;
    case "agent_message":
      return <AgentMessage item={item} />;
    case "reasoning":
      return <Reasoning item={item} />;
    case "tool_call":
      return <ToolCallRow item={item} />;
    case "plan":
      return <PlanCard item={item} />;
    case "request":
      return <RequestItem item={item} threadId={threadId} />;
    case "notice":
      return <NoticeRow item={item} />;
    case "turn_end":
      return <TurnEnd item={item} answerText={answerText} isLast={isLastTurn} onFork={onFork} forkLabel={forkLabel} />;
  }
}

function plural(t: Translate, n: number, one: MessageKey, many: MessageKey) {
  return n === 1 ? t(one) : t(many, { n });
}

function isCommand(item: Item): item is ItemOf<"tool_call"> {
  return item.type === "tool_call" && item.kind === "execute";
}

function GroupItems({ items, threadId }: { items: Item[]; threadId: string }) {
  return (
    <div className="ms-3 mt-0.5 mb-1 border-l border-border/70 ps-2">
      {items.map((item) => (
        <div
          key={item.id}
          data-item-id={item.id}
          className={item.type === "agent_message" ? "py-1 [&_.chat-markdown]:text-xs [&_.chat-markdown]:text-muted-foreground" : undefined}
        >
          <ItemView item={item} threadId={threadId} />
        </div>
      ))}
    </div>
  );
}

function WorkGroup({
  items,
  live,
  working,
  threadId,
}: {
  items: Item[];
  live: boolean;
  working: boolean;
  threadId: string;
}) {
  const t = useT();
  const [open, setOpen] = useState(false);
  const [showOther, setShowOther] = useState(false);
  const latest = items.at(-1)!;
  const inline = isCommand(latest) && (live || items.length === 1) ? latest : null;
  const history = inline ? items.slice(0, -1) : items;
  const commands = history.filter(isCommand);
  const mixed = commands.length > 0 && commands.length < history.length;

  useFindReveal(
    (itemId) => history.some((item) => item.id === itemId),
    () => setOpen(true),
  );
  useFindReveal(
    (itemId) => mixed && history.some((item) => item.id === itemId && !isCommand(item)),
    () => setShowOther(true),
  );

  const failed = history.filter((item) => item.type === "tool_call" && item.status === "failed").length;
  const lastCommand = commands.at(-1);
  const label = lastCommand ? t("group.commands") : t("group.details");
  return (
    <div data-work-group={live ? "live" : "done"}>
      {history.length > 0 ? (
        <WorkLogRow
          icon={
            live && working && !inline && failed === 0
              ? <Spinner className="size-3.5" />
              : <LayersIcon className={cn("size-4", failed > 0 && "text-error")} />
          }
          expanded={open}
          onToggle={() => {
            if (open) setShowOther(false);
            setOpen(!open);
          }}
          label={
            <span className="text-secondary-label">
              {label}
              {lastCommand && !open ? (
                <>
                  <span className="text-muted-foreground/60"> · </span>
                  <span title={lastCommand.title}>{toolTitle(lastCommand)}</span>
                </>
              ) : null}
              {failed > 0 ? (
                <>
                  <span className="text-muted-foreground/60"> · </span>
                  <span className="text-destructive-foreground">{plural(t, failed, "group.failedOne", "group.failed")}</span>
                </>
              ) : null}
            </span>
          }
        >
          {open ? (
            <>
              {mixed ? (
                <Button
                  size="xs"
                  variant="ghost-muted"
                  aria-pressed={showOther}
                  className="ms-6"
                  onClick={() => setShowOther(!showOther)}
                >
                  {t("group.details")}
                </Button>
              ) : null}
              <GroupItems items={!mixed || showOther ? history : commands} threadId={threadId} />
            </>
          ) : null}
        </WorkLogRow>
      ) : null}
      {inline ? (
        <div data-item-id={inline.id}>
          <ItemView item={inline} threadId={threadId} />
        </div>
      ) : null}
    </div>
  );
}

function WorkingRow({ threadId, turnKey, seedTs }: { threadId: string; turnKey: string; seedTs: number | null }) {
  const t = useT();
  const remote = useStore((s) => !!s.app?.remoteClient);
  const now = useNow(1000);
  const [startedAt] = useState(() => resolveWorkingStart(threadId, turnKey, seedTs, remote));
  const elapsed = formatDuration(Math.max(0, now - startedAt));
  return (
    <div className="mt-2">
      <WorkLogRow
        icon={<Spinner className="size-3.5" />}
        label={<span className="live-tool-shine">{t("item.working", { duration: elapsed })}</span>}
      />
    </div>
  );
}

function TimelineRows({ rows, model, items, threadId }: { rows: Segment[]; model: RowModel; items: Item[]; threadId: string }) {
  const t = useT();
  const cwd = useStore((s) => s.open[threadId]?.summary.cwd ?? null);
  const threadStatus = useStore((s) => s.open[threadId]?.summary.status);
  const running = threadStatus === "running" || threadStatus === "awaiting_input";
  const working = threadStatus === "running";
  const forkCaps = useStore((s) => {
    const summary = s.threads[threadId] ?? s.open[threadId]?.summary;
    if (!summary?.resumable || summary.status === "running" || summary.status === "awaiting_input") return 0;
    const fork = s.agents.find((agent) => agent.id === summary.agentId)?.capabilities.fork;
    return (fork?.atTurn ? 1 : 0) | (fork?.whole ? 2 : 0);
  });
  const canForkAtTurn = (forkCaps & 1) !== 0;
  const canForkWhole = (forkCaps & 2) !== 0;
  const historyCaps = useStore((s) => {
    const summary = s.threads[threadId] ?? s.open[threadId]?.summary;
    if (!summary?.resumable || summary.status === "running" || summary.status === "awaiting_input") return 0;
    const edit = s.agents.find((agent) => agent.id === summary.agentId)?.capabilities.historyEdit;
    return (edit?.rollbackConversation ? 1 : 0) | (edit?.rewindFiles ? 2 : 0) | (edit?.previewRewindFiles ? 4 : 0);
  });
  const canEdit = (historyCaps & 1) !== 0;
  const canRewind = (historyCaps & 2) !== 0;
  const canPreviewRewind = (historyCaps & 4) !== 0;
  const [historyEdit, setHistoryEdit] = useState<HistoryEditTarget | null>(null);
  const loaded = useStore((s) => s.open[threadId]?.items) ?? items;
  const hasMore = useStore((s) => !!s.open[threadId]?.hasMore);
  const editable = useMemo(() => (canEdit ? turnOpeners(loaded, hasMore) : new Set<string>()), [canEdit, loaded, hasMore]);
  const lastUserMessageId = loaded.findLast((item) => item.type === "user_message")?.id;
  const observed = useStore((s) => !!(s.threads[threadId] ?? s.open[threadId]?.summary)?.live) || running;
  const { answers, lastTurnEndId } = model;
  const segments = rows;

  const forkFor = (item: Item, isLastTurn: boolean): { onFork?: () => void; forkLabel?: string } => {
    if (item.type !== "turn_end") return {};
    const turnId = item.turnId;
    if (canForkAtTurn && turnId) return { onFork: () => void actions.forkThread(threadId, turnId), forkLabel: t("item.forkFromHere") };
    if (canForkWhole && isLastTurn) return { onFork: () => void actions.forkThread(threadId), forkLabel: t("thread.fork") };
    return {};
  };

  const unobservedBefore = useMemo(
    () => (observed ? -1 : (items.findLast((item) => item.type === "turn_end")?.ordinal ?? -1)),
    [observed, items],
  );

  const { turnKey, seedTs, hasVisibleLive } = useMemo(() => {
    let lastEndIdx = -1;
    for (let index = items.length - 1; index >= 0; index -= 1) {
      if (items[index]!.type === "turn_end") {
        lastEndIdx = index;
        break;
      }
    }
    const tail = items.slice(lastEndIdx + 1);
    const firstUser = tail.find((entry) => entry.type === "user_message");
    return {
      turnKey: lastEndIdx >= 0 ? items[lastEndIdx]!.id : "init",
      seedTs: firstUser?.ts ?? null,
      hasVisibleLive: tail.some(isUnsettled),
    };
  }, [items]);

  const showWorkingRow = working && !hasVisibleLive && rows.at(-1) === model.segments.at(-1) &&
    !rows.some((row) => row.kind === "group" && row.live && !isCommand(row.items.at(-1)!));

  return (
    <ThreadCwdContext value={cwd}>
      <UnobservedCallsContext value={unobservedBefore}>
        {segments.map((current, index) => {
          if (current.kind !== "item") {
            return (
              <div
                key={`group:${current.id}`}
                data-row-id={`group:${current.id}`}
                data-group-items={current.items.map((entry) => entry.id).join("\n")}
                className={spacing(segments[index - 1], current)}
              >
                <WorkGroup items={current.items} live={current.live} working={working} threadId={threadId} />
              </div>
            );
          }
          const isLastTurn = current.item.type === "turn_end" && current.item.id === lastTurnEndId;
          const fork = forkFor(current.item, isLastTurn);
          const item = current.item;
          const { turnId } = item;
          const isUser = item.type === "user_message";
          return (
            <div key={item.id} data-item-id={item.id} data-row-id={item.id} className={spacing(segments[index - 1], current)}>
              <ItemView
                item={item}
                threadId={threadId}
                answerText={item.type === "turn_end" ? answers.ends.get(item.id) : undefined}
                isLastTurn={isLastTurn}
                onFork={fork.onFork}
                forkLabel={fork.forkLabel}
                onEdit={isUser && turnId && lastUserMessageId && editable.has(item.id)
                  ? () => setHistoryEdit({ kind: "edit", turnId, lastUserMessageId, content: item.content })
                  : undefined}
                onRewindFiles={isUser && canRewind ? () => setHistoryEdit({ kind: "rewind", userMessageId: item.id }) : undefined}
              />
              {item.type === "agent_message" && answers.fallbacks.has(item.id) ? (
                <div className="mt-1.5">
                  <AnswerFooter answerText={answers.fallbacks.get(item.id)!} />
                </div>
              ) : null}
            </div>
          );
        })}
      </UnobservedCallsContext>
      {showWorkingRow ? <WorkingRow key={`${threadId}:${turnKey}`} threadId={threadId} turnKey={turnKey} seedTs={seedTs} /> : null}
      {historyEdit?.kind === "edit" ? (
        <EditDialog threadId={threadId} edit={historyEdit} onClose={() => setHistoryEdit(null)} />
      ) : historyEdit?.kind === "rewind" ? (
        <RewindFilesDialog
          threadId={threadId}
          userMessageId={historyEdit.userMessageId}
          canPreview={canPreviewRewind}
          onClose={() => setHistoryEdit(null)}
        />
      ) : null}
    </ThreadCwdContext>
  );
}

type EditTarget = { kind: "edit"; turnId: string; lastUserMessageId: string; content: ContentBlock[] };
type HistoryEditTarget = EditTarget | { kind: "rewind"; userMessageId: string };

/** A message that joined a running turn cannot be taken back alone, so only the one that opened the
 * turn can be edited. The oldest loaded turn may open on a page that is not loaded yet. */
function turnOpeners(items: Item[], hasMore: boolean) {
  const opened = new Set<string>();
  if (hasMore && items[0]?.turnId) opened.add(items[0].turnId);
  const openers = new Set<string>();
  for (const item of items) {
    if (item.type !== "user_message" || !item.turnId || opened.has(item.turnId)) continue;
    opened.add(item.turnId);
    openers.add(item.id);
  }
  return openers;
}

function EditDialog({ threadId, edit, onClose }: { threadId: string; edit: EditTarget; onClose: () => void }) {
  const t = useT();
  const [busy, setBusy] = useState(false);
  const [background, setBackground] = useState(false);
  const confirm = () => {
    setBusy(true);
    void actions.rollbackThread(threadId, edit.turnId, edit.lastUserMessageId, edit.content, background).then((result) => {
      setBusy(false);
      setBackground(!!result.background);
      if (!result.keepDraft) return;
      if (!result.restoredImages) toast.info(t("history.imagesNotRestored"));
      onClose();
      requestAnimationFrame(() => document.querySelector<HTMLTextAreaElement>(`textarea[data-composer="${CSS.escape(threadId)}"]`)?.focus());
    });
  };
  return (
    <Dialog open onOpenChange={(open) => !open && !busy && onClose()}>
      <DialogPopup className="max-w-md" showClose={!busy}>
        <div className="flex flex-col gap-4 p-5">
          <div className="flex flex-col gap-1.5 pe-8">
            <DialogTitle>{t(background ? "thread.detachBackgroundTitle" : "history.rollbackTitle")}</DialogTitle>
            {background ? <p role="alert" className="text-sm text-warning-foreground">{t("thread.detachBackgroundBody")}</p> : null}
            <DialogDescription>{t("history.rollbackBody")}</DialogDescription>
          </div>
          <div className="flex justify-end gap-2">
            <Button variant="ghost" disabled={busy} onClick={onClose}>
              {t("common.cancel")}
            </Button>
            <Button key={background ? "release" : "edit"} variant={background ? "destructive" : "default"} disabled={busy} onClick={confirm}>
              {busy ? <Spinner className="size-3.5" /> : null}
              {t(background ? "history.releaseAndEdit" : "history.rollbackConfirm")}
            </Button>
          </div>
        </div>
      </DialogPopup>
    </Dialog>
  );
}

type RewindState =
  | { phase: "loading" }
  | { phase: "ready"; result: RewindFilesResult | null }
  | { phase: "error"; message: string }
  | { phase: "skipped"; count: number };

function RewindFilesDialog({
  threadId,
  userMessageId,
  canPreview,
  onClose,
}: {
  threadId: string;
  userMessageId: string;
  canPreview: boolean;
  onClose: () => void;
}) {
  const t = useT();
  const [state, setState] = useState<RewindState>(canPreview ? { phase: "loading" } : { phase: "ready", result: null });
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    if (!canPreview) return;
    let cancelled = false;
    actions
      .rewindFiles(threadId, userMessageId, true)
      .then((result) => !cancelled && setState({ phase: "ready", result }))
      .catch((error: unknown) => !cancelled && setState({ phase: "error", message: errorMessage(error) }));
    return () => {
      cancelled = true;
    };
  }, [threadId, userMessageId, canPreview]);

  const confirm = () => {
    setBusy(true);
    actions
      .rewindFiles(threadId, userMessageId, false)
      .then((result) => {
        if (!result.canRewind) setState({ phase: "ready", result });
        else if (result.skippedLinks > 0) setState({ phase: "skipped", count: result.skippedLinks });
        else {
          toast.success(t("history.rewound"));
          onClose();
        }
      })
      .catch((error: unknown) => setState({ phase: "error", message: errorMessage(error) }))
      .finally(() => setBusy(false));
  };

  const preview = state.phase === "ready" ? state.result : null;
  const failure =
    state.phase === "error" ? state.message : preview && !preview.canRewind ? (preview.error ?? t("history.rewindUnavailable")) : null;
  const ready = state.phase === "ready" && !failure;

  return (
    <Dialog open onOpenChange={(open) => !open && !busy && onClose()}>
      <DialogPopup className="max-w-md" showClose={!busy}>
        <div className="flex min-h-0 flex-col gap-4 p-5">
          <div className="flex flex-col gap-1.5 pe-8">
            <DialogTitle>{t(state.phase === "skipped" ? "history.rewound" : "history.rewindTitle")}</DialogTitle>
            {ready ? <DialogDescription>{t("history.rewindBody")}</DialogDescription> : null}
          </div>
          {state.phase === "skipped" ? (
            <p className="rounded-lg border border-warning/32 bg-warning-surface px-3 py-2 text-sm text-warning-foreground">
              {t("history.rewoundSkipped", { n: state.count })}
            </p>
          ) : state.phase === "loading" ? (
            <div className="flex items-center gap-2 text-sm text-muted-foreground">
              <Spinner className="size-3.5" />
              {t("history.checking")}
            </div>
          ) : failure ? (
            <p className="rounded-lg border border-destructive/24 bg-destructive/4 px-3 py-2 text-sm text-destructive-foreground">{failure}</p>
          ) : preview ? (
            <RewindPreview result={preview} />
          ) : null}
          <div className="flex justify-end gap-2">
            {ready ? (
              <>
                <Button variant="ghost" disabled={busy} onClick={onClose}>
                  {t("common.cancel")}
                </Button>
                <Button disabled={busy} onClick={confirm}>
                  {busy ? <Spinner className="size-3.5" /> : null}
                  {t("history.rewindConfirm")}
                </Button>
              </>
            ) : (
              <Button variant="ghost" onClick={onClose}>
                {t("common.close")}
              </Button>
            )}
          </div>
        </div>
      </DialogPopup>
    </Dialog>
  );
}

function RewindPreview({ result }: { result: RewindFilesResult }) {
  const t = useT();
  const files = result.filesChanged;
  return (
    <div className="flex min-h-0 flex-col gap-2">
      {files.length === 0 ? (
        <p className="text-sm text-muted-foreground">{t("history.rewindNoFiles")}</p>
      ) : (
        <>
          <div className="flex items-baseline justify-between gap-2 text-xs text-muted-foreground">
            <span>{t("history.rewindFileList", { n: files.length })}</span>
            {result.insertions || result.deletions ? (
              <span className="font-mono tabular-nums">
                <span className="text-diff-addition-foreground">+{result.insertions ?? 0}</span>{" "}
                <span className="text-diff-deletion-foreground">−{result.deletions ?? 0}</span>
              </span>
            ) : null}
          </div>
          <ul className="max-h-48 overflow-y-auto rounded-lg border bg-muted/40 px-3 py-2 font-mono text-xs">
            {files.map((file) => (
              <li key={file} className="truncate py-0.5" title={file}>
                {file}
              </li>
            ))}
          </ul>
        </>
      )}
    </div>
  );
}

/** A thread's items. The timeline owns the scroller: it windows long threads, loads older
 * pages on demand and stays pinned to the bottom while streaming unless the user scrolled up. */
export function Timeline({
  threadId,
  footer,
  dockRequests = false,
  isPrimary = false,
}: {
  threadId: string;
  footer?: React.ReactNode;
  dockRequests?: boolean;
  isPrimary?: boolean;
}) {
  return <ScrollingTimeline key={threadId} threadId={threadId} footer={footer} dockRequests={dockRequests} isPrimary={isPrimary} />;
}

function ScrollingTimeline({
  threadId,
  footer,
  dockRequests,
  isPrimary,
}: {
  threadId: string;
  footer?: React.ReactNode;
  dockRequests: boolean;
  isPrimary: boolean;
}) {
  const t = useT();
  const live = useStore((s) => s.open[threadId]);
  const thread = useMemo(() => timelineThread(live), [live]);
  const items = useMemo(() => thread?.items ?? [], [thread?.items]);
  const scrollerRef = useRef<HTMLDivElement>(null);
  const contentRef = useRef<HTMLDivElement>(null);
  const [memory] = useState(() => scrollMemory.get(threadId));
  const initialFollowing = memory ? memory.following : true;
  const followRef = useRef<FollowMode>(initialFollowing ? "following" : "released");
  const atBottomRef = useRef(initialFollowing);
  const restoredRef = useRef(false);
  const windowAnchorRef = useRef<VisibleAnchor | null>(null);
  const loadingOlderRef = useRef(false);
  const loadingNewerRef = useRef(false);
  const newerSeqRef = useRef(0);
  /** Automatic upward preloading stays active until the reader navigates downward; scrolling up re-enables it. */
  const upwardAutoRef = useRef(true);
  const [stalled, setStalled] = useState(false);
  const stalledRef = useRef(stalled);
  stalledRef.current = stalled;
  const backfillPagesRef = useRef(0);
  const backfillingRef = useRef(false);
  const mountedRef = useRef(true);
  const pointerScrollRef = useRef(false);
  const draggedDownRef = useRef(false);
  const draggingInsideRef = useRef(false);
  const middleAutoscrollRef = useRef(false);
  const userUpUntilRef = useRef(0);
  const userDownUntilRef = useRef(0);
  const upwardAccumRef = useRef(0);
  const downwardAccumRef = useRef(0);
  const lastScrollRef = useRef({ top: 0, height: 0, maxTop: 0 });
  const lastAnchorRef = useRef<VisibleAnchor | null>(
    memory?.anchorItemId ? { itemId: memory.anchorItemId, offset: memory.anchorOffset } : null,
  );
  const [atBottom, setAtBottom] = useState(initialFollowing);
  const [startOrdinal, setStartOrdinal] = useState<number | null>(initialFollowing ? null : (memory?.start ?? null));
  const [restoreTick, setRestoreTick] = useState(0);
  const startOrdinalRef = useRef(startOrdinal);
  startOrdinalRef.current = startOrdinal;

  const running = !thread?.history && isRunningStatus(thread?.summary.status);
  const model = useMemo(() => buildRows(items, running, dockRequests), [items, running, dockRequests]);
  const segments = model.segments;
  const segmentsRef = useRef(segments);
  segmentsRef.current = segments;
  const anchoredRow = startOrdinal === null ? -1 : segments.findIndex((entry) => last(entry).ordinal >= startOrdinal);
  const tailStart = Math.max(0, segments.length - INITIAL_ROWS);
  const firstRow =
    anchoredRow < 0
      ? tailStart
      : followRef.current === "following" && anchoredRow + WINDOW_ROWS < segments.length
        ? Math.max(0, segments.length - WINDOW_ROWS)
        : anchoredRow;
  const firstRowRef = useRef(firstRow);
  firstRowRef.current = firstRow;
  const effectiveStart = segments[firstRow] ? first(segments[firstRow]).ordinal : (items[0]?.ordinal ?? 0);
  const effectiveStartRef = useRef(effectiveStart);
  effectiveStartRef.current = effectiveStart;
  const rows = useMemo(() => segments.slice(firstRow, firstRow + WINDOW_ROWS), [segments, firstRow]);
  const pageEnd = firstRow + rows.length >= segments.length;
  const hasNewer = !pageEnd || !!thread?.history;
  const hasNewerRef = useRef(hasNewer);
  hasNewerRef.current = hasNewer;
  const canLoadMore = firstRow > 0 || !!thread?.hasMore;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const syncAtBottom = useCallback((next: boolean) => {
    if (atBottomRef.current === next) return;
    atBottomRef.current = next;
    setAtBottom(next);
  }, []);

  const persistMemory = useCallback(
    (scroller: HTMLDivElement | null, following: boolean) => {
      if (!restoredRef.current) return;
      const top = scroller ? scroller.scrollTop : lastScrollRef.current.top;
      const anchor = following ? null : (scroller ? captureVisibleAnchor(scroller) : lastAnchorRef.current);
      if (anchor) lastAnchorRef.current = anchor;
      else if (following) lastAnchorRef.current = null;
      scrollMemory.set(threadId, {
        following,
        top,
        anchorItemId: anchor?.itemId ?? null,
        anchorOffset: anchor?.offset ?? 0,
        start: following ? null : startOrdinalRef.current,
      });
    },
    [threadId],
  );

  const writeScrollTop = useCallback((scroller: HTMLDivElement, target: number) => {
    const maxTop = Math.max(0, scroller.scrollHeight - scroller.clientHeight);
    const clamped = Math.max(0, Math.min(target, maxTop));
    if (Math.abs(scroller.scrollTop - clamped) > 0.5) {
      scroller.scrollTop = clamped;
    }
    upwardAccumRef.current = 0;
    downwardAccumRef.current = 0;
    lastScrollRef.current = { top: scroller.scrollTop, height: scroller.scrollHeight, maxTop };
  }, []);

  const commitRelease = useCallback(
    (scroller: HTMLDivElement) => {
      const wasFollowing = followRef.current === "following";
      followRef.current = "released";
      if (wasFollowing && startOrdinalRef.current === null) {
        setStartOrdinal(effectiveStartRef.current);
      }
      const maxTop = Math.max(0, scroller.scrollHeight - scroller.clientHeight);
      syncAtBottom(maxTop - scroller.scrollTop < BOTTOM_SLACK);
      persistMemory(scroller, false);
    },
    [persistMemory, syncAtBottom],
  );

  const pinToBottom = useCallback(() => {
    const scroller = scrollerRef.current;
    if (!scroller) return;
    const maxTop = Math.max(0, scroller.scrollHeight - scroller.clientHeight);
    const prev = lastScrollRef.current;
    const userUp =
      performance.now() <= userUpUntilRef.current ||
      pointerScrollRef.current ||
      middleAutoscrollRef.current ||
      draggingInsideRef.current;
    if (restoredRef.current && userUp && maxTop >= prev.maxTop && scroller.scrollTop < prev.top - 1) {
      commitRelease(scroller);
      return;
    }
    writeScrollTop(scroller, scroller.scrollHeight);
    if (startOrdinalRef.current !== null) setStartOrdinal(null);
    persistMemory(scroller, true);
  }, [commitRelease, persistMemory, writeScrollTop]);

  const shiftNewer = useCallback((scroller: HTMLDivElement | null, list: Segment[], curFirst: number) => {
    if (!scroller || curFirst + WINDOW_ROWS >= list.length) return false;
    const target = Math.min(curFirst + PAGE_ROWS, list.length - WINDOW_ROWS);
    const anchor = windowAnchorRef.current ?? captureVisibleAnchor(scroller);
    const anchorRow = anchor ? rowContaining(list, anchor.itemId) : -1;
    let nextFirst = target;
    let chosenAnchor = anchor;
    if (anchorRow >= 0 && anchorRow < nextFirst) {
      if (anchorRow > curFirst) {
        nextFirst = anchorRow;
      } else {
        const maxTop = Math.max(0, scroller.scrollHeight - scroller.clientHeight);
        if (maxTop - scroller.scrollTop > BOTTOM_SLACK) return false;
        const fallback = captureVisibleAnchor(scroller, (itemId) => rowContaining(list, itemId) > curFirst);
        const fallbackRow = fallback ? rowContaining(list, fallback.itemId) : -1;
        if (fallbackRow <= curFirst) return false;
        nextFirst = Math.min(target, fallbackRow);
        chosenAnchor = fallback;
      }
    }
    const next = list[nextFirst];
    if (!next || nextFirst <= curFirst) return false;
    windowAnchorRef.current = chosenAnchor;
    setStartOrdinal(first(next).ordinal);
    return true;
  }, []);

  const loadNewerHistory = useCallback(async (manual = false) => {
    const scroller = scrollerRef.current;
    if (!scroller || loadingNewerRef.current) return;
    upwardAutoRef.current = false;
    loadingNewerRef.current = true;
    const seq = ++newerSeqRef.current;
    try {
      const initial = timelineThread(useStore.getState().open[threadId]);
      if (!initial?.history) return;
      const initialLastOrdinal = initial.items.at(-1)?.ordinal ?? -1;
      const firstVisibleRow = segmentsRef.current[firstRowRef.current];
      const keepStartOrdinal = firstVisibleRow ? first(firstVisibleRow).ordinal : undefined;
      for (let step = 0; step < MAX_NEWER_FOLDED_PAGES; step += 1) {
        const stateBefore = timelineThread(useStore.getState().open[threadId]);
        if (!mountedRef.current || seq !== newerSeqRef.current || !stateBefore?.history) break;
        const prevLastOrdinal = stateBefore.items.at(-1)?.ordinal;
        const fetched = await actions.loadNewer(
          threadId,
          () => {
            const target = scrollerRef.current;
            if (target && !windowAnchorRef.current) {
              windowAnchorRef.current = captureVisibleAnchor(target);
            }
          },
          { keepStartOrdinal, allowEvictAnchor: manual && step === 0 },
        );
        if (fetched !== "loaded" || !mountedRef.current || seq !== newerSeqRef.current) break;
        const after = timelineThread(useStore.getState().open[threadId]);
        if (!after) break;
        const afterLastOrdinal = after.items.at(-1)?.ordinal;
        const current = buildRows(after.items, !after.history && isRunningStatus(after.summary.status), dockRequests).segments;
        const curFirst = startOrdinalRef.current === null
          ? Math.max(0, current.length - INITIAL_ROWS)
          : Math.max(0, current.findIndex((entry) => last(entry).ordinal >= startOrdinalRef.current!));
        if (curFirst + WINDOW_ROWS < current.length) {
          shiftNewer(scrollerRef.current, current, curFirst);
          break;
        }
        const revealedConversationRow = current.some(
          (entry) => entry.kind === "item" && entry.item.ordinal > initialLastOrdinal,
        );
        if (!after.history || afterLastOrdinal === prevLastOrdinal || revealedConversationRow) {
          break;
        }
      }
    } finally {
      if (seq === newerSeqRef.current) loadingNewerRef.current = false;
    }
  }, [threadId, dockRequests, shiftNewer]);

  const revealNewer = useCallback(() => {
    const scroller = scrollerRef.current;
    if (!scroller || !hasNewerRef.current || windowAnchorRef.current) return;
    upwardAutoRef.current = false;
    const current = segmentsRef.current;
    const curFirst = firstRowRef.current;
    if (curFirst + WINDOW_ROWS >= current.length) {
      void loadNewerHistory(false);
      return;
    }
    shiftNewer(scroller, current, curFirst);
  }, [loadNewerHistory, shiftNewer]);

  const enterFollow = useCallback(
    (scrollNow: boolean) => {
      if (!scrollNow && hasNewerRef.current) {
        revealNewer();
        return;
      }
      newerSeqRef.current += 1;
      upwardAutoRef.current = true;
      setStalled(false);
      windowAnchorRef.current = null;
      actions.followLatest(threadId);
      followRef.current = "following";
      middleAutoscrollRef.current = false;
      syncAtBottom(true);
      const scroller = scrollerRef.current;
      const atExactBottom = !scroller || scroller.scrollHeight - scroller.clientHeight - scroller.scrollTop <= 2;
      if ((scrollNow || atExactBottom) && startOrdinalRef.current !== null) setStartOrdinal(null);
      if (scrollNow) {
        if (scroller) writeScrollTop(scroller, scroller.scrollHeight);
        persistMemory(scroller, true);
      } else {
        persistMemory(scroller, true);
      }
    },
    [threadId, persistMemory, revealNewer, syncAtBottom, writeScrollTop],
  );

  const revealOlder = useCallback(async (manual = false) => {
    const current = timelineThread(useStore.getState().open[threadId]);
    const scroller = scrollerRef.current;
    if (!current || !scroller || loadingOlderRef.current || loadingNewerRef.current) return;
    const shiftOlder = (targetScroller: HTMLDivElement, list: Segment[], prevFirst: number) => {
      const target = Math.max(0, prevFirst - PAGE_ROWS);
      const anchor = captureVisibleAnchor(targetScroller);
      const anchorRow = anchor ? rowContaining(list, anchor.itemId) : -1;
      let nextFirst = target;
      let chosenAnchor = anchor;
      if (anchorRow >= nextFirst + WINDOW_ROWS) {
        const minKeep = anchorRow - WINDOW_ROWS + 1;
        if (minKeep < prevFirst) {
          nextFirst = minKeep;
        } else {
          if (targetScroller.scrollTop > BOTTOM_SLACK) return;
          const fallback = captureVisibleAnchor(targetScroller, (itemId) => {
            const idx = rowContaining(list, itemId);
            return idx >= 0 && idx < prevFirst + WINDOW_ROWS - 1;
          });
          const fallbackRow = fallback ? rowContaining(list, fallback.itemId) : -1;
          if (fallbackRow < 0) return;
          nextFirst = Math.max(target, fallbackRow - WINDOW_ROWS + 1);
          chosenAnchor = fallback;
        }
      }
      const next = list[nextFirst];
      if (!next || nextFirst >= prevFirst) return;
      windowAnchorRef.current = chosenAnchor;
      setStartOrdinal(first(next).ordinal);
    };
    const row = firstRowRef.current;
    if (row > 0) {
      shiftOlder(scroller, segmentsRef.current, row);
      return;
    }
    if (!current.hasMore || current.loadingOlder || current.loadingNewer) return;
    const start = effectiveStartRef.current;
    const startOrd = startOrdinalRef.current;
    const before = current.items[0]?.ordinal;
    const endRow = segmentsRef.current[Math.min(segmentsRef.current.length, firstRowRef.current + WINDOW_ROWS) - 1];
    const keepEndOrdinal = endRow ? last(endRow).ordinal : undefined;
    loadingOlderRef.current = true;
    const fetched = await actions.loadOlder(threadId, { keepEndOrdinal, allowEvictAnchor: manual });
    loadingOlderRef.current = false;
    const currentScroller = scrollerRef.current;
    const after = timelineThread(useStore.getState().open[threadId]);
    if (!mountedRef.current || !currentScroller || !after || fetched === "skipped" || startOrdinalRef.current !== startOrd) return;
    if (fetched === "failed" || fetched === "capped" || after.items[0]?.ordinal === before) {
      setStalled(true);
      return;
    }
    const rows = buildRows(after.items, !after.history && isRunningStatus(after.summary.status), dockRequests).segments;
    const index = rows.findIndex((entry) => last(entry).ordinal >= start);
    if (index <= 0) return;
    shiftOlder(currentScroller, rows, index);
  }, [threadId, dockRequests]);

  /** Loads older history before the reader reaches the top, and again after each page while the
   * top is still within reach: a page of folded tool calls can be only a few pixels tall. Stops
   * after a failed, empty, or capped page, leaving the button to retry. */
  const continueUpward = useCallback(() => {
    const scroller = scrollerRef.current;
    if (
      !scroller ||
      !restoredRef.current ||
      !upwardAutoRef.current ||
      windowAnchorRef.current ||
      loadingOlderRef.current ||
      loadingNewerRef.current ||
      stalledRef.current
    ) {
      return;
    }
    if (followRef.current === "following" && scroller.scrollHeight > scroller.clientHeight + 1) return;
    if (scroller.scrollTop > Math.max(AUTO_LOAD_PX, scroller.clientHeight)) return;
    void revealOlder(false);
  }, [revealOlder]);
  const continueUpwardRef = useRef(continueUpward);
  continueUpwardRef.current = continueUpward;

  const loaded = !!thread;

  const findOpen = useStore((s) => isPrimary && s.find?.threadId === threadId);
  const findQuery = useStore((s) => (isPrimary && s.find?.threadId === threadId ? s.find.query : ""));
  const findQueryRef = useRef(findQuery);
  findQueryRef.current = findQuery;
  const [findTarget, setFindTarget] = useState<(FindOccurrence & { nonce: number }) | null>(null);
  const findActive = findOpen ? findTarget : null;
  const revealSeqRef = useRef(0);
  const [content, setContent] = useState<HTMLDivElement | null>(null);
  const attachContent = useCallback((element: HTMLDivElement | null) => {
    contentRef.current = element;
    setContent(element);
  }, []);
  useFindHighlights(findOpen ? content : null, findQuery, findActive);
  const revealContext = useMemo(() => (findActive ? { itemId: findActive.itemId, nonce: findActive.nonce } : null), [findActive]);

  useEffect(() => {
    if (findOpen) return;
    revealSeqRef.current += 1;
    setFindTarget(null);
  }, [findOpen]);

  const readingOrdinal = useCallback(() => {
    const scroller = scrollerRef.current;
    const anchor = scroller ? captureVisibleAnchor(scroller) : null;
    const current = timelineThread(useStore.getState().open[threadId])?.items ?? [];
    return (anchor && current.find((item) => item.id === anchor.itemId)?.ordinal) ?? Number.MAX_SAFE_INTEGER;
  }, [threadId]);

  const revealItem = useCallback(
    async (target: { itemId: string; ordinal: number } | null, onReady: (nonce: number) => void) => {
      const seq = ++revealSeqRef.current;
      newerSeqRef.current += 1;
      upwardAutoRef.current = true;
      setStalled(false);
      if (!target) return onReady(seq);
      try {
        await actions.loadThrough(threadId, target.ordinal, () => mountedRef.current && seq === revealSeqRef.current);
      } catch (error) {
        toast.error(errorMessage(error));
        return;
      }
      const scroller = scrollerRef.current;
      const current = timelineThread(useStore.getState().open[threadId]);
      if (seq !== revealSeqRef.current || !mountedRef.current || !scroller || !current) return;
      const all = buildRows(current.items, !current.history && isRunningStatus(current.summary.status), dockRequests).segments;
      const row = rowContaining(all, target.itemId);
      if (row < 0) return;
      if (followRef.current === "following") commitRelease(scroller);
      windowAnchorRef.current = null;
      const currentFirst = all.findIndex((entry) => last(entry).ordinal >= effectiveStartRef.current);
      if (currentFirst < 0 || row < currentFirst || row >= currentFirst + WINDOW_ROWS) {
        setStartOrdinal(first(all[Math.max(0, row - PAGE_ROWS)]!).ordinal);
      }
      onReady(seq);
    },
    [threadId, dockRequests, commitRelease],
  );

  const revealFind = useCallback(
    (occurrence: FindOccurrence | null) => {
      void revealItem(occurrence, (nonce) => setFindTarget(occurrence ? { ...occurrence, nonce } : null));
    },
    [revealItem],
  );

  useLayoutEffect(() => {
    if (!findActive) return;
    const frame = requestAnimationFrame(() => {
      const scroller = scrollerRef.current;
      const element = contentRef.current?.querySelector<HTMLElement>(`[data-item-id="${CSS.escape(findActive.itemId)}"]`);
      if (!scroller || !element) return;
      const ranges = collectFindRanges(element, findQueryRef.current).filter((entry) => entry.itemId === findActive.itemId);
      const match = ranges[Math.min(findActive.occurrence, ranges.length - 1)];
      const rect = (match?.range ?? element).getBoundingClientRect();
      const box = scroller.getBoundingClientRect();
      const offset = rect.top - box.top - (scroller.clientHeight - Math.min(rect.height, scroller.clientHeight)) / 2;
      /** A jump replaces restoring the old reading position, which may still be loading. */
      restoredRef.current = true;
      followRef.current = "released";
      writeScrollTop(scroller, scroller.scrollTop + offset);
      const maxTop = Math.max(0, scroller.scrollHeight - scroller.clientHeight);
      syncAtBottom(maxTop - scroller.scrollTop < BOTTOM_SLACK);
      persistMemory(scroller, false);
    });
    return () => cancelAnimationFrame(frame);
  }, [findActive, persistMemory, syncAtBottom, writeScrollTop]);

  const turns = useThreadTurns(threadId, live?.items ?? items, isPrimary);
  const turnsRef = useRef(turns);
  turnsRef.current = turns;
  const ordinals = useMemo(() => new Map(items.map((item) => [item.id, item.ordinal])), [items]);
  const ordinalsRef = useRef(ordinals);
  ordinalsRef.current = ordinals;
  const [turnsInView, setTurnsInView] = useState<TurnView | null>(null);
  const turnsInViewRef = useRef(turnsInView);
  turnsInViewRef.current = turnsInView;
  const [railRoom, setRailRoom] = useState(false);
  const [turnTarget, setTurnTarget] = useState<{ itemId: string; nonce: number } | null>(null);

  const measureTurns = useCallback(() => {
    const scroller = scrollerRef.current;
    const content = contentRef.current;
    if (!scroller || !content) return;
    const padding = Number.parseFloat(getComputedStyle(content).paddingLeft) || 0;
    setRailRoom(content.getBoundingClientRect().left + padding - scroller.getBoundingClientRect().left >= TURN_RAIL_GUTTER);
    const range = visibleRowRange(scroller);
    const top = range ? ordinalsRef.current.get(range.top) : undefined;
    const bottom = range ? ordinalsRef.current.get(range.bottom) : undefined;
    const next = top === undefined || bottom === undefined ? null : turnView(turnsRef.current, top, bottom);
    setTurnsInView((prev) =>
      prev && next && prev.current === next.current && prev.first === next.first && prev.last === next.last ? prev : next,
    );
  }, []);

  useEffect(() => {
    const scroller = scrollerRef.current;
    if (!isPrimary || !scroller || !content) return;
    let frame = 0;
    const schedule = () => {
      if (!frame) {
        frame = requestAnimationFrame(() => {
          frame = 0;
          measureTurns();
        });
      }
    };
    schedule();
    scroller.addEventListener("scroll", schedule, { passive: true });
    const observer = new ResizeObserver(schedule);
    observer.observe(scroller);
    observer.observe(content);
    return () => {
      cancelAnimationFrame(frame);
      scroller.removeEventListener("scroll", schedule);
      observer.disconnect();
    };
  }, [isPrimary, content, measureTurns]);

  useEffect(() => {
    if (isPrimary) measureTurns();
  }, [isPrimary, turns, rows, measureTurns]);

  /** Like a find match, but lands the prompt near the top and returns to following at the end. */
  const revealTurn = useCallback(
    (turn: ThreadTurn) => {
      void revealItem(turn, (nonce) => setTurnTarget({ itemId: turn.itemId, nonce }));
    },
    [revealItem],
  );

  useLayoutEffect(() => {
    if (!turnTarget) return;
    const frame = requestAnimationFrame(() => {
      const scroller = scrollerRef.current;
      const row = scroller ? findRowByItemId(scroller, turnTarget.itemId) : null;
      if (!scroller || !row) return;
      const offset = row.getBoundingClientRect().top - scroller.getBoundingClientRect().top - TURN_TARGET_OFFSET;
      restoredRef.current = true;
      followRef.current = "released";
      writeScrollTop(scroller, scroller.scrollTop + offset);
      const maxTop = Math.max(0, scroller.scrollHeight - scroller.clientHeight);
      if (!hasNewerRef.current && maxTop - scroller.scrollTop < BOTTOM_SLACK) {
        enterFollow(false);
        return;
      }
      syncAtBottom(false);
      persistMemory(scroller, false);
    });
    return () => cancelAnimationFrame(frame);
  }, [turnTarget, enterFollow, persistMemory, syncAtBottom, writeScrollTop]);

  useTurnStepper(isPrimary, (delta) => {
    const target = stepTarget(turnsRef.current, turnsInViewRef.current, delta, atBottomRef.current && !hasNewerRef.current);
    if (target) revealTurn(target);
  });

  /** The rail sits outside the scroller, so wheeling over it scrolls the conversation by hand. */
  const forwardWheel = useCallback(
    (event: WheelEvent) => {
      const scroller = scrollerRef.current;
      if (!scroller || event.ctrlKey) return;
      event.preventDefault();
      markInteractedScroller(scroller);
      const unit = event.deltaMode === 1 ? 16 : event.deltaMode === 2 ? scroller.clientHeight : 1;
      const deltaY = event.deltaY * unit;
      if (deltaY < 0) {
        if (hasScrollableHistory(scroller)) {
          userUpUntilRef.current = performance.now() + USER_INTENT_MS;
        } else if (followRef.current === "released" && scroller.scrollTop <= 2) {
          upwardAutoRef.current = true;
          newerSeqRef.current += 1;
          continueUpwardRef.current();
          return;
        }
      } else if (deltaY > 0 && followRef.current === "released") {
        userDownUntilRef.current = performance.now() + USER_INTENT_MS;
        if (Math.max(0, scroller.scrollHeight - scroller.clientHeight) - scroller.scrollTop <= 2) {
          enterFollow(false);
          return;
        }
      }
      scroller.scrollTop += deltaY;
    },
    [enterFollow],
  );

  const threadStatus = thread?.summary.status;
  useEffect(() => {
    if (threadStatus && threadStatus !== "running" && threadStatus !== "awaiting_input") {
      activeRunStarts.delete(threadId);
    }
  }, [threadId, threadStatus]);

  const scrollSignal = thread?.scrollSignal ?? 0;
  const prevScrollSignalRef = useRef<number | null>(null);

  useLayoutEffect(() => {
    const scroller = scrollerRef.current;
    if (!scroller) return;

    if (!loaded) {
      if (followRef.current === "following") writeScrollTop(scroller, scroller.scrollHeight);
      return;
    }

    if (prevScrollSignalRef.current === null) {
      prevScrollSignalRef.current = scrollSignal;
    } else if (scrollSignal !== prevScrollSignalRef.current) {
      prevScrollSignalRef.current = scrollSignal;
      restoredRef.current = true;
      enterFollow(true);
      return;
    }

    if (!restoredRef.current) {
      if (followRef.current === "following") {
        restoredRef.current = true;
        enterFollow(true);
        return;
      }

      const anchorId = memory?.anchorItemId ?? null;
      if (anchorId) {
        const row = findRowByItemId(scroller, anchorId);
        if (row) {
          restoredRef.current = true;
          const delta = row.getBoundingClientRect().top - scroller.getBoundingClientRect().top - (memory?.anchorOffset ?? 0);
          writeScrollTop(scroller, scroller.scrollTop + delta);
          const maxTop = Math.max(0, scroller.scrollHeight - scroller.clientHeight);
          syncAtBottom(maxTop - scroller.scrollTop < BOTTOM_SLACK);
          persistMemory(scroller, false);
          return;
        }
        const anchorRow = rowContaining(segments, anchorId);
        if (anchorRow >= 0 && (anchorRow < firstRow || anchorRow >= firstRow + WINDOW_ROWS)) {
          setStartOrdinal(first(segments[Math.max(0, anchorRow - PAGE_ROWS)]!).ordinal);
          return;
        }
        if (backfillingRef.current) return;
        if (thread.hasMore && backfillPagesRef.current < MAX_ANCHOR_BACKFILL_PAGES) {
          backfillingRef.current = true;
          backfillPagesRef.current += 1;
          const beforeFirstOrdinal = items[0]?.ordinal;
          void actions.loadOlder(threadId).finally(() => {
            backfillingRef.current = false;
            if (!mountedRef.current || restoredRef.current || followRef.current === "following") return;
            const afterItems = timelineThread(useStore.getState().open[threadId])?.items ?? [];
            const earliest = afterItems[0]?.ordinal ?? null;
            if (earliest === null || (beforeFirstOrdinal !== undefined && earliest >= beforeFirstOrdinal)) {
              backfillPagesRef.current = MAX_ANCHOR_BACKFILL_PAGES;
            } else {
              setStartOrdinal(earliest);
            }
            setRestoreTick((n) => n + 1);
          });
          return;
        }
      }

      restoredRef.current = true;
      const maxTop = Math.max(0, scroller.scrollHeight - scroller.clientHeight);
      writeScrollTop(scroller, Math.min(memory?.top ?? 0, maxTop));
      syncAtBottom(maxTop - scroller.scrollTop < BOTTOM_SLACK);
      persistMemory(scroller, false);
      return;
    }

    const windowAnchor = windowAnchorRef.current;
    if (windowAnchor) {
      windowAnchorRef.current = null;
      const row = findRowByItemId(scroller, windowAnchor.itemId);
      if (row) {
        const delta = row.getBoundingClientRect().top - scroller.getBoundingClientRect().top - windowAnchor.offset;
        writeScrollTop(scroller, scroller.scrollTop + delta);
        if (followRef.current === "released") persistMemory(scroller, false);
      }
      return;
    }

    if (followRef.current === "released") {
      /** Rows above the reader can shrink, as when a finished turn folds its narration. */
      const anchor = lastAnchorRef.current;
      const row = anchor ? findRowByItemId(scroller, anchor.itemId) : null;
      if (anchor && row) {
        const delta = row.getBoundingClientRect().top - scroller.getBoundingClientRect().top - anchor.offset;
        if (Math.abs(delta) > 0.5) writeScrollTop(scroller, scroller.scrollTop + delta);
      }
      return;
    }

    if (!pointerScrollRef.current) {
      pinToBottom();
    }
  }, [
    loaded,
    firstRow,
    effectiveStart,
    items,
    segments,
    scrollSignal,
    restoreTick,
    memory,
    thread?.hasMore,
    threadId,
    enterFollow,
    persistMemory,
    pinToBottom,
    syncAtBottom,
    writeScrollTop,
  ]);

  useEffect(() => {
    return () => {
      if (!restoredRef.current) return;
      const following = followRef.current === "following";
      scrollMemory.set(threadId, {
        following,
        top: lastScrollRef.current.top,
        anchorItemId: following ? null : (lastAnchorRef.current?.itemId ?? null),
        anchorOffset: following ? 0 : (lastAnchorRef.current?.offset ?? 0),
        start: following ? null : startOrdinalRef.current,
      });
    };
  }, [threadId]);

  useEffect(() => {
    const content = contentRef.current;
    const scroller = scrollerRef.current;
    if (!content || !scroller) return;
    const observer = new ResizeObserver(() => {
      if (!scroller.isConnected || !content.isConnected || !restoredRef.current || windowAnchorRef.current) return;
      requestAnimationFrame(() => continueUpwardRef.current());
      if (followRef.current === "following") {
        if (!pointerScrollRef.current) pinToBottom();
        return;
      }
      const maxTop = Math.max(0, scroller.scrollHeight - scroller.clientHeight);
      const nearBottom = maxTop - scroller.scrollTop < BOTTOM_SLACK;
      lastScrollRef.current = { top: scroller.scrollTop, height: scroller.scrollHeight, maxTop };
      syncAtBottom(nearBottom);
      persistMemory(scroller, false);
    });
    observer.observe(content);
    observer.observe(scroller);
    return () => observer.disconnect();
  }, [persistMemory, pinToBottom, syncAtBottom]);

  useEffect(() => {
    const scroller = scrollerRef.current;
    if (!scroller) return;
    let touch: { x: number; y: number; target: EventTarget | null } | null = null;

    const finishPointerInteraction = () => {
      const wasPointerScroll = pointerScrollRef.current;
      const didDragDown = draggedDownRef.current;
      pointerScrollRef.current = false;
      draggedDownRef.current = false;
      draggingInsideRef.current = false;
      if (!wasPointerScroll || !scroller.isConnected) return;
      if (followRef.current === "following") {
        pinToBottom();
      } else if (didDragDown) {
        const maxTop = Math.max(0, scroller.scrollHeight - scroller.clientHeight);
        if (maxTop - scroller.scrollTop < BOTTOM_SLACK) enterFollow(false);
      }
    };

    const onWheel = (event: WheelEvent) => {
      if (event.ctrlKey) return;
      markInteractedScroller(scroller);
      if (event.deltaY < 0) {
        if (isTimelineScrollTarget(event.target, scroller, event.deltaY, event)) {
          if (hasScrollableHistory(scroller)) {
            userUpUntilRef.current = performance.now() + USER_INTENT_MS;
          } else if (followRef.current === "released" && scroller.scrollTop <= 2) {
            upwardAutoRef.current = true;
            newerSeqRef.current += 1;
            continueUpwardRef.current();
          }
        }
      } else if (event.deltaY > 0 && followRef.current === "released") {
        if (isTimelineScrollTarget(event.target, scroller, event.deltaY, event)) {
          userDownUntilRef.current = performance.now() + USER_INTENT_MS;
          const maxTop = Math.max(0, scroller.scrollHeight - scroller.clientHeight);
          if (maxTop - scroller.scrollTop <= 2) enterFollow(false);
        }
      }
    };

    const onTouchStart = (event: TouchEvent) => {
      markInteractedScroller(scroller);
      if (event.touches.length !== 1) {
        touch = null;
        return;
      }
      const point = event.touches[0]!;
      touch = { x: point.clientX, y: point.clientY, target: event.target };
    };

    const onTouchMove = (event: TouchEvent) => {
      if (!touch || event.touches.length !== 1) return;
      const point = event.touches[0]!;
      const dy = point.clientY - touch.y;
      const dx = point.clientX - touch.x;
      if (Math.abs(dy) < TOUCH_DRAG_PX) return;
      if (Math.abs(dy) <= Math.abs(dx) * 1.2) return;
      if (dy > 0) {
        if (isTimelineScrollTarget(touch.target, scroller, -1)) {
          if (hasScrollableHistory(scroller)) {
            userUpUntilRef.current = performance.now() + USER_INTENT_MS;
          } else if (followRef.current === "released" && scroller.scrollTop <= 2) {
            upwardAutoRef.current = true;
            newerSeqRef.current += 1;
            continueUpwardRef.current();
          }
        }
      } else if (followRef.current === "released" && isTimelineScrollTarget(touch.target, scroller, 1)) {
        userDownUntilRef.current = performance.now() + USER_INTENT_MS;
        const maxTop = Math.max(0, scroller.scrollHeight - scroller.clientHeight);
        if (maxTop - scroller.scrollTop <= 2) enterFollow(false);
      }
      touch.x = point.clientX;
      touch.y = point.clientY;
    };

    const onTouchEnd = () => {
      touch = null;
    };

    const onPointerDown = (event: PointerEvent) => {
      markInteractedScroller(scroller);
      if (event.button === 1) {
        const interactive = event.target instanceof Element && event.target.closest("a, button");
        if (!interactive && hasScrollableHistory(scroller)) {
          middleAutoscrollRef.current = true;
        }
        return;
      }
      middleAutoscrollRef.current = false;
      if (isScrollbarHit(scroller, event.clientX, event.target)) {
        pointerScrollRef.current = true;
        draggedDownRef.current = false;
      } else if (event.button === 0) {
        draggingInsideRef.current = true;
      }
    };

    const onFocusIn = () => {
      markInteractedScroller(scroller);
    };

    const onWindowPointerDown = (event: PointerEvent) => {
      if (!(event.target instanceof Node) || !scroller.contains(event.target)) {
        middleAutoscrollRef.current = false;
      }
    };

    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") middleAutoscrollRef.current = false;
      if (event.key === "Tab" && event.target instanceof Node && scroller.contains(event.target)) {
        userUpUntilRef.current = performance.now() + USER_INTENT_MS;
        return;
      }
      const direction = timelineScrollKeyDirection(event, scroller, isPrimary);
      if (direction === "up") {
        if (hasScrollableHistory(scroller)) {
          userUpUntilRef.current = performance.now() + USER_INTENT_MS;
        } else if (followRef.current === "released" && scroller.scrollTop <= 2) {
          upwardAutoRef.current = true;
          newerSeqRef.current += 1;
          continueUpwardRef.current();
        }
      } else if (direction === "down" && followRef.current === "released") {
        userDownUntilRef.current = performance.now() + USER_INTENT_MS;
        const maxTop = Math.max(0, scroller.scrollHeight - scroller.clientHeight);
        if (maxTop - scroller.scrollTop <= 2) enterFollow(false);
      }
    };

    scroller.addEventListener("wheel", onWheel, { passive: true });
    scroller.addEventListener("touchstart", onTouchStart, { passive: true });
    scroller.addEventListener("touchmove", onTouchMove, { passive: true });
    scroller.addEventListener("touchend", onTouchEnd, { passive: true });
    scroller.addEventListener("touchcancel", onTouchEnd, { passive: true });
    scroller.addEventListener("pointerdown", onPointerDown, { passive: true });
    scroller.addEventListener("focusin", onFocusIn, { passive: true });
    window.addEventListener("pointerdown", onWindowPointerDown, { passive: true });
    window.addEventListener("pointerup", finishPointerInteraction, { passive: true });
    window.addEventListener("pointercancel", finishPointerInteraction, { passive: true });
    window.addEventListener("blur", finishPointerInteraction);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      pointerScrollRef.current = false;
      draggedDownRef.current = false;
      draggingInsideRef.current = false;
      middleAutoscrollRef.current = false;
      clearInteractedScroller(scroller);
      scroller.removeEventListener("wheel", onWheel);
      scroller.removeEventListener("touchstart", onTouchStart);
      scroller.removeEventListener("touchmove", onTouchMove);
      scroller.removeEventListener("touchend", onTouchEnd);
      scroller.removeEventListener("touchcancel", onTouchEnd);
      scroller.removeEventListener("pointerdown", onPointerDown);
      scroller.removeEventListener("focusin", onFocusIn);
      window.removeEventListener("pointerdown", onWindowPointerDown);
      window.removeEventListener("pointerup", finishPointerInteraction);
      window.removeEventListener("pointercancel", finishPointerInteraction);
      window.removeEventListener("blur", finishPointerInteraction);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [enterFollow, isPrimary, pinToBottom]);

  useEffect(() => {
    if (!canLoadMore || stalled) return;
    const frame = requestAnimationFrame(continueUpward);
    return () => cancelAnimationFrame(frame);
  }, [canLoadMore, stalled, continueUpward, loaded, firstRow, segments.length, restoreTick, thread?.loadingOlder]);

  return (
    <div className="relative flex min-h-0 flex-1 flex-col">
      {findOpen ? (
        <div className="pointer-events-none absolute inset-x-0 top-2 z-20 flex justify-end px-(--workspace-gutter)">
          <ThreadFindBar threadId={threadId} ready={loaded} readingOrdinal={readingOrdinal} onReveal={revealFind} />
        </div>
      ) : null}
      <div
        ref={scrollerRef}
        tabIndex={-1}
        onScroll={(event) => {
          const el = event.currentTarget;
          const maxTop = Math.max(0, el.scrollHeight - el.clientHeight);
          const distanceFromBottom = maxTop - el.scrollTop;
          const nearBottom = distanceFromBottom < BOTTOM_SLACK;
          const prev = lastScrollRef.current;
          const delta = el.scrollTop - prev.top;
          lastScrollRef.current = { top: el.scrollTop, height: el.scrollHeight, maxTop };

          if (delta < 0 && maxTop >= prev.maxTop) {
            upwardAccumRef.current += -delta;
            downwardAccumRef.current = 0;
          } else if (delta > 0 && maxTop >= prev.maxTop) {
            downwardAccumRef.current += delta;
            upwardAccumRef.current = 0;
            if (pointerScrollRef.current) draggedDownRef.current = true;
          } else {
            upwardAccumRef.current = 0;
            downwardAccumRef.current = 0;
          }

          if (!restoredRef.current) return;

          const now = performance.now();
          if (followRef.current === "following") {
            if (!windowAnchorRef.current && upwardAccumRef.current >= 1 && maxTop >= prev.maxTop) {
              const userUp =
                now <= userUpUntilRef.current ||
                pointerScrollRef.current ||
                middleAutoscrollRef.current ||
                draggingInsideRef.current;
              upwardAccumRef.current = 0;
              if (userUp) {
                upwardAutoRef.current = true;
                newerSeqRef.current += 1;
                commitRelease(el);
                continueUpward();
              } else {
                pinToBottom();
              }
            } else if (distanceFromBottom <= 2 && startOrdinalRef.current !== null) {
              setStartOrdinal(null);
            }
            return;
          }

          const movedDownNow = delta > 0 && maxTop >= prev.maxTop && downwardAccumRef.current >= 1;
          const explicitDownAtEnd = now <= userDownUntilRef.current && distanceFromBottom <= 2;
          if (delta > 0) upwardAutoRef.current = false;
          if (hasNewer && delta > 0 && distanceFromBottom <= Math.max(AUTO_LOAD_PX, el.clientHeight)) {
            revealNewer();
            return;
          }
          if (nearBottom && !pointerScrollRef.current && (movedDownNow || explicitDownAtEnd)) {
            enterFollow(false);
            return;
          }
          syncAtBottom(nearBottom);
          persistMemory(el, false);
          if (delta < 0) {
            upwardAutoRef.current = true;
            newerSeqRef.current += 1;
            continueUpward();
          }
        }}
        className="min-h-0 flex-1 overflow-y-auto overscroll-contain outline-none [overflow-anchor:none] [scrollbar-gutter:stable]"
      >
        <div ref={attachContent} className="mx-auto w-full max-w-(--chat-content-max-width) px-(--workspace-gutter) pt-4 pb-8">
          {canLoadMore ? (
            <div className="mb-4 flex justify-center">
              <Button
                size="xs"
                variant="ghost-muted"
                onClick={() => {
                  upwardAutoRef.current = true;
                  newerSeqRef.current += 1;
                  setStalled(false);
                  void revealOlder(true);
                }}
                disabled={thread?.loadingOlder || thread?.loadingNewer}
              >
                {thread?.loadingOlder ? <Spinner className="size-3" /> : null}
                {thread?.loadingOlder ? t("thread.loadingOlder") : t("thread.loadOlder")}
              </Button>
            </div>
          ) : null}
          {!thread ? (
            <div className="flex justify-center py-16">
              <Spinner className="text-muted-foreground" />
            </div>
          ) : rows.length === 0 ? (
            thread.summary.status === "running" ? (
              <WorkingRow key={`${threadId}:empty`} threadId={threadId} turnKey="empty" seedTs={null} />
            ) : (
              <div className="mx-auto max-w-md py-16 text-center text-sm text-muted-foreground">
                {isCatalogStub(thread.summary) ? (
                  <>
                    <p>{thread.summary.origin === "Codex desktop catalog (remote)" ? t("thread.emptyCatalogRemote") : t("thread.emptyCatalogCloud")}</p>
                    {thread.summary.preview ? (
                      <p className="mt-2 break-all font-mono text-xs text-muted-foreground/80">{thread.summary.preview}</p>
                    ) : null}
                  </>
                ) : (
                  t("thread.empty")
                )}
              </div>
            )
          ) : (
            <Fragment>
              <FindRevealContext value={revealContext}>
                <TimelineRows rows={rows} model={model} items={items} threadId={threadId} />
              </FindRevealContext>
            </Fragment>
          )}
          {pageEnd && thread?.history ? (
            <div className="mt-4 flex justify-center">
              <Button
                size="xs"
                variant="ghost-muted"
                disabled={thread.loadingNewer || thread.loadingOlder}
                onClick={() => void loadNewerHistory(true)}
              >
                {thread.loadingNewer ? <Spinner className="size-3" /> : null}
                {t("thread.newer")}
              </Button>
            </div>
          ) : null}
          {!hasNewer ? footer : null}
        </div>
      </div>
      {isPrimary ? <SelectionActions threadId={threadId} scrollerRef={scrollerRef} /> : null}
      {isPrimary && railRoom ? (
        <TurnRail turns={turns} view={turnsInView} atEnd={atBottom && !hasNewer} onSelect={revealTurn} onWheel={forwardWheel} />
      ) : null}
      {loaded && (!atBottom || hasNewer) ? (
        <div className="pointer-events-none absolute inset-x-0 bottom-3 flex justify-center">
          <Button
            size="xs"
            variant="outline"
            className="pointer-events-auto rounded-full shadow-md"
            onClick={() => {
              revealSeqRef.current += 1;
              enterFollow(true);
            }}
          >
            <ArrowDownIcon />
            {t("thread.jumpLatest")}
          </Button>
        </div>
      ) : null}
    </div>
  );
}
