use cctg_client_core::{
    Detail, Down, LinkEvent, Phase,
    item::{Diff, Item, ItemBody, ItemPage, ToolKind},
    proto::{CAP_FLEET, CAP_ITEMS, FrontMsg, HubFrontMsg, decode_up, encode},
    protocol_fleet::{
        Body, Child, ChildKind, Cursor, Event, InteractionKey, InteractionState, InteractionView,
        Resync, SessionKind, SessionView, SlotPhase, SlotView, Snapshot,
    },
    test_support::{FakeTransport, MemStore, Sent},
};
use cctg_desktop_ui::{spec, state::State};
use rune::{App, ElementInfo, Env, Key, KeyEvent, Mods, Runtime, prefs::Prefs};
use serde_json::json;

const PARENT: &str = "abcdefgh-parent";
const AGENT: &str = "a0000000000000002";
const CODE: &str = "test-only";
const DT: f64 = 1.0 / 60.0;
const PARENT_LOG: &str = include_str!("../../transcript/tests/fixtures/final_answer.jsonl");
const CHILD_LOG: &str = include_str!("../../transcript/tests/fixtures/subagent_handback.jsonl");

type Ui = Runtime<State>;

fn runtime(size: (f32, f32)) -> (Ui, FakeTransport) {
    let wire = FakeTransport::default();
    let wire2 = wire.clone();
    let mut rt = App::new(spec())
        .init(move || {
            State::new(
                Box::new(wire2.clone()),
                Box::new(MemStore::default()),
                Prefs::memory(),
            )
        })
        .headless_runtime(size, Env::new(true, 1.0));
    settle(&mut rt);
    (rt, wire)
}

fn settle(rt: &mut Ui) {
    for _ in 0..5 {
        rt.frame(DT);
    }
}
fn event(rt: &mut Ui, event: LinkEvent) {
    rt.update(move |s, tx| s.on_link(event, tx));
    settle(rt);
}
fn frame(rt: &mut Ui, msg: HubFrontMsg) {
    event(rt, LinkEvent::Frame(encode(&msg)));
}
fn key(rt: &mut Ui, key: Key) {
    press(rt, key, Mods::default());
}
fn typed(rt: &mut Ui, text: &str) {
    key(rt, Key::Text(text.into()));
}
fn press(rt: &mut Ui, key: Key, mods: Mods) {
    rt.key(KeyEvent { key, mods });
    settle(rt);
}
fn command(rt: &mut Ui, query: &str) {
    press(
        rt,
        Key::Command('k'),
        Mods {
            cmd: true,
            ..Mods::default()
        },
    );
    typed(rt, query);
    key(rt, Key::Enter);
}

fn elements(rt: &Ui) -> Vec<ElementInfo> {
    rt.elements().into_iter().filter(|e| !e.exiting).collect()
}
fn find(rt: &Ui, name: &str) -> Option<ElementInfo> {
    elements(rt)
        .into_iter()
        .find(|e| e.key.as_deref() == Some(name))
}
fn has(rt: &Ui, value: &str) -> bool {
    elements(rt)
        .iter()
        .any(|e| e.text.as_ref().is_some_and(|t| t.contains(value)))
}
fn focused(rt: &Ui, name: &str) -> bool {
    find(rt, name).is_some_and(|e| e.focused && e.focus_visible)
}

fn join(rt: &mut Ui, wire: &FakeTransport) {
    assert!(find(rt, "join-form").is_some());
    key(rt, Key::Tab);
    assert!(focused(rt, "join-link"));
    press(
        rt,
        Key::Command('v'),
        Mods {
            cmd: true,
            ..Mods::default()
        },
    );
    rt.paste(format!(
        "cctg://join?v=1&agent=127.0.0.1:1&hook=127.0.0.1:2&code={CODE}"
    ));
    settle(rt);
    key(rt, Key::Enter);
    assert_eq!(rt.state.client.phase(), &Phase::Redeeming);
    assert!(
        wire.drain()
            .iter()
            .any(|s| matches!(s, Sent::Redeem { hook, .. } if hook == "127.0.0.1:2"))
    );
    event(
        rt,
        LinkEvent::Redeemed(Ok(serde_json::to_vec(&json!({
            "device_id": "decafbad", "role": "frontend", "display_name": "Test laptop",
            "secret": format!("cctgf_decafbad_{}", "0".repeat(64)),
        }))
        .unwrap())),
    );
    event(rt, LinkEvent::Up);
    attached(rt);
}

fn attached(rt: &mut Ui) {
    frame(
        rt,
        HubFrontMsg::Attached {
            caps: vec![CAP_FLEET.into(), CAP_ITEMS.into()],
            frontend_id: "decafbad".into(),
            display_name: "Test laptop".into(),
        },
    );
}

fn fleet(rt: &mut Ui, removed: bool) {
    let slot = |id, host: &str, folder: &str, ordinal, state, session: Option<&str>| SlotView {
        slot: id,
        host: host.into(),
        folder: folder.into(),
        ordinal,
        current_session: session.map(str::to_owned),
        state,
    };
    let session = |id: &str, slot, host: &str, kind, ended, children| SessionView {
        id: id.into(),
        slot,
        host: host.into(),
        kind,
        ended,
        children,
        title: None,
        channel: !ended,
        waiting: false,
        turn: false,
        interrupt_sent: false,
        running: Vec::new(),
        compacting: None,
        metrics: None,
    };
    let mut slots = vec![
        slot(2, "alpha", "app", 2, SlotPhase::Dead, Some("dead-session")),
        slot(3, "beta", "docs", 1, SlotPhase::Alive, None),
    ];
    let mut sessions = vec![session(
        "dead-session",
        2,
        "alpha",
        SessionKind::TopLevel,
        true,
        vec![],
    )];
    let mut interactions = Vec::new();
    if !removed {
        slots.push(slot(1, "alpha", "app", 1, SlotPhase::Waiting, Some(PARENT)));
        sessions.push(session(
            PARENT,
            1,
            "alpha",
            SessionKind::TopLevel,
            false,
            vec![Child {
                id: AGENT.into(),
                kind: ChildKind::Subagent,
                label: "Explore crate".into(),
                running: false,
            }],
        ));
        sessions.push(session(
            "nested-fixture",
            1,
            "alpha",
            SessionKind::Nested {
                parent: Some(PARENT.into()),
            },
            false,
            vec![],
        ));
        interactions.push(InteractionView {
            key: InteractionKey("test-question".into()),
            session: PARENT.into(),
            slot: 1,
            state: InteractionState::Open,
            body: Body::Permission {
                tool: "Edit".into(),
                description: "Confirm sample change".into(),
                input_preview: String::new(),
                hook: false,
            },
        });
    }
    frame(
        rt,
        HubFrontMsg::Snapshot {
            snapshot: Snapshot {
                cursor: Cursor {
                    epoch: if removed { 2 } else { 1 },
                    seq: 11,
                },
                slots,
                sessions,
                interactions,
            },
            devices: vec![],
        },
    );
}

fn request(wire: &FakeTransport, session: &str, agent: Option<&str>) -> u64 {
    wire.drain()
        .into_iter()
        .find_map(|sent| {
            if let Sent::Frame(bytes) = sent
                && let Ok(FrontMsg::ReadItems {
                    req,
                    session: name,
                    agent: a,
                    ..
                }) = decode_up(&bytes)
                && name == session
                && a.as_deref() == agent
            {
                Some(req)
            } else {
                None
            }
        })
        .expect("read request for the chosen session")
}

fn answer(offset: u64, text: String) -> Item {
    Item {
        offset,
        index: 0,
        at: None,
        body: ItemBody::AgentText {
            text,
            answer: Some(true),
        },
    }
}
fn items(rt: &mut Ui, req: u64, items: Vec<Item>, to: u64) {
    frame(
        rt,
        HubFrontMsg::Items {
            req,
            page: ItemPage {
                items,
                to,
                ..Default::default()
            },
        },
    );
}
fn open(rt: &mut Ui, slot: u32) {
    rt.update(move |s, tx| s.open_slot(slot, tx));
    settle(rt);
}

#[test]
fn entirely_by_keyboard() {
    let (mut rt, wire) = runtime((1280.0, 880.0));
    join(&mut rt, &wire);
    fleet(&mut rt, false);
    assert!(has(&rt, "alpha") && has(&rt, "beta") && has(&rt, "app #2"));
    key(&mut rt, Key::Tab);
    assert!(focused(&rt, "slot-1"));
    key(&mut rt, Key::Right);
    assert!(has(&rt, "↳ Explore crate") && has(&rt, "⇣ nested nested-f"));
    key(&mut rt, Key::Enter);
    assert!(focused(&rt, "conversation"));
    items(
        &mut rt,
        request(&wire, PARENT, None),
        transcript::claude::items(PARENT_LOG),
        100_000,
    );
    assert!(has(&rt, "All 27 tests pass"));
    assert!(find(&rt, "tool-out").is_none());
    command(&mut rt, "brief");
    assert_eq!(rt.state.detail, Detail::Full);
    assert!(has(&rt, "Let me run the tests first"));
    assert!(find(&rt, "tool-out").is_some());
    command(&mut rt, "brief");
    assert_eq!(rt.state.detail, Detail::Brief);
    typed(&mut rt, "k");
    typed(&mut rt, "k");
    key(&mut rt, Key::Enter);
    let child_items = transcript::claude::items(CHILD_LOG);
    let cctg_client_core::ChildBody::Report(report) = cctg_client_core::child_body(&child_items)
    else {
        panic!("expected handback")
    };
    items(
        &mut rt,
        request(&wire, PARENT, Some(AGENT)),
        child_items,
        50_000,
    );
    let first_line = report.lines().find(|l| !l.trim().is_empty()).unwrap();
    assert!(find(&rt, "child-report").is_some());
    assert!(has(&rt, first_line));
    key(&mut rt, Key::Tab);
    assert!(focused(&rt, "dock-0"));
    assert!(has(&rt, "Confirm sample change"));
    assert!(has(&rt, "Ответить можно в Telegram"));
    command(&mut rt, "#2");
    assert_eq!(rt.state.selected, Some(2));
    assert!(focused(&rt, "conversation"));
    assert!(has(&rt, "Завершена"));
}

#[test]
fn live_then_reconnect_and_resync_keep_the_old_feed() {
    let (mut rt, wire) = runtime((1280.0, 880.0));
    join(&mut rt, &wire);
    fleet(&mut rt, false);
    open(&mut rt, 1);
    items(
        &mut rt,
        request(&wire, PARENT, None),
        vec![answer(0, "Initial answer".into())],
        20,
    );
    frame(
        &mut rt,
        HubFrontMsg::Live {
            session: PARENT.into(),
            page: ItemPage {
                from: 20,
                to: 40,
                items: vec![answer(20, "New live answer".into())],
                ..Default::default()
            },
        },
    );
    assert!(has(&rt, "Initial answer") && has(&rt, "New live answer"));
    // A notice is deterministic even if the full-jitter timeout on the real clock is very small.
    rt.update(|s, tx| s.on_link(LinkEvent::Down { why: Down::Closed }, tx));
    rt.frame(0.0);
    assert!(has(&rt, "Переподключение"));
    rt.update(|s, tx| s.command(cctg_client_core::Command::Reconnect, tx));
    rt.frame(0.0);
    event(&mut rt, LinkEvent::Up);
    attached(&mut rt);
    assert!(!has(&rt, "Переподключение"));
    frame(
        &mut rt,
        HubFrontMsg::Resync {
            reason: Resync::Restarted,
        },
    );
    assert!(has(&rt, "синхронизация"));
    fleet(&mut rt, true);
    assert!(find(&rt, "slot-1").is_none());
    assert!(has(&rt, "Сессия больше не в hub") && has(&rt, "Initial answer"));
}

#[test]
fn selected_slot_follows_its_current_session_but_keeps_a_valid_child() {
    const NEXT: &str = "next-session";
    for child in [false, true] {
        let (mut rt, wire) = runtime((1280.0, 880.0));
        join(&mut rt, &wire);
        fleet(&mut rt, false);
        key(&mut rt, Key::Tab);
        if child {
            key(&mut rt, Key::Right);
            key(&mut rt, Key::Down);
        }
        key(&mut rt, Key::Enter);
        items(
            &mut rt,
            request(&wire, PARENT, child.then_some(AGENT)),
            vec![answer(0, "Previous conversation".into())],
            20,
        );
        assert!(has(&rt, "Previous conversation"));
        let mut parent = rt.state.client.fleet().sessions[PARENT].clone();
        parent.title = Some("Renamed parent".into());
        frame(
            &mut rt,
            HubFrontMsg::Event {
                seq: 12,
                event: Event::SessionUpsert(Box::new(parent.clone())),
            },
        );
        assert_eq!(
            rt.state.open.as_ref().unwrap().agent.as_deref(),
            child.then_some(AGENT)
        );
        assert!(has(&rt, "Renamed parent") && has(&rt, "Previous conversation"));
        let mut slot = rt.state.client.fleet().slots[&1].clone();
        slot.current_session = Some(NEXT.into());
        // Production emits slot events before session events. Test both orders.
        parent.id = NEXT.into();
        parent.title = Some("New conversation title".into());
        let slot_event = Event::SlotUpsert(slot);
        let session_event = Event::SessionUpsert(Box::new(parent));
        let ordered = if child {
            [session_event, slot_event]
        } else {
            [slot_event, session_event]
        };
        for (i, event) in ordered.into_iter().enumerate() {
            let rolls_over = matches!(&event, Event::SlotUpsert(_));
            frame(
                &mut rt,
                HubFrontMsg::Event {
                    seq: 13 + i as u64,
                    event,
                },
            );
            if rolls_over {
                assert_eq!(rt.state.open.as_ref().unwrap().session, NEXT);
                assert!(rt.state.open.as_ref().unwrap().agent.is_none());
                assert!(!has(&rt, "Previous conversation"));
            }
        }
        items(
            &mut rt,
            request(&wire, NEXT, None),
            vec![answer(0, "Fresh conversation".into())],
            20,
        );
        assert!(has(&rt, "New conversation title") && has(&rt, "Fresh conversation"));
        assert!(!has(&rt, "Previous conversation"));
    }
}

#[test]
fn a_full_latest_window_shows_the_limit_instead_of_older() {
    let (mut rt, wire) = runtime((1280.0, 880.0));
    join(&mut rt, &wire);
    fleet(&mut rt, false);
    key(&mut rt, Key::Tab);
    key(&mut rt, Key::Enter);
    let req = request(&wire, PARENT, None);
    frame(
        &mut rt,
        HubFrontMsg::Items {
            req,
            page: ItemPage {
                from: 1,
                to: 2049,
                more: true,
                items: (1..2049)
                    .map(|offset| answer(offset, format!("Row {offset}")))
                    .collect(),
                ..Default::default()
            },
        },
    );
    wire.drain();
    assert!(find(&rt, "history-limit").is_some());
    assert!(find(&rt, "older").is_none());
    key(&mut rt, Key::Home);
    assert!(wire.drain().is_empty());
}

#[test]
fn narrow_has_a_single_column_and_operable_tabs() {
    let (mut rt, wire) = runtime((360.0, 720.0));
    join(&mut rt, &wire);
    fleet(&mut rt, false);
    assert!(find(&rt, "tree-column").is_none() && find(&rt, "dock-column").is_none());
    assert!(find(&rt, "tabs").is_some());
    assert!(find(&rt, "conversation").is_none());
    typed(&mut rt, "g");
    typed(&mut rt, "f");
    let [x, _, width, _] = find(&rt, "conversation").unwrap().rect;
    assert!(x >= 0.0 && x + width <= 360.5 && width > 330.0);
    assert!(focused(&rt, "conversation"));
    assert!(find(&rt, "sessions").is_none());
}

#[test]
fn diff_and_markdown_use_the_kit_renderers() {
    let (mut rt, wire) = runtime((1280.0, 880.0));
    join(&mut rt, &wire);
    fleet(&mut rt, false);
    key(&mut rt, Key::Tab);
    key(&mut rt, Key::Enter);
    let code = "let sample = 42;";
    let call = Item {
        offset: 0,
        index: 0,
        at: None,
        body: ItemBody::ToolCall {
            id: "edit".into(),
            name: "Edit".into(),
            kind: ToolKind::Edit,
            title: "Edit: test.rs".into(),
            input: json!({}),
            diffs: vec![Diff {
                path: "test.rs".into(),
                old: Some("let sample = 10;".into()),
                new: code.into(),
            }],
            cut: false,
        },
    };
    items(
        &mut rt,
        request(&wire, PARENT, None),
        vec![call, answer(20, format!("```rust\n{code}\n```"))],
        40,
    );
    assert!(has(&rt, code));
    assert!(!rune_kit::syntax::highlight(Some("rust"), code).is_empty());
    typed(&mut rt, "k");
    typed(&mut rt, "k");
    key(&mut rt, Key::Enter);
    assert!(find(&rt, "edit-diff").is_some());
    assert!(has(&rt, "test.rs"));
}

#[test]
fn brief_overflow_snapshot_contains_visible_scroll_thumb() {
    let (mut rt, wire) = runtime((1200.0, 700.0));
    join(&mut rt, &wire);
    fleet(&mut rt, false);
    open(&mut rt, 1);
    items(
        &mut rt,
        request(&wire, PARENT, None),
        (0..240)
            .map(|i| answer(i * 20, format!("Brief line {i}")))
            .collect(),
        4_800,
    );
    let [x, y, w, h] = find(&rt, "conversation").unwrap().rect;
    assert!(h > 200.0);
    // The feed starts at the live tail; wheel up to move away from it.
    rt.wheel_xy(x + w / 2.0, y + h / 2.0, 0.0, 220.0);
    settle(&mut rt);
    let snapshot = elements(&rt);
    let thumb = snapshot
        .iter()
        .find(|e| e.key.as_deref() == Some("thumb") && e.path.contains("conversation-scroll-area"))
        .expect("feed thumb in headless snapshot");
    let (rect, opacity) = rt.presented(&thumb.path).expect("presented thumb");
    assert!(
        rect[2] > 0.0 && rect[3] >= 24.0 && rect[3] < h && opacity > 0.01,
        "{rect:?} {opacity}"
    );
    assert!(
        thumb.fill.a > 0.01,
        "thumb has a visible fill while scrolling"
    );
    assert!(
        snapshot
            .iter()
            .filter(|e| e.key.as_ref().is_some_and(|k| k.starts_with("msg-")))
            .count()
            < 100
    );
}
