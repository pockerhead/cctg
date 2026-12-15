//! Real hook/agent listeners and Slots, with a synthetic agent and a fake
//! Telegram scheduler. No external service or credentials are used.

use std::{
    io,
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use cctg::hub::{
    api::ForumTopic,
    chat::{GroupChat, PrivateChat},
    devices::Devices,
    front::{Front, MAX_FRONT_LINKS, Names},
    ingress::{self, Listener},
    registry::RegistryStore,
    roster::JoinInfo,
    scheduler::{BucketConfig, Delivery, Op, Outcome, Scheduler},
    slots::{Control, Options, Slots},
};
use cctg::tls::{Acceptor, HubAddr};
use cctg::wire::{self, AgentMsg, HookEvent, HookPost, HubMsg, SessionAnswer, SessionAsk};
use cctg_client_core::item::{ItemPage, PageAt};
use cctg_client_core::proto::{self, FrontMsg, HubFrontMsg};
use cctg_client_core::protocol_fleet::Resync;
use cctg_client_core::{
    Client, ClientConfig, Command, Down, Endpoint, FeedKey, JoinError, LinkEvent, LinkFailure,
    Phase, Saved, Store, Transport, parse_link,
};
use cctg_client_net::NetTransport;
use cctg_pin::CertPin;
use rustls::pki_types::pem::PemObject;
use tokio::{
    io::{AsyncWriteExt, BufReader},
    net::TcpListener,
    sync::{Semaphore, mpsc},
    task::JoinHandle,
    time::{Instant, timeout},
};

const WAIT: Duration = Duration::from_secs(10);
const LOCAL: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
const ID: &str = "aaaaaaaa-0000-4000-8000-000000000001";
const SECOND: &str = "bbbbbbbb-0000-4000-8000-000000000002";
const OWNER_FIXTURE: i64 = 17;
const HIGH: u64 = 71;

fn tls() -> (Acceptor, CertPin) {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let key =
        rustls::pki_types::PrivateKeyDer::from_pem_slice(signing_key.serialize_pem().as_bytes())
            .unwrap();
    Acceptor::new(vec![cert.der().clone()], key).unwrap()
}

struct Dir(PathBuf);
impl Dir {
    fn new() -> Self {
        Self::named("")
    }
    fn named(tag: &str) -> Self {
        let suffix = if tag.is_empty() {
            String::new()
        } else {
            format!("-{tag}")
        };
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("client-net-fixture-{}{suffix}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct FakeTelegram;
impl cctg::hub::scheduler::Transport for FakeTelegram {
    async fn execute(&self, op: &Op) -> Delivery {
        match op {
            Op::CreateTopic { name, .. } => Ok(Outcome::Topic(ForumTopic {
                message_thread_id: 100,
                name: name.clone(),
                icon_custom_emoji_id: None,
            })),
            _ => Ok(Outcome::Done),
        }
    }
}

struct Hub {
    addr: SocketAddr,
    hook: SocketAddr,
    hooks: mpsc::Sender<HookPost>,
    fleet: mpsc::Sender<cctg::hub::fleet::FleetAsk>,
    _controls: mpsc::UnboundedSender<Control>,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for Hub {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

async fn bind_again(addr: SocketAddr) -> TcpListener {
    timeout(Duration::from_secs(5), async {
        loop {
            match ingress::bind(addr).await {
                Ok(listener) => break listener,
                Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
                    tokio::time::sleep(Duration::from_millis(100)).await
                }
                Err(err) => panic!("fixture bind: {:?}", err.kind()),
            }
        }
    })
    .await
    .unwrap()
}

impl Hub {
    async fn start(
        root: &Dir,
        run: &str,
        devices: &Devices,
        tls: &Acceptor,
        addr: SocketAddr,
    ) -> Self {
        let state = root.0.join(run);
        std::fs::create_dir_all(&state).unwrap();
        let listener = bind_again(addr).await;
        let addr = listener.local_addr().unwrap();
        let hook_listener = ingress::bind(LOCAL).await.unwrap();
        let hook = hook_listener.local_addr().unwrap();
        let (scheduler, outbox) = Scheduler::new(
            Arc::new(FakeTelegram),
            BucketConfig {
                capacity: 1000,
                refill_every: Duration::from_millis(1),
                min_gap: Duration::ZERO,
            },
        );
        let store = RegistryStore::open(&state).unwrap();
        let registry = store.load(GroupChat::of(-1001)).unwrap();
        let mut slots = Slots::new(
            registry,
            store,
            outbox,
            Options {
                grace: Duration::ZERO,
                devices: Some(devices.clone()),
                allowlist: [OWNER_FIXTURE].into_iter().collect(),
                ..Options::default()
            },
        );
        let fleet = slots.fleet_asks();
        let attachments = slots.attachment_asks(state.clone());
        let front = Front {
            uploads: Default::default(),
            fleet: fleet.clone(),
            devices: devices.clone(),
            allowlist: [OWNER_FIXTURE].into_iter().collect(),
            names: Names::default(),
            links: slots.front_links(),
            cap: Arc::new(Semaphore::new(MAX_FRONT_LINKS)),
            heartbeat: wire::Heartbeat::default(),
            items: slots.item_asks(),
            unread: Some(slots.unread_asks()),
            watches: slots.watches(),
            live: slots.live_pages(),
            counters: slots.item_counters(),
            actions: slots.action_asks(),
            attachments,
        };
        let (agents, agent_rx) = mpsc::channel(64);
        let (hooks, hook_rx) = mpsc::channel(64);
        let (control, control_rx) = mpsc::unbounded_channel();
        let tasks = vec![
            tokio::spawn(scheduler.run()),
            tokio::spawn(slots.run(agent_rx, hook_rx, control_rx)),
            tokio::spawn(ingress::serve_agents_and_frontends(
                Listener::tls(listener, tls.clone()),
                devices.clone(),
                agents,
                front,
            )),
            tokio::spawn(ingress::serve_hooks(
                Listener::tls(hook_listener, tls.clone()),
                devices.clone(),
                hooks.clone(),
            )),
        ];
        Self {
            addr,
            hook,
            hooks,
            fleet,
            _controls: control,
            tasks,
        }
    }

    async fn hook_start(&self, id: &str) {
        self.hooks
            .send(HookPost::new(
                "box".into(),
                id.into(),
                "/fixture/app".into(),
                String::new(),
                HookEvent::SessionStart {
                    source: Some("startup".into()),
                    claude_pid: None,
                    parent_claude_pid: None,
                },
            ))
            .await
            .unwrap();
    }

    async fn wait_for_slot(&self) {
        use cctg::hub::fleet::{Feed, FeedStart, FleetAsk, Viewer};
        timeout(WAIT, async {
            loop {
                let (reply, result) = tokio::sync::oneshot::channel();
                self.fleet.send(FleetAsk { since: None, reply }).await.unwrap();
                let attached = result.await.unwrap();
                if matches!(Feed::start(attached, Viewer::Owner).0, FeedStart::Snapshot(s) if s.sessions.iter().any(|session| session.id == ID)) { break; }
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
    }

    async fn stop(mut self) {
        for task in &self.tasks {
            task.abort();
        }
        for task in self.tasks.drain(..) {
            let _ = task.await;
        }
    }
}

async fn fake_agent(hub: &Hub, pin: CertPin, secret: wire::Secret) -> JoinHandle<()> {
    let mut stream = BufReader::new(
        HubAddr::pinned(&hub.addr.to_string(), pin)
            .unwrap()
            .connect()
            .await
            .unwrap(),
    );
    wire::write_msg(stream.get_mut(), &AgentMsg::Hello { secret })
        .await
        .unwrap();
    let register = serde_json::from_value(serde_json::json!({"session_id":ID, "host":"box", "cwd":"/fixture/app", "session_reads":true})).unwrap();
    wire::write_msg(stream.get_mut(), &AgentMsg::Register(register))
        .await
        .unwrap();
    tokio::spawn(async move {
        let mut line = Vec::new();
        loop {
            line.clear();
            if wire::read_line(&mut stream, &mut line).await.is_err() {
                break;
            }
            let Ok(HubMsg::SessionRead { read_id, ask, .. }) = wire::decode(&line) else {
                continue;
            };
            let answer = match ask {
                SessionAsk::ItemsAt {
                    at: PageAt::Before { .. },
                    ..
                } => SessionAnswer::Items(ItemPage {
                    to: HIGH,
                    ..ItemPage::default()
                }),
                SessionAsk::Items { from }
                | SessionAsk::ItemsAt {
                    at: PageAt::From { from },
                    ..
                } => SessionAnswer::Items(ItemPage {
                    from,
                    to: from,
                    ..ItemPage::default()
                }),
                _ => SessionAnswer::Unsupported,
            };
            if wire::write_msg(
                stream.get_mut(),
                &AgentMsg::SessionAnswer { read_id, answer },
            )
            .await
            .is_err()
            {
                break;
            }
        }
    })
}

#[derive(Default)]
struct Memory(Option<Saved>);
impl Store for Memory {
    fn load(&self) -> Option<Saved> {
        self.0.clone()
    }
    fn save(&mut self, saved: &Saved) -> bool {
        self.0 = Some(saved.clone());
        true
    }
    fn forget(&mut self) {
        self.0 = None;
    }
}

struct Observed {
    net: NetTransport,
    watches: mpsc::UnboundedSender<u64>,
}
impl Transport for Observed {
    fn open(&mut self, to: Endpoint<'_>) {
        self.net.open(to);
    }
    fn send(&mut self, frame: Vec<u8>) {
        if let Ok(FrontMsg::Watch { from, .. }) = proto::decode_up(&frame) {
            let _ = self.watches.send(from);
        }
        self.net.send(frame);
    }
    fn close(&mut self) {
        self.net.close();
    }
    fn redeem(&mut self, hook: &str, pin: Option<&str>, code: &str, name: &str) {
        self.net.redeem(hook, pin, code, name);
    }
}

fn transport() -> (NetTransport, mpsc::UnboundedReceiver<LinkEvent>) {
    let (send, events) = mpsc::unbounded_channel();
    (
        NetTransport::new(move |event| {
            let _ = send.send(event);
        })
        .unwrap(),
        events,
    )
}

async fn next<T>(events: &mut mpsc::UnboundedReceiver<T>) -> T {
    timeout(WAIT, events.recv()).await.unwrap().unwrap()
}

struct Desk {
    client: Client<Observed, Memory>,
    events: mpsc::UnboundedReceiver<LinkEvent>,
    watches: mpsc::UnboundedReceiver<u64>,
    started: Instant,
}
impl Desk {
    fn new() -> Self {
        Self::with_store(Memory::default())
    }
    fn saved(saved: Saved) -> Self {
        Self::with_store(Memory(Some(saved)))
    }
    fn with_store(store: Memory) -> Self {
        let (net, events) = transport();
        let (watches, received) = mpsc::unbounded_channel();
        let client = Client::new(
            Observed { net, watches },
            store,
            ClientConfig {
                backoff_base_ms: 5,
                backoff_cap_ms: 30,
                ..ClientConfig::default()
            },
            "test",
            "fixture".into(),
            1,
            0,
        );
        Self {
            client,
            events,
            watches: received,
            started: Instant::now(),
        }
    }
    fn now(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }
    async fn until(&mut self, mut seen: impl FnMut(&Self) -> bool) {
        timeout(WAIT, async {
            while !seen(self) {
                let wait = self.client.next_wake().map_or(WAIT, |at| {
                    Duration::from_millis(at.saturating_sub(self.now()))
                });
                if let Ok(Some(event)) = timeout(wait, self.events.recv()).await {
                    self.client.on_link(event, self.now());
                }
                self.client.on_tick(self.now(), 3);
            }
        })
        .await
        .expect("client did not reach expected state");
    }
}

#[tokio::test]
async fn real_hub_enrolls_replays_after_restart_and_revokes() {
    let root = Dir::new();
    let (tls, pin) = tls();
    let devices = Devices::open(&root.0, None).unwrap();
    let mut hub = Hub::start(&root, "first", &devices, &tls, LOCAL).await;
    hub.hook_start(ID).await;
    hub.wait_for_slot().await;
    let agent = devices.join(&devices.mint_code().unwrap(), "box").unwrap();
    let owner = PrivateChat::of_user(OWNER_FIXTURE);
    devices.set_owner(&agent.id, owner).unwrap();
    let agent_task = fake_agent(&hub, pin, agent.secret.clone()).await;
    let code = devices.mint_frontend_code(owner, "Fixture user").unwrap();
    let link = parse_link(
        &JoinInfo {
            release: None,
            public: None,
            agent_listen: hub.addr,
            hook_listen: hub.hook,
            pin: Some(pin),
            ws: None,
        }
        .frontend_link(&code),
    )
    .unwrap();
    let mut desk = Desk::new();
    desk.client.command(
        Command::Join {
            link: link.clone(),
            name: "desk".into(),
            ws: None,
        },
        0,
        3,
    );
    let mut first_snapshot = false;
    // Inspect the actual first snapshot from the listener, then feed the same
    // bytes through the client state machine.
    timeout(WAIT, async {
        while !first_snapshot {
            let event = desk.events.recv().await.unwrap();
            if let LinkEvent::Frame(bytes) = &event
                && let Ok(HubFrontMsg::Snapshot { snapshot, .. }) = proto::decode_hub(bytes)
            {
                first_snapshot = snapshot.sessions.iter().any(|s| s.id == ID);
            }
            desk.client.on_link(event, desk.now());
        }
    })
    .await
    .unwrap();
    let first = desk.client.fleet().cursor().unwrap();
    let id = desk.client.status().frontend_id.clone();
    let mut same_code = Desk::new();
    same_code.client.command(
        Command::Join {
            link,
            name: "desk".into(),
            ws: None,
        },
        0,
        3,
    );
    same_code
        .until(|d| {
            matches!(
                d.client.phase(),
                Phase::NoCredentials {
                    why: Some(JoinError::Refused)
                }
            )
        })
        .await;
    hub.hook_start(SECOND).await;
    desk.until(|d| {
        d.client.fleet().sessions.get(ID).is_some_and(|s| s.channel)
            && d.client.fleet().sessions.contains_key(SECOND)
    })
    .await;
    assert!(desk.client.fleet().cursor().unwrap().seq > first.seq);
    let feed = FeedKey {
        session: ID.into(),
        agent: None,
    };
    desk.client
        .command(Command::Open(feed.clone()), desk.now(), 3);
    desk.until(|d| {
        d.client
            .feeds()
            .get(&feed)
            .is_some_and(|f| f.watching && f.high == HIGH)
    })
    .await;
    assert_eq!(next(&mut desk.watches).await, HIGH);
    let epoch = desk.client.fleet().cursor().unwrap().epoch;
    let addr = hub.addr;
    hub.stop().await;
    agent_task.abort();
    let _ = agent_task.await;
    // Open the persisted device book again; frontend credentials come from
    // the first join, not the new listener or an in-memory auth fixture.
    let restarted_devices = Devices::open(&root.0, None).unwrap();
    hub = Hub::start(&root, "second", &restarted_devices, &tls, addr).await;
    hub.hook_start(ID).await;
    hub.wait_for_slot().await;
    let agent_task = fake_agent(&hub, pin, agent.secret).await;
    let mut restarted = false;
    timeout(WAIT, async {
        while !restarted || desk.client.fleet().awaiting_snapshot || desk.client.fleet().cursor().is_none_or(|c| c.epoch == epoch) {
            let wait = desk.client.next_wake().map_or(WAIT, |at| Duration::from_millis(at.saturating_sub(desk.now())));
            if let Ok(Some(event)) = timeout(wait, desk.events.recv()).await {
                restarted |= matches!(&event, LinkEvent::Frame(bytes) if matches!(proto::decode_hub(bytes), Ok(HubFrontMsg::Resync { reason: Resync::Restarted })));
                desk.client.on_link(event, desk.now());
            }
            desk.client.on_tick(desk.now(), 3);
        }
    }).await.unwrap();
    assert!(!desk.client.fleet().sessions.contains_key(SECOND));
    assert_eq!(next(&mut desk.watches).await, HIGH);
    restarted_devices.revoke(&id).unwrap();
    desk.until(|d| {
        matches!(
            d.client.phase(),
            Phase::NeedsLink {
                why: LinkFailure::Bye(proto::Bye::Revoked)
            }
        )
    })
    .await;
    assert_eq!(desk.client.next_wake(), None);
    hub.stop().await;
    agent_task.abort();
    let _ = agent_task.await;
}

#[tokio::test]
async fn bad_pin_and_non_loopback_plain_never_deliver_a_frame() {
    let (tls, _) = tls();
    let listener = TcpListener::bind(LOCAL).await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        assert!(tls.accept(tcp).await.is_err());
    });
    let (mut net, mut events) = transport();
    net.open(Endpoint::Tcp {
        agent: &addr,
        pin: Some(&"00".repeat(32)),
    });
    assert!(matches!(
        next(&mut events).await,
        LinkEvent::Down {
            why: Down::PinMismatch
        }
    ));
    server.await.unwrap();

    // UDP connect only looks up a route; it sends nothing. The actual TCP
    // test connects to a listener on this machine's own non-loopback IP.
    let local_ip = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).and_then(|socket| {
        socket.connect("192.0.2.1:9")?;
        Ok(socket.local_addr()?.ip())
    });
    let Ok(ip) = local_ip else {
        eprintln!("skip non-loopback subcase: no local route");
        return;
    };
    if ip.is_loopback() || ip.is_unspecified() {
        eprintln!("skip non-loopback subcase: no local address");
        return;
    }
    let local_peer = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    net.open(Endpoint::Tcp {
        agent: &local_peer.local_addr().unwrap().to_string(),
        pin: None,
    });
    assert!(matches!(
        next(&mut events).await,
        LinkEvent::Down {
            why: Down::PlainRefused
        }
    ));
}

#[tokio::test]
async fn tls_frame_limit_excludes_delimiter() {
    let (tls, pin) = tls();
    let listener = TcpListener::bind(LOCAL).await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut stream = tls.accept(tcp).await.unwrap();
        let bytes = vec![b'x'; proto::MAX_DOWN];
        stream.write_all(&bytes).await.unwrap();
        stream.write_all(b"\n").await.unwrap();
        stream.write_all(&bytes).await.unwrap();
        stream.write_all(b"x").await.unwrap();
        stream.flush().await.unwrap();
    });
    let (mut net, mut events) = transport();
    net.open(Endpoint::Tcp {
        agent: &addr,
        pin: Some(&pin.to_string()),
    });
    assert!(matches!(next(&mut events).await, LinkEvent::Up));
    assert!(
        matches!(next(&mut events).await, LinkEvent::Frame(bytes) if bytes.len() == proto::MAX_DOWN)
    );
    assert!(matches!(
        next(&mut events).await,
        LinkEvent::Down { why: Down::TooLong }
    ));
    server.await.unwrap();
}

#[tokio::test]
async fn attachment_download_over_real_tcp_reaches_client_core() {
    use cctg::wire::Role;
    use cctg_client_core::{AttachmentOutcome, Target, TcpTarget};
    let root = Dir::named("attachments");
    let (tls, pin) = tls();
    let devices = Devices::open(&root.0, None).unwrap();
    let owner = PrivateChat::of_user(OWNER_FIXTURE);
    let agent = devices.join(&devices.mint_code().unwrap(), "box").unwrap();
    devices.set_owner(&agent.id, owner).unwrap();
    let fcode = devices.mint_frontend_code(owner, "Fixture user").unwrap();
    let front = devices.join_as(&fcode, "desk", Role::Frontend).unwrap();
    let hub = Hub::start(&root, "attachments", &devices, &tls, LOCAL).await;
    hub.hook_start(ID).await;
    hub.wait_for_slot().await;

    let saved = Saved::from_redeemed(
        Target::Tcp(TcpTarget {
            agent: hub.addr.to_string(),
            hook: hub.hook.to_string(),
            pin: Some(pin.to_string()),
        }),
        front.id.clone(),
        front.secret.expose().to_owned(),
        "Fixture user".into(),
    )
    .unwrap();
    let mut desk = Desk::saved(saved);
    desk.client.command(Command::Reconnect, desk.now(), 3);
    desk.until(|d| {
        matches!(d.client.phase(), Phase::Attached { .. })
            && d.client.fleet().sessions.contains_key(ID)
    })
    .await;

    // A raw agent link: registers with its enrolled device secret and then
    // offers one file over the real wire.
    let mut stream = BufReader::new(
        HubAddr::pinned(&hub.addr.to_string(), pin)
            .unwrap()
            .connect()
            .await
            .unwrap(),
    );
    wire::write_msg(
        stream.get_mut(),
        &AgentMsg::Hello {
            secret: agent.secret.clone(),
        },
    )
    .await
    .unwrap();
    let register = serde_json::from_value(serde_json::json!({
        "session_id": ID, "host": "box", "cwd": "/fixture/app"
    }))
    .unwrap();
    wire::write_msg(stream.get_mut(), &AgentMsg::Register(register))
        .await
        .unwrap();
    desk.until(|d| d.client.fleet().sessions.get(ID).is_some_and(|s| s.channel))
        .await;
    desk.client.command(
        Command::WatchAttachments { session: ID.into() },
        desk.now(),
        3,
    );
    desk.until(|d| d.client.selected_attachment_session() == Some(ID))
        .await;
    let body = b"# TCP attachment\n\nreal client-core download\n";
    wire::write_msg(
        stream.get_mut(),
        &AgentMsg::FileOffer {
            transfer_id: 1,
            name: "tcp.md".into(),
            size: body.len() as u64,
            caption: Some("tcp caption".into()),
            parts: Vec::new(),
            report: true,
        },
    )
    .await
    .unwrap();
    for chunk in cctg::files::chunks(1, body) {
        wire::write_msg(stream.get_mut(), &AgentMsg::FileChunk(chunk))
            .await
            .unwrap();
    }
    desk.until(|d| d.client.attachment_views().len() == 1).await;
    let entry = desk.client.attachment_views()[0].clone();
    assert_eq!(entry.name, "tcp.md");
    assert_eq!(entry.caption.as_deref(), Some("tcp caption"));
    assert_eq!(entry.size, body.len() as u64);
    desk.client.command(
        Command::DownloadAttachment {
            session: ID.into(),
            id: entry.id.clone(),
        },
        desk.now(),
        3,
    );
    desk.until(|d| d.client.attachment_result(&entry.id).is_some())
        .await;
    let Some(AttachmentOutcome::Ready { id, name, bytes }) =
        desk.client.take_attachment_result(&entry.id)
    else {
        panic!("ready download expected");
    };
    assert_eq!((id.as_str(), name.as_str()), (entry.id.as_str(), "tcp.md"));
    assert_eq!(bytes, body);
    assert_eq!(
        entry.sha256,
        "fcf23b0959a71a7166205078dc322a1685cc3cf8dfede442286fc9569584228e"
    );
    drop(desk);
    drop(stream);
    hub.stop().await;
}
