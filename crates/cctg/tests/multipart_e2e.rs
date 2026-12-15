//! One process, one test: measure the actual peak of live heap allocations
//! above the already-owned source files, including short-lived copies made
//! before the server sees even a header. Never buffer the request on the fake.
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

use cctg::hub::api::{ApiError, BotApi, Document};
use cctg::hub::chat::{Chat, GroupChat, Place};
use cctg::hub::config::Config;
use cctg::hub::scheduler::{BucketConfig, Op, Outbox};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

struct Tracked;
#[global_allocator]
static ALLOCATOR: Tracked = Tracked;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every allocation and deallocation is passed unchanged to System.
// The accounting uses only atomics and does not allocate or unwind.
unsafe impl GlobalAlloc for Tracked {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let now = LIVE.fetch_add(layout.size(), SeqCst) + layout.size();
            PEAK.fetch_max(now, SeqCst);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), SeqCst);
    }
}

fn document(name: &str, marker: u8) -> Document {
    let mut bytes = vec![marker; (4 << 20) + 37];
    bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    bytes[4 << 20] = 0xff;
    Document {
        file_name: name.into(),
        caption: Some(format!("part {marker}")),
        bytes: bytes.into(),
    }
}

fn chat(n: i64) -> Chat {
    Chat::Group(GroupChat::of(-1000 - n))
}

async fn line(reader: &mut BufReader<TcpStream>) -> String {
    let mut line = String::new();
    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
    line.trim_end().to_owned()
}

/// Consume exactly each named part, including binary data and its trailing
/// delimiter. Return the connection without replying, to keep HTTP in flight.
async fn hold(listener: &TcpListener, method: &str, kind: &str, files: &[&Document]) -> TcpStream {
    let mut reader = BufReader::new(listener.accept().await.unwrap().0);
    assert!(
        line(&mut reader)
            .await
            .ends_with(&format!("/{method} HTTP/1.1"))
    );
    let mut length = None;
    loop {
        let header = line(&mut reader).await.to_ascii_lowercase();
        if header.is_empty() {
            break;
        }
        if let Some(value) = header.strip_prefix("content-length: ") {
            length = value.parse::<usize>().ok();
        }
    }
    assert!(length.unwrap() > files.iter().map(|d| d.bytes.len()).sum::<usize>());
    let boundary = line(&mut reader).await;
    assert!(boundary.starts_with("--"));
    let mut index = 0;
    let mut media = false;
    loop {
        let disposition = line(&mut reader).await;
        assert_eq!(line(&mut reader).await, "");
        if disposition.contains("filename=") {
            let doc = files[index];
            let field = if files.len() == 1 {
                kind.to_owned()
            } else {
                format!("file{index}")
            };
            assert!(disposition.contains(&format!("name=\"{field}\"")));
            assert!(disposition.contains(&format!("filename=\"{}\"", doc.file_name)));
            let mut buf = [0; 8192];
            for block in doc.bytes.chunks(buf.len()) {
                reader.read_exact(&mut buf[..block.len()]).await.unwrap();
                assert!(block == &buf[..block.len()], "changed file bytes");
            }
            assert_eq!(line(&mut reader).await, "");
            index += 1;
        } else {
            let text = line(&mut reader).await;
            if disposition.contains("name=\"media\"") {
                let entries: Vec<serde_json::Value> = serde_json::from_str(&text).unwrap();
                assert_eq!(entries.len(), files.len());
                for (i, entry) in entries.iter().enumerate() {
                    assert_eq!(entry["type"], kind);
                    assert_eq!(entry["media"], format!("attach://file{i}"));
                    assert_eq!(entry["caption"], files[i].caption.as_deref().unwrap());
                }
                media = true;
            } else if disposition.contains("name=\"caption\"") {
                assert_eq!(text, files[0].caption.as_deref().unwrap());
                media = true;
            }
        }
        let next = line(&mut reader).await;
        if next == format!("{boundary}--") {
            break;
        }
        assert_eq!(next, boundary);
    }
    assert!(media);
    assert_eq!(index, files.len());
    reader.into_inner()
}

async fn answer(mut stream: TcpStream, body: &str) {
    let reply = format!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(reply.as_bytes()).await.unwrap();
    stream.shutdown().await.unwrap();
}

#[tokio::test]
async fn multipart_peak_and_contents_across_held_copies_and_retries() {
    tokio::time::timeout(Duration::from_secs(60), exercise())
        .await
        .expect("multipart progress");
}

async fn exercise() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let config = Config::from_vars(|name| match name {
        "CCTG_BOT_TOKEN" => Some(format!("1:local-{}", std::process::id())),
        "CCTG_CHAT_ID" => Some("-1001".into()),
        "CCTG_ALLOWED_USER_IDS" => Some("1".into()),
        _ => None,
    })
    .unwrap();
    let api = Arc::new(BotApi::with_api_url(&url, &config.token, None).unwrap());
    let fast = BucketConfig {
        capacity: 100,
        min_gap: Duration::ZERO,
        refill_every: Duration::from_millis(1),
    };
    let queue = Outbox::per_chat(api.clone(), fast.into(), fast.into());
    let a = document("first.bin", 1);
    let b = document("second.bin", 2);
    let album = [&a, &b];
    let base = LIVE.load(SeqCst);
    PEAK.store(base, SeqCst);
    let check = |stage| {
        let peak = PEAK.load(SeqCst) - base;
        eprintln!("{stage}: peak additional heap {peak} bytes");
        // Stricter than the whole 8 MiB envelope: even one file copy fails.
        assert!(peak <= 2 << 20, "{stage}: {peak} bytes");
    };
    let doc = queue
        .submit(Op::SendDocument {
            chat: chat(1),
            thread_id: Some(5),
            document: a.clone(),
            notify: false,
            origin: None,
        })
        .await;
    let first = hold(&listener, "sendDocument", "document", &[&a]).await;
    check("single document");
    let photo = queue
        .submit(Op::SendPhoto {
            chat: chat(2),
            thread_id: Some(6),
            document: b.clone(),
            notify: false,
        })
        .await;
    let second = hold(&listener, "sendPhoto", "photo", &[&b]).await;
    check("photo");
    let group = queue
        .submit(Op::SendAlbum {
            chat: chat(3),
            thread_id: Some(7),
            items: vec![a.clone(), b.clone()],
            photos: true,
            notify: false,
        })
        .await;
    let third = hold(&listener, "sendMediaGroup", "photo", &album).await;
    check("album");
    let copy = {
        let api = api.clone();
        let items = [a.clone(), b.clone()];
        tokio::spawn(async move {
            api.send_media_group(Place::new(chat(4), Some(8)), &items, true, false)
                .await
        })
    };
    let fourth = hold(&listener, "sendMediaGroup", "photo", &album).await;
    check("four held");
    let place = Place::new(chat(5), Some(9));
    assert!(matches!(
        api.send_document(place, &a, false, None).await,
        Err(ApiError::Deferred(_))
    ));
    copy.abort();
    assert!(copy.await.unwrap_err().is_cancelled());
    drop(fourth);
    // The failed preflight didn't spend the fifth chat's request interval.
    let retry = {
        let api = api.clone();
        let doc = a.clone();
        tokio::spawn(async move { api.send_document(place, &doc, false, None).await })
    };
    const SENT: &str = r#"{"ok":true,"result":{"message_id":1}}"#;
    const REFUSED: &str = r#"{"ok":false,"error_code":400,"description":"IMAGE_PROCESS_FAILED"}"#;
    const BUSY: &str = r#"{"ok":false,"error_code":429,"parameters":{"retry_after":1}}"#;
    answer(
        hold(&listener, "sendDocument", "document", &[&a]).await,
        SENT,
    )
    .await;
    retry.await.unwrap().unwrap();
    answer(second, REFUSED).await;
    let fallback = hold(&listener, "sendDocument", "document", &[&b]).await;
    answer(fallback, BUSY).await;
    let again = hold(&listener, "sendDocument", "document", &[&b]).await;
    check("photo fallback and retry");
    answer(third, REFUSED).await;
    let fallback = hold(&listener, "sendMediaGroup", "document", &album).await;
    answer(fallback, BUSY).await;
    let documents = hold(&listener, "sendMediaGroup", "document", &album).await;
    check("album fallback and retry");
    answer(
        documents,
        r#"{"ok":true,"result":[{"message_id":1},{"message_id":2}]}"#,
    )
    .await;
    answer(again, SENT).await;
    answer(first, SENT).await;
    group.await.unwrap().unwrap();
    photo.await.unwrap().unwrap();
    doc.await.unwrap().unwrap();
    check("done");

    // Exercise form serialization too. Every control character expands to six
    // JSON bytes. Launch all four before draining any socket, and keep their
    // replies outstanding. Each slice still points at one of the two sources.
    let items: Vec<_> = (0..10)
        .map(|i| Document {
            file_name: format!("{i}{}", "x".repeat(1023)),
            caption: Some("\u{1}".repeat(1024)),
            bytes: a.bytes.slice(i..i + (512 << 10)),
        })
        .collect();
    let parts: Vec<_> = items.iter().collect();
    let mut tasks = Vec::new();
    for id in 6..10 {
        let api = api.clone();
        let items = items.clone();
        tasks.push(tokio::spawn(async move {
            api.send_media_group(Place::new(chat(id), None), &items, false, false)
                .await
        }));
    }
    let mut held = Vec::new();
    for _ in &tasks {
        held.push(hold(&listener, "sendMediaGroup", "document", &parts).await);
    }
    check("four maximum forms");
    for socket in held {
        let ids: Vec<serde_json::Value> = (1..=10)
            .map(|id| serde_json::json!({ "message_id": id }))
            .collect();
        answer(
            socket,
            &serde_json::json!({ "ok": true, "result": ids }).to_string(),
        )
        .await;
    }
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    check("all reservations released");
}
