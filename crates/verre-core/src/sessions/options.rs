use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Instant,
};

use verre_agent_api::Result;
use verre_proto::{rpc::*, *};

use crate::Core;

use super::{StartingOptions, Thread};

impl Thread {
    pub(crate) fn invalidate_idle_options(&self, core: &Core, agents: &BTreeSet<String>) {
        let mut state = self.state.lock().unwrap();
        if state.session.is_some()
            || state.options_live
            || !agents.contains(&state.summary.agent_id)
        {
            return;
        }
        if !state.options.is_empty() {
            state.options.clear();
            state.emit(
                core,
                ThreadEvent::Options {
                    options: Vec::new(),
                },
            );
        }
        if !state.commands.is_empty() {
            state.commands.clear();
            state.emit(
                core,
                ThreadEvent::Commands {
                    commands: Vec::new(),
                },
            );
        }
    }

    /// This thread's options came from its session during this run, so they beat any cache.
    pub(crate) fn options_reported(&self) -> bool {
        self.state.lock().unwrap().options_live
    }

    /// Shows cached options and commands on a thread that has none, unless its session attached
    /// or reported its own in the meantime.
    pub(super) fn show_idle_options(&self, core: &Core, cached: AgentOptionsResult) {
        let mut state = self.state.lock().unwrap();
        if state.session.is_some() || state.options_live {
            return;
        }
        if !cached.options.is_empty() {
            let mut options = cached.options;
            verre_agent_api::normalize_option_danger(&mut options);
            if state.options != options {
                state.options.clone_from(&options);
                state.emit(core, ThreadEvent::Options { options });
            }
        }
        if state.commands.is_empty() && !cached.commands.is_empty() {
            state.commands.clone_from(&cached.commands);
            state.emit(
                core,
                ThreadEvent::Commands {
                    commands: cached.commands,
                },
            );
        }
    }

    /// A user explicitly asked for this conversation's native options. Browsing history must
    /// not call this: attaching can start the agent and load its native session.
    pub(crate) async fn prepare_options(self: &Arc<Self>) -> Result<OptionsResult> {
        let _operation = self.operations.lock().await;
        let session = self.attach(None).await?;
        let mut options = session
            .current_options()
            .unwrap_or_else(|| self.state.lock().unwrap().options.clone());
        verre_agent_api::normalize_option_danger(&mut options);
        Ok(OptionsResult { options })
    }

    pub(crate) async fn set_option(
        self: &Arc<Self>,
        params: ThreadSetOptionParams,
    ) -> Result<OptionsResult> {
        let _operation = self.operations.lock().await;
        let core = self.core();
        let (agent_id, live) = {
            let state = self.state.lock().unwrap();
            (state.summary.agent_id.clone(), state.session.is_some())
        };
        let registry = core.registry();
        let agent = registry.get(&agent_id)?;
        if !agent.resume_option_requires_detach(&params.option_id)
            && (live || !agent.resume_option_at_launch(&params.option_id))
        {
            let session = self.attach(None).await?;
            let (generation, revision) = {
                let state = self.state.lock().unwrap();
                (state.generation, state.options_revision)
            };
            let result = core
                .user_agent_call_on(&registry, &agent_id, || {
                    session.set_option(&params.option_id, &params.value)
                })
                .await;
            match result {
                Ok(options) => {
                    let returned = {
                        let _write = self.options_write.lock().unwrap();
                        Self::save_option(
                            &core,
                            &params.thread_id,
                            &params.option_id,
                            &params.value,
                        )?;
                        let mut state = self.state.lock().unwrap();
                        state
                            .unapplied_choices
                            .retain(|(id, _)| id != &params.option_id);
                        if state.generation != generation || state.session.is_none() {
                            return Ok(OptionsResult {
                                options: state.options.clone(),
                            });
                        }
                        let concurrent_update =
                            state.options_revision != revision && state.options != options;
                        let effective = if concurrent_update {
                            state.options.clone()
                        } else {
                            options
                        };
                        if shows_model(&effective, &params.option_id, &params.value) {
                            state.vouched_options = Some((generation, effective.clone()));
                        }
                        if !concurrent_update {
                            let changed = state.options != effective;
                            state.set_options(&effective);
                            state.last_activity = Instant::now();
                            if changed {
                                state.emit(
                                    &core,
                                    ThreadEvent::Options {
                                        options: effective.clone(),
                                    },
                                );
                            }
                        }
                        effective
                    };
                    self.remember_options(&core);
                    return Ok(OptionsResult { options: returned });
                }
                Err(error) if agent.retry_option_on_resume(&params.option_id, &error) => {}
                Err(error) => return Err(error),
            }
        }
        self.attach(Some((&params.option_id, &params.value)))
            .await?;
        let options = self.state.lock().unwrap().options.clone();
        Ok(OptionsResult { options })
    }

    /// Applies what a confirmed turn settles beyond the thread's own options: saved choices its
    /// session could not apply and does not offer are forgotten, and the options it started with
    /// are cached for its agent. Then the options it vouched for are remembered. Unapplied
    /// choices are taken under `options_write`, so a choice the user saves again meanwhile stays.
    pub(super) fn turn_confirmed(
        &self,
        core: &Core,
        generation: u64,
        initial: Option<StartingOptions>,
    ) {
        {
            let _write = self.options_write.lock().unwrap();
            let (id, forget) = {
                let mut state = self.state.lock().unwrap();
                let confirmed = state
                    .vouched_options
                    .as_ref()
                    .filter(|(vouched, _)| *vouched == generation && state.generation == generation)
                    .map(|(_, options)| options.clone());
                let mut forget = Vec::new();
                if let Some(options) = confirmed {
                    forget = std::mem::take(&mut state.unapplied_choices);
                    forget.retain(|(id, value)| !offers_choice(&options, id, value));
                }
                (state.summary.id.clone(), forget)
            };
            if !forget.is_empty() {
                let forgotten = core.home.change_state(|state| {
                    if let Some(overlay) = state.threads.get_mut(&id) {
                        for (key, value) in &forget {
                            if overlay.options.get(key) == Some(value) {
                                overlay.options.remove(key);
                            }
                        }
                    }
                });
                if let Err(error) = forgotten {
                    core.home.log(&format!(
                        "Could not forget unavailable choices of {id}: {error}"
                    ));
                }
            }
            if let Some((key, options)) = initial {
                if let Err(error) = core
                    .home
                    .change_state(|state| crate::service::cache_options(state, key, options))
                {
                    core.home
                        .log(&format!("Could not cache new session options: {error}"));
                }
            }
        }
        self.remember_options(core);
    }

    /// Keeps the options a live session last reported, so this thread shows them again after the
    /// agent is released or Verre restarts. Options that offer fewer than the thread showed
    /// before are held back until vouched for; if the session ends first, the thread shows and
    /// remembers the earlier ones again. Writers take `options_write` before reading the state,
    /// so the last writer always stores the newest report.
    pub(super) fn remember_options(&self, core: &Core) {
        let _write = self.options_write.lock().unwrap();
        let (summary, options, generation, before, vouched) = {
            let state = self.state.lock().unwrap();
            if !state.options_live || !state.options_dirty {
                return;
            }
            let vouched = state
                .vouched_options
                .as_ref()
                .is_some_and(|(generation, options)| {
                    *options == state.options
                        && (*generation == state.generation || state.session.is_none())
                });
            let held = state
                .options_before
                .as_ref()
                .is_some_and(|before| offers_fewer(&state.options, before));
            if held && !vouched && state.session.is_some() {
                return;
            }
            (
                state.summary.clone(),
                state.options.clone(),
                state.generation,
                state.options_before.clone(),
                vouched,
            )
        };
        let mut remembered = options;
        if !vouched {
            let before = before.unwrap_or_else(|| core.cached_thread_options(&summary).0.options);
            if offers_fewer(&remembered, &before) {
                let mut state = self.state.lock().unwrap();
                if state.generation != generation || state.options != remembered {
                    return;
                }
                if state.session.is_some() {
                    state.options_before = Some(before);
                    return;
                }
                remembered = shown_again(before, &remembered);
                verre_agent_api::normalize_option_danger(&mut remembered);
                state.options.clone_from(&remembered);
                let options = remembered.clone();
                state.emit(core, ThreadEvent::Options { options });
            }
        }
        {
            let mut state = self.state.lock().unwrap();
            if state.options == remembered {
                state.options_dirty = false;
                state.options_before = None;
            }
        }
        if let Err(error) = core.store.set_thread_options(&summary.id, &remembered) {
            self.state.lock().unwrap().options_dirty = true;
            core.home.log(&format!(
                "Could not remember options of {}: {error}",
                summary.id
            ));
        }
    }

    pub(super) fn save_option(core: &Core, thread_id: &str, id: &str, value: &str) -> Result<()> {
        core.home.change_state(|state| {
            let options = &mut state
                .threads
                .entry(thread_id.to_owned())
                .or_default()
                .options;
            remove_incompatible_option(thread_id, options, id);
            options.insert(id.to_owned(), value.to_owned());
        })
    }
}

/// Whether `options` are `before` with some options missing and none of their own, as an agent
/// that lost its backend reports them. A catalog that changed brings options of its own, so it
/// is remembered as reported.
pub(crate) fn offers_fewer(options: &[ConfigOption], before: &[ConfigOption]) -> bool {
    let has = |options: &[ConfigOption], id: &str| options.iter().any(|option| option.id == id);
    before.iter().any(|old| !has(options, &old.id))
        && options.iter().all(|option| has(before, &option.id))
}

/// Whether `options` show `value` as the model; an agent that lost its backend offers no models.
pub(super) fn shows_model(options: &[ConfigOption], id: &str, value: &str) -> bool {
    options.iter().any(|option| {
        option.id == id && option.category == ConfigCategory::Model && option.current_value == value
    })
}

pub(super) fn offers_choice(options: &[ConfigOption], id: &str, value: &str) -> bool {
    options
        .iter()
        .any(|option| option.id == id && option.choices.iter().any(|choice| choice.value == value))
}

/// The options a thread shows again when its session ended while showing `shown`, fewer than
/// `before`: `before`, with the options the session showed in place of the earlier ones, so a
/// choice made or refused during the session stays as the agent reported it.
pub(super) fn shown_again(before: Vec<ConfigOption>, shown: &[ConfigOption]) -> Vec<ConfigOption> {
    before
        .into_iter()
        .map(|earlier| {
            shown
                .iter()
                .find(|option| option.id == earlier.id)
                .cloned()
                .unwrap_or(earlier)
        })
        .collect()
}

pub(super) fn remove_incompatible_option(
    thread_id: &str,
    options: &mut BTreeMap<String, String>,
    id: &str,
) {
    if !thread_id.starts_with("codex:") {
        return;
    }
    match id {
        "permissions" => options.remove("sandbox"),
        "sandbox" => options.remove("permissions"),
        _ => None,
    };
}
