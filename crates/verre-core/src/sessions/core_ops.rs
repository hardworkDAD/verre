use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
    time::Instant,
};

use tokio::sync::mpsc;
use verre_agent_api::{AgentError, ItemDraft, Result, StartRequest};
use verre_proto::{rpc::*, *};

use crate::{internal, now, service::CachedOptions, Core};

use super::{
    new_summary, options::shows_model, split_id, state::Timeline, RetryFor, Thread,
    IDLE_OPTIONS_RETRY, IDLE_OPTIONS_RETRY_MAX,
};

impl Core {
    pub async fn open_thread(
        self: &Arc<Self>,
        id: &str,
        limit: Option<u32>,
    ) -> Result<ThreadOpenResult> {
        Ok(self.open(id, limit).await?.0)
    }

    pub(crate) async fn open(
        self: &Arc<Self>,
        id: &str,
        limit: Option<u32>,
    ) -> Result<(ThreadOpenResult, Arc<Thread>)> {
        let thread = self.thread(id).await.inspect_err(|error| {
            self.home
                .log(&format!("Opening {id} failed ({:?}): {error}", error.code));
        })?;
        let mut snapshot = thread.snapshot(limit);
        if !snapshot.thread.live && !thread.options_reported() {
            let (cached, from) = self.cached_thread_options(&snapshot.thread);
            if from == CachedOptions::Own || !cached.options.is_empty() {
                snapshot.options = cached.options;
            }
            if from == CachedOptions::Other {
                self.fill_idle_options(&thread, &snapshot.thread);
            }
            if !cached.commands.is_empty() {
                snapshot.commands = cached.commands;
            }
        }
        verre_agent_api::normalize_option_danger(&mut snapshot.options);
        Ok((snapshot, thread))
    }

    /// An idle thread whose agent has no options cached for its model yet (first use, another
    /// model, or after the cache was cleared) reads them the way a new thread does, so its
    /// composer shows the model and the choices that go with it before the session resumes. Only
    /// agents whose read is passive qualify: browsing history must not start an agent process or
    /// run the user's hooks. Threads of one agent and folder share one read, and after a failed
    /// read the agent is left alone for a while.
    fn fill_idle_options(self: &Arc<Self>, thread: &Arc<Thread>, summary: &ThreadSummary) {
        let Ok(agent) = self.registry().get(&summary.agent_id) else {
            return;
        };
        if !summary.resumable || !agent.options_are_passive() {
            return;
        }
        let cwd = summary.cwd.clone().filter(|cwd| Path::new(cwd).is_dir());
        let epoch = self.agent_config_epoch(&summary.agent_id);
        let key = (summary.agent_id.clone(), cwd.clone(), epoch);
        let default_retry_key = (summary.agent_id.clone(), None);
        {
            let mut reads = self.idle_options.lock().unwrap();
            if reads
                .retry
                .get(&default_retry_key)
                .is_some_and(|(at, _)| Instant::now() < *at)
            {
                return;
            }
            if let Some(waiting) = reads.waiting.get_mut(&key) {
                waiting.push((thread.clone(), summary.clone()));
                return;
            }
            reads
                .waiting
                .insert(key.clone(), vec![(thread.clone(), summary.clone())]);
        }
        let core = self.clone();
        let summary = summary.clone();
        tokio::spawn(async move {
            let record_backoff = |retry_key: RetryFor, ok: bool| {
                // Check config epoch before acquiring `idle_options` to keep lock ordering single-directional.
                if core.agent_config_epoch(&summary.agent_id) != epoch {
                    return;
                }
                let mut reads = core.idle_options.lock().unwrap();
                if ok {
                    reads.retry.remove(&retry_key);
                } else {
                    let delay = reads
                        .retry
                        .get(&retry_key)
                        .map_or(IDLE_OPTIONS_RETRY, |(_, delay)| {
                            (*delay * 2).min(IDLE_OPTIONS_RETRY_MAX)
                        });
                    reads
                        .retry
                        .insert(retry_key, (Instant::now() + delay, delay));
                }
            };
            let read = |selected: Option<BTreeMap<String, String>>| {
                core.agent_options(AgentOptionsParams {
                    agent_id: summary.agent_id.clone(),
                    cwd: cwd.clone(),
                    selected,
                    prepare: None,
                })
            };
            let result = read(None).await;
            record_backoff((summary.agent_id.clone(), None), result.is_ok());
            // Choices such as effort depend on the model, so each waiting thread's own model is
            // read too, including those of threads that join while the reads run.
            let model = result.as_ref().ok().and_then(|defaults| {
                defaults
                    .options
                    .iter()
                    .find(|option| option.category == ConfigCategory::Model)
                    .cloned()
            });
            let mut asked = BTreeSet::new();
            let waiting = loop {
                let models = {
                    let mut reads = core.idle_options.lock().unwrap();
                    let now = Instant::now();
                    let models: BTreeSet<_> = model
                        .iter()
                        .flat_map(|option| {
                            reads
                                .waiting
                                .get(&key)
                                .into_iter()
                                .flatten()
                                .filter_map(|(_, summary)| {
                                    core.home
                                        .read_state(|state| {
                                            state.threads.get(&summary.id).and_then(|overlay| {
                                                overlay.options.get(&option.id).cloned()
                                            })
                                        })
                                        .or_else(|| summary.model.clone())
                                })
                                .filter(|model| {
                                    model != &option.current_value
                                        && option
                                            .choices
                                            .iter()
                                            .any(|choice| &choice.value == model)
                                        && !reads
                                            .retry
                                            .get(&(summary.agent_id.clone(), Some(model.clone())))
                                            .is_some_and(|(at, _)| now < *at)
                                })
                                .map(|model| (option.id.clone(), model))
                        })
                        .filter(|choice| !asked.contains(choice))
                        .collect();
                    if models.is_empty() {
                        break reads.waiting.remove(&key).unwrap_or_default();
                    }
                    models
                };
                for (id, value) in models {
                    let ok = read(Some(BTreeMap::from([(id.clone(), value.clone())])))
                        .await
                        .is_ok();
                    record_backoff((summary.agent_id.clone(), Some(value.clone())), ok);
                    asked.insert((id, value));
                }
            };
            if result.is_ok() && core.agent_config_epoch(&summary.agent_id) == epoch {
                for (thread, summary) in waiting {
                    let (cached, from) = core.cached_thread_options(&summary);
                    if from != CachedOptions::Own {
                        thread.show_idle_options(&core, cached);
                    }
                }
            }
        });
    }
    pub(crate) async fn thread(self: &Arc<Self>, id: &str) -> Result<Arc<Thread>> {
        if let Some(thread) = self.sessions.get(id) {
            if thread.history_reload_needed() {
                thread.retry_history_reload().await?;
            }
            return Ok(thread);
        }
        let (agent_id, native_id) = split_id(id)?;
        let registry = self.registry();
        let agent = registry.get(agent_id)?;
        let indexed = self.store.get(id)?;
        let unknown = indexed.is_none();
        let summary = indexed.unwrap_or_else(|| {
            let mut summary = new_summary(agent_id, native_id, native_id.into(), None);
            summary.source = ThreadSource::Unknown;
            summary
        });
        let (transcript, became_read_only) = self
            .user_agent_call_on(&registry, agent_id, || {
                self.read_history_for_view(&agent, &summary, !unknown)
            })
            .await?;
        let (cached, _) = self.cached_thread_options(&summary);
        let mut state = Timeline::new(summary);
        state.options = cached.options;
        state.commands = cached.commands;
        state.set_children(self.store.children(id)?);
        if became_read_only {
            state.summary.resumable = false;
        } else if unknown && !matches!(agent_id, "claude" | "codex") {
            state.summary.resumable = self.agent_info(agent_id).await?.capabilities.resume;
        }
        if transcript
            .items
            .iter()
            .any(|draft| draft.id == crate::history::HISTORY_UNAVAILABLE)
        {
            state.history_part = Some(format!("part:{}", now()));
        }
        for draft in transcript.items {
            state.item(draft);
        }
        state.merge_history_usage(transcript.usage);
        state.update_status();
        if self.is_interrupted_by_restart(id) {
            let failure_id = super::receipts::restart_failure_id(id);
            state.item(ItemDraft {
                id: failure_id.clone(),
                ts: Some(now()),
                turn_id: None,
                kind: ItemKind::Notice {
                    level: NoticeLevel::Warning,
                    text: super::receipts::RESTART_INTERRUPTED_MESSAGE.into(),
                    detail: None,
                },
            });
            state.summary.status = ThreadStatus::Error;
            state.summary.unseen_failure_id = Some(failure_id);
        }
        let read_only_summary = became_read_only.then(|| state.summary.clone());
        let candidate = Arc::new(Thread::new(self, state));
        let thread = self.sessions.insert(Arc::clone(&candidate));
        if Arc::ptr_eq(&thread, &candidate) {
            if let Some(updated) = read_only_summary {
                self.thread_changed(updated);
            } else {
                thread.refresh_listing();
            }
        }
        Ok(thread)
    }

    pub(crate) async fn start(
        self: &Arc<Self>,
        params: ThreadStartParams,
    ) -> Result<(ThreadSummary, Arc<Thread>)> {
        self.check_agent_enabled(&params.agent_id)?;
        let registry = self.registry();
        let agent = registry.get(&params.agent_id)?;
        let title: String = params
            .content
            .iter()
            .find_map(|block| match block {
                ContentBlock::Text { text } if !text.trim().is_empty() => {
                    Some(verre_agent_api::prompt_title(text))
                }
                _ => None,
            })
            .unwrap_or_else(|| "New thread".into());
        let cwd = if params.cwd.trim().is_empty() {
            self.home.create_scratch_dir(&title)?
        } else {
            crate::files::directory(Path::new(&params.cwd))?
        };
        let (sink, events) = mpsc::unbounded_channel();
        let session = self
            .user_agent_call_on(&registry, &params.agent_id, || {
                agent.start(
                    StartRequest {
                        cwd: cwd.clone(),
                        content: params.content.clone(),
                        options: params.options.clone(),
                    },
                    sink.clone(),
                )
            })
            .await?;
        drop(sink);
        if session.native_id().is_empty() {
            session.detach().await;
            return Err(internal("Agent returned an empty native session id"));
        }
        let mut summary = new_summary(
            &params.agent_id,
            session.native_id(),
            title,
            Some(cwd.to_string_lossy().into_owned()),
        );
        summary.live = true;
        summary.status = ThreadStatus::Running;
        if let Err(error) = self.home.change_state(|state| {
            let overlay = state.threads.entry(summary.id.clone()).or_default();
            overlay.created_here = true;
            if !params.options.is_empty() {
                overlay.options = params.options.clone();
            }
        }) {
            self.home
                .log(&format!("Could not save thread choices: {error}"));
        }
        let mut initial_options = None;
        let mut options_before = None;
        if let Some(options) = session.initial_options() {
            match self
                .remember_initial_options(&params.agent_id, &cwd, options)
                .await
            {
                Ok(held) => {
                    if let Some((key, options, cached)) = held {
                        initial_options = Some((key, options));
                        options_before = Some(cached);
                    }
                }
                Err(error) => self
                    .home
                    .log(&format!("Could not cache new session options: {error}")),
            }
        }
        let (cached, _) = self.cached_thread_options(&summary);
        let mut state = Timeline::new(summary.clone());
        state.initial_options = initial_options;
        state.options_before = options_before;
        let auto_title = self.home.settings().auto_title
            && agent
                .snapshot()
                .is_some_and(|info| info.capabilities.session_management.auto_title);
        let opening_prompt = auto_title.then(|| {
            params
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } if !text.trim().is_empty() => Some(text.trim()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        });
        match session.current_options() {
            Some(options) => {
                if params
                    .options
                    .iter()
                    .any(|(id, value)| shows_model(&options, id, value))
                {
                    state.vouched_options = Some((state.generation, options.clone()));
                }
                state.set_options(&options);
            }
            None => state.show_options(&cached.options),
        }
        state.commands = cached.commands;
        state.session = Some(session.clone());
        let cancel = state.reset_listener();
        let summary = state.summary.clone();
        let candidate = Arc::new(Thread::new(self, state));
        let thread = self.sessions.insert(candidate.clone());
        if !Arc::ptr_eq(&thread, &candidate) {
            session.detach().await;
            return Err(internal("Agent reused a known native session id"));
        }
        self.thread_changed(summary.clone());
        self.sync_live_lease(&summary.id, summary.status, 0);
        self.publish_projects();
        thread.remember_options(self);
        thread.listen(0, cancel, events);
        if let Some(prompt) = opening_prompt.filter(|text| !text.is_empty()) {
            self.request_title(summary.clone(), prompt);
        }
        Ok((self.overlay(summary), thread))
    }

    pub(crate) async fn fork_thread(
        self: &Arc<Self>,
        params: ThreadForkParams,
    ) -> Result<(ThreadSummary, Arc<Thread>)> {
        let source = self.thread(&params.thread_id).await?;
        let (source_summary, source_items, source_commands) = {
            let state = source.state.lock().unwrap();
            if state.active() || !state.pending.is_empty() {
                return Err(AgentError::new(
                    ErrorCode::Busy,
                    "Wait for the current turn to finish before forking",
                ));
            }
            (
                state.summary.clone(),
                state.items.clone(),
                state.commands.clone(),
            )
        };
        if !source_summary.resumable {
            return Err(AgentError::new(
                ErrorCode::NotResumable,
                "Thread is read-only",
            ));
        }
        self.check_agent_enabled(&source_summary.agent_id)?;
        let registry = self.registry();
        let agent = registry.get(&source_summary.agent_id)?;
        let (sink, events) = mpsc::unbounded_channel();
        let session = self
            .user_agent_call_on(&registry, &source_summary.agent_id, || {
                agent.fork(
                    &source_summary.native_id,
                    source_summary.cwd.as_deref().map(Path::new),
                    params.turn_id.as_deref(),
                    sink.clone(),
                )
            })
            .await?;
        drop(sink);
        if session.native_id().is_empty() || session.native_id() == source_summary.native_id {
            session.detach().await;
            return Err(internal("Agent returned an invalid forked session id"));
        }
        let mut summary = new_summary(
            &source_summary.agent_id,
            session.native_id(),
            source_summary.title.clone(),
            source_summary.cwd.clone(),
        );
        summary.model.clone_from(&source_summary.model);
        summary.live = true;
        summary.status = ThreadStatus::Idle;
        self.remember_created_here(&summary.id);
        let native_items = self
            .read_history_items(&agent, &summary)
            .await
            .map(|transcript| transcript.items)
            .unwrap_or_default();
        let mut state = Timeline::new(summary.clone());
        let (cached, _) = self.cached_thread_options(&summary);
        match session.current_options() {
            Some(options) => state.set_options(&options),
            None => state.show_options(&cached.options),
        }
        state.commands = if !source_commands.is_empty() {
            source_commands
        } else {
            cached.commands
        };
        if !native_items.is_empty() {
            for draft in native_items {
                state.item(draft);
            }
        } else {
            let cut = params.turn_id.as_deref();
            for item in source_items {
                let stop = cut.is_some_and(|target| {
                    matches!(item.kind, ItemKind::TurnEnd { .. })
                        && item.turn_id.as_deref() == Some(target)
                });
                state.item(ItemDraft {
                    id: item.id,
                    ts: item.ts,
                    turn_id: item.turn_id,
                    kind: item.kind,
                });
                if stop {
                    break;
                }
            }
        }
        state.session = Some(session.clone());
        state.update_status();
        let cancel = state.reset_listener();
        let summary = state.summary.clone();
        let candidate = Arc::new(Thread::new(self, state));
        let thread = self.sessions.insert(candidate.clone());
        if !Arc::ptr_eq(&thread, &candidate) {
            session.detach().await;
            return Err(internal("Agent reused a known native session id"));
        }
        self.thread_changed(summary.clone());
        self.sync_live_lease(&summary.id, summary.status, 0);
        self.publish_projects();
        thread.remember_options(self);
        thread.listen(0, cancel, events);
        Ok((self.overlay(summary), thread))
    }
}
