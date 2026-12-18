import { AlertTriangleIcon, AppWindowIcon, InfoIcon, FileIcon, ImagePlusIcon, PlusIcon, PuzzleIcon, SlashIcon, SlidersHorizontalIcon, SparklesIcon, XIcon } from "lucide-react";
import { Fragment, type ReactNode, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { client } from "~/api/client";
import { uploadLocalAttachment } from "~/api/ws";
import type { AgentInfo, ConfigOption, ContentBlock, MentionKind, MentionTarget, QueuedMessage, SlashCommand, ThreadUsage } from "~/api/types";
import { useT } from "~/i18n";
import { includeAttachmentReferences } from "~/lib/attachmentReferences";
import { extractContextTerms } from "~/lib/audioRecorder";
import { basename, formatTokens } from "~/lib/format";
import { getDesktopChrome, listenFileDrops, pickSystemFiles } from "~/lib/desktopChrome";
import { sendsMessage } from "~/lib/keyboard";
import { insertBlock } from "~/lib/quote";
import { cn } from "~/lib/utils";
import { usePrefs } from "~/state/prefs";
import { type DraftAttachmentData, actions, emptyDraft, nextAttachmentId, useStore } from "~/state/store";
import { errorMessage, toast } from "~/state/toast";
import { Menu, MenuItem, MenuItemHint, MenuPopup, MenuTrigger, Popover, PopoverPopup, PopoverTrigger, Tip } from "../ui/overlay";
import { Spinner } from "../ui/primitives";
import { OptionPicker, composerControlClass, isDangerChoice } from "./OptionPicker";
import { RateLimitBadge, type UsageTone, rateLimitSource, usageChipClass, usageValueClass } from "./RateLimits";
import { type TranscriptSpan, VoiceButton } from "./VoiceButton";
import { useComposerFit } from "./composerFit";
import { unlistedCommand } from "./slashCommand";

/** `@` offers files and the agent's own mention targets, such as Codex skills. */
type Trigger = { kind: "mention" | "command"; query: string; start: number; end: number };

function findTrigger(text: string, caret: number): Trigger | null {
  const before = text.slice(0, caret);
  const command = /^\/(\S*)$/.exec(before);
  if (command) return { kind: "command", query: command[1]!, start: 0, end: caret };
  const mention = /(^|\s)@([^\s@]*)$/.exec(before);
  if (mention) return { kind: "mention", query: mention[2]!, start: caret - mention[2]!.length - 1, end: caret };
  return null;
}

/** Whether a path still matches the query, so results of an earlier query never offer a wrong row. */
function stillMatches(path: string, query: string) {
  const lower = path.toLowerCase().replaceAll("\\", "/");
  let position = 0;
  for (const char of query.toLowerCase().replaceAll("\\", "/")) {
    position = lower.indexOf(char, position);
    if (position < 0) return false;
    position += char.length;
  }
  return true;
}

type Suggestion = { key: string; kind: "command" | "file" | MentionKind; label: string; detail: string; insert: string; path?: string };

const targetCache = new Map<string, { at: number; targets: Promise<MentionTarget[]> }>();

function mentionTargets(agentId: string, cwd: string): Promise<MentionTarget[]> {
  const key = `${agentId}\n${cwd}`;
  for (const [entry, value] of targetCache) if (Date.now() - value.at >= 30_000) targetCache.delete(entry);
  const cached = targetCache.get(key);
  if (cached) return cached.targets;
  const targets: Promise<MentionTarget[]> = client()
    .request("agents.mentions", { agentId, cwd })
    .then((result) => result.targets)
    .catch(() => {
      if (targetCache.get(key)?.targets === targets) targetCache.delete(key);
      return [];
    });
  targetCache.set(key, { at: Date.now(), targets });
  return targets;
}

function rankTargets(targets: MentionTarget[], query: string, limit: number) {
  return targets
    .map((target) => {
      const name = target.name.toLowerCase();
      const at = name.indexOf(query);
      return { target, rank: at < 0 ? -1 : at === 0 || name.includes(`:${query}`) ? 0 : 1 + at };
    })
    .filter((hit) => hit.rank >= 0)
    .sort((a, b) => a.rank - b.rank || a.target.name.localeCompare(b.target.name))
    .slice(0, limit)
    .map((hit) => hit.target);
}

const MAX_DRAFT_FILES = 8;
const uploadedFiles = new WeakMap<File, string>();

const IMAGE_NAME = /\.(png|jpe?g|gif|webp)$/i;

function isImageFile(file: File) {
  return file.type.startsWith("image/") || (file.type === "" && IMAGE_NAME.test(file.name));
}

function readImage(file: File): Promise<Extract<DraftAttachmentData, { kind: "image" }>> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onerror = () => reject(reader.error);
    reader.onload = () => {
      const result = String(reader.result);
      const inferred = /^data:(image\/[\w.+-]+)/.exec(result)?.[1];
      resolve({ kind: "image", mimeType: file.type || inferred || "image/png", data: result.slice(result.indexOf(",") + 1), url: result });
    };
    reader.readAsDataURL(file);
  });
}

/** Orders composer options into fixed canonical slots across every agent:
 * model -> thinking level -> primary mode -> approval policy -> active danger. Remaining options go to overflow. */
function dangerActive(option: ConfigOption) {
  return option.choices.some((choice) => choice.value === option.currentValue && isDangerChoice(option, choice));
}

export function partitionOptions(options: ConfigOption[]) {
  const selectable = options.filter((option) => option.choices.length > 0);
  const primary: ConfigOption[] = [];
  const seen = new Set<string>();
  const push = (option: ConfigOption | undefined) => {
    if (!option || seen.has(option.id)) return;
    seen.add(option.id);
    primary.push(option);
  };
  const modes = selectable.filter((option) => option.category === "mode");
  const primaryMode = modes.find((option) => /permission|sandbox/i.test(option.id)) ?? modes[0];
  const approvalMode = modes.find((option) => option.id === "approvalPolicy" && option.id !== primaryMode?.id);

  push(selectable.find((option) => option.category === "model"));
  push(selectable.find((option) => option.category === "thought_level"));
  push(primaryMode);
  push(approvalMode);
  for (const option of selectable) {
    if (dangerActive(option)) push(option);
  }

  const remaining = selectable.filter((option) => !seen.has(option.id));
  return {
    primary,
    extra: [
      ...remaining.filter((option) => option.category === "mode"),
      ...remaining.filter((option) => option.category !== "mode"),
    ],
  };
}

/** Mounted composers by draft key; the newest one for a key takes inserted blocks. */
const blockInserters = new Map<string, ((block: string) => void)[]>();

/** Puts a block such as a quote into a composer at its caret and focuses it, or at the end of the
 * stored draft when that composer is not on screen. */
export function insertComposerBlock(draftKey: string, block: string) {
  const insert = blockInserters.get(draftKey)?.at(-1);
  if (insert) {
    insert(block);
    return;
  }
  actions.updateDraft(draftKey, (current) => ({
    ...current,
    text: insertBlock(current.text, current.text.length, current.text.length, block).text,
  }));
}

/** Appends a `@path` file mention to a thread composer and focuses it. */
export function mentionComposerPath(draftKey: string, path: string) {
  actions.updateDraft(draftKey, (current) => {
    const separator = current.text === "" || /\s$/.test(current.text) ? "" : " ";
    return {
      ...current,
      text: `${current.text}${separator}@${path} `,
      mentioned: current.mentioned.includes(path) ? current.mentioned : [...current.mentioned, path],
    };
  });
  requestAnimationFrame(() => {
    const area = document.querySelector<HTMLTextAreaElement>(`textarea[data-composer="${CSS.escape(draftKey)}"]`);
    if (area && !area.disabled) {
      area.focus();
      area.setSelectionRange(area.value.length, area.value.length);
    }
  });
}

export interface ComposerProps {
  draftKey: string;
  agentName: string;
  cwd: string | null;
  options: ConfigOption[];
  defaultOptions?: Record<string, string>;
  commands: SlashCommand[];
  onOptionChange: (optionId: string, value: string) => void;
  onSubmit: (content: ContentBlock[]) => Promise<void>;
  onStop?: () => void;
  queue?: QueuedMessage[];
  onCancelQueued?: (queueId: string) => void;
  running?: boolean;
  backgroundRunning?: boolean;
  stopPending?: boolean;
  midTurnInput?: boolean;
  imageInput: boolean;
  readOnly?: boolean;
  sendBlocked?: string | null;
  placeholder: string;
  leading?: ReactNode;
  below?: ReactNode;
  usage?: ThreadUsage | null;
  /** Supplies the stored rate-limit snapshot and routing provider when the thread has no live data. */
  agent?: AgentInfo | null;
  autoFocus?: boolean;
}

export function Composer(props: ComposerProps) {
  const t = useT();
  const { text: draft, attachments, mentioned } = useStore((s) => s.drafts[props.draftKey] ?? emptyDraft);
  const canUploadLocalFiles = useStore((s) => s.app?.remoteClient === false);
  const [trigger, setTrigger] = useState<Trigger | null>(null);
  const [highlightKey, setHighlightKey] = useState<string | null>(null);
  const [files, setFiles] = useState<{ cwd: string; paths: string[] }>({ cwd: "", paths: [] });
  const fileRequest = useRef(0);
  const [targets, setTargets] = useState<{ key: string; list: MentionTarget[] }>({ key: "", list: [] });
  const [sending, setSending] = useState(false);
  const [dragging, setDragging] = useState(false);
  const textareaRef = useRef<HTMLTextAreaElement>(null);
  const fileInputRef = useRef<HTMLInputElement>(null);
  const caretRef = useRef<{ draftKey: string; start: number; end: number } | null>(null);

  const setDraft = (text: string) => actions.updateDraft(props.draftKey, (current) => ({ ...current, text }));
  const appendAttachments = (entries: DraftAttachmentData[]) => {
    if (!entries.length) return;
    const added = entries.map((entry) => ({ ...entry, id: nextAttachmentId() }));
    actions.updateDraft(props.draftKey, (current) => ({ ...current, attachments: [...current.attachments, ...added] }));
  };

  useEffect(() => {
    caretRef.current = null;
  }, [props.draftKey]);

  /** The live selection while the box has focus, else the one it had last, else the end. */
  const caretIn = (current: string) => {
    const area = textareaRef.current;
    if (area && document.activeElement === area) return { start: area.selectionStart, end: area.selectionEnd };
    const remembered = caretRef.current?.draftKey === props.draftKey ? caretRef.current : null;
    const start = Math.min(current.length, remembered?.start ?? current.length);
    return { start, end: Math.min(current.length, Math.max(start, remembered?.end ?? start)) };
  };

  const insertBlockAtCaret = (block: string) => {
    const current = useStore.getState().drafts[props.draftKey]?.text ?? "";
    const { start, end } = caretIn(current);
    const { text, caret } = insertBlock(current, start, end, block);
    setDraft(text);
    caretRef.current = { draftKey: props.draftKey, start: caret, end: caret };
    const area = textareaRef.current;
    if (!area || area.disabled) return;
    area.focus({ preventScroll: true });
    requestAnimationFrame(() => {
      if (document.activeElement === area) area.setSelectionRange(caret, caret);
    });
  };
  const insertBlockRef = useRef(insertBlockAtCaret);
  insertBlockRef.current = insertBlockAtCaret;

  useEffect(() => {
    const key = props.draftKey;
    const insert = (block: string) => insertBlockRef.current(block);
    blockInserters.set(key, [...(blockInserters.get(key) ?? []), insert]);
    return () => {
      const rest = (blockInserters.get(key) ?? []).filter((entry) => entry !== insert);
      if (rest.length) blockInserters.set(key, rest);
      else blockInserters.delete(key);
    };
  }, [props.draftKey]);

  const voiceContextTerms = useMemo(
    () => extractContextTerms(props.cwd, props.agentName),
    [props.cwd, props.agentName],
  );

  const insertTranscript = (spoken: string, previous?: TranscriptSpan): TranscriptSpan | null => {
    const current = useStore.getState().drafts[props.draftKey]?.text ?? "";
    if (previous) {
      if (current.slice(previous.start, previous.start + previous.text.length) !== previous.text) {
        return null;
      }
      const next = current.slice(0, previous.start) + spoken + current.slice(previous.start + previous.text.length);
      setDraft(next);
      const caret = previous.start + spoken.length;
      caretRef.current = { draftKey: props.draftKey, start: caret, end: caret };
      requestAnimationFrame(() => {
        if (textareaRef.current && document.activeElement === textareaRef.current) {
          textareaRef.current.setSelectionRange(caret, caret);
        }
      });
      return { start: previous.start, text: spoken };
    }
    const { start, end } = caretIn(current);
    const before = current.slice(0, start);
    const after = current.slice(end);
    const needLeadSpace = before.length > 0 && /[A-Za-z0-9.,!?;:]$/.test(before) && /^[A-Za-z0-9]/.test(spoken);
    const needTrailSpace = after.length > 0 && /[A-Za-z0-9]$/.test(spoken) && /^[A-Za-z0-9]/.test(after);
    const inserted = `${needLeadSpace ? " " : ""}${spoken}${needTrailSpace ? " " : ""}`;
    const next = before + inserted + after;
    setDraft(next);
    const caret = start + inserted.length;
    caretRef.current = { draftKey: props.draftKey, start: caret, end: caret };
    requestAnimationFrame(() => {
      if (textareaRef.current && document.activeElement === textareaRef.current) {
        textareaRef.current.setSelectionRange(caret, caret);
      }
    });
    return { start: start + (needLeadSpace ? 1 : 0), text: spoken };
  };

  useLayoutEffect(() => {
    const area = textareaRef.current;
    if (!area) return;
    const parent = area.parentElement;
    const prevMin = parent?.style.minHeight ?? "";
    if (parent && parent.offsetHeight > 0) parent.style.minHeight = `${parent.offsetHeight}px`;
    area.style.height = "0px";
    area.style.height = `${area.scrollHeight}px`;
    if (parent) parent.style.minHeight = prevMin;
  }, [draft]);

  useEffect(() => {
    const idle = !document.activeElement || document.activeElement === document.body;
    if (props.autoFocus && idle && matchMedia("(pointer: fine)").matches) textareaRef.current?.focus();
  }, [props.autoFocus, props.draftKey]);

  useEffect(() => {
    if (trigger?.kind !== "mention" || !props.cwd) return;
    const cwd = props.cwd;
    const handle = setTimeout(() => {
      const request = ++fileRequest.current;
      client()
        .request("fs.find", { cwd, query: trigger.query, limit: 30 })
        .then((result) => result.paths)
        .catch((): string[] => [])
        .then((paths) => {
          if (fileRequest.current === request) setFiles({ cwd, paths });
        });
    }, 80);
    return () => clearTimeout(handle);
  }, [trigger?.kind, trigger?.query, props.cwd]);

  const agentId = props.agent?.id ?? null;
  const canTarget = !!agentId && !!props.agent?.capabilities.mentionTargets && !!props.cwd && !props.readOnly;
  const targetKey = canTarget ? `${agentId}\n${props.cwd}` : "";
  const targetsOpen = canTarget && trigger?.kind === "mention";
  useEffect(() => {
    if (!targetsOpen || !agentId || !props.cwd) return;
    let current = true;
    const key = `${agentId}\n${props.cwd}`;
    void mentionTargets(agentId, props.cwd).then((list) => {
      if (current) setTargets({ key, list });
    });
    return () => {
      current = false;
    };
  }, [targetsOpen, agentId, props.cwd]);

  const suggestions = useMemo((): Suggestion[] => {
    if (!trigger) return [];
    if (trigger.kind === "command") {
      const query = trigger.query.toLowerCase();
      return props.commands
        .filter((command) => command.name.toLowerCase().includes(query))
        .map((command) => ({
          key: `command:${command.name}`,
          kind: "command",
          label: `/${command.name}`,
          detail: command.description ?? command.inputHint ?? "",
          insert: `/${command.name} `,
        }));
    }
    const query = trigger.query.toLowerCase();
    const available = targets.key === targetKey ? targets.list : [];
    const skills = rankTargets(available, query, query ? 30 : 6).map(
      (target): Suggestion => ({
        key: `${target.kind}:${target.insert}`,
        kind: target.kind,
        label: target.name,
        detail: target.description ?? "",
        insert: `${target.insert} `,
      }),
    );
    const mentionOrder: Record<MentionKind, number> = { skill: 0, plugin: 1, app: 2 };
    return [
      ...skills.sort((a, b) => mentionOrder[a.kind as MentionKind] - mentionOrder[b.kind as MentionKind]),
      ...(files.cwd === props.cwd ? files.paths.filter((path) => stillMatches(path, trigger.query)) : []).map(
        (path): Suggestion => ({ key: `file:${path}`, kind: "file", label: basename(path), detail: path, insert: `@${path} `, path }),
      ),
    ];
  }, [trigger, props.commands, files, props.cwd, targets, targetKey]);
  const highlight = Math.max(0, suggestions.findIndex((suggestion) => suggestion.key === highlightKey));

  const listRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    listRef.current?.querySelector('[aria-selected="true"]')?.scrollIntoView({ block: "nearest" });
  }, [highlight, suggestions]);

  const updateTrigger = (text: string, caret: number) => {
    const next = findTrigger(text, caret);
    setTrigger(next);
    if (next?.kind !== trigger?.kind || next?.query !== trigger?.query) setHighlightKey(null);
  };

  const accept = (index: number) => {
    const choice = suggestions[index];
    if (!trigger || !choice) return;
    const next = draft.slice(0, trigger.start) + choice.insert + draft.slice(trigger.end);
    const path = choice.path;
    actions.updateDraft(props.draftKey, (current) => ({
      ...current,
      text: next,
      mentioned: path && !current.mentioned.includes(path) ? [...current.mentioned, path] : current.mentioned,
    }));
    setTrigger(null);
    const caret = trigger.start + choice.insert.length;
    requestAnimationFrame(() => {
      textareaRef.current?.focus();
      textareaRef.current?.setSelectionRange(caret, caret);
    });
  };

  const openTrigger = (next: string, caret: number) => {
    setDraft(next);
    setTrigger(findTrigger(next, caret));
    setHighlightKey(null);
    requestAnimationFrame(() => {
      textareaRef.current?.focus();
      textareaRef.current?.setSelectionRange(caret, caret);
    });
  };

  const startMention = () => {
    const area = textareaRef.current;
    const start = area ? area.selectionStart : draft.length;
    const end = area ? area.selectionEnd : draft.length;
    const before = draft.slice(0, start);
    const insert = before.length > 0 && !/\s$/.test(before) ? " @" : "@";
    openTrigger(before + insert + draft.slice(end), start + insert.length);
  };

  const startCommand = () => {
    const existing = /^\/\S*/.exec(draft)?.[0];
    if (existing) openTrigger(draft, existing.length);
    else openTrigger(`/${draft}`, 1);
  };

  const mentionPaths = (paths: string[]) => {
    if (paths.length === 0) return;
    actions.updateDraft(props.draftKey, (current) => {
      const separator = current.text === "" || /\s$/.test(current.text) ? "" : " ";
      return {
        ...current,
        text: `${current.text}${separator}${paths.map((path) => `@${path}`).join(" ")} `,
        mentioned: [...new Set([...current.mentioned, ...paths])],
      };
    });
    requestAnimationFrame(() => textareaRef.current?.focus());
  };

  const addPaths = async (paths: string[]) => {
    const images = props.imageInput ? paths.filter((path) => IMAGE_NAME.test(path)) : [];
    const read = await Promise.all(
      images.map((path) =>
        client()
          .request("workspace.readFile", { cwd: "", path })
          .then((result) => (result.content.kind === "image" ? { path, content: result.content } : null))
          .catch(() => null),
      ),
    );
    const inline = read.flatMap((entry) => (entry ? [entry] : []));
    appendAttachments(inline.map(({ content }) => ({
      kind: "image",
      mimeType: content.mimeType,
      data: content.base64,
      url: `data:${content.mimeType};base64,${content.base64}`,
    })));
    const inlined = new Set(inline.map((entry) => entry.path));
    mentionPaths(paths.filter((path) => !inlined.has(path)));
  };

  const attach = () => {
    if (getDesktopChrome().chrome === "web") {
      fileInputRef.current?.click();
      return;
    }
    void pickSystemFiles().then((paths) => addPaths(paths));
  };

  const addPathsRef = useRef(addPaths);
  addPathsRef.current = addPaths;
  useEffect(() => {
    if (props.readOnly) return;
    return (
      listenFileDrops((event) => {
        if (event.kind === "drop") {
          setDragging(false);
          void addPathsRef.current(event.paths);
        } else {
          setDragging(event.kind === "over");
        }
      }) ?? undefined
    );
  }, [props.readOnly]);

  const addFiles = async (list: FileList | File[]) => {
    if (props.readOnly) return;
    const all = [...list];
    const images = props.imageInput ? all.filter(isImageFile) : [];
    const local = all.filter((file) => !images.includes(file));
    if (local.length && !canUploadLocalFiles) {
      toast.info(t(!props.imageInput && local.some(isImageFile) ? "composer.noImages" : "composer.filesNeedDesktop", { agent: props.agentName }));
    }
    if (canUploadLocalFiles && local.length) {
      const previous = useStore.getState().drafts[props.draftKey]?.attachments.filter((entry) => entry.kind === "file").length ?? 0;
      const available = Math.max(0, MAX_DRAFT_FILES - previous);
      const accepted = local.slice(0, available);
      if (accepted.length !== local.length) toast.info(t("composer.localFileLimit"));
      appendAttachments(accepted.map((file) => ({ kind: "file", file })));
    }
    if (images.length) {
      try {
        appendAttachments(await Promise.all(images.map(readImage)));
      } catch {
        toast.error(t("composer.attachFailed"));
      }
    }
  };

  const hasContent = draft.trim().length > 0 || attachments.length > 0;
  const canSend = hasContent && !props.readOnly && !props.sendBlocked && !sending;
  const unconfirmed = useStore((s) => !!s.unconfirmedDrafts[props.draftKey]);
  const draftNotice = useStore((s) => s.draftNotices[props.draftKey]);
  const unknownCommand = props.readOnly ? null : unlistedCommand(draft, props.commands, attachments.length);
  const completingCommand = trigger?.kind === "command" && suggestions.length > 0 &&
    !suggestions.some((item) => item.label.toLowerCase() === "/" + unknownCommand?.toLowerCase());

  const submit = async () => {
    if (!canSend) return;
    const text = draft;
    const content: ContentBlock[] = [];
    setSending(true);
    try {
      for (const attachment of attachments) {
        if (attachment.kind === "image") {
          content.push({ type: "image", mimeType: attachment.mimeType, data: attachment.data, uri: null });
        } else if (attachment.kind === "file") {
          const keep = attachments.flatMap((other) => {
            if (other.kind !== "file") return [];
            const path = uploadedFiles.get(other.file);
            return path ? [path] : [];
          });
          const path = uploadedFiles.get(attachment.file) ?? await uploadLocalAttachment(attachment.file, keep);
          uploadedFiles.set(attachment.file, path);
          content.push({ type: "file", path, name: attachment.file.name });
        } else {
          content.push({ type: "file", path: attachment.path, name: attachment.name });
        }
      }
      const attached = new Set(content.flatMap((block) => block.type === "file" ? [block.path] : []));
      const prompt = includeAttachmentReferences(text, attached);
      if (prompt.trim()) content.unshift({ type: "text", text: prompt });
      for (const path of mentioned) {
        if (!attached.has(path) && text.includes(`@${path}`)) content.push({ type: "file", path, name: basename(path) });
      }
      await props.onSubmit(content);
      actions.updateDraft(props.draftKey, (current) => {
        const keptAttachments = current.attachments.filter((attachment) => !attachments.includes(attachment));
        if (current.text === text) {
          if (caretRef.current?.draftKey === props.draftKey) {
            caretRef.current = { draftKey: props.draftKey, start: 0, end: 0 };
          }
          return { text: "", attachments: keptAttachments, mentioned: [] };
        }
        if (text && current.text.startsWith(text)) {
          const remainder = current.text.slice(text.length).replace(/^\s+/, "");
          const removed = current.text.length - remainder.length;
          if (caretRef.current?.draftKey === props.draftKey) {
            const start = Math.max(0, caretRef.current.start - removed);
            const end = Math.max(start, caretRef.current.end - removed);
            caretRef.current = { draftKey: props.draftKey, start, end };
          }
          return { text: remainder, attachments: keptAttachments, mentioned: [] };
        }
        return { text: current.text, attachments: keptAttachments, mentioned: current.mentioned };
      });
    } catch (error) {
      toast.error(errorMessage(error));
    } finally {
      setSending(false);
    }
  };

  const { primary, extra } = useMemo(() => partitionOptions(props.options), [props.options]);
  const slotsRef = useRef<HTMLDivElement>(null);
  const probeRef = useRef<HTMLDivElement>(null);
  const fit = useComposerFit(
    slotsRef,
    probeRef,
    primary.map((option) => ({ id: option.id, model: option.category === "model", danger: dangerActive(option) })),
    extra.length > 0,
  );
  const overflow = [...primary.filter((_, index) => fit.hidden.has(index)), ...extra];
  const overflowKey = overflow.map((option) => option.id).join("\n");
  const [moreOpen, setMoreOpen] = useState(false);
  useEffect(() => {
    // A setting that leaves the open menu, such as a mode switched to skip approvals, takes the
    // keyboard focus with it; the message box takes it over, as it does after the add menu.
    if (!moreOpen) return;
    const active = document.activeElement;
    if (overflow.length > 0 && active && active !== document.body) return;
    setMoreOpen(false);
    textareaRef.current?.focus();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [overflowKey]);
  const iconProbe = primary.find((option) => option.category !== "model") ?? primary[0];
  const showStop = !!(props.running || props.backgroundRunning) && !!props.onStop;
  const stopLabel = props.running ? t("composer.stop") : t("composer.stopBackground");
  const contextUsed = props.usage?.lastTurn?.contextUsed ?? props.usage?.lastTurn?.input ?? null;
  const contextWindow = props.usage?.lastTurn?.contextWindow ?? props.usage?.total?.contextWindow ?? null;
  const showContext = usePrefs((s) => s.composerShowContext);
  const showLimits = usePrefs((s) => s.composerShowLimits);
  const limits = useMemo(() => rateLimitSource(props.usage, props.agent), [props.usage, props.agent]);
  const contextVisible = showContext && !!contextUsed && contextUsed > 0 && !!contextWindow && contextWindow > 0;
  const limitsVisible = showLimits && limits.limits.length > 0;
  const canMention = Boolean(props.cwd) && !props.readOnly;
  const canCommand = props.commands.length > 0 && !props.readOnly;

  const queuedPreview = (content: ContentBlock[]) => {
    const text = content
      .map((block) => (block.type === "text" ? block.text : block.type === "image" ? `[${t("item.image")}]` : `@${block.name ?? block.path}`))
      .join(" ")
      .replace(/\s+/g, " ")
      .trim();
    return text || "…";
  };

  return (
    <div className="mx-auto w-full max-w-(--chat-content-max-width)">
      {unconfirmed && hasContent && !props.readOnly ? (
        <div
          role="alert"
          className="mb-1.5 flex flex-wrap items-center gap-2 rounded-lg border border-warning/40 bg-warning-surface/70 px-2.5 py-1.5 text-xs text-foreground"
        >
          <AlertTriangleIcon className="size-3.5 shrink-0 text-warning-foreground" />
          <span className="min-w-0 flex-1">{t("composer.deliveryUnknown")}</span>
          <button
            type="button"
            disabled={sending || !!props.sendBlocked}
            onClick={() => {
              actions.confirmVerbatimResend(props.draftKey);
              void submit();
            }}
            className="shrink-0 cursor-pointer rounded-md border border-border/80 bg-background/80 px-2 py-0.5 font-medium text-foreground transition-colors hover:bg-accent disabled:pointer-events-none disabled:opacity-50"
          >
            {t("composer.resendAnyway")}
          </button>
          <button
            type="button"
            aria-label={t("common.close")}
            onClick={() => actions.dismissUnconfirmedDraft(props.draftKey)}
            className="inline-flex size-4 shrink-0 cursor-pointer items-center justify-center rounded-sm text-muted-foreground hover:bg-accent hover:text-foreground"
          >
            <XIcon className="size-3" />
          </button>
        </div>
      ) : null}
      {unknownCommand && !completingCommand ? (
        <div role="status" className="mb-1.5 flex items-center gap-2 rounded-lg border border-border/70 bg-card/75 px-2.5 py-1 text-xs text-muted-foreground">
          <InfoIcon className="size-3.5 shrink-0" />
          <span className="min-w-0 flex-1 [overflow-wrap:anywhere]">
            {t("composer.unlistedCommand", { command: `/${unknownCommand}`, agent: props.agentName })}
          </span>
        </div>
      ) : null}
      {draftNotice && !props.readOnly ? (
        <div role="status" className="mb-1.5 flex items-center gap-2 rounded-lg border border-border/70 bg-card/75 px-2.5 py-1 text-xs text-muted-foreground">
          <InfoIcon className="size-3.5 shrink-0" />
          <span className="min-w-0 flex-1">{t(draftNotice === "notKept" ? "composer.draftNotKept" : "composer.draftImagesLost")}</span>
          <button
            type="button"
            aria-label={t("common.close")}
            onClick={() => actions.dismissDraftNotice(props.draftKey)}
            className="inline-flex size-4 shrink-0 cursor-pointer items-center justify-center rounded-sm text-muted-foreground hover:bg-accent hover:text-foreground"
          >
            <XIcon className="size-3" />
          </button>
        </div>
      ) : null}
      {props.queue && props.queue.length > 0 ? (
        <div className="mb-1.5 flex flex-col gap-1 px-1">
          {props.queue.map((entry) => (
            <div
              key={entry.id}
              className="flex items-center gap-2 rounded-lg border border-border/70 bg-card/75 px-2.5 py-1 text-xs text-muted-foreground"
            >
              <span className="shrink-0 font-medium text-foreground/80">{t("composer.queued")}</span>
              <span className="min-w-0 flex-1 truncate">{queuedPreview(entry.content)}</span>
              {props.onCancelQueued ? (
                <Tip label={t("composer.editQueued")}>
                  <button
                    type="button"
                    aria-label={t("composer.cancelQueued")}
                    onClick={() => props.onCancelQueued?.(entry.id)}
                    className="inline-flex size-4 shrink-0 cursor-pointer items-center justify-center rounded-sm text-muted-foreground hover:bg-accent hover:text-foreground"
                  >
                    <XIcon className="size-3" />
                  </button>
                </Tip>
              ) : null}
            </div>
          ))}
        </div>
      ) : null}
      <div
        className={cn(
          "@container relative isolate w-full rounded-2xl border border-(--composer-outline) bg-card/90 shadow-composer backdrop-blur-[var(--glass-blur)] transition-colors dark:bg-surface-raised/90 dark:shadow-[inset_0_1px_var(--composer-highlight),0_14px_32px_-18px_rgb(0_0_0/75%)]",
          dragging && "border-primary/60 ring-2 ring-primary/20",
        )}
        onDragOver={(event) => {
          if ([...event.dataTransfer.items].some((item) => item.kind === "file")) {
            event.preventDefault();
            setDragging(true);
          }
        }}
        onDragLeave={() => setDragging(false)}
        onDrop={(event) => {
          event.preventDefault();
          setDragging(false);
          void addFiles(event.dataTransfer.files);
        }}
      >
        {trigger && (suggestions.length > 0 || trigger.kind === "mention") ? (
          <div className="dropdown-glass absolute inset-x-0 bottom-full z-20 mb-2 overflow-hidden rounded-xl shadow-[0_16px_40px_-18px_rgb(0_0_0/55%)]">
            <div ref={listRef} className="max-h-64 overflow-y-auto p-1" role="listbox">
              {suggestions.length === 0 ? (
                <>
                  <div className="px-2 pt-1 pb-1 text-xs font-medium text-muted-foreground">{t("composer.files")}</div>
                  <div className="px-2 py-1.5 text-sm text-muted-foreground">{t("composer.noFiles")}</div>
                </>
              ) : (
                suggestions.map((suggestion, index) => (
                  <Fragment key={suggestion.key}>
                    {index === 0 || suggestions[index - 1]!.kind !== suggestion.kind ? (
                      <div role="presentation" className={cn("px-2 pb-1 text-xs font-medium text-muted-foreground", index === 0 ? "pt-1" : "pt-2")}>
                        {suggestion.kind === "command" ? t("composer.commands") : suggestion.kind === "skill" ? t("composer.skills") : suggestion.kind === "plugin" ? t("composer.plugins") : suggestion.kind === "app" ? t("composer.apps") : t("composer.files")}
                      </div>
                    ) : null}
                    <button
                      type="button"
                      role="option"
                      aria-selected={index === highlight}
                      onMouseDown={(event) => event.preventDefault()}
                      onMouseEnter={() => setHighlightKey(suggestion.key)}
                      onClick={() => accept(index)}
                      className={cn("flex w-full min-w-0 items-center gap-2 rounded-md px-2 py-1.5 text-left text-sm", index === highlight && "bg-accent")}
                    >
                      {suggestion.kind === "command" ? (
                        <SlashIcon className="size-3.5 shrink-0 text-muted-foreground" />
                      ) : suggestion.kind === "skill" ? (
                        <SparklesIcon className="size-3.5 shrink-0 text-muted-foreground" />
                      ) : suggestion.kind === "plugin" ? (
                        <PuzzleIcon className="size-3.5 shrink-0 text-muted-foreground" />
                      ) : suggestion.kind === "app" ? (
                        <AppWindowIcon className="size-3.5 shrink-0 text-muted-foreground" />
                      ) : (
                        <FileIcon className="size-3.5 shrink-0 text-muted-foreground" />
                      )}
                      <span className={cn("shrink-0 font-medium", suggestion.kind === "command" && "font-mono text-[13px]")}>{suggestion.label}</span>
                      <span className="min-w-0 truncate text-xs text-muted-foreground">{suggestion.detail}</span>
                    </button>
                  </Fragment>
                ))
              )}
            </div>
          </div>
        ) : null}
        {attachments.length > 0 ? (
          <div className="flex flex-wrap gap-2 px-3 pt-3">
            {attachments.map((attachment) => (
              <div key={attachment.id} className="group/attachment relative">
                {attachment.kind === "image" ? (
                  <button
                    type="button"
                    aria-label={t("image.expand")}
                    onClick={() => actions.openLightbox({ src: attachment.url, alt: t("item.image") })}
                    className="block cursor-zoom-in rounded-lg outline-none focus-visible:ring-2 focus-visible:ring-ring"
                  >
                    <img src={attachment.url} alt="" className="size-14 rounded-lg border object-cover" />
                  </button>
                ) : (
                  <span title={attachment.kind === "file" ? attachment.file.name : attachment.name} className="flex max-w-56 items-center gap-2 rounded-lg border px-3 py-2 text-xs">
                    <FileIcon className="size-4 shrink-0" />
                    <span className="truncate">{attachment.kind === "file" ? attachment.file.name : attachment.name}</span>
                  </span>
                )}
                <button
                  type="button"
                  aria-label={t("composer.removeAttachment")}
                  onClick={() => actions.updateDraft(props.draftKey, (current) => ({
                    ...current,
                    attachments: current.attachments.filter((item) => item.id !== attachment.id),
                  }))}
                  className="absolute -top-1.5 -right-1.5 flex size-5 items-center justify-center rounded-full border bg-popover text-muted-foreground shadow-sm hover:text-foreground"
                >
                  <XIcon className="size-3" />
                </button>
              </div>
            ))}
          </div>
        ) : null}
        <textarea
          ref={textareaRef}
          data-composer={props.draftKey}
          value={draft}
          rows={1}
          disabled={props.readOnly}
          placeholder={props.placeholder}
          onChange={(event) => {
            caretRef.current = {
              draftKey: props.draftKey,
              start: event.target.selectionStart,
              end: event.target.selectionEnd,
            };
            setDraft(event.target.value);
            updateTrigger(event.target.value, event.target.selectionStart);
          }}
          onSelect={(event) => {
            if (document.activeElement === event.currentTarget) {
              caretRef.current = {
                draftKey: props.draftKey,
                start: event.currentTarget.selectionStart,
                end: event.currentTarget.selectionEnd,
              };
            }
            updateTrigger(event.currentTarget.value, event.currentTarget.selectionStart);
          }}
          onBlur={(event) => {
            caretRef.current = {
              draftKey: props.draftKey,
              start: event.currentTarget.selectionStart,
              end: event.currentTarget.selectionEnd,
            };
            setTimeout(() => setTrigger(null), 120);
          }}
          onPaste={(event) => {
            const data = event.clipboardData;
            const pasted = data.files.length > 0
              ? Array.from(data.files)
              : Array.from(data.items)
                  .map((item) => item.kind === "file" ? item.getAsFile() : null)
                  .filter((file): file is File => file !== null);
            if (!pasted.length) return;
            event.preventDefault();
            void addFiles(pasted);
          }}
          onKeyDown={(event) => {
            if (event.nativeEvent.isComposing || event.keyCode === 229) return;
            if (event.key === "Enter" && window.matchMedia("(pointer: coarse)").matches) return;
            if (trigger && suggestions.length > 0) {
              if (event.key === "ArrowDown" || event.key === "ArrowUp") {
                event.preventDefault();
                const delta = event.key === "ArrowDown" ? 1 : -1;
                setHighlightKey(suggestions[(highlight + delta + suggestions.length) % suggestions.length]!.key);
                return;
              }
              if (event.key === "Enter" || event.key === "Tab") {
                event.preventDefault();
                accept(highlight);
                return;
              }
            }
            if (event.key === "Escape" && trigger) {
              event.preventDefault();
              setTrigger(null);
              return;
            }
            if (sendsMessage(event, usePrefs.getState().sendKey, draft)) {
              event.preventDefault();
              void submit();
            }
          }}
          className="block max-h-[calc(var(--verre-viewport-height,100dvh)*0.4)] min-h-[3.25rem] w-full resize-none bg-transparent px-4 pt-3.5 pb-1 text-base leading-relaxed text-foreground outline-none placeholder:text-placeholder disabled:cursor-not-allowed sm:text-sm"
        />
        <div className="flex items-end gap-1.5 px-2 pt-1 pb-2">
          <div className="flex min-w-0 flex-1 items-center gap-x-0.5">
            <Menu>
              <Tip label={t("composer.add")}>
                <MenuTrigger disabled={props.readOnly} className={cn(composerControlClass, "px-1.5")} aria-label={t("composer.add")}>
                  <PlusIcon />
                </MenuTrigger>
              </Tip>
              <MenuPopup side="top" align="start" className="w-56" finalFocus={textareaRef}>
                <MenuItem disabled={props.readOnly} onClick={attach}>
                  <ImagePlusIcon />
                  <span className="flex min-w-0 flex-col">
                    <span className="truncate">{t("composer.attach")}</span>
                    {!props.imageInput && !canUploadLocalFiles ? <MenuItemHint>{t("composer.noImages", { agent: props.agentName })}</MenuItemHint> : null}
                  </span>
                </MenuItem>
                {canMention ? (
                  <MenuItem onClick={startMention}>
                    <FileIcon />
                    <span className="min-w-0 flex-1 truncate">{t("composer.mentionFile")}</span>
                    <kbd className="font-mono text-xs text-muted-foreground">@</kbd>
                  </MenuItem>
                ) : null}
                {canCommand ? (
                  <MenuItem onClick={startCommand}>
                    <SlashIcon />
                    <span className="min-w-0 flex-1 truncate">{t("composer.slashCommand")}</span>
                    <kbd className="font-mono text-xs text-muted-foreground">/</kbd>
                  </MenuItem>
                ) : null}
              </MenuPopup>
            </Menu>
            {props.leading}
            <div ref={slotsRef} className={cn("flex min-w-0 flex-1 items-center gap-x-0.5", fit.wrap && "flex-wrap gap-y-1")}>
              {primary.map((option, index) =>
                fit.hidden.has(index) ? null : (
                  <OptionPicker
                    key={option.id}
                    option={option}
                    defaultValue={props.defaultOptions?.[option.id]}
                    iconOnly={fit.iconOnly.has(index)}
                    disabled={props.readOnly}
                    onChange={(value) => props.onOptionChange(option.id, value)}
                  />
                ),
              )}
              {overflow.length > 0 ? (
                <Popover open={moreOpen} onOpenChange={setMoreOpen}>
                  <Tip label={t("composer.moreOptions")}>
                    <PopoverTrigger disabled={props.readOnly} className={cn(composerControlClass, "px-1.5")} aria-label={t("composer.moreOptions")}>
                      <SlidersHorizontalIcon />
                    </PopoverTrigger>
                  </Tip>
                  <PopoverPopup side="top" align="start" className="w-80 p-1.5">
                    {overflow.map((option) => (
                      <div key={option.id} className="flex min-w-0 items-center justify-between gap-3 rounded-md ps-2">
                        <span className="min-w-0 truncate text-sm text-muted-foreground" title={option.description ?? option.name}>
                          {option.name}
                        </span>
                        <OptionPicker
                          option={option}
                          defaultValue={props.defaultOptions?.[option.id]}
                          disabled={props.readOnly}
                          onChange={(value) => props.onOptionChange(option.id, value)}
                        />
                      </div>
                    ))}
                  </PopoverPopup>
                </Popover>
              ) : null}
            </div>
            <div ref={probeRef} aria-hidden inert className="pointer-events-none invisible absolute top-0 left-0 flex w-max items-center">
              {primary.map((option) => (
                <span key={option.id} data-probe="option" className="flex">
                  <OptionPicker option={option} defaultValue={props.defaultOptions?.[option.id]} disabled onChange={() => undefined} />
                </span>
              ))}
              {iconProbe ? (
                <span data-probe="icon" className="flex">
                  <OptionPicker option={iconProbe} iconOnly disabled onChange={() => undefined} />
                </span>
              ) : null}
              <span data-probe="more" className={cn(composerControlClass, "px-1.5")}>
                <SlidersHorizontalIcon />
              </span>
            </div>
          </div>
          <input
            ref={fileInputRef}
            type="file"
            multiple
            hidden
            onChange={(event) => {
              if (event.target.files) void addFiles(event.target.files);
              event.target.value = "";
            }}
          />
          <div className="flex shrink-0 items-center gap-1.5">
            {!props.readOnly && window.isSecureContext ? (
              <VoiceButton disabled={sending} contextTerms={voiceContextTerms} onTranscript={insertTranscript} />
            ) : null}
            {showStop ? (
              <Tip label={stopLabel}>
                <button
                  type="button"
                  aria-label={stopLabel}
                  disabled={props.stopPending}
                  onClick={props.onStop}
                  className="flex size-9 shrink-0 cursor-pointer items-center justify-center rounded-full bg-destructive/90 text-white shadow-xs shadow-destructive/24 inset-shadow-[0_1px_rgb(255_255_255/16%)] transition-colors hover:bg-destructive sm:size-8"
                >
                  {stopIcon}
                </button>
              </Tip>
            ) : null}
            {!showStop || !props.running || hasContent ? (
              <Tip label={props.sendBlocked ?? (props.running ? (props.midTurnInput ? t("composer.steer") : t("composer.queue")) : t("composer.send"))}>
                <button
                  type="button"
                  aria-label={t("composer.send")}
                  disabled={!canSend}
                  onClick={() => void submit()}
                  className="relative flex size-9 shrink-0 items-center justify-center rounded-full bg-message-action text-message-action-foreground shadow-xs shadow-message-action/24 transition-all duration-150 enabled:cursor-pointer enabled:inset-shadow-[0_1px_rgb(255_255_255/16%)] enabled:hover:scale-105 enabled:hover:bg-message-action-hover disabled:bg-foreground/12 disabled:text-muted-foreground disabled:shadow-none sm:size-8"
                >
                  {sending ? (
                    <Spinner className="size-3.5" />
                  ) : (
                    <svg width="14" height="14" viewBox="0 0 14 14" fill="none" aria-hidden="true">
                      <path d="M7 11.5V2.5M7 2.5L3 6.5M7 2.5L11 6.5" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" />
                    </svg>
                  )}
                </button>
              </Tip>
            ) : null}
          </div>
        </div>
      </div>
      {props.below || contextVisible || limitsVisible ? (
        <div className="flex flex-wrap items-center justify-between gap-x-3 gap-y-1 px-1 pt-1.5 text-muted-foreground">
          <div className="flex min-w-0 items-center gap-1">{props.below}</div>
          {contextVisible || limitsVisible ? (
            <div className="ms-auto flex min-w-0 items-center gap-0.5">
              {contextVisible ? <ContextMeter used={contextUsed!} window={contextWindow!} /> : null}
              {limitsVisible ? <RateLimitBadge source={limits} /> : null}
            </div>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}

const stopIcon = (
  <svg width="12" height="12" viewBox="0 0 12 12" fill="currentColor" aria-hidden="true">
    <rect x="2" y="2" width="8" height="8" rx="1.5" />
  </svg>
);

function ContextMeter({ used, window }: { used: number; window: number }) {
  const t = useT();
  const ratio = Math.min(1, used / window);
  const percent = Math.round(ratio * 100);
  const tone: UsageTone = percent >= 90 ? "error" : percent >= 80 ? "warning" : null;
  const radius = 6;
  const circumference = 2 * Math.PI * radius;
  const summary = t("composer.contextUsed", { n: percent });
  const details = (
    <div className="flex flex-col gap-0.5">
      <span className="text-foreground">{summary}</span>
      <span className="text-muted-foreground tabular-nums">
        {t("composer.contextTokens", { used: formatTokens(used), window: formatTokens(window) })}
      </span>
    </div>
  );
  return (
    <Tip label={details}>
      <span role="img" tabIndex={0} aria-label={summary} className={usageChipClass}>
        <svg width="14" height="14" viewBox="0 0 16 16" aria-hidden className="shrink-0 -rotate-90">
          <circle cx="8" cy="8" r={radius} fill="none" strokeWidth="2.25" className="stroke-muted-foreground/30 dark:stroke-muted-foreground/20" />
          {ratio > 0 ? (
            <circle
              cx="8"
              cy="8"
              r={radius}
              fill="none"
              strokeWidth="2.25"
              strokeLinecap="round"
              strokeDasharray={circumference}
              strokeDashoffset={circumference * (1 - ratio)}
              className={tone === "error" ? "stroke-error" : tone === "warning" ? "stroke-warning" : "stroke-muted-foreground"}
            />
          ) : null}
        </svg>
        <span className="text-muted-foreground">{t("composer.contextShort")}</span>
        <span className={usageValueClass(tone)}>{percent}%</span>
      </span>
    </Tip>
  );
}
