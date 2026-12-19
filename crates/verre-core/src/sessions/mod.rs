mod actor;
mod core_ops;
#[cfg(target_os = "linux")]
pub(crate) mod handoff;
mod lifecycle;
mod options;
pub(crate) mod receipts;
mod state;
#[cfg(test)]
mod tests;

use std::{
    collections::HashMap,
    sync::{atomic::AtomicU64, Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use tokio::sync::Mutex as AsyncMutex;
use verre_agent_api::Result;
use verre_proto::*;

use crate::{bad_request, now, Core};

pub(crate) use options::offers_fewer;
use state::Timeline;

pub(super) const DORMANT_THREADS: usize = 64;
pub(super) const RETAINED_EVENTS: usize = 256;
pub(super) const RETAINED_SENDS: usize = 256;
/// Soft uncompressed JSON byte cap for one page of timeline items (`threads.open` / `threads.items`).
/// At least one item is always returned so pagination always makes progress even on oversized items.
pub(super) const PAGE_BYTE_BUDGET: usize = 512 * 1024;
pub(super) const IDLE_OPTIONS_RETRY: Duration = Duration::from_secs(60);
pub(super) const IDLE_OPTIONS_RETRY_MAX: Duration = Duration::from_secs(30 * 60);

/// Option reads for idle threads in progress, and when an agent may be asked again after one
/// failed.
/// An agent, folder, and config epoch its idle options are read for.
pub(super) type OptionsFor = (String, Option<String>, u64);
/// Backoff key for idle option reads: `(agent_id, model_value)`. `None` tracks the default read.
pub(super) type RetryFor = (String, Option<String>);

#[derive(Default)]
pub(crate) struct IdleOptionReads {
    pub(super) waiting: HashMap<OptionsFor, Vec<(Arc<Thread>, ThreadSummary)>>,
    pub(crate) retry: HashMap<RetryFor, (Instant, Duration)>,
}

pub(super) static NEXT_FAILURE: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
pub(crate) struct Sessions(pub(super) Mutex<HashMap<String, Arc<Thread>>>);

#[derive(Clone, Copy)]
pub(super) enum Release<'a> {
    Idle(Duration),
    Restart,
    Edit(&'a verre_proto::rpc::ThreadRollbackParams),
    Detach { force: bool },
    Shutdown,
}

pub(crate) struct Thread {
    operations: AsyncMutex<()>,
    state: Mutex<Timeline>,
    core: Weak<Core>,
    /// Orders writes of remembered options, so a slower writer never replaces a newer report.
    options_write: Mutex<()>,
    /// Orders listings applied to this thread, so one read from the index earlier cannot land
    /// after a newer one.
    listing: Mutex<()>,
}

/// Options a new session started with, and the key of its agent's cache they belong under.
pub(super) type StartingOptions = (String, verre_proto::rpc::AgentOptionsResult);

pub(super) struct SideQuestion<'thread>(pub(super) &'thread Thread);

impl Drop for SideQuestion<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        state.side_questions = state.side_questions.saturating_sub(1);
    }
}

impl Sessions {
    pub(crate) fn get(&self, id: &str) -> Option<Arc<Thread>> {
        self.0.lock().unwrap().get(id).cloned()
    }

    pub(crate) fn remove(&self, id: &str) {
        self.0.lock().unwrap().remove(id);
    }

    pub(super) fn insert(&self, thread: Arc<Thread>) -> Arc<Thread> {
        let id = thread.state.lock().unwrap().summary.id.clone();
        let mut threads = self.0.lock().unwrap();
        let thread = threads.entry(id).or_insert(thread).clone();
        Self::trim(&mut threads);
        thread
    }

    fn trim(threads: &mut HashMap<String, Arc<Thread>>) {
        let mut dormant: Vec<_> = threads
            .iter()
            .filter(|(_, thread)| Arc::strong_count(thread) == 1)
            .filter_map(|(id, thread)| {
                let state = thread.state.lock().unwrap();
                state
                    .session
                    .is_none()
                    .then(|| (state.last_access.max(state.last_activity), id.clone()))
            })
            .collect();
        let evict = dormant.len().saturating_sub(DORMANT_THREADS);
        if evict > 0 {
            dormant.sort_unstable();
            for (_, id) in dormant.into_iter().take(evict) {
                threads.remove(&id);
            }
        }
    }

    pub(crate) async fn maintenance(&self, idle: Option<Duration>) {
        let mut tasks = tokio::task::JoinSet::new();
        for thread in self.snapshot() {
            tasks.spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(5), thread.maintain(idle)).await;
            });
        }
        while tasks.join_next().await.is_some() {}
        Self::trim(&mut self.0.lock().unwrap());
    }

    pub(crate) fn snapshot(&self) -> Vec<Arc<Thread>> {
        self.0.lock().unwrap().values().cloned().collect()
    }

    pub(crate) fn has_live(&self, agent_id: &str) -> bool {
        self.0.lock().unwrap().values().any(|thread| {
            let state = thread.state.lock().unwrap();
            state.summary.agent_id == agent_id && state.session.is_some()
        })
    }

    pub(crate) fn has_active_work(&self) -> bool {
        self.snapshot().into_iter().any(|thread| {
            let busy = matches!(
                thread.state.lock().unwrap().summary.status,
                ThreadStatus::Running | ThreadStatus::AwaitingInput
            );
            busy || thread.background_processes() > 0
        })
    }
}

pub(super) fn split_id(id: &str) -> Result<(&str, &str)> {
    id.split_once(':')
        .filter(|(agent, native)| !agent.is_empty() && !native.is_empty())
        .ok_or_else(|| bad_request("Expected a thread id of the form agent:native-id"))
}

pub(super) fn new_summary(
    agent_id: &str,
    native_id: &str,
    title: String,
    cwd: Option<String>,
) -> ThreadSummary {
    let timestamp = now();
    let mut summary = ThreadSummary {
        id: format!("{agent_id}:{native_id}"),
        agent_id: agent_id.into(),
        native_id: native_id.into(),
        title,
        preview: None,
        cwd,
        created_at: Some(timestamp),
        updated_at: timestamp,
        source: ThreadSource::Verre,
        origin: None,
        status: ThreadStatus::Idle,
        unseen_failure_id: None,
        live: false,
        has_background_tasks: None,
        resumable: true,
        parent: None,
        child_count: 0,
        model: None,
        archived: false,
        pinned: false,
        internal: false,
    };
    summary.internal = crate::storage::classified(&summary);
    summary
}

#[cfg(test)]
impl Sessions {
    pub(crate) fn insert_test_status(&self, core: &Arc<Core>, id: &str, status: ThreadStatus) {
        let mut summary = new_summary("codex", id, id.into(), None);
        summary.status = status;
        let state = Timeline::new(summary);
        self.insert(Arc::new(Thread::new(core, state)));
    }
}
