use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};

use tokio_util::sync::CancellationToken;
use verre_agent_api::{AgentError, ItemDraft, Result, Session, Transcript};
use verre_proto::{rpc::*, *};

use crate::{bad_request, now, page_limit, Core};

use super::{
    options::offers_fewer, StartingOptions, NEXT_FAILURE, PAGE_BYTE_BUDGET, RETAINED_EVENTS,
    RETAINED_SENDS,
};

pub(super) struct Timeline {
    pub(super) summary: ThreadSummary,
    pub(super) session: Option<Arc<dyn Session>>,
    pub(super) listen_cancel: Option<CancellationToken>,
    pub(super) generation: u64,
    pub(super) last_activity: Instant,
    pub(super) last_access: Instant,
    pub(super) raw_saved_at: Option<Instant>,
    pub(super) status: ThreadStatus,
    pub(super) pending: HashMap<String, usize>,
    pub(super) queue: VecDeque<QueuedMessage>,
    pub(super) queue_seq: u64,
    pub(super) accepted_sends: VecDeque<(String, String)>,
    pub(super) options: Vec<ConfigOption>,
    pub(super) commands: Vec<SlashCommand>,
    pub(super) usage: ThreadUsage,
    pub(super) items: Vec<Item>,
    pub(super) by_id: HashMap<String, usize>,
    pub(super) seq: u64,
    pub(super) events: VecDeque<Arc<ServerEvent>>,
    pub(super) children: HashMap<String, Vec<String>>,
    pub(super) native_children: HashMap<String, Vec<String>>,
    pub(super) native_user_ids: HashMap<String, String>,
    pub(super) confirmed_turn_ends: HashSet<String>,
    #[cfg(target_os = "linux")]
    pub(super) handoff: super::handoff::HandoffLog,
    pub(super) index_dirty: bool,
    pub(super) history_part: Option<String>,
    pub(super) options_live: bool,
    pub(super) options_revision: u64,
    pub(super) options_dirty: bool,
    pub(super) options_before: Option<Vec<ConfigOption>>,
    pub(super) vouched_options: Option<(u64, Vec<ConfigOption>)>,
    pub(super) unapplied_choices: Vec<(String, String)>,
    pub(super) initial_options: Option<StartingOptions>,
    pub(super) history_reload_needed: bool,
    pub(super) side_questions: usize,
    pub(super) session_items: bool,
}

impl Timeline {
    pub(super) fn confirm_turn_end(&mut self, id: String) -> bool {
        self.by_id.get(&id).is_some_and(|&index| {
            matches!(
                self.items[index].kind,
                ItemKind::TurnEnd {
                    stop_reason: StopReason::EndTurn | StopReason::MaxTokens | StopReason::Refusal,
                    ..
                }
            )
        }) && self.confirmed_turn_ends.insert(id)
    }

    pub(super) fn settle_tool(
        &mut self,
        call_id: &str,
        status: ToolStatus,
        exit_code: Option<i32>,
    ) -> Option<ThreadEvent> {
        let item = self.items.iter().rfind(|item| {
            matches!(&item.kind, ItemKind::ToolCall(tool)
            if tool.call_id == call_id && tool.status == ToolStatus::InProgress)
        })?;
        let ItemKind::ToolCall(mut tool) = item.kind.clone() else {
            return None;
        };
        tool.status = status;
        if let Some(code) = exit_code {
            for block in &mut tool.content {
                if let ToolContent::Terminal { exit_code, .. } = block {
                    *exit_code = Some(code);
                }
            }
        }
        let draft = ItemDraft {
            id: item.id.clone(),
            ts: item.ts,
            turn_id: item.turn_id.clone(),
            kind: ItemKind::ToolCall(tool),
        };
        self.index_dirty = true;
        Some(self.item(draft))
    }

    pub(super) fn new(summary: ThreadSummary) -> Self {
        Self {
            status: summary.status,
            summary,
            session: None,
            listen_cancel: None,
            generation: 0,
            last_activity: Instant::now(),
            last_access: Instant::now(),
            raw_saved_at: None,
            pending: HashMap::new(),
            queue: VecDeque::new(),
            queue_seq: 0,
            accepted_sends: VecDeque::new(),
            options: Vec::new(),
            commands: Vec::new(),
            usage: ThreadUsage::default(),
            items: Vec::new(),
            by_id: HashMap::new(),
            seq: 0,
            events: VecDeque::new(),
            children: HashMap::new(),
            native_children: HashMap::new(),
            native_user_ids: HashMap::new(),
            confirmed_turn_ends: HashSet::new(),
            #[cfg(target_os = "linux")]
            handoff: Default::default(),
            index_dirty: false,
            history_part: None,
            options_live: false,
            options_revision: 0,
            options_dirty: false,
            options_before: None,
            vouched_options: None,
            unapplied_choices: Vec::new(),
            initial_options: None,
            history_reload_needed: false,
            side_questions: 0,
            session_items: false,
        }
    }

    pub(super) fn reset_listener(&mut self) -> CancellationToken {
        if let Some(previous) = self.listen_cancel.take() {
            previous.cancel();
        }
        let token = CancellationToken::new();
        self.listen_cancel = Some(token.clone());
        token
    }

    pub(super) fn cancel_listener(&mut self) {
        if let Some(previous) = self.listen_cancel.take() {
            previous.cancel();
        }
    }

    pub(super) fn record_send(&mut self, attempt: Option<(String, String)>) {
        if let Some(key) = attempt {
            if self.accepted_sends.len() == RETAINED_SENDS {
                self.accepted_sends.pop_front();
            }
            self.accepted_sends.push_back(key);
        }
    }

    pub(super) fn page(&self, end: usize, limit: Option<u32>) -> ThreadItemsResult {
        let earliest = end.saturating_sub(page_limit(limit, 200, 2000));
        let mut start = end;
        let mut bytes = 0usize;
        while start > earliest {
            let next = start - 1;
            let item_bytes = estimated_item_bytes(&self.items[next], PAGE_BYTE_BUDGET);
            if start < end && bytes.saturating_add(item_bytes) > PAGE_BYTE_BUDGET {
                break;
            }
            bytes = bytes.saturating_add(item_bytes);
            start = next;
        }
        ThreadItemsResult {
            items: self.items[start..end].to_vec(),
            has_more: start > 0,
        }
    }

    pub(super) fn active(&self) -> bool {
        matches!(
            self.status,
            ThreadStatus::Running | ThreadStatus::AwaitingInput
        ) || !self.pending.is_empty()
    }

    pub(super) fn editable_history(&self) -> Result<ThreadSummary> {
        if self.active() || !self.queue.is_empty() || self.side_questions > 0 {
            return Err(AgentError::new(
                ErrorCode::Busy,
                "Wait for the current turn, queued messages and side questions to finish before editing history",
            ));
        }
        if !self.summary.resumable {
            return Err(AgentError::new(
                ErrorCode::NotResumable,
                "Thread is read-only",
            ));
        }
        Ok(self.summary.clone())
    }

    pub(super) fn check_rollback(&self, params: &ThreadRollbackParams) -> Result<()> {
        self.editable_history()?;
        let mut messages = self
            .items
            .iter()
            .rev()
            .filter(|item| matches!(item.kind, ItemKind::UserMessage { .. }));
        if !messages
            .clone()
            .next()
            .is_some_and(|item| item.id == params.last_seen_user_message_id)
            || (self.session.is_some()
                && !messages.any(|item| item.turn_id.as_ref() == Some(&params.before_turn_id)))
        {
            return Err(bad_request(
                "The conversation changed. Reopen the message and try again",
            ));
        }
        Ok(())
    }

    pub(super) fn can_release_idle(&self, idle: Duration) -> bool {
        !self.active()
            && self.queue.is_empty()
            && self.side_questions == 0
            && self.last_activity.elapsed() >= idle
    }

    pub(super) fn set_children(&mut self, children: Vec<(String, ThreadParent)>) {
        self.children.clear();
        for (child, link) in children {
            if let Some(call_id) = link.call_id {
                self.children.entry(call_id).or_default().push(child);
            }
        }
    }

    fn decorate(&self, kind: &mut ItemKind) {
        if let ItemKind::ToolCall(call) = kind {
            call.child_thread_ids = self
                .children
                .get(&call.call_id)
                .cloned()
                .unwrap_or_default();
        }
    }

    pub(super) fn clear_items(&mut self) {
        self.items.clear();
        self.by_id.clear();
        self.pending.clear();
        self.native_children.clear();
        self.native_user_ids.clear();
        self.confirmed_turn_ends.clear();
        #[cfg(target_os = "linux")]
        {
            self.handoff = Default::default();
        }
        self.usage = ThreadUsage::default();
        self.status = ThreadStatus::Idle;
        self.session_items = false;
        self.history_part = None;
    }

    /// A store with its own item IDs has not yet recorded every prompt of the session that just
    /// ended, or the end of its last turn, so replacing the session's items with it would hide
    /// the latest turns.
    pub(super) fn store_behind(&self, transcript: &Transcript) -> bool {
        /// Prompts, and whether the last one's turn has ended.
        fn progress<'a>(
            kinds: impl DoubleEndedIterator<Item = &'a ItemKind> + Clone,
        ) -> (usize, bool) {
            let prompts = kinds
                .clone()
                .filter(|kind| matches!(kind, ItemKind::UserMessage { .. }))
                .count();
            let ended = kinds
                .rev()
                .take_while(|kind| !matches!(kind, ItemKind::UserMessage { .. }))
                .any(|kind| matches!(kind, ItemKind::TurnEnd { .. }));
            (prompts, ended)
        }
        if !transcript.store_ids || !self.session_items {
            return false;
        }
        let (stored, stored_ended) = progress(transcript.items.iter().map(|draft| &draft.kind));
        let (seen, seen_ended) = progress(self.items.iter().map(|item| &item.kind));
        stored < seen || (stored == seen && seen_ended && !stored_ended)
    }

    /// Replaces the timeline with stored history whose IDs cannot be matched to the session's.
    /// The sequence number it skips makes clients reopen the thread rather than patch it.
    pub(super) fn rebuild(&mut self, transcript: Transcript) {
        self.clear_items();
        for draft in transcript.items {
            self.item(draft);
        }
        self.merge_history_usage(transcript.usage);
        self.update_status();
        self.events.clear();
        self.seq += 1;
    }

    pub(super) fn merge_history_usage(&mut self, usage: ThreadUsage) {
        if usage.last_turn.is_some() {
            self.usage.last_turn = usage.last_turn;
        }
        if usage.total.is_some() {
            self.usage.total = usage.total;
        }
    }

    pub(super) fn merge_history(&mut self, mut drafts: Vec<ItemDraft>) -> Vec<ThreadEvent> {
        if drafts.iter().any(|draft| {
            draft
                .turn_id
                .as_deref()
                .is_some_and(|id| id.starts_with("replay:"))
        }) {
            self.align_acp_replay(&mut drafts);
        }
        let history_ids: HashSet<String> = drafts.iter().map(|draft| draft.id.clone()).collect();
        let history_turn_ids: HashSet<String> = drafts
            .iter()
            .filter_map(|draft| draft.turn_id.clone())
            .collect();
        let mut claimed: HashSet<String> = HashSet::new();
        let mut events = Vec::new();
        for mut draft in drafts {
            if !self.by_id.contains_key(&draft.id) {
                if let ItemKind::UserMessage { content } = &draft.kind {
                    let existing = self.items.iter().find(|item| {
                        !history_ids.contains(&item.id)
                            && !claimed.contains(&item.id)
                            && matches!(&item.kind, ItemKind::UserMessage { content: c } if c == content)
                            && (item.turn_id.is_none()
                                || draft.turn_id.is_none()
                                || item.turn_id == draft.turn_id
                                || item
                                    .turn_id
                                    .as_deref()
                                    .is_some_and(|tid| !history_turn_ids.contains(tid)))
                    });
                    if let Some(existing) = existing {
                        claimed.insert(existing.id.clone());
                        draft.id = existing.id.clone();
                        draft.ts = draft.ts.or(existing.ts);
                    }
                }
            }
            if let Some(existing) = self.by_id.get(&draft.id).map(|&index| &self.items[index]) {
                draft.ts = draft.ts.or(existing.ts);
                if self.summary.agent_id == "deepseek" {
                    if let (ItemKind::ToolCall(stored), ItemKind::ToolCall(live)) =
                        (&mut draft.kind, &existing.kind)
                    {
                        let mut merged = live.clone();
                        if !matches!(
                            live.status,
                            verre_proto::ToolStatus::Completed | verre_proto::ToolStatus::Failed
                        ) {
                            merged.status = stored.status;
                        }
                        if merged.input.is_none() {
                            merged.input = stored.input.take();
                        }
                        if merged.output.is_none() {
                            merged.output = stored.output.take();
                        }
                        if merged.content.is_empty() {
                            std::mem::swap(&mut merged.content, &mut stored.content);
                        }
                        *stored = merged;
                    }
                }
                if let (
                    ItemKind::TurnEnd {
                        usage, duration_ms, ..
                    },
                    ItemKind::TurnEnd {
                        usage: old_usage,
                        duration_ms: old_duration,
                        ..
                    },
                ) = (&mut draft.kind, &existing.kind)
                {
                    *usage = usage.take().or_else(|| old_usage.clone());
                    *duration_ms = duration_ms.or(*old_duration);
                }
            }
            self.decorate(&mut draft.kind);
            let unchanged = self.by_id.get(&draft.id).is_some_and(|index| {
                let item = &self.items[*index];
                item.kind == draft.kind && item.ts == draft.ts && item.turn_id == draft.turn_id
            });
            if !unchanged {
                events.push(self.apply_item(draft, true));
            }
        }
        events
    }

    fn matches_deepseek_image_message(&self, stored: &ItemKind, live: &ItemKind) -> bool {
        if self.summary.agent_id != "deepseek" {
            return false;
        }
        let (ItemKind::UserMessage { content: stored }, ItemKind::UserMessage { content: live }) =
            (stored, live)
        else {
            return false;
        };
        stored.len() == live.len()
            && stored.iter().zip(live).all(|(stored, live)| {
                stored == live
                    || matches!((stored, live), (
                ContentBlock::Image { mime_type: stored, data: None, uri: None },
                ContentBlock::Image { mime_type: live, .. }
            ) if stored == live)
            })
    }

    fn align_acp_replay(&self, drafts: &mut Vec<ItemDraft>) {
        let visible = |kind: &ItemKind| {
            matches!(
                kind,
                ItemKind::UserMessage { .. } | ItemKind::AgentMessage { .. }
            )
        };
        let mut messages = HashMap::new();
        let mut turns = HashMap::new();
        let native_ids: HashSet<_> = drafts.iter().map(|draft| draft.id.as_str()).collect();
        for (stored, live) in drafts
            .iter()
            .filter(|draft| visible(&draft.kind))
            .zip(self.items.iter().filter(|item| visible(&item.kind)))
        {
            if stored.id != live.id
                && ((stored.kind != live.kind
                    && !self.matches_deepseek_image_message(&stored.kind, &live.kind))
                    || native_ids.contains(live.id.as_str())
                    || self.by_id.contains_key(&stored.id))
            {
                break;
            }
            messages.insert(stored.id.clone(), live);
            if let (Some(stored_turn), Some(live_turn)) = (&stored.turn_id, &live.turn_id) {
                turns.insert(stored_turn.clone(), live_turn);
            }
        }
        let endings: HashMap<_, _> = self
            .items
            .iter()
            .filter(|item| matches!(item.kind, ItemKind::TurnEnd { .. }))
            .filter_map(|item| Some((item.turn_id.as_ref()?, item)))
            .collect();
        let mut represented_endings = HashSet::new();
        drafts.retain_mut(|draft| {
            if let Some(live) = messages.get(&draft.id) {
                draft.id.clone_from(&live.id);
                draft.ts = draft.ts.or(live.ts);
                if self.matches_deepseek_image_message(&draft.kind, &live.kind) {
                    draft.kind = live.kind.clone();
                }
            }
            if let Some(turn) = draft.turn_id.as_ref().and_then(|id| turns.get(id)) {
                draft.turn_id = Some((*turn).clone());
                if matches!(draft.kind, ItemKind::TurnEnd { .. }) {
                    if !represented_endings.insert(*turn) {
                        return false;
                    }
                    if let Some(live) = endings.get(turn) {
                        draft.id.clone_from(&live.id);
                        if let (
                            ItemKind::TurnEnd {
                                usage,
                                duration_ms,
                                stop_reason,
                            },
                            ItemKind::TurnEnd {
                                usage: old_usage,
                                duration_ms: old_duration,
                                stop_reason: old_reason,
                            },
                        ) = (&mut draft.kind, &live.kind)
                        {
                            *usage = usage.take().or_else(|| old_usage.clone());
                            *duration_ms = duration_ms.or(*old_duration);
                            *stop_reason = *old_reason;
                        }
                        draft.ts = draft.ts.or(live.ts);
                    }
                }
            }
            true
        });
    }

    pub(super) fn item(&mut self, draft: ItemDraft) -> ThreadEvent {
        self.apply_item(draft, false)
    }

    fn apply_item(&mut self, mut draft: ItemDraft, from_history: bool) -> ThreadEvent {
        if let ItemKind::ToolCall(call) = &draft.kind {
            if !call.child_thread_ids.is_empty() {
                self.native_children
                    .insert(call.call_id.clone(), call.child_thread_ids.clone());
            }
        }
        self.decorate(&mut draft.kind);
        let next = self.items.len();
        let index = *self.by_id.entry(draft.id.clone()).or_insert(next);
        let item = Item {
            id: draft.id,
            ordinal: index as u64 + 1,
            ts: draft.ts,
            turn_id: draft.turn_id,
            kind: draft.kind,
        };
        let update_turn_status = !from_history
            || index + 1 >= self.items.len()
            || !self.items[index + 1..]
                .iter()
                .any(|later| matches!(later.kind, ItemKind::TurnEnd { .. }));
        if let ItemKind::TurnEnd {
            stop_reason, usage, ..
        } = &item.kind
        {
            if update_turn_status {
                self.status = if *stop_reason == StopReason::Error {
                    ThreadStatus::Error
                } else {
                    ThreadStatus::Idle
                };
                if let Some(usage) = usage {
                    self.usage.last_turn = Some(usage.clone());
                }
            }
        }
        if let ItemKind::Request(request) = &item.kind {
            if request.resolution.is_none() {
                self.pending.insert(request.request_id.clone(), index);
            } else {
                self.pending.remove(&request.request_id);
            }
        }
        if index == next {
            self.items.push(item.clone());
            ThreadEvent::ItemAdded { item }
        } else {
            self.items[index] = item.clone();
            ThreadEvent::ItemUpdated { item }
        }
    }

    pub(super) fn delta(&mut self, item_id: String, delta: String) -> Option<ThreadEvent> {
        let index = *self.by_id.get(&item_id)?;
        match &mut self.items[index].kind {
            ItemKind::AgentMessage { text, .. } | ItemKind::Reasoning { text, .. } => {
                text.push_str(&delta)
            }
            _ => return None,
        }
        Some(ThreadEvent::TextDelta { item_id, delta })
    }

    pub(super) fn notice(&mut self, text: String) -> ThreadEvent {
        self.notice_with_level(NoticeLevel::Error, text)
    }

    pub(super) fn info_notice(&mut self, text: String) -> ThreadEvent {
        self.notice_with_level(NoticeLevel::Info, text)
    }

    fn notice_with_level(&mut self, level: NoticeLevel, text: String) -> ThreadEvent {
        self.item(ItemDraft {
            id: format!("verre:notice:{}", self.items.len()),
            ts: Some(now()),
            turn_id: None,
            kind: ItemKind::Notice {
                level,
                text,
                detail: None,
            },
        })
    }

    /// Options the agent's session reported; `remember_options` decides whether they are
    /// remembered for the thread.
    pub(super) fn set_options(&mut self, options: &[ConfigOption]) {
        self.show_options(options);
        self.options_live = true;
        self.options_dirty = true;
    }

    /// The agent confirmed a turn while this showed its options, so its session works: they are
    /// vouched for, and later reports are compared with them. Returns the options it started
    /// with, to cache for its agent unless it has offered more since.
    pub(super) fn vouch_confirmed(&mut self, generation: u64) -> Option<StartingOptions> {
        let options = self.options.clone();
        let initial = self
            .initial_options
            .take()
            .filter(|(_, initial)| !offers_fewer(&initial.options, &options));
        self.options_before = Some(options.clone());
        self.vouched_options = Some((generation, options));
        initial
    }

    /// Options shown until the session reports its own.
    pub(super) fn show_options(&mut self, options: &[ConfigOption]) {
        self.options = options.to_vec();
        if let Some(model) = options
            .iter()
            .find(|option| option.category == ConfigCategory::Model)
        {
            self.summary.model = Some(model.current_value.clone());
        }
    }

    pub(super) fn resolve(
        &mut self,
        id: &str,
        resolution: RequestResolution,
    ) -> Option<ThreadEvent> {
        let item = &mut self.items[self.pending.remove(id)?];
        if let ItemKind::Request(request) = &mut item.kind {
            request.resolution = Some(resolution);
        }
        if self.pending.is_empty() && self.status == ThreadStatus::AwaitingInput {
            self.status = ThreadStatus::Running;
        }
        Some(ThreadEvent::ItemUpdated { item: item.clone() })
    }

    pub(super) fn cancel_pending(&mut self, core: &Core, matches: impl Fn(&Item) -> bool) {
        let requests: Vec<_> = self
            .pending
            .iter()
            .filter(|&(_, index)| matches(&self.items[*index]))
            .map(|(id, _)| id.clone())
            .collect();
        for request in requests {
            if let Some(event) = self.resolve(&request, RequestResolution::Cancelled) {
                self.emit(core, event);
            }
        }
    }

    /// The user turns of the whole thread with short previews.
    pub(crate) fn turns(&self) -> ThreadTurnsResult {
        const PREVIEW: usize = 160;
        let preview = |text: &str| -> String {
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            match text.char_indices().nth(PREVIEW) {
                Some((at, _)) => format!("{}…", &text[..at]),
                None => text,
            }
        };
        let mut turns: Vec<ThreadTurn> = Vec::new();
        for item in &self.items {
            match &item.kind {
                ItemKind::UserMessage { content } => {
                    let text = content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join(" ");
                    turns.push(ThreadTurn {
                        item_id: item.id.clone(),
                        ordinal: item.ordinal,
                        prompt: preview(&text),
                        reply: None,
                    });
                }
                ItemKind::AgentMessage { text, .. } if !text.trim().is_empty() => {
                    if let Some(turn) = turns.last_mut() {
                        turn.reply = Some(preview(text));
                    }
                }
                _ => {}
            }
        }
        ThreadTurnsResult { turns }
    }

    pub(super) fn update_status(&mut self) {
        if self.status != ThreadStatus::Error {
            self.summary.unseen_failure_id = None;
        }
        self.summary.status = if self.pending.is_empty() {
            self.status
        } else {
            ThreadStatus::AwaitingInput
        };
    }

    pub(super) fn update_live_status(&mut self, previous: ThreadStatus) {
        if self.status == ThreadStatus::Error && previous != ThreadStatus::Error {
            self.summary.unseen_failure_id = Some(crate::home::secret(16).unwrap_or_else(|_| {
                let next = NEXT_FAILURE.fetch_add(1, Ordering::Relaxed);
                format!("{}:{next}", now())
            }));
        }
        self.update_status();
    }

    pub(super) fn emit(&mut self, core: &Core, event: ThreadEvent) {
        self.seq += 1;
        let event = Arc::new(ServerEvent::Thread {
            thread_id: self.summary.id.clone(),
            seq: self.seq,
            event,
        });
        if self.events.len() == RETAINED_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(event.clone());
        core.broadcast(event);
    }

    pub(super) fn changed(&mut self, core: &Core) {
        self.summary.updated_at = self.summary.updated_at.max(now());
        self.changed_without_bump(core);
    }

    pub(super) fn changed_without_bump(&mut self, core: &Core) {
        self.emit(
            core,
            ThreadEvent::Summary {
                thread: core.overlay(self.summary.clone()),
            },
        );
        core.thread_changed(self.summary.clone());
    }
}

pub(super) fn searchable_markdown(text: &str) -> String {
    use pulldown_cmark::{Event, Options, Parser, TagEnd};
    let mut visible = String::with_capacity(text.len());
    for event in Parser::new_ext(
        text,
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS,
    ) {
        match event {
            Event::Text(s) | Event::Code(s) | Event::Html(s) | Event::InlineHtml(s) => {
                visible.push_str(&s)
            }
            Event::End(
                TagEnd::Link | TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough,
            ) => (),
            Event::End(_) | Event::SoftBreak | Event::HardBreak | Event::Rule => visible.push('\n'),
            _ => (),
        }
    }
    visible
}

pub(super) fn estimated_item_bytes(item: &Item, cap: usize) -> usize {
    let cap = cap.saturating_add(1);
    let mut total = 128usize
        .saturating_add(item.id.len())
        .saturating_add(item.turn_id.as_deref().map_or(0, str::len))
        .min(cap);
    let add = |total: &mut usize, n: usize| {
        *total = total.saturating_add(n).min(cap);
    };
    match &item.kind {
        ItemKind::UserMessage { content } => {
            for block in content {
                match block {
                    ContentBlock::Text { text } => add(&mut total, text.len().saturating_add(32)),
                    ContentBlock::Image {
                        mime_type,
                        data,
                        uri,
                    } => {
                        add(&mut total, mime_type.len().saturating_add(48));
                        if let Some(data) = data {
                            add(&mut total, data.len());
                        }
                        if let Some(uri) = uri {
                            add(&mut total, uri.len());
                        }
                    }
                    ContentBlock::File { path, name } => {
                        add(&mut total, path.len().saturating_add(32));
                        if let Some(name) = name {
                            add(&mut total, name.len());
                        }
                    }
                }
                if total >= cap {
                    return cap;
                }
            }
        }
        ItemKind::AgentMessage { text, .. } | ItemKind::Reasoning { text, .. } => {
            add(&mut total, text.len().saturating_add(32));
        }
        ItemKind::ToolCall(tool) => {
            add(
                &mut total,
                tool.call_id
                    .len()
                    .saturating_add(tool.title.len())
                    .saturating_add(tool.name.as_deref().map_or(0, str::len))
                    .saturating_add(128),
            );
            if let Some(input) = &tool.input {
                let extra = estimated_json_bytes(input, cap.saturating_sub(total));
                add(&mut total, extra);
            }
            if total < cap {
                if let Some(output) = &tool.output {
                    let extra = estimated_json_bytes(output, cap.saturating_sub(total));
                    add(&mut total, extra);
                }
            }
            for block in &tool.content {
                if total >= cap {
                    return cap;
                }
                match block {
                    ToolContent::Text { text } => add(&mut total, text.len().saturating_add(32)),
                    ToolContent::Diff {
                        path,
                        old_text,
                        new_text,
                        unified,
                    } => {
                        add(&mut total, path.len().saturating_add(64));
                        if let Some(text) = old_text {
                            add(&mut total, text.len());
                        }
                        if let Some(text) = new_text {
                            add(&mut total, text.len());
                        }
                        if let Some(text) = unified {
                            add(&mut total, text.len());
                        }
                    }
                    ToolContent::Terminal {
                        command,
                        cwd,
                        output,
                        ..
                    } => {
                        add(&mut total, output.len().saturating_add(64));
                        if let Some(command) = command {
                            add(&mut total, command.len());
                        }
                        if let Some(cwd) = cwd {
                            add(&mut total, cwd.len());
                        }
                    }
                    ToolContent::Image { mime_type, data } => {
                        add(
                            &mut total,
                            mime_type
                                .len()
                                .saturating_add(data.len())
                                .saturating_add(48),
                        );
                    }
                }
            }
            for location in &tool.locations {
                add(&mut total, location.path.len().saturating_add(24));
            }
            for child in &tool.child_thread_ids {
                add(&mut total, child.len().saturating_add(4));
            }
        }
        ItemKind::Plan { entries } => {
            for entry in entries {
                add(&mut total, entry.content.len().saturating_add(32));
            }
        }
        ItemKind::Request(request) => {
            add(
                &mut total,
                request
                    .request_id
                    .len()
                    .saturating_add(request.title.len())
                    .saturating_add(request.detail.as_deref().map_or(0, str::len))
                    .saturating_add(256),
            );
        }
        ItemKind::Notice { text, detail, .. } => {
            add(&mut total, text.len().saturating_add(48));
            if let Some(detail) = detail {
                let extra = estimated_json_bytes(detail, cap.saturating_sub(total));
                add(&mut total, extra);
            }
        }
        ItemKind::TurnEnd { .. } => add(&mut total, 128),
    }
    total
}

fn estimated_json_bytes(value: &serde_json::Value, cap: usize) -> usize {
    let mut total = 0usize;
    let mut stack = vec![value];
    while let Some(node) = stack.pop() {
        let delta = match node {
            serde_json::Value::Null => 4,
            serde_json::Value::Bool(_) => 5,
            serde_json::Value::Number(_) => 12,
            serde_json::Value::String(text) => text.len().saturating_add(2),
            serde_json::Value::Array(items) => {
                stack.extend(items.iter());
                items.len().saturating_add(2)
            }
            serde_json::Value::Object(map) => {
                let mut overhead = 2usize;
                for (key, val) in map {
                    overhead = overhead.saturating_add(key.len()).saturating_add(4);
                    stack.push(val);
                }
                overhead
            }
        };
        total = total.saturating_add(delta);
        if total >= cap {
            return cap;
        }
    }
    total
}
