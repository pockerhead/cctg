//! One subscriber, isolated from parallel tests registering tracing callsites.
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cctg::hub::api::{ApiError, BotApi, Document};
use cctg::hub::chat::{Chat, GroupChat, Place, PrivateChat};
use cctg::hub::config::Config;
use cctg::hub::scheduler::{BucketConfig, Limits, Op, Scheduler};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::oneshot;

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);
impl io::Write for Capture {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn field<'a>(line: &'a str, name: &str) -> &'a str {
    line.split_whitespace()
        .find_map(|s| s.strip_prefix(name)?.strip_prefix('='))
        .unwrap_or_else(|| panic!("missing {name}"))
        .trim_matches('"')
}

fn send(chat: Chat) -> Op {
    Op::Send {
        origin: None,
        chat,
        thread_id: Some(723_456_789),
        text: "payload-marker".into(),
        html: None,
        rich: None,
        reply_markup: None,
        permission: false,
        reply_to: None,
        notify: false,
    }
}

#[tokio::test]
async fn one_private_event_per_wire_refusal_even_outside_the_scheduler() {
    let capture = Capture::default();
    let writer = capture.clone();
    tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .with_writer(move || writer.clone())
        .init();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (seen, first) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut barrier = Some((seen, resume));
        let hint =
            r#"{"ok":false,"description":"description-marker","parameters":{"retry_after":1}}"#;
        let ok = r#"{"ok":true,"result":{}}"#;
        for (index, (status, header, body)) in [
            (200, "", r#"{"ok":true,"result":{"id":"serde-marker"}}"#),
            (
                400,
                "",
                r#"{"ok":false,"description":"description-marker"}"#,
            ),
            (400, "", hint),
            (429, "", hint),
            (200, "", ok),
            (200, "", ok),
            (429, "Retry-After: 33264\r\n", hint),
            (429, "", "bad-json-marker"),
            (429, "Retry-After: 16260\r\n", "bad-json-marker"),
        ]
        .into_iter()
        .enumerate()
        {
            let (socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(socket);
            let mut len = 0;
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(size) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = size.trim().parse::<usize>().unwrap();
                }
            }
            reader.read_exact(&mut vec![0; len]).await.unwrap();
            if index == 2 {
                let (seen, resume) = barrier.take().unwrap();
                seen.send(()).unwrap();
                resume.await.unwrap();
            }
            let response = format!(
                "HTTP/1.1 {status} Test\r\n{header}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            reader
                .into_inner()
                .write_all(response.as_bytes())
                .await
                .unwrap();
        }
    });
    let token = Config::from_vars(|key| match key {
        "CCTG_BOT_TOKEN" => Some(format!("823456789:token-marker-{}", std::process::id())),
        "CCTG_CHAT_ID" => Some("-100123456789".into()),
        "CCTG_ALLOWED_USER_IDS" => Some("1".into()),
        _ => None,
    })
    .unwrap()
    .token;
    let api = Arc::new(BotApi::with_api_url(&url, &token, None).unwrap());
    for _ in 0..2 {
        let error = api.get_me().await.unwrap_err();
        tracing::warn!(%error, debug = ?error, "client failure");
        tracing::warn!(chain = %format_args!("{:#}", anyhow::Error::from(error)), "client failure chain");
    }
    let dm = Chat::Private(PrivateChat::of_user(923_456_789));
    let (worker, queue) = Scheduler::new(
        api.clone(),
        BucketConfig {
            min_gap: Duration::ZERO,
            ..Default::default()
        },
    );
    let a = queue.submit(send(dm)).await;
    let task = tokio::spawn(worker.run());
    first.await.unwrap();
    let b = queue.submit(send(dm)).await;
    release.send(()).unwrap();
    drop(queue);
    task.await.unwrap();
    a.await.unwrap().unwrap();
    b.await.unwrap().unwrap();
    let group = Chat::Group(GroupChat::of(-100123456789));
    let doc = Document {
        file_name: "file-marker".into(),
        bytes: b"content-marker".as_slice().into(),
        caption: Some("caption-marker".into()),
    };
    assert!(matches!(
        api.send_document(Place::topic(group, 723_456_789), &doc, false, None)
            .await,
        Err(ApiError::RetryAfter(_))
    ));
    assert!(matches!(
        api.get_chat(group).await,
        Err(ApiError::Deferred(_))
    ));
    assert!(matches!(
        api.get_chat(Chat::Group(GroupChat::of(-100123456788)))
            .await,
        Err(ApiError::RetryAfter(_))
    ));
    assert!(matches!(
        api.download("path-marker", 100).await,
        Err(ApiError::RetryAfter(_))
    ));
    assert!(matches!(
        api.get_updates(None, Duration::ZERO).await,
        Err(ApiError::Deferred(_))
    ));
    server.await.unwrap();
    assert_eq!(api.floods().count(Instant::now()), 5);

    // A separate local episode, without Telegram refusing anything.
    tokio::time::pause();
    struct Fake;
    impl cctg::hub::scheduler::Transport for Fake {
        async fn execute(&self, _: &Op) -> cctg::hub::scheduler::Delivery {
            Ok(cctg::hub::scheduler::Outcome::Done)
        }
    }
    let (worker, queue) = Scheduler::new(Arc::new(Fake), Limits::private());
    for _ in 0..3 {
        drop(queue.submit(send(dm)).await);
    }
    drop(queue);
    worker.run().await;
    let lines = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    let events: Vec<_> = lines
        .lines()
        .filter(|l| l.contains("telegram flood control"))
        .collect();
    assert_eq!(events.len(), 5);
    for (i, (method, class, scope, source, wait, count)) in [
        ("sendMessage", "private", "chat", "parameters", "1", "1"),
        ("sendMessage", "private", "chat", "parameters", "1", "2"),
        ("sendDocument", "group", "chat", "header", "33264", "1"),
        ("getChat", "group", "chat", "fallback", "5", "1"),
        ("download", "none", "bot", "header", "16260", "9"),
    ]
    .into_iter()
    .enumerate()
    {
        let event = events[i];
        assert_eq!(field(event, "event"), "telegram_429");
        assert_eq!(
            field(event, "depth_at_start"),
            if i == 1 { "2" } else { "1" }
        );
        if scope == "chat" {
            assert_eq!(field(event, "target_key"), field(event, "scope_key"));
            assert_ne!(field(event, "target_key"), field(event, "bot_key"));
        } else {
            assert!(!event.contains("target_key="));
            assert_eq!(field(event, "scope_key"), field(event, "bot_key"));
        }
        assert_eq!(field(event, "method"), method);
        assert_eq!(field(event, "class"), class);
        assert_eq!(field(event, "scope"), scope);
        assert_eq!(field(event, "policy"), "auto");
        assert_eq!(field(event, "wait_source"), source);
        assert_eq!(field(event, "wait_s"), wait);
        assert_eq!(field(event, "scope_60s"), count);
        assert_eq!(field(event, "bot_60s"), ["3", "4", "7", "8", "9"][i]);
        assert!(field(event, "bot_methods").contains("getMe:2"));
        assert!(field(event, "scope_methods").contains(&format!("{method}:")));
        assert_eq!(field(event, "queue_depth"), if i < 2 { "2" } else { "1" });
        assert_eq!(field(event, "bot_key"), field(events[0], "bot_key"));
        for key in ["bot_key", "scope_key"] {
            let value = field(event, key);
            assert_eq!(value.len(), 24);
            assert!(value.bytes().all(|c| c.is_ascii_hexdigit()));
        }
    }
    assert_eq!(field(events[0], "scope_key"), field(events[1], "scope_key"));
    assert_ne!(field(events[2], "scope_key"), field(events[3], "scope_key"));
    let local: Vec<_> = lines
        .lines()
        .filter(|l| l.contains("local_throttle"))
        .collect();
    assert_eq!(local.len(), 2);
    assert_eq!(field(local[0], "phase"), "start");
    assert_eq!(field(local[1], "phase"), "end");
    assert_eq!(field(local[0], "class"), "private");
    assert_eq!(field(local[0], "scope_key"), field(local[1], "scope_key"));
    for forbidden in [
        "-marker",
        "923456789",
        "823456789",
        "723456789",
        "10012345678",
        "http://",
        "https://",
        "127.0.0.1",
        "chat_id",
        "thread_id",
        "invalid type",
    ] {
        assert!(
            !lines.contains(forbidden),
            "unsafe diagnostics: {forbidden}"
        );
    }
}
