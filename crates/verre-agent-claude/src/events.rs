use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};

use serde_json::{json, Map, Value};
use verre_agent_api::{ItemDraft, SessionEvent};
use verre_proto::{
    ContentBlock, ItemKind, NoticeLevel, StopReason, ToolCall, ToolContent, ToolKind, ToolLocation,
    ToolStatus,
};

use crate::string;

#[derive(Default)]
pub(crate) struct Timeline {
    pub turn: Option<String>,
    last_assistant_uuid: Option<String>,
    last_assistant_ts: Option<i64>,
    historical: bool,
    notice_sequence: usize,
    calls: HashMap<String, Call>,
    streams: HashMap<Option<String>, Stream>,
    message_indices: HashMap<String, usize>,
    users: HashSet<String>,
    interrupted: bool,
    /// Background task ids and the calls that started them.
    tasks: HashMap<String, String>,
    /// Calls whose rendered `subagentItems` or fields changed since the last flush.
    dirty_calls: Vec<String>,
}

struct Call {
    draft: ItemDraft,
    parent: Option<String>,
    output: Option<Value>,
    children: Vec<ItemDraft>,
    positions: HashMap<String, usize>,
    background: bool,
    /// A task outcome reported before the call's own result.
    outcome: Option<Outcome>,
    dirty: bool,
}

#[derive(Clone, Copy)]
struct Outcome {
    status: ToolStatus,
    exit_code: Option<i32>,
}

#[derive(Default)]
struct Stream {
    message: String,
    blocks: HashMap<usize, StreamBlock>,
}

struct StreamBlock {
    draft: ItemDraft,
    emitted: bool,
}

impl Timeline {
    pub fn for_history() -> Self {
        Self {
            historical: true,
            ..Self::default()
        }
    }

    pub fn take_last_assistant_uuid(&mut self) -> Option<String> {
        self.last_assistant_ts = None;
        self.last_assistant_uuid.take()
    }

    pub fn take_interrupted(&mut self) -> bool {
        std::mem::take(&mut self.interrupted)
    }

    pub fn finish_history_turn(&mut self, events: &mut Vec<SessionEvent>) {
        let ts = self.last_assistant_ts;
        let interrupted = self.take_interrupted();
        let uuid = self
            .take_last_assistant_uuid()
            .or_else(|| self.turn.clone().filter(|_| interrupted));
        if let Some(uuid) = uuid {
            events.push(SessionEvent::Item(ItemDraft {
                id: format!("turn:{uuid}"),
                ts,
                turn_id: Some(uuid),
                kind: ItemKind::TurnEnd {
                    stop_reason: if interrupted {
                        StopReason::Cancelled
                    } else {
                        StopReason::EndTurn
                    },
                    usage: None,
                    duration_ms: None,
                },
            }));
        }
    }

    pub fn tool_turn(&self, id: &str) -> Option<String> {
        self.calls.get(id)?.draft.turn_id.clone()
    }

    pub fn user(&mut self, id: &str, content: Vec<ContentBlock>, events: &mut Vec<SessionEvent>) {
        self.message_user(id, content, None, None, events);
    }

    pub fn message(&mut self, row: &Value, parent: Option<&str>, events: &mut Vec<SessionEvent>) {
        let id = string(row, "uuid");
        let message = &row["message"];
        let content = &message["content"];
        let ts = timestamp(row);
        if row["type"] == "user" {
            for result in content.as_array().into_iter().flatten() {
                if result["type"] == "tool_result" {
                    self.complete_call(row, result, events);
                }
            }
            if synthetic_user(row) {
                return;
            }
            if id.is_some_and(|id| self.users.contains(id)) || row["isReplay"] == true {
                return;
            }
            let blocks = user_content(content);
            if let Some(injected) = injected_user(content, &blocks) {
                self.injected_notice(injected, id, parent, ts, events);
            } else if let Some(id) = id {
                self.message_user(id, blocks, parent, ts, events);
            }
        } else if row["type"] == "assistant" {
            let Some(id) = id else {
                return;
            };
            if parent.is_none() {
                self.last_assistant_uuid = Some(id.into());
                self.last_assistant_ts = ts;
            }
            let message_id = string(message, "id").unwrap_or(id);
            let mut index = row["apiBlockIndex"]
                .as_u64()
                .map(|index| index as usize)
                .unwrap_or_else(|| *self.message_indices.get(message_id).unwrap_or(&0));
            for block in content.as_array().into_iter().flatten() {
                let block_index = index;
                index += 1;
                let partial = self
                    .streams
                    .get_mut(&parent.map(str::to_owned))
                    .filter(|stream| stream.message == message_id)
                    .and_then(|stream| stream.blocks.remove(&block_index))
                    .filter(|block| block.emitted)
                    .map(|block| block.draft);
                if let Some(mut kind) = text_kind(block, false) {
                    if let ItemKind::Reasoning { text, .. } = &mut kind {
                        if text.trim().is_empty() {
                            let Some(ItemDraft {
                                kind: ItemKind::Reasoning { text: streamed, .. },
                                ..
                            }) = &partial
                            else {
                                continue;
                            };
                            text.clone_from(streamed);
                        }
                    }
                    let mut draft = partial.unwrap_or_else(|| {
                        self.draft(format!("{message_id}:{block_index}"), ts, kind.clone())
                    });
                    draft.kind = kind;
                    draft.ts = ts.or(draft.ts);
                    self.emit(draft, parent, events);
                } else if block["type"] == "tool_use" {
                    self.open_call(block, parent, ts, events);
                }
            }
            self.message_indices
                .entry(message_id.into())
                .and_modify(|known| *known = (*known).max(index))
                .or_insert(index);
        }
    }

    fn message_user(
        &mut self,
        id: &str,
        content: Vec<ContentBlock>,
        parent: Option<&str>,
        ts: Option<i64>,
        events: &mut Vec<SessionEvent>,
    ) {
        if content.is_empty() || !self.users.insert(id.into()) {
            return;
        }
        if parent.is_none() {
            if self.historical {
                self.finish_history_turn(events);
            } else {
                self.take_last_assistant_uuid();
                self.interrupted = false;
            }
            self.turn = Some(id.into());
        }
        self.emit(
            self.draft(id.to_owned(), ts, ItemKind::UserMessage { content }),
            parent,
            events,
        );
    }

    pub fn stream(&mut self, row: &Value, events: &mut Vec<SessionEvent>) {
        let parent = string(row, "parent_tool_use_id");
        let parent_key = parent.map(str::to_owned);
        let event = &row["event"];
        if event["type"] == "message_start" {
            if let Some(message) = string(&event["message"], "id") {
                self.streams.insert(
                    parent_key,
                    Stream {
                        message: message.to_owned(),
                        ..Stream::default()
                    },
                );
            }
            return;
        }
        let Some(index) = event["index"].as_u64().map(|index| index as usize) else {
            return;
        };
        if event["type"] == "content_block_start" {
            let Some(kind) = text_kind(&event["content_block"], true) else {
                return;
            };
            let Some(stream) = self.streams.get(&parent_key) else {
                return;
            };
            let draft = self.draft(format!("{}:{index}", stream.message), None, kind);
            let emitted =
                !matches!(&draft.kind, ItemKind::Reasoning { text, .. } if text.trim().is_empty());
            self.streams.get_mut(&parent_key).unwrap().blocks.insert(
                index,
                StreamBlock {
                    draft: draft.clone(),
                    emitted,
                },
            );
            if emitted {
                self.emit(draft, parent, events);
            }
        } else if event["type"] == "content_block_delta" {
            let delta = &event["delta"];
            let Some(delta) = (match string(delta, "type") {
                Some("text_delta") => string(delta, "text"),
                Some("thinking_delta") => string(delta, "thinking"),
                _ => None,
            })
            .filter(|delta| !delta.is_empty()) else {
                return;
            };
            let Some(block) = self
                .streams
                .get_mut(&parent_key)
                .and_then(|stream| stream.blocks.get_mut(&index))
            else {
                return;
            };
            if let ItemKind::AgentMessage { text, .. } | ItemKind::Reasoning { text, .. } =
                &mut block.draft.kind
            {
                text.push_str(delta);
                if !block.emitted && text.trim().is_empty() {
                    return;
                }
            }
            if let Some(parent_id) = parent.filter(|_| block.emitted) {
                let item_id = block.draft.id.clone();
                if self.append_child_delta(parent_id, &item_id, delta) {
                    return;
                }
                let draft = self
                    .streams
                    .get(&parent_key)
                    .and_then(|stream| stream.blocks.get(&index))
                    .map(|block| block.draft.clone());
                if let Some(draft) = draft {
                    self.emit(draft, parent, events);
                }
                return;
            }
            if !block.emitted || parent.is_some() {
                block.emitted = true;
                let draft = block.draft.clone();
                self.emit(draft, parent, events);
            } else {
                events.push(SessionEvent::TextDelta {
                    item_id: block.draft.id.clone(),
                    delta: delta.into(),
                });
            }
        }
    }

    pub fn finish_streams(&mut self, events: &mut Vec<SessionEvent>) {
        for (parent, stream) in std::mem::take(&mut self.streams) {
            for block in stream.blocks.into_values().filter(|block| block.emitted) {
                let mut draft = block.draft;
                if let ItemKind::AgentMessage { streaming, .. }
                | ItemKind::Reasoning { streaming, .. } = &mut draft.kind
                {
                    *streaming = false;
                }
                self.emit(draft, parent.as_deref(), events);
            }
        }
        if !self.historical {
            self.flush_dirty_calls(events);
        }
    }

    pub fn draft(&self, id: String, ts: Option<i64>, kind: ItemKind) -> ItemDraft {
        ItemDraft {
            id,
            ts,
            turn_id: self.turn.clone(),
            kind,
        }
    }

    fn injected_notice(
        &mut self,
        injected: InjectedUser,
        row_id: Option<&str>,
        parent: Option<&str>,
        ts: Option<i64>,
        events: &mut Vec<SessionEvent>,
    ) {
        let (id, level, text, detail) = match injected {
            InjectedUser::Task(body) => {
                let detail: Map<String, Value> =
                    ["task-id", "tool-use-id", "status", "summary", "output-file"]
                        .into_iter()
                        .filter_map(|tag| {
                            let (_, field) = body.split_once(&format!("<{tag}>"))?;
                            let (field, _) = field.split_once(&format!("</{tag}>"))?;
                            let field = field.trim();
                            (!field.is_empty()).then(|| (tag.into(), json!(field)))
                        })
                        .collect();
                let [call, status, summary] = ["tool-use-id", "status", "summary"]
                    .map(|key| detail.get(key).and_then(Value::as_str));
                let tasks = xml_values(&body, "task-id");
                let (id, level, text) = self.task_outcome(&tasks, call, status, summary, events);
                (id, level, text, Some(Value::Object(detail)))
            }
            InjectedUser::Stdout(body) if !body.trim().is_empty() => {
                (None, NoticeLevel::Info, body, None)
            }
            InjectedUser::Interrupted => {
                self.interrupted |= parent.is_none();
                return;
            }
            InjectedUser::Stdout(_) | InjectedUser::Silent => return,
        };
        let id = id.or_else(|| row_id.map(str::to_owned)).unwrap_or_else(|| {
            self.notice_sequence += 1;
            format!("claude-notice:{}", self.notice_sequence)
        });
        self.emit(
            self.draft(
                id,
                ts,
                ItemKind::Notice {
                    level,
                    text,
                    detail,
                },
            ),
            parent,
            events,
        );
    }

    /// Settles the call that started a background task and describes the outcome. The live stream
    /// and the transcript report it in different rows, so the notice id comes from the task.
    fn task_outcome(
        &mut self,
        tasks: &[&str],
        call: Option<&str>,
        status: Option<&str>,
        summary: Option<&str>,
        events: &mut Vec<SessionEvent>,
    ) -> (Option<String>, NoticeLevel, String) {
        let (label, settled) = match status {
            Some("failed" | "error") => ("Background task failed", Some(ToolStatus::Failed)),
            Some("killed" | "stopped") => ("Background task stopped", Some(ToolStatus::Cancelled)),
            Some("completed" | "success") => {
                ("Background task completed", Some(ToolStatus::Completed))
            }
            _ => ("Background task", None),
        };
        if let Some(status) = settled {
            let calls: Vec<_> = match call {
                Some(call) => vec![call.to_owned()],
                None => tasks
                    .iter()
                    .filter_map(|task| self.tasks.get(*task).cloned())
                    .collect(),
            };
            let exit_code = summary.and_then(trailing_exit_code);
            for call in calls {
                self.settle(&call, Outcome { status, exit_code }, events);
            }
        }
        let mut text = label.to_owned();
        if let Some(status) = status.filter(|_| settled.is_none()) {
            text.push_str(&format!(" ({status})"));
        }
        match summary {
            Some(summary) if status.is_none() => text = summary.to_owned(),
            Some(summary) => {
                text.push_str(": ");
                text.push_str(summary);
            }
            None => {}
        }
        let level = if settled == Some(ToolStatus::Failed) {
            NoticeLevel::Warning
        } else {
            NoticeLevel::Info
        };
        let id = tasks
            .first()
            .filter(|_| settled.is_some())
            .map(|task| format!("task:{task}:{}", status.unwrap_or_default()));
        (id, level, text)
    }

    /// Notifications that arrived during a turn are stored as queued prompts.
    pub fn queued_notification(
        &mut self,
        row: &Value,
        parent: Option<&str>,
        events: &mut Vec<SessionEvent>,
    ) {
        let prompt = &row["attachment"]["prompt"];
        if row["attachment"]["type"] != "queued_command" {
            return;
        }
        if let Some(task @ InjectedUser::Task(_)) = injected_user(prompt, &user_content(prompt)) {
            let (id, ts) = (string(row, "uuid"), timestamp(row));
            self.injected_notice(task, id, parent, ts, events);
        }
    }

    /// The stream also reports foreground agents here. Their own result already closes the call.
    fn task_notification(
        &mut self,
        row: &Value,
        parent: Option<&str>,
        events: &mut Vec<SessionEvent>,
    ) {
        let fields = ["task_id", "tool_use_id", "status", "summary"].map(|key| string(row, key));
        let [task, call, status, summary] = fields;
        let tasks: Vec<_> = task.into_iter().collect();
        let (id, level, text) = self.task_outcome(&tasks, call, status, summary, events);
        let background = call
            .and_then(|call| self.calls.get(call))
            .is_some_and(|call| call.background);
        let orphaned = status == Some("stopped")
            && (string(row, "reason") == Some("worker_restart")
                || summary.is_some_and(|summary| {
                    summary.starts_with("Orphaned by a previous Claude Code process exit")
                }));
        let Some(id) = id.filter(|_| background || orphaned) else {
            return;
        };
        let detail: Map<String, Value> =
            ["task-id", "tool-use-id", "status", "summary", "output-file"]
                .into_iter()
                .zip(fields.into_iter().chain([string(row, "output_file")]))
                .filter_map(|(key, value)| {
                    let value = value?.trim();
                    (!value.is_empty()).then(|| (key.into(), json!(value)))
                })
                .collect();
        let draft = self.draft(
            id,
            timestamp(row),
            ItemKind::Notice {
                level,
                text,
                detail: Some(Value::Object(detail)),
            },
        );
        self.emit(draft, parent, events);
    }

    fn settle(&mut self, id: &str, outcome: Outcome, events: &mut Vec<SessionEvent>) {
        let Some(call) = self.calls.get_mut(id) else {
            if !self.historical {
                events.push(SessionEvent::ToolOutcome {
                    call_id: id.into(),
                    status: outcome.status,
                    exit_code: outcome.exit_code,
                });
            }
            return;
        };
        if !call.background {
            call.outcome = Some(outcome);
            return;
        }
        let ItemKind::ToolCall(tool) = &mut call.draft.kind else {
            return;
        };
        if tool.status == ToolStatus::InProgress {
            outcome.apply(tool);
            let is_top_level = call.parent.is_none();
            self.mark_dirty(id);
            if !self.historical && is_top_level {
                self.flush_dirty_calls(events);
            }
        }
    }

    pub fn notice(&mut self, row: &Value, parent: Option<&str>, events: &mut Vec<SessionEvent>) {
        let Some(id) = string(row, "uuid") else {
            return;
        };
        let subtype = string(row, "subtype").unwrap_or_default();
        if subtype == "task_notification" {
            self.task_notification(row, parent, events);
            return;
        }
        let is_hook = matches!(subtype, "hook_started" | "hook_progress" | "hook_response");
        let outcome = string(row, "outcome");
        let exit_code = row["exit_code"].as_i64();
        let hook_failed = is_hook
            && (matches!(
                string(row, "level").or(outcome),
                Some("error" | "warning" | "cancelled")
            ) || outcome.is_some_and(|value| value != "success")
                || exit_code.is_some_and(|code| code != 0));
        let (text, detail) = match subtype {
            "hook_started" => return,
            "hook_progress" | "hook_response" => {
                let output = ["output", "stdout", "stderr"]
                    .into_iter()
                    .filter_map(|key| string(row, key))
                    .find(|text| !text.trim().is_empty());
                if output.is_none() && (subtype == "hook_progress" || !hook_failed) {
                    return;
                }
                let name = string(row, "hook_name").unwrap_or("Hook");
                let text = match output {
                    Some(output) => format!("{name}: {}", output.trim_end()),
                    None => match (outcome, exit_code) {
                        (Some(outcome), Some(code)) if code != 0 => {
                            format!("{name} ({outcome}, exit code {code})")
                        }
                        (Some(outcome), _) => format!("{name} ({outcome})"),
                        (None, Some(code)) if code != 0 => format!("{name} (exit code {code})"),
                        _ => format!("{name} ({})", subtype.trim_start_matches("hook_")),
                    },
                };
                (
                    text,
                    Some(
                        json!({"event": row["hook_event"], "outcome": row["outcome"], "exitCode": row["exit_code"]}),
                    ),
                )
            }
            "compact_boundary" | "microcompact_boundary" => (
                "Claude Code compacted the conversation".into(),
                row.get("compact_metadata")
                    .or_else(|| row.get("compactMetadata"))
                    .cloned(),
            ),
            "status" if row["status"] == "compacting" => {
                ("Claude Code is compacting the conversation".into(), None)
            }
            "local_command_output" | "informational" | "stop_hook_summary" | "api_error" => {
                let Some(text) = string(row, "content").or_else(|| string(row, "output")) else {
                    return;
                };
                (text.to_owned(), None)
            }
            _ => return,
        };
        let mut level = match string(row, "level").or(outcome) {
            Some("error") => NoticeLevel::Error,
            Some("warning" | "cancelled") => NoticeLevel::Warning,
            _ => NoticeLevel::Info,
        };
        if hook_failed && level == NoticeLevel::Info {
            level = NoticeLevel::Warning;
        }
        let id = if is_hook {
            string(row, "hook_id")
                .filter(|hook| !hook.is_empty())
                .map(|hook| format!("hook:{hook}"))
                .unwrap_or_else(|| id.into())
        } else {
            id.into()
        };
        self.emit(
            self.draft(
                id,
                timestamp(row),
                ItemKind::Notice {
                    level,
                    text,
                    detail,
                },
            ),
            parent,
            events,
        );
    }

    pub fn has_dirty_calls(&self) -> bool {
        !self.dirty_calls.is_empty()
    }

    /// Materializes every dirty call bottom-up so each parent serializes its `subagentItems` once.
    pub fn flush_dirty_calls(&mut self, events: &mut Vec<SessionEvent>) {
        if self.dirty_calls.is_empty() {
            return;
        }
        let dirty = std::mem::take(&mut self.dirty_calls);
        let mut ordered = Vec::with_capacity(dirty.len());
        for (order, id) in dirty.into_iter().enumerate() {
            if let Some(depth) = self.call_depth(&id) {
                ordered.push((depth, order, id));
            } else if let Some(call) = self.calls.get_mut(&id) {
                call.dirty = false;
            }
        }
        ordered.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        for (_, _, id) in ordered {
            let Some(call) = self.calls.get_mut(&id) else {
                continue;
            };
            call.dirty = false;
            if let ItemKind::ToolCall(tool) = &mut call.draft.kind {
                tool.output = if call.children.is_empty() {
                    call.output.clone()
                } else {
                    let children: Vec<_> = call
                        .children
                        .iter()
                        .map(|item| {
                            json!({
                                "id": item.id,
                                "ts": item.ts,
                                "turnId": item.turn_id,
                                "kind": item.kind,
                            })
                        })
                        .collect();
                    Some(json!({"result": call.output, "subagentItems": children}))
                };
            }
            let draft = call.draft.clone();
            let parent = call.parent.clone();
            if let Some(parent_id) = parent {
                self.upsert_child(&parent_id, draft);
            } else {
                events.push(SessionEvent::Item(draft));
            }
        }
    }

    fn emit(&mut self, draft: ItemDraft, parent: Option<&str>, events: &mut Vec<SessionEvent>) {
        let Some(parent) = parent else {
            events.push(SessionEvent::Item(draft));
            return;
        };
        self.ensure_parent(parent, draft.ts, events);
        self.upsert_child(parent, draft);
        self.mark_dirty(parent);
    }

    fn ensure_parent(&mut self, parent: &str, ts: Option<i64>, events: &mut Vec<SessionEvent>) {
        if !self.calls.contains_key(parent) {
            self.open_call(&json!({"id": parent, "name": "Agent"}), None, ts, events);
        }
    }

    fn upsert_child(&mut self, parent: &str, draft: ItemDraft) {
        let Some(call) = self.calls.get_mut(parent) else {
            return;
        };
        if let Some(position) = call.positions.get(&draft.id) {
            call.children[*position] = draft;
        } else {
            call.positions.insert(draft.id.clone(), call.children.len());
            call.children.push(draft);
        }
    }

    fn append_child_delta(&mut self, parent: &str, item_id: &str, delta: &str) -> bool {
        let Some(call) = self.calls.get_mut(parent) else {
            return false;
        };
        let Some(&position) = call.positions.get(item_id) else {
            return false;
        };
        if let ItemKind::AgentMessage { text, .. } | ItemKind::Reasoning { text, .. } =
            &mut call.children[position].kind
        {
            text.push_str(delta);
            self.mark_dirty(parent);
            true
        } else {
            false
        }
    }

    fn mark_dirty(&mut self, id: &str) {
        let mut seen = HashSet::new();
        let mut current = Some(id.to_owned());
        while let Some(call_id) = current {
            if !seen.insert(call_id.clone()) {
                break;
            }
            let Some(call) = self.calls.get_mut(&call_id) else {
                break;
            };
            let parent = call.parent.clone();
            if !call.dirty {
                call.dirty = true;
                self.dirty_calls.push(call_id);
            }
            current = parent;
        }
    }

    fn call_depth(&self, id: &str) -> Option<usize> {
        let mut depth = 0;
        let mut seen = HashSet::from([id]);
        let mut parent = self.calls.get(id)?.parent.as_deref();
        while let Some(ancestor) = parent {
            if !seen.insert(ancestor) {
                return None;
            }
            depth += 1;
            parent = self
                .calls
                .get(ancestor)
                .and_then(|call| call.parent.as_deref());
        }
        Some(depth)
    }

    fn open_call(
        &mut self,
        block: &Value,
        parent: Option<&str>,
        ts: Option<i64>,
        events: &mut Vec<SessionEvent>,
    ) {
        let Some(id) = string(block, "id").filter(|id| Some(*id) != parent) else {
            return;
        };
        if let Some(parent_id) = parent {
            self.ensure_parent(parent_id, ts, events);
        }
        let name = string(block, "name").unwrap_or("Tool");
        let input = block.get("input").cloned();
        let title = input
            .as_ref()
            .and_then(|input| string(input, "description"))
            .unwrap_or(name)
            .into();
        let locations = input
            .as_ref()
            .and_then(|input| string(input, "file_path"))
            .map(|path| {
                vec![ToolLocation {
                    path: path.into(),
                    line: None,
                }]
            })
            .unwrap_or_default();
        let draft = self.draft(
            id.into(),
            ts,
            ItemKind::ToolCall(ToolCall {
                call_id: id.into(),
                kind: tool_kind(name),
                name: Some(name.into()),
                title,
                status: ToolStatus::InProgress,
                input,
                output: None,
                content: Vec::new(),
                locations,
                child_thread_ids: Vec::new(),
            }),
        );
        let existed = self.calls.contains_key(id);
        let call = self.calls.entry(id.into()).or_insert_with(|| Call {
            draft: draft.clone(),
            parent: None,
            output: None,
            children: Vec::new(),
            positions: HashMap::new(),
            background: false,
            outcome: None,
            dirty: false,
        });
        if let (ItemKind::ToolCall(previous), ItemKind::ToolCall(mut current)) =
            (&call.draft.kind, draft.kind)
        {
            current.status = previous.status;
            current.content.clone_from(&previous.content);
            call.draft.kind = ItemKind::ToolCall(current);
        }
        call.draft.ts = ts.or(call.draft.ts);
        call.parent = parent.map(str::to_owned);
        let initial_draft = call.draft.clone();
        if let Some(parent_id) = parent {
            self.upsert_child(parent_id, initial_draft);
            self.mark_dirty(id);
        } else if !existed {
            events.push(SessionEvent::Item(initial_draft));
        } else {
            self.mark_dirty(id);
            if !self.historical {
                self.flush_dirty_calls(events);
            }
        }
    }

    fn complete_call(&mut self, row: &Value, result: &Value, events: &mut Vec<SessionEvent>) {
        let Some(id) = string(result, "tool_use_id") else {
            return;
        };
        let Some(call) = self.calls.get_mut(id) else {
            return;
        };
        let ItemKind::ToolCall(tool) = &mut call.draft.kind else {
            return;
        };
        let native = row
            .get("tool_use_result")
            .or_else(|| row.get("toolUseResult"));
        call.output = native
            .filter(|value| !value.is_null())
            .or_else(|| result.get("content"))
            .cloned();
        let failed = result["is_error"] == true;
        let launched = native.is_some_and(|native| {
            native["detachedToolCall"] == true || native["status"] == "async_launched"
        });
        let task = native.and_then(|native| {
            string(native, "backgroundTaskId")
                .or_else(|| string(native, "agentId").filter(|_| launched))
        });
        call.background = !failed && (launched || task.is_some());
        tool.status = if failed {
            ToolStatus::Failed
        } else if call.background {
            ToolStatus::InProgress
        } else {
            ToolStatus::Completed
        };
        tool.content = tool_content(&result["content"]);
        if let Some(command) = shell_command(tool) {
            tool.content = terminal_content(command, std::mem::take(&mut tool.content), failed);
        }
        if let Some(outcome) = call.outcome.take().filter(|_| call.background) {
            outcome.apply(tool);
        }
        let is_top_level = call.parent.is_none();
        let stopped = native
            .filter(|_| !failed && tool.name.as_deref() == Some("TaskStop"))
            .and_then(|native| string(native, "task_id"))
            .and_then(|task| self.tasks.get(task).cloned());
        if let Some(task) = task.filter(|_| call.background) {
            self.tasks.insert(task.into(), id.into());
        }
        self.mark_dirty(id);
        if !self.historical && is_top_level {
            self.flush_dirty_calls(events);
        }
        if let Some(stopped) = stopped {
            let outcome = Outcome {
                status: ToolStatus::Cancelled,
                exit_code: None,
            };
            self.settle(&stopped, outcome, events);
        }
    }
}

pub(crate) fn synthetic_user(row: &Value) -> bool {
    [
        "isSynthetic",
        "isMeta",
        "isVisibleInTranscriptOnly",
        "isCompactSummary",
    ]
    .iter()
    .any(|key| row[*key] == true)
}

pub(crate) enum InjectedUser {
    Task(String),
    Stdout(String),
    Interrupted,
    Silent,
}

pub(crate) fn injected_user(content: &Value, blocks: &[ContentBlock]) -> Option<InjectedUser> {
    if blocks.is_empty()
        || content
            .as_array()
            .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "file"))
    {
        return None;
    }
    let text = match blocks {
        [ContentBlock::Text { text }] => Cow::Borrowed(text.as_str()),
        _ => Cow::Owned(
            blocks
                .iter()
                .map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?
                .join("\n"),
        ),
    };
    let mut remaining = text.trim();
    if matches!(
        remaining,
        "[Request interrupted by user]" | "[Request interrupted by user for tool use]"
    ) {
        return Some(InjectedUser::Interrupted);
    }
    if let Some((body, "")) = xml_element(remaining, "task-notification") {
        return Some(InjectedUser::Task(body.into()));
    }
    if let Some((body, "")) = xml_element(remaining, "local-command-stdout") {
        return Some(InjectedUser::Stdout(body.into()));
    }
    let silent_tags = [
        "local-command-caveat",
        "command-name",
        "command-message",
        "command-args",
        "system-reminder",
    ];
    loop {
        let (_, tail) = silent_tags
            .iter()
            .find_map(|tag| xml_element(remaining, tag))?;
        remaining = tail.trim_start();
        if remaining.is_empty() {
            return Some(InjectedUser::Silent);
        }
    }
}

fn xml_element<'a>(text: &'a str, tag: &str) -> Option<(&'a str, &'a str)> {
    text.strip_prefix('<')?
        .strip_prefix(tag)?
        .strip_prefix('>')?
        .split_once(&format!("</{tag}>"))
}

fn xml_values<'a>(mut text: &'a str, tag: &str) -> Vec<&'a str> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut values = Vec::new();
    while let Some((_, rest)) = text.split_once(&open) {
        let Some((value, rest)) = rest.split_once(&close) else {
            break;
        };
        values.push(value.trim());
        text = rest;
    }
    values
}

pub(crate) fn user_content(content: &Value) -> Vec<ContentBlock> {
    if let Some(text) = content.as_str() {
        return vec![ContentBlock::Text { text: text.into() }];
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| match string(block, "type")? {
            "text" => Some(ContentBlock::Text {
                text: string(block, "text")?.into(),
            }),
            "image" => {
                let source = &block["source"];
                Some(ContentBlock::Image {
                    mime_type: string(source, "media_type").unwrap_or("image/*").into(),
                    data: string(source, "data").map(str::to_owned),
                    uri: string(source, "url").map(str::to_owned),
                })
            }
            _ => None,
        })
        .collect()
}

fn text_kind(block: &Value, streaming: bool) -> Option<ItemKind> {
    match string(block, "type")? {
        "text" => Some(ItemKind::AgentMessage {
            text: string(block, "text").unwrap_or_default().into(),
            streaming,
        }),
        "thinking" => Some(ItemKind::Reasoning {
            text: string(block, "thinking").unwrap_or_default().into(),
            streaming,
        }),
        _ => None,
    }
}

fn tool_kind(name: &str) -> ToolKind {
    match name {
        "Read" | "NotebookRead" => ToolKind::Read,
        "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => ToolKind::Edit,
        "Grep" | "Glob" | "WebSearch" | "ToolSearch" => ToolKind::Search,
        "Bash" | "PowerShell" | "TaskOutput" => ToolKind::Execute,
        "WebFetch" => ToolKind::Fetch,
        "Agent" | "Task" => ToolKind::Agent,
        "EnterPlanMode" | "ExitPlanMode" | "TodoWrite" => ToolKind::Think,
        _ if name.starts_with("mcp__") => ToolKind::Mcp,
        _ => ToolKind::Other,
    }
}

fn tool_content(content: &Value) -> Vec<ToolContent> {
    if let Some(text) = content.as_str() {
        return vec![ToolContent::Text { text: text.into() }];
    }
    user_content(content)
        .into_iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(ToolContent::Text { text }),
            ContentBlock::Image {
                mime_type,
                data: Some(data),
                ..
            } => Some(ToolContent::Image { mime_type, data }),
            _ => None,
        })
        .collect()
}

impl Outcome {
    fn apply(self, tool: &mut ToolCall) {
        tool.status = self.status;
        for content in &mut tool.content {
            if let ToolContent::Terminal { exit_code, .. } = content {
                *exit_code = self.exit_code.or(*exit_code);
            }
        }
    }
}

fn shell_command(tool: &ToolCall) -> Option<String> {
    let input = tool.input.as_ref()?;
    matches!(tool.name.as_deref(), Some("Bash" | "PowerShell"))
        .then(|| string(input, "command").map(str::to_owned))
        .flatten()
}

/// Claude returns a shell result as plain text that starts with `Exit code N` after a failure.
fn terminal_content(command: String, content: Vec<ToolContent>, failed: bool) -> Vec<ToolContent> {
    let mut text = String::new();
    let mut rest = Vec::new();
    for block in content {
        match block {
            ToolContent::Text { text: part } => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&part);
            }
            block => rest.push(block),
        }
    }
    let (exit_code, output) = match leading_exit_code(&text).filter(|_| failed) {
        Some((code, output)) => (Some(code), output.to_owned()),
        None => (None, text),
    };
    let terminal = ToolContent::Terminal {
        command: Some(command),
        cwd: None,
        output,
        exit_code,
    };
    std::iter::once(terminal).chain(rest).collect()
}

fn split_number(text: &str) -> Option<(i32, &str)> {
    let end = text
        .find(|character: char| !character.is_ascii_digit() && character != '-')
        .unwrap_or(text.len());
    Some((text[..end].parse().ok()?, &text[end..]))
}

fn leading_exit_code(text: &str) -> Option<(i32, &str)> {
    let (code, rest) = split_number(text.strip_prefix("Exit code ")?)?;
    let output = rest.trim_start_matches(['\r', '\n']);
    (rest.is_empty() || output.len() < rest.len()).then_some((code, output))
}

fn trailing_exit_code(text: &str) -> Option<i32> {
    let (_, rest) = text.rsplit_once("exit code ")?;
    split_number(rest).map(|(code, _)| code)
}

pub(crate) fn timestamp(row: &Value) -> Option<i64> {
    iso_millis(string(row, "timestamp")?)
}

pub(crate) fn iso_millis(text: &str) -> Option<i64> {
    let number = |start, end| text.get(start..end)?.parse::<i64>().ok();
    let year = number(0, 4)?;
    let month = number(5, 7)?;
    let day = number(8, 10)?;
    let hour = number(11, 13)?;
    let minute = number(14, 16)?;
    let second = number(17, 19)?;
    if !text.ends_with('Z') || !matches!(month, 1..=12) || !matches!(day, 1..=31) {
        return None;
    }
    let prior = year - 1;
    let years = prior * 365 + prior / 4 - prior / 100 + prior / 400;
    let months = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    let leap = month > 2 && year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = years - 719_162 + months[(month - 1) as usize] + day - 1 + i64::from(leap);
    let millis = if text.as_bytes().get(19) == Some(&b'.') {
        number(20, 23).unwrap_or_default()
    } else {
        0
    };
    Some((((days * 24 + hour) * 60 + minute) * 60 + second) * 1000 + millis)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_passing_hooks_are_omitted_while_output_and_failures_remain_visible() {
        let mut timeline = Timeline::default();
        let mut events = Vec::new();
        // Silent hook_started / hook_progress / passing hook_response stay out of the timeline.
        for row in [
            json!({
                "type": "system",
                "subtype": "hook_started",
                "hook_id": "silent-1",
                "hook_name": "PreToolUse:Bash",
                "hook_event": "PreToolUse",
                "uuid": "uuid-start",
            }),
            json!({
                "type": "system",
                "subtype": "hook_progress",
                "hook_id": "silent-1",
                "hook_name": "PreToolUse:Bash",
                "hook_event": "PreToolUse",
                "output": "   ",
                "uuid": "uuid-progress-empty",
            }),
            json!({
                "type": "system",
                "subtype": "hook_response",
                "hook_id": "silent-1",
                "hook_name": "PreToolUse:Bash",
                "hook_event": "PreToolUse",
                "output": "",
                "stdout": "",
                "stderr": "",
                "outcome": "success",
                "exit_code": 0,
                "uuid": "uuid-end",
            }),
        ] {
            timeline.notice(&row, None, &mut events);
        }
        assert!(events.is_empty());

        // Progress + response with output coalesce under the shared hook_id.
        timeline.notice(
            &json!({
                "type": "system",
                "subtype": "hook_progress",
                "hook_id": "session-1",
                "hook_name": "SessionStart",
                "hook_event": "SessionStart",
                "stdout": "loading ai-memory",
                "uuid": "uuid-prog",
            }),
            None,
            &mut events,
        );
        timeline.notice(
            &json!({
                "type": "system",
                "subtype": "hook_response",
                "hook_id": "session-1",
                "hook_name": "SessionStart",
                "hook_event": "SessionStart",
                "stdout": "ai-memory loaded",
                "outcome": "success",
                "exit_code": 0,
                "uuid": "uuid-resp",
            }),
            None,
            &mut events,
        );
        // Failed hook without output still surfaces as a warning/error.
        timeline.notice(
            &json!({
                "type": "system",
                "subtype": "hook_response",
                "hook_id": "failed-1",
                "hook_name": "PreToolUse:Bash",
                "hook_event": "PreToolUse",
                "outcome": "error",
                "exit_code": 2,
                "uuid": "uuid-fail",
            }),
            None,
            &mut events,
        );
        // Non-zero exit code without explicit error outcome upgrades to warning.
        timeline.notice(
            &json!({
                "type": "system",
                "subtype": "hook_response",
                "hook_name": "LegacyHook",
                "exit_code": 1,
                "uuid": "uuid-legacy",
            }),
            None,
            &mut events,
        );

        let notices: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                SessionEvent::Item(item) => match &item.kind {
                    ItemKind::Notice { level, text, .. } => {
                        Some((item.id.as_str(), *level, text.as_str()))
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(
            notices,
            [
                (
                    "hook:session-1",
                    NoticeLevel::Info,
                    "SessionStart: loading ai-memory"
                ),
                (
                    "hook:session-1",
                    NoticeLevel::Info,
                    "SessionStart: ai-memory loaded"
                ),
                (
                    "hook:failed-1",
                    NoticeLevel::Error,
                    "PreToolUse:Bash (error, exit code 2)"
                ),
                (
                    "uuid-legacy",
                    NoticeLevel::Warning,
                    "LegacyHook (exit code 1)"
                ),
            ]
        );
    }

    #[test]
    fn historical_subagent_items_batch_into_single_flush_and_preserve_nested_order() {
        let mut timeline = Timeline::for_history();
        let mut events = Vec::new();
        timeline.message(
            &json!({
                "type": "assistant",
                "uuid": "root-open",
                "message": {"id": "m0", "content": [
                    {"type": "tool_use", "id": "agent-1", "name": "Agent", "input": {"description": "Outer"}}
                ]}
            }),
            None,
            &mut events,
        );
        // Opening top-level call emits once to reserve its position in the transcript.
        assert_eq!(events.len(), 1);
        events.clear();

        // Emit 500 subagent items plus a nested depth-2 subagent call in the middle.
        for i in 0..250 {
            timeline.message(
                &json!({
                    "type": "assistant",
                    "uuid": format!("child-pre-{i}"),
                    "message": {"id": format!("cpre-{i}"), "content": [
                        {"type": "text", "text": format!("pre-{i}")}
                    ]}
                }),
                Some("agent-1"),
                &mut events,
            );
        }
        timeline.message(
            &json!({
                "type": "assistant",
                "uuid": "nested-open",
                "message": {"id": "mnest", "content": [
                    {"type": "tool_use", "id": "agent-2", "name": "Agent", "input": {"description": "Inner"}}
                ]}
            }),
            Some("agent-1"),
            &mut events,
        );
        timeline.message(
            &json!({
                "type": "assistant",
                "uuid": "grandchild",
                "message": {"id": "mgc", "content": [
                    {"type": "text", "text": "deep leaf"}
                ]}
            }),
            Some("agent-2"),
            &mut events,
        );
        for i in 0..250 {
            timeline.message(
                &json!({
                    "type": "assistant",
                    "uuid": format!("child-post-{i}"),
                    "message": {"id": format!("cpost-{i}"), "content": [
                        {"type": "text", "text": format!("post-{i}")}
                    ]}
                }),
                Some("agent-1"),
                &mut events,
            );
        }
        // No eager O(N^2) emissions while accumulating subagent rows.
        assert!(events.is_empty());
        assert!(timeline.has_dirty_calls());

        timeline.flush_dirty_calls(&mut events);
        assert!(!timeline.has_dirty_calls());
        assert_eq!(events.len(), 1);
        let SessionEvent::Item(item) = &events[0] else {
            panic!("expected flushed parent item");
        };
        assert_eq!(item.id, "agent-1");
        let ItemKind::ToolCall(call) = &item.kind else {
            panic!("expected tool call");
        };
        let children = call.output.as_ref().unwrap()["subagentItems"]
            .as_array()
            .unwrap();
        assert_eq!(children.len(), 501);
        assert_eq!(children[0]["kind"]["text"], "pre-0");
        assert_eq!(children[249]["kind"]["text"], "pre-249");
        assert_eq!(children[250]["id"], "agent-2");
        assert_eq!(
            children[250]["kind"]["output"]["subagentItems"][0]["kind"]["text"],
            "deep leaf"
        );
        assert_eq!(children[251]["kind"]["text"], "post-0");
        assert_eq!(children[500]["kind"]["text"], "post-249");
    }

    #[test]
    fn live_subagent_stream_deltas_coalesce_until_flush_or_completion() {
        let mut timeline = Timeline::default();
        let mut events = Vec::new();
        timeline.message(
            &json!({
                "type": "assistant",
                "uuid": "root",
                "message": {"id": "m0", "content": [
                    {"type": "tool_use", "id": "agent-1", "name": "Agent", "input": {}}
                ]}
            }),
            None,
            &mut events,
        );
        assert_eq!(events.len(), 1);
        events.clear();

        timeline.stream(
            &json!({
                "parent_tool_use_id": "agent-1",
                "event": {"type": "message_start", "message": {"id": "sub-msg"}}
            }),
            &mut events,
        );
        timeline.stream(
            &json!({
                "parent_tool_use_id": "agent-1",
                "event": {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}
            }),
            &mut events,
        );
        for token in ["hello", " ", "subagent", " ", "world"] {
            timeline.stream(
                &json!({
                    "parent_tool_use_id": "agent-1",
                    "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": token}}
                }),
                &mut events,
            );
        }
        assert!(events.is_empty());
        assert!(timeline.has_dirty_calls());

        timeline.flush_dirty_calls(&mut events);
        assert_eq!(events.len(), 1);
        let SessionEvent::Item(item) = &events[0] else {
            panic!("expected flushed item");
        };
        let ItemKind::ToolCall(call) = &item.kind else {
            panic!("expected tool call");
        };
        assert_eq!(
            call.output.as_ref().unwrap()["subagentItems"][0]["kind"]["text"],
            "hello subagent world"
        );

        // Subsequent deltas before finish_streams also coalesce and flush on finish_streams.
        events.clear();
        timeline.stream(
            &json!({
                "parent_tool_use_id": "agent-1",
                "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "!"}}
            }),
            &mut events,
        );
        assert!(events.is_empty());
        timeline.finish_streams(&mut events);
        assert!(!timeline.has_dirty_calls());
        assert_eq!(events.len(), 1);
        let SessionEvent::Item(item) = &events[0] else {
            panic!("expected final item");
        };
        let ItemKind::ToolCall(call) = &item.kind else {
            panic!("expected tool call");
        };
        assert_eq!(
            call.output.as_ref().unwrap()["subagentItems"][0]["kind"]["text"],
            "hello subagent world!"
        );
        assert_eq!(
            call.output.as_ref().unwrap()["subagentItems"][0]["kind"]["streaming"],
            false
        );
    }
}
