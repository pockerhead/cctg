//! Hub ingress: the agent TCP link and the hook HTTP endpoint.
//!
//! Both check the secret before anything else ([`Devices`]: the shared
//! secret while it is on, and the secrets of enrolled devices, TASK-045)
//! and hand what they accept to the hub over bounded channels
//! ([`AgentEvent`], [`HookPost`]). A revoked device loses its agent links
//! and its waiting hooks at once, its other hooks from the next request on.
//! `POST /v1/join` is the one request without a secret: its join code is
//! the credential.
//! Either can take its connections over TLS ([`Listener::tls`], TASK-035):
//! the handshake runs in the connection's own task, within its time limit,
//! so a slow client never holds up accepting others. A connection that
//! closes before its first byte (a health probe, a port scan) or fails its
//! TLS handshake is logged at debug level only.
//! Nothing here logs message contents, paths or the secret: log lines carry
//! the connection number, the peer address and fixed text only.
//!
//! An agent that registered with `heartbeat` (TASK-049) gets a `ping` when
//! the hub wrote nothing to it for [`Heartbeat::interval`], and is unbound
//! like a closed connection when nothing came from it for
//! [`Heartbeat::timeout`].
//!
//! A frontend secret (TASK-097) on the agent listener opens the frontend
//! link (TASK-101, `hub::front`) when the hub runs one; its agent place is
//! given back first. Without it the secret is refused as before.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cctg_front::proto::{self, Bye, HubFrontMsg};
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf, WriteHalf,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

pub(super) mod replies;
use super::answers::pool::{Lane, Lease, Pool};
use super::devices::{Devices, JoinError, Who};
use super::front::{self, Front, Out};
use crate::tls::{Acceptor, Incoming, ReadTask, Stream};
use crate::wire::{
    self, AgentMsg, Beat, Behavior, EventId, HOOK_PATH, Heartbeat, HookEvent, HookPost, HubMsg,
    JOIN_PATH, JoinAnswer, Liveness, MAX_HOOK_BODY, MAX_JOIN_BODY, PERMISSION_PATH, PING_PATH,
    PermissionAnswer, PermissionPost, QUESTION_PATH, QuestionAnswer, QuestionPost, Register,
    Rejection, WireError,
};

/// Time an agent has from its TCP connect to finish the TLS handshake (when
/// there is one), `hello` and `register`: one deadline for all of it.
pub(super) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Time a hook has from its TCP connect to deliver its whole request, TLS
/// handshake included.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
pub(super) const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_AGENTS: usize = 256;
/// Agent connections that have not authenticated yet; one more is closed at
/// once (the listeners may face the internet, TASK-035).
const MAX_PENDING_AGENTS: usize = 16;
/// Of those, from one peer address: one source cannot take them all.
const MAX_PENDING_AGENTS_PER_PEER: usize = 4;
/// Longest `hello` line: read before the secret is checked. A secret longer
/// than about 4000 characters cannot authenticate.
pub(super) const MAX_HELLO_LINE: usize = 4 * 1024;
/// A wrong secret or join code is answered only after this pause (both
/// listeners).
pub(super) const AUTH_FAIL_DELAY: Duration = Duration::from_millis(250);
const MAX_HOOK_REQUESTS: usize = 64;
/// Hook requests of one peer address still before their secret (the
/// request is read whole by then: a few hundred milliseconds at most).
const MAX_PENDING_HOOKS_PER_PEER: usize = 16;
/// What arrives before the secret (scanners, a wrong version, a wrong
/// secret) warns at most once per peer address in this time; the rest of
/// it is logged at debug level.
const NOISE_WARN_EVERY: Duration = Duration::from_secs(60);
/// Peer addresses remembered for that; beyond them, debug only.
const NOISE_PEERS: usize = 1024;
/// `PermissionRequest` and `AskUserQuestion` hooks waiting for an answer at
/// a time; one more gets no decision at once. They do not count against
/// [`MAX_HOOK_REQUESTS`].
pub const MAX_PERMISSION_WAITS: usize = 16;
/// Longest wait for the hub's answer to a `PermissionRequest` hook. The slot
/// actor gives up earlier (`slots::HOOK_ANSWER_WAIT`); this only bounds a
/// request the actor never answers.
pub const PERMISSION_WAIT_CAP: Duration =
    super::slots::HOOK_ANSWER_WAIT.saturating_add(Duration::from_secs(5));
/// Longest wait for the hub's answers to an `AskUserQuestion` hook; the slot
/// actor gives up earlier (`slots::QUESTION_WAIT`).
pub const QUESTION_WAIT_CAP: Duration = Duration::from_secs(305);
const MAX_HEAD: usize = 8 * 1024;
const TO_AGENT_QUEUE: usize = 64;
/// How long, and how much, a rejected peer's unread input is drained.
const LINGER: Duration = Duration::from_millis(250);
const LINGER_BYTES: usize = MAX_HEAD + MAX_HOOK_BODY;
/// A re-sent POST arrives within the hook's own lifetime (seconds, at most
/// its timeout), so ten minutes is ample; the size cap bounds memory.
pub const DEDUP_TTL: Duration = Duration::from_secs(10 * 60);
pub const DEDUP_MAX: usize = 4096;

/// A warning for the first pre-authentication failure of a peer address in
/// [`NOISE_WARN_EVERY`], debug for the rest (TASK-035: listeners may face
/// the internet, and scanners must not drown real warnings).
macro_rules! pre_auth {
    ($gate:expr, $peer:expr, $($arg:tt)+) => {
        if $gate.warns($peer.ip()) {
            warn!($($arg)+)
        } else {
            debug!($($arg)+)
        }
    };
}
pub(super) use pre_auth;

/// When each peer address last got a pre-authentication warning.
#[derive(Clone, Default)]
pub(super) struct WarnGate(Arc<Mutex<HashMap<IpAddr, Instant>>>);

impl WarnGate {
    pub(super) fn warns(&self, ip: IpAddr) -> bool {
        let Ok(mut last) = self.0.lock() else {
            return false;
        };
        let now = Instant::now();
        let quiet = |at: &Instant| now.duration_since(*at) < NOISE_WARN_EVERY;
        if last.len() >= NOISE_PEERS {
            last.retain(|_, at| quiet(at));
        }
        match last.get(&ip.to_canonical()) {
            Some(at) if quiet(at) => false,
            _ if last.len() >= NOISE_PEERS => false,
            _ => {
                last.insert(ip.to_canonical(), now);
                true
            }
        }
    }
}

/// Places for connections before their secret, counted per peer address.
#[derive(Clone)]
pub(super) struct PerPeer {
    limit: usize,
    taken: Arc<Mutex<HashMap<IpAddr, usize>>>,
}

impl PerPeer {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            limit,
            taken: Arc::default(),
        }
    }

    /// A place for `ip`; `None` when it holds `limit` already.
    pub(super) fn take(&self, ip: IpAddr) -> Option<PeerPlace> {
        let ip = ip.to_canonical();
        let mut taken = self.taken.lock().ok()?;
        let count = taken.entry(ip).or_insert(0);
        if *count >= self.limit {
            return None;
        }
        *count += 1;
        Some(PeerPlace {
            ip,
            taken: self.taken.clone(),
        })
    }
}

/// Given back when dropped.
pub(super) struct PeerPlace {
    ip: IpAddr,
    taken: Arc<Mutex<HashMap<IpAddr, usize>>>,
}

impl Drop for PeerPlace {
    fn drop(&mut self) {
        let Ok(mut taken) = self.taken.lock() else {
            return;
        };
        if let Some(count) = taken.get_mut(&self.ip) {
            *count -= 1;
            if *count == 0 {
                taken.remove(&self.ip);
            }
        }
    }
}

/// Binds `addr`.
pub async fn bind(addr: SocketAddr) -> std::io::Result<TcpListener> {
    TcpListener::bind(addr).await
}

/// A bound listener and how it takes connections: plain TCP (a
/// `TcpListener` converts into that) or TLS.
#[derive(Debug)]
pub struct Listener {
    tcp: TcpListener,
    incoming: Incoming,
}

impl From<TcpListener> for Listener {
    fn from(tcp: TcpListener) -> Self {
        Self {
            tcp,
            incoming: Incoming::plain(),
        }
    }
}

impl Listener {
    pub fn tls(tcp: TcpListener, acceptor: Acceptor) -> Self {
        Self {
            tcp,
            incoming: Incoming::tls(acceptor),
        }
    }

    /// With `acceptor`: TLS; without: plain. A non-loopback plain listener
    /// was configured explicitly; say so.
    pub fn new(tcp: TcpListener, acceptor: Option<Acceptor>) -> Self {
        let local = tcp.local_addr().ok();
        match acceptor {
            Some(acceptor) => {
                if let Some(local) = local {
                    info!(%local, "listening with TLS");
                }
                Self::tls(tcp, acceptor)
            }
            None => {
                if let Some(local) = local.filter(|local| !local.ip().is_loopback()) {
                    warn!(%local, "listening beyond loopback: plain TCP, keep it on a private network");
                }
                Self::from(tcp)
            }
        }
    }
}

/// The TLS handshake of an accepted connection (nothing for plain), before
/// `deadline`. `None`: it failed; logged at debug level only (port scans).
async fn open(
    incoming: &Incoming,
    tcp: TcpStream,
    peer: SocketAddr,
    deadline: tokio::time::Instant,
) -> Option<Stream> {
    match tokio::time::timeout_at(deadline, incoming.accept(tcp)).await {
        Ok(Ok(stream)) => Some(stream),
        Ok(Err(error)) => {
            debug!(%peer, kind = ?error.kind(), "TLS handshake failed");
            None
        }
        Err(_) => {
            debug!(%peer, "TLS handshake timed out");
            None
        }
    }
}

/// Transfer ids of frontend files the slots actor cancelled while their
/// frames sat in the link queue (TASK-112): a full queue holds the
/// `file_cancel` back (the actor's `cancel_untold` retry), but the frames
/// queued ahead of it would still complete the file on the agent, which
/// would then publish it into the rebound session. The connection's writer
/// consults this set out of band and drops those frames unsent, so a
/// cancelled file's last chunk never reaches the agent after the cancel
/// decision. A publish grant queued ahead of the `file_cancel` is dropped
/// the same way (TASK-112 QA round 6). An id is forgotten once its
/// `file_cancel` is written; frames of it sent later are dropped by the
/// agent itself.
#[derive(Debug, Clone, Default)]
pub struct CancelledFiles(Arc<Mutex<HashSet<u64>>>);

impl CancelledFiles {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashSet<u64>> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// The slots actor's cancel decision; made before the `file_cancel` is
    /// queued so no frame of the transfer written from then on goes out.
    pub fn cancel(&self, transfer_id: u64) {
        self.lock().insert(transfer_id);
    }

    /// Whether the writer drops `msg` unsent. A `file_cancel` itself always
    /// goes out and forgets its id: the transfer's frames are all behind it
    /// now, and a straggler the worker sent past its cancel flag is dropped
    /// on the agent. A publish grant of a marked transfer is dropped like
    /// its frames (TASK-112 QA round 6): a grant queued ahead of the
    /// `file_cancel` must not reach the agent after the cancel decision —
    /// the agent would publish into the session the link was rebound to.
    pub fn drop_frame(&self, msg: &HubMsg) -> bool {
        match msg {
            HubMsg::FileStart { transfer_id, .. } => self.lock().contains(transfer_id),
            HubMsg::FileChunk(chunk) => self.lock().contains(&chunk.transfer_id),
            HubMsg::FrontFilePublish { transfer_id } => self.lock().contains(transfer_id),
            HubMsg::FileCancel { transfer_id } => {
                self.lock().remove(transfer_id);
                false
            }
            _ => false,
        }
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, transfer_id: u64) -> bool {
        self.lock().contains(&transfer_id)
    }
}

/// What the agent link hands to the hub. `conn` numbers are unique per hub run.
#[derive(Debug)]
pub enum AgentEvent {
    Reply {
        conn: u64,
        received_at: Instant,
        input: replies::ReplyInput,
    },
    Registered {
        conn: u64,
        register: Register,
        /// Dropping it stops outbound traffic, not the connection.
        to_agent: mpsc::Sender<HubMsg>,
        /// Shared with the connection's writer ([`CancelledFiles`]).
        cancelled_files: CancelledFiles,
    },
    /// A Codex session has no Claude hook or Claude PID. Only this
    /// authenticated registration can open its reserved namespace.
    CodexRegistered {
        conn: u64,
        register: Register,
        instance: u64,
        replay: Vec<wire::EventId>,
        to_agent: mpsc::Sender<HubMsg>,
        cancelled_files: CancelledFiles,
    },
    /// A `reply`, `permission_request` or `permission_ack` after registration.
    Message {
        conn: u64,
        /// Captured as soon as the complete frame was read, before delivery
        /// can race with a `/clear` hook on the slots actor's other channel.
        received_at: Instant,
        msg: AgentMsg,
    },
    Disconnected {
        conn: u64,
    },
}

/// Accepts agents until the task is dropped; dropping it also closes every
/// agent connection, which is what a hub restart looks like to an agent.
pub async fn serve_agents(
    listener: impl Into<Listener>,
    auth: impl Into<Devices>,
    events: mpsc::Sender<AgentEvent>,
) {
    serve_agents_with(listener, auth, events, Heartbeat::default()).await;
}

/// [`serve_agents`] with another [`Heartbeat`] (tests use short ones).
pub async fn serve_agents_with(
    listener: impl Into<Listener>,
    auth: impl Into<Devices>,
    events: mpsc::Sender<AgentEvent>,
    heartbeat: Heartbeat,
) {
    serve_agents_inner(listener, auth, events, heartbeat, None, MAX_AGENTS, None).await;
}

/// [`serve_agents`] that also takes frontend links (TASK-101) on the same
/// listener.
pub async fn serve_agents_and_frontends(
    listener: impl Into<Listener>,
    auth: impl Into<Devices>,
    events: mpsc::Sender<AgentEvent>,
    front: Front,
) {
    serve_agents_inner(
        listener,
        auth,
        events,
        Heartbeat::default(),
        Some(front),
        MAX_AGENTS,
        None,
    )
    .await;
}

pub(super) async fn serve_reply_agents(
    listener: impl Into<Listener>,
    auth: impl Into<Devices>,
    events: mpsc::Sender<AgentEvent>,
    front: Option<Front>,
    pool: Pool,
    heartbeat: Heartbeat,
) {
    serve_agents_inner(
        listener,
        auth,
        events,
        heartbeat,
        front,
        MAX_AGENTS,
        Some(pool),
    )
    .await;
}

async fn serve_agents_inner(
    listener: impl Into<Listener>,
    auth: impl Into<Devices>,
    events: mpsc::Sender<AgentEvent>,
    heartbeat: Heartbeat,
    front: Option<Front>,
    max_agents: usize,
    answers: Option<Pool>,
) {
    let Listener {
        tcp: listener,
        incoming,
    } = listener.into();
    let devices = auth.into();
    let slots = Arc::new(Semaphore::new(max_agents));
    let pending = Arc::new(Semaphore::new(MAX_PENDING_AGENTS));
    let per_peer = PerPeer::new(MAX_PENDING_AGENTS_PER_PEER);
    let gate = WarnGate::default();
    let next_conn = AtomicU64::new(1);
    let mut sessions = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        warn!(kind = ?error.kind(), "agent accept failed");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                // Closed at once: not yet authenticated connections are few,
                // and fewer from one address.
                let Some(peer_place) = per_peer.take(peer.ip()) else {
                    debug!(%peer, "too many unauthenticated agent connections from one address; closed");
                    continue;
                };
                let Ok(unauthenticated) = pending.clone().try_acquire_owned() else {
                    debug!(%peer, "too many unauthenticated agent connections; closed");
                    continue;
                };
                let Ok(permit) = slots.clone().try_acquire_owned() else {
                    pre_auth!(gate, peer, %peer, "too many agent connections; refused");
                    continue;
                };
                let answers=answers.clone();
                let conn = next_conn.fetch_add(1, Ordering::Relaxed);
                let (devices, events, incoming, gate, front) = (
                    devices.clone(),
                    events.clone(),
                    incoming.clone(),
                    gate.clone(),
                    front.clone(),
                );
                let deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
                sessions.spawn(async move {
                    let mut link = None;
                    if let Some(stream) = open(&incoming, stream, peer, deadline).await {
                        let handshake = Handshake {
                            deadline,
                            unauthenticated,
                            peer_place,
                            gate,
                        };
                        link = agent_session(
                            stream,
                            peer,
                            conn,
                            &devices,
                            &events,
                            handshake,
                            heartbeat,
                            front.as_ref(),
                            answers,
                        )
                        .await;
                    }
                    // A frontend holds no agent place.
                    drop(permit);
                    if let (Some(link), Some(front)) = (link, front) {
                        front_link(conn, peer, link, front).await;
                    }
                });
            }
            Some(_) = sessions.join_next() => {}
        }
    }
}

async fn write_hub_msg<W: AsyncWrite + Unpin>(
    write: &mut W,
    msg: &HubMsg,
) -> Result<(), WireError> {
    tokio::time::timeout(WRITE_TIMEOUT, wire::write_msg(write, msg))
        .await
        .unwrap_or(Err(WireError::Io(std::io::ErrorKind::TimedOut)))
}

async fn reject(write: &mut (impl AsyncWrite + Unpin), reason: Rejection) {
    let _ = write_hub_msg(write, &HubMsg::Rejected { reason }).await;
    let _ = write.shutdown().await;
}

/// Closing a socket with unread input sends a reset, which can destroy the
/// answer just written. Discard a bounded amount of input first.
async fn linger(read: &mut (impl AsyncRead + Unpin)) {
    let drain = async {
        let mut chunk = [0u8; 4096];
        let mut total = 0;
        while total < LINGER_BYTES {
            match read.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => total += n,
            }
        }
    };
    let _ = tokio::time::timeout(LINGER, drain).await;
}

/// A connection whose `hello` carried a frontend secret, handed from the
/// agent handshake to the frontend link.
struct FrontLink {
    /// Holds what was read past `hello` already.
    reader: BufReader<ReadHalf<Stream>>,
    write: WriteHalf<Stream>,
    who: Who,
    deadline: tokio::time::Instant,
}

/// What a `hello` opens.
enum Handoff {
    Agent(Who, Box<Register>, Option<(u64, Vec<wire::EventId>)>),
    Frontend(Who),
}

/// The frontend link of `link`, in one of [`front::MAX_FRONT_LINKS`]
/// places; `bye{busy}` without one.
async fn front_link(conn: u64, peer: SocketAddr, link: FrontLink, front: Front) {
    let FrontLink {
        reader,
        mut write,
        who,
        deadline,
    } = link;
    let Ok(place) = front.cap.clone().try_acquire_owned() else {
        info!(conn, %peer, "too many frontend links; refused");
        let mut frame = proto::encode(&HubFrontMsg::Bye { reason: Bye::Busy });
        frame.push(b'\n');
        let _ = tokio::time::timeout(WRITE_TIMEOUT, async {
            write.write_all(&frame).await?;
            write.shutdown().await
        })
        .await;
        return;
    };
    let (tx, rx) = mpsc::channel(16);
    let reader = ReadTask::spawn(front::read_front_lines(reader, tx));
    front::run_link(
        conn,
        peer,
        who,
        deadline,
        rx,
        Out::Tcp(Box::new(write)),
        front,
    )
    .await;
    reader.stop().await;
    drop(place);
}

/// The pre-authentication part of an agent connection: its deadline and its
/// places among the [`MAX_PENDING_AGENTS`] and those of its peer address,
/// given back when it ends.
struct Handshake {
    deadline: tokio::time::Instant,
    unauthenticated: OwnedSemaphorePermit,
    peer_place: PeerPlace,
    gate: WarnGate,
}

#[allow(clippy::too_many_arguments)]
async fn agent_session(
    stream: Stream,
    peer: SocketAddr,
    conn: u64,
    devices: &Devices,
    events: &mpsc::Sender<AgentEvent>,
    pre_auth: Handshake,
    heartbeat: Heartbeat,
    front: Option<&Front>,
    answers: Option<Pool>,
) -> Option<FrontLink> {
    let (read, mut write) = tokio::io::split(stream);
    let mut reader = BufReader::new(read);
    let mut line = Vec::new();
    // Before the check: a revoke right after it is still seen.
    let mut changes = devices.subscribe();

    let handshake = tokio::time::timeout_at(pre_auth.deadline, async {
        // Read before the secret is checked: a short line only.
        match wire::read_line_max(&mut reader, &mut line, MAX_HELLO_LINE).await {
            Ok(()) => {}
            // Closed before its first byte: a probe, not an agent.
            Err(WireError::Closed) if line.is_empty() => return Ok(None),
            Err(_) => return Err(Rejection::Protocol),
        }
        let who = match wire::decode::<AgentMsg>(&line) {
            Ok(AgentMsg::Hello { secret: offered }) => devices.check(offered.expose().as_bytes()),
            Err(WireError::Version) => return Err(Rejection::Version),
            _ => None,
        };
        let Some(who) = who else {
            return Err(Rejection::Auth);
        };
        // A frontend secret is no agent: its own link (TASK-101) when the
        // hub runs one.
        if matches!(who, Who::Frontend { .. }) {
            return if front.is_some() {
                Ok(Some(Handoff::Frontend(who)))
            } else {
                Err(Rejection::Auth)
            };
        }
        line.clear();
        wire::read_line(&mut reader, &mut line)
            .await
            .map_err(|_| Rejection::Protocol)?;
        let result = match wire::decode::<AgentMsg>(&line) {
            Ok(AgentMsg::Register(register))
                if wire::codex_thread(&register.session_id).is_none() =>
            {
                Ok(Some(Handoff::Agent(who, Box::new(register), None)))
            }
            Ok(AgentMsg::RegisterCodex {
                register,
                instance,
                replay,
            }) if replay.len() <= wire::MAX_REPLAY_TURNS
                && wire::codex_thread(&register.session_id).is_some()
                && register.claude_pid.is_none()
                && !register.cwd.is_empty() =>
            {
                Ok(Some(Handoff::Agent(
                    who,
                    Box::new(register),
                    Some((instance, replay)),
                )))
            }
            Err(WireError::Version) => Err(Rejection::Version),
            _ => Err(Rejection::Protocol),
        };
        line.clear();
        result
    })
    .await;
    let (who, mut register, codex) = match handshake {
        Ok(Ok(Some(Handoff::Agent(who, register, codex)))) => (who, *register, codex),
        Ok(Ok(Some(Handoff::Frontend(who)))) => {
            drop(pre_auth.unauthenticated);
            drop(pre_auth.peer_place);
            return Some(FrontLink {
                reader,
                write,
                who,
                deadline: pre_auth.deadline,
            });
        }
        Ok(Ok(None)) => {
            debug!(conn, %peer, "connection closed before its first byte");
            return None;
        }
        Ok(Err(reason)) => {
            pre_auth!(pre_auth.gate, peer, conn, %peer, ?reason, "agent rejected");
            if reason == Rejection::Auth {
                // No fast guessing; the place stays taken meanwhile.
                tokio::time::sleep(AUTH_FAIL_DELAY).await;
            }
            reject(&mut write, reason).await;
            linger(&mut reader).await;
            return None;
        }
        Err(_) => {
            pre_auth!(pre_auth.gate, peer, conn, %peer, "agent handshake timed out");
            return None;
        }
    };
    drop(pre_auth.unauthenticated);
    drop(pre_auth.peer_place);

    // Whose device it is decides whose private chat shows its session
    // (TASK-063); never taken from the wire.
    register.enrolled = match &who {
        Who::Device(id) => Some(id.clone()),
        Who::Shared | Who::Frontend { .. } => None,
    };
    let session = short(&register.session_id).to_owned();
    let mut liveness = Liveness::new(register.heartbeat.then_some(heartbeat));
    let (to_agent, mut outbound) = mpsc::channel(TO_AGENT_QUEUE);
    let cancelled_files = CancelledFiles::default();
    let reply_permits = (register.reply_permits && answers.is_some()).then(wire::random_u64);
    let close = Arc::new(tokio::sync::Notify::new());
    let replies = answers.map(|pool| replies::Reader {
        pool,
        link: reply_permits,
        port: Default::default(),
        outbound: to_agent.clone(),
        close: close.clone(),
        last_id: None,
    });
    let registered = match codex {
        Some((instance, replay)) => AgentEvent::CodexRegistered {
            conn,
            register,
            instance,
            replay,
            to_agent,
            cancelled_files: cancelled_files.clone(),
        },
        None => AgentEvent::Registered {
            conn,
            register,
            to_agent,
            cancelled_files: cancelled_files.clone(),
        },
    };
    // This hub takes files from agents (TASK-032), also as albums (TASK-059),
    // keeps a heartbeat with those that want one (TASK-049), and grants the
    // publish of a saved frontend file (TASK-112).
    let answer = HubMsg::Registered {
        files: true,
        heartbeat: true,
        albums: true,
        reply_permits,
        file_grant: true,
    };
    if events.send(registered).await.is_err() || write_hub_msg(&mut write, &answer).await.is_err() {
        return None;
    }
    liveness.said();
    info!(conn, session, "agent registered");

    let (frames_tx, mut frames) = mpsc::channel(TO_AGENT_QUEUE);
    let reader_task = ReadTask::spawn(read_agent_frames(reader, frames_tx, replies));
    let mut outbound_open = true;
    loop {
        let next_beat = liveness.next();
        tokio::select! {
            frame = frames.recv() => {
                if frame.is_some() {
                    liveness.heard();
                }
                match frame {
                    Some((_, Ok(Frame::Other(AgentMsg::Ping)))) => {}
                    Some((received_at, Ok(Frame::Reply(input))))=>{
                        // No waiting for actor space, a permit, or disk. Drop
                        // returns busy (legacy: close this connection only).
                        let _=events.try_send(AgentEvent::Reply{conn,received_at,input});
                    }
                    Some((received_at, Ok(Frame::Other(
                        msg @ (AgentMsg::Reply { .. }
                        | AgentMsg::PermissionRequest(_)
                        | AgentMsg::PermissionAck { .. }
                        | AgentMsg::TranscriptChunk { .. }
                        | AgentMsg::ConsoleKeyWritten { .. }
                        | AgentMsg::ConsoleCommandTyped { .. }
                        | AgentMsg::UpdateAnswer { .. }
                        | AgentMsg::FileOffer { .. }
                        | AgentMsg::FileChunk(_)
                        | AgentMsg::FrontFileDone { .. }
                        | AgentMsg::FrontFileReady { .. }
                        | AgentMsg::SessionAnswer { .. }
                        | AgentMsg::Codex { .. }
                        | AgentMsg::ShellState { .. }
                        | AgentMsg::StatusLine { .. }
                        | AgentMsg::SandboxAnswer { .. }),
                    )))) => {
                        if events.send(AgentEvent::Message { conn, received_at, msg }).await.is_err() {
                            break;
                        }
                    }
                    Some((_, Ok(_))) => warn!(conn, "agent repeated its handshake; ignored"),
                    Some((_, Err(WireError::Version))) => {
                        warn!(conn, "agent changed protocol version; closing");
                        reject(&mut write, Rejection::Version).await;
                        break;
                    }
                    Some((_, Err(error @ (WireError::Closed | WireError::TooLong | WireError::Io(_))))) => {
                        debug!(conn, %error, "agent link ended");
                        break;
                    }
                    Some((_, Err(error))) => warn!(conn, %error, "agent line ignored"),
                    None => break,
                }
            }
            ()=close.notified()=>break,
            msg = outbound.recv(), if outbound_open => match msg {
                Some(msg) => {
                    // Frames of a transfer the slots actor cancelled while
                    // they waited here never go out (TASK-112): the agent
                    // must not complete a file whose session generation is
                    // over. This check is a publish grant's commit point
                    // (TASK-112 QA round 7): past it the grant is as good as
                    // on the wire — a destination change the hub processes
                    // during the write below is indistinguishable from one
                    // processed after the frame reached TCP, and revoking it
                    // would take a lock held across an await.
                    if cancelled_files.drop_frame(&msg) {
                        debug!(conn, "frame of a cancelled file dropped");
                        continue;
                    }
                    if write_hub_msg(&mut write, &msg).await.is_err() {
                        break;
                    }
                    liveness.said();
                }
                None => outbound_open = false,
            },
            beat = wire::beat(next_beat) => match beat {
                Beat::Ping => {
                    if write_hub_msg(&mut write, &HubMsg::Ping).await.is_err() {
                        break;
                    }
                    liveness.said();
                }
                // A frame read meanwhile goes first.
                Beat::Dead if !frames.is_empty() => {}
                Beat::Dead => {
                    info!(conn, session, "agent silent past the heartbeat timeout; unbinding");
                    break;
                }
            },
            () = revoked(&mut changes, devices, &who) => {
                info!(conn, session, "agent of a revoked device; link closed");
                break;
            }
        }
    }
    reader_task.stop().await;
    let _ = events.send(AgentEvent::Disconnected { conn }).await;
    info!(conn, session, "agent disconnected");
    None
}

enum Frame {
    Other(AgentMsg),
    Reply(replies::ReplyInput),
}

async fn read_agent_frames(
    mut reader: BufReader<ReadHalf<Stream>>,
    frames: mpsc::Sender<(Instant, Result<Frame, WireError>)>,
    mut replies: Option<replies::Reader>,
) {
    let mut line = Vec::new();
    loop {
        let frame = match wire::read_line(&mut reader, &mut line).await {
            Ok(()) => {
                let at = Instant::now();
                let msg = match (wire::decode::<AgentMsg>(&line), &mut replies) {
                    (Ok(msg), Some(reader)) => match reader.frame(msg) {
                        Some(frame) => Ok(frame),
                        None => {
                            line.clear();
                            continue;
                        }
                    },
                    (other, _) => other.map(Frame::Other),
                };
                (at, msg)
            }
            Err(error) => {
                let _ = frames.send((Instant::now(), Err(error))).await;
                return;
            }
        };
        line.clear();
        if frames.send(frame).await.is_err() {
            return;
        }
    }
}

/// Completes when `who` no longer gets in (its device was revoked); never
/// for the shared secret.
async fn revoked(changes: &mut watch::Receiver<u64>, devices: &Devices, who: &Who) {
    loop {
        if changes.changed().await.is_err() {
            return std::future::pending().await;
        }
        if !devices.is_active(who) {
            return;
        }
    }
}

/// First 8 characters: enough to recognise a session in logs.
fn short(session_id: &str) -> &str {
    session_id
        .char_indices()
        .nth(8)
        .map_or(session_id, |(end, _)| &session_id[..end])
}

/// Recently accepted hook event ids, bounded by count and age.
#[derive(Debug)]
pub struct Dedup {
    ttl: Duration,
    max: usize,
    seen: HashSet<EventId>,
    pending: HashMap<EventId, watch::Sender<Option<Status>>>,
    order: VecDeque<(Instant, EventId)>,
}

impl Dedup {
    pub fn new(max: usize, ttl: Duration) -> Self {
        Self {
            ttl,
            max,
            seen: HashSet::new(),
            pending: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    pub fn contains(&mut self, id: &EventId, now: Instant) -> bool {
        self.expire(now);
        self.seen.contains(id)
    }

    pub fn insert(&mut self, id: EventId, now: Instant) {
        if self.seen.insert(id.clone()) {
            self.order.push_back((now, id));
        }
        self.expire(now);
    }

    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    fn expire(&mut self, now: Instant) {
        while let Some((at, _)) = self.order.front() {
            let stale = now.saturating_duration_since(*at) >= self.ttl;
            if !stale && self.order.len() <= self.max {
                break;
            }
            if let Some((_, id)) = self.order.pop_front() {
                self.seen.remove(&id);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    NoContent,
    BadRequest,
    Unauthorized,
    Forbidden,
    NotFound,
    MethodNotAllowed,
    LengthRequired,
    PayloadTooLarge,
    HeaderTooLarge,
    Unavailable,
}

impl Status {
    pub fn code(self) -> u16 {
        match self {
            Self::Ok => 200,
            Self::NoContent => 204,
            Self::BadRequest => 400,
            Self::Unauthorized => 401,
            Self::Forbidden => 403,
            Self::NotFound => 404,
            Self::MethodNotAllowed => 405,
            Self::LengthRequired => 411,
            Self::PayloadTooLarge => 413,
            Self::HeaderTooLarge => 431,
            Self::Unavailable => 503,
        }
    }

    fn reason(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::NoContent => "No Content",
            Self::BadRequest => "Bad Request",
            Self::Unauthorized => "Unauthorized",
            Self::Forbidden => "Forbidden",
            Self::NotFound => "Not Found",
            Self::MethodNotAllowed => "Method Not Allowed",
            Self::LengthRequired => "Length Required",
            Self::PayloadTooLarge => "Content Too Large",
            Self::HeaderTooLarge => "Request Header Fields Too Large",
            Self::Unavailable => "Service Unavailable",
        }
    }
}

/// A `PermissionRequest` hook waiting for the hub's answer.
#[derive(Debug)]
pub struct PermissionAsk {
    pub post: PermissionPost,
    /// `Some`: the answer chosen in Telegram. `None` or dropped: no decision.
    pub answer: oneshot::Sender<Option<Behavior>>,
}

/// An `AskUserQuestion` `PreToolUse` hook waiting for the answers (TASK-038).
#[derive(Debug)]
pub struct QuestionAsk {
    pub post: QuestionPost,
    /// `Some`: one answer per question, chosen in Telegram. `None` or
    /// dropped: no decision.
    pub answer: oneshot::Sender<Option<Vec<wire::Answered>>>,
}

/// Where waiting hooks go, and how many may wait at a time. `questions`:
/// `None` answers `POST /v1/question` with 404.
struct PermissionWaits {
    asks: mpsc::Sender<PermissionAsk>,
    questions: Option<mpsc::Sender<QuestionAsk>>,
    waiting: Arc<Semaphore>,
}

/// Serves `POST /v1/hook` until the task is dropped. Each accepted, new
/// event id goes to `events` once; a repeat is answered 204 and dropped.
/// `POST /v1/permission` is not served (404): see
/// [`serve_hooks_and_permissions`].
pub async fn serve_hooks(
    listener: impl Into<Listener>,
    auth: impl Into<Devices>,
    events: mpsc::Sender<HookPost>,
) {
    serve(listener.into(), auth.into(), HookSink::Plain(events), None).await;
}

/// [`serve_hooks`] plus `POST /v1/permission`: each such request goes to
/// `asks` and is held open until the hub answers (at most
/// [`PERMISSION_WAIT_CAP`], [`MAX_PERMISSION_WAITS`] at a time). A waiting
/// request never holds up other hook requests.
pub async fn serve_hooks_and_permissions(
    listener: impl Into<Listener>,
    auth: impl Into<Devices>,
    events: mpsc::Sender<HookPost>,
    asks: mpsc::Sender<PermissionAsk>,
) {
    let waits = PermissionWaits {
        asks,
        questions: None,
        waiting: Arc::new(Semaphore::new(MAX_PERMISSION_WAITS)),
    };
    serve(
        listener.into(),
        auth.into(),
        HookSink::Plain(events),
        Some(waits),
    )
    .await;
}

/// [`serve_hooks_and_permissions`] plus `POST /v1/question`: each such
/// request goes to `questions` and is held open until the hub answers (at
/// most [`QUESTION_WAIT_CAP`]). Permission and question hooks share the
/// [`MAX_PERMISSION_WAITS`] places.
pub async fn serve_hooks_and_asks(
    listener: impl Into<Listener>,
    auth: impl Into<Devices>,
    events: mpsc::Sender<HookPost>,
    asks: mpsc::Sender<PermissionAsk>,
    questions: mpsc::Sender<QuestionAsk>,
) {
    let waits = PermissionWaits {
        asks,
        questions: Some(questions),
        waiting: Arc::new(Semaphore::new(MAX_PERMISSION_WAITS)),
    };
    serve(
        listener.into(),
        auth.into(),
        HookSink::Plain(events),
        Some(waits),
    )
    .await;
}

/// The production hook FIFO. A Stop stays ordered with lifecycle hooks;
/// only the HTTP task waits for acceptance, never the actor or another link.
pub(super) struct HookInput {
    pub post: HookPost,
    pub stop: Option<StopAck>,
}

impl From<HookPost> for HookInput {
    fn from(post: HookPost) -> Self {
        Self { post, stop: None }
    }
}

#[derive(Clone)]
enum HookSink {
    Plain(mpsc::Sender<HookPost>),
    Actor(mpsc::Sender<HookInput>, Pool),
}

pub(super) struct StopAck {
    id: EventId,
    dedup: Arc<Mutex<Dedup>>,
    accepted: bool,
    _staging: Lease,
}

impl StopAck {
    pub fn complete(mut self, accepted: bool) {
        self.accepted = accepted;
    }
}

impl Drop for StopAck {
    fn drop(&mut self) {
        // Dropping an unprocessed proposal is a refusal, not a consumed id.
        let mut book = self.dedup.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(result) = book.pending.remove(&self.id) {
            let status = if self.accepted {
                book.insert(self.id.clone(), Instant::now());
                Status::NoContent
            } else {
                Status::Unavailable
            };
            result.send_replace(Some(status));
        }
    }
}

pub(super) async fn serve_admitted(
    listener: impl Into<Listener>,
    auth: impl Into<Devices>,
    events: mpsc::Sender<HookInput>,
    pool: Pool,
    asks: Option<(mpsc::Sender<PermissionAsk>, mpsc::Sender<QuestionAsk>)>,
) {
    let waits = asks.map(|(asks, questions)| PermissionWaits {
        asks,
        questions: Some(questions),
        waiting: Arc::new(Semaphore::new(MAX_PERMISSION_WAITS)),
    });
    serve(
        listener.into(),
        auth.into(),
        HookSink::Actor(events, pool),
        waits,
    )
    .await;
}

async fn serve(
    listener: Listener,
    devices: Devices,
    events: HookSink,
    waits: Option<PermissionWaits>,
) {
    let Listener {
        tcp: listener,
        incoming,
    } = listener;
    let dedup = Arc::new(Mutex::new(Dedup::new(DEDUP_MAX, DEDUP_TTL)));
    let waits = waits.map(Arc::new);
    let slots = Arc::new(Semaphore::new(MAX_HOOK_REQUESTS));
    let per_peer = PerPeer::new(MAX_PENDING_HOOKS_PER_PEER);
    let gate = WarnGate::default();
    let mut requests = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        warn!(kind = ?error.kind(), "hook accept failed");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let Some(peer_place) = per_peer.take(peer.ip()) else {
                    debug!(%peer, "too many hook requests from one address; closed");
                    continue;
                };
                let Ok(permit) = slots.clone().try_acquire_owned() else {
                    pre_auth!(gate, peer, %peer, "too many hook requests; refused");
                    continue;
                };
                let (devices, dedup, events, waits, incoming) = (
                    devices.clone(),
                    dedup.clone(),
                    events.clone(),
                    waits.clone(),
                    incoming.clone(),
                );
                let pre_auth = PreAuth {
                    peer_place,
                    gate: gate.clone(),
                };
                let deadline = tokio::time::Instant::now() + REQUEST_TIMEOUT;
                requests.spawn(async move {
                    let Some(stream) = open(&incoming, stream, peer, deadline).await else {
                        return;
                    };
                    let waits = waits.as_deref();
                    hook_request(
                        stream, peer, &devices, &dedup, &events, waits, permit, pre_auth, deadline,
                    )
                    .await;
                });
            }
            Some(_) = requests.join_next() => {}
        }
    }
}

/// A hook request's place among those of its peer address, held until the
/// request is read, and where its early failures are logged.
struct PreAuth {
    peer_place: PeerPlace,
    gate: WarnGate,
}

/// `deadline`: the whole request is in by then, TLS handshake included.
#[allow(clippy::too_many_arguments)]
async fn hook_request(
    mut stream: Stream,
    peer: SocketAddr,
    devices: &Devices,
    dedup: &Arc<Mutex<Dedup>>,
    events: &HookSink,
    waits: Option<&PermissionWaits>,
    permit: OwnedSemaphorePermit,
    pre_auth: PreAuth,
    deadline: tokio::time::Instant,
) {
    // Before the check: a revoke while a hook waits is seen.
    let mut changes = devices.subscribe();
    let read = tokio::time::timeout_at(deadline, read_request(&mut stream, devices)).await;
    drop(pre_auth.peer_place);
    let gate = pre_auth.gate;
    let status = match read {
        // Revoked while the body was still coming: the check of its header
        // no longer holds.
        Ok(Ok((Route::Hook | Route::Ping, _, Some(who)))) if !devices.is_active(&who) => {
            debug!(%peer, "hook request of a revoked device");
            Status::Unauthorized
        }
        Ok(Ok((Route::Hook, body, who))) => {
            let reply = accept_hook(&body, who, dedup, events);
            drop(body);
            match reply {
                HookReply::Now(status) => status,
                HookReply::Wait(mut result, _lease) => {
                    let _ = result.changed().await;
                    (*result.borrow()).unwrap_or(Status::Unavailable)
                }
            }
        }
        // `cctg doctor`: the secret matched; nothing else happens.
        Ok(Ok((Route::Ping, _, _))) => {
            debug!(%peer, "ping answered");
            Status::NoContent
        }
        Ok(Ok((Route::Join, body, _))) => {
            // The request place stays taken, also through the pause of a
            // refused code (as for a wrong secret).
            return join_request(stream, peer, &body, devices, &gate).await;
        }
        Ok(Err(None)) => {
            debug!(%peer, "connection closed before its first byte");
            return;
        }
        Ok(Ok((Route::Permission, body, who))) => match (waits, who) {
            (Some(waits), Some(who)) => {
                // A waiting hook takes one of its own places, not a
                // hook request place.
                drop(permit);
                let revoked = revoked(&mut changes, devices, &who);
                return permission_request(stream, peer, &body, waits, revoked).await;
            }
            _ => Status::NotFound,
        },
        Ok(Ok((Route::Question, body, who))) => match (waits, who) {
            (Some(waits), Some(who)) if waits.questions.is_some() => {
                drop(permit);
                let revoked = revoked(&mut changes, devices, &who);
                return question_request(stream, peer, &body, waits, revoked).await;
            }
            _ => Status::NotFound,
        },
        Ok(Err(Some(status))) => {
            if status == Status::Unauthorized {
                pre_auth!(gate, peer, %peer, "hook request rejected: bad or missing secret");
                // No fast guessing; the request place stays taken meanwhile.
                tokio::time::sleep(AUTH_FAIL_DELAY).await;
            } else {
                pre_auth!(gate, peer, %peer, status = status.code(), "hook request rejected");
            }
            respond(&mut stream, status, &[]).await;
            return;
        }
        Err(_) => {
            pre_auth!(gate, peer, %peer, "hook request timed out");
            return;
        }
    };
    if status != Status::NoContent {
        warn!(%peer, status = status.code(), "hook request rejected");
    }
    respond(&mut stream, status, &[]).await;
}

/// Writes the whole answer and closes the connection.
async fn respond(stream: &mut Stream, status: Status, body: &[u8]) {
    let content_type = if body.is_empty() {
        ""
    } else {
        "Content-Type: application/json\r\n"
    };
    let head = format!(
        "HTTP/1.1 {} {}\r\n{content_type}Content-Length: {}\r\nConnection: close\r\n\r\n",
        status.code(),
        status.reason(),
        body.len()
    );
    let _ = stream.write_all(&[head.as_bytes(), body].concat()).await;
    let _ = stream.shutdown().await;
    linger(stream).await;
}

/// Hands a `PermissionRequest` hook to the hub and holds the connection
/// until the answer: `200` with the decision, `204` without one (also when
/// the hub gave up, stopped or too many hooks wait). A hook that goes away
/// while waiting drops its ask, which the hub notices.
async fn permission_request(
    mut stream: Stream,
    peer: SocketAddr,
    body: &[u8],
    waits: &PermissionWaits,
    revoked: impl Future<Output = ()>,
) {
    let post = match wire::decode_permission(body) {
        // Native interactive requests must arrive on their bound agent link.
        Ok(post) if wire::codex_thread(&post.session_id).is_some() => {
            return respond(&mut stream, Status::Forbidden, &[]).await;
        }
        Ok(post) => post,
        Err(error) => {
            debug!(%error, "permission hook body rejected");
            warn!(%peer, status = Status::BadRequest.code(), "hook request rejected");
            return respond(&mut stream, Status::BadRequest, &[]).await;
        }
    };
    let session = short(&post.session_id).to_owned();
    let Ok(_waiting) = waits.waiting.clone().try_acquire_owned() else {
        warn!(
            session,
            "too many permission hooks wait; answered without a decision"
        );
        return respond(&mut stream, Status::NoContent, &[]).await;
    };
    let (answer, decided) = oneshot::channel();
    if waits.asks.try_send(PermissionAsk { post, answer }).is_err() {
        warn!(
            session,
            "hub cannot take a permission hook now; answered without a decision"
        );
        return respond(&mut stream, Status::NoContent, &[]).await;
    }
    let Some(behavior) = wait_for(&mut stream, decided, PERMISSION_WAIT_CAP, revoked).await else {
        debug!(session, "permission hook went away before an answer");
        return;
    };
    match behavior {
        Some(behavior) => {
            info!(session, ?behavior, "permission hook answered from Telegram");
            let body = serde_json::to_vec(&PermissionAnswer { behavior })
                .expect("a permission answer always serializes");
            respond(&mut stream, Status::Ok, &body).await;
        }
        None => {
            debug!(session, "permission hook answered without a decision");
            respond(&mut stream, Status::NoContent, &[]).await;
        }
    }
}

/// Hands an `AskUserQuestion` hook to the hub and holds the connection until
/// the answers, like [`permission_request`].
async fn question_request(
    mut stream: Stream,
    peer: SocketAddr,
    body: &[u8],
    waits: &PermissionWaits,
    revoked: impl Future<Output = ()>,
) {
    let Some(questions) = waits.questions.as_ref() else {
        return respond(&mut stream, Status::NotFound, &[]).await;
    };
    let post = match wire::decode_question(body) {
        // Native interactive requests must arrive on their bound agent link.
        Ok(post) if wire::codex_thread(&post.session_id).is_some() => {
            return respond(&mut stream, Status::Forbidden, &[]).await;
        }
        Ok(post) => post,
        Err(error) => {
            debug!(%error, "question hook body rejected");
            warn!(%peer, status = Status::BadRequest.code(), "hook request rejected");
            return respond(&mut stream, Status::BadRequest, &[]).await;
        }
    };
    let session = short(&post.session_id).to_owned();
    let Ok(_waiting) = waits.waiting.clone().try_acquire_owned() else {
        warn!(
            session,
            "too many hooks wait; question answered without a decision"
        );
        return respond(&mut stream, Status::NoContent, &[]).await;
    };
    let (answer, decided) = oneshot::channel();
    if questions.try_send(QuestionAsk { post, answer }).is_err() {
        warn!(
            session,
            "hub cannot take a question hook now; answered without a decision"
        );
        return respond(&mut stream, Status::NoContent, &[]).await;
    }
    let Some(answers) = wait_for(&mut stream, decided, QUESTION_WAIT_CAP, revoked).await else {
        debug!(session, "question hook went away before an answer");
        return;
    };
    match answers {
        Some(answers) => {
            info!(session, "question hook answered from Telegram");
            let body = serde_json::to_vec(&QuestionAnswer { answers })
                .expect("question answers always serialize");
            respond(&mut stream, Status::Ok, &body).await;
        }
        None => {
            debug!(session, "question hook answered without a decision");
            respond(&mut stream, Status::NoContent, &[]).await;
        }
    }
}

/// The hub's answer on `decided`, at most `cap` later. `None`: the hook went
/// away first, or its device was revoked (it then gets no answer at all);
/// `Some(None)`: no decision (none, dropped, or time ran out).
async fn wait_for<T>(
    stream: &mut Stream,
    decided: oneshot::Receiver<Option<T>>,
    cap: Duration,
    revoked: impl Future<Output = ()>,
) -> Option<Option<T>> {
    tokio::select! {
        decided = decided => Some(decided.ok().flatten()),
        () = gone(stream) => None,
        () = revoked => {
            info!("hook of a revoked device dropped while it waited");
            None
        }
        () = tokio::time::sleep(cap) => Some(None),
    }
}

/// Completes when the peer closed its side (or the connection broke). A
/// waiting hook has sent its whole request, so any read end means it left.
async fn gone(stream: &mut Stream) {
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
}

/// `POST /v1/join` (TASK-045): spends the code and answers the new
/// device's secret. A refused code gets the same `403` whether it was
/// unknown, used or expired, after the pause of a wrong secret. Neither the
/// code nor the secret is logged.
async fn join_request(
    mut stream: Stream,
    peer: SocketAddr,
    body: &[u8],
    devices: &Devices,
    gate: &WarnGate,
) {
    let post = match wire::decode_join(body) {
        Ok(post) => post,
        Err(error) => {
            pre_auth!(gate, peer, %peer, %error, "join request rejected");
            return respond(&mut stream, Status::BadRequest, &[]).await;
        }
    };
    let joining = devices.clone();
    let joined =
        tokio::task::spawn_blocking(move || joining.join_as(&post.code, &post.name, post.role))
            .await;
    match joined {
        Ok(Ok(enrolled)) => {
            info!(%peer, device_id = enrolled.id, role = ?enrolled.role, "device enrolled with a join code");
            let answer = JoinAnswer {
                device_id: enrolled.id,
                name: enrolled.name,
                secret: enrolled.secret,
                role: enrolled.role,
                display_name: enrolled.display_name,
            };
            let body = serde_json::to_vec(&answer).expect("a join answer always serializes");
            respond(&mut stream, Status::Ok, &body).await;
        }
        Ok(Err(JoinError::Refused)) => {
            pre_auth!(gate, peer, %peer, "join code refused");
            // No fast guessing, as for a wrong secret.
            tokio::time::sleep(AUTH_FAIL_DELAY).await;
            respond(&mut stream, Status::Forbidden, &[]).await;
        }
        Ok(Err(error)) => {
            warn!(%peer, %error, "join request not served");
            respond(&mut stream, Status::Unavailable, &[]).await;
        }
        Err(_) => {
            warn!(%peer, "join request failed");
            respond(&mut stream, Status::Unavailable, &[]).await;
        }
    }
}

enum HookReply {
    Now(Status),
    Wait(watch::Receiver<Option<Status>>, Option<Lease>),
}

fn accept_hook(
    body: &[u8],
    who: Option<Who>,
    book: &Arc<Mutex<Dedup>>,
    events: &HookSink,
) -> HookReply {
    let mut post = match wire::decode_hook(body) {
        Ok(post) => post,
        Err(error) => {
            debug!(%error, "hook body rejected");
            return HookReply::Now(Status::BadRequest);
        }
    };
    let Ok(mut dedup) = book.lock() else {
        return HookReply::Now(Status::Unavailable);
    };
    let now = Instant::now();
    if dedup.contains(&post.event_id, now) {
        debug!(event = post.event.kind(), "repeated hook event dropped");
        return HookReply::Now(Status::NoContent);
    }
    note_hook_version(post.client_version.as_deref());
    // Whose device it is decides whose private chat a new slot shows in
    // (TASK-063); never taken from the wire.
    post.enrolled = match who {
        Some(Who::Device(id)) => Some(id),
        Some(Who::Shared | Who::Frontend { .. }) | None => None,
    };
    if let HookSink::Actor(tx, pool) = events {
        if let Some(result) = dedup.pending.get(&post.event_id) {
            if result.receiver_count() >= 9 {
                return HookReply::Now(Status::Unavailable);
            }
            let Ok(lease) = pool.charge(Lane::Admission, 0) else {
                return HookReply::Now(Status::Unavailable);
            };
            return HookReply::Wait(result.subscribe(), Some(lease));
        }
        if let HookEvent::Stop {
            last_assistant_message: Some(text),
            prompt_id,
            ..
        } = &post.event
            && !text.trim().is_empty()
        {
            let Ok(slot) = tx.try_reserve() else {
                return HookReply::Now(Status::Unavailable);
            };
            // No raw JSON or unused fields travel with the pending writer ack.
            post.live_claude_pids = None;
            post.client_version = None;
            post.cwd = String::new();
            let bytes = text.capacity()
                + post.host.capacity()
                + post.session_id.capacity()
                + post.transcript_path.capacity()
                + prompt_id.as_ref().map_or(0, String::capacity);
            let Ok(staging) = pool.charge(Lane::Admission, bytes) else {
                return HookReply::Now(Status::Unavailable);
            };
            let (result, rx) = watch::channel(None);
            let id = post.event_id.clone();
            dedup.pending.insert(id.clone(), result);
            drop(dedup);
            let stop = StopAck {
                id,
                dedup: book.clone(),
                accepted: false,
                _staging: staging,
            };
            slot.send(HookInput {
                post,
                stop: Some(stop),
            });
            return HookReply::Wait(rx, None);
        }
    }
    let (id, kind, session, frequent) = (
        post.event_id.clone(),
        post.event.kind(),
        short(&post.session_id).to_owned(),
        post.event.is_frequent(),
    );
    // Only a documented value is logged, never the device's text (TASK-093).
    let source: &'static str = match &post.event {
        HookEvent::SessionStart {
            source: Some(source),
            ..
        } => match source.as_str() {
            "startup" => "startup",
            "resume" => "resume",
            "clear" => "clear",
            "compact" => "compact",
            "fork" => "fork",
            _ => "",
        },
        _ => "",
    };
    let sent = match events {
        HookSink::Plain(tx) => tx.try_send(post).is_ok(),
        HookSink::Actor(tx, _) => tx.try_send(post.into()).is_ok(),
    };
    match sent {
        true => {
            // Remembered only once handed over, so a 503 can be re-sent.
            dedup.insert(id, now);
            if frequent {
                debug!(event = kind, session, source, "hook event accepted");
            } else {
                info!(event = kind, session, source, "hook event accepted");
            }
            HookReply::Now(Status::NoContent)
        }
        false => HookReply::Now(Status::Unavailable),
    }
}

/// Logs once per hub run that a hook runs another cctg version than the hub
/// (TASK-040). Builds are compared on the agent link; hooks carry only the
/// version, which changes rarely, so one line is enough.
fn note_hook_version(version: Option<&str>) {
    static NOTED: AtomicBool = AtomicBool::new(false);
    if let Some(version) = other_version(version)
        && !NOTED.swap(true, Ordering::Relaxed)
    {
        info!(
            hook = version,
            hub = crate::client::VERSION,
            "a hook runs another cctg version"
        );
    }
}

/// `version` when it is not this hub's, cut to 32 characters for the log.
fn other_version(version: Option<&str>) -> Option<&str> {
    let version = version.filter(|version| *version != crate::client::VERSION)?;
    Some(
        version
            .char_indices()
            .nth(32)
            .map_or(version, |(at, _)| &version[..at]),
    )
}

/// The endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    Hook,
    Permission,
    Question,
    Ping,
    /// The one route without a secret (TASK-045).
    Join,
}

/// Reads a `POST` with `Content-Length` (no chunked bodies, no keep-alive)
/// and returns its target, body and whose secret it carried. The secret is
/// checked before the body is read; a join request has none (`None`) and a
/// body of at most [`MAX_JOIN_BODY`]. `Err(None)`: closed before its first
/// byte, nothing to answer.
async fn read_request<S: AsyncRead + Unpin>(
    stream: &mut S,
    devices: &Devices,
) -> Result<(Route, Vec<u8>, Option<Who>), Option<Status>> {
    let mut buf = Vec::with_capacity(1024);
    let head_end = loop {
        if let Some(end) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            if end > MAX_HEAD {
                return Err(Some(Status::HeaderTooLarge));
            }
            break end;
        }
        if buf.len() >= MAX_HEAD + 4 {
            return Err(Some(Status::HeaderTooLarge));
        }
        let mut chunk = [0u8; 1024];
        let remaining = MAX_HEAD + 4 - buf.len();
        let chunk_len = remaining.min(chunk.len());
        let read = stream
            .read(&mut chunk[..chunk_len])
            .await
            .map_err(|_| Some(Status::BadRequest))?;
        if read == 0 {
            // Nothing at all: a probe, not a hook.
            return Err((!buf.is_empty()).then_some(Status::BadRequest));
        }
        buf.extend_from_slice(&chunk[..read]);
    };
    let head = std::str::from_utf8(&buf[..head_end]).map_err(|_| Some(Status::BadRequest))?;
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next().unwrap_or_default().split(' ');
    let (method, target, version) = (
        request_line.next().unwrap_or_default(),
        request_line.next().unwrap_or_default(),
        request_line.next().unwrap_or_default(),
    );
    if request_line.next().is_some() || version != "HTTP/1.1" {
        return Err(Some(Status::BadRequest));
    }
    if method != "POST" {
        return Err(Some(Status::MethodNotAllowed));
    }
    let route = match target {
        HOOK_PATH => Route::Hook,
        PERMISSION_PATH => Route::Permission,
        QUESTION_PATH => Route::Question,
        PING_PATH => Route::Ping,
        JOIN_PATH => Route::Join,
        _ => return Err(Some(Status::NotFound)),
    };

    let mut length = None;
    let mut authorized = None;
    for line in lines {
        let (name, value) = line.split_once(':').ok_or(Some(Status::BadRequest))?;
        if name.is_empty() || !name.bytes().all(is_tchar) {
            return Err(Some(Status::BadRequest));
        }
        // RFC 9110 5.5: a bare CR, LF or NUL in a value must be rejected.
        if value
            .bytes()
            .any(|byte| byte.is_ascii_control() && byte != b'\t')
        {
            return Err(Some(Status::BadRequest));
        }
        // RFC 9110 5.6.3: optional whitespace is SP / HTAB only.
        let value = value.trim_matches([' ', '\t']);
        if name.eq_ignore_ascii_case("content-length") {
            // RFC 9112 6.3: a repeated or invalid length is an error.
            if length.is_some() || value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err(Some(Status::BadRequest));
            }
            length = Some(value.parse::<usize>().unwrap_or(usize::MAX));
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(Some(Status::BadRequest));
        } else if name.eq_ignore_ascii_case("authorization") {
            if authorized.is_some() {
                return Err(Some(Status::BadRequest));
            }
            // A join request needs none: its header is not looked at.
            let token = value
                .split_once(' ')
                .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
                .map(|(_, token)| token.trim_matches([' ', '\t']));
            authorized = Some(
                token
                    .filter(|_| route != Route::Join)
                    .and_then(|token| devices.check(token.as_bytes()))
                    // A frontend secret opens no hook route (TASK-097).
                    .filter(|who| !matches!(who, Who::Frontend { .. })),
            );
        }
    }
    let who = authorized.flatten();
    if route != Route::Join && who.is_none() {
        return Err(Some(Status::Unauthorized));
    }
    let length = length.ok_or(Some(Status::LengthRequired))?;
    let max = if route == Route::Join {
        MAX_JOIN_BODY
    } else {
        MAX_HOOK_BODY
    };
    if length > max {
        return Err(Some(Status::PayloadTooLarge));
    }
    let mut body = buf.split_off(head_end + 4);
    if body.len() > length {
        return Err(Some(Status::BadRequest));
    }
    let received = body.len();
    body.resize(length, 0);
    stream
        .read_exact(&mut body[received..])
        .await
        .map_err(|_| Some(Status::BadRequest))?;
    Ok((route, body, who))
}

fn is_tchar(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_another_hook_version_is_noted() {
        assert_eq!(other_version(None), None);
        assert_eq!(other_version(Some(crate::client::VERSION)), None);
        assert_eq!(other_version(Some("9.9.9")), Some("9.9.9"));
        let long = "ü".repeat(40);
        assert_eq!(other_version(Some(&long)), Some("ü".repeat(32).as_str()));
    }

    use std::net::{Ipv4Addr, SocketAddrV4};

    use tokio::io::AsyncBufReadExt;

    use super::*;
    use crate::wire::{HookEvent, Secret};

    const SECRET: &str = "0123456789abcdef-secret";
    const WAIT: Duration = Duration::from_secs(10);

    fn secret() -> Secret {
        Secret::parse(SECRET).unwrap()
    }

    async fn within<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(WAIT, future).await.expect("in time")
    }

    fn loopback() -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
    }

    async fn agents_hub() -> (
        SocketAddr,
        mpsc::Receiver<AgentEvent>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = bind(loopback()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel(16);
        let task = tokio::spawn(serve_agents(listener, secret(), tx));
        (addr, rx, task)
    }

    fn register() -> Register {
        Register {
            front_files: false,
            session_id: "5e551017-0000-4000-8000-000000000001".into(),
            host: "box".into(),
            cwd: "/w".into(),
            claude_pid: None,
            reply_permits: false,
            verdict_ack: false,
            transcript_reads: false,
            console_keys: false,
            console_commands: false,
            console_line_chars: 0,
            client: None,
            files: false,
            session_reads: false,
            status_lines: false,
            private_place: false,
            enrolled: None,
            heartbeat: false,
            sandbox: None,
        }
    }

    struct Peer {
        reader: BufReader<tokio::net::tcp::OwnedReadHalf>,
        write: tokio::net::tcp::OwnedWriteHalf,
        line: Vec<u8>,
    }

    impl Peer {
        async fn connect(addr: SocketAddr) -> Self {
            let (read, write) = TcpStream::connect(addr).await.unwrap().into_split();
            Self {
                reader: BufReader::new(read),
                write,
                line: Vec::new(),
            }
        }

        async fn send(&mut self, msg: &AgentMsg) {
            wire::write_msg(&mut self.write, msg).await.unwrap();
        }

        async fn raw(&mut self, bytes: &[u8]) {
            self.write.write_all(bytes).await.unwrap();
        }

        async fn recv(&mut self) -> Result<HubMsg, WireError> {
            tokio::time::timeout(WAIT, wire::read_line(&mut self.reader, &mut self.line))
                .await
                .expect("hub answered in time")?;
            let result = wire::decode(&self.line);
            self.line.clear();
            result
        }
    }

    #[tokio::test]
    async fn a_wrong_secret_is_rejected_before_register() {
        let (addr, mut events, _hub) = agents_hub().await;
        let mut peer = Peer::connect(addr).await;
        let wrong = Secret::parse("0123456789abcdef-secreT").unwrap();
        peer.send(&AgentMsg::Hello { secret: wrong }).await;
        peer.send(&AgentMsg::Register(register())).await;
        assert_eq!(
            peer.recv().await,
            Ok(HubMsg::Rejected {
                reason: Rejection::Auth
            })
        );
        assert_eq!(peer.recv().await, Err(WireError::Closed));

        // Register without hello is not processed either.
        let mut peer = Peer::connect(addr).await;
        peer.send(&AgentMsg::Register(register())).await;
        assert_eq!(
            peer.recv().await,
            Ok(HubMsg::Rejected {
                reason: Rejection::Auth
            })
        );
        assert!(events.try_recv().is_err(), "no event for rejected agents");
    }

    #[tokio::test]
    async fn another_version_is_rejected_as_such() {
        let (addr, _events, _hub) = agents_hub().await;
        let mut peer = Peer::connect(addr).await;
        peer.raw(format!("{{\"v\":2,\"type\":\"hello\",\"secret\":\"{SECRET}\"}}\n").as_bytes())
            .await;
        assert_eq!(
            peer.recv().await,
            Ok(HubMsg::Rejected {
                reason: Rejection::Version
            })
        );
    }

    #[tokio::test]
    async fn a_registered_agent_talks_both_ways() {
        let (addr, mut events, _hub) = agents_hub().await;
        let mut peer = Peer::connect(addr).await;
        peer.send(&AgentMsg::Hello { secret: secret() }).await;
        peer.send(&AgentMsg::Register(register())).await;
        assert_eq!(
            peer.recv().await,
            Ok(HubMsg::Registered {
                files: true,
                heartbeat: true,
                albums: true,
                reply_permits: None,
                file_grant: true,
            })
        );
        let Some(AgentEvent::Registered {
            conn,
            register: got,
            to_agent,
            ..
        }) = within(events.recv()).await
        else {
            panic!("expected registration");
        };
        assert_eq!(got, register());

        // Unknown types and bad lines are skipped, the link stays up.
        peer.raw(b"{\"v\":1,\"type\":\"teleport\"}\nnot json\n")
            .await;
        let reply = AgentMsg::Reply {
            text: "done".into(),
        };
        peer.send(&reply).await;
        match within(events.recv()).await {
            Some(AgentEvent::Message {
                conn: from, msg, ..
            }) => {
                assert_eq!((from, msg), (conn, reply));
            }
            other => panic!("expected the reply, got {other:?}"),
        }

        let inbound = HubMsg::Inbound {
            content: "hi".into(),
            meta: Default::default(),
        };
        to_agent.send(inbound.clone()).await.unwrap();
        assert_eq!(peer.recv().await, Ok(inbound));

        drop(peer);
        match tokio::time::timeout(WAIT, events.recv()).await.unwrap() {
            Some(AgentEvent::Disconnected { conn: gone }) => assert_eq!(gone, conn),
            other => panic!("expected disconnect, got {other:?}"),
        }
    }

    /// A `front_file_ready` is one of the frames the link forwards to the
    /// actor (TASK-112 round 5; the ingress allowlist drops unlisted
    /// variants as a repeated handshake).
    #[tokio::test]
    async fn a_front_file_ready_reaches_the_actor() {
        let (addr, mut events, _hub) = agents_hub().await;
        let mut peer = Peer::connect(addr).await;
        peer.send(&AgentMsg::Hello { secret: secret() }).await;
        peer.send(&AgentMsg::Register(register())).await;
        assert!(matches!(peer.recv().await, Ok(HubMsg::Registered { .. })));
        let Some(AgentEvent::Registered { conn, .. }) = within(events.recv()).await else {
            panic!("expected registration");
        };
        let ready = AgentMsg::FrontFileReady { transfer_id: 7 };
        peer.send(&ready).await;
        match within(events.recv()).await {
            Some(AgentEvent::Message {
                conn: from, msg, ..
            }) => {
                assert_eq!((from, msg), (conn, ready));
            }
            other => panic!("expected the file ready, got {other:?}"),
        }
    }

    /// TASK-112 QA: frames of a transfer the slots actor cancelled while
    /// they waited in the link queue are dropped by the writer unsent — the
    /// agent must never complete a file whose session generation is over.
    /// The `file_cancel` itself goes out and forgets the id.
    #[tokio::test]
    async fn frames_of_a_cancelled_file_are_dropped_unsent() {
        let (addr, mut events, _hub) = agents_hub().await;
        let mut peer = Peer::connect(addr).await;
        peer.send(&AgentMsg::Hello { secret: secret() }).await;
        peer.send(&AgentMsg::Register(register())).await;
        assert!(matches!(peer.recv().await, Ok(HubMsg::Registered { .. })));
        let Some(AgentEvent::Registered {
            to_agent,
            cancelled_files,
            ..
        }) = within(events.recv()).await
        else {
            panic!("expected registration");
        };
        let start = |transfer_id: u64| HubMsg::FileStart {
            transfer_id,
            name: "a.bin".into(),
            size: 1,
            kind: wire::FileKind::Document,
            content: String::new(),
            meta: Default::default(),
            front: true,
        };
        let chunk = |transfer_id: u64| {
            HubMsg::FileChunk(wire::FileChunk {
                transfer_id,
                offset: 0,
                data: "eA==".into(),
            })
        };
        // The cancel decision came while the frames waited in the queue.
        cancelled_files.cancel(7);
        to_agent.send(start(7)).await.unwrap();
        to_agent.send(chunk(7)).await.unwrap();
        to_agent
            .send(HubMsg::FileCancel { transfer_id: 7 })
            .await
            .unwrap();
        to_agent.send(start(8)).await.unwrap();
        // The peer's first frames are the cancel and the unrelated start:
        // the cancelled transfer's frames never went out.
        assert_eq!(peer.recv().await, Ok(HubMsg::FileCancel { transfer_id: 7 }));
        assert_eq!(peer.recv().await, Ok(start(8)));
        // The written cancel forgot the id; a straggler goes out and is
        // dropped on the agent instead.
        to_agent.send(start(7)).await.unwrap();
        assert_eq!(peer.recv().await, Ok(start(7)));
    }

    /// Short heartbeat for the TASK-049 tests.
    const BEAT: Heartbeat = Heartbeat {
        interval: Duration::from_millis(100),
        timeout: Duration::from_millis(600),
    };

    /// A registered peer of a hub with [`BEAT`]; `heartbeat`: what the peer
    /// announces.
    async fn beating_peer(heartbeat: bool) -> (Peer, mpsc::Receiver<AgentEvent>, u64) {
        let listener = bind(loopback()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut events) = mpsc::channel(16);
        tokio::spawn(serve_agents_with(listener, secret(), tx, BEAT));
        let mut peer = Peer::connect(addr).await;
        peer.send(&AgentMsg::Hello { secret: secret() }).await;
        let register = Register {
            front_files: false,
            heartbeat,
            ..register()
        };
        peer.send(&AgentMsg::Register(register)).await;
        assert_eq!(
            peer.recv().await,
            Ok(HubMsg::Registered {
                files: true,
                heartbeat: true,
                albums: true,
                reply_permits: None,
                file_grant: true,
            })
        );
        let Some(AgentEvent::Registered { conn, .. }) = within(events.recv()).await else {
            panic!("expected registration");
        };
        (peer, events, conn)
    }

    /// TASK-049: an agent that went silent (its connection died on the way
    /// without a close) is pinged, then unbound like a closed one.
    #[tokio::test]
    async fn a_silent_agent_is_pinged_then_unbound() {
        let (mut peer, mut events, conn) = beating_peer(true).await;
        let registered = Instant::now();
        assert_eq!(peer.recv().await, Ok(HubMsg::Ping));
        match within(events.recv()).await {
            Some(AgentEvent::Disconnected { conn: gone }) => assert_eq!(gone, conn),
            other => panic!("expected disconnect, got {other:?}"),
        }
        assert!(
            registered.elapsed() >= BEAT.timeout,
            "{:?}",
            registered.elapsed()
        );
        loop {
            match peer.recv().await {
                Ok(HubMsg::Ping) => continue,
                other => {
                    assert_eq!(other, Err(WireError::Closed));
                    break;
                }
            }
        }
    }

    /// An agent's pings keep it bound; they reach the hub's actor never.
    #[tokio::test]
    async fn an_agent_that_pings_stays_bound() {
        let (mut peer, mut events, _) = beating_peer(true).await;
        let started = Instant::now();
        while started.elapsed() < BEAT.timeout * 3 {
            peer.send(&AgentMsg::Ping).await;
            tokio::time::sleep(BEAT.interval).await;
        }
        assert!(events.try_recv().is_err());
        assert_eq!(peer.recv().await, Ok(HubMsg::Ping));
    }

    /// An agent before TASK-049 gets no ping and is never timed out.
    #[tokio::test]
    async fn an_agent_without_heartbeat_gets_no_pings_and_stays() {
        let (mut peer, mut events, _) = beating_peer(false).await;
        let quiet = tokio::time::timeout(
            BEAT.timeout * 2,
            wire::read_line(&mut peer.reader, &mut peer.line),
        )
        .await;
        assert!(quiet.is_err(), "{:?}", peer.line);
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_split_agent_line_survives_concurrent_outbound_traffic() {
        let (addr, mut events, _hub) = agents_hub().await;
        let mut peer = Peer::connect(addr).await;
        peer.send(&AgentMsg::Hello { secret: secret() }).await;
        peer.send(&AgentMsg::Register(register())).await;
        assert_eq!(
            peer.recv().await,
            Ok(HubMsg::Registered {
                files: true,
                heartbeat: true,
                albums: true,
                reply_permits: None,
                file_grant: true,
            })
        );
        let Some(AgentEvent::Registered { to_agent, .. }) = within(events.recv()).await else {
            panic!("expected registration");
        };

        let reply = AgentMsg::Reply {
            text: "split reply".repeat(100),
        };
        let encoded = wire::encode(&reply);
        let (first, second) = encoded.split_at(encoded.len() / 2);
        peer.raw(first).await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        to_agent
            .send(HubMsg::Registered {
                files: true,
                heartbeat: true,
                albums: true,
                reply_permits: None,
                file_grant: true,
            })
            .await
            .unwrap();
        assert_eq!(
            peer.recv().await,
            Ok(HubMsg::Registered {
                files: true,
                heartbeat: true,
                albums: true,
                reply_permits: None,
                file_grant: true,
            })
        );
        peer.raw(second).await;

        match within(events.recv()).await {
            Some(AgentEvent::Message { msg, .. }) => assert_eq!(msg, reply),
            other => panic!("expected the complete split reply, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_overlong_line_closes_the_link() {
        let (addr, mut events, _hub) = agents_hub().await;
        let mut peer = Peer::connect(addr).await;
        peer.send(&AgentMsg::Hello { secret: secret() }).await;
        peer.send(&AgentMsg::Register(register())).await;
        assert_eq!(
            peer.recv().await,
            Ok(HubMsg::Registered {
                files: true,
                heartbeat: true,
                albums: true,
                reply_permits: None,
                file_grant: true,
            })
        );
        let _ = within(events.recv()).await;

        // No newline ever: the hub must stop reading at the limit and close.
        let Peer {
            mut reader,
            mut write,
            ..
        } = peer;
        let flood = tokio::spawn(async move {
            let chunk = vec![b'a'; 64 * 1024];
            for _ in 0..(wire::MAX_LINE / chunk.len() + 64) {
                if write.write_all(&chunk).await.is_err() {
                    break;
                }
            }
            write
        });
        match tokio::time::timeout(WAIT, events.recv()).await.unwrap() {
            Some(AgentEvent::Disconnected { .. }) => {}
            other => panic!("expected disconnect, got {other:?}"),
        }
        let mut rest = Vec::new();
        let read = tokio::time::timeout(WAIT, reader.read_until(b'\n', &mut rest)).await;
        assert!(matches!(read, Ok(Ok(0)) | Ok(Err(_))), "{read:?}");
        let _ = flood.await;
    }

    #[tokio::test]
    async fn listeners_bind_loopback_and_explicit_addresses() {
        let listener = bind(loopback()).await.unwrap();
        assert!(listener.local_addr().unwrap().ip().is_loopback());
        let any = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0));
        let listener = bind(any).await.unwrap();
        let local = listener.local_addr().unwrap();
        assert!(!local.ip().is_loopback());
        let (tx, mut rx) = mpsc::channel(4);
        let _hub = tokio::spawn(serve_agents(listener, secret(), tx));
        let mut peer = Peer::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, local.port()))).await;
        peer.send(&AgentMsg::Hello { secret: secret() }).await;
        peer.send(&AgentMsg::Register(register())).await;
        assert_eq!(
            peer.recv().await,
            Ok(HubMsg::Registered {
                files: true,
                heartbeat: true,
                albums: true,
                reply_permits: None,
                file_grant: true,
            })
        );
        assert!(matches!(
            rx.recv().await,
            Some(AgentEvent::Registered { .. })
        ));
    }

    async fn hooks_hub(queue: usize) -> (SocketAddr, mpsc::Receiver<HookPost>) {
        let listener = bind(loopback()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel(queue);
        tokio::spawn(serve_hooks(listener, secret(), tx));
        (addr, rx)
    }

    fn post(event: HookEvent) -> HookPost {
        HookPost::new(
            "box".into(),
            "5e551017-0000-4000-8000-000000000001".into(),
            "/w".into(),
            "/w/s.jsonl".into(),
            event,
        )
    }

    fn start() -> HookEvent {
        HookEvent::SessionStart {
            source: Some("resume".into()),
            claude_pid: None,
            parent_claude_pid: None,
        }
    }

    fn request(auth: Option<&str>, body: &[u8]) -> Vec<u8> {
        let mut head = format!(
            "POST {HOOK_PATH} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n",
            body.len()
        );
        if let Some(auth) = auth {
            head.push_str(&format!("Authorization: {auth}\r\n"));
        }
        head.push_str("\r\n");
        [head.as_bytes(), body].concat()
    }

    async fn exchange(addr: SocketAddr, raw: &[u8]) -> u16 {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(raw).await.unwrap();
        let mut response = Vec::new();
        tokio::time::timeout(WAIT, stream.read_to_end(&mut response))
            .await
            .unwrap()
            .unwrap();
        let text = String::from_utf8(response).unwrap();
        assert!(
            text.ends_with("\r\n\r\n") && text.contains("Connection: close"),
            "{text}"
        );
        text.get(9..12).unwrap().parse().unwrap()
    }

    fn body(post: &HookPost) -> Vec<u8> {
        serde_json::to_vec(post).unwrap()
    }

    #[tokio::test]
    async fn stop_admission_duplicates_wait_for_one_result_without_blocking_other_hooks() {
        let listener = bind(loopback()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = mpsc::channel(4);
        let pool = crate::hub::answers::pool::Pool::default();
        let server = tokio::spawn(serve_admitted(listener, secret(), tx, pool.clone(), None));
        let auth = format!("Bearer {SECRET}");
        let raw = request(
            Some(&auth),
            &body(&post(HookEvent::Stop {
                last_assistant_message: Some("turn".into()),
                prompt_id: None,
                background: None,
            })),
        );
        let send = || {
            let raw = raw.clone();
            tokio::spawn(async move { exchange(addr, &raw).await })
        };
        let first = send();
        let leader = within(rx.recv()).await.unwrap();
        let second = send();
        within(async {
            while pool.usage().0 < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(!first.is_finished() && !second.is_finished());
        assert_eq!(
            exchange(addr, &request(Some(&auth), &body(&post(start())))).await,
            204
        );
        assert!(within(rx.recv()).await.unwrap().stop.is_none());
        assert!(rx.try_recv().is_err());
        leader.stop.unwrap().complete(false);
        assert_eq!(within(first).await.unwrap(), 503);
        assert_eq!(within(second).await.unwrap(), 503);
        let retry = send();
        within(rx.recv())
            .await
            .unwrap()
            .stop
            .unwrap()
            .complete(true);
        assert_eq!(within(retry).await.unwrap(), 204);
        assert_eq!(exchange(addr, &raw).await, 204);
        assert!(rx.try_recv().is_err());
        assert_eq!(pool.usage(), (0, 0));
        server.abort();
    }

    #[tokio::test]
    async fn a_ping_checks_the_secret_and_is_no_event() {
        let (addr, mut events) = hooks_hub(8).await;
        let ping = |auth: &str| {
            format!(
                "POST {PING_PATH} HTTP/1.1\r\nAuthorization: {auth}\r\nContent-Length: 0\r\n\r\n"
            )
            .into_bytes()
        };
        assert_eq!(
            exchange(addr, &ping(&format!("Bearer {SECRET}"))).await,
            204
        );
        assert_eq!(
            exchange(addr, &ping("Bearer 0123456789abcdef-wrong")).await,
            401
        );
        let hook = crate::tls::HubAddr::plain(addr.to_string());
        assert_eq!(crate::hook::ping(&hook, &secret(), WAIT).await, Ok(()));
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_repeated_post_is_delivered_once() {
        let (addr, mut events) = hooks_hub(8).await;
        let bearer = format!("Bearer {SECRET}");
        let first = post(start());
        assert_eq!(
            exchange(addr, &request(Some(&bearer), &body(&first))).await,
            204
        );
        assert_eq!(
            exchange(addr, &request(Some(&bearer), &body(&first))).await,
            204
        );
        // A resumed session repeats session_id and source: a new event, not a repeat.
        let resumed = post(start());
        assert_eq!(
            exchange(addr, &request(Some(&bearer), &body(&resumed))).await,
            204
        );
        assert_eq!(within(events.recv()).await, Some(first));
        assert_eq!(within(events.recv()).await, Some(resumed));
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn two_stops_of_one_prompt_are_two_events() {
        let (addr, mut events) = hooks_hub(8).await;
        let bearer = format!("Bearer {SECRET}");
        let stop = || HookEvent::Stop {
            prompt_id: Some("p1".into()),
            last_assistant_message: Some("same".into()),
            background: None,
        };
        for _ in 0..2 {
            assert_eq!(
                exchange(addr, &request(Some(&bearer), &body(&post(stop())))).await,
                204
            );
        }
        assert!(within(events.recv()).await.is_some() && within(events.recv()).await.is_some());
    }

    #[tokio::test]
    async fn bad_requests_get_errors_and_no_event() {
        let (addr, mut events) = hooks_hub(8).await;
        let bearer = format!("Bearer {SECRET}");
        let good = body(&post(start()));
        let mut cases: Vec<(Vec<u8>, u16)> = vec![
            (request(None, &good), 401),
            (request(Some("Bearer 0123456789abcdef-secreT"), &good), 401),
            (request(Some(SECRET), &good), 401),
            (request(Some(&bearer), b"{\"v\":1}"), 400),
            (request(Some(&bearer), b"not json"), 400),
            (
                request(
                    Some(&bearer),
                    &good.replace_type("session_start", "post_compact"),
                ),
                400,
            ),
            (
                format!("GET {HOOK_PATH} HTTP/1.1\r\nAuthorization: {bearer}\r\n\r\n").into_bytes(),
                405,
            ),
            (
                format!("POST /other HTTP/1.1\r\nAuthorization: {bearer}\r\nContent-Length: 0\r\n\r\n")
                    .into_bytes(),
                404,
            ),
            (
                format!("POST {HOOK_PATH} HTTP/1.1\r\nAuthorization: {bearer}\r\n\r\n").into_bytes(),
                411,
            ),
            (
                format!(
                    "POST {HOOK_PATH} HTTP/1.1\r\nAuthorization: {bearer}\r\nContent-Length: {}\r\n\r\n",
                    MAX_HOOK_BODY + 1
                )
                .into_bytes(),
                413,
            ),
            // Both carry a valid body: only the framing headers make them bad.
            (
                [
                    format!(
                        "POST {HOOK_PATH} HTTP/1.1\r\nAuthorization: {bearer}\r\nTransfer-Encoding: chunked\r\nContent-Length: {}\r\n\r\n",
                        good.len()
                    )
                    .as_bytes(),
                    &good[..],
                ]
                .concat(),
                400,
            ),
            (
                [
                    format!(
                        "POST {HOOK_PATH} HTTP/1.1\r\nAuthorization: {bearer}\r\nContent-Length: {0}\r\nContent-Length: {0}\r\n\r\n",
                        good.len()
                    )
                    .as_bytes(),
                    &good[..],
                ]
                .concat(),
                400,
            ),
            (
                [
                    format!(
                        "POST {HOOK_PATH} HTTP/1.1\r\nAuthorization: Bearer wrong-wrong-wrong\r\nAuthorization: {bearer}\r\nContent-Length: {}\r\n\r\n",
                        good.len()
                    )
                    .as_bytes(),
                    &good[..],
                ]
                .concat(),
                400,
            ),
            (
                format!(
                    "POST {HOOK_PATH} HTTP/1.1\r\nAuthorization: {bearer}\r\nX-Pad: {}\r\n\r\n",
                    "a".repeat(MAX_HEAD)
                )
                .into_bytes(),
                431,
            ),
        ];
        // Framing that is almost right: every one carries the valid bearer
        // and a valid body, so only the flaw can explain the status.
        let framed = |version: &str, headers: &str| {
            [
                format!("POST {HOOK_PATH} {version}\r\nAuthorization: {bearer}\r\n{headers}\r\n")
                    .as_bytes(),
                &good[..],
            ]
            .concat()
        };
        let n = good.len();
        cases.extend([
            (
                framed(
                    "HTTP/1.1",
                    &format!("Authorization: Bearer wrong-wrong-wrong\r\nContent-Length: {n}\r\n"),
                ),
                400,
            ),
            (framed("HTTP/1.x", &format!("Content-Length: {n}\r\n")), 400),
            (framed("HTTP/1.0", &format!("Content-Length: {n}\r\n")), 400),
            (
                framed("HTTP/1.10", &format!("Content-Length: {n}\r\n")),
                400,
            ),
            (framed("HTTP/1.1", "Transfer-Encoding: chunked\r\n"), 400),
            (
                framed("HTTP/1.1", &format!("Content-Length: +{n}\r\n")),
                400,
            ),
            (
                framed("HTTP/1.1", &format!("Content-Length: {n}x\r\n")),
                400,
            ),
            (
                framed("HTTP/1.1", &format!("Content-Length: {n},{n}\r\n")),
                400,
            ),
            (
                framed("HTTP/1.1", &format!("Content-Length: -{n}\r\n")),
                400,
            ),
            (
                framed(
                    "HTTP/1.1",
                    &format!("Content-Length: {n}\r\nContent-Length: {}\r\n", n + 1),
                ),
                400,
            ),
            (
                framed("HTTP/1.1", "Content-Length: 99999999999999999999999999\r\n"),
                413,
            ),
            (
                framed("HTTP/1.1", &format!("Content-Length : {n}\r\n")),
                400,
            ),
            (
                framed(
                    "HTTP/1.1",
                    &format!("Content-Length: {n}\r\nBad(Name: x\r\n"),
                ),
                400,
            ),
            (
                framed(
                    "HTTP/1.1",
                    &format!("Content-Length: {n}\r\nX-Fold: a\r\n b\r\n"),
                ),
                400,
            ),
            (
                framed(
                    "HTTP/1.1",
                    &format!("Content-Length: {n}\r\nX-Lf: a\nb\r\n"),
                ),
                400,
            ),
            (
                framed(
                    "HTTP/1.1",
                    &format!("Content-Length: {n}\r\nX-Nul: a\0b\r\n"),
                ),
                400,
            ),
            (
                framed(
                    "HTTP/1.1",
                    &format!("Content-Length: {n}\r\nX-Cr: a\rb\r\n"),
                ),
                400,
            ),
        ]);
        for (raw, want) in cases {
            let got = exchange(addr, &raw).await;
            assert_eq!(
                got,
                want,
                "{}",
                String::from_utf8_lossy(&raw[..raw.len().min(120)])
            );
        }
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn the_header_limit_is_exact() {
        let (addr, mut events) = hooks_hub(4).await;
        let bearer = format!("Bearer {SECRET}");
        let sent = post(start());
        let body = body(&sent);
        let prefix = format!(
            "POST {HOOK_PATH} HTTP/1.1\r\nAuthorization: {bearer}\r\nContent-Length: {}\r\nX-Pad: ",
            body.len()
        );
        let at_limit = [
            prefix.as_bytes(),
            &vec![b'a'; MAX_HEAD - prefix.len()],
            b"\r\n\r\n",
            &body,
        ]
        .concat();
        assert_eq!(exchange(addr, &at_limit).await, 204);
        assert_eq!(within(events.recv()).await, Some(sent));

        let over_limit = [
            prefix.as_bytes(),
            &vec![b'a'; MAX_HEAD + 1 - prefix.len()],
            b"\r\n\r\n",
            &body,
        ]
        .concat();
        assert_eq!(exchange(addr, &over_limit).await, 431);
        assert!(events.try_recv().is_err());
    }

    trait ReplaceType {
        fn replace_type(&self, from: &str, to: &str) -> Vec<u8>;
    }

    impl ReplaceType for Vec<u8> {
        fn replace_type(&self, from: &str, to: &str) -> Vec<u8> {
            String::from_utf8_lossy(self).replace(from, to).into_bytes()
        }
    }

    #[tokio::test]
    async fn a_full_queue_answers_503_and_the_resend_is_delivered() {
        let (addr, mut events) = hooks_hub(1).await;
        let bearer = format!("Bearer {SECRET}");
        let first = post(start());
        let second = post(HookEvent::SessionEnd {
            reason: None,
            claude_pid: None,
        });
        assert_eq!(
            exchange(addr, &request(Some(&bearer), &body(&first))).await,
            204
        );
        assert_eq!(
            exchange(addr, &request(Some(&bearer), &body(&second))).await,
            503
        );
        assert_eq!(within(events.recv()).await, Some(first));
        assert_eq!(
            exchange(addr, &request(Some(&bearer), &body(&second))).await,
            204
        );
        assert_eq!(within(events.recv()).await, Some(second));
    }

    #[tokio::test]
    async fn a_body_split_across_writes_is_read_whole() {
        let (addr, mut events) = hooks_hub(4).await;
        let sent = post(start());
        let raw = request(Some(&format!("Bearer {SECRET}")), &body(&sent));
        let mut stream = TcpStream::connect(addr).await.unwrap();
        for piece in raw.chunks(7) {
            stream.write_all(piece).await.unwrap();
            stream.flush().await.unwrap();
        }
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        assert!(response.starts_with(b"HTTP/1.1 204"));
        assert_eq!(within(events.recv()).await, Some(sent));
    }

    #[tokio::test]
    async fn a_body_of_exactly_the_limit_is_accepted() {
        let (addr, mut events) = hooks_hub(4).await;
        let mut sent = post(HookEvent::Stop {
            prompt_id: None,
            last_assistant_message: Some(String::new()),
            background: None,
        });
        let pad = MAX_HOOK_BODY - body(&sent).len();
        sent.event = HookEvent::Stop {
            prompt_id: None,
            last_assistant_message: Some("x".repeat(pad)),
            background: None,
        };
        assert_eq!(body(&sent).len(), MAX_HOOK_BODY);
        let raw = request(Some(&format!("Bearer {SECRET}")), &body(&sent));
        assert_eq!(exchange(addr, &raw).await, 204);
        assert_eq!(within(events.recv()).await, Some(sent));
    }

    /// The 401 goes out after the head; the unread body must be drained so
    /// that closing does not reset the connection and destroy the answer.
    #[tokio::test]
    async fn an_early_401_survives_a_body_of_the_full_limit() {
        let (addr, mut events) = hooks_hub(4).await;
        let raw = request(
            Some("Bearer 0123456789abcdef-secreT"),
            &vec![b'x'; MAX_HOOK_BODY],
        );
        assert_eq!(exchange(addr, &raw).await, 401);
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn one_connection_carries_at_most_one_event() {
        let (addr, mut events) = hooks_hub(4).await;
        let bearer = format!("Bearer {SECRET}");
        // Two requests in one write: bytes read past Content-Length are
        // refused (400); if the read happened to stop at the first body, the
        // second request is never read. Never two events.
        let mut raw = request(Some(&bearer), &body(&post(start())));
        raw.extend(request(Some(&bearer), &body(&post(start()))));
        let status = exchange(addr, &raw).await;
        assert!(status == 400 || status == 204, "{status}");
        tokio::time::sleep(Duration::from_millis(50)).await;
        let delivered = std::iter::from_fn(|| events.try_recv().ok()).count();
        assert_eq!(delivered, usize::from(status == 204));

        // A second request written after the answer is never read.
        let first = post(start());
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(&request(Some(&bearer), &body(&first)))
            .await
            .unwrap();
        let mut status = [0u8; 12];
        within(stream.read_exact(&mut status)).await.unwrap();
        assert_eq!(&status, b"HTTP/1.1 204");
        let _ = stream
            .write_all(&request(Some(&bearer), &body(&post(start()))))
            .await;
        let mut rest = Vec::new();
        let _ = within(stream.read_to_end(&mut rest)).await;
        assert_eq!(within(events.recv()).await, Some(first));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_slow_request_is_closed_at_the_deadline_without_an_event() {
        let (addr, mut events) = hooks_hub(4).await;
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let started = Instant::now();
        stream
            .write_all(format!("POST {HOOK_PATH} HTTP/1.1\r\nX:").as_bytes())
            .await
            .unwrap();
        let mut response = Vec::new();
        let _ = within(stream.read_to_end(&mut response)).await;
        let waited = started.elapsed();
        assert!(
            waited >= REQUEST_TIMEOUT - Duration::from_millis(100) && waited < WAIT,
            "{waited:?}"
        );
        assert!(response.is_empty());
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn dedup_forgets_by_age_and_by_count() {
        let t0 = Instant::now();
        let ttl = Duration::from_secs(60);
        let mut dedup = Dedup::new(3, ttl);
        let ids: Vec<EventId> = (0..5).map(|_| EventId::new()).collect();
        dedup.insert(ids[0].clone(), t0);
        assert!(dedup.contains(&ids[0], t0 + ttl - Duration::from_millis(1)));
        assert!(!dedup.contains(&ids[0], t0 + ttl));
        assert!(dedup.is_empty());

        for id in &ids {
            dedup.insert(id.clone(), t0);
        }
        assert_eq!(dedup.len(), 3);
        assert!(!dedup.contains(&ids[1], t0));
        assert!(dedup.contains(&ids[2], t0) && dedup.contains(&ids[4], t0));
        dedup.insert(ids[4].clone(), t0);
        assert_eq!(dedup.len(), 3);
    }

    #[test]
    fn short_ids_cut_at_eight_chars() {
        assert_eq!(short("5e551017-0000"), "5e551017");
        assert_eq!(short("abc"), "abc");
        assert_eq!(short("ééééééééé"), "éééééééé");
    }

    // ---- Before authentication (TASK-035 review: the listeners may face the
    // internet). One deadline from the TCP connect, TLS handshake included;
    // few unauthenticated agent connections; a short first line; a pause
    // after a wrong secret; garbage never stops a listener.

    fn tls_acceptor() -> (crate::tls::Acceptor, crate::tls::CertPin) {
        use rustls::pki_types::pem::PemObject;
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        let key = rustls::pki_types::PrivateKeyDer::from_pem_slice(
            signing_key.serialize_pem().as_bytes(),
        )
        .unwrap();
        crate::tls::Acceptor::new(vec![cert.der().clone()], key).unwrap()
    }

    /// TCP connect now, the TLS handshake after `late`, then one byte of
    /// the request every 100 ms. Returns how long after the TCP connect the
    /// hub closed the connection.
    async fn late_and_slow(addr: SocketAddr, pin: crate::tls::CertPin, late: Duration) -> Duration {
        let tcp = TcpStream::connect(addr).await.unwrap();
        let connected = tokio::time::Instant::now();
        tokio::time::sleep(late).await;
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let connector = tokio_rustls::TlsConnector::from(cctg_pin::pinned_config(pin).unwrap());
        let stream = connector.connect(name, tcp).await.expect("in time");
        let (mut read, mut write) = tokio::io::split(stream);
        let trickle = async {
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if write.write_all(b"P").await.is_err() || write.flush().await.is_err() {
                    return;
                }
            }
        };
        let closed = async {
            let mut buf = [0u8; 256];
            while let Ok(n) = read.read(&mut buf).await {
                if n == 0 {
                    return;
                }
            }
        };
        within(async {
            tokio::select! {
                () = trickle => {}
                () = closed => {}
            }
        })
        .await;
        connected.elapsed()
    }

    #[tokio::test]
    async fn the_tls_handshake_counts_against_the_pre_auth_deadline() {
        let (acceptor, pin) = tls_acceptor();
        let agents = bind(loopback()).await.unwrap();
        let hooks = bind(loopback()).await.unwrap();
        let (agents_addr, hooks_addr) = (agents.local_addr().unwrap(), hooks.local_addr().unwrap());
        let (agent_tx, _agent_rx) = mpsc::channel(4);
        let (hook_tx, _hook_rx) = mpsc::channel(4);
        let agents = Listener::tls(agents, acceptor.clone());
        let hooks = Listener::tls(hooks, acceptor);
        tokio::spawn(serve_agents(agents, secret(), agent_tx));
        tokio::spawn(serve_hooks(hooks, secret(), hook_tx));

        let late = HANDSHAKE_TIMEOUT - Duration::from_secs(2);
        let agent = late_and_slow(agents_addr, pin, late).await;
        assert!(
            agent < HANDSHAKE_TIMEOUT + Duration::from_millis(700),
            "agent closed {agent:?} after its connect"
        );
        let late = REQUEST_TIMEOUT - Duration::from_secs(1);
        let hook = late_and_slow(hooks_addr, pin, late).await;
        assert!(
            hook < REQUEST_TIMEOUT + Duration::from_millis(500),
            "hook closed {hook:?} after its connect"
        );
    }

    /// Connects from `source` (port 0) to `addr`.
    #[cfg(not(target_os = "macos"))]
    async fn connect_from(source: IpAddr, addr: SocketAddr) -> TcpStream {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind(SocketAddr::new(source, 0)).unwrap();
        socket.connect(addr).await.unwrap()
    }

    /// Closed by the hub at once, not at a deadline, without an answer.
    async fn closed_at_once(mut stream: TcpStream) {
        let mut buf = [0u8; 16];
        let read = tokio::time::timeout(Duration::from_secs(1), stream.read(&mut buf))
            .await
            .expect("closed at once, not at the deadline");
        assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
    }

    async fn registers(addr: SocketAddr, events: &mut mpsc::Receiver<AgentEvent>) {
        let mut peer = Peer::connect(addr).await;
        peer.send(&AgentMsg::Hello { secret: secret() }).await;
        peer.send(&AgentMsg::Register(register())).await;
        assert_eq!(
            peer.recv().await,
            Ok(HubMsg::Registered {
                files: true,
                heartbeat: true,
                albums: true,
                reply_permits: None,
                file_grant: true,
            })
        );
        assert!(matches!(
            within(events.recv()).await,
            Some(AgentEvent::Registered { .. })
        ));
    }

    #[tokio::test]
    async fn unauthenticated_agents_of_one_address_beyond_its_cap_are_closed_at_once() {
        let (addr, mut events, _hub) = agents_hub().await;
        let mut idle = Vec::new();
        for _ in 0..MAX_PENDING_AGENTS_PER_PEER {
            idle.push(TcpStream::connect(addr).await.unwrap());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        closed_at_once(TcpStream::connect(addr).await.unwrap()).await;

        // The places come back when those connections go.
        drop(idle);
        tokio::time::sleep(Duration::from_millis(200)).await;
        registers(addr, &mut events).await;
    }

    /// Several loopback source addresses: macOS has only 127.0.0.1.
    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn unauthenticated_agents_beyond_the_cap_are_closed_at_once() {
        let (addr, mut events, _hub) = agents_hub().await;
        let sources = (2..).map(|last| IpAddr::V4(Ipv4Addr::new(127, 0, 0, last)));
        let mut idle = Vec::new();
        for source in sources.take(MAX_PENDING_AGENTS / MAX_PENDING_AGENTS_PER_PEER) {
            for _ in 0..MAX_PENDING_AGENTS_PER_PEER {
                idle.push(connect_from(source, addr).await);
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        // A fresh address, still under its own cap: the global one closes it.
        closed_at_once(connect_from(Ipv4Addr::new(127, 0, 0, 99).into(), addr).await).await;

        drop(idle);
        tokio::time::sleep(Duration::from_millis(200)).await;
        registers(addr, &mut events).await;
    }

    #[tokio::test]
    async fn pending_hook_requests_of_one_address_beyond_its_cap_are_closed_at_once() {
        let (addr, mut events) = hooks_hub(4).await;
        let mut idle = Vec::new();
        for _ in 0..MAX_PENDING_HOOKS_PER_PEER {
            idle.push(TcpStream::connect(addr).await.unwrap());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        closed_at_once(TcpStream::connect(addr).await.unwrap()).await;

        drop(idle);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let body = serde_json::to_vec(&post(start())).unwrap();
        let auth = format!("Bearer {SECRET}");
        assert_eq!(exchange(addr, &request(Some(&auth), &body)).await, 204);
        assert!(within(events.recv()).await.is_some());
    }

    #[test]
    fn places_per_address_are_counted_and_given_back() {
        let places = PerPeer::new(2);
        let a: IpAddr = Ipv4Addr::new(192, 0, 2, 1).into();
        let b: IpAddr = Ipv4Addr::new(192, 0, 2, 2).into();
        let first = places.take(a).unwrap();
        let _second = places.take(a).unwrap();
        assert!(places.take(a).is_none(), "a third from one address");
        // The same address written as IPv4-mapped IPv6 counts as the same.
        let mapped: IpAddr = Ipv4Addr::new(192, 0, 2, 1).to_ipv6_mapped().into();
        assert!(places.take(mapped).is_none());
        assert!(places.take(b).is_some(), "another address");
        drop(first);
        assert!(places.take(a).is_some(), "given back");
    }

    #[test]
    fn an_address_warns_at_most_once_a_minute() {
        let gate = WarnGate::default();
        let a: IpAddr = Ipv4Addr::new(192, 0, 2, 1).into();
        assert!(gate.warns(a));
        assert!(!gate.warns(a), "the second within a minute is debug");
        assert!(
            gate.warns(Ipv4Addr::new(192, 0, 2, 2).into()),
            "another address"
        );
        // Too many addresses at once: the rest stays at debug.
        let gate = WarnGate::default();
        for n in 0..NOISE_PEERS as u32 {
            assert!(gate.warns(IpAddr::V4((0x0a00_0000 + n).into())));
        }
        assert!(!gate.warns(Ipv4Addr::new(192, 0, 2, 3).into()));
    }

    #[tokio::test]
    async fn a_long_first_line_is_refused_before_the_secret_is_read() {
        let (addr, mut events, _hub) = agents_hub().await;
        let mut peer = Peer::connect(addr).await;
        let started = Instant::now();
        peer.raw(&vec![b'a'; MAX_HELLO_LINE + 1]).await;
        assert_eq!(
            peer.recv().await,
            Ok(HubMsg::Rejected {
                reason: Rejection::Protocol
            })
        );
        assert!(started.elapsed() < HANDSHAKE_TIMEOUT, "not at the deadline");
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_wrong_secret_is_answered_after_a_fixed_pause() {
        let (addr, _events, _hub) = agents_hub().await;
        let wrong = Secret::parse("0123456789abcdef-secreT").unwrap();
        let mut peer = Peer::connect(addr).await;
        let started = Instant::now();
        peer.send(&AgentMsg::Hello { secret: wrong }).await;
        assert_eq!(
            peer.recv().await,
            Ok(HubMsg::Rejected {
                reason: Rejection::Auth
            })
        );
        assert!(
            started.elapsed() >= AUTH_FAIL_DELAY,
            "{:?}",
            started.elapsed()
        );

        let (hooks, _rx) = hooks_hub(4).await;
        let started = Instant::now();
        let raw = request(Some("Bearer 0123456789abcdef-secreT"), b"{}");
        assert_eq!(exchange(hooks, &raw).await, 401);
        assert!(
            started.elapsed() >= AUTH_FAIL_DELAY,
            "{:?}",
            started.elapsed()
        );
        let started = Instant::now();
        assert_eq!(exchange(hooks, &request(None, b"{}")).await, 401);
        assert!(
            started.elapsed() >= AUTH_FAIL_DELAY,
            "{:?}",
            started.elapsed()
        );
    }

    /// xorshift64*: repeatable noise without a new dependency.
    struct Noise(u64);

    impl Noise {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        fn bytes(&mut self, max: usize) -> Vec<u8> {
            let len = (self.next() as usize) % (max + 1);
            (0..len).map(|_| self.next() as u8).collect()
        }
    }

    #[tokio::test]
    async fn garbage_before_auth_never_panics_or_grows() {
        let mut noise = Noise(0x0123_4567_89ab_cdef);
        let prefixes: [&[u8]; 5] = [
            b"",
            b"POST /v1/hook HTTP/1.1\r\n",
            b"POST /v1/hook HTTP/1.1\r\nAuthorization: Bearer ",
            b"{\"v\":1,\"type\":\"hello\",\"secret\":",
            b"\x16\x03\x01\x02\x00\x01\x00\x01\xfc\x03\x03",
        ];
        for round in 0..2000 {
            let prefix = prefixes[round % prefixes.len()];
            let input = [prefix, &noise.bytes(3 * 1024)].concat();
            // Parsers of both listeners on arbitrary input: an answer, never
            // a panic.
            let mut reader = &input[..];
            let _ = read_request(&mut reader, &Devices::from(secret())).await;
            let _ = wire::decode::<AgentMsg>(&input);
            let mut line = Vec::new();
            let mut reader = BufReader::new(&input[..]);
            let _ = wire::read_line_max(&mut reader, &mut line, MAX_HELLO_LINE).await;
            assert!(line.len() <= MAX_HELLO_LINE);
        }
    }

    #[tokio::test]
    async fn garbage_and_foreign_handshakes_never_stop_a_listener() {
        let (acceptor, pin) = tls_acceptor();
        let (plain_agents, mut agent_events, _hub) = agents_hub().await;
        let (plain_hooks, mut hook_events) = hooks_hub(8).await;
        let tls_hooks = bind(loopback()).await.unwrap();
        let tls_hooks_addr = tls_hooks.local_addr().unwrap();
        let (hook_tx, mut tls_hook_events) = mpsc::channel(8);
        tokio::spawn(serve_hooks(
            Listener::tls(tls_hooks, acceptor),
            secret(),
            hook_tx,
        ));

        let mut noise = Noise(0xfeed_f00d_dead_beef);
        for addr in [plain_agents, plain_hooks, tls_hooks_addr] {
            for _ in 0..12 {
                let payload = noise.bytes(16 * 1024);
                let mut stream = TcpStream::connect(addr).await.unwrap();
                let _ = stream.write_all(&payload).await;
                let _ = stream.shutdown().await;
                let mut sink = Vec::new();
                let _ = within(stream.read_to_end(&mut sink)).await;
                assert!(sink.len() < 4096, "a short answer at most");
            }
        }
        // A TLS ClientHello to the plain listeners, plain text to TLS.
        for addr in [plain_agents, plain_hooks] {
            let tls = crate::tls::HubAddr::pinned(&addr.to_string(), pin).unwrap();
            assert!(within(tls.connect()).await.is_err());
        }
        let answer = exchange_raw(
            tls_hooks_addr,
            &request(Some(&format!("Bearer {SECRET}")), b"{}"),
        )
        .await;
        assert!(
            !answer.starts_with(b"HTTP/"),
            "plain text gets no HTTP answer from a TLS listener"
        );

        // Everyone real still gets through.
        let mut peer = Peer::connect(plain_agents).await;
        peer.send(&AgentMsg::Hello { secret: secret() }).await;
        peer.send(&AgentMsg::Register(register())).await;
        assert_eq!(
            peer.recv().await,
            Ok(HubMsg::Registered {
                files: true,
                heartbeat: true,
                albums: true,
                reply_permits: None,
                file_grant: true,
            })
        );
        assert!(matches!(
            within(agent_events.recv()).await,
            Some(AgentEvent::Registered { .. })
        ));
        let sent = post(start());
        let plain = crate::tls::HubAddr::plain(plain_hooks.to_string());
        crate::hook::post(&plain, &secret(), &sent, WAIT)
            .await
            .unwrap();
        assert_eq!(within(hook_events.recv()).await, Some(sent));
        let sent = post(start());
        let tls = crate::tls::HubAddr::pinned(&tls_hooks_addr.to_string(), pin).unwrap();
        crate::hook::post(&tls, &secret(), &sent, WAIT)
            .await
            .unwrap();
        assert_eq!(within(tls_hook_events.recv()).await, Some(sent));
    }

    async fn exchange_raw(addr: SocketAddr, raw: &[u8]) -> Vec<u8> {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let _ = stream.write_all(raw).await;
        let mut response = Vec::new();
        let _ = within(stream.read_to_end(&mut response)).await;
        response
    }

    // ------------------------------------------------ devices (TASK-045)

    use crate::hub::devices::{Devices, mint_code};
    use crate::hub::testdir::TempDir;

    fn join_request(body: &[u8], auth: Option<&str>) -> Vec<u8> {
        let mut head = format!(
            "POST {JOIN_PATH} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n",
            body.len()
        );
        if let Some(auth) = auth {
            head.push_str(&format!("Authorization: {auth}\r\n"));
        }
        head.push_str("\r\n");
        [head.as_bytes(), body].concat()
    }

    fn join_body(code: &str) -> Vec<u8> {
        serde_json::to_vec(&wire::JoinPost {
            v: wire::VERSION,
            code: code.into(),
            name: "laptop".into(),
            role: wire::Role::Agent,
        })
        .unwrap()
    }

    /// The status and body of one raw exchange.
    async fn answer(addr: SocketAddr, raw: &[u8]) -> (u16, Vec<u8>) {
        let response = exchange_raw(addr, raw).await;
        let head_end = response
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("a complete answer");
        let status = std::str::from_utf8(&response[9..12])
            .unwrap()
            .parse()
            .unwrap();
        (status, response[head_end + 4..].to_vec())
    }

    /// Both listeners over one device book of `dir`.
    async fn device_hub(
        devices: &Devices,
    ) -> (
        SocketAddr,
        SocketAddr,
        mpsc::Receiver<AgentEvent>,
        mpsc::Receiver<HookPost>,
    ) {
        let agents = bind(loopback()).await.unwrap();
        let hooks = bind(loopback()).await.unwrap();
        let (agent_addr, hook_addr) = (agents.local_addr().unwrap(), hooks.local_addr().unwrap());
        let (agents_tx, agents_rx) = mpsc::channel(16);
        let (hooks_tx, hooks_rx) = mpsc::channel(16);
        tokio::spawn(serve_agents(agents, devices.clone(), agents_tx));
        tokio::spawn(serve_hooks(hooks, devices.clone(), hooks_tx));
        (agent_addr, hook_addr, agents_rx, hooks_rx)
    }

    #[tokio::test]
    async fn a_join_code_buys_one_device_secret_and_nothing_else() {
        let dir = TempDir::new("ingress-join");
        let devices = Devices::open(dir.path(), None).unwrap();
        let (_, addr, _agents, mut hooks) = device_hub(&devices).await;
        let code = mint_code(dir.path(), std::time::SystemTime::now()).unwrap();

        // Any Authorization header is ignored: the code is the credential.
        let (status, body) = answer(
            addr,
            &join_request(&join_body(&code), Some("Bearer nothing-at-all-000")),
        )
        .await;
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        let joined: JoinAnswer = serde_json::from_slice(&body).unwrap();
        assert_eq!(joined.name, "laptop");
        let bearer = format!("Bearer {}", joined.secret.expose());
        assert_eq!(
            exchange(addr, &request(Some(&bearer), &body_of_start())).await,
            204
        );
        assert!(within(hooks.recv()).await.is_some());

        // The same code again, a made-up one and an expired one: the same
        // 403, after the pause of a wrong secret.
        let old = mint_code(
            dir.path(),
            std::time::SystemTime::now() - crate::hub::devices::CODE_TTL - Duration::from_secs(1),
        )
        .unwrap();
        for code in [code.as_str(), "ABCD-EFGH-JKMN-PQRS", old.as_str()] {
            let started = Instant::now();
            let (status, body) = answer(addr, &join_request(&join_body(code), None)).await;
            assert_eq!((status, body.len()), (403, 0), "{code}");
            assert!(started.elapsed() >= AUTH_FAIL_DELAY);
        }
        // A join body is short and must parse; the hook secret is no code.
        let long = join_body(&"A".repeat(MAX_JOIN_BODY));
        assert_eq!(answer(addr, &join_request(&long, None)).await.0, 413);
        assert_eq!(answer(addr, &join_request(b"{}", None)).await.0, 400);
        assert_eq!(devices.list().0.len(), 1);
    }

    /// A refused join code keeps its hook request place through the pause,
    /// as a wrong secret does: 64 of them leave no place for a 65th request.
    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn a_refused_join_keeps_its_request_place_through_the_pause() {
        let dir = TempDir::new("ingress-join-place");
        let devices = Devices::open(dir.path(), Some(secret())).unwrap();
        let (_, addr, _agents, _hooks) = device_hub(&devices).await;
        let raw = join_request(&join_body("ABCD-EFGH-JKMN-PQRS"), None);
        // A series of 64 loopback connects can itself exceed AUTH_FAIL_DELAY
        // on WSL. Open the sockets together before starting the refusals.
        let mut refused = futures_util::future::join_all((0..MAX_HOOK_REQUESTS).map(|n| {
            let source = IpAddr::from([127, 0, 3, 2 + u8::try_from(n).unwrap()]);
            connect_from(source, addr)
        }))
        .await;
        for stream in &mut refused {
            stream.write_all(&raw).await.unwrap();
        }
        // Read and in their pause (250 ms), each still holding its place.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let late = connect_from(IpAddr::from([127, 0, 4, 2]), addr).await;
        closed_at_once(late).await;
        for mut stream in refused {
            let mut answer = Vec::new();
            within(stream.read_to_end(&mut answer)).await.unwrap();
            assert!(answer.starts_with(b"HTTP/1.1 403"), "{answer:?}");
        }
    }

    fn body_of_start() -> Vec<u8> {
        body(&post(start()))
    }

    #[tokio::test]
    async fn a_revoked_device_loses_its_link_and_its_hooks_at_once() {
        let dir = TempDir::new("ingress-revoke");
        let shared = Secret::parse(SECRET).unwrap();
        let devices = Devices::open(dir.path(), Some(shared)).unwrap();
        let (agent_addr, hook_addr, mut agents, _hooks) = device_hub(&devices).await;
        let code = mint_code(dir.path(), std::time::SystemTime::now()).unwrap();
        let joined = devices.join(&code, "old box").unwrap();

        let mut device = Peer::connect(agent_addr).await;
        device
            .send(&AgentMsg::Hello {
                secret: joined.secret.clone(),
            })
            .await;
        device.send(&AgentMsg::Register(register())).await;
        assert!(matches!(device.recv().await, Ok(HubMsg::Registered { .. })));
        let Some(AgentEvent::Registered { conn, .. }) = within(agents.recv()).await else {
            panic!("expected registration");
        };
        let mut other = Peer::connect(agent_addr).await;
        other.send(&AgentMsg::Hello { secret: secret() }).await;
        other.send(&AgentMsg::Register(register())).await;
        assert!(matches!(other.recv().await, Ok(HubMsg::Registered { .. })));
        let Some(AgentEvent::Registered {
            conn: shared_conn, ..
        }) = within(agents.recv()).await
        else {
            panic!("expected registration");
        };

        assert!(devices.revoke(&joined.id).is_some());
        assert!(matches!(
            within(agents.recv()).await,
            Some(AgentEvent::Disconnected { conn: gone }) if gone == conn
        ));
        assert_eq!(device.recv().await, Err(WireError::Closed));
        let bearer = format!("Bearer {}", joined.secret.expose());
        assert_eq!(
            exchange(hook_addr, &request(Some(&bearer), &body_of_start())).await,
            401
        );
        let mut again = Peer::connect(agent_addr).await;
        again
            .send(&AgentMsg::Hello {
                secret: joined.secret.clone(),
            })
            .await;
        again.send(&AgentMsg::Register(register())).await;
        assert_eq!(
            again.recv().await,
            Ok(HubMsg::Rejected {
                reason: Rejection::Auth
            })
        );

        // The shared secret's link stays.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            agents.try_recv().is_err(),
            "shared link {shared_conn} untouched"
        );
        assert_eq!(
            exchange(
                hook_addr,
                &request(Some(&format!("Bearer {SECRET}")), &body_of_start())
            )
            .await,
            204
        );
    }

    #[tokio::test]
    async fn a_hook_revoked_between_its_header_and_its_body_is_refused() {
        let dir = TempDir::new("ingress-revoke-midway");
        let devices = Devices::open(dir.path(), None).unwrap();
        let (_, hook_addr, _agents, mut hooks) = device_hub(&devices).await;
        let code = mint_code(dir.path(), std::time::SystemTime::now()).unwrap();
        let joined = devices.join(&code, "old box").unwrap();
        let bearer = format!("Bearer {}", joined.secret.expose());
        let raw = request(Some(&bearer), &body_of_start());
        let split = raw.len() - 5;

        let mut stream = TcpStream::connect(hook_addr).await.unwrap();
        stream.write_all(&raw[..split]).await.unwrap();
        // The header (and its secret) is read by now; the body is not.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(devices.revoke(&joined.id).is_some());
        stream.write_all(&raw[split..]).await.unwrap();
        let mut response = Vec::new();
        within(stream.read_to_end(&mut response)).await.unwrap();
        let text = String::from_utf8(response).unwrap();
        assert!(text.starts_with("HTTP/1.1 401 "), "{text}");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(hooks.try_recv().is_err(), "no event of the revoked device");
    }

    #[tokio::test]
    async fn with_the_shared_secret_off_only_devices_get_in() {
        let dir = TempDir::new("ingress-shared-off");
        let devices = Devices::open(dir.path(), None).unwrap();
        let (agent_addr, hook_addr, _agents, _hooks) = device_hub(&devices).await;
        assert_eq!(
            exchange(
                hook_addr,
                &request(Some(&format!("Bearer {SECRET}")), &body_of_start())
            )
            .await,
            401
        );
        let mut peer = Peer::connect(agent_addr).await;
        peer.send(&AgentMsg::Hello { secret: secret() }).await;
        peer.send(&AgentMsg::Register(register())).await;
        assert_eq!(
            peer.recv().await,
            Ok(HubMsg::Rejected {
                reason: Rejection::Auth
            })
        );
    }

    #[tokio::test]
    async fn a_waiting_hook_of_a_revoked_device_is_dropped_unanswered() {
        let dir = TempDir::new("ingress-revoke-wait");
        let devices = Devices::open(dir.path(), None).unwrap();
        let code = mint_code(dir.path(), std::time::SystemTime::now()).unwrap();
        let joined = devices.join(&code, "box").unwrap();
        let listener = bind(loopback()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (events, _events) = mpsc::channel(4);
        let (asks_tx, mut asks) = mpsc::channel(4);
        tokio::spawn(serve_hooks_and_permissions(
            listener,
            devices.clone(),
            events,
            asks_tx,
        ));
        let permission = serde_json::to_vec(&PermissionPost {
            v: wire::VERSION,
            host: "box".into(),
            session_id: "5e551017-0000-4000-8000-000000000001".into(),
            tool_name: "Bash".into(),
            description: String::new(),
            input_preview: String::new(),
        })
        .unwrap();
        let raw = [
            format!(
                "POST {PERMISSION_PATH} HTTP/1.1\r\nAuthorization: Bearer {}\r\nContent-Length: {}\r\n\r\n",
                joined.secret.expose(),
                permission.len()
            )
            .into_bytes(),
            permission,
        ]
        .concat();
        let waiting = tokio::spawn(async move { exchange_raw(addr, &raw).await });
        let ask = within(asks.recv())
            .await
            .expect("the hook waits for an answer");
        devices.revoke(&joined.id).unwrap();
        assert!(
            within(waiting).await.unwrap().is_empty(),
            "no answer at all"
        );
        drop(ask);
    }

    // ---------------------------------------------- frontends (TASK-097)

    fn anna() -> crate::hub::chat::PrivateChat {
        crate::hub::chat::PrivateChat::of_user(7_319_402_518)
    }

    fn frontend_body(code: &str) -> Vec<u8> {
        serde_json::to_vec(&wire::JoinPost {
            v: wire::VERSION,
            code: code.into(),
            name: "desk".into(),
            role: wire::Role::Frontend,
        })
        .unwrap()
    }

    fn post_to(path: &str, auth: &str, body: &[u8]) -> Vec<u8> {
        [
            format!(
                "POST {path} HTTP/1.1\r\nAuthorization: {auth}\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .into_bytes(),
            body.to_vec(),
        ]
        .concat()
    }

    #[tokio::test]
    async fn a_frontend_secret_is_neither_an_agent_nor_a_hook() {
        let dir = TempDir::new("ingress-frontend-auth");
        let devices = Devices::open(dir.path(), None).unwrap();
        let (agent_addr, hook_addr, mut agents, mut hooks) = device_hub(&devices).await;
        let code = devices.mint_frontend_code(anna(), "Анна").unwrap();
        let joined = devices
            .join_as(&code, "desk", wire::Role::Frontend)
            .unwrap();
        assert!(matches!(
            devices.check(joined.secret.expose().as_bytes()),
            Some(Who::Frontend { .. })
        ));

        let mut peer = Peer::connect(agent_addr).await;
        peer.send(&AgentMsg::Hello {
            secret: joined.secret.clone(),
        })
        .await;
        peer.send(&AgentMsg::Register(register())).await;
        assert_eq!(
            peer.recv().await,
            Ok(HubMsg::Rejected {
                reason: Rejection::Auth
            })
        );

        // `device_hub` answers no permission or question: a secret let
        // through would get 404 there, 204 on the hook and ping routes.
        let bearer = format!("Bearer {}", joined.secret.expose());
        for path in [HOOK_PATH, PING_PATH, PERMISSION_PATH, QUESTION_PATH] {
            let body = if path == HOOK_PATH {
                body_of_start()
            } else {
                Vec::new()
            };
            assert_eq!(
                exchange(hook_addr, &post_to(path, &bearer, &body)).await,
                401,
                "{path}"
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(agents.try_recv().is_err(), "no agent event");
        assert!(hooks.try_recv().is_err(), "no hook event");
    }

    #[tokio::test]
    async fn a_frontend_code_is_traded_over_join() {
        let dir = TempDir::new("ingress-frontend-join");
        let devices = Devices::open(dir.path(), None).unwrap();
        let (_, addr, _agents, _hooks) = device_hub(&devices).await;
        let code = devices.mint_frontend_code(anna(), "Анна").unwrap();
        let (status, body) = answer(addr, &join_request(&frontend_body(&code), None)).await;
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        let text = String::from_utf8(body.clone()).unwrap();
        assert!(text.contains(r#""role":"frontend""#), "{text}");
        assert!(!text.contains("7319402518"), "{text}");
        let joined: JoinAnswer = serde_json::from_slice(&body).unwrap();
        assert_eq!(joined.display_name.as_deref(), Some("Анна"));
        assert!(joined.secret.expose().starts_with("cctgf_"));
        assert_eq!(devices.owner(&joined.device_id), Some(anna()));
        let (status, _) = answer(addr, &join_request(&frontend_body(&code), None)).await;
        assert_eq!(status, 403, "used");

        // An agent's join with a frontend code: refused, the code kept.
        let code = devices.mint_frontend_code(anna(), "Анна").unwrap();
        let (status, _) = answer(addr, &join_request(&join_body(&code), None)).await;
        assert_eq!(status, 403);
        let (status, _) = answer(addr, &join_request(&frontend_body(&code), None)).await;
        assert_eq!(status, 200, "the code stayed good");
        assert_eq!(devices.frontends_of(anna()), 2);
    }

    /// A frontend code minted before its owner reached the cap: `503` as
    /// `JOIN_PATH` says, no ninth record, and the code is spent.
    #[tokio::test]
    async fn a_frontend_code_of_a_full_owner_is_not_served() {
        let dir = TempDir::new("ingress-frontend-full");
        let devices = Devices::open(dir.path(), None).unwrap();
        let (_, addr, _agents, _hooks) = device_hub(&devices).await;
        let late = devices.mint_frontend_code(anna(), "Анна").unwrap();
        for index in 0..crate::hub::devices::MAX_FRONTENDS_PER_OWNER {
            let code = devices.mint_frontend_code(anna(), "Анна").unwrap();
            devices
                .join_as(&code, &format!("f{index}"), wire::Role::Frontend)
                .unwrap();
        }
        let (status, body) = answer(addr, &join_request(&frontend_body(&late), None)).await;
        assert_eq!(status, 503, "{}", String::from_utf8_lossy(&body));
        assert!(body.is_empty());
        assert_eq!(
            devices.frontends_of(anna()),
            crate::hub::devices::MAX_FRONTENDS_PER_OWNER
        );
        let (status, _) = answer(addr, &join_request(&frontend_body(&late), None)).await;
        assert_eq!(status, 403, "spent");
    }

    /// The watch TASK-101 hangs on a frontend link wakes only for the
    /// revoked frontend, never for another one of the same person or an
    /// agent of theirs.
    #[tokio::test]
    async fn revoking_one_frontend_wakes_only_its_watch() {
        let dir = TempDir::new("ingress-frontend-revoke");
        let devices = Devices::open(dir.path(), None).unwrap();
        let (agent_addr, _, mut agents, _hooks) = device_hub(&devices).await;
        let enroll = || {
            let code = devices.mint_frontend_code(anna(), "Анна").unwrap();
            let joined = devices
                .join_as(&code, "desk", wire::Role::Frontend)
                .unwrap();
            let who = devices.check(joined.secret.expose().as_bytes()).unwrap();
            (joined.id, who)
        };
        let (first_id, first) = enroll();
        let (_, second) = enroll();
        let code = mint_code(dir.path(), std::time::SystemTime::now()).unwrap();
        let agent = devices.join(&code, "box").unwrap();
        devices.set_owner(&agent.id, anna()).unwrap();
        let mut link = Peer::connect(agent_addr).await;
        link.send(&AgentMsg::Hello {
            secret: agent.secret.clone(),
        })
        .await;
        link.send(&AgentMsg::Register(register())).await;
        assert!(matches!(link.recv().await, Ok(HubMsg::Registered { .. })));
        assert!(matches!(
            within(agents.recv()).await,
            Some(AgentEvent::Registered { .. })
        ));

        let watch = |who: Who| {
            let devices = devices.clone();
            let mut changes = devices.subscribe();
            tokio::spawn(async move { revoked(&mut changes, &devices, &who).await })
        };
        let (first_watch, second_watch) = (watch(first), watch(second));
        tokio::task::yield_now().await;
        assert!(devices.revoke(&first_id).is_some());
        within(first_watch).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!second_watch.is_finished(), "the other frontend stays");
        assert!(agents.try_recv().is_err(), "the agent link stays");
        second_watch.abort();
    }

    // ------------------------------------------------ frontends (TASK-101)

    /// A frontend handed off from the agent handshake gives its agent place
    /// back: with room for one agent, a frontend link is attached and an
    /// agent still registers.
    #[tokio::test]
    async fn a_frontend_does_not_hold_an_agent_place() {
        use cctg_front::proto::{ClientInfo, FrontMsg};

        let dir = TempDir::new("ingress-frontend-place");
        let devices = Devices::open(dir.path(), None).unwrap();
        let code = devices.mint_frontend_code(anna(), "Анна").unwrap();
        let frontend = devices
            .join_as(&code, "desk", wire::Role::Frontend)
            .unwrap();
        let code = mint_code(dir.path(), std::time::SystemTime::now()).unwrap();
        let agent = devices.join(&code, "box").unwrap();
        let (fleet, mut asks) = mpsc::channel::<crate::hub::fleet::FleetAsk>(4);
        tokio::spawn(async move {
            let bus = crate::hub::fleet::Bus::new(4, tokio::time::Instant::now());
            while let Some(ask) = asks.recv().await {
                let _ = ask.reply.send(bus.attach(ask.since));
            }
        });
        let front = Front {
            fleet,
            devices: devices.clone(),
            allowlist: [anna().expose()].into_iter().collect(),
            names: front::Names::default(),
            links: Arc::default(),
            cap: Arc::new(Semaphore::new(front::MAX_FRONT_LINKS)),
            uploads: Arc::default(),
            heartbeat: Heartbeat::default(),
            unread: None,
            items: mpsc::channel(1).0,
            actions: mpsc::channel(1).0,
            attachments: None,
            watches: Default::default(),
            live: tokio::sync::broadcast::channel(1).0,
            counters: Default::default(),
        };
        let listener = bind(loopback()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut agents) = mpsc::channel(16);
        tokio::spawn(serve_agents_inner(
            listener,
            devices.clone(),
            tx,
            Heartbeat::default(),
            Some(front.clone()),
            1,
            None,
        ));

        let mut link = Peer::connect(addr).await;
        link.send(&AgentMsg::Hello {
            secret: frontend.secret.clone(),
        })
        .await;
        let mut attach = proto::encode(&FrontMsg::AttachFrontend {
            since: None,
            caps: vec![],
            client: ClientInfo::default(),
        });
        attach.push(b'\n');
        link.raw(&attach).await;
        assert!(matches!(
            front_frame(&mut link).await,
            HubFrontMsg::Attached { .. }
        ));
        assert!(matches!(
            front_frame(&mut link).await,
            HubFrontMsg::Snapshot { .. }
        ));
        assert_eq!(front.links.load(Ordering::Relaxed), 1);

        let mut peer = Peer::connect(addr).await;
        peer.send(&AgentMsg::Hello {
            secret: agent.secret.clone(),
        })
        .await;
        peer.send(&AgentMsg::Register(register())).await;
        assert!(matches!(peer.recv().await, Ok(HubMsg::Registered { .. })));
        assert!(matches!(
            within(agents.recv()).await,
            Some(AgentEvent::Registered { .. })
        ));

        let mut ping = proto::encode(&cctg_front::proto::FrontMsg::Ping);
        ping.push(b'\n');
        link.raw(&ping).await;
        assert_eq!(front_frame(&mut link).await, HubFrontMsg::Pong);
    }

    async fn front_frame(peer: &mut Peer) -> HubFrontMsg {
        within(wire::read_line(&mut peer.reader, &mut peer.line))
            .await
            .unwrap();
        let frame = proto::decode_hub(&peer.line).unwrap();
        peer.line.clear();
        frame
    }
}
