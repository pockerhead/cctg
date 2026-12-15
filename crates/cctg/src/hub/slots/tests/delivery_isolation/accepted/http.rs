//! The release gate observes physical Bot API calls, not actor submissions.
use super::*;
use crate::hub::api::{http_answer, test_api};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};

struct Call {
    method: String,
    body: Value,
    id: i64,
}

impl Call {
    fn to(&self, chat: Chat) -> bool {
        let id = match chat {
            Chat::Private(p) => p.expose(),
            Chat::Group(g) => g.expose(),
        };
        self.body["chat_id"] == id
    }

    fn post(&self, at: Place) -> bool {
        self.to(at.chat) && self.body["message_thread_id"].as_i64() == at.thread
    }
}

async fn receive(socket: TcpStream, id: i64) -> (TcpStream, Call) {
    let mut input = BufReader::new(socket);
    let mut line = String::new();
    input.read_line(&mut line).await.unwrap();
    let method = line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_owned();
    let mut length = None;
    loop {
        line.clear();
        assert_ne!(input.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((key, value)) = line.split_once(':')
            && key.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse::<usize>().ok();
        }
    }
    let mut bytes = vec![0; length.unwrap()];
    input.read_exact(&mut bytes).await.unwrap();
    let body = serde_json::from_slice(&bytes).unwrap();
    (input.into_inner(), Call { method, body, id })
}

async fn exercise(blocked: Place, healthy: Place, flood: bool) {
    let dir = TempDir::new("delivery-http");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = Arc::new(test_api(&format!(
        "http://{}",
        listener.local_addr().unwrap()
    )));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let record = calls.clone();
    let (release, mut held) = mpsc::channel::<TcpStream>(1);
    let server = tokio::spawn(async move {
        let mut first = true;
        for id in 1000.. {
            let (socket, _) = listener.accept().await.unwrap();
            let (mut socket, call) = receive(socket, id).await;
            let stall = first && call.to(blocked.chat);
            let rich = call.method == "sendRichMessage"
                && call.body["rich_message"]["markdown"]
                    .as_str()
                    .is_some_and(|s| s.len() > 4096);
            record.lock().unwrap().push(call);
            let answer = if stall {
                first = false;
                if !flood {
                    release.send(socket).await.unwrap();
                    continue;
                }
                http_answer(
                    "429 Too Many Requests",
                    "",
                    br#"{"ok":false,"error_code":429,"parameters":{"retry_after":33264}}"#,
                )
            } else if rich {
                http_answer(
                    "400 Bad Request",
                    "",
                    br#"{"ok":false,"error_code":400,"description":"RICH_MESSAGE_INVALID"}"#,
                )
            } else {
                http_answer(
                    "200 OK",
                    "",
                    json!({"ok":true,"result":{"message_id":id}})
                        .to_string()
                        .as_bytes(),
                )
            };
            socket.write_all(&answer).await.unwrap();
        }
    });
    let mut b = Bench::new(&dir, blocked.chat);
    let outbox = Outbox::per_chat(api.clone(), FAST.into(), FAST.into());
    b.slots.dispatch = delivery::Dispatch::new(outbox, b.slots.done_tx.clone());
    b.slots.options.status_every = Some(Duration::from_millis(50));
    b.slots.options.hold_answer = Duration::from_secs(30);
    b.slots
        .registry
        .person_mut(owner_chat())
        .settings
        .group
        .rich = true;
    let mut agent = connect_typing(&mut b.slots, 1);
    let conn = b.slots.conns.get_mut(&1).unwrap();
    conn.reads = true;
    conn.acks = true;
    if !flood {
        // B is private-only, on the same physical chat as A's primary.
        for i in 0..MAX_QUEUED_MESSAGES {
            b.slots.on_hook(&stop(B, Some(&format!("control {i}"))));
        }
        assert_eq!(b.slots.queued_for(Some(blocked.chat)), MAX_QUEUED_MESSAGES);
    }
    let h = Running::start(&dir, b).await;
    let find =
        |test: &dyn Fn(&Call) -> bool| calls.lock().unwrap().iter().find(|c| test(c)).map(|c| c.id);
    let status = || find(&|c| c.post(healthy) && c.body.get("reply_markup").is_some());
    h.wait(|| {
        status().is_some()
            && if flood {
                api.floods().count(StdInstant::now()) == 1
            } else {
                !held.is_empty()
            }
    })
    .await;
    let status_id = status().unwrap();
    h.post(&hook(A, HookEvent::UserPromptSubmit { prompt_id: None }))
        .await;
    h.wait(|| {
        find(&|c| {
            c.to(healthy.chat) && c.method == "editMessageText" && c.body["message_id"] == status_id
        })
        .is_some()
    })
    .await;

    let Control::Message(mut input) = group_by(71, "request", "owner", None) else {
        unreachable!()
    };
    input.chat = healthy.chat;
    input.thread_id = healthy.thread;
    h.control.send(Control::Message(input)).unwrap();
    let reacted = |emoji: &str| {
        find(&|c| {
            c.to(healthy.chat)
                && c.method == "setMessageReaction"
                && c.body["message_id"] == 71
                && c.body["reaction"][0]["emoji"] == emoji
        })
    };
    h.wait(|| reacted("👀").is_some()).await;
    let mut inbound = false;
    let mut read = false;
    while !inbound || !read {
        match agent.recv().await.unwrap() {
            HubMsg::Inbound { meta, .. } => {
                assert_eq!(meta["message_id"], "71");
                inbound = true;
            }
            HubMsg::TranscriptRead { from: Some(0), .. } => read = true,
            _ => {}
        }
    }
    h.agents
        .send(stream_chunk(
            A,
            0,
            vec![StreamLine {
                end: 1,
                items: vec![wire::StreamItem::Channel {
                    private: healthy.chat.is_private(),
                    thread_id: healthy.thread,
                    message_id: 71,
                    prompt_id: Some("turn".into()),
                }],
            }],
        ))
        .await
        .unwrap();
    h.wait(|| reacted("✍").is_some()).await;
    assert!(reacted("👀") < reacted("✍"));
    // Keep this read outstanding until the Stop has been admitted.
    assert!(matches!(
        agent.recv().await,
        Some(HubMsg::TranscriptRead { from: Some(1), .. })
    ));
    h.agents.send(permission(1, "abcde", "test")).await.unwrap();
    let prompt = || {
        find(&|c| {
            c.post(healthy)
                && c.body["reply_markup"]["inline_keyboard"][0][0]["callback_data"] == "allow:abcde"
        })
    };
    h.wait(|| prompt().is_some()).await;
    let prompt = prompt().unwrap();
    h.control
        .send(press_in(
            healthy.chat,
            healthy.thread.unwrap(),
            prompt,
            "allow:abcde",
        ))
        .unwrap();
    let HubMsg::PermissionVerdict {
        behavior: Behavior::Allow,
        verdict_id: Some(verdict_id),
        ..
    } = agent.recv().await.unwrap()
    else {
        panic!("expected one verdict")
    };
    h.agents
        .send(AgentEvent::Message {
            conn: 1,
            received_at: StdInstant::now(),
            msg: AgentMsg::PermissionAck { verdict_id },
        })
        .await
        .unwrap();
    h.wait(|| {
        find(&|c| {
            c.to(healthy.chat)
                && c.method == "editMessageText"
                && c.body["message_id"] == prompt
                && c.body["reply_markup"] == permissions::no_keyboard()
        })
        .is_some()
    })
    .await;
    let answer = table_answer(2);
    let parts = today_chunks(&answer);
    assert_eq!(parts.len(), 2);
    let post = hook(
        A,
        HookEvent::Stop {
            prompt_id: Some("turn".into()),
            last_assistant_message: Some(answer),
            background: None,
        },
    );
    h.post(&post).await;
    h.post(&post).await;
    h.agents
        .send(stream_chunk(
            A,
            1,
            vec![StreamLine {
                end: 2,
                items: vec![wire::StreamItem::TurnEnd],
            }],
        ))
        .await
        .unwrap();
    h.wait(|| {
        [healthy, b_200()]
            .into_iter()
            .all(|at| find(&|c| c.post(at) && c.body["text"] == parts[1].html).is_some())
    })
    .await;
    // A subsequent turn is a positive barrier for the duplicate Stop and
    // confirms the scheduler isn't stuck on the last fallback part.
    h.post(&stop(A, Some("following"))).await;
    assert!(matches!(
        agent.recv().await,
        Some(HubMsg::TranscriptRead { from: Some(2), .. })
    ));
    h.agents
        .send(stream_chunk(A, 2, turn_lines("next", 3, 4)))
        .await
        .unwrap();
    let following = |c: &Call| {
        c.body["text"] == "following" || c.body["rich_message"]["markdown"] == "following"
    };
    h.wait(|| {
        [healthy, b_200()]
            .into_iter()
            .all(|at| find(&|c| c.post(at) && following(c)).is_some())
    })
    .await;
    let _open = if flood {
        None
    } else {
        Some(held.recv().await.unwrap())
    };
    let all = std::mem::take(&mut *calls.lock().unwrap());
    let initial = &all.iter().find(|c| c.id == status_id).unwrap().body["text"];
    assert!(all.iter().any(|c| c.to(healthy.chat)
        && c.method == "editMessageText"
        && c.body["message_id"] == status_id
        && &c.body["text"] != initial));
    assert!(
        all.iter()
            .filter(|c| !c.to(private_owner()))
            .all(|c| !c.body.to_string().contains("control "))
    );
    assert_eq!(all.iter().filter(|c| c.to(blocked.chat)).count(), 1);
    assert_eq!(api.floods().count(StdInstant::now()), usize::from(flood));
    assert_eq!(
        all.iter()
            .filter(|c| c.method == "setMessageReaction")
            .count(),
        2
    );
    for at in [healthy, b_200()] {
        let sent: Vec<_> = all
            .iter()
            .filter(|c| {
                c.post(at)
                    && (c.body["rich_message"]["markdown"]
                        .as_str()
                        .is_some_and(|s| s.len() > 4096)
                        || parts.iter().any(|p| c.body["text"] == p.html))
            })
            .collect();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0].method, "sendRichMessage");
        for (c, part) in sent[1..].iter().zip(&parts) {
            assert_eq!(c.method, "sendMessage");
            assert_eq!(c.body["text"], part.html);
        }
        let target = (at == healthy).then_some(json!({"message_id":71}));
        assert_eq!(sent[0].body.get("reply_parameters"), target.as_ref());
        assert!(sent[1].body.get("reply_parameters").is_none());
        assert_eq!(sent[2].body.get("reply_parameters"), target.as_ref());
        let next: Vec<_> = all.iter().filter(|c| c.post(at) && following(c)).collect();
        assert_eq!(next.len(), 1);
        assert!(next[0].id > sent[2].id);
        assert!(next[0].body.get("reply_parameters").is_none());
    }
    h.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn healthy_topic_reacts_refreshes_decides_and_replies_before_release() {
    for (blocked, healthy, flood) in [
        (private_700(), group_topic(), true),
        (group_topic(), private_700(), true),
        (private_700(), group_topic(), false),
    ] {
        tokio::time::timeout(Duration::from_secs(20), exercise(blocked, healthy, flood))
            .await
            .expect("actor stalled");
    }
}
