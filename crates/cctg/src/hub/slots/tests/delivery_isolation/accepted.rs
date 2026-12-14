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
        },
    );
    let h = Running::start(&dir, b).await;
    h.post(&post).await;
    h.post(&post).await;
    // The following answer can only pass a durable outcome on each view.
    h.post(&stop(A, Some("following"))).await;
    h.wait(|| h.sends("following").len() == 3 && h.pool.usage().0 == 1)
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
