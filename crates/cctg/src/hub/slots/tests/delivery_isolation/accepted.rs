//! S1's saturated actor paths, with the production admission boundary.
use super::*;
use crate::hub::{
    answers::{self, Store},
    flood::BotKey,
    ingress,
};
use crate::wire::{self, EventId, HOOK_PATH, Secret};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

mod heap;
mod http;

#[tokio::test]
async fn private_delivery_backlog_preserves_forum_feedback() {
    use answers::pool::Lane;
    let dir = TempDir::new("private-feedback");
    let mut b = Bench::new(&dir, private_owner());
    let pool = b
        .slots
        .stop_admission(Store::open(dir.path(), BotKey(1)).unwrap());
    let _agent = connect_typing(&mut b.slots, 1);
    let mut held = Vec::new();
    // Ten queued live revisions and 21 retained answer parts in one stalled DM.
    for _ in 0..10 {
        held.push(
            pool.charge(Lane::Background(private_owner()), 96 << 10)
                .unwrap(),
        );
    }
    for _ in 0..21 {
        held.push(
            pool.charge(Lane::Delivery(private_owner()), 32 << 10)
                .unwrap(),
        );
    }
    let mut captured = capture_dispatch(&mut b.slots);
    b.slots.options.status_every = Some(Duration::from_secs(1));
    b.slots
        .react(MessageKey::new(Chat::GROUP, 902), stream::ACCEPTED);
    b.slots.pump_status();
    let calls: Vec<_> = all_work(&mut captured)
        .into_iter()
        .map(|(_, op)| op)
        .collect();
    let worker = b.slots.stops.take().unwrap().worker;
    worker.await.unwrap();
    let reaction = calls.iter().any(|op| {
        matches!(
            op,
            Op::React {
                chat: Chat::GROUP,
                message_id: 902,
                ..
            }
        )
    });
    let status = calls.iter().any(|op| op.posts() == Some(group_topic()));
    assert_eq!((reaction, status), (true, true));
    drop(held);
}

#[tokio::test]
async fn stall_shared_private_budget_does_not_trim_a_burst_of_forum_answers() {
    let dir = TempDir::new("stall-forum-burst");
    let mut b = Bench::new(&dir, private_owner());
    let mut sessions = vec![A.to_owned(), B.to_owned()];
    for i in 2..17 {
        let session = format!("cccccccc-0000-4000-8000-{i:012}");
        b.slots.on_hook(&start(&session, 10 + i as u32));
        Bench::published(
            &mut b.slots.registry,
            SlotId(i),
            Place::topic(private_owner(), 700 + i as i64),
        );
        sessions.push(session);
    }
    for i in 1..sessions.len() {
        Bench::published(
            &mut b.slots.registry,
            SlotId(i),
            Place::topic(Chat::GROUP, 100 + i as i64),
        );
    }
    // Freeze the first forum request just for the burst: even a healthy
    // scheduler cannot drain 17 answers within a single refill interval.
    struct Burst(Arc<DispatchProbe>, Notify);
    impl Transport for Burst {
        async fn execute(&self, op: &Op) -> Delivery {
            if op.posts() == Some(group_topic())
                && matches!(op, Op::Send { text, .. } if text == "turn 0")
            {
                self.1.notified().await;
            }
            self.0.execute(op).await
        }
    }
    let gate = Arc::new(Burst(b.transport.clone(), Notify::new()));
    let outbox = Outbox::per_chat(gate.clone(), FAST.into(), FAST.into());
    b.slots.dispatch = delivery::Dispatch::new(outbox, b.slots.done_tx.clone());
    let h = Running::start(&dir, b).await;
    for (i, session) in sessions.iter().enumerate() {
        h.post(&stop(session, Some(&format!("turn {i}")))).await;
    }
    gate.1.notify_one();
    h.wait(|| h.sends("turn 16").contains(&Place::topic(Chat::GROUP, 116)))
        .await;
    for i in 0..sessions.len() {
        let topic = Place::topic(Chat::GROUP, 100 + i as i64);
        let sent = h.sends(&format!("turn {i}"));
        assert_eq!(sent.iter().filter(|p| **p == topic).count(), 1);
        assert!(
            sent.iter()
                .all(|p| *p == topic || (i == 0 && [private_700(), b_200()].contains(p)))
        );
    }
    h.probe.release.notify_one();
    h.wait(|| h.pool.usage() == (0, 0)).await;
    for i in 0..sessions.len() {
        let sent = h.sends(&format!("turn {i}"));
        assert_eq!(
            sent.contains(&Place::topic(private_owner(), 700 + i as i64)),
            i < 16
        );
    }
    h.shutdown().await;
}

#[tokio::test]
async fn stall_large_private_rich_answer_leaves_an_admission_window() {
    use answers::pool::Lane;
    let dir = TempDir::new("stall-rich-window");
    let mut b = Bench::new(&dir, private_owner());
    let settings = &mut b.slots.registry.person_mut(owner_chat()).settings;
    settings.rich = true;
    settings.group.rich = false;
    struct HoldRich(Arc<DispatchProbe>);
    impl Transport for HoldRich {
        async fn execute(&self, op: &Op) -> Delivery {
            if matches!(op, Op::Send { rich: Some(_), .. }) {
                self.0.execute(op).await
            } else {
                self.0.fake.execute(op).await
            }
        }
    }
    let outbox = Outbox::per_chat(
        Arc::new(HoldRich(b.transport.clone())),
        FAST.into(),
        FAST.into(),
    );
    b.slots.dispatch = delivery::Dispatch::new(outbox, b.slots.done_tx.clone());
    let h = Running::start(&dir, b).await;
    let held = h
        .pool
        .charge(Lane::Background(private_owner()), 960 << 10)
        .unwrap();
    h.post(&stop(A, Some(&"界".repeat(32768)))).await;
    h.wait(|| h.probe.entered.load(Ordering::SeqCst)).await;
    h.post(&stop(A, Some("fresh"))).await;
    h.wait(|| h.sends("fresh").len() == 2).await;
    // The test transport retains Bytes::from_owner with the journal lease.
    let ops = std::mem::take(&mut *h.probe.fake.ops.lock().unwrap());
    for forum in [group_topic(), b_200()] {
        let posts: Vec<_> = ops.iter().filter(|op| op.posts() == Some(forum)).collect();
        assert!(
            matches!(posts.as_slice(), [Op::SendDocument { document, .. }, Op::Send { text, .. }]
            if document.bytes.len() == 3 * 32768 && text == "fresh")
        );
    }
    drop(ops);
    drop(held);
    h.probe.release.notify_one();
    h.wait(|| h.pool.usage() == (0, 0)).await;
    h.shutdown().await;
}

#[tokio::test]
async fn stall_private_delivery_budget_cannot_block_a_forum_tool() {
    use answers::pool::Lane;
    let dir = TempDir::new("stall-tool-budget");
    let mut b = Bench::new(&dir, private_owner());
    let pool = b
        .slots
        .stop_admission(Store::open(dir.path(), BotKey(1)).unwrap());
    let held: Vec<_> = (0..7)
        .map(|_| {
            pool.charge(Lane::Delivery(private_owner()), 224 << 10)
                .unwrap()
        })
        .collect();
    let mut agent = connect_typing(&mut b.slots, 1);
    b.slots.conns.get_mut(&1).unwrap().reads = true;
    b.slots.pump_streams();
    assert!(matches!(
        agent.try_recv(),
        Ok(HubMsg::TranscriptRead { .. })
    ));
    b.slots.on_agent(stream_chunk(
        A,
        0,
        vec![StreamLine {
            end: 1,
            items: finished_call("one", "tool"),
        }],
    ));
    b.settle_for(Duration::from_millis(100)).await;
    for forum in [group_topic(), b_200()] {
        assert!(b.calls().iter().any(|op| matches!(op, Op::Stream {text, ..} if op.posts() == Some(forum) && text.contains("tool"))));
    }
    drop(held);
    let worker = b.slots.stops.take().unwrap().worker;
    worker.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn stall_partial_primary_read_retries_only_the_unsent_suffix() {
    use answers::pool::Lane;
    use wire::StreamItem;
    let dir = TempDir::new("stall-primary");
    let mut slots = asked_slots(&dir);
    let mut calls = capture_dispatch(&mut slots);
    let pool = slots.stop_admission(Store::open(dir.path(), BotKey(1)).unwrap());
    let held = pool
        .charge(Lane::Background(Chat::GROUP), (1 << 20) - 20000)
        .unwrap();
    let lines: Vec<_> = ["first", &"a".repeat(4096), "last"]
        .into_iter()
        .enumerate()
        .map(|(i, text)| StreamLine {
            end: (i + 1) as u64,
            items: vec![StreamItem::Note { text: text.into() }],
        })
        .collect();
    slots.on_agent(stream_chunk(A, 0, lines.clone()));
    let first = accept_streams(&mut slots, &all_work(&mut calls));
    assert_eq!(first.len(), 1, "no later small job can pass the refusal");
    assert_eq!(stream_offset(&slots), Some(1));
    drop(held);
    tokio::time::advance(slots.options.stream_retry).await;
    let (tx, mut agent) = mpsc::channel(8);
    slots.conns.get_mut(&1).unwrap().to_agent = tx;
    slots.pump_streams();
    assert!(matches!(
        agent.try_recv(),
        Ok(HubMsg::TranscriptRead { from: Some(1), .. })
    ));
    slots.on_agent(stream_chunk(A, 1, lines[1..].to_vec()));
    let retry = accept_streams(&mut slots, &all_work(&mut calls));
    assert_eq!(retry.len(), 2);
    assert_eq!(stream_offset(&slots), Some(3));
    let worker = slots.stops.take().unwrap().worker;
    worker.await.unwrap();
}

#[tokio::test]
async fn stall_primary_refusal_stops_read_ahead_while_an_answer_is_in_flight() {
    let dir = TempDir::new("stall-primary-marker");
    let mut slots = asked_slots(&dir);
    let mut calls = capture_dispatch(&mut slots);
    slots.on_agent(stream_chunk(A, 0, turn_lines("question", 1, 2)));
    slots.on_hook(&stop(A, Some("answer")));
    assert_eq!(all_work(&mut calls).len(), 2);
    slots.on_stream_done(A, 1, None);
    let live = slots.streams.get_mut(A).unwrap();
    assert_eq!(live.unanswered(), 1);
    live.next_read = None;
    let (tx, mut agent) = mpsc::channel(8);
    slots.conns.get_mut(&1).unwrap().to_agent = tx;
    slots.pump_streams();
    assert!(
        agent.try_recv().is_err(),
        "must not read beyond a failed prefix"
    );
    slots.streams.get_mut(A).unwrap().answered(2, true);
    slots.stream_answered(A);
    assert!(slots.streams[A].rewind_at.is_some());
}

#[tokio::test]
async fn stall_status_backlog_leaves_room_for_a_full_forum_turn() {
    let dir = TempDir::new("stall-status");
    let mut b = Bench::new(&dir, private_owner());
    b.slots
        .stop_admission(Store::open(dir.path(), BotKey(1)).unwrap());
    let op = message_op(group_topic(), "status".into());
    let held = (0..17)
        .filter_map(|_| {
            b.slots
                .reserve_dispatch(Some(Chat::GROUP), &op, false, false, true)
                .ok()
                .flatten()
        })
        .collect::<Vec<_>>();
    assert!(!held.is_empty());
    let mut text = message_op(group_topic(), "x".repeat(4096));
    if let Op::Send { html, .. } = &mut text {
        *html = Some("x".repeat(4096));
    }
    assert!(
        b.slots
            .reserve_dispatch(Some(Chat::GROUP), &text, false, false, false)
            .is_ok()
    );
    let worker = b.slots.stops.take().unwrap().worker;
    worker.await.unwrap();
}

#[tokio::test]
async fn stall_slow_finish_must_not_park_a_transient_reservation_failure() {
    use answers::pool::Lane;
    let dir = TempDir::new("stall-slow-finish");
    let mut b = Bench::new(&dir, private_owner());
    b.slots.options.allowlist = [7].into_iter().collect();
    b.slots.registry.sessions.get_mut(A).unwrap().stream = None;
    let pool = b
        .slots
        .stop_admission(Store::open(dir.path(), BotKey(1)).unwrap());
    let mut done = b.slots.done_rx.take().unwrap();
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let auth = EventId::new();
    let (tx, mut hooks) = mpsc::channel(8);
    let http = tokio::spawn(ingress::serve_admitted(
        listener,
        Secret::parse(auth.as_str()).unwrap(),
        tx,
        pool.clone(),
        None,
    ));
    let post = stop(A, Some("admitted"));
    tokio::join!(
        async {
            b.slots.accept_input(hooks.recv().await.unwrap());
            b.slots.on_done(done.recv().await.unwrap());
        },
        Running::request(addr, &auth, &post)
    );
    http.abort();
    b.slots.pump_answers();
    // The writer started all three attempts. Deny only their render buffers.
    let mut starts = Vec::new();
    for _ in 0..3 {
        starts.push(
            tokio::time::timeout(WAIT, done.recv())
                .await
                .unwrap()
                .unwrap(),
        );
    }
    let full = pool
        .charge(Lane::Interactive(private_owner()), 4000 << 10)
        .unwrap();
    for event in starts {
        b.slots.on_done(event);
    }
    b.slots.pump_answers();
    let mut results = Vec::new();
    for _ in 0..3 {
        let report = tokio::time::timeout(WAIT, done.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(report, Done::StopWritten(_)),
            "no physical request under pressure"
        );
        results.push(report);
    }
    drop(full);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::time::resume();
    b.slots.pump_answers();
    for event in results {
        b.slots.on_done(event);
    }
    b.slots.pump_answers();
    b.transport.release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        while pool.usage() != (0, 0) {
            b.slots.on_done(done.recv().await.unwrap());
            b.slots.pump_answers();
        }
    })
    .await
    .expect("transient error parked the barrier");
    assert_eq!(b.sends("admitted").len(), 3);
    let worker = b.slots.stops.take().unwrap().worker;
    worker.await.unwrap();
}

struct Running {
    pool: answers::pool::Pool,
    probe: Arc<DispatchProbe>,
    auth: EventId,
    addr: std::net::SocketAddr,
    agents: mpsc::Sender<AgentEvent>,
    control: mpsc::UnboundedSender<Control>,
    actor: JoinHandle<()>,
    http: JoinHandle<()>,
}

impl Running {
    async fn start(dir: &TempDir, mut b: Bench) -> Self {
        b.slots.options.allowlist = [7].into_iter().collect();
        if b.slots.conns.is_empty() {
            b.slots.registry.sessions.get_mut(A).unwrap().stream = None;
        }
        let pool = b
            .slots
            .stop_admission(Store::open(dir.path(), BotKey(1)).unwrap());
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let auth = EventId::new();
        let (tx, hooks) = mpsc::channel(8);
        let http = tokio::spawn(ingress::serve_admitted(
            listener,
            Secret::parse(auth.as_str()).unwrap(),
            tx,
            pool.clone(),
            None,
        ));
        let (agents, rx) = mpsc::channel(8);
        let (control, commands) = mpsc::unbounded_channel();
        let actor = tokio::spawn(b.slots.run_admitted(rx, hooks, commands));
        Self {
            pool,
            probe: b.transport,
            auth,
            addr,
            agents,
            control,
            actor,
            http,
        }
    }

    async fn post(&self, post: &HookPost) {
        Self::request(self.addr, &self.auth, post).await;
    }

    async fn request(addr: std::net::SocketAddr, auth: &EventId, post: &HookPost) {
        let body = serde_json::to_vec(post).unwrap();
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        let header = format!(
            "POST {HOOK_PATH} HTTP/1.1\r\nHost: local\r\nAuthorization: Bearer {}\r\nContent-Length: {}\r\n\r\n",
            auth.as_str(),
            body.len()
        );
        tcp.write_all(header.as_bytes()).await.unwrap();
        tcp.write_all(&body).await.unwrap();
        let mut reply = String::new();
        tcp.read_to_string(&mut reply).await.unwrap();
        assert_eq!(reply.split_ascii_whitespace().nth(1), Some("204"));
    }

    async fn extra(&self) {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let secret = Secret::parse(self.auth.as_str()).unwrap();
        let server = tokio::spawn(ingress::serve_reply_agents(
            listener,
            secret.clone(),
            self.agents.clone(),
            None,
            self.pool.clone(),
            Default::default(),
        ));
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        tcp.write_all(&wire::encode(&AgentMsg::Hello { secret }))
            .await
            .unwrap();
        let register = serde_json::json!({"v":1,"type":"register","session_id":A,"host":"box","cwd":CWD,"claude_pid":10});
        tcp.write_all(format!("{register}\n").as_bytes())
            .await
            .unwrap();
        tcp.write_all(&wire::encode(&AgentMsg::Reply {
            text: "extra".into(),
        }))
        .await
        .unwrap();
        self.wait(|| !self.sends("extra").is_empty()).await;
        server.abort();
    }

    async fn wait(&self, ready: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !ready() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("physical sends did not progress");
    }

    fn sends(&self, text: &str) -> Vec<Place> {
        self.probe
            .fake
            .ops
            .lock()
            .unwrap()
            .iter()
            .filter_map(|op| match op {
                Op::Send { text: got, .. } if got == text => op.posts(),
                _ => None,
            })
            .collect()
    }

    async fn shutdown(self) {
        self.control.send(Control::Stop).unwrap();
        self.actor.await.unwrap();
        self.http.abort();
    }
}

#[tokio::test]
async fn stall_private_cannot_exhaust_fresh_forum_stops_or_replay_on_restart() {
    use wire::StreamItem;
    let dir = TempDir::new("stall-private-admitted");
    let old = stop(A, Some("old"));
    let store = RegistryStore::open(dir.path()).unwrap();
    let turns = MAX_QUEUED_MESSAGES as u64 / 2 + 2;
    for restart in [false, true] {
        let mut b = Bench::new(&dir, private_owner());
        if restart {
            let registry = store.load(GroupChat::UNIT).unwrap();
            let stream = registry.sessions[A].stream.clone().unwrap();
            assert_eq!(stream.offset, Some(0));
            assert_eq!(stream.mirrors.len(), 2);
            assert!(stream.mirrors.iter().all(|v| v.offset == Some(3 * turns)));
            b.slots.registry.sessions.get_mut(A).unwrap().stream = Some(stream);
        }
        b.slots.options.hold_answer = Duration::from_secs(30);
        b.slots.options.stream_every = Duration::from_secs(3600);
        let mut agent = connect_typing(&mut b.slots, 1);
        b.slots.conns.get_mut(&1).unwrap().reads = true;
        let h = Running::start(&dir, b).await;
        if restart {
            h.post(&old).await;
        }
        // Every Stop traverses loopback HTTP, the writer, dispatch barriers
        // and both schedulers. The private transport never completes a call.
        let range = if restart { turns..turns + 1 } else { 0..turns };
        for i in range {
            let label = if i == 0 {
                "old".to_owned()
            } else {
                format!("answer {i}")
            };
            if i == 0 {
                h.post(&old).await;
            } else {
                h.post(&stop(A, Some(&label))).await;
            }
            let tool = format!("tool {i}");
            loop {
                let Some(HubMsg::TranscriptRead { from: Some(at), .. }) =
                    tokio::time::timeout(Duration::from_secs(5), agent.recv())
                        .await
                        .unwrap()
                else {
                    panic!("expected a transcript read")
                };
                if at < 3 * i {
                    assert!(restart && at == 0, "unexpected replay at {at}");
                    h.agents
                        .send(stream_chunk(A, at, turn_lines("old question", 1, 2)))
                        .await
                        .unwrap();
                    continue;
                }
                assert_eq!(at, 3 * i);
                h.agents
                    .send(stream_chunk(
                        A,
                        at,
                        vec![
                            StreamLine {
                                end: at + 1,
                                items: vec![StreamItem::Prompt {
                                    text: format!("question {i}"),
                                }],
                            },
                            StreamLine {
                                end: at + 2,
                                items: finished_call(&tool, &tool),
                            },
                            StreamLine {
                                end: at + 3,
                                items: vec![StreamItem::TurnEnd],
                            },
                        ],
                    ))
                    .await
                    .unwrap();
                break;
            }
            for forum in [group_topic(), b_200()] {
                h.wait(|| h.sends(&label).contains(&forum)).await;
                let calls = h.probe.fake.ops.lock().unwrap();
                let recent = calls
                    .iter()
                    .filter(|op| op.posts() == Some(forum))
                    .rev()
                    .take(3)
                    .collect::<Vec<_>>();
                assert!(
                    matches!(recent.as_slice(), [Op::Send { text: a, .. }, Op::Stream {text: t, ..}, Op::Stream {text: q, ..}] if a == &label && t == &format!("tool {i} ✓") && q == &format!("> question {i}")),
                    "incorrect order at turn {i}: {recent:?}"
                );
            }
            if !restart {
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(60)).await;
                tokio::time::resume();
            }
        }
        assert!(h.probe.entered.load(Ordering::SeqCst));
        // The slow cursor doesn't reach the last turn. Its own hold expires
        // without delaying the forum or needing another inbound message.
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(31)).await;
        tokio::time::resume();
        if restart {
            assert!(h.sends("old").is_empty());
            h.probe.release.notify_one();
            h.wait(|| h.pool.usage() == (0, 0)).await;
        }
        let (slots, bytes) = h.pool.peak();
        assert!(slots < MAX_QUEUED_MESSAGES && bytes <= answers::pool::SHARED_BYTES);
        h.shutdown().await;
        let journal = Store::open(dir.path(), BotKey(1)).unwrap();
        let pending = journal.pending().count();
        assert!((1..MAX_QUEUED_MESSAGES / 2).contains(&pending));
        assert!(
            journal
                .pending()
                .all(|p| p.copies.iter().all(|c| match c.target.place.chat {
                    Chat::Private(_) =>
                        matches!(c.state, answers::State::Missing | answers::State::Unknown),
                    Chat::Group(_) => c.state == answers::State::Confirmed,
                }))
        );
    }
}

#[tokio::test(start_paused = true)]
async fn full_private_queue_keeps_both_forum_answers_and_drains_once() {
    let dir = TempDir::new("accepted-full-dm");
    let b = full_private(&dir).await;
    tokio::time::resume();
    let h = Running::start(&dir, b).await;
    let post = stop(A, Some("final"));
    h.post(&post).await;
    h.post(&post).await;
    h.extra().await;
    h.wait(|| h.sends("final").len() == 2 && h.sends("extra").len() == 2)
        .await;
    for answer in ["final", "extra"] {
        let sent = h.sends(answer);
        assert!(sent.contains(&group_topic()) && sent.contains(&b_200()));
    }
    h.probe.release.notify_one();
    h.wait(|| h.pool.usage() == (0, 0)).await;
    for answer in ["final", "extra"] {
        let sent = h.sends(answer);
        assert_eq!(sent.len(), 3);
        assert_eq!(sent.last(), Some(&private_700()));
    }
    assert!(h.probe.fake.ops().iter().all(|op| !matches!(op, Op::Send {text,..} if text.starts_with("control ") && op.posts() != Some(Place::topic(private_owner(), 701)))));
    h.shutdown().await;
    assert_eq!(
        Store::open(dir.path(), BotKey(1))
            .unwrap()
            .pending()
            .count(),
        0
    );
}

#[tokio::test(start_paused = true)]
async fn accepted_answer_survives_full_twin_queue() {
    let dir = TempDir::new("accepted-full-forum");
    let mut b = Bench::new(&dir, group_b());
    for n in 0..MAX_TWIN_POSTS {
        b.slots.on_hook(&stop(A, Some(&format!("line {n}"))));
        b.settle().await;
    }
    assert_eq!(b.slots.twin_posts_in(group_b()), MAX_TWIN_POSTS);
    assert_eq!(b.posted.len(), MAX_TWIN_POSTS * 2);
    tokio::time::resume();
    let h = Running::start(&dir, b).await;
    h.post(&stop(A, Some("last"))).await;
    h.extra().await;
    h.wait(|| h.sends("last").len() == 2 && h.sends("extra").len() == 2)
        .await;
    h.probe.release.notify_one();
    h.wait(|| {
        h.sends("last").len() == 3 && h.sends("extra").len() == 3 && h.pool.usage() == (0, 0)
    })
    .await;
    let texts: Vec<_> = h
        .probe
        .fake
        .ops()
        .into_iter()
        .filter(|op| op.posts() == Some(b_200()))
        .filter_map(|op| match op {
            Op::Send { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert!(texts.ends_with(&["last".into(), "extra".into()]));
    h.shutdown().await;
}

struct Script {
    probe: Arc<DispatchProbe>,
    attempts: Mutex<VecDeque<Option<ApiError>>>,
}

impl Transport for Script {
    async fn execute(&self, op: &Op) -> Delivery {
        let fake = &self.probe.fake;
        if matches!(op, Op::Send { notify: true, .. }) && op.posts() == Some(private_700()) {
            fake.ops.lock().unwrap().push(op.clone());
            if let Some(Some(error)) = self.attempts.lock().unwrap().pop_front() {
                return Err(error);
            }
            return fake.answer(op).await;
        }
        fake.execute(op).await
    }
}

fn scripted(dir: &TempDir, attempts: Vec<Option<ApiError>>) -> Bench {
    let mut b = Bench::new(dir, private_owner());
    let script = Arc::new(Script {
        probe: b.transport.clone(),
        attempts: Mutex::new(attempts.into()),
    });
    let outbox = Outbox::per_chat(script, FAST.into(), FAST.into());
    b.slots.dispatch = delivery::Dispatch::new(outbox, b.slots.done_tx.clone());
    let settings = &mut b.slots.registry.person_mut(owner_chat()).settings;
    settings.rich = true;
    settings.group.rich = false;
    b
}

fn error(code: i64, description: &str) -> Option<ApiError> {
    Some(ApiError::Telegram {
        code,
        description: description.into(),
    })
}

#[tokio::test]
async fn rich_refusal_then_unknown_second_part_preserves_the_confirmed_prefix() {
    let dir = TempDir::new("accepted-prefix");
    let mut b = scripted(
        &dir,
        vec![
            error(400, "RICH_MESSAGE_INVALID"),
            error(400, "can't parse entities"),
            None,
            error(502, "unavailable"),
        ],
    );
    let origin = AnswerOrigin {
        place: private_700(),
        id: 71,
    };
    let book = b.slots.origins.entry(A.to_owned()).or_default();
    book.hand(origin);
    book.observe(
        1,
        &[wire::StreamItem::Channel {
            private: true,
            message_id: 71,
            thread_id: origin.place.thread,
            prompt_id: Some("turn".into()),
        }],
    );
    let text = table_answer(2);
    let chunks = today_chunks(&text);
    assert_eq!(chunks.len(), 2);
    let post = hook(
        A,
        HookEvent::Stop {
            last_assistant_message: Some(text),
            prompt_id: Some("turn".into()),
            background: None,
        },
    );
    let h = Running::start(&dir, b).await;
    h.post(&post).await;
    h.post(&post).await;
    // The following answer can only pass a durable outcome on each view.
    h.post(&stop(A, Some("following"))).await;
    h.wait(|| h.sends("following").len() == 3 && h.pool.usage() == (0, 0))
        .await;
    let ops = h.probe.fake.ops();
    let sent = |place| {
        ops.iter()
            .filter(|op| op.posts() == Some(place) && matches!(op, Op::Send { notify: true, .. }))
            .collect::<Vec<_>>()
    };
    let dm = sent(private_700());
    assert_eq!(dm.len(), 5);
    assert!(matches!(dm[0], Op::Send { rich: Some(_), .. }));
    assert!(matches!(dm[1], Op::Send{html:Some(_),text,..} if text==&chunks[0].text));
    assert!(matches!(dm[2], Op::Send{html:None,text,..} if text==&chunks[0].text));
    assert!(matches!(dm[3], Op::Send{text,..} if text==&chunks[1].text));
    assert_eq!(
        dm.iter().map(|op| op.answer_target()).collect::<Vec<_>>(),
        [Some(71), None, None, Some(71), None]
    );
    for forum in [group_topic(), b_200()] {
        let parts = sent(forum);
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|op| op.answer_target().is_none()));
        for (op, chunk) in parts.iter().zip(&chunks) {
            assert!(matches!(op,Op::Send{text,rich:None,..} if text==&chunk.text));
        }
    }
    h.shutdown().await;
    let store = Store::open(dir.path(), BotKey(1)).unwrap();
    let pending = store.pending().next().unwrap();
    assert_eq!(pending.key, answers::Key::stop(&post.event_id));
    assert_eq!(pending.copies.len(), 3);
    for copy in &pending.copies {
        assert_eq!(copy.target.parts, 2);
        assert!(!copy.target.rich);
        if copy.target.place == private_700() {
            assert_eq!(copy.confirmed, 1);
            assert_eq!(copy.state, answers::State::Unknown);
        } else {
            assert_eq!(copy.confirmed, 2);
            assert_eq!(copy.state, answers::State::Confirmed);
        }
    }
    drop(store);
    let h = Running::start(&dir, scripted(&dir, vec![])).await;
    h.post(&post).await;
    h.post(&stop(A, Some("fresh"))).await;
    h.wait(|| h.sends("fresh").len() == 3 && h.pool.usage() == (0, 0))
        .await;
    for chunk in chunks {
        assert!(h.sends(&chunk.text).is_empty());
    }
    h.shutdown().await;
}

#[tokio::test]
async fn unshare_during_admission_cannot_resurrect_a_copy_on_republication() {
    let dir = TempDir::new("accepted-withdraw");
    let mut b = scripted(&dir, vec![]);
    b.slots.options.allowlist = [7].into_iter().collect();
    b.slots.registry.sessions.get_mut(A).unwrap().stream = None;
    let pool = b
        .slots
        .stop_admission(Store::open(dir.path(), BotKey(1)).unwrap());
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let auth = EventId::new();
    let (tx, mut hooks) = mpsc::channel(8);
    let http = tokio::spawn(ingress::serve_admitted(
        listener,
        Secret::parse(auth.as_str()).unwrap(),
        tx,
        pool.clone(),
        None,
    ));
    let old = stop(A, Some("before withdrawal"));
    let (actor, control) = tokio::join!(
        async {
            b.slots.accept_input(hooks.recv().await.unwrap());
            // Force withdrawal and re-share of the same physical address before
            // the actor can see the completion of the admission write.
            b.slots.unshare_slot(SlotId(0), GroupChat::of(B_ID));
            Bench::published(&mut b.slots.registry, SlotId(0), b_200());
            let (control, commands) = mpsc::unbounded_channel();
            let actor = tokio::spawn(b.slots.run_admitted(mpsc::channel(1).1, hooks, commands));
            (actor, control)
        },
        Running::request(addr, &auth, &old)
    )
    .0;
    Running::request(addr, &auth, &stop(A, Some("after withdrawal"))).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while pool.usage() != (0, 0) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let ops = b.transport.fake.ops();
    let sent = |label| {
        ops.iter()
            .filter(|op| matches!(op,Op::Send{text,..} if text==label))
            .filter_map(Op::posts)
            .collect::<Vec<_>>()
    };
    let before = sent("before withdrawal");
    assert_eq!(before.len(), 2);
    assert!(before.contains(&private_700()) && before.contains(&group_topic()));
    assert_eq!(sent("after withdrawal").len(), 3);
    control.send(Control::Stop).unwrap();
    actor.await.unwrap();
    http.abort();
    assert_eq!(
        Store::open(dir.path(), BotKey(1))
            .unwrap()
            .pending()
            .count(),
        0
    );
}

#[tokio::test]
async fn withdrawn_view_cannot_debit_a_late_attempt_or_erase_an_unknown_result() {
    use crate::hub::{
        config::FloodScope,
        flood::{Class, Gate, Method},
        scheduler::{ATTEMPT_FENCE, Fence},
    };
    let gate = Gate::new(BotKey(1), FloodScope::Auto, FAST.into(), FAST.into());
    let before = Fence::answer();
    let attempt = || async {
        gate.start(
            Method::SendMessage,
            Some(private_owner()),
            Default::default(),
        )
    };
    before.cancel();
    assert!(matches!(
        ATTEMPT_FENCE.scope(before.clone(), attempt()).await,
        Err(ApiError::Deferred(_))
    ));
    assert!(before.cancelled_unsent());
    assert_eq!(gate.count(Method::SendMessage, Class::Private).0, 0);
    let after = Fence::answer();
    assert!(ATTEMPT_FENCE.scope(after.clone(), attempt()).await.is_ok());
    after.cancel();
    assert!(!after.cancelled_unsent());
    assert_eq!(gate.count(Method::SendMessage, Class::Private).0, 1);
}

#[tokio::test]
async fn admitted_answers_wait_for_only_their_own_separator() {
    for held in [private_700(), group_topic()] {
        let dir = TempDir::new("stream-admission-separator");
        let mut b = Bench::new(&dir, held.chat);
        for at in [private_700(), group_topic(), b_200()] {
            b.slots.registry.slots[0]
                .view_mut(at.chat)
                .unwrap()
                .pending_separator = Some("boundary".into());
            let job = b.slots.registry.separator_job(SlotId(0), at.chat).unwrap();
            let op = topic_op(&job);
            b.slots.hand_off(Work::Topic(job), op);
        }
        b.settle_for(Duration::from_millis(150)).await;
        assert_eq!(b.sends("boundary").len(), 3);
        assert_eq!(b.posted.len(), 2);
        let h = Running::start(&dir, b).await;
        h.extra().await;
        let post = stop(A, Some("admitted"));
        h.post(&post).await;
        h.post(&post).await;
        h.wait(|| h.sends("admitted").len() == 2).await;
        assert!(!h.sends("admitted").contains(&held));
        assert_eq!(h.sends("extra").len(), 2);
        h.probe.release.notify_one();
        h.wait(|| h.sends("admitted").len() == 3 && h.pool.usage() == (0, 0))
            .await;
        for p in [private_700(), group_topic(), b_200()] {
            let calls: Vec<_> = h
                .probe
                .fake
                .ops()
                .into_iter()
                .filter(|op| op.posts() == Some(p))
                .filter_map(|op| match op {
                    Op::Send { text, .. } => Some(text),
                    _ => None,
                })
                .collect();
            assert_eq!(calls, ["boundary", "extra", "admitted"]);
        }
        h.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn faster_forum_pairs_the_stop_once_and_private_lines_still_precede_its_copy() {
    let dir = TempDir::new("stream-admission");
    let mut b = full_private(&dir).await;
    tokio::time::resume();
    let mut agent = connect_typing(&mut b.slots, 1);
    b.slots.conns.get_mut(&1).unwrap().reads = true;
    b.slots.options.hold_answer = Duration::from_secs(30);
    let h = Running::start(&dir, b).await;
    let post = stop(A, Some("admitted"));
    h.post(&post).await;
    h.post(&post).await;
    let read = |from| {
        stream_chunk(
            A,
            from,
            if from == 0 {
                turn_lines("question", 1, 2)
            } else {
                Vec::new()
            },
        )
    };
    let Ok(Some(HubMsg::TranscriptRead { from: Some(0), .. })) =
        tokio::time::timeout(Duration::from_secs(2), agent.recv()).await
    else {
        panic!("forum read")
    };
    h.agents.send(read(0)).await.unwrap();
    h.wait(|| h.sends("admitted").len() == 2).await;
    assert!(!h.sends("admitted").contains(&private_700()));
    h.probe.release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(msg) = agent.recv().await {
            if let HubMsg::TranscriptRead { from: Some(at), .. } = msg {
                h.agents.send(read(at)).await.unwrap();
                if at == 0 {
                    return;
                }
            }
        }
        panic!("agent left before private catch-up");
    })
    .await
    .unwrap();
    h.wait(|| h.sends("admitted").len() == 3 && h.pool.usage() == (0, 0))
        .await;
    let ops = h.probe.fake.ops();
    for place in [private_700(), group_topic(), b_200()] {
        let posts: Vec<_> = ops
            .iter()
            .filter(|op| op.posts() == Some(place))
            .filter_map(|op| match op {
                Op::Send { text, .. } if text == "admitted" => Some("answer"),
                Op::Stream { text, .. } if text == "> question" => Some("line"),
                _ => None,
            })
            .collect();
        assert_eq!(posts, ["line", "answer"]);
    }
    h.shutdown().await;
}

/// TASK-128 step 1: a private primary locally refused before dispatch must
/// not turn an admitted forum twin into a false `failed`. The twin really
/// took the bytes; the agent hears a partial confirmation.
#[tokio::test]
async fn locally_refused_private_primary_with_admitted_forum_mirror_reports_partial() {
    use answers::pool::Lane;
    let dir = TempDir::new("file-twin-feedback");
    let mut b = Bench::new(&dir, private_owner());
    // One published forum mirror (GROUP topic 100); the second group goes.
    b.slots.unshare_slot(SlotId(0), GroupChat::of(B_ID));
    let pool = b
        .slots
        .stop_admission(Store::open(dir.path(), BotKey(1)).unwrap());
    // A fake Telegram that records every file call (method, chat, bytes) and
    // gives each a distinct positive message id.
    #[derive(Default)]
    struct Seen {
        calls: Mutex<Vec<(Place, usize, Vec<u8>)>>,
        next: std::sync::atomic::AtomicI64,
    }
    struct FileFake {
        inner: Arc<DispatchProbe>,
        seen: Arc<Seen>,
    }
    impl Transport for FileFake {
        async fn execute(&self, op: &Op) -> Delivery {
            let item = match op {
                Op::SendPhoto {
                    chat,
                    thread_id,
                    document,
                    ..
                } => Some((Place::new(*chat, *thread_id), document)),
                Op::SendDocument {
                    chat,
                    thread_id,
                    document,
                    ..
                } => Some((Place::new(*chat, *thread_id), document)),
                _ => None,
            };
            if let Some((place, document)) = item {
                self.inner.fake.ops.lock().unwrap().push(op.clone());
                self.seen.calls.lock().unwrap().push((
                    place,
                    document.bytes.len(),
                    document.bytes.to_vec(),
                ));
                let id = self
                    .seen
                    .next
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    .max(1);
                return Ok(Outcome::Sent(Message {
                    message_id: id,
                    ..Message::default()
                }));
            }
            self.inner.execute(op).await
        }
    }
    let seen = Arc::new(Seen::default());
    let fake = Arc::new(FileFake {
        inner: b.transport.clone(),
        seen: seen.clone(),
    });
    let outbox = Outbox::per_chat(fake, FAST.into(), FAST.into());
    b.slots.dispatch = delivery::Dispatch::new(outbox, b.slots.done_tx.clone());
    // The private chat's background lane has no slot left for the primary;
    // a forum chat still has room for its twin.
    let held = pool
        .ticket(
            Lane::Background(private_owner()),
            MAX_QUEUED_MESSAGES / 2,
            0,
        )
        .unwrap();
    // Preconditions: the same document is refused for the private topic and
    // admitted for the forum topic.
    let probe = || Op::SendDocument {
        origin: None,
        chat: private_owner(),
        thread_id: Some(700),
        document: Document {
            file_name: "report.md".into(),
            bytes: bytes::Bytes::from_static(b"x"),
            caption: None,
        },
        notify: false,
    };
    assert!(
        b.slots
            .reserve_dispatch(Some(private_owner()), &probe(), false, true, false)
            .is_err()
    );
    let mut forum_probe = probe();
    if let Op::SendDocument {
        chat, thread_id, ..
    } = &mut forum_probe
    {
        *chat = Chat::GROUP;
        *thread_id = Some(100);
    }
    let credit = b
        .slots
        .reserve_dispatch(Some(Chat::GROUP), &forum_probe, false, true, false)
        .expect("forum admits the same document");
    drop(credit);
    let mut agent = connect_files(&mut b.slots, 1, A, Some(10), true);
    let body = b"# Report\n\nsynthetic only\n";
    offer(&mut b.slots, 1, 1, "report.md", body.len() as u64);
    assert_eq!(file_answers(&mut agent), [(1, FileOutcome::Accepted)]);
    send_bytes(&mut b.slots, 1, 1, body);
    b.settle().await;
    let answers = file_answers(&mut agent);
    assert!(
        !answers
            .iter()
            .any(|(_, outcome)| *outcome == FileOutcome::Failed),
        "the admitted mirror took the file; no total failure may be reported: {answers:?}"
    );
    assert!(
        answers.contains(&(1, FileOutcome::Sent)),
        "partial confirmation expected: {answers:?}"
    );
    let calls = seen.calls.lock().unwrap();
    assert_eq!(calls.len(), 1, "only the forum twin was attempted");
    assert_eq!(calls[0].0, group_topic());
    assert_eq!(calls[0].1, body.len());
    assert_eq!(calls[0].2, body);
    drop(calls);
    drop(held);
    b.transport.release.notify_one();
}

/// TASK-128 step 4: an agent that asked for receipts sees the partial state
/// of a locally refused primary with a forum twin that took the file: a
/// non-final `other` receipt after full assembly, then one final receipt
/// with independent confirmed and rejected bits.
#[tokio::test]
async fn reported_file_with_refused_primary_and_taken_twin_gets_progress_and_partial_final() {
    use answers::pool::Lane;
    let dir = TempDir::new("file-twin-report");
    let mut b = Bench::new(&dir, private_owner());
    b.slots.unshare_slot(SlotId(0), GroupChat::of(B_ID));
    let pool = b
        .slots
        .stop_admission(Store::open(dir.path(), BotKey(1)).unwrap());
    struct FileFake(Arc<DispatchProbe>);
    impl Transport for FileFake {
        async fn execute(&self, op: &Op) -> Delivery {
            if matches!(
                op,
                Op::SendDocument { .. } | Op::SendPhoto { .. } | Op::SendAlbum { .. }
            ) {
                return Ok(Outcome::Sent(Message {
                    message_id: 77,
                    ..Message::default()
                }));
            }
            self.0.execute(op).await
        }
    }
    let fake = Arc::new(FileFake(b.transport.clone()));
    let outbox = Outbox::per_chat(fake, FAST.into(), FAST.into());
    b.slots.dispatch = delivery::Dispatch::new(outbox, b.slots.done_tx.clone());
    let held = pool
        .ticket(
            Lane::Background(private_owner()),
            MAX_QUEUED_MESSAGES / 2,
            0,
        )
        .unwrap();
    let mut agent = connect_files(&mut b.slots, 1, A, Some(10), true);
    let body = b"# Report\n\nsynthetic only\n";
    from_agent(
        &mut b.slots,
        1,
        AgentMsg::FileOffer {
            transfer_id: 1,
            name: "report.md".into(),
            size: body.len() as u64,
            caption: Some("see".into()),
            parts: Vec::new(),
            report: true,
        },
    );
    send_bytes(&mut b.slots, 1, 1, body);
    b.settle().await;
    let mut answers = Vec::new();
    while let Ok(msg) = agent.try_recv() {
        if let HubMsg::FileAnswer {
            transfer_id,
            outcome,
            parts,
            receipt,
        } = msg
        {
            answers.push((transfer_id, outcome, parts, receipt));
        }
    }
    assert_eq!(answers.len(), 3, "{answers:?}");
    assert_eq!(
        (answers[0].0, answers[0].1, answers[0].3.clone()),
        (1, FileOutcome::Accepted, None)
    );
    let progress = answers[1].3.as_ref().expect("progress receipt");
    assert_eq!(answers[1].1, FileOutcome::Other);
    assert!(!progress.is_final);
    assert!(progress.parts[0].pending && progress.parts[0].rejected);
    let final_ = answers[2].3.as_ref().expect("final receipt");
    assert_eq!(answers[2].1, FileOutcome::Sent);
    assert!(answers[2].2.is_empty(), "a single file has no legacy parts");
    assert!(final_.is_final);
    assert!(final_.parts[0].confirmed && final_.parts[0].rejected);
    assert!(!final_.parts[0].pending && !final_.parts[0].unknown);
    drop(held);
}
