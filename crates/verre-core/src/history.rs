use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Arc},
    time::{Duration, UNIX_EPOCH},
};

use notify::{EventKind, RecursiveMode, Watcher};
use tokio::{
    sync::mpsc,
    task::JoinSet,
    time::{self, Instant},
};
use verre_agent_api::{Agent, ItemDraft, Result, SessionRecord, Transcript};
use verre_proto::{
    rpc::{ErrorCode, ServerEvent},
    ItemKind, NoticeLevel, ThreadSummary,
};

use crate::{
    internal, links::Projection, now, registry::Registry, service::summary, storage::Changes, Core,
};

mod native;

#[cfg(all(
    test,
    feature = "claude",
    feature = "codex",
    feature = "antigravity-store"
))]
mod corpus;

pub(crate) type Mark = (String, Option<String>, Option<String>);

struct Entry {
    thread: ThreadSummary,
    hint: Option<String>,
    mark: String,
    /// What the transcript was read from. Metadata in `mark` can change without it, for example
    /// when an agent rewrites its summary database; only a new content mark means re-indexing.
    content: Option<String>,
}

/// Leaving a protocol-only agent alone while nobody looks at Verre is the point: a listing can
/// launch the agent, and agents write their own logs and caches when they start.
const FALLBACK_SCAN: Duration = Duration::from_secs(60);
const UNTITLED: &str = "Untitled conversation";
const PROTOCOL_REVISIT: Duration = Duration::from_secs(10 * 60);
const PROTOCOL_ON_RETURN: Duration = Duration::from_secs(2 * 60);
const PROTOCOL_GAP: Duration = Duration::from_secs(60);
const RETRY_FIRST: Duration = Duration::from_secs(60);
const RETRY_MAX: Duration = Duration::from_secs(30 * 60);

#[derive(Default)]
struct Synced {
    total: usize,
    scanned: usize,
    indexed: usize,
    failed: usize,
    queue: Vec<(ThreadSummary, String)>,
    protocol: bool,
    protocol_error: Option<verre_agent_api::AgentError>,
    failures: Vec<(String, String)>,
    offline: Option<bool>,
}

#[derive(Default)]
struct WatchState {
    epoch: u64,
    queue: Vec<(ThreadSummary, String)>,
    queue_protocol: bool,
    scanned: usize,
    total: usize,
    /// Transcripts that failed to index at this content mark; retried after it changes.
    failed: HashMap<String, String>,
    last_scan: Option<Instant>,
    last_protocol: Option<Instant>,
    session_change: Option<Instant>,
    retry_at: Option<Instant>,
    retry_delay: Duration,
    last_error: Option<String>,
    /// Whether the agent's sessions can be listed from disk without asking it.
    offline: Option<bool>,
}

struct WatchInput {
    disk_store: bool,
    /// Whether the agent binary was found. Without it the agent is never asked, but sessions it
    /// left on disk are still read.
    installed: bool,
    fully_watched: bool,
    requested: bool,
    explicit: bool,
    runtime_running: bool,
    visible: bool,
    returned_at: Option<Instant>,
    has_open: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Idle,
    Drain { protocol: bool },
    Scan { protocol: bool },
}

impl WatchState {
    fn step(&self, input: &WatchInput, now: Instant) -> Step {
        if !input.installed && !input.disk_store {
            return Step::Idle;
        }
        let protocol = self.protocol_due(input, now);
        let fallback = if input.fully_watched || !input.disk_store {
            FALLBACK_SCAN
        } else {
            Duration::from_secs(5)
        };
        let fallback_due = input.disk_store && self.last_scan.is_none_or(|at| now - at >= fallback);
        // Nobody sees the sidebar or search, so the fallback scan picks up changes soon enough.
        let change_due =
            input.requested && (input.visible || input.explicit || self.last_scan.is_none());
        if change_due || protocol || fallback_due {
            Step::Scan { protocol }
        } else if !self.queue.is_empty() {
            Step::Drain {
                protocol: self.queue_protocol
                    && input.installed
                    && (input.visible || input.runtime_running),
            }
        } else {
            Step::Idle
        }
    }

    /// Whether this round may ask the agent itself (and so possibly launch it).
    fn protocol_due(&self, input: &WatchInput, now: Instant) -> bool {
        if !input.installed {
            return false;
        }
        if input.explicit {
            return true;
        }
        if !input.visible || self.retry_at.is_some_and(|at| now < at) {
            return false;
        }
        let since = |gap: Duration| self.last_protocol.is_none_or(|last| now - last >= gap);
        if input.runtime_running && since(PROTOCOL_GAP) {
            return true;
        }
        if input.disk_store {
            // Read from disk first; ask only about a store its files turned out not to list.
            return self.offline == Some(false)
                && (input.requested || self.last_protocol.is_none());
        }
        let Some(last) = self.last_protocol else {
            return true;
        };
        since(PROTOCOL_REVISIT)
            || (self.session_change.is_some_and(|at| at > last) && since(PROTOCOL_GAP))
            || (input.has_open && since(PROTOCOL_GAP))
            || (input.returned_at.is_some_and(|at| at > last) && since(PROTOCOL_ON_RETURN))
    }

    fn succeeded(&mut self, protocol: bool) {
        self.last_error = None;
        if protocol {
            self.retry_at = None;
            self.retry_delay = Duration::ZERO;
        }
    }

    /// Returns whether the message is new and worth logging.
    fn failed_with(&mut self, protocol: bool, message: &str, now: Instant) -> bool {
        if protocol {
            self.retry_delay = (self.retry_delay * 2).clamp(RETRY_FIRST, RETRY_MAX);
            self.retry_at = Some(now + self.retry_delay);
        }
        if self.last_error.as_deref() == Some(message) {
            return false;
        }
        self.last_error = Some(message.to_owned());
        true
    }
}

#[cfg(unix)]
struct DirectoryId {
    dev: u64,
    ino: u64,
    // Keeping the descriptor open on Unix prevents the filesystem from recycling the inode between
    // polls if the directory is deleted and recreated without blocking unlink.
    _pin: fs::File,
}

#[cfg(unix)]
impl PartialEq for DirectoryId {
    fn eq(&self, other: &Self) -> bool {
        self.dev == other.dev && self.ino == other.ino
    }
}

#[cfg(unix)]
impl Eq for DirectoryId {}

#[cfg(unix)]
fn directory_id(path: &Path) -> Option<DirectoryId> {
    use std::os::unix::fs::MetadataExt;

    let file = fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    meta.is_dir().then_some(DirectoryId {
        dev: meta.dev(),
        ino: meta.ino(),
        _pin: file,
    })
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DirectoryId {
    volume: u32,
    index: u64,
    created: u64,
}

#[cfg(windows)]
fn directory_id(path: &Path) -> Option<DirectoryId> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY,
        FILE_FLAG_BACKUP_SEMANTICS,
    };

    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::zeroed();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return None;
    }
    let info = unsafe { info.assume_init() };
    (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0).then_some(DirectoryId {
        volume: info.dwVolumeSerialNumber,
        index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        created: (u64::from(info.ftCreationTime.dwHighDateTime) << 32)
            | u64::from(info.ftCreationTime.dwLowDateTime),
    })
}

fn refresh_watches(
    watcher: &mut impl Watcher,
    watched: &mut HashMap<PathBuf, DirectoryId>,
    paths: &[PathBuf],
    enabled: bool,
) -> bool {
    let mut changed = false;
    for path in paths {
        let current = if enabled { directory_id(path) } else { None };
        if watched.get(path) == current.as_ref() {
            continue;
        }
        if watched.remove(path).is_some() {
            let _ = watcher.unwatch(path);
            changed = true;
        }
        if let Some(id) = current {
            if watcher.watch(path, RecursiveMode::Recursive).is_ok() {
                watched.insert(path.clone(), id);
                changed = true;
            }
        }
    }
    changed
}

impl Core {
    pub(crate) async fn history_worker(self: Arc<Self>) {
        let mut workers = JoinSet::new();
        workers.spawn(self.clone().live_index_worker());
        let mut changed = self.registry_changed.subscribe();
        loop {
            let registry = self.registry();
            let mut jobs = JoinSet::new();
            for agent in registry.all().cloned() {
                let core = self.clone();
                let registry = registry.clone();
                jobs.spawn(async move { core.watch_agent(&registry, agent).await });
            }
            loop {
                tokio::select! {
                    _ = changed.changed() => break,
                    Some(job) = jobs.join_next(), if !jobs.is_empty() => {
                        if let Err(error) = job {
                            self.home.log(&format!("History worker stopped: {error}"));
                        }
                    }
                }
            }
            jobs.shutdown().await;
        }
    }

    async fn watch_agent(&self, registry: &Registry, agent: Arc<dyn Agent>) {
        let id = agent.id();
        let paths = registry.history_paths.get(id).cloned().unwrap_or_default();
        let disk_store = !paths.is_empty();
        let sessions = agent.session_watch();
        let mut watch_paths: Vec<_> = if id == "deepseek" {
            paths
                .iter()
                .flat_map(|root| [root.join("sessions"), root.join("storages")])
                .collect()
        } else {
            paths.clone()
        };
        watch_paths.extend(
            sessions
                .iter()
                .flat_map(|watch| watch.paths.iter().cloned()),
        );
        watch_paths.sort_unstable();
        watch_paths.dedup();
        let (wake, mut changed) = mpsc::channel(1);
        let agent_id = id.to_owned();
        let session_file = sessions.as_ref().map(|watch| watch.relevant);
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                if event.is_err()
                    || event.is_ok_and(|event| {
                        !matches!(event.kind, EventKind::Access(_))
                            && event.paths.iter().any(|path| {
                                (disk_store && relevant(&agent_id, path))
                                    || session_file.is_some_and(|relevant| {
                                        file_name(path).is_some_and(|name| {
                                            !name.ends_with("-shm") && relevant(name)
                                        })
                                    })
                            })
                    })
                {
                    let _ = wake.try_send(());
                }
            })
            .ok();
        let mut watched = HashMap::new();
        let mut state = WatchState::default();
        let mut installed = agent.snapshot().is_none_or(|info| info.installed);
        let mut requested = true;
        loop {
            let enabled = self.check_agent_enabled(id).is_ok();
            if watcher.as_mut().is_some_and(|watcher| {
                refresh_watches(watcher, &mut watched, &watch_paths, enabled)
            }) && enabled
            {
                requested = true;
                if !disk_store {
                    state.session_change = Some(Instant::now());
                }
            }
            let epoch = self.history_epoch.load(Ordering::Acquire);
            let explicit = epoch != state.epoch;
            if explicit {
                state.epoch = epoch;
                state.failed.clear();
                installed = agent.snapshot().is_none_or(|info| info.installed);
            }
            if enabled {
                let presence = self.presence.snapshot(id);
                let input = WatchInput {
                    disk_store,
                    installed,
                    fully_watched: watcher.is_some() && watched.len() == watch_paths.len(),
                    requested,
                    explicit,
                    runtime_running: agent.runtime_running(),
                    visible: presence.visible,
                    returned_at: presence.returned_at,
                    has_open: presence.has_open,
                };
                match state.step(&input, Instant::now()) {
                    Step::Idle => {}
                    Step::Drain { protocol } => {
                        self.drain_watched(registry, &agent, &mut state, protocol)
                            .await;
                    }
                    Step::Scan { protocol } => {
                        self.scan_watched(registry, &agent, &mut state, protocol)
                            .await;
                    }
                }
            }
            requested = false;
            let interval = if state.queue.is_empty() {
                Duration::from_secs(3)
            } else {
                Duration::from_millis(250)
            };
            tokio::select! {
                _ = time::sleep(interval) => {},
                _ = self.history_requested.notified() => {},
                Some(()) = changed.recv() => {
                    time::sleep(Duration::from_millis(350)).await;
                    while changed.try_recv().is_ok() {}
                    requested = true;
                    if !disk_store {
                        state.session_change = Some(Instant::now());
                    }
                },
            }
        }
    }

    async fn scan_watched(
        &self,
        registry: &Registry,
        agent: &Arc<dyn Agent>,
        state: &mut WatchState,
        protocol: bool,
    ) {
        let id = agent.id();
        let started = Instant::now();
        state.last_scan = Some(started);
        if protocol {
            state.last_protocol = Some(started);
        }
        let result = match self.scan(registry, agent, protocol, &state.failed).await {
            Ok(mut synced) => {
                let result = self
                    .drain(registry, agent, &mut synced, Some(Duration::from_secs(3)))
                    .await;
                state.queue = std::mem::take(&mut synced.queue);
                state.queue_protocol = protocol;
                state.scanned = synced.scanned;
                state.total = synced.total;
                state.offline = synced.offline.or(state.offline);
                state.failed.extend(synced.failures.drain(..));
                if (synced.indexed > 0 && state.queue.is_empty()) || synced.failed > 0 {
                    tracing::debug!(
                        agent = id,
                        sessions = synced.total,
                        indexed = synced.indexed,
                        failed = synced.failed,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "history watch scan completed"
                    );
                    self.home.log(&format!(
                        "History {id}: {} sessions, {} transcripts indexed, {} failed ({:.2?})",
                        synced.total,
                        synced.indexed,
                        synced.failed,
                        started.elapsed()
                    ));
                }
                result.and(synced.protocol_error.map_or(Ok(()), Err))
            }
            Err(error) => Err(error),
        };
        match result {
            Ok(()) => state.succeeded(protocol),
            Err(error) => {
                let message = format!("History refresh for {id}: {error}");
                if state.failed_with(protocol, &message, Instant::now()) {
                    self.home.log(&message);
                }
            }
        }
    }

    async fn drain_watched(
        &self,
        registry: &Registry,
        agent: &Arc<dyn Agent>,
        state: &mut WatchState,
        protocol: bool,
    ) {
        let mut synced = Synced {
            total: state.total,
            scanned: state.scanned,
            queue: std::mem::take(&mut state.queue),
            protocol,
            ..Synced::default()
        };
        let started = Instant::now();
        let result = self
            .drain(registry, agent, &mut synced, Some(Duration::from_secs(3)))
            .await;
        state.queue = std::mem::take(&mut synced.queue);
        state.scanned = synced.scanned;
        state.failed.extend(synced.failures.drain(..));
        if state.queue.is_empty() && (synced.indexed > 0 || synced.failed > 0) {
            self.home.log(&format!(
                "History {}: {} sessions, {} transcripts indexed, {} failed ({:.2?})",
                agent.id(),
                synced.total,
                synced.indexed,
                synced.failed,
                started.elapsed()
            ));
        }
        if let Err(error) = result {
            let message = format!("History refresh for {}: {error}", agent.id());
            if state.failed_with(false, &message, Instant::now()) {
                self.home.log(&message);
            }
        }
    }

    pub async fn refresh_history(self: &Arc<Self>) {
        let mut jobs = JoinSet::new();
        let registry = self.registry();
        for agent in registry.all() {
            let core = self.clone();
            let agent = Arc::clone(agent);
            let registry = registry.clone();
            jobs.spawn(async move { core.sync_agent(&registry, &agent).await });
        }
        while jobs.join_next().await.is_some() {}
        self.log_native_drift();
    }

    async fn sync_agent(&self, registry: &Registry, agent: &Arc<dyn Agent>) {
        if self.check_agent_enabled(agent.id()).is_err() {
            return;
        }
        let started = Instant::now();
        let result = match self.scan(registry, agent, true, &HashMap::new()).await {
            Ok(mut synced) => self
                .drain(registry, agent, &mut synced, None)
                .await
                .map(|()| synced),
            Err(error) => Err(error),
        };
        match result {
            Ok(synced) => {
                if synced.indexed > 0 || synced.failed > 0 {
                    tracing::debug!(
                        agent = agent.id(),
                        sessions = synced.total,
                        indexed = synced.indexed,
                        failed = synced.failed,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "history agent sync completed"
                    );
                    self.home.log(&format!(
                        "History {}: {} sessions, {} transcripts indexed, {} failed ({:.2?})",
                        agent.id(),
                        synced.total,
                        synced.indexed,
                        synced.failed,
                        started.elapsed()
                    ));
                }
            }
            Err(error) => self
                .home
                .log(&format!("History refresh for {}: {error}", agent.id())),
        }
    }

    /// Lists one agent's sessions, updates changed summaries and returns the transcripts that need
    /// indexing, open threads first. `protocol` allows asking the agent itself.
    async fn scan(
        &self,
        registry: &Registry,
        agent: &Arc<dyn Agent>,
        protocol: bool,
        failed_before: &HashMap<String, String>,
    ) -> Result<Synced> {
        let id = agent.id();
        let change_gen = self.session_change_gen.load(Ordering::Acquire);
        let store = self.store.clone();
        let agent_id = id.to_owned();
        let stored = blocking(move || store.marks(&agent_id)).await?;
        let mut known: HashMap<_, _> = stored
            .into_iter()
            .map(|(id, mark, indexed)| (id, (mark, indexed)))
            .collect();
        let paths = registry.history_paths.get(id).cloned().unwrap_or_default();
        let roots = paths.clone();
        let agent_id = id.to_owned();
        let inventory = blocking(move || native::inventory(&agent_id, &roots)).await?;
        for error in &inventory.errors {
            self.home.log(&format!("History {id}: {error}"));
        }
        let disk_complete = inventory.errors.is_empty();
        let mut protocol_error = None;
        let mut offline = (inventory.authoritative || !inventory.files.is_empty()).then_some(true);
        let (list, authoritative) = if inventory.authoritative {
            (Vec::new(), disk_complete)
        } else if !protocol {
            let page = agent.list_without_runtime().await?;
            offline = Some(offline.is_some() || page.is_some());
            page.map_or_else(
                || (Vec::new(), false),
                |page| {
                    let complete = id == "antigravity"
                        && inventory.antigravity_disk_scanned
                        && disk_complete
                        && !page.incomplete
                        && page.next_cursor.is_none();
                    (page.sessions, complete)
                },
            )
        } else {
            let result = {
                let _guard = registry.enter(id, false).await?;
                time::timeout(Duration::from_secs(30), list(agent)).await
            };
            match result {
                Ok(Ok((list, complete))) => (
                    list,
                    complete
                        && disk_complete
                        && if id == "antigravity" {
                            inventory.antigravity_disk_scanned
                        } else {
                            inventory.files.is_empty()
                                && !matches!(id, "claude" | "codex" | "deepseek")
                        },
                ),
                Ok(Err(error)) => {
                    if error.code == ErrorCode::AuthRequired {
                        self.set_agent_auth(id, verre_proto::AuthState::Required)
                            .await;
                    }
                    if inventory.files.is_empty() && id != "deepseek" {
                        return Err(error);
                    }
                    protocol_error = Some(error);
                    (Vec::new(), false)
                }
                Err(error) if inventory.files.is_empty() && id != "deepseek" => {
                    return Err(internal(error));
                }
                Err(error) => {
                    protocol_error = Some(internal(error));
                    (Vec::new(), false)
                }
            }
        };
        let mut entries = HashMap::new();
        for record in list {
            if id == "deepseek"
                && record.title == record.native_id
                && !inventory.files.contains_key(&record.native_id)
            {
                let thread_id = format!("{id}:{}", record.native_id);
                if self
                    .store
                    .get(&thread_id)?
                    .is_some_and(|saved| saved.title != saved.native_id)
                {
                    continue;
                }
            }
            let mark = record_mark(&record);
            insert(&mut entries, id, record, false, mark);
        }
        let total = entries.len()
            + inventory
                .files
                .keys()
                .filter(|native| !entries.contains_key(&format!("{id}:{native}")))
                .count();
        let mut synced = Synced {
            total,
            protocol,
            protocol_error,
            offline,
            ..Synced::default()
        };
        let mut changes = Changes::default();
        let mut retag = Vec::new();
        for (native_id, file) in inventory.files {
            let thread_id = format!("{id}:{native_id}");
            let fallback = if id == "deepseek" {
                let fallback = entries.remove(&thread_id);
                if known
                    .get(&thread_id)
                    .and_then(|(mark, _)| mark.as_deref())
                    .is_some_and(|mark| {
                        mark.strip_prefix("unreadable:").is_some_and(|mark| {
                            mark == file.mark
                                || mark.strip_suffix("|verre") == Some(file.mark.as_str())
                        })
                    })
                {
                    synced.scanned += 1;
                    continue;
                }
                if self
                    .sessions
                    .get(&thread_id)
                    .is_some_and(|thread| thread.is_live())
                {
                    synced.scanned += 1;
                    continue;
                }
                fallback
            } else {
                None
            };
            if id == "antigravity" && !entries.contains_key(&thread_id) {
                known.remove(&thread_id);
            }
            if let Some(entry) = entries.get_mut(&thread_id) {
                entry.thread.internal |= file.record.as_ref().is_some_and(|record| {
                    record.internal && record.origin.as_deref() != Some("history projection")
                });
                entry.mark.push_str(&file.mark);
                entry.content = Some(file.mark);
            } else if let Some(record) = file.record {
                insert(&mut entries, id, record, file.archived, file.mark);
            } else if known.get(&thread_id).is_some_and(|(mark, _)| {
                mark.as_deref().is_some_and(|mark| {
                    mark == file.mark || mark.strip_suffix("|verre") == Some(file.mark.as_str())
                })
            }) {
                let (_, indexed) = known.remove(&thread_id).unwrap_or_default();
                let content = file.mark;
                match indexed {
                    Some(indexed) if indexed == content => synced.scanned += 1,
                    Some(indexed) if legacy_index_matches(&indexed, &content) => {
                        retag.push((thread_id, content));
                        synced.scanned += 1;
                    }
                    _ if failed_before.get(&thread_id) == Some(&content) => synced.scanned += 1,
                    _ => {
                        if let Some(thread) = self.store.get(&thread_id)? {
                            synced.queue.push((thread, content));
                        }
                    }
                }
            } else if !file.paths.is_empty() {
                let source = id.to_owned();
                let mark = file.mark;
                let paths = file.paths;
                match blocking(move || native::file_record(&source, &paths, native_id)).await {
                    Ok(Some(record)) => insert(&mut entries, id, record, file.archived, mark),
                    Ok(None) => {}
                    Err(error) if id == "deepseek" => {
                        synced.failed += 1;
                        if synced.failed <= 3 {
                            self.home
                                .log(&format!("Reading {thread_id} metadata: {error}"));
                        }
                        let failed_mark = format!("unreadable:{mark}");
                        if let Some(thread) = self.store.get(&thread_id)? {
                            entries.insert(
                                thread_id,
                                Entry {
                                    thread,
                                    hint: None,
                                    mark: failed_mark,
                                    content: None,
                                },
                            );
                        } else if let Some(mut fallback) = fallback {
                            fallback.mark = failed_mark;
                            fallback.content = None;
                            entries.insert(thread_id, fallback);
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        let mut entries: Vec<_> = entries.into_values().collect();
        entries.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.thread.updated_at));
        for mut entry in entries {
            let content = entry.content.take().unwrap_or_else(|| entry.mark.clone());
            if self.created_here(&entry.thread.id) {
                entry.thread.source = verre_proto::ThreadSource::Verre;
                entry.thread.internal = false;
                entry.mark.push_str("|verre");
            }
            let previous = known.remove(&entry.thread.id).unwrap_or_default();
            if previous.0.as_ref() != Some(&entry.mark) {
                if entry.thread.title.trim().is_empty() {
                    entry.thread.title = self
                        .store
                        .get(&entry.thread.id)?
                        .map(|known| known.title)
                        .filter(|title| {
                            !title.trim().is_empty() && *title != entry.thread.native_id
                        })
                        .unwrap_or_else(|| UNTITLED.into());
                }
                let title = self.overlay(entry.thread.clone()).title;
                let store = self.store.clone();
                let mark = entry.mark.clone();
                let hint = entry.hint;
                let thread = entry.thread.clone();
                let _edit_guard = self.history_edits.read().await;
                if self.session_change_gen.load(Ordering::Acquire) != change_gen {
                    self.request_history_refresh();
                    return Ok(Synced::default());
                }
                let updated =
                    blocking(move || store.mark(&thread, hint.as_deref(), &mark, &title)).await?;
                drop(_edit_guard);
                changes.upserted.extend(updated.upserted);
                if changes.upserted.len() >= 32 && id != "deepseek" {
                    self.publish_history(std::mem::take(&mut changes));
                }
            }
            if entry.mark.starts_with("unreadable:") {
                synced.scanned += 1;
                continue;
            }
            match previous.1 {
                Some(indexed) if indexed == content => synced.scanned += 1,
                Some(indexed) if legacy_index_matches(&indexed, &content) => {
                    retag.push((entry.thread.id.clone(), content));
                    synced.scanned += 1;
                }
                _ if failed_before.get(&entry.thread.id) == Some(&content) => synced.scanned += 1,
                _ => synced.queue.push((entry.thread, content)),
            }
        }
        if !retag.is_empty() {
            let store = self.store.clone();
            blocking(move || store.retag_indexed(&retag)).await?;
        }
        if authoritative && !known.is_empty() {
            let store = self.store.clone();
            let removed: Vec<_> = known
                .into_keys()
                .filter(|id| self.sessions.get(id).is_none())
                .collect();
            if !removed.is_empty() {
                let _edit_guard = self.history_edits.read().await;
                if self.session_change_gen.load(Ordering::Acquire) != change_gen {
                    self.request_history_refresh();
                    return Ok(Synced::default());
                }
                let removed = blocking(move || store.remove(removed)).await?;
                drop(_edit_guard);
                changes.upserted.extend(removed.upserted);
                changes.removed.extend(removed.removed);
            }
        }
        #[cfg(feature = "acp")]
        if let Some(root) = paths.first().filter(|_| id == "deepseek").cloned() {
            let store = self.store.clone();
            let _edit_guard = self.history_edits.read().await;
            if self.session_change_gen.load(Ordering::Acquire) != change_gen {
                self.request_history_refresh();
                return Ok(Synced::default());
            }
            let archive_changes = blocking(move || {
                native::deepseek::archives(&root).map_or_else(
                    || Ok(Vec::new()),
                    |archived| store.sync_deepseek_archive(&archived),
                )
            })
            .await?;
            drop(_edit_guard);
            let changed_ids: HashSet<_> = archive_changes
                .iter()
                .map(|summary| summary.id.as_str())
                .collect();
            changes
                .upserted
                .retain(|summary| !changed_ids.contains(summary.id.as_str()));
            changes.upserted.extend(archive_changes);
        }
        self.publish_history(changes);
        synced.queue.sort_unstable_by_key(|(thread, _)| {
            (
                self.sessions.get(&thread.id).is_none(),
                std::cmp::Reverse(thread.updated_at),
            )
        });
        Ok(synced)
    }

    /// Indexes queued transcripts until `budget` runs out; the rest stays in `synced.queue`.
    async fn drain(
        &self,
        registry: &Registry,
        agent: &Arc<dyn Agent>,
        synced: &mut Synced,
        budget: Option<Duration>,
    ) -> Result<()> {
        let id = agent.id();
        if synced.queue.is_empty() {
            self.progress(id, synced.total, synced.total, true);
            return Ok(());
        }
        self.progress(id, synced.scanned, synced.total, false);
        let started = Instant::now();
        let queue = std::mem::take(&mut synced.queue);
        let mut queue = queue.into_iter();
        let mut first = true;
        while let Some((thread, mark)) = queue.next() {
            if !first && budget.is_some_and(|budget| started.elapsed() >= budget) {
                synced.queue.push((thread, mark));
                synced.queue.extend(queue);
                self.progress(id, synced.scanned, synced.total, false);
                return Ok(());
            }
            first = false;
            let change_gen = self.session_change_gen.load(Ordering::Acquire);
            let _history_guard = if agent.history_edit_capabilities().rollback_conversation {
                Some(self.history_edits.read().await)
            } else {
                None
            };
            if self
                .sessions
                .get(&thread.id)
                .is_some_and(|thread| thread.is_live() || thread.history_reload_needed())
            {
                synced.scanned += 1;
                continue;
            }
            let read = {
                let _guard = if synced.protocol {
                    Some(registry.enter(id, false).await?)
                } else {
                    None
                };
                time::timeout(
                    Duration::from_secs(30),
                    self.read_for_index(agent, &thread, synced.protocol),
                )
                .await
            };
            match read {
                Ok(Ok(Some(transcript))) => {
                    let _index_guard = if _history_guard.is_none() {
                        Some(self.history_edits.read().await)
                    } else {
                        None
                    };
                    if self.session_change_gen.load(Ordering::Acquire) != change_gen {
                        self.request_history_refresh();
                        synced.scanned += 1;
                        continue;
                    }
                    let Some(saved) = self.store.get(&thread.id)? else {
                        synced.scanned += 1;
                        continue;
                    };
                    let title = self.overlay(saved.clone()).title;
                    let store = self.store.clone();
                    let (changes, transcript) = blocking(move || {
                        let projection = Projection::from_history(&saved, &transcript.items);
                        let changes = store.index(&saved, Some(&mark), &projection, &title)?;
                        Ok((changes, transcript))
                    })
                    .await?;
                    drop(_index_guard);
                    self.publish_history(changes);
                    if let Some(actor) = self.sessions.get(&thread.id) {
                        actor.refresh_history(
                            self.store.get(&thread.id)?.unwrap_or(thread),
                            transcript,
                        );
                    }
                    synced.indexed += 1;
                }
                Ok(Ok(None)) => {}
                Ok(Err(error)) if id == "devin" && error.code == ErrorCode::AuthRequired => {
                    self.set_agent_auth(id, verre_proto::AuthState::Required)
                        .await;
                    break;
                }
                Ok(Err(error)) => {
                    synced.failed += 1;
                    if synced.failed <= 3 {
                        self.home.log(&format!(
                            "Indexing {} failed ({:?}): {error}",
                            thread.id, error.code
                        ));
                    }
                    synced.failures.push((thread.id.clone(), mark));
                }
                Err(_) => {
                    synced.failed += 1;
                    synced.failures.push((thread.id.clone(), mark));
                }
            }
            synced.scanned += 1;
            if synced.scanned.is_multiple_of(16) {
                self.progress(id, synced.scanned, synced.total, false);
            }
            tokio::task::yield_now().await;
        }
        self.progress(id, synced.total, synced.total, true);
        Ok(())
    }

    async fn read_for_index(
        &self,
        agent: &Arc<dyn Agent>,
        summary: &ThreadSummary,
        allow_protocol: bool,
    ) -> Result<Option<Transcript>> {
        #[cfg(feature = "acp")]
        if agent.id() == "deepseek" {
            let snapshot = self.read_deepseek_store(summary).await;
            if matches!(snapshot, Ok(Some(_))) || !allow_protocol {
                return snapshot;
            }
            return match self.read_authoritative_history_items(agent, summary).await {
                Ok(transcript) => Ok(Some(transcript)),
                Err(error) if error.code == ErrorCode::NotResumable => snapshot,
                Err(error) => Err(error),
            };
        }
        if agent.id() == "devin" && agent.process_auth() != Some(verre_proto::AuthState::Ok) {
            return agent.read_without_runtime(&summary.native_id).await;
        }
        if allow_protocol || agent.id() == "claude" {
            return self.read_history_items(agent, summary).await.map(Some);
        }
        if self.history_rolled_back(summary) {
            return Ok(None);
        }
        #[cfg(feature = "codex")]
        if agent.id() == "codex" {
            if summary
                .origin
                .as_deref()
                .is_some_and(|origin| origin.starts_with("Codex desktop catalog ("))
            {
                return Ok(Some(Transcript::default()));
            }
            return self.read_codex_store(&summary.native_id).await;
        }
        agent.read_without_runtime(&summary.native_id).await
    }

    #[cfg(feature = "acp")]
    async fn read_deepseek_store(&self, summary: &ThreadSummary) -> Result<Option<Transcript>> {
        if summary.agent_id != "deepseek" {
            return Ok(None);
        }
        let Some(root) = self
            .registry()
            .history_paths
            .get("deepseek")
            .and_then(|paths| paths.first())
            .cloned()
        else {
            return Ok(None);
        };
        let id = summary.native_id.clone();
        let cwd = summary.cwd.clone();
        blocking(move || native::deepseek::read(&root, &id, cwd.as_deref().map(Path::new))).await
    }

    #[cfg(feature = "codex")]
    async fn read_codex_store(&self, native_id: &str) -> Result<Option<Transcript>> {
        let Some(root) = self
            .registry()
            .history_paths
            .get("codex")
            .and_then(|roots| roots.first())
            .cloned()
        else {
            return Ok(None);
        };
        let id = native_id.to_owned();
        blocking(move || native::codex_fallback(&root, &id)).await
    }

    pub(crate) async fn read_history_items(
        &self,
        agent: &Arc<dyn Agent>,
        summary: &ThreadSummary,
    ) -> Result<Transcript> {
        if self.history_rolled_back(summary) {
            return self.read_authoritative_history_items(agent, summary).await;
        }
        #[cfg(feature = "acp")]
        match self.read_deepseek_store(summary).await {
            Ok(Some(transcript)) => return Ok(transcript),
            Ok(None) => {}
            Err(error) => self
                .home
                .log(&format!("Reading {} history: {error}", summary.id)),
        }
        if agent.id() == "codex"
            && summary
                .origin
                .as_deref()
                .is_some_and(|origin| origin.starts_with("Codex desktop catalog ("))
        {
            return Ok(Transcript::default());
        }
        #[cfg(feature = "codex")]
        let local = if agent.id() == "codex" && !summary.live {
            match self.read_codex_store(&summary.native_id).await {
                Ok(Some(transcript)) => return Ok(transcript),
                result => result,
            }
        } else {
            Ok(None)
        };
        let result = self.read_authoritative_history_items(agent, summary).await;
        #[cfg(feature = "codex")]
        if agent.id() == "codex"
            && result
                .as_ref()
                .map_or(true, |transcript| transcript.items.is_empty())
        {
            let local = if summary.live {
                self.read_codex_store(&summary.native_id).await
            } else {
                local
            };
            if let Some(transcript) = local? {
                return Ok(transcript);
            }
        }
        result
    }

    /// The history a thread shows when it is opened. An agent that cannot replay past messages
    /// gets a notice instead of an error; the index keeps what it already holds for the thread.
    /// When a known thread is missing from the agent (`NotFound`), it opens read-only with a
    /// notice and reports `became_read_only = true`.
    pub(crate) async fn read_history_for_view(
        &self,
        agent: &Arc<dyn Agent>,
        summary: &ThreadSummary,
        known: bool,
    ) -> Result<(Transcript, bool)> {
        match self.read_history_items(agent, summary).await {
            Err(error) if error.code == ErrorCode::NotResumable => {
                let name = agent
                    .snapshot()
                    .map_or_else(|| summary.agent_id.clone(), |info| info.name);
                Ok((history_unavailable(&name, summary.resumable), false))
            }
            Err(error) if known && error.code == ErrorCode::NotFound => {
                let name = agent
                    .snapshot()
                    .map_or_else(|| summary.agent_id.clone(), |info| info.name);
                Ok((history_unavailable(&name, false), true))
            }
            result => result.map(|transcript| (transcript, false)),
        }
    }

    fn history_rolled_back(&self, summary: &ThreadSummary) -> bool {
        self.home.read_state(|state| {
            state
                .threads
                .get(&summary.id)
                .is_some_and(|overlay| overlay.history_rolled_back)
        })
    }

    pub(crate) async fn read_authoritative_history_items(
        &self,
        agent: &Arc<dyn Agent>,
        summary: &ThreadSummary,
    ) -> Result<Transcript> {
        let read = agent.read(&summary.native_id, summary.cwd.as_deref().map(Path::new));
        if agent.id() == "codex" {
            time::timeout(Duration::from_secs(8), read)
                .await
                .map_err(internal)
                .and_then(std::convert::identity)
        } else {
            read.await
        }
    }

    async fn live_index_worker(self: Arc<Self>) {
        let mut interval = time::interval(Duration::from_millis(500));
        interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            for actor in self.sessions.snapshot() {
                let _history_guard = self.history_edits.read().await;
                let store = self.store.clone();
                let core = self.clone();
                match blocking(move || {
                    let Some((thread, projection, part)) = actor.take_projection() else {
                        return Ok(Changes::default());
                    };
                    let title = core.overlay(thread.clone()).title;
                    match part {
                        Some(part) => store.index_part(&thread, &part, &projection, &title),
                        None => store.index(&thread, None, &projection, &title),
                    }
                })
                .await
                {
                    Ok(changes) => self.publish_history(changes),
                    Err(error) => self.home.log(&format!("Indexing live history: {error}")),
                }
            }
            if self
                .project_refresh_requested
                .swap(false, std::sync::atomic::Ordering::AcqRel)
            {
                let core = self.clone();
                let _ = tokio::task::spawn_blocking(move || core.publish_projects()).await;
            }
        }
    }

    fn progress(&self, id: &str, scanned: usize, total: usize, done: bool) {
        self.publish(ServerEvent::IndexProgress {
            agent_id: id.into(),
            scanned: scanned.try_into().unwrap_or(u32::MAX),
            total: total.try_into().unwrap_or(u32::MAX),
            done,
        });
    }

    pub(crate) fn publish_history(&self, changes: Changes) {
        if changes.upserted.is_empty() && changes.removed.is_empty() {
            return;
        }
        let mut upserted = Vec::new();
        let mut open_actors = Vec::new();
        let mut projects = !changes.removed.is_empty();
        for summary in changes.upserted {
            if let Some(actor) = self.sessions.get(&summary.id) {
                open_actors.push(actor);
            }
            projects |= summary.cwd.is_some();
            upserted.push(self.overlay_with_live(summary));
        }
        let mut upserted = upserted.into_iter();
        loop {
            let threads: Vec<_> = upserted.by_ref().take(32).collect();
            if threads.is_empty() {
                break;
            }
            self.publish(ServerEvent::ThreadsUpserted { threads });
        }
        for actor in open_actors {
            actor.refresh_listing();
        }
        if !changes.removed.is_empty() {
            if let Err(error) = self.home.forget_threads(&changes.removed) {
                self.home
                    .log(&format!("Could not forget removed sessions: {error}"));
            }
            self.publish(ServerEvent::ThreadsRemoved {
                thread_ids: changes.removed,
            });
        }
        if projects {
            self.project_refresh_requested
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }
}

async fn list(agent: &Arc<dyn Agent>) -> Result<(Vec<SessionRecord>, bool)> {
    let mut records = Vec::new();
    let mut seen = HashSet::new();
    let mut cursor = None;
    let mut complete = true;
    loop {
        let page = agent.list(cursor).await?;
        complete &= !page.incomplete;
        records.extend(
            page.sessions
                .into_iter()
                .filter(|record| !record.native_id.is_empty()),
        );
        let Some(next) = page.next_cursor else {
            return Ok((records, complete));
        };
        if !seen.insert(next.clone()) {
            return Err(internal("Agent returned a repeated history cursor"));
        }
        cursor = Some(next);
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work).await.map_err(internal)?
}

fn insert(
    entries: &mut HashMap<String, Entry>,
    id: &str,
    record: SessionRecord,
    archived: bool,
    mark: String,
) {
    let hint = record.parent_native_id.as_ref().map(|parent| {
        if parent.contains(':') {
            parent.clone()
        } else {
            format!("{id}:{parent}")
        }
    });
    let mut thread = summary(id, record);
    thread.archived = archived;
    entries.insert(
        thread.id.clone(),
        Entry {
            thread,
            hint,
            mark,
            content: None,
        },
    );
}

/// The ID of the notice a thread shows when its agent cannot replay past messages to Verre.
pub(crate) const HISTORY_UNAVAILABLE: &str = "history-unavailable";

/// What a thread shows when its agent cannot replay past messages to Verre.
fn history_unavailable(agent: &str, resumable: bool) -> Transcript {
    let text = if resumable {
        format!("{agent} does not share past messages with other apps. You can still continue this chat.")
    } else {
        format!("{agent} does not share past messages with other apps.")
    };
    let mut transcript = Transcript::default();
    transcript.items.push(ItemDraft {
        id: HISTORY_UNAVAILABLE.into(),
        ts: None,
        turn_id: None,
        kind: ItemKind::Notice {
            level: NoticeLevel::Warning,
            text,
            detail: None,
        },
    });
    transcript
}
fn legacy_index_matches(indexed: &str, content: &str) -> bool {
    if content.is_empty() {
        return false;
    }
    let mark = indexed.strip_suffix("|verre").unwrap_or(indexed);
    let Some(metadata) = mark.strip_suffix(content) else {
        return false;
    };
    metadata.is_empty()
        || (metadata.starts_with('[')
            && serde_json::from_str::<Vec<serde_json::Value>>(metadata).is_ok())
}

fn record_mark(record: &SessionRecord) -> String {
    let value = serde_json::json!([
        record.updated_at,
        record.created_at,
        record.title,
        record.source,
        record.origin,
        record.cwd,
        record.resumable,
        record.parent_native_id,
        record.model,
        record.preview,
        record.internal
    ]);
    value.to_string()
}

fn file_name(path: &Path) -> Option<&str> {
    path.file_name().and_then(|name| name.to_str())
}

fn relevant(id: &str, path: &Path) -> bool {
    let name = file_name(path).unwrap_or_default();
    if name.ends_with("-shm") {
        return false;
    }
    match id {
        "claude" => {
            name.ends_with(".jsonl") || name.ends_with(".meta.json") || path.extension().is_none()
        }
        "codex" => {
            name.starts_with("state_")
                || name.starts_with("thread_history_")
                || name.starts_with("rollout-")
                || name.starts_with("codex.db")
                || name.starts_with("codex-dev.db")
        }
        "deepseek" => {
            name == "workspace.json" || name.ends_with(".jsonl") || name.ends_with(".jsonl.zstd")
        }
        "antigravity" => {
            name.ends_with(".db") || name.ends_with(".db-wal") || name.ends_with(".jsonl")
        }
        _ => true,
    }
}

fn file_mark(path: &Path) -> Option<String> {
    let metadata = fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some(format!(":{}:{}", modified.as_nanos(), metadata.len()))
}

fn modified_ms(path: &Path) -> i64 {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or_else(now, |time| time.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Mutex};

    use serde_json::json;
    use verre_agent_api::{
        async_trait, AgentError, AgentOptions, EventSink, Session, SessionEvent, SessionPage,
        StartRequest, WireLog,
    };
    use verre_proto::{
        rpc::{
            AgentOptionsParams, AuthenticateResult, SearchParams, ThreadStartParams,
            ThreadsListParams,
        },
        AgentInfo, AuthState, ConfigOption, ContentBlock, RateLimit, RequestResolution,
        ThreadSource, ThreadStatus, ThreadUsage,
    };

    use super::*;
    use crate::home::Home;

    #[test]
    fn renews_a_watch_when_the_directory_is_replaced_between_polls() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions");
        let mut watcher = notify::NullWatcher;
        let mut watched = HashMap::new();
        let mut refresh = |enabled| {
            refresh_watches(
                &mut watcher,
                &mut watched,
                std::slice::from_ref(&path),
                enabled,
            )
        };
        assert!(!refresh(true));
        fs::create_dir(&path).unwrap();
        assert!(refresh(true));
        fs::write(path.join("old"), "first").unwrap();
        assert!(!refresh(true));
        fs::rename(&path, root.path().join("previous")).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("new"), "second").unwrap();
        assert!(refresh(true));
        assert!(!refresh(true));
        assert!(refresh(false));
        assert!(!refresh(false));
        assert!(refresh(true));
        fs::remove_file(path.join("new")).unwrap();
        fs::remove_dir(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(refresh(true));
        assert!(!refresh(true));
        fs::remove_dir(&path).unwrap();
        assert!(refresh(true));
        assert!(!refresh(true));
    }

    struct InventoryAgent {
        id: &'static str,
        auth: Mutex<Option<AuthState>>,
        listing: Mutex<Result<SessionPage>>,
        initial_usage: Option<ThreadUsage>,
    }

    #[async_trait]
    impl Agent for InventoryAgent {
        fn id(&self) -> &str {
            self.id
        }

        async fn info(&self) -> AgentInfo {
            let mut info = crate::registry::disabled_info(self.id);
            info.installed = true;
            info.auth.state = self.process_auth().unwrap_or(AuthState::Ok);
            info
        }

        fn process_auth(&self) -> Option<AuthState> {
            *self.auth.lock().unwrap()
        }

        async fn authenticate(&self, _: &str) -> Result<AuthenticateResult> {
            unreachable!()
        }

        async fn options(
            &self,
            _: Option<&Path>,
            selected: &BTreeMap<String, String>,
        ) -> Result<AgentOptions> {
            if self.id != "qwen" {
                return Err(AgentError::new(ErrorCode::AgentUnavailable, "no options"));
            }
            let model = selected.get("model").map_or("auto", String::as_str);
            let effort = if model == "max" { "high" } else { "low" };
            Ok(AgentOptions {
                options: serde_json::from_value(json!([{
                    "id": "model", "name": "Model", "category": "model", "currentValue": model,
                    "choices": [{"name": "Auto", "value": "auto"}, {"name": "Max", "value": "max"}]
                }, {
                    "id": "effort", "name": "Effort", "category": "thought_level",
                    "currentValue": effort, "choices": [{"name": effort, "value": effort}]
                }]))
                .unwrap(),
                commands: Vec::new(),
            })
        }

        async fn list(&self, _: Option<String>) -> Result<SessionPage> {
            self.listing.lock().unwrap().clone()
        }

        fn options_are_passive(&self) -> bool {
            self.id == "qwen"
        }

        async fn list_without_runtime(&self) -> Result<Option<SessionPage>> {
            Ok((self.id == "antigravity").then(SessionPage::default))
        }

        async fn read(&self, _: &str, _: Option<&Path>) -> Result<Transcript> {
            if self.id == "deepseek" {
                return Err(AgentError::new(
                    ErrorCode::NotResumable,
                    "ACP agent does not support history replay",
                ));
            }
            Ok(Transcript::default())
        }

        async fn start(&self, _: StartRequest, sink: EventSink) -> Result<Arc<dyn Session>> {
            if let Some(usage) = &self.initial_usage {
                sink.send(SessionEvent::Usage(usage.clone())).unwrap();
            }
            Ok(Arc::new(LiveSession("in-memory".into(), sink)))
        }

        async fn attach(
            &self,
            native_id: &str,
            _: Option<&Path>,
            sink: EventSink,
        ) -> Result<Arc<dyn Session>> {
            assert_eq!(self.id, "deepseek");
            Ok(Arc::new(LiveSession(native_id.into(), sink)))
        }

        async fn shutdown(&self) {
            *self.auth.lock().unwrap() = None;
        }
    }

    struct LiveSession(String, EventSink);

    #[async_trait]
    impl Session for LiveSession {
        fn native_id(&self) -> &str {
            &self.0
        }

        async fn send(&self, _: Vec<ContentBlock>) -> Result<()> {
            self.1
                .send(SessionEvent::Status(ThreadStatus::Idle))
                .unwrap();
            Ok(())
        }

        async fn interrupt(&self) -> Result<()> {
            unreachable!()
        }

        async fn set_option(&self, _: &str, _: &str) -> Result<Vec<ConfigOption>> {
            unreachable!()
        }

        async fn respond(&self, _: &str, _: RequestResolution) -> Result<()> {
            unreachable!()
        }

        async fn detach(&self) {}

        fn wire_log(&self) -> Arc<WireLog> {
            Arc::new(WireLog::new(1024))
        }
    }

    fn record(id: &str) -> SessionRecord {
        SessionRecord {
            native_id: id.into(),
            title: id.into(),
            preview: None,
            cwd: None,
            created_at: None,
            updated_at: 1,
            source: ThreadSource::Cli,
            origin: None,
            model: None,
            resumable: true,
            parent_native_id: None,
            internal: false,
        }
    }

    #[cfg(feature = "acp")]
    #[tokio::test]
    async fn deepseek_history_search_and_archive_work_without_acp_replay() {
        const FIRST: &str = "session-00000000-0000-4000-8000-000000000001";
        const SECOND: &str = "session-00000000-0000-4000-8000-000000000002";
        const BROKEN: &str = "session-00000000-0000-4000-8000-000000000003";

        let root = tempfile::tempdir().unwrap();
        let dsh = root.path().join(".dsh");
        let workspace = dsh.join("storages/workspace.json");
        fs::create_dir_all(workspace.parent().unwrap()).unwrap();
        let project = root.path().join("workspace");
        fs::create_dir(&project).unwrap();

        let log = |id: &str| {
            let path = dsh
                .join("sessions/project")
                .join(id)
                .join("session.v4.jsonl.zstd");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            path
        };
        let rows = [
            json!({"type":"turn/start","time":1000,"data":{"turn":1}}),
            json!({"type":"user/message","time":1001,"data":{"id":"user-1","source":{"kind":"user"},"content":[{"type":"text","text":"A searchable question"}]}}),
            json!({"type":"user/message","time":1002,"data":{"source":{"kind":"runtime-context"},"content":[{"type":"text","text":"Private runtime snapshot"}]}}),
            json!({"type":"assistant/message","time":1003,"data":{"message":{"id":"assistant-1","content":[{"type":"reasoning","text":"A hidden thought"},{"type":"text","text":"A searchable answer"}]}}}),
            json!({"type":"session/title","time":1004,"data":{"title":"Native DSH title"}}),
            json!({"type":"turn/end","time":1005,"data":{"turn":1,"reason":{"kind":"completed"}}}),
        ];
        for id in [FIRST, SECOND] {
            let header =
                json!({"type":"session","version":4,"id":id,"cwd":project,"createdAt":999});
            let mut bytes = Vec::new();
            for row in std::iter::once(&header).chain(&rows) {
                let line = format!("{row}\n");
                if id == FIRST {
                    bytes.extend(zstd::encode_all(line.as_bytes(), 1).unwrap());
                } else {
                    bytes.extend_from_slice(line.as_bytes());
                    if row["type"] == "user/message" {
                        bytes.extend_from_slice(b"corrupt row\n");
                    }
                }
            }
            let path = log(id);
            if id == FIRST {
                let mut tail =
                    zstd::encode_all(b"{\"type\":\"incomplete\"}\n".as_slice(), 1).unwrap();
                tail.truncate(tail.len() - 4);
                bytes.extend(tail);
                fs::write(path, bytes).unwrap();
            } else {
                bytes.extend_from_slice(b"{\"type\":\"torn row");
                fs::write(path.with_file_name("session.v4.jsonl"), bytes).unwrap();
            }
        }
        fs::write(log(BROKEN), b"bad compressed frame").unwrap();
        let set_archived = |ids: &[&str]| {
            fs::write(
                &workspace,
                json!({"global":{"archivedSessionIds":ids}}).to_string(),
            )
            .unwrap();
        };
        set_archived(&[SECOND]);
        let agent = Arc::new(InventoryAgent {
            id: "deepseek",
            auth: Mutex::new(None),
            listing: Mutex::new(Ok(SessionPage {
                sessions: [FIRST, SECOND, BROKEN]
                    .into_iter()
                    .map(|id| {
                        let mut entry = record(id);
                        entry.cwd = Some(project.clone());
                        entry
                    })
                    .collect(),
                ..SessionPage::default()
            })),
            initial_usage: None,
        });
        let registry = Registry::new([agent as Arc<dyn Agent>])
            .unwrap()
            .watch_history("deepseek", vec![dsh.clone()]);
        let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let core = Core::new(home, registry);
        core.refresh_history().await;
        let first = format!("deepseek:{FIRST}");
        let second = format!("deepseek:{SECOND}");
        let (snapshot, actor) = core.open(&first, None).await.unwrap();
        assert_eq!(snapshot.thread.title, "Native DSH title");
        assert_eq!(snapshot.thread.updated_at, 1005);
        assert!(snapshot.thread.resumable);
        assert_eq!(snapshot.items.len(), 5);
        assert_eq!(snapshot.items[1].id, "message:thought:assistant-1");
        assert_eq!(snapshot.items[2].id, "message:agent:assistant-1");
        assert!(matches!(
            snapshot.items[4].kind,
            verre_proto::ItemKind::Notice { .. }
        ));
        let (plain, _) = core.open(&second, None).await.unwrap();
        assert_eq!(plain.items[2].id, "message:agent:assistant-1");
        assert!(matches!(
            plain.items[4].kind,
            verre_proto::ItemKind::Notice { .. }
        ));
        let search = |query: &str| {
            core.search(SearchParams {
                query: query.into(),
                limit: None,
                include_hidden: None,
                include_internal: None,
            })
            .unwrap()
            .hits
        };
        assert_eq!(search("searchable answer")[0].thread.id, first);
        assert!(search("hidden thought").is_empty());
        assert!(search("Private runtime snapshot").is_empty());
        assert!(core.store.get(&second).unwrap().unwrap().archived);
        assert!(core
            .store
            .get(&format!("deepseek:{BROKEN}"))
            .unwrap()
            .is_some());

        let (broken, _) = core
            .open(&format!("deepseek:{BROKEN}"), None)
            .await
            .unwrap();
        assert!(matches!(
            broken.items[0].kind,
            verre_proto::ItemKind::Notice { .. }
        ));
        assert!(broken.thread.resumable);

        fs::write(&workspace, b"invalid JSON").unwrap();
        core.refresh_history().await;
        assert!(core.store.get(&second).unwrap().unwrap().archived);

        core.update_thread(verre_proto::rpc::ThreadUpdateParams {
            thread_id: first.clone(),
            title: Some("My title".into()),
            archived: Some(false),
            pinned: None,
        })
        .unwrap();
        set_archived(&[FIRST]);
        core.refresh_history().await;
        let thread = core.store.get(&first).unwrap().unwrap();
        assert!(thread.archived);
        let effective = core.overlay(thread);
        assert!(!effective.archived);
        assert_eq!(effective.title, "My title");
        assert!(!core.store.get(&second).unwrap().unwrap().archived);
        assert_eq!(search("searchable answer").len(), 2);

        actor
            .send(
                vec![ContentBlock::Text {
                    text: "Continue".into(),
                }],
                None,
            )
            .await
            .unwrap();
        assert!(actor.is_live());
        let updated =
            json!({"type":"session/title","time":1006,"data":{"title":"Refreshed DSH title"}});
        let header = json!({"type":"session","version":4,"id":FIRST,"cwd":project,"createdAt":999});
        let updated_rows = std::iter::once(&header)
            .chain(&rows)
            .chain(std::iter::once(&updated))
            .map(|row| format!("{row}\n"))
            .collect::<String>();
        fs::write(
            log(FIRST),
            zstd::encode_all(updated_rows.as_bytes(), 1).unwrap(),
        )
        .unwrap();
        core.refresh_history().await;
        assert_eq!(
            core.store.get(&first).unwrap().unwrap().title,
            "Native DSH title"
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while actor.snapshot(None).thread.status == ThreadStatus::Running {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        actor.detach(true).await.unwrap();
        core.refresh_history().await;
        assert_eq!(
            core.store.get(&first).unwrap().unwrap().title,
            "Refreshed DSH title"
        );

        fs::write(
            log(FIRST).with_file_name("session.v5.jsonl"),
            b"unsupported version",
        )
        .unwrap();
        core.refresh_history().await;
        assert_eq!(
            core.store.get(&first).unwrap().unwrap().title,
            "Refreshed DSH title"
        );
        assert_eq!(search("searchable answer").len(), 2);
    }

    #[tokio::test]
    async fn live_status_survives_stale_index_rows_and_history_publication() {
        let root = tempfile::tempdir().unwrap();
        let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let agent = Arc::new(InventoryAgent {
            id: "kiro",
            auth: Mutex::new(None),
            listing: Mutex::new(Ok(SessionPage::default())),
            initial_usage: None,
        });
        let core = Core::new(home, Registry::new([agent as Arc<dyn Agent>]).unwrap());
        let (live, _actor) = core
            .start(ThreadStartParams {
                agent_id: "kiro".into(),
                cwd: root.path().to_string_lossy().into_owned(),
                options: BTreeMap::new(),
                content: Vec::new(),
                client_message_id: None,
                recover_only: None,
            })
            .await
            .unwrap();
        let mut stale = summary("kiro", record("in-memory"));
        core.store.attached(&stale, &stale.title).unwrap();
        stale.title = "Indexed session".into();
        let changes = core
            .store
            .mark(&stale, None, "new history", &stale.title)
            .unwrap();
        let saved = core.store.get(&live.id).unwrap().unwrap();
        assert!(!saved.live);
        assert_eq!(saved.status, ThreadStatus::Idle);
        assert!(saved.updated_at < live.updated_at);

        let listed = core.threads(ThreadsListParams::default()).unwrap().threads;
        let indexed = core.indexed_thread(&live.id).unwrap().unwrap();
        let hits = core
            .search(SearchParams {
                query: stale.title.clone(),
                limit: None,
                include_hidden: None,
                include_internal: None,
            })
            .unwrap()
            .hits;
        let mut events = core.events.subscribe();
        core.publish_history(changes);
        let event = events.try_recv().unwrap();
        let ServerEvent::ThreadsUpserted { threads } = &*event else {
            panic!("Expected an upsert, got {event:?}");
        };
        for thread in [&listed[0], &indexed, &hits[0].thread, &threads[0]] {
            assert_eq!(thread.id, live.id);
            assert_eq!(thread.title, stale.title);
            assert_eq!(thread.updated_at, live.updated_at);
            assert_eq!(thread.status, ThreadStatus::Running);
            assert!(thread.live);
        }
    }

    #[cfg(feature = "codex")]
    #[tokio::test]
    async fn authoritative_codex_sync_prunes_legacy_catalog_stubs() {
        let root = tempfile::tempdir().unwrap();
        let native = root.path().join("codex");
        std::fs::create_dir(&native).unwrap();
        let state = rusqlite::Connection::open(native.join("state_1.sqlite")).unwrap();
        state
            .execute_batch(
                "CREATE TABLE threads(id, source); INSERT INTO threads VALUES ('local','cli');",
            )
            .unwrap();
        let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let agent = Arc::new(InventoryAgent {
            id: "codex",
            auth: Mutex::new(None),
            initial_usage: None,
            listing: Mutex::new(Err(AgentError::new(
                ErrorCode::AgentUnavailable,
                "list failed",
            ))),
        });
        let registry = Registry::new([agent as Arc<dyn Agent>])
            .unwrap()
            .watch_history("codex", vec![native]);
        let core = Core::new(home, registry);

        for (id, source, origin) in [
            (
                "cloud",
                ThreadSource::Cloud,
                "Codex desktop catalog (cloud)",
            ),
            (
                "remote",
                ThreadSource::Desktop,
                "Codex desktop catalog (remote)",
            ),
        ] {
            let mut stale = record(id);
            stale.source = source;
            stale.origin = Some(origin.into());
            stale.resumable = false;
            let thread = crate::service::summary("codex", stale);
            core.store.mark(&thread, None, "legacy", id).unwrap();
        }
        assert_eq!(core.store.marks("codex").unwrap().len(), 2);
        core.refresh_history().await;
        let marks = core.store.marks("codex").unwrap();
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].0, "codex:local");
    }

    #[tokio::test]
    async fn prunes_only_after_complete_inventory_and_keeps_sessions_in_memory() {
        for id in ["kiro", "antigravity"] {
            let root = tempfile::tempdir().unwrap();
            let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
            let agent = Arc::new(InventoryAgent {
                id,
                auth: Mutex::new(None),
                initial_usage: None,
                listing: Mutex::new(Ok(SessionPage {
                    sessions: ["deleted", "in-memory", "remaining"].map(record).to_vec(),
                    ..Default::default()
                })),
            });
            let mut registry = Registry::new([agent.clone() as Arc<dyn Agent>]).unwrap();
            if id == "antigravity" {
                registry = registry.watch_history(id, vec![root.path().join("antigravity")]);
            }
            let core = Core::new(home, registry);
            core.refresh_history().await;
            let deleted = format!("{id}:deleted");
            let in_memory = format!("{id}:in-memory");
            let (live, _actor) = core
                .start(ThreadStartParams {
                    agent_id: id.into(),
                    cwd: root.path().to_string_lossy().into_owned(),
                    options: BTreeMap::new(),
                    content: Vec::new(),
                    client_message_id: None,
                    recover_only: None,
                })
                .await
                .unwrap();
            assert_eq!(live.id, in_memory);
            assert!(live.live);

            core.home
                .change_state(|state| {
                    state.threads.entry(deleted.clone()).or_default().pinned = Some(true);
                })
                .unwrap();
            let wire = verre_proto::RawEntry {
                ts: 0,
                direction: verre_proto::RawDirection::Sent,
                text: "{}".into(),
            };
            core.home.write_raw(&deleted, &[wire]).unwrap();
            let kept = |core: &Core| {
                core.home
                    .read_state(|state| state.threads.contains_key(&deleted))
                    && !core.home.read_raw(&deleted).unwrap().is_empty()
            };
            *agent.listing.lock().unwrap() =
                Err(AgentError::new(ErrorCode::AgentUnavailable, "list failed"));
            core.refresh_history().await;
            assert!(core.store.get(&deleted).unwrap().is_some());
            assert!(kept(&core));

            *agent.listing.lock().unwrap() = Ok(SessionPage {
                incomplete: true,
                ..Default::default()
            });
            core.refresh_history().await;
            assert!(core.store.get(&deleted).unwrap().is_some());
            assert!(kept(&core));

            *agent.listing.lock().unwrap() = Ok(SessionPage {
                sessions: vec![record("remaining")],
                ..Default::default()
            });
            let mut events = core.events.subscribe();
            core.refresh_history().await;
            assert!(core.store.get(&deleted).unwrap().is_none());
            assert!(core
                .home
                .read_state(|state| !state.threads.contains_key(&deleted)));
            assert!(core.home.read_raw(&deleted).unwrap().is_empty());
            assert!(core.store.get(&in_memory).unwrap().is_some());
            assert!(core
                .store
                .get(&format!("{id}:remaining"))
                .unwrap()
                .is_some());
            assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
                matches!(&*event, ServerEvent::ThreadsRemoved { thread_ids } if thread_ids == std::slice::from_ref(&deleted))
            }));
        }
    }

    #[tokio::test]
    async fn requested_release_keeps_other_sessions_and_active_calls() {
        let agent = Arc::new(InventoryAgent {
            id: "devin",
            auth: Mutex::new(Some(AuthState::Ok)),
            initial_usage: None,
            listing: Mutex::new(Ok(SessionPage::default())),
        });
        let registry = Registry::new([agent.clone() as Arc<dyn Agent>]).unwrap();
        let active_call = registry.enter("devin", true).await.unwrap();
        registry.request_release("devin");
        registry.release_requested("devin", || false).await;
        assert_eq!(agent.process_auth(), Some(AuthState::Ok));
        drop(active_call);
        registry.release_requested("devin", || true).await;
        assert_eq!(agent.process_auth(), Some(AuthState::Ok));
        registry.release_idle(|_| false, None).await;
        assert_eq!(agent.process_auth(), None);
    }

    #[tokio::test]
    async fn idle_release_preserves_vendor_sign_in_until_auth_error() {
        let root = tempfile::tempdir().unwrap();
        let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let agent = Arc::new(InventoryAgent {
            id: "devin",
            auth: Mutex::new(Some(AuthState::Ok)),
            initial_usage: None,
            listing: Mutex::new(Ok(SessionPage::default())),
        });
        let registry = Registry::new([agent.clone() as Arc<dyn Agent>]).unwrap();
        let core = Core::new(home, registry);
        assert_eq!(core.agents(false).await[0].auth.state, AuthState::Ok);
        core.registry()
            .release_idle(|_| false, Some(Duration::ZERO))
            .await;
        assert_eq!(agent.process_auth(), None);
        assert_eq!(core.agents(false).await[0].auth.state, AuthState::Ok);
        let error = AgentError::new(ErrorCode::AuthRequired, "sign-in needed");
        assert!(core.auth_result::<()>("devin", Err(error)).await.is_err());
        assert_eq!(core.agents(false).await[0].auth.state, AuthState::Required);
    }

    #[tokio::test]
    async fn session_usage_persists_and_broadcasts_agent_rate_limits() {
        use verre_proto::rpc::ServerEvent;

        let root = tempfile::tempdir().unwrap();
        let app_dir = root.path().join(".verre");
        let home = Home::open(app_dir.clone(), root.path().into()).unwrap();
        let limits = vec![RateLimit {
            label: "five_hour".into(),
            used_percent: 42.0,
            resets_at: Some(1_795_392_000_000),
            detail: None,
        }];
        let agent = Arc::new(InventoryAgent {
            id: "claude",
            auth: Mutex::new(None),
            listing: Mutex::new(Ok(SessionPage::default())),
            initial_usage: Some(ThreadUsage {
                rate_limits: limits.clone(),
                ..Default::default()
            }),
        });
        let core = Core::new(
            home,
            Registry::new([agent.clone() as Arc<dyn Agent>]).unwrap(),
        );
        assert!(core
            .agent_info("claude")
            .await
            .unwrap()
            .rate_limits
            .is_empty());

        let mut events = core.events.subscribe();
        let (_, _thread) = core
            .start(ThreadStartParams {
                agent_id: "claude".into(),
                cwd: root.path().to_string_lossy().into_owned(),
                options: BTreeMap::new(),
                content: Vec::new(),
                client_message_id: None,
                recover_only: None,
            })
            .await
            .unwrap();
        let updated = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let ServerEvent::AgentChanged { agent } = &*events.recv().await.unwrap() {
                    break agent.clone();
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(updated.id, "claude");
        assert_eq!(updated.rate_limits, limits);
        assert!(updated.rate_limits_updated_at.is_some_and(|ts| ts > 0));
        assert_eq!(core.agent_info("claude").await.unwrap(), updated);
        assert!(matches!(
            &*events.try_recv().unwrap(),
            ServerEvent::AgentsUpdated { agents } if agents == std::slice::from_ref(&updated)
        ));
        core.shutdown().await;
        drop(core);

        let home = Home::open(app_dir, root.path().into()).unwrap();
        let reloaded = Core::new(home, Registry::new([agent as Arc<dyn Agent>]).unwrap());
        assert_eq!(reloaded.agent_info("claude").await.unwrap(), updated);
    }

    #[tokio::test]
    async fn external_rate_limits_feed_overrides_reloads_and_falls_back() {
        let root = tempfile::tempdir().unwrap();
        let app_dir = root.path().join(".verre");
        let home = Home::open(app_dir.clone(), root.path().into()).unwrap();
        let codex = Arc::new(InventoryAgent {
            id: "codex",
            auth: Mutex::new(None),
            listing: Mutex::new(Ok(SessionPage::default())),
            initial_usage: None,
        });
        let core = Core::new(home, Registry::new([codex as Arc<dyn Agent>]).unwrap());
        core.record_agent_rate_limits(
            "codex",
            vec![RateLimit {
                label: "codex (5h)".into(),
                used_percent: 40.0,
                resets_at: None,
                detail: None,
            }],
        );
        let initial = core.agents(false).await;
        assert_eq!(initial[0].rate_limits[0].used_percent, 40.0);
        assert!(!initial[0].rate_limits_external);

        let feed_path = app_dir.join("rate-limits.json");
        std::fs::write(
            &feed_path,
            serde_json::json!({
                "version": 1,
                "updatedAt": 1_796_250_000_000i64,
                "agents": {
                    "codex": {
                        "source": "Magpie · 2 accounts",
                        "override": true,
                        "limits": [
                            {
                                "label": "5h",
                                "usedPercent": 8.5,
                                "resetsAt": 1_796_255_000_000i64,
                                "detail": "Plus 1: 94% · Plus 2: 89%"
                            }
                        ]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let mut events = core.events.subscribe();
        core.reload_external_rate_limits(crate::rate_limits::load(&app_dir).unwrap());
        let broadcasted = match &*events.try_recv().unwrap() {
            verre_proto::rpc::ServerEvent::AgentsUpdated { agents } => agents[0].clone(),
            other => panic!("unexpected event: {other:?}"),
        };
        assert!(broadcasted.rate_limits_external);
        assert_eq!(
            broadcasted.rate_limits_source.as_deref(),
            Some("Magpie · 2 accounts")
        );
        assert_eq!(broadcasted.rate_limits[0].used_percent, 8.5);
        assert_eq!(
            broadcasted.rate_limits[0].detail.as_deref(),
            Some("Plus 1: 94% · Plus 2: 89%")
        );

        // Native updates keep persisting in state.json without clobbering the active override.
        core.record_agent_rate_limits(
            "codex",
            vec![RateLimit {
                label: "codex (5h)".into(),
                used_percent: 75.0,
                resets_at: None,
                detail: None,
            }],
        );
        let during_override = core.agents(false).await;
        assert_eq!(during_override[0].rate_limits[0].used_percent, 8.5);

        // Removing the external feed restores the persisted native snapshot cleanly.
        std::fs::remove_file(&feed_path).unwrap();
        core.reload_external_rate_limits(crate::rate_limits::load(&app_dir).unwrap());
        let after_remove = core.agents(false).await;
        assert!(!after_remove[0].rate_limits_external);
        assert_eq!(after_remove[0].rate_limits_source, None);
        assert_eq!(after_remove[0].rate_limits[0].used_percent, 75.0);
    }

    #[tokio::test]
    async fn empty_rate_limit_probe_keeps_the_persisted_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let app_dir = root.path().join(".verre");
        let home = Home::open(app_dir.clone(), root.path().into()).unwrap();
        let agent = Arc::new(InventoryAgent {
            id: "codex",
            auth: Mutex::new(None),
            listing: Mutex::new(Ok(SessionPage::default())),
            initial_usage: None,
        });
        let core = Core::new(
            home,
            Registry::new([agent.clone() as Arc<dyn Agent>]).unwrap(),
        );
        core.record_agent_rate_limits(
            "codex",
            vec![RateLimit {
                label: "codex (5h)".into(),
                used_percent: 25.0,
                resets_at: None,
                detail: None,
            }],
        );
        let mut events = core.events.subscribe();
        let before_refresh = core.agent_info("codex").await.unwrap();
        assert_eq!(before_refresh.rate_limits[0].used_percent, 25.0);
        assert!(matches!(
            &*events.try_recv().unwrap(),
            verre_proto::rpc::ServerEvent::AgentChanged { agent } if agent == &before_refresh
        ));
        let state_path = app_dir.join("state.json");
        let before = std::fs::read(&state_path).unwrap();
        assert!(agent.info().await.rate_limits.is_empty());
        assert_eq!(core.agents(true).await, [before_refresh]);
        assert_eq!(std::fs::read(state_path).unwrap(), before);
    }

    #[tokio::test]
    async fn cached_options_of_passive_agents_are_checked_again_in_the_background() {
        check_background_refresh(false).await;
        check_background_refresh(true).await;
    }

    async fn check_background_refresh(commands_only: bool) {
        let root = tempfile::tempdir().unwrap();
        let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let agent = Arc::new(InventoryAgent {
            id: "qwen",
            auth: Mutex::new(None),
            initial_usage: None,
            listing: Mutex::new(Ok(SessionPage::default())),
        });
        let core = Core::new(home, Registry::new([agent as Arc<dyn Agent>]).unwrap());
        let key = json!(["qwen", null, core.home.scratch_root().unwrap(), {}]).to_string();
        let mut stale: verre_proto::rpc::AgentOptionsResult = serde_json::from_value(json!({
            "options": [{
                "id": "model", "name": "Model", "category": "model", "currentValue": "retired",
                "choices": [{"name": "Retired", "value": "retired"}]
            }],
            "commands": [],
            "needsSession": false
        }))
        .unwrap();
        if commands_only {
            let fresh = core
                .registry()
                .get("qwen")
                .unwrap()
                .options(None, &BTreeMap::new())
                .await
                .unwrap();
            stale.options = fresh.options;
            stale.commands.push(verre_proto::SlashCommand {
                native: None,
                name: "retired".into(),
                description: None,
                input_hint: None,
            });
        }
        core.home
            .change_state(|state| state.options.insert(key, stale))
            .unwrap();
        let params = || AgentOptionsParams {
            agent_id: "qwen".into(),
            cwd: None,
            selected: None,
            prepare: None,
        };
        let mut events = core.events.subscribe();
        let shown = core.agent_options(params()).await.unwrap();
        assert_eq!(
            shown.options[0].current_value,
            if commands_only { "auto" } else { "retired" }
        );
        assert_eq!(shown.commands.len(), usize::from(commands_only));
        let changed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let verre_proto::rpc::ServerEvent::AgentOptionsChanged { agent_id } =
                    &*events.recv().await.unwrap()
                {
                    break agent_id.clone();
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(changed, "qwen");
        let fresh = core.agent_options(params()).await.unwrap();
        assert_eq!(fresh.options[0].current_value, "auto");
        assert!(fresh.commands.is_empty());
    }

    #[tokio::test]
    async fn old_state_options_are_normalized_in_agent_options_and_thread_open() {
        let root = tempfile::tempdir().unwrap();
        let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let agent = Arc::new(InventoryAgent {
            id: "kiro",
            auth: Mutex::new(None),
            initial_usage: None,
            listing: Mutex::new(Ok(SessionPage {
                sessions: vec![record("cached")],
                ..Default::default()
            })),
        });
        let registry = Registry::new([agent as Arc<dyn Agent>]).unwrap();
        let core = Core::new(home, registry);
        let key = json!(["kiro", null, null, {}]).to_string();
        let cached = serde_json::from_value(json!({
            "options": [{
                "id": "mode", "name": "Mode", "category": "mode", "currentValue": "spec",
                "choices": [{"name": "Autonomous", "value": "autonomous"}]
            }],
            "commands": [],
            "needsSession": false
        }))
        .unwrap();
        core.home
            .change_state(|state| state.options.insert(key, cached))
            .unwrap();
        let options = core
            .agent_options(AgentOptionsParams {
                agent_id: "kiro".into(),
                cwd: None,
                selected: None,
                prepare: None,
            })
            .await
            .unwrap();
        assert!(options.options[0].choices[0].danger);
        core.refresh_history().await;
        let open = core.open_thread("kiro:cached", None).await.unwrap();
        assert!(open.options[0].choices[0].danger);
    }

    #[tokio::test]
    async fn idle_threads_show_their_own_or_closest_cached_options() {
        let root = tempfile::tempdir().unwrap();
        let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let agent = Arc::new(InventoryAgent {
            id: "kiro",
            auth: Mutex::new(None),
            initial_usage: None,
            listing: Mutex::new(Ok(SessionPage {
                sessions: vec![record("idle")],
                ..Default::default()
            })),
        });
        let registry = Registry::new([agent as Arc<dyn Agent>]).unwrap();
        let core = Core::new(home, registry);
        core.agents(false).await;
        core.refresh_history().await;
        let model = |current: &str| {
            json!({
                "id": "model", "name": "Model", "category": "model", "currentValue": current,
                "choices": [{"name": "Auto", "value": "auto"}, {"name": "Opus", "value": "opus"}]
            })
        };
        let effort = json!({
            "id": "effortLevel", "name": "Effort", "category": "thought_level",
            "currentValue": "medium", "choices": [{"name": "Medium", "value": "medium"}]
        });
        let entry = |options: serde_json::Value| {
            serde_json::from_value::<verre_proto::rpc::AgentOptionsResult>(
                json!({"options": options, "commands": [], "needsSession": false}),
            )
            .unwrap()
        };
        let ids = |core: &Arc<Core>| {
            let core = core.clone();
            async move {
                let open = core.open_thread("kiro:idle", None).await.unwrap();
                open.options
                    .iter()
                    .map(|option| format!("{}={}", option.id, option.current_value))
                    .collect::<Vec<_>>()
            }
        };
        core.home
            .change_state(|state| {
                state.options.insert(
                    json!(["kiro", null, null, {}]).to_string(),
                    entry(json!([model("auto")])),
                );
                state.options.insert(
                    json!(["kiro", null, "/elsewhere", {"model": "opus"}]).to_string(),
                    entry(json!([model("opus"), effort])),
                );
                state
                    .threads
                    .entry("kiro:idle".into())
                    .or_default()
                    .options
                    .insert("model".into(), "opus".into());
            })
            .unwrap();
        assert_eq!(ids(&core).await, ["model=opus", "effortLevel=medium"]);

        core.home
            .change_state(|state| {
                state.options.clear();
                state.options.insert(
                    json!(["kiro", "an older build", null, {}]).to_string(),
                    entry(json!([model("auto")])),
                );
            })
            .unwrap();
        assert_eq!(ids(&core).await, ["model=opus"]);

        let own: Vec<verre_proto::ConfigOption> =
            serde_json::from_value(json!([model("opus"), effort])).unwrap();
        core.store.set_thread_options("kiro:idle", &own).unwrap();
        assert_eq!(ids(&core).await, ["model=opus", "effortLevel=medium"]);

        // The session's own report is shown as reported, even where a saved choice differs.
        core.home
            .change_state(|state| {
                let overlay = state.threads.entry("kiro:idle".into()).or_default();
                overlay.options.insert("effortLevel".into(), "high".into());
            })
            .unwrap();
        assert_eq!(ids(&core).await, ["model=opus", "effortLevel=medium"]);

        // A corrupted remembered option list with an unselectable empty-choices entry falls back
        // to the agent's cached options so threads recover without losing model/thinking pickers.
        let corrupted: Vec<verre_proto::ConfigOption> = serde_json::from_value(json!([
            {
                "id": "workspace-dirs",
                "name": "Workspace Directories",
                "category": "other",
                "currentValue": "[]",
                "choices": []
            },
            {
                "id": "mode",
                "name": "Mode",
                "category": "mode",
                "currentValue": "bypass",
                "choices": [{ "value": "bypass", "name": "Bypass Permissions" }]
            }
        ]))
        .unwrap();
        core.store
            .set_thread_options("kiro:idle", &corrupted)
            .unwrap();
        assert_eq!(ids(&core).await, ["model=opus"]);

        // An agent that reports no options keeps showing none.
        core.store.set_thread_options("kiro:idle", &[]).unwrap();
        assert!(ids(&core).await.is_empty());

        // Remembered options outlive a restart, and go away with the thread.
        drop(core);
        let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let index = crate::storage::Index::open(home.root()).unwrap();
        assert_eq!(index.thread_options("kiro:idle").unwrap(), Some(Vec::new()));
        index.remove(vec!["kiro:idle".into()]).unwrap();
        assert_eq!(index.thread_options("kiro:idle").unwrap(), None);
    }

    #[tokio::test]
    async fn idle_threads_with_nothing_cached_read_their_agent_options() {
        let root = tempfile::tempdir().unwrap();
        let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let mut idle = record("idle");
        idle.model = Some("max".into());
        let agent = Arc::new(InventoryAgent {
            id: "qwen",
            auth: Mutex::new(None),
            initial_usage: None,
            listing: Mutex::new(Ok(SessionPage {
                sessions: vec![record("plain"), idle],
                ..Default::default()
            })),
        });
        let registry = Registry::new([agent as Arc<dyn Agent>]).unwrap();
        let core = Core::new(home, registry);
        core.agents(false).await;
        core.refresh_history().await;
        let current = |options: &[ConfigOption]| {
            options
                .iter()
                .map(|option| format!("{}={}", option.id, option.current_value))
                .collect::<Vec<_>>()
        };
        let mut events = core.events.subscribe();
        async fn shown(
            events: &mut tokio::sync::broadcast::Receiver<Arc<verre_proto::rpc::ServerEvent>>,
            id: &str,
        ) -> Vec<ConfigOption> {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let verre_proto::rpc::ServerEvent::Thread {
                        thread_id,
                        event: verre_proto::ThreadEvent::Options { options },
                        ..
                    } = &*events.recv().await.unwrap()
                    {
                        if thread_id == id {
                            break options.clone();
                        }
                    }
                }
            })
            .await
            .unwrap()
        }

        let open = core.open_thread("qwen:plain", None).await.unwrap();
        assert!(open.options.is_empty());
        assert_eq!(
            current(&shown(&mut events, "qwen:plain").await),
            ["model=auto", "effort=low"]
        );

        let open = core.open_thread("qwen:idle", None).await.unwrap();
        assert_eq!(current(&open.options), ["model=max", "effort=low"]);
        assert_eq!(
            current(&shown(&mut events, "qwen:idle").await),
            ["model=max", "effort=high"],
            "the choices that go with the thread's own model"
        );
        let reopened = core.open_thread("qwen:idle", None).await.unwrap();
        assert_eq!(current(&reopened.options), ["model=max", "effort=high"]);
    }

    fn input() -> WatchInput {
        WatchInput {
            disk_store: false,
            installed: true,
            fully_watched: true,
            requested: false,
            explicit: false,
            runtime_running: false,
            visible: false,
            returned_at: None,
            has_open: false,
        }
    }

    #[test]
    fn missing_binaries_are_never_asked_but_their_files_are_read() {
        let start = Instant::now();
        let state = WatchState::default();
        let missing = WatchInput {
            installed: false,
            explicit: true,
            requested: true,
            visible: true,
            runtime_running: true,
            ..input()
        };
        assert_eq!(state.step(&missing, start), Step::Idle);
        let on_disk = WatchInput {
            disk_store: true,
            ..missing
        };
        assert_eq!(state.step(&on_disk, start), Step::Scan { protocol: false });
    }

    #[test]
    fn protocol_polls_wait_for_someone_looking() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let mut state = WatchState::default();
        for disk_store in [false, true] {
            for runtime_running in [false, true] {
                let hidden = WatchInput {
                    disk_store,
                    runtime_running,
                    requested: true,
                    ..input()
                };
                assert!(
                    !state.protocol_due(&hidden, start),
                    "starting up hidden asks nobody"
                );
                let looking = WatchInput {
                    visible: true,
                    ..hidden
                };
                assert_eq!(
                    state.protocol_due(&looking, start),
                    !disk_store || runtime_running,
                    "first look, unless the disk can answer"
                );
            }
        }
        state.last_protocol = Some(start);
        state.last_scan = Some(start);
        for disk_store in [false, true] {
            for runtime_running in [false, true] {
                let hidden = WatchInput {
                    disk_store,
                    runtime_running,
                    has_open: true,
                    returned_at: Some(at(1)),
                    ..input()
                };
                assert!(!hidden.visible);
                assert!(!state.protocol_due(&hidden, at(24 * 3600)));
            }
        }
        let visible = WatchInput {
            visible: true,
            ..input()
        };
        assert!(!state.protocol_due(&visible, at(599)));
        assert!(state.protocol_due(&visible, at(600)), "slow revisit");
        let disk = WatchInput {
            disk_store: true,
            ..visible
        };
        assert!(
            !state.protocol_due(&disk, at(24 * 3600)),
            "disk stores list from disk"
        );
        let running = WatchInput {
            runtime_running: true,
            ..disk
        };
        assert!(!state.protocol_due(&running, at(59)));
        assert!(
            state.protocol_due(&running, at(60)),
            "a running agent is cheap to ask"
        );

        state.session_change = Some(at(10));
        assert!(!state.protocol_due(&visible, at(59)));
        assert!(
            state.protocol_due(&visible, at(60)),
            "its session folder changed"
        );
        state.session_change = Some(start - Duration::from_secs(1));
        assert!(
            !state.protocol_due(&visible, at(60)),
            "a change it already saw"
        );
        state.session_change = None;

        let open = WatchInput {
            has_open: true,
            ..visible
        };
        assert!(
            state.protocol_due(&open, at(60)),
            "an open thread stays fresh"
        );
        let returned = WatchInput {
            returned_at: Some(at(30)),
            ..visible
        };
        assert!(!state.protocol_due(&returned, at(119)));
        assert!(state.protocol_due(&returned, at(120)), "someone came back");
        let earlier = WatchInput {
            returned_at: Some(start - Duration::from_secs(1)),
            ..visible
        };
        assert!(!state.protocol_due(&earlier, at(120)));

        let explicit = WatchInput {
            explicit: true,
            ..input()
        };
        state.retry_at = Some(at(3600));
        assert!(state.protocol_due(&explicit, at(1)), "the user asked");
        assert!(!state.protocol_due(&visible, at(3599)), "backing off");
        assert!(state.protocol_due(&visible, at(3600)));
    }

    #[test]
    fn scans_follow_changes_and_fall_back_slowly() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let mut state = WatchState {
            last_protocol: Some(start),
            last_scan: Some(start),
            ..WatchState::default()
        };
        let protocol_only = input();
        assert_eq!(state.step(&protocol_only, at(3600)), Step::Idle);
        let changed = WatchInput {
            requested: true,
            visible: true,
            ..input()
        };
        assert_eq!(state.step(&changed, at(1)), Step::Scan { protocol: false });
        let watched = WatchInput {
            disk_store: true,
            ..input()
        };
        assert_eq!(state.step(&watched, at(59)), Step::Idle);
        assert_eq!(state.step(&watched, at(60)), Step::Scan { protocol: false });

        // Nobody looks: changes wait for the fallback scan instead of re-reading on every write.
        let written = WatchInput {
            requested: true,
            ..watched
        };
        assert_eq!(state.step(&written, at(5)), Step::Idle);
        assert_eq!(state.step(&written, at(60)), Step::Scan { protocol: false });
        let seen = WatchInput {
            visible: true,
            ..written
        };
        assert_eq!(state.step(&seen, at(5)), Step::Scan { protocol: false });
        let refreshed = WatchInput {
            explicit: true,
            ..written
        };
        assert_eq!(state.step(&refreshed, at(5)), Step::Scan { protocol: true });
        let first = WatchState::default();
        assert_eq!(
            first.step(
                &WatchInput {
                    requested: true,
                    ..protocol_only
                },
                at(0)
            ),
            Step::Scan { protocol: false },
            "the first scan reads what it can without asking"
        );
        let unwatched = WatchInput {
            fully_watched: false,
            ..watched
        };
        assert_eq!(
            state.step(&unwatched, at(5)),
            Step::Scan { protocol: false }
        );
        state
            .queue
            .push((summary("kiro", record("queued")), "mark".into()));
        assert_eq!(
            state.step(&protocol_only, at(1)),
            Step::Drain { protocol: false }
        );
        state.queue_protocol = true;
        let looking = WatchInput {
            visible: true,
            ..input()
        };
        assert_eq!(state.step(&looking, at(1)), Step::Drain { protocol: true });
        assert_eq!(
            state.step(&protocol_only, at(1)),
            Step::Drain { protocol: false },
            "nobody looks any more"
        );
        state.queue_protocol = false;
        assert_eq!(state.step(&changed, at(1)), Step::Scan { protocol: false });

        // Files changed that only the agent itself can list.
        let disk_changed = WatchInput {
            requested: true,
            visible: true,
            ..watched
        };
        state.queue.clear();
        assert_eq!(
            state.step(&disk_changed, at(1)),
            Step::Scan { protocol: false },
            "read from disk until the files turn out not to list everything"
        );
        state.offline = Some(false);
        assert_eq!(
            state.step(&disk_changed, at(1)),
            Step::Scan { protocol: true }
        );
        assert_eq!(
            state.step(
                &WatchInput {
                    visible: false,
                    ..disk_changed
                },
                at(1)
            ),
            Step::Idle,
            "nobody looks"
        );
        state.offline = Some(true);
        assert_eq!(
            state.step(&disk_changed, at(1)),
            Step::Scan { protocol: false }
        );
    }

    #[test]
    fn failures_back_off_and_log_once() {
        let now = Instant::now();
        let mut state = WatchState::default();
        assert!(state.failed_with(true, "ACP binary not found", now));
        assert_eq!(state.retry_at, Some(now + RETRY_FIRST));
        assert!(!state.failed_with(true, "ACP binary not found", now));
        assert_eq!(state.retry_at, Some(now + RETRY_FIRST * 2));
        for _ in 0..10 {
            state.failed_with(true, "ACP binary not found", now);
        }
        assert_eq!(state.retry_at, Some(now + RETRY_MAX));
        assert!(
            state.failed_with(true, "signed out", now),
            "a different error is new"
        );
        state.succeeded(true);
        assert_eq!(state.retry_at, None);
        assert!(
            state.failed_with(true, "signed out", now),
            "logged again after recovering"
        );
        assert_eq!(state.retry_at, Some(now + RETRY_FIRST));
        assert!(state.failed_with(false, "inventory", now));
        assert_eq!(
            state.retry_at,
            Some(now + RETRY_FIRST),
            "disk errors do not delay asking"
        );
    }

    struct CountingAgent {
        id: &'static str,
        listing: Mutex<Vec<SessionRecord>>,
        listed: std::sync::atomic::AtomicUsize,
        reads: std::sync::atomic::AtomicUsize,
    }

    impl CountingAgent {
        fn new(id: &'static str, records: Vec<SessionRecord>) -> Arc<Self> {
            Arc::new(Self {
                id,
                listing: Mutex::new(records),
                listed: Default::default(),
                reads: Default::default(),
            })
        }

        fn listed(&self) -> usize {
            self.listed.load(Ordering::SeqCst)
        }

        fn reads(&self) -> usize {
            self.reads.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl Agent for CountingAgent {
        fn id(&self) -> &str {
            self.id
        }

        async fn info(&self) -> AgentInfo {
            let mut info = crate::registry::disabled_info(self.id);
            info.installed = true;
            info
        }

        async fn authenticate(&self, _: &str) -> Result<AuthenticateResult> {
            unreachable!()
        }

        async fn options(
            &self,
            _: Option<&Path>,
            _: &BTreeMap<String, String>,
        ) -> Result<AgentOptions> {
            Err(AgentError::new(ErrorCode::AgentUnavailable, "no options"))
        }

        async fn list(&self, _: Option<String>) -> Result<SessionPage> {
            self.listed.fetch_add(1, Ordering::SeqCst);
            Ok(SessionPage {
                sessions: self.listing.lock().unwrap().clone(),
                ..SessionPage::default()
            })
        }

        async fn list_without_runtime(&self) -> Result<Option<SessionPage>> {
            Ok((self.id == "antigravity").then(|| SessionPage {
                sessions: self.listing.lock().unwrap().clone(),
                ..SessionPage::default()
            }))
        }

        async fn read(&self, id: &str, _: Option<&Path>) -> Result<Transcript> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if id.starts_with("no-replay") {
                return Err(AgentError::new(ErrorCode::NotResumable, "no replay"));
            }
            if id.starts_with("missing") {
                return Err(AgentError::new(ErrorCode::NotFound, "session not found"));
            }
            Ok(Transcript::default())
        }

        async fn start(&self, _: StartRequest, _: EventSink) -> Result<Arc<dyn Session>> {
            unreachable!()
        }

        async fn attach(
            &self,
            _: &str,
            _: Option<&Path>,
            _: EventSink,
        ) -> Result<Arc<dyn Session>> {
            unreachable!()
        }

        async fn shutdown(&self) {}
    }

    #[tokio::test]
    async fn an_agent_that_cannot_replay_history_shows_a_notice() {
        let root = tempfile::tempdir().unwrap();
        let mut untitled = record("no-replay-1");
        untitled.title = String::new();
        let agent = CountingAgent::new("kiro", vec![untitled]);
        let registry = Registry::new([agent.clone() as Arc<dyn Agent>]).unwrap();
        let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let core = Core::new(home, registry);
        core.refresh_history().await;
        let saved = core.store.get("kiro:no-replay-1").unwrap().unwrap();
        assert_eq!(saved.title, UNTITLED);
        let agent: Arc<dyn Agent> = agent;
        let (transcript, became_read_only) = core
            .read_history_for_view(&agent, &saved, true)
            .await
            .unwrap();
        assert!(!became_read_only);
        assert_eq!(
            core.read_history_items(&agent, &saved)
                .await
                .unwrap_err()
                .code,
            ErrorCode::NotResumable,
            "indexing keeps what it has"
        );
        assert!(matches!(
            &transcript.items[..],
            [item] if matches!(&item.kind, ItemKind::Notice { text, .. }
                if text.contains("You can still continue"))
        ));
    }

    #[tokio::test]
    async fn known_acp_thread_returning_not_found_opens_read_only_while_unknown_fails() {
        let root = tempfile::tempdir().unwrap();
        let agent = CountingAgent::new("kiro", vec![record("missing-1")]);
        let registry = Registry::new([agent.clone() as Arc<dyn Agent>]).unwrap();
        let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let core = Core::new(home, registry);
        core.refresh_history().await;

        let opened = core.open_thread("kiro:missing-1", None).await.unwrap();
        assert!(!opened.thread.resumable);
        assert!(matches!(
            &opened.items[..],
            [item] if matches!(&item.kind, ItemKind::Notice { text, .. }
                if !text.contains("You can still continue"))
        ));
        assert!(!core.store.get("kiro:missing-1").unwrap().unwrap().resumable);

        let unknown_err = core
            .open_thread("kiro:missing-unknown", None)
            .await
            .unwrap_err();
        assert_eq!(unknown_err.code, ErrorCode::NotFound);
    }

    #[cfg(feature = "antigravity-store")]
    #[tokio::test]
    async fn only_new_content_reindexes_a_transcript() {
        let root = tempfile::tempdir().unwrap();
        let store = root.path().join("antigravity-cli");
        fs::create_dir_all(store.join("conversations")).unwrap();
        let conversation = store.join("conversations/conversation.db");
        fs::write(&conversation, b"first").unwrap();
        let mut listed = record("conversation");
        listed.updated_at = 10;
        let agent = CountingAgent::new("antigravity", vec![listed.clone()]);
        let registry = Registry::new([agent.clone() as Arc<dyn Agent>])
            .unwrap()
            .watch_history("antigravity", vec![store.clone()]);
        let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let core = Core::new(home, registry);
        core.refresh_history().await;
        assert_eq!(agent.reads(), 1);
        core.refresh_history().await;
        assert_eq!(agent.reads(), 1, "nothing changed");

        listed.title = "Renamed by the agent".into();
        listed.updated_at = 11;
        listed.preview = Some("A summary rewrite".into());
        *agent.listing.lock().unwrap() = vec![listed.clone()];
        core.refresh_history().await;
        assert_eq!(agent.reads(), 1, "metadata alone keeps the transcript");
        let saved = core.store.get("antigravity:conversation").unwrap().unwrap();
        assert_eq!(saved.title, "Renamed by the agent");

        fs::write(&conversation, b"first and second").unwrap();
        core.refresh_history().await;
        assert_eq!(agent.reads(), 2, "the conversation file changed");

        // An index written before content marks existed keeps its transcript too.
        core.store.execute_for_test(
            "UPDATE threads SET indexed = mark WHERE id = 'antigravity:conversation';
             UPDATE message_items SET mark = (SELECT mark FROM threads WHERE id = thread);",
        );
        core.refresh_history().await;
        assert_eq!(
            agent.reads(),
            2,
            "a legacy mark that holds the content is retagged"
        );
        let (_, _, indexed) = core
            .store
            .marks("antigravity")
            .unwrap()
            .into_iter()
            .map(|(id, mark, indexed)| (id, mark.unwrap(), indexed.unwrap()))
            .find(|(id, _, _)| id == "antigravity:conversation")
            .unwrap();
        assert!(indexed.starts_with("false:"), "{indexed}");

        let wal = conversation.with_extension("db-wal");
        fs::write(&wal, b"uncheckpointed data").unwrap();
        core.refresh_history().await;
        assert_eq!(agent.reads(), 3);
        core.store.execute_for_test(
            "UPDATE threads SET indexed = mark || '|verre' WHERE id = 'antigravity:conversation';
             UPDATE message_items SET mark = (SELECT indexed FROM threads WHERE id = thread);",
        );
        fs::remove_file(wal).unwrap();
        core.refresh_history().await;
        assert_eq!(
            agent.reads(),
            4,
            "a missing WAL invalidates the legacy index"
        );
        core.refresh_history().await;
        assert_eq!(agent.reads(), 4, "the replacement index stays current");
    }

    #[cfg(feature = "antigravity-store")]
    #[tokio::test(start_paused = true)]
    async fn idle_history_work_stops_when_nothing_changes() {
        let root = tempfile::tempdir().unwrap();
        let store = root.path().join("antigravity-cli");
        fs::create_dir_all(store.join("conversations")).unwrap();
        fs::write(store.join("conversations/conversation.db"), b"db").unwrap();
        let disk = CountingAgent::new("antigravity", vec![record("conversation")]);
        let protocol = CountingAgent::new("kiro", vec![record("session")]);
        let registry = Registry::new([
            disk.clone() as Arc<dyn Agent>,
            protocol.clone() as Arc<dyn Agent>,
        ])
        .unwrap()
        .watch_history("antigravity", vec![store]);
        let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let core = Core::new(home, registry);
        tokio::spawn(core.clone().history_worker());

        time::sleep(Duration::from_secs(2 * 3600)).await;
        assert_eq!(disk.listed(), 0, "read from disk");
        assert_eq!(protocol.listed(), 0, "nobody looks, so nobody is asked");
        assert!(core
            .store
            .get("antigravity:conversation")
            .unwrap()
            .is_some());
        assert_eq!(
            disk.reads() + protocol.reads(),
            0,
            "nothing started to read"
        );

        let window = core.presence_join("local");
        core.set_presence(window.id(), true);
        // The window's heartbeat keeps it counted as on screen.
        let on_screen = |seconds: u64| {
            let core = core.clone();
            let id = window.id();
            async move {
                for _ in 0..seconds / 5 {
                    time::sleep(Duration::from_secs(5)).await;
                    core.heard_from(id);
                }
            }
        };
        on_screen(10).await;
        assert_eq!(protocol.listed(), 1, "asked once a window is on screen");
        assert_eq!(protocol.reads(), 1);
        on_screen(9 * 60).await;
        assert_eq!(protocol.listed(), 1);
        on_screen(60).await;
        assert_eq!(protocol.listed(), 2, "slow revisit while visible");
        assert_eq!(disk.listed(), 0, "a disk store never needs the agent");

        core.set_presence(window.id(), false);
        time::sleep(Duration::from_secs(3600)).await;
        assert_eq!(protocol.listed(), 2);
        assert_eq!(disk.reads() + protocol.reads(), 1, "nothing indexed twice");

        core.request_history_refresh();
        time::sleep(Duration::from_secs(10)).await;
        assert_eq!(disk.listed(), 1, "an explicit refresh asks every agent");
        assert_eq!(protocol.listed(), 3);
    }
}
