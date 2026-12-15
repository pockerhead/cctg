//! The shared harness of the frontend-link integration tests
//! (`front_e2e.rs`, `front_actions_e2e.rs`): `serve_agents_and_frontends`
//! on a TLS listener, a pinned client in this process speaking the frames
//! of `cctg_front::proto`. The fleet comes from the real `Slots` actor
//! (with the real `Scheduler` and a fake Telegram) where events matter,
//! else from a bare `Bus`. The pulse tests add the real `cctg agent`
//! binary of one session, linked over the same TLS listener with an agent
//! secret.

#![allow(dead_code, reason = "each test binary uses its own part")]

use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::time::Duration;

use cctg::device::canonical_cwd;
use cctg::fleet::{Cursor, Event, SessionView};
use cctg::hub::api::{AlbumReceipt, ApiError, ForumTopic, Message};
use cctg::hub::chat::{GroupChat, PrivateChat};
use cctg::hub::config::Allowlist;
use cctg::hub::devices::Devices;
use cctg::hub::fleet::{Bus, FeedItem, FleetAsk, Viewer};
use cctg::hub::front::{Front, MAX_FRONT_LINKS, Names};
use cctg::hub::frontws;
use cctg::hub::ingress::{self, AgentEvent, Listener};
use cctg::hub::registry::RegistryStore;
use cctg::hub::scheduler::{BucketConfig, Delivery, Op, Outcome, Scheduler, Transport};
use cctg::hub::slots::{Control, Options, Slots};
use cctg::tls::{Acceptor, CertPin, HubAddr, Reloadable, Stream};
use cctg::wire::{self, AgentMsg, Heartbeat, HookEvent, HookPost, HubMsg, Role, Secret};
use cctg_front::proto::{self, ActionOutcome, ClientInfo, FrontMsg, HubFrontMsg};
use futures_util::{SinkExt, StreamExt};
use rustls::pki_types::pem::PemObject;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinHandle;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{Error as WsError, Message as WsMessage};
use transcript::{Item, ItemPage, PageAt};

use crate::common;

pub const WAIT: Duration = Duration::from_secs(10);
pub const GROUP_ID: i64 = -1001;
pub const THREAD: i64 = 100;

pub const ANNA: i64 = 7_319_402_518;

pub fn anna() -> PrivateChat {
    PrivateChat::of_user(ANNA)
}

pub struct Dir(pub PathBuf);

impl Dir {
    pub fn new(name: &str) -> Self {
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

pub fn tls() -> (Acceptor, CertPin) {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let key =
        rustls::pki_types::PrivateKeyDer::from_pem_slice(signing_key.serialize_pem().as_bytes())
            .unwrap();
    Acceptor::new(vec![cert.der().clone()], key).unwrap()
}

// ---------------------------------------------------------------- fake Telegram

#[derive(Default)]
pub struct Fake {
    pub ops: AtomicUsize,
    pub next_id: AtomicI64,
    /// Topics created.
    pub created: AtomicUsize,
    /// Every call gets a 600 s `retry_after`: the scheduler's queue waits.
    pub flood: AtomicBool,
    /// File uploads are refused with a synthetic 400 (TASK-128).
    pub fail_sends: AtomicBool,
    /// Every executed op with the message id it got.
    pub log: std::sync::Mutex<Vec<(Op, i64)>>,
}

impl Fake {
    /// The message id of the last permission prompt sent.
    pub fn permission_message(&self) -> Option<i64> {
        self.log.lock().unwrap().iter().rev().find_map(|(op, id)| {
            matches!(
                op,
                Op::Send {
                    permission: true,
                    ..
                }
            )
            .then_some(*id)
        })
    }

    /// How many sent messages carry `text`.
    pub fn sends_with(&self, text: &str) -> usize {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|(op, _)| match op {
                Op::Send { text: of, .. } | Op::Stream { text: of, .. } => of.contains(text),
                _ => false,
            })
            .count()
    }
}

impl Transport for Fake {
    async fn execute(&self, op: &Op) -> Delivery {
        self.ops.fetch_add(1, Ordering::SeqCst);
        if self.flood.load(Ordering::SeqCst) {
            return Err(ApiError::RetryAfter(Duration::from_secs(600)));
        }
        if self.fail_sends.load(Ordering::SeqCst)
            && matches!(
                op,
                Op::SendDocument { .. } | Op::SendPhoto { .. } | Op::SendAlbum { .. }
            )
        {
            return Err(ApiError::Telegram {
                code: 400,
                description: "Bad Request: synthetic refusal".to_owned(),
            });
        }
        let id = 1000 + self.next_id.fetch_add(1, Ordering::SeqCst);

        self.log.lock().unwrap().push((op.clone(), id));
        match op {
            Op::CreateTopic { name, .. } => Ok(Outcome::Topic(ForumTopic {
                message_thread_id: THREAD + self.created.fetch_add(1, Ordering::SeqCst) as i64,
                name: name.clone(),
                icon_custom_emoji_id: None,
            })),
            Op::Send { .. }
            | Op::SendDocument { .. }
            | Op::SendPhoto { .. }
            | Op::Stream { .. } => Ok(Outcome::Sent(Message {
                message_id: id,
                ..Message::default()
            })),
            Op::SendAlbum { items, .. } => {
                let expected = items.len();
                let ids: Vec<i64> = (0..expected).map(|n| id + n as i64).collect();
                self.next_id
                    .fetch_add(expected.saturating_sub(1) as i64, Ordering::SeqCst);
                Ok(Outcome::Sent(Message {
                    message_id: id,
                    media: Box::new(cctg::hub::api::MessageMedia {
                        album: Some(AlbumReceipt { expected, ids }),
                        ..Default::default()
                    }),
                    ..Message::default()
                }))
            }
            _ => Ok(Outcome::Done),
        }
    }
}

// ---------------------------------------------------------------- hub

/// The records of one test: two frontends and an agent device of one owner.
pub struct Book {
    pub _dir: Dir,
    pub devices: Devices,
    pub first: wire::Secret,
    pub first_id: String,
    pub second: wire::Secret,
    pub agent: wire::Secret,
    pub agent_id: String,
}

pub fn book(name: &str) -> Book {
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
        agent_id: agent.id,
    }
}

pub struct Hub {
    pub agent: HubAddr,
    /// The listener's address and certificate, for the agent binary.
    pub addr: SocketAddr,
    pub pin: CertPin,
    pub front: Front,
    /// Agent events, unless the slots actor takes them.
    pub agents: mpsc::Receiver<AgentEvent>,
    pub hooks: Option<mpsc::Sender<HookPost>>,
    /// Question hooks of the slots actor (TASK-107's answer tests).
    pub questions: Option<mpsc::Sender<cctg::hub::ingress::QuestionAsk>>,
    pub fake: Arc<Fake>,
    pub tasks: Vec<JoinHandle<()>>,
    pub _control: Option<mpsc::UnboundedSender<Control>>,
    pub _state: Option<Dir>,
}

impl Drop for Hub {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

pub fn front_of(devices: &Devices, fleet: mpsc::Sender<FleetAsk>, allowlist: Allowlist) -> Front {
    Front {
        uploads: Default::default(),
        fleet,
        devices: devices.clone(),
        allowlist,
        names: Names::default(),
        links: Arc::default(),
        cap: Arc::new(Semaphore::new(MAX_FRONT_LINKS)),
        heartbeat: Heartbeat::default(),
        unread: None,
        items: mpsc::channel(1).0,
        actions: mpsc::channel(1).0,
        attachments: None,
        watches: Default::default(),
        live: tokio::sync::broadcast::channel(1).0,
        counters: Default::default(),
    }
}

pub fn owners() -> Allowlist {
    [ANNA].into_iter().collect()
}

/// The TLS listener over `front`, its agent events to `agents`.
pub async fn listen(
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
pub async fn bare_hub(devices: &Devices, change: impl FnOnce(&mut Front)) -> Hub {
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
pub async fn slots_hub(devices: &Devices, name: &str) -> Hub {
    slots_hub_in(devices, Dir::new(&format!("{name}-state")), owners()).await
}

pub async fn slots_hub_in(devices: &Devices, state: Dir, allowlist: Allowlist) -> Hub {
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
        devices: Some(devices.clone()),
        allowlist: allowlist.clone(),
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
    let attachments = slots.attachment_asks(state.0.clone());
    let unread = slots.unread_asks();
    let questions = slots.question_asks();
    let (agents_tx, agents_rx) = mpsc::channel(64);
    let (hooks, hooks_rx) = mpsc::channel(64);
    let (control, control_rx) = mpsc::unbounded_channel::<Control>();
    let actor = tokio::spawn(slots.run(agents_rx, hooks_rx, control_rx));
    let mut front = front_of(devices, fleet, allowlist);
    front.unread = Some(unread);
    front.links = links;
    front.items = items;
    front.watches = watches;
    front.live = live;
    front.counters = counters;
    front.actions = actions;
    front.attachments = attachments;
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

pub fn start(session: &str, cwd: &str) -> HookPost {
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

pub struct Client {
    pub stream: BufReader<Stream>,
    pub line: Vec<u8>,
}

impl Client {
    /// `hello` with `secret`, nothing else.
    pub async fn hello(hub: &HubAddr, secret: &Secret) -> Self {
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

    pub async fn send(&mut self, msg: &FrontMsg) {
        let mut frame = proto::encode(msg);
        frame.push(b'\n');
        self.raw(&frame).await;
    }

    pub async fn raw(&mut self, bytes: &[u8]) {
        let write = self.stream.get_mut();
        write.write_all(bytes).await.unwrap();
        write.flush().await.unwrap();
    }

    /// The next frame; `None` at the end of the link. Cancel-safe: a cut
    /// line is kept for the next call.
    pub async fn next(&mut self) -> Option<HubFrontMsg> {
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

    pub async fn frame(&mut self) -> HubFrontMsg {
        self.next().await.expect("a frame")
    }

    pub async fn attach(&mut self, since: Option<Cursor>) {
        self.send(&FrontMsg::AttachFrontend {
            since,
            caps: vec![proto::CAP_FLEET.into()],
            client: ClientInfo::default(),
        })
        .await;
    }

    /// `hello` and `attach_frontend{since: None}`: the `attached` frame and
    /// the snapshot's cursor.
    pub async fn attached(hub: &HubAddr, secret: &Secret) -> (Self, HubFrontMsg, Cursor) {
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
    pub async fn ends_after(&mut self, last: HubFrontMsg) {
        assert_eq!(self.next().await, Some(last));
        assert_eq!(self.next().await, None);
    }
}

/// Events until both a slot and a session upsert came, checking that their
/// numbers follow `cursor`; the last number.
pub async fn slot_and_session(client: &mut Client, cursor: Cursor) -> u64 {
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
pub async fn settle(client: &mut Client, mut last: u64) -> u64 {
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

// ---------------------------------------------------------------- WebSocket

/// A self-signed certificate for `localhost` as PEM, and its pin.
pub fn pem_pair() -> (String, String, CertPin) {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let pin = CertPin::of(cert.der().as_ref());
    (cert.pem(), signing_key.serialize_pem(), pin)
}

/// The WebSocket listener over `front`, with a certificate set; the pinned
/// way to it and the certificate.
pub async fn ws_listen(front: Front) -> (HubAddr, Reloadable, JoinHandle<()>) {
    ws_listen_with_web(front, None).await
}

pub async fn ws_listen_with_web(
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

pub struct WsClient(pub WebSocketStream<Stream>);

impl WsClient {
    pub async fn open(hub: &HubAddr) -> Self {
        Self::open_at(hub, "wss://localhost/v1/front")
            .await
            .unwrap()
    }

    pub async fn open_at(hub: &HubAddr, url: &str) -> Result<Self, WsError> {
        let stream = tokio::time::timeout(WAIT, hub.connect())
            .await
            .unwrap()
            .unwrap();
        let (ws, _) = tokio::time::timeout(WAIT, tokio_tungstenite::client_async(url, stream))
            .await
            .unwrap()?;
        Ok(Self(ws))
    }

    pub async fn text(&mut self, text: &[u8]) {
        let text = String::from_utf8(text.to_vec()).unwrap();
        self.0.send(WsMessage::text(text)).await.unwrap();
    }

    pub async fn send(&mut self, msg: &FrontMsg) {
        self.text(&proto::encode(msg)).await;
    }

    pub async fn hello(hub: &HubAddr, secret: &Secret) -> Self {
        let mut client = Self::open(hub).await;
        let hello = wire::encode(&AgentMsg::Hello {
            secret: secret.clone(),
        });
        client.text(hello.trim_ascii_end()).await;
        client
    }

    /// The next frame; `None` when the link closed.
    pub async fn next(&mut self) -> Option<HubFrontMsg> {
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

    pub async fn frame(&mut self) -> HubFrontMsg {
        self.next().await.expect("a frame")
    }

    pub async fn attach(&mut self, since: Option<Cursor>) {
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
pub fn without_position(frame: HubFrontMsg) -> HubFrontMsg {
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

/// The next frame that is no fleet event (late events of the session may
/// still come).
pub async fn next_but_events(ws: &mut WsClient) -> HubFrontMsg {
    loop {
        match ws.frame().await {
            HubFrontMsg::Event { .. } => {}
            other => return other,
        }
    }
}

// ---------------------------------------------------------------- actions (TASK-107)

/// A frame source for the action helpers: the TCP or the WS client.
pub trait Frames {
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
pub async fn ack(frames: &mut impl Frames, op: u64) -> ActionOutcome {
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
pub async fn wait_channel(frames: &mut impl Frames, session: &str) {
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
pub async fn interaction(frames: &mut impl Frames, prefix: &str) -> cctg::fleet::InteractionKey {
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
pub async fn register_agent(hub: &Hub, secret: &Secret, session: &str) -> Client {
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
    pub async fn hub_frame(&mut self) -> Option<HubMsg> {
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
    pub async fn inbound(&mut self) -> (String, std::collections::BTreeMap<String, String>) {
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
pub async fn live_session(
    hub: &Hub,
    book: &Book,
    frames: &mut impl Frames,
    session: &str,
) -> Client {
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

// ---------------------------------------------------------------- pulse

/// One session of the pulse tests: its transcript under
/// `<config>/projects/<folder>/<id>.jsonl`, its folder and the home of its
/// `cctg agent`.
pub struct Work {
    pub _root: Dir,
    pub id: String,
    pub transcript: PathBuf,
    pub workdir: PathBuf,
    pub config: PathBuf,
    pub home: PathBuf,
}

pub fn work(name: &str) -> Work {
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
    pub fn post(&self, event: HookEvent) -> HookPost {
        HookPost::new(
            "box".into(),
            self.id.clone(),
            canonical_cwd(&self.workdir.to_string_lossy()),
            self.transcript.to_string_lossy().into_owned(),
            event,
        )
    }

    pub fn append(&self, text: &str) {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&self.transcript)
            .unwrap();
        file.write_all(text.as_bytes()).unwrap();
        file.flush().unwrap();
    }
}

/// The real `cctg agent` of `work`'s session.
pub struct Agent(pub Child);

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts the agent with `secret`, pinned to the hub's certificate.
pub fn start_agent(hub: &Hub, secret: &Secret, work: &Work) -> Agent {
    start_agent_for(hub, secret, work, &work.id)
}

/// The agent of session `id` in `work`'s folder.
pub fn start_agent_for(hub: &Hub, secret: &Secret, work: &Work, id: &str) -> Agent {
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

pub fn prompt(text: &str) -> String {
    format!(
        "{}\n",
        serde_json::json!({"type":"user","isMeta":false,"message":{"role":"user","content":text}})
    )
}

pub fn call(id: &str) -> String {
    format!(
        "{}\n",
        serde_json::json!({"type":"assistant","message":{"role":"assistant","stop_reason":"tool_use","content":[
            {"type":"tool_use","id":id,"name":"Bash","input":{"command":"true","description":"step"}}]}})
    )
}

pub fn result(id: &str) -> String {
    format!(
        "{}\n",
        serde_json::json!({"type":"user","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":id,"content":"ok","is_error":false}]}})
    )
}

pub const INTERRUPT: &str = "[Request interrupted by user]";

pub fn running(view: &SessionView) -> Vec<&str> {
    view.running.iter().map(|run| run.id.as_str()).collect()
}

/// A source of fleet events.
pub trait Views {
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
pub async fn view_until(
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
pub async fn views_for(views: &mut impl Views, id: &str, wait: Duration) -> Vec<SessionView> {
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

pub async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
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
pub async fn a_call_runs_while_telegram_waits(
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

pub const STREAM_JSONL: &str = include_str!("../../../transcript/tests/fixtures/stream.jsonl");

impl Client {
    /// The next transcript frame; events, devices and the heartbeat pass.
    pub async fn item_frame(&mut self) -> HubFrontMsg {
        loop {
            match self.frame().await {
                HubFrontMsg::Event { .. } | HubFrontMsg::Devices { .. } => {}
                HubFrontMsg::Ping => self.send(&FrontMsg::Pong).await,
                other => return other,
            }
        }
    }

    pub async fn read_items(&mut self, req: u64, session: &str, at: PageAt) -> ItemPage {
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

    pub async fn watch(&mut self, session: &str, from: u64) {
        self.send(&FrontMsg::Watch {
            session: session.into(),
            from,
        })
        .await;
    }
}

/// What one window got of a watch: its items and the end of its last page.
#[derive(Default)]
pub struct Window {
    pub items: Vec<Item>,
    pub to: u64,
}

impl Window {
    pub fn from(to: u64) -> Self {
        Self {
            items: Vec::new(),
            to,
        }
    }

    /// `live` pages until the window holds `want` (the items from its
    /// start on); every page starts where the last one ended.
    pub async fn live_until(&mut self, client: &mut Client, session: &str, want: &[Item]) {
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
pub fn items_of(work: &Work, from: u64) -> Vec<Item> {
    let text = std::fs::read_to_string(&work.transcript).unwrap();
    let whole = text.rfind('\n').map_or(0, |at| at + 1);
    transcript::claude::items(&text[..whole])
        .into_iter()
        .filter(|item| item.offset >= from)
        .collect()
}

pub fn text_line(text: &str, stop: &str) -> String {
    format!(
        "{}\n",
        serde_json::json!({"type":"assistant","message":{"role":"assistant","stop_reason":stop,"content":[
            {"type":"text","text":text}]}})
    )
}

pub fn no_repeats(items: &[Item]) {
    let mut seen = std::collections::HashSet::new();
    for item in items {
        assert!(seen.insert((item.offset, item.index)), "a repeat: {item:?}");
    }
}

/// `work`'s session started with its agent linked and its topic created;
/// then Telegram stops answering. The session's agent.
pub async fn session_while_telegram_waits(hub: &Hub, book: &Book, work: &Work) -> Agent {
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
