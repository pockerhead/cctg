//! Frontend actions end to end (TASK-107): prompts, permission decides,
//! question answers and console commands from a client, against the real
//! `Slots` actor, the fake Telegram and fake or real agents. The harness
//! is `tests/common/front.rs` (shared with `front_e2e.rs`).

use std::time::Duration;

use cctg::fleet::Behavior;
use cctg::hub::chat::GroupChat;
use cctg::hub::groups::KnownGroups;
use cctg::hub::permissions;
use cctg::hub::slots::Control;
use cctg::hub::updates::{Routed, route_batch};
use cctg::wire::{self, AgentMsg, HookEvent, HubMsg};
use cctg_front::proto::{ActionOutcome, FrontMsg, HubFrontMsg, RefusalKind};
use serde_json::json;

mod common;
#[path = "common/front.rs"]
mod front;
use front::*;

/// A button press of the topic's permission prompt, as the poll routes it.
fn press(update_id: i64, request: &str, message_id: i64) -> serde_json::Value {
    json!({ "update_id": update_id, "callback_query": {
        "id": format!("q{update_id}"),
        "from": { "id": ANNA, "is_bot": false, "first_name": "x" },
        "chat_instance": "c",
        "data": permissions::callback_data(wire::Behavior::Allow, request),
        "message": {
            "message_id": message_id, "message_thread_id": THREAD, "is_topic_message": true,
            "date": 1, "text": "prompt",
            "chat": { "id": GROUP_ID, "type": "supergroup", "is_forum": true },
        },
    }})
}

/// Route the press into the slots actor, as the hub's poll loop would.
fn press_in_topic(hub: &Hub, update_id: i64, request: &str, message_id: i64) {
    let groups = KnownGroups::of([GroupChat::of(GROUP_ID)]);
    let (_, routed) = route_batch(
        vec![press(update_id, request, message_id)],
        None,
        &groups,
        &owners(),
    );
    for item in routed {
        if let Routed::Callback(input) = item {
            hub._control
                .as_ref()
                .unwrap()
                .send(Control::Callback(input))
                .unwrap();
        }
    }
}

/// The next console command the hub sent this agent.
async fn command(agent: &mut Client) -> (u64, String) {
    let find = async {
        loop {
            match agent.hub_frame().await {
                Some(HubMsg::ConsoleCommand { command_id, text }) => return (command_id, text),
                Some(_) => {}
                None => panic!("the agent link ended"),
            }
        }
    };
    tokio::time::timeout(WAIT, find)
        .await
        .expect("a console command in time")
}

async fn typed(agent: &mut Client, command_id: u64, outcome: wire::CommandOutcome) {
    wire::write_msg(
        agent.stream.get_mut(),
        &AgentMsg::ConsoleCommandTyped {
            command_id,
            outcome,
            panel: None,
        },
    )
    .await
    .unwrap();
}

/// The next verdict the hub sent this agent.
async fn verdict(agent: &mut Client) -> String {
    let find = async {
        loop {
            match agent.hub_frame().await {
                Some(HubMsg::PermissionVerdict { request_id, .. }) => return request_id,
                Some(_) => {}
                None => panic!("the agent link ended"),
            }
        }
    };
    tokio::time::timeout(WAIT, find)
        .await
        .expect("a verdict in time")
}

/// A permission prompt of the fake agent; the topic's message id of it.
/// `after`: the id of the previous prompt, so a new one is waited for.
async fn ask_permission(agent: &mut Client, hub: &Hub, request: &str, after: Option<i64>) -> i64 {
    wire::write_msg(
        agent.stream.get_mut(),
        &AgentMsg::PermissionRequest(wire::PermissionRequest {
            request_id: request.into(),
            tool_name: "Bash".into(),
            description: "run the tests".into(),
            input_preview: "cargo test".into(),
        }),
    )
    .await
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(id) = hub.fake.permission_message()
            && Some(id) != after
        {
            return id;
        }
        if std::time::Instant::now() > deadline {
            let log = hub.fake.log.lock().unwrap();
            panic!("the permission prompt in the topic; ops: {:?}", *log);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Criterion: a prompt from a WS client and from a TCP client reaches the
/// selected session, once each, with the frontend origin.
#[tokio::test]
async fn prompts_from_tcp_and_ws_reach_the_same_session() {
    let book = book("fa-prompts");
    let hub = slots_hub(&book.devices, "fa-prompts").await;
    let (ws_hub, _cert, task) = ws_listen(hub.front.clone()).await;
    let session = "aaaaaaaa-0000-4000-8000-0000000000b1";
    let (mut tcp, _, _) = Client::attached(&hub.agent, &book.first).await;
    let mut ws = WsClient::hello(&ws_hub, &book.second).await;
    ws.attach(None).await;
    assert!(matches!(ws.frame().await, HubFrontMsg::Attached { .. }));
    assert!(matches!(ws.frame().await, HubFrontMsg::Snapshot { .. }));
    let mut agent = live_session(&hub, &book, &mut tcp, session).await;
    tcp.send(&FrontMsg::Submit {
        op: 1,
        session: session.into(),
        text: "с tcp".into(),
        echo: None,
    })
    .await;
    ws.send(&FrontMsg::Submit {
        op: 2,
        session: session.into(),
        text: "с ws".into(),
        echo: None,
    })
    .await;
    // Two links race: the order of the inbounds is not pinned.
    let mut got = Vec::new();
    for _ in 0..2 {
        let (content, meta) = agent.inbound().await;
        assert_eq!(meta.get("origin").map(String::as_str), Some("frontend"));
        assert!(!meta.contains_key("message_id"), "no Telegram message");
        got.push(content);
    }
    got.sort();
    assert_eq!(got, ["с tcp", "с ws"]);
    assert_eq!(ack(&mut tcp, 1).await, ActionOutcome::Accepted);
    assert_eq!(ack(&mut ws, 2).await, ActionOutcome::Accepted);
    task.abort();
}

/// Criterion: the topic mirrors a client prompt exactly once, through the
/// transcript stream; the hub never posts it itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_prompt_mirrors_to_the_topic_once() {
    let book = book("fa-mirror");
    let hub = slots_hub(&book.devices, "fa-mirror").await;
    let work = work("fa-mirror");
    let hooks = hub.hooks.as_ref().unwrap();
    hooks
        .send(work.post(HookEvent::SessionStart {
            source: Some("startup".into()),
            claude_pid: Some(4242),
            parent_claude_pid: None,
        }))
        .await
        .unwrap();
    let _agent = start_agent(&hub, &book.agent, &work);
    let (mut client, _, _) = Client::attached(&hub.agent, &book.first).await;
    wait_channel(&mut client, &work.id).await;
    wait_until("the topic", || {
        hub.fake.created.load(std::sync::atomic::Ordering::SeqCst) == 1
    })
    .await;
    client
        .send(&FrontMsg::Submit {
            op: 1,
            session: work.id.clone(),
            text: "привет".into(),
            echo: None,
        })
        .await;
    assert_eq!(ack(&mut client, 1).await, ActionOutcome::Accepted);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        hub.fake.sends_with("> привет"),
        0,
        "the hub never posts a client prompt itself"
    );
    // Claude Code writes the channel record; the stream renders it.
    work.append(&format!(
        "{{\"type\":\"user\",\"isMeta\":true,\"message\":{{\"role\":\"user\",\"content\":\"<channel source=\\\"cctg\\\" origin=\\\"frontend\\\" frontend=\\\"{}\\\">привет</channel>\"}}}}\n",
        book.first_id
    ));
    wait_until("the mirror line", || hub.fake.sends_with("> привет") == 1).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(hub.fake.sends_with("> привет"), 1, "exactly once");
}

/// Criterion: a decide from the client and a press in the topic settle
/// once; the second side gets "already decided", in both orders.
#[tokio::test]
async fn a_decide_and_a_telegram_press_settle_once() {
    let book = book("fa-race");
    let hub = slots_hub(&book.devices, "fa-race").await;
    let session = "aaaaaaaa-0000-4000-8000-0000000000b2";
    let (mut client, _, _) = Client::attached(&hub.agent, &book.first).await;
    let mut agent = live_session(&hub, &book, &mut client, session).await;

    // The client first: its decide is the verdict, the press is told.
    let message = ask_permission(&mut agent, &hub, "qzxwv", None).await;
    let key = interaction(&mut client, "p0.").await;
    client
        .send(&FrontMsg::Decide {
            op: 1,
            key,
            behavior: Behavior::Allow,
        })
        .await;
    assert_eq!(verdict(&mut agent).await, "qzxwv");
    assert_eq!(ack(&mut client, 1).await, ActionOutcome::Accepted);
    press_in_topic(&hub, 1, "qzxwv", message);
    let mut answered = false;
    wait_until("the press answer", || {
        answered = hub.fake.log.lock().unwrap().iter().any(|(op, _)| {
            matches!(op, cctg::hub::scheduler::Op::AnswerCallback { text, .. }
                if text.as_deref() == Some(permissions::ANSWER_DECIDED))
        });
        answered
    })
    .await;
    let extra = tokio::time::timeout(Duration::from_millis(500), verdict(&mut agent)).await;
    assert!(extra.is_err(), "one verdict only");

    // The topic first: the press is the verdict, the client's decide is
    // refused as decided.
    let message = ask_permission(&mut agent, &hub, "wvxzq", Some(message)).await;
    press_in_topic(&hub, 2, "wvxzq", message);
    assert_eq!(verdict(&mut agent).await, "wvxzq");
    let key = interaction(&mut client, "p1.").await;
    client
        .send(&FrontMsg::Decide {
            op: 2,
            key,
            behavior: Behavior::Allow,
        })
        .await;
    assert_eq!(
        ack(&mut client, 2).await,
        ActionOutcome::Refused {
            kind: RefusalKind::Decided,
            notice: permissions::ANSWER_DECIDED.into(),
        }
    );
    let extra = tokio::time::timeout(Duration::from_millis(500), verdict(&mut agent)).await;
    assert!(extra.is_err(), "one verdict only");
}

/// Criterion: a `/`/`!` command from the client meets the console gates
/// and outcome mapping of the topic.
#[tokio::test]
async fn a_command_is_typed_or_refused_like_in_the_topic() {
    let book = book("fa-command");
    let hub = slots_hub(&book.devices, "fa-command").await;
    let session = "aaaaaaaa-0000-4000-8000-0000000000b3";
    let (mut client, _, _) = Client::attached(&hub.agent, &book.first).await;
    let mut agent = live_session(&hub, &book, &mut client, session).await;
    let submit = |op: u64, text: &str| FrontMsg::Submit {
        op,
        session: session.into(),
        text: text.into(),
        echo: None,
    };

    client.send(&submit(1, "! echo hi")).await;
    let (command_id, text) = command(&mut agent).await;
    assert_eq!(text, "! echo hi");
    typed(&mut agent, command_id, wire::CommandOutcome::Sent).await;
    assert_eq!(
        ack(&mut client, 1).await,
        ActionOutcome::Typed { panel: None }
    );

    client.send(&submit(2, "! draft")).await;
    let (command_id, _) = command(&mut agent).await;
    typed(&mut agent, command_id, wire::CommandOutcome::Draft).await;
    assert_eq!(
        ack(&mut client, 2).await,
        ActionOutcome::Refused {
            kind: RefusalKind::Invalid,
            notice: cctg::hub::console::DRAFT_NOTICE.into(),
        }
    );

    client.send(&submit(3, "! refused")).await;
    let (command_id, _) = command(&mut agent).await;
    typed(&mut agent, command_id, wire::CommandOutcome::Refused).await;
    assert_eq!(
        ack(&mut client, 3).await,
        ActionOutcome::Refused {
            kind: RefusalKind::Failed,
            notice: cctg::hub::console::REFUSED_NOTICE.into(),
        }
    );

    client.send(&submit(4, "! busy")).await;
    let (command_id, _) = command(&mut agent).await;
    typed(&mut agent, command_id, wire::CommandOutcome::AgentsRunning).await;
    assert_eq!(
        ack(&mut client, 4).await,
        ActionOutcome::Refused {
            kind: RefusalKind::Busy,
            notice: cctg::hub::console::AGENTS_NOTICE.into(),
        }
    );
}

/// Criterion: a prompt addressed to the session a successor replaced in
/// its slot is refused stale and reaches nobody.
#[tokio::test]
async fn a_submit_to_a_replaced_session_is_stale() {
    let book = book("fa-stale");
    let hub = slots_hub(&book.devices, "fa-stale").await;
    let (a, b) = (
        "aaaaaaaa-0000-4000-8000-0000000000b4",
        "aaaaaaaa-0000-4000-8000-0000000000b5",
    );
    let (mut client, _, _) = Client::attached(&hub.agent, &book.first).await;
    let agent_a = live_session(&hub, &book, &mut client, a).await;
    // A ends; B takes its slot.
    hub.hooks
        .as_ref()
        .unwrap()
        .send(cctg::wire::HookPost::new(
            "box".into(),
            a.into(),
            "/w".into(),
            String::new(),
            HookEvent::SessionEnd {
                reason: Some("clear".into()),
                claude_pid: None,
            },
        ))
        .await
        .unwrap();
    drop(agent_a);
    let mut agent_b = live_session(&hub, &book, &mut client, b).await;
    client
        .send(&FrontMsg::Submit {
            op: 1,
            session: a.into(),
            text: "старой сессии".into(),
            echo: None,
        })
        .await;
    assert_eq!(
        ack(&mut client, 1).await,
        ActionOutcome::Refused {
            kind: RefusalKind::Stale,
            notice: "В теме этой сессии уже работает новая: сообщение не отправлено.".into(),
        }
    );
    let extra = tokio::time::timeout(Duration::from_millis(500), agent_b.inbound()).await;
    assert!(extra.is_err(), "the successor got nothing");
}
