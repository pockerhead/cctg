//! `cctg agent`: the channel MCP server Claude Code spawns over stdio, and
//! its end of the hub link.
//!
//! [`run_stdio`] reads JSON-RPC lines from stdin on a thread of its own, hands them
//! to [`channel::Server`] and writes every answer and notification to stdout
//! from one place, a line at a time. stdout carries JSON-RPC and nothing else;
//! logs go to stderr. The process ends when stdin closes.
//!
//! Hub link: connect (TLS to a hub on another machine, [`crate::tls`]),
//! authenticate, register, and on any loss reconnect with
//! backoff and register again. Only the agent reconnects; the hub just
//! accepts. Messages queued while the link is down wait in the outbox and go
//! out after the next registration. A message whose write failed is lost.
//! With a hub that keeps the heartbeat (TASK-049) the agent sends `ping`
//! when it wrote nothing for a while and reconnects when nothing came from
//! the hub for longer: a connection that a NAT dropped on the way never
//! reports an error by itself.
//!
//! A permission verdict with a `verdict_id` is acknowledged once it is queued
//! for the channel loop. The hub sends the same verdict again until the ack
//! arrives, so the agent remembers recent ids across reconnects and passes
//! each on only once.
//!
//! After every registration, and while registered within about a second of
//! a hook keeping one, the agent sends the hook events its session's hooks
//! could not deliver ([`crate::spool`]) to the hub's hook endpoint: those of
//! its session and of the session the hub bound it to (after `/clear` the env
//! id is stale). A session that started while the hub was down becomes known
//! as soon as the hub is back, and a turn's answer whose `Stop` hook ran out
//! of time still reaches the topic, without waiting for the next hook. After
//! failures it waits longer (2 s doubling to 60 s); once a minute it sweeps
//! old spool files.
//!
//! The agent also presses Esc in its claude's terminal when the hub asks
//! (`console_key`, see [`crate::keys`]) and answers whether the key events
//! were written, and types a one-line command into its input box
//! (`console_command`, TASK-043) and answers what became of it: on Windows
//! in claude's console, elsewhere through the `cctg run` that holds claude's
//! terminal (TASK-044).
//!
//! Status line numbers (TASK-058): with a hub that tells the agent which
//! session it is bound to (`bound`), the link passes on the numbers `cctg
//! statusline` keeps for that session ([`crate::statusfile`]), looking once
//! a second, and keeps the file's mark fresh so `cctg statusline` does not
//! post them itself.
//!
//! Session reads (TASK-034): the hub never opens a file of this machine; it
//! asks with `session_read` and the agent answers from its session's files
//! ([`crate::reads`]), one read at a time, off the loop.
//!
//! Files (TASK-032): a hub that takes files says so in `registered`; the
//! `send_file` tool then offers the file, and once the hub accepts it goes
//! over in chunks, and the tool answers what Telegram did. A file from the
//! topic comes as `file_start` and chunks and is kept in memory until
//! complete, then saved ([`crate::files::save`]) and handed to Claude like a
//! message, with where it is. A lost link drops a transfer on both ends.
//! Logs carry kinds and sizes, never names, paths or contents.
//!
//! Update (TASK-040): the agent runs as `cctg agent-worker` under the
//! `cctg agent` shim ([`crate::shim`]) and registers with its build
//! ([`Client`]); on the hub's `update` it hands over to a newer binary or
//! restarts claude through `cctg run` ([`crate::update`]). An `update` that
//! names the hub's release tag first puts that release's binary in place of
//! the worker's file ([`crate::download`], TASK-050).
//!
//! A headless run (`claude -p`, `CLAUDE_CODE_ENTRYPOINT=sdk-cli`) never gets a
//! channel from Claude Code (TASK-004), so its agent answers MCP but never
//! connects: a nested `claude -p` cannot show up as a routable channel even
//! when the process tree hides its parent.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use tokio::io::{AsyncWrite, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use tokio::time::{Instant, sleep_until};

use crate::channel::{self, FileCall, Hub, NoHub};
use crate::client;
use crate::compress::{self, COMPRESS_TIMEOUT, Compressor};
use crate::device::{self, DeviceConfig};
use crate::download;
use crate::files;
use crate::hook::PostError;
use crate::keys::{self, Typed};
use crate::proctree;
use crate::reads;
use crate::sandbox::{self, Guard};
use crate::shim;
use crate::spool;
use crate::statusfile;
use crate::tail;
use crate::tls::{HubAddr, ReadTask, Stream};
use crate::update::{self, Plan, Worker};
use crate::wire::{
    self, AgentMsg, Beat, Client, CommandOutcome, ConsoleKey, FileChunk, FileKind, FileOutcome,
    FilePart, FilePartReceipt, FileReceipt, FileStorageState, Heartbeat, HookEvent, HubMsg,
    Liveness, Register, Rejection, SandboxOutcome, SandboxState, Secret, SessionAnswer, SessionAsk,
    UpdateOutcome, WireError,
};

pub(crate) mod codex_files;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const QUEUE: usize = 256;
/// Budget of one spool replay.
const REPLAY_TIMEOUT: Duration = Duration::from_secs(5);
/// How often a registered link looks for kept hook events.
const SPOOL_POLL: Duration = Duration::from_secs(1);
/// Longest pause after failed replays.
const SPOOL_BACKOFF_MAX: Duration = Duration::from_secs(60);
/// How often a registered link deletes old spool files of every session.
const SPOOL_SWEEP: Duration = Duration::from_secs(60);
/// Verdict ids remembered for dropping a verdict the hub sent again.
const RECENT_VERDICTS: usize = 256;
/// How often the link looks at its session's status line numbers.
const STATUS_POLL: Duration = Duration::from_secs(1);

/// Exponential backoff with "equal jitter": the delay for attempt `n` is
/// uniform in `[d/2, d]` where `d = min(max, initial * 2^n)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff {
    pub initial: Duration,
    pub max: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            initial: Duration::from_millis(250),
            max: Duration::from_secs(30),
        }
    }
}

impl Backoff {
    pub fn delay(&self, attempt: u32) -> Duration {
        let factor = 1u32.checked_shl(attempt.min(31)).unwrap_or(u32::MAX);
        let capped = self.initial.saturating_mul(factor).min(self.max);
        let half = capped / 2;
        let span = u64::try_from((capped - half).as_nanos()).unwrap_or(u64::MAX);
        half + Duration::from_nanos(wire::random_u64() % span.saturating_add(1))
    }
}

#[derive(Debug, Clone)]
pub struct LinkConfig {
    /// The hub agent listener.
    pub addr: HubAddr,
    pub secret: Secret,
    pub register: Register,
    pub backoff: Backoff,
    /// Where the session's undelivered hook events are kept, and the hub
    /// hook endpoint to send them to after each registration.
    pub replay: Option<Replay>,
    /// Used when `register.heartbeat` is set and the hub keeps one too.
    pub heartbeat: Heartbeat,
    /// Where the status line numbers wait ([`crate::statusfile`]); `None`:
    /// none are passed on. Set together with `register.status_lines`.
    pub status: Option<StatusWatch>,
    /// Where the session's sandbox state is read at every connection
    /// (TASK-090): a switch from the menu or the terminal shows after a
    /// reconnect. `None`: `register.sandbox` goes as it is.
    pub sandbox: Option<SandboxSource>,
}

/// What the session's sandbox state is read from (TASK-090).
#[derive(Debug, Clone)]
pub struct SandboxSource {
    pub marks_file: Option<PathBuf>,
    pub folder: PathBuf,
    /// This claude runs with a sandbox profile.
    pub active: bool,
}

impl SandboxSource {
    /// The state now ([`sandbox::switch::state`]); blocking.
    fn state(&self) -> SandboxState {
        sandbox::switch::state(self.marks_file.as_deref(), &self.folder, self.active)
    }
}

/// The status line numbers the link passes on (TASK-058).
#[derive(Debug, Clone)]
pub struct StatusWatch {
    /// `<state>`, holding `status/`.
    pub state_dir: PathBuf,
    /// The session of the hub's last `bound`, kept across reconnects; its
    /// files go when the agent leaves ([`StatusWatch::clean`]).
    pub bound: Arc<Mutex<Option<String>>>,
}

impl StatusWatch {
    pub fn new(state_dir: PathBuf) -> Self {
        Self {
            state_dir,
            bound: Arc::default(),
        }
    }

    /// The hub bound the link to `session`: the files of the session it was
    /// bound to before (ended by `/clear`) go.
    fn bind(&self, session: &str) {
        let Ok(mut bound) = self.bound.lock() else {
            return;
        };
        if let Some(old) = bound.replace(session.to_owned())
            && old != session
        {
            statusfile::remove(&self.state_dir, &old);
        }
    }

    /// Removes the files of the bound session: the agent leaves with it.
    pub fn clean(&self) {
        let session = self.bound.lock().ok().and_then(|mut bound| bound.take());
        if let Some(session) = session {
            statusfile::remove(&self.state_dir, &session);
        }
    }
}

/// What one connection passes on of its bound session's numbers.
struct StatusState<'a> {
    watch: &'a StatusWatch,
    session: String,
    /// The numbers last sent on this connection. Compared by content: two
    /// writes can share one mtime on a coarse file system.
    sent: Option<HookEvent>,
    marked: Option<Instant>,
}

impl StatusState<'_> {
    /// The numbers to send when they changed since the last ones sent on
    /// this connection; renews the mark when due. Small local files, read
    /// inline at most once a second.
    fn due(&mut self) -> Option<AgentMsg> {
        if self
            .marked
            .is_none_or(|at| at.elapsed() >= statusfile::MARK_EVERY)
        {
            self.marked = Some(Instant::now());
            if let Err(error) = statusfile::mark(&self.watch.state_dir, &self.session) {
                debug!(kind = ?error.kind(), "status line mark not renewed");
            }
        }
        let numbers = statusfile::read(&self.watch.state_dir, &self.session)?;
        if self.sent.as_ref() == Some(&numbers) {
            return None;
        }
        self.sent = Some(numbers.clone());
        let HookEvent::StatusLine {
            model,
            effort,
            context,
            five_hour,
            seven_day,
            seven_day_window,
            limits_stale,
        } = numbers
        else {
            return None;
        };
        Some(AgentMsg::StatusLine {
            session_id: self.session.clone(),
            model,
            effort,
            context,
            five_hour,
            seven_day,
            seven_day_window,
            limits_stale,
        })
    }
}

#[derive(Debug, Clone)]
pub struct Replay {
    /// `<state>/spool` ([`spool::dir`]).
    pub spool: PathBuf,
    /// The hub hook endpoint.
    pub hook_addr: HubAddr,
}

/// The link's spool replay (TASK-088), owned by [`run`].
#[derive(Default)]
struct Replaying {
    task: Option<JoinHandle<Result<usize, PostError>>>,
    /// Replays that failed in a row.
    failures: u32,
    /// No poll-started replay before this.
    not_before: Option<Instant>,
}

/// The sessions whose kept events the link sends: its own (env) session,
/// then the session the hub bound it to when that is another one.
fn replay_sessions(config: &LinkConfig) -> Vec<String> {
    let mut sessions = vec![config.register.session_id.clone()];
    let bound = config
        .status
        .as_ref()
        .and_then(|watch| watch.bound.lock().ok().and_then(|bound| bound.clone()));
    if let Some(bound) = bound
        && bound != sessions[0]
    {
        sessions.push(bound);
    }
    sessions
}

/// Sends the kept hook events of `sessions`, each session in order and on
/// its own, within one [`REPLAY_TIMEOUT`]: a session whose spool is stuck
/// (the stale env session after `/clear`) never holds back the next one. The
/// first error is the task's result, for the backoff. Its own task: the link
/// does not wait for it. At most one runs: a start while the last replay
/// still runs starts none. A replay of a hook at the same time only sends an
/// event twice, and the hub keeps one.
fn spawn_replay(config: &LinkConfig, sessions: Vec<String>, replaying: &mut Replaying) {
    if replaying.task.is_some() {
        return;
    }
    let Some(replay) = config.replay.clone() else {
        return;
    };
    let secret = config.secret.clone();
    replaying.task = Some(tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + REPLAY_TIMEOUT;
        let mut total = 0;
        let mut failed = None;
        for session in &sessions {
            match spool::replay(&replay.spool, session, &replay.hook_addr, &secret, deadline).await
            {
                Ok(sent) => total += sent,
                Err(error) => {
                    failed.get_or_insert(error);
                }
            }
        }
        if total > 0 {
            info!(sent = total, "kept hook events delivered");
        }
        failed.map_or(Ok(total), Err)
    }));
}

/// Takes the result of a finished replay: a success clears the backoff, a
/// failure doubles it (2 s up to [`SPOOL_BACKOFF_MAX`]), warning once per
/// run of failures.
async fn reap(replaying: &mut Replaying) {
    if !replaying.task.as_ref().is_some_and(JoinHandle::is_finished) {
        return;
    }
    let Some(task) = replaying.task.take() else {
        return;
    };
    let error = match task.await {
        Ok(Ok(_)) => {
            replaying.failures = 0;
            replaying.not_before = None;
            return;
        }
        Ok(Err(error)) => error.to_string(),
        Err(_) => "the replay task stopped".to_owned(),
    };
    if replaying.failures == 0 {
        warn!(%error, "kept hook events not delivered; retrying");
    } else {
        debug!(%error, failures = replaying.failures, "kept hook events not delivered again");
    }
    replaying.failures = replaying.failures.saturating_add(1);
    let factor = 1u32
        .checked_shl(replaying.failures.min(31))
        .unwrap_or(u32::MAX);
    let pause = SPOOL_POLL.saturating_mul(factor).min(SPOOL_BACKOFF_MAX);
    replaying.not_before = Some(Instant::now() + pause);
}

/// One look of a registered link at the spool: starts a replay when one of
/// its sessions has kept events, none runs and the backoff allows it. An
/// empty spool ends the backoff: whatever failed was sent by someone else (a
/// hook) or aged out, so the next kept event goes within a poll.
async fn poll_spool(config: &LinkConfig, replaying: &mut Replaying) {
    reap(replaying).await;
    let Some(replay) = &config.replay else {
        return;
    };
    if replaying.task.is_some() {
        return;
    }
    let sessions = replay_sessions(config);
    // Names only, a directory or two: inline, once a second.
    if !sessions
        .iter()
        .any(|session| spool::has_kept(&replay.spool, session))
    {
        replaying.failures = 0;
        replaying.not_before = None;
        return;
    }
    if replaying.not_before.is_none_or(|at| Instant::now() >= at) {
        spawn_replay(config, sessions, replaying);
    }
}

/// Deletes old spool files of every session, off the loop; nobody waits.
fn spawn_sweep(config: &LinkConfig) {
    if let Some(replay) = &config.replay {
        let root = replay.spool.clone();
        tokio::task::spawn_blocking(move || spool::sweep(&root, SystemTime::now()));
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum LinkEvent {
    /// Registered with the hub (again, after a reconnect). `files`: the hub
    /// takes `file_offer`; `albums`: also album offers; `file_grant`: the
    /// hub grants the publish of a saved frontend file
    /// ([`HubMsg::Registered`]).
    Up {
        files: bool,
        albums: bool,
        reply_permits: Option<u64>,
        file_grant: bool,
    },
    /// The link dropped; reconnecting.
    Down,
    Message(HubMsg),
}

#[derive(Debug, thiserror::Error)]
enum ConnectError {
    #[error("cannot reach the hub: {0:?}")]
    Io(std::io::ErrorKind),
    #[error("hub handshake timed out")]
    Timeout,
    #[error("hub rejected the agent: {0:?}")]
    Rejected(Rejection),
    #[error("hub handshake failed: {0}")]
    Wire(#[from] WireError),
}

/// Starts the link task. Send to the returned sender; read link state and hub
/// messages from the receiver. Dropping either one stops the task.
pub fn spawn(config: LinkConfig) -> (mpsc::Sender<AgentMsg>, mpsc::Receiver<LinkEvent>) {
    spawn_link(config, None)
}

pub(crate) fn spawn_link(
    config: LinkConfig,
    codex_instance: Option<u64>,
) -> (mpsc::Sender<AgentMsg>, mpsc::Receiver<LinkEvent>) {
    let (outbox_tx, outbox) = mpsc::channel(QUEUE);
    let (events, events_rx) = mpsc::channel(QUEUE);
    tokio::spawn(run(config, outbox, events, codex_instance));
    (outbox_tx, events_rx)
}

async fn run(
    config: LinkConfig,
    mut outbox: mpsc::Receiver<AgentMsg>,
    events: mpsc::Sender<LinkEvent>,
    codex_instance: Option<u64>,
) {
    let mut attempt = 0u32;
    let mut last_error = String::new();
    let mut verdicts = VecDeque::with_capacity(RECENT_VERDICTS);
    let mut replaying = Replaying::default();
    let mut held = Vec::new();
    if codex_instance.is_some()
        && let Some(replay) = &config.replay
    {
        let session = config.register.session_id.clone();
        let root = replay.spool.clone();
        held = tokio::task::spawn_blocking(move || {
            spool::pending(&root, &session, SystemTime::now())
                .into_iter()
                .filter(|(_, post)| matches!(post.event, wire::HookEvent::Stop { .. }))
                .take(spool::MAX_TURN_FILES)
                .map(|(_, post)| post.event_id)
                .collect()
        })
        .await
        .unwrap_or_default();
    }
    loop {
        if outbox.is_closed() || events.is_closed() {
            return;
        }
        match connect(&config, codex_instance, &held).await {
            Ok(Linked {
                reader,
                write,
                files,
                albums,
                heartbeat,
                reply_permits,
                file_grant,
            }) => {
                attempt = 0;
                last_error.clear();
                info!("registered with the hub");
                reap(&mut replaying).await;
                replaying.failures = 0;
                replaying.not_before = None;
                spawn_replay(&config, replay_sessions(&config), &mut replaying);
                spawn_sweep(&config);
                if events
                    .send(LinkEvent::Up {
                        files,
                        albums,
                        reply_permits,
                        file_grant,
                    })
                    .await
                    .is_err()
                {
                    return;
                }
                let heartbeat =
                    (config.register.heartbeat && heartbeat).then_some(config.heartbeat);
                let link = Link {
                    reply_permits,
                    reader,
                    write,
                    heartbeat,
                };
                let stopped = serve(
                    link,
                    &mut outbox,
                    &events,
                    &mut verdicts,
                    &config,
                    &mut replaying,
                )
                .await;
                if stopped || events.send(LinkEvent::Down).await.is_err() {
                    return;
                }
                info!("hub link lost; reconnecting");
            }
            Err(error) => {
                // One warning per kind of failure, not one per attempt.
                let text = error.to_string();
                if text != last_error {
                    warn!(%error, "hub link not established; retrying");
                    last_error = text;
                } else {
                    debug!(%error, attempt, "hub link retry failed");
                }
            }
        }
        if outbox.is_closed() || events.is_closed() {
            return;
        }
        tokio::time::sleep(config.backoff.delay(attempt)).await;
        attempt = attempt.saturating_add(1);
    }
}

type LinkRead = BufReader<ReadHalf<Stream>>;
type LinkWrite = WriteHalf<Stream>;

async fn write_agent_msg(write: &mut LinkWrite, msg: &AgentMsg) -> Result<(), WireError> {
    tokio::time::timeout(WRITE_TIMEOUT, wire::write_msg(write, msg))
        .await
        .unwrap_or(Err(WireError::Io(std::io::ErrorKind::TimedOut)))
}

/// A registered connection and what the hub said it does.
struct Linked {
    reader: LinkRead,
    write: LinkWrite,
    files: bool,
    albums: bool,
    heartbeat: bool,
    reply_permits: Option<u64>,
    file_grant: bool,
}

async fn connect(
    config: &LinkConfig,
    codex_instance: Option<u64>,
    held: &[wire::EventId],
) -> Result<Linked, ConnectError> {
    let handshake = async {
        let stream = config
            .addr
            .connect()
            .await
            .map_err(|error| ConnectError::Io(error.kind()))?;
        let (read, mut write) = tokio::io::split(stream);
        let hello = AgentMsg::Hello {
            secret: config.secret.clone(),
        };
        write_agent_msg(&mut write, &hello).await?;
        let mut register = config.register.clone();
        if let Some(source) = config.sandbox.clone()
            && let Ok(state) = tokio::task::spawn_blocking(move || source.state()).await
        {
            register.sandbox = Some(state);
        }
        let registration = match codex_instance {
            Some(instance) => AgentMsg::RegisterCodex {
                register,
                instance,
                replay: held.to_vec(),
            },
            None => AgentMsg::Register(register),
        };
        write_agent_msg(&mut write, &registration).await?;
        let mut reader = BufReader::new(read);
        let mut line = Vec::new();
        wire::read_line(&mut reader, &mut line).await?;
        match wire::decode::<HubMsg>(&line)? {
            HubMsg::Registered {
                files,
                albums,
                heartbeat,
                reply_permits,
                file_grant,
            } => Ok(Linked {
                reader,
                write,
                files,
                albums,
                heartbeat,
                reply_permits: reply_permits.filter(|_| config.register.reply_permits),
                file_grant,
            }),
            HubMsg::Rejected { reason } => Err(ConnectError::Rejected(reason)),
            _ => Err(ConnectError::Wire(WireError::Malformed)),
        }
    };
    tokio::time::timeout(CONNECT_TIMEOUT, handshake)
        .await
        .unwrap_or(Err(ConnectError::Timeout))
}

/// The transcript stream may be stalled by Telegram. Observe completions
/// independently, without blocking the heartbeat, and replay the bounded
/// history on each new binding. Send only changes after catching up.
async fn watch_shells_for_session(session: String, cwd: String, tx: mpsc::Sender<AgentMsg>) {
    let own = session.clone();
    let Ok(Some(mut project)) = tokio::task::spawn_blocking(move || {
        tail::OwnProject::new(tail::projects_root()?, Some(&own), Some(&cwd))
    })
    .await
    else {
        return;
    };
    let mut observer = tail::tasks::Observer::default();
    let mut reported = Vec::new();
    let mut previous = Vec::new();
    loop {
        let id = session.clone();
        let Ok((state, folder, more)) = tokio::task::spawn_blocking(move || {
            let more = observer.scan(&project, &id);
            (observer, project, more)
        })
        .await
        else {
            return;
        };
        (observer, project) = (state, folder);
        let pair = |(id, call): (&str, &str)| (id.to_owned(), call.to_owned());
        // Deliver terminal pairs page by page before the recent ring
        // wraps. Only the caught-up live list can confirm saved launches.
        let live: Vec<_> = if more {
            Vec::new()
        } else {
            observer.live().map(pair).collect()
        };
        let done: Vec<_> = observer.finished().map(pair).collect();
        if live != previous || done != reported {
            let finished = done
                .iter()
                .filter(|pair| !reported.contains(pair))
                .cloned()
                .collect();
            let msg = AgentMsg::ShellState {
                session_id: session.clone(),
                at_ms: wire::wall_ms(),
                live: live.clone(),
                finished,
            };
            if tx.send(msg).await.is_err() {
                return;
            }
            previous = live;
            reported = done;
        }
        if more {
            tokio::task::yield_now().await;
        } else {
            tokio::time::sleep(STATUS_POLL).await;
        }
    }
}

/// One registered connection; `heartbeat` when both ends keep one.
struct Link {
    reply_permits: Option<u64>,
    reader: LinkRead,
    write: LinkWrite,
    heartbeat: Option<Heartbeat>,
}

/// Runs one registered link. Returns `true` when the owner is gone (stop),
/// `false` when the link dropped (reconnect). `verdicts`: ids of verdicts
/// already passed on, newest last. The hub's pings end here and never
/// reach the owner, so a busy owner does not hold them up; so do its
/// `bound`s, after which the link sends the numbers of `config.status`
/// itself. While it runs, the link sends kept hook events once a second
/// when there are some ([`Replaying`]).
async fn serve(
    link: Link,
    outbox: &mut mpsc::Receiver<AgentMsg>,
    events: &mpsc::Sender<LinkEvent>,
    verdicts: &mut VecDeque<u64>,
    config: &LinkConfig,
    replaying: &mut Replaying,
) -> bool {
    let status = config.status.as_ref();
    let Link {
        reply_permits,
        reader,
        mut write,
        heartbeat,
    } = link;
    let mut liveness = Liveness::new(heartbeat);
    let (frames_tx, mut frames) = mpsc::channel(QUEUE);
    let reader_task = ReadTask::spawn(read_hub_frames(reader, frames_tx));
    // Nothing is sent before this connection's `bound`.
    let mut numbers: Option<StatusState> = None;
    let (shell_tx, mut shells) = mpsc::channel(1);
    let mut observer = None;
    let mut poll = tokio::time::interval(STATUS_POLL);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut spool_poll = tokio::time::interval(SPOOL_POLL);
    spool_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The registration swept just now.
    let mut swept = Instant::now();
    let stopped = loop {
        let next_beat = liveness.next();
        // What to write to the hub now.
        let due = tokio::select! {
            frame = frames.recv() => {
                if frame.is_some() {
                    liveness.heard();
                }
                match frame {
                    Some(Ok(HubMsg::Ping)) => None,
                    Some(Ok(HubMsg::Bound { session_id, watch_shells })) => match status {
                        Some(watch) => {
                            watch.bind(&session_id);
                            observer = watch_shells.then(|| {
                                let session = session_id.clone();
                                let cwd = config.register.cwd.clone();
                                let tx = shell_tx.clone();
                                ReadTask::spawn(async move {
                                    watch_shells_for_session(session, cwd, tx).await;
                                })
                            });
                            let mut state = StatusState {
                                watch,
                                session: session_id,
                                sent: None,
                                marked: None,
                            };
                            let due = state.due();
                            numbers = Some(state);
                            due
                        }
                        None => None,
                    },
                    Some(Ok(msg)) => {
                        let ack = match &msg {
                            HubMsg::PermissionVerdict { verdict_id, .. } => *verdict_id,
                            _ => None,
                        };
                        let repeated = ack.is_some_and(|id| verdicts.contains(&id));
                        if !repeated && events.send(LinkEvent::Message(msg)).await.is_err() {
                            break true;
                        }
                        let Some(verdict_id) = ack else {
                            continue;
                        };
                        if !repeated {
                            if verdicts.len() == RECENT_VERDICTS {
                                verdicts.pop_front();
                            }
                            verdicts.push_back(verdict_id);
                        }
                        Some(AgentMsg::PermissionAck { verdict_id })
                    }
                    Some(Err(WireError::Version)) => {
                        warn!("hub changed protocol version; reconnecting");
                        break false;
                    }
                    Some(Err(error @ (WireError::Closed | WireError::TooLong | WireError::Io(_)))) => {
                        debug!(%error, "hub link ended");
                        break false;
                    }
                    Some(Err(error)) => {
                        warn!(%error, "hub line ignored");
                        None
                    }
                    None => break false,
                }
            }
            msg = outbox.recv() => match msg {
                Some(msg) => Some(msg),
                None => break true,
            },
            msg = shells.recv(), if observer.is_some() => msg.filter(|msg| {
                matches!(msg, AgentMsg::ShellState { session_id, .. }
                    if numbers.as_ref().is_some_and(|state| state.session == *session_id))
            }),
            _ = poll.tick(), if numbers.is_some() => numbers.as_mut().and_then(StatusState::due),
            _ = spool_poll.tick(), if config.replay.is_some() => {
                poll_spool(config, replaying).await;
                if swept.elapsed() >= SPOOL_SWEEP {
                    swept = Instant::now();
                    spawn_sweep(config);
                }
                None
            }
            beat = wire::beat(next_beat) => match beat {
                Beat::Ping => Some(AgentMsg::Ping),
                // A frame read meanwhile goes first.
                Beat::Dead if !frames.is_empty() => None,
                Beat::Dead => {
                    info!("hub silent past the heartbeat timeout; reconnecting");
                    break false;
                }
            },
        };
        if let Some(msg) = due {
            // The outbox survives reconnects. A request or body never does,
            // in particular when the next hub only understands legacy Reply.
            match &msg {
                AgentMsg::ReserveReply { link, .. } | AgentMsg::SubmitReply { link, .. }
                    if Some(*link) != reply_permits =>
                {
                    continue;
                }
                AgentMsg::Reply { .. } if reply_permits.is_some() => continue,
                _ => {}
            }
            if let Err(error) = write_agent_msg(&mut write, &msg).await {
                debug!(%error, "write to hub failed");
                break false;
            }
            liveness.said();
        }
    };
    reader_task.stop().await;
    stopped
}

async fn read_hub_frames(mut reader: LinkRead, frames: mpsc::Sender<Result<HubMsg, WireError>>) {
    let mut line = Vec::new();
    loop {
        let frame = match wire::read_line(&mut reader, &mut line).await {
            Ok(()) => wire::decode::<HubMsg>(&line),
            Err(error) => {
                let _ = frames.send(Err(error)).await;
                return;
            }
        };
        line.clear();
        if frames.send(frame).await.is_err() {
            return;
        }
    }
}

/// Longest JSON-RPC line read from Claude Code; a longer one is skipped and
/// answered with a parse error.
pub const MAX_RPC_LINE: usize = 8 << 20;
const FRAMES: usize = 64;
pub const PANIC_MESSAGE: &str = "cctg agent: internal error";

/// Writes the fixed panic diagnostic without including the panic payload.
/// The binary's panic hook passes stderr here; taking a writer keeps the
/// security and stdout-purity behavior directly testable.
pub fn write_panic_message(mut stderr: impl Write) -> std::io::Result<()> {
    writeln!(stderr, "{PANIC_MESSAGE}")
}

/// One line from stdin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    Line(Vec<u8>),
    TooLong,
}

/// Writes one key into the claude console; `false` when it was not written.
pub type Presser = Arc<dyn Fn(ConsoleKey) -> bool + Send + Sync>;
/// Types one line into the input box of the claude console and returns the
/// text of a panel it opened ([`keys::type_command`]).
pub type Typist = Arc<dyn Fn(&str) -> (Typed, Option<String>) + Send + Sync>;

/// What the agent can do in its claude's console.
#[derive(Clone)]
pub struct Console {
    pub press: Presser,
    pub type_line: Typist,
}

/// Folders of the agent.
#[derive(Debug, Clone, Default)]
pub struct Dirs {
    /// The agent's own project folder ([`tail::OwnProject`]): transcript
    /// and session reads are answered only from it; without one, none are.
    pub project: Option<Arc<tail::OwnProject>>,
    /// The session's working folder: files from the topic are kept under
    /// it ([`files::save`]) and a relative `send_file` path starts there.
    pub work: Option<PathBuf>,
    /// The claude program of the helper run that compresses a group
    /// history (TASK-077, [`compress::program`]); `None`: no compression,
    /// every such ask is answered `unreadable`.
    pub claude: Option<PathBuf>,
    /// Sandbox mode of the session folder (TASK-087): `!` lines and slash
    /// commands that widen the boundary are not typed, `send_file` reads only
    /// inside the folder, files from the topic stay in the folder. `None`:
    /// never sandboxed (tests).
    pub sandbox: Option<Arc<Guard>>,
    /// Where a file from the topic goes when `work` cannot hold it
    /// ([`files::fallback_inbox`]); `None`: nowhere else.
    pub fallback_inbox: Option<PathBuf>,
    /// What the agent switches the folder's sandbox with (TASK-090); `None`:
    /// every `sandbox_set` is answered `failed`.
    pub switch: Option<Switch>,
    /// Test-only hold between a finished file save and its publish
    /// (TASK-112 QA); `None` outside the tests that set one.
    #[cfg(test)]
    pub save_gate: Option<Arc<SaveGate>>,
    /// Test-only shortening of the publish-grant wait (TASK-112);
    /// `None` keeps [`FILE_GRANT_FOR`].
    #[cfg(test)]
    pub grant_wait: Option<Duration>,
}

/// A test hold between a finished save and its publish (TASK-112 QA): the
/// loop signals the arrival and waits for [`SaveGate::open`], so a test
/// can deliver a `file_cancel` into the event queue in between.
#[cfg(test)]
#[derive(Debug, Default)]
pub struct SaveGate {
    arrived: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[cfg(test)]
impl SaveGate {
    /// Signals the arrival, then blocks until [`SaveGate::open`].
    async fn hold(&self) {
        self.arrived.notify_one();
        self.release.notified().await;
    }

    /// Waits until a publish holds at the gate.
    pub async fn wait_arrived(&self) {
        self.arrived.notified().await;
    }

    /// Lets the publish that holds at the gate (or the next one) through.
    pub fn open(&self) {
        self.release.notify_one();
    }
}

/// What the agent switches the sandbox with (TASK-090).
#[derive(Clone)]
pub struct Switch {
    /// The device as the checks see it.
    pub probe: Arc<dyn sandbox::preflight::Probe + Send + Sync>,
}

impl fmt::Debug for Switch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Switch")
    }
}

/// Runs the worker agent (`cctg agent-worker`, started by the shim) until
/// stdin closes. Returns the exit code: [`shim::HANDOVER`] after handing over
/// to a newer binary, else 0.
pub async fn run_stdio() -> i32 {
    let config = DeviceConfig::load();
    let session_id = std::env::var("CLAUDE_CODE_SESSION_ID").ok();
    let own_session = session_id.clone();
    let entrypoint = std::env::var("CLAUDE_CODE_ENTRYPOINT").ok();
    // Not env `CLAUDE_PID`: in an MCP server it is inherited from an outer
    // claude, or unset (TASK-004). The shim between claude and this worker
    // is no claude and the walk passes it.
    let claude_pid = proctree::current_lineage(None, None, "").claude_pid;
    let mut worker = Worker::from_env(
        |name| std::env::var(name).ok(),
        claude_pid,
        config.state_dir.clone(),
        None,
    );
    // Only the `cctg run` that started this claude restarts it (and, off
    // Windows, holds its terminal); an inherited `CCTG_RUN` of another
    // session's terminal does not count.
    if let (Some(run), Some(claude)) = (worker.run_pid, claude_pid) {
        let chain = tokio::task::spawn_blocking(move || proctree::ancestors(claude))
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        if !update::launched_by(&chain, run) {
            debug!("CCTG_RUN is not this claude's parent; no restarts");
            worker.run_pid = None;
        }
    }
    // The sandbox mark of this folder (TASK-087): without CLAUDE_PROJECT_DIR
    // the folder claude started the agent in.
    if worker.folder.is_none() {
        worker.folder = Some(PathBuf::from(device::canonical_cwd(&current_dir())));
    }
    // The profile this claude started with: later only a real change of it
    // restarts the session on "Обновить" (TASK-087).
    worker.remember_profile();
    worker.console = console_target(claude_pid, worker.run_pid, worker.state_dir.clone()).await;
    let console = worker.console.clone().map(|target| {
        let pressed = target.clone();
        Console {
            press: Arc::new(move |key| keys::press(&pressed, key)),
            type_line: Arc::new(move |text: &str| keys::type_command(&target, text)),
        }
    });
    // The file hash is this process's own file (the shim's copy); a new
    // build shows up in the file the copy came from. The hub is told the
    // build's source (TASK-035), which needs the hash only without a clean
    // commit.
    let (exe, build) = tokio::task::spawn_blocking(|| {
        let own = std::env::current_exe().ok();
        let build = own.as_deref().and_then(|own| client::build_of(own).ok());
        let exe = std::env::var_os(shim::SOURCE_VAR)
            .map(PathBuf::from)
            .or(own);
        (exe, build)
    })
    .await
    .unwrap_or_default();
    worker.exe = exe;
    worker.build = build;
    let client = worker.build.clone().and_then(|hash| {
        Some(Client {
            version: client::VERSION.to_owned(),
            build: client::identity(client::SOURCE, || Some(hash))?,
            self_update: worker.self_update(),
            codex_updates: None,
            permission_modes: true,
        })
    });
    // Status line numbers (TASK-058); files of sessions that ended without
    // their agent go first.
    let status = config.state_dir.clone().map(StatusWatch::new);
    if let Some(state) = config.state_dir.clone() {
        let _ =
            tokio::task::spawn_blocking(move || statusfile::prune(&state, SystemTime::now())).await;
    }
    // The folder's sandbox state for the menu switch (TASK-090), read again
    // at every registration; the one in `register` is only the fallback.
    let active = worker.sandbox_active;
    let sandbox_source = SandboxSource {
        marks_file: worker.marks_file.clone(),
        folder: worker.folder.clone().unwrap_or_default(),
        active,
    };
    let (hub, events) = match link_plan(session_id, entrypoint.as_deref(), &config) {
        Ok(plan) => {
            let register = Register {
                front_files: true,
                session_id: plan.session_id,
                host: config.host.clone(),
                cwd: device::canonical_cwd(&current_dir()),
                claude_pid,
                reply_permits: true,
                verdict_ack: true,
                transcript_reads: true,
                console_keys: console.is_some(),
                console_commands: console.is_some(),
                console_line_chars: keys::MAX_LINE_CHARS,
                client,
                files: true,
                session_reads: true,
                status_lines: status.is_some(),
                private_place: true,
                enrolled: None,
                heartbeat: true,
                sandbox: Some(SandboxState {
                    active,
                    wanted: active,
                    inherited: false,
                }),
            };
            let (outbox, events) = spawn(LinkConfig {
                addr: plan.agent,
                secret: plan.secret,
                register,
                backoff: Backoff::default(),
                replay: config.state_dir.as_deref().map(|state| Replay {
                    spool: spool::dir(state),
                    hook_addr: plan.hook,
                }),
                heartbeat: Heartbeat::default(),
                status: status.clone(),
                sandbox: Some(sandbox_source),
            });
            (Hub::Link(outbox), Some(events))
        }
        Err(reason) => {
            info!(reason = reason.text(), "no hub link");
            (Hub::Off(reason), None)
        }
    };
    let frames = read_frames(std::io::BufReader::new(std::io::stdin()));
    // Found by the env session's transcript, kept while it holds it and
    // looked for again when it does not (it moves into a worktree's project
    // folder and back, TASK-093): after `/clear` the env id is stale, the
    // folder is not (TASK-034 decision 12).
    let project = tokio::task::spawn_blocking(move || {
        let cwd = std::env::current_dir()
            .ok()
            .and_then(|dir| dir.into_os_string().into_string().ok());
        tail::projects_root()
            .and_then(|root| tail::OwnProject::new(root, own_session.as_deref(), cwd.as_deref()))
    })
    .await
    .ok()
    .flatten()
    .map(Arc::new);
    if project.is_none() {
        info!("no session id or config folder; session reads refused");
    }
    let dirs = Dirs {
        project,
        work: std::env::current_dir().ok(),
        claude: Some(compress::program(&|name| std::env::var_os(name), &|path| {
            path.is_file()
        })),
        sandbox: Some(Arc::new(Guard::from_env())),
        fallback_inbox: config.state_dir.as_deref().map(|state| {
            let session = std::env::var("CLAUDE_CODE_SESSION_ID").ok();
            files::fallback_inbox(state, session.as_deref())
        }),
        switch: Some(Switch {
            probe: Arc::new(sandbox::preflight::RealProbe),
        }),
        #[cfg(test)]
        save_gate: None,
        #[cfg(test)]
        grant_wait: None,
    };
    let worker = Some(Arc::new(worker));
    let ended = serve_channel(
        frames,
        tokio::io::stdout(),
        hub,
        events,
        dirs,
        console,
        worker,
    )
    .await;
    // A newer worker takes the session and its numbers over.
    if !matches!(ended, Ok(Ended::Handover))
        && let Some(status) = status
    {
        let _ = tokio::task::spawn_blocking(move || status.clean()).await;
    }
    match ended {
        Ok(Ended::Handover) => shim::HANDOVER,
        Ok(Ended::Input) => 0,
        Err(error) => {
            debug!(kind = ?error.kind(), "stdout closed");
            0
        }
    }
}

/// Where this agent presses and types: its claude's console on Windows;
/// elsewhere the terminal of the `cctg run` that started its claude, when
/// that one answers on its socket ([`crate::term`], TASK-044). `None`: no
/// console keys or commands.
async fn console_target(
    claude_pid: Option<u32>,
    run_pid: Option<u32>,
    state_dir: Option<PathBuf>,
) -> Option<keys::Target> {
    if cfg!(windows) {
        return claude_pid.map(keys::Target::Console);
    }
    let socket = crate::term::socket_path(&state_dir?, run_pid?);
    let probe = socket.clone();
    let answers = tokio::task::spawn_blocking(move || crate::term::screen(&probe).is_some())
        .await
        .unwrap_or(false);
    if !answers {
        info!("cctg run keeps no terminal for this claude; no console keys");
    }
    answers.then_some(keys::Target::Run(socket))
}

/// How this agent talks to the hub: as which session, and where.
#[derive(Debug)]
pub struct LinkPlan {
    pub secret: Secret,
    pub session_id: String,
    /// The agent listener and the hook endpoint (for the spool replay).
    pub agent: HubAddr,
    pub hook: HubAddr,
}

/// Whether this agent talks to the hub, and as which session.
pub fn link_plan(
    session_id: Option<String>,
    entrypoint: Option<&str>,
    config: &DeviceConfig,
) -> Result<LinkPlan, NoHub> {
    if entrypoint == Some("sdk-cli") {
        return Err(NoHub::Headless);
    }
    let session_id = session_id
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
        .ok_or(NoHub::NoSession)?;
    let off = |problem| {
        warn!(%problem, "hub link off");
        NoHub::NoConfig
    };
    let secret = config.secret.clone().map_err(off)?;
    let agent = config.hub(&config.agent_addr).map_err(off)?;
    let hook = config.hub(&config.hook_addr).map_err(off)?;
    Ok(LinkPlan {
        secret,
        session_id,
        agent,
        hook,
    })
}

fn current_dir() -> String {
    std::env::current_dir()
        .ok()
        .and_then(|dir| dir.into_os_string().into_string().ok())
        .unwrap_or_default()
}

/// Reads lines on a thread of its own: a blocking read cannot be cancelled,
/// and nobody waits for the thread once stdin is closed. The receiver ends
/// at end of input or on a read error.
pub fn read_frames<R: BufRead + Send + 'static>(mut reader: R) -> mpsc::Receiver<Frame> {
    let (tx, rx) = mpsc::channel(FRAMES);
    std::thread::spawn(move || {
        let mut line = Vec::new();
        loop {
            line.clear();
            match reader
                .by_ref()
                .take(MAX_RPC_LINE as u64)
                .read_until(b'\n', &mut line)
            {
                Ok(0) => return,
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return,
            }
            let frame = if line.last() != Some(&b'\n') && line.len() >= MAX_RPC_LINE {
                if !skip_line(&mut reader) {
                    let _ = tx.blocking_send(Frame::TooLong);
                    return;
                }
                Frame::TooLong
            } else {
                Frame::Line(std::mem::take(&mut line))
            };
            if tx.blocking_send(frame).is_err() {
                return;
            }
        }
    });
    rx
}

/// Discards input up to and including the next newline; `false` when the
/// input ends first.
fn skip_line(reader: &mut impl BufRead) -> bool {
    loop {
        let (found, used) = match reader.fill_buf() {
            Ok([]) => return false,
            Ok(buf) => match buf.iter().position(|&byte| byte == b'\n') {
                Some(at) => (true, at + 1),
                None => (false, buf.len()),
            },
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        };
        reader.consume(used);
        if found {
            return true;
        }
    }
}

/// The MCP loop: stdin frames and hub events in, JSON-RPC lines out. Returns
/// when stdin ends (the hub link stops with it) or stdout fails. Transcript
/// reads are answered only from `dirs.project` ([`tail::OwnProject`]);
/// files from the topic are kept under
/// `dirs.work`. Console keys are pressed and commands typed with `console`;
/// without one a `console_key` or `console_command` is answered as failed.
///
/// `worker` (TASK-040): the worker's place, for `update`. A resumed worker
/// starts with the channel initialized. On `update` see [`crate::update`]:
/// for a newer binary the loop writes [`shim::SWITCH`], answers every line
/// the shim still hands over, tells the hub it leaves and returns
/// [`Ended::Handover`] once the hub released it (or [`LEAVE_WAIT`] passed);
/// for a claude restart it leaves the hub, types `/exit` and runs on until
/// claude closes stdin. Without `worker` an `update` is ignored. A resumed
/// worker first tells Claude Code to list the tools again: it may offer
/// more than the worker Claude Code met.
///
/// A helper claude of a group history compression still running when the
/// loop returns is killed before this returns: the worker ends with
/// `std::process::exit`, which drops nothing (TASK-077).
pub async fn serve_channel<W: AsyncWrite + Unpin>(
    frames: mpsc::Receiver<Frame>,
    output: W,
    hub: Hub,
    events: Option<mpsc::Receiver<LinkEvent>>,
    dirs: Dirs,
    console: Option<Console>,
    worker: Option<Arc<Worker>>,
) -> std::io::Result<Ended> {
    let compressions = match &hub {
        Hub::Link(outbox) => {
            let compressor = dirs.claude.clone().map(|program| Compressor {
                program,
                work: dirs.work.clone(),
                timeout: COMPRESS_TIMEOUT,
            });
            Some(spawn_compressor(outbox.clone(), compressor))
        }
        Hub::Off(_) => None,
    };
    let requests = compressions
        .as_ref()
        .map(|compressions| compressions.requests.clone());
    let ended = serve_loop(frames, output, hub, events, dirs, console, worker, requests).await;
    if let Some(compressions) = compressions {
        compressions.stop().await;
    }
    ended
}

/// The loop of [`serve_channel`]; group histories to compress go to
/// `compressions`.
#[allow(clippy::too_many_arguments)]
async fn serve_loop<W: AsyncWrite + Unpin>(
    mut frames: mpsc::Receiver<Frame>,
    mut output: W,
    hub: Hub,
    mut events: Option<mpsc::Receiver<LinkEvent>>,
    dirs: Dirs,
    console: Option<Console>,
    worker: Option<Arc<Worker>>,
    compressions: Option<mpsc::Sender<Compression>>,
) -> std::io::Result<Ended> {
    let (reads, session_reads, console_jobs, outbox) = match &hub {
        Hub::Link(outbox) => (
            Some(spawn_reader(outbox.clone(), dirs.project.clone())),
            Some(spawn_session_reader(outbox.clone(), dirs.project.clone())),
            Some(spawn_console(outbox.clone(), console, dirs.sandbox.clone())),
            Some(outbox.clone()),
        ),
        Hub::Off(_) => (None, None, None, None),
    };
    // Whether the hub on line takes albums, read by the sender when a
    // transfer starts (a call can wait while the link reconnects).
    let (hub_albums, albums) = watch::channel(false);
    let mut sender = outbox
        .clone()
        .map(|outbox| spawn_sender(outbox, dirs.work.clone(), dirs.sandbox.clone(), albums));
    let mut server = channel::Server::new(hub);
    if worker.is_some() {
        server.require_registration();
    }
    if worker.as_ref().is_some_and(|worker| worker.resumed) {
        server = server.initialized();
        output.write_all(&channel::tools_changed()).await?;
        output.flush().await?;
    }
    // What the hub said at the last registration; nothing while it is away.
    let mut hub_files = false;
    // The hub on line grants the publish of a saved frontend file
    // (TASK-112 round 5); a hub before that gets the publish on the
    // agent's own authority, as before.
    let mut file_grant = false;
    let grant_wait = FILE_GRANT_FOR;
    #[cfg(test)]
    let grant_wait = dirs.grant_wait.unwrap_or(grant_wait);
    // Saved frontend files whose publish waits for the hub's grant, each
    // with the end of its wait; the loop keeps serving everything else
    // meanwhile. Cleared unpublished on `down`.
    let mut grants: Vec<PendingGrant> = Vec::new();
    let mut inbox: Option<Incoming> = None;
    // Transfers the hub cancelled (a `/clear` rebound the link, TASK-112):
    // their frames are dropped and a finished one is never published.
    let mut cancelled: std::collections::HashSet<u64> = std::collections::HashSet::new();
    // Hub events taken in ahead of their turn: the publish check of a
    // finished save drains the queue for cancels (TASK-112 QA); these are
    // served before the channel, in their order.
    let mut pending: VecDeque<LinkEvent> = VecDeque::new();
    // A complete file from the topic being written to disk, off the loop:
    // hub events wait until its message went to Claude, so the ones after it
    // stay after it; Claude Code's lines are answered meanwhile.
    let mut saving: Option<tokio::task::JoinHandle<Saved>> = None;
    let mut leaving: Option<Leaving> = None;
    // The hub's release being downloaded for an `update` (TASK-050).
    let mut downloading: Option<(u64, Download, Arc<download::Gate>)> = None;
    // The sandbox switch running off the loop (TASK-090), one at a time.
    let mut switching: Option<JoinHandle<()>> = None;
    let mut frames_open = true;
    let answer = |update_id, outcome| {
        let outbox = outbox.clone();
        async move {
            info!(?outcome, "update answered");
            if let Some(outbox) = outbox {
                let _ = outbox
                    .send(AgentMsg::UpdateAnswer { update_id, outcome })
                    .await;
            }
        }
    };
    loop {
        let deadline = leaving.as_ref().and_then(Leaving::until);
        let grant_deadline = grants.iter().map(|(_, at, ..)| *at).min();
        let reply_deadline = server.reply_deadline();
        let lines = tokio::select! {
            ()=sleep_until(reply_deadline.unwrap_or_else(Instant::now)), if reply_deadline.is_some()=>server.cancel_reply(),
            frame = frames.recv(), if frames_open => match frame {
                Some(Frame::Line(line)) => {
                    let mut lines = server.on_line(&line);
                    for call in server.take_file_calls() {
                        lines.extend(start_upload(sender.as_ref(), hub_files, call));
                    }
                    lines
                }
                Some(Frame::TooLong) => server.on_oversized_line(),
                None => match leaving {
                    // The shim sends nothing more: every line was answered.
                    Some(Leaving::Draining { update_id }) => {
                        frames_open = false;
                        answer(update_id, UpdateOutcome::Reloading).await;
                        leaving = Some(Leaving::Released {
                            update_id,
                            restart: false,
                            until: Instant::now() + LEAVE_WAIT,
                        });
                        Vec::new()
                    }
                    _ => break,
                },
            },
            () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                match leaving.take() {
                    Some(Leaving::Released { restart: false, .. }) => {
                        warn!("hub did not release the agent in time; handing over anyway");
                        output.flush().await?;
                        return Ok(Ended::Handover);
                    }
                    Some(Leaving::Released { update_id, .. }) => {
                        warn!("hub did not release the agent in time; claude stays");
                        answer(update_id, UpdateOutcome::Failed).await;
                    }
                    Some(Leaving::Exiting { update_id, .. }) => {
                        warn!("claude did not exit after /exit; restart request withdrawn");
                        if let Some(worker) = &worker {
                            worker.withdraw_request();
                        }
                        answer(update_id, UpdateOutcome::Failed).await;
                    }
                    other => leaving = other,
                }
                Vec::new()
            }
            () = sleep_until(grant_deadline.unwrap_or_else(Instant::now)), if grant_deadline.is_some() => {
                // A publish grant that did not come in time never comes:
                // the hub refused it (cancel, rebind, expiry) or the link
                // is gone. The file stays unpublished; the hub's book ends
                // the op `Unknown` on its own deadline.
                let now = Instant::now();
                grants.retain(|(transfer_id, at, ..)| {
                    if *at <= now {
                        info!(transfer_id, "no publish grant in time; the file is not published");
                        false
                    } else {
                        true
                    }
                });
                Vec::new()
            }
            fetched = async {
                match downloading.as_mut() {
                    Some((_, task, _)) => task.await,
                    None => std::future::pending().await,
                }
            }, if downloading.is_some() => {
                let update_id = downloading.take().map_or(0, |(update_id, ..)| update_id);
                match (fetched, worker.clone()) {
                    (Ok(Ok(_)), Some(worker)) => {
                        follow_plan(&worker, update_id, &mut leaving, &answer, None, None).await
                    }
                    // The release did not come, but a build put in place
                    // otherwise (install.sh, cctg deploy) is still taken.
                    (
                        Ok(Err(failure @ (download::Failure::Missing | download::Failure::Download))),
                        Some(worker),
                    ) => {
                        let failed = Some(download_outcome(failure));
                        follow_plan(&worker, update_id, &mut leaving, &answer, failed, None).await
                    }
                    (Ok(Err(failure)), _) => {
                        answer(update_id, download_outcome(failure)).await;
                        Vec::new()
                    }
                    _ => {
                        answer(update_id, UpdateOutcome::Failed).await;
                        Vec::new()
                    }
                }
            }
            saved = async {
                match saving.as_mut() {
                    Some(save) => save.await,
                    None => std::future::pending().await,
                }
            }, if saving.is_some() => {
                saving = None;
                // A test holds the publish here to slip a cancel in
                // (TASK-112 QA).
                #[cfg(test)]
                if let Some(gate) = &dirs.save_gate {
                    gate.hold().await;
                }
                // The events queued while the save ran are taken in before
                // the publish decision (TASK-112 QA), in their order: a
                // cancel of this transfer among them gates the publish,
                // while a `down` followed by the next link's events must
                // not — that link's cancels are applied when their turn
                // comes, not ahead of the `down` that would wipe them.
                if let Some(events) = events.as_mut() {
                    while let Ok(event) = events.try_recv() {
                        pending.push_back(event);
                    }
                }
                match saved {
                    // A transfer the hub cancelled while it saved (a
                    // `/clear` rebound the link, TASK-112) is not
                    // published: neither the note to Claude nor the receipt.
                    Ok((transfer_id, _))
                        if cancelled.contains(&transfer_id)
                            || cancel_before_down(&pending, transfer_id) =>
                    {
                        info!("a cancelled file from the hub not published");
                        Vec::new()
                    }
                    // Publish-by-grant (TASK-112 round 5): a hub that
                    // grants decides against its own book of rebinds,
                    // cancels and expiries; nothing is published without
                    // its `front_file_publish`.
                    Ok((transfer_id, (inbound, receipt @ Some(_))))
                        if file_grant && outbox.is_some() =>
                    {
                        let outbox = outbox.as_ref().expect("checked");
                        if outbox
                            .send(AgentMsg::FrontFileReady { transfer_id })
                            .await
                            .is_err()
                        {
                            debug!("hub link closed before the file ready; the file is not published");
                            Vec::new()
                        } else {
                            grants.push((
                                transfer_id,
                                Instant::now() + grant_wait,
                                inbound,
                                receipt.expect("checked"),
                            ));
                            Vec::new()
                        }
                    }
                    Ok((_, (inbound, receipt))) => {
                        // The receipt of a frontend's file goes first: the
                        // hub's action waits for it (TASK-112).
                        if let (Some(outbox), Some(receipt)) = (&outbox, receipt)
                            && outbox.send(receipt).await.is_err()
                        {
                            debug!("hub link closed before the file receipt");
                        }
                        server.on_link(LinkEvent::Message(inbound))
                    }
                    Err(_) => {
                        warn!("saving a file from the topic failed");
                        Vec::new()
                    }
                }
            }
            event = recv_event(&mut events, &mut pending), if events.is_some() && saving.is_none() => match event {
                Some(LinkEvent::Message(HubMsg::Update { update_id, release, sandbox_folder })) => {
                    let Some(worker) = worker
                        .clone()
                        .filter(|_| leaving.is_none() && downloading.is_none())
                        // Never a restart in the middle of a sandbox switch.
                        .filter(|_| switching.as_ref().is_none_or(JoinHandle::is_finished))
                    else {
                        debug!("update without a worker, during another one or a switch; ignored");
                        continue;
                    };
                    match (release, worker.exe.clone(), sandbox_folder) {
                        // A restart for the sandbox mode only (TASK-090):
                        // nothing is downloaded.
                        (_, _, Some(folder)) => {
                            let mode = Some(PathBuf::from(folder));
                            follow_plan(&worker, update_id, &mut leaving, &answer, None, mode).await
                        }
                        // The hub's release first (TASK-050), off the loop:
                        // Claude Code's lines are answered meanwhile.
                        (Some(tag), Some(exe), None) if worker.self_update() => {
                            let base = download::base_from_env();
                            let gate = Arc::new(download::Gate::default());
                            let task_gate = gate.clone();
                            downloading = Some((
                                update_id,
                                tokio::spawn(async move {
                                    download::fetch(&base, &tag, &exe, &task_gate).await
                                }),
                                gate,
                            ));
                            Vec::new()
                        }
                        _ => follow_plan(&worker, update_id, &mut leaving, &answer, None, None).await,
                    }
                }
                Some(LinkEvent::Message(HubMsg::SandboxSet { request_id, on })) => {
                    // Off the loop, one at a time; never while the agent
                    // leaves or takes a new build.
                    let busy = leaving.is_some()
                        || downloading.is_some()
                        || switching.as_ref().is_some_and(|task| !task.is_finished());
                    let refused = if busy {
                        Some(SandboxOutcome::Busy)
                    } else {
                        match (&outbox, &worker, &dirs.switch) {
                            (Some(outbox), Some(worker), Some(switch)) => {
                                switching = Some(spawn_switch(
                                    outbox.clone(),
                                    worker.clone(),
                                    switch.clone(),
                                    request_id,
                                    on,
                                ));
                                None
                            }
                            _ => Some(SandboxOutcome::Failed),
                        }
                    };
                    if let (Some(outcome), Some(outbox)) = (refused, &outbox) {
                        info!(on, ?outcome, "sandbox switch not started");
                        let _ = outbox
                            .send(AgentMsg::SandboxAnswer {
                                request_id,
                                outcome,
                                reason: None,
                                state: None,
                                folder: None,
                                restart: false,
                            })
                            .await;
                    }
                    Vec::new()
                }
                Some(LinkEvent::Message(HubMsg::Released { update_id, session_id })) => {
                    match leaving.take() {
                        Some(Leaving::Released { update_id: id, restart: false, .. }) if id == update_id => {
                            output.flush().await?;
                            return Ok(Ended::Handover);
                        }
                        Some(Leaving::Released { update_id: id, restart: true, .. }) if id == update_id => {
                            let typed = match worker.clone() {
                                Some(worker) => tokio::task::spawn_blocking(move || worker.restart(&session_id))
                                    .await
                                    .unwrap_or(Typed::Failed),
                                None => Typed::Failed,
                            };
                            info!(?typed, "claude restart");
                            match typed {
                                Typed::Sent => {
                                    leaving = Some(Leaving::Exiting {
                                        update_id,
                                        until: Instant::now() + EXIT_WAIT,
                                    });
                                }
                                Typed::Draft => answer(update_id, UpdateOutcome::DraftInInput).await,
                                Typed::Agents => answer(update_id, UpdateOutcome::AgentsRunning).await,
                                Typed::Failed => answer(update_id, UpdateOutcome::Failed).await,
                            }
                        }
                        other => {
                            debug!("release of another update; ignored");
                            leaving = other;
                        }
                    }
                    Vec::new()
                }
                Some(LinkEvent::Message(HubMsg::TranscriptRead { session_id, from, .. })) => {
                    // One read at a time: while one runs, a request waits in
                    // the slot and a further one is dropped (the hub asks
                    // again after its timeout). Its `path` is never opened:
                    // the agent builds the path from the session id.
                    if let Some(reads) = &reads
                        && reads.try_send((session_id, from)).is_err()
                    {
                        debug!("transcript read busy; request dropped");
                    }
                    Vec::new()
                }
                Some(LinkEvent::Message(HubMsg::SessionRead {
                    read_id,
                    ask: SessionAsk::Compress { text, limit },
                    ..
                })) => {
                    // Off the loop, one at a time (TASK-077); one beyond the
                    // queue is dropped: the hub's wait runs out and it cuts.
                    if let Some(compressions) = &compressions
                        && compressions.try_send((read_id, text, limit)).is_err()
                    {
                        debug!("compressions busy; request dropped");
                    }
                    Vec::new()
                }
                Some(LinkEvent::Message(HubMsg::SessionRead { read_id, session_id, ask })) => {
                    // The hub has few reads out per session (TASK-034); one
                    // beyond the queue is dropped and the hub's wait runs out.
                    if let Some(session_reads) = &session_reads
                        && session_reads.try_send((read_id, session_id, ask)).is_err()
                    {
                        debug!("session reads busy; request dropped");
                    }
                    Vec::new()
                }
                Some(LinkEvent::Message(HubMsg::ConsoleKey { key_id, key })) => {
                    // Presses queue up; one beyond the queue is dropped (the
                    // hub takes a missing answer as nothing done).
                    if let Some(console_jobs) = &console_jobs
                        && console_jobs.try_send(ConsoleJob::Key(key_id, key)).is_err()
                    {
                        debug!("console key queue full; key dropped");
                    }
                    Vec::new()
                }
                Some(LinkEvent::Message(HubMsg::ConsoleCommand { command_id, text })) => {
                    // Like keys: one beyond the queue is dropped, the hub
                    // forgets an unanswered command.
                    if let Some(console_jobs) = &console_jobs
                        && console_jobs.try_send(ConsoleJob::Line(command_id, text)).is_err()
                    {
                        debug!("console queue full; command dropped");
                    }
                    Vec::new()
                }
                Some(LinkEvent::Message(HubMsg::FileAnswer {
                    transfer_id,
                    outcome,
                    parts,
                    receipt,
                })) => {
                    if let Some(sender) = &sender {
                        let _ = sender.events.send(Upload::Answer {
                            transfer_id,
                            outcome,
                            parts,
                            receipt,
                        });
                    }
                    Vec::new()
                }
                Some(LinkEvent::Message(HubMsg::FileStart { transfer_id, name, size, kind, content, meta, front })) => {
                    // One file at a time: a new start drops an unfinished
                    // one (the hub's one fetch queue never interleaves two
                    // transfers on this link, TASK-112).
                    let limit = if front { files::MAX_FRONT_FILE } else { files::MAX_DOWNLOAD };
                    if cancelled.contains(&transfer_id) {
                        // The cancel overtook the start (the hub sent it
                        // while the fetch was still reading the file).
                        debug!("start of a cancelled file from the hub; dropped");
                        Vec::new()
                    } else if size > limit {
                        warn!(size, front, "file from the hub over the limit; dropped");
                        inbox = None;
                        Vec::new()
                    } else {
                        let incoming = Incoming {
                            transfer_id,
                            name,
                            kind,
                            content,
                            meta,
                            front,
                            assembly: files::Assembly::new(size),
                        };
                        if incoming.assembly.is_complete() {
                            inbox = None;
                            saving = Some(spawn_deliver(incoming, &dirs));
                            Vec::new()
                        } else {
                            inbox = Some(incoming);
                            Vec::new()
                        }
                    }
                }
                Some(LinkEvent::Message(HubMsg::FileCancel { transfer_id })) => {
                    // The transfer's session generation ended (a `/clear`,
                    // TASK-112): frames still on the way are dropped, a save
                    // already running is not published, a publish already
                    // waiting for its grant never happens.
                    cancelled.insert(transfer_id);
                    if let Some(at) = grants.iter().position(|(id, ..)| *id == transfer_id) {
                        grants.remove(at);
                        info!("a cancelled file from the hub not published");
                    }
                    if inbox
                        .as_ref()
                        .is_some_and(|incoming| incoming.transfer_id == transfer_id)
                    {
                        inbox = None;
                        info!("a cancelled file from the hub dropped");
                    }
                    Vec::new()
                }
                Some(LinkEvent::Message(HubMsg::FrontFilePublish { transfer_id })) => {
                    // The hub's publish grant (TASK-112 round 5): the
                    // transfer's binding was current when the hub processed
                    // the ready, and this grant is ordered before any later
                    // `bound` of a rebind on the same link. A grant polled
                    // past the wait's deadline is dropped, not published
                    // (TASK-112 QA round 6).
                    match take_live_grant(&mut grants, transfer_id, Instant::now()) {
                        Some((inbound, receipt)) => {
                            // The receipt of a frontend's file goes first:
                            // the hub's action waits for it (TASK-112).
                            if let Some(outbox) = &outbox
                                && outbox.send(receipt).await.is_err()
                            {
                                debug!("hub link closed before the file receipt");
                            }
                            server.on_link(LinkEvent::Message(inbound))
                        }
                        None => {
                            debug!("publish grant of a transfer not waited for; dropped");
                            Vec::new()
                        }
                    }
                }
                Some(LinkEvent::Message(HubMsg::FileChunk(chunk))) => {
                    match receive(&mut inbox, &chunk) {
                        Some(incoming) => {
                            saving = Some(spawn_deliver(incoming, &dirs));
                            Vec::new()
                        }
                        None => Vec::new(),
                    }
                }
                Some(event @ LinkEvent::Up { files, albums, file_grant: grant, .. }) => {
                    hub_files = files;
                    file_grant = grant;
                    hub_albums.send_replace(files && albums);
                    server.on_link(event)
                }
                Some(LinkEvent::Down) => {
                    // A transfer of either way ends with its link.
                    hub_files = false;
                    file_grant = false;
                    hub_albums.send_replace(false);
                    cancelled.clear();
                    if !grants.is_empty() {
                        // No grant can arrive over a dead link; the hub ends
                        // the ops `Unknown` on its own deadline.
                        info!("hub link lost; unpublished frontend files stay unpublished");
                        grants.clear();
                    }
                    if inbox.take().is_some() {
                        info!("hub link lost; the unfinished file from the topic is dropped");
                    }
                    if let Some(sender) = &sender {
                        let _ = sender.events.send(Upload::Lost);
                    }
                    server.on_link(LinkEvent::Down)
                }
                Some(event) => server.on_link(event),
                None => {
                    events = None;
                    server.on_link(LinkEvent::Down)
                }
            },
            answer = recv_answer(&mut sender), if sender.is_some() => match answer {
                Some(line) => vec![line],
                None => {
                    sender = None;
                    Vec::new()
                }
            },
        };
        for line in lines {
            output.write_all(&line).await?;
        }
        output.flush().await?;
    }
    output.flush().await?;
    // A download that has not begun its swap writes nothing now; a swap
    // cut off by the process exit could leave no binary in place, so one
    // that began is waited for (a write and two renames).
    if let Some((_, task, gate)) = downloading
        && !gate.close()
    {
        let _ = tokio::time::timeout(Duration::from_secs(30), task).await;
    }
    Ok(Ended::Input)
}

/// The hub's release on its way to the worker's file ([`download::fetch`]).
type Download = JoinHandle<Result<download::Fetched, download::Failure>>;

fn download_outcome(failure: download::Failure) -> UpdateOutcome {
    match failure {
        download::Failure::Download => UpdateOutcome::DownloadFailed,
        download::Failure::Missing => UpdateOutcome::NoReleaseBuild,
        download::Failure::Checksum => UpdateOutcome::ChecksumMismatch,
    }
}

/// Carries out what `update` leads to ([`Worker::plan`]), after the hub's
/// release was put in place when it sent one: a hand-over (the lines to
/// write, [`shim::SWITCH`]), a claude restart, or an answer. When the
/// release could not be put in place (`failed`), only a hand-over to a
/// newer file on disk goes on; anything else answers `failed`. With `mode`
/// (`update.sandbox_folder`, TASK-090) only [`Worker::mode_plan`] decides.
async fn follow_plan<F, Fut>(
    worker: &Arc<Worker>,
    update_id: u64,
    leaving: &mut Option<Leaving>,
    answer: &F,
    failed: Option<UpdateOutcome>,
    mode: Option<PathBuf>,
) -> Vec<Vec<u8>>
where
    F: Fn(u64, UpdateOutcome) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let plan = tokio::task::spawn_blocking({
        let worker = worker.clone();
        move || {
            if let Some(exe) = &worker.exe {
                download::recover_in(exe);
            }
            match mode {
                Some(switched) => worker.mode_plan(&switched),
                None => worker.plan(),
            }
        }
    })
    .await
    .unwrap_or(Plan::Failed);
    info!(?plan, "update asked");
    if let Some(outcome) = failed.filter(|_| plan != Plan::Reload) {
        answer(update_id, outcome).await;
        return Vec::new();
    }
    match plan {
        Plan::Reload => {
            *leaving = Some(Leaving::Draining { update_id });
            vec![shim::SWITCH.to_vec()]
        }
        Plan::Restart
            if tokio::task::spawn_blocking({
                let worker = worker.clone();
                move || worker.agents_on_screen()
            })
            .await
            .unwrap_or(false) =>
        {
            // Looked at before leaving too (and again before `/exit`):
            // waiting for background agents does not unbind the agent from
            // the hub.
            answer(update_id, UpdateOutcome::AgentsRunning).await;
            Vec::new()
        }
        Plan::Restart => {
            answer(update_id, UpdateOutcome::Restarting).await;
            *leaving = Some(Leaving::Released {
                update_id,
                restart: true,
                until: Instant::now() + LEAVE_WAIT,
            });
            Vec::new()
        }
        Plan::ManualRestart => {
            answer(update_id, UpdateOutcome::NeedsManualRestart).await;
            Vec::new()
        }
        Plan::UpToDate => {
            answer(update_id, UpdateOutcome::UpToDate).await;
            Vec::new()
        }
        Plan::Failed => {
            answer(update_id, UpdateOutcome::Failed).await;
            Vec::new()
        }
    }
}

/// How [`serve_channel`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// stdin closed.
    Input,
    /// Handed over to a newer binary; exit with [`shim::HANDOVER`].
    Handover,
}

/// How long a leaving agent waits for the hub's `released`.
pub const LEAVE_WAIT: Duration = Duration::from_secs(5);
/// How long claude gets to exit after `/exit` went in.
pub const EXIT_WAIT: Duration = Duration::from_secs(20);

/// An update in progress.
enum Leaving {
    /// [`shim::SWITCH`] went out; the lines the shim still hands over are
    /// answered until its stdin ends.
    Draining { update_id: u64 },
    /// The leaving answer went to the hub; `released` is due before `until`.
    Released {
        update_id: u64,
        restart: bool,
        until: Instant,
    },
    /// `/exit` went in; claude closes stdin before `until`.
    Exiting { update_id: u64, until: Instant },
}

impl Leaving {
    fn until(&self) -> Option<Instant> {
        match self {
            Self::Draining { .. } => None,
            Self::Released { until, .. } | Self::Exiting { until, .. } => Some(*until),
        }
    }
}

/// A file from the topic being received.
struct Incoming {
    transfer_id: u64,
    name: String,
    kind: FileKind,
    content: String,
    meta: BTreeMap<String, String>,
    /// A frontend's file (TASK-112): the hub waits for a `front_file_done`
    /// receipt of this transfer.
    front: bool,
    assembly: files::Assembly,
}

/// Takes a chunk of the file in `inbox`; returns the file once complete.
/// A chunk of another transfer is dropped; a broken one drops the file.
fn receive(inbox: &mut Option<Incoming>, chunk: &FileChunk) -> Option<Incoming> {
    let Some(incoming) = inbox
        .as_mut()
        .filter(|incoming| incoming.transfer_id == chunk.transfer_id)
    else {
        debug!("chunk of a file not being received; dropped");
        return None;
    };
    match incoming.assembly.push(chunk) {
        Ok(true) => inbox.take(),
        Ok(false) => None,
        Err(error) => {
            warn!(%error, "file from the topic broken; dropped");
            *inbox = None;
            None
        }
    }
}

/// A finished [`deliver`]: the transfer id (a cancel while it saved drops
/// the publish, TASK-112), the message for Claude and the frontend's
/// receipt.
type Saved = (u64, (HubMsg, Option<AgentMsg>));

/// How long a saved frontend file waits for the hub's publish grant
/// (TASK-112 round 5). The hub's own receipt deadline is longer, so its
/// expiry never outruns this wait; a grant that cannot come (a hub that
/// cancelled the transfer, a lost link) ends unpublished here.
const FILE_GRANT_FOR: Duration = Duration::from_secs(15);

/// A saved frontend file whose publish waits for the hub's grant: the
/// transfer id, the end of the wait, the message for Claude and the
/// receipt.
type PendingGrant = (u64, Instant, HubMsg, AgentMsg);

/// Spawns [`deliver`] off the loop, carrying the transfer id so the
/// publish drops a transfer the hub cancelled while it saved (TASK-112).
fn spawn_deliver(incoming: Incoming, dirs: &Dirs) -> tokio::task::JoinHandle<Saved> {
    let transfer_id = incoming.transfer_id;
    let work = dirs.work.clone();
    let fallback = dirs.fallback_inbox.clone();
    let sandbox = dirs.sandbox.clone();
    tokio::spawn(async move {
        (
            transfer_id,
            deliver(incoming, work, fallback, sandbox).await,
        )
    })
}

/// Saves a complete file from the topic and makes the message Claude reads:
/// where the file is, then the words that came with it; meta `file_kind`,
/// `file_size` and, when it was saved, `file_path`.
async fn deliver(
    incoming: Incoming,
    work: Option<PathBuf>,
    fallback: Option<PathBuf>,
    sandbox: Option<Arc<Guard>>,
) -> (HubMsg, Option<AgentMsg>) {
    let Incoming {
        transfer_id,
        name,
        kind,
        content,
        mut meta,
        front,
        assembly,
    } = incoming;
    let size = assembly.size();
    let name = files::clean_name(&name, kind.as_str());
    let bytes = assembly.into_bytes();
    let saved = tokio::task::spawn_blocking(move || {
        let sandboxed = sandbox.is_some_and(|guard| guard.on());
        files::save(
            work.as_deref(),
            fallback.as_deref(),
            &name,
            &bytes,
            SystemTime::now(),
            sandboxed,
        )
        .ok()
    })
    .await
    .ok()
    .flatten();
    if saved.is_some() {
        info!(kind = kind.as_str(), size, "file from the topic saved");
    } else {
        warn!(
            kind = kind.as_str(),
            size, "file from the topic could not be saved"
        );
    }
    meta.insert("file_kind".to_owned(), kind.as_str().to_owned());
    meta.insert("file_size".to_owned(), size.to_string());
    if let Some(path) = &saved {
        meta.insert("file_path".to_owned(), path.to_string_lossy().into_owned());
    }
    // Only a frontend's transfer is receipted (TASK-112); the inbound goes
    // either way, as it always did.
    let receipt = front.then_some(AgentMsg::FrontFileDone {
        transfer_id,
        saved: saved.is_some(),
    });
    (
        HubMsg::Inbound {
            content: file_content(kind, saved.as_deref(), size, &content, front),
            meta,
        },
        receipt,
    )
}

/// What Claude reads for a file from the topic or the client (TASK-112:
/// `front` names the cctg client as the source).
fn file_content(
    kind: FileKind,
    saved: Option<&Path>,
    size: u64,
    words: &str,
    front: bool,
) -> String {
    let kind = kind.as_str();
    let article = if kind.starts_with(['a', 'e', 'i', 'o', 'u']) {
        "An"
    } else {
        "A"
    };
    let from = if front {
        "the cctg client"
    } else {
        "the Telegram topic"
    };
    let mut content = match saved {
        Some(path) => format!(
            "{article} {kind} from {from} is saved at {} ({size} bytes).",
            path.display()
        ),
        None => format!(
            "{article} {kind} ({size} bytes) came from {from} but could not be saved on this machine."
        ),
    };
    if !words.is_empty() {
        content.push_str("\n\n");
        content.push_str(words);
    }
    content
}

/// How long the hub has to accept an offer: it answers at once when it
/// takes files, so silence means it does not.
pub const OFFER_WAIT: Duration = Duration::from_secs(10);
/// How long a `send_file` call waits for Telegram's answer before it says
/// the file is on its way; below Claude Code's two minutes after which a
/// call moves to the background.
pub const SENT_WAIT: Duration = Duration::from_secs(90);
/// `send_file` calls waiting behind the one being sent.
const UPLOADS: usize = 4;

/// The one worker that sends `send_file` files to the hub, one call at a time.
struct Sender {
    calls: mpsc::Sender<FileCall>,
    /// Hub answers and link losses, from the loop.
    events: mpsc::UnboundedSender<Upload>,
    /// Finished tool answer lines.
    answers: mpsc::Receiver<Vec<u8>>,
}

#[derive(Debug)]
enum Upload {
    Answer {
        transfer_id: u64,
        outcome: FileOutcome,
        parts: Vec<FileOutcome>,
        receipt: Option<FileReceipt>,
    },
    Lost,
}

/// Hands a `send_file` call to the sender; the answer line comes later.
/// Without a hub on line that takes files it is answered at once.
fn start_upload(sender: Option<&Sender>, hub_files: bool, call: FileCall) -> Option<Vec<u8>> {
    let refuse = |call: &FileCall, text: &str| Some(channel::tool_answer(&call.id, text, true));
    let Some(sender) = sender else {
        return refuse(&call, "cctg: no hub link; nothing was sent");
    };
    if !hub_files {
        return refuse(
            &call,
            "The cctg hub is not reachable right now, or it is older than this agent and takes no files; nothing was sent.",
        );
    }
    match sender.calls.try_send(call) {
        Ok(()) => None,
        Err(error) => refuse(
            &error.into_inner(),
            "Too many files are being sent; try again when they are done.",
        ),
    }
}

/// `albums`: whether the hub on line takes albums, as the loop last heard.
fn spawn_sender(
    outbox: mpsc::Sender<AgentMsg>,
    work: Option<PathBuf>,
    sandbox: Option<Arc<Guard>>,
    albums: watch::Receiver<bool>,
) -> Sender {
    let (calls, mut pending) = mpsc::channel::<FileCall>(UPLOADS);
    let (events, mut uploads) = mpsc::unbounded_channel();
    let (answer, answers) = mpsc::channel(UPLOADS + 1);
    tokio::spawn(async move {
        while let Some(call) = pending.recv().await {
            let (text, is_error) = upload(
                &call,
                &albums,
                &outbox,
                &mut uploads,
                work.as_deref(),
                sandbox.as_ref(),
            )
            .await;
            if answer
                .send(channel::tool_answer(&call.id, &text, is_error))
                .await
                .is_err()
            {
                return;
            }
        }
    });
    Sender {
        calls,
        events,
        answers,
    }
}

async fn recv_answer(sender: &mut Option<Sender>) -> Option<Vec<u8>> {
    match sender {
        Some(sender) => sender.answers.recv().await,
        None => None,
    }
}

/// One structured or legacy answer about a transfer.
#[derive(Debug, Clone)]
struct Answer {
    outcome: FileOutcome,
    parts: Vec<FileOutcome>,
    receipt: Option<FileReceipt>,
}

/// What is known about one offered file at the agent (TASK-128).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PartStatus {
    Confirmed,
    Rejected,
    Pending,
    Unknown,
    /// Telegram did not confirm it, but the hub kept it downloadably.
    Stored,
}

/// What the hub has told us about one transfer so far.
#[derive(Debug, Clone)]
struct TransferState {
    expected: usize,
    parts: Vec<PartStatus>,
    final_: bool,
    heard: bool,
    progress: bool,
    corrupt: bool,
    lost: bool,
}

impl TransferState {
    fn new(expected: usize) -> Self {
        Self {
            expected,
            parts: vec![PartStatus::Pending; expected],
            final_: false,
            heard: false,
            progress: false,
            corrupt: false,
            lost: false,
        }
    }
}

enum Apply {
    Accepted,
    Progress,
    Final,
    Corrupt,
    Refused(FileOutcome),
    Ignored,
}

fn receipt_status(part: FilePartReceipt) -> PartStatus {
    if part.confirmed {
        PartStatus::Confirmed
    } else if part.pending && !part.unknown {
        PartStatus::Pending
    } else if part.unknown {
        PartStatus::Unknown
    } else if part.rejected {
        PartStatus::Rejected
    } else {
        PartStatus::Unknown
    }
}

/// Applies one answer to a transfer. A receipt is read before the legacy
/// outcome; a malformed one makes the transfer unknown without a retry.
fn apply_answer(state: &mut TransferState, answer: &Answer, post_chunks: bool) -> Apply {
    if state.final_ {
        return Apply::Ignored;
    }
    if let Some(receipt) = &answer.receipt {
        state.heard = true;
        if receipt.parts.len() != state.expected {
            state.parts = vec![PartStatus::Unknown; state.expected];
            state.final_ = true;
            state.corrupt = true;
            return Apply::Corrupt;
        }
        state.parts = receipt
            .parts
            .iter()
            .map(|part| {
                let mut status = receipt_status(*part);
                // Only a confirmed refusal is a proven "Telegram did not take
                // it"; an unknown copy stays unconfirmed even when stored.
                if receipt.is_final
                    && status == PartStatus::Rejected
                    && part.stored == Some(FileStorageState::Available)
                {
                    status = PartStatus::Stored;
                }
                status
            })
            .collect();
        if receipt.is_final {
            state.final_ = true;
            return Apply::Final;
        }
        state.progress = true;
        return Apply::Progress;
    }
    match answer.outcome {
        FileOutcome::Accepted => Apply::Accepted,
        FileOutcome::Sent => {
            state.heard = true;
            state.parts = if state.expected == 1 && answer.parts.is_empty() {
                vec![PartStatus::Confirmed]
            } else if answer.parts.len() == state.expected {
                answer
                    .parts
                    .iter()
                    .map(|outcome| match outcome {
                        FileOutcome::Sent => PartStatus::Confirmed,
                        FileOutcome::Failed => PartStatus::Rejected,
                        _ => PartStatus::Unknown,
                    })
                    .collect()
            } else {
                // The top outcome does not prove every file went.
                state.corrupt = true;
                vec![PartStatus::Unknown; state.expected]
            };
            state.final_ = true;
            Apply::Final
        }
        FileOutcome::Failed | FileOutcome::Other if post_chunks => {
            // An old hub says `failed` of the primary alone: a mirror may
            // have taken the bytes, and `other` is no final verdict either.
            // No confirmation and no retry claim.
            state.heard = true;
            state.parts = vec![PartStatus::Unknown; state.expected];
            state.final_ = true;
            Apply::Final
        }
        other => Apply::Refused(other),
    }
}

fn mark_lost(states: &mut HashMap<u64, TransferState>) {
    for state in states.values_mut() {
        if !state.final_ {
            for part in &mut state.parts {
                if *part == PartStatus::Pending {
                    *part = PartStatus::Unknown;
                }
            }
            state.final_ = true;
            state.lost = true;
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Wait {
    Accepted,
    Progress,
    Final,
    Corrupt,
    Refused(FileOutcome),
    Lost,
    Timeout,
    Ready,
}

async fn next_for(
    uploads: &mut mpsc::UnboundedReceiver<Upload>,
    states: &mut HashMap<u64, TransferState>,
    target: u64,
    deadline: tokio::time::Instant,
    post_chunks: bool,
) -> Wait {
    loop {
        let event = match tokio::time::timeout_at(deadline, uploads.recv()).await {
            Err(_) => return Wait::Timeout,
            Ok(None) => {
                mark_lost(states);
                return Wait::Lost;
            }
            Ok(Some(event)) => event,
        };
        match event {
            Upload::Lost => {
                mark_lost(states);
                return Wait::Lost;
            }
            Upload::Answer {
                transfer_id,
                outcome,
                parts,
                receipt,
            } => {
                let answer = Answer {
                    outcome,
                    parts,
                    receipt,
                };
                if transfer_id == target {
                    let effect = match states.get_mut(&target) {
                        Some(state) => apply_answer(state, &answer, post_chunks),
                        None => Apply::Ignored,
                    };
                    match effect {
                        Apply::Accepted => {
                            if post_chunks {
                                continue;
                            }
                            return Wait::Accepted;
                        }
                        Apply::Progress => {
                            if post_chunks {
                                return Wait::Progress;
                            }
                        }
                        Apply::Final => return Wait::Final,
                        Apply::Corrupt => return Wait::Corrupt,
                        Apply::Refused(outcome) => return Wait::Refused(outcome),
                        Apply::Ignored => {}
                    }
                } else if let Some(state) = states.get_mut(&transfer_id) {
                    let _ = apply_answer(state, &answer, true);
                }
            }
        }
    }
}

async fn wait_room(
    outbox: &mpsc::Sender<AgentMsg>,
    uploads: &mut mpsc::UnboundedReceiver<Upload>,
    states: &mut HashMap<u64, TransferState>,
    target: u64,
) -> Wait {
    loop {
        tokio::select! {
            biased;
            event = uploads.recv() => match event {
                None => {
                    mark_lost(states);
                    return Wait::Lost;
                }
                Some(Upload::Lost) => {
                    mark_lost(states);
                    return Wait::Lost;
                }
                Some(Upload::Answer { transfer_id, outcome, parts, receipt }) => {
                    let answer = Answer { outcome, parts, receipt };
                    if transfer_id == target {
                        let effect = match states.get_mut(&target) {
                            Some(state) => apply_answer(state, &answer, false),
                            None => Apply::Ignored,
                        };
                        match effect {
                            Apply::Accepted | Apply::Ignored | Apply::Progress => {}
                            Apply::Final => return Wait::Final,
                            Apply::Corrupt => return Wait::Corrupt,
                            Apply::Refused(outcome) => return Wait::Refused(outcome),
                        }
                    } else if let Some(state) = states.get_mut(&transfer_id) {
                        let _ = apply_answer(state, &answer, true);
                    }
                }
            },
            ready = files::room(outbox) => {
                if ready {
                    return Wait::Ready;
                }
                mark_lost(states);
                return Wait::Lost;
            }
        }
    }
}

const LOST: &str =
    "The link to the cctg hub dropped during the transfer; Telegram did not take the file.";
const PENDING: &str = "The file is with the cctg hub; Telegram has not confirmed it yet.";
const UNCONFIRMED: &str = "The cctg hub did not confirm whether Telegram took the file.";
const UNCONFIRMED_LOST: &str = "The link to the cctg hub dropped during the transfer; it is not known whether Telegram took the file.";
const STORED: &str =
    "Telegram did not take the file, but it is available to download in the cctg client.";

/// A file read for `send_file`: its name for Telegram and its bytes.
struct Readable {
    name: String,
    bytes: Vec<u8>,
}

/// Why a sandboxed session's `send_file` read nothing (TASK-087).
pub const OUTSIDE_FOLDER: &str =
    "in this folder send_file sends only files inside the session folder";

/// Reads `path` (relative to `work` when relative) as [`files::read_upload`]
/// does; the error is a clause for the tool answer. In a sandboxed folder
/// only a file inside it is read ([`read_confined`]), a relative path starts
/// at the folder.
async fn read_file(
    path: &str,
    work: Option<&Path>,
    sandbox: Option<&Arc<Guard>>,
) -> Result<Readable, String> {
    let given = PathBuf::from(path);
    let name = files::clean_name(
        &given
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        "file",
    );
    let work = work.map(Path::to_path_buf);
    let guard = sandbox.cloned();
    let read = tokio::task::spawn_blocking(move || match guard.filter(|guard| guard.on()) {
        Some(guard) => {
            let path = if given.is_relative() {
                guard.root.join(&given)
            } else {
                given
            };
            read_confined(&guard.root, &path)
        }
        None => {
            let path = match work {
                Some(work) if given.is_relative() => work.join(&given),
                _ => given,
            };
            files::read_upload(&path).map_err(|error| error.to_string())
        }
    });
    match read.await {
        Ok(Ok(bytes)) => Ok(Readable { name, bytes }),
        Ok(Err(error)) => Err(error),
        Err(_) => Err("the file could not be read".to_owned()),
    }
}

/// A sandboxed session's `send_file`: only a file that
/// [`sandbox::paths::open_inside`] opens in `root` (Linux, macOS, Windows),
/// read from that handle.
fn read_confined(root: &Path, path: &Path) -> Result<Vec<u8>, String> {
    let file = sandbox::paths::open_inside(root, path).ok_or_else(|| OUTSIDE_FOLDER.to_owned())?;
    files::read_upload_from(file).map_err(|error| error.to_string())
}

// A new hub confirms a complete receive with a progress receipt soon after
// the last chunk; an older one only sends the final answer.
const RECEIPT_WAIT: Duration = Duration::from_secs(10);

/// What came of one transfer at the agent.
enum Transfer {
    /// Every file answer follows; confirmed states survive a lost link.
    Done { parts: Vec<PartStatus>, lost: bool },
    /// The hub takes no album offers at all.
    NoAlbum,
    /// Nothing reached Telegram; the text says why.
    Failed(String),
    /// A structured progress receipt came: the next transfer may go while
    /// Telegram still answers this one.
    Waiting(Vec<PartStatus>),
}

/// Offers `files` as one transfer, one file or an album (TASK-059), and
/// sends their bytes with a structured-receipt request (TASK-128). Returns
/// the transfer id and what the first answer after the last chunk said.
async fn transfer(
    outbox: &mpsc::Sender<AgentMsg>,
    uploads: &mut mpsc::UnboundedReceiver<Upload>,
    states: &mut HashMap<u64, TransferState>,
    files: &[Readable],
    caption: Option<String>,
    albums: &watch::Receiver<bool>,
) -> (u64, Transfer) {
    if files.len() > 1 && !*albums.borrow() {
        return (0, Transfer::NoAlbum);
    }
    let transfer_id = wire::random_u64();
    let (bytes, parts) = match files {
        [one] => (Cow::Borrowed(one.bytes.as_slice()), Vec::new()),
        _ => (
            Cow::Owned(
                files
                    .iter()
                    .map(|file| file.bytes.as_slice())
                    .collect::<Vec<_>>()
                    .concat(),
            ),
            files
                .iter()
                .map(|file| FilePart {
                    name: file.name.clone(),
                    size: file.bytes.len() as u64,
                })
                .collect(),
        ),
    };
    let size = bytes.len() as u64;
    info!(size, files = files.len(), "file offered to the hub");
    let offer = AgentMsg::FileOffer {
        transfer_id,
        name: files
            .first()
            .map(|file| file.name.clone())
            .unwrap_or_default(),
        size,
        caption,
        parts,
        report: true,
    };
    states.insert(transfer_id, TransferState::new(files.len()));
    if outbox.send(offer).await.is_err() {
        states.remove(&transfer_id);
        return (
            transfer_id,
            Transfer::Failed("The cctg hub link is gone; nothing was sent.".to_owned()),
        );
    }
    let deadline = tokio::time::Instant::now() + OFFER_WAIT;
    loop {
        match next_for(uploads, states, transfer_id, deadline, false).await {
            Wait::Accepted => break,
            Wait::Progress => continue,
            Wait::Final | Wait::Corrupt => {
                let state = states.remove(&transfer_id).expect("state");
                return (
                    transfer_id,
                    Transfer::Done {
                        parts: state.parts,
                        lost: false,
                    },
                );
            }
            Wait::Refused(outcome) => {
                states.remove(&transfer_id);
                return (transfer_id, Transfer::Failed(refused(outcome)));
            }
            Wait::Lost => {
                states.remove(&transfer_id);
                return (transfer_id, Transfer::Failed(LOST.to_owned()));
            }
            Wait::Timeout => {
                states.remove(&transfer_id);
                return (
                    transfer_id,
                    Transfer::Failed("The cctg hub did not answer; nothing was sent.".to_owned()),
                );
            }
            Wait::Ready => continue,
        }
    }
    for chunk in files::chunks(transfer_id, &bytes) {
        loop {
            match wait_room(outbox, uploads, states, transfer_id).await {
                Wait::Ready => break,
                Wait::Refused(outcome) => {
                    states.remove(&transfer_id);
                    return (transfer_id, Transfer::Failed(refused(outcome)));
                }
                Wait::Lost => {
                    states.remove(&transfer_id);
                    return (transfer_id, Transfer::Failed(LOST.to_owned()));
                }
                Wait::Final | Wait::Corrupt => {
                    let state = states.remove(&transfer_id).expect("state");
                    return (
                        transfer_id,
                        Transfer::Done {
                            parts: state.parts,
                            lost: false,
                        },
                    );
                }
                Wait::Accepted | Wait::Progress | Wait::Timeout => {}
            }
        }
        if outbox.send(AgentMsg::FileChunk(chunk)).await.is_err() {
            mark_lost(states);
            states.remove(&transfer_id);
            return (transfer_id, Transfer::Failed(LOST.to_owned()));
        }
    }
    // After the last chunk: a progress receipt lets the call go on with the
    // following group, while a final answer ends this transfer.
    let started = tokio::time::Instant::now();
    let mut deadline = started + RECEIPT_WAIT;
    let mut old_peer = false;
    loop {
        match next_for(uploads, states, transfer_id, deadline, true).await {
            Wait::Progress => {
                let state = states.get(&transfer_id).expect("state");
                return (transfer_id, Transfer::Waiting(state.parts.clone()));
            }
            Wait::Final | Wait::Corrupt => {
                let state = states.remove(&transfer_id).expect("state");
                return (
                    transfer_id,
                    Transfer::Done {
                        parts: state.parts,
                        lost: false,
                    },
                );
            }
            Wait::Refused(outcome) => {
                states.remove(&transfer_id);
                return (transfer_id, Transfer::Failed(refused(outcome)));
            }
            Wait::Lost => {
                let state = states.remove(&transfer_id).expect("state");
                return (
                    transfer_id,
                    Transfer::Done {
                        parts: state.parts,
                        lost: true,
                    },
                );
            }
            Wait::Accepted | Wait::Ready => continue,
            Wait::Timeout => {
                if !old_peer {
                    // An older hub has no progress receipts: wait for its
                    // single final answer as before.
                    old_peer = true;
                    deadline = started + SENT_WAIT;
                    continue;
                }
                let state = states.get_mut(&transfer_id).expect("state");
                for part in &mut state.parts {
                    if *part == PartStatus::Pending {
                        *part = PartStatus::Unknown;
                    }
                }
                state.final_ = true;
                let parts = state.parts.clone();
                states.remove(&transfer_id);
                return (transfer_id, Transfer::Done { parts, lost: false });
            }
        }
    }
}

struct PendingGroup {
    transfer_id: u64,
    indexes: Vec<usize>,
}

async fn wait_pending(
    uploads: &mut mpsc::UnboundedReceiver<Upload>,
    states: &mut HashMap<u64, TransferState>,
    pending: &[PendingGroup],
    deadline: tokio::time::Instant,
) {
    loop {
        if pending.iter().all(|group| {
            states
                .get(&group.transfer_id)
                .is_none_or(|state| state.final_)
        }) {
            return;
        }
        match tokio::time::timeout_at(deadline, uploads.recv()).await {
            Err(_) => return,
            Ok(None) => {
                mark_lost(states);
                return;
            }
            Ok(Some(Upload::Lost)) => {
                mark_lost(states);
                return;
            }
            Ok(Some(Upload::Answer {
                transfer_id,
                outcome,
                parts,
                receipt,
            })) => {
                let answer = Answer {
                    outcome,
                    parts,
                    receipt,
                };
                if let Some(state) = states.get_mut(&transfer_id) {
                    let _ = apply_answer(state, &answer, true);
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
struct FileResult {
    /// Safe basename only; the offered path is never echoed.
    name: String,
    status: PartStatus,
    reason: Option<String>,
    lost: bool,
}

fn display_name(path: &str) -> String {
    let last = path.rsplit(['/', '\\']).next().unwrap_or(path);
    files::clean_name(last, "file")
}

fn result_line(result: &FileResult) -> String {
    match result.status {
        PartStatus::Confirmed => "sent".to_owned(),
        PartStatus::Rejected => match &result.reason {
            Some(reason) => format!("not sent: {reason}"),
            None => "not sent: Telegram did not take it".to_owned(),
        },
        PartStatus::Pending => PENDING.to_owned(),
        PartStatus::Stored => "not sent to Telegram: available in the cctg client".to_owned(),
        PartStatus::Unknown if result.lost => {
            "not confirmed: the link to the cctg hub dropped".to_owned()
        }
        PartStatus::Unknown => {
            "not confirmed: the cctg hub did not say whether Telegram took it".to_owned()
        }
    }
}

fn format_files(results: &[FileResult], one_by_one: bool) -> (String, bool) {
    let sent = results
        .iter()
        .filter(|result| result.status == PartStatus::Confirmed)
        .count();
    let uncertain = results
        .iter()
        .filter(|result| matches!(result.status, PartStatus::Pending | PartStatus::Unknown))
        .count();
    let stored = results
        .iter()
        .filter(|result| result.status == PartStatus::Stored)
        .count();
    let mut text = format!(
        "{sent} of {} files sent to the Telegram topic of this session",
        results.len()
    );
    if one_by_one {
        text.push_str(" (one by one: the cctg hub is older than this agent and sends no albums)");
    }
    text.push(':');
    for result in results {
        text.push_str(&format!("\n- {}: {}", result.name, result_line(result)));
    }
    (text, sent == 0 && uncertain == 0 && stored == 0)
}

/// Sends the files of one call; the tool answer text and whether it is an
/// error. `albums`: whether the hub on line takes album offers.
async fn upload(
    call: &FileCall,
    albums: &watch::Receiver<bool>,
    outbox: &mpsc::Sender<AgentMsg>,
    uploads: &mut mpsc::UnboundedReceiver<Upload>,
    work: Option<&Path>,
    sandbox: Option<&Arc<Guard>>,
) -> (String, bool) {
    // Answers and losses of earlier calls mean nothing to this one; inside
    // a call, progress answers of earlier groups stay tracked.
    while uploads.try_recv().is_ok() {}
    let [path] = call.paths.as_slice() else {
        return upload_several(call, albums, outbox, uploads, work, sandbox).await;
    };
    let file = match read_file(path, work, sandbox).await {
        Ok(file) => file,
        Err(error) => return (format!("Nothing was sent: {error}."), true),
    };
    // Without a caption the topic still says what the file is (TASK-051):
    // a photo shows no name of its own.
    let caption = call.caption.clone().unwrap_or_else(|| file.name.clone());
    let mut states = HashMap::new();
    let (transfer_id, outcome) = transfer(
        outbox,
        uploads,
        &mut states,
        std::slice::from_ref(&file),
        Some(caption),
        albums,
    )
    .await;
    let (status, lost) = match outcome {
        Transfer::NoAlbum => unreachable!("one file is never an album"),
        Transfer::Failed(text) => return (text, true),
        Transfer::Done { parts, lost } => {
            (parts.first().copied().unwrap_or(PartStatus::Unknown), lost)
        }
        Transfer::Waiting(_) => {
            let pending = [PendingGroup {
                transfer_id,
                indexes: vec![0],
            }];
            let deadline = tokio::time::Instant::now() + SENT_WAIT;
            wait_pending(uploads, &mut states, &pending, deadline).await;
            let state = states.remove(&transfer_id);
            let status = state
                .as_ref()
                .and_then(|state| state.parts.first().copied())
                .unwrap_or(PartStatus::Unknown);
            (status, state.as_ref().is_some_and(|state| state.lost))
        }
    };
    match status {
        PartStatus::Confirmed => (
            "Sent to the Telegram topic of this session.".to_owned(),
            false,
        ),
        PartStatus::Rejected => (refused(FileOutcome::Failed), true),
        PartStatus::Pending => (PENDING.to_owned(), false),
        PartStatus::Stored => (STORED.to_owned(), false),
        PartStatus::Unknown if lost => (UNCONFIRMED_LOST.to_owned(), false),
        PartStatus::Unknown => (UNCONFIRMED.to_owned(), false),
    }
}

/// The files of a `paths` call (TASK-059), in order, in as few groups as
/// fit ([`wire::MAX_ALBUM`] files and [`files::MAX_UPLOAD`] bytes each, what
/// the hub holds for Telegram at a time). A group goes as one album offer
/// while the hub on line takes albums, else one file after another; the
/// caption goes with the first transfer. A file that cannot be read is left
/// out; the answer lists what became of each by safe basename (TASK-128).
async fn upload_several(
    call: &FileCall,
    albums: &watch::Receiver<bool>,
    outbox: &mpsc::Sender<AgentMsg>,
    uploads: &mut mpsc::UnboundedReceiver<Upload>,
    work: Option<&Path>,
    sandbox: Option<&Arc<Guard>>,
) -> (String, bool) {
    let mut results: Vec<FileResult> = call
        .paths
        .iter()
        .map(|path| FileResult {
            name: display_name(path),
            status: PartStatus::Rejected,
            reason: None,
            lost: false,
        })
        .collect();
    let mut readable: Vec<Option<Readable>> = Vec::with_capacity(call.paths.len());
    for (index, path) in call.paths.iter().enumerate() {
        match read_file(path, work, sandbox).await {
            Ok(file) => {
                results[index].name = file.name.clone();
                results[index].status = PartStatus::Pending;
                results[index].reason = None;
                readable.push(Some(file));
            }
            Err(error) => {
                results[index].status = PartStatus::Rejected;
                results[index].reason = Some(error);
                results[index].lost = false;
                readable.push(None);
            }
        }
    }
    let mut states = HashMap::new();
    let mut pending: Vec<PendingGroup> = Vec::new();
    let mut caption = call.caption.clone();
    let mut one_by_one = false;
    let mut lost = false;
    let mut group: Vec<(usize, Readable)> = Vec::new();
    let mut group_bytes = 0u64;
    for (index, file) in readable.into_iter().enumerate() {
        let Some(file) = file else { continue };
        if lost {
            results[index].status = PartStatus::Rejected;
            results[index].reason = Some("The cctg hub link is gone; nothing was sent.".to_owned());
            continue;
        }
        if !group.is_empty()
            && (group.len() == wire::MAX_ALBUM
                || group_bytes + file.bytes.len() as u64 > files::MAX_UPLOAD)
        {
            let full = std::mem::take(&mut group);
            group_bytes = 0;
            let (fallback, stopped) = send_group(
                full,
                caption.take(),
                outbox,
                uploads,
                albums,
                &mut states,
                &mut pending,
                &mut results,
            )
            .await;
            one_by_one |= fallback;
            lost |= stopped;
            if lost {
                // The link went during the previous group: this file was
                // never offered and must not look like a waiting transfer.
                results[index].status = PartStatus::Rejected;
                results[index].reason =
                    Some("The cctg hub link is gone; nothing was sent.".to_owned());
                continue;
            }
        }
        group_bytes += file.bytes.len() as u64;
        group.push((index, file));
    }
    if !group.is_empty() && !lost {
        let (fallback, _) = send_group(
            group,
            caption.take(),
            outbox,
            uploads,
            albums,
            &mut states,
            &mut pending,
            &mut results,
        )
        .await;
        one_by_one |= fallback;
    }
    if !pending.is_empty() {
        let deadline = tokio::time::Instant::now() + SENT_WAIT;
        wait_pending(uploads, &mut states, &pending, deadline).await;
        for group in &pending {
            if let Some(state) = states.remove(&group.transfer_id) {
                for (position, &index) in group.indexes.iter().enumerate() {
                    if let Some(status) = state.parts.get(position) {
                        results[index].status = *status;
                        results[index].lost = state.lost;
                    }
                }
            }
        }
    }
    format_files(&results, one_by_one)
}

/// Notes what became of one group's files; `true` when the hub link is gone.
fn record_outcome(
    transfer_id: u64,
    outcome: Transfer,
    indexes: Vec<usize>,
    results: &mut [FileResult],
    pending: &mut Vec<PendingGroup>,
) -> bool {
    match outcome {
        Transfer::NoAlbum => unreachable!("caller splits albums"),
        Transfer::Failed(text) => {
            let stopped = text == LOST || text == "The cctg hub link is gone; nothing was sent.";
            for index in indexes {
                if let Some(result) = results.get_mut(index) {
                    result.status = PartStatus::Rejected;
                    result.reason = Some(text.clone());
                    result.lost = false;
                }
            }
            stopped
        }
        Transfer::Done { parts, lost } => {
            for (position, index) in indexes.into_iter().enumerate() {
                if let Some(result) = results.get_mut(index) {
                    result.status = parts.get(position).copied().unwrap_or(PartStatus::Unknown);
                    result.reason = None;
                    result.lost = lost;
                }
            }
            lost
        }
        Transfer::Waiting(parts) => {
            for (position, &index) in indexes.iter().enumerate() {
                if let Some(result) = results.get_mut(index) {
                    result.status = parts.get(position).copied().unwrap_or(PartStatus::Pending);
                    result.reason = None;
                    result.lost = false;
                }
            }
            pending.push(PendingGroup {
                transfer_id,
                indexes,
            });
            false
        }
    }
}

/// Sends one group of a `paths` call and notes what became of each file;
/// returns whether the hub took no album (files went one by one) and
/// whether the link is gone.
#[allow(clippy::too_many_arguments)]
async fn send_group(
    group: Vec<(usize, Readable)>,
    caption: Option<String>,
    outbox: &mpsc::Sender<AgentMsg>,
    uploads: &mut mpsc::UnboundedReceiver<Upload>,
    albums: &watch::Receiver<bool>,
    states: &mut HashMap<u64, TransferState>,
    pending: &mut Vec<PendingGroup>,
    results: &mut [FileResult],
) -> (bool, bool) {
    let (indexes, files): (Vec<usize>, Vec<Readable>) = group.into_iter().unzip();
    // A lone file says what it is, as with `path` (TASK-051); in an album
    // the hub names the photos that have no caption.
    let lone = |file: &Readable, caption: Option<String>| {
        Some(caption.unwrap_or_else(|| file.name.clone()))
    };
    let caption = match files.as_slice() {
        [one] => lone(one, caption),
        _ => caption,
    };
    let (transfer_id, outcome) =
        transfer(outbox, uploads, states, &files, caption.clone(), albums).await;
    match outcome {
        Transfer::NoAlbum => {
            let mut caption = caption;
            let mut stopped = false;
            for (index, file) in indexes.into_iter().zip(files) {
                if stopped {
                    if let Some(result) = results.get_mut(index) {
                        result.status = PartStatus::Rejected;
                        result.reason =
                            Some("The cctg hub link is gone; nothing was sent.".to_owned());
                    }
                    continue;
                }
                let caption = lone(&file, caption.take());
                let (id, outcome) = transfer(
                    outbox,
                    uploads,
                    states,
                    std::slice::from_ref(&file),
                    caption,
                    albums,
                )
                .await;
                stopped |= record_outcome(id, outcome, vec![index], results, pending);
            }
            (true, stopped)
        }
        outcome => {
            let stopped = record_outcome(transfer_id, outcome, indexes, results, pending);
            (false, stopped)
        }
    }
}

/// The tool answer text for a hub outcome that is not success.
fn refused(outcome: FileOutcome) -> String {
    warn!(?outcome, "file not sent");
    let text = match outcome {
        FileOutcome::NoTopic => {
            "This session is not the live session of a Telegram topic right now; nothing was sent."
        }
        FileOutcome::Busy => {
            "The cctg hub has too many files waiting for Telegram; try again in a minute."
        }
        FileOutcome::Failed => "Telegram did not take the file; nothing was sent.",
        FileOutcome::Accepted | FileOutcome::Sent | FileOutcome::Other => {
            "The cctg hub gave an answer this agent does not know; the file may not have been sent."
        }
    };
    text.to_owned()
}

type ReadRequest = (String, Option<u64>);

/// The one worker that reads transcript chunks off the loop, one blocking
/// read at a time, and queues each answer for the hub; the hub asks again if
/// an answer gets lost with the link.
fn spawn_reader(
    outbox: mpsc::Sender<AgentMsg>,
    project: Option<Arc<tail::OwnProject>>,
) -> mpsc::Sender<ReadRequest> {
    let (requests, mut pending) = mpsc::channel::<ReadRequest>(1);
    tokio::spawn(async move {
        while let Some((session_id, from)) = pending.recv().await {
            let project = project.clone();
            let chunk = tokio::task::spawn_blocking(move || {
                tail::read_chunk(project.as_deref(), &session_id, from)
            })
            .await;
            if let Ok(chunk) = chunk
                && outbox.send(chunk).await.is_err()
            {
                debug!("hub link gone; transcript chunk dropped");
                return;
            }
        }
    });
    requests
}

type SessionRead = (u64, String, SessionAsk);
/// Session reads waiting for the reader.
const SESSION_READS: usize = 8;

/// The one worker that answers `session_read`s off the loop, one blocking
/// read at a time, apart from the transcript stream's reader (a `/full` of a
/// long session must not hold up the stream); each answer, and each piece of
/// a text, is queued for the hub in order.
fn spawn_session_reader(
    outbox: mpsc::Sender<AgentMsg>,
    project: Option<Arc<tail::OwnProject>>,
) -> mpsc::Sender<SessionRead> {
    let (requests, mut pending) = mpsc::channel::<SessionRead>(SESSION_READS);
    tokio::spawn(async move {
        while let Some((read_id, session_id, ask)) = pending.recv().await {
            let project = project.clone();
            let answers = tokio::task::spawn_blocking(move || {
                reads::answer(project.as_deref(), &session_id, ask)
            })
            .await
            .unwrap_or_default();
            for answer in answers {
                if outbox
                    .send(AgentMsg::SessionAnswer { read_id, answer })
                    .await
                    .is_err()
                {
                    debug!("hub link gone; session answer dropped");
                    return;
                }
            }
        }
    });
    requests
}

/// A group history to compress: read id, text, limit (TASK-077).
type Compression = (u64, String, u32);
/// Compressions waiting: the hub has at most one out per slot, and this
/// agent's session has one slot.
const COMPRESSIONS: usize = 2;

/// The compressor worker of [`spawn_compressor`].
pub struct Compressions {
    /// Where the histories to compress go.
    pub requests: mpsc::Sender<Compression>,
    task: JoinHandle<()>,
}

impl Compressions {
    /// Ends the worker; a helper claude still running is killed (its child
    /// handle is dropped with `kill_on_drop`) before this returns.
    pub async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

/// The one worker that runs the helper claude of [`crate::compress`], one
/// run at a time, off the loop: its answer is the summary as `text` pieces,
/// or `unreadable` when there is no compressor or the run failed.
pub fn spawn_compressor(
    outbox: mpsc::Sender<AgentMsg>,
    compressor: Option<Compressor>,
) -> Compressions {
    let (requests, mut pending) = mpsc::channel::<Compression>(COMPRESSIONS);
    let task = tokio::spawn(async move {
        while let Some((read_id, text, limit)) = pending.recv().await {
            let summary = match &compressor {
                Some(compressor) => compressor.run(&text, limit).await,
                None => None,
            };
            let answers = match summary {
                Some(summary) => reads::pieces(&summary),
                None => vec![SessionAnswer::Unreadable],
            };
            for answer in answers {
                if outbox
                    .send(AgentMsg::SessionAnswer { read_id, answer })
                    .await
                    .is_err()
                {
                    debug!("hub link gone; compression answer dropped");
                    return;
                }
            }
        }
    });
    Compressions { requests, task }
}

/// A key to press or a line to type, with the hub's id for the answer.
enum ConsoleJob {
    Key(u64, ConsoleKey),
    Line(u64, String),
}

/// The one worker that presses console keys and types commands off the
/// loop, one at a time (a console is attached per process), and answers
/// each with `console_key_written` or `console_command_typed`. A line that
/// is not [`keys::typable`] is answered as failed without typing. In a
/// sandboxed folder a line the policy does not let through
/// ([`sandbox::console::allowed`]) is answered `refused` without typing
/// (TASK-087); keys are pressed as before.
fn spawn_console(
    outbox: mpsc::Sender<AgentMsg>,
    console: Option<Console>,
    sandbox: Option<Arc<Guard>>,
) -> mpsc::Sender<ConsoleJob> {
    let (requests, mut pending) = mpsc::channel::<ConsoleJob>(4);
    tokio::spawn(async move {
        while let Some(job) = pending.recv().await {
            let answer = match job {
                ConsoleJob::Key(key_id, key) => {
                    let written = match console.clone() {
                        Some(console) => tokio::task::spawn_blocking(move || (console.press)(key))
                            .await
                            .unwrap_or(false),
                        None => false,
                    };
                    if written {
                        info!(?key, "console key written");
                    } else {
                        warn!(?key, "console key not written");
                    }
                    AgentMsg::ConsoleKeyWritten { key_id, written }
                }
                ConsoleJob::Line(command_id, text)
                    if console_refused(sandbox.clone(), &text).await =>
                {
                    info!("console command refused: the folder is sandboxed");
                    AgentMsg::ConsoleCommandTyped {
                        command_id,
                        outcome: CommandOutcome::Refused,
                        panel: None,
                    }
                }
                ConsoleJob::Line(command_id, text) => {
                    let (typed, panel) = match console.clone().filter(|_| keys::typable(&text)) {
                        Some(console) => {
                            tokio::task::spawn_blocking(move || (console.type_line)(&text))
                                .await
                                .unwrap_or((Typed::Failed, None))
                        }
                        None => (Typed::Failed, None),
                    };
                    info!(?typed, panel = panel.is_some(), "console command");
                    let outcome = match typed {
                        Typed::Sent => CommandOutcome::Sent,
                        Typed::Draft => CommandOutcome::Draft,
                        Typed::Agents => CommandOutcome::AgentsRunning,
                        Typed::Failed => CommandOutcome::Failed,
                    };
                    AgentMsg::ConsoleCommandTyped {
                        command_id,
                        outcome,
                        panel,
                    }
                }
            };
            if outbox.send(answer).await.is_err() {
                return;
            }
        }
    });
    requests
}

/// The session is sandboxed and `line` may not be typed; blocking checks
/// off the loop. A check that did not finish refuses.
async fn console_refused(sandbox: Option<Arc<Guard>>, line: &str) -> bool {
    let Some(guard) = sandbox else {
        return false;
    };
    let line = line.to_owned();
    tokio::task::spawn_blocking(move || {
        guard.on() && !sandbox::console::allowed(&line, &sandbox::console::SkillIndex::from_env())
    })
    .await
    .unwrap_or(true)
}

/// One `sandbox_set` off the loop (TASK-090): the switch, then its
/// `sandbox_answer`. The log names neither the folder nor the reason.
fn spawn_switch(
    outbox: mpsc::Sender<AgentMsg>,
    worker: Arc<Worker>,
    switch: Switch,
    request_id: u64,
    on: bool,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let answer = tokio::task::spawn_blocking(move || {
            run_switch(&*switch.probe, &worker, request_id, on)
        })
        .await
        .unwrap_or(AgentMsg::SandboxAnswer {
            request_id,
            outcome: SandboxOutcome::Failed,
            reason: None,
            state: None,
            folder: None,
            restart: false,
        });
        if let AgentMsg::SandboxAnswer { outcome, .. } = &answer {
            info!(on, ?outcome, "sandbox switched");
        }
        let _ = outbox.send(answer).await;
    })
}

/// Marks (`on`) or unmarks the session folder as `cctg sandbox on|off` does
/// ([`sandbox::switch`]) and answers with the new state. The profile is
/// written only for a session the wrapper started (its `--settings`). A
/// session without a folder (no absolute `CLAUDE_PROJECT_DIR` and no
/// current directory) is refused with that reason. Blocking (minutes on
/// Windows).
fn run_switch(
    probe: &dyn sandbox::preflight::Probe,
    worker: &Worker,
    request_id: u64,
    on: bool,
) -> AgentMsg {
    use sandbox::preflight::{FolderProblem, Refusal};
    let answer = |outcome, reason, state, folder| AgentMsg::SandboxAnswer {
        request_id,
        outcome,
        reason,
        state,
        folder,
        restart: worker.restartable() && worker.self_update(),
    };
    let Some(folder) = worker.folder.as_ref().filter(|folder| folder.is_absolute()) else {
        let reason = Refusal::BadFolder(FolderProblem::NotAbsolute).to_string();
        return answer(SandboxOutcome::Refused, Some(reason), None, None);
    };
    let Some(exe) = &worker.exe else {
        return answer(SandboxOutcome::Failed, None, None, None);
    };
    let Some(file) = &worker.marks_file else {
        let reason = Refusal::NoHome.to_string();
        return answer(SandboxOutcome::Refused, Some(reason), None, None);
    };
    let switched = if on {
        let base = sandbox::profile::settings_base(&worker.run_args);
        sandbox::switch::turn_on(probe, file, folder, exe, base.as_deref())
    } else {
        sandbox::switch::turn_off(probe, file, folder)
    };
    let (outcome, reason) = match switched {
        Ok(sandbox::switch::Switched::On | sandbox::switch::Switched::Off) => {
            (SandboxOutcome::Done, None)
        }
        Ok(sandbox::switch::Switched::Inherited) => (SandboxOutcome::Inherited, None),
        Err(refusal) => (SandboxOutcome::Refused, Some(refusal.to_string())),
    };
    let state = sandbox::switch::state(Some(file), folder, worker.sandbox_active);
    let folder = folder.to_string_lossy().into_owned();
    answer(outcome, reason, Some(state), Some(folder))
}

async fn recv_event(
    events: &mut Option<mpsc::Receiver<LinkEvent>>,
    pending: &mut VecDeque<LinkEvent>,
) -> Option<LinkEvent> {
    if let Some(event) = pending.pop_front() {
        return Some(event);
    }
    match events {
        Some(events) => events.recv().await,
        None => None,
    }
}

/// A `file_cancel` of `transfer_id` among the events taken in at a save's
/// end, before the link's `down` (TASK-112 QA). A cancel after a `down`
/// belongs to the next link and cannot concern this save; the transfer ids
/// of one hub run are never reused, so the two never collide.
fn cancel_before_down(pending: &VecDeque<LinkEvent>, transfer_id: u64) -> bool {
    pending
        .iter()
        .take_while(|event| !matches!(event, LinkEvent::Down))
        .any(|event| {
            matches!(
                event,
                LinkEvent::Message(HubMsg::FileCancel { transfer_id: id }) if *id == transfer_id
            )
        })
}

/// The waited grant's payload when its wait still runs (TASK-112 QA round
/// 6): a grant polled past the deadline — a `select!` that took the event
/// branch while the timer branch was ready too — is dropped exactly like
/// the timer branch drops it, never published. The grant leaves the list
/// either way, as on the timer's expiry.
fn take_live_grant(
    grants: &mut Vec<PendingGrant>,
    transfer_id: u64,
    now: Instant,
) -> Option<(HubMsg, AgentMsg)> {
    let at = grants.iter().position(|(id, ..)| *id == transfer_id)?;
    let (_, until, inbound, receipt) = grants.remove(at);
    if until > now {
        Some((inbound, receipt))
    } else {
        info!(
            transfer_id,
            "publish grant past the wait deadline; the file is not published"
        );
        None
    }
}

/// The one-time registration command, with this executable's absolute path,
/// quoted for PowerShell on Windows and for a POSIX shell elsewhere.
pub fn install_command(exe: &str) -> String {
    format!(
        "claude mcp add --scope user cctg -- {} agent",
        quote_shell_arg(exe)
    )
}

/// PowerShell: a single-quoted string is literal, `'` is written twice.
#[cfg(windows)]
fn quote_shell_arg(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "''"))
}

#[cfg(not(windows))]
fn quote_shell_arg(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};

    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;
    use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};

    use super::*;
    use crate::hub::ingress::{self, AgentEvent};

    const SECRET: &str = "0123456789abcdef-secret";
    const WAIT: Duration = Duration::from_secs(10);

    fn register() -> Register {
        Register {
            front_files: false,
            session_id: "5e551017-0000-4000-8000-000000000001".into(),
            host: "box".into(),
            cwd: "/w".into(),
            claude_pid: None,
            reply_permits: false,
            verdict_ack: true,
            transcript_reads: true,
            console_keys: false,
            console_commands: false,
            console_line_chars: 0,
            client: None,
            files: true,
            session_reads: false,
            status_lines: false,
            private_place: false,
            enrolled: None,
            heartbeat: false,
            sandbox: None,
        }
    }

    fn config(addr: SocketAddr, backoff: Backoff) -> LinkConfig {
        LinkConfig {
            addr: HubAddr::plain(addr.to_string()),
            secret: Secret::parse(SECRET).unwrap(),
            register: register(),
            backoff,
            replay: None,
            heartbeat: Heartbeat::default(),
            status: None,
            sandbox: None,
        }
    }

    /// TASK-058 review: a coarse file system gives two writes one mtime;
    /// the second numbers still go, the same numbers never twice.
    #[test]
    fn numbers_written_within_one_mtime_are_sent_too() {
        let dir = crate::hub::testdir::TempDir::new("agent-status-mtime");
        let session = register().session_id;
        let watch = StatusWatch::new(dir.path().to_owned());
        let mut state = StatusState {
            watch: &watch,
            session: session.clone(),
            sent: None,
            marked: None,
        };
        let numbers = |context| HookEvent::StatusLine {
            model: Some("Opus".into()),
            effort: None,
            context: Some(context),
            five_hour: None,
            seven_day: None,
            seven_day_window: None,
            limits_stale: None,
        };
        let file = statusfile::dir(dir.path()).join(format!("{session}.json"));
        let at = |file: &Path| {
            std::fs::OpenOptions::new()
                .write(true)
                .open(file)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000))
                .unwrap();
        };
        let context = |msg: Option<AgentMsg>| match msg {
            Some(AgentMsg::StatusLine { context, .. }) => context,
            other => panic!("no numbers: {other:?}"),
        };
        statusfile::write(dir.path(), &session, &numbers(10)).unwrap();
        at(&file);
        assert_eq!(context(state.due()), Some(10));
        assert_eq!(state.due(), None);
        statusfile::write(dir.path(), &session, &numbers(20)).unwrap();
        at(&file);
        assert_eq!(context(state.due()), Some(20));
        assert_eq!(state.due(), None);
    }

    /// Rebinding the port of a just-closed listener can fail briefly.
    async fn rebind(addr: SocketAddr) -> TcpListener {
        for _ in 0..100 {
            if let Ok(listener) = TcpListener::bind(addr).await {
                return listener;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("cannot rebind {addr}");
    }

    async fn next(events: &mut mpsc::Receiver<LinkEvent>) -> LinkEvent {
        tokio::time::timeout(WAIT, events.recv())
            .await
            .expect("link event in time")
            .expect("link task alive")
    }

    async fn registered(hub: &mut mpsc::Receiver<AgentEvent>) -> (Register, mpsc::Sender<HubMsg>) {
        loop {
            match tokio::time::timeout(WAIT, hub.recv())
                .await
                .expect("hub event in time")
            {
                Some(AgentEvent::Registered {
                    register, to_agent, ..
                }) => return (register, to_agent),
                Some(_) => continue,
                None => panic!("hub stopped"),
            }
        }
    }

    #[test]
    fn backoff_grows_to_the_cap_with_jitter() {
        let backoff = Backoff {
            initial: Duration::from_millis(100),
            max: Duration::from_secs(2),
        };
        for attempt in 0..40 {
            let capped = (backoff.initial * 2u32.saturating_pow(attempt.min(20))).min(backoff.max);
            for _ in 0..50 {
                let delay = backoff.delay(attempt);
                assert!(
                    delay >= capped / 2 && delay <= capped,
                    "{attempt}: {delay:?}"
                );
            }
        }
        assert_eq!(backoff.delay(u32::MAX).max(backoff.max), backoff.max);
        let spread: std::collections::HashSet<Duration> =
            (0..20).map(|_| backoff.delay(5)).collect();
        assert!(spread.len() > 1, "jitter expected");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_agent_reconnects_and_registers_again_after_a_hub_restart() {
        let secret = Secret::parse(SECRET).unwrap();
        let listener = ingress::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (hub_tx, mut hub_rx) = mpsc::channel(16);
        let hub = tokio::spawn(ingress::serve_agents(listener, secret.clone(), hub_tx));

        let backoff = Backoff {
            initial: Duration::from_millis(20),
            max: Duration::from_millis(160),
        };
        let (outbox, mut events) = spawn(config(addr, backoff));
        // The hub says it takes files.
        assert_eq!(
            next(&mut events).await,
            LinkEvent::Up {
                files: true,
                albums: true,
                reply_permits: None,
                file_grant: true
            }
        );
        let (got, to_agent) = registered(&mut hub_rx).await;
        assert_eq!(got, register());
        to_agent
            .send(HubMsg::Registered {
                files: true,
                heartbeat: false,
                albums: true,
                reply_permits: None,
                file_grant: false,
            })
            .await
            .unwrap();
        assert_eq!(
            next(&mut events).await,
            LinkEvent::Message(HubMsg::Registered {
                files: true,
                heartbeat: false,
                albums: true,
                reply_permits: None,
                file_grant: false,
            })
        );

        // Hub goes away: its listener and every connection close.
        hub.abort();
        let _ = hub.await;
        drop(to_agent);
        assert_eq!(next(&mut events).await, LinkEvent::Down);

        // While it is down, the port accepts and hangs up at once: the agent
        // must retry with growing pauses, not in a tight loop.
        let refusing = rebind(addr).await;
        let queued = AgentMsg::Reply {
            text: "queued while down".into(),
        };
        outbox.send(queued.clone()).await.unwrap();
        let mut attempts = Vec::new();
        while attempts.len() < 5 {
            let accepted = tokio::time::timeout(WAIT, refusing.accept()).await;
            assert!(matches!(accepted, Ok(Ok(_))), "agent retried");
            attempts.push(tokio::time::Instant::now());
        }
        drop(refusing);
        let gaps: Vec<Duration> = attempts.windows(2).map(|w| w[1] - w[0]).collect();
        // Attempt n waits at least min(160, 20 * 2^n) / 2 ms; the fifth
        // accept follows at least the fourth failure.
        assert!(
            gaps.iter().all(|gap| *gap >= Duration::from_millis(5)),
            "{gaps:?}"
        );
        assert!(gaps[3] >= Duration::from_millis(60), "{gaps:?}");

        let listener = rebind(addr).await;
        let (hub_tx, mut hub_rx) = mpsc::channel(16);
        let _hub = tokio::spawn(ingress::serve_agents(listener, secret, hub_tx));
        loop {
            match next(&mut events).await {
                LinkEvent::Up { .. } => break,
                LinkEvent::Down => continue,
                other => panic!("unexpected {other:?}"),
            }
        }
        let (again, _to_agent) = registered(&mut hub_rx).await;
        assert_eq!(again, register());
        match tokio::time::timeout(WAIT, hub_rx.recv()).await.unwrap() {
            Some(AgentEvent::Message { msg, .. }) => assert_eq!(msg, queued),
            other => panic!("expected the queued reply, got {other:?}"),
        }
    }

    /// A registration while the last replay still waits on a silent hub
    /// starts no second replay of the same files.
    #[tokio::test]
    async fn one_replay_runs_at_a_time() {
        let dir = crate::hub::testdir::TempDir::new("agent-replay");
        let spool_dir = dir.path().join("spool");
        let kept = crate::wire::HookPost::new(
            "box".into(),
            register().session_id,
            "/w".into(),
            "/w/s.jsonl".into(),
            crate::wire::HookEvent::SessionStart {
                source: Some("startup".into()),
                claude_pid: None,
                parent_claude_pid: None,
            },
        );
        spool::save(&spool_dir, &kept, std::time::SystemTime::now()).unwrap();
        // The hook endpoint accepts, counts and never answers.
        let silent = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let hook_addr = HubAddr::plain(silent.local_addr().unwrap().to_string());
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = accepted.clone();
        tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((stream, _)) = silent.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                open.push(stream);
            }
        });
        let mut link = config(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 9)),
            Backoff::default(),
        );
        link.replay = Some(Replay {
            spool: spool_dir,
            hook_addr,
        });
        let mut running = Replaying::default();
        spawn_replay(&link, replay_sessions(&link), &mut running);
        tokio::time::sleep(Duration::from_millis(200)).await;
        spawn_replay(&link, replay_sessions(&link), &mut running);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 1);
        running.task.take().unwrap().abort();
    }

    fn kept_stop(session: &str) -> crate::wire::HookPost {
        crate::wire::HookPost::new(
            "box".into(),
            session.into(),
            "/w".into(),
            "/w/s.jsonl".into(),
            HookEvent::Stop {
                prompt_id: None,
                last_assistant_message: Some("answer".into()),
                background: None,
            },
        )
    }

    /// A hub whose agent listener and hook endpoint run in process; the
    /// link's replays go to its hook endpoint.
    struct SpoolHub {
        agents: mpsc::Receiver<AgentEvent>,
        hooks: mpsc::Receiver<crate::wire::HookPost>,
        link: LinkConfig,
        _tasks: [tokio::task::JoinHandle<()>; 2],
    }

    async fn spool_hub(spool_dir: PathBuf, status: Option<StatusWatch>) -> SpoolHub {
        let secret = Secret::parse(SECRET).unwrap();
        let agent_listener = ingress::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let hook_listener = ingress::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let mut link = config(agent_listener.local_addr().unwrap(), Backoff::default());
        link.replay = Some(Replay {
            spool: spool_dir,
            hook_addr: HubAddr::plain(hook_listener.local_addr().unwrap().to_string()),
        });
        link.status = status;
        let (agents_tx, agents) = mpsc::channel(16);
        let (hooks_tx, hooks) = mpsc::channel(16);
        let tasks = [
            tokio::spawn(ingress::serve_agents(
                agent_listener,
                secret.clone(),
                agents_tx,
            )),
            tokio::spawn(ingress::serve_hooks(hook_listener, secret, hooks_tx)),
        ];
        SpoolHub {
            agents,
            hooks,
            link,
            _tasks: tasks,
        }
    }

    /// Waits until `session` has no kept file left.
    async fn spool_empty(root: &Path, session: &str) {
        let deadline = Instant::now() + WAIT;
        while spool::has_kept(root, session) {
            assert!(Instant::now() < deadline, "the spool emptied");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// TASK-088: a `Stop` a hook kept while the link is up goes out within
    /// a poll, without another registration or hook.
    #[tokio::test]
    async fn a_turn_event_kept_while_registered_goes_out_within_a_poll() {
        let dir = crate::hub::testdir::TempDir::new("agent-spool-poll");
        let spool_dir = dir.path().join("spool");
        let mut hub = spool_hub(spool_dir.clone(), None).await;
        let (_outbox, _events) = spawn(hub.link.clone());
        let _ = registered(&mut hub.agents).await;
        // The registration's replay found nothing; then a hook keeps one.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let stop = kept_stop(&register().session_id);
        spool::save(&spool_dir, &stop, SystemTime::now()).unwrap();
        let got = tokio::time::timeout(SPOOL_POLL + Duration::from_secs(2), hub.hooks.recv())
            .await
            .expect("the kept stop within a poll");
        assert_eq!(got, Some(stop));
        spool_empty(&spool_dir, &register().session_id).await;
    }

    /// TASK-088: after `/clear` the hub binds the link to another session;
    /// that session's kept events go out too.
    #[tokio::test]
    async fn a_kept_event_of_the_bound_session_goes_out() {
        const OTHER: &str = "5e551017-0000-4000-8000-000000000002";
        let dir = crate::hub::testdir::TempDir::new("agent-spool-bound");
        let spool_dir = dir.path().join("spool");
        let watch = StatusWatch::new(dir.path().to_owned());
        let mut hub = spool_hub(spool_dir.clone(), Some(watch)).await;
        let (_outbox, _events) = spawn(hub.link.clone());
        let (_, to_agent) = registered(&mut hub.agents).await;
        to_agent
            .send(HubMsg::Bound {
                watch_shells: false,
                session_id: OTHER.into(),
            })
            .await
            .unwrap();
        let stop = kept_stop(OTHER);
        spool::save(&spool_dir, &stop, SystemTime::now()).unwrap();
        let got = tokio::time::timeout(WAIT, hub.hooks.recv())
            .await
            .expect("the bound session's stop");
        assert_eq!(got, Some(stop));
        spool_empty(&spool_dir, OTHER).await;
    }

    /// TASK-088: a spool the hook endpoint keeps failing is retried with a
    /// growing pause, not every second.
    #[tokio::test]
    async fn a_failing_spool_is_retried_with_backoff() {
        let dir = crate::hub::testdir::TempDir::new("agent-spool-backoff");
        let spool_dir = dir.path().join("spool");
        spool::save(
            &spool_dir,
            &kept_stop(&register().session_id),
            SystemTime::now(),
        )
        .unwrap();
        // Answers every request 503 at once and counts them.
        let refusing = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let hook_addr = HubAddr::plain(refusing.local_addr().unwrap().to_string());
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = requests.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            while let Ok((mut stream, _)) = refusing.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = vec![0u8; 64 * 1024];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                    .await;
                let _ = stream.shutdown().await;
            }
        });
        let mut hub = spool_hub(spool_dir.clone(), None).await;
        hub.link.replay = Some(Replay {
            spool: spool_dir.clone(),
            hook_addr,
        });
        let (_outbox, _events) = spawn(hub.link.clone());
        let _ = registered(&mut hub.agents).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        // Registration, then 2 s and 4 s pauses: 2 or 3. A poll every
        // second would make about 6.
        let seen = requests.load(std::sync::atomic::Ordering::SeqCst);
        assert!((1..=3).contains(&seen), "{seen} requests in 5 s");
        assert!(spool::has_kept(&spool_dir, &register().session_id));
    }

    /// A hook endpoint that answers 400 to a `session_start` and 204 to any
    /// other event, and records the (session, kind) of each, after reading
    /// the whole request.
    async fn refusing_starts() -> (HubAddr, Arc<Mutex<Vec<(String, String)>>>) {
        use tokio::io::AsyncReadExt;
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = HubAddr::plain(listener.local_addr().unwrap().to_string());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                let body = loop {
                    let Ok(read) = stream.read(&mut buf).await else {
                        break None;
                    };
                    if read == 0 {
                        break None;
                    }
                    request.extend_from_slice(&buf[..read]);
                    let Some(head) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let body = &request[head + 4..];
                    if let Ok(post) = serde_json::from_slice::<serde_json::Value>(body) {
                        break Some(post);
                    }
                };
                let Some(post) = body else {
                    continue;
                };
                let kind = post["event"]["type"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let session = post["session_id"].as_str().unwrap_or_default().to_owned();
                let code = if kind == "session_start" { 400 } else { 204 };
                record.lock().unwrap().push((session, kind));
                let answer = format!("HTTP/1.1 {code} X\r\nContent-Length: 0\r\n\r\n");
                let _ = stream.write_all(answer.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (addr, seen)
    }

    /// TASK-088 review, finding 4: after `/clear` the env session is stale;
    /// its stuck spool (a start the hub refuses) must not keep the bound
    /// session's `Stop` back.
    #[tokio::test]
    async fn a_stuck_env_session_does_not_hold_back_the_bound_one() {
        const OTHER: &str = "5e551017-0000-4000-8000-000000000002";
        let dir = crate::hub::testdir::TempDir::new("agent-spool-stuck");
        let spool_dir = dir.path().join("spool");
        let env = register().session_id;
        let start = crate::wire::HookPost::new(
            "box".into(),
            env.clone(),
            "/w".into(),
            "/w/s.jsonl".into(),
            HookEvent::SessionStart {
                source: Some("startup".into()),
                claude_pid: None,
                parent_claude_pid: None,
            },
        );
        spool::save(&spool_dir, &start, SystemTime::now()).unwrap();
        spool::save(&spool_dir, &kept_stop(OTHER), SystemTime::now()).unwrap();
        let (hook_addr, seen) = refusing_starts().await;
        let watch = StatusWatch::new(dir.path().to_owned());
        *watch.bound.lock().unwrap() = Some(OTHER.to_owned());
        let mut link = config(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 9)),
            Backoff::default(),
        );
        link.replay = Some(Replay {
            spool: spool_dir.clone(),
            hook_addr,
        });
        link.status = Some(watch);
        let mut replaying = Replaying::default();
        spawn_replay(&link, replay_sessions(&link), &mut replaying);
        let result = tokio::time::timeout(WAIT, replaying.task.take().unwrap())
            .await
            .expect("replay in time")
            .unwrap();
        // The stuck start is the result, for the backoff.
        assert_eq!(result, Err(PostError::Status(400)));
        assert_eq!(
            *seen.lock().unwrap(),
            [
                (env.clone(), "session_start".to_owned()),
                (OTHER.to_owned(), "stop".to_owned())
            ]
        );
        assert!(!spool::has_kept(&spool_dir, OTHER), "the bound stop went");
        assert!(spool::has_kept(&spool_dir, &env), "the refused start stays");
    }

    /// TASK-088 review, finding 5: when the spool is empty (a hook sent what
    /// the agent failed to), the backoff ends; while something is kept it
    /// holds.
    #[tokio::test]
    async fn an_empty_spool_ends_the_backoff() {
        let dir = crate::hub::testdir::TempDir::new("agent-spool-reset");
        let spool_dir = dir.path().join("spool");
        let mut link = config(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 9)),
            Backoff::default(),
        );
        link.replay = Some(Replay {
            spool: spool_dir.clone(),
            hook_addr: HubAddr::plain("127.0.0.1:9"),
        });
        let later = Instant::now() + SPOOL_BACKOFF_MAX;
        let mut replaying = Replaying {
            task: None,
            failures: 6,
            not_before: Some(later),
        };
        spool::save(
            &spool_dir,
            &kept_stop(&register().session_id),
            SystemTime::now(),
        )
        .unwrap();
        poll_spool(&link, &mut replaying).await;
        assert!(replaying.task.is_none(), "still waiting");
        assert_eq!((replaying.failures, replaying.not_before), (6, Some(later)));
        // A hook delivered it meanwhile.
        std::fs::remove_dir_all(&spool_dir).unwrap();
        poll_spool(&link, &mut replaying).await;
        assert!(replaying.task.is_none());
        assert_eq!((replaying.failures, replaying.not_before), (0, None));
    }

    #[tokio::test]
    async fn a_rejected_secret_keeps_retrying_quietly() {
        let listener = ingress::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (hub_tx, mut hub_rx) = mpsc::channel(16);
        let other = Secret::parse("another-secret-0123456789").unwrap();
        let _hub = tokio::spawn(ingress::serve_agents(listener, other, hub_tx));
        let backoff = Backoff {
            initial: Duration::from_millis(10),
            max: Duration::from_millis(40),
        };
        let (_outbox, mut events) = spawn(config(addr, backoff));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(events.try_recv().is_err(), "never up");
        assert!(hub_rx.try_recv().is_err(), "never registered");
    }

    #[tokio::test]
    async fn dropping_the_receiver_stops_the_link() {
        let listener = ingress::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (hub_tx, mut hub_rx) = mpsc::channel(16);
        let _hub = tokio::spawn(ingress::serve_agents(
            listener,
            Secret::parse(SECRET).unwrap(),
            hub_tx,
        ));
        let (outbox, events) = spawn(config(addr, Backoff::default()));
        let _ = registered(&mut hub_rx).await;
        drop(events);
        drop(outbox);
        match tokio::time::timeout(WAIT, hub_rx.recv()).await.unwrap() {
            Some(AgentEvent::Disconnected { .. }) => {}
            other => panic!("expected disconnect, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_split_hub_line_survives_concurrent_outbox_traffic() {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (outbox, mut events) = spawn(config(addr, Backoff::default()));
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);
        let mut line = Vec::new();
        wire::read_line(&mut reader, &mut line).await.unwrap();
        line.clear();
        wire::read_line(&mut reader, &mut line).await.unwrap();
        line.clear();
        wire::write_msg(
            &mut write,
            &HubMsg::Registered {
                files: false,
                heartbeat: false,
                albums: false,
                reply_permits: None,
                file_grant: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            next(&mut events).await,
            LinkEvent::Up {
                files: false,
                albums: false,
                reply_permits: None,
                file_grant: false
            }
        );

        let inbound = HubMsg::Inbound {
            content: "split inbound".repeat(100),
            meta: Default::default(),
        };
        let encoded = wire::encode(&inbound);
        let (first, second) = encoded.split_at(encoded.len() / 2);
        write.write_all(first).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        outbox
            .send(AgentMsg::Reply {
                text: "outbound".into(),
            })
            .await
            .unwrap();
        wire::read_line(&mut reader, &mut line).await.unwrap();
        line.clear();
        write.write_all(second).await.unwrap();

        assert_eq!(next(&mut events).await, LinkEvent::Message(inbound));
    }

    #[tokio::test]
    async fn dropping_the_outbox_stops_reconnects_while_the_hub_is_unreachable() {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let backoff = Backoff {
            initial: Duration::from_millis(100),
            max: Duration::from_millis(100),
        };
        let (outbox, mut events) = spawn(config(addr, backoff));
        let (first, _) = listener.accept().await.unwrap();
        drop(outbox);
        drop(first);

        assert_eq!(
            tokio::time::timeout(WAIT, events.recv()).await.unwrap(),
            None
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(300), listener.accept())
                .await
                .is_err(),
            "the closed outbox must prevent another connection attempt"
        );
    }

    /// Short heartbeat for the TASK-049 tests: pings every 100 ms, a link
    /// silent for 600 ms is dead.
    const BEAT: Heartbeat = Heartbeat {
        interval: Duration::from_millis(100),
        timeout: Duration::from_millis(600),
    };

    fn beating(addr: SocketAddr) -> LinkConfig {
        let backoff = Backoff {
            initial: Duration::from_millis(20),
            max: Duration::from_millis(40),
        };
        let mut link = config(addr, backoff);
        link.register.heartbeat = true;
        link.heartbeat = BEAT;
        link
    }

    /// A hub stand-in: takes `hello` and `register`, answers `registered`
    /// with `heartbeat` as given, and returns the open connection.
    async fn fake_hub(
        listener: &TcpListener,
        heartbeat: bool,
    ) -> (BufReader<OwnedReadHalf>, OwnedWriteHalf) {
        let (stream, _) = tokio::time::timeout(WAIT, listener.accept())
            .await
            .expect("agent connected")
            .unwrap();
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);
        let mut line = Vec::new();
        for _ in 0..2 {
            wire::read_line(&mut reader, &mut line).await.unwrap();
            line.clear();
        }
        let registered = HubMsg::Registered {
            files: false,
            heartbeat,
            albums: false,
            reply_permits: None,
            file_grant: false,
        };
        wire::write_msg(&mut write, &registered).await.unwrap();
        (reader, write)
    }

    /// TASK-049: a hub that stops answering but never closes (a NAT on the
    /// way forgot the connection) is left after the timeout, and the agent
    /// connects again.
    #[tokio::test]
    async fn a_frozen_hub_is_left_after_the_heartbeat_timeout() {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let (_outbox, mut events) = spawn(beating(listener.local_addr().unwrap()));
        // The agent's clock starts after it sent `Up`, before this task sees
        // it (TASK-066: 598 ms on a slow runner), and never before it read
        // `registered`, which the hub writes after this.
        let before_registered = tokio::time::Instant::now();
        let (mut reader, _write) = fake_hub(&listener, true).await;
        assert_eq!(
            next(&mut events).await,
            LinkEvent::Up {
                files: false,
                albums: false,
                reply_permits: None,
                file_grant: false
            }
        );
        // The agent pings the quiet hub.
        let mut line = Vec::new();
        tokio::time::timeout(WAIT, wire::read_line(&mut reader, &mut line))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(wire::decode::<AgentMsg>(&line), Ok(AgentMsg::Ping));
        // The hub never writes: the link is given up once the timeout passed.
        assert_eq!(next(&mut events).await, LinkEvent::Down);
        let silent = before_registered.elapsed();
        assert!(silent >= BEAT.timeout, "{silent:?}");
        let (_reader, _write) = fake_hub(&listener, true).await;
        assert_eq!(
            next(&mut events).await,
            LinkEvent::Up {
                files: false,
                albums: false,
                reply_permits: None,
                file_grant: false
            }
        );
    }

    /// A hub before TASK-049 gets no ping and is waited for as long as the
    /// connection stays open; so is any hub when the agent announced none.
    #[tokio::test]
    async fn without_a_heartbeat_on_both_ends_nothing_is_sent_or_timed() {
        for (agent, hub) in [(true, false), (false, true)] {
            let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .await
                .unwrap();
            let mut link = beating(listener.local_addr().unwrap());
            link.register.heartbeat = agent;
            let (_outbox, mut events) = spawn(link);
            let (mut reader, _write) = fake_hub(&listener, hub).await;
            assert_eq!(
                next(&mut events).await,
                LinkEvent::Up {
                    files: false,
                    albums: false,
                    reply_permits: None,
                    file_grant: false
                }
            );
            let mut line = Vec::new();
            let quiet = BEAT.timeout * 2;
            let read = tokio::time::timeout(quiet, wire::read_line(&mut reader, &mut line)).await;
            assert!(read.is_err(), "agent {agent}, hub {hub}: {line:?}");
            assert!(events.try_recv().is_err(), "agent {agent}, hub {hub}");
        }
    }

    /// Pings keep a quiet link up while the owner reads nothing (a worker
    /// that hands over or waits for claude to exit, TASK-040), and one-way
    /// traffic either way (file chunks, TASK-032) does not trip the side
    /// that only reads.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_heartbeat_holds_a_quiet_or_one_way_link() {
        let listener = ingress::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (hub_tx, mut hub_rx) = mpsc::channel(16);
        let _hub = tokio::spawn(ingress::serve_agents_with(
            listener,
            Secret::parse(SECRET).unwrap(),
            hub_tx,
            BEAT,
        ));
        let (outbox, mut events) = spawn(beating(addr));
        let (_, to_agent) = registered(&mut hub_rx).await;
        assert_eq!(
            next(&mut events).await,
            LinkEvent::Up {
                files: true,
                albums: true,
                reply_permits: None,
                file_grant: true
            }
        );

        // Quiet, and nobody reads the link events.
        let quiet = tokio::time::timeout(BEAT.timeout * 3, hub_rx.recv()).await;
        assert!(quiet.is_err(), "{quiet:?}");
        assert!(events.try_recv().is_err());

        // The agent writes, the hub only reads.
        let span = BEAT.timeout * 2;
        let started = tokio::time::Instant::now();
        let mut replies = 0;
        while started.elapsed() < span {
            let reply = AgentMsg::Reply {
                text: "chunk".into(),
            };
            outbox.send(reply).await.unwrap();
            match within(hub_rx.recv()).await {
                Some(AgentEvent::Message { .. }) => replies += 1,
                other => panic!("expected the reply, got {other:?}"),
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(replies > 10, "{replies}");

        // The hub writes, the agent only reads.
        let started = tokio::time::Instant::now();
        while started.elapsed() < span {
            let inbound = HubMsg::Inbound {
                content: "chunk".into(),
                meta: Default::default(),
            };
            to_agent.send(inbound.clone()).await.unwrap();
            assert_eq!(next(&mut events).await, LinkEvent::Message(inbound));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(hub_rx.try_recv().is_err(), "the hub kept the agent");
        assert!(events.try_recv().is_err(), "the agent kept the hub");
    }

    async fn within<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(WAIT, future).await.expect("in time")
    }

    fn device(secret: Option<&str>) -> DeviceConfig {
        DeviceConfig::from_vars(|name| {
            (name == crate::hub::config::SECRET_VAR)
                .then(|| secret.map(str::to_owned))
                .flatten()
        })
    }

    #[test]
    fn link_plan_rules() {
        let session = || Some(" 5e551017-0000-4000-8000-000000000001 ".to_owned());
        let plan = link_plan(session(), Some("cli"), &device(Some(SECRET))).unwrap();
        assert_eq!(plan.session_id, "5e551017-0000-4000-8000-000000000001");
        assert!(!plan.agent.is_tls() && !plan.hook.is_tls());
        assert!(link_plan(session(), None, &device(Some(SECRET))).is_ok());
        assert_eq!(
            link_plan(session(), Some("sdk-cli"), &device(Some(SECRET))).unwrap_err(),
            NoHub::Headless
        );
        for missing in [None, Some(String::new()), Some("  ".to_owned())] {
            assert_eq!(
                link_plan(missing, Some("cli"), &device(Some(SECRET))).unwrap_err(),
                NoHub::NoSession
            );
        }
        assert_eq!(
            link_plan(session(), Some("cli"), &device(None)).unwrap_err(),
            NoHub::NoConfig
        );
        assert_eq!(
            link_plan(session(), Some("cli"), &device(Some("short"))).unwrap_err(),
            NoHub::NoConfig
        );
        // A hub elsewhere without a pin: no link, the secret stays here.
        let remote = DeviceConfig::from_vars(|name| match name {
            crate::hub::config::SECRET_VAR => Some(SECRET.to_owned()),
            crate::device::AGENT_ADDR_VAR => Some("hub.example.org:47291".to_owned()),
            _ => None,
        });
        assert_eq!(
            link_plan(session(), Some("cli"), &remote).unwrap_err(),
            NoHub::NoConfig
        );
    }

    #[cfg(windows)]
    #[test]
    fn install_command_quotes_the_absolute_path_for_powershell() {
        assert_eq!(
            install_command(r"C:\Program Files\cctg\cctg.exe"),
            r"claude mcp add --scope user cctg -- 'C:\Program Files\cctg\cctg.exe' agent"
        );
        assert_eq!(
            install_command(r"C:\Users\o'$x`y\cctg.exe"),
            r"claude mcp add --scope user cctg -- 'C:\Users\o''$x`y\cctg.exe' agent"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn install_command_single_quotes_posix_shell_specials() {
        assert_eq!(
            install_command("/tmp/cctg $HOME `whoami` 'quoted'/cctg"),
            "claude mcp add --scope user cctg -- '/tmp/cctg $HOME `whoami` '\\''quoted'\\''/cctg' agent"
        );
    }

    #[test]
    fn panic_message_is_fixed_stderr_only() {
        let mut stderr = Vec::new();
        let stdout = Vec::<u8>::new();
        write_panic_message(&mut stderr).unwrap();
        assert_eq!(stderr, format!("{PANIC_MESSAGE}\n").as_bytes());
        assert!(stdout.is_empty());
        assert!(!String::from_utf8(stderr).unwrap().contains("payload"));
    }

    #[tokio::test]
    async fn frames_are_lines_and_an_oversized_line_is_skipped_whole() {
        let mut input = b"{\"a\":1}\r\n".to_vec();
        input.extend(vec![b'x'; MAX_RPC_LINE + 10]);
        input.extend(b"\n{\"b\":2}\nlast without newline");
        let mut frames = read_frames(std::io::Cursor::new(input));
        let mut got = Vec::new();
        while let Some(frame) = tokio::time::timeout(WAIT, frames.recv()).await.unwrap() {
            got.push(frame);
        }
        assert_eq!(
            got,
            [
                Frame::Line(b"{\"a\":1}\r\n".to_vec()),
                Frame::TooLong,
                Frame::Line(b"{\"b\":2}\n".to_vec()),
                Frame::Line(b"last without newline".to_vec()),
            ]
        );
        // An oversized line cut by the end of input.
        let mut frames = read_frames(std::io::Cursor::new(vec![b'y'; MAX_RPC_LINE + 1]));
        assert_eq!(frames.recv().await, Some(Frame::TooLong));
        assert_eq!(frames.recv().await, None);
    }

    /// Claude Code's side of the stdio pipes.
    struct Claude {
        frames: mpsc::Sender<Frame>,
        out: tokio::io::BufReader<tokio::io::DuplexStream>,
    }

    impl Claude {
        async fn send(&self, line: &str) {
            self.frames
                .send(Frame::Line(format!("{line}\n").into_bytes()))
                .await
                .unwrap();
        }

        async fn recv(&mut self) -> serde_json::Value {
            let mut line = Vec::new();
            tokio::time::timeout(WAIT, wire::read_line(&mut self.out, &mut line))
                .await
                .expect("a line in time")
                .expect("a whole line");
            serde_json::from_slice(&line).expect("one JSON object per line")
        }
    }

    fn claude(hub: Hub, events: Option<mpsc::Receiver<LinkEvent>>) -> Claude {
        claude_reading(hub, events, None)
    }

    fn claude_reading(
        hub: Hub,
        events: Option<mpsc::Receiver<LinkEvent>>,
        project: Option<PathBuf>,
    ) -> Claude {
        let (frames, frames_rx) = mpsc::channel(16);
        let (ours, theirs) = tokio::io::duplex(1 << 16);
        let dirs = Dirs {
            project: project.map(|folder| Arc::new(tail::OwnProject::at(folder))),
            work: None,
            claude: None,
            sandbox: None,
            fallback_inbox: None,
            switch: None,
            save_gate: None,
            grant_wait: None,
        };
        tokio::spawn(serve_channel(
            frames_rx, ours, hub, events, dirs, None, None,
        ));
        Claude {
            frames,
            out: tokio::io::BufReader::new(theirs),
        }
    }

    async fn hub_message(hub: &mut mpsc::Receiver<AgentEvent>) -> AgentMsg {
        loop {
            match tokio::time::timeout(WAIT, hub.recv())
                .await
                .expect("in time")
            {
                Some(AgentEvent::Message { msg, .. }) => return msg,
                Some(_) => continue,
                None => panic!("hub stopped"),
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_channel_relays_both_ways_and_survives_a_hub_restart() {
        let secret = Secret::parse(SECRET).unwrap();
        let listener = ingress::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (hub_tx, mut hub_rx) = mpsc::channel(16);
        let hub = tokio::spawn(ingress::serve_agents(listener, secret.clone(), hub_tx));
        let backoff = Backoff {
            initial: Duration::from_millis(20),
            max: Duration::from_millis(160),
        };
        let (outbox, events) = spawn(config(addr, backoff));
        let mut claude = claude(Hub::Link(outbox), Some(events));

        claude
            .send(r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#)
            .await;
        assert_eq!(claude.recv().await["id"], 0);
        claude
            .send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .await;
        let (got, to_agent) = registered(&mut hub_rx).await;
        assert_eq!(got, register());

        // Telegram -> Claude, invalid meta keys dropped.
        to_agent
            .send(HubMsg::Inbound {
                content: "hello from Telegram".into(),
                meta: [
                    ("chat_id".to_owned(), "-1001".to_owned()),
                    ("bad-key".to_owned(), "x".to_owned()),
                ]
                .into(),
            })
            .await
            .unwrap();
        let note = claude.recv().await;
        assert_eq!(note["method"], "notifications/claude/channel");
        assert_eq!(note["params"]["content"], "hello from Telegram");
        assert_eq!(
            note["params"]["meta"],
            serde_json::json!({ "chat_id": "-1001" })
        );

        // Claude -> Telegram.
        claude
            .send(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"reply","arguments":{"text":"on it"}}}"#)
            .await;
        assert_eq!(claude.recv().await["result"]["isError"], false);
        assert_eq!(
            hub_message(&mut hub_rx).await,
            AgentMsg::Reply {
                text: "on it".into()
            }
        );

        // Permission relay.
        claude
            .send(r#"{"jsonrpc":"2.0","method":"notifications/claude/channel/permission_request","params":{"request_id":"fdqmc","tool_name":"Bash","description":"d","input_preview":"p"}}"#)
            .await;
        assert!(matches!(
            hub_message(&mut hub_rx).await,
            AgentMsg::PermissionRequest(request) if request.request_id == "fdqmc"
        ));
        to_agent
            .send(HubMsg::PermissionVerdict {
                request_id: "fdqmc".into(),
                behavior: wire::Behavior::Allow,
                verdict_id: None,
            })
            .await
            .unwrap();
        let verdict = claude.recv().await;
        assert_eq!(verdict["method"], "notifications/claude/channel/permission");
        assert_eq!(verdict["params"]["behavior"], "allow");

        // The hub goes away: MCP keeps answering, the reply waits.
        hub.abort();
        let _ = hub.await;
        drop(to_agent);
        tokio::time::sleep(Duration::from_millis(100)).await;
        claude
            .send(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
            .await;
        assert_eq!(claude.recv().await["id"], 2);
        claude
            .send(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"reply","arguments":{"text":"while down"}}}"#)
            .await;
        let answer = claude.recv().await;
        assert_eq!(answer["result"]["isError"], false);
        assert!(
            answer["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("queued")
        );

        // Back again: the same session registers and the reply arrives.
        let listener = rebind(addr).await;
        let (hub_tx, mut hub_rx) = mpsc::channel(16);
        let _hub = tokio::spawn(ingress::serve_agents(listener, secret, hub_tx));
        let (again, _to_agent) = registered(&mut hub_rx).await;
        assert_eq!(again, register());
        assert_eq!(
            hub_message(&mut hub_rx).await,
            AgentMsg::Reply {
                text: "while down".into()
            }
        );
    }

    /// Accepts one agent on `listener` and answers its handshake as a hub
    /// that takes no files.
    async fn raw_hub(listener: &TcpListener) -> (BufReader<OwnedReadHalf>, OwnedWriteHalf) {
        raw_hub_files(listener, false, false).await
    }

    async fn agent_line(reader: &mut BufReader<OwnedReadHalf>) -> AgentMsg {
        let mut line = Vec::new();
        tokio::time::timeout(WAIT, wire::read_line(reader, &mut line))
            .await
            .expect("a line in time")
            .unwrap();
        wire::decode(&line).unwrap()
    }

    #[tokio::test]
    async fn a_verdict_sent_again_after_a_reconnect_is_passed_on_once_and_acked_again() {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let backoff = Backoff {
            initial: Duration::from_millis(10),
            max: Duration::from_millis(20),
        };
        let (_outbox, mut events) = spawn(config(addr, backoff));
        let verdict = |verdict_id| HubMsg::PermissionVerdict {
            request_id: "fdqmc".into(),
            behavior: wire::Behavior::Allow,
            verdict_id,
        };

        let (mut reader, mut write) = raw_hub(&listener).await;
        assert_eq!(
            next(&mut events).await,
            LinkEvent::Up {
                files: false,
                albums: false,
                reply_permits: None,
                file_grant: false
            }
        );
        wire::write_msg(&mut write, &verdict(Some(7)))
            .await
            .unwrap();
        assert_eq!(
            next(&mut events).await,
            LinkEvent::Message(verdict(Some(7)))
        );
        assert_eq!(
            agent_line(&mut reader).await,
            AgentMsg::PermissionAck { verdict_id: 7 }
        );
        // The ack is lost with the link; the hub sends the same verdict again.
        drop((reader, write));
        assert_eq!(next(&mut events).await, LinkEvent::Down);
        let (mut reader, mut write) = raw_hub(&listener).await;
        assert_eq!(
            next(&mut events).await,
            LinkEvent::Up {
                files: false,
                albums: false,
                reply_permits: None,
                file_grant: false
            }
        );
        wire::write_msg(&mut write, &verdict(Some(7)))
            .await
            .unwrap();
        assert_eq!(
            agent_line(&mut reader).await,
            AgentMsg::PermissionAck { verdict_id: 7 }
        );
        // A verdict without an id (a hub before TASK-014) gets no ack; a new
        // id is passed on.
        wire::write_msg(&mut write, &verdict(None)).await.unwrap();
        wire::write_msg(&mut write, &verdict(Some(8)))
            .await
            .unwrap();
        assert_eq!(next(&mut events).await, LinkEvent::Message(verdict(None)));
        assert_eq!(
            next(&mut events).await,
            LinkEvent::Message(verdict(Some(8)))
        );
        assert_eq!(
            agent_line(&mut reader).await,
            AgentMsg::PermissionAck { verdict_id: 8 }
        );
        assert!(events.try_recv().is_err(), "verdict 7 was passed on once");
    }

    #[tokio::test]
    async fn closing_stdin_ends_the_loop_and_the_link() {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (outbox, events) = spawn(config(addr, Backoff::default()));
        let (frames, frames_rx) = mpsc::channel(4);
        let (ours, _theirs) = tokio::io::duplex(1024);
        let serving = tokio::spawn(serve_channel(
            frames_rx,
            ours,
            Hub::Link(outbox),
            Some(events),
            Dirs::default(),
            None,
            None,
        ));
        let (_first, _) = listener.accept().await.unwrap();
        drop(frames);
        let done = tokio::time::timeout(WAIT, serving)
            .await
            .expect("loop ends");
        assert!(done.unwrap().is_ok());
    }

    #[tokio::test]
    async fn a_transcript_read_is_answered_over_the_link_and_never_reaches_claude() {
        let dir = crate::hub::testdir::TempDir::new("agent-transcript-read");
        let session = "5e551017-0000-4000-8000-000000000001";
        let project = dir.path().join("projects").join("C--w");
        std::fs::create_dir_all(&project).unwrap();
        let path = project.join(format!("{session}.jsonl"));
        std::fs::write(
            &path,
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n",
        )
        .unwrap();
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (outbox, events) = spawn(config(addr, Backoff::default()));
        let mut claude = claude_reading(Hub::Link(outbox), Some(events), Some(project.clone()));
        claude
            .send(r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#)
            .await;
        assert_eq!(claude.recv().await["id"], 0);
        claude
            .send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .await;
        let (mut reader, mut write) = raw_hub(&listener).await;
        // The hub's `path` (still sent for older agents) names something
        // else entirely: it is never opened.
        let (bait, touched) = bait("transcript-read").await;
        wire::write_msg(
            &mut write,
            &HubMsg::TranscriptRead {
                session_id: session.into(),
                path: bait,
                from: Some(0),
            },
        )
        .await
        .unwrap();
        match agent_line(&mut reader).await {
            AgentMsg::TranscriptChunk {
                from: 0,
                to,
                lines,
                missing: false,
                ..
            } => {
                assert_eq!(to, std::fs::metadata(&path).unwrap().len());
                assert_eq!(
                    lines[0].items,
                    [wire::StreamItem::Prompt {
                        text: "hello".into()
                    }]
                );
            }
            other => panic!("{other:?}"),
        }
        assert!(!touched().await, "the hub's path was opened");
        // Claude Code saw nothing of it: the next line it gets is the answer
        // to its own request.
        claude
            .send(r#"{"jsonrpc":"2.0","id":5,"method":"ping"}"#)
            .await;
        assert_eq!(claude.recv().await["id"], 5);
    }

    /// A path a hub might name to make the agent open something: on Windows
    /// a named pipe whose server sees any client, elsewhere a missing file.
    /// The closure answers whether anything opened it.
    #[cfg(windows)]
    async fn bait(
        name: &str,
    ) -> (
        String,
        impl FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = bool>>>,
    ) {
        use tokio::net::windows::named_pipe::ServerOptions;
        let pipe = format!(r"\\.\pipe\cctg-bait-{name}-{}", std::process::id());
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe)
            .unwrap();
        let touched = move || -> std::pin::Pin<Box<dyn std::future::Future<Output = bool>>> {
            Box::pin(async move {
                tokio::time::timeout(Duration::from_millis(300), server.connect())
                    .await
                    .is_ok()
            })
        };
        (pipe, touched)
    }

    #[cfg(not(windows))]
    async fn bait(
        name: &str,
    ) -> (
        String,
        impl FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = bool>>>,
    ) {
        let path = std::env::temp_dir().join(format!("cctg-bait-{name}-{}", std::process::id()));
        let touched = || -> std::pin::Pin<Box<dyn std::future::Future<Output = bool>>> {
            Box::pin(async { false })
        };
        (path.to_string_lossy().into_owned(), touched)
    }

    #[tokio::test]
    async fn session_reads_are_answered_in_pieces_over_the_link_and_never_reach_claude() {
        let dir = crate::hub::testdir::TempDir::new("agent-session-read");
        let session = "5e551017-0000-4000-8000-000000000001";
        let project = dir.path().join("projects").join("C--w");
        std::fs::create_dir_all(&project).unwrap();
        let path = project.join(format!("{session}.jsonl"));
        // A prompt longer than one piece of an answer.
        let long = "я".repeat(reads::PIECE);
        std::fs::write(
            &path,
            format!("{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"{long}\"}}}}\n{{\"type\":\"ai-title\",\"aiTitle\":\"T\"}}\n"),
        )
        .unwrap();
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (outbox, events) = spawn(config(addr, Backoff::default()));
        let mut claude = claude_reading(Hub::Link(outbox), Some(events), Some(project.clone()));
        claude
            .send(r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#)
            .await;
        assert_eq!(claude.recv().await["id"], 0);
        claude
            .send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .await;
        let (mut reader, mut write) = raw_hub(&listener).await;
        let read = HubMsg::SessionRead {
            read_id: 7,
            session_id: session.into(),
            ask: SessionAsk::Render {
                view: wire::TranscriptView::Brief,
                prompts: 1,
            },
        };
        wire::write_msg(&mut write, &read).await.unwrap();
        // A hub of the first TASK-034 build still names a path: ignored,
        // never opened.
        let (bait, touched) = bait("session-read").await;
        let earlier = serde_json::json!({
            "v": wire::VERSION, "type": "session_read", "read_id": 8,
            "session_id": session, "path": bait, "ask": { "kind": "title", "from": 0 },
        });
        write
            .write_all(format!("{earlier}\n").as_bytes())
            .await
            .unwrap();
        let mut text = String::new();
        loop {
            match agent_line(&mut reader).await {
                AgentMsg::SessionAnswer {
                    read_id: 7,
                    answer: wire::SessionAnswer::Text { text: piece, more },
                } => {
                    text.push_str(&piece);
                    if !more {
                        break;
                    }
                }
                other => panic!("{other:?}"),
            }
        }
        assert!(
            text.starts_with("> я") && text.len() > reads::PIECE,
            "{}",
            text.len()
        );
        match agent_line(&mut reader).await {
            AgentMsg::SessionAnswer {
                read_id: 8,
                answer: wire::SessionAnswer::Title { title, .. },
            } => assert_eq!(title.as_deref(), Some("T")),
            other => panic!("{other:?}"),
        }
        assert!(!touched().await, "the hub's path was opened");
        // Claude Code saw nothing of it: the next line it gets is the answer
        // to its own request.
        claude
            .send(r#"{"jsonrpc":"2.0","id":5,"method":"ping"}"#)
            .await;
        assert_eq!(claude.recv().await["id"], 5);
    }

    /// TASK-077: a compression ask goes to the compressor, not to the
    /// session reader; without a claude program it is `unreadable` at once
    /// (nothing is started), and a read asked after it is answered too.
    #[tokio::test]
    async fn a_compression_without_a_claude_is_unreadable_and_reads_go_on() {
        let dir = crate::hub::testdir::TempDir::new("agent-compress");
        let session = "5e551077-0000-4000-8000-000000000001";
        let project = dir.path().join("projects").join("C--w");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join(format!("{session}.jsonl")),
            "{\"type\":\"ai-title\",\"aiTitle\":\"T\"}\n",
        )
        .unwrap();
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (outbox, events) = spawn(config(addr, Backoff::default()));
        let mut claude = claude_reading(Hub::Link(outbox), Some(events), Some(project));
        claude
            .send(r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#)
            .await;
        assert_eq!(claude.recv().await["id"], 0);
        claude
            .send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .await;
        let (mut reader, mut write) = raw_hub(&listener).await;
        let compress = HubMsg::SessionRead {
            read_id: 1,
            session_id: session.into(),
            ask: SessionAsk::Compress {
                text: "Анна: да".into(),
                limit: 5,
            },
        };
        wire::write_msg(&mut write, &compress).await.unwrap();
        let title = HubMsg::SessionRead {
            read_id: 2,
            session_id: session.into(),
            ask: SessionAsk::Title { from: 0 },
        };
        wire::write_msg(&mut write, &title).await.unwrap();
        let mut answered = Vec::new();
        for _ in 0..2 {
            match agent_line(&mut reader).await {
                AgentMsg::SessionAnswer {
                    read_id: 1,
                    answer: SessionAnswer::Unreadable,
                } => answered.push(1),
                AgentMsg::SessionAnswer {
                    read_id: 2,
                    answer: SessionAnswer::Title { title, .. },
                } => {
                    assert_eq!(title.as_deref(), Some("T"));
                    answered.push(2);
                }
                other => panic!("{other:?}"),
            }
        }
        answered.sort_unstable();
        assert_eq!(answered, [1, 2]);
        // Claude Code saw nothing of it.
        claude
            .send(r#"{"jsonrpc":"2.0","id":5,"method":"ping"}"#)
            .await;
        assert_eq!(claude.recv().await["id"], 5);
    }

    #[tokio::test]
    async fn console_keys_and_commands_are_answered_and_never_reach_claude() {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (outbox, events) = spawn(config(addr, Backoff::default()));
        let pressed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = pressed.clone();
        // The first write works, the second does not.
        let presser: Presser = Arc::new(move |key| {
            let mut seen = seen.lock().unwrap();
            seen.push(key);
            seen.len() == 1
        });
        let typed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = typed.clone();
        // The first line goes in, the second finds a draft.
        let typist: Typist = Arc::new(move |text: &str| {
            let mut seen = seen.lock().unwrap();
            seen.push(text.to_owned());
            if seen.len() == 1 {
                (Typed::Sent, Some("Total cost: $0.01".to_owned()))
            } else {
                (Typed::Draft, None)
            }
        });
        let console = Console {
            press: presser,
            type_line: typist,
        };
        let (frames, frames_rx) = mpsc::channel(16);
        let (ours, theirs) = tokio::io::duplex(1 << 16);
        tokio::spawn(serve_channel(
            frames_rx,
            ours,
            Hub::Link(outbox),
            Some(events),
            Dirs::default(),
            Some(console),
            None,
        ));
        let mut claude = Claude {
            frames,
            out: tokio::io::BufReader::new(theirs),
        };
        let (mut reader, mut write) = raw_hub(&listener).await;
        for key_id in [7, 8] {
            let key = ConsoleKey::Interrupt;
            wire::write_msg(&mut write, &HubMsg::ConsoleKey { key_id, key })
                .await
                .unwrap();
        }
        assert_eq!(
            agent_line(&mut reader).await,
            AgentMsg::ConsoleKeyWritten {
                key_id: 7,
                written: true
            }
        );
        assert_eq!(
            agent_line(&mut reader).await,
            AgentMsg::ConsoleKeyWritten {
                key_id: 8,
                written: false
            }
        );
        assert_eq!(
            *pressed.lock().unwrap(),
            [ConsoleKey::Interrupt, ConsoleKey::Interrupt]
        );
        for (command_id, text) in [(9, "!echo hi"), (10, "/compact"), (11, "!echo a\nb")] {
            let command = HubMsg::ConsoleCommand {
                command_id,
                text: text.into(),
            };
            wire::write_msg(&mut write, &command).await.unwrap();
        }
        for (command_id, outcome, panel) in [
            (
                9,
                CommandOutcome::Sent,
                Some("Total cost: $0.01".to_owned()),
            ),
            (10, CommandOutcome::Draft, None),
            // Two lines are never typed.
            (11, CommandOutcome::Failed, None),
        ] {
            assert_eq!(
                agent_line(&mut reader).await,
                AgentMsg::ConsoleCommandTyped {
                    command_id,
                    outcome,
                    panel,
                }
            );
        }
        assert_eq!(*typed.lock().unwrap(), ["!echo hi", "/compact"]);
        // Claude Code saw nothing of it.
        claude
            .send(r#"{"jsonrpc":"2.0","id":5,"method":"ping"}"#)
            .await;
        assert_eq!(claude.recv().await["id"], 5);
    }

    /// TASK-087: in a sandboxed folder `!` and widening slash commands are
    /// answered `refused` and never typed; safe ones are typed; keys stay.
    #[tokio::test]
    async fn a_sandboxed_session_refuses_bang_and_widening_commands() {
        let dir = crate::hub::testdir::TempDir::new("agent-console-sandbox");
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (outbox, events) = spawn(config(addr, Backoff::default()));
        let typed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = typed.clone();
        let typist: Typist = Arc::new(move |text: &str| {
            seen.lock().unwrap().push(text.to_owned());
            (Typed::Sent, None)
        });
        let console = Console {
            press: Arc::new(|_| true),
            type_line: typist,
        };
        let guard = Guard {
            active: true,
            root: dir.path().to_owned(),
            marks_file: None,
        };
        let dirs = Dirs {
            sandbox: Some(Arc::new(guard)),
            ..Dirs::default()
        };
        let (_frames, frames_rx) = mpsc::channel(16);
        let (ours, _theirs) = tokio::io::duplex(1 << 16);
        tokio::spawn(serve_channel(
            frames_rx,
            ours,
            Hub::Link(outbox),
            Some(events),
            dirs,
            Some(console),
            None,
        ));
        let (mut reader, mut write) = raw_hub(&listener).await;
        let lines = [
            (1, "!echo hi"),
            (2, "/add-dir x"),
            (3, "/compact"),
            (4, "/config"),
        ];
        for (command_id, text) in lines {
            let command = HubMsg::ConsoleCommand {
                command_id,
                text: text.into(),
            };
            wire::write_msg(&mut write, &command).await.unwrap();
        }
        for (command_id, outcome) in [
            (1, CommandOutcome::Refused),
            (2, CommandOutcome::Refused),
            (3, CommandOutcome::Sent),
            (4, CommandOutcome::Refused),
        ] {
            assert_eq!(
                agent_line(&mut reader).await,
                AgentMsg::ConsoleCommandTyped {
                    command_id,
                    outcome,
                    panel: None,
                }
            );
        }
        assert_eq!(*typed.lock().unwrap(), ["/compact"]);
        wire::write_msg(
            &mut write,
            &HubMsg::ConsoleKey {
                key_id: 5,
                key: ConsoleKey::Interrupt,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            agent_line(&mut reader).await,
            AgentMsg::ConsoleKeyWritten {
                key_id: 5,
                written: true
            }
        );
    }

    /// A raw hub's side of one connection, and the agent's registration.
    async fn raw_hub_register(
        listener: &TcpListener,
    ) -> (Register, BufReader<OwnedReadHalf>, OwnedWriteHalf) {
        let (stream, _) = tokio::time::timeout(WAIT, listener.accept())
            .await
            .expect("agent connects")
            .unwrap();
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);
        let mut line = Vec::new();
        wire::read_line(&mut reader, &mut line).await.unwrap();
        line.clear();
        wire::read_line(&mut reader, &mut line).await.unwrap();
        let Ok(AgentMsg::Register(register)) = wire::decode::<AgentMsg>(&line) else {
            panic!("no register");
        };
        wire::write_msg(
            &mut write,
            &HubMsg::Registered {
                files: false,
                albums: false,
                heartbeat: false,
                reply_permits: None,
                file_grant: false,
            },
        )
        .await
        .unwrap();
        (register, reader, write)
    }

    /// A session folder in a temp home, its worker (no `cctg run`: restarts
    /// are manual) and the shared state the link and the switch keep.
    fn sandbox_session(
        name: &str,
    ) -> (crate::hub::testdir::TempDir, PathBuf, Worker, SandboxSource) {
        let dir = crate::hub::testdir::TempDir::new(name);
        let home = sandbox::paths::canonical(dir.path()).unwrap().join("home");
        let folder = home.join("proj");
        std::fs::create_dir_all(&folder).unwrap();
        let exe = home.join("cctg.exe");
        std::fs::write(&exe, "one").unwrap();
        let worker = Worker {
            exe: Some(exe),
            folder: Some(folder.clone()),
            marks_file: Some(sandbox::marks_file(&home)),
            ..Worker::default()
        };
        let source = SandboxSource {
            marks_file: worker.marks_file.clone(),
            folder,
            active: false,
        };
        (dir, home, worker, source)
    }

    /// TASK-090: the agent registers with its sandbox state, switches the
    /// folder on `sandbox_set`, decides a quiet `update` by folder and mode
    /// alone, and registers again with the new state.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_menu_switch_marks_the_folder_and_the_quiet_update_follows() {
        let (_dir, home, worker, source) = sandbox_session("agent-sandbox-switch");
        let folder = worker.folder.clone().unwrap();
        let file = worker.marks_file.clone().unwrap();
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let backoff = Backoff {
            initial: Duration::from_millis(20),
            max: Duration::from_millis(160),
        };
        let (outbox, events) = spawn(LinkConfig {
            sandbox: Some(source),
            ..config(addr, backoff)
        });
        let dirs = Dirs {
            switch: Some(Switch {
                probe: Arc::new(sandbox::preflight::tests::Fake::linux(&home)),
            }),
            ..Dirs::default()
        };
        let (frames, frames_rx) = mpsc::channel(16);
        let (ours, theirs) = tokio::io::duplex(1 << 16);
        tokio::spawn(serve_channel(
            frames_rx,
            ours,
            Hub::Link(outbox),
            Some(events),
            dirs,
            None,
            Some(Arc::new(worker)),
        ));
        let mut claude = Claude {
            frames,
            out: tokio::io::BufReader::new(theirs),
        };
        let state = |active, wanted| SandboxState {
            active,
            wanted,
            inherited: false,
        };
        let (register, mut reader, mut write) = raw_hub_register(&listener).await;
        assert_eq!(register.sandbox, Some(state(false, false)));
        let set = |request_id, on| HubMsg::SandboxSet { request_id, on };
        wire::write_msg(&mut write, &set(1, true)).await.unwrap();
        let folder_text = folder.to_string_lossy().into_owned();
        assert_eq!(
            agent_line(&mut reader).await,
            AgentMsg::SandboxAnswer {
                request_id: 1,
                outcome: SandboxOutcome::Done,
                reason: None,
                state: Some(state(false, true)),
                folder: Some(folder_text.clone()),
                restart: false,
            }
        );
        assert_eq!(sandbox::marks::covered(&file, &folder), Ok(true));
        // The quiet update: this folder's mode differs, a neighbour's not.
        let quiet = |update_id, folder: &Path| HubMsg::Update {
            update_id,
            release: None,
            sandbox_folder: Some(folder.to_string_lossy().into_owned()),
        };
        wire::write_msg(&mut write, &quiet(2, &folder))
            .await
            .unwrap();
        assert_eq!(
            agent_line(&mut reader).await,
            AgentMsg::UpdateAnswer {
                update_id: 2,
                outcome: UpdateOutcome::NeedsManualRestart
            }
        );
        wire::write_msg(&mut write, &quiet(3, &home.join("proj2")))
            .await
            .unwrap();
        assert_eq!(
            agent_line(&mut reader).await,
            AgentMsg::UpdateAnswer {
                update_id: 3,
                outcome: UpdateOutcome::UpToDate
            }
        );
        // The link drops: the next registration carries the new state.
        drop((reader, write));
        let (register, mut reader, mut write) = raw_hub_register(&listener).await;
        assert_eq!(register.sandbox, Some(state(false, true)));
        wire::write_msg(&mut write, &set(4, false)).await.unwrap();
        assert_eq!(
            agent_line(&mut reader).await,
            AgentMsg::SandboxAnswer {
                request_id: 4,
                outcome: SandboxOutcome::Done,
                reason: None,
                state: Some(state(false, false)),
                folder: Some(folder_text),
                restart: false,
            }
        );
        assert_eq!(sandbox::marks::covered(&file, &folder), Ok(false));
        // Claude Code saw nothing of it.
        claude
            .send(r#"{"jsonrpc":"2.0","id":5,"method":"ping"}"#)
            .await;
        assert_eq!(claude.recv().await["id"], 5);
    }

    /// A device whose `claude --version` waits for the test.
    struct Held {
        inner: sandbox::preflight::tests::Fake,
        go: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl sandbox::preflight::Probe for Held {
        fn os(&self) -> sandbox::preflight::Os {
            self.inner.os()
        }
        fn var(&self, name: &str) -> Option<String> {
            self.inner.var(name)
        }
        fn which(&self, program: &str) -> Option<PathBuf> {
            self.inner.which(program)
        }
        fn run(
            &self,
            program: &str,
            args: &[&str],
            timeout: Duration,
        ) -> Option<sandbox::preflight::Ran> {
            if program == "claude" {
                let _ = self.go.lock().unwrap().recv_timeout(WAIT);
            }
            self.inner.run(program, args, timeout)
        }
        fn read(&self, path: &Path) -> std::io::Result<String> {
            self.inner.read(path)
        }
        fn exists(&self, path: &Path) -> bool {
            self.inner.exists(path)
        }
        fn canonical(&self, path: &Path) -> Option<PathBuf> {
            self.inner.canonical(path)
        }
        fn claude_temp(&self) -> Option<(String, Vec<String>)> {
            self.inner.claude_temp()
        }
    }

    /// TASK-090: a second `sandbox_set` while one runs is answered `busy` at
    /// once; a refusal carries the device's reason, which names no path.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_switch_is_refused_with_its_reason_and_one_runs_at_a_time() {
        let (_dir, home, worker, _) = sandbox_session("agent-sandbox-busy");
        let folder = worker.folder.clone().unwrap();
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (outbox, events) = spawn(config(addr, Backoff::default()));
        let mut inner = sandbox::preflight::tests::Fake::linux(&home);
        inner.tools.retain(|tool| *tool != "bwrap");
        let (go, wait) = std::sync::mpsc::channel();
        let dirs = Dirs {
            switch: Some(Switch {
                probe: Arc::new(Held {
                    inner,
                    go: std::sync::Mutex::new(wait),
                }),
            }),
            ..Dirs::default()
        };
        let (_frames, frames_rx) = mpsc::channel(16);
        let (ours, _theirs) = tokio::io::duplex(1 << 16);
        tokio::spawn(serve_channel(
            frames_rx,
            ours,
            Hub::Link(outbox),
            Some(events),
            dirs,
            None,
            Some(Arc::new(worker)),
        ));
        let (_, mut reader, mut write) = raw_hub_register(&listener).await;
        for request_id in [1, 2] {
            let set = HubMsg::SandboxSet {
                request_id,
                on: true,
            };
            wire::write_msg(&mut write, &set).await.unwrap();
        }
        assert_eq!(
            agent_line(&mut reader).await,
            AgentMsg::SandboxAnswer {
                request_id: 2,
                outcome: SandboxOutcome::Busy,
                reason: None,
                state: None,
                folder: None,
                restart: false,
            }
        );
        go.send(()).unwrap();
        let AgentMsg::SandboxAnswer {
            request_id: 1,
            outcome: SandboxOutcome::Refused,
            reason: Some(reason),
            state: Some(state),
            ..
        } = agent_line(&mut reader).await
        else {
            panic!("no refusal");
        };
        assert_eq!(reason, "не найдена программа bwrap");
        assert!(!reason.contains(&*folder.to_string_lossy()));
        assert!(!state.wanted, "no mark");
    }

    /// The agent of `worker` on a raw hub, its switch on `probe`; the hub's
    /// side of its first link.
    async fn switching_agent(
        worker: Worker,
        source: Option<SandboxSource>,
        probe: Arc<dyn sandbox::preflight::Probe + Send + Sync>,
    ) -> (
        TcpListener,
        Register,
        BufReader<OwnedReadHalf>,
        OwnedWriteHalf,
    ) {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let backoff = Backoff {
            initial: Duration::from_millis(20),
            max: Duration::from_millis(160),
        };
        let (outbox, events) = spawn(LinkConfig {
            sandbox: source,
            ..config(addr, backoff)
        });
        let dirs = Dirs {
            switch: Some(Switch { probe }),
            ..Dirs::default()
        };
        let (frames, frames_rx) = mpsc::channel(16);
        let (ours, theirs) = tokio::io::duplex(1 << 16);
        tokio::spawn(async move {
            // Claude Code's end stays open as long as the agent runs.
            let _keep = (frames, theirs);
            serve_channel(
                frames_rx,
                ours,
                Hub::Link(outbox),
                Some(events),
                dirs,
                None,
                Some(Arc::new(worker)),
            )
            .await
        });
        let (register, reader, write) = raw_hub_register(&listener).await;
        (listener, register, reader, write)
    }

    /// TASK-090 review R3: a mark set in the terminal shows at the agent's
    /// next registration, not only a switch from the menu.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_terminal_mark_shows_after_a_reconnect() {
        let (_dir, home, worker, source) = sandbox_session("agent-sandbox-relink");
        let folder = worker.folder.clone().unwrap();
        let file = worker.marks_file.clone().unwrap();
        let probe = Arc::new(sandbox::preflight::tests::Fake::linux(&home));
        let (listener, register, reader, write) =
            switching_agent(worker, Some(source), probe).await;
        assert_eq!(register.sandbox.map(|state| state.wanted), Some(false));
        sandbox::marks::add(&file, &folder).unwrap();
        drop((reader, write));
        let (register, _reader, _write) = raw_hub_register(&listener).await;
        assert_eq!(
            register.sandbox,
            Some(SandboxState {
                active: false,
                wanted: true,
                inherited: false
            })
        );
    }

    /// TASK-090 review R4: an `update` that comes while a switch runs is not
    /// acted on (a restartable session would `/exit` in the middle of it).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_update_is_not_acted_on_during_a_switch() {
        let (_dir, home, worker, _) = sandbox_session("agent-sandbox-no-update");
        let folder = worker.folder.clone().unwrap();
        let (go, wait) = std::sync::mpsc::channel();
        let probe = Arc::new(Held {
            inner: sandbox::preflight::tests::Fake::linux(&home),
            go: std::sync::Mutex::new(wait),
        });
        let (_listener, _, mut reader, mut write) = switching_agent(worker, None, probe).await;
        let set = HubMsg::SandboxSet {
            request_id: 1,
            on: true,
        };
        wire::write_msg(&mut write, &set).await.unwrap();
        let update = HubMsg::Update {
            update_id: 2,
            release: None,
            sandbox_folder: Some(folder.to_string_lossy().into_owned()),
        };
        wire::write_msg(&mut write, &update).await.unwrap();
        let early =
            tokio::time::timeout(Duration::from_millis(1500), agent_line(&mut reader)).await;
        go.send(()).unwrap();
        assert!(early.is_err(), "acted on during the switch: {early:?}");
        assert!(matches!(
            agent_line(&mut reader).await,
            AgentMsg::SandboxAnswer {
                request_id: 1,
                outcome: SandboxOutcome::Done,
                ..
            }
        ));
    }

    /// TASK-090 review 7: a session without a folder is refused with that
    /// reason, not a bare failure.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_without_a_folder_is_refused_with_the_reason() {
        let (_dir, home, worker, _) = sandbox_session("agent-sandbox-no-folder");
        let worker = Worker {
            folder: None,
            ..worker
        };
        let probe = Arc::new(sandbox::preflight::tests::Fake::linux(&home));
        let (_listener, _, mut reader, mut write) = switching_agent(worker, None, probe).await;
        let set = HubMsg::SandboxSet {
            request_id: 1,
            on: false,
        };
        wire::write_msg(&mut write, &set).await.unwrap();
        let AgentMsg::SandboxAnswer {
            outcome, reason, ..
        } = agent_line(&mut reader).await
        else {
            panic!("no answer");
        };
        assert_eq!(outcome, SandboxOutcome::Refused);
        assert_eq!(
            reason.as_deref(),
            Some("эту папку нельзя запереть: путь не абсолютный")
        );
    }

    #[tokio::test]
    async fn without_a_presser_a_console_key_is_answered_as_failed() {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (outbox, events) = spawn(config(addr, Backoff::default()));
        let _claude = claude(Hub::Link(outbox), Some(events));
        let (mut reader, mut write) = raw_hub(&listener).await;
        wire::write_msg(
            &mut write,
            &HubMsg::ConsoleKey {
                key_id: 1,
                key: ConsoleKey::Interrupt,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            agent_line(&mut reader).await,
            AgentMsg::ConsoleKeyWritten {
                key_id: 1,
                written: false
            }
        );
        let command = HubMsg::ConsoleCommand {
            command_id: 2,
            text: "!echo hi".into(),
        };
        wire::write_msg(&mut write, &command).await.unwrap();
        assert_eq!(
            agent_line(&mut reader).await,
            AgentMsg::ConsoleCommandTyped {
                command_id: 2,
                outcome: CommandOutcome::Failed,
                panel: None,
            }
        );
    }

    /// A raw hub like [`raw_hub`] that says whether it takes files.
    async fn raw_hub_files(
        listener: &TcpListener,
        files: bool,
        albums: bool,
    ) -> (BufReader<OwnedReadHalf>, OwnedWriteHalf) {
        raw_hub_full(listener, files, albums, false).await
    }

    /// A raw hub that says whether it takes files and whether it grants the
    /// publish of a saved frontend file (TASK-112 round 5).
    async fn raw_hub_full(
        listener: &TcpListener,
        files: bool,
        albums: bool,
        file_grant: bool,
    ) -> (BufReader<OwnedReadHalf>, OwnedWriteHalf) {
        let (stream, _) = tokio::time::timeout(WAIT, listener.accept())
            .await
            .expect("agent connects")
            .unwrap();
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);
        let mut line = Vec::new();
        for _ in 0..2 {
            wire::read_line(&mut reader, &mut line).await.unwrap();
            line.clear();
        }
        wire::write_msg(
            &mut write,
            &HubMsg::Registered {
                files,
                albums,
                heartbeat: false,
                reply_permits: None,
                file_grant,
            },
        )
        .await
        .unwrap();
        (reader, write)
    }

    /// Claude Code with the channel initialized, over a link to `addr`,
    /// keeping files in `work`.
    async fn claude_in(addr: SocketAddr, work: &Path) -> Claude {
        claude_in_folder(addr, work, None, None, None).await
    }

    /// [`claude_in`] with the sandbox guard `sandbox` and, for the cancel
    /// race tests (TASK-112 QA), a save gate; `grant_wait` shortens the
    /// publish-grant wait of the grant tests (TASK-112 round 5).
    async fn claude_in_folder(
        addr: SocketAddr,
        work: &Path,
        sandbox: Option<Guard>,
        save_gate: Option<Arc<SaveGate>>,
        grant_wait: Option<Duration>,
    ) -> Claude {
        let backoff = Backoff {
            initial: Duration::from_millis(10),
            max: Duration::from_millis(20),
        };
        let (outbox, events) = spawn(config(addr, backoff));
        let (frames, frames_rx) = mpsc::channel(16);
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let dirs = Dirs {
            project: None,
            work: Some(work.to_owned()),
            claude: None,
            sandbox: sandbox.map(Arc::new),
            fallback_inbox: None,
            switch: None,
            save_gate,
            grant_wait,
        };
        tokio::spawn(serve_channel(
            frames_rx,
            ours,
            Hub::Link(outbox),
            Some(events),
            dirs,
            None,
            None,
        ));
        let mut claude = Claude {
            frames,
            out: tokio::io::BufReader::new(theirs),
        };
        claude
            .send(r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#)
            .await;
        assert_eq!(claude.recv().await["id"], 0);
        claude
            .send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .await;
        claude
    }

    /// Sends an inbound and waits until Claude has it: the link events
    /// before it (the registration) are handled then.
    async fn settle(claude: &mut Claude, write: &mut OwnedWriteHalf) {
        let inbound = HubMsg::Inbound {
            content: "settled".into(),
            meta: Default::default(),
        };
        wire::write_msg(write, &inbound).await.unwrap();
        assert_eq!(claude.recv().await["params"]["content"], "settled");
    }

    fn file_start(transfer_id: u64, name: &str, size: usize) -> HubMsg {
        HubMsg::FileStart {
            transfer_id,
            name: name.into(),
            size: size as u64,
            kind: FileKind::Photo,
            content: "> quoted\n\nlook".into(),
            meta: [("message_id".to_owned(), "9".to_owned())].into(),
            front: false,
        }
    }

    /// TASK-112: a frontend's file is saved, receipted with
    /// `front_file_done` and named as the client's in Claude's note; an
    /// over-limit start is dropped without a receipt.
    #[tokio::test]
    async fn a_front_file_is_saved_receipted_and_named_as_the_clients() {
        let dir = crate::hub::testdir::TempDir::new("agent-front-inbox");
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let mut claude = claude_in(listener.local_addr().unwrap(), dir.path()).await;
        let (mut reader, mut write) = raw_hub(&listener).await;
        // Over the frontend limit: dropped at the start, no receipt.
        let mut too_big = file_start(1, "big.bin", 1);
        if let HubMsg::FileStart { size, front, .. } = &mut too_big {
            *size = files::MAX_FRONT_FILE + 1;
            *front = true;
        }
        wire::write_msg(&mut write, &too_big).await.unwrap();
        // Over the legacy (topic) limit: dropped the same way — the one
        // receipt below proves neither start was taken.
        let mut legacy_big = file_start(3, "legacy.bin", 1);
        if let HubMsg::FileStart { size, .. } = &mut legacy_big {
            *size = files::MAX_DOWNLOAD + 1;
        }
        wire::write_msg(&mut write, &legacy_big).await.unwrap();
        // A whole frontend file.
        let bytes: Vec<u8> = (0..files::CHUNK + 3).map(|n| (n % 251) as u8).collect();
        let mut start = file_start(2, "отчёт.pdf", bytes.len());
        if let HubMsg::FileStart { front, .. } = &mut start {
            *front = true;
        }
        wire::write_msg(&mut write, &start).await.unwrap();
        for piece in files::chunks(2, &bytes) {
            wire::write_msg(&mut write, &HubMsg::FileChunk(piece))
                .await
                .unwrap();
        }
        // The receipt reaches the hub; the note names the client.
        let receipt = agent_line(&mut reader).await;
        assert_eq!(
            receipt,
            AgentMsg::FrontFileDone {
                transfer_id: 2,
                saved: true
            }
        );
        let note = claude.recv().await;
        let content = note["params"]["content"].as_str().unwrap();
        assert!(
            content.contains("from the cctg client is saved at"),
            "{content}"
        );
        assert_eq!(note["params"]["meta"]["file_size"], bytes.len().to_string());
    }

    /// TASK-112: a frontend file that could not be saved is receipted
    /// `saved: false` and Claude's note says so, without a `file_path`.
    #[tokio::test]
    async fn a_front_file_that_cannot_be_saved_is_receipted_false() {
        let incoming = Incoming {
            transfer_id: 7,
            name: "x.bin".into(),
            kind: FileKind::Document,
            content: String::new(),
            meta: BTreeMap::new(),
            front: true,
            assembly: {
                let mut assembly = files::Assembly::new(1);
                assembly
                    .push(&FileChunk {
                        transfer_id: 7,
                        offset: 0,
                        data: {
                            use base64::Engine;
                            base64::engine::general_purpose::STANDARD.encode(b"x")
                        },
                    })
                    .unwrap();
                assembly
            },
        };
        // Nowhere to save: both directories are missing.
        let (inbound, receipt) = deliver(incoming, None, None, None).await;
        assert_eq!(
            receipt,
            Some(AgentMsg::FrontFileDone {
                transfer_id: 7,
                saved: false
            })
        );
        let HubMsg::Inbound { content, meta } = inbound else {
            panic!("an inbound");
        };
        assert!(content.contains("could not be saved"), "{content}");
        assert!(!meta.contains_key("file_path"));
    }

    /// TASK-112 QA: a frontend file whose transfer the hub cancels (a
    /// `/clear` rebound the link) is never published — no note to Claude,
    /// no receipt — neither when the cancel lands between its chunks nor
    /// when it overtakes the start.
    #[tokio::test]
    async fn a_cancelled_front_file_is_never_published() {
        let dir = crate::hub::testdir::TempDir::new("agent-front-cancel");
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let mut claude = claude_in(listener.local_addr().unwrap(), dir.path()).await;
        let (mut reader, mut write) = raw_hub(&listener).await;
        let bytes: Vec<u8> = (0..files::CHUNK + 3).map(|n| (n % 251) as u8).collect();
        let front_start = |transfer_id: u64, name: &str| {
            let mut start = file_start(transfer_id, name, bytes.len());
            if let HubMsg::FileStart { front, .. } = &mut start {
                *front = true;
            }
            start
        };
        // Transfer 2: the cancel lands between its chunks.
        wire::write_msg(&mut write, &front_start(2, "cancelled.bin"))
            .await
            .unwrap();
        let mut pieces = files::chunks(2, &bytes);
        wire::write_msg(&mut write, &HubMsg::FileChunk(pieces.next().unwrap()))
            .await
            .unwrap();
        wire::write_msg(&mut write, &HubMsg::FileCancel { transfer_id: 2 })
            .await
            .unwrap();
        for piece in pieces {
            wire::write_msg(&mut write, &HubMsg::FileChunk(piece))
                .await
                .unwrap();
        }
        // Transfer 4: the cancel overtakes the start.
        wire::write_msg(&mut write, &HubMsg::FileCancel { transfer_id: 4 })
            .await
            .unwrap();
        wire::write_msg(&mut write, &front_start(4, "late.bin"))
            .await
            .unwrap();
        for piece in files::chunks(4, &bytes) {
            wire::write_msg(&mut write, &HubMsg::FileChunk(piece))
                .await
                .unwrap();
        }
        // Neither note reached Claude: the next one is the settle inbound.
        settle(&mut claude, &mut write).await;
        // A whole, never cancelled transfer still works; its receipt is the
        // first the hub reads.
        wire::write_msg(&mut write, &front_start(3, "отчёт.pdf"))
            .await
            .unwrap();
        for piece in files::chunks(3, &bytes) {
            wire::write_msg(&mut write, &HubMsg::FileChunk(piece))
                .await
                .unwrap();
        }
        let receipt = agent_line(&mut reader).await;
        assert_eq!(
            receipt,
            AgentMsg::FrontFileDone {
                transfer_id: 3,
                saved: true
            }
        );
        let note = claude.recv().await;
        let content = note["params"]["content"].as_str().unwrap();
        assert!(content.contains("отчёт.pdf"), "{content}");
    }

    /// TASK-112 QA round 2: the cancel lands while the save runs — after
    /// the last chunk, before the publish. The publish check drains the
    /// event queue and sees it: no note to Claude, no receipt; the next
    /// valid file still delivers.
    #[tokio::test]
    async fn a_cancel_during_the_save_is_not_published() {
        let dir = crate::hub::testdir::TempDir::new("agent-front-cancel-mid-save");
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let gate = Arc::new(SaveGate::default());
        let mut claude = claude_in_folder(
            listener.local_addr().unwrap(),
            dir.path(),
            None,
            Some(gate.clone()),
            None,
        )
        .await;
        let (mut reader, mut write) = raw_hub(&listener).await;
        let bytes: Vec<u8> = (0..files::CHUNK + 3).map(|n| (n % 251) as u8).collect();
        let front_start = |transfer_id: u64, name: &str| {
            let mut start = file_start(transfer_id, name, bytes.len());
            if let HubMsg::FileStart { front, .. } = &mut start {
                *front = true;
            }
            start
        };
        // The whole transfer; its save holds at the gate before the publish.
        wire::write_msg(&mut write, &front_start(2, "cancelled.bin"))
            .await
            .unwrap();
        for piece in files::chunks(2, &bytes) {
            wire::write_msg(&mut write, &HubMsg::FileChunk(piece))
                .await
                .unwrap();
        }
        gate.wait_arrived().await;
        // The rebind's cancel reaches the agent while the save holds; a
        // verdict behind it (acked once read, dropped by the channel for
        // its invalid request id) proves the cancel sits in the agent's
        // event queue.
        wire::write_msg(&mut write, &HubMsg::FileCancel { transfer_id: 2 })
            .await
            .unwrap();
        wire::write_msg(
            &mut write,
            &HubMsg::PermissionVerdict {
                request_id: "lllll".into(),
                behavior: wire::Behavior::Allow,
                verdict_id: Some(99),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            agent_line(&mut reader).await,
            AgentMsg::PermissionAck { verdict_id: 99 }
        );
        gate.open();
        // Neither the note nor the receipt came: the next note is the
        // settle inbound, the next agent line the next file's receipt.
        settle(&mut claude, &mut write).await;
        wire::write_msg(&mut write, &front_start(3, "отчёт.pdf"))
            .await
            .unwrap();
        for piece in files::chunks(3, &bytes) {
            wire::write_msg(&mut write, &HubMsg::FileChunk(piece))
                .await
                .unwrap();
        }
        gate.open();
        let receipt = agent_line(&mut reader).await;
        assert_eq!(
            receipt,
            AgentMsg::FrontFileDone {
                transfer_id: 3,
                saved: true
            }
        );
        let note = claude.recv().await;
        let content = note["params"]["content"].as_str().unwrap();
        assert!(content.contains("отчёт.pdf"), "{content}");
    }

    /// TASK-112 QA round 3: the link dies during a save and the next
    /// link's frames — a start and its cancel — queue up behind the `down`.
    /// The `down` clears only the old link's cancels: the first file (its
    /// transfer was live when it saved) publishes, the second — cancelled
    /// on the new link, the cancel already delivered — does not.
    #[tokio::test]
    async fn a_cancel_of_the_new_link_survives_the_down_of_the_old() {
        let dir = crate::hub::testdir::TempDir::new("agent-front-cancel-relink");
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let gate = Arc::new(SaveGate::default());
        let mut claude = claude_in_folder(
            listener.local_addr().unwrap(),
            dir.path(),
            None,
            Some(gate.clone()),
            None,
        )
        .await;
        let (reader, mut write) = raw_hub(&listener).await;
        let bytes: Vec<u8> = (0..files::CHUNK + 3).map(|n| (n % 251) as u8).collect();
        let front_start = |transfer_id: u64, name: &str, size: usize| {
            let mut start = file_start(transfer_id, name, size);
            if let HubMsg::FileStart { front, .. } = &mut start {
                *front = true;
            }
            start
        };
        // The whole first transfer; its save holds at the gate.
        wire::write_msg(&mut write, &front_start(1, "first.bin", bytes.len()))
            .await
            .unwrap();
        for piece in files::chunks(1, &bytes) {
            wire::write_msg(&mut write, &HubMsg::FileChunk(piece))
                .await
                .unwrap();
        }
        gate.wait_arrived().await;
        // The link dies mid-save; the agent reconnects (`down`, then `up`
        // in its event queue).
        drop(write);
        drop(reader);
        let (mut reader, mut write) = raw_hub(&listener).await;
        // On the new link: a whole second file and its cancel, then a
        // verdict whose ack proves both sit in the agent's event queue.
        wire::write_msg(&mut write, &front_start(2, "second.bin", bytes.len()))
            .await
            .unwrap();
        for piece in files::chunks(2, &bytes) {
            wire::write_msg(&mut write, &HubMsg::FileChunk(piece))
                .await
                .unwrap();
        }
        wire::write_msg(&mut write, &HubMsg::FileCancel { transfer_id: 2 })
            .await
            .unwrap();
        wire::write_msg(
            &mut write,
            &HubMsg::PermissionVerdict {
                request_id: "lllll".into(),
                behavior: wire::Behavior::Allow,
                verdict_id: Some(99),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            agent_line(&mut reader).await,
            AgentMsg::PermissionAck { verdict_id: 99 }
        );
        // The first file publishes: nothing cancelled it on its own link.
        gate.open();
        let receipt = agent_line(&mut reader).await;
        assert_eq!(
            receipt,
            AgentMsg::FrontFileDone {
                transfer_id: 1,
                saved: true
            }
        );
        let note = claude.recv().await;
        let content = note["params"]["content"].as_str().unwrap();
        assert!(content.contains("first.bin"), "{content}");
        // The second file's save runs into its surviving cancel: no
        // receipt, no note. The next of either is the third file's.
        gate.wait_arrived().await;
        gate.open();
        wire::write_msg(&mut write, &front_start(3, "third.bin", bytes.len()))
            .await
            .unwrap();
        for piece in files::chunks(3, &bytes) {
            wire::write_msg(&mut write, &HubMsg::FileChunk(piece))
                .await
                .unwrap();
        }
        gate.wait_arrived().await;
        gate.open();
        let receipt = agent_line(&mut reader).await;
        assert_eq!(
            receipt,
            AgentMsg::FrontFileDone {
                transfer_id: 3,
                saved: true
            }
        );
        let note = claude.recv().await;
        let content = note["params"]["content"].as_str().unwrap();
        assert!(content.contains("third.bin"), "{content}");
    }

    /// TASK-112 round 5, the happy path over the wire: a hub that grants
    /// gets the `front_file_ready` first; the receipt and Claude's note
    /// come only after its `front_file_publish`, exactly once.
    #[tokio::test]
    async fn a_saved_front_file_publishes_only_on_the_hubs_grant() {
        let dir = crate::hub::testdir::TempDir::new("agent-front-grant-happy");
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let mut claude = claude_in(listener.local_addr().unwrap(), dir.path()).await;
        let (mut reader, mut write) = raw_hub_full(&listener, false, false, true).await;
        let bytes: Vec<u8> = (0..files::CHUNK + 3).map(|n| (n % 251) as u8).collect();
        let front_start = |transfer_id: u64, name: &str| {
            let mut start = file_start(transfer_id, name, bytes.len());
            if let HubMsg::FileStart { front, .. } = &mut start {
                *front = true;
            }
            start
        };
        wire::write_msg(&mut write, &front_start(2, "отчёт.pdf"))
            .await
            .unwrap();
        for piece in files::chunks(2, &bytes) {
            wire::write_msg(&mut write, &HubMsg::FileChunk(piece))
                .await
                .unwrap();
        }
        // The ready comes first; nothing is published before the grant.
        assert_eq!(
            agent_line(&mut reader).await,
            AgentMsg::FrontFileReady { transfer_id: 2 }
        );
        wire::write_msg(&mut write, &HubMsg::FrontFilePublish { transfer_id: 2 })
            .await
            .unwrap();
        assert_eq!(
            agent_line(&mut reader).await,
            AgentMsg::FrontFileDone {
                transfer_id: 2,
                saved: true
            }
        );
        let note = claude.recv().await;
        let content = note["params"]["content"].as_str().unwrap();
        assert!(content.contains("отчёт.pdf"), "{content}");
        // Exactly once: the next note is the settle inbound, and the next
        // agent line the second file's ready — no repeated receipt.
        settle(&mut claude, &mut write).await;
        wire::write_msg(&mut write, &front_start(3, "ok.bin"))
            .await
            .unwrap();
        for piece in files::chunks(3, &bytes) {
            wire::write_msg(&mut write, &HubMsg::FileChunk(piece))
                .await
                .unwrap();
        }
        assert_eq!(
            agent_line(&mut reader).await,
            AgentMsg::FrontFileReady { transfer_id: 3 }
        );
    }

    /// TASK-112 round 5: a grant that comes after the wait is over is
    /// dropped — the file stays unpublished; the loop served everything
    /// else meanwhile and the next granted file publishes.
    #[tokio::test]
    async fn a_late_grant_is_dropped_and_the_file_stays_unpublished() {
        let dir = crate::hub::testdir::TempDir::new("agent-front-grant-late");
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let mut claude = claude_in_folder(
            listener.local_addr().unwrap(),
            dir.path(),
            None,
            None,
            Some(Duration::from_millis(100)),
        )
        .await;
        let (mut reader, mut write) = raw_hub_full(&listener, false, false, true).await;
        let bytes: Vec<u8> = (0..files::CHUNK + 3).map(|n| (n % 251) as u8).collect();
        let front_start = |transfer_id: u64, name: &str| {
            let mut start = file_start(transfer_id, name, bytes.len());
            if let HubMsg::FileStart { front, .. } = &mut start {
                *front = true;
            }
            start
        };
        wire::write_msg(&mut write, &front_start(2, "late.bin"))
            .await
            .unwrap();
        for piece in files::chunks(2, &bytes) {
            wire::write_msg(&mut write, &HubMsg::FileChunk(piece))
                .await
                .unwrap();
        }
        assert_eq!(
            agent_line(&mut reader).await,
            AgentMsg::FrontFileReady { transfer_id: 2 }
        );
        // The wait runs out; the grant after it is dropped.
        tokio::time::sleep(Duration::from_millis(300)).await;
        wire::write_msg(&mut write, &HubMsg::FrontFilePublish { transfer_id: 2 })
            .await
            .unwrap();
        settle(&mut claude, &mut write).await;
        // The next granted file publishes; its ready and receipt are the
        // next agent lines, its note the next after the settle one.
        wire::write_msg(&mut write, &front_start(3, "ok.bin"))
            .await
            .unwrap();
        for piece in files::chunks(3, &bytes) {
            wire::write_msg(&mut write, &HubMsg::FileChunk(piece))
                .await
                .unwrap();
        }
        assert_eq!(
            agent_line(&mut reader).await,
            AgentMsg::FrontFileReady { transfer_id: 3 }
        );
        wire::write_msg(&mut write, &HubMsg::FrontFilePublish { transfer_id: 3 })
            .await
            .unwrap();
        assert_eq!(
            agent_line(&mut reader).await,
            AgentMsg::FrontFileDone {
                transfer_id: 3,
                saved: true
            }
        );
        let note = claude.recv().await;
        let content = note["params"]["content"].as_str().unwrap();
        assert!(content.contains("ok.bin"), "{content}");
    }

    /// TASK-112 QA round 6, B4b: a grant the loop polls past the wait's
    /// deadline (the `select!` took the event branch while the timer branch
    /// was ready too — that race has no deterministic integration test, the
    /// ready branch is chosen at random) is dropped by the handler itself,
    /// exactly like the timer branch drops it.
    #[tokio::test]
    async fn a_grant_polled_past_its_wait_is_dropped_not_published() {
        let receipt = AgentMsg::FrontFileDone {
            transfer_id: 7,
            saved: true,
        };
        // Inside the wait: taken for the publish.
        let mut grants = vec![(
            7,
            Instant::now() + Duration::from_secs(5),
            HubMsg::Ping,
            receipt.clone(),
        )];
        assert_eq!(
            take_live_grant(&mut grants, 7, Instant::now()),
            Some((HubMsg::Ping, receipt.clone()))
        );
        assert!(grants.is_empty());
        // Past the wait: dropped, and gone from the list like the timer's
        // expiry leaves it.
        let mut grants = vec![(
            7,
            Instant::now() - Duration::from_millis(1),
            HubMsg::Ping,
            receipt.clone(),
        )];
        assert_eq!(take_live_grant(&mut grants, 7, Instant::now()), None);
        assert!(grants.is_empty());
        // Another transfer's grant is left alone.
        let mut grants = vec![(
            8,
            Instant::now() + Duration::from_secs(5),
            HubMsg::Ping,
            receipt,
        )];
        assert_eq!(take_live_grant(&mut grants, 7, Instant::now()), None);
        assert_eq!(grants.len(), 1);
    }

    /// TASK-112 QA round 4, B1c: the link dies after the ready went out but
    /// before any grant could come. The reconnect publishes nothing of the
    /// old transfer — no receipt over the new link, no note — while a fresh
    /// granted file still delivers.
    #[tokio::test]
    async fn a_link_loss_before_the_grant_never_publishes() {
        let dir = crate::hub::testdir::TempDir::new("agent-front-grant-relink");
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let mut claude = claude_in(listener.local_addr().unwrap(), dir.path()).await;
        let (mut reader, mut write) = raw_hub_full(&listener, false, false, true).await;
        let bytes: Vec<u8> = (0..files::CHUNK + 3).map(|n| (n % 251) as u8).collect();
        let front_start = |transfer_id: u64, name: &str| {
            let mut start = file_start(transfer_id, name, bytes.len());
            if let HubMsg::FileStart { front, .. } = &mut start {
                *front = true;
            }
            start
        };
        wire::write_msg(&mut write, &front_start(1, "first.bin"))
            .await
            .unwrap();
        for piece in files::chunks(1, &bytes) {
            wire::write_msg(&mut write, &HubMsg::FileChunk(piece))
                .await
                .unwrap();
        }
        assert_eq!(
            agent_line(&mut reader).await,
            AgentMsg::FrontFileReady { transfer_id: 1 }
        );
        // The link dies before the grant; the agent reconnects.
        drop(write);
        drop(reader);
        let (mut reader, mut write) = raw_hub_full(&listener, false, false, true).await;
        // Nothing of the old transfer comes over the new link: the next
        // note is the settle inbound, the next agent line the new file's
        // ready — a stale receipt would precede it.
        settle(&mut claude, &mut write).await;
        wire::write_msg(&mut write, &front_start(2, "second.bin"))
            .await
            .unwrap();
        for piece in files::chunks(2, &bytes) {
            wire::write_msg(&mut write, &HubMsg::FileChunk(piece))
                .await
                .unwrap();
        }
        assert_eq!(
            agent_line(&mut reader).await,
            AgentMsg::FrontFileReady { transfer_id: 2 }
        );
        wire::write_msg(&mut write, &HubMsg::FrontFilePublish { transfer_id: 2 })
            .await
            .unwrap();
        assert_eq!(
            agent_line(&mut reader).await,
            AgentMsg::FrontFileDone {
                transfer_id: 2,
                saved: true
            }
        );
        let note = claude.recv().await;
        let content = note["params"]["content"].as_str().unwrap();
        assert!(content.contains("second.bin"), "{content}");
    }

    #[tokio::test]
    async fn a_file_from_the_topic_is_saved_and_handed_to_claude_with_its_path() {
        let dir = crate::hub::testdir::TempDir::new("agent-inbox");
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let mut claude = claude_in(listener.local_addr().unwrap(), dir.path()).await;
        let (_reader, mut write) = raw_hub(&listener).await;
        let bytes: Vec<u8> = (0..files::CHUNK + 100).map(|n| (n % 251) as u8).collect();
        let pieces: Vec<FileChunk> = files::chunks(2, &bytes).collect();
        // A transfer with a piece out of order gives Claude nothing.
        wire::write_msg(&mut write, &file_start(1, "x.png", bytes.len()))
            .await
            .unwrap();
        let wrong = FileChunk {
            transfer_id: 1,
            ..pieces[1].clone()
        };
        wire::write_msg(&mut write, &HubMsg::FileChunk(wrong))
            .await
            .unwrap();
        // A whole one, with a name that tries to leave the inbox.
        wire::write_msg(
            &mut write,
            &file_start(2, "../../evil name.png", bytes.len()),
        )
        .await
        .unwrap();
        for piece in &pieces {
            wire::write_msg(&mut write, &HubMsg::FileChunk(piece.clone()))
                .await
                .unwrap();
        }
        let note = claude.recv().await;
        assert_eq!(note["method"], "notifications/claude/channel");
        let meta = &note["params"]["meta"];
        assert_eq!(meta["message_id"], "9");
        assert_eq!(meta["file_kind"], "photo");
        assert_eq!(meta["file_size"], bytes.len().to_string());
        let path = PathBuf::from(meta["file_path"].as_str().unwrap());
        let inbox = dir.path().join(".cctg").join("inbox");
        assert_eq!(
            path,
            inbox.join(format!("{}-evil name.png", files::date(SystemTime::now())))
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let content = note["params"]["content"].as_str().unwrap();
        assert_eq!(
            content,
            format!(
                "A photo from the Telegram topic is saved at {} ({} bytes).\n\n> quoted\n\nlook",
                path.display(),
                bytes.len()
            )
        );
        // A link lost in the middle of a file drops it: its rest on the
        // next link is nobody's.
        wire::write_msg(&mut write, &file_start(3, "y.png", bytes.len()))
            .await
            .unwrap();
        let first = FileChunk {
            transfer_id: 3,
            ..pieces[0].clone()
        };
        wire::write_msg(&mut write, &HubMsg::FileChunk(first))
            .await
            .unwrap();
        drop((_reader, write));
        let (_reader, mut write) = raw_hub(&listener).await;
        let rest = FileChunk {
            transfer_id: 3,
            ..pieces[1].clone()
        };
        wire::write_msg(&mut write, &HubMsg::FileChunk(rest))
            .await
            .unwrap();
        settle(&mut claude, &mut write).await;
        // The one saved file and the inbox's own `.gitignore`.
        let kept: Vec<_> = std::fs::read_dir(&inbox).unwrap().flatten().collect();
        assert_eq!(kept.len(), 2, "{kept:?}");
    }

    #[tokio::test]
    async fn a_file_saved_off_the_loop_still_reaches_claude_before_the_messages_after_it() {
        let dir = crate::hub::testdir::TempDir::new("agent-inbox-order");
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let mut claude = claude_in(listener.local_addr().unwrap(), dir.path()).await;
        let (_reader, mut write) = raw_hub(&listener).await;
        let bytes = vec![3u8; 3 * files::CHUNK + 1];
        wire::write_msg(&mut write, &file_start(1, "a.png", bytes.len()))
            .await
            .unwrap();
        for piece in files::chunks(1, &bytes) {
            wire::write_msg(&mut write, &HubMsg::FileChunk(piece))
                .await
                .unwrap();
        }
        // An empty file is complete at its start.
        wire::write_msg(&mut write, &file_start(2, "b.png", 0))
            .await
            .unwrap();
        let after = HubMsg::Inbound {
            content: "after".into(),
            meta: Default::default(),
        };
        wire::write_msg(&mut write, &after).await.unwrap();
        let mut got = Vec::new();
        for _ in 0..3 {
            let note = claude.recv().await;
            let params = &note["params"];
            got.push(
                params["meta"]["file_path"]
                    .as_str()
                    .map(|path| {
                        Path::new(path)
                            .file_name()
                            .unwrap()
                            .to_string_lossy()
                            .into_owned()
                    })
                    .unwrap_or_else(|| params["content"].as_str().unwrap().to_owned()),
            );
        }
        let date = files::date(SystemTime::now());
        assert_eq!(
            got,
            [
                format!("{date}-a.png"),
                format!("{date}-b.png"),
                "after".to_owned()
            ]
        );
    }

    /// TASK-087: a sandboxed session's `send_file` offers only files inside
    /// its folder (on Windows none: no sandbox there yet); anything else is a
    /// tool error and the hub hears nothing of it.
    #[tokio::test]
    async fn a_sandboxed_send_file_stays_in_the_folder() {
        let dir = crate::hub::testdir::TempDir::new("agent-send-sandbox");
        let base = sandbox::paths::canonical(dir.path()).unwrap();
        let root = base.join("proj");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("in.txt"), b"inside").unwrap();
        std::fs::write(base.join("marker"), b"secret").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(base.join("marker"), root.join("link.txt")).unwrap();
        #[cfg(windows)]
        {
            // A junction inside the folder pointing at the outside directory.
            let _ = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(root.join("linkdir"))
                .arg(&base)
                .output();
        }
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let guard = Guard {
            active: true,
            root: root.clone(),
            marks_file: None,
        };
        let mut claude = claude_in_folder(
            listener.local_addr().unwrap(),
            &root,
            Some(guard),
            None,
            None,
        )
        .await;
        let (mut reader, mut write) = raw_hub_files(&listener, true, false).await;
        settle(&mut claude, &mut write).await;
        let call = |id: u32, path: &str| {
            serde_json::json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
                "params":{"name":"send_file","arguments":{"path":path}}})
            .to_string()
        };
        let outside = base.join("marker").to_string_lossy().into_owned();
        let mut refused: Vec<String> = vec![outside, "../marker".to_owned()];
        #[cfg(unix)]
        refused.push("link.txt".to_owned());
        #[cfg(windows)]
        refused.push(
            root.join("linkdir")
                .join("marker")
                .to_string_lossy()
                .into_owned(),
        );
        for (id, path) in (20..).zip(&refused) {
            claude.send(&call(id, path)).await;
            let answer = claude.recv().await;
            assert_eq!(answer["id"], id, "{answer}");
            assert_eq!(answer["result"]["isError"], true, "{path}: {answer}");
            let text = answer["result"]["content"][0]["text"].as_str().unwrap();
            assert!(text.contains(OUTSIDE_FOLDER), "{text}");
            assert!(!text.contains("secret"));
        }
        // A file of the folder goes: the first thing the hub hears.
        claude.send(&call(30, "in.txt")).await;
        let AgentMsg::FileOffer { name, size, .. } = agent_line(&mut reader).await else {
            panic!("an offer");
        };
        assert_eq!((name.as_str(), size), ("in.txt", 6));
    }

    /// TASK-087: in a sandboxed folder a file from the topic is kept in the
    /// folder's inbox and never follows a link out of it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_sandboxed_inbox_is_not_followed_out_of_the_folder() {
        let dir = crate::hub::testdir::TempDir::new("agent-inbox-sandbox");
        let base = sandbox::paths::canonical(dir.path()).unwrap();
        let root = base.join("proj");
        let outside = base.join("outside");
        std::fs::create_dir_all(root.join(".cctg")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join(".cctg").join("inbox")).unwrap();
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let guard = Guard {
            active: true,
            root: root.clone(),
            marks_file: None,
        };
        let mut claude = claude_in_folder(
            listener.local_addr().unwrap(),
            &root,
            Some(guard),
            None,
            None,
        )
        .await;
        let (_reader, mut write) = raw_hub(&listener).await;
        wire::write_msg(&mut write, &file_start(1, "x.png", 0))
            .await
            .unwrap();
        let note = claude.recv().await;
        assert!(note["params"]["meta"]["file_path"].is_null(), "{note}");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        let temp_inbox = std::env::temp_dir().join("cctg-inbox");
        let date = files::date(SystemTime::now());
        assert!(!temp_inbox.join(format!("{date}-x.png")).exists());
    }

    #[test]
    fn claude_reads_where_a_file_is_or_that_it_could_not_be_kept() {
        let path = Path::new("/w/.cctg/inbox/2026-09-25-voice.oga");
        assert_eq!(
            file_content(FileKind::Voice, Some(path), 7, "", false),
            format!(
                "A voice from the Telegram topic is saved at {} (7 bytes).",
                path.display()
            )
        );
        assert_eq!(
            file_content(FileKind::Audio, None, 9, "words", false),
            "An audio (9 bytes) came from the Telegram topic but could not be saved on this machine.\n\nwords"
        );
    }

    #[tokio::test]
    async fn send_file_offers_the_file_and_answers_what_the_hub_did() {
        let dir = crate::hub::testdir::TempDir::new("agent-send-file");
        let png = [b"\x89PNG\r\n\x1a\n".to_vec(), vec![3; files::CHUNK]].concat();
        std::fs::write(dir.path().join("shot.png"), &png).unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let mut claude = claude_in(listener.local_addr().unwrap(), dir.path()).await;
        let (mut reader, mut write) = raw_hub_files(&listener, true, false).await;
        settle(&mut claude, &mut write).await;
        let call = |id: u32, path: &str| {
            serde_json::json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
                "params":{"name":"send_file","arguments":{"path":path,"caption":"look"}}})
            .to_string()
        };
        let text = |answer: &serde_json::Value| {
            answer["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        // A relative path starts in the session's folder.
        claude.send(&call(10, "shot.png")).await;
        let AgentMsg::FileOffer {
            transfer_id,
            name,
            size,
            caption,
            parts,
            report,
        } = agent_line(&mut reader).await
        else {
            panic!("an offer first");
        };
        assert_eq!(
            (name.as_str(), size, caption.as_deref()),
            ("shot.png", png.len() as u64, Some("look"))
        );
        assert!(parts.is_empty(), "one file is no album");
        assert!(report, "TASK-128 receipt request");
        let accepted = HubMsg::FileAnswer {
            transfer_id,
            outcome: FileOutcome::Accepted,
            parts: Vec::new(),
            receipt: None,
        };
        wire::write_msg(&mut write, &accepted).await.unwrap();
        let mut assembly = files::Assembly::new(size);
        while !assembly.is_complete() {
            match agent_line(&mut reader).await {
                AgentMsg::FileChunk(chunk) => {
                    assembly.push(&chunk).unwrap();
                }
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(assembly.into_bytes(), png);
        let sent = HubMsg::FileAnswer {
            transfer_id,
            outcome: FileOutcome::Sent,
            parts: Vec::new(),
            receipt: None,
        };
        wire::write_msg(&mut write, &sent).await.unwrap();
        let answer = claude.recv().await;
        assert_eq!(
            (answer["id"].clone(), answer["result"]["isError"].clone()),
            (10.into(), false.into())
        );
        assert_eq!(text(&answer), "Sent to the Telegram topic of this session.");
        // The hub's refusal is a tool error that says why.
        let absolute = dir.path().join("shot.png");
        claude.send(&call(11, &absolute.to_string_lossy())).await;
        let AgentMsg::FileOffer { transfer_id, .. } = agent_line(&mut reader).await else {
            panic!("an offer");
        };
        let refused = HubMsg::FileAnswer {
            transfer_id,
            outcome: FileOutcome::NoTopic,
            parts: Vec::new(),
            receipt: None,
        };
        wire::write_msg(&mut write, &refused).await.unwrap();
        let answer = claude.recv().await;
        assert_eq!(answer["result"]["isError"], true);
        assert!(text(&answer).contains("not the live session"), "{answer}");
        // Not a file: answered without an offer.
        claude.send(&call(12, "sub")).await;
        let answer = claude.recv().await;
        assert_eq!(
            (answer["id"].clone(), answer["result"]["isError"].clone()),
            (12.into(), true.into())
        );
        assert!(text(&answer).contains("not a regular file"), "{answer}");
        // The link drops during a transfer: the tool says so.
        claude.send(&call(13, "shot.png")).await;
        let AgentMsg::FileOffer { transfer_id, .. } = agent_line(&mut reader).await else {
            panic!("an offer");
        };
        let accepted = HubMsg::FileAnswer {
            transfer_id,
            outcome: FileOutcome::Accepted,
            parts: Vec::new(),
            receipt: None,
        };
        wire::write_msg(&mut write, &accepted).await.unwrap();
        drop((reader, write));
        let answer = claude.recv().await;
        assert_eq!(
            (answer["id"].clone(), answer["result"]["isError"].clone()),
            (13.into(), true.into())
        );
        assert!(text(&answer).contains("dropped"), "{answer}");
        // A hub that takes no files is not offered one.
        let (mut reader, mut write) = raw_hub_files(&listener, false, false).await;
        settle(&mut claude, &mut write).await;
        claude.send(&call(14, "shot.png")).await;
        let answer = claude.recv().await;
        assert_eq!(
            (answer["id"].clone(), answer["result"]["isError"].clone()),
            (14.into(), true.into())
        );
        assert!(text(&answer).contains("takes no files"), "{answer}");
        let offered = async {
            loop {
                if let AgentMsg::FileOffer { .. } = agent_line(&mut reader).await {
                    return;
                }
            }
        };
        assert!(
            tokio::time::timeout(Duration::from_millis(300), offered)
                .await
                .is_err(),
            "no offer to a hub without files"
        );
    }

    /// As the hub: takes the next offer and all its bytes and answers
    /// `sent` with `parts`. The offer's name, caption, parts and bytes.
    async fn take_offer(
        reader: &mut BufReader<OwnedReadHalf>,
        write: &mut OwnedWriteHalf,
        answer: Vec<FileOutcome>,
    ) -> (String, Option<String>, Vec<FilePart>, Vec<u8>) {
        let AgentMsg::FileOffer {
            transfer_id,
            name,
            size,
            caption,
            parts,
            ..
        } = agent_line(reader).await
        else {
            panic!("an offer");
        };
        let accepted = HubMsg::FileAnswer {
            transfer_id,
            outcome: FileOutcome::Accepted,
            parts: Vec::new(),
            receipt: None,
        };
        wire::write_msg(write, &accepted).await.unwrap();
        let mut assembly = files::Assembly::new(size);
        while !assembly.is_complete() {
            match agent_line(reader).await {
                AgentMsg::FileChunk(chunk) => assembly.push(&chunk).unwrap(),
                other => panic!("{other:?}"),
            };
        }
        let sent = HubMsg::FileAnswer {
            transfer_id,
            outcome: FileOutcome::Sent,
            parts: answer,
            receipt: None,
        };
        wire::write_msg(write, &sent).await.unwrap();
        (name, caption, parts, assembly.into_bytes())
    }

    /// TASK-059: `paths` goes as one album offer to a hub that takes albums
    /// and file after file to one that does not; a file that cannot be read
    /// is left out, and the answer lists what became of each.
    #[tokio::test]
    async fn send_file_with_paths_offers_an_album_or_one_file_after_another() {
        let dir = crate::hub::testdir::TempDir::new("agent-send-album");
        std::fs::write(dir.path().join("a.png"), b"\x89PNG\r\n\x1a\na").unwrap();
        std::fs::write(dir.path().join("b.txt"), b"bee").unwrap();
        std::fs::write(dir.path().join("c.txt"), b"sea").unwrap();
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let mut claude = claude_in(listener.local_addr().unwrap(), dir.path()).await;
        let (mut reader, mut write) = raw_hub_files(&listener, true, true).await;
        settle(&mut claude, &mut write).await;
        let call = |id: u32, caption: Option<&str>| {
            let mut arguments =
                serde_json::json!({"paths": ["a.png", "missing.txt", "b.txt", "c.txt"]});
            if let Some(caption) = caption {
                arguments["caption"] = caption.into();
            }
            serde_json::json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
                "params":{"name":"send_file","arguments":arguments}})
            .to_string()
        };
        let text = |answer: &serde_json::Value| {
            answer["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        claude.send(&call(20, Some("three"))).await;
        use FileOutcome::{Failed, Sent};
        let (name, caption, parts, bytes) =
            take_offer(&mut reader, &mut write, vec![Sent, Sent, Failed]).await;
        assert_eq!(
            (name.as_str(), caption.as_deref()),
            ("a.png", Some("three"))
        );
        let names: Vec<(&str, u64)> = parts
            .iter()
            .map(|part| (part.name.as_str(), part.size))
            .collect();
        assert_eq!(names, [("a.png", 9), ("b.txt", 3), ("c.txt", 3)]);
        assert_eq!(bytes, b"\x89PNG\r\n\x1a\nabeesea");
        let answer = claude.recv().await;
        assert_eq!(
            (answer["id"].clone(), answer["result"]["isError"].clone()),
            (20.into(), false.into())
        );
        let said = text(&answer);
        assert!(
            said.starts_with("2 of 4 files sent to the Telegram topic of this session:"),
            "{said}"
        );
        assert!(said.contains("\n- a.png: sent"), "{said}");
        assert!(said.contains("\n- missing.txt: not sent: "), "{said}");
        assert!(said.contains("\n- b.txt: sent"), "{said}");
        assert!(
            said.contains("\n- c.txt: not sent: Telegram did not take it"),
            "{said}"
        );
        // A hub before TASK-059: one offer per file, the caption on the
        // first, each other file named by itself.
        drop((reader, write));
        let (mut reader, mut write) = raw_hub_files(&listener, true, false).await;
        settle(&mut claude, &mut write).await;
        claude.send(&call(21, None)).await;
        let mut offers = Vec::new();
        for _ in 0..3 {
            let (name, caption, parts, _) = take_offer(&mut reader, &mut write, Vec::new()).await;
            assert!(parts.is_empty());
            offers.push((name, caption));
        }
        let names = |name: &str| (name.to_owned(), Some(name.to_owned()));
        assert_eq!(offers, [names("a.png"), names("b.txt"), names("c.txt")]);
        let answer = claude.recv().await;
        let said = text(&answer);
        assert_eq!(answer["result"]["isError"], false, "{said}");
        assert!(said.starts_with("3 of 4 files sent"), "{said}");
        assert!(said.contains("one by one"), "{said}");
    }

    /// TASK-059 review: whether a group goes as an album is read when its
    /// transfer starts. A call queued while an album hub was on line goes
    /// one by one when the link came back to a hub without albums.
    #[tokio::test]
    async fn a_queued_paths_call_follows_the_hub_on_line_when_it_goes() {
        let dir = crate::hub::testdir::TempDir::new("agent-album-reconnect");
        for name in ["one.txt", "b.txt", "c.txt"] {
            std::fs::write(dir.path().join(name), name).unwrap();
        }
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let mut claude = claude_in(listener.local_addr().unwrap(), dir.path()).await;
        let (mut reader, mut write) = raw_hub_files(&listener, true, true).await;
        settle(&mut claude, &mut write).await;
        let call = |id: u32, arguments: serde_json::Value| {
            serde_json::json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
                "params":{"name":"send_file","arguments":arguments}})
            .to_string()
        };
        // The first call waits for the hub's answer; the second waits behind it.
        claude
            .send(&call(30, serde_json::json!({"path": "one.txt"})))
            .await;
        assert!(matches!(
            agent_line(&mut reader).await,
            AgentMsg::FileOffer { .. }
        ));
        claude
            .send(&call(31, serde_json::json!({"paths": ["b.txt", "c.txt"]})))
            .await;
        // Answered after the call above was queued: lines go in order.
        claude
            .send(r#"{"jsonrpc":"2.0","id":32,"method":"tools/list"}"#)
            .await;
        assert_eq!(claude.recv().await["id"], 32);
        // The album hub goes away; an older one comes.
        drop((reader, write));
        let lost = claude.recv().await;
        assert_eq!(
            (lost["id"].clone(), lost["result"]["isError"].clone()),
            (30.into(), true.into())
        );
        let (mut reader, mut write) = raw_hub_files(&listener, true, false).await;
        let mut offers = Vec::new();
        for _ in 0..2 {
            let (name, caption, parts, _) = take_offer(&mut reader, &mut write, Vec::new()).await;
            assert!(parts.is_empty(), "no album to a hub without albums");
            offers.push((name, caption));
        }
        let named = |name: &str| (name.to_owned(), Some(name.to_owned()));
        assert_eq!(offers, [named("b.txt"), named("c.txt")]);
        let answer = claude.recv().await;
        assert_eq!(answer["id"], 31);
        let said = answer["result"]["content"][0]["text"].as_str().unwrap();
        assert!(said.starts_with("2 of 2 files sent"), "{said}");
        assert!(said.contains("one by one"), "{said}");
    }

    /// TASK-059 review: a group holds at most [`files::MAX_UPLOAD`] bytes;
    /// the file that would pass it starts the next group, and only the first
    /// group carries the caption.
    #[tokio::test]
    async fn paths_past_the_byte_cap_go_as_several_offers() {
        let dir = crate::hub::testdir::TempDir::new("agent-album-bytes");
        let big = std::fs::File::create(dir.path().join("big.bin")).unwrap();
        big.set_len(files::MAX_UPLOAD - 10).unwrap();
        drop(big);
        std::fs::write(dir.path().join("ten.txt"), [7u8; 10]).unwrap();
        std::fs::write(dir.path().join("one.txt"), [1u8]).unwrap();
        let call = FileCall {
            id: serde_json::json!(1),
            paths: ["big.bin", "ten.txt", "one.txt"]
                .map(|name| dir.path().join(name).to_string_lossy().into_owned())
                .to_vec(),
            caption: Some("see".into()),
        };
        let (outbox, mut link) = mpsc::channel(QUEUE);
        let (events, mut uploads) = mpsc::unbounded_channel();
        let albums = watch::channel(true).1;
        let sending =
            tokio::spawn(
                async move { upload(&call, &albums, &outbox, &mut uploads, None, None).await },
            );
        let mut offers = Vec::new();
        for _ in 0..2 {
            let Some(AgentMsg::FileOffer {
                transfer_id,
                name,
                size,
                caption,
                parts,
                ..
            }) = tokio::time::timeout(WAIT, link.recv()).await.unwrap()
            else {
                panic!("an offer");
            };
            let parts: Vec<(String, u64)> = parts
                .into_iter()
                .map(|part| (part.name, part.size))
                .collect();
            offers.push((name, size, caption, parts));
            // Refused: no bytes needed to see how the call is split.
            events
                .send(Upload::Answer {
                    transfer_id,
                    outcome: FileOutcome::Busy,
                    parts: Vec::new(),
                    receipt: None,
                })
                .unwrap();
        }
        assert_eq!(
            offers,
            [
                (
                    "big.bin".to_owned(),
                    files::MAX_UPLOAD,
                    Some("see".to_owned()),
                    vec![
                        ("big.bin".to_owned(), files::MAX_UPLOAD - 10),
                        ("ten.txt".to_owned(), 10)
                    ]
                ),
                (
                    "one.txt".to_owned(),
                    1,
                    Some("one.txt".to_owned()),
                    Vec::new()
                ),
            ]
        );
        let (text, is_error) = tokio::time::timeout(WAIT, sending).await.unwrap().unwrap();
        assert!(is_error, "{text}");
        assert!(text.starts_with("0 of 3 files sent"), "{text}");
    }

    #[tokio::test]
    async fn a_link_lost_while_chunks_wait_for_room_ends_the_upload_at_once() {
        let dir = crate::hub::testdir::TempDir::new("agent-upload-lost");
        let file = dir.path().join("big.bin");
        std::fs::write(&file, vec![5u8; files::CHUNK * 8]).unwrap();
        let call = FileCall {
            id: serde_json::json!(1),
            paths: vec![file.to_string_lossy().into_owned()],
            caption: None,
        };
        // The link queue: the link task stops draining it while it
        // reconnects, so chunks pile up to the sender's share.
        let (outbox, mut link) = mpsc::channel(QUEUE);
        let (events, mut uploads) = mpsc::unbounded_channel();
        let albums = watch::channel(false).1;
        let sending =
            tokio::spawn(
                async move { upload(&call, &albums, &outbox, &mut uploads, None, None).await },
            );
        let Some(AgentMsg::FileOffer { transfer_id, .. }) = link.recv().await else {
            panic!("an offer first");
        };
        events
            .send(Upload::Answer {
                transfer_id,
                outcome: FileOutcome::Accepted,
                parts: Vec::new(),
                receipt: None,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        events.send(Upload::Lost).unwrap();
        let (text, is_error) = tokio::time::timeout(Duration::from_secs(3), sending)
            .await
            .expect("the tool answers without waiting for the link to come back")
            .unwrap();
        assert_eq!((text.as_str(), is_error), (LOST, true));
        drop(link);
    }

    fn pending_receipt() -> FileReceipt {
        FileReceipt {
            is_final: false,
            parts: vec![FilePartReceipt {
                pending: true,
                ..Default::default()
            }],
        }
    }

    async fn read_offer_chunks(link: &mut mpsc::Receiver<AgentMsg>) -> (u64, bool) {
        let Some(AgentMsg::FileOffer {
            transfer_id,
            report,
            ..
        }) = link.recv().await
        else {
            panic!("an offer first");
        };
        (transfer_id, report)
    }

    async fn drain_chunks(link: &mut mpsc::Receiver<AgentMsg>, size: u64) -> Vec<u8> {
        let mut assembly = files::Assembly::new(size);
        while !assembly.is_complete() {
            match link.recv().await {
                Some(AgentMsg::FileChunk(chunk)) => {
                    assembly.push(&chunk).unwrap();
                }
                other => panic!("chunk expected, got {other:?}"),
            }
        }
        assembly.into_bytes()
    }

    #[tokio::test]
    async fn send_file_parses_progress_and_final_receipt_bits() {
        let dir = crate::hub::testdir::TempDir::new("agent-receipts");
        let file = dir.path().join("report.md");
        let body = b"# Report\n\nsynthetic only\n";
        std::fs::write(&file, body).unwrap();
        let call = FileCall {
            id: serde_json::json!(1),
            paths: vec![file.to_string_lossy().into_owned()],
            caption: Some("report".into()),
        };
        let (outbox, mut link) = mpsc::channel(QUEUE);
        let (events, mut uploads) = mpsc::unbounded_channel();
        let albums = watch::channel(true).1;
        let mut sending =
            tokio::spawn(
                async move { upload(&call, &albums, &outbox, &mut uploads, None, None).await },
            );
        let (transfer_id, report) = read_offer_chunks(&mut link).await;
        assert!(report, "the new agent asks for receipts");
        events
            .send(Upload::Answer {
                transfer_id,
                outcome: FileOutcome::Accepted,
                parts: Vec::new(),
                receipt: None,
            })
            .unwrap();
        assert_eq!(drain_chunks(&mut link, body.len() as u64).await, body);
        events
            .send(Upload::Answer {
                transfer_id,
                outcome: FileOutcome::Other,
                parts: Vec::new(),
                receipt: Some(pending_receipt()),
            })
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut sending)
                .await
                .is_err(),
            "a non-final receipt never ends the call"
        );
        events
            .send(Upload::Answer {
                transfer_id,
                outcome: FileOutcome::Other,
                parts: Vec::new(),
                receipt: Some(FileReceipt {
                    is_final: true,
                    parts: vec![FilePartReceipt {
                        confirmed: true,
                        rejected: true,
                        ..Default::default()
                    }],
                }),
            })
            .unwrap();
        let (text, is_error) = tokio::time::timeout(Duration::from_secs(5), sending)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (text.as_str(), is_error),
            ("Sent to the Telegram topic of this session.", false)
        );
        assert!(link.try_recv().is_err(), "no transfer is sent again");
    }

    #[tokio::test]
    async fn a_legacy_failure_after_the_bytes_never_claims_nothing_was_sent() {
        let dir = crate::hub::testdir::TempDir::new("agent-legacy-failed");
        let file = dir.path().join("report.md");
        let body = b"# Report\n\nsynthetic only\n";
        std::fs::write(&file, body).unwrap();
        let call = FileCall {
            id: serde_json::json!(1),
            paths: vec![file.to_string_lossy().into_owned()],
            caption: None,
        };
        let (outbox, mut link) = mpsc::channel(QUEUE);
        let (events, mut uploads) = mpsc::unbounded_channel();
        let albums = watch::channel(true).1;
        let sending =
            tokio::spawn(
                async move { upload(&call, &albums, &outbox, &mut uploads, None, None).await },
            );
        let (transfer_id, _) = read_offer_chunks(&mut link).await;
        events
            .send(Upload::Answer {
                transfer_id,
                outcome: FileOutcome::Accepted,
                parts: Vec::new(),
                receipt: None,
            })
            .unwrap();
        assert_eq!(drain_chunks(&mut link, body.len() as u64).await, body);
        // An old hub's `failed` speaks of the primary only; its forum
        // mirror may have taken the file.
        events
            .send(Upload::Answer {
                transfer_id,
                outcome: FileOutcome::Failed,
                parts: Vec::new(),
                receipt: None,
            })
            .unwrap();
        let (text, is_error) = tokio::time::timeout(Duration::from_secs(5), sending)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((text.as_str(), is_error), (UNCONFIRMED, false));
        assert!(!text.contains("nothing"), "{text}");
        assert!(!text.to_lowercase().contains("try again"), "{text}");
        assert!(link.try_recv().is_err(), "no transfer is sent again");
    }

    #[tokio::test]
    async fn a_stored_file_is_reported_available_without_a_retry() {
        let dir = crate::hub::testdir::TempDir::new("agent-stored");
        let file = dir.path().join("report.md");
        let body = b"# Report\n\nsynthetic only\n";
        std::fs::write(&file, body).unwrap();
        let call = FileCall {
            id: serde_json::json!(1),
            paths: vec![file.to_string_lossy().into_owned()],
            caption: None,
        };
        let (outbox, mut link) = mpsc::channel(QUEUE);
        let (events, mut uploads) = mpsc::unbounded_channel();
        let albums = watch::channel(true).1;
        let sending =
            tokio::spawn(
                async move { upload(&call, &albums, &outbox, &mut uploads, None, None).await },
            );
        let (transfer_id, _) = read_offer_chunks(&mut link).await;
        events
            .send(Upload::Answer {
                transfer_id,
                outcome: FileOutcome::Accepted,
                parts: Vec::new(),
                receipt: None,
            })
            .unwrap();
        let _ = drain_chunks(&mut link, body.len() as u64).await;
        events
            .send(Upload::Answer {
                transfer_id,
                outcome: FileOutcome::Other,
                parts: Vec::new(),
                receipt: Some(FileReceipt {
                    is_final: true,
                    parts: vec![FilePartReceipt {
                        rejected: true,
                        stored: Some(FileStorageState::Available),
                        ..Default::default()
                    }],
                }),
            })
            .unwrap();
        let (text, is_error) = tokio::time::timeout(Duration::from_secs(5), sending)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((text.as_str(), is_error), (STORED, false));
        assert!(!text.contains("nothing was sent"));
        assert!(link.try_recv().is_err(), "no transfer is sent again");
    }

    #[tokio::test]
    async fn a_malformed_receipt_is_unknown_and_never_sent_again() {
        let dir = crate::hub::testdir::TempDir::new("agent-bad-receipt");
        let file = dir.path().join("report.md");
        let body = b"# Report\n\nsynthetic only\n";
        std::fs::write(&file, body).unwrap();
        let call = FileCall {
            id: serde_json::json!(1),
            paths: vec![file.to_string_lossy().into_owned()],
            caption: None,
        };
        let (outbox, mut link) = mpsc::channel(QUEUE);
        let (events, mut uploads) = mpsc::unbounded_channel();
        let albums = watch::channel(true).1;
        let sending =
            tokio::spawn(
                async move { upload(&call, &albums, &outbox, &mut uploads, None, None).await },
            );
        let (transfer_id, _) = read_offer_chunks(&mut link).await;
        events
            .send(Upload::Answer {
                transfer_id,
                outcome: FileOutcome::Accepted,
                parts: Vec::new(),
                receipt: None,
            })
            .unwrap();
        let _ = drain_chunks(&mut link, body.len() as u64).await;
        events
            .send(Upload::Answer {
                transfer_id,
                outcome: FileOutcome::Other,
                parts: Vec::new(),
                receipt: Some(FileReceipt {
                    is_final: true,
                    parts: Vec::new(),
                }),
            })
            .unwrap();
        let (text, is_error) = tokio::time::timeout(Duration::from_secs(5), sending)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((text.as_str(), is_error), (UNCONFIRMED, false));
        assert!(link.try_recv().is_err(), "no transfer is sent again");
    }

    #[tokio::test]
    async fn a_legacy_album_reply_with_the_wrong_length_is_not_all_sent() {
        let dir = crate::hub::testdir::TempDir::new("agent-legacy-part-len");
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        std::fs::write(&a, b"aa").unwrap();
        std::fs::write(&b, b"bb").unwrap();
        let call = FileCall {
            id: serde_json::json!(1),
            paths: vec![
                a.to_string_lossy().into_owned(),
                b.to_string_lossy().into_owned(),
            ],
            caption: None,
        };
        let (outbox, mut link) = mpsc::channel(QUEUE);
        let (events, mut uploads) = mpsc::unbounded_channel();
        let albums = watch::channel(true).1;
        let sending =
            tokio::spawn(
                async move { upload(&call, &albums, &outbox, &mut uploads, None, None).await },
            );
        let (transfer_id, _) = read_offer_chunks(&mut link).await;
        events
            .send(Upload::Answer {
                transfer_id,
                outcome: FileOutcome::Accepted,
                parts: Vec::new(),
                receipt: None,
            })
            .unwrap();
        let _ = drain_chunks(&mut link, 4).await;
        events
            .send(Upload::Answer {
                transfer_id,
                outcome: FileOutcome::Sent,
                parts: vec![FileOutcome::Sent],
                receipt: None,
            })
            .unwrap();
        let (text, is_error) = tokio::time::timeout(Duration::from_secs(5), sending)
            .await
            .unwrap()
            .unwrap();
        assert!(!is_error);
        assert!(text.starts_with("0 of 2 files sent"), "{text}");
        assert!(text.contains("not confirmed"), "{text}");
        assert!(!text.contains("2 of 2"), "{text}");
    }

    #[tokio::test]
    async fn a_lost_group_never_leaves_the_next_file_pending() {
        let dir = crate::hub::testdir::TempDir::new("agent-lost-flush");
        let mut paths = Vec::new();
        for n in 0..wire::MAX_ALBUM + 1 {
            let path = dir.path().join(format!("f{n}.txt"));
            std::fs::write(&path, b"x").unwrap();
            paths.push(path.to_string_lossy().into_owned());
        }
        let call = FileCall {
            id: serde_json::json!(1),
            paths,
            caption: None,
        };
        let (outbox, mut link) = mpsc::channel(QUEUE);
        let (events, mut uploads) = mpsc::unbounded_channel();
        let albums = watch::channel(true).1;
        let sending =
            tokio::spawn(
                async move { upload(&call, &albums, &outbox, &mut uploads, None, None).await },
            );
        let Some(AgentMsg::FileOffer { parts, .. }) = link.recv().await else {
            panic!("an album offer first");
        };
        assert_eq!(parts.len(), wire::MAX_ALBUM);
        events.send(Upload::Lost).unwrap();
        let (text, is_error) = tokio::time::timeout(Duration::from_secs(5), sending)
            .await
            .unwrap()
            .unwrap();
        assert!(
            text.starts_with("0 of 11 files sent"),
            "no file was sent after the link dropped: {text}"
        );
        assert_eq!(
            text.lines().filter(|line| line.starts_with("- ")).count(),
            11,
            "{text}"
        );
        assert!(
            !text.contains("with the cctg hub"),
            "the file after the flushed group was never offered: {text}"
        );
        assert!(
            text.lines().skip(1).all(|line| line.contains("not sent:")),
            "{text}"
        );
        assert!(is_error);
        assert!(
            link.try_recv().is_err(),
            "nothing is offered after the link dropped"
        );
    }

    #[tokio::test]
    async fn a_stored_unknown_file_does_not_claim_telegram_refused_it() {
        let dir = crate::hub::testdir::TempDir::new("agent-stored-unknown");
        let file = dir.path().join("report.md");
        let body = b"# Report\n\nsynthetic only\n";
        std::fs::write(&file, body).unwrap();
        let call = FileCall {
            id: serde_json::json!(1),
            paths: vec![file.to_string_lossy().into_owned()],
            caption: None,
        };
        let (outbox, mut link) = mpsc::channel(QUEUE);
        let (events, mut uploads) = mpsc::unbounded_channel();
        let albums = watch::channel(true).1;
        let sending =
            tokio::spawn(
                async move { upload(&call, &albums, &outbox, &mut uploads, None, None).await },
            );
        let (transfer_id, _) = read_offer_chunks(&mut link).await;
        events
            .send(Upload::Answer {
                transfer_id,
                outcome: FileOutcome::Accepted,
                parts: Vec::new(),
                receipt: None,
            })
            .unwrap();
        let _ = drain_chunks(&mut link, body.len() as u64).await;
        events
            .send(Upload::Answer {
                transfer_id,
                outcome: FileOutcome::Other,
                parts: Vec::new(),
                receipt: Some(FileReceipt {
                    is_final: true,
                    parts: vec![FilePartReceipt {
                        unknown: true,
                        stored: Some(FileStorageState::Available),
                        ..Default::default()
                    }],
                }),
            })
            .unwrap();
        let (text, is_error) = tokio::time::timeout(Duration::from_secs(5), sending)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((text.as_str(), is_error), (UNCONFIRMED, false));
        assert!(!text.contains("did not take"), "{text}");
        assert!(link.try_recv().is_err(), "no transfer is sent again");
    }
}
