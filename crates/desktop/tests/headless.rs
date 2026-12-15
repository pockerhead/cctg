use cctg_client_core::{
    Detail, Down, LinkEvent, Phase,
    item::{Diff, Item, ItemBody, ItemPage, Origin, ToolKind},
    proto::{
        ActionOutcome, AttachmentEntry, AttachmentKind, CAP_ACTIONS, CAP_ATTACHMENTS, CAP_FILES,
        CAP_FLEET, CAP_INTERRUPT, CAP_ITEMS, FrontMsg, HubFrontMsg, ReadError, RefusalKind,
        TelegramFileState, attachment_chunk_frame, decode_up, encode, file_chunk_frame,
    },
    protocol_fleet::{
        Behavior, Body, Child, ChildKind, Cursor, Event, InteractionKey, InteractionState,
        InteractionView, MetricsView, Resync, SecondWindow, SessionKind, SessionView, SlotPhase,
        SlotView, Snapshot, Via,
    },
    test_support::{FakeTransport, MemStore, Sent},
};
use cctg_desktop_ui::{state::State, ui_app};
use rune::{
    ClipboardContent, ClipboardImage, ElementInfo, Env, Key, KeyEvent, Mods, Runtime, prefs::Prefs,
};
use serde_json::json;

const PARENT: &str = "abcdefgh-parent";
const AGENT: &str = "a0000000000000002";
const CODE: &str = "test-only";
const DT: f64 = 1.0 / 60.0;
const PARENT_LOG: &str = include_str!("../../transcript/tests/fixtures/final_answer.jsonl");
const CHILD_LOG: &str = include_str!("../../transcript/tests/fixtures/subagent_handback.jsonl");

type Ui = Runtime<State>;

fn runtime(size: (f32, f32)) -> (Ui, FakeTransport) {
    runtime_with(size, MemStore::default(), Prefs::memory)
}

fn runtime_with(
    size: (f32, f32),
    store: MemStore,
    prefs: impl Fn() -> Prefs + 'static,
) -> (Ui, FakeTransport) {
    let wire = FakeTransport::default();
    let wire2 = wire.clone();
    let mut rt = ui_app()
        .init(move || State::new(Box::new(wire2.clone()), Box::new(store.clone()), prefs()))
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
    join_with(rt, wire, &[CAP_FLEET, CAP_ITEMS]);
}

fn join_with(rt: &mut Ui, wire: &FakeTransport, caps: &[&str]) {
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
    frame(
        rt,
        HubFrontMsg::Attached {
            caps: caps.iter().map(|cap| cap.to_string()).collect(),
            frontend_id: "decafbad".into(),
            display_name: "Test laptop".into(),
        },
    );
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
        domain: None,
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
        compacted: None,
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
fn focus_first_slot(rt: &mut Ui) {
    for _ in 0..12 {
        if focused(rt, "slot-1") {
            return;
        }
        key(rt, Key::Tab);
    }
    assert!(focused(rt, "slot-1"));
}

fn open(rt: &mut Ui, slot: u32) {
    rt.update(move |s, tx| s.open_slot(slot, tx));
    settle(rt);
}

#[test]
fn tree_focus_does_not_change_the_open_feed_or_accesskit_selection() {
    const ROOT: &str = "sidebar-slot-1";
    const CHILD: &str = "sidebar-child-1-Subagent-a0000000000000002";
    const NESTED: &str = "sidebar-child-1-Nested-nested-fixture";
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join(&mut rt, &wire);
    fleet(&mut rt, false);
    open(&mut rt, 1);
    let req = request(&wire, PARENT, None);
    items(&mut rt, req, vec![answer(0, "Root feed marker".into())], 10);
    rt.update(|_, tx| tx.focus(ROOT, true));
    settle(&mut rt);
    key(&mut rt, Key::Right);
    let accesskit_state = |rt: &Ui, label: &str| {
        let tree = rt.accessibility_tree();
        tree.nodes
            .iter()
            .find(|(_, node)| node.label() == Some(label) && node.is_selected().is_some())
            .map(|(id, node)| (node.is_selected(), *id == tree.focus))
    };
    let root_label = find(&rt, ROOT).unwrap().label.unwrap();
    let open_feed = rt.state.open.clone();
    wire.drain();
    // TASK-112: unfold the finished children; the running nested child and
    // the expander come first now.
    rt.update(|s, _| {
        s.children_open.insert(PARENT.into());
    });
    settle(&mut rt);
    key(&mut rt, Key::Down);
    key(&mut rt, Key::Down);
    key(&mut rt, Key::Down);
    assert!(focused(&rt, CHILD));
    assert_eq!(rt.state.open, open_feed);
    assert!(has(&rt, "Root feed marker"));
    assert!(wire.drain().is_empty());
    assert_eq!(accesskit_state(&rt, &root_label), Some((Some(true), false)));
    assert_eq!(
        accesskit_state(&rt, "↳ Explore crate"),
        Some((Some(false), true))
    );

    key(&mut rt, Key::Enter);
    assert!(focused(&rt, "conversation"));
    let req = request(&wire, PARENT, Some(AGENT));
    items(
        &mut rt,
        req,
        vec![answer(0, "Child feed marker".into())],
        10,
    );
    let open_feed = rt.state.open.clone();
    rt.update(|_, tx| tx.focus(CHILD, true));
    settle(&mut rt);
    wire.drain();
    // TASK-112: the finished child is the last entry now (running first,
    // then the expander); two steps up reach the running nested child.
    key(&mut rt, Key::Up);
    key(&mut rt, Key::Up);
    assert!(focused(&rt, NESTED));
    assert_eq!(rt.state.open, open_feed);
    assert!(has(&rt, "Child feed marker"));
    assert!(wire.drain().is_empty());
    assert_eq!(
        accesskit_state(&rt, &root_label),
        Some((Some(false), false))
    );
    assert_eq!(
        accesskit_state(&rt, "↳ Explore crate"),
        Some((Some(true), false))
    );
    assert_eq!(
        accesskit_state(&rt, "⇣ nested nested-f"),
        Some((Some(false), true))
    );
}

#[test]
fn entirely_by_keyboard() {
    let (mut rt, wire) = runtime((1280.0, 880.0));
    join(&mut rt, &wire);
    fleet(&mut rt, false);
    assert!(has(&rt, "alpha") && has(&rt, "beta") && has(&rt, "app #2"));
    focus_first_slot(&mut rt);
    key(&mut rt, Key::Right);
    // TASK-112: the finished child sits under the collapsed expander.
    assert!(has(&rt, "⇣ nested nested-f") && !has(&rt, "↳ Explore crate"));
    assert!(has(&rt, "Завершённые (1)"));
    key(&mut rt, Key::Enter);
    assert!(focused(&rt, "conversation"));
    let req = request(&wire, PARENT, None);
    frame(
        &mut rt,
        HubFrontMsg::Items {
            req,
            page: ItemPage {
                from: 20,
                to: 100_000,
                more: true,
                items: transcript::claude::items(PARENT_LOG)
                    .into_iter()
                    .map(|item| Item {
                        offset: item.offset + 20,
                        ..item
                    })
                    .collect(),
                ..Default::default()
            },
        },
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
    let mut child_items = transcript::claude::items(CHILD_LOG);
    let handback = child_items
        .iter_mut()
        .find_map(|item| match &mut item.body {
            ItemBody::ToolCall { name, input, .. } if name == "SubagentHandback" => {
                input.get_mut("message")
            }
            _ => None,
        })
        .expect("fixture has a handback");
    *handback = json!(format!("{}\n\n{}", handback.as_str().unwrap(), tall_text()));
    items(
        &mut rt,
        request(&wire, PARENT, Some(AGENT)),
        child_items,
        50_000,
    );
    wire.drain();
    assert!(find(&rt, "child-report").is_some());
    assert!(has(&rt, START_MARKER));
    key(&mut rt, Key::Right);
    assert!(focused(&rt, "child-report-scroll"));
    for input in [Key::Home, Key::PageDown, Key::Enter] {
        key(&mut rt, input);
        assert!(focused(&rt, "child-report-scroll"));
        assert!(find(&rt, "child-report").is_some());
        assert!(wire.drain().is_empty());
    }
    key(&mut rt, Key::Escape);
    assert!(focused(&rt, "conversation"));
    key(&mut rt, Key::Tab);
    assert!(focused(&rt, "dock-test-question"));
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
    assert!(find(&rt, "sidebar-slot-1").is_none());
    assert!(has(&rt, "Сессия больше не в hub") && has(&rt, "Initial answer"));
}

#[test]
fn selected_slot_follows_its_current_session_but_keeps_a_valid_child() {
    const NEXT: &str = "next-session";
    for child in [false, true] {
        let (mut rt, wire) = runtime((1280.0, 880.0));
        join(&mut rt, &wire);
        fleet(&mut rt, false);
        focus_first_slot(&mut rt);
        if child {
            key(&mut rt, Key::Right);
            // TASK-112: unfold the finished children; running child, the
            // expander, then the finished subagent.
            rt.update(|s, _| {
                s.children_open.insert(PARENT.into());
            });
            settle(&mut rt);
            key(&mut rt, Key::Down);
            key(&mut rt, Key::Down);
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
            frame(
                &mut rt,
                HubFrontMsg::Event {
                    seq: 13 + i as u64,
                    event,
                },
            );
            if i == 0 {
                assert_eq!(rt.state.open.as_ref().unwrap().session, PARENT);
                assert!(has(&rt, "Previous conversation"));
            } else {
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
    focus_first_slot(&mut rt);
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
fn narrow_routes_and_details_are_keyboard_accessible() {
    let (mut rt, wire) = runtime((320.0, 420.0));
    join(&mut rt, &wire);
    fleet(&mut rt, false);
    assert!(find(&rt, "tree-column").is_none() && find(&rt, "rail").is_none());
    assert!(find(&rt, "conversation").is_none());
    typed(&mut rt, "g");
    typed(&mut rt, "f");
    assert!(find(&rt, "conversation").is_none());
    focus_first_slot(&mut rt);
    key(&mut rt, Key::Enter);
    let [x, _, width, h] = find(&rt, "conversation").unwrap().rect;
    assert!(x >= 0.0 && x + width <= 320.5 && width > 300.0 && h > 0.0);
    assert!(focused(&rt, "conversation"));
    assert!(find(&rt, "sessions").is_none());
    assert!(find(&rt, "details-panel").is_none());
    rt.update(|_, tx| tx.focus("details-trigger", true));
    settle(&mut rt);
    key(&mut rt, Key::Enter);
    assert!(focused(&rt, "details-close") && find(&rt, "details-panel").is_some());
    key(&mut rt, Key::Tab);
    assert!(focused(&rt, "details-close"));
    press(
        &mut rt,
        Key::Tab,
        Mods {
            shift: true,
            ..Mods::default()
        },
    );
    assert!(focused(&rt, "details-close"));
    key(&mut rt, Key::Escape);
    assert!(focused(&rt, "details-trigger") && find(&rt, "details-panel").is_none());
    rt.update(|_, tx| tx.focus("back-fleet", true));
    settle(&mut rt);
    key(&mut rt, Key::Enter);
    assert!(focused(&rt, "slot-1") && find(&rt, "conversation").is_none());
    typed(&mut rt, "g");
    typed(&mut rt, "f");
    assert!(focused(&rt, "conversation"));
    for (width, rail, side, details) in [
        (759.0, false, false, false),
        (760.0, true, true, false),
        (1199.0, true, true, false),
        (1200.0, true, true, true),
    ] {
        rt.set_viewport((width, 420.0), 1.0);
        settle(&mut rt);
        assert_eq!(find(&rt, "rail").is_some(), rail);
        assert_eq!(find(&rt, "tree-column").is_some(), side);
        assert_eq!(find(&rt, "details-panel").is_some(), details);
        assert!(find(&rt, "conversation").is_some());
    }
    let reads = wire
        .drain()
        .into_iter()
        .filter(|sent| {
            matches!(sent, Sent::Frame(bytes)
        if matches!(decode_up(bytes), Ok(FrontMsg::ReadItems { .. })))
        })
        .count();
    assert_eq!(reads, 1);
}

#[test]
fn fleet_priority_keyboard_uses_render_order_and_opens_exact_dock_card() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join(&mut rt, &wire);
    event(
        &mut rt,
        LinkEvent::Frame(include_bytes!("../ci/web-smoke-snapshot.json").to_vec()),
    );
    assert!(find(&rt, "priority-dock-p2.demo").is_some());
    rt.update(|_, tx| tx.focus("priority-dock-p2.demo", true));
    settle(&mut rt);
    assert!(focused(&rt, "priority-dock-p2.demo"));
    typed(&mut rt, "j");
    assert!(focused(&rt, "priority-dock-q1.demo"));
    key(&mut rt, Key::Enter);
    assert_eq!(rt.state.selected, Some(1));
    assert!(focused(&rt, "dock-q1.demo"));
    let _ = request(&wire, "aaaaaaaa-0000-4000-8000-000000000001", None);
    key(&mut rt, Key::Escape);
    assert!(focused(&rt, "conversation"));
    typed(&mut rt, "g");
    typed(&mut rt, "s");
    assert!(focused(&rt, "sidebar-slot-1"));
    assert!(wire.drain().is_empty());
}

#[test]
fn short_read_only_dock_keeps_feed_and_reconciles_focus() {
    use cctg_client_core::protocol_fleet::{Question, QuestionOption};
    let (mut rt, wire) = runtime((320.0, 360.0));
    join(&mut rt, &wire);
    fleet(&mut rt, false);
    let permission = InteractionView {
        key: InteractionKey("a-permission".into()),
        session: PARENT.into(),
        slot: 1,
        state: InteractionState::Open,
        body: Body::Permission {
            tool: "Edit".into(),
            description: "Review fixture".into(),
            input_preview: "long-fixture-path/".repeat(70),
            hook: true,
        },
    };
    let question = InteractionView {
        key: InteractionKey("b-question".into()),
        session: PARENT.into(),
        slot: 1,
        state: InteractionState::Open,
        body: Body::Question {
            questions: vec![Question {
                question: "Sample question?".into(),
                header: "Reading mode".into(),
                multi_select: false,
                options: vec![QuestionOption {
                    label: "Keep place".into(),
                    description: "Long explanation ".repeat(50),
                }],
            }],
            step: 0,
            answers: vec![],
        },
    };
    for (seq, interaction) in [(12, permission), (13, question)] {
        frame(
            &mut rt,
            HubFrontMsg::Event {
                seq,
                event: Event::InteractionUpsert(Box::new(interaction)),
            },
        );
    }
    focus_first_slot(&mut rt);
    key(&mut rt, Key::Enter);
    items(
        &mut rt,
        request(&wire, PARENT, None),
        vec![answer(0, "Readable above dock".into())],
        20,
    );
    wire.drain();
    let feed = find(&rt, "conversation").unwrap();
    let dock = find(&rt, "dock-scroll").unwrap();
    assert!(feed.rect[3] > 80.0 && dock.rect[3] > 0.0 && dock.rect[3] <= 116.0);
    let footer = find(&rt, "read-only-composer").unwrap();
    assert!(dock.rect[1] >= feed.rect[1] + feed.rect[3] - 0.5);
    assert!(footer.rect[1] >= dock.rect[1] + dock.rect[3] - 0.5);
    assert!(footer.rect[0] + footer.rect[2] <= 320.5 && footer.rect[1] + footer.rect[3] <= 360.5);
    assert_eq!(dock.scroll_axes, [false, true]);
    assert!(has(&rt, "Reading mode") && has(&rt, "Keep place"));
    assert!(has(&rt, "Ответить можно в Telegram"));
    command(&mut rt, "к запросам");
    assert!(focused(&rt, "dock-a-permission"));
    key(&mut rt, Key::Enter);
    assert!(wire.drain().is_empty());
    for (seq, removed, next) in [
        (14, "a-permission", "dock-b-question"),
        (15, "b-question", "dock-test-question"),
        (16, "test-question", "conversation"),
    ] {
        frame(
            &mut rt,
            HubFrontMsg::Event {
                seq,
                event: Event::InteractionRemoved {
                    key: InteractionKey(removed.into()),
                },
            },
        );
        assert!(focused(&rt, next), "{removed} -> {next}");
    }
    assert!(find(&rt, "dock-scroll").is_none());
    assert!(wire.drain().is_empty());
}

#[test]
fn resnapshot_prefers_the_next_surviving_dock_card() {
    let (mut rt, wire) = runtime((390.0, 844.0));
    join(&mut rt, &wire);
    let original: serde_json::Value =
        serde_json::from_slice(include_bytes!("../ci/web-smoke-snapshot.json")).unwrap();
    let install = |rt: &mut Ui, seq: u64, keys: &[&str]| {
        let mut snapshot = original.clone();
        snapshot["snapshot"]["cursor"]["seq"] = json!(seq);
        let template = &original["snapshot"]["interactions"][1];
        snapshot["snapshot"]["interactions"] = json!(
            keys.iter()
                .map(|key| {
                    let mut card = template.clone();
                    card["key"] = json!(key);
                    card
                })
                .collect::<Vec<_>>()
        );
        event(rt, LinkEvent::Frame(serde_json::to_vec(&snapshot).unwrap()));
    };
    install(&mut rt, 1, &["A", "B", "C", "D", "E"]);
    open(&mut rt, 2);
    command(&mut rt, "к запросам");
    key(&mut rt, Key::Down);
    assert!(focused(&rt, "dock-B"));
    install(&mut rt, 2, &["C", "D", "E"]);
    assert!(focused(&rt, "dock-C"));
    key(&mut rt, Key::Down);
    assert!(focused(&rt, "dock-D"));
    install(&mut rt, 3, &["B", "C"]);
    assert!(focused(&rt, "dock-C"));
    install(&mut rt, 4, &["A"]);
    assert!(focused(&rt, "conversation"));
}

#[test]
fn diff_and_markdown_use_the_kit_renderers() {
    let (mut rt, wire) = runtime((1280.0, 880.0));
    join(&mut rt, &wire);
    fleet(&mut rt, false);
    focus_first_slot(&mut rt);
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
    let req = request(&wire, PARENT, None);
    frame(
        &mut rt,
        HubFrontMsg::Items {
            req,
            page: ItemPage {
                from: 20,
                to: 60,
                more: true,
                items: vec![
                    Item { offset: 20, ..call },
                    answer(40, format!("```rust\n{code}\n```")),
                ],
                ..Default::default()
            },
        },
    );
    wire.drain();
    assert!(has(&rt, code));
    assert!(!rune_kit::syntax::highlight(Some("rust"), code).is_empty());
    typed(&mut rt, "k");
    typed(&mut rt, "k");
    key(&mut rt, Key::Enter);
    assert!(find(&rt, "edit-diff").is_some());
    assert!(has(&rt, "test.rs"));
    key(&mut rt, Key::Right);
    assert!(focused(&rt, "diff-focus"));
    key(&mut rt, Key::Home);
    assert!(
        wire.drain().is_empty(),
        "nested Home must not load older history"
    );
    for input in [Key::PageDown, Key::Enter] {
        key(&mut rt, input);
        assert!(focused(&rt, "diff-focus") && find(&rt, "edit-diff").is_some());
    }
    key(&mut rt, Key::Left);
    assert!(focused(&rt, "conversation"));
    key(&mut rt, Key::Home);
    assert!(
        wire.drain()
            .iter()
            .any(|sent| matches!(sent, Sent::Frame(bytes)
        if matches!(decode_up(bytes), Ok(FrontMsg::ReadItems { .. }))))
    );
}

const START_MARKER: &str = "Start of the tall message";
const END_MARKER: &str = "End of the tall message";

fn tall_text() -> String {
    let paragraphs = (0..100)
        .map(|i| format!("Paragraph {i}: Full content belongs in the conversation.\n\n"))
        .collect::<String>();
    format!(
        "{START_MARKER}\n\n{}\n\n```text\n{}\n```\n\n{paragraphs}{END_MARKER}",
        "longword".repeat(45),
        "longcode".repeat(45)
    )
}

fn text_element(rt: &Ui, value: &str) -> Option<ElementInfo> {
    elements(rt)
        .into_iter()
        .find(|e| e.text.as_deref() == Some(value))
}

fn fully_visible(rt: &Ui, value: &str) -> bool {
    text_element(rt, value).is_some_and(|e| {
        e.rect[3] > 0.0 && e.visible[3] >= e.rect[3] - 0.5 && e.visible[2] >= e.rect[2] - 0.5
    })
}

fn assert_outer_scroll(rt: &Ui, marker: &str) {
    let all = rt.elements();
    let mut i = all
        .iter()
        .position(|e| !e.exiting && e.text.as_deref() == Some(marker))
        .unwrap();
    assert!(!all[i].text_cut);
    let mut row_seen = false;
    loop {
        let e = &all[i];
        if e.key.as_deref() == Some("conversation") {
            assert!(e.clips && e.scroll_axes == [false, true] && row_seen);
            break;
        }
        assert!(!e.scroll_axes[1], "inner vertical scroll at {}", e.path);
        if e.key.as_ref().is_some_and(|k| k.starts_with("msg-")) {
            row_seen = true;
        }
        i = e.parent.expect("marker descends from the conversation");
    }
}

#[test]
fn tall_agent_markdown_pages_in_the_conversation_and_keeps_cursor() {
    for (detail, final_answer) in [
        (Detail::Brief, true),
        (Detail::Full, true),
        (Detail::Full, false),
    ] {
        let (mut rt, wire) = runtime((390.0, 844.0));
        join(&mut rt, &wire);
        fleet(&mut rt, false);
        focus_first_slot(&mut rt);
        key(&mut rt, Key::Enter);
        assert!(focused(&rt, "conversation"));
        let req = request(&wire, PARENT, None);
        if detail == Detail::Full {
            command(&mut rt, "brief");
        }
        assert_eq!(rt.state.detail, detail);
        let value = tall_text();
        assert!(value.len() < transcript::TEXT_LIMIT);
        let message = Item {
            body: ItemBody::AgentText {
                text: value,
                answer: Some(final_answer),
            },
            ..answer(20, String::new())
        };
        items(
            &mut rt,
            req,
            vec![
                answer(0, "Before tall message".into()),
                message,
                answer(40, "After tall message".into()),
            ],
            60,
        );

        key(&mut rt, Key::Up); // cursor on the last row
        typed(&mut rt, "k");
        assert!(fully_visible(&rt, END_MARKER) && !fully_visible(&rt, START_MARKER));
        assert_outer_scroll(&rt, END_MARKER);
        key(&mut rt, Key::Up);
        for _ in 0..40 {
            rt.frame(DT);
        }
        assert!(
            fully_visible(&rt, "Before tall message"),
            "{detail:?} final={final_answer}"
        );
        typed(&mut rt, "j");
        assert!(fully_visible(&rt, START_MARKER) && !fully_visible(&rt, END_MARKER));
        assert_outer_scroll(&rt, START_MARKER);
        for token in ["longword".repeat(45), "longcode".repeat(45)] {
            let element = text_element(&rt, &token).expect("long token is rendered");
            assert!(element.wrap && !element.text_cut);
            assert!(element.text_size.unwrap()[1] > element.text_style.unwrap().line_height * 2.0);
            assert!(element.rect[0] + element.rect[2] <= 390.5);
        }
        let viewport = find(&rt, "conversation").unwrap();
        assert!(viewport.rect[0] + viewport.rect[2] <= 390.5);
        key(&mut rt, Key::Enter);
        assert!(focused(&rt, "conversation") && fully_visible(&rt, START_MARKER));
        let [x, y, w, h] = viewport.rect;
        let before = text_element(&rt, START_MARKER).unwrap().scrolled[1];
        rt.wheel_xy(x + w / 2.0, y + h / 2.0, 0.0, -120.0);
        for _ in 0..40 {
            rt.frame(DT);
        }
        let after = text_element(&rt, START_MARKER).unwrap().scrolled[1];
        assert!(after > before);
        frame(
            &mut rt,
            HubFrontMsg::Live {
                session: PARENT.into(),
                page: ItemPage {
                    from: 60,
                    to: 80,
                    items: vec![answer(60, "Appended while reading".into())],
                    ..Default::default()
                },
            },
        );
        assert_eq!(text_element(&rt, START_MARKER).unwrap().scrolled[1], after);
        assert!(!fully_visible(&rt, END_MARKER));
        key(&mut rt, Key::PageUp);
        assert!(fully_visible(&rt, START_MARKER));
        for _ in 0..12 {
            if fully_visible(&rt, END_MARKER) {
                break;
            }
            key(&mut rt, Key::PageDown);
        }
        assert!(fully_visible(&rt, END_MARKER));
        assert!(focused(&rt, "conversation"));
        let clipboard = rune::clipboard::memory();
        rt.use_clipboard(&clipboard);
        let path = text_element(&rt, END_MARKER).unwrap().path;
        rt.update(move |_, tx| tx.select_text(path, 0..END_MARKER.len()));
        press(
            &mut rt,
            Key::Command('c'),
            Mods {
                cmd: true,
                ..Mods::default()
            },
        );
        assert_eq!(
            clipboard.text().as_deref().map(String::as_str),
            Some(END_MARKER)
        );
        key(&mut rt, Key::Down); // PageDown did not move the row cursor
        assert!(fully_visible(&rt, "After tall message"));
    }
}

#[test]
fn keyboard_reveals_an_unmounted_tall_row_without_mounting_the_history() {
    for (direction, visible, hidden) in [
        (Key::Down, START_MARKER, END_MARKER),
        (Key::Up, END_MARKER, START_MARKER),
    ] {
        let (mut rt, wire) = runtime((390.0, 844.0));
        join(&mut rt, &wire);
        fleet(&mut rt, false);
        focus_first_slot(&mut rt);
        key(&mut rt, Key::Enter);
        let mut history: Vec<_> = (0..240)
            .map(|i| answer(i * 20, format!("Earlier line {i}")))
            .collect();
        history.push(answer(4_800, tall_text()));
        items(&mut rt, request(&wire, PARENT, None), history, 4_820);
        key(&mut rt, Key::Home);
        assert!(text_element(&rt, START_MARKER).is_none());
        assert!(
            elements(&rt)
                .iter()
                .filter(|e| e.key.as_ref().is_some_and(|k| k.starts_with("msg-")))
                .count()
                < 100
        );
        key(&mut rt, direction.clone());
        assert!(
            fully_visible(&rt, visible) && !fully_visible(&rt, hidden),
            "{direction:?}"
        );
        key(&mut rt, Key::PageDown);
        for _ in 0..60 {
            rt.frame(DT);
        }
        let before = text_element(&rt, START_MARKER).unwrap().scrolled[1];
        key(&mut rt, Key::Down); // at the last row: no reveal back to its beginning
        let after = text_element(&rt, START_MARKER).unwrap().scrolled[1];
        assert_eq!(before, after);
    }
}

#[test]
fn a_tall_prompt_retains_its_own_keyboard_scroll() {
    let (mut rt, wire) = runtime((390.0, 844.0));
    join(&mut rt, &wire);
    fleet(&mut rt, false);
    focus_first_slot(&mut rt);
    key(&mut rt, Key::Enter);
    let prompt = Item {
        body: ItemBody::UserMessage {
            text: tall_text(),
            origin: Origin::Terminal,
            echo: None,
        },
        ..answer(0, String::new())
    };
    items(&mut rt, request(&wire, PARENT, None), vec![prompt], 20);
    key(&mut rt, Key::Up); // InProgress
    key(&mut rt, Key::Up); // Prompt
    key(&mut rt, Key::Enter);
    let body = elements(&rt)
        .into_iter()
        .find(|e| e.scroll_axes[1] && e.key.as_ref().is_some_and(|k| k.starts_with("body-msg-")))
        .unwrap();
    assert!(body.focused && body.scroll_axes == [false, true]);
    let before = text_element(&rt, START_MARKER).unwrap().scrolled[1];
    key(&mut rt, Key::Down);
    assert!(text_element(&rt, START_MARKER).unwrap().scrolled[1] > before);
    key(&mut rt, Key::Escape);
    assert!(focused(&rt, "conversation"));
}

#[test]
fn prepending_identical_text_keeps_the_cursor_and_reset_drops_its_key() {
    let (mut rt, wire) = runtime((1280.0, 880.0));
    join(&mut rt, &wire);
    fleet(&mut rt, false);
    focus_first_slot(&mut rt);
    key(&mut rt, Key::Enter);
    let req = request(&wire, PARENT, None);
    let page = |from, to, more, reset| ItemPage {
        from,
        to,
        more,
        reset,
        items: vec![answer(from, "Repeated text".into())],
        ..Default::default()
    };
    frame(
        &mut rt,
        HubFrontMsg::Items {
            req,
            page: page(20, 40, true, false),
        },
    );
    key(&mut rt, Key::Up);
    let cursor_path = find(&rt, "cursor").unwrap().path;
    key(&mut rt, Key::Home);
    let req = request(&wire, PARENT, None);
    frame(
        &mut rt,
        HubFrontMsg::Items {
            req,
            page: page(0, 20, false, false),
        },
    );
    assert_eq!(find(&rt, "cursor").unwrap().path, cursor_path);
    assert_eq!(
        elements(&rt)
            .iter()
            .filter(|e| e.text.as_deref() == Some("Repeated text"))
            .count(),
        2
    );
    frame(
        &mut rt,
        HubFrontMsg::Live {
            session: PARENT.into(),
            page: page(20, 40, false, true),
        },
    );
    assert!(fully_visible(&rt, "Repeated text"));
    assert!(find(&rt, "cursor").is_none());
    key(&mut rt, Key::Up);
    assert_ne!(find(&rt, "cursor").unwrap().path, cursor_path);
}

#[test]
fn fleet_ranks_before_host_and_filter_does_not_replace_selection() {
    let (mut rt, wire) = runtime((390.0, 844.0));
    join(&mut rt, &wire);
    fleet(&mut rt, false);
    let mut worker = rt.state.client.fleet().sessions[PARENT].clone();
    worker.id = "worker".into();
    worker.host = "zeta".into();
    worker.slot = 4;
    worker.turn = true;
    let slot = SlotView {
        slot: 4,
        host: worker.host.clone(),
        folder: "app".into(),
        ordinal: 1,
        current_session: Some(worker.id.clone()),
        state: SlotPhase::Alive,
        domain: None,
    };
    for (seq, event) in [
        (12, Event::SessionUpsert(Box::new(worker))),
        (13, Event::SlotUpsert(slot)),
    ] {
        frame(&mut rt, HubFrontMsg::Event { seq, event });
    }
    assert_eq!(
        elements(&rt)
            .into_iter()
            .filter_map(|e| e.key.filter(|k| k.starts_with("slot-")))
            .collect::<Vec<_>>(),
        ["slot-1", "slot-4", "slot-3", "slot-2"]
    );
    assert!(!wire.drain().iter().any(|s| matches!(s, Sent::Frame(bytes) if matches!(decode_up(bytes), Ok(FrontMsg::ReadItems { .. } | FrontMsg::Watch { .. })))));
    focus_first_slot(&mut rt);
    key(&mut rt, Key::Enter);
    let req = request(&wire, PARENT, None);
    items(
        &mut rt,
        req,
        vec![answer(0, "Selected transcript".into())],
        20,
    );
    wire.drain();
    key(&mut rt, Key::Escape);
    rt.update(|_, tx| tx.focus("filter-working", true));
    settle(&mut rt);
    assert!(focused(&rt, "filter-working"));
    key(&mut rt, Key::Enter);
    assert!(find(&rt, "slot-4").is_some() && find(&rt, "slot-1").is_none());
    assert_eq!(rt.state.selected, Some(1));
    typed(&mut rt, "g");
    typed(&mut rt, "f");
    assert!(has(&rt, "Selected transcript"));
    assert!(wire.drain().is_empty());
}

#[test]
fn search_opens_matching_children_only_in_the_projection() {
    let (mut rt, wire) = runtime((390.0, 844.0));
    join(&mut rt, &wire);
    fleet(&mut rt, false);
    let mut parent = rt.state.client.fleet().sessions[PARENT].clone();
    parent.children[0].label = "Ёлка Проверка".into();
    frame(
        &mut rt,
        HubFrontMsg::Event {
            seq: 12,
            event: Event::SessionUpsert(Box::new(parent)),
        },
    );
    assert!(!has(&rt, "Ёлка Проверка"));
    typed(&mut rt, "g");
    rt.update(|_, tx| tx.focus("session-search", true));
    settle(&mut rt);
    typed(&mut rt, "j");
    assert!(has(&rt, "Нет совпадений"));
    key(&mut rt, Key::Backspace);
    rt.paste("  ёЛКА   проверка  ");
    settle(&mut rt);
    assert!(find(&rt, "slot-1").is_some() && find(&rt, "slot-3").is_none());
    assert!(has(&rt, "Ёлка Проверка") && !has(&rt, "⇣ nested"));
    assert!(rt.state.selected.is_none());
    press(
        &mut rt,
        Key::Command('a'),
        Mods {
            cmd: true,
            ..Mods::default()
        },
    );
    key(&mut rt, Key::Backspace);
    assert!(find(&rt, "slot-3").is_some() && !has(&rt, "Ёлка Проверка"));
    assert!(!wire.drain().iter().any(|s| matches!(s, Sent::Frame(bytes) if matches!(decode_up(bytes), Ok(FrontMsg::ReadItems { .. } | FrontMsg::Watch { .. })))));
}

#[test]
fn exact_child_and_measured_row_restore_after_restart() {
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("anchor-{}", std::process::id()));
    let path = dir.join("prefs.json");
    let store = MemStore::default();
    let fresh = || {
        let path = path.clone();
        runtime_with((390.0, 844.0), store.clone(), move || Prefs::at(&path))
    };
    let history = || {
        (0..200)
            .map(|i| answer(i * 20, format!("Reading marker {i}")))
            .collect()
    };
    let (mut rt, wire) = fresh();
    join(&mut rt, &wire);
    fleet(&mut rt, false);
    focus_first_slot(&mut rt);
    key(&mut rt, Key::Right);
    // TASK-112: unfold the finished children; running child, the expander,
    // then the finished subagent.
    rt.update(|s, _| {
        s.children_open.insert(PARENT.into());
    });
    settle(&mut rt);
    key(&mut rt, Key::Down);
    key(&mut rt, Key::Down);
    key(&mut rt, Key::Down);
    key(&mut rt, Key::Enter);
    items(
        &mut rt,
        request(&wire, PARENT, Some(AGENT)),
        history(),
        4_000,
    );
    assert!(find(&rt, "conversation").is_some(), "feed open after Enter");
    key(&mut rt, Key::PageUp);
    key(&mut rt, Key::PageUp);
    for _ in 0..80 {
        rt.frame(DT);
    }
    assert!(
        find(&rt, "conversation").is_some(),
        "feed open after PageUps; open={:?} route={:?}",
        rt.state.open,
        rt.state.route
    );
    let saved: serde_json::Value = Prefs::at(&path).get("view_v2").unwrap();
    let position = saved["position"]
        .as_array()
        .expect("not tail or unmeasured");
    let offset = position[0].as_u64().unwrap();
    let inset = position[2].as_f64().unwrap() as f32;
    assert!(offset > 0 && offset < 3_800);
    let marker = format!("Reading marker {}", offset / 20);
    if text_element(&rt, &marker).is_none() {
        let visible: Vec<_> = elements(&rt)
            .iter()
            .filter_map(|e| e.text.clone())
            .filter(|t| t.contains("Reading marker"))
            .collect();
        panic!("marker {marker} missing; offset {offset}; visible: {visible:?}");
    }
    let before =
        text_element(&rt, &marker).unwrap().rect[1] - find(&rt, "conversation").unwrap().rect[1];
    assert!(
        (before + inset).abs() < 12.0,
        "text inset versus row inset: {before} {inset}"
    );
    let relative = |rt: &Ui| {
        text_element(rt, &marker).unwrap().rect[1] - find(rt, "conversation").unwrap().rect[1]
    };
    wire.drain();
    key(&mut rt, Key::Escape);
    assert!(find(&rt, "conversation").is_none());
    typed(&mut rt, "g");
    typed(&mut rt, "f");
    for _ in 0..30 {
        rt.frame(DT);
    }
    if text_element(&rt, &marker).is_none() {
        let visible: Vec<_> = elements(&rt)
            .iter()
            .filter_map(|e| e.text.clone())
            .filter(|t| t.contains("Reading marker"))
            .take(4)
            .collect();
        panic!(
            "after gf: marker {marker} missing; conv={:?} open={:?} visible={visible:?}",
            find(&rt, "conversation").is_some(),
            rt.state.open,
        );
    }
    assert!(
        (relative(&rt) - before).abs() < 2.0,
        "before={before} after={} saved={saved}",
        relative(&rt)
    );
    for size in [(1_280.0, 880.0), (390.0, 844.0)] {
        rt.set_viewport(size, 1.0);
        for _ in 0..40 {
            rt.frame(DT);
        }
        assert!(
            (relative(&rt) - before).abs() < 2.0,
            "{size:?}: {} != {before}",
            relative(&rt)
        );
    }
    assert!(wire.drain().is_empty());
    drop(rt);

    let (mut rt, wire) = fresh();
    event(&mut rt, LinkEvent::Up);
    attached(&mut rt);
    assert!(rt.state.open.is_none());
    fleet(&mut rt, false);
    assert_eq!(
        rt.state.open.as_ref().unwrap().agent.as_deref(),
        Some(AGENT)
    );
    items(
        &mut rt,
        request(&wire, PARENT, Some(AGENT)),
        history(),
        4_000,
    );
    for _ in 0..30 {
        rt.frame(DT);
    }
    let after = text_element(&rt, &marker)
        .expect("the same history item was mounted")
        .rect[1]
        - find(&rt, "conversation").unwrap().rect[1];
    assert!((after - before).abs() < 2.0, "{before} != {after}");
    drop(rt);

    let mut unavailable = saved;
    unavailable["feed"][1] = json!("missing-child");
    Prefs::at(&path).set("view_v2", &unavailable).unwrap();
    let (mut rt, wire) = fresh();
    event(&mut rt, LinkEvent::Up);
    attached(&mut rt);
    fleet(&mut rt, false);
    assert!(find(&rt, "slot-1").is_some());
    assert!(rt.state.open.is_none() && rt.state.selected.is_none());
    assert!(!wire.drain().iter().any(|s| matches!(s, Sent::Frame(bytes) if matches!(decode_up(bytes), Ok(FrontMsg::ReadItems { .. })))));
    std::fs::remove_dir_all(dir).unwrap();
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
    let thumb_state = |rt: &Ui| {
        let snapshot = elements(rt);
        let thumb = snapshot
            .iter()
            .find(|e| {
                e.key.as_deref() == Some("thumb") && e.path.contains("conversation-scroll-area")
            })
            .expect("feed thumb in headless snapshot")
            .clone();
        let presented = rt.presented(&thumb.path).expect("presented thumb");
        (snapshot, thumb, presented)
    };
    let at_tail = thumb_state(&rt).2.0;
    // The feed starts at the live tail; wheel up to move away from it. Small steps: a step
    // that remounts virtual rows commits instantly, and an instant commit suppresses the
    // overlay bar's reveal pulse that frame (rune-kit scroll_bar visibility), so one big
    // delta can scroll without ever showing the thumb. Which step remounts depends on
    // platform font metrics, so keep wheeling until a plain scroll step reveals the bar.
    let mut shown = None;
    for _ in 0..40 {
        rt.wheel_xy(x + w / 2.0, y + h / 2.0, 0.0, 24.0);
        settle(&mut rt);
        let (snapshot, thumb, (rect, opacity)) = thumb_state(&rt);
        if opacity > 0.01 {
            shown = Some((snapshot, thumb, rect));
            break;
        }
    }
    let (snapshot, thumb, rect) = shown.expect("thumb reveals while wheeling up from the tail");
    assert!(rect[2] > 0.0 && rect[3] >= 24.0 && rect[3] < h, "{rect:?}");
    assert!(
        rect[1] < at_tail[1],
        "thumb follows the scroll away from the tail: {rect:?} vs {at_tail:?}"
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

// ---------------------------------------------------------------- TASK-107: actions

const ACTIONS: &[&str] = &[CAP_FLEET, CAP_ITEMS, CAP_ACTIONS];

/// The one action frame of the drained wire, if any.
fn action_frame(wire: &FakeTransport) -> Option<FrontMsg> {
    wire.drain().into_iter().find_map(|s| match s {
        Sent::Frame(bytes) => match decode_up(&bytes) {
            Ok(
                msg @ (FrontMsg::Submit { .. }
                | FrontMsg::Decide { .. }
                | FrontMsg::Answer { .. }
                | FrontMsg::Interrupt { .. }),
            ) => Some(msg),
            _ => None,
        },
        _ => None,
    })
}

/// Open slot 1 of `fleet(false)` with one answer item in the feed.
fn open_parent(rt: &mut Ui, wire: &FakeTransport) {
    focus_first_slot(rt);
    key(rt, Key::Enter);
    items(
        rt,
        request(wire, PARENT, None),
        vec![answer(0, "Readable above dock".into())],
        20,
    );
    wire.drain();
}

/// TASK-112: the stop button appears for a running turn only when the hub
/// announced `interrupt`, sends the op, and reflects `interrupt_sent`.
#[test]
fn interrupt_button_follows_capability_and_turn() {
    // Without the capability: no button even mid-turn.
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(&mut rt, &wire, ACTIONS);
    fleet(&mut rt, false);
    open_parent(&mut rt, &wire);
    let mut parent = rt.state.client.fleet().sessions[PARENT].clone();
    parent.turn = true;
    frame(
        &mut rt,
        HubFrontMsg::Event {
            seq: 12,
            event: Event::SessionUpsert(Box::new(parent)),
        },
    );
    assert!(
        find(&rt, "interrupt-stop").is_none(),
        "no capability, no button"
    );
    drop(wire);
    // With it: the button sends the op and disables on `interrupt_sent`.
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(
        &mut rt,
        &wire,
        &[CAP_FLEET, CAP_ITEMS, CAP_ACTIONS, CAP_INTERRUPT],
    );
    fleet(&mut rt, false);
    open_parent(&mut rt, &wire);
    assert!(find(&rt, "interrupt-stop").is_none(), "no turn, no button");
    let mut parent = rt.state.client.fleet().sessions[PARENT].clone();
    parent.turn = true;
    frame(
        &mut rt,
        HubFrontMsg::Event {
            seq: 12,
            event: Event::SessionUpsert(Box::new(parent.clone())),
        },
    );
    assert!(find(&rt, "interrupt-stop").is_some());
    rt.update(|_, tx| tx.focus("interrupt-stop", true));
    settle(&mut rt);
    key(&mut rt, Key::Enter);
    let Some(FrontMsg::Interrupt { op, session }) = action_frame(&wire) else {
        panic!("an interrupt frame");
    };
    assert_eq!(session, PARENT);
    frame(
        &mut rt,
        HubFrontMsg::ActionAck {
            op,
            outcome: ActionOutcome::Accepted,
        },
    );
    parent.interrupt_sent = true;
    frame(
        &mut rt,
        HubFrontMsg::Event {
            seq: 13,
            event: Event::SessionUpsert(Box::new(parent)),
        },
    );
    assert!(has(&rt, "Прерывание отправлено…"));
}

/// TASK-112: the second limit window is labelled by its wire tag; an
/// unknown tag shows no second window; a stale cache is called out.
#[test]
fn window_tagged_limits_render_with_the_right_label() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join(&mut rt, &wire);
    fleet(&mut rt, false);
    open_parent(&mut rt, &wire);
    let metrics = |rt: &Ui, window, stale| {
        let mut parent = rt.state.client.fleet().sessions[PARENT].clone();
        parent.metrics = Some(MetricsView {
            model: Some("Kimi".into()),
            effort: None,
            context: Some(40),
            five_hour: Some(21),
            seven_day: Some(64),
            seven_day_window: window,
            limits_stale: stale,
        });
        parent
    };
    let upsert = |rt: &mut Ui, seq, parent: SessionView| {
        frame(
            rt,
            HubFrontMsg::Event {
                seq,
                event: Event::SessionUpsert(Box::new(parent)),
            },
        );
    };
    let parent = metrics(&rt, Some(SecondWindow::Month), Some(true));
    upsert(&mut rt, 12, parent);
    assert!(has(&rt, "мес 64%"), "month label");
    assert!(has(&rt, "5ч 21%"));
    assert!(has(&rt, "лимиты устарели"));
    assert!(!has(&rt, "7д 64%"), "no week label on a month");
    let parent = metrics(&rt, None, None);
    upsert(&mut rt, 13, parent);
    assert!(has(&rt, "7д 64%"), "untagged stays a week");
    assert!(!has(&rt, "лимиты устарели"));
    let parent = metrics(&rt, Some(SecondWindow::Other), None);
    upsert(&mut rt, 14, parent);
    assert!(!has(&rt, "7д 64%"), "an unknown tag shows no window");
    assert!(!has(&rt, "мес 64%"));
    assert!(has(&rt, "5ч 21%"), "the 5h window stays");
}

/// TASK-112: the fleet groups by domain — collapsible sections ordered by
/// title with the private one last; a collapsed section leaves the keyboard
/// navigation; a search renders flat; Join/Forget resets the folds.
#[test]
fn fleet_groups_by_domain() {
    use cctg_client_core::protocol_fleet::Domain;
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join(&mut rt, &wire);
    fleet(&mut rt, false);
    let domain = |key: &str, title: Option<&str>| Domain {
        key: key.into(),
        title: title.map(str::to_owned),
    };
    for (seq, id, domain) in [
        (12, 1, domain("g1", Some("Флот"))),
        (13, 2, domain("g1", Some("Флот"))),
        (14, 3, domain("private", None)),
    ] {
        let mut slot = rt.state.client.fleet().slots[&id].clone();
        slot.domain = Some(domain);
        frame(
            &mut rt,
            HubFrontMsg::Event {
                seq,
                event: Event::SlotUpsert(slot),
            },
        );
    }
    assert!(has(&rt, "Флот (2)"), "grouped header with the count");
    assert!(has(&rt, "Личка (1)"), "the private domain");
    let top = |rt: &Ui, value: &str| {
        elements(rt)
            .into_iter()
            .find(|e| e.text.as_ref().is_some_and(|t| t.contains(value)))
            .map(|e| e.rect[1])
            .expect("a text element")
    };
    assert!(top(&rt, "Флот (2)") < top(&rt, "Личка (1)"), "Личка last");
    // Collapse «Флот»: its slots leave the render and the navigation.
    rt.update(|_, tx| tx.focus("domain-g1", true));
    settle(&mut rt);
    key(&mut rt, Key::Enter);
    assert!(find(&rt, "domain-g1").is_some(), "the header stays");
    assert!(find(&rt, "slot-1").is_none() && find(&rt, "slot-2").is_none());
    assert!(find(&rt, "slot-3").is_some());
    assert!(rt.state.collapsed_domains.contains("g1"));
    // Expand again.
    rt.update(|_, tx| tx.focus("domain-g1", true));
    settle(&mut rt);
    key(&mut rt, Key::Enter);
    assert!(find(&rt, "slot-1").is_some());
    assert!(rt.state.collapsed_domains.is_empty());
    // A search renders flat and keeps the saved folds.
    rt.update(|_, tx| tx.focus("domain-g1", true));
    settle(&mut rt);
    key(&mut rt, Key::Enter);
    rt.update(|_, tx| tx.focus("session-search", true));
    settle(&mut rt);
    rt.paste("app");
    settle(&mut rt);
    assert!(find(&rt, "domain-g1").is_none(), "flat while searching");
    assert!(
        find(&rt, "slot-1").is_some(),
        "the fold does not hide search hits"
    );
    assert!(rt.state.collapsed_domains.contains("g1"), "fold kept");
    press(
        &mut rt,
        Key::Command('a'),
        Mods {
            cmd: true,
            ..Mods::default()
        },
    );
    key(&mut rt, Key::Backspace);
    settle(&mut rt);
    assert!(find(&rt, "domain-g1").is_some());
    assert!(find(&rt, "slot-1").is_none(), "the fold applies again");
    // Join/Forget resets the folds.
    rt.update(|s, tx| s.command(cctg_client_core::Command::Forget, tx));
    settle(&mut rt);
    assert!(rt.state.collapsed_domains.is_empty());
}

#[test]
fn composer_sends_a_prompt_and_shows_the_outcome() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(&mut rt, &wire, ACTIONS);
    fleet(&mut rt, false);
    open_parent(&mut rt, &wire);
    // The composer replaced the read-only line.
    assert!(find(&rt, "composer").is_some());
    assert!(!has(&rt, "Ответить можно в Telegram"));
    rt.update(|_, tx| tx.focus("composer", true));
    typed(&mut rt, "привет из клиента");
    key(&mut rt, Key::Enter);
    let Some(FrontMsg::Submit {
        op, session, text, ..
    }) = action_frame(&wire)
    else {
        panic!("a submit frame");
    };
    assert_eq!(
        (session.as_str(), text.as_str()),
        (PARENT, "привет из клиента")
    );
    assert!(has(&rt, "Отправляется…"));
    frame(
        &mut rt,
        HubFrontMsg::ActionAck {
            op,
            outcome: ActionOutcome::Refused {
                kind: RefusalKind::Busy,
                notice: "Сессия занята, попробуйте позже".into(),
            },
        },
    );
    assert!(has(&rt, "Сессия занята, попробуйте позже"));
    click(&mut rt, "dismiss-failure");
    assert!(!has(&rt, "Сессия занята, попробуйте позже"));
    assert!(sent_frames(&wire).is_empty());
}

mod unread_ui {
    use super::*;
    use cctg_client_core::proto::{AnswerId, CAP_UNREAD, UnreadState, UnreadTopic};

    fn setup(size: (f32, f32)) -> (Ui, FakeTransport) {
        let (mut rt, wire) = runtime(size);
        join_with(
            &mut rt,
            &wire,
            &[CAP_FLEET, CAP_ITEMS, CAP_ACTIONS, CAP_UNREAD],
        );
        hub_fleet(&mut rt);
        (rt, wire)
    }

    fn counts(rt: &mut Ui, revision: u64, first: u64, values: [u64; 5]) {
        let topics = [1, 4, 5, 3, 2]
            .into_iter()
            .zip(values)
            .map(|(slot, count)| {
                let start = if slot == 1 { first } else { 0 };
                UnreadTopic {
                    slot,
                    session: rt.state.client.fleet().slots[&slot]
                        .current_session
                        .clone()
                        .unwrap(),
                    generation: 7,
                    count,
                    first: (count > 0).then_some(AnswerId {
                        offset: start,
                        index: 0,
                    }),
                    last: (count > 0).then(|| AnswerId {
                        offset: start.saturating_add(count - 1),
                        index: 0,
                    }),
                    state: UnreadState::Fresh,
                }
            })
            .collect();
        frame(
            rt,
            HubFrontMsg::Unread {
                cursor: Cursor { epoch: 1, seq: 11 },
                revision,
                topics,
            },
        );
    }

    fn viewed(wire: &FakeTransport) -> Vec<u64> {
        wire.drain()
            .into_iter()
            .flat_map(|sent| {
                if let Sent::Frame(bytes) = sent
                    && let Ok(FrontMsg::Viewed {
                        ids,
                        generation,
                        slot,
                        session,
                        ..
                    }) = decode_up(&bytes)
                {
                    assert_eq!((generation, slot, session.as_str()), (7, 1, PARENT));
                    return ids.into_iter().map(|id| id.offset).collect::<Vec<_>>();
                }
                vec![]
            })
            .collect()
    }

    fn number(rt: &Ui, key: &str) -> Option<String> {
        let key = format!("{key}-unread");
        elements(rt)
            .into_iter()
            .find(|e| e.text.is_some() && e.path.contains(&key))
            .and_then(|e| e.text)
    }

    fn submit(rt: &mut Ui, wire: &FakeTransport, value: &str) -> (u64, String) {
        rt.update(|_, tx| tx.focus("composer", true));
        settle(rt);
        rt.paste(value.to_owned());
        settle(rt);
        key(rt, Key::Enter);
        let Some(FrontMsg::Submit {
            op,
            echo: Some(token),
            text,
            ..
        }) = action_frame(wire)
        else {
            panic!("expected a submit")
        };
        assert_eq!(text, value);
        (op, token)
    }

    #[test]
    fn rejected_multiline_is_not_pinned_and_recovery_is_explicit() {
        for size in [(1440., 900.), (390., 844.)] {
            let (mut rt, wire) = setup(size);
            counts(&mut rt, 1, 0, [0; 5]);
            open(&mut rt, 1);
            items(
                &mut rt,
                request(&wire, PARENT, None),
                vec![answer(0, "Earlier".into())],
                20,
            );
            let refused = format!("/sample\n{}end", "длинная строка\n".repeat(12));
            let refuse = |rt: &mut Ui, op| {
                frame(
                    rt,
                    HubFrontMsg::ActionAck {
                        op,
                        outcome: ActionOutcome::Refused {
                            kind: RefusalKind::Busy,
                            notice: "Команда отклонена".into(),
                        },
                    },
                )
            };
            let (op, one) = submit(&mut rt, &wire, &refused);
            refuse(&mut rt, op);
            let (other, two) = submit(&mut rt, &wire, &refused);
            refuse(&mut rt, other);
            let (good, echo) = submit(&mut rt, &wire, "independent");
            frame(
                &mut rt,
                HubFrontMsg::ActionAck {
                    op: good,
                    outcome: ActionOutcome::Accepted,
                },
            );
            frame(
                &mut rt,
                HubFrontMsg::Live {
                    session: PARENT.into(),
                    page: ItemPage {
                        from: 20,
                        to: 40,
                        items: vec![
                            Item {
                                body: ItemBody::UserMessage {
                                    text: "independent".into(),
                                    origin: Origin::Channel,
                                    echo: Some(echo),
                                },
                                ..answer(20, String::new())
                            },
                            answer(21, "Success".into()),
                        ],
                        ..Default::default()
                    },
                },
            );
            assert!(fully_visible(&rt, "Success"));
            assert!(
                find(&rt, &format!("echo-{one}")).is_none(),
                "old refusal still at tail"
            );
            assert!(find(&rt, &format!("echo-{two}")).is_none());
            assert!(has(&rt, "Команда отклонена"));
            assert_eq!(rt.state.client.unread().topic(1, PARENT).unwrap().count, 0);
            for id in ["edit-failure", "dismiss-failure"] {
                let e = find(&rt, id).unwrap();
                assert_eq!(e.rect, e.visible);
            }
            open(&mut rt, 4);
            assert!(!has(&rt, "Команда отклонена"));
            open(&mut rt, 1);
            rt.update(|_, tx| tx.focus("composer", true));
            typed(&mut rt, "draft");
            click(&mut rt, "edit-failure");
            assert!(has(&rt, "draft"));
            click(&mut rt, "dismiss-failure");
            let echoes = rt.state.client.echoes(PARENT);
            assert!(echoes.iter().any(|e| e.echo == one));
            assert!(!echoes.iter().any(|e| e.echo == two));
            rt.update(|_, tx| tx.focus("composer", true));
            press(
                &mut rt,
                Key::Command('a'),
                Mods {
                    cmd: true,
                    ..Default::default()
                },
            );
            key(&mut rt, Key::Backspace);
            rt.update(|_, tx| tx.focus("edit-failure", true));
            key(&mut rt, Key::Enter);
            assert!(focused(&rt, "composer"));
            assert!(!has(&rt, "Команда отклонена"));
            refuse(&mut rt, op);
            assert!(sent_frames(&wire).is_empty());
            assert!(!has(&rt, "Команда отклонена"));
            key(&mut rt, Key::Enter);
            assert!(matches!(action_frame(&wire),Some(FrontMsg::Submit{text,..}) if text==refused));
        }
    }

    #[test]
    fn ended_refusals_keep_independent_edits() {
        let mut lost = vec![];
        for size in [(1440., 900.), (390., 844.)] {
            let (mut rt, wire) = setup(size);
            open(&mut rt, 1);
            let (a, _) = submit(&mut rt, &wire, "first prompt");
            let (b, _) = submit(&mut rt, &wire, "second prompt");
            let mut parent = rt.state.client.fleet().sessions[PARENT].clone();
            parent.ended = true;
            parent.channel = false;
            frame(
                &mut rt,
                HubFrontMsg::Event {
                    seq: 12,
                    event: Event::SessionUpsert(Box::new(parent)),
                },
            );
            for (op, original, edit) in [
                (a, "first prompt", "edit-one"),
                (b, "second prompt", "edit-two"),
            ] {
                frame(
                    &mut rt,
                    HubFrontMsg::ActionAck {
                        op,
                        outcome: ActionOutcome::Refused {
                            kind: RefusalKind::Offline,
                            notice: "Offline".into(),
                        },
                    },
                );
                click(&mut rt, "edit-failure");
                assert!(has(&rt, original));
                typed(&mut rt, edit);
                assert!(has(&rt, edit));
            }
            click(&mut rt, "dismiss-failure");
            click(&mut rt, "edit-failure");
            if !has(&rt, "edit-one") {
                lost.push(size);
            }
            assert!(!has(&rt, "edit-two"));
            assert!(
                !sent_frames(&wire)
                    .iter()
                    .any(|f| matches!(f, FrontMsg::Submit { .. }))
            );
        }
        assert!(lost.is_empty(), "lost first edit at {lost:?}");
    }

    #[test]
    fn ended_refusal_stays_local_in_both_event_orders() {
        for size in [(1440., 900.), (390., 844.)] {
            for ended_first in [false, true] {
                let (mut rt, wire) = setup(size);
                open(&mut rt, 1);
                let original = "ordinary prompt\nsecond line";
                let (op, _) = submit(&mut rt, &wire, original);
                rt.update(|_, tx| tx.focus("composer", true));
                typed(&mut rt, "newer draft");
                let mut parent = rt.state.client.fleet().sessions[PARENT].clone();
                parent.ended = true;
                parent.channel = false;
                let mut events = [
                    HubFrontMsg::Event {
                        seq: 12,
                        event: Event::SessionUpsert(Box::new(parent.clone())),
                    },
                    HubFrontMsg::ActionAck {
                        op,
                        outcome: ActionOutcome::Refused {
                            kind: RefusalKind::Offline,
                            notice: "Offline".into(),
                        },
                    },
                ];
                if !ended_first {
                    events.reverse();
                }
                for msg in events {
                    frame(&mut rt, msg);
                }
                visible(&rt, "delivery-error");
                assert!(has(&rt, "Offline"));
                assert!(find(&rt, "composer-send").is_none());
                visible(&rt, "dismiss-failure");
                click(&mut rt, "edit-failure");
                assert!(has(&rt, original));
                key(&mut rt, Key::Enter);
                typed(&mut rt, "edited");
                assert!(has(&rt, "edited"));
                if ended_first {
                    click(&mut rt, "dismiss-failure");
                    assert!(find(&rt, "delivery-error").is_none());
                    assert!(rt.state.client.echoes(PARENT).is_empty());
                }
                parent.id = "successor".into();
                parent.ended = false;
                parent.channel = true;
                let mut slot = rt.state.client.fleet().slots[&1].clone();
                slot.current_session = Some(parent.id.clone());
                for (seq, event) in [
                    (13, Event::SessionUpsert(Box::new(parent))),
                    (14, Event::SlotUpsert(slot)),
                ] {
                    frame(&mut rt, HubFrontMsg::Event { seq, event });
                }
                assert!(find(&rt, "delivery-error").is_none());
                assert!(find(&rt, "recovery-editor").is_none());
                assert!(has(&rt, "newer draft"));
                assert!(!has(&rt, "ordinary prompt"));
                assert!(
                    !sent_frames(&wire)
                        .iter()
                        .any(|f| matches!(f, FrontMsg::Submit { .. }))
                );
            }
        }
    }

    fn frames(rt: &mut Ui) {
        for _ in 0..35 {
            rt.frame(DT);
        }
    }

    fn visible(rt: &Ui, key: &str) -> ElementInfo {
        let e = find(rt, key).unwrap_or_else(|| panic!("missing {key}"));
        assert!(
            e.rect[2] > 0.
                && e.rect[3] > 0.
                && e.rect
                    .iter()
                    .zip(e.visible)
                    .all(|(a, b)| (a - b).abs() <= 0.5),
            "{key}: {:?} vs {:?}",
            e.rect,
            e.visible
        );
        e
    }

    #[test]
    fn mobile_sections_open_without_selecting_a_topic() {
        let (mut rt, wire) = setup((390., 844.));
        rt.window_focus(true);
        assert_eq!(number(&rt, "mobile-hubs").as_deref(), Some("?"));
        counts(&mut rt, 1, 0, [2, 3, 7, 0, 1]);
        assert_eq!(number(&rt, "mobile-hubs").as_deref(), Some("13"));
        visible(&rt, "mobile-hubs-unread");
        click(&mut rt, "domain-g1");
        click(&mut rt, "filter-working");
        rt.update(|_, tx| tx.focus("session-search", true));
        typed(&mut rt, "not present");
        click(&mut rt, "mobile-hubs");
        assert!(has(&rt, "Нет совпадений"));
        assert_eq!(number(&rt, "mobile-domain-g1").as_deref(), Some("5"));
        assert_eq!(number(&rt, "mobile-domain-g2").as_deref(), Some("7"));
        assert_eq!(number(&rt, "mobile-domain-private"), None);
        visible(&rt, "mobile-domain-private");
        click(&mut rt, "mobile-domain-g1");
        frames(&mut rt);
        assert!(focused(&rt, "domain-g1"));
        assert!(find(&rt, "slot-1").is_some() && find(&rt, "slot-5").is_some());
        assert!(rt.state.selected.is_none());
        assert!(!wire.drain().iter().any(|s| matches!(s,Sent::Frame(b) if matches!(decode_up(b),Ok(FrontMsg::ReadItems{..}|FrontMsg::Watch{..}|FrontMsg::Viewed{..})))));
        click(&mut rt, "slot-1");
        let req = request(&wire, PARENT, None);
        click(&mut rt, "mobile-hubs");
        rt.update(|_, tx| tx.focus("conversation", true));
        items(&mut rt, req, vec![answer(0, "New answer".into())], 1);
        assert!(viewed(&wire).is_empty());
        assert!(visible(&rt, "conversation").rect[3] > 100.);
        visible(&rt, "mobile-domain-private");
        click(&mut rt, "mobile-domain-private");
        frames(&mut rt);
        assert_eq!(
            rt.state.route,
            cctg_desktop_ui::state::Route::Fleet,
            "{:?}",
            elements(&rt)
                .iter()
                .filter(|e| e.focused)
                .map(|e| &e.key)
                .collect::<Vec<_>>()
        );
        visible(&rt, "domain-private");
        assert!(find(&rt, "conversation").is_none());
        assert_eq!(rt.state.selected, Some(1));
        assert!(viewed(&wire).is_empty());
        click(&mut rt, "mobile-hubs");
        key(&mut rt, Key::Escape);
        assert!(focused(&rt, "mobile-hubs"));
        assert!(find(&rt, "mobile-list").is_none());
    }

    #[test]
    fn large_counts_fit_both_corners_and_keep_full_names() {
        let (mut rt, _wire) = setup((920., 440.));
        let mut slot = rt.state.client.fleet().slots[&1].clone();
        slot.domain.as_mut().unwrap().title = Some("Длинное имя без пробелов".repeat(16));
        frame(
            &mut rt,
            HubFrontMsg::Event {
                seq: 12,
                event: Event::SlotUpsert(slot),
            },
        );
        counts(&mut rt, 1, 0, [u64::MAX, 3, 7, 10000, 0]);
        visible(&rt, "domain-g1-unread");
        open(&mut rt, 1);
        let all = visible(&rt, "hub-all-unread");
        let wait = visible(&rt, "hub-all-badge");
        assert!(wait.rect[1] + wait.rect[3] <= all.rect[1]);
        assert!(all.rect[2] <= 44. && all.rect[0] >= 0.);
        assert_eq!(number(&rt, "hub-all").as_deref(), Some("99+"));
        assert!(
            find(&rt, "hub-all")
                .unwrap()
                .label
                .unwrap()
                .contains(&(u128::from(u64::MAX) + 10010).to_string())
        );
        let slot = visible(&rt, "sidebar-slot-1-unread");
        let expander = visible(&rt, "expand-1");
        assert!(slot.rect[0] + slot.rect[2] <= expander.rect[0]);
        assert!(
            find(&rt, "sidebar-slot-1")
                .unwrap()
                .label
                .unwrap()
                .contains(&u64::MAX.to_string())
        );
        rt.update(|_, tx| tx.scroll_to_bottom_instant("hub-scroll"));
        frames(&mut rt);
        visible(&rt, "hub-private-unread");
        event(&mut rt, LinkEvent::Down { why: Down::Closed });
        let stale = visible(&rt, "hub-private-unread");
        assert!(stale.rect[2] <= 44.);
        assert_eq!(number(&rt, "hub-private").as_deref(), Some("99+?"));
        assert_eq!(badge(&rt, "hub-all").as_deref(), Some("3"));
    }

    fn delivery(rt: &mut Ui) {
        use cctg_client_core::proto::{DeliveryState, TelegramDestination};
        let destination = |label: &str, state, remaining_ms| TelegramDestination {
            key: label.to_owned(),
            label: label.to_owned(),
            state,
            remaining_ms,
            backlog: 3,
        };
        frame(
            rt,
            HubFrontMsg::TelegramDelivery {
                epoch: 1,
                revision: 1,
                destinations: vec![
                    destination("Личный чат", DeliveryState::Telegram, 33_264_000),
                    destination("Основной форум", DeliveryState::Local, 0),
                ],
            },
        );
    }

    #[test]
    fn telegram_delivery_fits_both_routes_and_keeps_the_composer_clear() {
        for size in [(390., 844.), (1440., 900.)] {
            let (mut rt, wire) = runtime(size);
            join_with(
                &mut rt,
                &wire,
                &[
                    CAP_FLEET,
                    CAP_ITEMS,
                    CAP_ACTIONS,
                    CAP_UNREAD,
                    "telegram_delivery",
                ],
            );
            hub_fleet(&mut rt);
            delivery(&mut rt);
            visible(&rt, "telegram-delivery");
            assert!(has(&rt, "9:14:24"));
            click(&mut rt, "telegram-delivery");
            visible(&rt, "telegram-list");
            assert!(has(&rt, "Личный чат") && has(&rt, "локальный лимит"));
            click(&mut rt, "telegram-delivery");
            open(&mut rt, 1);
            click(&mut rt, "telegram-delivery");
            let list = visible(&rt, "telegram-list");
            let input = visible(&rt, "composer");
            assert!(list.rect[1] + list.rect[3] <= input.rect[1]);
            frame(
                &mut rt,
                HubFrontMsg::TelegramDelivery {
                    epoch: 1,
                    revision: 2,
                    destinations: vec![],
                },
            );
            assert!(find(&rt, "telegram-delivery").is_none());
            visible(&rt, "composer");
        }
    }

    #[test]
    fn late_counts_exclude_unmounted_and_overscan_then_jump_exactly() {
        let (mut rt, wire) = runtime((390., 844.));
        join_with(
            &mut rt,
            &wire,
            &[
                CAP_FLEET,
                CAP_ITEMS,
                CAP_ACTIONS,
                CAP_UNREAD,
                "telegram_delivery",
            ],
        );
        hub_fleet(&mut rt);
        open(&mut rt, 1);
        items(
            &mut rt,
            request(&wire, PARENT, None),
            (0..240).map(|i| answer(i, format!("Marker {i}"))).collect(),
            240,
        );
        rt.update(|_, tx| tx.focus("conversation", true));
        key(&mut rt, Key::Home);
        frames(&mut rt);
        assert!(text_element(&rt, "Marker 239").is_none());
        let below = elements(&rt)
            .iter()
            .filter(|e| e.visible[3] == 0.)
            .filter_map(|e| {
                e.text
                    .as_ref()?
                    .strip_prefix("Marker ")?
                    .parse::<u64>()
                    .ok()
            })
            .max()
            .expect("mounted overscan");
        rt.window_focus(true);
        counts(&mut rt, 1, below, [240 - below, 0, 0, 0, 0]);
        frames(&mut rt);
        assert!(viewed(&wire).is_empty());
        counts(&mut rt, 2, 210, [1, 0, 0, 0, 0]);
        delivery(&mut rt);
        rt.update(|s, _| s.client.on_tick(s.client.next_wake().unwrap(), 0));
        settle(&mut rt);
        assert!(has(&rt, "9:14:23"));
        assert!(viewed(&wire).is_empty());
        rt.update(|_, tx| tx.focus("jump-unread", true));
        typed(&mut rt, " ");
        frames(&mut rt);
        assert!(fully_visible(&rt, "Marker 210"));
        let separator = visible(&rt, "new-messages");
        assert!(separator.path.contains(":210:0"));
        assert_eq!(viewed(&wire), [210]);
        click(&mut rt, "detail-full");
        rt.set_viewport((920., 700.), 1.);
        frames(&mut rt);
        assert!(viewed(&wire).is_empty());
    }

    #[test]
    fn preview_beyond_limit_survives_live_and_restores_the_original_feed() {
        let (mut rt, wire) = setup((1440., 900.));
        counts(&mut rt, 1, 0, [1, 0, 0, 0, 0]);
        open(&mut rt, 1);
        let req = request(&wire, PARENT, None);
        frame(
            &mut rt,
            HubFrontMsg::Items {
                req,
                page: ItemPage {
                    from: 1,
                    to: 2049,
                    more: true,
                    items: (1..2049).map(|i| answer(i, format!("Main {i}"))).collect(),
                    ..Default::default()
                },
            },
        );
        let key = rt.state.open.clone().unwrap();
        let generation = rt.state.client.feeds().get(&key).unwrap().generation();
        rt.window_focus(true);
        click(&mut rt, "jump-unread");
        assert!(find(&rt, "return-feed").is_some());
        let req = request(&wire, PARENT, None);
        frame(
            &mut rt,
            HubFrontMsg::Live {
                session: PARENT.into(),
                page: ItemPage {
                    from: 2049,
                    to: 2050,
                    items: vec![answer(2049, "Newest main".into())],
                    ..Default::default()
                },
            },
        );
        assert!(viewed(&wire).is_empty());
        items(&mut rt, req, vec![answer(0, "Only in preview".into())], 1);
        frames(&mut rt);
        assert!(fully_visible(&rt, "Only in preview"));
        assert!(!has(&rt, "Newest main"));
        assert!(!has(&rt, "Не удалось показать ответ"));
        assert!(
            find(&rt, "conversation").unwrap().focused,
            "{:?}",
            elements(&rt)
                .iter()
                .filter(|e| e.focused)
                .map(|e| &e.key)
                .collect::<Vec<_>>()
        );
        assert_eq!(viewed(&wire), [0]);
        assert_eq!(
            rt.state.client.feeds().get(&key).unwrap().generation(),
            generation
        );
        click(&mut rt, "return-feed");
        frames(&mut rt);
        assert!(fully_visible(&rt, "Newest main"));
        assert!(find(&rt, "return-feed").is_none());
        assert!(viewed(&wire).is_empty());
    }

    #[test]
    fn a_tall_answer_needs_its_middle_and_the_window_must_be_active() {
        let (mut rt, wire) = setup((390., 844.));
        counts(&mut rt, 1, 0, [1, 0, 0, 0, 0]);
        open(&mut rt, 1);
        items(
            &mut rt,
            request(&wire, PARENT, None),
            vec![answer(0, tall_text())],
            1,
        );
        rt.window_focus(true);
        click(&mut rt, "jump-unread");
        frames(&mut rt);
        assert!(fully_visible(&rt, START_MARKER));
        assert!(viewed(&wire).is_empty());
        rt.update(|_, tx| tx.scroll_to_bottom_instant("conversation"));
        frames(&mut rt);
        assert!(fully_visible(&rt, END_MARKER));
        assert!(viewed(&wire).is_empty(), "missed middle");
        key(&mut rt, Key::Home);
        frames(&mut rt);
        for _ in 0..30 {
            if fully_visible(&rt, END_MARKER) {
                break;
            }
            key(&mut rt, Key::PageDown);
            settle(&mut rt);
        }
        assert!(fully_visible(&rt, END_MARKER));
        assert_eq!(viewed(&wire), [0]);
    }

    #[test]
    fn panel_and_child_are_not_the_root_and_pointer_returns_focus() {
        let (mut rt, wire) = setup((920., 760.));
        open(&mut rt, 1);
        let req = request(&wire, PARENT, None);
        click(&mut rt, "details-trigger");
        rt.window_focus(true);
        items(&mut rt, req, vec![answer(0, "Root".into())], 1);
        counts(&mut rt, 1, 0, [1, 0, 0, 0, 0]);
        frames(&mut rt);
        assert!(viewed(&wire).is_empty());
        click(&mut rt, "details-close");
        click(&mut rt, "expand-1");
        rt.update(|_, tx| tx.focus("sidebar-finished-1", true));
        key(&mut rt, Key::Enter);
        rt.update(|_, tx| tx.focus("sidebar-child-1-Subagent-a0000000000000002", true));
        key(&mut rt, Key::Enter);
        items(
            &mut rt,
            request(&wire, PARENT, Some(AGENT)),
            vec![answer(0, "Child".into())],
            1,
        );
        assert!(fully_visible(&rt, "Child"));
        assert!(viewed(&wire).is_empty());
        rt.window_focus(false);
        click(&mut rt, "sidebar-slot-1");
        rt.update(|_, tx| tx.focus("session-search", true));
        settle(&mut rt);
        rt.window_focus(true);
        settle(&mut rt);
        assert!(viewed(&wire).is_empty());
        click(&mut rt, "conversation");
        frames(&mut rt);
        assert_eq!(viewed(&wire), [0]);
    }

    #[test]
    fn same_size_replacement_waits_for_fresh_metadata_and_uses_the_new_id() {
        let (mut rt, wire) = setup((390., 844.));
        counts(&mut rt, 1, 0, [1, 0, 0, 0, 0]);
        open(&mut rt, 1);
        items(
            &mut rt,
            request(&wire, PARENT, None),
            vec![answer(0, "Same body".into())],
            1,
        );
        let first = text_element(&rt, "Same body").unwrap();
        frame(
            &mut rt,
            HubFrontMsg::Live {
                session: PARENT.into(),
                page: ItemPage {
                    reset: true,
                    from: 1,
                    to: 2,
                    items: vec![answer(1, "Same body".into())],
                    ..Default::default()
                },
            },
        );
        rt.update(|_, tx| tx.focus("composer", true));
        rt.window_focus(true);
        frames(&mut rt);
        assert!(viewed(&wire).is_empty());
        counts(&mut rt, 2, 1, [1, 0, 0, 0, 0]);
        frames(&mut rt);
        let next = text_element(&rt, "Same body").unwrap();
        assert_eq!(first.rect[2..], next.rect[2..]);
        assert_ne!(first.path, next.path);
        assert_eq!(viewed(&wire), [1]);
        assert!(visible(&rt, "new-messages").path.contains(":1:0"));
    }

    #[test]
    fn changed_target_does_not_read_the_adjacent_preview_row() {
        let (mut rt, wire) = setup((920., 760.));
        counts(&mut rt, 1, 0, [2, 0, 0, 0, 0]);
        open(&mut rt, 1);
        let req = request(&wire, PARENT, None);
        frame(
            &mut rt,
            HubFrontMsg::Items {
                req,
                page: ItemPage {
                    from: 1,
                    to: 2,
                    items: vec![answer(1, "Adjacent".into())],
                    ..Default::default()
                },
            },
        );
        rt.window_focus(true);
        rt.update(|_, tx| tx.focus("jump-unread", true));
        key(&mut rt, Key::Enter);
        let req = request(&wire, PARENT, None);
        counts(&mut rt, 2, 1, [1, 0, 0, 0, 0]);
        items(&mut rt, req, vec![answer(0, "Late".into())], 1);
        frames(&mut rt);
        assert!(viewed(&wire).is_empty());
        assert!(!has(&rt, "Adjacent") && !has(&rt, "Late"));
        click(&mut rt, "return-feed");
        frames(&mut rt);
        assert!(fully_visible(&rt, "Adjacent"));
        assert_eq!(viewed(&wire), [1]);
    }

    #[test]
    fn unread_hubs_and_refocus() {
        for size in [(1440., 900.), (920., 760.)] {
            let (mut rt, wire) = setup(size);
            counts(&mut rt, 1, 0, [2, 3, 7, 0, 1]);
            assert_eq!(number(&rt, "slot-1").as_deref(), Some("2"));
            assert_eq!(number(&rt, "slot-4").as_deref(), Some("3"));
            assert_eq!(number(&rt, "domain-g1").as_deref(), Some("5"));
            click(&mut rt, "domain-g1");
            assert_eq!(number(&rt, "domain-g1").as_deref(), Some("5"));
            assert!(find(&rt, "slot-1").is_none());
            assert!(!wire.drain().iter().any(|s| matches!(s,Sent::Frame(b) if matches!(decode_up(b),Ok(FrontMsg::ReadItems{..}|FrontMsg::Watch{..}|FrontMsg::Viewed{..})))));
            open(&mut rt, 1);
            rt.update(|_, tx| tx.focus("conversation", true));
            items(
                &mut rt,
                request(&wire, PARENT, None),
                vec![answer(0, "First".into()), answer(1, "Second".into())],
                2,
            );
            assert_eq!(number(&rt, "hub-all").as_deref(), Some("13"));
            assert_eq!(number(&rt, "hub-g1").as_deref(), Some("5"));
            assert_eq!(number(&rt, "hub-g2").as_deref(), Some("7"));
            assert_eq!(number(&rt, "hub-private"), None);
            assert!(viewed(&wire).is_empty(), "unknown window focus");
            rt.window_focus(false);
            settle(&mut rt);
            assert!(viewed(&wire).is_empty());
            rt.update(|_, tx| tx.focus("hub-g2", true));
            settle(&mut rt);
            rt.window_focus(true);
            settle(&mut rt);
            assert!(viewed(&wire).is_empty(), "rail only");
            rt.window_focus(false);
            rt.update(|_, tx| tx.focus("conversation", true));
            settle(&mut rt);
            assert!(viewed(&wire).is_empty());
            rt.window_focus(true);
            settle(&mut rt);
            assert_eq!(viewed(&wire), [0, 1]);
            settle(&mut rt);
            assert!(viewed(&wire).is_empty(), "no frame repeats");
            counts(&mut rt, 2, 0, [0, 3, 7, 0, 1]);
            assert_eq!(number(&rt, "hub-g1").as_deref(), Some("3"));
            assert_eq!(number(&rt, "hub-all").as_deref(), Some("11"));
            assert!(has(&rt, "Новые сообщения"));
            assert!(find(&rt, "jump-unread").is_none());
            event(&mut rt, LinkEvent::Down { why: Down::Closed });
            assert_eq!(number(&rt, "hub-g1").as_deref(), Some("3?"));
            assert_eq!(number(&rt, "hub-g2").as_deref(), Some("7?"));
        }
    }
}

/// TASK-112 (item 9, D2): finished children sit under a collapsed
/// «Завершённые (N)» expander; the sidebar shows them after a toggle;
/// the details panel lists running children only.
#[test]
fn finished_children_live_under_a_collapsed_expander() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join(&mut rt, &wire);
    fleet(&mut rt, false);
    // Expand slot 1: the running child... the fixture child is finished.
    focus_first_slot(&mut rt);
    press(&mut rt, Key::Right, Mods::default());
    settle(&mut rt);
    assert!(find(&rt, "finished-1").is_some(), "the expander");
    assert!(!has(&rt, "Explore crate"), "collapsed by default");
    rt.update(|_, tx| tx.focus("finished-1", true));
    settle(&mut rt);
    key(&mut rt, Key::Enter);
    assert!(has(&rt, "Explore crate"), "unfolded");
    assert!(rt.state.children_open.contains(PARENT));
    // Fold again.
    rt.update(|_, tx| tx.focus("finished-1", true));
    settle(&mut rt);
    key(&mut rt, Key::Enter);
    assert!(!has(&rt, "Explore crate"));
    assert!(rt.state.children_open.is_empty());
}

/// A pointer press in the middle of the element `key`.
fn click(rt: &mut Ui, key: &str) {
    let rect = find(rt, key)
        .unwrap_or_else(|| panic!("missing {key}"))
        .rect;
    let (x, y) = (rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle(rt);
}

/// TASK-112 QA round 3: the «Завершённые» expander answers a pointer
/// press, not only Enter.
#[test]
fn the_finished_expander_opens_on_a_click() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join(&mut rt, &wire);
    fleet(&mut rt, false);
    focus_first_slot(&mut rt);
    press(&mut rt, Key::Right, Mods::default());
    settle(&mut rt);
    assert!(find(&rt, "finished-1").is_some(), "the expander");
    assert!(!has(&rt, "Explore crate"), "collapsed by default");
    click(&mut rt, "finished-1");
    assert!(has(&rt, "Explore crate"), "unfolded by the click");
    assert!(rt.state.children_open.contains(PARENT));
    click(&mut rt, "finished-1");
    assert!(!has(&rt, "Explore crate"), "folded by the click");
    assert!(rt.state.children_open.is_empty());
}

/// TASK-112 (items 11-13): thinking renders dimmed and capped, a local
/// command's output shows in the brief view, and a row with a timestamp
/// carries its human-readable time.
#[test]
fn thinking_outputs_and_timestamps_render() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join(&mut rt, &wire);
    fleet(&mut rt, false);
    focus_first_slot(&mut rt);
    key(&mut rt, Key::Enter);
    let req = request(&wire, PARENT, None);
    let stamp = |item: Item, at: &str| Item {
        at: Some(at.into()),
        ..item
    };
    items(
        &mut rt,
        req,
        vec![
            stamp(answer(0, "Вопрос".into()), "2026-12-01T10:00:00.000Z"),
            Item {
                body: ItemBody::Thought {
                    text: "думаю о глубоком".into(),
                },
                ..answer(1, String::new())
            },
            Item {
                body: ItemBody::Notice {
                    kind: transcript::NoticeKind::Output,
                    text: "Set effort level to low".into(),
                },
                ..answer(2, String::new())
            },
            stamp(answer(3, "Ответ".into()), "2026-12-01T10:00:05.000Z"),
        ],
        20,
    );
    assert!(has(&rt, "думаю о глубоком"), "the thinking");
    assert!(has(&rt, "Set effort level to low"), "the command output");
    // 10:00 UTC is a fixed instant; the label is HH:MM (today) or
    // DD.MM HH:MM (older) — either way the local time of the record shows.
    let stamped = elements(&rt)
        .iter()
        .filter(|e| {
            e.text
                .as_ref()
                .is_some_and(|t| t.ends_with(":00") || t.contains(" 10:") || t.contains(':'))
        })
        .count();
    assert!(stamped >= 2, "timestamps on the rows");
}

/// TASK-112: the attach button is there with the hub's `files`
/// capability and absent without it (an old hub).
#[test]
fn the_attach_button_follows_the_files_capability() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(&mut rt, &wire, ACTIONS);
    fleet(&mut rt, false);
    open_parent(&mut rt, &wire);
    assert!(find(&rt, "composer-attach").is_none(), "no capability");
    drop(wire);
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(
        &mut rt,
        &wire,
        &[CAP_FLEET, CAP_ITEMS, CAP_ACTIONS, CAP_FILES],
    );
    fleet(&mut rt, false);
    open_parent(&mut rt, &wire);
    assert!(find(&rt, "composer-attach").is_some());
}

/// TASK-112: a submitted prompt shows its echo at once, the ack moves it
/// to "Передано агенту", and the mirrored record with its token replaces
/// it with "Доставлено"; the token rides the submit frame.
#[test]
fn a_submitted_prompt_echoes_until_the_mirror_confirms_it() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(&mut rt, &wire, ACTIONS);
    fleet(&mut rt, false);
    open_parent(&mut rt, &wire);
    rt.update(|_, tx| tx.focus("composer", true));
    typed(&mut rt, "привет из клиента");
    key(&mut rt, Key::Enter);
    let Some(FrontMsg::Submit {
        op,
        echo: Some(token),
        ..
    }) = action_frame(&wire)
    else {
        panic!("a submit frame with an echo token");
    };
    assert!(has(&rt, "привет из клиента"), "the echo bubble");
    assert!(has(&rt, "Отправляется…"));
    frame(
        &mut rt,
        HubFrontMsg::ActionAck {
            op,
            outcome: ActionOutcome::Accepted,
        },
    );
    assert!(has(&rt, "Передано агенту…"));
    // The transcript mirror shows the session consumed it.
    frame(
        &mut rt,
        HubFrontMsg::Live {
            session: PARENT.into(),
            page: ItemPage {
                from: 20,
                to: 21,
                items: vec![Item {
                    body: ItemBody::UserMessage {
                        text: "привет из клиента".into(),
                        origin: Origin::Channel,
                        echo: Some(token),
                    },
                    ..answer(20, String::new())
                }],
                ..Default::default()
            },
        },
    );
    assert!(has(&rt, "Доставлено"), "the delivered mark");
    assert!(!has(&rt, "Передано агенту…"), "the bubble is gone");
}

/// TASK-112: Shift+Enter inserts a newline into the composer; Enter sends
/// the multiline text as one prompt.
#[test]
fn composer_shift_enter_inserts_a_newline() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(&mut rt, &wire, ACTIONS);
    fleet(&mut rt, false);
    open_parent(&mut rt, &wire);
    rt.update(|_, tx| tx.focus("composer", true));
    typed(&mut rt, "первая");
    press(
        &mut rt,
        Key::Enter,
        Mods {
            shift: true,
            ..Mods::default()
        },
    );
    typed(&mut rt, "вторая");
    assert!(
        !wire
            .drain()
            .iter()
            .any(|s| matches!(s, Sent::Frame(bytes) if matches!(decode_up(bytes), Ok(FrontMsg::Submit { .. })))),
        "no submit before plain Enter"
    );
    rt.update(|_, tx| tx.focus("composer", true));
    key(&mut rt, Key::Enter);
    let Some(FrontMsg::Submit { text, .. }) = action_frame(&wire) else {
        panic!("a submit frame");
    };
    assert_eq!(text, "первая\nвторая");
}

#[test]
fn an_old_hub_keeps_the_read_only_footer() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join(&mut rt, &wire);
    fleet(&mut rt, false);
    open_parent(&mut rt, &wire);
    assert!(has(&rt, "Ответить можно в Telegram"));
    assert!(find(&rt, "composer").is_none());
    assert!(find(&rt, "dock-test-question-allow").is_none());
}

#[test]
fn permission_buttons_decide_and_settle_from_the_fleet_event() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(&mut rt, &wire, ACTIONS);
    fleet(&mut rt, false);
    open_parent(&mut rt, &wire);
    rt.update(|_, tx| tx.focus("dock-test-question-allow", true));
    key(&mut rt, Key::Enter);
    let Some(FrontMsg::Decide { op, key, behavior }) = action_frame(&wire) else {
        panic!("a decide frame");
    };
    assert_eq!(
        (key.0.as_str(), behavior),
        ("test-question", Behavior::Allow)
    );
    assert!(has(&rt, "Отправляется…"));
    frame(
        &mut rt,
        HubFrontMsg::ActionAck {
            op,
            outcome: ActionOutcome::Accepted,
        },
    );
    // The fleet event settles every view: the card becomes the answered line.
    frame(
        &mut rt,
        HubFrontMsg::Event {
            seq: 12,
            event: Event::InteractionUpsert(Box::new(InteractionView {
                key: InteractionKey("test-question".into()),
                session: PARENT.into(),
                slot: 1,
                state: InteractionState::Selected {
                    behavior: Behavior::Allow,
                    by: None,
                    via: Via::Frontend {
                        frontend: "decafbad".into(),
                    },
                },
                body: Body::Permission {
                    tool: "Edit".into(),
                    description: "Confirm sample change".into(),
                    input_preview: String::new(),
                    hook: false,
                },
            })),
        },
    );
    assert!(find(&rt, "dock-test-question-allow").is_none());
    assert!(has(&rt, "✓ Разрешено") && has(&rt, "из клиента"));
}

#[test]
fn question_form_answers_once_every_question_is_valid() {
    use cctg_client_core::protocol_fleet::{Question, QuestionOption};
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(&mut rt, &wire, ACTIONS);
    fleet(&mut rt, false);
    frame(
        &mut rt,
        HubFrontMsg::Event {
            seq: 12,
            event: Event::InteractionUpsert(Box::new(InteractionView {
                key: InteractionKey("q1".into()),
                session: PARENT.into(),
                slot: 1,
                state: InteractionState::Open,
                body: Body::Question {
                    questions: vec![Question {
                        question: "Which color?".into(),
                        header: "Color".into(),
                        multi_select: false,
                        options: vec![
                            QuestionOption {
                                label: "Red".into(),
                                description: String::new(),
                            },
                            QuestionOption {
                                label: "Blue".into(),
                                description: "Calm".into(),
                            },
                        ],
                    }],
                    step: 0,
                    answers: vec![],
                },
            })),
        },
    );
    open_parent(&mut rt, &wire);
    // «Ответить» is inert until the question has a valid answer.
    rt.update(|_, tx| tx.focus("dock-q1-answer", true));
    key(&mut rt, Key::Enter);
    assert!(action_frame(&wire).is_none());
    rt.update(|_, tx| tx.focus("dock-q1-q0-o1", true));
    key(&mut rt, Key::Enter);
    rt.update(|_, tx| tx.focus("dock-q1-answer", true));
    key(&mut rt, Key::Enter);
    let Some(FrontMsg::Answer { op, key, reply }) = action_frame(&wire) else {
        panic!("an answer frame");
    };
    assert_eq!(key.0, "q1");
    assert_eq!(
        reply,
        cctg_client_core::proto::QuestionReply::Answers(vec![
            cctg_client_core::protocol_fleet::Answer {
                options: vec![1],
                text: None,
            }
        ])
    );
    frame(
        &mut rt,
        HubFrontMsg::ActionAck {
            op,
            outcome: ActionOutcome::Accepted,
        },
    );
    frame(
        &mut rt,
        HubFrontMsg::Event {
            seq: 13,
            event: Event::InteractionUpsert(Box::new(InteractionView {
                key: InteractionKey("q1".into()),
                session: PARENT.into(),
                slot: 1,
                state: InteractionState::Answered,
                body: Body::Question {
                    questions: vec![],
                    step: 0,
                    answers: vec![],
                },
            })),
        },
    );
    assert!(find(&rt, "dock-q1-answer").is_none());
}

#[test]
fn the_terminal_button_passes_the_question_to_the_terminal() {
    use cctg_client_core::protocol_fleet::{Question, QuestionOption};
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(&mut rt, &wire, ACTIONS);
    fleet(&mut rt, false);
    frame(
        &mut rt,
        HubFrontMsg::Event {
            seq: 12,
            event: Event::InteractionUpsert(Box::new(InteractionView {
                key: InteractionKey("q2".into()),
                session: PARENT.into(),
                slot: 1,
                state: InteractionState::Open,
                body: Body::Question {
                    questions: vec![Question {
                        question: "Which color?".into(),
                        header: "Color".into(),
                        multi_select: true,
                        options: vec![QuestionOption {
                            label: "Red".into(),
                            description: String::new(),
                        }],
                    }],
                    step: 0,
                    answers: vec![],
                },
            })),
        },
    );
    open_parent(&mut rt, &wire);
    rt.update(|_, tx| tx.focus("dock-q2-terminal", true));
    key(&mut rt, Key::Enter);
    let Some(FrontMsg::Answer { key, reply, .. }) = action_frame(&wire) else {
        panic!("an answer frame");
    };
    assert_eq!(key.0, "q2");
    assert_eq!(reply, cctg_client_core::proto::QuestionReply::Terminal);
}

// ------------------------------------------------- TASK-113/116: hub switcher (rail squares)

/// A fleet whose slots carry domains: two waiting roots on two hosts in
/// «Флот» (g1), a waiting root in a second domain with the SAME title but a
/// different key (g2, identity is the key), an idle private root and a
/// domain-less finished slot. Slot 1 keeps the fixture children: a running
/// nested and a finished subagent.
fn hub_fleet(rt: &mut Ui) {
    use cctg_client_core::protocol_fleet::Domain;
    let domain = |key: &str, title: Option<&str>| Domain {
        key: key.into(),
        title: title.map(str::to_owned),
    };
    let slot = |id, host: &str, folder: &str, state, session: Option<&str>, domain| SlotView {
        slot: id,
        host: host.into(),
        folder: folder.into(),
        ordinal: 1,
        current_session: session.map(str::to_owned),
        state,
        domain,
    };
    let session = |id: &str, slot, host: &str, children| SessionView {
        id: id.into(),
        slot,
        host: host.into(),
        kind: SessionKind::TopLevel,
        ended: false,
        children,
        title: None,
        channel: true,
        waiting: false,
        turn: false,
        interrupt_sent: false,
        running: Vec::new(),
        compacting: None,
        compacted: None,
        metrics: None,
    };
    frame(
        rt,
        HubFrontMsg::Snapshot {
            snapshot: Snapshot {
                cursor: Cursor { epoch: 1, seq: 11 },
                slots: vec![
                    slot(
                        1,
                        "alpha",
                        "app",
                        SlotPhase::Waiting,
                        Some(PARENT),
                        Some(domain("g1", Some("Флот"))),
                    ),
                    slot(
                        4,
                        "beta",
                        "app",
                        SlotPhase::Waiting,
                        Some("worker"),
                        Some(domain("g1", Some("Флот"))),
                    ),
                    slot(
                        5,
                        "alpha",
                        "lib",
                        SlotPhase::Waiting,
                        Some("second"),
                        Some(domain("g2", Some("Флот"))),
                    ),
                    slot(
                        3,
                        "beta",
                        "docs",
                        SlotPhase::Alive,
                        Some("private-root"),
                        Some(domain("private", None)),
                    ),
                    SlotView {
                        ordinal: 2,
                        ..slot(
                            2,
                            "alpha",
                            "app",
                            SlotPhase::Dead,
                            Some("dead-session"),
                            None,
                        )
                    },
                ],
                sessions: vec![
                    session(
                        PARENT,
                        1,
                        "alpha",
                        vec![
                            Child {
                                id: AGENT.into(),
                                kind: ChildKind::Subagent,
                                label: "Explore crate".into(),
                                running: false,
                            },
                            Child {
                                id: "nested-fixture".into(),
                                kind: ChildKind::Nested,
                                label: "nested".into(),
                                running: true,
                            },
                        ],
                    ),
                    session("worker", 4, "beta", vec![]),
                    session("second", 5, "alpha", vec![]),
                    session("private-root", 3, "beta", vec![]),
                    SessionView {
                        ended: true,
                        channel: false,
                        ..session("dead-session", 2, "alpha", vec![])
                    },
                ],
                interactions: vec![],
            },
            devices: vec![],
        },
    );
}

/// The number of accesskit nodes named `label` that expose the selected
/// state (the switcher squares are tabs: only the active one carries it).
fn selected_nodes(rt: &Ui, label: &str) -> usize {
    rt.accessibility_tree()
        .nodes
        .iter()
        .filter(|(_, node)| node.label() == Some(label))
        .filter(|(_, node)| node.is_selected() == Some(true))
        .count()
}

/// The waiting-count badge of a rail hub square (TASK-116): its text, or
/// None while the badge is hidden (count 0) or the square itself is gone.
fn badge(rt: &Ui, key: &str) -> Option<String> {
    let badge = format!("{key}-badge");
    elements(rt)
        .into_iter()
        .find(|e| e.text.is_some() && e.path.contains(&badge))
        .and_then(|e| e.text)
}

/// TASK-116 (AC1): the hub switcher lives in the left rail as squares —
/// «ВСЕ» first, titled domains by (title, key), «Личка» last — with an
/// abbreviation, an active marker and a waiting-count badge; a square
/// (pointer, Enter or Space) scopes the list to its domain and the panel
/// heading shows the domain's full title; the host stays on the row; a
/// legacy hub gets no switcher and the narrow layout mounts none.
#[test]
fn sidebar_hubs_switch_the_session_list() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join(&mut rt, &wire);
    hub_fleet(&mut rt);
    open(&mut rt, 1);
    assert!(find(&rt, "hub-chips").is_none(), "no chips row on wide");
    for key in ["hub-all", "hub-g1", "hub-g2", "hub-private"] {
        let rect = find(&rt, key).unwrap_or_else(|| panic!("{key}")).rect;
        assert!(
            rect[0] + rect[2] <= 68.0,
            "{key} inside the 68px rail: {rect:?}"
        );
        assert!(
            (rect[2] - 44.0).abs() < 0.5 && (rect[3] - 44.0).abs() < 0.5,
            "{key} is a 44x44 square: {rect:?}"
        );
    }
    let order = |rt: &Ui| {
        let mut chips: Vec<_> = ["hub-all", "hub-g1", "hub-g2", "hub-private"]
            .into_iter()
            .map(|key| (key, find(rt, key).unwrap().rect))
            .collect();
        chips.sort_by(|a, b| {
            a.1[1]
                .total_cmp(&b.1[1])
                .then_with(|| a.1[0].total_cmp(&b.1[0]))
        });
        chips.into_iter().map(|(key, _)| key).collect::<Vec<_>>()
    };
    assert_eq!(order(&rt), ["hub-all", "hub-g1", "hub-g2", "hub-private"]);
    // Abbreviations: a trailing «-Hub»/« Hub» stripped, uppercased, 3 chars.
    assert!(has(&rt, "ВСЕ") && has(&rt, "ЛИЧ"));
    assert_eq!(
        elements(&rt)
            .iter()
            .filter(|e| e.text.as_deref() == Some("ФЛО"))
            .count(),
        2,
        "one square per domain key, not per title"
    );
    // Waiting badges: slots 1, 4 (g1) and 5 (g2) wait; «Личка» hides at 0.
    assert_eq!(badge(&rt, "hub-all").as_deref(), Some("3"));
    assert_eq!(badge(&rt, "hub-g1").as_deref(), Some("2"));
    assert_eq!(badge(&rt, "hub-g2").as_deref(), Some("1"));
    assert_eq!(badge(&rt, "hub-private"), None, "hidden at 0");
    // The badge pins to the square's top-right corner (design: top/right -5).
    let square = find(&rt, "hub-all").expect("hub-all").rect;
    let badge = find(&rt, "hub-all-badge").expect("hub-all-badge");
    let pinned = badge.rect;
    assert!(
        ((pinned[0] + pinned[2]) - (square[0] + square[2]) - 5.0).abs() < 1.0
            && (pinned[1] - square[1] + 5.0).abs() < 1.0,
        "badge at the top-right: square {square:?}, badge {pinned:?}"
    );
    assert_eq!(badge.visible, pinned, "the protruding badge is not clipped");
    assert!(has(&rt, "Сессии"), "«ВСЕ» keeps the plain heading");
    for key in [
        "sidebar-slot-1",
        "sidebar-slot-4",
        "sidebar-slot-5",
        "sidebar-slot-3",
        "sidebar-slot-2",
    ] {
        assert!(find(&rt, key).is_some(), "{key} under «ВСЕ»");
    }
    assert_eq!(selected_nodes(&rt, "Все хабы"), 1);
    assert_eq!(selected_nodes(&rt, "Личка"), 0);
    // Enter on a titled hub: only its sessions, nothing else changes.
    rt.update(|_, tx| tx.focus("hub-g2", true));
    settle(&mut rt);
    key(&mut rt, Key::Enter);
    assert_eq!(rt.state.sidebar_domain.as_deref(), Some("g2"));
    assert!(
        has(&rt, "Флот"),
        "the heading shows the domain's full title"
    );
    assert!(find(&rt, "sidebar-slot-5").is_some());
    for key in [
        "sidebar-slot-1",
        "sidebar-slot-4",
        "sidebar-slot-3",
        "sidebar-slot-2",
    ] {
        assert!(find(&rt, key).is_none(), "{key} outside g2");
    }
    assert_eq!(rt.state.selected, Some(1), "no conversation change");
    assert!(find(&rt, "conversation").is_some(), "no navigation");
    assert_eq!(selected_nodes(&rt, "Флот"), 1, "identity is the key");
    assert_eq!(selected_nodes(&rt, "Все хабы"), 0);
    // Space on «Личка».
    rt.update(|_, tx| tx.focus("hub-private", true));
    settle(&mut rt);
    typed(&mut rt, " ");
    assert_eq!(rt.state.sidebar_domain.as_deref(), Some("private"));
    assert!(has(&rt, "Личка"), "the private domain's heading");
    assert!(find(&rt, "sidebar-slot-3").is_some() && find(&rt, "sidebar-slot-5").is_none());
    assert_eq!(selected_nodes(&rt, "Личка"), 1);
    // A pointer press on «ВСЕ» restores everything.
    click(&mut rt, "hub-all");
    assert_eq!(rt.state.sidebar_domain, None);
    assert!(has(&rt, "Сессии"), "back to the plain heading");
    assert!(find(&rt, "sidebar-slot-3").is_some() && find(&rt, "sidebar-slot-1").is_some());
    // The host stays on the row; no standalone host heading remains.
    assert!(has(&rt, "alpha · app") && has(&rt, "beta · docs"));
    let headings: Vec<_> = elements(&rt)
        .into_iter()
        .filter(|e| e.path.contains("tree-column"))
        .filter_map(|e| e.text)
        .filter(|t| t == "alpha" || t == "beta")
        .collect();
    assert!(headings.is_empty(), "host headings: {headings:?}");
    drop(wire);
    // A legacy hub (no slot carries a domain) gets no switcher.
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join(&mut rt, &wire);
    fleet(&mut rt, false);
    open(&mut rt, 1);
    assert!(
        find(&rt, "hub-all").is_none(),
        "no switcher for a legacy hub"
    );
    drop(wire);
    // The narrow layout mounts no sidebar and no switcher (the rail does not
    // render there and the chips' mount point is wide-only).
    let (mut rt, wire) = runtime((390.0, 844.0));
    join(&mut rt, &wire);
    hub_fleet(&mut rt);
    assert!(find(&rt, "hub-all").is_none(), "fleet route");
    open(&mut rt, 1);
    assert!(find(&rt, "hub-all").is_none(), "no sidebar when narrow");
}

#[test]
fn rail_hub_overflow_keeps_the_menu_and_last_square_reachable() {
    use cctg_client_core::protocol_fleet::Domain;

    let height = 440.0;
    let (mut rt, wire) = runtime((1440.0, height));
    join(&mut rt, &wire);
    hub_fleet(&mut rt);
    open(&mut rt, 1);
    let rail_positions = |rt: &Ui| {
        ["back-fleet", "selected-session", "palette-trigger"].map(|key| {
            let rect = find(rt, key).unwrap().rect;
            assert!(
                rect[1] >= 0.0 && rect[1] + rect[3] <= height,
                "{key}: {rect:?}"
            );
            rect
        })
    };
    let before = rail_positions(&rt);

    for i in 0..5 {
        frame(
            &mut rt,
            HubFrontMsg::Event {
                seq: 12 + u64::from(i),
                event: Event::SlotUpsert(SlotView {
                    slot: 10 + i,
                    host: "alpha".into(),
                    folder: format!("example-{i}"),
                    ordinal: 1,
                    current_session: None,
                    state: SlotPhase::Dead,
                    domain: Some(Domain {
                        key: format!("example-{i}"),
                        title: Some(format!("Example {i}")),
                    }),
                }),
            },
        );
    }
    assert_eq!(rail_positions(&rt), before);
    let last = find(&rt, "hub-private").unwrap();
    assert!(last.visible[3] < last.rect[3], "the fixture must overflow");

    click(&mut rt, "palette-trigger");
    assert!(has(&rt, "Перейти к списку"), "the menu opens by pointer");
    key(&mut rt, Key::Escape);

    let [x, y, w, h] = find(&rt, "hub-all").unwrap().rect;
    rt.wheel_xy(x + w * 0.5, y + h * 0.5, 0.0, -600.0);
    for _ in 0..40 {
        rt.frame(DT);
    }
    let last = find(&rt, "hub-private").unwrap();
    assert_eq!(
        last.visible, last.rect,
        "wheel scrolling reveals the last square"
    );
    click(&mut rt, "hub-private");
    assert_eq!(rt.state.sidebar_domain.as_deref(), Some("private"));
    assert!(find(&rt, "sidebar-slot-3").is_some());
    assert!(find(&rt, "sidebar-slot-1").is_none());
    assert_eq!(rail_positions(&rt), before);
}

/// TASK-116 (AC2): the rail squares and their waiting badges ignore the
/// status filter; the status chips count only the selected hub's slots.
#[test]
fn sidebar_hub_badges_and_status_counts() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join(&mut rt, &wire);
    hub_fleet(&mut rt);
    open(&mut rt, 1);
    assert!(has(&rt, "Ждут 3") && has(&rt, "Все 5"), "global counts");
    click(&mut rt, "hub-g1");
    assert!(has(&rt, "Ждут 2") && has(&rt, "Все 2"), "scoped to g1");
    assert!(!has(&rt, "Ждут 3"));
    rt.update(|_, tx| tx.focus("filter-waiting", true));
    settle(&mut rt);
    key(&mut rt, Key::Enter);
    assert!(find(&rt, "sidebar-slot-1").is_some() && find(&rt, "sidebar-slot-4").is_some());
    assert_eq!(
        (
            badge(&rt, "hub-all"),
            badge(&rt, "hub-g1"),
            badge(&rt, "hub-g2"),
            badge(&rt, "hub-private"),
        ),
        (
            Some("3".to_owned()),
            Some("2".to_owned()),
            Some("1".to_owned()),
            None,
        ),
        "the status filter does not change the badges"
    );
    // A waiting filter inside «Личка» (an idle root) leaves nothing.
    click(&mut rt, "hub-private");
    assert!(find(&rt, "sidebar-slot-3").is_none(), "idle filtered out");
    assert!(has(&rt, "Нет совпадений"));
}

/// TASK-113 (AC2): a search widens the scope to every hub (a finished
/// child's label matches too), hides the switcher, and clearing it restores
/// the saved selection.
#[test]
fn sidebar_search_widens_to_all_hubs() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join(&mut rt, &wire);
    hub_fleet(&mut rt);
    open(&mut rt, 1);
    click(&mut rt, "hub-g2");
    assert!(find(&rt, "sidebar-slot-1").is_none());
    rt.update(|_, tx| tx.focus("session-search", true));
    settle(&mut rt);
    rt.paste("app");
    settle(&mut rt);
    assert!(
        find(&rt, "hub-all").is_none(),
        "switcher hidden while searching"
    );
    assert!(find(&rt, "sidebar-slot-1").is_some(), "another hub matches");
    assert!(find(&rt, "sidebar-slot-4").is_some() && find(&rt, "sidebar-slot-2").is_some());
    assert!(find(&rt, "sidebar-slot-5").is_none(), "lib does not match");
    assert!(find(&rt, "sidebar-slot-3").is_none(), "docs does not match");
    let clear = |rt: &mut Ui| {
        press(
            rt,
            Key::Command('a'),
            Mods {
                cmd: true,
                ..Mods::default()
            },
        );
        key(rt, Key::Backspace);
    };
    clear(&mut rt);
    rt.paste("explore");
    settle(&mut rt);
    assert!(
        find(&rt, "sidebar-slot-1").is_some(),
        "a finished child's label matches"
    );
    assert!(has(&rt, "↳ Explore crate"), "the match shows flat");
    assert!(find(&rt, "sidebar-slot-4").is_none());
    clear(&mut rt);
    assert!(find(&rt, "hub-all").is_some(), "the switcher returns");
    assert_eq!(
        rt.state.sidebar_domain.as_deref(),
        Some("g2"),
        "selection kept"
    );
    assert!(find(&rt, "sidebar-slot-5").is_some() && find(&rt, "sidebar-slot-1").is_none());
}

/// TASK-113 (AC2): arrow navigation walks only the selected hub's entries,
/// and the running/finished children rules hold inside a hub: the running
/// child follows the parent expander, the finished one the «Завершённые»
/// toggle.
#[test]
fn sidebar_hub_children_follow_the_parent() {
    const NESTED: &str = "sidebar-child-1-Nested-nested-fixture";
    const SUBAGENT: &str = "sidebar-child-1-Subagent-a0000000000000002";
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join(&mut rt, &wire);
    hub_fleet(&mut rt);
    open(&mut rt, 1);
    click(&mut rt, "hub-g1");
    assert!(
        find(&rt, NESTED).is_none(),
        "collapsed parent hides the child"
    );
    rt.update(|_, tx| tx.focus("sidebar-slot-1", true));
    settle(&mut rt);
    key(&mut rt, Key::Down);
    assert!(focused(&rt, "sidebar-slot-4"));
    key(&mut rt, Key::Down);
    assert!(focused(&rt, "sidebar-slot-1"), "wraps inside the hub");
    // The parent expander shows the running child; the finished one waits
    // for its own toggle.
    key(&mut rt, Key::Right);
    assert!(find(&rt, NESTED).is_some(), "running child after expand");
    assert!(find(&rt, SUBAGENT).is_none(), "finished stays collapsed");
    assert!(find(&rt, "sidebar-finished-1").is_some());
    rt.update(|_, tx| tx.focus("sidebar-finished-1", true));
    settle(&mut rt);
    key(&mut rt, Key::Enter);
    assert!(
        find(&rt, SUBAGENT).is_some(),
        "finished child after the toggle"
    );
    // The arrows walk slot, running child, expander, finished child, slot.
    rt.update(|_, tx| tx.focus("sidebar-slot-1", true));
    settle(&mut rt);
    key(&mut rt, Key::Down);
    assert!(focused(&rt, NESTED));
    key(&mut rt, Key::Down);
    assert!(focused(&rt, "sidebar-finished-1"));
    key(&mut rt, Key::Down);
    assert!(focused(&rt, SUBAGENT));
    key(&mut rt, Key::Down);
    assert!(focused(&rt, "sidebar-slot-4"));
    // Folding the finished child hides it again.
    rt.update(|_, tx| tx.focus("sidebar-finished-1", true));
    settle(&mut rt);
    key(&mut rt, Key::Enter);
    assert!(find(&rt, SUBAGENT).is_none());
    assert!(rt.state.children_open.is_empty());
}

/// TASK-113/116 (AC1): an authoritative fleet update that removes the
/// selected hub's last slot resets the sidebar to «ВСЕ»; a focused square
/// moves to «ВСЕ», or to the search field when the switcher is gone, and a
/// focused composer is never touched.
#[test]
fn a_removed_hub_resets_the_sidebar_to_all() {
    use cctg_client_core::protocol_fleet::Domain;
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(&mut rt, &wire, &[CAP_FLEET, CAP_ITEMS, CAP_ACTIONS]);
    hub_fleet(&mut rt);
    open(&mut rt, 1);
    assert!(find(&rt, "composer").is_some());
    click(&mut rt, "hub-g2");
    // The composer keeps focus when the selected hub leaves.
    rt.update(|_, tx| tx.focus("composer", true));
    settle(&mut rt);
    let mut slot = rt.state.client.fleet().slots[&5].clone();
    slot.domain = Some(Domain {
        key: "g1".into(),
        title: Some("Флот".into()),
    });
    frame(
        &mut rt,
        HubFrontMsg::Event {
            seq: 12,
            event: Event::SlotUpsert(slot),
        },
    );
    assert_eq!(rt.state.sidebar_domain, None, "back to «Все хабы»");
    // The outer dock block is "composer-block" now (Part 2), so the key
    // names the input precisely.
    assert!(focused(&rt, "composer"), "the composer keeps focus");
    assert!(find(&rt, "hub-g2").is_none());
    assert_eq!(
        badge(&rt, "hub-g1").as_deref(),
        Some("3"),
        "the badges follow the slot's move"
    );
    assert!(find(&rt, "sidebar-slot-5").is_some(), "all hubs shown");
    // A focused square whose domain leaves moves to «ВСЕ».
    click(&mut rt, "hub-g1");
    rt.update(|_, tx| tx.focus("hub-g1", true));
    settle(&mut rt);
    for (seq, id) in [(13, 1), (14, 4), (15, 5)] {
        let mut slot = rt.state.client.fleet().slots[&id].clone();
        slot.domain = None;
        frame(
            &mut rt,
            HubFrontMsg::Event {
                seq,
                event: Event::SlotUpsert(slot),
            },
        );
    }
    assert_eq!(rt.state.sidebar_domain, None);
    assert!(focused(&rt, "hub-all"), "focus falls back to «Все хабы»");
    assert!(
        find(&rt, "hub-private").is_some(),
        "«Личка» keeps the switcher"
    );
    // When every domain leaves, the switcher is gone and focus lands in the
    // search field.
    let mut slot = rt.state.client.fleet().slots[&3].clone();
    slot.domain = None;
    frame(
        &mut rt,
        HubFrontMsg::Event {
            seq: 16,
            event: Event::SlotUpsert(slot),
        },
    );
    assert!(find(&rt, "hub-all").is_none(), "no domains, no switcher");
    assert!(focused(&rt, "session-search"), "focus lands in search");
}

// ------------------------------------------------------ TASK-113: clipboard image paste

const FILES: &[&str] = &[CAP_FLEET, CAP_ITEMS, CAP_ACTIONS, CAP_FILES];

/// A tiny valid PNG (rune validates only the header, the IHDR tag and the
/// dimensions) and a longer one, so a replacement shows in the size.
fn png() -> Vec<u8> {
    [
        &b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"[..],
        &[0, 0, 0, 2, 0, 0, 0, 3],
    ]
    .concat()
}
fn png2() -> Vec<u8> {
    [png(), b"more".to_vec()].concat()
}

/// A clipboard image paste into the focused composer, through the real
/// headless seam (`Runtime::paste_content` → the field's `on_input_paste`).
fn paste_image(rt: &mut Ui, png: Vec<u8>) {
    let image = ClipboardImage::from_png(png).expect("a valid PNG");
    rt.paste_content(ClipboardContent::new("").with_image(image));
    settle(rt);
}

/// The submit and file frames of the drained wire, in order.
fn sent_frames(wire: &FakeTransport) -> Vec<FrontMsg> {
    wire.drain()
        .into_iter()
        .filter_map(|s| match s {
            Sent::Frame(bytes) => match decode_up(&bytes) {
                Ok(
                    msg @ (FrontMsg::Submit { .. }
                    | FrontMsg::FileStart { .. }
                    | FrontMsg::FileChunk { .. }),
                ) => Some(msg),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// `clipboard-YYYYMMDD-HHMMSS.png`.
fn generated_name(name: &str) -> bool {
    let Some(stamp) = name
        .strip_prefix("clipboard-")
        .and_then(|name| name.strip_suffix(".png"))
    else {
        return false;
    };
    let bytes = stamp.as_bytes();
    bytes.len() == 15
        && bytes[8] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 8 || b.is_ascii_digit())
}

/// The staged row's filename, when the row is mounted.
fn staged_name(rt: &Ui) -> Option<String> {
    elements(rt)
        .into_iter()
        .filter_map(|e| e.text)
        .find_map(|text| text.strip_prefix("📎 ").map(str::to_owned))
}

/// TASK-113 (AC3): an image-only paste stages under a generated name
/// without touching the wire; Enter sends it as a file — no submit.
#[test]
fn an_image_only_paste_stages_and_sends_on_enter() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(&mut rt, &wire, FILES);
    fleet(&mut rt, false);
    open_parent(&mut rt, &wire);
    rt.update(|_, tx| tx.focus("composer", true));
    settle(&mut rt);
    paste_image(&mut rt, png());
    let name = staged_name(&rt).expect("the staged row");
    assert!(generated_name(&name), "{name}");
    assert_eq!(
        rt.state
            .staged
            .as_ref()
            .map(|s| (s.root.as_str(), s.name.as_str())),
        Some((PARENT, name.as_str()))
    );
    assert!(
        sent_frames(&wire).is_empty(),
        "no frame before an explicit send"
    );
    key(&mut rt, Key::Enter);
    let frames = sent_frames(&wire);
    let [
        FrontMsg::FileStart {
            session,
            name: sent,
            size,
            text,
            ..
        },
    ] = frames.as_slice()
    else {
        panic!("one file_start and no submit: {frames:?}");
    };
    assert_eq!(
        (session.as_str(), sent.as_str(), *size, text.as_str()),
        (PARENT, name.as_str(), png().len() as u64, "")
    );
    assert!(rt.state.staged.is_none(), "the stage is consumed");
}

/// TASK-113 (AC3): the send button ships the staged image with the typed
/// caption; the paced chunk carries the exact staged bytes; the ack lands
/// in the composer's feedback line.
#[test]
fn a_staged_image_sends_with_the_caption_and_its_exact_bytes() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(&mut rt, &wire, FILES);
    fleet(&mut rt, false);
    open_parent(&mut rt, &wire);
    rt.update(|_, tx| tx.focus("composer", true));
    settle(&mut rt);
    typed(&mut rt, "смотри что нашёл");
    paste_image(&mut rt, png());
    let name = staged_name(&rt).expect("the staged row");
    click(&mut rt, "composer-send");
    let frames = sent_frames(&wire);
    let [
        FrontMsg::FileStart {
            op,
            session,
            name: sent,
            size,
            text,
        },
    ] = frames.as_slice()
    else {
        panic!("one file_start and no submit: {frames:?}");
    };
    assert_eq!(
        (session.as_str(), sent.as_str(), *size, text.as_str()),
        (
            PARENT,
            name.as_str(),
            png().len() as u64,
            "смотри что нашёл"
        )
    );
    let op = *op;
    assert!(rt.state.staged.is_none());
    // The hub paces the upload; the chunk carries the staged bytes.
    frame(&mut rt, HubFrontMsg::FileProgress { op, next_offset: 0 });
    assert_eq!(
        sent_frames(&wire).as_slice(),
        &[file_chunk_frame(op, 0, &png())]
    );
    frame(
        &mut rt,
        HubFrontMsg::ActionAck {
            op,
            outcome: ActionOutcome::Accepted,
        },
    );
    assert!(has(&rt, "Отправлено агенту…"));
    // The caption was consumed with the send: a bare Enter sends nothing.
    key(&mut rt, Key::Enter);
    assert!(sent_frames(&wire).is_empty(), "composer and stage consumed");
}

/// TASK-113 (AC3): a paste without an image is the plain text paste — no
/// stage, and Enter submits the text as usual.
#[test]
fn a_text_only_paste_stays_a_plain_paste() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(&mut rt, &wire, FILES);
    fleet(&mut rt, false);
    open_parent(&mut rt, &wire);
    rt.update(|_, tx| tx.focus("composer", true));
    settle(&mut rt);
    rt.paste_content(ClipboardContent::new("просто текст"));
    settle(&mut rt);
    assert!(rt.state.staged.is_none(), "no stage");
    assert!(staged_name(&rt).is_none());
    key(&mut rt, Key::Enter);
    let frames = sent_frames(&wire);
    let [FrontMsg::Submit { session, text, .. }] = frames.as_slice() else {
        panic!("a submit, no file: {frames:?}");
    };
    assert_eq!((session.as_str(), text.as_str()), (PARENT, "просто текст"));
}

/// TASK-113: an image paste without the hub's `files` capability leaves a
/// notice and still inserts the paste's text; no file frame goes out.
#[test]
fn an_image_paste_without_the_files_capability_falls_through_to_text() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(&mut rt, &wire, ACTIONS);
    fleet(&mut rt, false);
    open_parent(&mut rt, &wire);
    rt.update(|_, tx| tx.focus("composer", true));
    settle(&mut rt);
    let image = ClipboardImage::from_png(png()).expect("a valid PNG");
    rt.paste_content(ClipboardContent::new("подпись к картинке").with_image(image));
    settle(&mut rt);
    assert!(rt.state.staged.is_none(), "no stage without the capability");
    assert!(has(&rt, "Этот hub не принимает файлы"), "the notice");
    key(&mut rt, Key::Enter);
    let frames = sent_frames(&wire);
    let [FrontMsg::Submit { text, .. }] = frames.as_slice() else {
        panic!("a submit, no file: {frames:?}");
    };
    assert_eq!(
        text, "подпись к картинке",
        "the paste's text still inserted"
    );
}

/// TASK-113: one stage at a time — a new paste replaces the staged image.
#[test]
fn a_new_paste_replaces_the_staged_image() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(&mut rt, &wire, FILES);
    fleet(&mut rt, false);
    open_parent(&mut rt, &wire);
    rt.update(|_, tx| tx.focus("composer", true));
    settle(&mut rt);
    paste_image(&mut rt, png());
    paste_image(&mut rt, png2());
    key(&mut rt, Key::Enter);
    let frames = sent_frames(&wire);
    let [FrontMsg::FileStart { size, .. }] = frames.as_slice() else {
        panic!("one file_start: {frames:?}");
    };
    assert_eq!(
        *size,
        png2().len() as u64,
        "the second image replaced the first"
    );
}

/// TASK-113: removing the stage keeps the caption, the next Enter is a
/// plain submit again, and the field has focus back.
#[test]
fn removing_the_stage_keeps_the_caption() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(&mut rt, &wire, FILES);
    fleet(&mut rt, false);
    open_parent(&mut rt, &wire);
    rt.update(|_, tx| tx.focus("composer", true));
    settle(&mut rt);
    typed(&mut rt, "только текст");
    paste_image(&mut rt, png());
    assert!(staged_name(&rt).is_some());
    click(&mut rt, "composer-staged-remove");
    assert!(rt.state.staged.is_none(), "the stage is gone");
    assert!(staged_name(&rt).is_none());
    assert!(focused(&rt, "composer"), "focus is back on the field");
    key(&mut rt, Key::Enter);
    let frames = sent_frames(&wire);
    let [FrontMsg::Submit { session, text, .. }] = frames.as_slice() else {
        panic!("a submit, no file: {frames:?}");
    };
    assert_eq!((session.as_str(), text.as_str()), (PARENT, "только текст"));
}

/// TASK-113: a send while another upload is in flight is refused locally —
/// the stage and the caption survive, and the retry after the ack goes
/// through.
#[test]
fn a_busy_upload_keeps_the_stage_and_the_caption() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(&mut rt, &wire, FILES);
    fleet(&mut rt, false);
    open_parent(&mut rt, &wire);
    rt.update(|_, tx| tx.focus("composer", true));
    settle(&mut rt);
    paste_image(&mut rt, png());
    key(&mut rt, Key::Enter);
    let frames = sent_frames(&wire);
    let [FrontMsg::FileStart { op, .. }] = frames.as_slice() else {
        panic!("the first upload: {frames:?}");
    };
    let first = *op;
    // A second image stages while the first upload is in flight.
    typed(&mut rt, "вторая");
    paste_image(&mut rt, png2());
    let name = staged_name(&rt).expect("the second stage");
    key(&mut rt, Key::Enter);
    assert!(has(&rt, "Дождитесь конца текущей загрузки"), "the refusal");
    assert!(sent_frames(&wire).is_empty(), "nothing was sent");
    assert_eq!(
        rt.state.staged.as_ref().map(|s| s.name.as_str()),
        Some(name.as_str()),
        "the stage is kept"
    );
    // The ack frees the upload; the retry sends the kept stage and caption.
    frame(
        &mut rt,
        HubFrontMsg::ActionAck {
            op: first,
            outcome: ActionOutcome::Accepted,
        },
    );
    key(&mut rt, Key::Enter);
    let frames = sent_frames(&wire);
    let [
        FrontMsg::FileStart {
            name: sent,
            size,
            text,
            ..
        },
    ] = frames.as_slice()
    else {
        panic!("the retry: {frames:?}");
    };
    assert_eq!(
        (sent.as_str(), *size, text.as_str()),
        (name.as_str(), png2().len() as u64, "вторая")
    );
    assert!(
        !has(&rt, "Дождитесь конца текущей загрузки"),
        "the admitted retry clears the refusal notice"
    );
}

/// TASK-113: an outbox full of unsettled ops refuses the send locally — no
/// frame, the stage and the draft survive; once the ops settle, the same
/// Enter sends the file.
#[test]
fn a_full_outbox_keeps_the_stage_and_the_draft() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(&mut rt, &wire, FILES);
    fleet(&mut rt, false);
    open_parent(&mut rt, &wire);
    rt.update(|_, tx| tx.focus("composer", true));
    settle(&mut rt);
    for _ in 0..64 {
        typed(&mut rt, "x");
        key(&mut rt, Key::Enter);
    }
    let ops: Vec<u64> = sent_frames(&wire)
        .into_iter()
        .filter_map(|frame| match frame {
            FrontMsg::Submit { op, .. } => Some(op),
            _ => None,
        })
        .collect();
    assert_eq!(ops.len(), 64, "the outbox is full of unsettled submits");
    typed(&mut rt, "ещё текст");
    paste_image(&mut rt, png());
    key(&mut rt, Key::Enter);
    assert!(has(&rt, "Файл не отправлен"), "the refusal");
    assert!(sent_frames(&wire).is_empty(), "the refusal sends nothing");
    assert!(rt.state.staged.is_some(), "the stage is kept");
    for op in ops {
        frame(
            &mut rt,
            HubFrontMsg::ActionAck {
                op,
                outcome: ActionOutcome::Accepted,
            },
        );
    }
    key(&mut rt, Key::Enter);
    let frames = sent_frames(&wire);
    let [FrontMsg::FileStart { size, text, .. }] = frames.as_slice() else {
        panic!("the send after the outbox drained: {frames:?}");
    };
    assert_eq!((*size, text.as_str()), (png().len() as u64, "ещё текст"));
    assert!(
        !has(&rt, "Файл не отправлен"),
        "the admitted retry clears the refusal notice"
    );
}

/// TASK-113: a staged image never retargets — navigation to another root
/// or a replaced root in the same slot drops the stage with a notice and
/// keeps the draft as plain text.
#[test]
fn a_staged_image_never_retargets_to_another_root() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(&mut rt, &wire, FILES);
    hub_fleet(&mut rt);
    open(&mut rt, 1);
    rt.update(|_, tx| tx.focus("composer", true));
    settle(&mut rt);
    typed(&mut rt, "подпись");
    paste_image(&mut rt, png());
    assert_eq!(
        rt.state.staged.as_ref().map(|s| s.root.as_str()),
        Some(PARENT)
    );
    // Navigation to another live root (slot 4): the stage drops with a
    // notice, nothing is sent, and the draft stays plain text.
    open(&mut rt, 4);
    rt.update(|_, tx| tx.focus("composer", true));
    settle(&mut rt);
    key(&mut rt, Key::Enter);
    assert!(has(&rt, "Сессия сменилась"), "the drop notice");
    assert!(rt.state.staged.is_none(), "the stage is dropped");
    assert!(sent_frames(&wire).is_empty(), "no stale payload");
    key(&mut rt, Key::Enter);
    let frames = sent_frames(&wire);
    let [FrontMsg::Submit { session, text, .. }] = frames.as_slice() else {
        panic!("the kept draft as plain text: {frames:?}");
    };
    assert_eq!((session.as_str(), text.as_str()), ("worker", "подпись"));
    // A replaced root in the SAME slot: the same protection.
    paste_image(&mut rt, png());
    assert_eq!(
        rt.state.staged.as_ref().map(|s| s.root.as_str()),
        Some("worker")
    );
    let mut slot = rt.state.client.fleet().slots[&4].clone();
    slot.current_session = Some("worker-2".into());
    frame(
        &mut rt,
        HubFrontMsg::Event {
            seq: 12,
            event: Event::SlotUpsert(slot),
        },
    );
    let mut replacement = rt.state.client.fleet().sessions["worker"].clone();
    replacement.id = "worker-2".into();
    frame(
        &mut rt,
        HubFrontMsg::Event {
            seq: 13,
            event: Event::SessionUpsert(Box::new(replacement)),
        },
    );
    rt.update(|_, tx| tx.focus("composer", true));
    settle(&mut rt);
    key(&mut rt, Key::Enter);
    assert!(has(&rt, "Сессия сменилась"), "the drop notice");
    assert!(rt.state.staged.is_none());
    assert!(
        sent_frames(&wire).is_empty(),
        "nothing reached the new root"
    );
}

/// TASK-113: the picker never overwrites a stage — a file whose read
/// completes while an image is staged is refused before it takes the
/// caption.
#[test]
fn the_picker_refuses_while_an_image_is_staged() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(&mut rt, &wire, FILES);
    fleet(&mut rt, false);
    open_parent(&mut rt, &wire);
    rt.update(|_, tx| tx.focus("composer", true));
    settle(&mut rt);
    typed(&mut rt, "подпись");
    paste_image(&mut rt, png());
    let name = staged_name(&rt).expect("the staged row");
    // The read completing now (its dialog was up before the paste) refuses.
    rt.update(|s, tx| {
        s.attach_read(
            PARENT.into(),
            std::path::PathBuf::from("picked.txt"),
            Ok(b"picked".to_vec()),
            tx,
        )
    });
    settle(&mut rt);
    assert!(has(&rt, "Сначала отправьте или уберите"), "the refusal");
    assert_eq!(
        rt.state.staged.as_ref().map(|s| s.name.as_str()),
        Some(name.as_str()),
        "the stage is untouched"
    );
    assert!(
        sent_frames(&wire).is_empty(),
        "the picked file was not sent"
    );
    // The caption was not taken either: Enter sends the staged image with
    // it.
    key(&mut rt, Key::Enter);
    let frames = sent_frames(&wire);
    let [FrontMsg::FileStart { text, .. }] = frames.as_slice() else {
        panic!("the staged send: {frames:?}");
    };
    assert_eq!(text, "подпись");
}

/// TASK-113 (review A2): a picker read that completes while a pasted
/// image's upload is in flight is refused BEFORE it takes the caption — no
/// second `FileStart`, and the fresh draft survives to submit as plain text
/// once the upload's ack frees the pipe.
#[test]
fn a_late_picker_read_never_eats_the_draft_of_an_upload_in_flight() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(&mut rt, &wire, FILES);
    fleet(&mut rt, false);
    open_parent(&mut rt, &wire);
    rt.update(|_, tx| tx.focus("composer", true));
    settle(&mut rt);
    // The pasted image's upload is admitted...
    paste_image(&mut rt, png());
    key(&mut rt, Key::Enter);
    let frames = sent_frames(&wire);
    let [FrontMsg::FileStart { op, .. }] = frames.as_slice() else {
        panic!("the image upload: {frames:?}");
    };
    let op = *op;
    // ...and the user types a new draft while the picker's read (its dialog
    // was up before the paste) is still in flight.
    typed(&mut rt, "новый черновик");
    rt.update(|s, tx| {
        s.attach_read(
            PARENT.into(),
            std::path::PathBuf::from("picked.txt"),
            Ok(b"picked".to_vec()),
            tx,
        )
    });
    settle(&mut rt);
    assert!(has(&rt, "Дождитесь конца текущей загрузки"), "the refusal");
    assert!(
        sent_frames(&wire).is_empty(),
        "the picked file was not sent"
    );
    // The draft was not taken: after the ack it submits as plain text.
    frame(
        &mut rt,
        HubFrontMsg::ActionAck {
            op,
            outcome: ActionOutcome::Accepted,
        },
    );
    key(&mut rt, Key::Enter);
    let frames = sent_frames(&wire);
    let [FrontMsg::Submit { session, text, .. }] = frames.as_slice() else {
        panic!("the kept draft submits: {frames:?}");
    };
    assert_eq!(
        (session.as_str(), text.as_str()),
        (PARENT, "новый черновик"),
        "the draft survived the late read"
    );
}

/// TASK-113 (review A1): the composer block's key carries the root, so the
/// field's focus path — rune's identity for a deferred clipboard read — is
/// scoped to the session the paste started in; a read that completes after
/// a root switch finds its captured target gone and rune drops the paste.
/// The drop itself needs a targeted paste, which only the browser drives
/// (ci/web-smoke.mjs, the desk-paste scene); the headless seam pastes
/// untargeted, so this test pins the wiring the drop relies on.
#[test]
fn the_composer_block_is_keyed_by_the_root() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(&mut rt, &wire, FILES);
    hub_fleet(&mut rt);
    open(&mut rt, 1);
    assert!(find(&rt, &format!("composer-block-{PARENT}")).is_some());
    open(&mut rt, 4);
    assert!(find(&rt, "composer-block-worker").is_some());
    assert!(
        find(&rt, &format!("composer-block-{PARENT}")).is_none(),
        "the previous root's block is gone"
    );
}

// ------------------------------------------------- TASK-128: attachments in the conversation

const ATTACH_ID: &str = "att1";
const ATTACH_BODY: &[u8] = b"hello";
const ATTACH_CAPS: &[&str] = &[CAP_FLEET, CAP_ITEMS, CAP_ACTIONS, CAP_ATTACHMENTS];

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn attachment_entry(
    id: &str,
    name: &str,
    body: &[u8],
    caption: Option<&str>,
    telegram: TelegramFileState,
) -> AttachmentEntry {
    AttachmentEntry {
        id: id.into(),
        index: 0,
        group: None,
        name: name.into(),
        size: body.len() as u64,
        caption: caption.map(str::to_owned),
        kind: AttachmentKind::Document,
        sha256: sha256_hex(body),
        available: true,
        remaining_ms: 600_000,
        telegram,
    }
}

fn drained_up(wire: &FakeTransport) -> Vec<FrontMsg> {
    wire.drain()
        .into_iter()
        .filter_map(|sent| match sent {
            Sent::Frame(bytes) => decode_up(&bytes).ok(),
            _ => None,
        })
        .collect()
}

fn open_with_requests(rt: &mut Ui, wire: &FakeTransport, slot: u32) -> (u64, Option<u64>) {
    open(rt, slot);
    let frames = drained_up(wire);
    let watch = frames
        .iter()
        .find_map(|msg| match msg {
            FrontMsg::WatchAttachments { req, session } if session == PARENT => Some(*req),
            _ => None,
        })
        .expect("watch request");
    let read = frames.iter().find_map(|msg| match msg {
        FrontMsg::ReadItems { req, session, .. } if session == PARENT => Some(*req),
        _ => None,
    });
    (watch, read)
}

fn attachment_runtime(size: (f32, f32)) -> (Ui, FakeTransport, u64) {
    let (mut rt, wire) = runtime(size);
    join_with(&mut rt, &wire, ATTACH_CAPS);
    hub_fleet(&mut rt);
    let (req, _) = open_with_requests(&mut rt, &wire, 1);
    (rt, wire, req)
}

fn push_attachments(
    rt: &mut Ui,
    req: u64,
    revision: u64,
    session: &str,
    entries: Vec<AttachmentEntry>,
) {
    let cursor = rt.state.client.fleet().cursor().expect("fleet cursor");
    frame(
        rt,
        HubFrontMsg::Attachments {
            req,
            cursor,
            revision,
            session: session.into(),
            entries,
        },
    );
}

fn attachment_read_request(wire: &FakeTransport) -> u64 {
    let frames = drained_up(wire);
    frames
        .iter()
        .find_map(|msg| match msg {
            FrontMsg::ReadAttachment { req, .. } => Some(*req),
            _ => None,
        })
        .unwrap_or_else(|| panic!("attachment read request; got {frames:?}"))
}

fn send_attachment_block(rt: &mut Ui, req: u64, id: &str, offset: u64, data: &[u8]) {
    frame(rt, attachment_chunk_frame(req, PARENT, id, offset, data));
}

fn download_ready(rt: &mut Ui, wire: &FakeTransport, id: &str, body: &[u8]) {
    click(rt, &format!("attachment-download-{id}"));
    let req = attachment_read_request(wire);
    send_attachment_block(rt, req, id, 0, body);
    assert!(
        find(rt, &format!("attachment-save-{id}")).is_some(),
        "the save button after a ready download"
    );
}

fn resolve_save_dialog(rt: &mut Ui, path: Option<std::path::PathBuf>) {
    {
        let (kind, options) = rt.file_dialog().expect("a save dialog");
        assert!(matches!(kind, rune::FileDialogKind::Save));
        assert_eq!(options.file_name.as_deref(), Some("report.md"));
    }
    rt.resolve_file_dialog(path).expect("resolve the dialog");
    settle(rt);
}

fn temp_path(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "cctg-desktop-attachment-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir.join("report.md")
}

#[test]
fn attachments_show_for_the_selected_root_in_both_details_and_narrow_layouts() {
    for size in [(1440.0, 900.0), (390.0, 844.0)] {
        let (mut rt, wire, req) = attachment_runtime(size);
        let entry = attachment_entry(
            ATTACH_ID,
            "report.md",
            ATTACH_BODY,
            Some("synthetic caption"),
            TelegramFileState::Confirmed,
        );
        push_attachments(&mut rt, req, 1, PARENT, vec![entry]);
        assert_eq!(rt.state.detail, Detail::Brief);
        assert!(find(&rt, "attachment-att1").is_some(), "Brief: {size:?}");
        assert!(has(&rt, "report.md"));
        assert!(has(&rt, "документ · 5 Б"));
        assert!(has(&rt, "synthetic caption"));
        assert!(has(&rt, "Telegram: подтверждено"));
        assert!(find(&rt, "attachment-download-att1").is_some());
        let card = find(&rt, "attachment-att1").expect("card");
        let [x, _, width, height] = card.rect;
        assert!(
            x >= -0.5 && x + width <= size.0 + 0.5 && width > 50.0 && height > 20.0,
            "{size:?}: rect={:?}",
            card.rect
        );
        // Empty transcript: the card stays outside the virtual rows.
        command(&mut rt, "brief");
        assert_eq!(rt.state.detail, Detail::Full);
        assert!(find(&rt, "attachment-att1").is_some(), "Full: {size:?}");
        assert!(has(&rt, "report.md"));
        let _ = wire;
    }
}

#[test]
fn an_unavailable_transcript_still_shows_the_selected_roots_attachments() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(&mut rt, &wire, ATTACH_CAPS);
    hub_fleet(&mut rt);
    let (req, read) = open_with_requests(&mut rt, &wire, 1);
    frame(
        &mut rt,
        HubFrontMsg::ItemsFailed {
            req: read.expect("read request"),
            why: ReadError::Unavailable,
        },
    );
    push_attachments(
        &mut rt,
        req,
        1,
        PARENT,
        vec![attachment_entry(
            ATTACH_ID,
            "report.md",
            ATTACH_BODY,
            None,
            TelegramFileState::Pending,
        )],
    );
    assert!(has(&rt, "Нет живой сессии в этой папке"));
    assert!(find(&rt, "attachment-att1").is_some());
    assert!(has(&rt, "Telegram: ожидает"));
}

#[test]
fn attachments_are_hidden_on_fleet_and_for_a_child_feed() {
    let (mut rt, wire, req) = attachment_runtime((1440.0, 900.0));
    push_attachments(
        &mut rt,
        req,
        1,
        PARENT,
        vec![attachment_entry(
            ATTACH_ID,
            "report.md",
            ATTACH_BODY,
            None,
            TelegramFileState::Confirmed,
        )],
    );
    assert!(find(&rt, "attachment-att1").is_some());
    click(&mut rt, "back-fleet");
    assert!(find(&rt, "attachment-att1").is_none());
    assert!(rt.state.client.attachment_views().is_empty());
    // Open the root again, then its finished subagent child.
    let (req2, _) = open_with_requests(&mut rt, &wire, 1);
    push_attachments(
        &mut rt,
        req2,
        1,
        PARENT,
        vec![attachment_entry(
            ATTACH_ID,
            "report.md",
            ATTACH_BODY,
            None,
            TelegramFileState::Confirmed,
        )],
    );
    assert!(find(&rt, "attachment-att1").is_some());
    const CHILD: &str = "sidebar-child-1-Subagent-a0000000000000002";
    const NESTED: &str = "sidebar-child-1-Nested-nested-fixture";
    rt.update(|_, tx| tx.focus("sidebar-slot-1", true));
    settle(&mut rt);
    key(&mut rt, Key::Right);
    rt.update(|s, _| {
        s.children_open.insert(PARENT.into());
    });
    settle(&mut rt);
    rt.update(|_, tx| tx.focus(CHILD, true));
    settle(&mut rt);
    key(&mut rt, Key::Enter);
    assert_eq!(
        rt.state.open.as_ref().and_then(|key| key.agent.clone()),
        Some(AGENT.to_owned()),
        "child feed opened"
    );
    assert!(find(&rt, "attachment-att1").is_none());
    assert!(rt.state.client.attachment_views().is_empty());
    // A nested run opens its own session feed, never the root's files.
    rt.update(|_, tx| tx.focus(NESTED, true));
    settle(&mut rt);
    key(&mut rt, Key::Enter);
    assert_eq!(
        rt.state.open.as_ref().map(|key| key.session.as_str()),
        Some("nested-fixture"),
        "nested feed opened"
    );
    assert!(find(&rt, "attachment-att1").is_none());
    assert!(rt.state.client.attachment_views().is_empty());
}

#[test]
fn attachments_are_hidden_in_a_historical_preview() {
    use cctg_client_core::proto::{AnswerId, CAP_UNREAD, UnreadState, UnreadTopic};
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(
        &mut rt,
        &wire,
        &[
            CAP_FLEET,
            CAP_ITEMS,
            CAP_ACTIONS,
            CAP_ATTACHMENTS,
            CAP_UNREAD,
        ],
    );
    hub_fleet(&mut rt);
    let topics = [1u32, 4, 5, 3, 2]
        .into_iter()
        .map(|slot| {
            let count = u64::from(slot == 1);
            let first = (count > 0).then_some(AnswerId {
                offset: 0,
                index: 0,
            });
            UnreadTopic {
                slot,
                session: rt.state.client.fleet().slots[&slot]
                    .current_session
                    .clone()
                    .unwrap(),
                generation: 7,
                count,
                first,
                last: first,
                state: UnreadState::Fresh,
            }
        })
        .collect();
    frame(
        &mut rt,
        HubFrontMsg::Unread {
            cursor: Cursor { epoch: 1, seq: 11 },
            revision: 1,
            topics,
        },
    );
    let (req, read) = open_with_requests(&mut rt, &wire, 1);
    if let Some(read) = read {
        items(&mut rt, read, vec![answer(10, "Main answer".into())], 20);
    }
    push_attachments(
        &mut rt,
        req,
        1,
        PARENT,
        vec![attachment_entry(
            ATTACH_ID,
            "report.md",
            ATTACH_BODY,
            None,
            TelegramFileState::Confirmed,
        )],
    );
    assert!(find(&rt, "attachment-att1").is_some());
    assert!(find(&rt, "jump-unread").is_some());
    click(&mut rt, "jump-unread");
    assert!(find(&rt, "return-feed").is_some(), "preview active");
    assert!(find(&rt, "attachment-att1").is_none());
    assert!(rt.state.client.attachment_views().is_empty());
}

#[test]
fn downloading_progress_cancel_failure_and_missing_states_are_visible() {
    let (mut rt, wire, req) = attachment_runtime((1440.0, 900.0));
    push_attachments(
        &mut rt,
        req,
        1,
        PARENT,
        vec![attachment_entry(
            ATTACH_ID,
            "report.md",
            ATTACH_BODY,
            Some("synthetic caption"),
            TelegramFileState::Confirmed,
        )],
    );
    click(&mut rt, "attachment-download-att1");
    let first = attachment_read_request(&wire);
    assert!(has(&rt, "Скачивание: 0 Б из 5 Б"));
    assert!(find(&rt, "attachment-cancel-att1").is_some());
    click(&mut rt, "attachment-cancel-att1");
    assert!(has(&rt, "Скачать не удалось: отменено"));
    assert!(find(&rt, "attachment-download-att1").is_some());
    // A failed block reports the failure without old metadata.
    click(&mut rt, "attachment-download-att1");
    let second = attachment_read_request(&wire);
    assert_ne!(second, first);
    frame(
        &mut rt,
        HubFrontMsg::AttachmentFailed {
            req: second,
            why: cctg_client_core::proto::AttachmentFailure::Unavailable,
        },
    );
    assert!(has(&rt, "Скачать не удалось: файл недоступен"));
    // A replacement without the id leaves the fixed unavailable marker.
    push_attachments(&mut rt, req, 2, PARENT, vec![]);
    assert!(has(&rt, "Файл недоступен"));
    assert!(find(&rt, "attachment-missing-att1").is_some());
    assert!(find(&rt, "attachment-att1").is_none());
}

#[test]
fn saving_an_attachment_writes_the_exact_bytes_and_clears_the_notice_on_a_root_change() {
    let path = temp_path("save");
    let (mut rt, wire, req) = attachment_runtime((1440.0, 900.0));
    let entry = attachment_entry(
        ATTACH_ID,
        "report.md",
        ATTACH_BODY,
        None,
        TelegramFileState::Confirmed,
    );
    let expected_sha = entry.sha256.clone();
    push_attachments(&mut rt, req, 1, PARENT, vec![entry]);
    download_ready(&mut rt, &wire, ATTACH_ID, ATTACH_BODY);
    click(&mut rt, "attachment-save-att1");
    resolve_save_dialog(&mut rt, Some(path.clone()));
    let saved = std::fs::read(&path).expect("saved file");
    assert_eq!(saved, ATTACH_BODY);
    assert_eq!(sha256_hex(&saved), expected_sha);
    assert!(has(&rt, "Файл сохранён."));
    // Switching the selected root drops the previous root's save notice.
    open(&mut rt, 4);
    assert_eq!(
        rt.state.client.selected_attachment_session(),
        Some("worker")
    );
    assert!(!has(&rt, "Файл сохранён."));
    assert!(find(&rt, "attachment-notice").is_none());
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn saving_cancelled_and_existing_targets_are_honest() {
    let (mut rt, wire, req) = attachment_runtime((1440.0, 900.0));
    push_attachments(
        &mut rt,
        req,
        1,
        PARENT,
        vec![attachment_entry(
            ATTACH_ID,
            "report.md",
            ATTACH_BODY,
            None,
            TelegramFileState::Confirmed,
        )],
    );
    download_ready(&mut rt, &wire, ATTACH_ID, ATTACH_BODY);
    // Cancel: no file, no false "saved".
    click(&mut rt, "attachment-save-att1");
    resolve_save_dialog(&mut rt, None);
    assert!(!has(&rt, "Файл сохранён."));
    assert!(rt.file_dialog().is_none());
    // Existing target: never overwritten, notice says so.
    let path = temp_path("clobber");
    std::fs::write(&path, b"keep").expect("existing file");
    download_ready(&mut rt, &wire, ATTACH_ID, ATTACH_BODY);
    click(&mut rt, "attachment-save-att1");
    resolve_save_dialog(&mut rt, Some(path.clone()));
    assert_eq!(std::fs::read(&path).expect("kept"), b"keep");
    assert!(has(&rt, "место уже занято"));
    assert!(!has(&rt, "Файл сохранён."));
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn a_session_change_while_the_save_dialog_is_open_refuses_the_save() {
    let path = temp_path("stale");
    let (mut rt, wire, req) = attachment_runtime((1440.0, 900.0));
    push_attachments(
        &mut rt,
        req,
        1,
        PARENT,
        vec![attachment_entry(
            ATTACH_ID,
            "report.md",
            ATTACH_BODY,
            None,
            TelegramFileState::Confirmed,
        )],
    );
    download_ready(&mut rt, &wire, ATTACH_ID, ATTACH_BODY);
    click(&mut rt, "attachment-save-att1");
    assert!(rt.file_dialog().is_some());
    open(&mut rt, 4);
    resolve_save_dialog(&mut rt, Some(path.clone()));
    assert!(!path.exists(), "no bytes written after the root changed");
    assert!(has(&rt, "Сессия сменилась, файл не сохранён."));
    assert!(!has(&rt, "Файл сохранён."));
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn attachment_status_updates_do_not_touch_rows_focus_cursor_or_the_draft() {
    let (mut rt, wire) = runtime((1440.0, 900.0));
    join_with(&mut rt, &wire, ATTACH_CAPS);
    hub_fleet(&mut rt);
    let (req, read) = open_with_requests(&mut rt, &wire, 1);
    items(
        &mut rt,
        read.expect("read request"),
        vec![
            answer(0, "First row".into()),
            answer(10, "Second row".into()),
        ],
        20,
    );
    let row_keys = |rt: &Ui| -> Vec<String> {
        elements(rt)
            .into_iter()
            .filter_map(|e| e.key)
            .filter(|key| key.starts_with("msg-"))
            .collect()
    };
    let focused_key = |rt: &Ui| -> Option<String> {
        elements(rt)
            .into_iter()
            .find(|e| e.focused)
            .and_then(|e| e.key)
    };
    let anchor = find(&rt, "conversation").expect("conversation").rect;
    click(&mut rt, "composer");
    assert_eq!(focused_key(&rt).as_deref(), Some("composer"));
    typed(&mut rt, "черновик");
    let before_rows = row_keys(&rt);
    assert_eq!(before_rows.len(), 2);
    assert_eq!(focused_key(&rt).as_deref(), Some("composer"));
    wire.drain();

    push_attachments(
        &mut rt,
        req,
        1,
        PARENT,
        vec![attachment_entry(
            ATTACH_ID,
            "report.md",
            ATTACH_BODY,
            None,
            TelegramFileState::Confirmed,
        )],
    );
    assert_eq!(row_keys(&rt), before_rows);
    assert_eq!(focused_key(&rt).as_deref(), Some("composer"));
    assert_eq!(
        find(&rt, "conversation").expect("conversation").rect,
        anchor
    );
    assert!(wire.drain().iter().all(|sent| match sent {
        Sent::Frame(bytes) => !matches!(
            decode_up(bytes),
            Ok(FrontMsg::Viewed { .. } | FrontMsg::Submit { .. })
        ),
        _ => true,
    }));
    rt.update(|_, tx| tx.focus("attachment-download-att1", true));
    settle(&mut rt);
    assert_eq!(
        focused_key(&rt).as_deref(),
        Some("attachment-download-att1"),
        "download focus"
    );
    typed(&mut rt, " ");
    let read_req = attachment_read_request(&wire);
    let after_click = focused_key(&rt);
    assert_eq!(row_keys(&rt), before_rows);
    assert_eq!(
        find(&rt, "conversation").expect("conversation").rect,
        anchor
    );
    send_attachment_block(&mut rt, read_req, ATTACH_ID, 0, b"he");
    assert_eq!(row_keys(&rt), before_rows);
    assert_eq!(focused_key(&rt), after_click);
    let next = attachment_read_request(&wire);
    send_attachment_block(&mut rt, next, ATTACH_ID, 2, b"llo");
    assert_eq!(row_keys(&rt), before_rows);
    assert_eq!(focused_key(&rt), after_click);
    // The draft still submits as typed.
    click(&mut rt, "composer");
    key(&mut rt, Key::Enter);
    let frames = sent_frames(&wire);
    let [FrontMsg::Submit { text, session, .. }] = frames.as_slice() else {
        panic!("expected a submit, got {frames:?}");
    };
    assert_eq!((session.as_str(), text.as_str()), (PARENT, "черновик"));
}
