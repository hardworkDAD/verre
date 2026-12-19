use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use verre_agent_api::{ItemDraft, Result, Session, SessionEvent, Transcript};
use verre_proto::{rpc::*, *};

use crate::Core;

use super::{
    new_summary,
    state::{searchable_markdown, Timeline},
    Release, Thread, PAGE_BYTE_BUDGET, RETAINED_SENDS,
};

fn user(id: &str, turn_id: Option<&str>, text: &str) -> ItemDraft {
    ItemDraft {
        id: id.into(),
        ts: None,
        turn_id: turn_id.map(Into::into),
        kind: ItemKind::UserMessage {
            content: vec![ContentBlock::Text { text: text.into() }],
        },
    }
}

fn user_count(state: &Timeline) -> usize {
    state
        .items
        .iter()
        .filter(|item| matches!(item.kind, ItemKind::UserMessage { .. }))
        .count()
}

#[test]
fn deepseek_history_merge_keeps_live_tool_details_and_image_data() {
    let mut state = Timeline::new(new_summary("deepseek", "dsh", "DSH".into(), None));
    let image = |data| ContentBlock::Image {
        mime_type: "image/png".into(),
        data,
        uri: None,
    };
    let request = |id: &str, turn: &str, data| ItemDraft {
        id: id.into(),
        ts: None,
        turn_id: Some(turn.into()),
        kind: ItemKind::UserMessage {
            content: vec![image(data)],
        },
    };
    state.item(request("local-image", "live", Some("live-image".into())));
    let call = verre_proto::ToolCall {
        call_id: "example".into(),
        kind: verre_proto::ToolKind::Edit,
        name: Some("edit".into()),
        title: "Edit the test file".into(),
        status: verre_proto::ToolStatus::Completed,
        input: None,
        output: None,
        content: vec![verre_proto::ToolContent::Text {
            text: "Live detail".into(),
        }],
        locations: vec![verre_proto::ToolLocation {
            path: "test.txt".into(),
            line: Some(1),
        }],
        child_thread_ids: Vec::new(),
    };
    let mut tool = ItemDraft {
        id: "tool:example".into(),
        ts: None,
        turn_id: Some("live".into()),
        kind: ItemKind::ToolCall(call.clone()),
    };
    state.item(tool.clone());
    let ItemKind::ToolCall(stored) = &mut tool.kind else {
        unreachable!()
    };
    stored.kind = verre_proto::ToolKind::Other;
    stored.title = "edit".into();
    stored.status = verre_proto::ToolStatus::Failed;
    stored.locations.clear();
    stored.content.clear();
    tool.turn_id = Some("replay:dsh:1:1".into());
    state.merge_history(vec![
        request("message:user:1", "replay:dsh:1:1", None),
        tool,
    ]);
    assert_eq!(state.items.len(), 2);
    assert_eq!(
        state.items[0].kind,
        request("local-image", "live", Some("live-image".into())).kind
    );
    assert_eq!(state.items[1].kind, ItemKind::ToolCall(call));
}

#[test]
fn store_history_with_its_own_ids_replaces_session_items_once_complete() {
    let mut state = Timeline::new(new_summary("antigravity", "c1", "c1".into(), None));
    let session = |turn: usize, prompt: &str| {
        let turn_id = format!("acp:1:turn:{turn}");
        [
            user(&format!("acp:1:user:{turn}"), Some(&turn_id), prompt),
            assistant(&format!("acp:1:message:{turn}"), Some(&turn_id), "answer"),
            ItemDraft::turn_end(&turn_id, StopReason::EndTurn, None, Some(5), None),
        ]
    };
    let store = |turns: &[&str]| Transcript {
        items: turns
            .iter()
            .enumerate()
            .flat_map(|(index, prompt)| {
                let turn_id = format!("turn-{index}");
                [
                    user(&format!("step-{index}"), Some(&turn_id), prompt),
                    assistant(&format!("step-{index}-text"), Some(&turn_id), "answer"),
                    ItemDraft::turn_end(&turn_id, StopReason::EndTurn, None, None, None),
                ]
            })
            .collect(),
        store_ids: true,
        ..Transcript::default()
    };
    for item in session(1, "first").into_iter().chain(session(2, "second")) {
        state.item(item);
    }
    state.session_items = true;
    let seq = state.seq;

    assert!(state.store_behind(&store(&["first"])));
    assert!(!state.store_behind(&Transcript {
        store_ids: false,
        ..store(&["first"])
    }));
    let mut unanswered = store(&["first", "second"]);
    unanswered.items.truncate(4);
    assert!(
        state.store_behind(&unanswered),
        "the last answer is not stored yet"
    );
    let complete = store(&["first", "second"]);
    assert!(!state.store_behind(&complete));
    state.rebuild(complete.clone());
    assert_eq!(
        state.seq,
        seq + 1,
        "the skipped number makes clients reopen"
    );
    assert!(!state.session_items);
    let ids: Vec<_> = state.items.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "step-0",
            "step-0-text",
            "turn-0:end",
            "step-1",
            "step-1-text",
            "turn-1:end"
        ]
    );
    assert_eq!(user_count(&state), 2);
    assert_eq!(state.items[3].turn_id.as_deref(), Some("turn-1"));
    assert!(!state.store_behind(&store(&["first"])));
    assert!(state.merge_history(complete.items).is_empty());
}
#[test]
fn turns_list_each_prompt_with_its_last_answer() {
    let mut state = Timeline::new(new_summary("codex", "t1", "t1".into(), None));
    state.item(user("u1", Some("turn-1"), "  first\n question  "));
    state.item(assistant("a1", Some("turn-1"), "thinking out loud"));
    state.item(assistant("a2", Some("turn-1"), "final answer"));
    state.item(user("u2", Some("turn-2"), &"long ".repeat(60)));
    let turns = state.turns().turns;
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].item_id, "u1");
    assert_eq!(turns[0].prompt, "first question");
    assert_eq!(turns[0].reply.as_deref(), Some("final answer"));
    assert!(turns[0].ordinal < turns[1].ordinal);
    assert_eq!(turns[1].reply, None);
    assert_eq!(turns[1].prompt.chars().count(), 161);
    assert!(turns[1].prompt.ends_with('…'));
}

#[test]
fn history_user_message_reuses_live_local_id() {
    let mut state = Timeline::new(new_summary("codex", "t1", "t1".into(), None));
    state.item(user("local-user:1", None, "question"));
    state.item(user("local-user:2", None, "second"));
    let events = state.merge_history(vec![
        user("native-1", Some("turn-1"), "question"),
        user("native-2", Some("turn-2"), "second"),
    ]);
    assert_eq!(user_count(&state), 2);
    assert_eq!(events.len(), 2);
    assert!(events
        .iter()
        .all(|event| matches!(event, ThreadEvent::ItemUpdated { .. })));
    assert_eq!(state.items[0].id, "local-user:1");
    assert_eq!(state.items[0].turn_id.as_deref(), Some("turn-1"));
}

#[test]
fn identical_history_user_messages_are_each_matched_once() {
    let mut state = Timeline::new(new_summary("codex", "t1", "t1".into(), None));
    state.item(user("local-user:1", None, "again"));
    state.merge_history(vec![
        user("native-1", Some("turn-1"), "again"),
        user("native-2", Some("turn-2"), "again"),
    ]);
    assert_eq!(user_count(&state), 2);
}

#[test]
fn acp_replay_aligns_repeated_turns_by_order_and_keeps_live_completion() {
    let mut state = Timeline::new(new_summary("kiro", "session", "Test".into(), None));
    let items = |prefix: &str, duration_ms| {
        (0..2)
            .flat_map(|index| {
                let turn = format!("{prefix}:{index}");
                [
                    user(&format!("{turn}:user"), Some(&turn), "Repeat"),
                    ItemDraft {
                        id: format!("{turn}:answer"),
                        turn_id: Some(turn.clone()),
                        ts: None,
                        kind: ItemKind::AgentMessage {
                            text: "Done".into(),
                            streaming: false,
                        },
                    },
                    ItemDraft::turn_end(&turn, StopReason::EndTurn, None, duration_ms, None),
                ]
            })
            .collect::<Vec<_>>()
    };
    for item in items("acp:live", Some(42)) {
        state.item(item);
    }
    let mut replay = items("replay:stored", None);
    replay.push(user("external", Some("replay:external"), "New"));
    assert_eq!(state.merge_history(replay.clone()).len(), 1);
    assert!(state.merge_history(replay).is_empty());
    assert_eq!(state.items.len(), 7);
    assert!(matches!(
        state.items[2].kind,
        ItemKind::TurnEnd {
            duration_ms: Some(42),
            ..
        }
    ));
    assert!(matches!(
        state.items[5].kind,
        ItemKind::TurnEnd {
            duration_ms: Some(42),
            ..
        }
    ));
}

fn assistant(id: &str, turn_id: Option<&str>, text: &str) -> ItemDraft {
    ItemDraft {
        id: id.into(),
        ts: None,
        turn_id: turn_id.map(Into::into),
        kind: ItemKind::AgentMessage {
            text: text.into(),
            streaming: false,
        },
    }
}

#[test]
fn consecutive_identical_user_messages_stay_deduped_across_rescans() {
    let mut state = Timeline::new(new_summary("codex", "t1", "t1".into(), None));
    state.item(user("local-user:1", None, "ping"));
    state.item(user("local-user:2", None, "ping"));

    let first_rescan = vec![
        user("native-1", Some("turn-1"), "ping"),
        user("native-2", Some("turn-2"), "ping"),
    ];
    assert_eq!(state.merge_history(first_rescan.clone()).len(), 2);
    assert_eq!(user_count(&state), 2);
    assert!(state.merge_history(first_rescan).is_empty());

    let full_rescan = vec![
        user("native-1", Some("turn-1"), "ping"),
        user("native-2", Some("turn-2"), "ping"),
        user("native-3", Some("turn-3"), "ping"),
    ];
    assert_eq!(state.merge_history(full_rescan.clone()).len(), 1);
    assert_eq!(user_count(&state), 3);
    assert!(state.merge_history(full_rescan).is_empty());
}

#[test]
fn steer_consecutive_user_messages_and_synthetic_turn_ids_reconcile() {
    let mut state = Timeline::new(new_summary("codex", "t1", "t1".into(), None));
    state.item(user("local-1", Some("live-turn-1"), "start"));
    state.item(user("local-2", Some("live-turn-1"), "steer"));

    let history = vec![
        user("native-u1", Some("turn-1"), "start"),
        user("native-u2", Some("turn-1"), "steer"),
        assistant("native-a1", Some("turn-1"), "handled both"),
    ];
    let events = state.merge_history(history.clone());
    assert_eq!(events.len(), 3);
    assert_eq!(user_count(&state), 2);
    assert_eq!(state.items.len(), 3);
    assert_eq!(state.items[0].id, "local-1");
    assert_eq!(state.items[1].id, "local-2");
    assert_eq!(state.items[0].turn_id.as_deref(), Some("turn-1"));
    assert_eq!(state.items[1].turn_id.as_deref(), Some("turn-1"));
    assert!(state.merge_history(history).is_empty());
}

#[test]
fn detach_rescan_preserves_live_turn_end_metadata_when_history_omits_it() {
    let mut state = Timeline::new(new_summary("claude", "c1", "c1".into(), None));
    let usage = TokenUsage {
        input: Some(100),
        cached_input: None,
        output: Some(25),
        reasoning: None,
        context_used: Some(125),
        context_window: Some(200_000),
    };
    state.item(ItemDraft {
        id: "u1".into(),
        ts: Some(1000),
        turn_id: Some("t1".into()),
        kind: ItemKind::UserMessage {
            content: vec![ContentBlock::Text { text: "hi".into() }],
        },
    });
    state.item(ItemDraft::turn_end(
        "t1",
        StopReason::EndTurn,
        Some(2000),
        Some(320),
        Some(usage.clone()),
    ));

    let events = state.merge_history(vec![
        user("u1", Some("t1"), "hi"),
        ItemDraft::turn_end("t1", StopReason::EndTurn, None, None, None),
    ]);
    assert!(events.is_empty());
    assert_eq!(state.items[0].ts, Some(1000));
    assert_eq!(state.items[1].ts, Some(2000));
    assert!(matches!(
        &state.items[1].kind,
        ItemKind::TurnEnd {
            duration_ms: Some(320),
            usage: Some(u),
            ..
        } if *u == usage
    ));
}

#[test]
fn updating_earlier_error_turn_end_does_not_overwrite_latest_idle_status() {
    let mut state = Timeline::new(new_summary("codex", "t1", "t1".into(), None));
    state.item(user("u1", Some("t1"), "first"));
    state.item(ItemDraft::turn_end(
        "t1",
        StopReason::Error,
        Some(1000),
        None,
        None,
    ));
    state.item(user("u2", Some("t2"), "second"));
    state.item(ItemDraft::turn_end(
        "t2",
        StopReason::EndTurn,
        Some(2000),
        Some(50),
        None,
    ));
    state.update_status();
    assert_eq!(state.summary.status, ThreadStatus::Idle);

    state.merge_history(vec![
        user("u1", Some("t1"), "first"),
        ItemDraft::turn_end("t1", StopReason::Error, Some(1000), Some(12), None),
        user("u2", Some("t2"), "second"),
        ItemDraft::turn_end("t2", StopReason::EndTurn, Some(2000), Some(50), None),
    ]);
    state.update_status();
    assert_eq!(state.summary.status, ThreadStatus::Idle);
}

#[test]
fn live_reused_turn_end_id_still_marks_thread_idle() {
    let mut state = Timeline::new(new_summary("codex", "t1", "t1".into(), None));
    state.item(ItemDraft::turn_end(
        "end",
        StopReason::EndTurn,
        Some(1000),
        None,
        None,
    ));
    state.item(ItemDraft::turn_end(
        "interrupt",
        StopReason::Cancelled,
        Some(1500),
        None,
        None,
    ));
    state.status = ThreadStatus::Running;
    state.update_status();
    assert_eq!(state.summary.status, ThreadStatus::Running);

    state.item(ItemDraft::turn_end(
        "end",
        StopReason::EndTurn,
        Some(2000),
        Some(40),
        None,
    ));
    state.update_status();
    assert_eq!(state.status, ThreadStatus::Idle);
    assert_eq!(state.summary.status, ThreadStatus::Idle);
}

/// A session that does nothing; a stuck one never finishes detaching.
struct Quiet {
    stuck: bool,
}

#[verre_agent_api::async_trait]
impl Session for Quiet {
    fn native_id(&self) -> &str {
        "c1"
    }

    async fn send(&self, _: Vec<ContentBlock>) -> Result<()> {
        Ok(())
    }

    async fn interrupt(&self) -> Result<()> {
        Ok(())
    }

    async fn set_option(&self, _: &str, _: &str) -> Result<Vec<ConfigOption>> {
        unreachable!()
    }

    async fn respond(&self, _: &str, _: RequestResolution) -> Result<()> {
        Ok(())
    }

    async fn detach(&self) {
        if self.stuck {
            std::future::pending::<()>().await;
        }
    }

    fn wire_log(&self) -> Arc<verre_agent_api::WireLog> {
        Arc::new(verre_agent_api::WireLog::new(1024))
    }
}

#[test]
fn find_visible_text_and_page_both_directions() {
    let body = searchable_markdown("a **bold** [label](https://hidden.test) and `x_y`");
    assert!(body.contains("a bold label and x_y"));
    assert!(!body.contains("hidden.test"));
    let (_root, core) = test_core();
    let mut state = Timeline::new(new_summary("fake", "test", "test".into(), None));
    for i in 1..=10 {
        state.item(user(&i.to_string(), None, "message"));
    }
    let thread = Thread::new(&core, state);
    let older = thread.items(7, None, Some(2));
    assert_eq!(older.items[0].ordinal, 5);
    assert!(older.has_more);
    let newer = thread.items(7, Some(2), Some(2));
    assert_eq!(newer.items[0].ordinal, 3);
    assert!(newer.has_more);
    assert!(!thread.items(7, Some(4), Some(2)).has_more);
    assert!(thread.items(7, Some(9), Some(2)).items.is_empty());
}

#[test]
fn paging_bounds_bytes_and_always_makes_progress() {
    let (_root, core) = test_core();
    let mut state = Timeline::new(new_summary("fake", "big", "big".into(), None));
    let chunk = "x".repeat(200 * 1024);
    let giant = "y".repeat(PAGE_BYTE_BUDGET + 64 * 1024);
    for i in 1..=4 {
        state.item(ItemDraft {
            id: format!("m{i}"),
            ts: Some(i),
            turn_id: None,
            kind: ItemKind::AgentMessage {
                text: chunk.clone(),
                streaming: false,
            },
        });
    }
    state.item(ItemDraft {
        id: "giant".into(),
        ts: Some(5),
        turn_id: None,
        kind: ItemKind::AgentMessage {
            text: giant,
            streaming: false,
        },
    });
    let thread = Thread::new(&core, state);

    // Newest item alone exceeds the budget, so the first page still returns it and marks has_more.
    let first = thread.snapshot(Some(200));
    assert_eq!(first.items.len(), 1);
    assert_eq!(first.items[0].id, "giant");
    assert!(first.has_more);

    // Next backward page packs two 200 KiB items (~400 KiB <= 512 KiB) and stops before the third.
    let second = thread.items(first.items[0].ordinal, None, Some(200));
    assert_eq!(second.items.len(), 2);
    assert_eq!(second.items[0].id, "m3");
    assert_eq!(second.items[1].id, "m4");
    assert!(second.has_more);

    // Remaining two items finish the history.
    let third = thread.items(second.items[0].ordinal, None, Some(200));
    assert_eq!(third.items.len(), 2);
    assert_eq!(third.items[0].id, "m1");
    assert_eq!(third.items[1].id, "m2");
    assert!(!third.has_more);

    // Forward paging applies the same budget and still returns a single oversized item.
    let forward_one = thread.items(u64::MAX, Some(0), Some(200));
    assert_eq!(forward_one.items.len(), 2);
    assert_eq!(forward_one.items[0].id, "m1");
    assert_eq!(forward_one.items[1].id, "m2");
    assert!(forward_one.has_more);

    let forward_two = thread.items(u64::MAX, Some(forward_one.items[1].ordinal), Some(200));
    assert_eq!(forward_two.items.len(), 2);
    assert_eq!(forward_two.items[0].id, "m3");
    assert_eq!(forward_two.items[1].id, "m4");
    assert!(forward_two.has_more);

    let forward_giant = thread.items(u64::MAX, Some(forward_two.items[1].ordinal), Some(200));
    assert_eq!(forward_giant.items.len(), 1);
    assert_eq!(forward_giant.items[0].id, "giant");
    assert!(!forward_giant.has_more);
}

fn test_core() -> (tempfile::TempDir, Arc<Core>) {
    let root = tempfile::tempdir().unwrap();
    let home = crate::home::Home::open(root.path().join(".verre"), root.path().into()).unwrap();
    (root, Core::new(home, crate::registry::Registry::default()))
}

/// A thread with a session attached, and the generation its events carry.
fn attached(core: &Arc<Core>) -> (Arc<Thread>, u64) {
    attached_to(core, Quiet { stuck: false })
}

fn attached_to(core: &Arc<Core>, session: Quiet) -> (Arc<Thread>, u64) {
    let mut state = Timeline::new(new_summary("antigravity", "c1", "c1".into(), None));
    state.session = Some(Arc::new(session));
    state.summary.live = true;
    let generation = state.generation;
    (Arc::new(Thread::new(core, state)), generation)
}

fn options(ids: &[&str], model: &str) -> Vec<ConfigOption> {
    ids.iter()
        .map(|id| {
            let (category, value) = if *id == "model" {
                ("model", model)
            } else {
                ("other", "default")
            };
            serde_json::from_value(serde_json::json!({
                "id": id, "name": id, "category": category, "currentValue": value,
                "choices": [
                    {"name": "Pro", "value": "pro"},
                    {"name": "Flash", "value": "flash"},
                    {"name": "Default", "value": "default"}
                ]
            }))
            .unwrap()
        })
        .collect()
}

fn remembered(core: &Core) -> Vec<String> {
    let options = core.store.thread_options("antigravity:c1").unwrap();
    options
        .unwrap_or_default()
        .into_iter()
        .map(|option| option.id)
        .collect()
}

fn confirm(thread: &Thread, generation: u64, turn: &str, stop_reason: StopReason) {
    let end = ItemDraft::turn_end(turn, stop_reason, None, None, None);
    let end_item_id = end.id.clone();
    thread.handle(generation, SessionEvent::Item(end));
    thread.handle(generation, SessionEvent::TurnConfirmed { end_item_id });
}

#[tokio::test]
async fn listing_decides_resumability_only_while_no_session_is_attached() {
    let (_root, core) = test_core();
    let mut listed = new_summary("antigravity", "c1", "c1".into(), None);
    listed.resumable = false;
    let thread = Thread::new(&core, Timeline::new(listed.clone()));
    listed.resumable = true;
    thread.apply_listing(&listed);
    assert!(thread.state.lock().unwrap().summary.resumable);
    listed.resumable = false;
    thread.apply_listing(&listed);
    assert!(!thread.state.lock().unwrap().summary.resumable);

    let (live, _) = attached(&core);
    live.apply_listing(&listed);
    assert!(live.state.lock().unwrap().summary.resumable);
}

#[tokio::test]
async fn fewer_options_are_remembered_only_after_a_confirmed_turn() {
    let (_root, core) = test_core();
    let all = ["model", "thought_level", "mode"];
    let full = options(&all, "pro");
    core.store
        .set_thread_options("antigravity:c1", &full)
        .unwrap();

    // The same options with other values are remembered at once.
    let (thread, generation) = attached(&core);
    let switched = options(&all, "flash");
    thread.handle(generation, SessionEvent::Options(switched.clone()));
    assert_eq!(
        core.store.thread_options("antigravity:c1").unwrap(),
        Some(switched.clone())
    );

    // Fewer options are shown but not remembered. Neither a turn end the agent did not confirm
    // (an ACP load can produce one) nor a failed turn it confirms counts. Later reports are
    // compared with what the thread showed before the first partial list, even if the cache
    // changed in the meantime. When the session ends the thread shows and remembers that again.
    let partial = options(&["mode"], "");
    thread.handle(generation, SessionEvent::Options(partial.clone()));
    assert_eq!(thread.state.lock().unwrap().options, partial);
    thread.handle(
        generation,
        SessionEvent::Item(ItemDraft::turn_end(
            "t1",
            StopReason::EndTurn,
            None,
            None,
            None,
        )),
    );
    confirm(&thread, generation, "t0", StopReason::Error);
    confirm(&thread, generation, "t0b", StopReason::Cancelled);
    assert_eq!(remembered(&core), all);
    core.store
        .set_thread_options("antigravity:c1", &partial)
        .unwrap();
    thread.handle(
        generation,
        SessionEvent::Options(options(&["thought_level", "mode"], "")),
    );
    assert_eq!(remembered(&core), ["mode"]);
    thread.handle(generation, SessionEvent::Closed { error: None });
    {
        let state = thread.state.lock().unwrap();
        assert_eq!(state.options, switched);
        assert!(!state.options_dirty && state.options_before.is_none());
    }
    assert!(thread.options_reported());
    assert_eq!(remembered(&core), all);

    // A turn the agent confirms after them makes them the thread's options.
    let (thread, generation) = attached(&core);
    thread.handle(generation, SessionEvent::Options(partial.clone()));
    assert_eq!(remembered(&core), all);
    confirm(&thread, generation, "t2", StopReason::EndTurn);
    assert_eq!(remembered(&core), ["mode"]);

    // A confirmation covers only the options it was shown with.
    thread.handle(generation, SessionEvent::Options(full.clone()));
    assert_eq!(remembered(&core), all);
    thread.handle(
        generation,
        SessionEvent::Options(options(&["model", "mode"], "pro")),
    );
    assert_eq!(remembered(&core), all);
}

#[tokio::test]
async fn vouched_options_may_offer_fewer() {
    let (_root, core) = test_core();
    core.store
        .set_thread_options(
            "antigravity:c1",
            &options(&["model", "thought_level", "mode"], "pro"),
        )
        .unwrap();
    let (thread, generation) = attached(&core);
    let switched = options(&["model", "mode"], "flash");
    thread.state.lock().unwrap().vouched_options = Some((generation, switched.clone()));
    thread.handle(generation, SessionEvent::Options(options(&["mode"], "")));
    assert_eq!(remembered(&core), ["model", "thought_level", "mode"]);
    thread.handle(generation, SessionEvent::Options(switched));
    assert_eq!(remembered(&core), ["model", "mode"]);
}

#[tokio::test]
async fn a_vouch_still_counts_when_the_session_ends_before_it_is_written() {
    let (_root, core) = test_core();
    core.store
        .set_thread_options("antigravity:c1", &options(&["model", "mode"], "pro"))
        .unwrap();
    let (thread, generation) = attached(&core);
    let partial = options(&["mode"], "");
    thread.handle(generation, SessionEvent::Options(partial.clone()));
    thread.state.lock().unwrap().vouch_confirmed(generation);
    thread.handle(generation, SessionEvent::Closed { error: None });
    assert_eq!(thread.state.lock().unwrap().options, partial);
    assert_eq!(remembered(&core), ["mode"]);
}

#[tokio::test]
async fn releasing_shows_earlier_options_before_the_agent_detaches() {
    let (_root, core) = test_core();
    let full = options(&["model", "mode"], "pro");
    core.store
        .set_thread_options("antigravity:c1", &full)
        .unwrap();
    let (thread, generation) = attached_to(&core, Quiet { stuck: true });
    thread.handle(generation, SessionEvent::Options(options(&["mode"], "")));
    let release = thread.release(Release::Detach { force: false });
    assert!(tokio::time::timeout(Duration::from_millis(50), release)
        .await
        .is_err());
    assert_eq!(thread.state.lock().unwrap().options, full);
    assert_eq!(remembered(&core), ["model", "mode"]);
}

#[tokio::test]
async fn starting_options_are_cached_unless_the_session_offered_more_since() {
    let (_root, core) = test_core();
    let cached = |key: &str| {
        core.home
            .read_state(|state| state.options.get(key).map(|cached| cached.options.len()))
    };
    let started = |ids: &[&str]| AgentOptionsResult {
        options: options(ids, "pro"),
        commands: Vec::new(),
        needs_session: false,
    };

    let (thread, generation) = attached(&core);
    thread.state.lock().unwrap().initial_options = Some(("a".into(), started(&["mode"])));
    thread.handle(
        generation,
        SessionEvent::Options(options(&["model", "mode"], "pro")),
    );
    confirm(&thread, generation, "t1", StopReason::EndTurn);
    assert_eq!(cached("a"), None);

    let (thread, generation) = attached(&core);
    thread.state.lock().unwrap().initial_options = Some(("b".into(), started(&["mode"])));
    thread.handle(generation, SessionEvent::Options(options(&["mode"], "")));
    confirm(&thread, generation, "t1", StopReason::EndTurn);
    assert_eq!(cached("b"), Some(1));
}

#[tokio::test]
async fn saved_choices_are_forgotten_only_when_a_confirmed_session_lacks_them() {
    let (_root, core) = test_core();
    let saved = |id: &str| {
        core.home.read_state(|state| {
            state
                .threads
                .get("antigravity:c1")
                .and_then(|overlay| overlay.options.get(id).cloned())
        })
    };
    for (id, value) in [
        ("model", "pro"),
        ("thought_level", "high"),
        ("effort", "max"),
    ] {
        Thread::save_option(&core, "antigravity:c1", id, value).unwrap();
    }
    let (thread, generation) = attached(&core);
    thread.handle(
        generation,
        SessionEvent::Options(options(&["model", "mode"], "flash")),
    );
    thread.state.lock().unwrap().unapplied_choices = vec![
        ("model".into(), "pro".into()),
        ("thought_level".into(), "low".into()),
        ("effort".into(), "max".into()),
    ];
    thread.remember_options(&core);
    assert_eq!(saved("effort").as_deref(), Some("max"));

    confirm(&thread, generation, "t1", StopReason::EndTurn);
    assert_eq!(saved("model").as_deref(), Some("pro"));
    assert_eq!(saved("thought_level").as_deref(), Some("high"));
    assert_eq!(saved("effort"), None);
}

#[tokio::test]
async fn a_choice_saved_again_before_a_confirmation_is_written_stays() {
    let (_root, core) = test_core();
    Thread::save_option(&core, "antigravity:c1", "model", "pro").unwrap();
    let (thread, generation) = attached(&core);
    thread.handle(generation, SessionEvent::Options(options(&["mode"], "")));
    let initial = {
        let mut state = thread.state.lock().unwrap();
        state.unapplied_choices = vec![("model".into(), "pro".into())];
        state.vouch_confirmed(generation)
    };
    {
        let _write = thread.options_write.lock().unwrap();
        Thread::save_option(&core, "antigravity:c1", "model", "pro").unwrap();
        thread
            .state
            .lock()
            .unwrap()
            .unapplied_choices
            .retain(|(id, _)| id != "model");
    }
    thread.turn_confirmed(&core, generation, initial);
    let saved = core.home.read_state(|state| {
        state
            .threads
            .get("antigravity:c1")
            .and_then(|overlay| overlay.options.get("model").cloned())
    });
    assert_eq!(saved.as_deref(), Some("pro"));
}

#[tokio::test]
async fn a_confirmed_list_is_what_later_reports_are_compared_with() {
    let (_root, core) = test_core();
    let all = ["model", "thought_level", "mode"];
    core.store
        .set_thread_options("antigravity:c1", &options(&all, "pro"))
        .unwrap();
    let (thread, generation) = attached(&core);
    let two = options(&["model", "mode"], "pro");
    thread.handle(generation, SessionEvent::Options(two.clone()));
    assert_eq!(remembered(&core), all);
    let _ = thread.state.lock().unwrap().vouch_confirmed(generation);
    let mut changed = two;
    changed[1].current_value = "flash".into();
    thread.handle(generation, SessionEvent::Options(changed.clone()));
    assert_eq!(
        core.store.thread_options("antigravity:c1").unwrap(),
        Some(changed)
    );
}

#[tokio::test]
async fn earlier_options_shown_again_keep_what_the_session_showed() {
    let (_root, core) = test_core();
    let full = options(&["model", "thought_level", "mode"], "pro");
    core.store
        .set_thread_options("antigravity:c1", &full)
        .unwrap();
    let shown = |thread: &Thread| thread.state.lock().unwrap().options.clone();

    // The pickers the session showed stay as it reported them; the others come back.
    let (thread, generation) = attached(&core);
    let mut partial = options(&["mode"], "");
    partial[0].current_value = "flash".into();
    partial[0].choices.retain(|choice| choice.value != "pro");
    Thread::save_option(&core, "antigravity:c1", "mode", "flash").unwrap();
    thread.handle(generation, SessionEvent::Options(partial.clone()));
    thread.handle(generation, SessionEvent::Closed { error: None });
    let mut expected = full;
    expected[2] = partial[0].clone();
    assert_eq!(shown(&thread), expected);
    assert_eq!(
        core.store.thread_options("antigravity:c1").unwrap(),
        Some(expected.clone())
    );

    // A saved choice the session refused is not shown as if it applied.
    let (thread, generation) = attached(&core);
    let mut refused = options(&["mode"], "");
    refused[0]
        .choices
        .retain(|choice| choice.value == "default");
    thread.handle(generation, SessionEvent::Options(refused.clone()));
    thread.handle(generation, SessionEvent::Closed { error: None });
    expected[2] = refused[0].clone();
    assert_eq!(shown(&thread), expected);
}

#[tokio::test]
async fn a_changed_catalog_is_remembered_as_reported() {
    let (_root, core) = test_core();
    core.store
        .set_thread_options("antigravity:c1", &options(&["model", "sandbox"], "pro"))
        .unwrap();
    let (thread, generation) = attached(&core);
    thread.handle(
        generation,
        SessionEvent::Options(options(&["model", "permissions"], "pro")),
    );
    assert_eq!(remembered(&core), ["model", "permissions"]);
}

#[tokio::test]
async fn set_option_vouches_when_adapter_emits_same_options_before_returning() {
    struct OptionSession {
        emitted: Mutex<Option<Vec<ConfigOption>>>,
        returned: Vec<ConfigOption>,
        thread: Mutex<Option<std::sync::Weak<Thread>>>,
        generation: u64,
    }
    #[verre_agent_api::async_trait]
    impl Session for OptionSession {
        fn native_id(&self) -> &str {
            "c1"
        }
        async fn send(&self, _: Vec<ContentBlock>) -> Result<()> {
            panic!("loading options must not send a prompt")
        }
        fn current_options(&self) -> Option<Vec<ConfigOption>> {
            Some(self.returned.clone())
        }
        async fn interrupt(&self) -> Result<()> {
            Ok(())
        }
        async fn set_option(&self, _: &str, _: &str) -> Result<Vec<ConfigOption>> {
            if let (Some(emitted), Some(thread)) = (
                self.emitted.lock().unwrap().take(),
                self.thread
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(std::sync::Weak::upgrade),
            ) {
                thread.handle(self.generation, SessionEvent::Options(emitted));
            }
            Ok(self.returned.clone())
        }
        async fn respond(&self, _: &str, _: RequestResolution) -> Result<()> {
            Ok(())
        }
        async fn detach(&self) {}
        fn wire_log(&self) -> Arc<verre_agent_api::WireLog> {
            Arc::new(verre_agent_api::WireLog::new(1024))
        }
    }

    struct DummyAgent {
        session: Arc<OptionSession>,
        attaches: Arc<std::sync::atomic::AtomicUsize>,
        sink: Mutex<Option<verre_agent_api::EventSink>>,
    }
    #[verre_agent_api::async_trait]
    impl verre_agent_api::Agent for DummyAgent {
        fn id(&self) -> &str {
            "antigravity"
        }
        async fn info(&self) -> verre_proto::AgentInfo {
            unreachable!()
        }
        async fn authenticate(&self, _: &str) -> Result<verre_proto::rpc::AuthenticateResult> {
            unreachable!()
        }
        async fn options(
            &self,
            _: Option<&Path>,
            _: &BTreeMap<String, String>,
        ) -> Result<verre_agent_api::AgentOptions> {
            unreachable!()
        }
        async fn list(&self, _: Option<String>) -> Result<verre_agent_api::SessionPage> {
            unreachable!()
        }
        async fn read(&self, _: &str, _: Option<&Path>) -> Result<verre_agent_api::Transcript> {
            unreachable!()
        }
        async fn start(
            &self,
            _: verre_agent_api::StartRequest,
            _: verre_agent_api::EventSink,
        ) -> Result<Arc<dyn Session>> {
            unreachable!()
        }
        async fn attach(
            &self,
            native_id: &str,
            _: Option<&Path>,
            sink: verre_agent_api::EventSink,
        ) -> Result<Arc<dyn Session>> {
            assert_eq!(native_id, "c1");
            self.attaches
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            *self.sink.lock().unwrap() = Some(sink);
            Ok(self.session.clone())
        }
        async fn shutdown(&self) {}
    }

    let root = tempfile::tempdir().unwrap();
    let home = crate::home::Home::open(root.path().join(".verre"), root.path().into()).unwrap();
    let fresh = options(&["model", "thought_level", "mode"], "pro");
    let attaches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let registry = crate::registry::Registry::new([Arc::new(DummyAgent {
        session: Arc::new(OptionSession {
            emitted: Mutex::new(None),
            returned: fresh.clone(),
            thread: Mutex::new(None),
            generation: 0,
        }),
        attaches: attaches.clone(),
        sink: Mutex::new(None),
    }) as Arc<dyn verre_agent_api::Agent>])
    .unwrap();
    let core = Core::new(home, registry);
    let cold = Arc::new(Thread::new(
        &core,
        Timeline::new(new_summary("antigravity", "c1", "Historical".into(), None)),
    ));
    assert_eq!(attaches.load(std::sync::atomic::Ordering::Relaxed), 0);
    assert_eq!(cold.prepare_options().await.unwrap().options, fresh);
    assert_eq!(cold.prepare_options().await.unwrap().options, fresh);
    assert_eq!(attaches.load(std::sync::atomic::Ordering::Relaxed), 1);
    drop(cold);
    core.store
        .set_thread_options(
            "antigravity:c1",
            &options(&["model", "thought_level", "mode"], "pro"),
        )
        .unwrap();

    // Case 1: Adapter emits the exact same reduced option list before set_option returns.
    let switched = options(&["model", "mode"], "flash");
    let session = Arc::new(OptionSession {
        emitted: Mutex::new(Some(switched.clone())),
        returned: switched.clone(),
        thread: Mutex::new(None),
        generation: 0,
    });
    let mut state = Timeline::new(new_summary("antigravity", "c1", "c1".into(), None));
    state.session = Some(session.clone());
    state.summary.live = true;
    state.show_options(&options(&["model", "thought_level", "mode"], "pro"));
    let thread = Arc::new(Thread::new(&core, state));
    *session.thread.lock().unwrap() = Some(Arc::downgrade(&thread));
    let result = thread
        .set_option(ThreadSetOptionParams {
            thread_id: "antigravity:c1".into(),
            option_id: "model".into(),
            value: "flash".into(),
        })
        .await
        .unwrap();
    assert_eq!(result.options, switched);
    assert_eq!(remembered(&core), ["model", "mode"]);

    // Case 2: A newer concurrent event with different options wins over the stale return value.
    let newer = options(&["model", "mode"], "pro");
    let stale = options(&["model", "mode"], "flash");
    let session2 = Arc::new(OptionSession {
        emitted: Mutex::new(Some(newer.clone())),
        returned: stale,
        thread: Mutex::new(None),
        generation: 0,
    });
    let mut state2 = Timeline::new(new_summary("antigravity", "c1", "c1".into(), None));
    state2.session = Some(session2.clone());
    state2.summary.live = true;
    let thread2 = Arc::new(Thread::new(&core, state2));
    *session2.thread.lock().unwrap() = Some(Arc::downgrade(&thread2));
    let result2 = thread2
        .set_option(ThreadSetOptionParams {
            thread_id: "antigravity:c1".into(),
            option_id: "model".into(),
            value: "flash".into(),
        })
        .await
        .unwrap();
    assert_eq!(result2.options, newer);
    assert_eq!(thread2.state.lock().unwrap().options, newer);
}

#[test]
fn listener_cancellation_replaces_and_cancels_prior_token() {
    let mut state = Timeline::new(new_summary("claude", "c1", "c1".into(), None));
    let first = state.reset_listener();
    assert!(!first.is_cancelled());
    let second = state.reset_listener();
    assert!(first.is_cancelled());
    assert!(!second.is_cancelled());
    state.cancel_listener();
    assert!(second.is_cancelled());
}

#[test]
fn record_send_ring_is_bounded_and_preserves_latest() {
    let mut state = Timeline::new(new_summary("claude", "c1", "c1".into(), None));
    for i in 0..(RETAINED_SENDS + 10) {
        state.record_send(Some(("client-a".into(), format!("msg-{i}"))));
    }
    assert_eq!(state.accepted_sends.len(), RETAINED_SENDS);
    assert!(!state
        .accepted_sends
        .contains(&("client-a".into(), "msg-0".into())));
    assert!(state
        .accepted_sends
        .contains(&("client-a".into(), format!("msg-{}", RETAINED_SENDS + 9))));
}
