mod attachments;
mod delivery_cases;
mod unread_cases;

use super::*;
use crate::item::{Item, ItemBody, ItemPage, Origin, PageAt};
use crate::proto::{
    ActionOutcome, Bye, DeviceView, ErrorCode, FrontMsg, HubFrontMsg, QuestionReply, ReadError,
    RefusalKind, Role,
};
use crate::protocol_fleet::{
    Behavior, Child, ChildKind, Cursor, Event, InteractionKey, Resync, SessionKind, SessionView,
    SlotPhase, SlotView, Snapshot,
};
use crate::test_support::{FakeTransport, MemStore, Sent};

const ID: &str = "aaaaaaaa-0000-4000-8000-000000000001";
const WS: &str = "wss://hub.example.org:8443/v1/front";
const LINK: &str =
    "cctg://join?v=1&agent=127.0.0.1%3A47291&hook=127.0.0.1%3A47292&code=ABCD-EFGH-JKMN-PQRS";

fn secret() -> String {
    format!("cctgf_0123abcd_{}", "a".repeat(64))
}
fn saved(target: Target) -> Saved {
    Saved::from_redeemed(target, "0123abcd".into(), secret(), "Tester".into()).unwrap()
}
fn tcp() -> Target {
    Target::Tcp(parse_link(LINK).unwrap().for_desktop().unwrap())
}
fn ws() -> Target {
    Target::Ws { url: WS.into() }
}

type Core = Client<FakeTransport, MemStore>;
fn client(store: MemStore) -> (Core, FakeTransport) {
    client_seeded(store, 1)
}
fn client_seeded(store: MemStore, seed: u64) -> (Core, FakeTransport) {
    let wire = FakeTransport::default();
    let core = Client::new(
        wire.clone(),
        store,
        ClientConfig {
            backoff_base_ms: 10,
            backoff_cap_ms: 30,
            silence_ms: 100,
            action_timeout_ms: 40,
        },
        "test",
        "fixture".into(),
        seed,
        0,
    );
    (core, wire)
}
fn frame(core: &mut Core, msg: HubFrontMsg) {
    frame_at(core, msg, 0);
}
fn frame_at(core: &mut Core, msg: HubFrontMsg, now: u64) {
    core.on_link(LinkEvent::Frame(proto::encode(&msg)), now);
}
fn attached(core: &mut Core) {
    frame(
        core,
        HubFrontMsg::Attached {
            caps: vec!["items".into()],
            frontend_id: "0123abcd".into(),
            display_name: "Tester".into(),
        },
    );
}
fn frames(wire: &FakeTransport) -> Vec<FrontMsg> {
    wire.drain()
        .into_iter()
        .filter_map(|out| match out {
            Sent::Frame(f) => proto::decode_up(&f).ok(),
            _ => None,
        })
        .collect()
}
fn key(session: &str) -> FeedKey {
    FeedKey {
        session: session.into(),
        agent: None,
    }
}
fn session(id: &str) -> SessionView {
    SessionView {
        id: id.into(),
        slot: 2,
        host: "box".into(),
        kind: SessionKind::TopLevel,
        title: None,
        ended: false,
        channel: true,
        waiting: false,
        turn: false,
        interrupt_sent: false,
        running: vec![],
        compacting: None,
        compacted: None,
        metrics: None,
        children: vec![],
    }
}
fn snapshot(core: &mut Core, sessions: Vec<SessionView>) {
    snapshot_at(core, 7, sessions);
}
fn snapshot_at(core: &mut Core, seq: u64, sessions: Vec<SessionView>) {
    frame(
        core,
        HubFrontMsg::Snapshot {
            snapshot: Snapshot {
                cursor: Cursor { epoch: 3, seq },
                slots: vec![],
                sessions,
                interactions: vec![],
            },
            devices: vec![],
        },
    );
}
fn online(sessions: Vec<SessionView>) -> (Core, FakeTransport) {
    let (mut core, wire) = client(MemStore::with_saved(saved(tcp())));
    core.on_link(LinkEvent::Up, 0);
    attached(&mut core);
    snapshot(&mut core, sessions);
    wire.drain();
    (core, wire)
}
fn open(core: &mut Core, wire: &FakeTransport, id: &str) -> u64 {
    core.command(Command::Open(key(id)), 0, 5);
    let sent = frames(wire);
    let [
        FrontMsg::ReadItems {
            req,
            at: PageAt::Before { to: None },
            ..
        },
    ] = sent.as_slice()
    else {
        panic!("expected one initial read");
    };
    *req
}
fn prompt(offset: u64, index: u32) -> Item {
    Item {
        offset,
        index,
        at: None,
        body: ItemBody::AgentText {
            text: "hello".into(),
            answer: Some(true),
        },
    }
}

#[test]
fn parses_hub_links_and_safely_validates_endpoints() {
    assert!(parse_link(LINK).unwrap().for_desktop().is_ok());
    for (addr, expected) in [
        ("[::1]:1", Some("::1")),
        ("a:1", Some("a")),
        ("a:", None),
        (":1", None),
        ("a:x", None),
    ] {
        assert_eq!(host_of(addr), expected);
    }
    assert_eq!(
        parse_link(&LINK.replace("127.0.0.1", "203.0.113.9"))
            .unwrap()
            .for_desktop(),
        Err(LinkError::NoPin)
    );
    let link = parse_link(&format!(
        "  {LINK}&ws=wss%3A%2f%2Fhub.example.org%3A8443%2Fv1%2Ffront&future=x  "
    ))
    .unwrap();
    assert_eq!(
        link.ws_default(Some("wss://page.example.org/v1/front"))
            .as_deref(),
        Some(WS)
    );
    assert_eq!(parse_link(LINK).unwrap().ws_default(None), None);
    assert_eq!(parse_link("cctg://join?v=1&code=a+b").unwrap().code, "a+b");
    assert!(matches!(
        parse_link("cctg://join?v=2&code=c"),
        Err(LinkError::Version)
    ));
    for code in ["%zz", "%ff", "%"] {
        assert!(matches!(
            parse_link(&format!("cctg://join?v=1&code={code}")),
            Err(LinkError::BadLink)
        ));
    }
    assert_eq!(
        check_ws("ws://203.0.113.9:8443/v1/front"),
        Err(LinkError::InsecureWs)
    );
    assert!(check_ws("ws://127.0.0.1:1/v1/front").is_ok());
    assert!(check_ws("ws://[::1]/v1/front").is_ok());
    assert!(check_ws("ws://127.0.0.1@hub.example.org/v1/front").is_err());
}

#[test]
fn only_frontend_credentials_are_accepted_and_debug_is_redacted() {
    for extra in ["", ",\"role\":\"agent\""] {
        let body = format!("{{\"device_id\":\"0123abcd\",\"secret\":\"synthetic\"{extra}}}");
        assert_eq!(
            Saved::from_join_answer(tcp(), body.as_bytes()),
            Err(JoinError::NotFrontend)
        );
    }
    let credentials = saved(tcp());
    assert!(!format!("{credentials:?}").contains(credentials.secret()));
    assert!(Saved::from_redeemed(ws(), "ff".into(), secret(), "tester".into()).is_err());
}

#[test]
fn attach_heartbeat_retry_and_refusals() {
    let (mut core, wire) = client(MemStore::with_saved(saved(tcp())));
    assert!(matches!(wire.drain().as_slice(), [Sent::Tcp { .. }]));
    core.on_link(LinkEvent::Up, 0);
    let sent = wire.drain();
    let [Sent::Frame(hello), Sent::Frame(attach)] = sent.as_slice() else {
        panic!("expected two frames");
    };
    let hello: serde_json::Value = serde_json::from_slice(hello).unwrap();
    assert_eq!(hello["v"], 1);
    assert_eq!(hello["type"], "hello");
    assert!(matches!(
        proto::decode_up(attach),
        Ok(FrontMsg::AttachFrontend { since: None, .. })
    ));
    attached(&mut core);
    frame(&mut core, HubFrontMsg::Ping);
    assert_eq!(frames(&wire), vec![FrontMsg::Pong]);
    core.on_tick(100, 5);
    assert_eq!(core.next_wake(), Some(105));
    assert!(matches!(wire.drain().as_slice(), [Sent::Close]));
    core.on_tick(104, 9);
    assert!(wire.drain().is_empty());
    core.on_tick(105, 9);
    assert!(matches!(wire.drain().as_slice(), [Sent::Tcp { .. }]));
    core.on_link(LinkEvent::Up, 105);
    core.on_link(
        LinkEvent::Frame(br#"{"v":1,"type":"rejected","reason":"auth"}"#.to_vec()),
        105,
    );
    assert_eq!(
        core.phase(),
        &Phase::NeedsLink {
            why: LinkFailure::Auth
        }
    );
    wire.drain();
    core.on_tick(10_000, 0);
    assert!(wire.drain().is_empty());
    for attempt in 0..=100 {
        for jitter in [0, 1, 32_000, u32::MAX] {
            assert!(crate::client::backoff(ClientConfig::default(), attempt, jitter) <= 30_000);
        }
    }
}

#[test]
fn websocket_enrollment_reopens_and_revoked_credentials_do_not_loop() {
    let mut store = MemStore::default();
    store.refuse_save = true;
    let (mut core, wire) = client(store);
    core.command(
        Command::Join {
            link: parse_link(LINK).unwrap(),
            name: "test".into(),
            ws: Some(WS.into()),
        },
        0,
        0,
    );
    assert!(matches!(wire.drain().as_slice(), [Sent::Ws { .. }]));
    core.on_link(LinkEvent::Up, 0);
    assert!(matches!(
        frames(&wire).as_slice(),
        [FrontMsg::Redeem { .. }]
    ));
    frame(
        &mut core,
        HubFrontMsg::Redeemed {
            frontend_id: "0123abcd".into(),
            name: "test".into(),
            secret: secret(),
            display_name: "Tester".into(),
        },
    );
    assert!(core.status().unsaved);
    assert_eq!(core.next_wake(), None);
    assert!(matches!(
        wire.drain().as_slice(),
        [Sent::Close, Sent::Ws { .. }]
    ));
    core.on_link(LinkEvent::Up, 0);
    assert!(matches!(
        wire.drain().as_slice(),
        [Sent::Frame(_), Sent::Frame(_)]
    ));
    frame(
        &mut core,
        HubFrontMsg::Error {
            code: ErrorCode::Other,
            about: None,
        },
    );
    assert_eq!(
        core.phase(),
        &Phase::NeedsLink {
            why: LinkFailure::Auth
        }
    );
    assert!(matches!(wire.drain().as_slice(), [Sent::Close]));
    core.on_tick(1000, 0);
    assert!(wire.drain().is_empty());
}

#[test]
fn websocket_enrollment_times_out_from_join_and_can_be_retried() {
    for socket_opens in [false, true] {
        let (mut core, wire) = client(MemStore::default());
        let join = || Command::Join {
            link: parse_link(LINK).unwrap(),
            name: "test".into(),
            ws: Some(WS.into()),
        };
        core.command(join(), 17, 0);
        assert!(matches!(wire.drain().as_slice(), [Sent::Ws { .. }]));
        assert_eq!(core.next_wake(), Some(10_017));
        if socket_opens {
            core.on_link(LinkEvent::Up, 9_900);
            assert!(matches!(
                frames(&wire).as_slice(),
                [FrontMsg::Redeem { .. }]
            ));
        }
        core.on_tick(10_016, 0);
        assert_eq!(core.phase(), &Phase::Redeeming);
        assert_eq!(core.next_wake(), Some(10_017));
        core.on_tick(10_017, 0);
        assert_eq!(
            core.phase(),
            &Phase::NoCredentials {
                why: Some(JoinError::Timeout)
            }
        );
        assert_eq!(core.next_wake(), None);
        assert!(matches!(wire.drain().as_slice(), [Sent::Close]));
        core.command(join(), 11_000, 0);
        assert_eq!(core.next_wake(), Some(21_000));
        assert!(matches!(wire.drain().as_slice(), [Sent::Ws { .. }]));
        core.command(Command::Forget, 11_001, 0);
        assert_eq!(core.next_wake(), None);
    }
}

#[test]
fn refusal_and_bye_have_distinct_outcomes() {
    let (mut core, _wire) = client(MemStore::default());
    core.command(
        Command::Join {
            link: parse_link(LINK).unwrap(),
            name: "test".into(),
            ws: Some(WS.into()),
        },
        0,
        0,
    );
    frame(
        &mut core,
        HubFrontMsg::Error {
            code: ErrorCode::Refused,
            about: Some("owner_full".into()),
        },
    );
    assert_eq!(
        core.phase(),
        &Phase::NoCredentials {
            why: Some(JoinError::Unavailable)
        }
    );
    assert_eq!(core.next_wake(), None);
    let (mut core, wire) = online(vec![]);
    let device = DeviceView {
        id: "0123abcd".into(),
        name: "test".into(),
        role: Role::Frontend,
        joined: 0,
        seen: None,
    };
    frame(
        &mut core,
        HubFrontMsg::Devices {
            devices: vec![device.clone()],
        },
    );
    assert_eq!(core.fleet().devices, [device]);
    frame(
        &mut core,
        HubFrontMsg::Bye {
            reason: Bye::Stopping,
        },
    );
    assert!(matches!(core.phase(), Phase::Waiting { attempt: 1, .. }));
    core.on_tick(0, 0);
    core.on_link(LinkEvent::Up, 0);
    attached(&mut core);
    frame(
        &mut core,
        HubFrontMsg::Bye {
            reason: Bye::Stopping,
        },
    );
    assert!(matches!(core.phase(), Phase::Waiting { attempt: 1, .. }));
    core.on_tick(0, 0);
    core.on_link(LinkEvent::Up, 0);
    attached(&mut core);
    frame(
        &mut core,
        HubFrontMsg::Bye {
            reason: Bye::Revoked,
        },
    );
    assert!(matches!(core.phase(), Phase::NeedsLink { .. }));
    wire.drain();
    core.on_tick(1000, 0);
    assert!(wire.drain().is_empty());
}

#[test]
fn replay_accepts_filtered_gaps_and_malformed_restarts_without_cursor() {
    let (mut core, wire) = online(vec![session(ID)]);
    let event = |seq, id: &str| HubFrontMsg::Event {
        seq,
        event: Event::SessionRemoved { id: id.into() },
    };
    frame(&mut core, event(9, "hidden"));
    frame(&mut core, event(9, ID));
    assert!(core.fleet().sessions.contains_key(ID));
    let expected = Some(Cursor { epoch: 3, seq: 9 });
    assert_eq!(core.fleet().cursor(), expected);
    core.command(Command::Reconnect, 0, 0);
    core.on_link(LinkEvent::Up, 0);
    assert!(
        matches!(frames(&wire).as_slice(), [FrontMsg::AttachFrontend { since, .. }] if *since == expected)
    );
    attached(&mut core);
    frame(
        &mut core,
        HubFrontMsg::Resync {
            reason: Resync::Restarted,
        },
    );
    assert!(core.fleet().awaiting_snapshot);
    snapshot(&mut core, vec![]);
    assert!(!core.fleet().awaiting_snapshot);
    assert!(core.fleet().sessions.is_empty());
    core.on_link(LinkEvent::Frame(b"bad json".to_vec()), 0);
    core.on_tick(0, 0);
    core.on_link(LinkEvent::Up, 0);
    assert!(matches!(
        frames(&wire).as_slice(),
        [FrontMsg::AttachFrontend { since: None, .. }]
    ));
}

#[test]
fn tree_keeps_nested_sessions_under_their_parent() {
    let (mut core, _) = online(vec![]);
    let mut parent = session(ID);
    parent.children.push(Child {
        id: "agent".into(),
        kind: ChildKind::Subagent,
        label: "Explore".into(),
        running: true,
    });
    let mut nested = session("nested");
    nested.kind = SessionKind::Nested {
        parent: Some(ID.into()),
    };
    let slot = |slot, ordinal, current: Option<&str>| SlotView {
        slot,
        ordinal,
        host: "box".into(),
        folder: "app".into(),
        current_session: current.map(str::to_owned),
        state: SlotPhase::Dead,
        domain: None,
    };
    frame(
        &mut core,
        HubFrontMsg::Snapshot {
            snapshot: Snapshot {
                cursor: Cursor { epoch: 1, seq: 0 },
                slots: vec![slot(2, 2, Some(ID)), slot(1, 1, None)],
                sessions: vec![parent, nested],
                interactions: vec![],
            },
            devices: vec![],
        },
    );
    let tree = core.tree();
    let slots = &tree[0].folders[0].slots;
    assert_eq!(slots.len(), 2);
    assert_eq!(slots[0].title, "[box] app");
    assert_eq!(slots[1].title, "[box] app #2 · aaaaaaaa");
    assert_eq!(
        slots[1]
            .children
            .iter()
            .map(|c| c.id.as_str())
            .collect::<Vec<_>>(),
        ["agent", "nested"]
    );
}

#[test]
fn watch_overlap_gap_reset_and_snapshot_removal() {
    let (mut core, wire) = online(vec![session(ID)]);
    let req = open(&mut core, &wire, ID);
    frame(
        &mut core,
        HubFrontMsg::Items {
            req,
            page: ItemPage {
                from: 0,
                to: 2,
                items: vec![prompt(0, 0)],
                ..Default::default()
            },
        },
    );
    assert_eq!(
        frames(&wire),
        [FrontMsg::Watch {
            session: ID.into(),
            from: 2
        }]
    );
    let live = |from, to, items, reset| HubFrontMsg::Live {
        session: ID.into(),
        page: ItemPage {
            from,
            to,
            items,
            reset,
            ..Default::default()
        },
    };
    frame(&mut core, live(2, 4, vec![prompt(2, 0)], false));
    frame(&mut core, live(0, 2, vec![prompt(0, 0)], false));
    frame(&mut core, live(6, 8, vec![prompt(6, 0)], false));
    let feed_key = key(ID);
    assert_eq!(core.feeds().get(&feed_key).unwrap().high, 4);
    assert_eq!(core.feeds().get(&feed_key).unwrap().items.len(), 2);
    frame(&mut core, live(0, 0, vec![], true));
    assert!(core.feeds().get(&feed_key).unwrap().items.is_empty());
    snapshot(&mut core, vec![]);
    assert!(core.feeds().get(&feed_key).unwrap().removed);
    assert_eq!(frames(&wire), [FrontMsg::Unwatch { session: ID.into() }]);
}

#[test]
fn incremental_removal_retires_reads_and_watches_but_keeps_cached_items() {
    let mut parent = session(ID);
    parent.children.push(Child {
        id: "agent".into(),
        kind: ChildKind::Subagent,
        label: "Agent".into(),
        running: false,
    });
    let (mut core, wire) = online(vec![parent.clone()]);
    let req = open(&mut core, &wire, ID);
    frame(
        &mut core,
        HubFrontMsg::Items {
            req,
            page: ItemPage {
                from: 10,
                to: 20,
                more: true,
                items: vec![prompt(10, 0)],
                ..Default::default()
            },
        },
    );
    wire.drain();
    let child = FeedKey {
        session: ID.into(),
        agent: Some("agent".into()),
    };
    core.command(Command::Open(child.clone()), 0, 0);
    core.command(Command::Older(key(ID)), 0, 0);
    let sent = frames(&wire);
    let [
        FrontMsg::ReadItems { req: child_req, .. },
        FrontMsg::ReadItems { req: older_req, .. },
    ] = sent.as_slice()
    else {
        panic!("expected child and history reads");
    };
    parent.children.clear();
    frame(
        &mut core,
        HubFrontMsg::Event {
            seq: 8,
            event: Event::SessionUpsert(Box::new(parent.clone())),
        },
    );
    assert!(core.feeds().get(&child).unwrap().removed);
    frame(
        &mut core,
        HubFrontMsg::Event {
            seq: 9,
            event: Event::SessionRemoved { id: ID.into() },
        },
    );
    assert_eq!(frames(&wire), [FrontMsg::Unwatch { session: ID.into() }]);
    for req in [*child_req, *older_req] {
        frame(
            &mut core,
            HubFrontMsg::Items {
                req,
                page: ItemPage {
                    to: 10,
                    items: vec![prompt(0, 0)],
                    ..Default::default()
                },
            },
        );
    }
    frame(
        &mut core,
        HubFrontMsg::Live {
            session: ID.into(),
            page: ItemPage {
                from: 20,
                to: 30,
                items: vec![prompt(20, 0)],
                ..Default::default()
            },
        },
    );
    assert!(core.feeds().get(&child).unwrap().items.is_empty());
    let old = core.feeds().get(&key(ID)).unwrap();
    assert!(old.removed && !old.watching);
    assert_eq!((old.low, old.high, old.items.len()), (10, 20, 1));
    assert!(wire.drain().is_empty());
    frame(
        &mut core,
        HubFrontMsg::Event {
            seq: 10,
            event: Event::SessionUpsert(Box::new(parent)),
        },
    );
    assert_eq!(
        frames(&wire),
        [FrontMsg::Watch {
            session: ID.into(),
            from: 20
        }]
    );
}

#[test]
fn incremental_visibility_starts_a_watch_without_retiring_an_inline_child() {
    visibility_starts_a_watch(false);
}

#[test]
fn snapshot_visibility_starts_a_watch_and_retires_an_absent_inline_child() {
    visibility_starts_a_watch(true);
}

fn visibility_starts_a_watch(authoritative: bool) {
    let (mut core, wire) = online(vec![]);
    let req = open(&mut core, &wire, ID);
    frame(
        &mut core,
        HubFrontMsg::Items {
            req,
            page: ItemPage {
                to: 20,
                ..Default::default()
            },
        },
    );
    assert!(wire.drain().is_empty());
    let child = FeedKey {
        session: ID.into(),
        agent: Some("inline".into()),
    };
    core.command(Command::Open(child.clone()), 0, 0);
    let sent = frames(&wire);
    let [FrontMsg::ReadItems { req, .. }] = sent.as_slice() else {
        panic!("expected inline child read");
    };
    if authoritative {
        gap_snapshot(&mut core, 8, vec![session(ID)]);
    } else {
        frame(
            &mut core,
            HubFrontMsg::Event {
                seq: 8,
                event: Event::SessionUpsert(Box::new(session(ID))),
            },
        );
    }
    assert_eq!(
        frames(&wire),
        [FrontMsg::Watch {
            session: ID.into(),
            from: 20
        }]
    );
    frame(
        &mut core,
        HubFrontMsg::Items {
            req: *req,
            page: ItemPage {
                to: 10,
                items: vec![prompt(0, 0)],
                ..Default::default()
            },
        },
    );
    let cached = core.feeds().get(&child).unwrap();
    assert_eq!(cached.removed, authoritative);
    assert_eq!(cached.items.len(), usize::from(!authoritative));

    if authoritative {
        assert!(frames(&wire).is_empty());
        gap_snapshot(&mut core, 9, vec![]);
        assert_eq!(frames(&wire), [FrontMsg::Unwatch { session: ID.into() }]);
        gap_snapshot(&mut core, 10, vec![session(ID)]);
        assert_eq!(
            frames(&wire),
            [FrontMsg::Watch {
                session: ID.into(),
                from: 20
            }]
        );
        gap_snapshot(&mut core, 11, vec![session(ID)]);
        assert!(frames(&wire).is_empty());
    }
}

#[test]
fn ended_feed_recovers_on_timer_after_other_slot_gains_reader() {
    for snapshot in [false, true] {
        for watch in [false, true] {
            let mut ended = session(ID);
            ended.ended = true;
            ended.channel = false;
            let mut sibling = session("sibling");
            sibling.slot = 1;
            sibling.channel = false;
            let mut unrelated = session("unrelated");
            unrelated.slot = 3;
            unrelated.channel = false;
            // The sibling and unrelated slot have the same public folder label.
            // Only the hub knows which one shares the ended slot's internal key.
            let slot = |s: &SessionView, ordinal| SlotView {
                slot: s.slot,
                host: s.host.clone(),
                folder: "project".into(),
                ordinal,
                current_session: Some(s.id.clone()),
                state: if s.ended {
                    SlotPhase::Dead
                } else if s.channel {
                    SlotPhase::Alive
                } else {
                    SlotPhase::NoChannel
                },
                domain: None,
            };
            let (mut core, wire) = online(Vec::new());
            let publish = |core: &mut Core, seq, sibling: &SessionView, unrelated: &SessionView| {
                frame(
                    core,
                    HubFrontMsg::Resync {
                        reason: Resync::Gap,
                    },
                );
                frame(
                    core,
                    HubFrontMsg::Snapshot {
                        snapshot: Snapshot {
                            cursor: Cursor { epoch: 3, seq },
                            slots: vec![slot(&ended, 2), slot(sibling, 1), slot(unrelated, 1)],
                            sessions: vec![ended.clone(), sibling.clone(), unrelated.clone()],
                            interactions: vec![],
                        },
                        devices: vec![],
                    },
                );
            };
            publish(&mut core, 8, &sibling, &unrelated);
            let initial = open(&mut core, &wire, ID);
            let items = |req| HubFrontMsg::Items {
                req,
                page: ItemPage {
                    to: 30,
                    ..Default::default()
                },
            };
            let live = || HubFrontMsg::Live {
                session: ID.into(),
                page: ItemPage {
                    from: 30,
                    to: 40,
                    ..Default::default()
                },
            };
            let expected_watch = [FrontMsg::Watch {
                session: ID.into(),
                from: 30,
            }];
            if watch {
                frame(&mut core, items(initial));
                assert_eq!(frames(&wire), expected_watch);
            }
            let failure = if watch {
                HubFrontMsg::WatchEnded {
                    session: ID.into(),
                    why: ReadError::Unavailable,
                }
            } else {
                HubFrontMsg::ItemsFailed {
                    req: initial,
                    why: ReadError::Unavailable,
                }
            };
            frame(&mut core, failure);
            assert!(frames(&wire).is_empty());

            for (seq, sibling_ready) in [(9, false), (11, true)] {
                unrelated.channel = true;
                sibling.channel = sibling_ready;
                if snapshot {
                    publish(&mut core, seq + 1, &sibling, &unrelated);
                } else {
                    let changed = if sibling_ready { &sibling } else { &unrelated };
                    frame(
                        &mut core,
                        HubFrontMsg::Event {
                            seq,
                            event: Event::SlotUpsert(slot(changed, 1)),
                        },
                    );
                    frame(
                        &mut core,
                        HubFrontMsg::Event {
                            seq: seq + 1,
                            event: Event::SessionUpsert(Box::new(changed.clone())),
                        },
                    );
                }
                assert_eq!(
                    core.fleet().cursor(),
                    Some(Cursor {
                        epoch: 3,
                        seq: seq + 1
                    })
                );
                assert_eq!(core.fleet().sessions["sibling"].channel, sibling_ready);
                assert!(core.fleet().sessions["unrelated"].channel);
                assert!(
                    frames(&wire).is_empty(),
                    "ambiguous slot must not wake the feed"
                );
            }
            assert_eq!(core.next_wake(), Some(10));
            core.on_tick(9, 0);
            assert!(frames(&wire).is_empty());
            core.on_tick(10, 0);
            if watch {
                assert_eq!(frames(&wire), expected_watch);
                frame_at(&mut core, live(), 10);
            } else {
                let sent = frames(&wire);
                let [
                    FrontMsg::ReadItems {
                        req,
                        session,
                        agent: None,
                        at: PageAt::Before { to: None },
                    },
                ] = sent.as_slice()
                else {
                    panic!("expected one initial retry, got {sent:?}");
                };
                assert_ne!(*req, initial);
                assert_eq!(session, ID);
                frame_at(&mut core, items(*req), 10);
                assert_eq!(frames(&wire), expected_watch);
            }
            let feed = core.feeds().get(&key(ID)).unwrap();
            assert_eq!(
                (feed.failed, feed.high),
                (None, if watch { 40 } else { 30 })
            );
            assert_eq!(core.next_wake(), Some(110));
            assert!(frames(&wire).is_empty());
        }
    }
}

#[test]
fn unavailable_watch_retries_immediately_on_its_session_event() {
    let (mut core, wire) = online(vec![session(ID)]);
    let req = open(&mut core, &wire, ID);
    frame(
        &mut core,
        HubFrontMsg::Items {
            req,
            page: ItemPage {
                to: 10,
                ..Default::default()
            },
        },
    );
    wire.drain();
    frame(
        &mut core,
        HubFrontMsg::WatchEnded {
            session: ID.into(),
            why: ReadError::Unavailable,
        },
    );
    assert_eq!(core.next_wake(), Some(10));
    core.on_tick(9, 20);
    let event = |seq, id| HubFrontMsg::Event {
        seq,
        event: Event::SessionUpsert(Box::new(session(id))),
    };
    frame(&mut core, event(8, "other"));
    assert!(wire.drain().is_empty());
    frame(&mut core, event(9, ID));
    assert_eq!(
        frames(&wire),
        [FrontMsg::Watch {
            session: ID.into(),
            from: 10
        }]
    );
}

fn gap_snapshot(core: &mut Core, seq: u64, sessions: Vec<SessionView>) {
    frame(
        core,
        HubFrontMsg::Resync {
            reason: Resync::Gap,
        },
    );
    snapshot_at(core, seq, sessions);
}

#[test]
fn gap_snapshot_retries_unavailable_child_initial() {
    let mut parent = session(ID);
    parent.channel = false;
    parent.children.push(Child {
        id: "helper".into(),
        kind: ChildKind::Subagent,
        label: "helper".into(),
        running: true,
    });
    let (mut core, wire) = online(vec![parent.clone()]);
    let feed = FeedKey {
        session: ID.into(),
        agent: Some("helper".into()),
    };
    core.command(Command::Open(feed.clone()), 0, 0);
    let sent = frames(&wire);
    let [FrontMsg::ReadItems { req: initial, .. }] = sent.as_slice() else {
        panic!("expected one initial read, got {sent:?}");
    };
    let unavailable = |req| HubFrontMsg::ItemsFailed {
        req,
        why: ReadError::Unavailable,
    };
    frame(&mut core, unavailable(*initial));
    gap_snapshot(&mut core, 8, vec![parent.clone()]);
    assert!(frames(&wire).is_empty());

    parent.channel = true;
    parent.children[0].running = false;
    gap_snapshot(&mut core, 9, vec![parent.clone()]);
    let sent = frames(&wire);
    let [
        FrontMsg::ReadItems {
            req: retry,
            session,
            agent,
            at: PageAt::Before { to: None },
        },
    ] = sent.as_slice()
    else {
        panic!("expected one child initial retry, got {sent:?}");
    };
    assert_ne!(retry, initial);
    assert_eq!((session, agent), (&feed.session, &feed.agent));

    gap_snapshot(&mut core, 10, vec![parent.clone()]);
    frame(&mut core, unavailable(*retry));
    gap_snapshot(&mut core, 11, vec![parent.clone()]);
    assert!(frames(&wire).is_empty());

    // A related update can be useful without the parent's own channel:
    // the hub may serve the page through another reader in the folder.
    parent.channel = false;
    gap_snapshot(&mut core, 12, vec![parent]);
    let sent = frames(&wire);
    let [
        FrontMsg::ReadItems {
            req,
            at: PageAt::Before { to: None },
            ..
        },
    ] = sent.as_slice()
    else {
        panic!("expected a retry without the own channel, got {sent:?}");
    };
    frame(
        &mut core,
        HubFrontMsg::Items {
            req: *req,
            page: ItemPage {
                to: 42,
                ..Default::default()
            },
        },
    );
    let child = core.feeds().get(&feed).unwrap();
    assert_eq!((child.high, child.failed), (42, None));
    assert!(frames(&wire).is_empty());
}

#[test]
fn gap_snapshot_retries_unavailable_watch_from_its_cursor() {
    let mut root = session(ID);
    root.channel = false;
    let (mut core, wire) = online(vec![root.clone()]);
    let req = open(&mut core, &wire, ID);
    frame(
        &mut core,
        HubFrontMsg::Items {
            req,
            page: ItemPage {
                from: 10,
                to: 30,
                ..Default::default()
            },
        },
    );
    let expected = [FrontMsg::Watch {
        session: ID.into(),
        from: 30,
    }];
    assert_eq!(frames(&wire), expected);
    let unavailable = || HubFrontMsg::WatchEnded {
        session: ID.into(),
        why: ReadError::Unavailable,
    };
    frame(&mut core, unavailable());
    gap_snapshot(&mut core, 8, vec![root.clone(), session("other")]);
    assert!(frames(&wire).is_empty());

    root.channel = true;
    gap_snapshot(&mut core, 9, vec![root.clone()]);
    assert_eq!(frames(&wire), expected);
    gap_snapshot(&mut core, 10, vec![root.clone()]);
    assert!(frames(&wire).is_empty());
    frame(&mut core, unavailable());
    gap_snapshot(&mut core, 11, vec![root]);
    assert!(frames(&wire).is_empty());
}

#[test]
fn child_initial_recovers_in_either_frame_order() {
    for snapshot in [false, true] {
        for fleet_first in [false, true] {
            for why in [ReadError::Unavailable, ReadError::Unsupported] {
                fleet_recovery_in_either_frame_order(false, snapshot, fleet_first, why);
            }
        }
    }
}

#[test]
fn root_watch_recovers_in_either_frame_order() {
    for snapshot in [false, true] {
        for fleet_first in [false, true] {
            for why in [ReadError::Unavailable, ReadError::Unsupported] {
                fleet_recovery_in_either_frame_order(true, snapshot, fleet_first, why);
            }
        }
    }
}

fn fleet_recovery_in_either_frame_order(
    watch: bool,
    snapshot: bool,
    fleet_first: bool,
    why: ReadError,
) {
    let mut root = session(ID);
    root.channel = false;
    let mut feed = key(ID);
    if !watch {
        feed.agent = Some("helper".into());
        root.children.push(Child {
            id: "helper".into(),
            kind: ChildKind::Subagent,
            label: "helper".into(),
            running: true,
        });
    }
    let (mut core, wire) = online(vec![root.clone()]);
    core.command(Command::Open(feed.clone()), 0, 0);
    let sent = frames(&wire);
    let [FrontMsg::ReadItems { req, .. }] = sent.as_slice() else {
        panic!("expected one initial read, got {sent:?}");
    };
    let initial = *req;
    let expected_watch = [FrontMsg::Watch {
        session: ID.into(),
        from: 30,
    }];
    if watch {
        frame(
            &mut core,
            HubFrontMsg::Items {
                req: initial,
                page: ItemPage {
                    from: 10,
                    to: 30,
                    ..Default::default()
                },
            },
        );
        assert_eq!(frames(&wire), expected_watch);
    }
    let fail = |core: &mut Core, req| {
        frame(
            core,
            if watch {
                HubFrontMsg::WatchEnded {
                    session: ID.into(),
                    why,
                }
            } else {
                HubFrontMsg::ItemsFailed { req, why }
            },
        );
    };
    let publish = |core: &mut Core, root: &SessionView| {
        if snapshot {
            gap_snapshot(core, 9, vec![root.clone()]);
        } else {
            frame(
                core,
                HubFrontMsg::Event {
                    seq: 9,
                    event: Event::SessionUpsert(Box::new(root.clone())),
                },
            );
        }
    };
    gap_snapshot(&mut core, 8, vec![root.clone(), session("other")]);
    assert!(frames(&wire).is_empty());
    root.channel = true;
    if fleet_first {
        publish(&mut core, &root);
    } else {
        fail(&mut core, initial);
    }
    assert!(frames(&wire).is_empty());
    if fleet_first {
        fail(&mut core, initial);
    } else {
        publish(&mut core, &root);
    }
    let sent = frames(&wire);
    let retry = if watch {
        assert_eq!(sent, expected_watch);
        initial
    } else {
        let [
            FrontMsg::ReadItems {
                req,
                session,
                agent,
                at: PageAt::Before { to: None },
            },
        ] = sent.as_slice()
        else {
            panic!("expected one child initial retry, got {sent:?}");
        };
        assert_ne!(*req, initial);
        assert_eq!((session, agent), (&feed.session, &feed.agent));
        *req
    };

    // Neither a duplicated view nor an unrelated change is a new signal.
    let mut other = session("other");
    other.channel = false;
    gap_snapshot(&mut core, 10, vec![root.clone(), other.clone()]);
    assert!(frames(&wire).is_empty());
    fail(&mut core, retry);
    assert_eq!(core.feeds().get(&feed).unwrap().failed, Some(why));
    gap_snapshot(&mut core, 11, vec![root, other]);
    let wake = if why == ReadError::Unavailable {
        20
    } else {
        100
    };
    assert_eq!(core.next_wake(), Some(wake));
    core.on_tick(wake - 1, 0);
    assert!(frames(&wire).is_empty());
}

#[test]
fn unavailable_timer_backs_off_to_a_cap_even_with_zero_jitter() {
    let (mut core, wire) = online(vec![session(ID)]);
    let mut req = open(&mut core, &wire, ID);
    let mut now = 0;
    for delay in [10, 20, 30, 30, 30] {
        frame_at(
            &mut core,
            HubFrontMsg::ItemsFailed {
                req,
                why: ReadError::Unavailable,
            },
            now,
        );
        let due = now + delay;
        assert_eq!(core.next_wake(), Some(due));
        core.on_tick(due - 1, 0);
        assert!(frames(&wire).is_empty());
        core.on_tick(due, 0);
        let sent = frames(&wire);
        let [FrontMsg::ReadItems { req: next, .. }] = sent.as_slice() else {
            panic!("expected one retry, got {sent:?}");
        };
        assert!(*next > req);
        core.on_tick(due, 0);
        assert!(frames(&wire).is_empty());
        req = *next;
        now = due;
    }
}

#[test]
fn unavailable_timer_is_canceled_on_feed_removal_or_eviction() {
    for snapshot in [false, true] {
        let (mut core, wire) = online(vec![session(ID)]);
        let req = open(&mut core, &wire, ID);
        frame(
            &mut core,
            HubFrontMsg::ItemsFailed {
                req,
                why: ReadError::Unavailable,
            },
        );
        assert_eq!(core.next_wake(), Some(10));
        if snapshot {
            gap_snapshot(&mut core, 8, vec![]);
            assert!(core.feeds().get(&key(ID)).unwrap().removed);
        } else {
            for id in ["one", "two", "three", "four"] {
                open(&mut core, &wire, id);
            }
            assert!(core.feeds().get(&key(ID)).is_none());
        }
        assert_eq!(core.next_wake(), Some(100));
        core.on_tick(10, 0);
        assert!(frames(&wire).is_empty());
    }
}

#[test]
fn unavailable_retry_waits_for_read_capacity() {
    let (mut core, wire) = online(vec![session(ID)]);
    let req = open(&mut core, &wire, ID);
    frame(
        &mut core,
        HubFrontMsg::ItemsFailed {
            req,
            why: ReadError::Unavailable,
        },
    );
    let retired = open(&mut core, &wire, "one");
    open(&mut core, &wire, "two");
    open(&mut core, &wire, "three");
    core.command(Command::Open(key(ID)), 0, 0);
    assert!(frames(&wire).is_empty());
    open(&mut core, &wire, "four");
    assert!(core.feeds().get(&key("one")).is_none());

    core.on_tick(10, 0);
    assert!(frames(&wire).is_empty());
    assert_eq!(core.next_wake(), Some(100));
    frame_at(
        &mut core,
        HubFrontMsg::Items {
            req: retired,
            page: ItemPage::default(),
        },
        10,
    );
    assert!(
        matches!(frames(&wire).as_slice(), [FrontMsg::ReadItems { session, .. }] if session == ID)
    );
}

#[test]
fn unavailable_timer_does_not_survive_reconnect_or_logout() {
    for reconnect in [true, false] {
        let (mut core, wire) = online(vec![session(ID)]);
        let req = open(&mut core, &wire, ID);
        frame(
            &mut core,
            HubFrontMsg::ItemsFailed {
                req,
                why: ReadError::Unavailable,
            },
        );
        assert_eq!(core.next_wake(), Some(10));
        core.command(
            if reconnect {
                Command::Reconnect
            } else {
                Command::Forget
            },
            2,
            0,
        );
        wire.drain();
        if reconnect {
            core.on_link(LinkEvent::Up, 2);
            frames(&wire);
            attached(&mut core);
            let sent = frames(&wire);
            assert!(
                matches!(sent.as_slice(), [FrontMsg::ReadItems { req: next, .. }] if *next > req)
            );
            assert_eq!(core.next_wake(), Some(100));
        } else {
            assert!(core.feeds().get(&key(ID)).is_none());
            assert_eq!(core.next_wake(), None);
        }
        core.on_tick(10, 0);
        assert!(frames(&wire).is_empty());
    }
}

#[test]
fn manual_history_retry_consumes_its_unavailable_timer() {
    let (mut core, wire) = online(vec![session(ID)]);
    let req = open(&mut core, &wire, ID);
    frame(
        &mut core,
        HubFrontMsg::Items {
            req,
            page: ItemPage {
                from: 10,
                to: 20,
                more: true,
                ..Default::default()
            },
        },
    );
    frames(&wire);
    let read_older = |core: &mut Core, now| {
        core.command(Command::Older(key(ID)), now, 0);
        let sent = frames(&wire);
        let [
            FrontMsg::ReadItems {
                req,
                at: PageAt::Before { to: Some(10) },
                ..
            },
        ] = sent.as_slice()
        else {
            panic!("expected one history read, got {sent:?}");
        };
        *req
    };
    let older = read_older(&mut core, 0);
    frame(
        &mut core,
        HubFrontMsg::ItemsFailed {
            req: older,
            why: ReadError::Unavailable,
        },
    );
    assert_eq!(core.next_wake(), Some(10));
    let retry = read_older(&mut core, 1);
    assert_eq!(core.next_wake(), Some(100));
    core.on_tick(10, 0);
    frame_at(
        &mut core,
        HubFrontMsg::Items {
            req: retry,
            page: ItemPage {
                from: 5,
                to: 10,
                more: true,
                ..Default::default()
            },
        },
        10,
    );
    assert!(frames(&wire).is_empty());
}

#[test]
fn a_failed_history_read_does_not_cancel_a_watch_retry() {
    let (mut core, wire) = online(vec![session(ID)]);
    let req = open(&mut core, &wire, ID);
    frame(
        &mut core,
        HubFrontMsg::Items {
            req,
            page: ItemPage {
                from: 10,
                to: 20,
                more: true,
                ..Default::default()
            },
        },
    );
    wire.drain();
    core.command(Command::Older(key(ID)), 0, 5);
    let sent = frames(&wire);
    let [FrontMsg::ReadItems { req, .. }] = sent.as_slice() else {
        panic!("expected history read");
    };
    frame(
        &mut core,
        HubFrontMsg::WatchEnded {
            session: ID.into(),
            why: ReadError::Unavailable,
        },
    );
    frame(
        &mut core,
        HubFrontMsg::ItemsFailed {
            req: *req,
            why: ReadError::Busy,
        },
    );
    frame(
        &mut core,
        HubFrontMsg::Event {
            seq: 8,
            event: Event::SessionUpsert(Box::new(session(ID))),
        },
    );
    assert_eq!(
        frames(&wire),
        [FrontMsg::Watch {
            session: ID.into(),
            from: 20
        }]
    );
    core.on_tick(4, 5);
    assert!(wire.drain().is_empty());
    core.on_tick(5, 5);
    assert!(matches!(
        frames(&wire).as_slice(),
        [FrontMsg::ReadItems {
            at: PageAt::Before { to: Some(10) },
            ..
        }]
    ));
}

#[test]
fn fifth_feed_evicts_lru_and_waits_for_a_read_place() {
    let (mut core, wire) = online(vec![]);
    let requests: Vec<_> = ["a", "b", "c", "d"]
        .into_iter()
        .map(|id| open(&mut core, &wire, id))
        .collect();
    core.command(Command::Open(key("e")), 0, 0);
    assert!(wire.drain().is_empty());
    assert!(core.feeds().get(&key("a")).is_none());
    frame(
        &mut core,
        HubFrontMsg::Items {
            req: requests[0],
            page: ItemPage::default(),
        },
    );
    assert!(
        matches!(frames(&wire).as_slice(), [FrontMsg::ReadItems { session, req, .. }] if session == "e" && *req > requests[3])
    );

    let (mut core, wire) = online(vec![session("a")]);
    let req = open(&mut core, &wire, "a");
    frame(
        &mut core,
        HubFrontMsg::Items {
            req,
            page: ItemPage::default(),
        },
    );
    wire.drain();
    for id in ["b", "c", "d"] {
        open(&mut core, &wire, id);
    }
    core.command(Command::Open(key("e")), 0, 0);
    assert!(
        matches!(frames(&wire).as_slice(), [FrontMsg::Unwatch { session }, FrontMsg::ReadItems { .. }] if session == "a")
    );
}

#[test]
fn nested_and_subagent_feeds_follow_parent_events_without_watch() {
    children_follow_parent_update(false);
}

#[test]
fn nested_and_subagent_feeds_follow_parent_snapshot_without_watch() {
    children_follow_parent_update(true);
}

fn children_follow_parent_update(snapshot: bool) {
    let child = |kind, id: &str| Child {
        id: id.into(),
        kind,
        label: id.into(),
        running: true,
    };
    let mut parent = session(ID);
    parent.children = vec![
        child(ChildKind::Subagent, "agent"),
        child(ChildKind::Nested, "nested"),
    ];
    let (mut core, wire) = online(vec![parent.clone()]);
    let agent_key = FeedKey {
        session: ID.into(),
        agent: Some("agent".into()),
    };
    let nested_req = open(&mut core, &wire, "nested");
    core.command(Command::Open(agent_key), 0, 0);
    let outbound = frames(&wire);
    let [
        FrontMsg::ReadItems {
            req: agent_req,
            session,
            agent: Some(agent),
            ..
        },
    ] = outbound.as_slice()
    else {
        panic!("expected subagent read");
    };
    assert_eq!((session.as_str(), agent.as_str()), (ID, "agent"));
    for req in [nested_req, *agent_req] {
        frame(
            &mut core,
            HubFrontMsg::Items {
                req,
                page: ItemPage {
                    to: 10,
                    ..Default::default()
                },
            },
        );
    }
    assert!(wire.drain().is_empty());
    parent.children[0].running = false;
    if snapshot {
        gap_snapshot(&mut core, 8, vec![parent]);
    } else {
        frame(
            &mut core,
            HubFrontMsg::Event {
                seq: 8,
                event: Event::SessionUpsert(Box::new(parent)),
            },
        );
    }
    let follow = frames(&wire);
    assert_eq!(follow.len(), 2);
    assert!(follow.iter().all(|msg| matches!(
        msg,
        FrontMsg::ReadItems {
            at: PageAt::From { from: 10 },
            ..
        }
    )));
}

#[test]
fn child_completion_before_initial_reply_reads_from_that_replys_cursor() {
    let mut parent = session(ID);
    parent.children = [ChildKind::Subagent, ChildKind::Nested]
        .into_iter()
        .zip(["agent", "nested"])
        .map(|(kind, id)| Child {
            kind,
            id: id.into(),
            label: id.into(),
            running: true,
        })
        .collect();
    let (mut core, wire) = online(vec![parent.clone()]);
    let nested = open(&mut core, &wire, "nested");
    let child = FeedKey {
        session: ID.into(),
        agent: Some("agent".into()),
    };
    core.command(Command::Open(child.clone()), 0, 0);
    let sent = frames(&wire);
    let [FrontMsg::ReadItems { req: subagent, .. }] = sent.as_slice() else {
        panic!("expected subagent read");
    };
    for entry in &mut parent.children {
        entry.running = false;
    }
    frame(
        &mut core,
        HubFrontMsg::Event {
            seq: 8,
            event: Event::SessionUpsert(Box::new(parent)),
        },
    );
    assert!(
        wire.drain().is_empty(),
        "follow must wait for initial cursor"
    );
    for (feed, initial, high) in [(child, *subagent, 20), (key("nested"), nested, 10)] {
        frame(
            &mut core,
            HubFrontMsg::Items {
                req: initial,
                page: ItemPage {
                    to: high,
                    items: vec![prompt(0, 0)],
                    ..Default::default()
                },
            },
        );
        let sent = frames(&wire);
        let [
            FrontMsg::ReadItems {
                req,
                session,
                agent,
                at: PageAt::From { from },
            },
        ] = sent.as_slice()
        else {
            panic!("expected one child follow");
        };
        assert_eq!((session, agent, *from), (&feed.session, &feed.agent, high));
        frame(
            &mut core,
            HubFrontMsg::Items {
                req: *req,
                page: ItemPage {
                    from: high,
                    to: high + 10,
                    items: vec![prompt(high, 0)],
                    ..Default::default()
                },
            },
        );
        assert_eq!(core.feeds().get(&feed).unwrap().items.len(), 2);
        assert!(wire.drain().is_empty());
    }
}

#[test]
fn gap_snapshot_follows_subagent_after_initial() {
    let mut parent = session(ID);
    parent.children.push(Child {
        id: "agent".into(),
        kind: ChildKind::Subagent,
        label: "helper".into(),
        running: true,
    });
    let feed = FeedKey {
        session: ID.into(),
        agent: Some("agent".into()),
    };
    gap_snapshot_follows_child(
        feed,
        vec![parent],
        |sessions| {
            sessions[0].children[0].running = false;
        },
        false,
    );
}

#[test]
fn gap_snapshot_follows_loaded_nested_child() {
    let mut parent = session(ID);
    parent.children.push(Child {
        id: "nested".into(),
        kind: ChildKind::Nested,
        label: "nested".into(),
        running: true,
    });
    gap_snapshot_follows_child(
        key("nested"),
        vec![parent],
        |sessions| {
            sessions[0].children[0].running = false;
        },
        true,
    );
}

#[test]
fn gap_snapshot_follows_loaded_nested_session_view() {
    let mut nested = session("nested");
    nested.kind = SessionKind::Nested {
        parent: Some(ID.into()),
    };
    gap_snapshot_follows_child(
        key("nested"),
        vec![session(ID), nested],
        |sessions| {
            sessions[1].ended = true;
        },
        true,
    );
}

fn gap_snapshot_follows_child(
    feed: FeedKey,
    mut sessions: Vec<SessionView>,
    complete: impl FnOnce(&mut [SessionView]),
    loaded: bool,
) {
    let (mut core, wire) = online(sessions.clone());
    core.command(Command::Open(feed.clone()), 0, 0);
    let sent = frames(&wire);
    let [
        FrontMsg::ReadItems {
            req: initial,
            at: PageAt::Before { to: None },
            ..
        },
    ] = sent.as_slice()
    else {
        panic!("expected one initial read");
    };
    let page = |req, from, to| HubFrontMsg::Items {
        req,
        page: ItemPage {
            from,
            to,
            items: vec![prompt(from, 0)],
            ..Default::default()
        },
    };
    if loaded {
        frame(&mut core, page(*initial, 0, 12));
        assert!(frames(&wire).is_empty());
    }
    frame(
        &mut core,
        HubFrontMsg::Resync {
            reason: Resync::Gap,
        },
    );
    assert!(core.fleet().awaiting_snapshot);
    complete(&mut sessions);
    snapshot_at(&mut core, 9, sessions.clone());
    assert!(!core.fleet().awaiting_snapshot);
    if !loaded {
        assert!(
            frames(&wire).is_empty(),
            "follow must wait for initial cursor"
        );
        frame(&mut core, page(*initial, 0, 12));
    }
    let sent = frames(&wire);
    let [
        FrontMsg::ReadItems {
            req: follow,
            session,
            agent,
            at: PageAt::From { from: 12 },
        },
    ] = sent.as_slice()
    else {
        panic!("expected one child follow at the initial page's end, got {sent:?}");
    };
    assert_eq!((session, agent), (&feed.session, &feed.agent));
    frame(
        &mut core,
        HubFrontMsg::Resync {
            reason: Resync::Gap,
        },
    );
    snapshot_at(&mut core, 10, sessions.clone());
    assert!(frames(&wire).is_empty());
    frame(&mut core, page(*follow, 12, 20));
    assert!(
        frames(&wire).is_empty(),
        "identical snapshot queued a duplicate follow"
    );
    let entry = core.feeds().get(&feed).unwrap();
    assert_eq!(
        (entry.high, entry.items.len(), entry.watching),
        (20, 2, false)
    );
    snapshot_at(&mut core, 11, sessions);
    assert!(frames(&wire).is_empty());
}

#[test]
fn gap_snapshot_removal_ignores_late_child_initial() {
    let mut parent = session(ID);
    parent.children.push(Child {
        id: "nested".into(),
        kind: ChildKind::Nested,
        label: "nested".into(),
        running: true,
    });
    let (mut core, wire) = online(vec![parent.clone()]);
    let initial = open(&mut core, &wire, "nested");
    frame(
        &mut core,
        HubFrontMsg::Resync {
            reason: Resync::Gap,
        },
    );
    parent.children.clear();
    snapshot_at(&mut core, 9, vec![parent]);
    frame(
        &mut core,
        HubFrontMsg::Items {
            req: initial,
            page: ItemPage {
                to: 12,
                items: vec![prompt(0, 0)],
                ..Default::default()
            },
        },
    );
    let entry = core.feeds().get(&key("nested")).unwrap();
    assert!(entry.removed && entry.items.is_empty());
    assert!(frames(&wire).is_empty());
}

#[test]
fn latest_window_stops_older_requests_once_the_item_budget_is_reached() {
    let (mut core, wire) = online(vec![session(ID)]);
    let feed = key(ID);
    let initial = open(&mut core, &wire, ID);
    frame(
        &mut core,
        HubFrontMsg::Items {
            req: initial,
            page: ItemPage {
                from: 2,
                to: 2049,
                more: true,
                items: (2..2049).map(|i| prompt(i, 0)).collect(),
                ..Default::default()
            },
        },
    );
    wire.drain();
    assert!(core.feeds().get(&feed).unwrap().can_load_older());
    core.command(Command::Older(feed.clone()), 0, 0);
    let sent = frames(&wire);
    let [
        FrontMsg::ReadItems {
            req,
            at: PageAt::Before { to: Some(2) },
            ..
        },
    ] = sent.as_slice()
    else {
        panic!("expected one older read before the cap");
    };
    frame(
        &mut core,
        HubFrontMsg::Items {
            req: *req,
            page: ItemPage {
                from: 1,
                to: 2,
                more: true,
                items: vec![prompt(1, 0)],
                ..Default::default()
            },
        },
    );
    let full = core.feeds().get(&feed).unwrap();
    assert_eq!((full.low, full.high, full.items.len()), (1, 2049, 2048));
    assert!(full.more_before && full.history_limited() && !full.can_load_older());
    core.command(Command::Older(feed.clone()), 0, 0);
    assert!(wire.drain().is_empty());
    frame(
        &mut core,
        HubFrontMsg::Live {
            session: ID.into(),
            page: ItemPage {
                from: 2049,
                to: 2050,
                items: vec![prompt(2049, 0)],
                ..Default::default()
            },
        },
    );
    let full = core.feeds().get(&feed).unwrap();
    assert_eq!((full.low, full.high, full.items.len()), (2, 2050, 2048));
    assert!(!full.can_load_older());
}

#[test]
fn older_page_after_live_reset_cannot_restore_stale_items() {
    let (mut core, wire) = online(vec![session(ID)]);
    let req = open(&mut core, &wire, ID);
    frame(
        &mut core,
        HubFrontMsg::Items {
            req,
            page: ItemPage {
                from: 10,
                to: 20,
                more: true,
                items: vec![prompt(10, 0)],
                ..Default::default()
            },
        },
    );
    wire.drain();
    core.command(Command::Older(key(ID)), 0, 0);
    let older = frames(&wire);
    let [
        FrontMsg::ReadItems {
            req: older_req,
            at: PageAt::Before { to: Some(10) },
            ..
        },
    ] = older.as_slice()
    else {
        panic!("expected paged history request");
    };
    frame(
        &mut core,
        HubFrontMsg::Live {
            session: ID.into(),
            page: ItemPage {
                reset: true,
                ..Default::default()
            },
        },
    );
    frame(
        &mut core,
        HubFrontMsg::Items {
            req: *older_req,
            page: ItemPage {
                to: 10,
                items: vec![prompt(0, 0)],
                ..Default::default()
            },
        },
    );
    let feed = core.feeds().get(&key(ID)).unwrap();
    assert!(feed.items.is_empty());
    assert_eq!((feed.low, feed.high, feed.more_before), (0, 0, false));
}

#[test]
fn unsupported_items_capability_suppresses_feed_requests() {
    let (mut core, wire) = client(MemStore::with_saved(saved(tcp())));
    core.on_link(LinkEvent::Up, 0);
    frame(
        &mut core,
        HubFrontMsg::Attached {
            caps: vec!["fleet".into()],
            frontend_id: "0123abcd".into(),
            display_name: "Tester".into(),
        },
    );
    snapshot(&mut core, vec![session(ID)]);
    wire.drain();
    core.command(Command::Open(key(ID)), 0, 0);
    assert!(wire.drain().is_empty());
}

#[test]
fn cache_budget_evicts_whole_lines_and_caches_rows() {
    let (mut core, wire) = online(vec![]);
    let req = open(&mut core, &wire, ID);
    let mut items = vec![prompt(0, 0), prompt(0, 1)];
    items.extend((1..2048).map(|i| prompt(i, 0)));
    frame(
        &mut core,
        HubFrontMsg::Items {
            req,
            page: ItemPage {
                to: 2048,
                items,
                ..Default::default()
            },
        },
    );
    let feed = core.feeds().get(&key(ID)).unwrap();
    assert_eq!(feed.items.len(), 2047);
    assert_eq!(feed.low, 1);
    assert!(feed.more_before && feed.history_limited() && !feed.can_load_older());
    assert!(std::sync::Arc::ptr_eq(
        &feed.rows(Detail::Brief),
        &feed.rows(Detail::Brief)
    ));
}

// ---------------------------------------------------------------- TASK-107: the action outbox

fn attached_actions(core: &mut Core) {
    frame(
        core,
        HubFrontMsg::Attached {
            caps: vec!["items".into(), "actions".into()],
            frontend_id: "0123abcd".into(),
            display_name: "Tester".into(),
        },
    );
}

/// Attached with the `actions` capability, the snapshot settled.
fn actions_online() -> (Core, FakeTransport) {
    let (mut core, wire) = client(MemStore::with_saved(saved(tcp())));
    core.on_link(LinkEvent::Up, 0);
    attached_actions(&mut core);
    snapshot(&mut core, vec![session(ID)]);
    wire.drain();
    (core, wire)
}

fn submit(text: &str) -> Command {
    Command::Submit {
        session: ID.into(),
        text: text.into(),
        echo: None,
    }
}

/// TASK-112: an interrupt rides the action plane; only a hub that
/// announced the `interrupt` capability makes the client capable.
#[test]
fn an_interrupt_rides_the_action_plane() {
    let (plain, _plain_wire) = actions_online();
    assert!(!plain.interrupt_capable(), "no capability, no control");
    let (mut core, wire) = client(MemStore::with_saved(saved(tcp())));
    core.on_link(LinkEvent::Up, 0);
    frame(
        &mut core,
        HubFrontMsg::Attached {
            caps: vec!["items".into(), "actions".into(), "interrupt".into()],
            frontend_id: "0123abcd".into(),
            display_name: "Tester".into(),
        },
    );
    snapshot(&mut core, vec![session(ID)]);
    wire.drain();
    assert!(core.interrupt_capable());
    core.command(Command::Interrupt { session: ID.into() }, 0, 0);
    let sent = frames(&wire);
    let [FrontMsg::Interrupt { op, session }] = sent.as_slice() else {
        panic!("one interrupt, got {sent:?}");
    };
    assert_eq!((*op, session.as_str()), (1, ID));
    assert_eq!(
        core.outbox()[0].kind,
        OpKind::Interrupt { session: ID.into() }
    );
    frame(
        &mut core,
        HubFrontMsg::ActionAck {
            op: 1,
            outcome: ActionOutcome::Accepted,
        },
    );
    assert_eq!(
        core.outbox()[0].state,
        OpState::Acked(ActionOutcome::Accepted)
    );
}

// ---- TASK-112: the local echo of a submit ----

fn submit_echo(text: &str, echo: &str) -> Command {
    Command::Submit {
        session: ID.into(),
        text: text.into(),
        echo: Some(echo.into()),
    }
}

fn echo_message(offset: u64, token: Option<&str>) -> Item {
    Item {
        offset,
        index: 0,
        at: None,
        body: ItemBody::UserMessage {
            text: "hi".into(),
            origin: Origin::Channel,
            echo: token.map(str::to_owned),
        },
    }
}

fn live_page(core: &mut Core, from: u64, to: u64, items: Vec<Item>) {
    frame(
        core,
        HubFrontMsg::Live {
            session: ID.into(),
            page: ItemPage {
                from,
                to,
                items,
                ..Default::default()
            },
        },
    );
}

fn ack(core: &mut Core, op: u64, outcome: ActionOutcome) {
    frame(core, HubFrontMsg::ActionAck { op, outcome });
}

/// Attached with `items` and `actions`, one session whose feed is really
/// watched: the initial read is answered, so the hub's `live` pages are
/// accepted — and only an item a page really put into the feed confirms an
/// echo (TASK-112).
fn echo_online() -> (Core, FakeTransport) {
    let (mut core, wire) = actions_online();
    let req = open(&mut core, &wire, ID);
    frame(
        &mut core,
        HubFrontMsg::Items {
            req,
            page: ItemPage {
                from: 0,
                to: 0,
                ..Default::default()
            },
        },
    );
    wire.drain();
    (core, wire)
}

#[test]
fn an_echo_is_confirmed_by_its_token_never_by_its_text() {
    let (mut core, _wire) = echo_online();
    core.command(submit_echo("hi", "aaaa000000000001"), 0, 0);
    assert_eq!(core.echoes(ID)[0].state, EchoState::Pending);
    ack(&mut core, 1, ActionOutcome::Accepted);
    assert_eq!(core.echoes(ID)[0].state, EchoState::Sent);
    // The same text without the token (an old record, a Telegram twin)
    // confirms nothing.
    live_page(&mut core, 0, 1, vec![echo_message(0, None)]);
    assert_eq!(core.echoes(ID)[0].state, EchoState::Sent);
    // The token does.
    live_page(
        &mut core,
        1,
        2,
        vec![echo_message(1, Some("aaaa000000000001"))],
    );
    assert_eq!(core.echoes(ID)[0].state, EchoState::Delivered);
}

#[test]
fn an_echo_confirms_before_its_ack_and_a_late_ack_never_downgrades() {
    let (mut core, _wire) = echo_online();
    core.command(submit_echo("hi", "aaaa000000000002"), 0, 0);
    // The mirror arrives before the ack.
    live_page(
        &mut core,
        0,
        1,
        vec![echo_message(0, Some("aaaa000000000002"))],
    );
    assert_eq!(core.echoes(ID)[0].state, EchoState::Delivered);
    ack(&mut core, 1, ActionOutcome::Accepted);
    assert_eq!(
        core.echoes(ID)[0].state,
        EchoState::Delivered,
        "a late ack never downgrades"
    );
}

#[test]
fn two_identical_prompts_confirm_only_their_own_echo() {
    let (mut core, _wire) = echo_online();
    core.command(submit_echo("hi", "aaaa000000000003"), 0, 0);
    core.command(submit_echo("hi", "aaaa000000000004"), 0, 0);
    ack(&mut core, 1, ActionOutcome::Accepted);
    ack(&mut core, 2, ActionOutcome::Accepted);
    live_page(
        &mut core,
        0,
        1,
        vec![echo_message(0, Some("aaaa000000000003"))],
    );
    let echoes = core.echoes(ID);
    assert_eq!(echoes[0].state, EchoState::Delivered);
    assert_eq!(echoes[1].state, EchoState::Sent);
}

#[test]
fn a_refused_or_timed_out_submit_fails_its_echo() {
    let (mut core, _wire) = echo_online();
    core.command(submit_echo("hi", "aaaa000000000005"), 0, 0);
    ack(
        &mut core,
        1,
        ActionOutcome::Refused {
            kind: RefusalKind::Busy,
            notice: "Сессия занята".into(),
        },
    );
    assert_eq!(
        core.echoes(ID)[0].state,
        EchoState::Failed("Сессия занята".into())
    );
    // A timeout shows as no delivery proof (before the link's silence
    // window, so the phase stays attached).
    core.command(submit_echo("hi", "aaaa000000000006"), 1, 0);
    core.on_tick(50, 0);
    assert_eq!(core.echoes(ID)[1].state, EchoState::Unknown);
    // The token still confirms after the timeout.
    live_page(
        &mut core,
        0,
        1,
        vec![echo_message(0, Some("aaaa000000000006"))],
    );
    assert_eq!(core.echoes(ID)[1].state, EchoState::Delivered);
}

#[test]
fn a_restarted_resync_forgets_unconfirmed_echoes_only() {
    let (mut core, _wire) = echo_online();
    core.command(submit_echo("one", "aaaa000000000007"), 0, 0);
    core.command(submit_echo("two", "aaaa000000000008"), 0, 0);
    ack(&mut core, 1, ActionOutcome::Accepted);
    live_page(
        &mut core,
        0,
        1,
        vec![echo_message(0, Some("aaaa000000000008"))],
    );
    frame(
        &mut core,
        HubFrontMsg::Resync {
            reason: Resync::Restarted,
        },
    );
    let echoes = core.echoes(ID);
    assert_eq!(echoes[0].state, EchoState::Unknown, "unconfirmed forgotten");
    assert_eq!(
        echoes[1].state,
        EchoState::Delivered,
        "delivered is never downgraded"
    );
}

#[test]
fn a_typed_ack_removes_the_echo_of_a_command() {
    let (mut core, _wire) = echo_online();
    core.command(submit_echo("/compact", "aaaa000000000009"), 0, 0);
    assert_eq!(core.echoes(ID).len(), 1);
    ack(&mut core, 1, ActionOutcome::Typed { panel: None });
    assert!(core.echoes(ID).is_empty());
}

#[test]
fn the_echo_book_is_bounded_and_never_drops_an_unfinished_echo_silently() {
    let (mut core, _wire) = echo_online();
    for n in 0..33 {
        core.command(submit_echo("hi", &format!("bbbb{n:012x}")), 0, 0);
    }
    let echoes = core.echoes(ID);
    assert_eq!(echoes.len(), 33, "the overflow stays visible");
    assert_eq!(
        echoes[0].state,
        EchoState::Unknown,
        "the oldest unfinished one is marked, not dropped"
    );
    assert_eq!(echoes[32].state, EchoState::Pending);
    // The next push does NOT evict the record the overflow just marked: it
    // is spared while it is the newest mark, and a new mark takes its
    // place (TASK-112: two quick submits cannot make it vanish unseen).
    core.command(submit_echo("hi", "bbbb0000000fff"), 0, 0);
    let echoes = core.echoes(ID);
    assert_eq!(echoes.len(), 34);
    assert_eq!(echoes[0].echo, "bbbb000000000000");
    assert_eq!(echoes[0].state, EchoState::Unknown);
    assert_eq!(echoes[1].state, EchoState::Unknown, "the new mark");
    // The push after that evicts the older mark; the book oscillates just
    // over the cap (the two newest marks plus the cap's pending ones)
    // instead of growing without bound.
    core.command(submit_echo("hi", "bbbb0000000ffe"), 0, 0);
    let echoes = core.echoes(ID);
    assert_eq!(echoes.len(), 34);
    assert_eq!(echoes[0].echo, "bbbb000000000001");
    assert_eq!(echoes[0].state, EchoState::Unknown);
    assert_eq!(
        echoes[1].state,
        EchoState::Unknown,
        "the newest mark spared"
    );
}

/// A page the reducer rejects confirms nothing (TASK-112): a `live` page
/// for a session without a watch, and an `items` page of an unknown read.
#[test]
fn a_rejected_page_never_confirms_an_echo() {
    let (mut core, _wire) = echo_online();
    core.command(submit_echo("hi", "aaaa00000000ff01"), 0, 0);
    ack(&mut core, 1, ActionOutcome::Accepted);
    // No feed for this session: the page is dropped by the reducer.
    frame(
        &mut core,
        HubFrontMsg::Live {
            session: "bbbbbbbb-0000-4000-8000-000000000009".into(),
            page: ItemPage {
                from: 0,
                to: 1,
                items: vec![echo_message(0, Some("aaaa00000000ff01"))],
                ..Default::default()
            },
        },
    );
    // An items page nobody asked for.
    frame(
        &mut core,
        HubFrontMsg::Items {
            req: 9999,
            page: ItemPage {
                from: 0,
                to: 1,
                items: vec![echo_message(0, Some("aaaa00000000ff01"))],
                ..Default::default()
            },
        },
    );
    // A gap page of the watched session: from is ahead of the feed.
    live_page(
        &mut core,
        40,
        41,
        vec![echo_message(40, Some("aaaa00000000ff01"))],
    );
    assert_eq!(
        core.echoes(ID)[0].state,
        EchoState::Sent,
        "only an accepted page confirms"
    );
    // The accepted page does.
    live_page(
        &mut core,
        0,
        1,
        vec![echo_message(0, Some("aaaa00000000ff01"))],
    );
    assert_eq!(core.echoes(ID)[0].state, EchoState::Delivered);
}

/// Only an item that REMAINS in the feed confirms (TASK-112 QA): an
/// overlapping page whose record the merge deduplicates against an older
/// copy without the token leaves the echo unconfirmed — the token never
/// became a visible row.
#[test]
fn an_echo_is_confirmed_only_by_an_item_that_stayed_in_the_feed() {
    let (mut core, _wire) = echo_online();
    core.command(submit_echo("hi", "aaaa00000000dd01"), 0, 0);
    ack(&mut core, 1, ActionOutcome::Accepted);
    // The feed already holds the record WITHOUT the token.
    live_page(&mut core, 0, 1, vec![echo_message(0, None)]);
    assert_eq!(core.echoes(ID)[0].state, EchoState::Sent);
    // An overlapping page brings the same record WITH the token: the merge
    // keeps the old item, so nothing confirms.
    live_page(
        &mut core,
        0,
        2,
        vec![echo_message(0, Some("aaaa00000000dd01"))],
    );
    assert_eq!(
        core.echoes(ID)[0].state,
        EchoState::Sent,
        "a deduplicated item confirms nothing"
    );
    // A page whose item really stays does.
    live_page(
        &mut core,
        1,
        2,
        vec![echo_message(1, Some("aaaa00000000dd01"))],
    );
    assert_eq!(core.echoes(ID)[0].state, EchoState::Delivered);
}

/// A full outbox of only unsettled entries refuses a new action instead of
/// evicting one that still owes its timeout, its late ack and its echo
/// (TASK-112).
#[test]
fn a_full_outbox_of_unsettled_entries_refuses_new_actions() {
    let (mut core, wire) = echo_online();
    for n in 0..64 {
        core.command(submit_echo("hi", &format!("cccc{n:012x}")), 0, 0);
    }
    wire.drain();
    core.command(submit_echo("hi", "cccc0000000fff"), 0, 0);
    assert!(
        frames(&wire).is_empty(),
        "the 65th action is a local refusal, no frame"
    );
    assert_eq!(core.status().last_error, Some(ErrorCode::Unsupported));
    assert_eq!(
        core.echoes(ID)
            .iter()
            .filter(|echo| echo.state == EchoState::Pending)
            .count(),
        32,
        "no echo without its outbox owner"
    );
    // A settled entry makes room again.
    ack(&mut core, 1, ActionOutcome::Accepted);
    core.command(submit_echo("hi", "cccc0000000ffe"), 1, 0);
    assert_eq!(frames(&wire).len(), 1, "room after an ack");
}

/// The client announces `files` in its own `attach_frontend` (TASK-112
/// A1): the hub's two-way handshake answers with the capability only to a
/// link that asked, so a client that never declares it can never upload.
#[test]
fn the_attach_declares_the_files_capability() {
    let (mut core, wire) = client(MemStore::with_saved(saved(tcp())));
    core.on_link(LinkEvent::Up, 0);
    let sent = frames(&wire);
    let [FrontMsg::AttachFrontend { caps, .. }] = sent.as_slice() else {
        panic!("one attach_frontend, got {sent:?}");
    };
    for cap in ["fleet", "devices", "items", "limit_windows", "files"] {
        assert!(caps.iter().any(|c| c == cap), "{cap} declared: {caps:?}");
    }
}

/// TASK-112: a file upload sends `file_start`, then one chunk per
/// `file_progress`; the one `action_ack` settles it; a reconnect before it
/// ends the op `Unknown` with no automatic restart.
#[test]
fn a_file_upload_is_paced_by_progress_and_never_resent() {
    let (mut core, wire) = client(MemStore::with_saved(saved(tcp())));
    core.on_link(LinkEvent::Up, 0);
    frame(
        &mut core,
        HubFrontMsg::Attached {
            caps: vec!["items".into(), "actions".into(), "files".into()],
            frontend_id: "0123abcd".into(),
            display_name: "Tester".into(),
        },
    );
    snapshot(&mut core, vec![session(ID)]);
    wire.drain();
    assert!(core.files_capable());
    let bytes: Vec<u8> = (0..40_000u32).map(|n| (n % 251) as u8).collect();
    core.command(
        Command::SendFile {
            session: ID.into(),
            name: "a.bin".into(),
            bytes: bytes.clone(),
            caption: "cap".into(),
        },
        0,
        0,
    );
    let sent = frames(&wire);
    let [
        FrontMsg::FileStart {
            op,
            session,
            name,
            size,
            text,
        },
    ] = sent.as_slice()
    else {
        panic!("one file_start, got {sent:?}");
    };
    assert_eq!(
        (session.as_str(), name.as_str(), *size, text.as_str()),
        (ID, "a.bin", 40_000, "cap")
    );
    assert!(core.uploading());
    assert!(matches!(core.outbox()[0].kind, OpKind::File { .. }));
    // Chunks go only on the hub's progress.
    assert!(frames(&wire).is_empty());
    frame(
        &mut core,
        HubFrontMsg::FileProgress {
            op: *op,
            next_offset: 0,
        },
    );
    let sent = frames(&wire);
    let [
        FrontMsg::FileChunk {
            offset: 0, data, ..
        },
    ] = sent.as_slice()
    else {
        panic!("the first chunk, got {sent:?}");
    };
    let first = cctg_front::proto::file_chunk_bytes(data).unwrap();
    assert_eq!(first, bytes[..cctg_front::proto::FRONT_FILE_CHUNK]);
    frame(
        &mut core,
        HubFrontMsg::FileProgress {
            op: *op,
            next_offset: cctg_front::proto::FRONT_FILE_CHUNK as u64,
        },
    );
    let sent = frames(&wire);
    let [FrontMsg::FileChunk { data, .. }] = sent.as_slice() else {
        panic!("the second chunk");
    };
    assert_eq!(
        cctg_front::proto::file_chunk_bytes(data).unwrap(),
        bytes[cctg_front::proto::FRONT_FILE_CHUNK..]
    );
    // The one final ack settles the op and closes the upload.
    frame(
        &mut core,
        HubFrontMsg::ActionAck {
            op: *op,
            outcome: ActionOutcome::Accepted,
        },
    );
    assert!(!core.uploading());
    assert_eq!(
        core.outbox()[0].state,
        OpState::Acked(ActionOutcome::Accepted)
    );
    // A second upload whose link dies is `Unknown` after the re-attach,
    // never re-sent.
    core.command(
        Command::SendFile {
            session: ID.into(),
            name: "b.bin".into(),
            bytes: vec![1, 2, 3],
            caption: String::new(),
        },
        1,
        0,
    );
    let _ = frames(&wire);
    core.on_link(LinkEvent::Down { why: Down::Closed }, 2);
    core.command(Command::Reconnect, 3, 0);
    wire.drain();
    core.on_link(LinkEvent::Up, 3);
    attached_actions(&mut core);
    assert!(
        frames(&wire)
            .iter()
            .all(|msg| !matches!(msg, FrontMsg::FileStart { .. })),
        "no automatic restart"
    );
    assert_eq!(
        core.outbox()[1].state,
        OpState::Acked(ActionOutcome::Unknown)
    );
    assert!(!core.uploading());
}

/// A Forget (or a Join over the account) tears an unfinished upload down
/// (TASK-112): its bytes are freed and `uploading()` no longer blocks the
/// next attach's sends.
#[test]
fn forget_frees_an_unfinished_upload() {
    let (mut core, wire) = client(MemStore::with_saved(saved(tcp())));
    core.on_link(LinkEvent::Up, 0);
    frame(
        &mut core,
        HubFrontMsg::Attached {
            caps: vec!["items".into(), "actions".into(), "files".into()],
            frontend_id: "0123abcd".into(),
            display_name: "Tester".into(),
        },
    );
    snapshot(&mut core, vec![session(ID)]);
    wire.drain();
    core.command(
        Command::SendFile {
            session: ID.into(),
            name: "a.bin".into(),
            bytes: vec![1, 2, 3],
            caption: String::new(),
        },
        0,
        0,
    );
    assert!(core.uploading());
    core.command(Command::Forget, 1, 0);
    assert!(!core.uploading(), "the upload died with the account");
    assert!(core.outbox().is_empty());
    assert!(core.echoes(ID).is_empty());
}

#[test]
fn an_action_is_sent_with_an_op_from_the_seed_and_acked() {
    let (mut core, wire) = actions_online();
    core.command(submit("hi"), 0, 0);
    let sent = frames(&wire);
    let [
        FrontMsg::Submit {
            op,
            session,
            text,
            echo: None,
        },
    ] = sent.as_slice()
    else {
        panic!("one submit, got {sent:?}");
    };
    assert_eq!((*op, session.as_str(), text.as_str()), (1, ID, "hi"));
    assert_eq!(core.outbox().len(), 1);
    assert_eq!(core.outbox()[0].state, OpState::Sending);
    assert_eq!(
        core.outbox()[0].kind,
        OpKind::Submit {
            session: ID.into(),
            echo: None,
        }
    );
    frame(
        &mut core,
        HubFrontMsg::ActionAck {
            op: 1,
            outcome: ActionOutcome::Accepted,
        },
    );
    assert_eq!(
        core.outbox()[0].state,
        OpState::Acked(ActionOutcome::Accepted)
    );
    // Ops grow from the seed; decide and answer ride the same outbox.
    core.command(
        Command::Decide {
            key: InteractionKey("p1.0000000000000003".into()),
            behavior: Behavior::Allow,
        },
        0,
        0,
    );
    core.command(
        Command::Answer {
            key: InteractionKey("q2.0000000000000003".into()),
            reply: QuestionReply::Terminal,
        },
        0,
        0,
    );
    let sent = frames(&wire);
    let [
        FrontMsg::Decide { op: 2, .. },
        FrontMsg::Answer { op: 3, .. },
    ] = sent.as_slice()
    else {
        panic!("decide then answer, got {sent:?}");
    };
    assert!(matches!(core.outbox()[1].kind, OpKind::Decide { .. }));
    assert!(matches!(core.outbox()[2].kind, OpKind::Answer { .. }));
}

#[test]
fn an_unacked_action_is_resent_with_the_same_op_after_a_reconnect() {
    let (mut core, wire) = actions_online();
    core.command(submit("hi"), 0, 0);
    let first = frames(&wire);
    core.on_link(LinkEvent::Down { why: Down::Closed }, 1);
    core.command(Command::Reconnect, 2, 0);
    wire.drain();
    core.on_link(LinkEvent::Up, 2);
    wire.drain();
    attached_actions(&mut core);
    assert_eq!(frames(&wire), first, "the same frame, op included");
    assert_eq!(core.outbox()[0].state, OpState::Sending);
    // The ack of either copy settles the one entry.
    frame(
        &mut core,
        HubFrontMsg::ActionAck {
            op: 1,
            outcome: ActionOutcome::Accepted,
        },
    );
    frame(
        &mut core,
        HubFrontMsg::ActionAck {
            op: 1,
            outcome: ActionOutcome::Accepted,
        },
    );
    assert_eq!(
        core.outbox()[0].state,
        OpState::Acked(ActionOutcome::Accepted)
    );
}

#[test]
fn a_hub_restart_settles_unacked_actions_as_unknown_and_never_resends() {
    let (mut core, wire) = actions_online();
    core.command(submit("hi"), 0, 0);
    frames(&wire);
    frame(
        &mut core,
        HubFrontMsg::Resync {
            reason: Resync::Restarted,
        },
    );
    assert_eq!(
        core.outbox()[0].state,
        OpState::Acked(ActionOutcome::Unknown)
    );
    snapshot(&mut core, vec![session(ID)]);
    core.command(Command::Reconnect, 2, 0);
    wire.drain();
    core.on_link(LinkEvent::Up, 2);
    wire.drain();
    attached_actions(&mut core);
    assert!(frames(&wire).is_empty(), "a settled op is never re-sent");
}

#[test]
fn a_timed_out_action_shows_unknown_and_a_late_ack_still_settles_it() {
    let (mut core, wire) = actions_online();
    core.command(submit("hi"), 10, 0);
    frames(&wire);
    // The op deadline (10 + 40) comes before the silence wake (100).
    assert_eq!(core.next_wake(), Some(50));
    core.on_tick(49, 0);
    assert_eq!(core.outbox()[0].state, OpState::Sending);
    core.on_tick(50, 0);
    assert_eq!(core.outbox()[0].state, OpState::Unknown);
    frame(
        &mut core,
        HubFrontMsg::ActionAck {
            op: 1,
            outcome: ActionOutcome::Refused {
                kind: proto::RefusalKind::Busy,
                notice: "busy".into(),
            },
        },
    );
    assert!(matches!(
        &core.outbox()[0].state,
        OpState::Acked(ActionOutcome::Refused { .. })
    ));
    // A reconnect re-sends only what is still unacked: nothing here.
    core.command(Command::Reconnect, 60, 0);
    wire.drain();
    core.on_link(LinkEvent::Up, 60);
    wire.drain();
    attached_actions(&mut core);
    assert!(frames(&wire).is_empty());
}

#[test]
fn an_ack_for_an_unknown_op_is_ignored() {
    let (mut core, wire) = actions_online();
    core.command(submit("hi"), 0, 0);
    frames(&wire);
    frame(
        &mut core,
        HubFrontMsg::ActionAck {
            op: 999,
            outcome: ActionOutcome::Accepted,
        },
    );
    assert_eq!(core.outbox().len(), 1);
    assert_eq!(core.outbox()[0].state, OpState::Sending);
}

#[test]
fn without_the_actions_cap_an_action_is_a_local_no_op() {
    // `online` attaches with the `items` cap only: an old hub.
    let (mut core, wire) = online(vec![session(ID)]);
    core.command(submit("hi"), 0, 0);
    assert!(wire.drain().is_empty(), "nothing sent");
    assert_eq!(core.status().last_error, Some(ErrorCode::Unsupported));
    assert!(core.outbox().is_empty());
}
