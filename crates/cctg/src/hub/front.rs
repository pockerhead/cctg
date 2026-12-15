//! The frontend link (TASK-101): a desktop or browser client of a hub owner
//! that sees the fleet (`hub::fleet`, TASK-099) live.
//!
//! A frontend secret (TASK-097) opens it after the agent `hello` on the
//! agent listener (`ingress`); the frames are those of
//! [`cctg_front::proto`]. The link must `attach_frontend` within the same
//! handshake deadline as an agent's `register`; the hub checks then that
//! the record's person is an owner (`CCTG_ALLOWED_USER_IDS`). Owners change
//! only with a hub restart, which ends every link (TASK-097 Q3). Every
//! viewer is [`Viewer::Owner`] for now.
//!
//! After `attached` comes a `snapshot` (with every enrolled record, as the
//! owner's devices tab shows them), the replay of the missed events, or a
//! `resync` and a `snapshot`; then the live events, `devices` on every
//! enrollment and revoke, and the heartbeat ([`Heartbeat`], 30/90 s like
//! agents). Revoking the frontend's record ends its link at once. None of
//! it goes through the Telegram `Scheduler` and none of it waits for
//! Telegram.
//!
//! Transcript (TASK-102, capability `items`, contract in
//! [`cctg_front::proto`]): `read_items` asks the slots actor for one page
//! (equal reads of several windows are one agent read there); `watch` keeps a
//! cursor of the link's own (never Telegram's) per session, applies the
//! pulse's live pages of watched sessions to it ([`items::apply`]) and reads
//! the holes from that cursor. A reset of the log or a replaced watch starts
//! a new epoch, so a catch-up asked before it changes nothing. Limits: at most
//! [`MAX_LINK_READS`] reads in flight per link (`items_failed{busy}`), at most
//! [`MAX_WATCHES`] watches (`watch_ended{too_many}`); a link that lags the live
//! pages catches every watch up. The hub never watches again by itself after
//! `watch_ended` (Resolved Q5).
//!
//! Actions (TASK-107, capability `actions`): `submit`, `decide` and `answer`
//! go to the slots actor as [`ActionAsk`]s; it dedups by (record id, op) and
//! answers each with `action_ack`. The link checks id shapes and text size
//! (`error{malformed}`), re-checks the record is active before forwarding,
//! and answers `unknown` when the hub does not take the ask. The cap
//! advertises the plane; it does not gate it.
//!
//! Nothing here logs names, secrets, codes or frame texts: log lines carry
//! the connection number, the peer, fixed text and a snapshot's size; never
//! items, request numbers or whole session ids.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cctg_front::proto::{
    self, ActionOutcome, AttachmentFailure, Bye, CAP_ACTIONS, CAP_ATTACHMENTS, CAP_DEVICES,
    CAP_ECHO, CAP_FILES, CAP_FLEET, CAP_INTERRUPT, CAP_ITEMS, CAP_LIMIT_WINDOWS, CAP_PULSE,
    DeviceView, ErrorCode, FrameError, FrontMsg, HubFrontMsg, MAX_DOWN, MAX_FRONT_FILE, MAX_UP,
    ReadError, RefusalKind,
};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncWrite, AsyncWriteExt, BufReader, ReadHalf};
use tokio::sync::broadcast::error::RecvError as LiveError;
use tokio::sync::oneshot::error::RecvError;
use tokio::sync::{Semaphore, broadcast, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tracing::{debug, info, warn};

use super::chat::PrivateChat;
use super::config::Allowlist;
use super::devices::{Devices, Who};
use super::fleet::{Attached, Feed, FeedItem, FeedStart, FleetAsk, Viewer, parse_key};
use super::ingress::WRITE_TIMEOUT;
use super::items::{
    self, Applied, ItemCounters, ItemsAsk, ItemsReply, LivePage, MAX_LINK_READS, MAX_WATCHES,
    Watch, Watches,
};
use super::people::NO_NAME;
use super::slots::{
    Action, ActionAsk, AttachmentAsk, AttachmentsFeed, DeliveryFeed, MAX_SUBMIT_TEXT, UnreadAsk,
    UnreadFeed,
};
use super::updates::Routed;
use crate::fleet::{Cursor, Snapshot};
use crate::tls::Stream;
use crate::wire::{self, Beat, Heartbeat, Liveness, WireError};

/// Frontend links at a time, over TCP and WebSocket together (TASK-101 Q7).
pub const MAX_FRONT_LINKS: usize = 64;

/// Concurrent file-upload assemblies of the whole hub (TASK-112).
const MAX_UPLOADS: usize = 2;
/// Longest caption of a frontend file (TASK-112), raw bytes.
const MAX_CAPTION: usize = 4 << 10;
const UPLOAD_INVALID_NOTICE: &str = "Файл не принят: проверьте имя и размер.";
const UPLOAD_TOO_BIG_NOTICE: &str = "Файл больше 50 МиБ: такой через клиент не отправить.";
const UPLOAD_BUSY_NOTICE: &str = "Другая загрузка ещё идёт, попробуйте через минуту.";
const UPLOAD_BROKEN_NOTICE: &str = "Загрузка файла сорвалась, отправьте его ещё раз.";
const UPLOAD_GONE_NOTICE: &str = "Загрузка этого файла уже закрыта.";
/// An assembly with no chunk for this long is aborted (TASK-112).
const UPLOAD_IDLE: Duration = Duration::from_secs(120);
/// Longest life of one assembly (TASK-112).
const UPLOAD_FOR: Duration = Duration::from_secs(15 * 60);

/// One of the hub's [`MAX_UPLOADS`] assembly slots (TASK-112): held by the
/// link's upload, then by the action and the fetch job; dropped on any
/// completion, which frees the slot.
#[derive(Debug)]
pub struct UploadPermit(Arc<AtomicUsize>);

impl UploadPermit {
    fn take(uploads: &Arc<AtomicUsize>) -> Option<Self> {
        let taken = uploads.fetch_add(1, Ordering::Relaxed);
        if taken >= MAX_UPLOADS {
            uploads.fetch_sub(1, Ordering::Relaxed);
            return None;
        }
        Some(Self(uploads.clone()))
    }
}

#[cfg(test)]
impl UploadPermit {
    /// A permit outside the budget, for the slots actor's tests.
    pub(crate) fn for_tests() -> Self {
        Self(Arc::new(AtomicUsize::new(0)))
    }
}

impl Drop for UploadPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A snapshot over [`MAX_DOWN`] was logged at warn.
static TOO_LARGE_TOLD: AtomicBool = AtomicBool::new(false);

/// What a frontend link needs of the hub.
#[derive(Clone)]
pub struct Front {
    /// Attaches to the fleet events (`Slots::fleet_asks`).
    pub fleet: mpsc::Sender<FleetAsk>,
    pub devices: Devices,
    pub allowlist: Allowlist,
    pub names: Names,
    /// Frontend links attached now.
    pub links: Arc<AtomicUsize>,
    /// [`MAX_FRONT_LINKS`] places.
    pub cap: Arc<Semaphore>,
    pub heartbeat: Heartbeat,
    /// TASK-102: item pages (`Slots::item_asks`).
    pub items: mpsc::Sender<ItemsAsk>,
    /// Personal replacements; absent on fleet-only responders.
    pub unread: Option<mpsc::Sender<UnreadAsk>>,
    /// TASK-107: frontend actions (`Slots::action_asks`).
    pub actions: mpsc::Sender<ActionAsk>,
    /// TASK-128: private attachments (`Slots::attachment_asks`), when the
    /// hub's temporary store is available. Absent disables only this plane.
    pub attachments: Option<mpsc::Sender<AttachmentAsk>>,
    /// Concurrent file-upload assemblies now (TASK-112); at most
    /// [`MAX_UPLOADS`], ~2x50 MiB plus one in-flight chunk.
    pub uploads: Arc<AtomicUsize>,
    /// The sessions the links watch (`Slots::watches`).
    pub watches: Watches,
    /// The pulse pages of watched sessions (`Slots::live_pages`).
    pub live: broadcast::Sender<Arc<LivePage>>,
    pub counters: ItemCounters,
}

/// The owners' Telegram display names, as their last message or button
/// press showed them: the display name of their frontend links. `Debug`
/// prints only the count.
#[derive(Clone, Default)]
pub struct Names(Arc<Mutex<HashMap<PrivateChat, String>>>);

impl std::fmt::Debug for Names {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.0.lock().unwrap_or_else(PoisonError::into_inner).len();
        write!(f, "Names({count})")
    }
}

impl Names {
    /// `who` is called `name` now; `None` or blank keeps what was known.
    pub fn note(&self, who: PrivateChat, name: Option<&str>) {
        let Some(name) = name.map(str::trim).filter(|name| !name.is_empty()) else {
            return;
        };
        let mut names = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if names.get(&who).map(String::as_str) != Some(name) {
            names.insert(who, name.to_owned());
        }
    }

    pub fn get(&self, who: PrivateChat) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&who)
            .cloned()
    }
}

/// Notes the display name of an owner's message or button press. Never logs.
pub fn note_name(names: &Names, allowlist: &Allowlist, routed: &Routed) {
    let (sender, name) = match routed {
        Routed::Input(input) => (input.sender, input.display_name.as_deref()),
        Routed::Callback(input) => (input.sender, input.display_name.as_deref()),
        _ => return,
    };
    if allowlist.is_owner(sender.expose()) {
        names.note(sender, name);
    }
}

/// What the reader of a link hands on.
#[derive(Debug, PartialEq, Eq)]
pub enum Up {
    Frame(Vec<u8>),
    /// A WebSocket binary message.
    Binary,
    /// A frame over [`MAX_UP`]; the reader stopped.
    TooLong,
    /// The link ended; the reader stopped.
    Closed,
}

/// The writing half of a link.
pub enum Out {
    /// Newline-ended frames: the TLS link of the agent listener.
    Tcp(Box<dyn AsyncWrite + Send + Unpin>),
    /// One text message per frame: the WebSocket listener (`frontws`).
    Ws(SplitSink<WebSocketStream<Stream>, Message>),
}

impl Out {
    pub(super) async fn send(&mut self, mut frame: Vec<u8>) -> io::Result<()> {
        match self {
            Self::Tcp(write) => {
                frame.push(b'\n');
                write.write_all(&frame).await?;
                write.flush().await
            }
            Self::Ws(sink) => {
                // `proto::encode` writes JSON: always UTF-8.
                let text = String::from_utf8(frame).map_err(io::Error::other)?;
                sink.send(Message::text(text))
                    .await
                    .map_err(io::Error::other)
            }
        }
    }

    pub(super) async fn close(&mut self) {
        match self {
            Self::Tcp(write) => {
                let _ = tokio::time::timeout(WRITE_TIMEOUT, write.shutdown()).await;
            }
            Self::Ws(sink) => {
                let _ = tokio::time::timeout(WRITE_TIMEOUT, sink.close()).await;
            }
        }
    }
}

/// Reads newline-ended frames of the agent listener's link, each at most
/// [`MAX_UP`] bytes with its newline.
pub(super) async fn read_front_lines(
    mut reader: BufReader<ReadHalf<Stream>>,
    tx: mpsc::Sender<Up>,
) {
    let mut line = Vec::new();
    loop {
        let up = match wire::read_line_max(&mut reader, &mut line, MAX_UP).await {
            Ok(()) => Up::Frame(std::mem::take(&mut line)),
            Err(WireError::TooLong) => Up::TooLong,
            Err(_) => Up::Closed,
        };
        let last = !matches!(up, Up::Frame(_));
        if tx.send(up).await.is_err() || last {
            return;
        }
    }
}

/// Reads the messages of a WebSocket link: a text message is a frame, a
/// binary one is answered `error{malformed}`; one over [`MAX_UP`] (the
/// listener's limit) ends the link.
pub(super) async fn read_ws(
    mut stream: SplitStream<WebSocketStream<Stream>>,
    tx: mpsc::Sender<Up>,
) {
    loop {
        let up = match stream.next().await {
            Some(Ok(Message::Text(text))) => Up::Frame(text.as_bytes().to_vec()),
            Some(Ok(Message::Binary(_))) => Up::Binary,
            Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => continue,
            Some(Err(WsError::Capacity(_))) => Up::TooLong,
            Some(Ok(Message::Close(_)) | Err(_)) | None => Up::Closed,
        };
        let last = matches!(up, Up::TooLong | Up::Closed);
        if tx.send(up).await.is_err() || last {
            return;
        }
    }
}

/// Counts an attached link while it lives.
struct LinkGuard(Arc<AtomicUsize>);

impl LinkGuard {
    fn new(links: &Arc<AtomicUsize>) -> Self {
        links.fetch_add(1, Ordering::Relaxed);
        Self(Arc::clone(links))
    }
}

impl Drop for LinkGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The write side of a link and when it last read and wrote.
struct Link {
    conn: u64,
    out: Out,
    liveness: Liveness,
    /// The client announced [`CAP_LIMIT_WINDOWS`]: window-tagged cache
    /// limits go as they are; otherwise they are stripped at encode
    /// (TASK-112, the pre-TASK-112 view).
    tagged_limits: bool,
    /// The client announced [`CAP_FILES`]: uploads are accepted and
    /// `file_progress` goes out (TASK-112).
    accepts_files: bool,
    unread: Option<UnreadFeed>,
    delivery: Option<DeliveryFeed>,
    delivery_revision: u64,
    /// The link's one open upload (TASK-112).
    upload: Option<Upload>,
    /// The client announced [`CAP_ATTACHMENTS`] and the hub has the store.
    accepts_attachments: bool,
    attachments: Option<LinkAttachments>,
}

/// The link's one selected-session attachment subscription (TASK-128).
struct LinkAttachments {
    feed: AttachmentsFeed,
    req: u64,
    session: String,
}

/// One read block expected on a link (at most one at a time).
struct PendingAttachmentRead {
    req: u64,
    watch_req: u64,
    session: String,
    id: String,
    offset: u64,
}

/// An upload being assembled on the link (TASK-112). Dropping it (a broken
/// link included) frees its budget slot.
struct Upload {
    op: u64,
    session: String,
    name: String,
    text: String,
    assembly: crate::files::Assembly,
    last_chunk: tokio::time::Instant,
    started: tokio::time::Instant,
    _permit: UploadPermit,
}

/// Clears the cache-derived limit fields of every [`MetricsView`] in a hub
/// frame: exactly the view a client without [`CAP_LIMIT_WINDOWS`] had
/// before TASK-112 (the hub-side projection of TASK-110 A1). Wire-only
/// policy: the shared projection and the event ring keep the tagged values.
fn strip_untagged_limits(msg: &mut HubFrontMsg) {
    fn strip(metrics: &mut Option<crate::fleet::MetricsView>) {
        if let Some(metrics) = metrics
            && (metrics.seven_day_window.is_some() || metrics.limits_stale.is_some())
        {
            metrics.five_hour = None;
            metrics.seven_day = None;
            metrics.seven_day_window = None;
            metrics.limits_stale = None;
        }
    }
    match msg {
        HubFrontMsg::Snapshot { snapshot, .. } => {
            for session in &mut snapshot.sessions {
                strip(&mut session.metrics);
            }
        }
        HubFrontMsg::Event {
            event: crate::fleet::Event::SessionUpsert(session),
            ..
        } => strip(&mut session.metrics),
        _ => {}
    }
}

/// Whether a hub frame carries cache-derived (window-tagged) limits at all;
/// a legacy link pays the strip clone only then.
fn has_tagged_limits(msg: &HubFrontMsg) -> bool {
    fn tagged(metrics: &Option<crate::fleet::MetricsView>) -> bool {
        metrics
            .as_ref()
            .is_some_and(|m| m.seven_day_window.is_some() || m.limits_stale.is_some())
    }
    match msg {
        HubFrontMsg::Snapshot { snapshot, .. } => {
            snapshot.sessions.iter().any(|s| tagged(&s.metrics))
        }
        HubFrontMsg::Event {
            event: crate::fleet::Event::SessionUpsert(session),
            ..
        } => tagged(&session.metrics),
        _ => false,
    }
}

/// The immediate answer of a `file_start` (TASK-112): a refusal, or the
/// first `file_progress` plus, for an empty file, the ready action.
enum UploadStart {
    Answer(HubFrontMsg),
    Ready(HubFrontMsg, Action),
}

/// What a `file_chunk` gave (TASK-112).
enum ChunkStep {
    /// The upload is broken (or unknown): its one final ack.
    Broken(HubFrontMsg),
    /// The next chunk may come.
    More(HubFrontMsg),
    /// The file is complete: its one final ack comes from the action.
    Ready(Box<Action>),
}

fn upload_refused(op: u64, kind: RefusalKind, notice: &str) -> HubFrontMsg {
    HubFrontMsg::ActionAck {
        op,
        outcome: ActionOutcome::Refused {
            kind,
            notice: notice.to_owned(),
        },
    }
}

/// Validates a `file_start` and opens the link's one upload (TASK-112).
/// The whole frame is already under `MAX_UP` (the transport drops a longer
/// line), so the escaped name and caption were checked whole.
fn start_upload(
    front: &Front,
    link: &mut Link,
    op: u64,
    session: String,
    name: String,
    size: u64,
    text: String,
) -> UploadStart {
    if !items::plain_session_id(&session)
        || name.trim().is_empty()
        || name.len() > crate::files::MAX_NAME
        || text.len() > MAX_CAPTION
    {
        return UploadStart::Answer(upload_refused(
            op,
            RefusalKind::Invalid,
            UPLOAD_INVALID_NOTICE,
        ));
    }
    if size > MAX_FRONT_FILE {
        return UploadStart::Answer(upload_refused(
            op,
            RefusalKind::Invalid,
            UPLOAD_TOO_BIG_NOTICE,
        ));
    }
    if link.upload.is_some() {
        return UploadStart::Answer(upload_refused(op, RefusalKind::Busy, UPLOAD_BUSY_NOTICE));
    }
    let Some(permit) = UploadPermit::take(&front.uploads) else {
        return UploadStart::Answer(upload_refused(op, RefusalKind::Busy, UPLOAD_BUSY_NOTICE));
    };
    let assembly = crate::files::Assembly::new(size);
    let complete = assembly.is_complete();
    link.upload = Some(Upload {
        op,
        session: session.clone(),
        name: name.clone(),
        text: text.clone(),
        assembly,
        last_chunk: tokio::time::Instant::now(),
        started: tokio::time::Instant::now(),
        _permit: permit,
    });
    if complete {
        // An empty file is legal: done without a single chunk.
        let upload = link.upload.take().expect("just set");
        return UploadStart::Ready(
            HubFrontMsg::FileProgress { op, next_offset: 0 },
            finish_upload(upload),
        );
    }
    UploadStart::Answer(HubFrontMsg::FileProgress { op, next_offset: 0 })
}

/// A `file_chunk` into the link's open upload (TASK-112): continuity and
/// encoding are checked; anything wrong aborts the upload with its one
/// final refusal.
fn push_chunk(link: &mut Link, op: u64, offset: u64, data: &str) -> ChunkStep {
    let Some(upload) = &mut link.upload else {
        return ChunkStep::Broken(upload_refused(op, RefusalKind::Invalid, UPLOAD_GONE_NOTICE));
    };
    if upload.op != op {
        // A chunk of another op than the open upload's is a client bug;
        // the open upload stays (its own chunks may still come).
        return ChunkStep::Broken(upload_refused(op, RefusalKind::Invalid, UPLOAD_GONE_NOTICE));
    }
    let Some(piece) = proto::file_chunk_bytes(data) else {
        let upload = link.upload.take().expect("checked above");
        return ChunkStep::Broken(upload_refused(
            upload.op,
            RefusalKind::Invalid,
            UPLOAD_BROKEN_NOTICE,
        ));
    };
    let piece_len = piece.len() as u64;
    let chunk = crate::wire::FileChunk {
        transfer_id: 0,
        offset,
        data: data.to_owned(),
    };
    // `Assembly::push` checks the continuity (`offset` must be exactly
    // where the last chunk ended) and the overflow of the announced size.
    match upload.assembly.push(&chunk) {
        Err(_) => {
            let upload = link.upload.take().expect("checked above");
            ChunkStep::Broken(upload_refused(
                upload.op,
                RefusalKind::Invalid,
                UPLOAD_BROKEN_NOTICE,
            ))
        }
        Ok(true) => {
            let upload = link.upload.take().expect("checked above");
            ChunkStep::Ready(Box::new(finish_upload(upload)))
        }
        Ok(false) => {
            upload.last_chunk = tokio::time::Instant::now();
            ChunkStep::More(HubFrontMsg::FileProgress {
                op,
                next_offset: offset + piece_len,
            })
        }
    }
}

/// The finished assembly as the action for the slots actor (TASK-112): the
/// full digest and the caption dedup a repeated op, the permit rides to
/// the fetch job.
fn finish_upload(upload: Upload) -> Action {
    let bytes = upload.assembly.into_bytes();
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &bytes);
    Action::File {
        session: upload.session,
        name: upload.name,
        size: bytes.len() as u64,
        digest: hex(digest.as_ref()),
        bytes,
        text: upload.text,
        permit: upload._permit,
    }
}

/// lowercase hex of `bytes`.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Aborts the link's upload when it idled or lived too long (TASK-112);
/// the refusal to push to `out`.
fn expire_upload(link: &mut Link) -> Option<HubFrontMsg> {
    let upload = link.upload.as_ref()?;
    let now = tokio::time::Instant::now();
    if now - upload.last_chunk <= UPLOAD_IDLE && now - upload.started <= UPLOAD_FOR {
        return None;
    }
    let upload = link.upload.take().expect("checked above");
    Some(upload_refused(
        upload.op,
        RefusalKind::Failed,
        UPLOAD_BROKEN_NOTICE,
    ))
}

impl Link {
    /// `false`: the write failed or took longer than [`WRITE_TIMEOUT`]; the
    /// link is over.
    async fn send_bytes(&mut self, frame: Vec<u8>) -> bool {
        let sent = matches!(
            tokio::time::timeout(WRITE_TIMEOUT, self.out.send(frame)).await,
            Ok(Ok(()))
        );
        if sent {
            self.liveness.said();
        }
        sent
    }

    async fn send(&mut self, msg: &HubFrontMsg) -> bool {
        if !self.tagged_limits && has_tagged_limits(msg) {
            let mut stripped = msg.clone();
            strip_untagged_limits(&mut stripped);
            return self.send_bytes(proto::encode(&stripped)).await;
        }
        let frame = proto::encode(msg);
        if matches!(
            msg,
            HubFrontMsg::Unread { .. }
                | HubFrontMsg::TelegramDelivery { .. }
                | HubFrontMsg::Attachments { .. }
        ) && frame.len() > MAX_DOWN
        {
            // A partial replacement would silently clear omitted topics.
            self.bye(Bye::TooLarge).await;
            return false;
        }
        self.send_bytes(frame).await
    }

    async fn send_delivery(&mut self, front: &Front, who: &Who) -> bool {
        let Some(feed) = &mut self.delivery else {
            return true;
        };
        let projection = feed.borrow_and_update().clone();
        if let Some(reason) = access_denied(front, who) {
            self.bye(reason).await;
            return false;
        }
        self.delivery_revision += 1;
        self.send(&projection.frame(self.delivery_revision)).await
    }

    async fn send_attachments(&mut self, front: &Front, who: &Who) -> bool {
        let Some(atts) = &mut self.attachments else {
            return true;
        };
        let msg = atts.feed.borrow_and_update().clone();
        if let Some(reason) = access_denied(front, who) {
            self.bye(reason).await;
            return false;
        }
        self.send(&msg).await
    }

    async fn send_unread(&mut self, front: &Front, who: &Who) -> bool {
        let Some(feed) = &mut self.unread else {
            return true;
        };
        let msg = feed.borrow_and_update().clone();
        if let Some(reason) = access_denied(front, who) {
            self.bye(reason).await;
            return false;
        }
        self.send(&msg).await
    }

    async fn error(&mut self, code: ErrorCode, about: Option<String>) -> bool {
        self.send(&HubFrontMsg::Error { code, about }).await
    }

    async fn bye(&mut self, reason: Bye) {
        self.send_bytes(proto::encode(&HubFrontMsg::Bye { reason }))
            .await;
    }

    /// `false`: the link is over (a write failed, or the snapshot is over
    /// [`MAX_DOWN`] and `bye{too_large}` went out).
    async fn snapshot(&mut self, snapshot: Snapshot, devices: &Devices) -> bool {
        let mut msg = HubFrontMsg::Snapshot {
            snapshot,
            devices: device_views(devices),
        };
        if !self.tagged_limits {
            strip_untagged_limits(&mut msg);
        }
        let frame = proto::encode(&msg);
        let bytes = frame.len();
        if bytes > MAX_DOWN {
            // Once per hub run (TASK-101 Q10): a client that comes back in a
            // loop must not fill the log; later ones are debug.
            if TOO_LARGE_TOLD.swap(true, Ordering::Relaxed) {
                debug!(
                    conn = self.conn,
                    bytes, "fleet snapshot over the frame limit"
                );
            } else {
                warn!(
                    conn = self.conn,
                    bytes, "fleet snapshot over the frame limit"
                );
            }
            self.bye(Bye::TooLarge).await;
            return false;
        }
        if !self.send_bytes(frame).await {
            return false;
        }
        info!(conn = self.conn, bytes, "fleet snapshot sent");
        true
    }

    /// Where a feed starts, as frames.
    async fn start(&mut self, start: FeedStart, devices: &Devices) -> bool {
        match start {
            FeedStart::Snapshot(snapshot) => self.snapshot(snapshot, devices).await,
            FeedStart::Replay(events) => {
                for (seq, event) in events {
                    if !self.send(&HubFrontMsg::Event { seq, event }).await {
                        return false;
                    }
                }
                true
            }
            FeedStart::Resync(reason, snapshot) => {
                self.send(&HubFrontMsg::Resync { reason }).await
                    && self.snapshot(snapshot, devices).await
            }
        }
    }
}

fn access_denied(front: &Front, who: &Who) -> Option<Bye> {
    if !front.devices.is_active(who) {
        return Some(Bye::Revoked);
    }
    match who {
        Who::Frontend { owner, .. } if front.allowlist.is_owner(owner.expose()) => None,
        _ => Some(Bye::NotOwner),
    }
}

async fn subscribe<T>(
    tx: &mpsc::Sender<UnreadAsk>,
    make: impl FnOnce(oneshot::Sender<T>) -> UnreadAsk,
) -> Option<T> {
    let (reply, rx) = oneshot::channel();
    tokio::time::timeout(WRITE_TIMEOUT, async {
        tx.send(make(reply)).await.ok()?;
        rx.await.ok()
    })
    .await
    .ok()?
}

async fn feed_changed<T>(feed: &mut Option<watch::Receiver<T>>) -> bool {
    match feed {
        Some(rx) => rx.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

/// Asks the slots actor for a feed after `since`; `None`: the hub stops.
async fn attach(front: &Front, since: Option<Cursor>) -> Option<Attached> {
    let (reply, rx) = oneshot::channel();
    tokio::time::timeout(WRITE_TIMEOUT, front.fleet.send(FleetAsk { since, reply }))
        .await
        .ok()?
        .ok()?;
    rx.await.ok()
}

/// One frontend link after its `hello`, until it ends. `deadline` is the
/// handshake's: `attach_frontend` must come before it. The caller holds the
/// link's place among [`MAX_FRONT_LINKS`].
pub async fn run_link(
    conn: u64,
    peer: SocketAddr,
    who: Who,
    deadline: tokio::time::Instant,
    mut up: mpsc::Receiver<Up>,
    out: Out,
    front: Front,
) {
    let Who::Frontend { id, owner } = &who else {
        return;
    };
    // Before the check below: a revoke right after it is still seen.
    let mut changes = front.devices.subscribe();
    // Before the fleet ask: no live page after the attach is missed.
    let live = front.live.subscribe();
    // Before the fleet ask: the actor that wakes on it sees the link.
    let _links = LinkGuard::new(&front.links);
    let mut link = Link {
        conn,
        out,
        liveness: Liveness::new(Some(front.heartbeat)),
        tagged_limits: false,
        accepts_files: false,
        unread: None,
        delivery: None,
        delivery_revision: 0,
        upload: None,
        accepts_attachments: false,
        attachments: None,
    };
    let (since, wants_unread, wants_delivery, _wants_attachments) =
        match tokio::time::timeout_at(deadline, up.recv()).await {
            Ok(Some(Up::Frame(frame))) => match proto::decode_up(&frame) {
                Ok(FrontMsg::AttachFrontend { since, caps, .. }) => {
                    link.tagged_limits = caps.iter().any(|cap| cap == CAP_LIMIT_WINDOWS);
                    link.accepts_files = caps.iter().any(|cap| cap == CAP_FILES);
                    link.accepts_attachments = caps.iter().any(|cap| cap == CAP_ATTACHMENTS)
                        && front.attachments.is_some();
                    (
                        since,
                        proto::supports_unread(&caps),
                        caps.iter().any(|cap| cap == proto::CAP_TELEGRAM_DELIVERY),
                        caps.iter().any(|cap| cap == CAP_ATTACHMENTS),
                    )
                }
                Err(FrameError::Version) => {
                    link.bye(Bye::Version).await;
                    return link.out.close().await;
                }
                _ => {
                    link.error(ErrorCode::NotAttached, None).await;
                    return link.out.close().await;
                }
            },
            Ok(Some(Up::Binary)) => {
                link.error(ErrorCode::NotAttached, None).await;
                return link.out.close().await;
            }
            Ok(Some(Up::TooLong)) => {
                link.bye(Bye::TooLong).await;
                return link.out.close().await;
            }
            Ok(Some(Up::Closed) | None) | Err(_) => return,
        };
    link.liveness.heard();
    if let Some(reason) = access_denied(&front, &who) {
        link.bye(reason).await;
        return link.out.close().await;
    }
    let Some(attached) = attach(&front, since).await else {
        link.bye(Bye::Stopping).await;
        return link.out.close().await;
    };
    let (start, feed) = Feed::start(attached, Viewer::Owner);
    let mut caps = vec![
        CAP_FLEET.to_owned(),
        CAP_DEVICES.to_owned(),
        CAP_PULSE.to_owned(),
        CAP_ITEMS.to_owned(),
        CAP_ACTIONS.to_owned(),
        CAP_INTERRUPT.to_owned(),
        CAP_ECHO.to_owned(),
    ];
    // The files handshake is two-way (TASK-112): only a client that
    // announced `files` is told the hub takes uploads.
    if link.accepts_files {
        caps.push(CAP_FILES.to_owned());
    }
    if link.accepts_attachments {
        caps.push(CAP_ATTACHMENTS.to_owned());
    }
    if wants_unread && let Some(tx) = &front.unread {
        let Some(feed) = subscribe(tx, |reply| UnreadAsk::Subscribe {
            who: who.clone(),
            reply,
        })
        .await
        else {
            link.bye(access_denied(&front, &who).unwrap_or(Bye::Stopping))
                .await;
            return link.out.close().await;
        };
        link.unread = Some(feed);
        caps.push(proto::CAP_UNREAD.to_owned());
    }
    if wants_delivery && let Some(tx) = &front.unread {
        let Some(feed) = subscribe(tx, |reply| UnreadAsk::Delivery {
            who: who.clone(),
            reply,
        })
        .await
        else {
            link.bye(access_denied(&front, &who).unwrap_or(Bye::Stopping))
                .await;
            return link.out.close().await;
        };
        link.delivery = Some(feed);
        caps.push(proto::CAP_TELEGRAM_DELIVERY.to_owned());
    }
    let attached = HubFrontMsg::Attached {
        caps,
        frontend_id: id.clone(),
        display_name: display_name(&front, id, *owner),
    };
    if !link.send(&attached).await
        || !link.start(start, &front.devices).await
        || !link.send_unread(&front, &who).await
        || !link.send_delivery(&front, &who).await
    {
        return link.out.close().await;
    }
    info!(conn, %peer, "frontend attached");
    relay(&who, feed, live, &mut up, &mut link, &front, &mut changes).await;
    if let Some(atts) = link.attachments.take()
        && let Some(tx) = front.attachments.as_ref()
    {
        let _ = tokio::time::timeout(
            WRITE_TIMEOUT,
            tx.send(AttachmentAsk::Unwatch {
                conn,
                req: atts.req,
            }),
        )
        .await;
    }
    link.out.close().await;
    info!(conn, "frontend left");
}

/// Completes on the next change of the device records; never once the
/// records are gone.
async fn changed(changes: &mut watch::Receiver<u64>) {
    if changes.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// The attached link: client frames, live events, the heartbeat, the
/// device records and the transcript reads and watches, until one of them
/// ends it.
async fn relay(
    who: &Who,
    mut feed: Feed,
    mut live: broadcast::Receiver<Arc<LivePage>>,
    up: &mut mpsc::Receiver<Up>,
    link: &mut Link,
    front: &Front,
    changes: &mut watch::Receiver<u64>,
) {
    let conn = link.conn;
    let mut items = Transcripts::default();
    let mut actions = Actions::default();
    let mut attachment_reads = JoinSet::new();
    let mut pending_read: Option<PendingAttachmentRead> = None;
    let mut live_open = true;
    loop {
        let next_beat = link.liveness.next();
        let mut out = Vec::new();
        let mut attachment_permit = None;
        tokio::select! {
            frame = up.recv() => {
                link.liveness.heard();
                let sent = match frame {
                    Some(Up::Frame(frame)) => match proto::decode_up(&frame) {
                        Ok(FrontMsg::Ping) => link.send(&HubFrontMsg::Pong).await,
                        Ok(FrontMsg::Pong) => true,
                        Ok(FrontMsg::AttachFrontend { .. }) => {
                            link.error(ErrorCode::AlreadyAttached, None).await
                        }
                        Ok(FrontMsg::Redeem { .. }) => link.error(ErrorCode::Unsupported, None).await,
                        Ok(FrontMsg::Viewed { epoch, slot, session, generation, ids }) => {
                            if let Some(tx) = front.unread.as_ref().filter(|_| link.unread.is_some()) {
                                let ask = UnreadAsk::Viewed { who: who.clone(), epoch, slot, session, generation, ids };
                                if !matches!(tokio::time::timeout(WRITE_TIMEOUT, tx.send(ask)).await, Ok(Ok(()))) {
                                    return link.bye(Bye::Stopping).await;
                                }
                                true
                            } else {
                                link.error(ErrorCode::Unsupported, None).await
                            }
                        }
                        Ok(FrontMsg::ReadItems { req, session, agent, at }) => {
                            if well_named(&session, agent.as_deref()) {
                                items.read(front, req, session, agent, at, &mut out).await;
                                true
                            } else {
                                link.error(ErrorCode::Malformed, None).await
                            }
                        }
                        Ok(FrontMsg::Watch { session, from }) => {
                            if well_named(&session, None) {
                                items.watch(front, session, from, &mut out).await;
                                true
                            } else {
                                link.error(ErrorCode::Malformed, None).await
                            }
                        }
                        Ok(FrontMsg::Unwatch { session }) => {
                            items.watches.remove(&session);
                            true
                        }
                        // TASK-107: the action plane. Ids and sizes are
                        // checked here; the slots actor dedups by op and
                        // answers with `action_ack`.
                        Ok(FrontMsg::Submit {
                            op,
                            session,
                            text,
                            echo,
                        }) => {
                            let echo_ok = echo.as_ref().is_none_or(|echo| {
                                !echo.is_empty()
                                    && echo.len() <= 32
                                    && echo.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                            });
                            if items::plain_session_id(&session)
                                && text.len() <= MAX_SUBMIT_TEXT
                                && echo_ok
                            {
                                actions
                                    .act(
                                        front,
                                        who,
                                        op,
                                        Action::Submit { session, text, echo },
                                        &mut out,
                                    )
                                    .await;
                                true
                            } else {
                                link.error(ErrorCode::Malformed, None).await
                            }
                        }
                        Ok(FrontMsg::Decide { op, key, behavior }) => {
                            if parse_key(&key).is_some() {
                                actions
                                    .act(front, who, op, Action::Decide { key, behavior }, &mut out)
                                    .await;
                                true
                            } else {
                                link.error(ErrorCode::Malformed, None).await
                            }
                        }
                        Ok(FrontMsg::Answer { op, key, reply }) => {
                            if parse_key(&key).is_some() {
                                actions
                                    .act(front, who, op, Action::Answer { key, reply }, &mut out)
                                    .await;
                                true
                            } else {
                                link.error(ErrorCode::Malformed, None).await
                            }
                        }
                        // TASK-112: a file upload, assembled on the link,
                        // one chunk in flight (`file_progress` paces it).
                        Ok(FrontMsg::FileStart { op, session, name, size, text }) => {
                            if !link.accepts_files {
                                link.error(ErrorCode::Unsupported, None).await
                            } else {
                                match start_upload(front, link, op, session, name, size, text) {
                                    UploadStart::Answer(msg) => {
                                        out.push(msg);
                                        true
                                    }
                                    UploadStart::Ready(progress, action) => {
                                        out.push(progress);
                                        actions.act(front, who, op, action, &mut out).await;
                                        true
                                    }
                                }
                            }
                        }
                        Ok(FrontMsg::FileChunk { op, offset, data }) => {
                            if !link.accepts_files {
                                link.error(ErrorCode::Unsupported, None).await
                            } else {
                                match push_chunk(link, op, offset, &data) {
                                    ChunkStep::Broken(msg) => {
                                        out.push(msg);
                                        true
                                    }
                                    ChunkStep::More(progress) => {
                                        out.push(progress);
                                        true
                                    }
                                    ChunkStep::Ready(action) => {
                                        actions.act(front, who, op, *action, &mut out).await;
                                        true
                                    }
                                }
                            }
                        }
                        // TASK-112: Esc into the session's console.
                        Ok(FrontMsg::Interrupt { op, session }) => {
                            if items::plain_session_id(&session) {
                                actions
                                    .act(front, who, op, Action::Interrupt { session }, &mut out)
                                    .await;
                                true
                            } else {
                                link.error(ErrorCode::Malformed, None).await
                            }
                        }
                        Ok(FrontMsg::WatchAttachments { req, session }) => {
                            if !link.accepts_attachments {
                                link.error(ErrorCode::Unsupported, None).await
                            } else if !items::plain_session_id(&session) {
                                link.error(ErrorCode::Malformed, None).await
                            } else if let Some(tx) = front.attachments.as_ref() {
                                pending_read = None;
                                match subscribe_attachments(tx, who, link.conn, req, session.clone()).await {
                                    Some(feed) => {
                                        link.attachments = Some(LinkAttachments {
                                            feed,
                                            req,
                                            session,
                                        });
                                        link.send_attachments(front, who).await
                                    }
                                    None => {
                                        out.push(HubFrontMsg::AttachmentFailed {
                                            req,
                                            why: AttachmentFailure::Unavailable,
                                        });
                                        true
                                    }
                                }
                            } else {
                                link.error(ErrorCode::Unsupported, None).await
                            }
                        }
                        Ok(FrontMsg::UnwatchAttachments { req }) => {
                            if !link.accepts_attachments {
                                link.error(ErrorCode::Unsupported, None).await
                            } else {
                                if link.attachments.as_ref().is_some_and(|a| a.req == req) {
                                    if let Some(tx) = front.attachments.as_ref() {
                                        let _ = tokio::time::timeout(
                                            WRITE_TIMEOUT,
                                            tx.send(AttachmentAsk::Unwatch {
                                                conn: link.conn,
                                                req,
                                            }),
                                        )
                                        .await;
                                    }
                                    link.attachments = None;
                                    pending_read = None;
                                }
                                true
                            }
                        }
                        Ok(FrontMsg::ReadAttachment {
                            req,
                            session,
                            id,
                            offset,
                            watch_req,
                        }) => {
                            if !link.accepts_attachments {
                                link.error(ErrorCode::Unsupported, None).await
                            } else if !(items::plain_session_id(&session)
                                && id.len() == 32
                                && id.bytes().all(|b| b.is_ascii_hexdigit()))
                            {
                                out.push(HubFrontMsg::AttachmentFailed {
                                    req,
                                    why: AttachmentFailure::Invalid,
                                });
                                true
                            } else if pending_read.is_some() {
                                out.push(HubFrontMsg::AttachmentFailed {
                                    req,
                                    why: AttachmentFailure::Busy,
                                });
                                true
                            } else if !link.attachments.as_ref().is_some_and(|a| {
                                a.req == watch_req && a.session == session
                            }) {
                                out.push(HubFrontMsg::AttachmentFailed {
                                    req,
                                    why: AttachmentFailure::Unavailable,
                                });
                                true
                            } else if let Some(tx) = front.attachments.as_ref() {
                                let (reply, rx) = oneshot::channel();
                                let ask = AttachmentAsk::Read {
                                    conn: link.conn,
                                    who: who.clone(),
                                    req,
                                    watch_req,
                                    session: session.clone(),
                                    id: id.clone(),
                                    offset,
                                    reply,
                                };
                                match tokio::time::timeout(WRITE_TIMEOUT, tx.send(ask)).await {
                                    Ok(Ok(())) => {
                                        pending_read = Some(PendingAttachmentRead {
                                            req,
                                            watch_req,
                                            session,
                                            id,
                                            offset,
                                        });
                                        attachment_reads.spawn(async move {
                                            (req, rx.await.unwrap_or(Err(AttachmentFailure::Unavailable)))
                                        });
                                        true
                                    }
                                    _ => {
                                        out.push(HubFrontMsg::AttachmentFailed {
                                            req,
                                            why: AttachmentFailure::Unavailable,
                                        });
                                        true
                                    }
                                }
                            } else {
                                link.error(ErrorCode::Unsupported, None).await
                            }
                        }
                        Err(FrameError::UnknownType(kind)) => {
                            link.error(ErrorCode::UnknownType, Some(kind)).await
                        }
                        Err(FrameError::Malformed) => link.error(ErrorCode::Malformed, None).await,
                        Err(FrameError::Version) => return link.bye(Bye::Version).await,
                    },
                    Some(Up::Binary) => link.error(ErrorCode::Malformed, None).await,
                    Some(Up::TooLong) => return link.bye(Bye::TooLong).await,
                    Some(Up::Closed) | None => return,
                };
                if !sent {
                    return;
                }
            }
            item = feed.recv() => match item {
                FeedItem::Event { seq, event } => {
                    if !link.send(&HubFrontMsg::Event { seq, event }).await {
                        return;
                    }
                }
                FeedItem::Resync(reason) => {
                    if !link.send(&HubFrontMsg::Resync { reason }).await {
                        return;
                    }
                    let Some(attached) = attach(front, None).await else {
                        return link.bye(Bye::Stopping).await;
                    };
                    let (start, next) = Feed::start(attached, Viewer::Owner);
                    feed = next;
                    if !link.start(start, &front.devices).await
                        || !link.send_unread(front, who).await
                        || !link.send_delivery(front, who).await
                    {
                        return;
                    }
                    // A full replacement again after resync: re-watch the
                    // selected session if there was one.
                    if let (Some(atts), Some(tx)) = (
                        link.attachments.as_ref().map(|a| (a.req, a.session.clone())),
                        front.attachments.as_ref(),
                    ) {
                        if let Some(feed) =
                            subscribe_attachments(tx, who, conn, atts.0, atts.1.clone()).await
                        {
                            link.attachments = Some(LinkAttachments {
                                feed,
                                req: atts.0,
                                session: atts.1,
                            });
                        }
                        if !link.send_attachments(front, who).await {
                            return;
                        }
                    }
                }
                FeedItem::Closed => return link.bye(Bye::Stopping).await,
            },
            open = feed_changed(&mut link.delivery) => {
                if !open { return link.bye(access_denied(front, who).unwrap_or(Bye::Stopping)).await; }
                if !link.send_delivery(front, who).await { return; }
            }
            open = attachment_feed_changed(&mut link.attachments) => {
                if !open {
                    link.attachments = None;
                    pending_read = None;
                } else if !link.send_attachments(front, who).await {
                    return;
                }
            }
            Some(done) = attachment_reads.join_next(), if !attachment_reads.is_empty() => {
                if let Ok((req, result)) = done
                    && pending_read.as_ref().is_some_and(|pending| pending.req == req)
                {
                    let pending = pending_read.take().expect("checked");
                    // Re-check the device and owner right before the bytes
                    // leave the link, as for every private frame.
                    if let Some(reason) = access_denied(front, who) {
                        return link.bye(reason).await;
                    }
                    if link.attachments.as_ref().is_some_and(|a| {
                        a.req == pending.watch_req && a.session == pending.session
                    }) {
                        match result {
                            Ok(chunk) if chunk.offset == pending.offset => {
                                let frame = proto::attachment_chunk_frame(
                                    req,
                                    &pending.session,
                                    &pending.id,
                                    chunk.offset,
                                    &chunk.data,
                                );
                                out.push(frame);
                                attachment_permit = Some(chunk.permit);
                            }
                            Ok(_) => out.push(HubFrontMsg::AttachmentFailed {
                                req,
                                why: AttachmentFailure::Invalid,
                            }),
                            Err(why) => out.push(HubFrontMsg::AttachmentFailed {
                                req,
                                why,
                            }),
                        }
                    }
                }
            }
            open = feed_changed(&mut link.unread) => {
                if !open { return link.bye(Bye::Stopping).await; }
                if !link.send_unread(front, who).await { return; }
            }
            page = live.recv(), if live_open => match page {
                Ok(page) => items.on_live(front, &page, &mut out).await,
                Err(LiveError::Lagged(_)) => items.on_lagged(front, &mut out).await,
                Err(LiveError::Closed) => live_open = false,
            },
            Some(done) = items.pending.join_next(), if !items.pending.is_empty() => {
                // A task never panics; one aborted is of a link that ends.
                if let Ok((origin, reply)) = done {
                    items.on_answer(front, origin, reply, &mut out).await;
                }
            }
            Some(done) = actions.pending.join_next(), if !actions.pending.is_empty() => {
                // A dropped reply (the actor went away) is `Unknown`.
                if let Ok((op, reply)) = done {
                    out.push(HubFrontMsg::ActionAck {
                        op,
                        outcome: reply.unwrap_or(ActionOutcome::Unknown),
                    });
                }
            }
            beat = wire::beat(next_beat) => match beat {
                Beat::Ping => {
                    // An upload that stopped mid-way ends refused, its
                    // budget slot free again (TASK-112).
                    if let Some(notice) = expire_upload(link) {
                        out.push(notice);
                    }
                    if !link.send(&HubFrontMsg::Ping).await {
                        return;
                    }
                }
                // A frame read meanwhile goes first.
                Beat::Dead if !up.is_empty() => {}
                Beat::Dead => {
                    info!(conn, "frontend silent past the heartbeat timeout");
                    return link.bye(Bye::Silent).await;
                }
            },
            () = changed(changes) => {
                if !front.devices.is_active(who) {
                    info!(conn, "frontend of a revoked record; link closed");
                    return link.bye(Bye::Revoked).await;
                }
                let devices = device_views(&front.devices);
                if !link.send(&HubFrontMsg::Devices { devices }).await {
                    return;
                }
            }
        }
        for msg in &out {
            if !link.send(msg).await {
                return;
            }
        }
        // The read permit stays until its frame was written (or dropped).
        drop(attachment_permit);
    }
}

async fn subscribe_attachments(
    tx: &mpsc::Sender<AttachmentAsk>,
    who: &Who,
    conn: u64,
    req: u64,
    session: String,
) -> Option<AttachmentsFeed> {
    let (reply, rx) = oneshot::channel();
    tokio::time::timeout(WRITE_TIMEOUT, async {
        tx.send(AttachmentAsk::Subscribe {
            conn,
            who: who.clone(),
            req,
            session,
            reply,
        })
        .await
        .ok()?;
        rx.await.ok().flatten()
    })
    .await
    .ok()
    .flatten()
}

async fn attachment_feed_changed(atts: &mut Option<LinkAttachments>) -> bool {
    match atts {
        Some(atts) => atts.feed.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

/// A session id and a subagent id the agent would accept.
fn well_named(session: &str, agent: Option<&str>) -> bool {
    items::plain_session_id(session) && agent.is_none_or(super::subagents::is_agent_id)
}

/// Whose answer a read in flight is.
enum Origin {
    /// A `read_items` of the client.
    Req(u64),
    /// A catch-up of the watch of a session, of an epoch.
    Watch(String, u64),
}

/// The transcript side of one link: its watches and its reads in flight.
/// Frames to send go to `out`.
#[derive(Default)]
struct Transcripts {
    watches: HashMap<String, Watch>,
    /// The last epoch given out on this link.
    epochs: u64,
    pending: JoinSet<(Origin, Result<ItemsReply, RecvError>)>,
}

impl Transcripts {
    fn next_epoch(&mut self) -> u64 {
        self.epochs += 1;
        self.epochs
    }

    /// Hands a read to the slots actor; `false`: the hub does not take it.
    async fn ask(
        &mut self,
        front: &Front,
        (session, agent, at): (&str, Option<String>, transcript::PageAt),
        watch: bool,
        origin: Origin,
    ) -> bool {
        let (reply, rx) = oneshot::channel();
        let ask = ItemsAsk {
            session: session.to_owned(),
            agent,
            at,
            viewer: Viewer::Owner,
            watch,
            reply,
        };
        let sent = matches!(
            tokio::time::timeout(WRITE_TIMEOUT, front.items.send(ask)).await,
            Ok(Ok(()))
        );
        if sent {
            self.pending.spawn(async move { (origin, rx.await) });
        }
        sent
    }

    async fn read(
        &mut self,
        front: &Front,
        req: u64,
        session: String,
        agent: Option<String>,
        at: transcript::PageAt,
        out: &mut Vec<HubFrontMsg>,
    ) {
        if self.pending.len() >= MAX_LINK_READS {
            ItemCounters::hit(&front.counters.link_busy);
            out.push(HubFrontMsg::ItemsFailed {
                req,
                why: ReadError::Busy,
            });
            return;
        }
        if !self
            .ask(front, (&session, agent, at), false, Origin::Req(req))
            .await
        {
            out.push(HubFrontMsg::ItemsFailed {
                req,
                why: ReadError::Unavailable,
            });
        }
    }

    /// A new watch of `session` from byte `from`, or the old one again from
    /// there.
    async fn watch(
        &mut self,
        front: &Front,
        session: String,
        from: u64,
        out: &mut Vec<HubFrontMsg>,
    ) {
        if !self.watches.contains_key(&session) && self.watches.len() >= MAX_WATCHES {
            ItemCounters::hit(&front.counters.watch_refused);
            out.push(HubFrontMsg::WatchEnded {
                session,
                why: ReadError::TooMany,
            });
            return;
        }
        // Counted before the first catch-up: the actor that wakes on it
        // reads the session as watched. The guard of a replaced watch goes
        // after this one is counted.
        let epoch = self.next_epoch();
        let watch = Watch::new(from, epoch, front.watches.watch(&session));
        self.watches.insert(session.clone(), watch);
        self.catch_up(front, &session, out).await;
    }

    /// Reads `session`'s watch on from its cursor when it has a gap, no
    /// read in flight and the link has room; else later.
    async fn catch_up(&mut self, front: &Front, session: &str, out: &mut Vec<HubFrontMsg>) {
        let room = self.pending.len() < MAX_LINK_READS;
        let Some(watch) = self.watches.get_mut(session) else {
            return;
        };
        if watch.reading || !watch.gap || !room {
            return;
        }
        watch.gap = false;
        watch.reading = true;
        let at = transcript::PageAt::From { from: watch.cursor };
        let origin = Origin::Watch(session.to_owned(), watch.epoch);
        if !self.ask(front, (session, None, at), true, origin).await {
            self.watches.remove(session);
            out.push(HubFrontMsg::WatchEnded {
                session: session.to_owned(),
                why: ReadError::Unavailable,
            });
        }
    }

    /// Every watch with a gap that can read now does.
    async fn catch_up_all(&mut self, front: &Front, out: &mut Vec<HubFrontMsg>) {
        let waiting: Vec<String> = self
            .watches
            .iter()
            .filter(|(_, watch)| watch.gap && !watch.reading)
            .map(|(session, _)| session.clone())
            .collect();
        for session in waiting {
            self.catch_up(front, &session, out).await;
        }
    }

    async fn deliver(
        &mut self,
        front: &Front,
        session: &str,
        applied: Applied,
        out: &mut Vec<HubFrontMsg>,
    ) {
        match applied {
            Applied::Skip => {}
            Applied::Forward(mut page) => {
                items::redact_page(&mut page);
                out.push(HubFrontMsg::Live {
                    session: session.to_owned(),
                    page,
                });
            }
            Applied::Reset(mut page) => {
                items::redact_page(&mut page);
                // A catch-up asked before the reset brings the old log.
                let epoch = self.next_epoch();
                if let Some(watch) = self.watches.get_mut(session) {
                    watch.epoch = epoch;
                    watch.reading = false;
                }
                out.push(HubFrontMsg::Live {
                    session: session.to_owned(),
                    page,
                });
                self.catch_up(front, session, out).await;
            }
            Applied::Gap => self.catch_up(front, session, out).await,
        }
    }

    /// A pulse page of a watched session. A watch whose first catch-up is
    /// not back yet takes none: that read tells whether the link may see
    /// the session; it reads again after it instead.
    async fn on_live(&mut self, front: &Front, page: &LivePage, out: &mut Vec<HubFrontMsg>) {
        let Some(watch) = self.watches.get_mut(&page.session) else {
            return;
        };
        if !watch.confirmed {
            watch.gap = true;
            return;
        }
        let applied = items::apply(watch, &page.page);
        self.deliver(front, &page.session, applied, out).await;
    }

    /// Live pages were missed: every watch reads from its cursor.
    async fn on_lagged(&mut self, front: &Front, out: &mut Vec<HubFrontMsg>) {
        if self.watches.is_empty() {
            return;
        }
        ItemCounters::hit(&front.counters.lagged);
        for watch in self.watches.values_mut() {
            watch.gap = true;
        }
        self.catch_up_all(front, out).await;
    }

    async fn on_answer(
        &mut self,
        front: &Front,
        origin: Origin,
        reply: Result<ItemsReply, RecvError>,
        out: &mut Vec<HubFrontMsg>,
    ) {
        match origin {
            Origin::Req(req) => out.push(match reply {
                Ok(ItemsReply::Page(page)) => {
                    let mut page = (*page).clone();
                    items::redact_page(&mut page);
                    HubFrontMsg::Items { req, page }
                }
                Ok(ItemsReply::Failed(why)) => HubFrontMsg::ItemsFailed { req, why },
                Err(_) => HubFrontMsg::ItemsFailed {
                    req,
                    why: ReadError::Unavailable,
                },
            }),
            Origin::Watch(session, epoch) => {
                // An answer of a replaced watch or from before a reset.
                if let Some(watch) = self
                    .watches
                    .get_mut(&session)
                    .filter(|watch| watch.epoch == epoch)
                {
                    watch.reading = false;
                    match reply {
                        Ok(ItemsReply::Page(page)) => {
                            watch.confirmed = true;
                            let applied = items::apply(watch, &page);
                            if page.more {
                                watch.gap = true;
                            }
                            self.deliver(front, &session, applied, out).await;
                            self.catch_up(front, &session, out).await;
                        }
                        Ok(ItemsReply::Failed(why)) => {
                            self.watches.remove(&session);
                            out.push(HubFrontMsg::WatchEnded { session, why });
                        }
                        Err(_) => {
                            self.watches.remove(&session);
                            out.push(HubFrontMsg::WatchEnded {
                                session,
                                why: ReadError::Unavailable,
                            });
                        }
                    }
                }
            }
        }
        self.catch_up_all(front, out).await;
    }
}

/// The action side of one link (TASK-107): asks to the slots actor in
/// flight, each completing into an `action_ack` of its op.
#[derive(Default)]
struct Actions {
    pending: JoinSet<(u64, Result<ActionOutcome, RecvError>)>,
}

impl Actions {
    /// Hands an action to the slots actor; its ack completes from the
    /// pending set, or at once when the hub does not take the ask. A record
    /// revoked meanwhile acts never (the revoke watch ends the link).
    async fn act(
        &mut self,
        front: &Front,
        who: &Who,
        op: u64,
        action: Action,
        out: &mut Vec<HubFrontMsg>,
    ) {
        let Who::Frontend { id, owner } = who else {
            return;
        };
        if !front.devices.is_active(who) {
            out.push(HubFrontMsg::ActionAck {
                op,
                outcome: ActionOutcome::Unknown,
            });
            return;
        }
        // The sender's name rides the action in a team hub only, like
        // `from_name` of a topic message (TASK-036).
        let by = front
            .allowlist
            .is_team()
            .then(|| display_name(front, id, *owner));
        let (reply, rx) = oneshot::channel();
        let ask = ActionAsk {
            frontend: id.clone(),
            by,
            op,
            action,
            reply,
        };
        let sent = matches!(
            tokio::time::timeout(WRITE_TIMEOUT, front.actions.send(ask)).await,
            Ok(Ok(()))
        );
        if sent {
            self.pending.spawn(async move { (op, rx.await) });
        } else {
            out.push(HubFrontMsg::ActionAck {
                op,
                outcome: ActionOutcome::Unknown,
            });
        }
    }
}

/// Every enrolled record, as the owner's devices tab shows them (TASK-101
/// Q8); no owner ids.
fn device_views(devices: &Devices) -> Vec<DeviceView> {
    let unix = |at: SystemTime| at.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs());
    devices
        .list()
        .0
        .into_iter()
        .map(|listed| DeviceView {
            role: match listed.role {
                wire::Role::Agent => proto::Role::Agent,
                wire::Role::Frontend => proto::Role::Frontend,
            },
            joined: unix(listed.joined).unwrap_or(0),
            seen: listed.seen.and_then(unix),
            id: listed.id,
            name: listed.name,
        })
        .collect()
}

/// The owner's Telegram display name, else the name the frontend's code was
/// issued with, else [`NO_NAME`]. Never the Telegram id.
fn display_name(front: &Front, id: &str, owner: PrivateChat) -> String {
    front
        .names
        .get(owner)
        .or_else(|| front.devices.owner_name(id))
        .unwrap_or_else(|| NO_NAME.to_owned())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::time::Instant;

    use tokio::io::{AsyncBufReadExt, BufReader as TokioBufReader, DuplexStream, Lines};
    use tokio::sync::broadcast;

    use super::*;
    use crate::fleet::{Event, Resync, SlotPhase, SlotView};
    use crate::hub::fleet::{Bus, Envelope};
    use crate::hub::testdir::TempDir;

    const WAIT: Duration = Duration::from_secs(10);

    async fn next(lines: &mut Lines<TokioBufReader<DuplexStream>>) -> HubFrontMsg {
        let line = tokio::time::timeout(WAIT, lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        proto::decode_hub(line.as_bytes()).unwrap()
    }

    fn anna() -> PrivateChat {
        PrivateChat::of_user(7_319_402_518)
    }

    /// A [`Front`] over `devices` whose fleet asks are answered from `bus`.
    fn front(devices: &Devices, bus: Bus) -> Front {
        let (fleet, mut asks) = mpsc::channel::<FleetAsk>(4);
        tokio::spawn(async move {
            while let Some(ask) = asks.recv().await {
                let _ = ask.reply.send(bus.attach(ask.since));
            }
        });
        Front {
            fleet,
            devices: devices.clone(),
            allowlist: [anna().expose()].into_iter().collect(),
            names: Names::default(),
            links: Arc::default(),
            cap: Arc::new(Semaphore::new(MAX_FRONT_LINKS)),
            uploads: Arc::default(),
            heartbeat: Heartbeat::default(),
            unread: None,
            items: mpsc::channel(1).0,
            actions: mpsc::channel(1).0,
            attachments: None,
            watches: Watches::default(),
            live: broadcast::channel(1).0,
            counters: ItemCounters::default(),
        }
    }

    fn slot(n: u32) -> SlotView {
        SlotView {
            slot: n,
            host: "box".into(),
            folder: "/w".into(),
            ordinal: 1,
            current_session: None,
            state: SlotPhase::Dead,
            domain: None,
        }
    }

    /// A slow frontend misses events: it gets `resync{lagged}` and a new
    /// snapshot, not a hole in `seq`.
    #[tokio::test]
    async fn a_slow_frontend_gets_resync_lagged() {
        let dir = TempDir::new("front-lagged");
        let devices = Devices::open(dir.path(), None).unwrap();
        let front = front(&devices, Bus::new(16, Instant::now()));
        let (tx, rx) = broadcast::channel(2);
        for seq in 1..=5 {
            tx.send(Arc::new(Envelope {
                seq,
                slot: Some(1),
                event: Event::SlotUpsert(slot(1)),
            }))
            .unwrap();
        }
        let feed = Feed::from_parts(Viewer::Owner, rx, 0);
        let (client, hub) = tokio::io::duplex(1 << 16);
        let code = devices.mint_frontend_code(anna(), "reader").unwrap();
        let joined = devices
            .join_as(&code, "desk", wire::Role::Frontend)
            .unwrap();
        let replacement = HubFrontMsg::Unread {
            cursor: Cursor { epoch: 1, seq: 0 },
            revision: 1,
            topics: vec![],
        };
        let (_sender, unread) = watch::channel(Arc::new(replacement.clone()));
        let mut link = Link {
            conn: 1,
            out: Out::Tcp(Box::new(hub)),
            liveness: Liveness::new(Some(Heartbeat::default())),
            tagged_limits: false,
            accepts_files: false,
            unread: Some(unread),
            delivery: None,
            delivery_revision: 0,
            upload: None,
            accepts_attachments: false,
            attachments: None,
        };
        let (_up_tx, mut up) = mpsc::channel(4);
        let who = Who::Frontend {
            id: joined.id,
            owner: anna(),
        };
        let mut changes = devices.subscribe();
        let relay = tokio::spawn(async move {
            let live = front.live.subscribe();
            relay(&who, feed, live, &mut up, &mut link, &front, &mut changes).await;
        });
        let mut lines = TokioBufReader::new(client).lines();
        assert_eq!(
            next(&mut lines).await,
            HubFrontMsg::Resync {
                reason: Resync::Lagged
            }
        );
        assert!(matches!(
            next(&mut lines).await,
            HubFrontMsg::Snapshot { .. }
        ));
        // An unchanged watch value is still required after every resync.
        assert_eq!(next(&mut lines).await, replacement);
        relay.abort();
        drop(tx);
    }

    /// A session whose metrics carry a window-tagged Kimi month (TASK-112).
    fn tagged_session() -> crate::fleet::SessionView {
        use crate::fleet::{MetricsView, SecondWindow, SessionKind, SessionView};
        SessionView {
            id: "5e5510n0-0000-4000-8000-000000000000".into(),
            slot: 1,
            host: "box".into(),
            kind: SessionKind::TopLevel,
            title: None,
            ended: false,
            channel: true,
            waiting: false,
            turn: false,
            interrupt_sent: false,
            running: vec![],
            compacting: None,
            compacted: None,
            metrics: Some(MetricsView {
                model: Some("Kimi".into()),
                effort: None,
                context: Some(40),
                five_hour: Some(21),
                seven_day: Some(64),
                seven_day_window: Some(SecondWindow::Month),
                limits_stale: Some(false),
            }),
            children: vec![],
        }
    }

    fn metrics_of(msg: &HubFrontMsg) -> crate::fleet::MetricsView {
        let session = match msg {
            HubFrontMsg::Snapshot { snapshot, .. } => snapshot.sessions[0].clone(),
            HubFrontMsg::Event {
                event: Event::SessionUpsert(session),
                ..
            } => (**session).clone(),
            other => panic!("no session in {other:?}"),
        };
        session.metrics.expect("metrics")
    }

    /// TASK-112 (D1): a link without `limit_windows` gets the pre-TASK-112
    /// stripped limits on every egress path (live/replay event, snapshot,
    /// resync snapshot); a tagged link gets the window tag; the strip never
    /// mutates the shared message.
    #[tokio::test]
    async fn untagged_links_get_stripped_limits() {
        let dir = TempDir::new("front-strip");
        let devices = Devices::open(dir.path(), None).unwrap();
        let event = Event::SessionUpsert(Box::new(tagged_session()));
        let msg = HubFrontMsg::Event {
            seq: 7,
            event: event.clone(),
        };
        let snapshot = Snapshot {
            cursor: crate::fleet::Cursor { epoch: 1, seq: 7 },
            slots: vec![],
            sessions: vec![tagged_session()],
            interactions: vec![],
        };
        let link = |tagged_limits| {
            let (client, hub) = tokio::io::duplex(1 << 16);
            (
                TokioBufReader::new(client).lines(),
                Link {
                    conn: 1,
                    out: Out::Tcp(Box::new(hub)),
                    liveness: Liveness::new(Some(Heartbeat::default())),
                    tagged_limits,
                    accepts_files: false,
                    unread: None,
                    delivery: None,
                    delivery_revision: 0,
                    upload: None,
                    accepts_attachments: false,
                    attachments: None,
                },
            )
        };
        let stripped = |metrics: &crate::fleet::MetricsView| {
            assert_eq!(metrics.five_hour, None);
            assert_eq!(metrics.seven_day, None);
            assert_eq!(metrics.seven_day_window, None);
            assert_eq!(metrics.limits_stale, None);
            // The native fields stay.
            assert_eq!(metrics.model.as_deref(), Some("Kimi"));
            assert_eq!(metrics.context, Some(40));
        };
        // A live event through `send`.
        let (mut lines, mut legacy) = link(false);
        assert!(legacy.send(&msg).await);
        stripped(&metrics_of(&next(&mut lines).await));
        // The shared message kept its fields.
        assert!(has_tagged_limits(&msg));
        let (mut lines, mut tagged) = link(true);
        assert!(tagged.send(&msg).await);
        let metrics = metrics_of(&next(&mut lines).await);
        assert_eq!(
            metrics.seven_day_window,
            Some(crate::fleet::SecondWindow::Month)
        );
        assert_eq!((metrics.five_hour, metrics.seven_day), (Some(21), Some(64)));
        // The snapshot path.
        let (mut lines, mut legacy) = link(false);
        assert!(legacy.snapshot(snapshot.clone(), &devices).await);
        stripped(&metrics_of(&next(&mut lines).await));
        let (mut lines, mut tagged) = link(true);
        assert!(tagged.snapshot(snapshot.clone(), &devices).await);
        assert_eq!(
            metrics_of(&next(&mut lines).await).seven_day_window,
            Some(crate::fleet::SecondWindow::Month)
        );
        // Replay and resync go through the same two methods.
        let (mut lines, mut legacy) = link(false);
        assert!(
            legacy
                .start(FeedStart::Replay(vec![(7, event.clone())]), &devices)
                .await
        );
        stripped(&metrics_of(&next(&mut lines).await));
        let (mut lines, mut legacy) = link(false);
        assert!(
            legacy
                .start(
                    FeedStart::Resync(Resync::Overflow, snapshot.clone()),
                    &devices
                )
                .await
        );
        assert!(matches!(next(&mut lines).await, HubFrontMsg::Resync { .. }));
        stripped(&metrics_of(&next(&mut lines).await));
    }

    /// TASK-112: the link assembles an upload into one `Action::File`
    /// with the exact bytes; a wrong offset, bad base64 or a chunk of a
    /// closed upload aborts honestly; the budget refuses a third
    /// assembly; the caps handshake gates it all.
    #[tokio::test]
    async fn uploads_assemble_and_fail_honestly() {
        use base64::Engine;
        let dir = TempDir::new("front-upload");
        let devices = Devices::open(dir.path(), None).unwrap();
        let front = front(&devices, Bus::new(4, Instant::now()));
        let bytes: Vec<u8> = (0..40_000u32).map(|n| (n % 251) as u8).collect();
        let b64 = |piece: &[u8]| base64::engine::general_purpose::STANDARD.encode(piece);
        let new_link = || Link {
            conn: 1,
            out: Out::Tcp(Box::new(tokio::io::duplex(1 << 16).1)),
            liveness: Liveness::new(Some(Heartbeat::default())),
            tagged_limits: false,
            accepts_files: true,
            unread: None,
            delivery: None,
            delivery_revision: 0,
            upload: None,
            accepts_attachments: false,
            attachments: None,
        };
        // The happy path: start, two chunks, one Action::File.
        let mut link = new_link();
        let start = start_upload(
            &front,
            &mut link,
            7,
            S.into(),
            "a.bin".into(),
            bytes.len() as u64,
            "cap".into(),
        );
        assert!(matches!(
            start,
            UploadStart::Answer(HubFrontMsg::FileProgress {
                op: 7,
                next_offset: 0
            })
        ));
        let (first, second) = bytes.split_at(proto::FRONT_FILE_CHUNK);
        let ChunkStep::More(HubFrontMsg::FileProgress { next_offset, .. }) =
            push_chunk(&mut link, 7, 0, &b64(first))
        else {
            panic!("more");
        };
        assert_eq!(next_offset, proto::FRONT_FILE_CHUNK as u64);
        let ChunkStep::Ready(action) = push_chunk(&mut link, 7, next_offset, &b64(second)) else {
            panic!("ready");
        };
        let Action::File {
            session,
            name,
            size,
            bytes: got,
            text,
            ..
        } = *action
        else {
            panic!("a file action");
        };
        assert_eq!(
            (session.as_str(), name.as_str(), size),
            (S, "a.bin", bytes.len() as u64)
        );
        assert_eq!(got, bytes, "the exact bytes");
        assert_eq!(text, "cap");
        assert!(link.upload.is_none(), "the upload closed");
        // An empty file finishes at the start.
        let UploadStart::Ready(_, action) = start_upload(
            &front,
            &mut link,
            8,
            S.into(),
            "e.bin".into(),
            0,
            String::new(),
        ) else {
            panic!("an empty file is ready at once");
        };
        assert!(matches!(action, Action::File { size: 0, .. }));
        drop(action); // its permit goes back to the budget
        // Oversize and a bad name refuse at the start.
        for (name, size) in [
            ("big.bin", MAX_FRONT_FILE + 1),
            ("", 3),
            (&"x".repeat(200), 3),
        ] {
            let start = start_upload(
                &front,
                &mut link,
                9,
                S.into(),
                name.to_string(),
                size,
                String::new(),
            );
            let UploadStart::Answer(HubFrontMsg::ActionAck {
                outcome: ActionOutcome::Refused { .. },
                ..
            }) = start
            else {
                panic!("a refusal for {name:?}/{size}");
            };
        }
        // A second upload while one is open is Busy.
        let _ = start_upload(
            &front,
            &mut link,
            10,
            S.into(),
            "a.bin".into(),
            10,
            String::new(),
        );
        let start = start_upload(
            &front,
            &mut link,
            11,
            S.into(),
            "b.bin".into(),
            10,
            String::new(),
        );
        assert!(matches!(
            start,
            UploadStart::Answer(HubFrontMsg::ActionAck {
                outcome: ActionOutcome::Refused {
                    kind: RefusalKind::Busy,
                    ..
                },
                ..
            })
        ));
        // A wrong offset aborts the open upload.
        let ChunkStep::Broken(HubFrontMsg::ActionAck { op: 10, .. }) =
            push_chunk(&mut link, 10, 5, &b64(b"12345"))
        else {
            panic!("broken on a wrong offset");
        };
        assert!(link.upload.is_none());
        // Bad base64 aborts too.
        let _ = start_upload(
            &front,
            &mut link,
            12,
            S.into(),
            "a.bin".into(),
            10,
            String::new(),
        );
        assert!(matches!(
            push_chunk(&mut link, 12, 0, "!!!"),
            ChunkStep::Broken(_)
        ));
        // A chunk with no open upload is an honest refusal.
        assert!(matches!(
            push_chunk(&mut link, 12, 0, &b64(b"12345")),
            ChunkStep::Broken(_)
        ));
        // The hub budget: two concurrent assemblies, the third is Busy.
        let mut one = new_link();
        let mut two = new_link();
        let mut three = new_link();
        let _ = start_upload(&front, &mut one, 1, S.into(), "1".into(), 10, String::new());
        let _ = start_upload(&front, &mut two, 2, S.into(), "2".into(), 10, String::new());
        let start = start_upload(
            &front,
            &mut three,
            3,
            S.into(),
            "3".into(),
            10,
            String::new(),
        );
        assert!(matches!(
            start,
            UploadStart::Answer(HubFrontMsg::ActionAck {
                outcome: ActionOutcome::Refused {
                    kind: RefusalKind::Busy,
                    ..
                },
                ..
            })
        ));
        // Dropping a link frees its slot.
        drop(one);
        let start = start_upload(
            &front,
            &mut three,
            4,
            S.into(),
            "3".into(),
            10,
            String::new(),
        );
        assert!(matches!(
            start,
            UploadStart::Answer(HubFrontMsg::FileProgress { .. })
        ));
        // An idle upload expires with its refusal.
        let upload = three.upload.as_mut().expect("open");
        upload.last_chunk = tokio::time::Instant::now() - UPLOAD_IDLE - Duration::from_secs(1);
        assert!(matches!(
            expire_upload(&mut three),
            Some(HubFrontMsg::ActionAck {
                outcome: ActionOutcome::Refused {
                    kind: RefusalKind::Failed,
                    ..
                },
                ..
            })
        ));
    }

    /// The attach caps decide the strip: two links on one hub, one
    /// announcing `limit_windows`, one not; the replayed event reaches them
    /// tagged and stripped respectively.
    #[tokio::test]
    async fn attach_caps_decide_the_limit_strip() {
        use crate::hub::fleet::Start;
        for (caps, tagged) in [
            (vec![CAP_LIMIT_WINDOWS.to_owned()], true),
            (Vec::new(), false),
        ] {
            let dir = TempDir::new("front-caps");
            let devices = Devices::open(dir.path(), None).unwrap();
            let code = devices.mint_frontend_code(anna(), "Анна").unwrap();
            let joined = devices
                .join_as(&code, "desk", wire::Role::Frontend)
                .unwrap();
            let (fleet, mut asks) = mpsc::channel::<FleetAsk>(4);
            tokio::spawn(async move {
                while let Some(ask) = asks.recv().await {
                    let (tx, rx) = broadcast::channel(4);
                    drop(tx);
                    let _ = ask.reply.send(Attached {
                        start: Start::Replay(vec![Arc::new(Envelope {
                            seq: 1,
                            slot: Some(1),
                            event: Event::SessionUpsert(Box::new(tagged_session())),
                        })]),
                        rx,
                        cursor: crate::fleet::Cursor { epoch: 1, seq: 1 },
                    });
                }
            });
            let front = Front {
                fleet,
                devices: devices.clone(),
                allowlist: [anna().expose()].into_iter().collect(),
                names: Names::default(),
                links: Arc::default(),
                cap: Arc::new(Semaphore::new(MAX_FRONT_LINKS)),
                uploads: Arc::default(),
                heartbeat: Heartbeat::default(),
                unread: None,
                items: mpsc::channel(1).0,
                actions: mpsc::channel(1).0,
                attachments: None,
                watches: Watches::default(),
                live: broadcast::channel(1).0,
                counters: ItemCounters::default(),
            };
            let (up_tx, up) = mpsc::channel(4);
            let attach = FrontMsg::AttachFrontend {
                since: None,
                caps,
                client: Default::default(),
            };
            up_tx.send(Up::Frame(proto::encode(&attach))).await.unwrap();
            let (client, hub) = tokio::io::duplex(1 << 16);
            let who = Who::Frontend {
                id: joined.id,
                owner: anna(),
            };
            let peer = SocketAddr::from(([127, 0, 0, 1], 1));
            let link = tokio::spawn(run_link(
                1,
                peer,
                who,
                Instant::now() + WAIT,
                up,
                Out::Tcp(Box::new(hub)),
                front,
            ));
            let mut lines = TokioBufReader::new(client).lines();
            let HubFrontMsg::Attached { caps, .. } = next(&mut lines).await else {
                panic!("attached");
            };
            // The hub announces the TASK-112 capabilities (echo, interrupt).
            assert!(caps.iter().any(|cap| cap == CAP_ECHO));
            assert!(caps.iter().any(|cap| cap == CAP_INTERRUPT));
            let metrics = metrics_of(&next(&mut lines).await);
            assert_eq!(
                metrics.seven_day_window.is_some(),
                tagged,
                "caps {tagged}: {metrics:?}"
            );
            drop(up_tx);
            tokio::time::timeout(WAIT, link).await.unwrap().unwrap();
        }
    }

    /// The link counts itself before its fleet ask: the actor that wakes on
    /// the ask must already see a frontend (its pulse starts on that wake).
    #[tokio::test]
    async fn the_link_counts_before_it_asks_for_the_feed() {
        let dir = TempDir::new("front-count");
        let devices = Devices::open(dir.path(), None).unwrap();
        let code = devices.mint_frontend_code(anna(), "Анна").unwrap();
        let joined = devices
            .join_as(&code, "desk", wire::Role::Frontend)
            .unwrap();
        let links = Arc::<AtomicUsize>::default();
        let (fleet, mut asks) = mpsc::channel::<FleetAsk>(4);
        let (seen_tx, seen) = oneshot::channel();
        let (bus, counted) = (Bus::new(4, Instant::now()), links.clone());
        tokio::spawn(async move {
            let ask = asks.recv().await.unwrap();
            let _ = seen_tx.send(counted.load(Ordering::Relaxed));
            let _ = ask.reply.send(bus.attach(ask.since));
            while asks.recv().await.is_some() {}
        });
        let front = Front {
            fleet,
            devices: devices.clone(),
            allowlist: [anna().expose()].into_iter().collect(),
            names: Names::default(),
            links: links.clone(),
            cap: Arc::new(Semaphore::new(MAX_FRONT_LINKS)),
            uploads: Arc::default(),
            heartbeat: Heartbeat::default(),
            unread: None,
            items: mpsc::channel(1).0,
            actions: mpsc::channel(1).0,
            attachments: None,
            watches: Watches::default(),
            live: broadcast::channel(1).0,
            counters: ItemCounters::default(),
        };
        let (up_tx, up) = mpsc::channel(4);
        let attach = FrontMsg::AttachFrontend {
            since: None,
            caps: Vec::new(),
            client: Default::default(),
        };
        up_tx.send(Up::Frame(proto::encode(&attach))).await.unwrap();
        let (client, hub) = tokio::io::duplex(1 << 16);
        let who = Who::Frontend {
            id: joined.id,
            owner: anna(),
        };
        let peer = SocketAddr::from(([127, 0, 0, 1], 1));
        let deadline = Instant::now() + WAIT;
        let link = tokio::spawn(run_link(
            1,
            peer,
            who,
            deadline,
            up,
            Out::Tcp(Box::new(hub)),
            front,
        ));
        let counted = tokio::time::timeout(WAIT, seen).await.unwrap().unwrap();
        assert_eq!(counted, 1, "links when the actor got the ask");
        let mut lines = TokioBufReader::new(client).lines();
        assert!(matches!(
            next(&mut lines).await,
            HubFrontMsg::Attached { .. }
        ));
        assert!(matches!(
            next(&mut lines).await,
            HubFrontMsg::Snapshot { .. }
        ));
        drop(up_tx);
        tokio::time::timeout(WAIT, link).await.unwrap().unwrap();
        assert_eq!(
            links.load(Ordering::Relaxed),
            0,
            "the link uncounted itself"
        );
    }

    /// The largest fleet the code's limits allow: every session a slot's
    /// current one with [`MAX_RUNNING`] calls and a subagent, and a full
    /// prompt book of fields at [`MAX_PERMISSION_FIELD`]. Lines and folders
    /// have no cap of their own; 256 and 64 characters stand for them.
    fn worst_snapshot() -> Snapshot {
        use crate::channel::MAX_PERMISSION_FIELD;
        use crate::fleet::{Body, Child, ChildKind, InteractionKey, InteractionState};
        use crate::fleet::{InteractionView, SessionKind, SessionView, ToolRun};
        use crate::hub::permissions::MAX_PROMPTS;
        use crate::hub::registry::{MAX_SESSIONS, MAX_TITLE};
        use crate::hub::status::MAX_RUNNING;

        let field = "x".repeat(MAX_PERMISSION_FIELD);
        let sessions = (0..MAX_SESSIONS as u32).map(|n| SessionView {
            id: format!("{n:08x}-0000-4000-8000-000000000000"),
            slot: n,
            host: "h".repeat(32),
            kind: SessionKind::TopLevel,
            title: Some("t".repeat(MAX_TITLE)),
            ended: false,
            channel: true,
            waiting: true,
            turn: true,
            interrupt_sent: false,
            running: (0..MAX_RUNNING)
                .map(|call| ToolRun {
                    id: format!("toolu_{call:020}"),
                    line: "l".repeat(256),
                })
                .collect(),
            compacting: None,
            // The compacted line is computed from numbers only; 80 bytes
            // covers its longest wording.
            compacted: Some("c".repeat(80)),
            metrics: None,
            children: vec![Child {
                id: format!("a{n:016x}"),
                kind: ChildKind::Subagent,
                label: "c".repeat(64),
                running: true,
            }],
        });
        let sessions: Vec<_> = sessions.collect();
        let slots = sessions
            .iter()
            .map(|session| SlotView {
                slot: session.slot,
                host: session.host.clone(),
                folder: "f".repeat(64),
                ordinal: 1,
                current_session: Some(session.id.clone()),
                state: SlotPhase::Waiting,
                domain: None,
            })
            .collect();
        let interactions = (0..MAX_PROMPTS)
            .map(|n| InteractionView {
                key: InteractionKey(format!("p{n}.1")),
                session: sessions[n % sessions.len()].id.clone(),
                slot: sessions[n % sessions.len()].slot,
                body: Body::Permission {
                    tool: field.clone(),
                    description: field.clone(),
                    input_preview: field.clone(),
                    hook: false,
                },
                state: InteractionState::Open,
            })
            .collect();
        Snapshot {
            cursor: Cursor { epoch: 1, seq: 1 },
            slots,
            sessions,
            interactions,
        }
    }

    /// TASK-101 Q4/Q10 (T9): prints the size of the worst snapshot; one over
    /// [`MAX_DOWN`] is refused whole with `bye{too_large}`, never cut or hung.
    #[tokio::test]
    async fn the_worst_snapshot_is_measured_and_never_sent_over_the_limit() {
        let snapshot = worst_snapshot();
        let bytes = proto::encode(&HubFrontMsg::Snapshot {
            snapshot: snapshot.clone(),
            devices: Vec::new(),
        })
        .len();
        println!("worst-case fleet snapshot: {bytes} bytes (MAX_DOWN {MAX_DOWN})");
        assert!(
            bytes > 3 * crate::channel::MAX_PERMISSION_FIELD * crate::hub::permissions::MAX_PROMPTS
        );
        let dir = TempDir::new("front-worst");
        let devices = Devices::open(dir.path(), None).unwrap();
        let (client, hub) = tokio::io::duplex(1 << 16);
        let mut link = Link {
            conn: 1,
            out: Out::Tcp(Box::new(hub)),
            liveness: Liveness::new(Some(Heartbeat::default())),
            tagged_limits: false,
            accepts_files: false,
            unread: None,
            delivery: None,
            delivery_revision: 0,
            upload: None,
            accepts_attachments: false,
            attachments: None,
        };
        let sent = tokio::spawn(async move { link.snapshot(snapshot, &devices).await });
        let mut lines = TokioBufReader::new(client).lines();
        let first = next(&mut lines).await;
        if bytes > MAX_DOWN {
            assert_eq!(
                first,
                HubFrontMsg::Bye {
                    reason: Bye::TooLarge
                }
            );
            assert!(!tokio::time::timeout(WAIT, sent).await.unwrap().unwrap());
        } else {
            assert!(matches!(first, HubFrontMsg::Snapshot { .. }));
            assert!(tokio::time::timeout(WAIT, sent).await.unwrap().unwrap());
        }
    }

    #[tokio::test]
    async fn display_name_falls_back_to_the_code_then_no_name() {
        let dir = TempDir::new("front-names");
        let devices = Devices::open(dir.path(), None).unwrap();
        let front = front(&devices, Bus::new(4, Instant::now()));
        let code = devices.mint_frontend_code(anna(), "Анна").unwrap();
        let joined = devices
            .join_as(&code, "desk", wire::Role::Frontend)
            .unwrap();
        assert_eq!(display_name(&front, &joined.id, anna()), "Анна");
        assert_eq!(display_name(&front, "ffffffff", anna()), NO_NAME);
        front.names.note(anna(), Some("Anna K"));
        front.names.note(anna(), Some("  "));
        front.names.note(anna(), None);
        assert_eq!(display_name(&front, &joined.id, anna()), "Anna K");
        assert_eq!(format!("{:?}", front.names), "Names(1)");
        let views = device_views(&devices);
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].role, proto::Role::Frontend);
        assert!(views[0].joined > 0);
    }

    // TASK-102: transcript reads and watches of one link.

    use crate::hub::items::LIVE_PAGES;
    use transcript::{Item, ItemBody, ItemPage, PageAt};

    const S: &str = "0a16e2e0-0000-4000-8000-000000000101";

    /// A relay whose item asks come out on `asks` and whose live pages go in
    /// on `live`; frames in on `up`, out on `lines`.
    struct ItemsRig {
        asks: mpsc::Receiver<ItemsAsk>,
        live: broadcast::Sender<Arc<LivePage>>,
        up: mpsc::Sender<Up>,
        lines: Lines<TokioBufReader<DuplexStream>>,
        counters: ItemCounters,
        watches: Watches,
        _events: broadcast::Sender<Arc<Envelope>>,
        _dir: TempDir,
    }

    fn items_rig(name: &str, live_pages: usize) -> ItemsRig {
        let dir = TempDir::new(name);
        let devices = Devices::open(dir.path(), None).unwrap();
        let mut front = front(&devices, Bus::new(4, Instant::now()));
        let (items, asks) = mpsc::channel(64);
        let (live, _) = broadcast::channel(live_pages);
        front.items = items;
        front.live = live.clone();
        let (counters, watches) = (front.counters.clone(), front.watches.clone());
        let (events, rx) = broadcast::channel(4);
        let feed = Feed::from_parts(Viewer::Owner, rx, 0);
        let (client, hub) = tokio::io::duplex(1 << 20);
        let mut link = Link {
            conn: 1,
            out: Out::Tcp(Box::new(hub)),
            liveness: Liveness::new(Some(Heartbeat::default())),
            tagged_limits: false,
            accepts_files: false,
            unread: None,
            delivery: None,
            delivery_revision: 0,
            upload: None,
            accepts_attachments: false,
            attachments: None,
        };
        let (up, mut up_rx) = mpsc::channel(16);
        let who = Who::Frontend {
            id: "0a1b2c3d".into(),
            owner: anna(),
        };
        let mut changes = devices.subscribe();
        let pages = live.subscribe();
        tokio::spawn(async move {
            relay(
                &who,
                feed,
                pages,
                &mut up_rx,
                &mut link,
                &front,
                &mut changes,
            )
            .await;
        });
        ItemsRig {
            asks,
            live,
            up,
            lines: TokioBufReader::new(client).lines(),
            counters,
            watches,
            _events: events,
            _dir: dir,
        }
    }

    impl ItemsRig {
        async fn send(&self, msg: FrontMsg) {
            self.up.send(Up::Frame(proto::encode(&msg))).await.unwrap();
        }

        async fn watch(&self, session: &str, from: u64) {
            self.send(FrontMsg::Watch {
                session: session.into(),
                from,
            })
            .await;
        }

        async fn ask(&mut self) -> ItemsAsk {
            tokio::time::timeout(WAIT, self.asks.recv())
                .await
                .unwrap()
                .unwrap()
        }

        async fn frame(&mut self) -> HubFrontMsg {
            next(&mut self.lines).await
        }

        /// No frame came before the answer to a `ping`.
        async fn quiet(&mut self) {
            self.send(FrontMsg::Ping).await;
            assert_eq!(self.frame().await, HubFrontMsg::Pong);
        }

        fn publish(&self, page: ItemPage) {
            let _ = self.live.send(Arc::new(LivePage {
                session: S.into(),
                page,
            }));
        }
    }

    fn text(offset: u64) -> Item {
        Item {
            offset,
            index: 0,
            at: None,
            body: ItemBody::AgentText {
                text: format!("at {offset}"),
                answer: None,
            },
        }
    }

    fn page(from: u64, to: u64, offsets: &[u64]) -> ItemPage {
        ItemPage {
            from,
            to,
            items: offsets.iter().copied().map(text).collect(),
            ..ItemPage::default()
        }
    }

    fn answer(ask: ItemsAsk, page: ItemPage) {
        let _ = ask.reply.send(ItemsReply::Page(Arc::new(page)));
    }

    fn catch_up_from(ask: &ItemsAsk) -> u64 {
        assert!(ask.watch && ask.agent.is_none());
        match ask.at {
            PageAt::From { from } => from,
            other => panic!("a read forward, not {other:?}"),
        }
    }

    fn live_of(frame: HubFrontMsg) -> ItemPage {
        match frame {
            HubFrontMsg::Live { session, page } if session == S => page,
            other => panic!("a live page, not {other:?}"),
        }
    }

    fn offsets(page: &ItemPage) -> Vec<u64> {
        page.items.iter().map(|item| item.offset).collect()
    }

    /// A watch from 0 whose first catch-up brought 0..100.
    async fn watching(rig: &mut ItemsRig) {
        rig.watch(S, 0).await;
        let ask = rig.ask().await;
        assert_eq!(catch_up_from(&ask), 0);
        answer(ask, page(0, 100, &[0, 50]));
        let first = live_of(rig.frame().await);
        assert_eq!(
            (first.from, first.to, offsets(&first)),
            (0, 100, vec![0, 50])
        );
    }

    #[tokio::test]
    async fn viewed_without_unread_is_unsupported() {
        let mut rig = items_rig("front-no-unread", 1);
        rig.send(FrontMsg::Viewed {
            epoch: 1,
            slot: 2,
            session: S.into(),
            generation: 3,
            ids: vec![proto::AnswerId {
                offset: 0,
                index: 0,
            }],
        })
        .await;
        assert_eq!(
            rig.frame().await,
            HubFrontMsg::Error {
                code: ErrorCode::Unsupported,
                about: None
            }
        );
        rig.quiet().await;
        assert!(rig.asks.try_recv().is_err());
    }

    #[tokio::test]
    async fn oversized_unread_is_refused_whole() {
        let (client, hub) = tokio::io::duplex(1 << 16);
        let mut link = Link {
            conn: 1,
            out: Out::Tcp(Box::new(hub)),
            liveness: Liveness::new(Some(Heartbeat::default())),
            tagged_limits: false,
            accepts_files: false,
            unread: None,
            delivery: None,
            delivery_revision: 0,
            upload: None,
            accepts_attachments: false,
            attachments: None,
        };
        let mut msg = HubFrontMsg::Unread {
            cursor: Cursor { epoch: 1, seq: 2 },
            revision: 1,
            topics: vec![],
        };
        let mut lines = TokioBufReader::new(client).lines();
        assert!(link.send(&msg).await);
        assert_eq!(next(&mut lines).await, msg);
        if let HubFrontMsg::Unread { topics, .. } = &mut msg {
            topics.push(proto::UnreadTopic {
                slot: 1,
                session: "x".repeat(MAX_DOWN),
                generation: 1,
                count: 0,
                first: None,
                last: None,
                state: proto::UnreadState::Unavailable,
            });
        }
        assert!(!link.send(&msg).await);
        assert_eq!(
            next(&mut lines).await,
            HubFrontMsg::Bye {
                reason: Bye::TooLarge
            }
        );
    }

    #[tokio::test]
    async fn a_lagging_link_catches_up() {
        let mut rig = items_rig("front-items-lag", 2);
        watching(&mut rig).await;
        // Five pages before the relay runs: three are lost to it.
        for n in 1..=5 {
            rig.publish(page(n * 100, n * 100 + 100, &[n * 100]));
        }
        let ask = rig.ask().await;
        assert_eq!(catch_up_from(&ask), 100, "from the window's own cursor");
        answer(ask, page(100, 600, &[100, 200, 300, 400, 500]));
        let caught = live_of(rig.frame().await);
        assert_eq!((caught.from, caught.to), (100, 600));
        assert_eq!(offsets(&caught), [100, 200, 300, 400, 500]);
        rig.quiet().await;
        assert_eq!(rig.counters.view()[4], 1, "lagged once");
        // Live again, contiguous.
        rig.publish(page(600, 700, &[600]));
        let next = live_of(rig.frame().await);
        assert_eq!((next.from, next.to), (600, 700));
        assert_eq!(LIVE_PAGES, 16);
    }

    #[tokio::test]
    async fn a_replaced_watch_ignores_the_old_catch_up() {
        let mut rig = items_rig("front-items-replaced", 16);
        rig.watch(S, 0).await;
        let old = rig.ask().await;
        rig.watch(S, 300).await;
        let new = rig.ask().await;
        assert_eq!(catch_up_from(&new), 300);
        answer(old, page(0, 500, &[0, 100, 200, 300, 400]));
        rig.quiet().await;
        answer(new, page(300, 400, &[300]));
        let first = live_of(rig.frame().await);
        assert_eq!(
            (first.from, first.to, offsets(&first)),
            (300, 400, vec![300])
        );
        assert!(
            rig.watches.is_watched(S),
            "the old guard went, the new one stays"
        );
    }

    /// C2: a catch-up asked before a reset brings the old log; it is dropped.
    #[tokio::test]
    async fn a_reset_ignores_the_catch_up_before_it() {
        let mut rig = items_rig("front-items-reset", 16);
        watching(&mut rig).await;
        rig.publish(page(200, 300, &[200]));
        let before = rig.ask().await;
        assert_eq!(catch_up_from(&before), 100);
        rig.publish(ItemPage {
            reset: true,
            ..ItemPage::default()
        });
        let reset = live_of(rig.frame().await);
        assert!(reset.reset && reset.items.is_empty());
        let again = rig.ask().await;
        assert_eq!(catch_up_from(&again), 0, "the next catch-up is from 0");
        answer(before, page(100, 300, &[100, 200]));
        rig.quiet().await;
        answer(again, page(0, 50, &[0]));
        let fresh = live_of(rig.frame().await);
        assert_eq!((fresh.from, fresh.to, offsets(&fresh)), (0, 50, vec![0]));
    }

    /// C6: live pages wait for the first catch-up, which may refuse.
    #[tokio::test]
    async fn live_pages_wait_for_the_first_catch_up() {
        let mut rig = items_rig("front-items-confirm", 16);
        rig.watch(S, 0).await;
        let ask = rig.ask().await;
        rig.publish(page(0, 100, &[0]));
        rig.quiet().await;
        let _ = ask.reply.send(ItemsReply::Failed(ReadError::Unknown));
        assert_eq!(
            rig.frame().await,
            HubFrontMsg::WatchEnded {
                session: S.into(),
                why: ReadError::Unknown
            }
        );
        rig.quiet().await;
        assert!(!rig.watches.is_watched(S));

        // A page that came meanwhile is read after the first catch-up.
        rig.watch(S, 0).await;
        let ask = rig.ask().await;
        rig.publish(page(100, 200, &[100]));
        rig.quiet().await;
        answer(ask, page(0, 100, &[0]));
        assert_eq!(live_of(rig.frame().await).to, 100);
        let again = rig.ask().await;
        assert_eq!(catch_up_from(&again), 100);
    }

    #[tokio::test]
    async fn the_17th_watch_is_too_many_and_the_5th_read_is_busy() {
        let mut rig = items_rig("front-items-limits", 16);
        let session = |n: u64| format!("{n:08x}-0000-4000-8000-000000000000");
        for n in 0..MAX_WATCHES as u64 {
            rig.watch(&session(n), 0).await;
        }
        rig.watch(&session(99), 0).await;
        assert_eq!(
            rig.frame().await,
            HubFrontMsg::WatchEnded {
                session: session(99),
                why: ReadError::TooMany
            }
        );
        // The same session again is no new watch.
        rig.watch(&session(0), 10).await;
        rig.quiet().await;
        assert_eq!(rig.counters.view()[1], 1);

        // Four catch-ups are out: a read now is busy.
        let mut asks = Vec::new();
        for _ in 0..MAX_LINK_READS {
            asks.push(rig.ask().await);
        }
        rig.send(FrontMsg::ReadItems {
            req: 7,
            session: S.into(),
            agent: None,
            at: PageAt::Before { to: None },
        })
        .await;
        assert_eq!(
            rig.frame().await,
            HubFrontMsg::ItemsFailed {
                req: 7,
                why: ReadError::Busy
            }
        );
        assert_eq!(rig.counters.view()[0], 1);
        // Ids the agent would refuse never leave the link.
        for (session, agent) in [("../x", None), (S, Some("../y"))] {
            rig.send(FrontMsg::ReadItems {
                req: 8,
                session: session.into(),
                agent: agent.map(str::to_owned),
                at: PageAt::From { from: 0 },
            })
            .await;
            assert_eq!(
                rig.frame().await,
                HubFrontMsg::Error {
                    code: ErrorCode::Malformed,
                    about: None
                }
            );
        }
    }

    #[tokio::test]
    async fn a_read_goes_out_with_its_req() {
        let mut rig = items_rig("front-items-read", 16);
        rig.send(FrontMsg::ReadItems {
            req: 9,
            session: S.into(),
            agent: Some("a0000000000000002".into()),
            at: PageAt::From { from: 0 },
        })
        .await;
        let read = rig.ask().await;
        assert!(!read.watch);
        assert_eq!(read.agent.as_deref(), Some("a0000000000000002"));
        answer(read, page(0, 10, &[0]));
        let HubFrontMsg::Items { req: 9, page } = rig.frame().await else {
            panic!("items");
        };
        assert_eq!(offsets(&page), [0]);
        rig.send(FrontMsg::ReadItems {
            req: 10,
            session: S.into(),
            agent: None,
            at: PageAt::Before { to: None },
        })
        .await;
        let read = rig.ask().await;
        let _ = read.reply.send(ItemsReply::Failed(ReadError::NoAnswer));
        assert_eq!(
            rig.frame().await,
            HubFrontMsg::ItemsFailed {
                req: 10,
                why: ReadError::NoAnswer
            }
        );
        // The actor dropped the ask: unavailable.
        rig.send(FrontMsg::ReadItems {
            req: 11,
            session: S.into(),
            agent: None,
            at: PageAt::From { from: 0 },
        })
        .await;
        drop(rig.ask().await);
        assert_eq!(
            rig.frame().await,
            HubFrontMsg::ItemsFailed {
                req: 11,
                why: ReadError::Unavailable
            }
        );
    }

    // TASK-107: actions of one link.

    use cctg_front::fleet::{Behavior, InteractionKey};

    /// A relay whose action asks come out on `actions`; frames in on `up`,
    /// out on `lines`. The link's record is enrolled (and revocable).
    struct ActionsRig {
        actions: mpsc::Receiver<ActionAsk>,
        up: mpsc::Sender<Up>,
        lines: Lines<TokioBufReader<DuplexStream>>,
        devices: Devices,
        id: String,
        names: Names,
        _events: broadcast::Sender<Arc<Envelope>>,
        _dir: TempDir,
    }

    fn actions_rig(name: &str, team: bool) -> ActionsRig {
        let dir = TempDir::new(name);
        let devices = Devices::open(dir.path(), None).unwrap();
        let code = devices.mint_frontend_code(anna(), "Анна").unwrap();
        let joined = devices
            .join_as(&code, "desk", wire::Role::Frontend)
            .unwrap();
        let mut front = front(&devices, Bus::new(4, Instant::now()));
        if team {
            front.allowlist = [anna().expose(), 7_319_402_519].into_iter().collect();
        }
        let (actions, rx) = mpsc::channel(8);
        front.actions = actions;
        let names = front.names.clone();
        let (events, rx_events) = broadcast::channel(4);
        let feed = Feed::from_parts(Viewer::Owner, rx_events, 0);
        let (client, hub) = tokio::io::duplex(1 << 20);
        let mut link = Link {
            conn: 1,
            out: Out::Tcp(Box::new(hub)),
            liveness: Liveness::new(Some(Heartbeat::default())),
            tagged_limits: false,
            accepts_files: false,
            unread: None,
            delivery: None,
            delivery_revision: 0,
            upload: None,
            accepts_attachments: false,
            attachments: None,
        };
        let (up, mut up_rx) = mpsc::channel(16);
        let who = Who::Frontend {
            id: joined.id.clone(),
            owner: anna(),
        };
        let mut changes = devices.subscribe();
        let pages = front.live.subscribe();
        tokio::spawn(async move {
            relay(
                &who,
                feed,
                pages,
                &mut up_rx,
                &mut link,
                &front,
                &mut changes,
            )
            .await;
        });
        ActionsRig {
            actions: rx,
            up,
            lines: TokioBufReader::new(client).lines(),
            devices,
            id: joined.id,
            names,
            _events: events,
            _dir: dir,
        }
    }

    impl ActionsRig {
        async fn send(&self, msg: FrontMsg) {
            self.up.send(Up::Frame(proto::encode(&msg))).await.unwrap();
        }

        async fn frame(&mut self) -> HubFrontMsg {
            next(&mut self.lines).await
        }

        async fn ask(&mut self) -> ActionAsk {
            tokio::time::timeout(WAIT, self.actions.recv())
                .await
                .unwrap()
                .unwrap()
        }
    }

    fn submit(op: u64) -> FrontMsg {
        FrontMsg::Submit {
            op,
            session: S.into(),
            text: "hi".into(),
            echo: None,
        }
    }

    #[tokio::test]
    async fn an_action_is_forwarded_and_acked() {
        let mut rig = actions_rig("front-actions", false);
        rig.send(submit(7)).await;
        let ask = rig.ask().await;
        assert_eq!(ask.frontend, rig.id);
        assert_eq!(ask.by, None, "no name outside a team");
        assert_eq!(ask.op, 7);
        let Action::Submit { session, text, .. } = ask.action else {
            panic!("a submit");
        };
        assert_eq!((session.as_str(), text.as_str()), (S, "hi"));
        let _ = ask.reply.send(ActionOutcome::Accepted);
        assert_eq!(
            rig.frame().await,
            HubFrontMsg::ActionAck {
                op: 7,
                outcome: ActionOutcome::Accepted
            }
        );
    }

    /// TASK-112: an `interrupt` frame is forwarded as an action and acked;
    /// a malformed session id is an error, never forwarded.
    #[tokio::test]
    async fn an_interrupt_is_forwarded_and_acked() {
        let mut rig = actions_rig("front-interrupt", false);
        rig.send(FrontMsg::Interrupt {
            op: 9,
            session: S.into(),
        })
        .await;
        let ask = rig.ask().await;
        assert_eq!(ask.op, 9);
        let Action::Interrupt { session } = ask.action else {
            panic!("an interrupt");
        };
        assert_eq!(session, S);
        let _ = ask.reply.send(ActionOutcome::Accepted);
        assert_eq!(
            rig.frame().await,
            HubFrontMsg::ActionAck {
                op: 9,
                outcome: ActionOutcome::Accepted
            }
        );
        rig.send(FrontMsg::Interrupt {
            op: 10,
            session: "../x".into(),
        })
        .await;
        assert!(matches!(
            rig.frame().await,
            HubFrontMsg::Error {
                code: ErrorCode::Malformed,
                ..
            }
        ));
        assert!(rig.actions.try_recv().is_err(), "never forwarded");
    }

    #[tokio::test]
    async fn a_team_action_carries_the_display_name() {
        let mut rig = actions_rig("front-actions-team", true);
        rig.names.note(anna(), Some("Anna K"));
        rig.send(submit(1)).await;
        let ask = rig.ask().await;
        assert_eq!(ask.by.as_deref(), Some("Anna K"));
    }

    #[tokio::test]
    async fn a_malformed_action_is_an_error_and_never_forwarded() {
        let mut rig = actions_rig("front-actions-bad", false);
        for msg in [
            FrontMsg::Submit {
                op: 1,
                session: "../x".into(),
                text: "hi".into(),
                echo: None,
            },
            FrontMsg::Submit {
                op: 2,
                session: S.into(),
                text: "x".repeat(MAX_SUBMIT_TEXT + 1),
                echo: None,
            },
            FrontMsg::Decide {
                op: 3,
                key: InteractionKey("nope".into()),
                behavior: Behavior::Allow,
            },
            FrontMsg::Answer {
                op: 4,
                key: InteractionKey("p1".into()),
                reply: proto::QuestionReply::Terminal,
            },
            // TASK-112: an echo token outside [a-z0-9]{1,32}.
            FrontMsg::Submit {
                op: 5,
                session: S.into(),
                text: "hi".into(),
                echo: Some("NOT-HEX!".into()),
            },
            FrontMsg::Submit {
                op: 6,
                session: S.into(),
                text: "hi".into(),
                echo: Some("a".repeat(33)),
            },
        ] {
            rig.send(msg).await;
            assert_eq!(
                rig.frame().await,
                HubFrontMsg::Error {
                    code: ErrorCode::Malformed,
                    about: None
                }
            );
        }
        assert!(rig.actions.try_recv().is_err(), "nothing forwarded");
    }

    #[tokio::test]
    async fn an_untaken_action_is_unknown() {
        let mut rig = actions_rig("front-actions-closed", false);
        // The actor is gone: the ask channel is closed.
        drop(std::mem::replace(&mut rig.actions, mpsc::channel(1).1));
        rig.send(submit(9)).await;
        assert_eq!(
            rig.frame().await,
            HubFrontMsg::ActionAck {
                op: 9,
                outcome: ActionOutcome::Unknown
            }
        );
    }

    #[tokio::test]
    async fn a_revoked_record_acts_never() {
        let mut rig = actions_rig("front-actions-revoked", false);
        assert!(rig.devices.revoke(&rig.id).is_some());
        rig.send(submit(3)).await;
        // The link answers `unknown` or is closed by the revoke watch; the
        // action never reaches the actor.
        match rig.frame().await {
            HubFrontMsg::ActionAck {
                op: 3,
                outcome: ActionOutcome::Unknown,
            }
            | HubFrontMsg::Bye {
                reason: Bye::Revoked,
            } => {}
            other => panic!("an ack or a bye, not {other:?}"),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(rig.actions.try_recv().is_err(), "nothing forwarded");
    }
}
