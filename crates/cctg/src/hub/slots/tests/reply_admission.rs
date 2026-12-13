//! Real agent TCP, real actor and answer store; no Telegram network.
use super::*;
use crate::hub::{
    answers::{
        Store,
        pool::{Lane, Pool},
    },
    flood::BotKey,
    ingress,
};
use crate::wire::{self, EventId, Heartbeat, Secret};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

struct Hub {
    pool: Pool,
    addr: std::net::SocketAddr,
    auth: Secret,
    fake: Arc<Fake>,
    control: mpsc::UnboundedSender<Control>,
    hooks: mpsc::Sender<HookPost>,
    actor: JoinHandle<()>,
    server: JoinHandle<()>,
}
struct Peer(BufReader<TcpStream>, Option<u64>);

impl Hub {
    async fn new(dir: &TempDir) -> Self {
        let (fake, mut slots) = live_slots(dir, message_options());
        for (index, session) in [A, B].into_iter().enumerate() {
            slots.on_hook(&start(session, 10 + index as u32));
            slots
                .registry
                .topic_created(SlotId(index), Chat::GROUP, 100 + index as i64, "a", None);
            slots.registry.sessions.get_mut(session).unwrap().stream = None;
        }
        let pool = slots.stop_admission(Store::open(dir.path(), BotKey(1)).unwrap());
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let auth = Secret::parse(EventId::new().as_str()).unwrap();
        let (tx, rx) = mpsc::channel(16);
        let (hooks, incoming) = mpsc::channel(8);
        let (control, commands) = mpsc::unbounded_channel();
        let server = tokio::spawn(ingress::serve_reply_agents(
            listener,
            auth.clone(),
            tx,
            None,
            pool.clone(),
            Heartbeat {
                interval: Duration::from_millis(40),
                timeout: Duration::from_secs(10),
            },
        ));
        let actor = tokio::spawn(slots.run(rx, incoming, commands));
        Self {
            pool,
            addr,
            auth,
            fake,
            control,
            hooks,
            actor,
            server,
        }
    }
    async fn peer(&self, session: &str, modern: bool) -> Peer {
        let mut p = Peer(
            BufReader::new(TcpStream::connect(self.addr).await.unwrap()),
            None,
        );
        p.send(AgentMsg::Hello {
            secret: self.auth.clone(),
        })
        .await;
        let register = serde_json::json!({"v":1,"type":"register","session_id":session,"host":"box","cwd":CWD,"claude_pid":if session==A {10}else{11},"heartbeat":true,"verdict_ack":true,"reply_permits":modern});
        p.0.get_mut()
            .write_all(format!("{register}\n").as_bytes())
            .await
            .unwrap();
        let HubMsg::Registered { reply_permits, .. } = p.recv().await else {
            panic!("registration")
        };
        assert_eq!(reply_permits.is_some(), modern);
        p.1 = reply_permits;
        p
    }
    async fn wait(&self, predicate: impl Fn(&[Op]) -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !predicate(&self.fake.ops()) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    async fn empty(&self) {
        tokio::time::timeout(Duration::from_secs(4), async {
            while self.pool.usage() != (0, 0) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    async fn stop(self) {
        self.server.abort();
        let _ = self.server.await;
        self.control.send(Control::Stop).unwrap();
        self.actor.await.unwrap();
    }
}
impl Peer {
    async fn send(&mut self, msg: AgentMsg) {
        self.0
            .get_mut()
            .write_all(&wire::encode(&msg))
            .await
            .unwrap();
    }
    async fn recv(&mut self) -> HubMsg {
        let mut line = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(4),
            wire::read_line(&mut self.0, &mut line),
        )
        .await
        .unwrap()
        .unwrap();
        wire::decode(&line).unwrap()
    }
    async fn next(&mut self) -> HubMsg {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match self.recv().await {
                    HubMsg::Ping => self.send(AgentMsg::Ping).await,
                    other => return other,
                }
            }
        })
        .await
        .expect("non-heartbeat frame")
    }
    async fn ask(&mut self, id: u64, bytes: usize) {
        self.send(AgentMsg::ReserveReply {
            link: self.1.unwrap(),
            id,
            bytes,
        })
        .await;
    }
    async fn grant(&mut self, id: u64, bytes: usize) -> u64 {
        self.ask(id, bytes).await;
        let HubMsg::ReplyPermit { id: got, permit } = self.next().await else {
            panic!("no grant")
        };
        assert_eq!(got, id);
        permit
    }
    async fn body(&mut self, id: u64, permit: u64, text: &str, accepted: bool) {
        self.send(AgentMsg::SubmitReply {
            link: self.1.unwrap(),
            id,
            permit,
            text: text.into(),
        })
        .await;
        assert_eq!(self.next().await, HubMsg::ReplyResult { id, accepted });
    }
    async fn prompt(&mut self) {
        let AgentEvent::Message { msg, .. } = permission(0, "abcde", "synthetic") else {
            unreachable!()
        };
        self.send(msg).await;
    }
}

#[tokio::test]
async fn reply_admission_busy_does_not_stop_ack_heartbeat_or_other_session() {
    let dir = TempDir::new("reply-busy");
    let h = Hub::new(&dir).await;
    let mut a = h.peer(A, true).await;
    let mut b = h.peer(B, true).await;
    a.prompt().await;
    h.wait(|ops| prompts(ops).len() == 1).await;
    let (_, _, mid) = prompts(&h.fake.ops()).remove(0);
    h.control
        .send(press("choose", Some(mid), "deny:abcde"))
        .unwrap();
    let HubMsg::PermissionVerdict {
        verdict_id: Some(verdict_id),
        ..
    } = a.next().await
    else {
        panic!("verdict")
    };
    let mut held = Vec::new();
    while let Ok(l) = h.pool.charge(Lane::Admission, 0) {
        held.push(l);
    }
    let full = h.pool.usage();
    a.ask(1, 8).await;
    a.send(AgentMsg::PermissionAck { verdict_id }).await;
    a.send(AgentMsg::Ping).await;
    a.send(AgentMsg::PermissionAck { verdict_id }).await;
    assert_eq!(
        a.next().await,
        HubMsg::ReplyResult {
            id: 1,
            accepted: false
        }
    );
    b.prompt().await;
    h.wait(|ops| prompts(ops).len() == 2 && edits_of(ops, mid).len() == 1)
        .await;
    assert_eq!(a.recv().await, HubMsg::Ping);
    a.send(AgentMsg::Ping).await;
    assert_eq!(h.pool.usage(), full);
    drop(held);
    let grant = a.grant(2, 8).await;
    assert_eq!(h.pool.usage().0, 1);
    a.body(2, grant, "one copy", true).await;
    a.body(2, grant, "one copy", false).await;
    h.empty().await;
    assert_eq!(h.fake.ops().iter().filter(|op| matches!(op,Op::Send{text,thread_id:Some(100),notify:false,..} if text=="one copy")).count(),1);
    assert_eq!(edits_of(&h.fake.ops(), mid).len(), 1);
    h.stop().await;
}

#[tokio::test]
async fn reply_admission_lost_oversized_and_stale_grants_return_capacity() {
    let dir = TempDir::new("reply-release");
    let h = Hub::new(&dir).await;
    let mut a = h.peer(A, true).await;
    let first = a.grant(1, 1).await;
    a.body(1, first, "é", false).await;
    h.empty().await;
    let lost = a.grant(2, 10).await;
    drop(a);
    h.empty().await;
    let mut a = h.peer(A, true).await;
    a.body(2, lost, "no", false).await;
    let stale = a.grant(3, 10).await;
    h.hooks.send(end(A, 10)).await.unwrap();
    h.empty().await;
    a.body(3, stale, "no", false).await;
    assert!(
        !h.fake
            .ops()
            .iter()
            .any(|op| matches!(op,Op::Send{text,..} if text=="no" || text=="é"))
    );
    h.stop().await;
}

#[tokio::test]
async fn reply_admission_legacy_overload_closes_link_and_verdict_replays() {
    let dir = TempDir::new("reply-old");
    let h = Hub::new(&dir).await;
    let mut old = h.peer(A, false).await;
    old.prompt().await;
    h.wait(|ops| !prompts(ops).is_empty()).await;
    let (_, _, mid) = prompts(&h.fake.ops()).remove(0);
    h.control
        .send(press("choose", Some(mid), "deny:abcde"))
        .unwrap();
    let verdict = old.next().await;
    let mut held = Vec::new();
    while let Ok(l) = h.pool.charge(Lane::Admission, 0) {
        held.push(l);
    }
    old.send(AgentMsg::Reply {
        text: "rejected".into(),
    })
    .await;
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut line = Vec::new();
        while wire::read_line(&mut old.0, &mut line).await.is_ok() {
            line.clear();
        }
    })
    .await
    .unwrap();
    let mut back = h.peer(A, false).await;
    assert_eq!(back.next().await, verdict);
    let HubMsg::PermissionVerdict {
        verdict_id: Some(verdict_id),
        ..
    } = verdict
    else {
        panic!("verdict")
    };
    back.send(AgentMsg::PermissionAck { verdict_id }).await;
    h.wait(|ops| edits_of(ops, mid).len() == 1).await;
    drop(held);
    back.send(AgentMsg::Reply {
        text: "legacy".into(),
    })
    .await;
    h.wait(|ops| {
        ops.iter()
            .any(|op| matches!(op,Op::Send{text,..} if text=="legacy"))
    })
    .await;
    h.empty().await;
    assert!(
        !h.fake
            .ops()
            .iter()
            .any(|op| matches!(op,Op::Send{text,..} if text=="rejected"))
    );
    h.stop().await;
}

#[tokio::test]
async fn reply_admission_expires_idle_grant_without_another_request() {
    let dir = TempDir::new("reply-expiry");
    let h = Hub::new(&dir).await;
    let mut a = h.peer(A, true).await;
    let grant = a.grant(1, 8).await;
    assert_eq!(h.pool.usage().0, 1);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(6)).await;
    tokio::time::resume();
    h.empty().await;
    a.body(1, grant, "expired", false).await;
    h.stop().await;
}
