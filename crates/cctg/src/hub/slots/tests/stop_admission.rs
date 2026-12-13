//! Real HTTP ingress, actor and journal, synthetic Telegram transport.
use super::*;
use crate::hub::{
    answers::{self, Store, pool::Lane},
    flood::BotKey,
    ingress,
};
use crate::wire::{EventId, HOOK_PATH, Secret};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

struct Hub {
    pool: answers::pool::Pool,
    fake: Arc<Fake>,
    addr: std::net::SocketAddr,
    auth: EventId,
    control: mpsc::UnboundedSender<Control>,
    actor: JoinHandle<()>,
    server: JoinHandle<()>,
}

impl Hub {
    async fn new(dir: &TempDir, stalled: bool) -> Self {
        Self::with_queue(dir, stalled, 0).await
    }

    async fn with_queue(dir: &TempDir, stalled: bool, queued: usize) -> Self {
        let (mut fake, mut slots) = live_slots(dir, Options::default());
        slots.queued_messages = queued;
        slots.on_hook(&start(A, 10));
        slots
            .registry
            .topic_created(SlotId(0), Chat::GROUP, 100, "a", None);
        slots.registry.sessions.get_mut(A).unwrap().stream = None;
        let place = slots.registry.place(SlotId(0)).unwrap();
        let book = slots.origins.entry(A.to_owned()).or_default();
        book.hand(AnswerOrigin { place, id: 71 });
        book.observe(
            1,
            &[crate::wire::StreamItem::Channel {
                private: false,
                message_id: 71,
                thread_id: place.thread,
                prompt_id: Some("turn".into()),
            }],
        );
        if stalled {
            let transport = Arc::new(Fake {
                stall_sends: true,
                ..Default::default()
            });
            let (scheduler, outbox) = Scheduler::new(transport.clone(), GROUP_BUCKET);
            tokio::spawn(scheduler.run());
            let (dispatch, work) = mpsc::unbounded_channel();
            slots.dispatch = dispatch;
            tokio::spawn(dispatch_loop(outbox, work, slots.done_tx.clone()));
            fake = transport;
        }
        let pool = slots.stop_admission(Store::open(dir.path(), BotKey(1)).unwrap());
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let auth = EventId::new();
        let (hooks, incoming) = mpsc::channel(8);
        let (control, commands) = mpsc::unbounded_channel();
        let server = tokio::spawn(ingress::serve_admitted(
            listener,
            Secret::parse(auth.as_str()).unwrap(),
            hooks,
            pool.clone(),
            None,
        ));
        let actor = tokio::spawn(slots.run_admitted(mpsc::channel(1).1, incoming, commands));
        Self {
            pool,
            fake,
            addr,
            auth,
            control,
            actor,
            server,
        }
    }

    async fn send(&self, post: &HookPost) -> TcpStream {
        let body = serde_json::to_vec(post).unwrap();
        let header = format!(
            "POST {HOOK_PATH} HTTP/1.1\r\nHost: local\r\nAuthorization: Bearer {}\r\nContent-Length: {}\r\n\r\n",
            self.auth.as_str(),
            body.len()
        );
        let mut tcp = TcpStream::connect(self.addr).await.unwrap();
        tcp.write_all(header.as_bytes()).await.unwrap();
        tcp.write_all(&body).await.unwrap();
        tcp
    }

    async fn status(&self, post: &HookPost) -> u16 {
        let mut tcp = self.send(post).await;
        let mut reply = String::new();
        tokio::time::timeout(WAIT, tcp.read_to_string(&mut reply))
            .await
            .unwrap()
            .unwrap();
        reply
            .split_ascii_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap()
    }

    fn answers(&self) -> Vec<Option<AnswerOrigin>> {
        self.fake
            .ops
            .lock()
            .unwrap()
            .iter()
            .filter_map(|op| match op {
                Op::Send { origin, text, .. } if text == "synthetic answer" => Some(*origin),
                _ => None,
            })
            .collect()
    }

    async fn sent(&self) {
        tokio::time::timeout(WAIT, async {
            while self.answers().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    async fn shutdown(self) {
        self.control.send(Control::Stop).unwrap();
        self.actor.await.unwrap();
        self.server.abort();
    }
}

fn answer() -> HookPost {
    hook(
        A,
        HookEvent::Stop {
            last_assistant_message: Some("synthetic answer".into()),
            prompt_id: Some("turn".into()),
        },
    )
}

#[tokio::test]
async fn full_actor_queue_rejects_before_success_even_with_an_empty_store() {
    let dir = TempDir::new("stop-actor-full");
    let hub = Hub::with_queue(&dir, false, MAX_QUEUED_MESSAGES).await;
    let post = answer();
    assert_eq!(hub.status(&post).await, 503);
    assert_eq!(hub.status(&post).await, 503);
    assert!(hub.answers().is_empty());
    assert_eq!(hub.pool.usage(), (0, 0));
    hub.shutdown().await;
    let store = Store::open(dir.path(), BotKey(1)).unwrap();
    assert!(!store.contains(answers::Key::stop(&post.event_id)));
}

#[tokio::test]
async fn reserve_before_204_retry_after_full_and_writer_failure_preserves_origin() {
    let dir = TempDir::new("stop-retry");
    let hub = Hub::new(&dir, false).await;
    let post = answer();
    let mut held = Vec::new();
    while let Ok(lease) = hub.pool.charge(Lane::Admission, 0) {
        held.push(lease);
    }
    assert_eq!(hub.status(&post).await, 503);
    drop(held);
    let writing = dir.path().join("answers").join("writing");
    std::fs::create_dir(&writing).unwrap();
    assert_eq!(hub.status(&post).await, 503);
    assert!(hub.answers().is_empty());
    std::fs::remove_dir(writing).unwrap();
    assert_eq!(
        tokio::join!(hub.status(&post), hub.status(&post)),
        (204, 204)
    );
    hub.sent().await;
    tokio::time::timeout(WAIT, async {
        while hub.pool.usage().0 != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        hub.answers(),
        [Some(AnswerOrigin {
            place: Place::topic(Chat::GROUP, 100),
            id: 71
        })]
    );
    hub.shutdown().await;
    let store = Store::open(dir.path(), BotKey(1)).unwrap();
    assert!(store.contains(answers::Key::stop(&post.event_id)));
    assert_eq!(store.pending().count(), 0);
}

#[tokio::test]
async fn lost_http_response_then_restart_never_requeues_an_accepted_stop() {
    let dir = TempDir::new("stop-restart");
    let hub = Hub::new(&dir, true).await;
    let post = answer();
    drop(hub.send(&post).await);
    hub.sent().await;
    assert_eq!(hub.status(&post).await, 204);
    assert_eq!(hub.answers().len(), 1);
    hub.shutdown().await;
    let store = Store::open(dir.path(), BotKey(1)).unwrap();
    let pending = store.pending().next().unwrap();
    assert_eq!(pending.key, answers::Key::stop(&post.event_id));
    assert_eq!(pending.copies[0].state, answers::State::Unknown);
    assert_eq!(pending.copies[0].target.reply_to, Some(71));
    drop(store);
    let hub = Hub::new(&dir, false).await;
    assert_eq!(hub.status(&post).await, 204);
    assert!(hub.answers().is_empty());
    assert_eq!(hub.status(&answer()).await, 204);
    hub.sent().await;
    assert_eq!(hub.answers().len(), 1);
    hub.shutdown().await;
}
