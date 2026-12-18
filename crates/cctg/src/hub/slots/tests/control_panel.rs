use super::*;

fn isolated(dir: &TempDir) -> Slots {
    let (_, mut slots) = live_slots(
        dir,
        Options {
            allowlist: [7, 8].into_iter().collect(),
            ..menu_options()
        },
    );
    slots.registry.control_bot = Some(999);
    slots.on_hook(&start(A, 10));
    slots
}

fn publish(slots: &mut Slots) {
    let group = slots.registry.default_group;
    assert!(matches!(
        slots.share_slot(SlotId(0), group, Some("user")),
        ShareOutcome::Shared
    ));
    slots
        .registry
        .topic_created(SlotId(0), Chat::Group(group), 110, "topic", None);
}

fn prompt(id: &str) -> HookPost {
    hook(
        A,
        HookEvent::UserPromptSubmit {
            prompt_id: Some(id.to_owned()),
        },
    )
}

#[tokio::test(start_paused = true)]
async fn unassigned_controls_never_produce_a_work_topic_or_expose_history_by_prefix() {
    let dir = TempDir::new("panel-private");
    let mut hub = isolated(&dir);
    hub.registry.closed.insert(owner_chat());
    hub.ensure_private_views();
    assert!(hub.registry.topic_work(&hub.options.icons, true).is_empty());
    assert!(hub.registry.place(SlotId(0)).is_none());
    let place = Place::new(hub.registry.default_chat(), None);
    for prefix in [None, Some(A)] {
        assert!(commands::resolve(&hub.registry, place, prefix).is_err());
    }
    hub.on_hook(&prompt("private-turn"));
    publish(&mut hub);
    let public = hub.registry.place(SlotId(0)).unwrap();
    assert!(commands::resolve(&hub.registry, public, None).is_err());
    hub.on_hook(&prompt("next-turn"));
    assert!(commands::resolve(&hub.registry, public, None).is_err());
    hub.on_hook(&end(A, 10));
    hub.on_hook(&start(B, 11));
    assert_ne!(hub.current_slot(B), Some(SlotId(0)));
    assert!(hub.registry.place(hub.current_slot(B).unwrap()).is_none());
}

#[tokio::test(start_paused = true)]
async fn a_turn_in_progress_cannot_publish_its_files_tools_and_child_results_to_a_new_group() {
    let dir = TempDir::new("panel-block");
    let mut hub = isolated(&dir);
    connect(&mut hub, 1, A, Some(10));
    hub.on_hook(&prompt("local"));
    hub.registry
        .confirm_subagent("abcde", A, "private header".to_owned());
    let key = BlockKey::Agent("abcde".to_owned());
    hub.finish_block(key.clone(), "private body".to_owned());
    publish(&mut hub);
    let hidden = hub.registry.block_work(10);
    assert!(hidden.is_empty(), "{hidden:?}");
    hub.finish_block(key, "late local result".to_owned());
    assert!(hub.registry.block_work(10).is_empty());
    assert!(hub.live_reply_slot(1, A).is_none());
    hub.on_hook(&hook(
        A,
        HookEvent::ToolStart {
            tool_use_id: "private-tool".into(),
            line: "private cmd".into(),
        },
    ));
    let (text, _) = hub.status_view(SlotId(0), A, Instant::now());
    assert!(!text.contains("private cmd"), "{text}");
    hub.handed_origin(A, hub.registry.place(SlotId(0)).unwrap(), 33);
    assert!(
        hub.local_only(A),
        "a queued prompt cannot publish the current local turn"
    );
    hub.on_hook(&prompt("public"));
    assert!(hub.live_reply_slot(1, A).is_some());
}

#[tokio::test(start_paused = true)]
async fn switching_bots_keeps_explicit_group_topics_but_not_legacy_fallback_publications() {
    let dir = TempDir::new("panel-load");
    let mut hub = isolated(&dir);
    hub.registry.control_bot = None;
    let group = hub.registry.default_group;
    let chat = Chat::Group(group);
    hub.registry.add_view(SlotId(0), chat);
    hub.mark_fallback(SlotId(0));
    hub.on_hook(&start(B, 11));
    hub.registry.add_view(SlotId(1), chat);
    hub.registry
        .topic_created(SlotId(1), chat, 300, "explicit", None);
    hub.registry.person_mut(owner_chat()).menu = Some(33);
    let store = RegistryStore::open(dir.path()).unwrap();
    store.save(&RegistryStore::encode(&hub.registry)).unwrap();
    let mut reloaded = store.load_for_bot(group, Some(999)).unwrap();
    assert_eq!(reloaded.person(owner_chat()).unwrap().menu, None);
    reloaded.private = true;
    assert_eq!(reloaded.place(SlotId(1)), Some(Place::new(chat, Some(300))));
    assert!(reloaded.place(SlotId(0)).is_none());
    assert!(
        reloaded
            .topic_work(&hub.options.icons, false)
            .iter()
            .all(|job| !matches!(
                job,
                TopicJob::Create {
                    slot: SlotId(0),
                    ..
                }
            ))
    );
    reloaded.person_mut(owner_chat()).menu = Some(88);
    store.save(&RegistryStore::encode(&reloaded)).unwrap();
    assert_eq!(
        store
            .load_for_bot(group, Some(999))
            .unwrap()
            .person(owner_chat())
            .unwrap()
            .menu,
        Some(88)
    );
    assert_eq!(
        store
            .load_for_bot(group, Some(998))
            .unwrap()
            .person(owner_chat())
            .unwrap()
            .menu,
        None
    );
}

#[tokio::test(start_paused = true)]
async fn unlinked_claude_leaves_permissions_in_the_terminal_and_reuses_an_idle_private_slot() {
    let dir = TempDir::new("panel-permission");
    let mut hub = isolated(&dir);
    let request = |session: &str| crate::wire::PermissionPost {
        v: crate::wire::VERSION,
        host: "box".to_owned(),
        session_id: session.to_owned(),
        tool_name: "Bash".to_owned(),
        description: "private".to_owned(),
        input_preview: "private".to_owned(),
    };
    let (answer, mut received) = oneshot::channel();
    hub.on_permission_ask(PermissionAsk {
        post: request(A),
        answer,
    });
    assert!(matches!(
        received.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    ));
    let owner = owner_chat();
    assert!(hub.panel_owner(SlotId(0), owner));
    assert!(!hub.panel_owner(SlotId(0), PrivateChat::of_user(8)));
    let previous = hub.registry.slots[0].root_epoch;
    hub.on_hook(&end(A, 10));
    hub.on_hook(&start(B, 11));
    assert_eq!(hub.current_slot(B), Some(SlotId(0)));
    assert_ne!(hub.registry.slots[0].root_epoch, previous);
    assert!(hub.registry.place(SlotId(0)).is_none());
    publish(&mut hub);
    let (answer, mut received) = oneshot::channel();
    hub.on_permission_ask(PermissionAsk {
        post: request(B),
        answer,
    });
    assert!(matches!(
        received.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    ));
    hub.on_hook(&hook(
        B,
        HookEvent::UserPromptSubmit {
            prompt_id: Some("next".to_owned()),
        },
    ));
    let (answer, mut received) = oneshot::channel();
    hub.on_permission_ask(PermissionAsk {
        post: request(B),
        answer,
    });
    assert_eq!(hub.hook_asks.len(), 1);
    assert!(matches!(
        received.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
}

#[tokio::test(start_paused = true)]
async fn a_disputed_or_revoked_device_does_not_inherit_the_previous_owners_panel() {
    let dir = TempDir::new("panel-owners");
    let mut hub = isolated(&dir);
    let owner = owner_chat();
    let other = PrivateChat::of_user(8);
    assert!(hub.panel_owner(SlotId(0), owner));
    hub.registry.add_view(SlotId(0), Chat::Private(other));
    assert!(!hub.panel_owner(SlotId(0), owner));
    assert!(!hub.panel_owner(SlotId(0), other));
    hub.registry.remove_view(SlotId(0), Chat::Private(other));
    hub.registry.sessions.get_mut(A).unwrap().panel_device = Some("missing".into());
    hub.hook_owners.clear();
    assert!(!hub.panel_owner(SlotId(0), owner));
    assert!(!hub.panel_owner(SlotId(0), other));
}

#[tokio::test(start_paused = true)]
async fn old_fallback_is_inert_and_explicit_reuse_cannot_read_the_private_gap() {
    let dir = TempDir::new("panel-adopt");
    let mut hub = isolated(&dir);
    let slot = SlotId(0);
    let group = hub.registry.default_group;
    let chat = Chat::Group(group);
    hub.registry.join_group(group, None, true, true);
    hub.registry.add_view(slot, chat);
    hub.mark_fallback(slot);
    hub.registry.topic_created(slot, chat, 500, "old", None);
    let view = hub.registry.slots[0].view_mut(chat).unwrap();
    view.status = Some(crate::hub::registry::StatusMessage {
        message_id: 501,
        pinned: false,
    });
    let old = MessageKey::new(chat, 501);
    let stale = hub.status_slot(old);
    assert!(hub.registry.place(slot).is_none());
    assert!(
        hub.registry
            .slot_by_topic(Place::topic(chat, 500))
            .is_none()
    );
    hub.on_hook(&prompt("not-published"));
    let Control::Callback(click) = menu_press(MENU, "dummy") else {
        unreachable!()
    };
    assert_eq!(
        hub.press_pick(&click, 0, group, PickAction::Share),
        status::ANSWER_SHARED
    );
    assert_eq!(hub.registry.place(slot), Some(Place::topic(chat, 500)));
    let entry = &hub.registry.sessions[A];
    assert!(
        entry.private_prefix && entry.wait_for_public_turn,
        "the release boundary ran"
    );
    assert!(entry.stream.as_ref().unwrap().offset.is_none());
    assert!(commands::resolve(&hub.registry, Place::topic(chat, 500), None).is_err());
    assert_eq!(stale, None);
}

#[tokio::test(start_paused = true)]
async fn a_muted_fallback_cannot_supply_a_status_button_or_copy() {
    let dir = TempDir::new("panel-dormant");
    let mut hub = isolated(&dir);
    let slot = SlotId(0);
    let hidden = hub.registry.default_chat();
    hub.registry.add_view(slot, hidden);
    hub.mark_fallback(slot);
    hub.registry
        .topic_created(slot, hidden, 501, "fallback", None);
    let visible = Chat::Group(GroupChat::of(-1000042));
    hub.registry
        .join_group(GroupChat::of(-1000042), None, true, true);
    hub.registry.add_view(slot, visible);
    hub.registry
        .topic_created(slot, visible, 600, "public", None);
    let state = |id| crate::hub::registry::StatusMessage {
        message_id: id,
        pinned: false,
    };
    hub.registry.slots[0].view_mut(visible).unwrap().status = Some(state(601));
    hub.sync_mirror_status(slot);
    assert!(
        !hub.mirror_shown
            .contains_key(&(slot, Place::topic(hidden, 501)))
    );
    hub.registry.slots[0].view_mut(hidden).unwrap().status = Some(state(502));
    assert_eq!(hub.status_slot(MessageKey::new(hidden, 502)), None);
    assert_eq!(hub.status_slot(MessageKey::new(visible, 601)), Some(slot));
}
