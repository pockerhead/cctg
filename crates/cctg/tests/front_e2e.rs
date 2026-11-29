//! The frontend link end to end (TASK-101): `serve_agents_and_frontends` on
//! a TLS listener, a pinned client in this process speaking the frames of
//! `cctg_front::proto`. The fleet comes from the real `Slots` actor (with
//! the real `Scheduler` and a fake Telegram) where events matter, else from
//! a bare `Bus`. The pulse tests (slice 3) add the real `cctg agent` binary
//! of one session, linked over the same TLS listener with an agent secret.

use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::time::Duration;

use cctg::device::canonical_cwd;
use cctg::fleet::{Cursor, Event, SessionView};
use cctg::hub::api::{ApiError, ForumTopic, Message};
use cctg::hub::chat::{GroupChat, PrivateChat};
use cctg::hub::config::Allowlist;
use cctg::hub::devices::Devices;
use cctg::hub::fleet::{Bus, FeedItem, FeedStart, FleetAsk, Viewer};
use cctg::hub::front::{Front, MAX_FRONT_LINKS, Names};
use cctg::hub::frontws;
use cctg::hub::ingress::{self, AgentEvent, Listener};
use cctg::hub::registry::RegistryStore;
use cctg::hub::scheduler::{BucketConfig, Delivery, Op, Outcome, Scheduler, Transport};
use cctg::hub::slots::{Control, Options, Slots};
use cctg::tls::{Acceptor, CertPin, HubAddr, Reloadable, Stream};
use cctg::wire::{self, AgentMsg, Heartbeat, HookEvent, HookPost, HubMsg, Rejection, Role, Secret};
use cctg_front::fleet::Resync;
use cctg_front::proto::{
    self, ActionOutcome, Bye, ClientInfo, ErrorCode, FrontMsg, HubFrontMsg, ReadError,
};
use futures_util::{SinkExt, StreamExt};
use rustls::pki_types::pem::PemObject;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinHandle;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{Error as WsError, Message as WsMessage};
use transcript::{Item, ItemPage, PageAt};

mod common;

const WAIT: Duration = Duration::from_secs(10);
const GROUP_ID: i64 = -1001;
const THREAD: i64 = 100;

const ANNA: i64 = 7_319_402_518;

fn anna() -> PrivateChat {
    PrivateChat::of_user(ANNA)
}

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("cctg-front-e2e-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tls() -> (Acceptor, CertPin) {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let key =
        rustls::pki_types::PrivateKeyDer::from_pem_slice(signing_key.serialize_pem().as_bytes())
            .unwrap();
    Acceptor::new(vec![cert.der().clone()], key).unwrap()
}

// ---------------------------------------------------------------- fake Telegram

#[derive(Default)]
struct Fake {
    ops: AtomicUsize,
    next_id: AtomicI64,
    /// Topics created.
    created: AtomicUsize,
    /// Every call gets a 600 s `retry_after`: the scheduler's queue waits.
    flood: AtomicBool,
}

impl Transport for Fake {
    async fn execute(&self, op: &Op) -> Delivery {
        self.ops.fetch_add(1, Ordering::SeqCst);
        if self.flood.load(Ordering::SeqCst) {
            return Err(ApiError::RetryAfter(Duration::from_secs(600)));
        }
        let id = 1000 + self.next_id.fetch_add(1, Ordering::SeqCst);
        if matches!(op, Op::CreateTopic { .. }) {
            self.created.fetch_add(1, Ordering::SeqCst);
        }
        match op {
            Op::CreateTopic { name, .. } => Ok(Outcome::Topic(ForumTopic {
                message_thread_id: THREAD,
                name: name.clone(),
                icon_custom_emoji_id: None,
            })),
            Op::Send { .. } | Op::SendDocument { .. } | Op::Stream { .. } => {
                Ok(Outcome::Sent(Message {
                    message_id: id,
                    ..Message::default()
                }))
            }
            _ => Ok(Outcome::Done),
        }
    }
}

// ---------------------------------------------------------------- hub

/// The records of one test: two frontends and an agent device of one owner.
struct Book {
    _dir: Dir,
    devices: Devices,
    first: wire::Secret,
    first_id: String,
    second: wire::Secret,
    agent: wire::Secret,
}

fn book(name: &str) -> Book {
    let dir = Dir::new(name);
    let devices = Devices::open(&dir.0, None).unwrap();
    let frontend = || {
        let code = devices.mint_frontend_code(anna(), "Анна").unwrap();
        devices.join_as(&code, "desk", Role::Frontend).unwrap()
    };
    let (first, second) = (frontend(), frontend());
    let code = devices.mint_code().unwrap();
    let agent = devices.join(&code, "box").unwrap();
    devices.set_owner(&agent.id, anna()).unwrap();
    Book {
        _dir: dir,
        devices,
        first: first.secret,
        first_id: first.id,
        second: second.secret,
        agent: agent.secret,
    }
}

struct Hub {
    agent: HubAddr,
    /// The listener's address and certificate, for the agent binary.
    addr: SocketAddr,
    pin: CertPin,
    front: Front,
    /// Agent events, unless the slots actor takes them.
    agents: mpsc::Receiver<AgentEvent>,
    hooks: Option<mpsc::Sender<HookPost>>,
    /// Question hooks of the slots actor (TASK-107's answer tests).
    questions: Option<mpsc::Sender<cctg::hub::ingress::QuestionAsk>>,
    fake: Arc<Fake>,
    tasks: Vec<JoinHandle<()>>,
    _control: Option<mpsc::UnboundedSender<Control>>,
    _state: Option<Dir>,
}

impl Drop for Hub {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

fn front_of(devices: &Devices, fleet: mpsc::Sender<FleetAsk>, allowlist: Allowlist) -> Front {
    Front {
        fleet,
        devices: devices.clone(),
        allowlist,
        names: Names::default(),
        links: Arc::default(),
        cap: Arc::new(Semaphore::new(MAX_FRONT_LINKS)),
        heartbeat: Heartbeat::default(),
        items: mpsc::channel(1).0,
        actions: mpsc::channel(1).0,
        watches: Default::default(),
        live: tokio::sync::broadcast::channel(1).0,
        counters: Default::default(),
    }
}

fn owners() -> Allowlist {
    [ANNA].into_iter().collect()
}

/// The TLS listener over `front`, its agent events to `agents`.
async fn listen(
    devices: &Devices,
    front: Front,
    agents: mpsc::Sender<AgentEvent>,
) -> (HubAddr, SocketAddr, CertPin, JoinHandle<()>) {
    let (acceptor, pin) = tls();
    let tcp = ingress::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    let addr = tcp.local_addr().unwrap();
    let task = tokio::spawn(ingress::serve_agents_and_frontends(
        Listener::tls(tcp, acceptor),
        devices.clone(),
        agents,
        front,
    ));
    let hub = HubAddr::pinned(&addr.to_string(), pin).unwrap();
    (hub, addr, pin, task)
}

/// A hub whose fleet is a bus without events.
async fn bare_hub(devices: &Devices, change: impl FnOnce(&mut Front)) -> Hub {
    let (fleet, mut asks) = mpsc::channel::<FleetAsk>(16);
    let responder = tokio::spawn(async move {
        let bus = Bus::new(16, tokio::time::Instant::now());
        while let Some(ask) = asks.recv().await {
            let _ = ask.reply.send(bus.attach(ask.since));
        }
    });
    let mut front = front_of(devices, fleet, owners());
    change(&mut front);
    let (agents_tx, agents) = mpsc::channel(64);
    let (agent, addr, pin, task) = listen(devices, front.clone(), agents_tx).await;
    Hub {
        agent,
        addr,
        pin,
        front,
        agents,
        hooks: None,
        questions: None,
        fake: Arc::default(),
        tasks: vec![task, responder],
        _control: None,
        _state: None,
    }
}

/// A hub whose fleet is the real slots actor.
async fn slots_hub(devices: &Devices, name: &str) -> Hub {
    let state = Dir::new(&format!("{name}-state"));
    let fake = Arc::new(Fake::default());
    let bucket = BucketConfig {
        capacity: 1000,
        refill_every: Duration::from_millis(1),
        min_gap: Duration::ZERO,
    };
    let (scheduler, outbox) = Scheduler::new(fake.clone(), bucket);
    let sched = tokio::spawn(scheduler.run());
    let store = RegistryStore::open(&state.0).unwrap();
    let registry = store.load(GroupChat::of(GROUP_ID)).unwrap();
    let options = Options {
        grace: Duration::ZERO,
        stream_every: Duration::from_millis(50),
        stream_retry: Duration::from_millis(200),
        ..Options::default()
    };
    let mut slots = Slots::new(registry, store, outbox, options);
    let fleet = slots.fleet_asks();
    let links = slots.front_links();
    let (items, watches) = (slots.item_asks(), slots.watches());
    let (live, counters) = (slots.live_pages(), slots.item_counters());
    let actions = slots.action_asks();
    let questions = slots.question_asks();
    let (agents_tx, agents_rx) = mpsc::channel(64);
    let (hooks, hooks_rx) = mpsc::channel(64);
    let (control, control_rx) = mpsc::unbounded_channel::<Control>();
    let actor = tokio::spawn(slots.run(agents_rx, hooks_rx, control_rx));
    let mut front = front_of(devices, fleet, owners());
    front.links = links;
    front.items = items;
    front.watches = watches;
    front.live = live;
    front.counters = counters;
    front.actions = actions;
    let (agent, addr, pin, task) = listen(devices, front.clone(), agents_tx).await;
    let (_, agents) = mpsc::channel(1);
    Hub {
        agent,
        addr,
        pin,
        front,
        agents,
        hooks: Some(hooks),
        questions: Some(questions),
        fake,
        tasks: vec![task, actor, sched],
        _control: Some(control),
        _state: Some(state),
    }
}

fn start(session: &str, cwd: &str) -> HookPost {
    HookPost::new(
        "box".into(),
        session.into(),
        cwd.into(),
        String::new(),
        HookEvent::SessionStart {
            source: Some("startup".into()),
            claude_pid: None,
            parent_claude_pid: None,
        },
    )
}

// ---------------------------------------------------------------- client

struct Client {
    stream: BufReader<Stream>,
    line: Vec<u8>,
}

impl Client {
    /// `hello` with `secret`, nothing else.
    async fn hello(hub: &HubAddr, secret: &Secret) -> Self {
        let stream = tokio::time::timeout(WAIT, hub.connect())
            .await
            .unwrap()
            .unwrap();
        let mut client = Self {
            stream: BufReader::new(stream),
            line: Vec::new(),
        };
        wire::write_msg(
            client.stream.get_mut(),
            &AgentMsg::Hello {
                secret: secret.clone(),
            },
        )
        .await
        .unwrap();
        client
    }

    async fn send(&mut self, msg: &FrontMsg) {
        let mut frame = proto::encode(msg);
        frame.push(b'\n');
        self.raw(&frame).await;
    }

    async fn raw(&mut self, bytes: &[u8]) {
        let write = self.stream.get_mut();
        write.write_all(bytes).await.unwrap();
        write.flush().await.unwrap();
    }

    /// The next frame; `None` at the end of the link. Cancel-safe: a cut
    /// line is kept for the next call.
    async fn next(&mut self) -> Option<HubFrontMsg> {
        let read = tokio::time::timeout(
            WAIT,
            wire::read_line_max(&mut self.stream, &mut self.line, proto::MAX_DOWN + 1),
        )
        .await
        .expect("a frame or the end in time");
        read.ok()?;
        let frame = proto::decode_hub(&self.line).expect("a hub frame");
        self.line.clear();
        Some(frame)
    }

    async fn frame(&mut self) -> HubFrontMsg {
        self.next().await.expect("a frame")
    }

    async fn attach(&mut self, since: Option<Cursor>) {
        self.send(&FrontMsg::AttachFrontend {
            since,
            caps: vec![proto::CAP_FLEET.into()],
            client: ClientInfo::default(),
        })
        .await;
    }

    /// `hello` and `attach_frontend{since: None}`: the `attached` frame and
    /// the snapshot's cursor.
    async fn attached(hub: &HubAddr, secret: &Secret) -> (Self, HubFrontMsg, Cursor) {
        let mut client = Self::hello(hub, secret).await;
        client.attach(None).await;
        let attached = client.frame().await;
        assert!(
            matches!(attached, HubFrontMsg::Attached { .. }),
            "{attached:?}"
        );
        let HubFrontMsg::Snapshot { snapshot, .. } = client.frame().await else {
            panic!("a snapshot");
        };
        (client, attached, snapshot.cursor)
    }

    /// The link ends without another frame than `last`.
    async fn ends_after(&mut self, last: HubFrontMsg) {
        assert_eq!(self.next().await, Some(last));
        assert_eq!(self.next().await, None);
    }
}

/// Events until both a slot and a session upsert came, checking that their
/// numbers follow `cursor`; the last number.
async fn slot_and_session(client: &mut Client, cursor: Cursor) -> u64 {
    let (mut slot, mut session, mut seq) = (false, false, cursor.seq);
    while !(slot && session) {
        match client.frame().await {
            HubFrontMsg::Event { seq: got, event } => {
                assert_eq!(got, seq + 1, "numbers follow each other");
                seq = got;
                slot |= matches!(event, Event::SlotUpsert(_));
                session |= matches!(event, Event::SessionUpsert(_));
            }
            other => panic!("an event, not {other:?}"),
        }
    }
    seq
}

/// Events until none came for half a second, numbered after `last`; the
/// last number.
async fn settle(client: &mut Client, mut last: u64) -> u64 {
    while let Ok(frame) = tokio::time::timeout(Duration::from_millis(500), client.next()).await {
        match frame {
            Some(HubFrontMsg::Event { seq, .. }) => {
                assert_eq!(seq, last + 1);
                last = seq;
            }
            other => panic!("an event, not {other:?}"),
        }
    }
    last
}

// ---------------------------------------------------------------- tests

/// Criterion 1: `attached`, a snapshot with every record, then live events
/// over a real TLS link.
#[tokio::test]
async fn snapshot_then_live_events_over_tls() {
    let book = book("snapshot");
    let hub = slots_hub(&book.devices, "snapshot").await;
    let mut client = Client::hello(&hub.agent, &book.first).await;
    client.attach(None).await;
    match client.frame().await {
        HubFrontMsg::Attached {
            caps,
            frontend_id,
            display_name,
        } => {
            assert_eq!(caps, ["fleet", "devices", "pulse", "items", "actions"]);
            assert_eq!(frontend_id, book.first_id);
            assert_eq!(display_name, "Анна");
        }
        other => panic!("attached, not {other:?}"),
    }
    let HubFrontMsg::Snapshot { snapshot, devices } = client.frame().await else {
        panic!("a snapshot");
    };
    assert!(snapshot.slots.is_empty() && snapshot.sessions.is_empty());
    assert_eq!(devices.len(), 3);
    assert_eq!(
        devices
            .iter()
            .filter(|d| d.role == proto::Role::Frontend)
            .count(),
        2
    );
    assert_eq!(hub.front.links.load(Ordering::Relaxed), 1);

    let hooks = hub.hooks.as_ref().unwrap();
    hooks
        .send(start("aaaaaaaa-0000-4000-8000-000000000001", "/w/a"))
        .await
        .unwrap();
    slot_and_session(&mut client, snapshot.cursor).await;
    assert!(
        hub.fake.ops.load(Ordering::SeqCst) > 0,
        "Telegram got its topic too"
    );
}

/// Criterion 2: a reconnect with `since` gets exactly the missed events and
/// no snapshot; a cursor of another run or ahead of the stream gets a
/// resync and a snapshot.
#[tokio::test]
async fn reconnect_replays_or_resyncs() {
    let book = book("replay");
    let hub = slots_hub(&book.devices, "replay").await;
    let hooks = hub.hooks.clone().unwrap();
    let (mut client, _, cursor) = Client::attached(&hub.agent, &book.first).await;
    hooks
        .send(start("aaaaaaaa-0000-4000-8000-000000000001", "/w/a"))
        .await
        .unwrap();
    let seen = Cursor {
        epoch: cursor.epoch,
        seq: slot_and_session(&mut client, cursor).await,
    };
    drop(client);

    // Three changes while away; a second link sees them all.
    let (mut watcher, _, at) = Client::attached(&hub.agent, &book.second).await;
    let mut last = at.seq;
    for (n, cwd) in [(2, "/w/b"), (3, "/w/c"), (4, "/w/d")] {
        hooks
            .send(start(
                &format!("aaaaaaaa-0000-4000-8000-00000000000{n}"),
                cwd,
            ))
            .await
            .unwrap();
        last = slot_and_session(
            &mut watcher,
            Cursor {
                epoch: at.epoch,
                seq: last,
            },
        )
        .await;
    }
    let last = settle(&mut watcher, last).await;

    let mut back = Client::hello(&hub.agent, &book.first).await;
    back.attach(Some(seen)).await;
    assert!(matches!(back.frame().await, HubFrontMsg::Attached { .. }));
    for seq in seen.seq + 1..=last {
        match back.frame().await {
            HubFrontMsg::Event { seq: got, .. } => assert_eq!(got, seq),
            other => panic!("event {seq}, not {other:?}"),
        }
    }
    back.send(&FrontMsg::Ping).await;
    assert_eq!(
        back.frame().await,
        HubFrontMsg::Pong,
        "no snapshot after the replay"
    );

    for (since, reason) in [
        (
            Cursor {
                epoch: seen.epoch.wrapping_add(1),
                seq: 1,
            },
            Resync::Restarted,
        ),
        (
            Cursor {
                epoch: seen.epoch,
                seq: last + 100,
            },
            Resync::Unknown,
        ),
    ] {
        let mut again = Client::hello(&hub.agent, &book.first).await;
        again.attach(Some(since)).await;
        assert!(matches!(again.frame().await, HubFrontMsg::Attached { .. }));
        assert_eq!(again.frame().await, HubFrontMsg::Resync { reason });
        let HubFrontMsg::Snapshot { snapshot, .. } = again.frame().await else {
            panic!("a snapshot after the resync");
        };
        assert_eq!(snapshot.cursor.seq, last);
        assert_eq!(snapshot.slots.len(), 4);
    }
}

#[tokio::test]
async fn an_unknown_frame_gets_an_error_and_the_link_stays() {
    let book = book("unknown");
    let hub = bare_hub(&book.devices, |_| {}).await;
    let (mut client, _, _) = Client::attached(&hub.agent, &book.first).await;
    client.raw(b"{\"v\":1,\"type\":\"teleport\"}\n").await;
    assert_eq!(
        client.frame().await,
        HubFrontMsg::Error {
            code: ErrorCode::UnknownType,
            about: Some("teleport".into())
        }
    );
    client.send(&FrontMsg::Ping).await;
    assert_eq!(client.frame().await, HubFrontMsg::Pong);
    client.raw(b"{not json\n").await;
    assert_eq!(
        client.frame().await,
        HubFrontMsg::Error {
            code: ErrorCode::Malformed,
            about: None
        }
    );
    client.attach(None).await;
    assert_eq!(
        client.frame().await,
        HubFrontMsg::Error {
            code: ErrorCode::AlreadyAttached,
            about: None
        }
    );
    client.send(&FrontMsg::Ping).await;
    assert_eq!(client.frame().await, HubFrontMsg::Pong);
}

/// After `attached`: `redeem` is not for an attached link, another
/// protocol version ends it.
#[tokio::test]
async fn an_attached_link_refuses_redeem_and_another_version() {
    let book = book("attached-frames");
    let hub = bare_hub(&book.devices, |_| {}).await;
    let (mut client, _, _) = Client::attached(&hub.agent, &book.first).await;
    client
        .send(&FrontMsg::Redeem {
            code: "code".into(),
            name: "desk".into(),
        })
        .await;
    assert_eq!(
        client.frame().await,
        HubFrontMsg::Error {
            code: ErrorCode::Unsupported,
            about: None
        }
    );
    client.send(&FrontMsg::Ping).await;
    assert_eq!(client.frame().await, HubFrontMsg::Pong);
    client.raw(b"{\"v\":2,\"type\":\"ping\"}\n").await;
    client
        .ends_after(HubFrontMsg::Bye {
            reason: Bye::Version,
        })
        .await;
}

/// A hub that stops: `bye{stopping}` before and after `attached`.
#[tokio::test]
async fn a_stopping_hub_says_bye() {
    let book = book("stopping");
    let hub = bare_hub(&book.devices, |_| {}).await;
    let (mut client, _, _) = Client::attached(&hub.agent, &book.first).await;
    // The fleet's bus goes away: the feed closes.
    hub.tasks[1].abort();
    client
        .ends_after(HubFrontMsg::Bye {
            reason: Bye::Stopping,
        })
        .await;
    // Nobody takes the fleet ask any more.
    let mut client = Client::hello(&hub.agent, &book.first).await;
    client.attach(None).await;
    client
        .ends_after(HubFrontMsg::Bye {
            reason: Bye::Stopping,
        })
        .await;
}

/// Anything but `attach_frontend` first ends the link.
#[tokio::test]
async fn a_frame_before_attach_ends_the_link() {
    let book = book("before");
    let hub = bare_hub(&book.devices, |_| {}).await;
    let mut client = Client::hello(&hub.agent, &book.first).await;
    client.send(&FrontMsg::Ping).await;
    client
        .ends_after(HubFrontMsg::Error {
            code: ErrorCode::NotAttached,
            about: None,
        })
        .await;
    assert_eq!(hub.front.links.load(Ordering::Relaxed), 0);
}

/// Criterion 4: agents and their protocol are unaffected.
#[tokio::test]
async fn agents_and_frontends_share_the_listener() {
    let book = book("share");
    let mut hub = bare_hub(&book.devices, |_| {}).await;
    let (_front, _, _) = Client::attached(&hub.agent, &book.first).await;

    let mut agent = Client::hello(&hub.agent, &book.agent).await;
    let register = serde_json::from_value(serde_json::json!({
        "session_id": "5e551017-0000-4000-8000-000000000101",
        "host": "box",
        "cwd": "/w",
    }))
    .unwrap();
    wire::write_msg(agent.stream.get_mut(), &AgentMsg::Register(register))
        .await
        .unwrap();
    tokio::time::timeout(WAIT, wire::read_line(&mut agent.stream, &mut agent.line))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        wire::decode::<HubMsg>(&agent.line).unwrap(),
        HubMsg::Registered { .. }
    ));
    assert!(matches!(
        tokio::time::timeout(WAIT, hub.agents.recv()).await.unwrap(),
        Some(AgentEvent::Registered { .. })
    ));

    // An agent secret is no frontend.
    let mut wrong = Client::hello(&hub.agent, &book.agent).await;
    wrong.attach(None).await;
    tokio::time::timeout(WAIT, wire::read_line(&mut wrong.stream, &mut wrong.line))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        wire::decode::<HubMsg>(&wrong.line).unwrap(),
        HubMsg::Rejected {
            reason: Rejection::Protocol
        }
    );

    // Without a frontend link, a frontend secret is refused as before.
    let (acceptor, pin) = tls();
    let tcp = ingress::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    let addr = tcp.local_addr().unwrap();
    let (tx, _rx) = mpsc::channel(4);
    let plain = tokio::spawn(ingress::serve_agents(
        Listener::tls(tcp, acceptor),
        book.devices.clone(),
        tx,
    ));
    let old = HubAddr::pinned(&addr.to_string(), pin).unwrap();
    let mut refused = Client::hello(&old, &book.first).await;
    refused.attach(None).await;
    tokio::time::timeout(
        WAIT,
        wire::read_line(&mut refused.stream, &mut refused.line),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        wire::decode::<HubMsg>(&refused.line).unwrap(),
        HubMsg::Rejected {
            reason: Rejection::Auth
        }
    );
    plain.abort();
}

#[tokio::test]
async fn revoking_one_frontend_cuts_only_its_link() {
    let book = book("revoke");
    let mut hub = bare_hub(&book.devices, |_| {}).await;
    let (mut first, _, _) = Client::attached(&hub.agent, &book.first).await;
    let (mut second, _, _) = Client::attached(&hub.agent, &book.second).await;
    let mut agent = Client::hello(&hub.agent, &book.agent).await;
    let register = serde_json::from_value(serde_json::json!({
        "session_id": "5e551017-0000-4000-8000-000000000102",
        "host": "box",
        "cwd": "/w",
    }))
    .unwrap();
    wire::write_msg(agent.stream.get_mut(), &AgentMsg::Register(register))
        .await
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(WAIT, hub.agents.recv()).await.unwrap(),
        Some(AgentEvent::Registered { .. })
    ));

    assert!(book.devices.revoke(&book.first_id).is_some());
    let ended = tokio::time::timeout(
        Duration::from_secs(2),
        first.ends_after(HubFrontMsg::Bye {
            reason: Bye::Revoked,
        }),
    );
    ended.await.expect("the revoked link ends at once");
    let HubFrontMsg::Devices { devices } = second.frame().await else {
        panic!("the records again");
    };
    assert_eq!(devices.len(), 2);
    assert!(devices.iter().all(|d| d.id != book.first_id));
    second.send(&FrontMsg::Ping).await;
    assert_eq!(second.frame().await, HubFrontMsg::Pong);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(hub.agents.try_recv().is_err(), "the agent link stays");
}

#[tokio::test]
async fn a_silent_frontend_is_dropped() {
    let book = book("silent");
    let hub = bare_hub(&book.devices, |front| {
        front.heartbeat = Heartbeat {
            interval: Duration::from_millis(200),
            timeout: Duration::from_millis(600),
        };
    })
    .await;
    let (mut quiet, _, _) = Client::attached(&hub.agent, &book.first).await;
    let (mut lively, _, _) = Client::attached(&hub.agent, &book.second).await;
    assert_eq!(quiet.frame().await, HubFrontMsg::Ping);
    let answering = tokio::spawn(async move {
        let until = tokio::time::Instant::now() + Duration::from_millis(1500);
        while tokio::time::Instant::now() < until {
            match tokio::time::timeout_at(until, lively.next()).await {
                Ok(Some(HubFrontMsg::Ping)) => lively.send(&FrontMsg::Pong).await,
                Ok(other) => return Err(format!("{other:?}")),
                Err(_) => break,
            }
        }
        Ok(lively)
    });
    loop {
        match quiet.next().await {
            Some(HubFrontMsg::Ping) => {}
            Some(HubFrontMsg::Bye { reason }) => {
                assert_eq!(reason, Bye::Silent);
                break;
            }
            other => panic!("ping or bye, not {other:?}"),
        }
    }
    assert_eq!(quiet.next().await, None);
    let mut lively = answering.await.unwrap().expect("only pings");
    lively.send(&FrontMsg::Ping).await;
    loop {
        match lively.frame().await {
            HubFrontMsg::Ping => {}
            HubFrontMsg::Pong => break,
            other => panic!("pong, not {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_non_owner_frontend_is_refused() {
    let book = book("owner");
    let hub = bare_hub(&book.devices, |front| {
        front.allowlist = [42].into_iter().collect();
    })
    .await;
    let mut client = Client::hello(&hub.agent, &book.first).await;
    client.attach(None).await;
    client
        .ends_after(HubFrontMsg::Bye {
            reason: Bye::NotOwner,
        })
        .await;
}

/// The attach shares the handshake deadline of `hello` (5 s from connect).
#[tokio::test]
async fn attach_must_come_within_the_handshake_deadline() {
    let book = book("deadline");
    let hub = bare_hub(&book.devices, |_| {}).await;
    let mut client = Client::hello(&hub.agent, &book.first).await;
    tokio::time::sleep(Duration::from_millis(5500)).await;
    // The hub may have closed already: a failed write is fine.
    let mut frame = proto::encode(&FrontMsg::AttachFrontend {
        since: None,
        caps: vec![],
        client: ClientInfo::default(),
    });
    frame.push(b'\n');
    let _ = client.stream.get_mut().write_all(&frame).await;
    let _ = client.stream.get_mut().flush().await;
    assert_eq!(client.next().await, None);
}

#[tokio::test]
async fn the_65th_frontend_gets_busy() {
    let book = book("busy");
    let hub = bare_hub(&book.devices, |_| {}).await;
    let mut links = Vec::new();
    for _ in 0..MAX_FRONT_LINKS {
        links.push(Client::attached(&hub.agent, &book.first).await.0);
    }
    let mut late = Client::hello(&hub.agent, &book.first).await;
    late.ends_after(HubFrontMsg::Bye { reason: Bye::Busy })
        .await;
    drop(links.pop());
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let mut again = Client::hello(&hub.agent, &book.first).await;
        again.attach(None).await;
        match again.frame().await {
            HubFrontMsg::Attached { .. } => break,
            HubFrontMsg::Bye { reason: Bye::Busy } if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            other => panic!("attached, not {other:?}"),
        }
    }
}

// ---------------------------------------------------------------- WebSocket

/// A self-signed certificate for `localhost` as PEM, and its pin.
fn pem_pair() -> (String, String, CertPin) {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let pin = CertPin::of(cert.der().as_ref());
    (cert.pem(), signing_key.serialize_pem(), pin)
}

/// The WebSocket listener over `front`, with a certificate set; the pinned
/// way to it and the certificate.
async fn ws_listen(front: Front) -> (HubAddr, Reloadable, JoinHandle<()>) {
    ws_listen_with_web(front, None).await
}

async fn ws_listen_with_web(
    front: Front,
    web: Option<cctg::webroot::WebRoot>,
) -> (HubAddr, Reloadable, JoinHandle<()>) {
    let cert = Reloadable::default();
    let (chain, key, pin) = pem_pair();
    cert.set(chain.as_bytes(), key.as_bytes()).unwrap();
    let tcp = ingress::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    let addr = tcp.local_addr().unwrap();
    let task = tokio::spawn(frontws::serve_frontends_ws(
        tcp,
        cert.acceptor(),
        front,
        web,
    ));
    (HubAddr::pinned(&addr.to_string(), pin).unwrap(), cert, task)
}

struct WsClient(WebSocketStream<Stream>);

impl WsClient {
    async fn open(hub: &HubAddr) -> Self {
        Self::open_at(hub, "wss://localhost/v1/front")
            .await
            .unwrap()
    }

    async fn open_at(hub: &HubAddr, url: &str) -> Result<Self, WsError> {
        let stream = tokio::time::timeout(WAIT, hub.connect())
            .await
            .unwrap()
            .unwrap();
        let (ws, _) = tokio::time::timeout(WAIT, tokio_tungstenite::client_async(url, stream))
            .await
            .unwrap()?;
        Ok(Self(ws))
    }

    async fn text(&mut self, text: &[u8]) {
        let text = String::from_utf8(text.to_vec()).unwrap();
        self.0.send(WsMessage::text(text)).await.unwrap();
    }

    async fn send(&mut self, msg: &FrontMsg) {
        self.text(&proto::encode(msg)).await;
    }

    async fn hello(hub: &HubAddr, secret: &Secret) -> Self {
        let mut client = Self::open(hub).await;
        let hello = wire::encode(&AgentMsg::Hello {
            secret: secret.clone(),
        });
        client.text(hello.trim_ascii_end()).await;
        client
    }

    /// The next frame; `None` when the link closed.
    async fn next(&mut self) -> Option<HubFrontMsg> {
        loop {
            let message = tokio::time::timeout(WAIT, self.0.next())
                .await
                .expect("a frame or the end in time");
            match message {
                Some(Ok(WsMessage::Text(text))) => {
                    return Some(proto::decode_hub(text.as_bytes()).expect("a hub frame"));
                }
                Some(Ok(WsMessage::Ping(_) | WsMessage::Pong(_))) => {}
                Some(Ok(WsMessage::Close(_)) | Err(_)) | None => return None,
                Some(Ok(other)) => panic!("a text frame, not {other:?}"),
            }
        }
    }

    async fn frame(&mut self) -> HubFrontMsg {
        self.next().await.expect("a frame")
    }

    async fn attach(&mut self, since: Option<Cursor>) {
        self.send(&FrontMsg::AttachFrontend {
            since,
            caps: vec![proto::CAP_FLEET.into()],
            client: ClientInfo::default(),
        })
        .await;
    }
}

/// The same frame with its stream position and the records' last-seen
/// times left out: two links of one hub differ only in those.
fn without_position(frame: HubFrontMsg) -> HubFrontMsg {
    match frame {
        HubFrontMsg::Event { event, .. } => HubFrontMsg::Event { seq: 0, event },
        HubFrontMsg::Snapshot {
            mut snapshot,
            mut devices,
        } => {
            snapshot.cursor = Cursor { epoch: 0, seq: 0 };
            for view in &mut devices {
                view.seen = None;
            }
            HubFrontMsg::Snapshot { snapshot, devices }
        }
        other => other,
    }
}

/// Criterion 3: the frames of the agent listener's link, over WebSocket.
#[tokio::test]
async fn the_same_frames_work_over_websocket() {
    let book = book("ws-same");
    let mut hub = slots_hub(&book.devices, "ws-same").await;
    let (ws_hub, _cert, task) = ws_listen(hub.front.clone()).await;
    hub.tasks.push(task);

    let mut tcp = Client::hello(&hub.agent, &book.first).await;
    tcp.attach(None).await;
    let mut ws = WsClient::hello(&ws_hub, &book.second).await;
    ws.attach(None).await;
    let (tcp_attached, ws_attached) = (tcp.frame().await, ws.frame().await);
    let (
        HubFrontMsg::Attached {
            caps: tcp_caps,
            display_name: tcp_name,
            ..
        },
        HubFrontMsg::Attached {
            caps: ws_caps,
            display_name: ws_name,
            ..
        },
    ) = (tcp_attached, ws_attached)
    else {
        panic!("attached on both");
    };
    assert_eq!((tcp_caps, tcp_name), (ws_caps, ws_name));
    let (tcp_snapshot, ws_snapshot) = (tcp.frame().await, ws.frame().await);
    assert!(matches!(ws_snapshot, HubFrontMsg::Snapshot { .. }));
    assert_eq!(
        without_position(tcp_snapshot),
        without_position(ws_snapshot)
    );

    hub.hooks
        .as_ref()
        .unwrap()
        .send(start("aaaaaaaa-0000-4000-8000-000000000001", "/w/a"))
        .await
        .unwrap();
    let (mut slot, mut session) = (false, false);
    while !(slot && session) {
        let (from_tcp, from_ws) = (tcp.frame().await, ws.frame().await);
        let HubFrontMsg::Event { event, .. } = &from_ws else {
            panic!("an event, not {from_ws:?}");
        };
        slot |= matches!(event, Event::SlotUpsert(_));
        session |= matches!(event, Event::SessionUpsert(_));
        assert_eq!(without_position(from_tcp), without_position(from_ws));
    }

    // T2.3 over WebSocket: errors keep the link.
    ws.text(b"{\"v\":1,\"type\":\"teleport\"}").await;
    assert_eq!(
        next_but_events(&mut ws).await,
        HubFrontMsg::Error {
            code: ErrorCode::UnknownType,
            about: Some("teleport".into())
        }
    );
    ws.text(b"{not json").await;
    assert_eq!(
        next_but_events(&mut ws).await,
        HubFrontMsg::Error {
            code: ErrorCode::Malformed,
            about: None
        }
    );
    ws.attach(None).await;
    assert_eq!(
        next_but_events(&mut ws).await,
        HubFrontMsg::Error {
            code: ErrorCode::AlreadyAttached,
            about: None
        }
    );
    ws.send(&FrontMsg::Ping).await;
    assert_eq!(next_but_events(&mut ws).await, HubFrontMsg::Pong);
    assert_eq!(hub.front.links.load(Ordering::Relaxed), 2);
}

/// The next frame that is no fleet event (late events of the session may
/// still come).
async fn next_but_events(ws: &mut WsClient) -> HubFrontMsg {
    loop {
        match ws.frame().await {
            HubFrontMsg::Event { .. } => {}
            other => return other,
        }
    }
}

// ---------------------------------------------------------------- actions (TASK-107)

/// A frame source for the action helpers: the TCP or the WS client.
trait Frames {
    fn frame(&mut self) -> impl std::future::Future<Output = HubFrontMsg> + Send;
}

impl Frames for Client {
    fn frame(&mut self) -> impl std::future::Future<Output = HubFrontMsg> + Send {
        Client::frame(self)
    }
}

impl Frames for WsClient {
    fn frame(&mut self) -> impl std::future::Future<Output = HubFrontMsg> + Send {
        WsClient::frame(self)
    }
}

/// The ack of op `op`; fleet events and pongs pass by.
async fn ack(frames: &mut impl Frames, op: u64) -> ActionOutcome {
    let find = async {
        loop {
            match frames.frame().await {
                HubFrontMsg::ActionAck { op: got, outcome } if got == op => return outcome,
                HubFrontMsg::Event { .. } | HubFrontMsg::Pong | HubFrontMsg::Devices { .. } => {}
                other => panic!("an ack, not {other:?}"),
            }
        }
    };
    tokio::time::timeout(WAIT, find)
        .await
        .expect("the ack in time")
}

/// The session's channel is on (its agent bound): the fleet says so.
async fn wait_channel(frames: &mut impl Frames, session: &str) {
    let find = async {
        loop {
            if let HubFrontMsg::Event {
                event: Event::SessionUpsert(view),
                ..
            } = frames.frame().await
                && view.id == session
                && view.channel
            {
                return;
            }
        }
    };
    tokio::time::timeout(WAIT, find)
        .await
        .expect("the session's channel on")
}

/// The key of the interaction whose key starts with `prefix`.
async fn interaction(frames: &mut impl Frames, prefix: &str) -> cctg::fleet::InteractionKey {
    let find = async {
        loop {
            if let HubFrontMsg::Event {
                event: Event::InteractionUpsert(view),
                ..
            } = frames.frame().await
                && view.key.0.starts_with(prefix)
            {
                return view.key;
            }
        }
    };
    tokio::time::timeout(WAIT, find)
        .await
        .expect("the interaction")
}

/// A fake agent of `session` over the TLS listener, console-capable.
async fn register_agent(hub: &Hub, secret: &Secret, session: &str) -> Client {
    let mut agent = Client::hello(&hub.agent, secret).await;
    let register = serde_json::from_value(serde_json::json!({
        "session_id": session,
        "host": "box",
        "cwd": "/w",
        "console_commands": true,
        "console_line_chars": 200,
    }))
    .unwrap();
    wire::write_msg(agent.stream.get_mut(), &AgentMsg::Register(register))
        .await
        .unwrap();
    assert!(matches!(
        agent.hub_frame().await,
        Some(HubMsg::Registered { .. })
    ));
    agent
}

impl Client {
    /// The next frame as an agent's hub frame; `None` at the end.
    async fn hub_frame(&mut self) -> Option<HubMsg> {
        let read = tokio::time::timeout(
            WAIT,
            wire::read_line_max(&mut self.stream, &mut self.line, wire::MAX_LINE),
        )
        .await
        .expect("a frame or the end in time");
        read.ok()?;
        let frame = wire::decode::<HubMsg>(&self.line).expect("a hub frame");
        self.line.clear();
        Some(frame)
    }

    /// The next `inbound` the hub sent this agent.
    async fn inbound(&mut self) -> (String, std::collections::BTreeMap<String, String>) {
        let find = async {
            loop {
                match self.hub_frame().await {
                    Some(HubMsg::Inbound { content, meta }) => return (content, meta),
                    Some(_) => {}
                    None => panic!("the agent link ended"),
                }
            }
        };
        tokio::time::timeout(WAIT, find)
            .await
            .expect("an inbound in time")
    }
}

/// A live session `session` of the hub: the hook, the agent, the channel
/// on for the attached `frames`.
async fn live_session(hub: &Hub, book: &Book, frames: &mut impl Frames, session: &str) -> Client {
    hub.hooks
        .as_ref()
        .unwrap()
        .send(start(session, "/w"))
        .await
        .unwrap();
    let agent = register_agent(hub, &book.agent, session).await;
    wait_channel(frames, session).await;
    agent
}

/// TASK-107: a prompt from a client reaches the session's agent with the
/// frontend origin and no Telegram message id; the ack says accepted.
#[tokio::test]
async fn a_submit_reaches_the_agent() {
    let book = book("act-submit");
    let hub = slots_hub(&book.devices, "act-submit").await;
    let session = "aaaaaaaa-0000-4000-8000-0000000000a1";
    let (mut client, _, _) = Client::attached(&hub.agent, &book.first).await;
    let mut agent = live_session(&hub, &book, &mut client, session).await;
    client
        .send(&FrontMsg::Submit {
            op: 1,
            session: session.into(),
            text: "привет".into(),
        })
        .await;
    let (content, meta) = agent.inbound().await;
    assert_eq!(content, "привет");
    assert_eq!(meta.get("origin").map(String::as_str), Some("frontend"));
    assert_eq!(
        meta.get("frontend").map(String::as_str),
        Some(book.first_id.as_str())
    );
    assert!(!meta.contains_key("message_id"), "no Telegram message");
    assert_eq!(ack(&mut client, 1).await, ActionOutcome::Accepted);
}

/// TASK-107: a decide reaches the agent as a verdict; the ack says
/// accepted.
#[tokio::test]
async fn a_decide_reaches_the_agent_as_a_verdict() {
    let book = book("act-decide");
    let hub = slots_hub(&book.devices, "act-decide").await;
    let session = "aaaaaaaa-0000-4000-8000-0000000000a2";
    let (mut client, _, _) = Client::attached(&hub.agent, &book.first).await;
    let mut agent = live_session(&hub, &book, &mut client, session).await;
    wire::write_msg(
        agent.stream.get_mut(),
        &AgentMsg::PermissionRequest(wire::PermissionRequest {
            request_id: "abcde".into(),
            tool_name: "Bash".into(),
            description: "run the tests".into(),
            input_preview: "cargo test".into(),
        }),
    )
    .await
    .unwrap();
    let key = interaction(&mut client, "p").await;
    client
        .send(&FrontMsg::Decide {
            op: 2,
            key,
            behavior: cctg::fleet::Behavior::Allow,
        })
        .await;
    let verdict = async {
        loop {
            match agent.hub_frame().await {
                Some(HubMsg::PermissionVerdict {
                    request_id,
                    behavior,
                    ..
                }) => break (request_id, behavior),
                Some(_) => {}
                None => panic!("the agent link ended"),
            }
        }
    };
    let (request_id, behavior) = tokio::time::timeout(WAIT, verdict)
        .await
        .expect("the verdict in time");
    assert_eq!(
        (request_id.as_str(), behavior),
        ("abcde", wire::Behavior::Allow)
    );
    assert_eq!(ack(&mut client, 2).await, ActionOutcome::Accepted);
}

/// TASK-107: an answer reaches the question's hook; the ack says accepted.
#[tokio::test]
async fn an_answer_reaches_the_hook() {
    let book = book("act-answer");
    let hub = slots_hub(&book.devices, "act-answer").await;
    let session = "aaaaaaaa-0000-4000-8000-0000000000a3";
    let (mut client, _, _) = Client::attached(&hub.agent, &book.first).await;
    let _agent = live_session(&hub, &book, &mut client, session).await;
    let option = |label: &str| wire::AskedOption {
        label: label.into(),
        description: String::new(),
    };
    let (answer, answered) = tokio::sync::oneshot::channel();
    hub.questions
        .as_ref()
        .unwrap()
        .send(cctg::hub::ingress::QuestionAsk {
            post: wire::QuestionPost {
                v: wire::VERSION,
                host: "box".into(),
                session_id: session.into(),
                questions: vec![wire::AskedQuestion {
                    question: "Which color?".into(),
                    header: "Color".into(),
                    multi_select: false,
                    options: vec![option("Red"), option("Blue")],
                }],
            },
            answer,
        })
        .await
        .unwrap();
    let key = interaction(&mut client, "q").await;
    client
        .send(&FrontMsg::Answer {
            op: 3,
            key,
            reply: proto::QuestionReply::Answers(vec![cctg::fleet::Answer {
                options: vec![1],
                text: None,
            }]),
        })
        .await;
    assert_eq!(ack(&mut client, 3).await, ActionOutcome::Accepted);
    let answers = tokio::time::timeout(WAIT, answered)
        .await
        .expect("the hook answered in time")
        .expect("the actor answers")
        .expect("answers, not a refusal");
    assert_eq!(
        answers,
        [wire::Answered {
            options: vec![1],
            text: None
        }]
    );
}

/// TASK-107: a repeated op over a reconnect (a new link of the same
/// record) is one effect; the ack replays the recorded outcome.
#[tokio::test]
async fn a_repeated_op_over_a_reconnect_is_one_effect() {
    let book = book("act-dedup");
    let hub = slots_hub(&book.devices, "act-dedup").await;
    let session = "aaaaaaaa-0000-4000-8000-0000000000a4";
    let (mut client, _, _) = Client::attached(&hub.agent, &book.first).await;
    let mut agent = live_session(&hub, &book, &mut client, session).await;
    client
        .send(&FrontMsg::Submit {
            op: 7,
            session: session.into(),
            text: "once".into(),
        })
        .await;
    let (content, _) = agent.inbound().await;
    assert_eq!(content, "once");
    assert_eq!(ack(&mut client, 7).await, ActionOutcome::Accepted);
    drop(client);
    // The ack was lost: the client retries on a new link, same op.
    let (mut again, _, _) = Client::attached(&hub.agent, &book.first).await;
    again
        .send(&FrontMsg::Submit {
            op: 7,
            session: session.into(),
            text: "once".into(),
        })
        .await;
    assert_eq!(ack(&mut again, 7).await, ActionOutcome::Accepted);
    // No second inbound came.
    let extra = tokio::time::timeout(Duration::from_millis(500), agent.inbound()).await;
    assert!(extra.is_err(), "one effect only");
}

/// TASK-107: a revoked record acts never, even mid-flight.
#[tokio::test]
async fn a_revoked_client_cannot_submit() {
    let book = book("act-revoked");
    let hub = slots_hub(&book.devices, "act-revoked").await;
    let session = "aaaaaaaa-0000-4000-8000-0000000000a5";
    let (mut client, _, _) = Client::attached(&hub.agent, &book.first).await;
    let mut agent = live_session(&hub, &book, &mut client, session).await;
    assert!(book.devices.revoke(&book.first_id).is_some());
    client
        .send(&FrontMsg::Submit {
            op: 1,
            session: session.into(),
            text: "late".into(),
        })
        .await;
    // The link ends (the revoke watch) or answers `unknown`; the agent
    // gets nothing.
    let extra = tokio::time::timeout(Duration::from_millis(500), agent.inbound()).await;
    assert!(extra.is_err(), "no effect");
}

/// TASK-107: the action plane works over WebSocket too.
#[tokio::test]
async fn a_submit_works_over_websocket() {
    let book = book("act-ws");
    let hub = slots_hub(&book.devices, "act-ws").await;
    let (ws_hub, _cert, task) = ws_listen(hub.front.clone()).await;
    let session = "aaaaaaaa-0000-4000-8000-0000000000a6";
    let mut ws = WsClient::hello(&ws_hub, &book.first).await;
    ws.attach(None).await;
    assert!(matches!(ws.frame().await, HubFrontMsg::Attached { .. }));
    assert!(matches!(ws.frame().await, HubFrontMsg::Snapshot { .. }));
    let mut agent = live_session(&hub, &book, &mut ws, session).await;
    ws.send(&FrontMsg::Submit {
        op: 5,
        session: session.into(),
        text: "по ws".into(),
    })
    .await;
    let (content, meta) = agent.inbound().await;
    assert_eq!(content, "по ws");
    assert_eq!(meta.get("origin").map(String::as_str), Some("frontend"));
    assert_eq!(ack(&mut ws, 5).await, ActionOutcome::Accepted);
    task.abort();
}

#[tokio::test]
async fn no_certificate_no_handshake() {
    let book = book("ws-cert");
    let mut hub = bare_hub(&book.devices, |_| {}).await;
    let cert = Reloadable::default();
    let tcp = ingress::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    let addr = tcp.local_addr().unwrap();
    hub.tasks.push(tokio::spawn(frontws::serve_frontends_ws(
        tcp,
        cert.acceptor(),
        hub.front.clone(),
        None,
    )));
    let (chain, key, pin) = pem_pair();
    let ws_hub = HubAddr::pinned(&addr.to_string(), pin).unwrap();
    assert!(
        tokio::time::timeout(WAIT, ws_hub.connect())
            .await
            .unwrap()
            .is_err(),
        "no certificate yet"
    );
    cert.set(chain.as_bytes(), key.as_bytes()).unwrap();
    let mut client = WsClient::hello(&ws_hub, &book.first).await;
    client.attach(None).await;
    assert!(matches!(client.frame().await, HubFrontMsg::Attached { .. }));
    assert!(matches!(client.frame().await, HubFrontMsg::Snapshot { .. }));

    // Eight quiet connections of one address wait; the ninth is closed.
    let mut quiet = Vec::new();
    for _ in 0..8 {
        quiet.push(tokio::net::TcpStream::connect(addr).await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut ninth = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut byte = [0u8; 1];
    let closed = tokio::time::timeout(Duration::from_secs(2), ninth.read(&mut byte)).await;
    assert!(
        matches!(closed, Ok(Ok(0) | Err(_))),
        "the ninth is closed at once"
    );
    for tcp in &mut quiet {
        let open = tokio::time::timeout(Duration::from_millis(200), tcp.read(&mut byte)).await;
        assert!(open.is_err(), "the first eight wait for their handshake");
    }
}

#[tokio::test]
async fn redeem_trades_a_code_over_websocket() {
    let book = book("ws-redeem");
    let mut hub = bare_hub(&book.devices, |_| {}).await;
    let (ws_hub, _cert, task) = ws_listen(hub.front.clone()).await;
    hub.tasks.push(task);
    let code = book.devices.mint_frontend_code(anna(), "Анна").unwrap();
    let redeem = FrontMsg::Redeem {
        code: code.clone(),
        name: "browser".into(),
    };
    let mut client = WsClient::open(&ws_hub).await;
    client.send(&redeem).await;
    let HubFrontMsg::Redeemed {
        frontend_id,
        name,
        secret,
        display_name,
    } = client.frame().await
    else {
        panic!("redeemed");
    };
    assert!(secret.starts_with("cctgf_"), "a frontend secret");
    assert_eq!((name.as_str(), display_name.as_str()), ("browser", "Анна"));
    assert_eq!(client.next().await, None, "the connection closes");

    let mut again = WsClient::open(&ws_hub).await;
    again.send(&redeem).await;
    assert_eq!(
        again.frame().await,
        HubFrontMsg::Error {
            code: ErrorCode::Refused,
            about: Some("refused".into())
        }
    );
    assert_eq!(again.next().await, None);

    let secret = Secret::parse(&secret).unwrap();
    let mut back = WsClient::hello(&ws_hub, &secret).await;
    back.attach(None).await;
    match back.frame().await {
        HubFrontMsg::Attached {
            frontend_id: id, ..
        } => assert_eq!(id, frontend_id),
        other => panic!("attached, not {other:?}"),
    }

    // An agent secret opens nothing here.
    let mut agent = WsClient::hello(&ws_hub, &book.agent).await;
    assert_eq!(
        agent.frame().await,
        HubFrontMsg::Error {
            code: ErrorCode::Other,
            about: None
        }
    );
    assert_eq!(agent.next().await, None);
}

async fn request_page(mut stream: Stream, request: &str) -> (String, Vec<u8>) {
    tokio::time::timeout(WAIT, async {
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut reply = Vec::new();
        stream.read_to_end(&mut reply).await.unwrap();
        let at = reply.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let body = reply.split_off(at + 4);
        reply.truncate(at);
        (String::from_utf8(reply).unwrap(), body)
    })
    .await
    .unwrap()
}

async fn http_request(
    hub: &HubAddr,
    method: &str,
    target: &str,
    headers: &str,
) -> (String, Vec<u8>) {
    let stream = tokio::time::timeout(WAIT, hub.connect())
        .await
        .unwrap()
        .unwrap();
    let request = format!("{method} {target} HTTP/1.1\r\nHost: localhost\r\n{headers}\r\n");
    request_page(stream, &request).await
}

#[tokio::test]
async fn websocket_listener_also_serves_the_web_bundle() {
    let dir = Dir::new("pwa");
    std::fs::create_dir_all(dir.0.join("snippets/a-1")).unwrap();
    let gzip = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x02\xff\x2b\x4f\x2c\xce\x05\x00\xfe\xd1\xa8\xa9\x04\x00\x00\x00";
    for (path, data) in [
        ("index.html", b"<h1>App</h1>".as_slice()),
        ("app_bg.wasm", b"wasm"),
        ("app_bg.wasm.gz", gzip),
        ("snippets/a-1/x.js", b"export {};"),
    ] {
        std::fs::write(dir.0.join(path), data).unwrap();
    }
    let web = cctg::webroot::load(&dir.0).unwrap();
    let book = book("ws-pwa");
    let mut hub = bare_hub(&book.devices, |_| {}).await;
    let (ws_hub, _, task) = ws_listen_with_web(hub.front.clone(), Some(web)).await;
    hub.tasks.push(task);

    // Six connections from one peer are all admitted before any sends a head.
    let mut requests = Vec::new();
    for _ in 0..6 {
        requests.push(
            tokio::time::timeout(WAIT, ws_hub.connect())
                .await
                .unwrap()
                .unwrap(),
        );
    }
    for (head, body) in futures_util::future::join_all(
        requests
            .into_iter()
            .map(|stream| request_page(stream, "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")),
    )
    .await
    {
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        assert!(head.contains("\r\nContent-Type: text/html; charset=utf-8"));
        assert_eq!(body, b"<h1>App</h1>");
    }

    let (head, body) = http_request(&ws_hub, "GET", "/app_bg.wasm", "").await;
    assert!(head.contains("\r\nContent-Type: application/wasm"));
    assert!(head.contains("\r\nCache-Control: no-cache"));
    assert!(head.contains("\r\nX-Content-Type-Options: nosniff"));
    assert!(head.contains("\r\nVary: Accept-Encoding"));
    assert_eq!(body, b"wasm");
    let etag = head
        .split("\r\n")
        .find_map(|line| line.strip_prefix("ETag: "))
        .unwrap();
    let (gz_head, body) = http_request(
        &ws_hub,
        "GET",
        "/app_bg.wasm",
        "Accept-Encoding: br, GZIP\r\n",
    )
    .await;
    assert!(gz_head.contains("\r\nContent-Encoding: gzip"));
    assert_eq!(body, gzip.as_slice());
    let (head, body) = http_request(
        &ws_hub,
        "GET",
        "/app_bg.wasm",
        &format!("If-None-Match: {etag}\r\n"),
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 304 "), "{head}");
    assert!(body.is_empty());
    let (head, body) = http_request(&ws_hub, "HEAD", "/app_bg.wasm", "").await;
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    assert!(head.contains("\r\nContent-Length: 4"));
    assert!(body.is_empty());
    let (head, body) = http_request(&ws_hub, "GET", "/snippets/a-1/x.js?v=1", "").await;
    assert!(head.contains("\r\nContent-Type: text/javascript; charset=utf-8"));
    assert_eq!(body, b"export {};");

    for target in [
        "/../x",
        "/x%2e",
        "/other",
        "/app_bg.wasm.gz",
        "/snippets//a-1/x.js",
    ] {
        let (head, _) = http_request(&ws_hub, "GET", target, "").await;
        assert!(head.starts_with("HTTP/1.1 404 "), "{target}: {head}");
    }
    let (head, _) = http_request(&ws_hub, "POST", "/", "Content-Length: 0\r\n").await;
    assert!(head.starts_with("HTTP/1.1 405 "), "{head}");

    let mut client = WsClient::hello(&ws_hub, &book.first).await;
    client.attach(None).await;
    assert!(matches!(
        client.next().await,
        Some(HubFrontMsg::Attached { .. })
    ));
}

#[tokio::test]
async fn websocket_requires_a_valid_key_even_without_a_web_bundle() {
    let book = book("ws-key");
    let mut hub = bare_hub(&book.devices, |_| {}).await;
    let (ws_hub, _, task) = ws_listen(hub.front.clone()).await;
    hub.tasks.push(task);

    let (head, _) = http_request(&ws_hub, "GET", "/", "").await;
    assert!(head.starts_with("HTTP/1.1 404 "), "{head}");
    let base = "Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n";
    for key in [
        "", // missing
        "Sec-WebSocket-Key: abc\r\n",
        "Sec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAA\r\n", // 15 decoded bytes
        "Sec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA?=\r\n", // 24 bytes, not Base64
    ] {
        let (head, _) = http_request(&ws_hub, "GET", "/v1/front", &format!("{base}{key}")).await;
        assert!(head.starts_with("HTTP/1.1 400 "), "{head}");
    }

    // The tungstenite client only connects after validating the 101 response.
    let mut client = WsClient::hello(&ws_hub, &book.first).await;
    client.attach(None).await;
    assert!(matches!(
        client.next().await,
        Some(HubFrontMsg::Attached { .. })
    ));
}

#[tokio::test]
async fn websocket_paths_binary_and_long_messages() {
    let book = book("ws-edges");
    let mut hub = bare_hub(&book.devices, |_| {}).await;
    let (ws_hub, _cert, task) = ws_listen(hub.front.clone()).await;
    hub.tasks.push(task);
    match WsClient::open_at(&ws_hub, "wss://localhost/other").await {
        // The field, not the method: `tests/isolation.rs` takes a call of
        // that name for a process.
        Err(WsError::Http(response)) => assert_eq!(response.into_parts().0.status, 404),
        Err(other) => panic!("404, not {other:?}"),
        Ok(_) => panic!("404, not an upgrade"),
    };

    let mut client = WsClient::hello(&ws_hub, &book.first).await;
    client.attach(None).await;
    assert!(matches!(client.frame().await, HubFrontMsg::Attached { .. }));
    assert!(matches!(client.frame().await, HubFrontMsg::Snapshot { .. }));
    client
        .0
        .send(WsMessage::binary(vec![1, 2, 3]))
        .await
        .unwrap();
    assert_eq!(
        client.frame().await,
        HubFrontMsg::Error {
            code: ErrorCode::Malformed,
            about: None
        }
    );
    client.send(&FrontMsg::Ping).await;
    assert_eq!(client.frame().await, HubFrontMsg::Pong);

    let long = format!(
        "{{\"v\":1,\"type\":\"ping\",\"pad\":\"{}\"}}",
        "a".repeat(proto::MAX_UP)
    );
    let _ = client.0.send(WsMessage::text(long)).await;
    match client.next().await {
        None
        | Some(HubFrontMsg::Bye {
            reason: Bye::TooLong,
        }) => {}
        Some(other) => panic!("the end, not {other:?}"),
    }
    assert_eq!(client.next().await, None);
}

// ---------------------------------------------------------------- slice 3

/// S11.2: an enrollment changes the device records, and an attached link
/// gets them again.
#[tokio::test]
async fn an_enrollment_reaches_an_attached_frontend() {
    let book = book("enroll");
    let hub = bare_hub(&book.devices, |_| {}).await;
    let (mut client, _, _) = Client::attached(&hub.agent, &book.first).await;
    let code = book.devices.mint_code().unwrap();
    let laptop = book.devices.join(&code, "laptop").unwrap();
    let HubFrontMsg::Devices { devices } = client.frame().await else {
        panic!("the records again");
    };
    assert_eq!(devices.len(), 4);
    assert!(
        devices
            .iter()
            .any(|d| d.id == laptop.id && d.role == proto::Role::Agent),
        "{devices:?}"
    );
    client.send(&FrontMsg::Ping).await;
    assert_eq!(client.frame().await, HubFrontMsg::Pong, "the link stays");
}

// ---------------------------------------------------------------- pulse (S9)

/// One session of the pulse tests: its transcript under
/// `<config>/projects/<folder>/<id>.jsonl`, its folder and the home of its
/// `cctg agent`.
struct Work {
    _root: Dir,
    id: String,
    transcript: PathBuf,
    workdir: PathBuf,
    config: PathBuf,
    home: PathBuf,
}

fn work(name: &str) -> Work {
    let root = Dir::new(&format!("{name}-work"));
    let config = root.0.join("cfg");
    let project = config.join("projects").join("C--qa-w");
    std::fs::create_dir_all(&project).unwrap();
    let workdir = root.0.join("w");
    std::fs::create_dir_all(&workdir).unwrap();
    let home = root.0.join("home");
    std::fs::create_dir_all(home.join(".cctg")).unwrap();
    let id = "0a16e2e0-0000-4000-8000-000000000101".to_owned();
    let transcript = project.join(format!("{id}.jsonl"));
    std::fs::write(&transcript, "").unwrap();
    Work {
        _root: root,
        id,
        transcript,
        workdir,
        config,
        home,
    }
}

impl Work {
    fn post(&self, event: HookEvent) -> HookPost {
        HookPost::new(
            "box".into(),
            self.id.clone(),
            canonical_cwd(&self.workdir.to_string_lossy()),
            self.transcript.to_string_lossy().into_owned(),
            event,
        )
    }

    fn append(&self, text: &str) {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&self.transcript)
            .unwrap();
        file.write_all(text.as_bytes()).unwrap();
        file.flush().unwrap();
    }
}

/// The real `cctg agent` of `work`'s session.
struct Agent(Child);

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts the agent with `secret`, pinned to the hub's certificate.
fn start_agent(hub: &Hub, secret: &Secret, work: &Work) -> Agent {
    start_agent_for(hub, secret, work, &work.id)
}

/// The agent of session `id` in `work`'s folder.
fn start_agent_for(hub: &Hub, secret: &Secret, work: &Work, id: &str) -> Agent {
    std::fs::write(
        work.home.join(".cctg").join("device.env"),
        format!(
            "CCTG_HUB_SECRET={}\nCCTG_HUB_AGENT_ADDR={}\nCCTG_HUB_CERT_SHA256={}\nCCTG_HOST=box\n",
            secret.expose(),
            hub.addr,
            hub.pin
        ),
    )
    .unwrap();
    let mut child = common::spawn(
        common::cctg(&work.home)
            .arg("agent")
            .current_dir(&work.workdir)
            .env("CLAUDE_CODE_SESSION_ID", id)
            .env("CLAUDE_CONFIG_DIR", &work.config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    )
    .expect("spawn cctg agent");
    // Keep stdin open (the agent stops at EOF) and drain stdout.
    let mut stdin = child.stdin.take().unwrap();
    let _ = stdin.write_all(
        b"{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-11-25\"}}\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
    );
    std::mem::forget(stdin);
    let mut stdout = child.stdout.take().unwrap();
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut stdout, &mut std::io::sink());
    });
    Agent(child)
}

fn prompt(text: &str) -> String {
    format!(
        "{}\n",
        serde_json::json!({"type":"user","isMeta":false,"message":{"role":"user","content":text}})
    )
}

fn call(id: &str) -> String {
    format!(
        "{}\n",
        serde_json::json!({"type":"assistant","message":{"role":"assistant","stop_reason":"tool_use","content":[
            {"type":"tool_use","id":id,"name":"Bash","input":{"command":"true","description":"step"}}]}})
    )
}

fn result(id: &str) -> String {
    format!(
        "{}\n",
        serde_json::json!({"type":"user","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":id,"content":"ok","is_error":false}]}})
    )
}

const INTERRUPT: &str = "[Request interrupted by user]";

fn running(view: &SessionView) -> Vec<&str> {
    view.running.iter().map(|run| run.id.as_str()).collect()
}

/// A source of fleet events.
trait Views {
    /// The next event; `None` once the stream ended.
    async fn event(&mut self) -> Option<Event>;
}

impl Views for Client {
    async fn event(&mut self) -> Option<Event> {
        loop {
            match self.next().await? {
                HubFrontMsg::Event { event, .. } => return Some(event),
                // The hub's heartbeat.
                HubFrontMsg::Ping => self.send(&FrontMsg::Pong).await,
                HubFrontMsg::Devices { .. } => {}
                other => panic!("an event, not {other:?}"),
            }
        }
    }
}

/// A feed of the actor without a frontend link: no pulse.
impl Views for cctg::hub::fleet::Feed {
    async fn event(&mut self) -> Option<Event> {
        match self.recv().await {
            FeedItem::Event { event, .. } => Some(event),
            FeedItem::Closed => None,
            other => panic!("an event, not {other:?}"),
        }
    }
}

/// The first view of session `id` within `secs` for which `want` holds.
async fn view_until(
    views: &mut impl Views,
    id: &str,
    secs: u64,
    want: impl Fn(&SessionView) -> bool,
) -> SessionView {
    let found = async {
        loop {
            match views.event().await {
                Some(Event::SessionUpsert(view)) if view.id == id && want(&view) => {
                    return *view;
                }
                Some(_) => {}
                None => panic!("the events ended"),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(secs), found)
        .await
        .expect("the view in time")
}

/// The views of session `id` that come within `wait`.
async fn views_for(views: &mut impl Views, id: &str, wait: Duration) -> Vec<SessionView> {
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + wait;
    while let Ok(event) = tokio::time::timeout_at(deadline, views.event()).await {
        match event {
            Some(Event::SessionUpsert(view)) if view.id == id => seen.push(*view),
            Some(_) => {}
            None => break,
        }
    }
    seen
}

async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// The session `work` started, its agent linked and its topic created,
/// seen through `views`; then Telegram stops answering (`retry_after` 600 s)
/// and the session's turn runs call `t1`. The number of Telegram calls once
/// the queue waits.
async fn a_call_runs_while_telegram_waits(
    hub: &Hub,
    book: &Book,
    work: &Work,
    views: &mut impl Views,
) -> (Agent, usize) {
    let hooks = hub.hooks.as_ref().unwrap();
    hooks
        .send(work.post(HookEvent::SessionStart {
            source: Some("startup".into()),
            claude_pid: Some(4242),
            parent_claude_pid: None,
        }))
        .await
        .unwrap();
    let agent = start_agent(hub, &book.agent, work);
    view_until(views, &work.id, 20, |view| view.channel).await;
    wait_until("the topic", || hub.fake.created.load(Ordering::SeqCst) == 1).await;
    // The start's own calls (icon, status) go out first.
    tokio::time::sleep(Duration::from_millis(300)).await;
    hub.fake.flood.store(true, Ordering::SeqCst);
    let before = hub.fake.ops.load(Ordering::SeqCst);
    hooks
        .send(work.post(HookEvent::UserPromptSubmit { prompt_id: None }))
        .await
        .unwrap();
    hooks
        .send(work.post(HookEvent::ToolStart {
            tool_use_id: "t1".into(),
            line: "Bash: step".into(),
        }))
        .await
        .unwrap();
    view_until(views, &work.id, 10, |view| {
        view.turn && running(view) == ["t1"]
    })
    .await;
    // More terminal prompts than the stream lets wait for Telegram
    // (`stream::MAX_WAITING`, 64): their sends get the `retry_after` or wait
    // behind the one that got it, and the stream reads no more.
    let prompts: String = (0..70).map(|n| prompt(&format!("p{n}"))).collect();
    work.append(&prompts);
    wait_until("a refused call", || {
        hub.fake.ops.load(Ordering::SeqCst) > before
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    work.append(&format!("{}{}", call("t1"), result("t1")));
    (agent, hub.fake.ops.load(Ordering::SeqCst))
}

/// S9 (T5.1, T5.2): with a frontend attached, a call without `PostToolUse`
/// ends from its `tool_result` and an interrupt note ends the turn while
/// Telegram takes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_and_an_interrupt_end_while_telegram_waits() {
    let book = book("pulse-call");
    let hub = slots_hub(&book.devices, "pulse-call").await;
    let work = work("pulse-call");
    let (mut client, _, _) = Client::attached(&hub.agent, &book.first).await;
    let (_agent, paused) = a_call_runs_while_telegram_waits(&hub, &book, &work, &mut client).await;
    let ended = view_until(&mut client, &work.id, 5, |view| view.running.is_empty()).await;
    assert!(ended.turn, "only the call ended: {ended:?}");
    // That read reached the end of the file: notes count from now on.
    work.append(&prompt(INTERRUPT));
    let stopped = view_until(&mut client, &work.id, 5, |view| !view.turn).await;
    assert!(stopped.running.is_empty());
    assert_eq!(
        hub.fake.ops.load(Ordering::SeqCst),
        paused,
        "Telegram got nothing more"
    );
}

/// S9 (T5.4): without a frontend link nothing reads the transcript past
/// what Telegram took, so the call runs on until its hook.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_frontend_the_call_waits_for_telegram() {
    let book = book("pulse-none");
    let hub = slots_hub(&book.devices, "pulse-none").await;
    let work = work("pulse-none");
    let (reply, attached) = tokio::sync::oneshot::channel();
    hub.front
        .fleet
        .send(FleetAsk { since: None, reply })
        .await
        .unwrap();
    let (start, mut feed) = cctg::hub::fleet::Feed::start(attached.await.unwrap(), Viewer::Owner);
    assert!(matches!(start, FeedStart::Snapshot(_)), "{start:?}");
    let (_agent, _) = a_call_runs_while_telegram_waits(&hub, &book, &work, &mut feed).await;
    let later = views_for(&mut feed, &work.id, Duration::from_secs(2)).await;
    assert!(
        later.iter().all(|view| running(view) == ["t1"]),
        "the call still runs: {later:?}"
    );
    hub.hooks
        .as_ref()
        .unwrap()
        .send(work.post(HookEvent::ToolEnd {
            tool_use_id: "t1".into(),
        }))
        .await
        .unwrap();
    view_until(&mut feed, &work.id, 5, |view| view.running.is_empty()).await;
}

/// S9 (T5.3): a frontend that attaches while a new turn runs reads the
/// transcript from the start; the interrupt note of the turn before does not
/// end the running one. A note written after that does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_interrupt_does_not_end_the_running_turn() {
    let book = book("pulse-stale");
    let hub = slots_hub(&book.devices, "pulse-stale").await;
    // No topic, so no Telegram stream: the pulse is the only reader.
    hub.fake.flood.store(true, Ordering::SeqCst);
    let work = work("pulse-stale");
    let (reply, attached) = tokio::sync::oneshot::channel();
    hub.front
        .fleet
        .send(FleetAsk { since: None, reply })
        .await
        .unwrap();
    let (_, mut feed) = cctg::hub::fleet::Feed::start(attached.await.unwrap(), Viewer::Owner);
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
    view_until(&mut feed, &work.id, 20, |view| view.channel).await;
    // Turn 1 was interrupted; turn 2's prompt is not in the file yet.
    work.append(&format!("{}{}", prompt("one"), prompt(INTERRUPT)));
    hooks
        .send(work.post(HookEvent::UserPromptSubmit { prompt_id: None }))
        .await
        .unwrap();
    view_until(&mut feed, &work.id, 10, |view| view.turn).await;

    let (mut client, _, _) = Client::attached(&hub.agent, &book.first).await;
    let later = views_for(&mut client, &work.id, Duration::from_secs(3)).await;
    assert!(
        later.iter().all(|view| view.turn),
        "the old note ended the turn: {later:?}"
    );
    // The pulse reads: a new note ends the turn.
    work.append(&prompt(INTERRUPT));
    view_until(&mut client, &work.id, 5, |view| !view.turn).await;
}

// ---------------------------------------------------------------- TASK-102

const STREAM_JSONL: &str = include_str!("../../transcript/tests/fixtures/stream.jsonl");

impl Client {
    /// The next transcript frame; events, devices and the heartbeat pass.
    async fn item_frame(&mut self) -> HubFrontMsg {
        loop {
            match self.frame().await {
                HubFrontMsg::Event { .. } | HubFrontMsg::Devices { .. } => {}
                HubFrontMsg::Ping => self.send(&FrontMsg::Pong).await,
                other => return other,
            }
        }
    }

    async fn read_items(&mut self, req: u64, session: &str, at: PageAt) -> ItemPage {
        self.send(&FrontMsg::ReadItems {
            req,
            session: session.into(),
            agent: None,
            at,
        })
        .await;
        match self.item_frame().await {
            HubFrontMsg::Items { req: got, page } if got == req => page,
            other => panic!("items {req}, not {other:?}"),
        }
    }

    async fn watch(&mut self, session: &str, from: u64) {
        self.send(&FrontMsg::Watch {
            session: session.into(),
            from,
        })
        .await;
    }
}

/// What one window got of a watch: its items and the end of its last page.
#[derive(Default)]
struct Window {
    items: Vec<Item>,
    to: u64,
}

impl Window {
    fn from(to: u64) -> Self {
        Self {
            items: Vec::new(),
            to,
        }
    }

    /// `live` pages until the window holds `want` (the items from its
    /// start on); every page starts where the last one ended.
    async fn live_until(&mut self, client: &mut Client, session: &str, want: &[Item]) {
        let got = async {
            while self.items != want {
                match client.item_frame().await {
                    HubFrontMsg::Live { session: of, page } if of == session => {
                        assert!(!page.reset, "no reset here");
                        assert_eq!(page.from, self.to, "contiguous pages");
                        self.to = page.to;
                        self.items.extend(page.items);
                        assert!(
                            self.items.len() <= want.len(),
                            "more items than written: {} > {}",
                            self.items.len(),
                            want.len()
                        );
                    }
                    other => panic!("a live page, not {other:?}"),
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), got)
            .await
            .expect("the live items in time");
    }
}

/// The items of `work`'s transcript from byte `from` on, up to its last
/// complete line.
fn items_of(work: &Work, from: u64) -> Vec<Item> {
    let text = std::fs::read_to_string(&work.transcript).unwrap();
    let whole = text.rfind('\n').map_or(0, |at| at + 1);
    transcript::claude::items(&text[..whole])
        .into_iter()
        .filter(|item| item.offset >= from)
        .collect()
}

fn text_line(text: &str, stop: &str) -> String {
    format!(
        "{}\n",
        serde_json::json!({"type":"assistant","message":{"role":"assistant","stop_reason":stop,"content":[
            {"type":"text","text":text}]}})
    )
}

fn no_repeats(items: &[Item]) {
    let mut seen = std::collections::HashSet::new();
    for item in items {
        assert!(seen.insert((item.offset, item.index)), "a repeat: {item:?}");
    }
}

/// `work`'s session started with its agent linked and its topic created;
/// then Telegram stops answering. The session's agent.
async fn session_while_telegram_waits(hub: &Hub, book: &Book, work: &Work) -> Agent {
    let (reply, attached) = tokio::sync::oneshot::channel();
    hub.front
        .fleet
        .send(FleetAsk { since: None, reply })
        .await
        .unwrap();
    let (_, mut feed) = cctg::hub::fleet::Feed::start(attached.await.unwrap(), Viewer::Owner);
    hub.hooks
        .as_ref()
        .unwrap()
        .send(work.post(HookEvent::SessionStart {
            source: Some("startup".into()),
            claude_pid: Some(4242),
            parent_claude_pid: None,
        }))
        .await
        .unwrap();
    let agent = start_agent(hub, &book.agent, work);
    view_until(&mut feed, &work.id, 20, |view| view.channel).await;
    wait_until("the topic", || hub.fake.created.load(Ordering::SeqCst) == 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    hub.fake.flood.store(true, Ordering::SeqCst);
    agent
}

/// Criterion 1: pages back from the end and forward from 0 over the link,
/// with Telegram stalled; both give every item of the file in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paged_read_over_the_link() {
    let book = book("items-paged");
    let hub = slots_hub(&book.devices, "items-paged").await;
    let work = work("items-paged");
    work.append(&STREAM_JSONL.repeat(12));
    let _agent = session_while_telegram_waits(&hub, &book, &work).await;
    let (mut client, attached, _) = Client::attached(&hub.agent, &book.first).await;
    let HubFrontMsg::Attached { caps, .. } = attached else {
        unreachable!()
    };
    assert!(caps.iter().any(|cap| cap == proto::CAP_ITEMS), "{caps:?}");
    let want = items_of(&work, 0);

    let (mut back, mut at, mut pages) = (Vec::new(), PageAt::Before { to: None }, 0);
    loop {
        let page = client.read_items(pages, &work.id, at).await;
        pages += 1;
        assert!(
            page.items
                .windows(2)
                .all(|pair| { (pair[0].offset, pair[0].index) < (pair[1].offset, pair[1].index) })
        );
        let mut older = page.items;
        older.extend(back);
        back = older;
        if !page.more {
            assert_eq!(page.from, 0);
            break;
        }
        at = PageAt::Before {
            to: Some(page.from),
        };
    }
    assert!(pages > 1, "more than one page back");
    assert_eq!(back, want);

    let (mut forward, mut from) = (Vec::new(), 0);
    loop {
        let page = client
            .read_items(100 + from, &work.id, PageAt::From { from })
            .await;
        forward.extend(page.items);
        from = page.to;
        if !page.more {
            break;
        }
    }
    assert_eq!(forward, want);

    client
        .send(&FrontMsg::ReadItems {
            req: 9_999,
            session: "ffffffff-0000-4000-8000-00000000000f".into(),
            agent: None,
            at: PageAt::From { from: 0 },
        })
        .await;
    assert_eq!(
        client.item_frame().await,
        HubFrontMsg::ItemsFailed {
            req: 9_999,
            why: ReadError::Unknown
        }
    );
}

/// The parts of one turn, appended one by one.
fn turn_parts() -> [String; 4] {
    [
        prompt("go"),
        text_line("looking", "tool_use"),
        format!("{}{}", call("t1"), result("t1")),
        text_line("done", "end_turn"),
    ]
}

/// Criterion 1: a watch gets every part of a turn as it is written, in
/// contiguous pages, also the final text written after `Stop`, while
/// Telegram takes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_watch_over_the_link() {
    let book = book("items-live");
    let hub = slots_hub(&book.devices, "items-live").await;
    let work = work("items-live");
    let _agent = session_while_telegram_waits(&hub, &book, &work).await;
    let hooks = hub.hooks.as_ref().unwrap();
    let (mut client, _, _) = Client::attached(&hub.agent, &book.first).await;
    client.watch(&work.id, 0).await;
    hooks
        .send(work.post(HookEvent::UserPromptSubmit { prompt_id: None }))
        .await
        .unwrap();
    let mut window = Window::default();
    let [first, rest @ ..] = turn_parts();
    work.append(&first);
    window
        .live_until(&mut client, &work.id, &items_of(&work, 0))
        .await;
    for (n, part) in rest.iter().enumerate() {
        if n == rest.len() - 1 {
            // The turn is over before its last line is in the file.
            hooks
                .send(work.post(HookEvent::Stop {
                    prompt_id: None,
                    last_assistant_message: Some("done".into()),
                }))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        work.append(part);
        window
            .live_until(&mut client, &work.id, &items_of(&work, 0))
            .await;
    }
    no_repeats(&window.items);
}

/// Criterion 2: a link that drops in the middle of a turn, with half a line
/// written, and comes back with `watch{from: last to}` loses and repeats
/// nothing; from 0 it repeats, and dedup by `(offset, index)` leaves the
/// same items. A second window from the middle gets its own contiguous
/// pages.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_mid_turn_loses_and_duplicates_nothing() {
    let book = book("items-reconnect");
    let hub = slots_hub(&book.devices, "items-reconnect").await;
    let work = work("items-reconnect");
    let _agent = session_while_telegram_waits(&hub, &book, &work).await;
    let hooks = hub.hooks.as_ref().unwrap();
    hooks
        .send(work.post(HookEvent::UserPromptSubmit { prompt_id: None }))
        .await
        .unwrap();
    let [prompt_line, looking, tool, done] = turn_parts();
    let (mut first, _, _) = Client::attached(&hub.agent, &book.first).await;
    first.watch(&work.id, 0).await;
    let mut before = Window::default();
    work.append(&format!("{prompt_line}{looking}"));
    before
        .live_until(&mut first, &work.id, &items_of(&work, 0))
        .await;
    let middle = before.to;
    // Half a line, then the link drops.
    let (head, tail) = tool.split_at(tool.len() / 2);
    work.append(head);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(before.items, items_of(&work, 0), "half a line is no item");
    drop(first);
    work.append(&format!("{tail}{done}"));
    hooks
        .send(work.post(HookEvent::Stop {
            prompt_id: None,
            last_assistant_message: Some("done".into()),
        }))
        .await
        .unwrap();
    let all = items_of(&work, 0);

    // (a, b, c) Back from the last `to`.
    let (mut second, _, _) = Client::attached(&hub.agent, &book.second).await;
    second.watch(&work.id, before.to).await;
    let mut after = Window::from(before.to);
    after
        .live_until(&mut second, &work.id, &items_of(&work, before.to))
        .await;
    let mut joined = before.items.clone();
    joined.extend(after.items);
    no_repeats(&joined);
    assert_eq!(joined, all);

    // From 0 the same items come again; dedup leaves the file's items.
    let (mut third, _, _) = Client::attached(&hub.agent, &book.first).await;
    third.watch(&work.id, 0).await;
    let mut again = Window::default();
    again.live_until(&mut third, &work.id, &all).await;
    let mut both = before.items.clone();
    both.extend(again.items);
    assert!(both.len() > all.len(), "repeats from an older cursor");
    let mut seen = std::collections::HashSet::new();
    both.retain(|item| seen.insert((item.offset, item.index)));
    both.sort_by_key(|item| (item.offset, item.index));
    assert_eq!(both, all);

    // Two windows of one link: each from its own start.
    let (mut fourth, _, _) = Client::attached(&hub.agent, &book.second).await;
    fourth.watch(&work.id, middle).await;
    let mut late = Window::from(middle);
    late.live_until(&mut fourth, &work.id, &items_of(&work, middle))
        .await;
    work.append(&prompt("next"));
    late.live_until(&mut fourth, &work.id, &items_of(&work, middle))
        .await;
    let mut early = Window::from(again.to);
    early
        .live_until(&mut third, &work.id, &items_of(&work, again.to))
        .await;
}

/// TASK-101 QA 8a: `redeem` refused because this person has 8 frontends,
/// because the hub has 32 devices, and because the book cannot be saved.
#[tokio::test]
async fn redeem_refusals_owner_full_full_and_unavailable() {
    use cctg::hub::devices::{MAX_DEVICES, MAX_FRONTENDS_PER_OWNER};

    async fn refused(ws_hub: &HubAddr, code: String) -> HubFrontMsg {
        let mut client = WsClient::open(ws_hub).await;
        client
            .send(&FrontMsg::Redeem {
                code,
                name: "browser".into(),
            })
            .await;
        let answer = client.frame().await;
        assert_eq!(client.next().await, None, "the connection closes");
        answer
    }
    let refusal = |about: &str| HubFrontMsg::Error {
        code: ErrorCode::Refused,
        about: Some(about.into()),
    };

    let crowded = book("ws-refusals");
    let mut hub = bare_hub(&crowded.devices, |_| {}).await;
    let (ws_hub, _cert, task) = ws_listen(hub.front.clone()).await;
    hub.tasks.push(task);
    let devices = &crowded.devices;
    while devices.frontends_of(anna()) < MAX_FRONTENDS_PER_OWNER {
        let code = devices.mint_frontend_code(anna(), "Анна").unwrap();
        devices.join_as(&code, "desk", Role::Frontend).unwrap();
    }
    let code = devices.mint_frontend_code(anna(), "Анна").unwrap();
    assert_eq!(refused(&ws_hub, code).await, refusal("owner_full"));
    while devices.list().0.len() < MAX_DEVICES {
        let code = devices.mint_code().unwrap();
        devices.join(&code, "box").unwrap();
    }
    let other = PrivateChat::of_user(ANNA + 1);
    let code = devices.mint_frontend_code(other, "Борис").unwrap();
    assert_eq!(refused(&ws_hub, code).await, refusal("full"));

    // The book cannot write its temp file: the code is spent, nothing saved.
    let unsaved = book("ws-unsaved");
    let mut hub = bare_hub(&unsaved.devices, |_| {}).await;
    let (ws_hub, _cert, task) = ws_listen(hub.front.clone()).await;
    hub.tasks.push(task);
    std::fs::create_dir(unsaved._dir.0.join("devices.json.tmp")).unwrap();
    let code = unsaved.devices.mint_frontend_code(anna(), "Анна").unwrap();
    assert_eq!(refused(&ws_hub, code).await, refusal("unavailable"));
}

/// An ended session is read by the running session of its folder; its
/// watch reads what there is, and after `claude --resume` the new lines
/// come live, contiguous from the last `to`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ended_session_reads_through_its_folder_and_comes_back_on_resume() {
    let book = book("items-ended");
    let hub = slots_hub(&book.devices, "items-ended").await;
    let work = work("items-ended");
    let agent = session_while_telegram_waits(&hub, &book, &work).await;
    work.append(STREAM_JSONL);
    let hooks = hub.hooks.as_ref().unwrap();
    hooks
        .send(work.post(HookEvent::SessionEnd {
            reason: Some("prompt_input_exit".into()),
            claude_pid: Some(4242),
        }))
        .await
        .unwrap();
    drop(agent);
    let other = "0a16e2e0-0000-4000-8000-000000000202";
    let other_file = work.transcript.with_file_name(format!("{other}.jsonl"));
    std::fs::write(&other_file, "").unwrap();
    hooks
        .send(HookPost::new(
            "box".into(),
            other.into(),
            canonical_cwd(&work.workdir.to_string_lossy()),
            other_file.to_string_lossy().into_owned(),
            HookEvent::SessionStart {
                source: Some("startup".into()),
                claude_pid: Some(4343),
                parent_claude_pid: None,
            },
        ))
        .await
        .unwrap();
    let _other_agent = start_agent_for(&hub, &book.agent, &work, other);
    let (mut client, _, _) = Client::attached(&hub.agent, &book.first).await;
    let want = items_of(&work, 0);
    let read = async {
        for req in 0.. {
            client
                .send(&FrontMsg::ReadItems {
                    req,
                    session: work.id.clone(),
                    agent: None,
                    at: PageAt::From { from: 0 },
                })
                .await;
            match client.item_frame().await {
                HubFrontMsg::Items { page, .. } => return page,
                // Until the other session's agent links.
                HubFrontMsg::ItemsFailed {
                    why: ReadError::Unavailable,
                    ..
                } => tokio::time::sleep(Duration::from_millis(200)).await,
                other => panic!("items, not {other:?}"),
            }
        }
        unreachable!()
    };
    let page = tokio::time::timeout(Duration::from_secs(20), read)
        .await
        .expect("read through the folder");
    assert_eq!(page.items, want);

    client.watch(&work.id, 0).await;
    let mut window = Window::default();
    window.live_until(&mut client, &work.id, &want).await;
    hooks
        .send(work.post(HookEvent::SessionStart {
            source: Some("resume".into()),
            claude_pid: Some(4444),
            parent_claude_pid: None,
        }))
        .await
        .unwrap();
    let _again = start_agent(&hub, &book.agent, &work);
    work.append(&prompt("again"));
    window
        .live_until(&mut client, &work.id, &items_of(&work, 0))
        .await;
    no_repeats(&window.items);
}

/// A replaced log sends a reset page, then the new file from 0 (TASK-102 QA).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replaced_log_resets_the_watch() {
    let book = book("qa-replace");
    let hub = slots_hub(&book.devices, "qa-replace").await;
    let work = work("qa-replace");
    work.append(&STREAM_JSONL.repeat(3));
    let _agent = session_while_telegram_waits(&hub, &book, &work).await;
    let (mut client, _, _) = Client::attached(&hub.agent, &book.first).await;
    client.watch(&work.id, 0).await;
    let mut window = Window::default();
    window
        .live_until(&mut client, &work.id, &items_of(&work, 0))
        .await;
    std::fs::write(&work.transcript, prompt("fresh")).unwrap();
    let got = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let HubFrontMsg::Live { page, .. } = client.item_frame().await {
                return page;
            }
        }
    })
    .await
    .expect("a page after the replace");
    assert!(
        got.reset,
        "a reset first: {:?}",
        (got.from, got.to, got.items.len())
    );
    let mut fresh = Window::from(0);
    fresh
        .live_until(&mut client, &work.id, &items_of(&work, 0))
        .await;
    assert_eq!(fresh.items.len(), 1);
}
