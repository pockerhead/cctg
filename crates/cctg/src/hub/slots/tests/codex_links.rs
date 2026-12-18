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
    register_with_client(slots, conn, instance, enrolled, replay, None)
}

fn register_with_client(
    slots: &mut Slots,
    conn: u64,
    instance: u64,
    enrolled: Option<&str>,
    replay: Vec<crate::wire::EventId>,
    client: Option<Client>,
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
            client,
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

#[tokio::test]
async fn legacy_codex_update_never_offers_a_dead_button() {
    let dir = TempDir::new("codex-update-legacy");
    let (fake, mut slots) = live_slots(
        &dir,
        Options {
            build: Some(HUB_BUILD.into()),
            release: Some("v0.2.15".into()),
            allowlist: [7, 8].into_iter().collect(),
            ..options()
        },
    );
    let mut link = register(&mut slots, 1, 21, None);
    slots.conns.get_mut(&1).unwrap().client = client(OLD_BUILD, false);
    slots
        .registry
        .topic_created(SlotId(0), Chat::GROUP, 100, "test", None);
    slots.warn_outdated();
    let warnings = sent_texts(&fake).await;
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].1.is_none(), "unusable warning button");
    assert!(warnings[0].0.contains("вручную"));
    let (_, keyboard) = slots.status_view(SlotId(0), NATIVE, Instant::now());
    assert!(!keyboard.to_string().contains("status:update"));
    slots.on_control(press_in(Chat::GROUP, 100, 54, &format!("update:{NATIVE}")));
    assert!(slots.updates.is_empty());
    assert!(link.try_recv().is_err());
}

#[tokio::test]
async fn update_warning_needs_the_device_owner_and_the_live_topic() {
    let dir = TempDir::new("update-owner");
    let (_, mut slots) = updating_slots(&dir);
    slots.options.allowlist = [7, 8].into_iter().collect();
    let _link = register_client(&mut slots, 1, client(OLD_BUILD, true));
    let data = format!("update:{A}");
    let Control::Callback(mut input) = press_in(Chat::GROUP, 100, 54, &data) else {
        panic!()
    };
    input.sender = PrivateChat::of_user(8);
    slots.on_callback(input);
    assert!(slots.updates.is_empty(), "another group member");
    slots.on_control(press_in(Chat::GROUP, 101, 54, &data));
    assert!(slots.updates.is_empty(), "another topic");
    slots.on_control(press_in(Chat::GROUP, 100, 54, &data));
    assert!(slots.updates.contains_key(A));
}

#[tokio::test]
async fn a_delayed_update_is_cancelled_if_the_device_changes() {
    let dir = TempDir::new("update-owner-rebind");
    let (_, mut slots) = updating_slots(&dir);
    slots.options.allowlist = [7, 8].into_iter().collect();
    let mut link = register_client(&mut slots, 1, client(OLD_BUILD, true));
    slots.on_control(press_in(Chat::GROUP, 100, 54, &format!("update:{A}")));
    assert!(slots.updates.contains_key(A));
    slots.conns.get_mut(&1).unwrap().enrolled = Some("different-device".into());
    slots.pump_updates();
    assert!(link.try_recv().is_err());
    assert!(slots.updates.is_empty());
}

#[tokio::test(start_paused = true)]
async fn codex_update_offers_are_scoped_to_the_owner_status_and_connection() {
    use crate::wire::{CodexUpdate, InstallState};

    let dir = TempDir::new("codex-update");
    let (_, mut slots) = live_slots(
        &dir,
        Options {
            build: Some(HUB_BUILD.into()),
            release: Some("v0.2.15".into()),
            allowlist: [7, 8].into_iter().collect(),
            ..options()
        },
    );
    let connect = |slots: &mut Slots, conn| {
        register_with_client(slots, conn, 21, None, vec![], supported_client())
    };
    let mut link = connect(&mut slots, 1);
    let slot = SlotId(0);
    slots
        .registry
        .topic_created(slot, Chat::GROUP, 100, "test", None);
    slots.registry.slots[0]
        .view_mut(Chat::GROUP)
        .unwrap()
        .status = Some(StatusMessage {
        message_id: 501,
        pinned: false,
    });
    let button = |slots: &Slots, suffix: &str| {
        let (_, markup) = slots.status_view(slot, NATIVE, Instant::now());
        markup["inline_keyboard"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|r| r.as_array().unwrap())
            .filter_map(|b| b["callback_data"].as_str())
            .find(|s| s.ends_with(suffix))
            .map(str::to_owned)
    };
    let click = |data: &str| {
        let Control::Callback(input) = press_in(Chat::GROUP, 100, 501, data) else {
            panic!()
        };
        input
    };
    let versions = |request_id| CodexEvent::UpdateResult {
        request_id,
        state: InstallState::Available("0.179.0".into()),
    };
    let check = button(&slots, ":check").unwrap();
    assert!(check.len() <= 64 && button(&slots, ":cli").is_none());
    slots.on_callback(click(&check));
    slots.on_callback(click(&check));
    let HubMsg::CodexUpdate {
        request_id,
        action: CodexUpdate::CheckCli,
    } = link.try_recv().unwrap()
    else {
        panic!()
    };
    slots.codex_event(1, NATIVE, versions(request_id ^ 1));
    assert!(button(&slots, ":cli").is_none());
    slots.codex_event(1, NATIVE, versions(request_id));
    let cli = button(&slots, ":cli").unwrap();
    assert!(button(&slots, ":check").is_none());
    let mut other = click(&cli);
    other.sender = PrivateChat::of_user(8);
    slots.on_callback(other);
    slots.on_control(press_in(Chat::GROUP, 100, 502, &cli));
    slots.on_control(press_in(Chat::GROUP, 101, 501, &cli));
    slots.on_callback(click(&check));
    assert!(link.try_recv().is_err());
    slots.on_callback(click(&cli));
    slots.on_callback(click(&cli));
    assert!(matches!(link.try_recv(), Ok(HubMsg::CodexUpdate {
        action: CodexUpdate::Cli { offer }, ..
    }) if offer == request_id));
    assert!(link.try_recv().is_err());
    tokio::time::advance(Duration::from_secs(13 * 60)).await;
    assert!(
        slots
            .status_view(slot, NATIVE, Instant::now())
            .0
            .contains("Нет подтверждения")
    );
    let mut next = connect(&mut slots, 2);
    slots.on_callback(click(&cli));
    slots.codex_event(1, NATIVE, versions(request_id));
    assert!(button(&slots, ":cli").is_none());
    assert!(next.try_recv().is_err());
}

fn supported_client() -> Option<Client> {
    let mut supported = client(OLD_BUILD, false)?;
    supported.codex_updates = Some(Box::new(crate::wire::CodexVersions {
        adapter: Some("v0.2.14".into()),
        cli: Some("0.177.1".into()),
    }));
    Some(supported)
}

#[tokio::test(start_paused = true)]
async fn bulk_update_reaches_both_adapters_without_a_cli_check_or_topic_buttons() {
    use crate::wire::{CodexUpdate, InstallState};

    let dir = TempDir::new("codex-bulk-update");
    let (fake, mut slots) = live_slots(
        &dir,
        Options {
            build: Some("b".repeat(40)),
            release: Some("v0.2.15".into()),
            allowlist: [7, 8].into_iter().collect(),
            ..menu_options()
        },
    );
    slots.registry.control_bot = Some(999);
    slots.on_hook(&start(A, 10));
    let mut claude = register_client(&mut slots, 1, client(OLD_BUILD, true));
    let mut codex = register_with_client(&mut slots, 2, 21, None, vec![], supported_client());
    let who = owner_chat();
    for (ix, session) in [A, NATIVE].into_iter().enumerate() {
        let slot = SlotId(ix);
        slots
            .registry
            .topic_created(slot, Chat::GROUP, 100 + ix as i64, "test", None);
        let (_, markup) = slots.status_view(slot, session, Instant::now());
        assert!(!markup.to_string().contains("Обновить"));
        assert!(!markup.to_string().contains("cu:"));
    }
    slots.warn_outdated();
    assert!(sent_texts(&fake).await.is_empty());
    assert_eq!(slots.sessions_view(who, 0).outdated, 2);
    assert_eq!(
        slots.update_all(PrivateChat::of_user(8)),
        menu::ANSWER_ALL_CURRENT
    );
    assert!(codex.try_recv().is_err() && claude.try_recv().is_err());
    assert_eq!(slots.update_all(who), menu::updates_asked(2));
    assert_eq!(slots.update_all(who), menu::ANSWER_ALL_CURRENT);
    let HubMsg::CodexUpdate {
        request_id,
        action: CodexUpdate::Adapter { release, build },
    } = codex.try_recv().unwrap()
    else {
        panic!()
    };
    assert_eq!(release, "v0.2.15");
    assert_eq!(build, "b".repeat(40));
    slots.pump_updates();
    assert!(
        matches!(claude.try_recv(), Ok(HubMsg::Update { release: Some(tag), .. }) if tag==release)
    );
    slots.codex_event(
        2,
        NATIVE,
        CodexEvent::UpdateResult {
            request_id,
            state: InstallState::Installed(release),
        },
    );
    let view = slots.sessions_view(who, 0);
    assert_eq!(view.outdated, 0);
    let controls = view.rows.iter().find_map(|r| r.versions.as_ref()).unwrap();
    assert!(controls.note.contains("со следующего запуска"));
    assert!(
        controls
            .buttons
            .iter()
            .all(|(label, _)| *label == "Проверить Codex CLI")
    );
    assert!(codex.try_recv().is_err());
    assert!(claude.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn a_local_hub_or_a_newer_adapter_is_never_a_bulk_downgrade() {
    let dir = TempDir::new("codex-no-downgrade");
    let (_, mut slots) = live_slots(
        &dir,
        Options {
            build: Some("b".repeat(40)),
            allowlist: [7].into_iter().collect(),
            ..menu_options()
        },
    );
    slots.registry.control_bot = Some(999);
    for (conn, tag) in [(1, None), (2, Some("v0.2.12")), (3, Some("v0.2.14"))] {
        slots.options.release = tag.map(str::to_owned);
        let mut link = register_with_client(&mut slots, conn, 21, None, vec![], supported_client());
        assert_eq!(slots.update_all(owner_chat()), menu::ANSWER_ALL_CURRENT);
        assert!(link.try_recv().is_err());
    }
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
async fn codex_file_consent_is_only_for_new_root_uploads_of_the_owner() {
    let dir = TempDir::new("codex-file-consent");
    let (_, mut slots) = live_slots(
        &dir,
        Options {
            allowlist: [7, 8].into_iter().collect(),
            ..menu_options()
        },
    );
    slots.registry.control_bot = Some(999);
    let mut link = register(&mut slots, 1, 21, None);
    let slot = SlotId(0);
    let group = slots.registry.default_group;
    assert!(matches!(
        slots.share_slot(slot, group, Some("user")),
        ShareOutcome::Shared
    ));
    slots
        .registry
        .topic_created(slot, Chat::Group(group), 100, "test", None);
    slots.panel_turn(NATIVE, Some("public"));
    assert!(!slots.local_only(NATIVE));
    let owner = owner_chat();
    assert!(slots.panel_owner(slot, owner));
    let root = crate::wire::codex_thread(NATIVE);
    let file = "Codex · отправка файлов в тему";
    let args = r#"{"path":"report.txt","caption":"test"}"#;
    let ask = |id, source: Option<&str>, tool: &str, preview: &str| CodexEvent::Permission {
        id,
        source_thread: source.map(str::to_owned),
        tool: tool.into(),
        description: String::new(),
        preview: preview.into(),
    };
    let grant = || serde_json::from_str(r#"{"codex_files":true}"#).unwrap();
    slots.registry.person_mut(PrivateChat::of_user(8)).settings = grant();
    slots.codex_event(1, NATIVE, ask(1, root, file, args));
    assert_eq!(slots.hook_asks.len(), 1);
    slots.registry.person_mut(owner).settings = grant();
    slots.codex_event(1, NATIVE, ask(1, root, file, args));
    slots.codex_event(1, NATIVE, ask(2, root, file, args));
    tokio::task::yield_now().await;
    assert_eq!(slots.hook_asks.len(), 1, "only the original prompt remains");
    assert!(matches!(
        link.try_recv(),
        Ok(HubMsg::CodexDecision {
            id: 2,
            behavior: Some(Behavior::Allow),
            answers: None
        })
    ));

    let child = "bbbbbbbb-0000-4000-8000-000000000022";
    slots
        .registry
        .sessions
        .get_mut(NATIVE)
        .unwrap()
        .codex_children
        .insert(child.into(), None);
    for event in [
        ask(3, root, "Codex · команда", args),
        ask(4, root, "Codex · MCP", args),
        ask(5, Some(child), file, args),
        ask(6, None, file, args),
        ask(7, root, file, r#"{"command":"echo 1"}"#),
        ask(8, root, file, r#"{"path":"a","command":"echo 1"}"#),
    ] {
        slots.codex_event(1, NATIVE, event);
    }
    slots
        .registry
        .sessions
        .get_mut(NATIVE)
        .unwrap()
        .panel_device = Some("revoked".into());
    slots.codex_event(1, NATIVE, ask(9, root, file, args));
    tokio::task::yield_now().await;
    assert!(link.try_recv().is_err());
    assert_eq!(slots.hook_asks.len(), 8);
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
