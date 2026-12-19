use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use verre_agent_api::{AgentError, Result, Session};
use verre_proto::{rpc::*, *};

use crate::{bad_request, now, page_limit, Core};

use super::{Release, SideQuestion, Thread};

impl Thread {
    pub(crate) async fn detach(&self, force: bool) -> Result<()> {
        let _operation = self.operations.lock().await;
        let agent_id = self.state.lock().unwrap().summary.agent_id.clone();
        self.release(Release::Detach { force }).await?;
        let core = self.core();
        core.registry()
            .release_requested(&agent_id, || core.sessions.has_live(&agent_id))
            .await;
        Ok(())
    }

    pub(crate) async fn rollback(&self, params: &ThreadRollbackParams) -> Result<ThreadOpenResult> {
        let _operation = self.operations.lock().await;
        let summary = self.state.lock().unwrap().editable_history()?;
        let core = self.core();
        core.check_agent_enabled(&summary.agent_id)?;
        let registry = core.registry();
        let agent = registry.get(&summary.agent_id)?;
        if !agent.history_edit_capabilities().rollback_conversation {
            return Err(bad_request("Agent does not support conversation rollback"));
        }
        let _history_guard = core.history_edits.write().await;
        self.release(Release::Edit(params)).await?;
        let last_seen_native_id = {
            let state = self.state.lock().unwrap();
            state.check_rollback(params)?;
            state
                .native_user_ids
                .get(&params.last_seen_user_message_id)
                .map_or(params.last_seen_user_message_id.as_str(), String::as_str)
                .to_owned()
        };
        core.user_agent_call_on(&registry, &summary.agent_id, || {
            agent.rollback_conversation(
                &summary.native_id,
                summary.cwd.as_deref().map(Path::new),
                &params.before_turn_id,
                &last_seen_native_id,
            )
        })
        .await?;
        if let Err(error) = core.home.change_state(|state| {
            state
                .threads
                .entry(summary.id.clone())
                .or_default()
                .history_rolled_back = true;
        }) {
            core.home.log(&format!(
                "Could not record history rollback for {}: {error}",
                summary.id
            ));
        }
        self.reload_after_rollback(&summary).await?;
        Ok(self.snapshot(None))
    }

    pub(super) async fn retry_history_reload(&self) -> Result<()> {
        let _operation = self.operations.lock().await;
        let summary = {
            let state = self.state.lock().unwrap();
            if !state.history_reload_needed {
                return Ok(());
            }
            state.summary.clone()
        };
        let core = self.core();
        let _history_guard = core.history_edits.write().await;
        self.reload_after_rollback(&summary).await
    }

    async fn reload_after_rollback(&self, summary: &ThreadSummary) -> Result<()> {
        let core = self.core();
        let registry = core.registry();
        let transcript = core
            .user_agent_call_on(&registry, &summary.agent_id, || async {
                let agent = registry.get(&summary.agent_id)?;
                core.read_authoritative_history_items(&agent, summary).await
            })
            .await;
        let mut state = self.state.lock().unwrap();
        if transcript.is_ok() || !state.history_reload_needed {
            state.clear_items();
            let error = match transcript {
                Ok(transcript) => {
                    for draft in transcript.items {
                        state.item(draft);
                    }
                    state.merge_history_usage(transcript.usage);
                    None
                }
                Err(error) => Some(error),
            };
            state.history_reload_needed = error.is_some();
            state.update_status();
            state.index_dirty = true;
            state.summary.updated_at = state.summary.updated_at.max(now());
            state.events.clear();
            state.seq += 1;
            core.thread_changed(state.summary.clone());
            core.publish(ServerEvent::AppResync {});
            return error.map_or(Ok(()), Err).map_err(rollback_reload_error);
        }
        transcript.map(|_| ()).map_err(rollback_reload_error)
    }

    /// Runs beside the conversation, so it holds no operation lock while the agent answers.
    pub(crate) async fn side_question(self: &Arc<Self>, question: &str) -> Result<String> {
        let core = self.core();
        let agent_id = self.state.lock().unwrap().summary.agent_id.clone();
        if !core.agent_info(&agent_id).await?.capabilities.side_question {
            return Err(bad_request("Agent does not support side questions"));
        }
        let session = {
            let _operation = self.operations.lock().await;
            let session = self.attach(None).await?;
            self.state.lock().unwrap().side_questions += 1;
            session
        };
        let _pending = SideQuestion(self);
        let registry = core.registry();
        core.user_agent_call_on(&registry, &agent_id, || session.side_question(question))
            .await
    }

    pub(crate) async fn rewind_files(
        self: &Arc<Self>,
        user_message_id: &str,
        dry_run: bool,
    ) -> Result<RewindFilesResult> {
        let _operation = self.operations.lock().await;
        let summary = self.state.lock().unwrap().editable_history()?;
        let core = self.core();
        core.check_agent_enabled(&summary.agent_id)?;
        let registry = core.registry();
        let capabilities = registry.get(&summary.agent_id)?.history_edit_capabilities();
        if dry_run && !capabilities.preview_rewind_files {
            return Err(bad_request("Agent does not support file rewind previews"));
        }
        if !dry_run && !capabilities.rewind_files {
            return Err(bad_request("Agent does not support file rewind"));
        }
        let session = self.attach(None).await?;
        let _guard = registry.enter(&summary.agent_id, true).await?;
        session.rewind_files(user_message_id, dry_run).await
    }

    pub(crate) fn background_processes(&self) -> usize {
        let session = self.state.lock().unwrap().session.clone();
        session.map_or(0, |session| session.background_processes())
    }

    pub(super) async fn release(&self, reason: Release<'_>) -> Result<()> {
        let core = self.core();
        let idle = match reason {
            Release::Idle(duration) => Some(duration),
            Release::Restart => Some(Duration::ZERO),
            _ => None,
        };
        let agent_id = {
            let state = self.state.lock().unwrap();
            if state.session.is_none() {
                return Ok(());
            }
            if idle.is_some_and(|idle| !state.can_release_idle(idle)) {
                return Ok(());
            }
            state.summary.agent_id.clone()
        };
        let registry = core.registry();
        let _guard = if registry.get(&agent_id).is_ok() {
            registry.enter(&agent_id, false).await.ok()
        } else {
            None
        };
        let background = self.background_processes();
        let (session, id) = {
            let mut state = self.state.lock().unwrap();
            if let Release::Edit(params) = reason {
                state.check_rollback(params)?;
            }
            if background > 0 {
                match reason {
                    Release::Idle(_) => return Ok(()),
                    Release::Shutdown | Release::Detach { force: true } => {}
                    Release::Edit(params) if params.allow_background_release == Some(true) => {}
                    _ => {
                        return Err(AgentError::new(
                            ErrorCode::BackgroundWork,
                            format!("{background} background process(es) in this agent runtime are still running"),
                        ));
                    }
                }
            }
            if !matches!(reason, Release::Shutdown) && !state.pending.is_empty() {
                return Err(AgentError::new(
                    ErrorCode::Busy,
                    "Thread has unanswered requests",
                ));
            }
            if idle.is_some_and(|idle| !state.can_release_idle(idle)) {
                return Ok(());
            }
            let Some(session) = state.session.take() else {
                return Ok(());
            };
            state.cancel_listener();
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
            state.summary.live = false;
            state.summary.has_background_tasks = None;
            state.status = ThreadStatus::Idle;
            state.update_status();
            state.changed_without_bump(&core);
            (session, state.summary.id.clone())
        };
        core.clear_live_lease(&id);
        self.remember_options(&core);
        let reason = match reason {
            Release::Shutdown => "shutdown",
            Release::Edit(_) => "history edit",
            Release::Restart => "option change",
            Release::Idle(_) => "idle",
            Release::Detach { .. } => "user detach",
        };
        core.home.log(&format!(
            "Released {id} ({reason}); {background} background process(es) were running"
        ));
        session.detach().await;
        self.persist_log(&core, &id, &session);
        registry.request_release(&agent_id);
        Ok(())
    }

    pub(super) async fn maintain(&self, idle: Option<Duration>) {
        let Ok(_operation) = self.operations.try_lock() else {
            return;
        };
        if let Some(idle) = idle {
            let _ = self.release(Release::Idle(idle)).await;
        }
        let mut state = self.state.lock().unwrap();
        if let Some(session) = &state.session {
            if state
                .raw_saved_at
                .is_none_or(|saved| saved < state.last_activity)
            {
                self.persist_log(&self.core(), &state.summary.id, session);
                state.raw_saved_at = Some(Instant::now());
            }
        }
    }

    pub(crate) async fn shutdown(&self) {
        let _operation = self.operations.lock().await;
        let _ = self.release(Release::Shutdown).await;
    }

    pub(crate) fn raw(&self, params: ThreadRawParams) -> Result<ThreadRawResult> {
        let state = self.state.lock().unwrap();
        let core = self.core();
        let mut entries = if let Some(session) = &state.session {
            let entries = session.wire_log().snapshot();
            core.home.write_raw(&params.thread_id, &entries)?;
            entries
        } else {
            core.home.read_raw(&params.thread_id)?
        };
        let prefix = raw_prefix_len(&entries);
        let limit = page_limit(params.limit, 500, 5000).max(prefix);
        entries.drain(prefix..prefix.max(entries.len().saturating_sub(limit - prefix)));
        Ok(ThreadRawResult { entries })
    }

    pub(super) fn persist_log(&self, core: &Core, id: &str, session: &Arc<dyn Session>) {
        if let Err(error) = core.home.write_raw(id, &session.wire_log().snapshot()) {
            core.home.log(&format!("Wire log write failed: {error}"));
        }
    }
}

fn raw_prefix_len(entries: &[RawEntry]) -> usize {
    if !entries
        .first()
        .is_some_and(|entry| entry.direction == RawDirection::Spawn)
    {
        return 0;
    }
    let mut prefix = 1;
    let mut initialize = None;
    for entry in entries.iter().skip(1).take(3) {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&entry.text) else {
            break;
        };
        match value["method"].as_str() {
            Some("initialize") => initialize = value.get("id").cloned(),
            Some("initialized") => {}
            None if initialize.as_ref().is_some_and(|id| id == &value["id"]) => {}
            _ => break,
        }
        prefix += 1;
    }
    prefix
}

fn rollback_reload_error(error: AgentError) -> AgentError {
    AgentError::new(
        ErrorCode::DeliveryUnknown,
        format!(
            "Conversation was rolled back, but history reload failed: {}",
            error.message
        ),
    )
}
