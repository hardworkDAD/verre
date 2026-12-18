import {
  BotIcon,
  BrainIcon,
  CheckIcon,
  CircleAlertIcon,
  CircleCheckIcon,
  CircleDashedIcon,
  CircleDotIcon,
  CopyIcon,
  FileIcon,
  FilePenIcon,
  FileTextIcon,
  FolderInputIcon,
  GitForkIcon,
  GlobeIcon,
  HistoryIcon,
  InfoIcon,
  ListTodoIcon,
  PencilIcon,
  PlugIcon,
  SearchIcon,
  ShieldQuestionIcon,
  SquareTerminalIcon,
  Trash2Icon,
  TriangleAlertIcon,
  WrenchIcon,
  XIcon,
} from "lucide-react";
import { memo, useDeferredValue, useLayoutEffect, useRef, useState } from "react";
import type { ItemOf, ToolKind } from "~/api/types";
import { htmlLangTag, type Translate, useLang, useT } from "~/i18n";
import { attachmentReference } from "~/lib/attachmentReferences";
import { clockTime, formatDuration, formatTokens } from "~/lib/format";
import { cn, copyText } from "~/lib/utils";
import { actions, useStore } from "~/state/store";
import { toast } from "~/state/toast";
import { AgentIcon } from "../AgentIcon";
import { Button } from "../ui/button";
import { Tip } from "../ui/overlay";
import { Kbd, Spinner } from "../ui/primitives";
import { ChildOutcome, exitCodeOf } from "./ChildOutcome";
import { Markdown } from "./Markdown";
import { QuestionCard } from "./QuestionCard";
import { useUnobservedBefore } from "./threadContext";
import { useFindReveal } from "./threadFind";
import { DiffBlock, JsonBlock, TerminalBlock, TextBlock, diffStats } from "./ToolDetails";
import { WorkLogDetails, WorkLogRow } from "./WorkLog";

const toolIcons: Record<ToolKind, typeof WrenchIcon> = {
  read: FileTextIcon,
  edit: FilePenIcon,
  delete: Trash2Icon,
  move: FolderInputIcon,
  search: SearchIcon,
  execute: SquareTerminalIcon,
  think: BrainIcon,
  fetch: GlobeIcon,
  agent: BotIcon,
  mcp: PlugIcon,
  other: WrenchIcon,
};

function Timestamp({ ts }: { ts: number | null }) {
  const lang = useLang();
  if (!ts) return null;
  return (
    <span className="hidden shrink-0 text-2xs tabular-nums text-muted-foreground/70 opacity-0 transition-opacity group-hover/timeline-row:opacity-100 sm:inline">
      {clockTime(ts, false, htmlLangTag(lang))}
    </span>
  );
}

const COLLAPSE_HEIGHT_PX = 176;

function CollapsibleUserText({ itemId, text }: { itemId: string; text: string }) {
  const t = useT();
  const innerRef = useRef<HTMLDivElement>(null);
  const [overflowing, setOverflowing] = useState(false);
  const [expanded, setExpanded] = useState(false);
  useFindReveal((id) => id === itemId, () => setExpanded(true));

  useLayoutEffect(() => {
    const el = innerRef.current;
    if (!el) return;
    const measure = () => setOverflowing(el.scrollHeight > COLLAPSE_HEIGHT_PX + 12);
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(el);
    return () => observer.disconnect();
  }, [text]);

  return (
    <>
      <div
        className={cn(
          overflowing &&
            !expanded &&
            "max-h-44 overflow-hidden [mask-image:linear-gradient(to_bottom,black_calc(100%-1.75rem),transparent)]",
        )}
      >
        <div ref={innerRef} data-find-text className="chat-prose whitespace-pre-wrap break-words text-sm leading-relaxed">
          {text}
        </div>
      </div>
      {overflowing ? (
        <Button
          size="xs"
          variant="ghost-muted"
          aria-expanded={expanded}
          className="mt-1 -ms-1.5 h-6 text-xs"
          onClick={() => setExpanded((v) => !v)}
        >
          {expanded ? t("item.showLess") : t("item.showFull")}
        </Button>
      ) : null}
    </>
  );
}

export const UserMessage = memo(function UserMessage({
  item,
  onEdit,
  onRewindFiles,
}: {
  item: ItemOf<"user_message">;
  onEdit?: () => void;
  onRewindFiles?: () => void;
}) {
  const t = useT();
  const [copied, setCopied] = useState(false);
  const text = item.content.map((block) => (block.type === "text" ? block.text : "")).join("\n");
  const images = item.content.filter((block) => block.type === "image");
  const files = item.content.filter((block) => block.type === "file");
  return (
    <div className="group flex flex-col items-end gap-1">
      {images.length > 0 ? (
        <div className="flex max-w-[80%] flex-wrap justify-end gap-1.5">
          {images.map((image, index) => {
            if (image.type !== "image") return null;
            const uri = image.uri && /^(?:https?:|data:image\/)/i.test(image.uri) ? image.uri : undefined;
            const src = image.data ? `data:${image.mimeType};base64,${image.data}` : uri;
            if (!src) return null;
            return (
              <button
                key={index}
                type="button"
                aria-label={t("image.expand")}
                onClick={() => actions.openLightbox({ src, alt: t("item.image") })}
                className="cursor-zoom-in rounded-xl outline-none focus-visible:ring-2 focus-visible:ring-ring"
              >
                <img alt={t("item.image")} src={src} className="max-h-40 max-w-56 rounded-xl border object-cover" />
              </button>
            );
          })}
        </div>
      ) : null}
      {text || files.length > 0 ? (
        <div className="min-w-0 max-w-[80%] rounded-2xl bg-message px-4 py-2.5 text-message-foreground">
          {text ? <CollapsibleUserText itemId={item.id} text={text} /> : null}
          {files.length > 0 ? (
            <div className="mt-2 flex flex-wrap gap-1.5">
              {files.map((file, index) =>
                file.type === "file" ? (
                  <button
                    key={index}
                    type="button"
                    title={file.path}
                    aria-label={`${t("open.copyFilePath")}: ${file.name ?? file.path}`}
                    onClick={() => void copyText(attachmentReference(file.path)).then((ok) => {
                      if (ok) toast.success(t("common.copied"));
                    })}
                    className="inline-flex max-w-full items-center gap-1 rounded-md bg-background/60 px-1.5 py-0.5 font-mono text-xs text-muted-foreground hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring"
                  >
                    <FileIcon className="size-3 shrink-0" />
                    <span className="truncate">{file.name ?? file.path}</span>
                  </button>
                ) : null,
              )}
            </div>
          ) : null}
        </div>
      ) : null}
      <div className="flex items-center gap-1.5 pe-1 text-xs tabular-nums text-muted-foreground opacity-0 transition-opacity focus-within:opacity-100 group-hover:opacity-100 pointer-coarse:opacity-100">
        <span>{clockTime(item.ts)}</span>
        <Button
          size="icon-xs"
          variant="ghost-muted"
          className="size-5"
          aria-label={t("common.copy")}
          onClick={() => {
            void copyText(text).then(() => {
              setCopied(true);
              setTimeout(() => setCopied(false), 1200);
            });
          }}
        >
          {copied ? <CheckIcon className="size-3" /> : <CopyIcon className="size-3" />}
        </Button>
        {onRewindFiles ? (
          <Tip label={t("history.rewindFiles")}>
            <Button size="icon-xs" variant="ghost-muted" className="size-5" aria-label={t("history.rewindFiles")} onClick={onRewindFiles}>
              <HistoryIcon className="size-3" />
            </Button>
          </Tip>
        ) : null}
        {onEdit ? (
          <Tip label={t("history.rollback")}>
            <Button size="icon-xs" variant="ghost-muted" className="size-5" aria-label={t("history.rollback")} onClick={onEdit}>
              <PencilIcon className="size-3" />
            </Button>
          </Tip>
        ) : null}
      </div>
    </div>
  );
});

export const AgentMessage = memo(function AgentMessage({ item }: { item: ItemOf<"agent_message"> }) {
  // A streaming reply is parsed again on each delta; deferring lets React skip stale text when busy.
  const text = useDeferredValue(item.text);
  return (
    <div data-find-text data-quote-source className="min-w-0 px-0.5 text-sm leading-relaxed text-foreground">
      {text ? <Markdown text={text} agentMessage streaming={item.streaming || text !== item.text} className={item.streaming ? "streaming" : undefined} /> : null}
      {item.streaming && !item.text ? <span className="inline-block h-3.5 w-1.5 animate-pulse rounded-[1px] bg-foreground/55" /> : null}
    </div>
  );
});

/** While thinking streams, the newest heading (or sentence) shows progress; afterwards the start. */
function reasoningPreview(text: string, streaming: boolean) {
  const flat = (value: string) => value.replace(/\*\*/g, "").replace(/\s+/g, " ").trim();
  if (!streaming) return flat(text);
  const heading = [...text.matchAll(/^[ \t]*\*\*(.+?)\*\*[ \t]*$/gm)].at(-1)?.[1];
  if (heading) return flat(heading);
  const paragraph = text.split(/\n\s*\n/).map(flat).filter(Boolean).at(-1) ?? "";
  let start = 0;
  let previous = 0;
  for (let index = 0; index < paragraph.length - 1; index += 1) {
    const char = paragraph[index]!;
    if ("。！？".includes(char) || (".!?".includes(char) && paragraph[index + 1] === " ")) {
      previous = start;
      start = index + 1;
    }
  }
  const last = paragraph.slice(start).trim();
  return start > 0 && last.length < 12 ? paragraph.slice(previous).trim() : last;
}

export const Reasoning = memo(function Reasoning({ item }: { item: ItemOf<"reasoning"> }) {
  const t = useT();
  const [open, setOpen] = useState(false);
  const detailsRef = useRef<HTMLDivElement>(null);
  const following = useRef(true);
  const preview = reasoningPreview(item.text, item.streaming);
  useLayoutEffect(() => {
    const details = detailsRef.current;
    if (details && item.streaming && following.current) details.scrollTop = details.scrollHeight;
  }, [item.text, item.streaming, open]);
  return (
    <WorkLogRow
      icon={<BrainIcon className="size-4" />}
      expanded={open && !!preview}
      onToggle={
        preview
          ? () => {
              following.current = true;
              setOpen(!open);
            }
          : undefined
      }
      label={
        <span className="flex min-w-0 items-baseline gap-1.5">
          <span className={cn("shrink-0 text-foreground/80", item.streaming && "live-tool-shine")}>
            {item.streaming ? t("item.thinking") : t("item.thought")}
          </span>
          {!open && preview ? <span className="min-w-0 truncate text-muted-foreground">{preview}</span> : null}
        </span>
      }
      trailing={<Timestamp ts={item.ts} />}
    >
      {open && preview ? (
        <WorkLogDetails
          ref={detailsRef}
          onScroll={(event) => {
            const details = event.currentTarget;
            following.current = details.scrollHeight - details.scrollTop - details.clientHeight < 24;
          }}
          className="max-h-96 overflow-auto text-sm text-muted-foreground"
        >
          <Markdown text={item.text} />
        </WorkLogDetails>
      ) : null}
    </WorkLogRow>
  );
});

const SHELL_WRAPPER =
  /^"?(?:[^"]*[\\/])?(?:pwsh|powershell|bash|sh|zsh|cmd)(?:\.exe)?"?\s+(?:-(?:NoProfile|NoLogo|NonInteractive)\s+)*(?:-Command|-c|-lc|\/c)\s+([\s\S]+)$/i;

/** Agents often run commands through a shell wrapper; show the command the user cares about. */
export function unwrapShell(command: string) {
  const match = SHELL_WRAPPER.exec(command.trim());
  if (!match) return command;
  const inner = match[1]!.trim();
  const quote = inner[0];
  return (quote === '"' || quote === "'") && inner.endsWith(quote) && inner.length > 1 ? inner.slice(1, -1) : inner;
}

export function toolTitle(item: ItemOf<"tool_call">) {
  if (item.kind === "execute") {
    const lines = unwrapShell(item.title).split("\n").filter((line) => line.trim());
    return lines.length > 1 ? `${lines[0]} …` : (lines[0] ?? item.title);
  }
  const diffs = item.content.filter((block) => block.type === "diff");
  if (item.kind === "edit" && diffs.length > 0 && !/[./\\]/.test(item.title)) {
    const names = diffs.map((block) => (block as { path: string }).path.split(/[\\/]/).at(-1) ?? block.path);
    return `${item.title} · ${names.slice(0, 3).join(", ")}${names.length > 3 ? ` +${names.length - 3}` : ""}`;
  }
  return item.title;
}

function toolSummary(item: ItemOf<"tool_call">) {
  const stats = diffStats(item.content);
  if (stats.additions + stats.deletions === 0) return null;
  return (
    <span className="shrink-0 font-mono text-xs tabular-nums">
      <span className="text-diff-addition-foreground">+{stats.additions}</span>{" "}
      <span className="text-diff-deletion-foreground">−{stats.deletions}</span>
    </span>
  );
}

export const ToolCallRow = memo(function ToolCallRow({ item }: { item: ItemOf<"tool_call"> }) {
  const t = useT();
  const [open, setOpen] = useState(false);
  const [showRaw, setShowRaw] = useState(false);
  const Icon = toolIcons[item.kind] ?? WrenchIcon;
  const unobservedBefore = useUnobservedBefore();
  const running = item.status === "in_progress" && item.ordinal > unobservedBefore;
  const failed = item.status === "failed";
  const exitCode = failed ? exitCodeOf(item) : null;
  const expandable = item.content.length > 0 || item.input !== null || item.output !== null;
  return (
    <div>
      <WorkLogRow
        icon={running ? <Spinner className="size-3.5" /> : <Icon className={cn("size-4", failed && "text-error")} />}
        expanded={open}
        onToggle={expandable ? () => setOpen(!open) : undefined}
        label={
          <span title={item.title} className={cn(failed ? "text-destructive-foreground" : "text-secondary-label", running && "live-tool-shine")}>
            {toolTitle(item)}
          </span>
        }
        trailing={
          <>
            {toolSummary(item)}
            {item.status === "pending" ? <span className="shrink-0 text-xs text-warning-foreground">{t("item.pending")}</span> : null}
            {item.status === "cancelled" ? <span className="shrink-0 text-xs text-muted-foreground">{t("item.stop.cancelled")}</span> : null}
            {exitCode !== null ? <span className="shrink-0 text-xs tabular-nums text-error-foreground">{t("item.exitCode", { code: exitCode })}</span> : null}
            {failed ? <XIcon className="size-3 shrink-0 text-error" aria-label={t("item.failed")} /> : null}
            <Timestamp ts={item.ts} />
          </>
        }
      >
        {open ? (
          <WorkLogDetails>
            {item.content.map((block, index) => {
              switch (block.type) {
                case "terminal":
                  return <TerminalBlock key={index} command={block.command && unwrapShell(block.command)} output={block.output} exitCode={block.exitCode} running={running} />;
                case "diff":
                  return <DiffBlock key={index} block={block} />;
                case "text":
                  return <TextBlock key={index} text={block.text} />;
                case "image": {
                  const src = `data:${block.mimeType};base64,${block.data}`;
                  return (
                    <button
                      key={index}
                      type="button"
                      aria-label={t("image.expand")}
                      onClick={() => actions.openLightbox({ src, alt: t("item.image") })}
                      className="self-start cursor-zoom-in rounded-lg outline-none focus-visible:ring-2 focus-visible:ring-ring"
                    >
                      <img alt="" src={src} className="max-h-64 max-w-full rounded-lg border" />
                    </button>
                  );
                }
              }
            })}
            {item.input !== null || item.output !== null ? (
              showRaw ? (
                <>
                  {item.input !== null ? <JsonBlock label={`${t("item.input")}${item.name ? ` · ${item.name}` : ""}`} value={item.input} /> : null}
                  {item.output !== null ? <JsonBlock label={t("item.output")} value={item.output} /> : null}
                </>
              ) : (
                <button type="button" onClick={() => setShowRaw(true)} className="self-start text-xs text-muted-foreground hover:text-foreground hover:underline">
                  {t("item.raw")} ({item.name ?? item.kind})
                </button>
              )
            ) : null}
          </WorkLogDetails>
        ) : null}
      </WorkLogRow>
      {item.childThreadIds.map((childId) => (
        <ChildSessionCapsule key={childId} threadId={childId} call={item} callRunning={running} />
      ))}
    </div>
  );
});

function ChildSessionCapsule({ threadId, call, callRunning }: { threadId: string; call: ItemOf<"tool_call">; callRunning: boolean }) {
  const t = useT();
  const summary = useStore((s) => s.threads[threadId] ?? s.open[threadId]?.summary);
  const agentId = summary?.agentId ?? threadId.split(":")[0]!;
  const agent = useStore((s) => s.agents.find((a) => a.id === agentId));
  const active = useStore((s) => s.rightDrawer?.kind === "child" && s.rightDrawer.threadId === threadId);
  return (
    <button
      type="button"
      data-child-capsule={threadId}
      aria-pressed={active}
      onClick={() => actions.openChildDrawer(threadId)}
      className={cn(
        "group/capsule my-1 ms-7 flex w-[calc(100%-1.75rem)] min-w-0 cursor-pointer items-center gap-2 rounded-lg border bg-card/60 px-2.5 py-1.5 text-left text-sm transition-colors hover:bg-accent/60 dark:bg-white/[0.015]",
        active && "border-ring/50 bg-accent/70 ring-1 ring-ring/25",
      )}
    >
      <AgentIcon agentId={agentId} className="size-4 shrink-0" />
      <span className="shrink-0 font-medium">{t("item.delegatedTo", { agent: agent?.name ?? agentId })}</span>
      <span className="min-w-0 flex-1 truncate text-muted-foreground">{summary?.title}</span>
      <ChildOutcome child={summary} call={call} callRunning={callRunning} />
      <span className="shrink-0 text-xs text-muted-foreground group-hover/capsule:text-foreground">{t("item.inspect")}</span>
    </button>
  );
}

export const PlanCard = memo(function PlanCard({ item }: { item: ItemOf<"plan"> }) {
  const t = useT();
  const done = item.entries.filter((entry) => entry.status === "completed").length;
  return (
    <div className="rounded-xl border bg-card/60 px-3 py-2.5 dark:bg-white/[0.015]">
      <div className="mb-1.5 flex items-center gap-2 text-sm">
        <ListTodoIcon className="size-4 text-icon-muted" />
        <span className="font-medium">{t("item.plan")}</span>
        <span className="text-xs text-muted-foreground">{t("item.planProgress", { done, total: item.entries.length })}</span>
      </div>
      <ol className="flex flex-col gap-1">
        {item.entries.map((entry, index) => (
          <li key={index} className="flex items-start gap-2 text-sm leading-relaxed">
            {entry.status === "completed" ? (
              <CircleCheckIcon className="mt-1 size-3.5 shrink-0 text-success" />
            ) : entry.status === "in_progress" ? (
              <CircleDotIcon className="mt-1 size-3.5 shrink-0 text-info" />
            ) : (
              <CircleDashedIcon className="mt-1 size-3.5 shrink-0 text-muted-foreground" />
            )}
            <span className={cn(entry.status === "completed" ? "text-muted-foreground line-through decoration-muted-foreground/40" : entry.status === "in_progress" ? "font-medium" : "text-foreground/80")}>
              {entry.content}
            </span>
          </li>
        ))}
      </ol>
    </div>
  );
});

function resolutionLabel(item: ItemOf<"request">, t: Translate) {
  const resolution = item.resolution;
  if (!resolution) return null;
  if (resolution.type === "cancelled") return t("request.cancelled");
  if (resolution.type === "answered") {
    const answers = Object.values(resolution.answers).flat().join(", ");
    return answers ? `${t("request.answered")}: ${answers}` : t("request.answered");
  }
  const option = item.body.type === "permission" ? item.body.options.find((o) => o.id === resolution.optionId) : null;
  return t("request.chosen", { label: option?.label ?? resolution.optionId });
}

export const RequestItem = memo(function RequestItem({ item, threadId }: { item: ItemOf<"request">; threadId: string }) {
  const t = useT();
  if (item.resolution) {
    const rejected =
      item.resolution.type === "cancelled" ||
      (item.resolution.type === "selected" &&
        item.body.type === "permission" &&
        item.body.options.find((o) => o.id === (item.resolution as { optionId: string }).optionId)?.kind.startsWith("reject"));
    return (
      <WorkLogRow
        icon={<ShieldQuestionIcon className="size-4" />}
        label={
          <span className="flex min-w-0 items-baseline gap-1.5">
            <span className="min-w-0 truncate">{item.title}</span>
            <span className={cn("shrink-0", rejected ? "text-destructive-foreground" : "text-foreground")}>{resolutionLabel(item, t)}</span>
          </span>
        }
        trailing={<Timestamp ts={item.ts} />}
      />
    );
  }
  const body = item.body;
  if (body.type === "questions") {
    return <QuestionCard item={item} questions={body.questions} threadId={threadId} />;
  }
  const primary = body.options.findIndex((option) => option.kind === "allow_once");
  const select = (optionId: string) => void actions.respond(threadId, item.requestId, { type: "selected", optionId });
  return (
    <div className="overflow-hidden rounded-xl border border-warning/40 bg-warning-surface/60 shadow-composer">
      <div className="flex items-start gap-2.5 px-3.5 pt-3">
        <ShieldQuestionIcon className="mt-0.5 size-4 shrink-0 text-warning-foreground" />
        <div className="min-w-0 flex-1">
          <div className="text-xs font-medium text-warning-foreground">{t("request.waiting")}</div>
          <div className="mt-0.5 text-sm font-medium text-foreground">{item.title}</div>
          {item.detail ? (
            <pre className="mt-2 max-h-40 overflow-auto whitespace-pre-wrap break-words rounded-lg border bg-background/70 px-2.5 py-1.5 font-mono text-xs text-foreground/90">
              {item.detail}
            </pre>
          ) : null}
        </div>
      </div>
      <div
        className="group/options flex flex-wrap gap-2 px-3.5 pt-3 pb-3 ps-10"
        onKeyDown={(event) => {
          if (event.defaultPrevented || event.repeat || event.nativeEvent.isComposing || event.keyCode === 229) return;
          if (event.metaKey || event.ctrlKey || event.altKey || !/^[1-9]$/.test(event.key)) return;
          const option = body.options[Number(event.key) - 1];
          if (!option) return;
          event.preventDefault();
          event.stopPropagation();
          select(option.id);
        }}
      >
        {body.options.map((option, index) => (
          <Button
            key={option.id}
            size="sm"
            variant={index === primary ? "default" : "outline"}
            aria-keyshortcuts={index < 9 ? String(index + 1) : undefined}
            onClick={() => select(option.id)}
          >
            {option.label}
            {index < 9 ? (
              <Kbd className="-me-1 hidden h-4 min-w-4 bg-current/12 px-1 text-[10px] text-current group-focus-within/options:sm:inline-flex">{index + 1}</Kbd>
            ) : null}
          </Button>
        ))}
      </div>
    </div>
  );
});

export const NoticeRow = memo(function NoticeRow({ item }: { item: ItemOf<"notice"> }) {
  const Icon = item.level === "error" ? CircleAlertIcon : item.level === "warning" ? TriangleAlertIcon : InfoIcon;
  return (
    <WorkLogRow
      icon={<Icon className={cn("size-4", item.level === "error" ? "text-error" : item.level === "warning" ? "text-warning" : "text-info")} />}
      label={
        <span className={cn(item.level === "error" ? "text-error-foreground" : item.level === "warning" ? "text-warning-foreground" : "text-secondary-label")}>
          {item.text}
        </span>
      }
      trailing={<Timestamp ts={item.ts} />}
    />
  );
});

function CopyAnswerButton({ answerText }: { answerText: string }) {
  const t = useT();
  const [copied, setCopied] = useState(false);
  return (
    <Tip label={copied ? t("common.copied") : t("item.copyAnswer")}>
      <Button
        size="icon-xs"
        variant="ghost-muted"
        aria-label={t("item.copyAnswer")}
        onClick={() => {
          void copyText(answerText).then(() => {
            setCopied(true);
            setTimeout(() => setCopied(false), 1200);
          });
        }}
      >
        {copied ? <CheckIcon className="size-3.5 text-success" /> : <CopyIcon className="size-3.5" />}
      </Button>
    </Tip>
  );
}

/** Copy for an answer whose native history recorded no turn end. */
export const AnswerFooter = memo(function AnswerFooter({ answerText }: { answerText: string }) {
  return (
    <div className="group/turn-footer flex items-center gap-2 px-0.5 pt-0.5 text-[11px] text-muted-foreground/75">
      <div className="flex items-center gap-0.5 opacity-60 transition-opacity hover:opacity-100 focus-within:opacity-100 group-hover/turn-footer:opacity-100 pointer-coarse:opacity-100">
        <CopyAnswerButton answerText={answerText} />
      </div>
    </div>
  );
});

export const TurnEnd = memo(function TurnEnd({
  item,
  answerText,
  isLast,
  onFork,
  forkLabel,
}: {
  item: ItemOf<"turn_end">;
  answerText?: string;
  isLast?: boolean;
  onFork?: () => void;
  forkLabel?: string;
}) {
  const t = useT();
  const forkText = forkLabel ?? t("item.forkFromHere");
  const stopLabel = item.stopReason !== "end_turn" ? t(`item.stop.${item.stopReason}`) : null;
  const duration = item.durationMs != null ? t("item.turnEnd", { duration: formatDuration(item.durationMs) }) : null;
  const tokens =
    item.usage && (item.usage.input != null || item.usage.output != null)
      ? t("item.turnTokens", { input: formatTokens(item.usage.input), output: formatTokens(item.usage.output) })
      : null;
  const hasCopy = !!answerText?.trim();
  if (!stopLabel && !duration && !tokens && !hasCopy && !onFork) return null;

  const meta = duration ?? tokens;
  return (
    <div className="group/turn-footer flex items-center gap-2 px-0.5 pt-0.5 text-[11px] tabular-nums text-muted-foreground/75">
      {stopLabel ? (
        <span className={cn("font-medium", item.stopReason === "error" ? "text-error-foreground" : "text-warning-foreground")}>
          {stopLabel}
        </span>
      ) : null}
      {hasCopy || onFork ? (
        <div
          className={cn(
            "flex items-center gap-0.5 transition-opacity hover:opacity-100 focus-within:opacity-100 group-hover/turn-footer:opacity-100 pointer-coarse:opacity-100",
            isLast ? "opacity-75" : "opacity-60",
          )}
        >
          {hasCopy ? <CopyAnswerButton answerText={answerText!} /> : null}
          {onFork ? (
            <Tip label={forkText}>
              <Button size="icon-xs" variant="ghost-muted" aria-label={forkText} onClick={onFork}>
                <GitForkIcon className="size-3.5" />
              </Button>
            </Tip>
          ) : null}
        </div>
      ) : null}
      {meta ? (
        duration && tokens ? (
          <Tip label={tokens}>
            <span className="cursor-default select-none">{duration}</span>
          </Tip>
        ) : (
          <span className="select-none">{meta}</span>
        )
      ) : null}
    </div>
  );
});
