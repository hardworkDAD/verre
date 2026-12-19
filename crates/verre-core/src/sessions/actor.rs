use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use tokio::sync::{mpsc, Mutex as AsyncMutex};
use tokio_util::sync::CancellationToken;
use verre_agent_api::{AgentError, Result, Session, SessionEvent, Transcript};
use verre_proto::{rpc::*, *};

use crate::{bad_request, internal, links::Projection, not_found, page_limit, Core};

use super::{
    options::{remove_incompatible_option, shows_model},
    state::{estimated_item_bytes, searchable_markdown, Timeline},
    Release, Thread, PAGE_BYTE_BUDGET,
};

impl Thread {
    pub(crate) fn events_after(&self, seq: u64) -> Option<Vec<Arc<ServerEvent>>> {
        let state = self.state.lock().unwrap();
        let count = state.seq.saturating_sub(seq) as usize;
        let start = state.events.len().checked_sub(count)?;
        Some(state.events.iter().skip(start).cloned().collect())
    }

    pub(super) fn new(core: &Arc<Core>, state: Timeline) -> Self {
        Self {
            operations: AsyncMutex::new(()),
            state: Mutex::new(state),
            core: Arc::downgrade(core),
            options_write: Mutex::new(()),
            listing: Mutex::new(()),
        }
    }

    pub(super) fn core(&self) -> Arc<Core> {
        self.core
            .upgrade()
            .expect("core outlives thread operations")
    }

    pub(crate) fn is_live(&self) -> bool {
        self.state.lock().unwrap().session.is_some()
    }

    pub(crate) fn summary(&self) -> ThreadSummary {
        self.state.lock().unwrap().summary.clone()
    }

    pub(crate) fn updated_at(&self) -> i64 {
        self.state.lock().unwrap().summary.updated_at
    }

    pub(crate) fn history_reload_needed(&self) -> bool {
        self.state.lock().unwrap().history_reload_needed
    }

    pub(crate) fn live_overlay_into(&self, summary: &mut ThreadSummary) {
        let state = self.state.lock().unwrap();
        let live = &state.summary;
        if state.session.is_some() || live.status != ThreadStatus::Idle {
            summary.live = live.live;
            summary.has_background_tasks = live.has_background_tasks;
            summary.status = live.status;
            summary
                .unseen_failure_id
                .clone_from(&live.unseen_failure_id);
            if live.model.is_some() {
                summary.model.clone_from(&live.model);
            }
            summary.updated_at = summary.updated_at.max(live.updated_at);
        }
    }

    /// The thread's projection when it changed, and the key its items are filed under when they
    /// cover only part of the thread.
    pub(crate) fn take_projection(&self) -> Option<(ThreadSummary, Projection, Option<String>)> {
        let mut state = self.state.lock().unwrap();
        if !std::mem::take(&mut state.index_dirty) {
            return None;
        }
        let projection = Projection::from_items(
            &state.summary,
            state.items.iter().map(|item| {
                (
                    item.id.as_str(),
                    &item.kind,
                    item.ts,
                    item.turn_id.as_deref(),
                )
            }),
            Some(&state.native_children),
        );
        Some((
            state.summary.clone(),
            projection,
            state.history_part.clone(),
        ))
    }

    pub(crate) fn refresh_history(&self, mut summary: ThreadSummary, transcript: Transcript) {
        let core = self.core();
        let Ok(children) = core.store.children(&summary.id) else {
            return;
        };
        let mut state = self.state.lock().unwrap();
        if state.session.is_some()
            || state.index_dirty
            || state.history_reload_needed
            || state.store_behind(&transcript)
        {
            return;
        }
        state.set_children(children);
        if summary.created_at.is_none() {
            summary.created_at = state.summary.created_at;
        }
        let old = state.summary.clone();
        let usage_before = state.usage.clone();
        state.status = summary.status;
        summary.unseen_failure_id.clone_from(&old.unseen_failure_id);
        state.summary = summary;
        if (transcript.store_ids && state.session_items)
            || (state.history_part.is_some() && !transcript.items.is_empty())
        {
            state.rebuild(transcript);
            let thread = core.overlay(state.summary.clone());
            state.emit(&core, ThreadEvent::Summary { thread });
            return;
        }
        for event in state.merge_history(transcript.items) {
            state.emit(&core, event);
        }
        state.merge_history_usage(transcript.usage);
        if state.usage != usage_before {
            let usage = state.usage.clone();
            state.emit(&core, ThreadEvent::Usage { usage });
        }
        state.update_status();
        if state.summary != old {
            let thread = core.overlay(state.summary.clone());
            state.emit(&core, ThreadEvent::Summary { thread });
        }
    }

    /// Applies what the index now lists for this thread when its transcript is not reread:
    /// links, archive and hidden state, and, while no session is attached, whether it can be
    /// continued. Without the last one a thread opened while the agent called it read-only would
    /// keep refusing to send after the list and the client had recovered. The row is read here
    /// rather than taken from the caller, so a listing published late cannot undo a newer one.
    pub(crate) fn refresh_listing(&self) {
        let _listing = self.listing.lock().unwrap();
        let id = self.state.lock().unwrap().summary.id.clone();
        if let Ok(Some(listed)) = self.core().store.get(&id) {
            self.apply_listing(&listed);
        }
    }

    pub(super) fn apply_listing(&self, summary: &ThreadSummary) {
        let core = self.core();
        let Ok(children) = core.store.children(&summary.id) else {
            return;
        };
        let mut state = self.state.lock().unwrap();
        let resumable = if state.session.is_some() {
            state.summary.resumable
        } else {
            summary.resumable
        };
        let summary_changed = state.summary.parent != summary.parent
            || state.summary.child_count != summary.child_count
            || state.summary.internal != summary.internal
            || state.summary.archived != summary.archived
            || state.summary.resumable != resumable
            || (state.session.is_none() && state.summary.title != summary.title);
        if state.session.is_none() {
            state.summary.title.clone_from(&summary.title);
        }
        state.summary.archived = summary.archived;
        state.summary.parent.clone_from(&summary.parent);
        state.summary.child_count = summary.child_count;
        state.summary.internal = summary.internal;
        state.summary.resumable = resumable;
        if summary_changed {
            let thread = core.overlay(state.summary.clone());
            state.emit(&core, ThreadEvent::Summary { thread });
        }
        let previous = std::mem::take(&mut state.children);
        state.set_children(children);
        if previous == state.children {
            return;
        }
        let Timeline {
            items, children, ..
        } = &mut *state;
        let updated: Vec<_> = items
            .iter_mut()
            .filter_map(|item| {
                let ItemKind::ToolCall(call) = &mut item.kind else {
                    return None;
                };
                let current = children
                    .get(&call.call_id)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                if current == call.child_thread_ids {
                    return None;
                }
                call.child_thread_ids = current.to_vec();
                Some(item.clone())
            })
            .collect();
        for item in updated {
            state.emit(&core, ThreadEvent::ItemUpdated { item });
        }
    }

    pub(crate) fn snapshot(&self, limit: Option<u32>) -> ThreadOpenResult {
        let mut state = self.state.lock().unwrap();
        state.last_access = Instant::now();
        let page = state.page(state.items.len(), limit);
        ThreadOpenResult {
            thread: self.core().overlay(state.summary.clone()),
            items: page.items,
            has_more: page.has_more,
            seq: state.seq,
            options: state.options.clone(),
            commands: state.commands.clone(),
            usage: state.usage.clone(),
            queue: state.queue.iter().cloned().collect(),
        }
    }

    pub(crate) fn items(
        &self,
        before: u64,
        after: Option<u64>,
        limit: Option<u32>,
    ) -> ThreadItemsResult {
        let mut state = self.state.lock().unwrap();
        state.last_access = Instant::now();
        let end = state.items.partition_point(|item| item.ordinal < before);
        if let Some(after) = after {
            let start = state.items[..end].partition_point(|item| item.ordinal <= after);
            let latest = end.min(start + page_limit(limit, 200, 2000));
            let mut stop = start;
            let mut bytes = 0usize;
            while stop < latest {
                let item_bytes = estimated_item_bytes(&state.items[stop], PAGE_BYTE_BUDGET);
                if stop > start && bytes.saturating_add(item_bytes) > PAGE_BYTE_BUDGET {
                    break;
                }
                bytes = bytes.saturating_add(item_bytes);
                stop += 1;
            }
            return ThreadItemsResult {
                items: state.items[start..stop].to_vec(),
                has_more: stop < end,
            };
        }
        state.page(end, limit)
    }

    pub(crate) fn find(&self, query: &str) -> ThreadFindResult {
        let needle = query.to_lowercase();
        if needle.trim().is_empty() {
            return ThreadFindResult {
                matches: Vec::new(),
            };
        }
        let messages: Vec<_> = {
            let state = self.state.lock().unwrap();
            state
                .items
                .iter()
                .filter_map(|item| {
                    let text = match &item.kind {
                        ItemKind::UserMessage { content } => content
                            .iter()
                            .filter_map(|block| match block {
                                ContentBlock::Text { text } => Some(text.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n"),
                        ItemKind::AgentMessage { text, .. } => text.clone(),
                        _ => return None,
                    };
                    Some((
                        item.id.clone(),
                        item.ordinal,
                        text,
                        matches!(item.kind, ItemKind::AgentMessage { .. }),
                    ))
                })
                .collect()
        };
        let matches = messages
            .into_iter()
            .filter_map(|(item_id, ordinal, text, markdown)| {
                let text = if markdown {
                    searchable_markdown(&text)
                } else {
                    text
                };
                let count = text.to_lowercase().matches(&needle).count();
                (count > 0).then_some(ThreadFindMatch {
                    item_id,
                    ordinal,
                    count: count as u32,
                })
            })
            .collect();
        ThreadFindResult { matches }
    }

    pub(crate) fn turns(&self) -> ThreadTurnsResult {
        self.state.lock().unwrap().turns()
    }

    pub(super) fn listen(
        self: &Arc<Self>,
        generation: u64,
        cancel: CancellationToken,
        mut events: mpsc::UnboundedReceiver<SessionEvent>,
    ) {
        let thread = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let maybe = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return,
                    maybe = events.recv() => maybe,
                };
                let Some(event) = maybe else {
                    break;
                };
                let Some(thread) = thread.upgrade() else {
                    return;
                };
                if event == SessionEvent::AuthRequired {
                    let id = {
                        let state = thread.state.lock().unwrap();
                        if state.generation != generation || state.session.is_none() {
                            return;
                        }
                        state.summary.agent_id.clone()
                    };
                    if let Some(core) = thread.core.upgrade() {
                        core.set_agent_auth(&id, AuthState::Required).await;
                    }
                    continue;
                }
                if thread.core.upgrade().is_none() || !thread.handle(generation, event) {
                    return;
                }
                if thread.ready_to_send() {
                    let thread = thread.clone();
                    tokio::spawn(async move { thread.send_queued().await });
                }
            }
            if let Some(thread) = thread.upgrade() {
                if thread.core.upgrade().is_some() {
                    thread.handle(generation, SessionEvent::Closed { error: None });
                }
            }
        });
    }

    pub(super) fn handle(&self, generation: u64, event: SessionEvent) -> bool {
        let Some(core) = self.core.upgrade() else {
            return false;
        };
        let mut state = self.state.lock().unwrap();
        if state.generation != generation || state.session.is_none() {
            return false;
        }
        state.last_activity = Instant::now();
        let before = state.summary.clone();
        let status_before = state.status;
        let usage_before = state.usage.clone();
        let mut closed_session = None;
        let mut bump_updated = true;
        let event = match event {
            SessionEvent::TurnConfirmed { end_item_id } => {
                if !state.confirm_turn_end(end_item_id) {
                    return true;
                }
                core.publish(ServerEvent::ThreadCompleted {
                    thread: core.overlay(state.summary.clone()),
                });
                core.push_thread(&state.summary, crate::push::PushKind::Finished);
                let initial = state.vouch_confirmed(generation);
                drop(state);
                self.turn_confirmed(&core, generation, initial);
                return true;
            }
            SessionEvent::Item(draft) => {
                state.session_items = true;
                state.index_dirty |= matches!(
                    draft.kind,
                    ItemKind::UserMessage { .. }
                        | ItemKind::AgentMessage { .. }
                        | ItemKind::ToolCall(_)
                        | ItemKind::TurnEnd { .. }
                );
                if matches!(
                    draft.kind,
                    ItemKind::TurnEnd {
                        stop_reason: StopReason::Cancelled,
                        ..
                    }
                ) {
                    state.cancel_pending(&core, |item| {
                        item.turn_id.is_none() || item.turn_id == draft.turn_id
                    });
                }
                #[cfg(target_os = "linux")]
                if let Some(text) = core.handoff_capture.results() {
                    state.capture_handoff(&draft, text);
                }
                Some(state.item(draft))
            }
            SessionEvent::TextDelta { item_id, delta } => {
                state.index_dirty = true;
                state.delta(item_id, delta)
            }
            SessionEvent::UserMessageAlias { item_id, native_id } => {
                state.native_user_ids.insert(item_id, native_id);
                None
            }
            SessionEvent::Status(status) => {
                state.status = status;
                None
            }
            SessionEvent::BackgroundTasks(active) => {
                state.summary.has_background_tasks = active.then_some(true);
                bump_updated = false;
                None
            }
            SessionEvent::ToolOutcome {
                call_id,
                status,
                exit_code,
            } => state.settle_tool(&call_id, status, exit_code),
            SessionEvent::Title(title) => {
                state.summary.title = title;
                state.summary.internal = crate::storage::classified(&state.summary);
                None
            }
            SessionEvent::Model(model) => {
                state.summary.model = model;
                None
            }
            SessionEvent::Options(options) => {
                state.options_revision += 1;
                if state.options_live && state.options == options {
                    return true;
                }
                let changed = state.options != options;
                state.set_options(&options);
                changed.then_some(ThreadEvent::Options { options })
            }
            SessionEvent::Commands(commands) => {
                state.commands.clone_from(&commands);
                Some(ThreadEvent::Commands { commands })
            }
            SessionEvent::Usage(usage) => {
                if !usage.rate_limits.is_empty() {
                    core.record_agent_rate_limits(
                        &state.summary.agent_id,
                        usage.rate_limits.clone(),
                    );
                }
                state.usage = usage;
                None
            }
            SessionEvent::AuthRequired => None,
            SessionEvent::Closed { error } => {
                let was_active = state.active()
                    || state.summary.has_background_tasks == Some(true)
                    || !state.pending.is_empty()
                    || !state.queue.is_empty();
                let shutting_down = core.is_shutting_down();
                closed_session = state.session.take();
                state.cancel_listener();
                state.summary.live = false;
                state.summary.has_background_tasks = None;
                state.generation += 1;
                if !state.queue.is_empty() {
                    state.queue.clear();
                    state.emit(
                        &core,
                        ThreadEvent::Queue {
                            messages: Vec::new(),
                        },
                    );
                }
                state.cancel_pending(&core, |_| true);
                if error.is_some() && was_active && !shutting_down {
                    state.status = ThreadStatus::Error;
                    error.map(|text| state.notice(text))
                } else {
                    if let Some(text) = &error {
                        core.home
                            .log(&format!("Idle session {} closed: {text}", state.summary.id));
                    }
                    state.status = ThreadStatus::Idle;
                    bump_updated = false;
                    None
                }
            }
        };
        if let Some(event) = event {
            state.emit(&core, event);
        }
        if state.usage != usage_before {
            let usage = state.usage.clone();
            state.emit(&core, ThreadEvent::Usage { usage });
        }
        state.update_live_status(status_before);
        if before != state.summary {
            if bump_updated {
                state.changed(&core);
            } else {
                state.changed_without_bump(&core);
            }
        }
        let still_live = state.session.is_some();
        let lease_update = (before.status != state.summary.status || closed_session.is_some())
            .then(|| {
                (
                    state.summary.id.clone(),
                    if still_live {
                        state.summary.status
                    } else {
                        ThreadStatus::Idle
                    },
                    state.generation,
                )
            });
        if let Some(session) = closed_session {
            self.persist_log(&core, &state.summary.id, &session);
        }
        drop(state);
        if let Some((thread_id, status, generation)) = lease_update {
            core.sync_live_lease(&thread_id, status, generation);
        }
        self.remember_options(&core);
        still_live
    }

    pub(super) async fn attach(
        self: &Arc<Self>,
        change: Option<(&str, &str)>,
    ) -> Result<Arc<dyn Session>> {
        let summary = {
            let state = self.state.lock().unwrap();
            if let Some(session) = &state.session {
                let Some((id, _)) = change else {
                    return Ok(session.clone());
                };
                if !state.can_release_idle(Duration::ZERO) {
                    return Err(AgentError::new(
                        ErrorCode::Busy,
                        format!("Wait for the current turn to finish before changing {id}"),
                    ));
                }
            }
            state.summary.clone()
        };
        if change.is_some() && self.background_processes() > 0 {
            return Err(AgentError::new(
                ErrorCode::BackgroundWork,
                "Wait for the agent's background processes before restarting the session",
            ));
        }
        if !summary.resumable {
            return Err(AgentError::new(
                ErrorCode::NotResumable,
                "Thread is read-only",
            ));
        }
        let core = self.core();
        core.check_agent_enabled(&summary.agent_id)?;
        let (sink, events) = mpsc::unbounded_channel();
        let registry = core.registry();
        let agent = registry.get(&summary.agent_id)?;
        if change.is_some_and(|(id, _)| agent.resume_option_requires_detach(id)) {
            self.release(Release::Restart).await?;
        }
        let mut saved = core.home.read_state(|state| {
            state
                .threads
                .get(&summary.id)
                .map(|overlay| overlay.options.clone())
                .unwrap_or_default()
        });
        if summary.agent_id == "codex" && saved.contains_key("permissions") {
            saved.remove("sandbox");
        }
        if let Some((id, value)) = change {
            remove_incompatible_option(&summary.id, &mut saved, id);
            saved.insert(id.to_owned(), value.to_owned());
        }
        let chosen = saved.clone();
        let (launch, mut choices): (Vec<_>, Vec<_>) = saved
            .into_iter()
            .partition(|(id, _)| agent.resume_option_at_launch(id));
        let launch: BTreeMap<_, _> = launch.into_iter().collect();
        let result = core
            .user_agent_call_on(&registry, &summary.agent_id, || {
                agent.attach_with_options(
                    &summary.native_id,
                    summary.cwd.as_deref().map(Path::new),
                    launch.clone(),
                    sink.clone(),
                )
            })
            .await;
        if let Err(error) = &result {
            if change.is_none() && error.code == ErrorCode::NotResumable {
                let _listing = self.listing.lock().unwrap();
                let mut state = self.state.lock().unwrap();
                state.summary.resumable = false;
                state.changed(&core);
            }
        }
        let session = result?;
        if session.native_id() != summary.native_id {
            session.detach().await;
            return Err(internal("Agent attached to a different native session"));
        }
        let requested_options = if let Some((id, value)) = change {
            let options = session.current_options().unwrap_or_default();
            if !options
                .iter()
                .any(|option| option.id == id && option.current_value == value)
            {
                session.detach().await;
                return Err(bad_request(format!("Agent did not apply {id}={value}")));
            }
            if let Err(error) = Self::save_option(&core, &summary.id, id, value) {
                session.detach().await;
                return Err(error);
            }
            Some(options)
        } else {
            None
        };
        choices.sort_by_key(|(id, _)| match id.as_str() {
            "model" => 0,
            "mode" | "permissions" | "approvalPolicy" | "sandbox" => 1,
            _ => 2,
        });
        let mut restored = None;
        let mut stale = Vec::new();
        for (id, value) in choices {
            match core
                .user_agent_call_on(&registry, &summary.agent_id, || {
                    session.set_option(&id, &value)
                })
                .await
            {
                Ok(options) => restored = Some(options),
                Err(error) => {
                    core.home.log(&format!(
                        "Skipping unavailable saved option {id}={value} on {}: {error}",
                        summary.id
                    ));
                    stale.push((id, value));
                }
            }
        }
        if !stale.is_empty() {
            let note = stale
                .iter()
                .map(|(id, value)| format!("{id}={value}"))
                .collect::<Vec<_>>()
                .join(", ");
            let mut state = self.state.lock().unwrap();
            let event = state.info_notice(format!(
                "Skipped unavailable saved options on resume: {note}"
            ));
            state.emit(&core, event);
        }
        let vouched = restored
            .clone()
            .or_else(|| session.current_options())
            .filter(|options| {
                chosen
                    .iter()
                    .any(|(id, value)| shows_model(options, id, value))
            });
        if let Some(options) = restored {
            let _ = sink.send(SessionEvent::Options(options));
        }
        drop(sink);
        let previous = {
            let mut state = self.state.lock().unwrap();
            let previous = state.session.replace(session.clone());
            if let Some(previous) = &previous {
                state.generation += 1;
                self.persist_log(&core, &summary.id, previous);
            }
            state.unapplied_choices = stale;
            state.initial_options = None;
            let generation = state.generation;
            state.vouched_options = vouched.map(|options| (generation, options));
            if let Some(options) = requested_options {
                state.set_options(&options);
                state.emit(&core, ThreadEvent::Options { options });
            }
            state.summary.live = true;
            state.last_activity = Instant::now();
            state.raw_saved_at = None;
            state.changed(&core);
            let cancel = state.reset_listener();
            self.listen(state.generation, cancel, events);
            previous
        };
        self.remember_options(&core);
        if let Some(previous) = previous {
            previous.detach().await;
        }
        Ok(session)
    }

    pub(crate) async fn confirm_send(&self, key: &(String, String)) -> bool {
        let _operation = self.operations.lock().await;
        let (in_memory, thread_id) = {
            let state = self.state.lock().unwrap();
            (state.accepted_sends.contains(key), state.summary.id.clone())
        };
        in_memory || self.core().has_send_receipt(&thread_id, key)
    }

    pub(crate) async fn send(
        self: &Arc<Self>,
        content: Vec<ContentBlock>,
        attempt: Option<(String, String)>,
    ) -> Result<bool> {
        let _operation = self.operations.lock().await;
        let core = self.core();
        if let Some(key) = attempt.as_ref() {
            let (in_memory, thread_id) = {
                let state = self.state.lock().unwrap();
                (state.accepted_sends.contains(key), state.summary.id.clone())
            };
            if in_memory || core.has_send_receipt(&thread_id, key) {
                return Ok(false);
            }
        }
        let agent_id = self.state.lock().unwrap().summary.agent_id.clone();
        let steer = core
            .agent_info(&agent_id)
            .await?
            .capabilities
            .mid_turn_input;
        {
            let mut state = self.state.lock().unwrap();
            let awaiting_input = !state.pending.is_empty();
            let queue = state.session.as_ref().is_some_and(|session| {
                !state.queue.is_empty()
                    || ((state.active() || awaiting_input)
                        && !(steer && session.can_send_during_turn(&content, awaiting_input)))
            });
            if queue {
                if state.queue.len() >= 32 {
                    return Err(AgentError::new(
                        ErrorCode::Busy,
                        "Thread input queue is full",
                    ));
                }
                state.queue_seq += 1;
                let id = format!("q:{}", state.queue_seq);
                state.queue.push_back(QueuedMessage { id, content });
                let thread_id = state.summary.id.clone();
                let receipt = attempt.clone();
                state.record_send(attempt);
                let messages = state.queue.iter().cloned().collect();
                state.emit(&core, ThreadEvent::Queue { messages });
                drop(state);
                if let Some(key) = receipt {
                    core.record_send_receipt(&thread_id, &key);
                }
                return Ok(true);
            }
        }
        let session = self.attach(None).await?;
        self.send_now(&core, session, content).await?;
        let thread_id = {
            let mut state = self.state.lock().unwrap();
            state.record_send(attempt.clone());
            state.summary.id.clone()
        };
        if let Some(key) = attempt {
            core.record_send_receipt(&thread_id, &key);
        }
        Ok(true)
    }

    async fn send_now(
        &self,
        core: &Core,
        session: Arc<dyn Session>,
        content: Vec<ContentBlock>,
    ) -> Result<()> {
        let (thread_id, agent_id, generation, was_active) = {
            let mut state = self.state.lock().unwrap();
            state.last_activity = Instant::now();
            let was_active = state.active();
            state.status = ThreadStatus::Running;
            state.update_status();
            state.changed(core);
            (
                state.summary.id.clone(),
                state.summary.agent_id.clone(),
                state.generation,
                was_active,
            )
        };
        core.sync_live_lease(&thread_id, ThreadStatus::Running, generation);
        if let Err(error) = core
            .user_agent_call(&agent_id, || session.send(content.clone()))
            .await
        {
            let (agent_id, next_status) = {
                let mut state = self.state.lock().unwrap();
                if generation == state.generation {
                    let status_before = state.status;
                    if !was_active && state.status == ThreadStatus::Running {
                        state.status = ThreadStatus::Error;
                    }
                    let notice = state.notice(error.message.clone());
                    state.emit(core, notice);
                    state.update_live_status(status_before);
                    state.changed(core);
                }
                (state.summary.agent_id.clone(), state.summary.status)
            };
            core.sync_live_lease(&thread_id, next_status, generation);
            return core.auth_result(&agent_id, Err(error)).await;
        }
        Ok(())
    }

    fn ready_to_send(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.session.is_some() && !state.active() && !state.queue.is_empty()
    }

    async fn send_queued(&self) {
        let _operation = self.operations.lock().await;
        let Some(core) = self.core.upgrade() else {
            return;
        };
        loop {
            let (session, content) = {
                let mut state = self.state.lock().unwrap();
                if state.active() || state.queue.is_empty() {
                    return;
                }
                let Some(session) = state.session.clone() else {
                    return;
                };
                let queued = state.queue.pop_front().unwrap();
                let messages = state.queue.iter().cloned().collect();
                state.emit(&core, ThreadEvent::Queue { messages });
                (session, queued.content)
            };
            if self.send_now(&core, session, content).await.is_ok() {
                return;
            }
        }
    }

    pub(crate) fn cancel_queued(&self, queue_id: &str) -> Option<QueuedMessage> {
        let core = self.core();
        let mut state = self.state.lock().unwrap();
        let index = state.queue.iter().position(|entry| entry.id == queue_id)?;
        let cancelled = state.queue.remove(index)?;
        let messages = state.queue.iter().cloned().collect();
        state.emit(&core, ThreadEvent::Queue { messages });
        Some(cancelled)
    }

    pub(crate) async fn interrupt(&self, background_only: bool) -> Result<()> {
        let _operation = self.operations.lock().await;
        if background_only {
            let session = self.state.lock().unwrap().session.clone();
            if let Some(session) = session {
                session.stop_background_tasks().await?;
            }
            return Ok(());
        }
        let core = self.core();
        let session = {
            let mut state = self.state.lock().unwrap();
            if !state.queue.is_empty() {
                state.queue.clear();
                state.emit(
                    &core,
                    ThreadEvent::Queue {
                        messages: Vec::new(),
                    },
                );
            }
            state.session.clone()
        };
        if let Some(session) = session {
            session.interrupt().await?;
        }
        Ok(())
    }

    pub(crate) async fn respond(self: &Arc<Self>, params: ThreadRespondParams) -> Result<()> {
        let _operation = self.operations.lock().await;
        let (session, generation) = {
            let state = self.state.lock().unwrap();
            if !state.pending.contains_key(&params.request_id) {
                return Err(not_found("Request is no longer pending"));
            }
            (
                state
                    .session
                    .clone()
                    .ok_or_else(|| bad_request("Thread is not attached"))?,
                state.generation,
            )
        };
        session
            .respond(&params.request_id, params.resolution.clone())
            .await?;
        let core = self.core();
        let lease_update = {
            let mut state = self.state.lock().unwrap();
            if state.generation == generation {
                if let Some(event) = state.resolve(&params.request_id, params.resolution) {
                    state.emit(&core, event);
                    state.update_status();
                    state.changed(&core);
                    Some((
                        state.summary.id.clone(),
                        state.summary.status,
                        state.generation,
                    ))
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some((thread_id, status, generation)) = lease_update {
            core.sync_live_lease(&thread_id, status, generation);
        }
        if self.ready_to_send() {
            let thread = self.clone();
            tokio::spawn(async move { thread.send_queued().await });
        }
        Ok(())
    }

    pub(crate) fn set_native_title(&self, title: String) {
        let core = self.core();
        let mut state = self.state.lock().unwrap();
        if state.summary.title == title {
            return;
        }
        state.summary.title = title;
        state.summary.internal = crate::storage::classified(&state.summary);
        let thread = core.overlay(state.summary.clone());
        state.emit(&core, ThreadEvent::Summary { thread });
    }

    pub(crate) fn overlay_changed(&self) -> ThreadSummary {
        let core = self.core();
        let mut state = self.state.lock().unwrap();
        let thread = core.overlay(state.summary.clone());
        state.emit(
            &core,
            ThreadEvent::Summary {
                thread: thread.clone(),
            },
        );
        core.publish(ServerEvent::ThreadsUpserted {
            threads: vec![thread.clone()],
        });
        thread
    }

    pub(crate) fn acknowledge_failure(&self, failure_id: &str) -> ThreadSummary {
        let core = self.core();
        let mut state = self.state.lock().unwrap();
        if state.summary.status == ThreadStatus::Error
            && state.summary.unseen_failure_id.as_deref() == Some(failure_id)
        {
            state.summary.unseen_failure_id = None;
            if state.session.is_none()
                && failure_id == super::receipts::restart_failure_id(&state.summary.id)
            {
                state.summary.status = ThreadStatus::Idle;
                state.status = ThreadStatus::Idle;
            }
            state.changed_without_bump(&core);
        }
        core.overlay(state.summary.clone())
    }
}
