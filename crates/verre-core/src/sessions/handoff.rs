//! Read-only projections of the resident timeline. Never load history or attach an agent.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    sync::atomic::{AtomicU8, Ordering},
};
use verre_agent_api::ItemDraft;
use verre_proto::{ItemKind, StopReason, ThreadStatus};

use super::{Thread, Timeline};

const MAX_ANSWER_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Completion {
    pub end_id: String,
    pub stop_reason: StopReason,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Observation {
    pub thread_id: String,
    pub status: ThreadStatus,
    pub completion: Option<Completion>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Answer {
    pub thread_id: String,
    pub completion: Completion,
    pub text: Option<String>,
    pub truncated: bool,
}

const MAX_ENDS: usize = 64;

/// Recording is entirely off for cores without a local control listener. A metadata-only
/// service tracks ends but never fingerprints text. Each socket still enforces its own scope.
#[derive(Default)]
pub(crate) struct Capture(AtomicU8);

impl Capture {
    pub(crate) fn enable(&self, text: bool) {
        self.0
            .fetch_max(if text { 2 } else { 1 }, Ordering::Relaxed);
    }
    pub(crate) fn results(&self) -> Option<bool> {
        match self.0.load(Ordering::Relaxed) {
            0 => None,
            n => Some(n == 2),
        }
    }
}

#[derive(Default)]
pub(super) struct HandoffLog {
    namespace: Option<String>,
    ends: VecDeque<(usize, Option<AnswerRef>)>,
    generation: u64,
    input: Option<usize>,
    candidate: Option<usize>,
}

struct AnswerRef {
    index: usize,
    bytes: usize,
    digest: [u8; 32],
}

fn prefix(text: &str) -> &str {
    let mut n = text.len().min(MAX_ANSWER_BYTES);
    while !text.is_char_boundary(n) {
        n -= 1;
    }
    &text[..n]
}

impl Thread {
    pub(crate) fn observe(&self, after: Option<&str>) -> Option<Observation> {
        let state = self.state.lock().unwrap();
        let completion = if let Some(id) = after {
            let position = state.end_position(id)?;
            state
                .handoff
                .ends
                .iter()
                .skip(position + 1)
                .find_map(|(index, _)| state.completion(*index))
        } else {
            state
                .handoff
                .ends
                .iter()
                .rev()
                .find_map(|(index, _)| state.completion(*index))
        };
        Some(Observation {
            thread_id: state.summary.id.clone(),
            status: state.summary.status,
            completion,
        })
    }

    pub(crate) fn answer(&self, end_id: &str) -> Option<Answer> {
        let state = self.state.lock().unwrap();
        let pos = state.end_position(end_id)?;
        let (index, answer) = &state.handoff.ends[pos];
        let completion = state.completion(*index)?;
        let mut truncated = false;
        let text = if let Some(reference) = answer {
            let ItemKind::AgentMessage {
                text,
                streaming: false,
            } = &state.items.get(reference.index)?.kind
            else {
                return None;
            };
            let shown = prefix(text);
            // A native adapter can update an item in place. Never return newer text under an old end ID.
            if text.len() != reference.bytes
                || <[u8; 32]>::from(Sha256::digest(shown.as_bytes())) != reference.digest
            {
                return None;
            }
            truncated = shown.len() < text.len();
            Some(shown.to_owned())
        } else {
            None
        };
        Some(Answer {
            thread_id: state.summary.id.clone(),
            completion,
            text,
            truncated,
        })
    }
}

impl Timeline {
    // A final update can replace an earlier streaming item *before* an intervening tool in
    // display order. Capture actual adapter event order instead of guessing from UI ordinals.
    pub(super) fn capture_handoff(&mut self, draft: &ItemDraft, text_enabled: bool) {
        let index = self
            .by_id
            .get(&draft.id)
            .copied()
            .unwrap_or(self.items.len());
        if self.handoff.generation != self.generation {
            self.handoff.generation = self.generation;
            self.handoff.candidate = None;
            self.handoff.input = None;
        }
        match &draft.kind {
            ItemKind::UserMessage { .. } => {
                self.handoff.input = Some(index);
                self.handoff.candidate = None;
            }
            ItemKind::AgentMessage {
                streaming: false, ..
            } => self.handoff.candidate = Some(index),
            ItemKind::TurnEnd { stop_reason, .. } => {
                if let Some(previous) = self.items.get(index) {
                    // A duplicate marker can be harmless, but never let a reused native ID
                    // point an existing consumer at newer work. Ambiguous receipts expire.
                    let repeated = previous.turn_id == draft.turn_id
                        && matches!(previous.kind, ItemKind::TurnEnd { stop_reason: old, .. } if old == *stop_reason)
                        && self.handoff.input.is_none()
                        && self.handoff.candidate.is_none();
                    if !repeated {
                        self.handoff.ends.retain(|(known, _)| *known != index);
                    }
                    self.handoff.input = None;
                    self.handoff.candidate = None;
                    return;
                }
                if self.handoff.namespace.is_none() {
                    self.handoff.namespace = crate::home::secret(16).ok();
                    if self.handoff.namespace.is_none() {
                        return;
                    }
                }
                let answer = self
                    .handoff
                    .candidate
                    .take()
                    .filter(|_| text_enabled)
                    .and_then(|index| {
                        let item = self.items.get(index)?;
                        let turn = item.turn_id.as_deref()?;
                        // Claude's confirmed boundary is keyed by assistant UUID, but the text is keyed by input UUID.
                        let claude_boundary = self.summary.agent_id == "claude"
                            && draft.turn_id.is_some()
                            && self
                                .handoff
                                .input
                                .and_then(|i| self.items.get(i))
                                .is_some_and(|i| i.turn_id.as_deref() == Some(turn));
                        if Some(turn) != draft.turn_id.as_deref() && !claude_boundary {
                            return None;
                        }
                        let ItemKind::AgentMessage {
                            text,
                            streaming: false,
                        } = &item.kind
                        else {
                            return None;
                        };
                        Some(AnswerRef {
                            index,
                            bytes: text.len(),
                            digest: Sha256::digest(prefix(text).as_bytes()).into(),
                        })
                    });
                self.handoff.input = None;
                if self.handoff.ends.len() == MAX_ENDS {
                    self.handoff.ends.pop_front();
                }
                self.handoff.ends.push_back((index, answer));
            }
            ItemKind::Notice { .. } => {}
            _ => self.handoff.candidate = None,
        }
    }

    fn completion(&self, index: usize) -> Option<Completion> {
        let item = self.items.get(index)?;
        let ItemKind::TurnEnd { stop_reason, .. } = &item.kind else {
            return None;
        };
        if !matches!(stop_reason, StopReason::Cancelled | StopReason::Error)
            && !self.confirmed_turn_ends.contains(&item.id)
        {
            return None;
        }
        Some(Completion {
            end_id: self.cursor(index)?,
            stop_reason: *stop_reason,
        })
    }

    fn cursor(&self, index: usize) -> Option<String> {
        Some(format!("{}.{index}", self.handoff.namespace.as_deref()?))
    }

    fn end_position(&self, id: &str) -> Option<usize> {
        let (namespace, suffix) = id.split_once('.')?;
        if Some(namespace) != self.handoff.namespace.as_deref() {
            return None;
        }
        let index: usize = suffix.parse().ok()?;
        if self.cursor(index).as_deref() != Some(id) {
            return None;
        }
        self.completion(index)?;
        self.handoff
            .ends
            .iter()
            .position(|(known, _)| *known == index)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{home::Home, registry::Registry, Core};
    use std::sync::Arc;

    use verre_proto::NoticeLevel;

    fn draft(id: &str, turn: &str, kind: ItemKind) -> ItemDraft {
        ItemDraft {
            id: id.into(),
            turn_id: Some(turn.into()),
            ts: None,
            kind,
        }
    }
    impl Timeline {
        fn feed(&mut self, draft: ItemDraft) {
            self.capture_handoff(&draft, true);
            self.item(draft);
        }
    }
    fn anchor(thread: &Thread, native: &str) -> String {
        let t = thread.state.lock().unwrap();
        t.by_id
            .get(native)
            .and_then(|index| t.cursor(*index))
            .unwrap_or_else(|| "absent".into())
    }
    fn end(reason: StopReason) -> ItemKind {
        ItemKind::TurnEnd {
            stop_reason: reason,
            usage: None,
            duration_ms: None,
        }
    }
    fn message(text: &str, streaming: bool) -> ItemKind {
        ItemKind::AgentMessage {
            text: text.into(),
            streaming,
        }
    }
    fn fixture(agent: &str) -> (tempfile::TempDir, Arc<Core>, Arc<Thread>) {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(
            Home::open(dir.path().join(".verre"), dir.path().to_owned()).unwrap(),
            Registry::default(),
        );
        let thread = Thread::new(
            &core,
            Timeline::new(super::super::new_summary(
                agent,
                "thread",
                "title".into(),
                None,
            )),
        );
        let thread = core.sessions.insert(Arc::new(thread));
        (dir, core, thread)
    }
    #[test]
    fn cursor_selects_first_following_completion_and_exact_reads_are_repeatable() {
        let (_d, _core, thread) = fixture("acp");
        {
            let mut t = thread.state.lock().unwrap();
            for (turn, answer, reason) in [
                ("one", "first", StopReason::EndTurn),
                ("two", "second", StopReason::Refusal),
                ("three", "third", StopReason::Cancelled),
            ] {
                t.feed(draft(
                    &format!("{turn}-answer"),
                    turn,
                    message(answer, false),
                ));
                let id = format!("{turn}-end");
                t.feed(draft(&id, turn, end(reason)));
                if reason != StopReason::Cancelled {
                    assert!(t.confirm_turn_end(id));
                }
            }
        }
        assert_eq!(
            thread.observe(None).unwrap().completion.unwrap().end_id,
            anchor(&thread, "three-end")
        );
        assert_eq!(
            thread
                .observe(Some(&anchor(&thread, "one-end")))
                .unwrap()
                .completion
                .unwrap()
                .end_id,
            anchor(&thread, "two-end")
        );
        assert!(thread
            .observe(Some(&anchor(&thread, "three-end")))
            .unwrap()
            .completion
            .is_none());
        assert!(thread.observe(Some("unknown")).is_none());
        for _ in 0..2 {
            assert_eq!(
                thread
                    .answer(&anchor(&thread, "one-end"))
                    .unwrap()
                    .text
                    .as_deref(),
                Some("first")
            );
        }
        assert!(thread.answer("one-answer").is_none());
    }

    #[test]
    fn answer_is_bounded_utf8_and_successful_marker_requires_confirmation() {
        let (_d, _core, thread) = fixture("acp");
        {
            let mut t = thread.state.lock().unwrap();
            t.feed(draft("answer", "a", message(&"好".repeat(6000), false)));
            t.feed(draft("end", "a", end(StopReason::EndTurn)));
        }
        assert!(thread.observe(None).unwrap().completion.is_none());
        assert!(thread.answer(&anchor(&thread, "end")).is_none());
        assert!(thread.state.lock().unwrap().confirm_turn_end("end".into()));
        let answer = thread.answer(&anchor(&thread, "end")).unwrap();
        assert!(answer.truncated);
        assert_eq!(answer.text.unwrap(), "好".repeat(MAX_ANSWER_BYTES / 3));
    }

    #[test]
    fn no_stale_streaming_reasoning_tool_or_cross_turn_fallback() {
        let (_d, _core, thread) = fixture("acp");
        for (id, kind) in [
            ("old", message("stale", false)),
            ("old-end", end(StopReason::Cancelled)),
            (
                "notice",
                ItemKind::Notice {
                    level: NoticeLevel::Info,
                    text: "private notice".into(),
                    detail: None,
                },
            ),
            ("no-answer", end(StopReason::Error)),
            (
                "thinking",
                ItemKind::Reasoning {
                    text: "private reasoning".into(),
                    streaming: false,
                },
            ),
            ("no-reasoning", end(StopReason::Error)),
            ("stream", message("partial", true)),
            ("no-stream", end(StopReason::Cancelled)),
        ] {
            thread.state.lock().unwrap().feed(draft(id, "a", kind));
        }
        for id in ["no-answer", "no-reasoning", "no-stream"] {
            assert!(thread.answer(&anchor(&thread, id)).unwrap().text.is_none());
        }
        {
            let mut t = thread.state.lock().unwrap();
            t.feed(draft(
                "a-user",
                "a",
                ItemKind::UserMessage { content: vec![] },
            ));
            t.feed(draft("a-answer", "a", message("wrong turn", false)));
            t.feed(draft("b-end", "b", end(StopReason::Error)));
        }
        assert!(thread
            .answer(&anchor(&thread, "b-end"))
            .unwrap()
            .text
            .is_none());
    }

    #[test]
    fn claude_result_uses_its_assistant_uuid_boundary() {
        let (_d, _core, thread) = fixture("claude");
        {
            let mut t = thread.state.lock().unwrap();
            t.feed(draft(
                "user",
                "input",
                ItemKind::UserMessage { content: vec![] },
            ));
            t.feed(draft("answer", "input", message("reply", false)));
            t.feed(draft(
                "turn:assistant",
                "assistant",
                end(StopReason::EndTurn),
            ));
            assert!(t.confirm_turn_end("turn:assistant".into()));
        }
        assert_eq!(
            thread
                .answer(&anchor(&thread, "turn:assistant"))
                .unwrap()
                .text
                .as_deref(),
            Some("reply")
        );
    }
    #[test]
    fn in_place_final_after_tools_is_found_and_later_reuse_cannot_alias_an_old_answer() {
        let (_d, _c, thread) = fixture("acp");
        {
            let mut t = thread.state.lock().unwrap();
            t.feed(draft("message", "a", message("partial", true)));
            t.feed(draft("plan", "a", ItemKind::Plan { entries: vec![] }));
            t.feed(draft("message", "a", message("settled", false)));
            t.feed(draft("end", "a", end(StopReason::EndTurn)));
            assert!(t.confirm_turn_end("end".into()));
        }
        assert_eq!(
            thread
                .answer(&anchor(&thread, "end"))
                .unwrap()
                .text
                .as_deref(),
            Some("settled")
        );
        thread
            .state
            .lock()
            .unwrap()
            .feed(draft("message", "b", message("new text", false)));
        assert!(thread.answer(&anchor(&thread, "end")).is_none());
    }

    #[test]
    fn evicted_markers_and_historical_items_are_not_receipts() {
        let (_d, _c, thread) = fixture("acp");
        {
            let mut t = thread.state.lock().unwrap();
            t.item(draft("historical", "a", end(StopReason::Error)));
            for i in 0..=MAX_ENDS {
                t.feed(draft(&format!("end-{i}"), "a", end(StopReason::Error)));
            }
        }
        assert!(thread.answer("historical").is_none());
        assert!(thread.observe(Some(&anchor(&thread, "end-0"))).is_none());
        assert!(thread.observe(Some(&anchor(&thread, "end-1"))).is_some());
    }
    #[test]
    fn metadata_only_capture_never_keeps_answer_references() {
        let (_d, core, thread) = fixture("acp");
        assert_eq!(core.handoff_capture.results(), None);
        core.handoff_capture.enable(false);
        assert_eq!(core.handoff_capture.results(), Some(false));
        {
            let mut t = thread.state.lock().unwrap();
            for d in [
                draft("a", "one", message("private", false)),
                draft("end", "one", end(StopReason::Cancelled)),
            ] {
                t.capture_handoff(&d, false);
                t.item(d);
            }
            assert!(t.handoff.ends[0].1.is_none());
        }
        assert!(thread.observe(None).unwrap().completion.is_some());
    }

    #[test]
    fn same_native_ids_after_restart_never_resolve_an_old_cursor() {
        let (_d, _c, first) = fixture("acp");
        first
            .state
            .lock()
            .unwrap()
            .feed(draft("end", "a", end(StopReason::Cancelled)));
        let before = first.observe(None).unwrap().completion.unwrap().end_id;
        let (_d2, _c2, second) = fixture("acp");
        second
            .state
            .lock()
            .unwrap()
            .feed(draft("end", "a", end(StopReason::Cancelled)));
        assert_ne!(
            second.observe(None).unwrap().completion.unwrap().end_id,
            before
        );
        assert!(second.answer(&before).is_none());
        assert!(second.observe(Some(&before)).is_none());
        {
            let mut t = first.state.lock().unwrap();
            t.feed(draft(
                "input",
                "new",
                ItemKind::UserMessage { content: vec![] },
            ));
            t.feed(draft("end", "new", end(StopReason::Cancelled)));
        }
        assert!(first.answer(&before).is_none());
    }
}
