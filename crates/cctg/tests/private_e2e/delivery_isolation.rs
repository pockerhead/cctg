//! TASK-127: real agent TCP, actor, per-chat dispatch and BotApi HTTP for
//! marked answers. Keep setup and unrelated calls on the normal chat model.

use super::*;
use cctg::hub::{api::BotApi, config::Config};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

pub(super) const MARK: &str = "isolation";
const FIRST: &str = "isolation first";
const NEXT: &str = "isolation next";

/// One request per connection. The test owns the stream until it chooses
/// to answer. In particular a pending request isn't an implicit 429.
async fn accept(listener: &TcpListener, fake: &Fake, expected: &str) -> (Chat, TcpStream) {
    let (socket, _) = listener.accept().await.unwrap();
    let mut input = BufReader::new(socket);
    let mut line = String::new();
    input.read_line(&mut line).await.unwrap();
    let rich = line.contains("/sendRichMessage ");
    assert!(rich || line.contains("/sendMessage "));
    let mut len = None;
    loop {
        line.clear();
        assert_ne!(input.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            len = value.trim().parse::<usize>().ok();
        }
    }
    let mut bytes = vec![0; len.unwrap()];
    input.read_exact(&mut bytes).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    let text = if rich {
        &body["rich_message"]["markdown"]
    } else {
        &body["text"]
    };
    assert_eq!(text, expected);
    let chat = match body["chat_id"].as_i64() {
        Some(OWNER) => owner(),
        Some(GROUP_ID) => GROUP,
        Some(B_ID) => group_b(),
        _ => panic!("unpublished destination"),
    };
    assert_eq!(
        body["message_thread_id"].as_i64(),
        Some(fake.topic(chat).unwrap())
    );
    (chat, input.into_inner())
}

async fn respond(mut socket: TcpStream, flood: bool) {
    let (status, body) = if flood {
        (
            "429 Too Many Requests",
            r#"{"ok":false,"error_code":429,"parameters":{"retry_after":33264}}"#,
        )
    } else {
        ("200 OK", r#"{"ok":true,"result":{"message_id":42}}"#)
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(response.as_bytes()).await.unwrap();
}

async fn exercise(name: &str, blocked: Chat, flood: bool) {
    let (hub, mut agent, picker) = picker_hub(name, PRIVATE).await;
    for id in [GROUP_ID, B_ID] {
        hub.press(owner(), picker.id, &pick(id, "s"));
    }
    let chats = [owner(), GROUP, group_b()];
    hub.until("published and ready", |fake| {
        chats
            .iter()
            .all(|&c| fake.layout(c).iter().any(|s| s == "STATUS"))
    })
    .await;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let config = Config::from_vars(|var| match var {
        "CCTG_BOT_TOKEN" => Some(format!("{BOT_ID}:synthetic")),
        "CCTG_CHAT_ID" => Some(GROUP_ID.to_string()),
        "CCTG_ALLOWED_USER_IDS" => Some(OWNER.to_string()),
        _ => None,
    })
    .unwrap();
    let api = BotApi::with_api_url(&url, &config.token, None).unwrap();
    let floods = api.floods();
    assert!(hub.fake.wire.set(api).is_ok());
    let mut open = None;
    agent.send(AgentMsg::Reply { text: FIRST.into() }).await;
    let mut seen = Vec::new();
    for _ in chats {
        let (chat, socket) = accept(&listener, &hub.fake, FIRST).await;
        assert!(!seen.contains(&chat));
        seen.push(chat);
        if blocked == chat && !flood {
            open = Some(socket);
        } else {
            respond(socket, blocked == chat).await;
        }
    }
    hub.until("first answer and initial HTTP outcome", |fake| {
        floods.count(std::time::Instant::now()) == usize::from(flood)
            && fake.wire_wait.get().copied()
                == flood.then_some((blocked, Duration::from_secs(33_264)))
            && chats
                .iter()
                .all(|&c| fake.layout(c).iter().any(|s| s == FIRST) == (c != blocked))
    })
    .await;
    hub.hook(HookEvent::Stop {
        prompt_id: None,
        last_assistant_message: Some(NEXT.into()),
        background: None,
    })
    .await;
    let mut ready: Vec<_> = chats.into_iter().filter(|&c| c != blocked).collect();
    while !ready.is_empty() {
        let (chat, socket) = accept(&listener, &hub.fake, NEXT).await;
        ready.remove(
            ready
                .iter()
                .position(|&c| c == chat)
                .expect("unexpected retry or duplicate"),
        );
        respond(socket, false).await;
    }
    hub.until("second answer before release", |fake| {
        chats
            .iter()
            .all(|&c| fake.layout(c).iter().any(|s| s == NEXT) == (c != blocked))
    })
    .await;
    agent.send(permission("abcde")).await;
    hub.until("both healthy prompts", |fake| {
        chats
            .iter()
            .filter(|&&c| c != blocked)
            .all(|&c| asks_in(fake, c, "abcde"))
    })
    .await;
    assert!(!asks_in(&hub.fake, blocked, "abcde"));
    assert_eq!(floods.count(std::time::Instant::now()), usize::from(flood));
    if let Some(socket) = open {
        respond(socket, false).await;
        let (chat, socket) = accept(&listener, &hub.fake, NEXT).await;
        assert_eq!(chat, blocked);
        respond(socket, false).await;
        hub.until("released answer", |fake| {
            fake.layout(blocked).iter().any(|s| s == NEXT)
        })
        .await;
    }
    for chat in chats {
        let answers: Vec<_> = hub
            .fake
            .layout(chat)
            .into_iter()
            .filter(|s| s.starts_with(MARK))
            .collect();
        if chat == blocked && flood {
            assert!(answers.is_empty());
        } else {
            assert_eq!(answers, [FIRST, NEXT]);
        }
    }
}

#[tokio::test]
async fn long_429_and_open_http_are_different_failures_in_either_direction() {
    for (name, blocked, flood) in [
        ("private-429", owner(), true),
        ("forum-429", GROUP, true),
        ("private-open", owner(), false),
        ("forum-open", group_b(), false),
    ] {
        tokio::time::timeout(WAIT, exercise(name, blocked, flood))
            .await
            .expect("loopback stalled");
    }
}
