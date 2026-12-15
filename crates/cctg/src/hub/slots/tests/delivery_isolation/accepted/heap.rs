//! Run this ignored test alone: the allocator observes all threads, including
//! the Store writer. Count realloc as allocate-before-free while measuring.
use super::*;
use crate::hub::{
    api::{BotApi, MULTIPART_BYTES},
    config::Config,
    handoff::{Sink, channel},
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering::SeqCst};
use tokio::io::{AsyncBufReadExt, BufReader};

struct Meter;
#[global_allocator]
static METER: Meter = Meter;
static ACTIVE: AtomicBool = AtomicBool::new(false);
static LIVE: AtomicIsize = AtomicIsize::new(0);
static PEAK: AtomicIsize = AtomicIsize::new(0);

// SAFETY: layouts and pointers are passed unchanged to System. The counters
// never allocate. For realloc, leave the original intact on failure.
unsafe impl GlobalAlloc for Meter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() && ACTIVE.load(SeqCst) {
            let n = layout.size() as isize;
            PEAK.fetch_max(LIVE.fetch_add(n, SeqCst) + n, SeqCst);
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        if ACTIVE.load(SeqCst) {
            LIVE.fetch_sub(layout.size() as isize, SeqCst);
        }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if !ACTIVE.load(SeqCst) {
            return unsafe { System.realloc(ptr, layout, size) };
        }
        let new = unsafe { self.alloc(Layout::from_size_align_unchecked(size, layout.align())) };
        if !new.is_null() {
            unsafe {
                ptr.copy_to_nonoverlapping(new, size.min(layout.size()));
                self.dealloc(ptr, layout);
            }
        }
        new
    }
}

fn begin() {
    LIVE.store(0, SeqCst);
    PEAK.store(0, SeqCst);
    ACTIVE.store(true, SeqCst);
}

fn end() -> usize {
    ACTIVE.store(false, SeqCst);
    PEAK.load(SeqCst) as usize
}

async fn refused_fanout() -> usize {
    let dir = TempDir::new("heap-refused");
    let mut b = Bench::new(&dir, private_owner());
    let pool = b
        .slots
        .stop_admission(Store::open(dir.path(), BotKey(1)).unwrap());
    for id in 10..40 {
        let group = GroupChat::of(-1000 - id);
        b.slots.registry.join_group(group, None, true, true);
        Bench::published(
            &mut b.slots.registry,
            SlotId(0),
            Place::topic(Chat::Group(group), id),
        );
    }
    assert!(b.slots.primary_mirrors(private_700()).len() >= 30);
    let _full = pool
        .charge(answers::pool::Lane::Interactive(private_owner()), 2 << 20)
        .unwrap();
    let mut op = message_op(private_700(), "x".repeat(4096));
    let Op::Send {
        rich, reply_markup, ..
    } = &mut op
    else {
        unreachable!()
    };
    *rich = Some(Box::new(Rich {
        markdown: Some("界".repeat(32768)),
        before: vec![],
        file: None,
    }));
    *reply_markup =
        Some(serde_json::json!({"inline_keyboard":[[{"text":"label", "callback_data":"ok"}]]}));
    begin();
    assert!(!b.slots.send_messages(vec![op]));
    let peak = end();
    assert_eq!(pool.usage().0, 1);
    let worker = b.slots.stops.take().unwrap().worker;
    worker.await.unwrap();
    peak
}

// Consume the request without ever buffering a file in the loopback server.
async fn hold(listener: &TcpListener, method: &str) -> TcpStream {
    let mut reader = BufReader::new(listener.accept().await.unwrap().0);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    assert!(line.contains(method));
    let mut len = None;
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
            len = n.trim().parse::<u64>().ok();
        }
    }
    let len = len.unwrap();
    if method == "sendMessage" {
        assert!(len >= 6 * 4096, "queued status was not replaced");
    }
    let copied = tokio::io::copy(&mut (&mut reader).take(len), &mut tokio::io::sink())
        .await
        .unwrap();
    assert_eq!(copied, len);
    reader.into_inner()
}

#[tokio::test]
#[ignore = "process-wide allocator: run alone with --ignored --test-threads=1"]
async fn combined_heap_high_water() {
    tokio::time::timeout(WAIT, measure())
        .await
        .expect("loopback progress");
}

async fn measure() {
    let refused = refused_fanout().await;
    eprintln!("refused fanout {refused}");
    for input in [
        "\n".repeat(4095) + "x",
        "x\n".repeat(8193) + "<",
        "`x`\n".repeat(8192),
        "界".repeat(32768),
        "界\n".repeat(16383) + "<",
        "\u{1}".repeat(32768),
    ] {
        begin();
        drop(split_markdown_for_telegram(&input, SplitOptions::default()));
        drop(rich_parts(&input));
        let peak = end();
        let reserved = stops::parts::scratch_bytes(&input);
        eprintln!("format {} peak {peak} vs reserved {reserved}", input.len());
        assert!(peak <= reserved);
        if let Some((markdown, _, last, _)) = rich_parts(&input) {
            let mut op = message_op(private_700(), last.text);
            let Op::Send { rich, html, .. } = &mut op else {
                unreachable!()
            };
            *html = Some(last.html);
            *rich = Some(Box::new(Rich {
                markdown: Some(markdown),
                before: Vec::new(),
                file: None,
            }));
            begin();
            let copy = op.clone();
            let Op::Send {
                rich: Some(form), ..
            } = &copy
            else {
                unreachable!()
            };
            let tree = serde_json::json!({"chat_id":1,"message_thread_id":1,"rich_message":{"markdown":form.markdown}});
            let bytes = serde_json::to_vec(&tree).unwrap();
            let actual = end();
            let credit = stops::parts::delivery_bytes(&op);
            eprintln!("rich {} peak {actual} vs reserved {credit}", bytes.len());
            assert!(actual <= credit);
        }
    }
    // A queued revision, the in-flight snapshot, JSON tree and its escaped
    // bytes coexist. Measure the payload separately from socket setup.
    begin();
    let mut op = message_op(b_200(), "queued".into());
    let revision = LiveText::new("queued".into(), permissions::no_keyboard());
    revision.set(
        "\u{1}".repeat(4096),
        serde_json::json!({"inline_keyboard":[[{"text":"refresh","callback_data":"refresh"}]]}),
    );
    let Op::Send {
        text, reply_markup, ..
    } = &mut op
    else {
        unreachable!()
    };
    let (fresh, keyboard) = revision.shown();
    *text = fresh;
    *reply_markup = Some(keyboard);
    let tree =
        serde_json::json!({"text":text, "reply_markup":reply_markup, "disable_notification":true});
    let bytes = serde_json::to_vec(&tree).unwrap();
    let payload = end();
    let weight = crate::hub::handoff::weight(&op, false).1 + 1024;
    eprintln!(
        "status + JSON peak {payload} vs op credit {weight} and live reserve {}",
        delivery::LIVE_BYTES
    );
    assert!(bytes.len() >= 4096 * 6);
    assert!(payload <= weight && payload <= delivery::LIVE_BYTES);
    drop((revision, op, tree, bytes));
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let config = Config::from_vars(|name| match name {
        "CCTG_BOT_TOKEN" => Some(format!("1:local-{}", std::process::id())),
        "CCTG_CHAT_ID" => Some("-1001".into()),
        "CCTG_ALLOWED_USER_IDS" => Some("1".into()),
        _ => None,
    })
    .unwrap();
    let api = Arc::new(BotApi::with_api_url(&url, &config.token, None).unwrap());
    let dir = TempDir::new("heap-combined");
    let b = Bench::new(&dir, private_owner());
    let source = Document {
        bytes: vec![0; 5 << 20].into(),
        file_name: "file.bin".into(),
        caption: None,
    };
    begin();
    let h = Running::start(&dir, b).await;
    let mut outbox = Outbox::per_chat(api.clone(), FAST.into(), FAST.into());
    outbox.pool = h.pool.clone();
    let mut tasks = Vec::new();
    for id in 1..=4 {
        let items: Vec<_> = (0..10)
            .map(|i| Document {
                file_name: format!("{i}{}", "x".repeat(1023)),
                caption: Some("\u{1}".repeat(1024)),
                bytes: source.bytes.slice(i..i + (512 << 10)),
            })
            .collect();
        let op = Op::SendAlbum {
            chat: Chat::Group(GroupChat::of(-1100 - id)),
            thread_id: Some(5),
            items,
            photos: false,
            notify: false,
        };
        let (n, bytes) = crate::hub::handoff::weight(&op, true);
        let ticket = h
            .pool
            .ticket(
                answers::pool::Lane::Background(op.chat().unwrap()),
                n,
                bytes,
            )
            .unwrap();
        tasks.push(outbox.charged(ticket).submit(op).await);
    }
    let mut sockets = Vec::new();
    for _ in 0..4 {
        sockets.push(hold(&listener, "sendMediaGroup").await);
    }
    let live = LiveText::new("queued".into(), permissions::no_keyboard());
    let ticket = h
        .pool
        .ticket(
            answers::pool::Lane::Background(group_b()),
            1,
            delivery::LIVE_BYTES,
        )
        .unwrap();
    let status = outbox
        .charged(ticket)
        .submit_status(message_op(b_200(), "queued".into()), live.clone())
        .await;
    live.set(
        "\u{1}".repeat(4096),
        serde_json::json!({"inline_keyboard":[[{"text":"refresh","callback_data":"refresh"}]]}),
    );
    let json = hold(&listener, "sendMessage").await;
    assert!(!live.went());
    // Keep an actual assembled transcript and a roster reply in a stalled
    // scheduler. Both workers share the actor's pool, not separate test caps.
    let stalled = Arc::new(DispatchProbe {
        pause: false,
        fake: Fake::default(),
        hold: Chat::GROUP,
        release: Notify::new(),
        entered: AtomicBool::new(false),
    });
    let mut replies = Outbox::per_chat(stalled.clone(), FAST.into(), FAST.into());
    replies.pool = h.pool.clone();
    let (tx, rx) = channel(h.pool.clone());
    let (asks, mut asked) = mpsc::channel(1);
    let worker = tokio::spawn(commands::serve_queued(
        rx,
        replies.clone(),
        Arc::new(commands::Asks(asks, None)),
        None,
    ));
    let Control::Message(full) = say(Some(100), 1, Some("/full")) else {
        panic!()
    };
    tx.send(full).unwrap();
    drop(tx);
    let ask = asked.recv().await.unwrap();
    ask.ticket.as_ref().unwrap().resize(520 << 10).unwrap();
    ask.answer
        .send(commands::transcript_reply(
            &ask.command,
            A,
            "x".repeat(512 << 10),
        ))
        .unwrap();
    drop(ask.ticket);
    h.wait(|| stalled.entered.load(SeqCst)).await;
    let (tx, rx) = channel(h.pool.clone());
    let addr = listener.local_addr().unwrap();
    let lists = tokio::spawn(roster::serve_queued(
        rx,
        replies,
        crate::hub::devices::Devices::open(dir.path(), None).unwrap(),
        roster::JoinInfo {
            release: None,
            public: None,
            agent_listen: addr,
            hook_listen: addr,
            pin: None,
            ws: None,
        },
        None,
        [1001].into_iter().collect(),
    ));
    let Control::Message(list) = say(None, 2, Some("/devices")) else {
        panic!()
    };
    tx.send(roster::Input::Command(list)).unwrap();
    drop(tx);
    let (commands, requests) = channel(h.pool.clone());
    let (roster, inputs) = channel(h.pool.clone());
    let Control::Message(mut command) = say(Some(100), 1, None) else {
        panic!()
    };
    command.text = Some(format!("/full {}", "x".repeat(4088)));
    for _ in 0..50 {
        commands.send(command.clone()).unwrap();
        let mut other = command.clone();
        other.chat = group_b();
        roster.send(roster::Input::Command(other)).unwrap();
    }
    assert!(h.pool.usage().0 > 140);
    let text = "x\n".repeat(6100) + "<";
    h.post(&stop(A, Some(&text))).await;
    h.wait(|| {
        h.probe.entered.load(SeqCst)
            && h.probe
                .fake
                .ops
                .lock()
                .unwrap()
                .iter()
                .any(|op| matches!(op, Op::Send { notify: true, .. }))
    })
    .await;
    let mut staged = Vec::new();
    for lane in [
        answers::pool::Lane::Admission,
        answers::pool::Lane::Delivery(group_b()),
        answers::pool::Lane::Interactive(private_owner()),
    ] {
        while let Ok(credit) = h.pool.charge(lane, 128 << 10) {
            staged.push((credit, vec![0u8; 128 << 10]));
        }
    }
    let charged = h.pool.usage();
    assert!(charged.1 > 3900 << 10 && charged.0 < MAX_QUEUED_MESSAGES);
    assert!(matches!(
        api.send_document(group_topic(), &source, false, None).await,
        Err(ApiError::Deferred(_))
    ));
    drop((staged, inputs, requests, commands, roster));
    for mut socket in sockets.into_iter().chain([json]) {
        let body = r#"{"ok":true,"result":{"message_id":1}}"#;
        socket
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    }
    // Album endpoints expect a list. A decode failure must release all four
    // forms and their scheduler credits just as cancellation would.
    for task in tasks {
        assert!(task.await.unwrap().is_err());
    }
    status.await.unwrap().unwrap();
    assert!(live.went());
    stalled.release.notify_one();
    worker.await.unwrap();
    lists.await.unwrap();
    assert!(matches!(
        stalled.fake.ops.lock().unwrap().as_slice(),
        [Op::SendDocument { .. }, Op::Send { .. }]
    ));
    h.probe.release.notify_one();
    h.wait(|| h.pool.usage() == (0, 0)).await;
    h.shutdown().await;
    let peak = end();
    eprintln!("refused fanout {refused}, held credits {charged:?}, combined peak {peak} bytes");
    assert!(refused < 32 << 10, "payload cloned before admission");
    assert!(peak <= (8 << 20) && peak > MULTIPART_BYTES);
}
