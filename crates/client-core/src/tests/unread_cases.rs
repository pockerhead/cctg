use super::*;
use crate::proto::{AnswerId, UnreadState, UnreadTopic};

fn id(offset: u64) -> AnswerId {
    AnswerId { offset, index: 0 }
}

fn attach(core: &mut Core) {
    core.on_link(LinkEvent::Up, 0);
    frame(
        core,
        HubFrontMsg::Attached {
            caps: vec!["items".into(), "actions".into(), "unread".into()],
            frontend_id: "0123abcd".into(),
            display_name: "Tester".into(),
        },
    );
}

fn root(core: &mut Core, epoch: u64, seq: u64) {
    frame(
        core,
        HubFrontMsg::Snapshot {
            snapshot: Snapshot {
                cursor: Cursor { epoch, seq },
                slots: vec![SlotView {
                    slot: 2,
                    host: "box".into(),
                    folder: "app".into(),
                    ordinal: 1,
                    current_session: Some(ID.into()),
                    state: SlotPhase::Alive,
                    domain: None,
                }],
                sessions: vec![session(ID)],
                interactions: vec![],
            },
            devices: vec![],
        },
    );
}

fn connected() -> (Core, FakeTransport) {
    let (mut core, wire) = client(MemStore::with_saved(saved(tcp())));
    attach(&mut core);
    root(&mut core, 3, 7);
    wire.drain();
    (core, wire)
}

fn topic() -> UnreadTopic {
    UnreadTopic {
        slot: 2,
        session: ID.into(),
        generation: 42,
        count: 2,
        first: Some(id(1)),
        last: Some(id(5)),
        state: UnreadState::Fresh,
    }
}

fn publish(core: &mut Core, revision: u64, topic: UnreadTopic) {
    frame(
        core,
        HubFrontMsg::Unread {
            cursor: Cursor { epoch: 3, seq: 7 },
            revision,
            topics: vec![topic],
        },
    );
}

fn page(core: &mut Core, req: u64, from: u64, to: u64, items: Vec<Item>) {
    frame(
        core,
        HubFrontMsg::Items {
            req,
            page: ItemPage {
                from,
                to,
                items,
                more: true,
                ..Default::default()
            },
        },
    );
}

fn watched() -> (Core, FakeTransport) {
    let (mut core, wire) = connected();
    publish(&mut core, 8, topic());
    let req = open(&mut core, &wire, ID);
    page(&mut core, req, 4, 8, vec![prompt(5, 0), prompt(6, 0)]);
    assert!(matches!(
        frames(&wire).as_slice(),
        [FrontMsg::Watch { from: 8, .. }]
    ));
    (core, wire)
}

#[test]
fn replaces_only_after_the_right_fleet_and_never_opens_a_feed_to_count() {
    let (mut core, wire) = client(MemStore::with_saved(saved(tcp())));
    attach(&mut core);
    wire.drain();
    publish(&mut core, 8, topic());
    assert!(!core.unread().synced());
    root(&mut core, 3, 7);
    assert_eq!(core.unread().fresh(2, ID), Some(&topic()));
    let future = |revision, seq| HubFrontMsg::Unread {
        cursor: Cursor { epoch: 3, seq },
        revision,
        topics: vec![UnreadTopic {
            count: revision,
            ..topic()
        }],
    };
    frame(&mut core, future(9, 10));
    frame(&mut core, future(10, 12));
    frame(&mut core, future(9, 8));
    assert!(!core.unread().synced());
    assert_eq!(core.unread().topic(2, ID), Some(&topic()));
    let advance = |seq| HubFrontMsg::Event {
        seq,
        event: Event::SlotRemoved { slot: 77 },
    };
    frame(&mut core, advance(10));
    assert!(!core.unread().synced());
    frame(&mut core, advance(12));
    frame(&mut core, advance(14));
    frame(&mut core, future(9, 7));
    frame(
        &mut core,
        HubFrontMsg::Unread {
            cursor: Cursor { epoch: 88, seq: 1 },
            revision: 99,
            topics: vec![],
        },
    );
    assert_eq!(core.unread().fresh(2, ID).unwrap().count, 10);
    for event in [
        Event::SlotRemoved { slot: 2 },
        Event::SessionRemoved { id: ID.into() },
    ] {
        frame(&mut core, HubFrontMsg::Event { seq: 15, event });
        assert!(core.unread().topic(2, ID).is_none());
        root(&mut core, 3, 14);
        assert!(core.unread().topic(2, ID).is_none());
        frame(&mut core, future(11, 14));
    }
    let mut child = session(ID);
    child.kind = SessionKind::Nested { parent: None };
    frame(
        &mut core,
        HubFrontMsg::Event {
            seq: 16,
            event: Event::SessionUpsert(Box::new(child)),
        },
    );
    publish(&mut core, 12, topic());
    assert!(core.unread().topic(2, ID).is_none());
    assert!(frames(&wire).is_empty());
}

#[test]
fn empty_replay_resync_and_epoch_changes_require_a_new_pair() {
    let (mut core, wire) = watched();
    let old = core.read_window(&key(ID)).unwrap();
    core.viewed(&key(ID), old, &[id(5)]);
    frames(&wire);
    core.on_link(LinkEvent::Down { why: Down::Closed }, 1);
    assert_eq!(core.unread().topic(2, ID), Some(&topic()));
    assert!(core.unread().fresh(2, ID).is_none());
    core.command(Command::Reconnect, 2, 0);
    attach(&mut core);
    assert!(core.read_window(&key(ID)).is_none());
    publish(&mut core, 7, topic());
    assert!(!core.unread().synced());
    publish(&mut core, 8, topic());
    core.viewed(&key(ID), old, &[id(5)]);
    assert!(
        !frames(&wire)
            .iter()
            .any(|f| matches!(f, FrontMsg::Viewed { .. }))
    );
    let new = core.read_window(&key(ID)).unwrap();
    core.viewed(&key(ID), new, &[id(5)]);
    assert!(matches!(
        frames(&wire).as_slice(),
        [FrontMsg::Viewed { .. }]
    ));
    frame(
        &mut core,
        HubFrontMsg::Resync {
            reason: Resync::Gap,
        },
    );
    assert!(core.read_window(&key(ID)).is_none());
    root(&mut core, 3, 9);
    assert!(core.read_window(&key(ID)).is_none());
    publish(&mut core, 8, topic());
    assert!(core.read_window(&key(ID)).is_some());
    frame(
        &mut core,
        HubFrontMsg::Resync {
            reason: Resync::Restarted,
        },
    );
    root(&mut core, 4, 1);
    assert!(core.unread().topic(2, ID).is_none());
    publish(&mut core, 99, topic());
    assert!(!core.unread().synced());
    frame(
        &mut core,
        HubFrontMsg::Unread {
            cursor: Cursor { epoch: 4, seq: 1 },
            revision: 1,
            topics: vec![topic()],
        },
    );
    assert_eq!(core.unread().fresh(2, ID), Some(&topic()));
    assert!(core.feeds().get(&key(ID)).unwrap().items.is_empty());
}

#[test]
fn disconnect_in_resync_cannot_request_an_empty_replay_of_the_old_cursor() {
    let (mut core, wire) = watched();
    frame(
        &mut core,
        HubFrontMsg::Resync {
            reason: Resync::Gap,
        },
    );
    core.command(Command::Reconnect, 0, 0);
    attach(&mut core);
    assert!(matches!(
        frames(&wire).first(),
        Some(FrontMsg::AttachFrontend { since: None, .. })
    ));
    publish(&mut core, 8, topic());
    assert!(core.read_window(&key(ID)).is_none());
    root(&mut core, 3, 10);
    assert!(core.read_window(&key(ID)).is_some());
}

#[test]
fn opening_while_a_new_binding_waits_for_fleet_does_not_trust_a_reused_offset() {
    let (mut core, wire) = connected();
    publish(&mut core, 8, topic());
    frame(
        &mut core,
        HubFrontMsg::Unread {
            cursor: Cursor { epoch: 3, seq: 10 },
            revision: 9,
            topics: vec![UnreadTopic {
                generation: 43,
                ..topic()
            }],
        },
    );
    let req = open(&mut core, &wire, ID);
    page(&mut core, req, 0, 8, vec![prompt(1, 0)]);
    assert!(core.read_window(&key(ID)).is_none());
    frames(&wire);
    root(&mut core, 3, 10);
    assert!(core.feeds().get(&key(ID)).unwrap().items.is_empty());
    assert!(matches!(
        frames(&wire).as_slice(),
        [
            FrontMsg::Unwatch { .. },
            FrontMsg::ReadItems {
                at: PageAt::Before { to: None },
                ..
            }
        ]
    ));
}

#[test]
fn a_reset_cannot_be_cleared_by_an_already_pending_replacement() {
    let (mut core, wire) = watched();
    frame(
        &mut core,
        HubFrontMsg::Unread {
            cursor: Cursor { epoch: 3, seq: 10 },
            revision: 9,
            topics: vec![topic()],
        },
    );
    frame(
        &mut core,
        HubFrontMsg::Live {
            session: ID.into(),
            page: ItemPage {
                reset: true,
                to: 8,
                items: vec![prompt(1, 0)],
                ..Default::default()
            },
        },
    );
    root(&mut core, 3, 10);
    assert!(core.read_window(&key(ID)).is_none());
    publish(
        &mut core,
        10,
        UnreadTopic {
            state: UnreadState::CatchingUp,
            ..topic()
        },
    );
    publish(&mut core, 11, topic());
    assert!(core.read_window(&key(ID)).is_some());
    assert!(frames(&wire).is_empty());
}

#[test]
fn large_sample_is_split_by_wire_size_and_preserves_every_index() {
    let (mut core, wire) = connected();
    let offset = u64::MAX - 1;
    let ids: Vec<_> = (0..2048)
        .map(|i| AnswerId {
            offset,
            index: u32::MAX - 2048 + i,
        })
        .collect();
    publish(
        &mut core,
        1,
        UnreadTopic {
            count: ids.len() as u64,
            first: ids.first().copied(),
            last: ids.last().copied(),
            ..topic()
        },
    );
    let req = open(&mut core, &wire, ID);
    page(
        &mut core,
        req,
        offset,
        u64::MAX,
        ids.iter().map(|id| prompt(offset, id.index)).collect(),
    );
    frames(&wire);
    let stamp = core.read_window(&key(ID)).unwrap();
    core.viewed(&key(ID), stamp, &ids);
    let sent = frames(&wire);
    assert!(sent.len() > 1);
    let mut actual = Vec::new();
    for frame in sent {
        assert!(proto::encode(&frame).len() < proto::MAX_UP);
        let FrontMsg::Viewed { ids, .. } = frame else {
            panic!()
        };
        assert!(!ids.is_empty());
        actual.extend(ids);
    }
    assert_eq!(actual, ids);
    core.viewed(&key(ID), stamp, &ids);
    assert!(wire.drain().is_empty());
}

#[test]
fn downgrade_forget_replacement_and_auth_errors_erase_private_state() {
    for case in 0..7 {
        let (mut core, _) = client(MemStore::with_saved(saved(if case == 4 {
            ws()
        } else {
            tcp()
        })));
        attach(&mut core);
        root(&mut core, 3, 7);
        publish(&mut core, 3, topic());
        match case {
            0 => core.command(Command::Forget, 0, 0),
            1 | 2 => frame(
                &mut core,
                HubFrontMsg::Bye {
                    reason: if case == 1 {
                        Bye::Revoked
                    } else {
                        Bye::NotOwner
                    },
                },
            ),
            3..=5 => {
                core.command(Command::Reconnect, 0, 0);
                core.on_link(LinkEvent::Up, 0);
                match case {
                    3 => core.on_link(
                        LinkEvent::Frame(br#"{"v":1,"type":"rejected","reason":"auth"}"#.to_vec()),
                        1,
                    ),
                    4 => frame(
                        &mut core,
                        HubFrontMsg::Error {
                            code: ErrorCode::Other,
                            about: None,
                        },
                    ),
                    _ => {
                        attached(&mut core);
                        publish(&mut core, 99, topic());
                    }
                }
            }
            _ => core.command(
                Command::Join {
                    link: parse_link(LINK).unwrap(),
                    name: "new".into(),
                    ws: None,
                },
                0,
                0,
            ),
        }
        assert!(!core.unread().supported());
        assert!(core.unread().topic(2, ID).is_none());
    }
}

#[test]
fn only_exact_visible_answers_in_this_window_once_without_optimistic_subtraction() {
    let (mut core, wire) = connected();
    let req = open(&mut core, &wire, ID);
    let mut text = prompt(3, 0);
    text.body = ItemBody::AgentText {
        text: "not final".into(),
        answer: Some(false),
    };
    page(
        &mut core,
        req,
        0,
        7,
        vec![
            prompt(0, 0),
            prompt(1, 0),
            echo_message(2, None),
            text,
            prompt(5, 0),
            prompt(6, 0),
        ],
    );
    frames(&wire);
    assert!(core.read_window(&key(ID)).is_none());
    publish(&mut core, 1, topic());
    core.command(submit_echo("same", "out"), 0, 0);
    ack(&mut core, 1, refusal());
    assert_eq!(frames(&wire).len(), 1);
    let sample = core.read_window(&key(ID)).unwrap();
    for _ in 0..2 {
        core.viewed(
            &key(ID),
            sample,
            &[id(0), id(2), id(3), id(4), id(5), id(5), id(6)],
        );
    }
    assert_eq!(
        frames(&wire),
        [FrontMsg::Viewed {
            epoch: 3,
            slot: 2,
            session: ID.into(),
            generation: 42,
            ids: vec![id(5)]
        }]
    );
    assert_eq!(core.unread().fresh(2, ID), Some(&topic()));
    assert_eq!(core.outbox().len(), 1);
    core.viewed(&key(ID), sample, &[id(1), id(5)]);
    assert!(matches!(frames(&wire).as_slice(), [FrontMsg::Viewed { ids, .. }] if ids == &[id(1)]));
    publish(
        &mut core,
        2,
        UnreadTopic {
            state: UnreadState::CatchingUp,
            ..topic()
        },
    );
    assert!(core.read_window(&key(ID)).is_none());
    core.viewed(&key(ID), sample, &[id(1)]);
    assert!(frames(&wire).is_empty());
}

#[test]
fn generation_retires_old_reads_and_reset_blocks_receipts_until_fresh() {
    let (mut core, wire) = watched();
    let old = core.read_window(&key(ID)).unwrap();
    core.command(Command::Older(key(ID)), 0, 0);
    let [FrontMsg::ReadItems { req: older, .. }] = frames(&wire)[..] else {
        panic!()
    };
    publish(
        &mut core,
        9,
        UnreadTopic {
            generation: 77,
            ..topic()
        },
    );
    let [
        FrontMsg::Unwatch { .. },
        FrontMsg::ReadItems {
            req,
            at: PageAt::Before { to: None },
            ..
        },
    ] = frames(&wire)[..]
    else {
        panic!()
    };
    page(&mut core, older, 0, 4, vec![prompt(1, 0)]);
    assert!(core.feeds().get(&key(ID)).unwrap().items.is_empty());
    page(&mut core, req, 0, 8, vec![prompt(5, 0)]);
    frames(&wire);
    core.viewed(&key(ID), old, &[id(5)]);
    assert!(frames(&wire).is_empty());
    frame(
        &mut core,
        HubFrontMsg::Live {
            session: ID.into(),
            page: ItemPage {
                reset: true,
                to: 8,
                items: vec![prompt(5, 0)],
                ..Default::default()
            },
        },
    );
    assert!(core.read_window(&key(ID)).is_none());
    publish(
        &mut core,
        10,
        UnreadTopic {
            generation: 77,
            state: UnreadState::CatchingUp,
            ..topic()
        },
    );
    assert!(core.read_window(&key(ID)).is_none());
    publish(
        &mut core,
        11,
        UnreadTopic {
            generation: 77,
            ..topic()
        },
    );
    let new = core.read_window(&key(ID)).unwrap();
    core.viewed(&key(ID), new, &[id(5)]);
    assert!(matches!(
        frames(&wire).as_slice(),
        [FrontMsg::Viewed { generation: 77, .. }]
    ));
}

fn start_jump(core: &mut Core, wire: &FakeTransport) -> u64 {
    assert_eq!(core.jump_unread(&key(ID)), Some(id(1)));
    let sent = frames(wire);
    let [
        FrontMsg::ReadItems {
            req,
            session,
            agent: None,
            at: PageAt::From { from: 1 },
        },
    ] = sent.as_slice()
    else {
        panic!("expected one targeted read, got {sent:?}")
    };
    assert_eq!(session, ID);
    assert!(matches!(
        core.feeds().preview(&key(ID)),
        Some(Preview::Loading)
    ));
    assert!(core.read_window(&key(ID)).is_none());
    *req
}

#[test]
fn jump_uses_the_exact_loaded_row_or_one_isolated_page_beyond_the_limit() {
    let (mut core, wire) = connected();
    publish(&mut core, 1, topic());
    let req = open(&mut core, &wire, ID);
    page(
        &mut core,
        req,
        1,
        2049,
        (1..2049).map(|i| prompt(i, 0)).collect(),
    );
    frames(&wire);
    assert_eq!(core.jump_unread(&key(ID)), Some(id(1)));
    assert!(core.feeds().preview(&key(ID)).is_none());
    assert!(frames(&wire).is_empty());
    live_page(&mut core, 2049, 2050, vec![prompt(2049, 0)]);
    let main = core.feeds().get(&key(ID)).unwrap();
    assert!(main.history_limited());
    let generation = main.generation();
    let original = core.read_window(&key(ID)).unwrap();
    core.command(submit_echo("hi", "hidden"), 0, 0);
    frames(&wire);
    let req = start_jump(&mut core, &wire);
    assert_eq!(core.jump_unread(&key(ID)), Some(id(1)));
    assert!(frames(&wire).is_empty());
    live_page(&mut core, 2050, 2051, vec![prompt(2050, 0)]);
    page(
        &mut core,
        req,
        1,
        4,
        vec![prompt(1, 0), echo_message(2, Some("hidden"))],
    );
    assert_eq!(core.echoes(ID)[0].state, EchoState::Pending);
    let shown = core.feeds().window(&key(ID)).unwrap();
    assert_ne!(shown.generation(), generation);
    assert_eq!(
        shown.projected_rows(Detail::Full).ids[0],
        RowId::Item {
            offset: 1,
            index: 0
        }
    );
    let preview = core.read_window(&key(ID)).unwrap();
    core.viewed(&key(ID), original, &[id(5)]);
    core.viewed(&key(ID), preview, &[id(1), id(5)]);
    assert!(matches!(frames(&wire).as_slice(), [FrontMsg::Viewed { ids, .. }] if ids == &[id(1)]));
    publish(
        &mut core,
        2,
        UnreadTopic {
            first: Some(id(5)),
            count: 1,
            ..topic()
        },
    );
    assert!(matches!(
        core.feeds().preview(&key(ID)),
        Some(Preview::Ready(_))
    ));
    core.cancel_preview();
    core.viewed(&key(ID), preview, &[id(5)]);
    let main = core.feeds().window(&key(ID)).unwrap();
    assert_eq!(main.generation(), generation);
    assert_eq!((main.low, main.high, main.items.len()), (3, 2051, 2048));
    assert!(main.watching && frames(&wire).is_empty());
}

#[test]
fn preview_does_not_replace_an_older_request_or_confirm_a_neighbor() {
    let (mut core, wire) = watched();
    core.command(Command::Older(key(ID)), 0, 0);
    let [FrontMsg::ReadItems { req: older, .. }] = frames(&wire)[..] else {
        panic!()
    };
    let req = start_jump(&mut core, &wire);
    page(&mut core, req, 1, 6, vec![prompt(1, 1), prompt(5, 0)]);
    assert!(matches!(
        core.feeds().preview(&key(ID)),
        Some(Preview::Failed(_))
    ));
    assert!(core.read_window(&key(ID)).is_none());
    let retry = start_jump(&mut core, &wire);
    frame(
        &mut core,
        HubFrontMsg::ItemsFailed {
            req: retry,
            why: ReadError::Unavailable,
        },
    );
    assert!(matches!(
        core.feeds().preview(&key(ID)),
        Some(Preview::Failed(ReadError::Unavailable))
    ));
    let retry = start_jump(&mut core, &wire);
    frame(
        &mut core,
        HubFrontMsg::Items {
            req: retry,
            page: ItemPage {
                reset: true,
                ..Default::default()
            },
        },
    );
    assert!(matches!(
        core.feeds().preview(&key(ID)),
        Some(Preview::Failed(_))
    ));
    core.cancel_preview();
    assert!(core.read_window(&key(ID)).is_none());
    page(&mut core, older, 0, 4, vec![prompt(1, 0)]);
    let main = core.feeds().get(&key(ID)).unwrap();
    assert_eq!((main.low, main.high, main.watching), (0, 8, true));
    assert!(frames(&wire).is_empty());
}

#[test]
fn stale_jump_is_retired_on_changed_target_navigation_and_disconnect() {
    for case in 0..7 {
        let (mut core, wire) = watched();
        let req = start_jump(&mut core, &wire);
        match case {
            0 => core.cancel_preview(),
            1 => {
                open(&mut core, &wire, "other");
            }
            2 => frame(
                &mut core,
                HubFrontMsg::Resync {
                    reason: Resync::Gap,
                },
            ),
            3 => core.on_link(LinkEvent::Down { why: Down::Closed }, 2),
            4 => core.command(Command::Forget, 0, 0),
            5 => publish(
                &mut core,
                9,
                UnreadTopic {
                    count: 1,
                    first: Some(id(5)),
                    ..topic()
                },
            ),
            _ => frame(
                &mut core,
                HubFrontMsg::Event {
                    seq: 10,
                    event: Event::SlotRemoved { slot: 2 },
                },
            ),
        }
        page(&mut core, req, 1, 4, vec![prompt(1, 0)]);
        if case == 5 {
            assert!(matches!(
                core.feeds().preview(&key(ID)),
                Some(Preview::Failed(_))
            ));
        } else {
            assert!(core.feeds().preview(&key(ID)).is_none());
        }
        assert!(core.feeds().preview(&key("other")).is_none());
        assert!(core.feeds().get(&key(ID)).is_none_or(|f| f.low == 4));
    }
}

#[test]
fn a_changed_generation_or_unavailable_root_cannot_complete_a_jump() {
    for next in [
        UnreadTopic {
            generation: 90,
            ..topic()
        },
        UnreadTopic {
            state: UnreadState::Unavailable,
            ..topic()
        },
    ] {
        let (mut core, wire) = watched();
        let req = start_jump(&mut core, &wire);
        publish(&mut core, 9, next);
        page(&mut core, req, 1, 6, vec![prompt(1, 0), prompt(5, 0)]);
        assert!(matches!(
            core.feeds().preview(&key(ID)),
            Some(Preview::Failed(_))
        ));
        assert!(core.read_window(&key(ID)).is_none());
    }
}

#[test]
fn changing_the_current_session_erases_the_old_target_and_receipts() {
    let (mut core, wire) = watched();
    let stamp = core.read_window(&key(ID)).unwrap();
    let req = start_jump(&mut core, &wire);
    let mut slot = core.fleet().slots[&2].clone();
    slot.current_session = Some("other".into());
    frame(
        &mut core,
        HubFrontMsg::Event {
            seq: 8,
            event: Event::SlotUpsert(slot),
        },
    );
    page(&mut core, req, 1, 4, vec![prompt(1, 0)]);
    assert!(core.feeds().preview(&key(ID)).is_none());
    assert!(core.unread().topic(2, ID).is_none());
    assert!(core.jump_unread(&key(ID)).is_none());
    frame(
        &mut core,
        HubFrontMsg::Event {
            seq: 9,
            event: Event::SessionUpsert(Box::new(session("other"))),
        },
    );
    publish(
        &mut core,
        9,
        UnreadTopic {
            session: "other".into(),
            ..topic()
        },
    );
    assert_eq!(core.unread().fresh(2, "other").unwrap().count, 2);
    core.viewed(&key(ID), stamp, &[id(5)]);
    assert!(frames(&wire).is_empty());
}

#[test]
fn preview_shares_read_capacity_without_touching_lru() {
    let (mut core, wire) = watched();
    let first = open(&mut core, &wire, "one");
    open(&mut core, &wire, "two");
    open(&mut core, &wire, "three");
    core.command(Command::Older(key(ID)), 0, 0);
    frames(&wire);
    assert_eq!(core.jump_unread(&key(ID)), Some(id(1)));
    assert!(frames(&wire).is_empty());
    page(&mut core, first, 0, 1, vec![]);
    assert!(matches!(
        frames(&wire).as_slice(),
        [FrontMsg::ReadItems {
            at: PageAt::From { from: 1 },
            ..
        }]
    ));
    core.command(Command::Open(key("four")), 0, 0);
    assert!(core.feeds().get(&key(ID)).is_none());
    assert!(matches!(
        frames(&wire).as_slice(),
        [FrontMsg::Unwatch { .. }]
    ));
}

fn refusal() -> ActionOutcome {
    ActionOutcome::Refused {
        kind: RefusalKind::Busy,
        notice: "Command refused".into(),
    }
}

#[test]
fn a_refusal_survives_a_later_exchange_for_explicit_recovery() {
    let (mut core, wire) = echo_online();
    let text = format!("/example one\n  two\n{}\n", "word ".repeat(1000));
    core.command(submit_echo(&text, "first"), 0, 0);
    ack(&mut core, 1, refusal());
    core.command(submit_echo("hi", "second"), 0, 0);
    ack(&mut core, 2, ActionOutcome::Accepted);
    live_page(
        &mut core,
        0,
        10,
        vec![echo_message(0, Some("second")), prompt(5, 0)],
    );
    assert!(matches!(
        core.feeds()
            .get(&key(ID))
            .unwrap()
            .rows(Detail::Brief)
            .last(),
        Some(Row::Answer { .. })
    ));
    assert_eq!(core.echoes(ID)[1].state, EchoState::Delivered);
    let failed = &core.echoes(ID)[0];
    assert_eq!(failed.state, EchoState::Failed("Command refused".into()));
    assert_eq!(failed.text, text);
    assert_eq!(frames(&wire).len(), 2);
    let recovered = core.take_failed_echo(ID, "first").unwrap();
    assert_eq!(recovered.text, text);
    assert_eq!(recovered.state, EchoState::Failed("Command refused".into()));
    assert_eq!(core.echoes(ID).len(), 1);
    assert!(wire.drain().is_empty());
}

#[test]
fn consume_only_the_refused_pair_never_an_unknown_or_late_delivery() {
    let (mut core, wire) = echo_online();
    for token in ["one", "two", "three"] {
        core.command(submit_echo("same", token), 0, 0);
    }
    core.command(
        Command::Submit {
            session: "other".into(),
            text: "same".into(),
            echo: Some("one".into()),
        },
        0,
        0,
    );
    assert!(core.take_failed_echo(ID, "one").is_none());
    for op in [1, 2, 4] {
        ack(&mut core, op, refusal());
    }
    core.on_tick(50, 0);
    assert!(core.take_failed_echo(ID, "three").is_none());
    assert_eq!(core.echoes(ID)[2].state, EchoState::Unknown);
    frames(&wire);
    let before = core.rev();
    assert_eq!(core.take_failed_echo(ID, "one").unwrap().echo, "one");
    assert!(core.rev() > before);
    ack(&mut core, 1, refusal());
    assert!(core.take_failed_echo(ID, "one").is_none());
    live_page(&mut core, 0, 1, vec![echo_message(0, Some("three"))]);
    ack(&mut core, 3, refusal());
    assert_eq!(core.echoes(ID)[1].state, EchoState::Delivered);
    assert!(core.take_failed_echo(ID, "three").is_none());
    assert_eq!(core.take_failed_echo(ID, "two").unwrap().text, "same");
    assert_eq!(core.take_failed_echo("other", "one").unwrap().text, "same");
    assert!(frames(&wire).is_empty());
    core.command(Command::Reconnect, 0, 0);
    core.on_link(LinkEvent::Up, 0);
    attached_actions(&mut core);
    assert!(
        !frames(&wire)
            .iter()
            .any(|f| matches!(f, FrontMsg::Submit { .. }))
    );
}

#[test]
fn declares_unread_with_items() {
    let (mut core, wire) = client(MemStore::with_saved(saved(tcp())));
    core.on_link(LinkEvent::Up, 0);
    assert!(
        matches!(frames(&wire).as_slice(), [FrontMsg::AttachFrontend { caps, .. }] if proto::supports_unread(caps))
    );
}
