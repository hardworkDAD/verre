import {
  ArchiveIcon,
  ArchiveRestoreIcon,
  ChevronRightIcon,
  CodeIcon,
  CopyIcon,
  CornerDownRightIcon,
  CornerLeftUpIcon,
  DownloadIcon,
  FileDiffIcon,
  FolderGit2Icon,
  FolderOpenIcon,
  GitBranchIcon,
  GitForkIcon,
  LockIcon,
  MoreHorizontalIcon,
  PencilIcon,
  PinIcon,
  PinOffIcon,
  ScrollTextIcon,
  SlidersHorizontalIcon,
  SquareArrowOutUpRightIcon,
  SquarePenIcon,
  SquareTerminalIcon,
  UnplugIcon,
} from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import type { ContentBlock, ThreadSummary } from "~/api/types";
import { useT } from "~/i18n";
import { basename, tildePath } from "~/lib/format";
import { copyThreadAsMarkdown, exportThreadAsMarkdown } from "~/lib/exportThread";
import { formatShortcut, useBinding } from "~/lib/keyboard";
import { cn, copyText } from "~/lib/utils";
import { type OpenThread, actions, canAskSide, useIsLocalDesktop, useStore } from "~/state/store";
import { rememberAgentOption, usePrefs } from "~/state/prefs";
import { errorMessage, toast } from "~/state/toast";
import { AgentIcon } from "../AgentIcon";
import { DeleteThreadDialog } from "../DeleteThreadDialog";
import { useEditedFiles } from "../drawer/ChangesPanel";
import { RightDrawer } from "../RightDrawer";
import { MobileSidebarButton } from "../Shell";
import { isQuickChatFolder, isScratchOrTempPath } from "../sidebar/Sidebar";
import { ThreadDeleteMenuItem, ThreadResumeMenuItem, toggleThreadArchive } from "../ThreadMenuActions";
import { Button } from "../ui/button";
import { Menu, MenuItem, MenuPopup, MenuSeparator, MenuTrigger, Tip } from "../ui/overlay";
import { Badge, Spinner } from "../ui/primitives";
import { useHeaderChromeClass, useWindowDragProps } from "../WindowChrome";
import { RpcFailure } from "~/api/protocol";
import { Composer } from "./Composer";
import { RequestItem } from "./Items";
import { SignInCard } from "./NewThread";
import { composerControlClass, prepare } from "./OptionPicker";
import { sourceLabel } from "./sourceLabel";
import { Timeline, isPendingRequest } from "./Timeline";

let expandChildrenOnLoad = new URLSearchParams(location.search).get("expand") === "children";

const MAX_AUTO_RETRIES = 2;

export function ThreadView({ threadId }: { threadId: string }) {
  const t = useT();
  const thread = useStore((s) => s.open[threadId]);
  const summary = useStore((s) => s.threads[threadId] ?? s.open[threadId]?.summary);
  const [failure, setFailure] = useState<unknown>(null);
  const [attempt, setAttempt] = useState(0);
  const [autoRetries, setAutoRetries] = useState(0);
  const agent = useStore((s) => s.agents.find((a) => a.id === (summary?.agentId ?? threadId.split(":")[0])));

  useEffect(() => {
    setAutoRetries(0);
  }, [threadId]);

  useEffect(() => {
    let active = true;
    setFailure(null);
    actions.retain(threadId);
    actions.openThread(threadId).catch((error: unknown) => {
      if (active) setFailure(error ?? true);
    });
    return () => {
      active = false;
      actions.release(threadId);
    };
  }, [threadId, attempt]);

  const disconnected = failure instanceof RpcFailure && failure.code === "disconnected";
  const retryExhausted = disconnected && autoRetries >= MAX_AUTO_RETRIES;
  const connection = useStore((s) => s.connection);
  useEffect(() => {
    if (!disconnected || connection !== "open") return;
    if (autoRetries < MAX_AUTO_RETRIES) {
      setAutoRetries((n) => n + 1);
      setAttempt((n) => n + 1);
    }
  }, [disconnected, connection, autoRetries]);

  useEffect(() => {
    if (thread) setAutoRetries(0);
  }, [thread]);

  useEffect(() => {
    if (retryExhausted) actions.clearResumedThread(threadId);
  }, [retryExhausted, threadId]);

  const firstChild = useStore((s) => {
    if (!expandChildrenOnLoad) return undefined;
    for (const item of s.open[threadId]?.items ?? []) if (item.type === "tool_call" && item.childThreadIds[0]) return item.childThreadIds[0];
    return undefined;
  });
  useEffect(() => {
    if (!firstChild || !expandChildrenOnLoad) return;
    expandChildrenOnLoad = false;
    actions.openChildDrawer(firstChild);
  }, [firstChild]);

  const retry = () => {
    setAutoRetries(0);
    setAttempt((n) => n + 1);
  };

  const leaveThread = () => {
    actions.navigate({ view: "empty" }, true);
    if (!window.matchMedia?.("(min-width: 48rem)").matches) {
      useStore.setState({ mobileSidebarOpen: true });
    }
  };

  return (
    <div className="flex min-h-0 min-w-0 flex-1">
      <div className="flex min-h-0 min-w-0 flex-1 flex-col">
        {summary ? <ThreadHeader thread={thread} threadId={threadId} /> : <BareHeader loading={!failure} />}
        {failure && !thread ? (
          <div className="flex flex-1 flex-col items-center justify-center gap-3 px-(--workspace-gutter) text-center text-sm text-muted-foreground">
            {needsAuth(failure) && agent ? (
              <SignInCard agent={agent} onDone={retry} />
            ) : disconnected && !retryExhausted ? (
              <span className="flex items-center gap-2">
                <Spinner className="size-3.5" />
                {t("thread.reconnecting")}
              </span>
            ) : retryExhausted ? (
              <>
                <span className="max-w-md">{t("thread.loadDisconnected")}</span>
                <div className="flex flex-wrap items-center justify-center gap-2">
                  <Button size="sm" variant="outline" onClick={retry}>
                    {t("common.retry")}
                  </Button>
                  <Button size="sm" variant="ghost" onClick={leaveThread}>
                    {t("thread.backToList")}
                  </Button>
                </div>
              </>
            ) : (
              <>
                <span>{t("thread.notFound")}</span>
                {failure instanceof RpcFailure ? <span className="max-w-lg text-center text-xs">{failure.message}</span> : null}
                <div className="flex flex-wrap items-center justify-center gap-2">
                  <Button size="sm" variant="outline" onClick={retry}>
                    {t("common.retry")}
                  </Button>
                  <Button size="sm" variant="ghost" onClick={leaveThread}>
                    {t("thread.backToList")}
                  </Button>
                </div>
              </>
            )}
          </div>
        ) : (
          <>
            <Timeline threadId={threadId} dockRequests isPrimary />
            <div className="shrink-0 px-(--workspace-gutter) pb-[calc(0.75rem+env(safe-area-inset-bottom))]">
              {thread ? (
                <>
                  <DockedRequests thread={thread} />
                  <ThreadComposer key={thread.summary.id} thread={thread} />
                </>
              ) : null}
            </div>
          </>
        )}
      </div>
      <RightDrawer threadId={threadId} />
    </div>
  );
}

/** Questions and approvals the agent is waiting on sit above the composer, outside the scroller,
 * so reading back through the thread never hides them. */
function DockedRequests({ thread }: { thread: OpenThread }) {
  const pending = useMemo(() => thread.items.filter(isPendingRequest), [thread.items]);
  const threadId = thread.summary.id;

  if (pending.length === 0) return null;
  return (
    <div className="mx-auto mb-2 flex max-h-[55vh] w-full max-w-(--chat-content-max-width) flex-col gap-2 overflow-y-auto">
      {pending.map((item) => (
        <div key={item.id} data-item-id={item.id} data-docked-request>
          <RequestItem item={item} threadId={threadId} />
        </div>
      ))}
    </div>
  );
}

function BareHeader({ loading }: { loading: boolean }) {
  const drag = useWindowDragProps();
  const chromeClass = useHeaderChromeClass("main");
  return (
    <header {...drag} className={cn("flex h-(--workspace-topbar-height) shrink-0 items-center gap-2 px-(--workspace-gutter)", chromeClass)}>
      <MobileSidebarButton />
      {loading ? <Spinner className="size-3.5 text-muted-foreground" /> : null}
    </header>
  );
}

function InlineTitle({ threadId, title, editing, onEditingChange }: { threadId: string; title: string; editing: boolean; onEditingChange: (editing: boolean) => void }) {
  const t = useT();
  const settled = useRef(false);
  useEffect(() => {
    if (editing) settled.current = false;
  }, [editing]);
  const finish = (value: string | null) => {
    if (settled.current) return;
    settled.current = true;
    const next = value?.trim();
    if (next && next !== title) void actions.updateThread(threadId, { title: next });
    onEditingChange(false);
  };
  if (editing) {
    return (
      <input
        autoFocus
        defaultValue={title}
        aria-label={t("thread.renameTitle")}
        data-no-drag
        onFocus={(event) => event.currentTarget.select()}
        onKeyDown={(event) => {
          if (event.key === "Enter") {
            event.preventDefault();
            finish(event.currentTarget.value);
          } else if (event.key === "Escape") {
            event.preventDefault();
            event.stopPropagation();
            finish(null);
          }
        }}
        onBlur={(event) => finish(event.currentTarget.value)}
        className="-mx-1 h-6 min-w-0 flex-1 rounded-sm bg-transparent px-1 text-sm font-medium text-foreground outline-none ring-2 ring-ring/40"
      />
    );
  }
  return (
    <h1
      data-no-drag
      onDoubleClick={() => onEditingChange(true)}
      title={t("thread.renameDblClick")}
      className="min-w-0 cursor-default truncate text-sm font-medium text-foreground select-none"
    >
      {title}
    </h1>
  );
}

function useChildren(threadId: string) {
  const threads = useStore((s) => s.threads);
  return useMemo(() => Object.values(threads).filter((thread) => thread.parent?.threadId === threadId), [threads, threadId]);
}

function SubSessionsPill({ summary }: { summary: ThreadSummary }) {
  const t = useT();
  const children = useChildren(summary.id);
  const drawer = useStore((s) => s.rightDrawer);
  const count = Math.max(summary.childCount, children.length);
  if (count === 0) return null;
  const active =
    (drawer?.kind === "children" && drawer.parentId === summary.id) ||
    (drawer?.kind === "child" && children.some((child) => child.id === drawer.threadId));
  const running = children.some((child) => child.status === "running" || child.status === "awaiting_input");
  return (
    <Tip label={t("thread.subSessions", { n: count })}>
      <Button
        size="xs"
        variant="ghost-muted"
        aria-pressed={active}
        className={cn("tabular-nums", active && "bg-accent text-foreground")}
        onClick={() => {
          if (active) actions.closeDrawer();
          else if (count === 1 && children.length === 1) actions.openChildDrawer(children[0]!.id, summary.id);
          else actions.openChildrenDrawer(summary.id);
        }}
      >
        {running ? <Spinner className="size-3 text-info-foreground" /> : <CornerDownRightIcon />}
        {count}
      </Button>
    </Tip>
  );
}

function ChangesPill({ threadId, cwd }: { threadId: string; cwd: string | null }) {
  const t = useT();
  const changesShortcut = formatShortcut(useBinding("changes"));
  const status = useStore((s) => (cwd ? s.gitStatus[cwd] : undefined));
  const edited = useEditedFiles(threadId);
  const active = useStore((s) => s.rightDrawer?.kind === "changes");
  const git = status?.isRepo ? status.files : [];
  const fromGit = git.length > 0;
  const count = fromGit ? git.length : edited.length;
  if (count === 0) return null;
  const additions = fromGit ? git.reduce((sum, file) => sum + (file.additions ?? 0), 0) : edited.reduce((sum, file) => sum + file.additions, 0);
  const deletions = fromGit ? git.reduce((sum, file) => sum + (file.deletions ?? 0), 0) : edited.reduce((sum, file) => sum + file.deletions, 0);
  return (
    <Tip label={changesShortcut ? `${t("changes.pill", { n: count })} · ${changesShortcut}` : t("changes.pill", { n: count })}>
      <Button
        size="xs"
        variant="ghost-muted"
        aria-pressed={active}
        className={cn("tabular-nums", active && "bg-accent text-foreground")}
        onClick={actions.toggleChangesDrawer}
      >
        <FileDiffIcon />
        <span>{count}</span>
        {additions + deletions > 0 ? (
          <span className="font-mono text-[11px] max-sm:hidden">
            <span className="text-diff-addition-foreground">+{additions}</span> <span className="text-diff-deletion-foreground">−{deletions}</span>
          </span>
        ) : null}
      </Button>
    </Tip>
  );
}

function OpenMenu({ cwd }: { cwd: string }) {
  const t = useT();
  return (
    <Menu>
      <Tip label={t("open.menu")}>
        <MenuTrigger render={<Button size="icon-sm" variant="ghost" aria-label={t("open.menu")} />}>
          <SquareArrowOutUpRightIcon />
        </MenuTrigger>
      </Tip>
      <MenuPopup align="end" className="w-52">
        <MenuItem onClick={() => void actions.openExternal(cwd, "editor")}>
          <CodeIcon />
          {t("open.editor")}
        </MenuItem>
        <MenuItem onClick={() => void actions.openExternal(cwd, "terminal")}>
          <SquareTerminalIcon />
          {t("open.terminal")}
        </MenuItem>
        <MenuItem onClick={() => void actions.openExternal(cwd, "folder")}>
          <FolderOpenIcon />
          {t("open.folder")}
        </MenuItem>
      </MenuPopup>
    </Menu>
  );
}

function ThreadHeader({ thread, threadId }: { thread: OpenThread | undefined; threadId: string }) {
  const t = useT();
  const rawLogShortcut = formatShortcut(useBinding("rawLog"));
  const summary = useStore((s) => s.threads[threadId] ?? s.open[threadId]?.summary)!;
  const agent = useStore((s) => s.agents.find((a) => a.id === summary.agentId));
  const home = useStore((s) => s.app?.homeDir);
  const app = useStore((s) => s.app);
  const projects = useStore((s) => s.projects);
  const parent = useStore((s) => (summary.parent ? s.threads[summary.parent.threadId] : undefined));
  const projectName = useStore((s) => {
    const cwd = summary.cwd?.replace(/[\\/]+$/, "").toLowerCase();
    return cwd ? s.projects.find((project) => project.path.replace(/[\\/]+$/, "").toLowerCase() === cwd)?.name : undefined;
  });
  const local = useIsLocalDesktop();
  const [editing, setEditing] = useState(false);
  const [deleting, setDeleting] = useState(false);
  const drag = useWindowDragProps();
  const chromeClass = useHeaderChromeClass("main");
  const cwd = summary.cwd?.trim() ? summary.cwd : null;
  const quickChat = isQuickChatFolder(cwd, projects, app);
  const branch = useStore((s) => (cwd && !quickChat ? s.gitStatus[cwd]?.branch : null));
  const worktrees = useStore((s) => (cwd && !quickChat ? s.worktrees[cwd] : undefined));
  const currentWorktree = worktrees?.isRepo ? worktrees.worktrees.find((w) => w.isCurrent && !w.isMain) : undefined;
  const idle = summary.status === "idle" || summary.status === "error";
  const modelOption = thread?.options.find((option) => option.category === "model");
  const model = (modelOption && prepare(modelOption).find((choice) => choice.value === modelOption.currentValue)?.label) ?? summary.model;
  const source = summary.source !== "verre" ? t("thread.from", { source: sourceLabel(summary, agent?.name, t) }) : null;
  const projectLabel = cwd ? (quickChat ? t("sidebar.quickChats") : (projectName ?? basename(cwd))) : null;

  useEffect(() => {
    if (cwd && !quickChat && idle) {
      void actions.refreshGitStatus(cwd);
      void actions.refreshWorktrees(cwd);
    }
  }, [cwd, quickChat, idle]);

  const where = (
    <span className="flex flex-col gap-0.5 text-xs">
      <span className="flex items-center gap-1.5 font-medium">
        <span>{agent?.name ?? summary.agentId}</span>
        {model ? <span className="text-muted-foreground">· {model}</span> : null}
      </span>
      {branch ? (
        <span className="flex items-center gap-1 text-muted-foreground">
          <GitBranchIcon className="size-3 shrink-0" />
          <span className="font-mono text-[11px]">{branch}</span>
          {currentWorktree ? <span>· {t("worktree.badge")}</span> : null}
        </span>
      ) : null}
      {currentWorktree && worktrees ? (
        <span className="flex items-center gap-1 text-muted-foreground">
          <FolderGit2Icon className="size-3 shrink-0" />
          <span>{t("worktree.mainRepo", { path: tildePath(worktrees.mainRoot, home) })}</span>
        </span>
      ) : null}
      {cwd ? <span className="font-mono text-[11px] break-all text-muted-foreground">{tildePath(cwd, home)}</span> : null}
      {source ? <span className="text-muted-foreground">{source}</span> : null}
    </span>
  );

  return (
    <header {...drag} className={cn("flex h-(--workspace-topbar-height) shrink-0 items-center gap-2 px-(--workspace-gutter)", chromeClass)}>
      <MobileSidebarButton />
      <div className="flex min-w-0 flex-1 items-center gap-1.5">
        <Tip label={where}>
          <button
            type="button"
            aria-label={agent?.name ?? summary.agentId}
            className="inline-flex min-w-0 shrink cursor-default items-center gap-1.5 rounded-sm text-sm text-muted-foreground outline-none hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring"
          >
            <AgentIcon agentId={summary.agentId} className="size-3.5 shrink-0" />
            {summary.live && !editing ? (
              <span className="size-1.5 shrink-0 rounded-full bg-success" aria-label={t("thread.live")} />
            ) : null}
            {projectLabel ? <span className="max-w-36 truncate">{projectLabel}</span> : null}
          </button>
        </Tip>
        {projectLabel ? <ChevronRightIcon className="size-3.5 shrink-0 text-muted-foreground/45" /> : null}
        {summary.parent ? (
          <>
            <button
              type="button"
              onClick={() => actions.navigate({ view: "thread", threadId: summary.parent!.threadId })}
              className="inline-flex min-w-0 max-w-44 shrink cursor-pointer items-center gap-1 rounded-sm text-sm text-muted-foreground hover:text-foreground"
              title={t("thread.openParent")}
            >
              {parent ? <AgentIcon agentId={parent.agentId} className="size-3.5 shrink-0" /> : <CornerLeftUpIcon className="size-3.5 shrink-0" />}
              <span className="truncate">{parent?.title ?? t("thread.parent")}</span>
            </button>
            <ChevronRightIcon className="size-3.5 shrink-0 text-muted-foreground/45" />
          </>
        ) : null}
        <div className="flex min-w-0 flex-1 items-center gap-1.5">
          <InlineTitle threadId={threadId} title={summary.title} editing={editing} onEditingChange={setEditing} />
          {summary.pinned && !editing ? <PinIcon className="size-3 shrink-0 text-muted-foreground/70" aria-label={t("thread.pinned")} /> : null}
        </div>
      </div>
      <div className="flex shrink-0 items-center gap-1">
        {!summary.resumable ? (
          <Tip label={t("thread.readOnlyHint", { agent: agent?.name ?? summary.agentId })}>
            <Badge variant="warning">
              <LockIcon />
              <span className="max-sm:hidden">{t("thread.readOnly")}</span>
            </Badge>
          </Tip>
        ) : null}
        {summary.archived ? <Badge variant="secondary">{t("sidebar.archived")}</Badge> : null}
        <SubSessionsPill summary={summary} />
        <ChangesPill threadId={threadId} cwd={cwd} />
        {local && cwd ? <OpenMenu cwd={cwd} /> : null}
        <Menu>
          <MenuTrigger render={<Button size="icon-sm" variant="ghost" aria-label={t("thread.more")} />}>
            <MoreHorizontalIcon />
          </MenuTrigger>
          <MenuPopup align="end" className="w-64">
            <MenuItem onClick={() => setEditing(true)}>
              <PencilIcon />
              {t("thread.rename")}
            </MenuItem>
            <MenuItem onClick={() => void actions.updateThread(threadId, { pinned: !summary.pinned })}>
              {summary.pinned ? <PinOffIcon /> : <PinIcon />}
              {summary.pinned ? t("thread.unpin") : t("thread.pin")}
            </MenuItem>
            <MenuItem onClick={() => toggleThreadArchive(summary, t)}>
              {summary.archived ? <ArchiveRestoreIcon /> : <ArchiveIcon />}
              {summary.archived ? t("thread.unarchive") : t("thread.archive")}
            </MenuItem>
            {cwd && !quickChat ? (
              <MenuItem onClick={() => actions.navigate({ view: "new", projectPath: cwd, agentId: null })}>
                <SquarePenIcon />
                <span className="min-w-0 truncate">{t("sidebar.newThreadIn", { name: projectLabel ?? basename(cwd) })}</span>
              </MenuItem>
            ) : null}
            <ThreadResumeMenuItem thread={summary} cwd={cwd} />
            {agent?.capabilities.fork.whole && summary.resumable ? (
              <MenuItem disabled={!idle} onClick={() => void actions.forkThread(threadId)}>
                <GitForkIcon />
                {t("thread.fork")}
              </MenuItem>
            ) : null}
            <MenuItem onClick={actions.openRawDrawer}>
              <ScrollTextIcon />
              {t("thread.rawLog")}
              {rawLogShortcut ? <kbd className="ms-auto font-sans text-xs text-muted-foreground">{rawLogShortcut}</kbd> : null}
            </MenuItem>
            {parent ? (
              <MenuItem onClick={() => actions.navigate({ view: "thread", threadId: parent.id })}>
                <CornerLeftUpIcon />
                <span className="min-w-0 truncate">{t("thread.openParent")}</span>
              </MenuItem>
            ) : null}
            <MenuSeparator />
            {thread && thread.items.length > 0 ? (
              <>
                <MenuItem
                  onClick={() => {
                    void copyThreadAsMarkdown(summary, agent?.name ?? summary.agentId)
                      .then((ok) => ok && toast.success(t("common.copied")))
                      .catch((error) => toast.error(errorMessage(error)));
                  }}
                >
                  <CopyIcon />
                  {t("thread.copyMarkdown")}
                </MenuItem>
                <MenuItem
                  onClick={() => {
                    void exportThreadAsMarkdown(summary, agent?.name ?? summary.agentId).catch((error) => toast.error(errorMessage(error)));
                  }}
                >
                  <DownloadIcon />
                  {t("thread.exportMarkdown")}
                </MenuItem>
                <MenuSeparator />
              </>
            ) : null}
            <MenuItem onClick={() => void copyText(summary.nativeId).then(() => toast.success(t("common.copied")))}>
              <CopyIcon />
              {t("thread.copyId")}
            </MenuItem>
            {cwd ? (
              <MenuItem onClick={() => void copyText(cwd).then(() => toast.success(t("common.copied")))}>
                <CopyIcon />
                {t("open.copyPath")}
              </MenuItem>
            ) : null}
            <MenuItem
              disabled={!summary.live}
              onClick={() => void actions.detach(threadId).then((done) => done && toast.info(t("thread.detached")))}
            >
              <UnplugIcon />
              {t("thread.detach")}
            </MenuItem>
            <ThreadDeleteMenuItem thread={summary} onDelete={() => setDeleting(true)} />
            {cwd || source ? (
              <>
                <MenuSeparator />
                <div className="flex flex-col gap-0.5 px-2 py-1.5 text-xs text-muted-foreground">
                  {source ? <span>{source}</span> : null}
                  {cwd ? <span className="font-mono text-[11px] break-all text-muted-foreground/80">{tildePath(cwd, home)}</span> : null}
                </div>
              </>
            ) : null}
          </MenuPopup>
        </Menu>
      </div>
      {deleting ? <DeleteThreadDialog thread={summary} onOpenChange={setDeleting} /> : null}
    </header>
  );
}

function ThreadComposer({ thread }: { thread: OpenThread }) {
  const t = useT();
  const summary = useStore((s) => s.threads[thread.summary.id] ?? thread.summary);
  const agent = useStore((s) => s.agents.find((a) => a.id === summary.agentId));
  const app = useStore((s) => s.app);
  const projects = useStore((s) => s.projects);
  const bypassMemoryScope = usePrefs((s) => s.bypassMemoryScope);
  const agentName = agent?.name ?? summary.agentId;
  const running = summary.status === "running" || summary.status === "awaiting_input";
  const backgroundRunning = summary.live && summary.hasBackgroundTasks === true;
  const [stopPending, setStopPending] = useState(false);
  const [signIn, setSignIn] = useState(false);
  const [loadingOptions, setLoadingOptions] = useState(false);
  const [noOptions, setNoOptions] = useState(false);
  const sideQuestion = useStore((s) => canAskSide(s, thread.summary.id)) && !thread.commands.some((command) => command.name === "btw");
  const commands = useMemo(
    () => (sideQuestion ? [...thread.commands, { name: "btw", description: t("side.command"), inputHint: null }] : thread.commands),
    [sideQuestion, thread.commands, t],
  );
  const needsSignIn = agent && (signIn || agent.auth.state === "required") && agent.auth.methods.length > 0;
  const realProjectCwd =
    summary.cwd && !isScratchOrTempPath(summary.cwd) && !isQuickChatFolder(summary.cwd, projects, app) ? summary.cwd : null;
  return (
    <>
    {needsSignIn ? <SignInCard agent={agent} onDone={() => setSignIn(false)} /> : null}
    <Composer
      draftKey={summary.id}
      agentName={agentName}
      cwd={summary.cwd}
      options={thread.options}
      leading={summary.resumable && summary.agentId === "antigravity" && !running && !needsSignIn && thread.options.length === 0 ? (
        <>
          <button
            type="button"
            className={composerControlClass}
            disabled={loadingOptions}
            onClick={() => {
              if (loadingOptions) return;
              setNoOptions(false);
              setLoadingOptions(true);
              void actions.prepareThreadOptions(summary.id)
                .then((count) => setNoOptions(count === 0))
                .catch((error: unknown) => {
                  if (needsAuth(error)) setSignIn(true);
                  else toast.error(errorMessage(error));
                })
                .finally(() => setLoadingOptions(false));
            }}
          >
            {loadingOptions ? <Spinner className="size-3.5" /> : <SlidersHorizontalIcon />}
            <span>{t(loadingOptions ? "common.loading" : "composer.loadOptions")}</span>
          </button>
          {noOptions ? <span role="status" className="text-xs text-muted-foreground">{t("composer.noLoadedOptions")}</span> : null}
        </>
      ) : undefined}
      commands={commands}
      queue={thread.queue}
      onCancelQueued={(queueId) => void actions.cancelQueued(summary.id, queueId)}
      onOptionChange={(optionId, value) => {
        const option = thread.options.find((entry) => entry.id === optionId);
        void actions.setOption(summary.id, optionId, value).then((applied) => {
          if (!option || !applied) return;
          const activeModel =
            option.category === "model" ? value : thread.options.find((entry) => entry.category === "model")?.currentValue;
          rememberAgentOption(summary.agentId, realProjectCwd, option, value, undefined, activeModel, bypassMemoryScope);
        });
      }}
      onSubmit={async (content) => {
        const question = sideQuestion ? sideQuestionOf(content) : null;
        if (question !== null) {
          if (content.some((block) => block.type === "image")) throw new Error(t("side.textOnly"));
          actions.openSideDrawer();
          if (question) actions.askSide(summary.id, question);
          return;
        }
        await actions.send(summary.id, content).catch((error: unknown) => {
          if (needsAuth(error)) setSignIn(true);
          throw error;
        });
      }}
      onStop={async () => {
        if (stopPending) return;
        setStopPending(true);
        try {
          await actions.interrupt(summary.id, !running && backgroundRunning);
        } finally {
          setStopPending(false);
        }
      }}
      running={running}
      backgroundRunning={backgroundRunning}
      stopPending={stopPending}
      midTurnInput={agent?.capabilities.midTurnInput}
      imageInput={agent?.capabilities.imageInput ?? false}
      readOnly={!summary.resumable}
      placeholder={summary.resumable ? t("composer.placeholder", { agent: agentName }) : t("composer.readOnly")}
      usage={thread.usage}
      agent={agent}
      autoFocus
    />
    </>
  );
}

/** The question behind `/btw`, or null for any other message. */
function sideQuestionOf(content: ContentBlock[]) {
  const text = content.find((block) => block.type === "text")?.text ?? "";
  return /^\/btw(?=\s|$)\s*([\s\S]*)$/.exec(text.trim())?.[1] ?? null;
}

function needsAuth(error: unknown) {
  return error instanceof RpcFailure && (error.code === "auth_required" || /authenticat/i.test(error.message));
}
