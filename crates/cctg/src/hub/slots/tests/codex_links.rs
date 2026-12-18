use super::*;
use crate::wire::CodexEvent;

const NATIVE: &str = "aaaaaaaa-0000-4000-8000-000000000001-codex";

fn register(
    slots: &mut Slots,
    conn: u64,
    instance: u64,
    enrolled: Option<&str>,
) -> mpsc::Receiver<HubMsg> {
    rejoin(slots, conn, instance, enrolled, vec![])
}

fn rejoin(
    slots: &mut Slots,
    conn: u64,
    instance: u64,
    enrolled: Option<&str>,
    replay: Vec<crate::wire::EventId>,
) -> mpsc::Receiver<HubMsg> {
    let (to_agent, rx) = mpsc::channel(16);
    slots.on_agent(AgentEvent::CodexRegistered {
        conn,
        instance,
        replay,
        to_agent,
        register: Register {
            session_id: NATIVE.into(),
            host: "box".into(),
            cwd: CWD.into(),
            claude_pid: None,
            enrolled: enrolled.map(str::to_owned),
            client: None,
            verdict_ack: false,
            reply_permits: false,
            transcript_reads: true,
            console_keys: true,
            console_commands: true,
            console_line_chars: 750,
            files: true,
            front_files: true,
            session_reads: true,
            heartbeat: true,
            status_lines: false,
            private_place: true,
            sandbox: None,
        },
        cancelled_files: Default::default(),
    });
    rx
}

#[tokio::test(start_paused = true)]
async fn codex_cannot_take_a_shared_claude_slot_or_a_different_devices_thread() {
    let dir = TempDir::new("codex-harness");
    let (_, mut slots) = updating_slots(&dir);
    slots.on_hook(&end(A, 10));
    let _a = register(&mut slots, 1, 1, Some("one"));
    let group = &slots.registry.slots;
    assert_eq!(group.len(), 2);
    assert_eq!(group[0].current_session.as_deref(), Some(A));
    assert_eq!(group[1].current_session.as_deref(), Some(NATIVE));
    assert_ne!(group[0].folder_key, group[1].folder_key);
    assert!(slots.registry.desired_title(SlotId(1)).contains("Codex"));
    let _foreign = register(&mut slots, 2, 2, Some("other"));
    assert_eq!(slots.registry.sessions[NATIVE].agent, Some(1));
    assert!(!slots.conns.contains_key(&2));
    let _again = register(&mut slots, 3, 1, Some("one"));
    slots.codex_event(1, NATIVE, CodexEvent::Closed);
    assert_eq!(slots.registry.sessions[NATIVE].agent, Some(3));
    let mut stale = hook(
        NATIVE,
        HookEvent::Stop {
            prompt_id: Some("t".into()),
            last_assistant_message: Some("reply".into()),
            background: None,
        },
    );
    stale.transcript_path = "codex://1".into();
    assert!(!slots.current_codex_stop(&stale));
    stale.enrolled = Some("one".into());
    assert!(slots.current_codex_stop(&stale));
    let _new = register(&mut slots, 4, 9, Some("one"));
    assert!(!slots.current_codex_stop(&stale));
    slots.on_agent(AgentEvent::Disconnected { conn: 4 });
    tokio::time::advance(Duration::from_secs(30)).await;
    slots.expire_codex();
    assert!(slots.registry.is_live_top_level(NATIVE));
    tokio::time::advance(Duration::from_secs(31)).await;
    slots.expire_codex();
    assert!(!slots.registry.is_live_top_level(NATIVE));
}

#[tokio::test(start_paused = true)]
async fn a_cold_replay_is_limited_to_announced_events_and_the_previous_topics() {
    let dir = TempDir::new("codex-cold-replay");
    let (_, mut slots) = live_slots(&dir, options());
    let _a = register(&mut slots, 1, 21, Some("authorized"));
    slots
        .registry
        .topic_created(SlotId(0), Chat::GROUP, 100, "test", None);
    slots.first_codex_destination(SlotId(0));
    let mut old = hook(
        NATIVE,
        HookEvent::Stop {
            prompt_id: Some("previous-turn".into()),
            last_assistant_message: Some("answer".into()),
            background: None,
        },
    );
    old.enrolled = Some("authorized".into());
    old.transcript_path = "codex://21".into();
    let _b = rejoin(
        &mut slots,
        2,
        22,
        Some("authorized"),
        vec![old.event_id.clone()],
    );
    assert!(!slots.current_codex_stop(&old));
    assert_eq!(
        slots.codex_stop_destinations(&old),
        Some(vec![Place::topic(Chat::GROUP, 100)])
    );
    let mut foreign = old.clone();
    foreign.enrolled = Some("another".into());
    assert!(slots.codex_stop_destinations(&foreign).is_none());
    let mut extra = old.clone();
    extra.event_id = crate::wire::EventId::new();
    assert!(slots.codex_stop_destinations(&extra).is_none());
    slots.registry.topic_invalid(SlotId(0), Chat::GROUP, 100);
    slots
        .registry
        .topic_created(SlotId(0), Chat::GROUP, 101, "replacement", None);
    let allowed = slots.codex_stop_destinations(&old).unwrap();
    assert!(!allowed.contains(&slots.registry.place(SlotId(0)).unwrap()));
    let _c = register(&mut slots, 3, 23, Some("authorized"));
    assert!(slots.codex_stop_destinations(&old).is_none());
}

#[tokio::test(start_paused = true)]
async fn a_second_turn_in_a_replaced_topic_cannot_retarget_an_older_answer() {
    let dir = TempDir::new("codex-frozen-turns");
    let (_, mut slots) = live_slots(&dir, options());
    let _a = register(&mut slots, 1, 21, None);
    let at = |id| Place::topic(Chat::GROUP, id);
    let begin = |id: &str| CodexEvent::Activity {
        event: HookEvent::UserPromptSubmit {
            prompt_id: Some(id.into()),
        },
    };
    let answer = |turn: &str| {
        let mut post = hook(
            NATIVE,
            HookEvent::Stop {
                prompt_id: Some(turn.into()),
                last_assistant_message: Some("private answer".into()),
                background: None,
            },
        );
        post.transcript_path = "codex://21".into();
        post
    };
    slots
        .registry
        .topic_created(SlotId(0), Chat::GROUP, 100, "first", None);
    slots.first_codex_destination(SlotId(0));
    slots.codex_event(1, NATIVE, begin("first"));
    let first = answer("first");
    slots.on_agent(AgentEvent::Disconnected { conn: 1 });
    slots.registry.topic_invalid(SlotId(0), Chat::GROUP, 100);
    slots
        .registry
        .topic_created(SlotId(0), Chat::GROUP, 101, "second", None);
    let _again = register(&mut slots, 2, 21, None);
    slots.codex_event(2, NATIVE, begin("first")); // relink replays its active turn
    slots.codex_event(2, NATIVE, begin("second"));
    assert_eq!(slots.codex_stop_destinations(&first), Some(vec![at(100)]));
    let second = answer("second");
    assert_eq!(slots.codex_stop_destinations(&second), Some(vec![at(101)]));
    assert_eq!(
        slots.codex_stop_destinations(&answer("unobserved")),
        Some(vec![])
    );
    let _new = rejoin(
        &mut slots,
        3,
        22,
        None,
        vec![first.event_id.clone(), second.event_id.clone()],
    );
    assert_eq!(slots.codex_stop_destinations(&first), Some(vec![at(100)]));
    assert_eq!(slots.codex_stop_destinations(&second), Some(vec![at(101)]));
    let mut allowed = slots.codex_stop_destinations(&first).unwrap();
    allowed.retain(|p| slots.registry.slot_by_topic(*p) == Some(SlotId(0)));
    assert!(allowed.is_empty(), "the old topic has no surviving target");
}

#[tokio::test(start_paused = true)]
async fn permission_selector_rejects_foreign_repeated_and_rebound_presses() {
    let dir = TempDir::new("permission-selector");
    let (_, mut slots) = updating_slots(&dir);
    slots.options.allowlist = [7, 8].into_iter().collect();
    let mut link = connect_typing(&mut slots, 1);
    let mut supported = client(HUB_BUILD, false).unwrap();
    supported.permission_modes = true;
    slots.conns.get_mut(&1).unwrap().client = Some(supported);
    let issue = |slots: &mut Slots| {
        let place = Place::topic(Chat::GROUP, 100);
        let markup = slots
            .mode_keyboard(
                A,
                1,
                place,
                "Claude Code · default\n/permissions next default",
            )
            .unwrap();
        let data = markup["inline_keyboard"][0][0]["callback_data"]
            .as_str()
            .unwrap();
        assert!(data.len() <= 64);
        let Control::Callback(input) = press_in(Chat::GROUP, 100, 42, data) else {
            panic!()
        };
        input
    };
    let mut input = issue(&mut slots);
    input.sender = PrivateChat::of_user(8);
    assert_eq!(slots.mode_press(&input), Some(status::ANSWER_STALE));
    input.sender = owner_chat();
    input.thread_id = Some(999);
    assert_eq!(slots.mode_press(&input), Some(status::ANSWER_STALE));
    input.thread_id = Some(100);
    assert!(link.try_recv().is_err());
    assert_ne!(slots.mode_press(&input), Some(status::ANSWER_STALE));
    assert!(
        matches!(link.try_recv(),Ok(HubMsg::ConsoleCommand { text,.. }) if text == "/permissions next default")
    );
    assert_eq!(slots.mode_press(&input), Some(status::ANSWER_STALE));
    assert!(link.try_recv().is_err());
    let old = issue(&mut slots);
    let mut next = connect_typing(&mut slots, 2);
    assert_eq!(slots.mode_press(&old), Some(status::ANSWER_STALE));
    assert!(next.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn a_child_uses_the_spawning_input_and_only_while_active() {
    let dir = TempDir::new("codex-child-source");
    let (_, mut slots) = live_slots(&dir, options());
    let _link = register(&mut slots, 1, 9, None);
    slots
        .registry
        .topic_created(SlotId(0), Chat::GROUP, 100, "test", None);
    let agent = "bbbbbbbb-0000-4000-8000-000000000022";
    let at = Place::topic(Chat::GROUP, 100);
    slots.registry.sessions.get_mut(NATIVE).unwrap().alert_reply = Some((at, 71));
    let ask = |id| CodexEvent::Permission {
        id,
        source_thread: Some(agent.into()),
        tool: "Codex".into(),
        description: "test".into(),
        preview: "echo 1".into(),
    };
    slots.codex_event(1, NATIVE, ask(1));
    assert!(slots.hook_asks.is_empty());
    slots.codex_event(
        1,
        NATIVE,
        CodexEvent::Activity {
            event: HookEvent::SubagentStart {
                agent_id: agent.into(),
                agent_type: "child".into(),
            },
        },
    );
    slots.registry.sessions.get_mut(NATIVE).unwrap().alert_reply = Some((at, 92));
    slots.codex_event(1, NATIVE, ask(2));
    slots.check_hook_asks();
    let (_, prompt) = slots.prompts.iter().next().unwrap();
    assert_eq!(prompt.origin, Some(AnswerOrigin { place: at, id: 71 }));
    assert!(prompt.tool_name.contains("Субагент"));
    slots.codex_event(1, NATIVE, CodexEvent::Resolved { id: 2 });
    tokio::task::yield_now().await;
    slots.check_hook_asks();
    slots.codex_event(1, NATIVE, CodexEvent::Agents { active: vec![] });
    slots.codex_event(1, NATIVE, ask(3));
    assert!(slots.hook_asks.is_empty());
    assert!(slots.registry.sessions[NATIVE].codex_children.is_empty());
}

#[tokio::test(start_paused = true)]
async fn remote_decisions_do_not_outlive_the_request_or_disconnect() {
    let dir = TempDir::new("codex-approval");
    let (_, mut slots) = live_slots(&dir, options());
    let _link = register(&mut slots, 1, 9, None);
    slots
        .registry
        .topic_created(SlotId(0), Chat::GROUP, 100, "test", None);
    let open = |id| CodexEvent::Permission {
        id,
        source_thread: None,
        tool: "Codex".into(),
        description: "test".into(),
        preview: "echo 1".into(),
    };
    slots.codex_event(
        1,
        NATIVE,
        CodexEvent::Activity {
            event: HookEvent::UserPromptSubmit {
                prompt_id: Some("new".into()),
            },
        },
    );
    let consumed = |turn: &str, message_id| CodexEvent::Input {
        turn: turn.into(),
        receipt: Some(StreamItem::Channel {
            message_id,
            private: false,
            prompt_id: Some(turn.into()),
            thread_id: Some(100),
        }),
    };
    slots.handed_origin(NATIVE, Place::topic(Chat::GROUP, 100), 45);
    slots.codex_event(1, NATIVE, consumed("new", 45));
    slots.handed_origin(NATIVE, Place::topic(Chat::GROUP, 100), 46);
    slots.codex_event(1, NATIVE, consumed("old", 46));
    slots.codex_event(1, NATIVE, open(10));
    slots.check_hook_asks();
    assert!(slots.waiting(NATIVE));
    tokio::time::advance(Duration::from_secs(156)).await;
    slots.on_hook(&hook(
        NATIVE,
        HookEvent::ToolEnd {
            tool_use_id: "another".into(),
            background: None,
        },
    ));
    slots.on_hook(&hook(
        NATIVE,
        HookEvent::Stop {
            prompt_id: Some("old".into()),
            last_assistant_message: None,
            background: None,
        },
    ));
    slots.check_hook_asks();
    assert!(slots.waiting(NATIVE), "unrelated tool and previous Stop");
    assert!(slots.busy(NATIVE));
    assert_eq!(
        slots.registry.sessions[NATIVE].alert_reply,
        Some((Place::topic(Chat::GROUP, 100), 45))
    );
    slots.codex_event(1, NATIVE, consumed("new", 46));
    assert_eq!(slots.alert_origin(NATIVE).unwrap().id, 46);
    let (_, prompt) = slots.prompts.iter().next().unwrap();
    assert_eq!(
        prompt.origin.unwrap().id,
        45,
        "earlier alert keeps its own addressee"
    );
    slots.codex_event(1, NATIVE, CodexEvent::Resolved { id: 10 });
    tokio::task::yield_now().await;
    slots.check_hook_asks();
    assert!(!slots.waiting(NATIVE));
    slots.codex_event(1, NATIVE, open(11));
    slots.check_hook_asks();
    assert!(slots.waiting(NATIVE));
    slots.on_agent(AgentEvent::Disconnected { conn: 1 });
    tokio::task::yield_now().await;
    slots.check_hook_asks();
    assert!(!slots.waiting(NATIVE));
}
