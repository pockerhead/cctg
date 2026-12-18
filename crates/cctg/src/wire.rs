//! Transport contracts between the hub and its per-session companions.
//!
//! Agent link: a persistent TCP connection carrying one JSON object per line.
//! Every line has `"v"` (the protocol version) and `"type"`. The agent sends
//! `hello` with the shared secret, then `register`; the hub answers
//! `registered` or `rejected` and closes. Only the agent reconnects.
//! Codex explicitly negotiates its own session with `register_codex`. An
//! older hub rejects this handshake without binding a Claude session. Only
//! a successful Codex registration enables `codex` events on that link.
//!
//! Hook ingress: one HTTP POST of a [`HookPost`] per hook invocation to
//! [`HOOK_PATH`], secret in `Authorization: Bearer`. The hook mints the
//! [`EventId`] once and sends the same one again only when it re-sends the
//! same POST; the hub drops repeats by it.
//!
//! A new optional field (`#[serde(default)]`) keeps [`VERSION`]; so does a new
//! message type that a peer sends only after the other side announced it in
//! such a field (`permission_ack`, see [`Register::verdict_ack`];
//! `transcript_read`, see [`Register::transcript_reads`]; `console_key`,
//! see [`Register::console_keys`]; `console_command`, see
//! [`Register::console_commands`]; `update` and `released`, see
//! [`Client::self_update`]; `codex_update` and its result, see
//! [`Client::codex_updates`]; `file_start` and the hub's `file_chunk`, see
//! [`Register::files`]; `file_offer` and the agent's `file_chunk`, see
//! [`HubMsg::Registered`]; `session_read` and `session_answer`, see
//! [`Register::session_reads`], whose `items` ask an older agent answers
//! `unsupported`; `ping` either way, see
//! [`Register::heartbeat`]; `bound` and `status_line`, see
//! [`Register::status_lines`]). Any other
//! new message type or a changed meaning bumps it. Errors never carry the
//! offending input: a line can contain the secret.

use std::collections::BTreeMap;
use std::collections::hash_map::RandomState;
use std::fmt;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::Instant;

pub const VERSION: u32 = 1;
/// Longest accepted agent-link line, newline included.
pub const MAX_LINE: usize = 1 << 20;
/// Upper bound for an optional transcript / Stop correlation key.
pub const MAX_PROMPT_ID: usize = 256;
/// Maximum number and lifetime of turn events offered for recovery by
/// the device. Both ends use these bounds when an adapter is replaced.
pub const MAX_REPLAY_TURNS: usize = 8;
pub const TURN_REPLAY_WINDOW: Duration = Duration::from_secs(5 * 60);
/// Longest accepted hook POST body.
pub const MAX_HOOK_BODY: usize = 1 << 20;
pub const HOOK_PATH: &str = "/v1/hook";
/// `cctg doctor` (TASK-031): an empty `POST` that only checks the secret;
/// `204` with it, `401` without, `404` from a hub older than this path.
pub const PING_PATH: &str = "/v1/ping";
pub const MIN_SECRET_LEN: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum WireError {
    #[error("line longer than {MAX_LINE} bytes")]
    TooLong,
    #[error("message is not valid for its type")]
    Malformed,
    #[error("unsupported or missing protocol version")]
    Version,
    #[error("unknown message type")]
    UnknownKind,
    #[error("connection closed")]
    Closed,
    #[error("connection error: {0:?}")]
    Io(std::io::ErrorKind),
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum SecretError {
    #[error("the shared secret must be at least {MIN_SECRET_LEN} characters")]
    TooShort,
    #[error("the shared secret may contain only visible ASCII characters (no spaces)")]
    Charset,
}

/// The hub shared secret. `Debug` never prints it; comparison is constant-time.
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    /// Trims surrounding whitespace. The value goes into an HTTP header, so it
    /// is limited to visible ASCII.
    pub fn parse(value: &str) -> Result<Self, SecretError> {
        let value = value.trim();
        if !value.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(SecretError::Charset);
        }
        if value.len() < MIN_SECRET_LEN {
            return Err(SecretError::TooShort);
        }
        Ok(Self(value.to_owned()))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn matches(&self, candidate: &[u8]) -> bool {
        constant_time_eq(self.0.as_bytes(), candidate)
    }
}

impl PartialEq for Secret {
    fn eq(&self, other: &Self) -> bool {
        self.matches(other.0.as_bytes())
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// Leaks only whether the lengths differ, never where the bytes differ.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    bool::from(a.ct_eq(b))
}

/// Message types a decoder accepts; keeps unknown types apart from bad fields.
pub trait Kinds {
    const KINDS: &'static [&'static str];
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Register {
    /// `CLAUDE_CODE_SESSION_ID` of the Claude Code process that spawned the agent.
    pub session_id: String,
    pub host: String,
    pub cwd: String,
    /// The Claude Code process that spawned the agent. `CLAUDE_CODE_SESSION_ID`
    /// goes stale after `/clear` (the server is not restarted, TASK-013); the
    /// hub follows the process through its `pids` map instead.
    #[serde(default)]
    pub claude_pid: Option<u32>,
    /// The agent answers a `permission_verdict` that carries a `verdict_id`
    /// with `permission_ack`. Agents built before TASK-014 leave it out: the
    /// hub then takes a verdict handed to their link as delivered.
    #[serde(default)]
    pub verdict_ack: bool,
    /// Request a connection-bound reservation before sending reply text.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reply_permits: bool,
    /// The agent answers `transcript_read` with `transcript_chunk` (TASK-016).
    /// Agents built before leave it out and are never asked.
    #[serde(default)]
    pub transcript_reads: bool,
    /// The agent can press a key in the console of its Claude Code process
    /// and answers `console_key` with `console_key_written` (TASK-029). Only
    /// Windows agents that know their claude pid announce it.
    #[serde(default)]
    pub console_keys: bool,
    /// The agent can type one line into the input box of its Claude Code
    /// console and answers `console_command` with `console_command_typed`
    /// (TASK-043). Only Windows agents that know their claude pid announce it.
    #[serde(default)]
    pub console_commands: bool,
    /// The longest `console_command` line the agent types, in characters
    /// ([`crate::keys::MAX_LINE_CHARS`], TASK-084). Agents built before
    /// leave it out (0): they type at most 200 and answer a longer line as
    /// failed without typing it, so the hub refuses such a line itself.
    #[serde(default)]
    pub console_line_chars: usize,
    /// Which cctg build the agent runs and what it can do about a newer one
    /// (TASK-040). Agents built before leave it out: the hub shows them as
    /// outdated and never sends them `update`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<Client>,
    /// The agent takes files from the topic: `file_start` and `file_chunk`
    /// (TASK-032). Agents built before leave it out and get a notice in the
    /// topic instead of a file.
    #[serde(default)]
    pub files: bool,
    /// The agent takes a frontend's file (up to `files::MAX_FRONT_FILE`)
    /// and answers its transfer with `front_file_done` (TASK-112). Agents
    /// built before leave it out: the hub refuses a client's file for
    /// their sessions instead of losing it.
    #[serde(default)]
    pub front_files: bool,
    /// The agent reads its session's files for the hub: it answers
    /// `session_read` with `session_answer`s (TASK-034). Agents built before
    /// leave it out; the hub then shows no `/brief`, no ai-title and builds
    /// subagent blocks from the hooks alone.
    #[serde(default)]
    pub session_reads: bool,
    /// The agent sends `ping` when it wrote nothing for a while and drops
    /// a link that brought nothing for longer ([`Heartbeat`], TASK-049);
    /// the hub does the same once both announced it. Agents built before
    /// leave it out and get no pings.
    #[serde(default)]
    pub heartbeat: bool,
    /// The agent passes its session's status line numbers on (TASK-058):
    /// the hub tells it which session it is bound to with `bound` (again
    /// after `/clear`), and only then does it send `status_line` for that
    /// session. Agents built before leave it out and get no `bound`.
    #[serde(default)]
    pub status_lines: bool,
    /// The agent tells a message of the owner's private chat from one of the
    /// group in its session's transcript (`place` of the `<channel>` tag,
    /// [`StreamItem::Channel::private`], TASK-061) and says so (TASK-063).
    /// Agents built before leave it out: they still get private messages
    /// (v0.1.13+ read `place`), but the hub keeps no ✍ receipts for them.
    #[serde(default)]
    pub private_place: bool,
    /// The enrolled device whose secret the agent's link came in with
    /// (TASK-045); set by the hub, never on the wire (TASK-063: the owner of
    /// the device).
    #[serde(skip)]
    pub enrolled: Option<String>,
    /// The agent's sandbox state at registration (TASK-090). Present: the
    /// agent answers `sandbox_set` and takes `update.sandbox_folder`.
    /// Agents built before leave it out; the hub then never sends them either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxState>,
}

/// Sandbox mode of an agent's session folder (TASK-090).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxState {
    /// claude runs with a sandbox profile (env `CCTG_SANDBOX`).
    pub active: bool,
    /// A mark covers the session folder (a damaged marks file: true).
    pub wanted: bool,
    /// The covering mark is a folder above, not the folder itself.
    #[serde(default)]
    pub inherited: bool,
}

/// What became of a `sandbox_set` (TASK-090).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxOutcome {
    /// The folder's mark is now as asked (also when it already was).
    Done,
    /// A mark of a folder above covers it; the folder has none of its own.
    Inherited,
    /// The device or the folder does not allow it.
    Refused,
    /// Another switch or the agent's leave is running.
    Busy,
    /// Anything else.
    Failed,
    /// An outcome of a newer agent.
    #[serde(other)]
    Other,
}

/// The agent's build and update abilities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Client {
    /// `CARGO_PKG_VERSION` of the agent.
    pub version: String,
    /// The agent's build ([`crate::client`]): the commit it was built from,
    /// or with local changes or without git the sha256 of its executable
    /// (TASK-035; before, always that sha256). The hub compares it with its
    /// own, never parses it.
    pub build: String,
    /// The agent runs under the `cctg agent` shim: it answers `update` with
    /// `update_answer` and can hand over to a newer binary without Claude
    /// Code noticing.
    #[serde(default)]
    pub self_update: bool,
    /// Separate, non-restarting installs. A Codex adapter never speaks the
    /// Claude shim's update/released handover, even with an older hub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_updates: Option<Box<CodexVersions>>,
    /// The bridge handles /permissions itself, without typing the command.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub permission_modes: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionRequest {
    pub request_id: String,
    pub tool_name: String,
    pub description: String,
    pub input_preview: String,
}

/// The native UUID stays usable as a /brief prefix. The namespace keeps a
/// Claude hook or a PID-based rebind from claiming the same conversation.
pub fn codex_thread(session: &str) -> Option<&str> {
    let id = session.strip_suffix("-codex")?;
    is_thread_id(id).then_some(id)
}

pub fn is_thread_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit() && !b.is_ascii_uppercase()
            }
        })
}

/// The adapter takes the same hub release as Claude. The native CLI
/// needs its own explicit npm check and a matching offer on this link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexUpdate {
    Adapter { release: String, build: String },
    CheckCli,
    Cli { offer: u64 },
}

/// Only recognized installations advertise a running version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexVersions {
    pub adapter: Option<String>,
    pub cli: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallState {
    Current,
    Unmanaged,
    Available(String),
    Installed(String),
    Changed,
    Busy,
    Checksum,
    RollbackFailed,
    #[serde(other)]
    Failed,
}

/// Exact native file request label on the v1 link, including older adapters.
pub const CODEX_FILE_TOOL: &str = "Codex · отправка файлов в тему";

/// The hub always takes the session, host and device from the link itself.
/// Lifecycle, stream cursors and native runtime state belong to that link.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CodexEvent {
    UpdateResult {
        request_id: u64,
        state: InstallState,
    },
    /// The native thread consumed a userMessage. A local message has no
    /// Telegram receipt. A remote one must match a prior hub delivery.
    Input {
        turn: String,
        receipt: Option<StreamItem>,
    },
    Activity {
        event: HookEvent,
    },
    Title {
        title: String,
    },
    Preview {
        text: String,
    },
    Permission {
        id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_thread: Option<String>,
        tool: String,
        description: String,
        preview: String,
    },
    Questions {
        id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_thread: Option<String>,
        questions: Vec<AskedQuestion>,
    },
    Resolved {
        id: u64,
    },
    Shells {
        tasks: Vec<BackgroundTask>,
    },
    /// Active child ids at link recovery. Missing children finished offline.
    Agents {
        active: Vec<String>,
    },
    Closed,
}

/// Agent to hub.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentMsg {
    Hello {
        secret: Secret,
    },
    Register(Register),
    /// A native app-server attachment. The instance survives link retries,
    /// but a new adapter starts a new live cursor.
    RegisterCodex {
        register: Register,
        instance: u64,
        /// Undelivered Stops already held by this device when the new
        /// adapter started. Never includes their text or a Telegram id.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        replay: Vec<EventId>,
    },
    Codex {
        event: Box<CodexEvent>,
    },
    /// Text from the channel `reply` tool, for the session's topic.
    Reply {
        text: String,
    },
    ReserveReply {
        link: u64,
        id: u64,
        bytes: usize,
    },
    SubmitReply {
        link: u64,
        id: u64,
        permit: u64,
        text: String,
    },
    PermissionRequest(PermissionRequest),
    /// The agent queued the verdict `verdict_id` for Claude Code. Sent only
    /// to a hub that put the id into the verdict.
    PermissionAck {
        verdict_id: u64,
    },
    /// The answer to one `transcript_read`: the stream events of the complete
    /// lines in `from..to`. `missing`: the file is not there (yet). `more`:
    /// the file has complete lines past `to` that did not fit. `reset`: the
    /// file no longer continues at `from` (it is shorter, or `from` is not
    /// the end of a line): a new file, to be read from its start.
    TranscriptChunk {
        session_id: String,
        from: u64,
        to: u64,
        #[serde(default)]
        lines: Vec<StreamLine>,
        #[serde(default)]
        missing: bool,
        #[serde(default)]
        more: bool,
        #[serde(default)]
        reset: bool,
    },
    /// The answer to one `console_key`: whether the key events were written
    /// into the console input of the agent's Claude Code process. Written
    /// is not handled: Claude Code may not have read the key yet, and Esc
    /// does not always end a turn (it answers an open dialog).
    ConsoleKeyWritten {
        key_id: u64,
        written: bool,
    },
    /// The answer to one `console_command`: what became of the line.
    /// `panel`: the text of the panel the command opened (`/cost`,
    /// `/usage`), which the agent closed again with Esc.
    ConsoleCommandTyped {
        command_id: u64,
        outcome: CommandOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        panel: Option<String>,
    },
    /// The receipt of a `file_start` with `front` (TASK-112): the file was
    /// saved (`saved`) or could not be; sent only by an agent that
    /// registered with `front_files`, only for a frontend's transfer.
    FrontFileDone {
        transfer_id: u64,
        saved: bool,
    },
    /// A frontend's file of `transfer_id` is saved and its publish waits
    /// for the hub's grant (TASK-112): sent only to a hub whose `registered`
    /// said `file_grant`, in place of the immediate `front_file_done`. The
    /// hub answers `front_file_publish` when the transfer's binding is
    /// still current as it processes this; otherwise nothing comes and the
    /// agent's bounded wait ends unpublished.
    FrontFileReady {
        transfer_id: u64,
    },
    /// The answer to one `update`. For `reloading` and `restarting` the
    /// agent leaves: the hub stops handing it messages and answers
    /// `released` behind everything already queued for it.
    UpdateAnswer {
        update_id: u64,
        outcome: UpdateOutcome,
    },
    /// The `send_file` tool (TASK-032) wants to send `size` bytes named
    /// `name` to the session's topic. Sent only to a hub whose `registered`
    /// said `files`. The hub answers `file_answer`: `accepted` asks for the
    /// bytes as `file_chunk`s, anything else ends the transfer.
    FileOffer {
        transfer_id: u64,
        name: String,
        size: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        caption: Option<String>,
        /// Several files as one album (TASK-059), sent only to a hub whose
        /// `registered` said `albums`: their bytes follow one another in
        /// this order, `size` is their sum and `name` the first one's.
        /// Empty for one file.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        parts: Vec<FilePart>,
        /// The agent reads structured receipts (TASK-128): `file_answer`
        /// lines carry a [`FileReceipt`], with `other` as progress. Off by
        /// default and skipped when off, so old peers see the same bytes.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        report: bool,
    },
    /// Bytes of an accepted offer ([`FileChunk`]).
    FileChunk(FileChunk),
    /// One answer to the `session_read` with the same `read_id`. A `text`
    /// comes in pieces, in order, until one without `more`; every other
    /// answer comes alone.
    SessionAnswer {
        read_id: u64,
        answer: SessionAnswer,
    },
    /// Only that the link lives ([`Heartbeat`]); sent only to a hub whose
    /// `registered` said `heartbeat`. Never answered.
    Ping,
    /// Correlated shell task and tool ids from this session's local transcript.
    /// Only after a matching `bound` opted in. Absence is never a completion.
    ShellState {
        session_id: String,
        at_ms: u64,
        live: Vec<(String, String)>,
        finished: Vec<(String, String)>,
    },
    /// The numbers of `cctg statusline` for `session_id`, the session of
    /// the last `bound` on this connection (TASK-058); the hub takes them
    /// as that session's `status_line` hook event. Sent only after `bound`.
    StatusLine {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        five_hour: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seven_day: Option<u32>,
        /// `seven_day` holds another window than 7 days (TASK-110).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seven_day_window: Option<SecondWindow>,
        /// The numbers came from the usage cache (TASK-110); `true` while
        /// the cache is stale.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limits_stale: Option<bool>,
    },
    /// The answer to one `sandbox_set` (TASK-090).
    SandboxAnswer {
        request_id: u64,
        outcome: SandboxOutcome,
        /// `Refused`: the device's reason (`preflight::Refusal` text, names
        /// no path).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// The agent's state after the switch.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<SandboxState>,
        /// The switched folder as the device spells it (`Worker.folder`), for
        /// `update.sandbox_folder`. Never logged, never sent to Telegram.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folder: Option<String>,
        /// cctg can restart this session itself (`cctg run`, a shim).
        #[serde(default)]
        restart: bool,
    },
}

/// What the hub asks the agent to read of its session (TASK-034).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionAsk {
    /// `/brief` or `/full`: the last `prompts` prompts of the transcript,
    /// rendered; answered with `text` pieces.
    Render { view: TranscriptView, prompts: u32 },
    /// The first ai-title after byte `from`; answered with `title`.
    Title { from: u64 },
    /// The `Agent` calls and the agent ids of their results after byte
    /// `from`; answered with `calls`.
    Calls { from: u64 },
    /// The finished block text of subagent `agent_id` of this session;
    /// `path` is its `agent-<id>.jsonl`. Answered with `text` pieces.
    Subagent {
        agent_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        /// The running block's header, kept when the meta has none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        header: Option<String>,
        /// `SubagentStop.last_assistant_message` (the hook caps it).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last: Option<String>,
    },
    /// Not a read: the group topic history `text` of a shared slot, to be
    /// compressed to about `limit` characters by an isolated helper claude
    /// on the device (TASK-077). Answered with `text` pieces, or
    /// `unreadable` when that failed; an agent before it answers
    /// `unsupported`, and the hub cuts the history itself.
    Compress { text: String, limit: u32 },
    /// The items of the transcript from byte `from`, one forward page;
    /// answered with one `items`. An agent before TASK-100 answers
    /// `unsupported`.
    Items { from: u64 },
    /// A page of items (TASK-102): backwards, or of subagent `agent_id`.
    /// Answered with one `items`; an agent before TASK-102 answers
    /// `unsupported`.
    ItemsAt {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_id: Option<String>,
        at: transcript::PageAt,
    },
    /// An ask of a newer hub.
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptView {
    Brief,
    Full,
}

/// The agent's answer to a `session_read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionAnswer {
    /// A piece of a rendered text; `more`: another piece follows.
    Text {
        text: String,
        #[serde(default)]
        more: bool,
    },
    /// `scanned`: the end of the complete lines looked at (the next ask
    /// starts there).
    Title {
        #[serde(default)]
        title: Option<String>,
        scanned: u64,
    },
    /// `offset`: the end of the complete lines looked at; `more`: lines
    /// past it did not fit.
    Calls {
        offset: u64,
        #[serde(default)]
        calls: Vec<SpawnCall>,
        #[serde(default)]
        links: Vec<SpawnLink>,
        #[serde(default)]
        more: bool,
    },
    /// No such file of this session in the agent's own project folder (not
    /// written yet, or that folder not found yet).
    Missing,
    /// The agent serves nothing: it has no session id or no Claude Code
    /// config folder to find its own project folder in (TASK-034 decision 12).
    Refused,
    /// The file is there but could not be read.
    Unreadable,
    /// Larger than the agent reads or sends.
    TooLarge,
    /// An ask this agent does not know.
    Unsupported,
    /// One page of items (TASK-100).
    Items(transcript::ItemPage),
    /// An answer of a newer agent.
    #[serde(other)]
    Other,
}

/// An `Agent` call of the parent transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnCall {
    /// The tool use id.
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// The result of an `Agent` call that named the subagent it launched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnLink {
    pub agent_id: String,
    pub tool_use_id: String,
}

/// One piece of a file transfer on the agent link, either way: the bytes
/// from `offset` on, standard base64. The pieces of a transfer come in
/// order, each right after the last; the transfer is complete when they
/// reach its size, and broken by anything else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChunk {
    pub transfer_id: u64,
    pub offset: u64,
    pub data: String,
}

/// Most files of one album (`sendMediaGroup` takes 2-10 items).
pub const MAX_ALBUM: usize = 10;

/// One file of an album offer ([`AgentMsg::FileOffer`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilePart {
    pub name: String,
    pub size: u64,
}

/// A structured answer of the hub about a `file_offer` (TASK-128).
///
/// One entry per offered part, in the offer's order. True bits are independent:
/// a part may have a confirmed copy and an unconfirmed one (a refused mirror,
/// for one). No destination, route, count or Bot API reason is ever included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileReceipt {
    /// No further receipt for this transfer will follow.
    #[serde(rename = "final")]
    pub is_final: bool,
    pub parts: Vec<FilePartReceipt>,
}

/// What is known about one original part of a `file_offer` (TASK-128).
/// Every bit is false only if the hub knows nothing at all, which it never
/// sends: a part with no known refusal or confirmation has `unknown` set.
/// Independent storage state of one offered part (TASK-128).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStorageState {
    Pending,
    Available,
    Unavailable,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct FilePartReceipt {
    /// Telegram took at least one copy of this part.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub confirmed: bool,
    /// Telegram explicitly refused at least one copy of this part.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rejected: bool,
    /// At least one copy still waits for Telegram (including a 429 pause).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
    /// At least one copy ended without a definite answer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unknown: bool,
    /// The hub's temporary attachment store state of this part (TASK-128).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored: Option<FileStorageState>,
}

/// What a Telegram message carried, as the agent names the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    Photo,
    Document,
    Video,
    Voice,
    Audio,
    Animation,
    /// A kind of a newer hub.
    #[serde(other)]
    Other,
}

impl FileKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Photo => "photo",
            Self::Document => "document",
            Self::Video => "video",
            Self::Voice => "voice",
            Self::Audio => "audio",
            Self::Animation => "animation",
            Self::Other => "file",
        }
    }
}

/// The hub's answer to a `file_offer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileOutcome {
    /// Send the bytes.
    Accepted,
    /// Telegram took the file.
    Sent,
    /// The session is not the live one of a slot with a topic.
    NoTopic,
    /// Too much waits for Telegram; nothing was taken.
    Busy,
    /// Telegram refused the file, or the transfer broke.
    Failed,
    /// An outcome of a newer hub.
    #[serde(other)]
    Other,
}

/// What an agent does about an `update`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateOutcome {
    /// A newer binary is on disk: the agent hands over to it; Claude Code
    /// keeps running.
    Reloading,
    /// Claude must restart to load changed settings or a newer shim: the
    /// agent asked `cctg run` for it and types `/exit`.
    Restarting,
    /// A restart is needed but claude does not run under `cctg run`.
    NeedsManualRestart,
    /// The terminal input holds unsent text; `/exit` was not sent.
    DraftInInput,
    /// A restart is needed, but Claude Code's agent view is open or a
    /// background agent runs ([`crate::keys::agents_block`]): `/exit` was
    /// not sent and the agent stays; the hub asks again later (TASK-047).
    /// Hubs before it read [`Self::Other`], a failure.
    AgentsRunning,
    /// Already up to date: no newer binary, no restart needed.
    UpToDate,
    /// The hub's release could not be downloaded or put in place (network,
    /// timeout, a write); the old binary stays (TASK-050). Hubs before it
    /// read [`Self::Other`], a failure; so do the next two.
    DownloadFailed,
    /// The downloaded binary does not match the release's `SHA256SUMS`;
    /// nothing was put in place.
    ChecksumMismatch,
    /// The release has no binary for the agent's platform (no such file,
    /// no `SHA256SUMS` line, or a platform without release builds).
    NoReleaseBuild,
    /// Something failed; nothing changed.
    Failed,
    /// An outcome of a newer agent.
    #[serde(other)]
    Other,
}

/// What an agent did with a `console_command`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandOutcome {
    /// The line and Enter went into the console input: the box showed
    /// exactly the line. Not that Claude Code ran it.
    Sent,
    /// The input box held a draft: the typed line was erased, nothing sent.
    Draft,
    /// Claude Code's agent view is open or a background agent runs: nothing
    /// typed (TASK-047). Hubs before it read [`Self::Other`], a failure.
    AgentsRunning,
    /// The session folder is in sandbox mode: `!` lines and commands that
    /// widen its boundary are not typed (TASK-087). Hubs before it read
    /// [`Self::Other`] and answer as for a failure.
    Refused,
    /// Not typed, or typed and erased again for another reason.
    Failed,
    /// An outcome of a newer agent.
    #[serde(other)]
    Other,
}

/// A key the agent presses in its Claude Code console.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsoleKey {
    /// Esc: stops the running turn.
    Interrupt,
}

/// The stream events of one transcript line that ends at byte `end`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamLine {
    pub end: u64,
    pub items: Vec<StreamItem>,
}

/// [`transcript::StreamEvent`] on the wire.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StreamItem {
    Prompt {
        text: String,
    },
    Channel {
        message_id: i64,
        /// Its tag says `place="private"` (TASK-061); absent for the group,
        /// so a group record reads as before.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        private: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_id: Option<i64>,
    },
    Note {
        text: String,
    },
    /// The assistant's visible thinking, already cut short by the agent.
    Thinking {
        text: String,
    },
    Call {
        id: String,
        line: String,
    },
    Result {
        id: String,
        #[serde(default)]
        error: Option<String>,
    },
    /// The assistant text that ends a turn; its text comes from `Stop`.
    TurnEnd,
    /// A kind from a newer agent; skipped.
    #[serde(other)]
    Other,
}

impl Kinds for AgentMsg {
    const KINDS: &'static [&'static str] = &[
        "hello",
        "register",
        "register_codex",
        "codex",
        "reply",
        "reserve_reply",
        "submit_reply",
        "permission_request",
        "permission_ack",
        "transcript_chunk",
        "console_key_written",
        "console_command_typed",
        "update_answer",
        "file_offer",
        "file_chunk",
        "front_file_done",
        "front_file_ready",
        "session_answer",
        "ping",
        "status_line",
        "shell_state",
        "sandbox_answer",
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rejection {
    Auth,
    Version,
    Protocol,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Behavior {
    Allow,
    Deny,
}

/// Commands that submit user input to a native Codex turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexAction {
    Steer,
    Queue,
    Review,
}

/// Hub to agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HubMsg {
    /// `files`: the hub takes `file_offer` (TASK-032). Hubs built before
    /// leave it out.
    Registered {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        files: bool,
        /// The hub takes album offers (`file_offer` with `parts`, TASK-059).
        /// Hubs built before leave it out: the agent then offers the files
        /// one by one.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        albums: bool,
        /// The hub keeps the [`Heartbeat`] with an agent that announced
        /// [`Register::heartbeat`] (TASK-049). Hubs built before leave it
        /// out: the agent then sends no pings and waits for the hub as long
        /// as the connection stays open.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        heartbeat: bool,
        /// The hub answers a `front_file_ready` with `front_file_publish`
        /// when the transfer's binding is still current (TASK-112): a saved
        /// frontend file is published only on that grant. Hubs built before
        /// leave it out: the agent publishes on its own authority, gated by
        /// its local cancel knowledge alone.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        file_grant: bool,
        /// Fresh on every connection. Only present after bilateral opt-in.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_permits: Option<u64>,
    },
    ReplyPermit {
        id: u64,
        permit: u64,
    },
    /// Accepted by the hub, not necessarily delivered to Telegram.
    ReplyResult {
        id: u64,
        accepted: bool,
    },
    Rejected {
        reason: Rejection,
    },
    /// Explicit slash prompts need the same provenance as
    /// regular inputs. Frontend submissions carry no Telegram metadata.
    CodexInput {
        command_id: u64,
        action: CodexAction,
        content: String,
        meta: BTreeMap<String, String>,
    },
    /// Only after Client::codex_updates. Does not end or rebind the session.
    CodexUpdate {
        request_id: u64,
        action: CodexUpdate,
    },
    /// A one-shot answer on the same Codex connection that asked. Both
    /// absent means no remote decision, never permission to proceed.
    CodexDecision {
        id: u64,
        behavior: Option<Behavior>,
        answers: Option<Vec<Answered>>,
    },
    /// A Telegram message for `notifications/claude/channel`.
    Inbound {
        content: String,
        #[serde(default)]
        meta: BTreeMap<String, String>,
    },
    PermissionVerdict {
        request_id: String,
        behavior: Behavior,
        /// Set only for an agent that registered with `verdict_ack`; the same
        /// id comes again when the hub re-sends the same answer.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verdict_id: Option<u64>,
    },
    /// Sent only to an agent that registered with `transcript_reads`: read
    /// the complete lines of the transcript of `session_id` from byte `from`
    /// (`None`: from the end of its last complete line) and answer with one
    /// `transcript_chunk`. `path` is the hook's `transcript_path`, still sent
    /// for agents before TASK-034; a newer agent never opens it and reads
    /// `<own project folder>/<session_id>.jsonl`.
    TranscriptRead {
        session_id: String,
        path: String,
        #[serde(default)]
        from: Option<u64>,
    },
    /// Sent only to an agent that registered with `console_keys`: press
    /// `key` in the console of its Claude Code process and answer with one
    /// `console_key_written` carrying the same `key_id`.
    ConsoleKey {
        key_id: u64,
        key: ConsoleKey,
    },
    /// Sent only to an agent that registered with `console_commands`: type
    /// `text` (one line, a `!` bash command or a slash command) into the
    /// input box of its Claude Code console, as a user at the terminal
    /// would, and answer with one `console_command_typed` carrying the same
    /// `command_id`.
    ConsoleCommand {
        command_id: u64,
        text: String,
    },
    /// Sent only to an agent whose [`Client::self_update`] is set, on the
    /// user's "Обновить": take a newer binary, or restart claude when
    /// needed; answered with one `update_answer`. `release`: the hub's
    /// release tag, sent only to an outdated agent by a hub built for a
    /// release (TASK-050): the agent first puts that release's binary for
    /// its platform in place of its file when the file is another one.
    /// Agents before it ignore the field.
    Update {
        update_id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        release: Option<String>,
        /// TASK-090: a restart for the sandbox mode only. The agent restarts
        /// claude when its session folder is inside this folder and its mode
        /// differs from the folder's mark; otherwise it answers `up_to_date`.
        /// Never a download, never a reload. Sent only to agents with
        /// `Register.sandbox`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sandbox_folder: Option<String>,
    },
    /// The answer to a leaving `update_answer`, queued behind every message
    /// handed to the agent before it: after it nothing more comes.
    /// `session_id`: the session the hub had bound the agent to (after
    /// `/clear` not the agent's env id), for `claude --resume`.
    Released {
        update_id: u64,
        session_id: String,
    },
    /// Sent only to an agent that registered with `files`: a file from the
    /// topic follows as `file_chunk`s of `size` bytes in all. Once they are
    /// all there the agent saves it as `name` and hands Claude Code
    /// `content` and `meta` like an `inbound`, with where the file is.
    FileStart {
        transfer_id: u64,
        name: String,
        size: u64,
        kind: FileKind,
        #[serde(default)]
        content: String,
        #[serde(default)]
        meta: BTreeMap<String, String>,
        /// The file came from a frontend (TASK-112): the agent answers the
        /// finished transfer with `front_file_done` and takes sizes up to
        /// `files::MAX_FRONT_FILE`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        front: bool,
    },
    /// Bytes of the file of a `file_start` ([`FileChunk`]).
    FileChunk(FileChunk),
    /// Sent only to an agent that registered with `front_files`: the
    /// frontend file of `transfer_id` is cancelled — its session generation
    /// ended while the transfer was on the way (a `/clear`, TASK-112).
    /// Frames of it still coming are dropped and a finished one is not
    /// published to Claude.
    FileCancel {
        transfer_id: u64,
    },
    /// The publish grant of a `front_file_ready` (TASK-112): the transfer's
    /// binding was still current — same link, no cancel, not expired — when
    /// the hub processed the ready. The agent now publishes the file: the
    /// `front_file_done` receipt, then Claude's note. Sent only to an agent
    /// that asked with `front_file_ready`.
    FrontFilePublish {
        transfer_id: u64,
    },
    /// The answer to a `file_offer`; `accepted` comes first, then `sent`
    /// or `failed` once Telegram answered.
    FileAnswer {
        transfer_id: u64,
        outcome: FileOutcome,
        /// The last answer to an album offer: per file, in the offer's
        /// order, `sent` or `failed`; `outcome` is then `sent` when any
        /// went. Empty otherwise.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        parts: Vec<FileOutcome>,
        /// Structured per-part state, sent only to an agent that offered
        /// with `report` (TASK-128). Absent for legacy peers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        receipt: Option<FileReceipt>,
    },
    /// Sent only to an agent that registered with `session_reads`: read the
    /// files of session `session_id` for `ask` and answer with
    /// `session_answer`s carrying the same `read_id`. The agent builds the
    /// paths itself under its own project folder (the session's transcript,
    /// its `subagents/` files for a subagent ask); a `path` an earlier hub
    /// sends is ignored.
    SessionRead {
        read_id: u64,
        session_id: String,
        ask: SessionAsk,
    },
    /// Only that the link lives ([`Heartbeat`]); sent only to an agent that
    /// registered with `heartbeat`. Never answered.
    Ping,
    /// Sent only to an agent that registered with `status_lines`, after its
    /// registration and whenever the hub moves it to another session
    /// (`/clear`): the session it is bound to now (TASK-058).
    Bound {
        session_id: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        watch_shells: bool,
    },
    /// Sent only to an agent whose `Register.sandbox` is present: mark
    /// (`on`) or unmark its session folder for the sandbox (TASK-090);
    /// answered by one `sandbox_answer` with the same `request_id`.
    SandboxSet {
        request_id: u64,
        on: bool,
    },
}

impl Kinds for HubMsg {
    const KINDS: &'static [&'static str] = &[
        "registered",
        "reply_permit",
        "reply_result",
        "rejected",
        "inbound",
        "permission_verdict",
        "codex_input",
        "codex_decision",
        "codex_update",
        "transcript_read",
        "console_key",
        "console_command",
        "update",
        "released",
        "file_start",
        "file_chunk",
        "file_cancel",
        "front_file_publish",
        "file_answer",
        "session_read",
        "ping",
        "bound",
        "sandbox_set",
    ];
}

/// Idle ping and dead-peer timeout of the agent link (TASK-049). A half-open
/// connection (a NAT or tunnel on the way forgot it) never reports an
/// error: only the silence of the peer shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Heartbeat {
    /// A side that wrote nothing for this long sends `ping`.
    pub interval: Duration,
    /// A side that read nothing for this long drops the link.
    pub timeout: Duration,
}

pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
pub const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(90);

impl Default for Heartbeat {
    fn default() -> Self {
        Self {
            interval: HEARTBEAT_INTERVAL,
            timeout: HEARTBEAT_TIMEOUT,
        }
    }
}

/// What a link's [`Liveness`] asks for next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Beat {
    /// Nothing written for the interval: send `ping`.
    Ping,
    /// Nothing read for the timeout: the peer is gone.
    Dead,
}

/// When one end of a link last read and wrote; off without a heartbeat.
#[derive(Debug, Clone, Copy)]
pub struct Liveness {
    heartbeat: Option<Heartbeat>,
    heard: Instant,
    said: Instant,
}

impl Liveness {
    pub fn new(heartbeat: Option<Heartbeat>) -> Self {
        let now = Instant::now();
        Self {
            heartbeat,
            heard: now,
            said: now,
        }
    }

    /// A line came from the peer.
    pub fn heard(&mut self) {
        self.heard = Instant::now();
    }

    /// A line went to the peer.
    pub fn said(&mut self) {
        self.said = Instant::now();
    }

    /// The next beat and when it is due; `None` without a heartbeat.
    pub fn next(&self) -> Option<(Instant, Beat)> {
        let heartbeat = self.heartbeat?;
        let dead = self.heard + heartbeat.timeout;
        let ping = self.said + heartbeat.interval;
        Some(if dead <= ping {
            (dead, Beat::Dead)
        } else {
            (ping, Beat::Ping)
        })
    }
}

/// Waits for `next` ([`Liveness::next`]); never ends for `None`. Takes the
/// value, not the [`Liveness`], so a `select!` branch borrows nothing.
pub async fn beat(next: Option<(Instant, Beat)>) -> Beat {
    match next {
        Some((at, beat)) => {
            tokio::time::sleep_until(at).await;
            beat
        }
        None => std::future::pending().await,
    }
}

/// One agent-link line: the message plus `"v"`, newline-terminated.
pub fn encode<T: Serialize>(msg: &T) -> Vec<u8> {
    #[derive(Serialize)]
    struct Framed<'a, T> {
        v: u32,
        #[serde(flatten)]
        msg: &'a T,
    }
    let mut line = serde_json::to_vec(&Framed { v: VERSION, msg })
        .expect("wire messages have string keys and always serialize");
    line.push(b'\n');
    line
}

/// Checks the version, then the type, then the fields.
pub fn decode<T: DeserializeOwned + Kinds>(line: &[u8]) -> Result<T, WireError> {
    let value: Value = serde_json::from_slice(line).map_err(|_| WireError::Malformed)?;
    check_version(&value)?;
    check_kind::<T>(value.get("type"))?;
    serde_json::from_value(value).map_err(|_| WireError::Malformed)
}

fn check_version(value: &Value) -> Result<(), WireError> {
    match value.get("v").and_then(Value::as_u64) {
        Some(v) if v == u64::from(VERSION) => Ok(()),
        _ => Err(WireError::Version),
    }
}

fn check_kind<T: Kinds>(kind: Option<&Value>) -> Result<(), WireError> {
    match kind.and_then(Value::as_str) {
        Some(kind) if T::KINDS.contains(&kind) => Ok(()),
        Some(_) => Err(WireError::UnknownKind),
        None => Err(WireError::Malformed),
    }
}

/// Resumes reading one line into `buf`. Reads at most [`MAX_LINE`] bytes, so
/// a peer that never sends a newline cannot grow `buf` further.
///
/// A cancelled call keeps any bytes already read. After `Ok(())`, the caller
/// must consume the complete line and clear `buf` before starting the next.
pub async fn read_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> Result<(), WireError> {
    read_line_max(reader, buf, MAX_LINE).await
}

/// [`read_line`] with the lower cap `max` (the hub's line before the secret
/// is checked).
pub async fn read_line_max<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max: usize,
) -> Result<(), WireError> {
    if buf.last() == Some(&b'\n') {
        return Ok(());
    }
    if buf.len() >= max {
        return Err(WireError::TooLong);
    }
    let remaining = max - buf.len();
    let read = (&mut *reader)
        .take(remaining as u64)
        .read_until(b'\n', buf)
        .await
        .map_err(|error| WireError::Io(error.kind()))?;
    match buf.last() {
        Some(b'\n') => Ok(()),
        _ if read >= remaining => Err(WireError::TooLong),
        _ => Err(WireError::Closed),
    }
}

pub async fn write_msg<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    msg: &T,
) -> Result<(), WireError> {
    let io = |error: std::io::Error| WireError::Io(error.kind());
    writer.write_all(&encode(msg)).await.map_err(io)?;
    writer.flush().await.map_err(io)
}

/// Per-invocation hook event key: 32 lowercase hex digits.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct EventId(String);

impl EventId {
    /// A fresh id. Unique, not secret: requests are authenticated separately.
    pub fn new() -> Self {
        Self(format!("{:016x}{:016x}", random_u64(), random_u64()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for EventId {
    fn default() -> Self {
        Self::new()
    }
}

impl TryFrom<String> for EventId {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let valid = value.len() == 32
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        if valid {
            Ok(Self(value))
        } else {
            Err("event_id must be 32 lowercase hex digits")
        }
    }
}

impl From<EventId> for String {
    fn from(id: EventId) -> Self {
        id.0
    }
}

/// 64 bits from a randomly keyed SipHash (the std `RandomState` keys come
/// from the OS generator) over a counter, the clock and the pid. No `rand`
/// crate: ids and jitter need uniqueness, not cryptographic strength.
pub(crate) fn random_u64() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    hasher.write_u128(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default(),
    );
    hasher.write_u32(std::process::id());
    hasher.finish()
}

/// Wall clock of the hook process, milliseconds since the Unix epoch: orders
/// hook events that race (the tool-status hook is asynchronous). Absent on
/// older hooks.
pub(crate) fn wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

/// Body of one hook POST. Paths are strings: they may come from another OS.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HookPost {
    pub v: u32,
    pub event_id: EventId,
    pub host: String,
    pub session_id: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub transcript_path: String,
    pub event: HookEvent,
    /// The hook's wall clock when it read the input; absent on older hooks.
    /// Compared only between events of one session (one device clock).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<u64>,
    /// Positive evidence from SessionStart that this run owns a terminal,
    /// even if another session's shell launched it. Absent on older hooks.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub attended: bool,
    /// Pids of the claude processes alive on `host` when the hook ran
    /// (`SessionStart`/`SessionEnd` only; see
    /// [`proctree::live_claude_pids`](crate::proctree::live_claude_pids)).
    /// The hub ends that host's sessions whose process is not listed. Never
    /// kept in the spool: a late list would end sessions started after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_claude_pids: Option<Vec<u32>>,
    /// `CARGO_PKG_VERSION` of the hook (TASK-040), for the hub log only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_version: Option<String>,
    /// The enrolled device whose secret the hook came with; `None` for the
    /// shared secret. Set by the hub, never on the wire (TASK-063: whose
    /// private chat a new slot shows in).
    #[serde(skip)]
    pub enrolled: Option<String>,
}

impl HookPost {
    /// Mints the event id; keep the value to re-send the same POST.
    pub fn new(
        host: String,
        session_id: String,
        cwd: String,
        transcript_path: String,
        event: HookEvent,
    ) -> Self {
        Self {
            v: VERSION,
            event_id: EventId::new(),
            host,
            session_id,
            cwd,
            transcript_path,
            event,
            at_ms: Some(wall_ms()),
            attended: false,
            live_claude_pids: None,
            client_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            enrolled: None,
        }
    }
}

/// What the number in `seven_day` of a status line is, when it is not
/// Anthropic's 7-day window (TASK-110).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecondWindow {
    /// Kimi's monthly limit (`mo` in the usage cache).
    Month,
}

/// Event-specific fields; `TASK-012` fills them from the hook stdin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HookEvent {
    SessionStart {
        #[serde(default)]
        source: Option<String>,
        /// `CLAUDE_PID` of the hook: the session's own claude process.
        #[serde(default)]
        claude_pid: Option<u32>,
        /// Next `claude` ancestor in the process tree, when there is one.
        #[serde(default)]
        parent_claude_pid: Option<u32>,
    },
    SessionEnd {
        #[serde(default)]
        reason: Option<String>,
        /// `CLAUDE_PID` of the hook. Tells the end of a nested
        /// `claude -p --resume <id>` from the end of the session itself.
        #[serde(default)]
        claude_pid: Option<u32>,
    },
    UserPromptSubmit {
        #[serde(default)]
        prompt_id: Option<String>,
    },
    Stop {
        #[serde(default)]
        prompt_id: Option<String>,
        #[serde(default)]
        last_assistant_message: Option<String>,
        /// Background tasks Claude Code reported running when the hook ran.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        background: Option<BackgroundReport>,
    },
    SubagentStart {
        agent_id: String,
        #[serde(default)]
        agent_type: String,
    },
    SubagentStop {
        agent_id: String,
        #[serde(default)]
        agent_type: String,
        #[serde(default)]
        agent_transcript_path: Option<String>,
        #[serde(default)]
        last_assistant_message: Option<String>,
        /// Background tasks Claude Code reported running when the hook ran;
        /// the stopping subagent itself is left out.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        background: Option<BackgroundReport>,
    },
    /// `SubagentHandback` report, taken from `PreToolUse`/`PostToolUse`.
    SubagentHandback { agent_id: String, message: String },
    /// A tool call of the main conversation started (`PreToolUse`, TASK-029).
    /// `line`: its `/brief` line.
    ToolStart { tool_use_id: String, line: String },
    /// A tool call of the main conversation ended (`PostToolUse` or
    /// `PostToolUseFailure`).
    ToolEnd {
        tool_use_id: String,
        /// Background work the call started or stopped (`PostToolUse`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        background: Option<BackgroundUpdate>,
    },
    /// Numbers from Claude Code's status line input (`cctg statusline`):
    /// percentages rounded to whole numbers, each absent when Claude Code
    /// did not give it.
    StatusLine {
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        effort: Option<String>,
        #[serde(default)]
        context: Option<u32>,
        #[serde(default)]
        five_hour: Option<u32>,
        #[serde(default)]
        seven_day: Option<u32>,
        /// `seven_day` holds another window than 7 days (TASK-110).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seven_day_window: Option<SecondWindow>,
        /// The numbers came from the usage cache (TASK-110); `true` while
        /// the cache is stale.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limits_stale: Option<bool>,
    },
    /// Claude Code is about to compact the context (`PreCompact`, TASK-053).
    /// `trigger`: `manual` (`/compact`) or `auto`; the user's
    /// `custom_instructions` never leave the hook. The end is the session's
    /// `SessionStart` with `source: compact`. A hub before TASK-053 answers
    /// 400 (unknown kind) and the hook drops the event.
    PreCompact {
        #[serde(default)]
        trigger: Option<String>,
    },
}

/// One running background task of a session, as Claude Code reports it in
/// hook inputs. Only the safe display fields cross the wire: never the
/// command, its arguments, paths or output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundKind {
    Shell,
    Monitor,
    Agent,
    /// A kind of a newer Claude Code; ignored.
    #[serde(other)]
    Other,
}

/// A background task known to be running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundTask {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: BackgroundKind,
    /// Human-readable one-line description, cleaned and capped by the hook.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Subagent type (`Explore`, `Review`, ...) for [`BackgroundKind::Agent`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
}

/// The running background tasks of a session at a turn boundary (`Stop`,
/// `SubagentStop`). An empty list is authoritative: no task runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundReport {
    #[serde(default)]
    pub tasks: Vec<BackgroundTask>,
}

/// What a completed tool call changed about the session's background tasks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BackgroundUpdate {
    /// The call launched a background shell, monitor or agent.
    Start { task: BackgroundTask },
    /// `TaskStop` (or a shell kill) stopped task `task_id`.
    End { task_id: String },
    /// An `Agent` call named the subagent `agent_id`; `background`: it runs
    /// as a background task and may open the entry itself.
    Agent {
        agent_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default)]
        background: bool,
    },
}

impl HookEvent {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::SessionStart { .. } => "session_start",
            Self::SessionEnd { .. } => "session_end",
            Self::UserPromptSubmit { .. } => "user_prompt_submit",
            Self::Stop { .. } => "stop",
            Self::SubagentStart { .. } => "subagent_start",
            Self::SubagentStop { .. } => "subagent_stop",
            Self::SubagentHandback { .. } => "subagent_handback",
            Self::ToolStart { .. } => "tool_start",
            Self::ToolEnd { .. } => "tool_end",
            Self::StatusLine { .. } => "status_line",
            Self::PreCompact { .. } => "pre_compact",
        }
    }

    /// Events that come many times a turn; the hub logs them at debug only.
    pub fn is_frequent(&self) -> bool {
        matches!(
            self,
            Self::ToolStart { .. } | Self::ToolEnd { .. } | Self::StatusLine { .. }
        )
    }
}

impl Kinds for HookEvent {
    const KINDS: &'static [&'static str] = &[
        "session_start",
        "session_end",
        "user_prompt_submit",
        "stop",
        "subagent_start",
        "subagent_stop",
        "subagent_handback",
        "tool_start",
        "tool_end",
        "status_line",
        "pre_compact",
    ];
}

pub fn decode_hook(body: &[u8]) -> Result<HookPost, WireError> {
    let value: Value = serde_json::from_slice(body).map_err(|_| WireError::Malformed)?;
    check_version(&value)?;
    check_kind::<HookEvent>(value.get("event").and_then(|event| event.get("type")))?;
    serde_json::from_value(value).map_err(|_| WireError::Malformed)
}

/// Body of one `PermissionRequest` hook POST to [`PERMISSION_PATH`]. The hub
/// holds the request open until it has an answer: `200` with a
/// [`PermissionAnswer`] when the user decided in Telegram, `204` when it has
/// no decision (the channel relays the same request, the wait ran out, the
/// session ended, the hub stopped). A hub without the path answers `404`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionPost {
    pub v: u32,
    pub host: String,
    pub session_id: String,
    pub tool_name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub input_preview: String,
}

pub const PERMISSION_PATH: &str = "/v1/permission";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionAnswer {
    pub behavior: Behavior,
}

pub fn decode_permission(body: &[u8]) -> Result<PermissionPost, WireError> {
    let value: Value = serde_json::from_slice(body).map_err(|_| WireError::Malformed)?;
    check_version(&value)?;
    serde_json::from_value(value).map_err(|_| WireError::Malformed)
}

/// `cctg join` (TASK-045): a [`JoinPost`] without `Authorization`; the code
/// is the credential. `200` with a [`JoinAnswer`]: the device is enrolled;
/// `403`: the code is unknown, used or expired (one answer for all);
/// `503`: the hub cannot enroll now (full, disk); `404`: a hub before it.
/// TASK-097: `role: "frontend"` spends only a frontend code; a code of the
/// other role gets `403` and stays good. `503` also when the code's owner
/// has 8 frontends already.
pub const JOIN_PATH: &str = "/v1/join";
/// Longest join body: it is read before anything is authenticated.
pub const MAX_JOIN_BODY: usize = 1024;

/// What a join code enrolls (TASK-097): an agent device or a frontend
/// client of one person.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    #[default]
    Agent,
    Frontend,
}

impl Role {
    pub fn is_agent(&self) -> bool {
        matches!(self, Self::Agent)
    }
}

/// Body of a join request. `name`: what `/devices` calls the device (its
/// host name); the hub cleans it. `Debug` never shows the code.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinPost {
    pub v: u32,
    pub code: String,
    #[serde(default)]
    pub name: String,
    /// The role the code must have (TASK-097); an older client sends none.
    #[serde(default, skip_serializing_if = "Role::is_agent")]
    pub role: Role,
}

impl fmt::Debug for JoinPost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JoinPost")
            .field("name", &self.name)
            .field("role", &self.role)
            .finish_non_exhaustive()
    }
}

/// The new device: its id, its cleaned name and its secret (the value of
/// `CCTG_HUB_SECRET` from now on). `Debug` never shows the secret.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct JoinAnswer {
    pub device_id: String,
    pub name: String,
    pub secret: Secret,
    /// What was enrolled (TASK-097). A frontend keeps its secret only when
    /// this says `frontend`: an older hub enrolls any code as an agent.
    #[serde(default, skip_serializing_if = "Role::is_agent")]
    pub role: Role,
    /// A frontend's owner as people call them; never the Telegram id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

impl fmt::Debug for JoinAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JoinAnswer")
            .field("device_id", &self.device_id)
            .field("name", &self.name)
            .field("role", &self.role)
            .finish_non_exhaustive()
    }
}

pub fn decode_join(body: &[u8]) -> Result<JoinPost, WireError> {
    let value: Value = serde_json::from_slice(body).map_err(|_| WireError::Malformed)?;
    check_version(&value)?;
    serde_json::from_value(value).map_err(|_| WireError::Malformed)
}

/// Claude Code's tool that asks the user multiple-choice questions
/// (TASK-038). Its `PreToolUse` hook asks the hub at [`QUESTION_PATH`]; the
/// hub shows no Allow/Deny for it and gives its `PermissionRequest` hook no
/// decision at once.
pub const QUESTION_TOOL: &str = "AskUserQuestion";
pub const QUESTION_PATH: &str = "/v1/question";
/// Questions of one `AskUserQuestion` call, as its input allows at most.
pub const MAX_QUESTIONS: usize = 4;
/// Options of one question the hub shows as buttons.
pub const MAX_OPTIONS: usize = 8;

/// Body of one `AskUserQuestion` `PreToolUse` hook POST to
/// [`QUESTION_PATH`]. The hub holds the request open until it has an answer:
/// `200` with a [`QuestionAnswer`] when every question was answered in
/// Telegram, `204` when it has none (sent to the terminal, the wait ran out,
/// the session ended, the hub stopped). A hub without the path answers `404`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionPost {
    pub v: u32,
    pub host: String,
    pub session_id: String,
    pub questions: Vec<AskedQuestion>,
}

/// One question of an `AskUserQuestion` call, texts capped by the hook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskedQuestion {
    pub question: String,
    #[serde(default)]
    pub header: String,
    #[serde(default)]
    pub multi_select: bool,
    pub options: Vec<AskedOption>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskedOption {
    pub label: String,
    #[serde(default)]
    pub description: String,
}

/// One answer per question, in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionAnswer {
    pub answers: Vec<Answered>,
}

/// The answer to one question: the chosen options by index into the
/// question's options, and the user's own text. The hook turns the indexes
/// into the labels of the original tool input, so Claude gets exactly the
/// labels it offered.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answered {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// Also checks the shape the hub can show: 1 to [`MAX_QUESTIONS`] questions
/// with text, each with 1 to [`MAX_OPTIONS`] labelled options.
pub fn decode_question(body: &[u8]) -> Result<QuestionPost, WireError> {
    let value: Value = serde_json::from_slice(body).map_err(|_| WireError::Malformed)?;
    check_version(&value)?;
    let post: QuestionPost = serde_json::from_value(value).map_err(|_| WireError::Malformed)?;
    let shown = |question: &AskedQuestion| {
        !question.question.trim().is_empty()
            && (1..=MAX_OPTIONS).contains(&question.options.len())
            && question
                .options
                .iter()
                .all(|option| !option.label.trim().is_empty())
    };
    if !(1..=MAX_QUESTIONS).contains(&post.questions.len()) || !post.questions.iter().all(shown) {
        return Err(WireError::Malformed);
    }
    Ok(post)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use serde_json::json;

    use super::*;

    const SECRET: &str = "0123456789abcdef-secret";

    fn secret() -> Secret {
        Secret::parse(SECRET).unwrap()
    }

    fn agent_samples() -> Vec<AgentMsg> {
        let registration = Register {
            front_files: false,
            session_id: "5e551017-0000-4000-8000-000000000001".into(),
            host: "box".into(),
            cwd: "C:\\work\\app".into(),
            claude_pid: Some(4242),
            reply_permits: false,
            verdict_ack: true,
            transcript_reads: true,
            console_keys: true,
            console_commands: true,
            console_line_chars: 750,
            client: None,
            files: true,
            session_reads: true,
            status_lines: false,
            private_place: false,
            enrolled: None,
            heartbeat: true,
            sandbox: None,
        };
        vec![
            AgentMsg::Hello { secret: secret() },
            AgentMsg::Register(registration.clone()),
            AgentMsg::RegisterCodex {
                register: Register {
                    session_id: format!("{}-codex", registration.session_id),
                    claude_pid: None,
                    ..registration
                },
                instance: 7,
                replay: vec![EventId::new()],
            },
            AgentMsg::Codex {
                event: Box::new(CodexEvent::UpdateResult {
                    request_id: 9,
                    state: InstallState::Installed("v0.2.15".into()),
                }),
            },
            AgentMsg::Codex {
                event: Box::new(CodexEvent::Permission {
                    source_thread: None,
                    id: 8,
                    tool: "command".into(),
                    description: "probe".into(),
                    preview: "echo test".into(),
                }),
            },
            AgentMsg::Reply {
                text: "multi\nline \u{2014} text".into(),
            },
            AgentMsg::ReserveReply {
                link: 7,
                id: 1,
                bytes: 5,
            },
            AgentMsg::SubmitReply {
                link: 7,
                id: 1,
                permit: u64::MAX,
                text: "hello".into(),
            },
            AgentMsg::PermissionRequest(PermissionRequest {
                request_id: "abcde".into(),
                tool_name: "Bash".into(),
                description: "run tests".into(),
                input_preview: "{\"command\":\"cargo test\"}".into(),
            }),
            AgentMsg::PermissionAck {
                verdict_id: u64::MAX,
            },
            AgentMsg::TranscriptChunk {
                session_id: "s".into(),
                from: 10,
                to: 20,
                lines: vec![StreamLine {
                    end: 20,
                    items: vec![
                        StreamItem::Prompt { text: "p".into() },
                        StreamItem::Channel {
                            message_id: 7,
                            private: false,
                            prompt_id: None,
                            thread_id: None,
                        },
                        StreamItem::Note { text: "n".into() },
                        StreamItem::Call {
                            id: "t1".into(),
                            line: "• Bash: x".into(),
                        },
                        StreamItem::Result {
                            id: "t1".into(),
                            error: Some("boom".into()),
                        },
                        StreamItem::TurnEnd,
                    ],
                }],
                missing: false,
                more: true,
                reset: false,
            },
            AgentMsg::ConsoleKeyWritten {
                key_id: u64::MAX,
                written: true,
            },
            AgentMsg::ConsoleCommandTyped {
                command_id: u64::MAX,
                outcome: CommandOutcome::Draft,
                panel: None,
            },
            AgentMsg::ConsoleCommandTyped {
                command_id: 1,
                outcome: CommandOutcome::Sent,
                panel: Some("Total cost: $0.01".into()),
            },
            AgentMsg::UpdateAnswer {
                update_id: 9,
                outcome: UpdateOutcome::DraftInInput,
            },
            AgentMsg::UpdateAnswer {
                update_id: 10,
                outcome: UpdateOutcome::AgentsRunning,
            },
            AgentMsg::ConsoleCommandTyped {
                command_id: 2,
                outcome: CommandOutcome::AgentsRunning,
                panel: None,
            },
            AgentMsg::FileOffer {
                transfer_id: u64::MAX,
                name: "\u{448}\u{43e}\u{442} \"1\".png".into(),
                size: 3,
                caption: Some("see".into()),
                parts: Vec::new(),
                report: false,
            },
            AgentMsg::FileOffer {
                transfer_id: 2,
                name: "a.png".into(),
                size: 5,
                caption: None,
                parts: vec![
                    FilePart {
                        name: "a.png".into(),
                        size: 2,
                    },
                    FilePart {
                        name: "b.txt".into(),
                        size: 3,
                    },
                ],
                report: false,
            },
            AgentMsg::FrontFileDone {
                transfer_id: 4,
                saved: true,
            },
            AgentMsg::FrontFileReady { transfer_id: 4 },
            AgentMsg::FileChunk(FileChunk {
                transfer_id: 1,
                offset: 0,
                data: "AAEC".into(),
            }),
            AgentMsg::SessionAnswer {
                read_id: 5,
                answer: SessionAnswer::Text {
                    text: "> p\n\u{2014}".into(),
                    more: true,
                },
            },
            AgentMsg::SessionAnswer {
                read_id: 6,
                answer: SessionAnswer::Calls {
                    offset: 9,
                    calls: vec![SpawnCall {
                        id: "t1".into(),
                        subagent_type: Some("Explore".into()),
                        description: None,
                    }],
                    links: vec![SpawnLink {
                        agent_id: "a1".into(),
                        tool_use_id: "t1".into(),
                    }],
                    more: false,
                },
            },
            AgentMsg::SessionAnswer {
                read_id: 7,
                answer: SessionAnswer::Title {
                    title: Some("t".into()),
                    scanned: 3,
                },
            },
            AgentMsg::SessionAnswer {
                read_id: 8,
                answer: SessionAnswer::Missing,
            },
            AgentMsg::SessionAnswer {
                read_id: 9,
                answer: SessionAnswer::Refused,
            },
            AgentMsg::Ping,
            AgentMsg::ShellState {
                session_id: "s".into(),
                at_ms: 12,
                live: vec![("t1".into(), "c1".into())],
                finished: vec![("t2".into(), "c2".into())],
            },
            AgentMsg::StatusLine {
                session_id: "s".into(),
                model: Some("Opus".into()),
                effort: None,
                context: Some(50),
                five_hour: None,
                seven_day: Some(92),
                seven_day_window: None,
                limits_stale: None,
            },
            AgentMsg::SandboxAnswer {
                request_id: 11,
                outcome: SandboxOutcome::Done,
                reason: None,
                state: Some(SandboxState {
                    active: false,
                    wanted: true,
                    inherited: false,
                }),
                folder: Some("/w/proj".into()),
                restart: true,
            },
            AgentMsg::SandboxAnswer {
                request_id: 12,
                outcome: SandboxOutcome::Refused,
                reason: Some("не найдена программа bwrap".into()),
                state: None,
                folder: None,
                restart: false,
            },
        ]
    }

    fn hub_samples() -> Vec<HubMsg> {
        vec![
            HubMsg::CodexInput {
                command_id: 7,
                action: CodexAction::Steer,
                content: "follow up".into(),
                meta: BTreeMap::new(),
            },
            HubMsg::CodexUpdate {
                request_id: 7,
                action: CodexUpdate::Adapter {
                    release: "v0.2.15".into(),
                    build: "a".repeat(40),
                },
            },
            HubMsg::CodexDecision {
                id: 8,
                behavior: Some(Behavior::Deny),
                answers: None,
            },
            HubMsg::Registered {
                files: false,
                heartbeat: false,
                albums: false,
                reply_permits: None,
                file_grant: false,
            },
            HubMsg::Registered {
                files: true,
                heartbeat: true,
                albums: true,
                reply_permits: None,
                file_grant: true,
            },
            HubMsg::ReplyPermit {
                id: 1,
                permit: u64::MAX,
            },
            HubMsg::ReplyResult {
                id: 1,
                accepted: false,
            },
            HubMsg::Ping,
            HubMsg::Bound {
                watch_shells: true,
                session_id: "s".into(),
            },
            HubMsg::SandboxSet {
                request_id: 13,
                on: true,
            },
            HubMsg::SandboxSet {
                request_id: u64::MAX,
                on: false,
            },
            HubMsg::Rejected {
                reason: Rejection::Auth,
            },
            HubMsg::Rejected {
                reason: Rejection::Version,
            },
            HubMsg::Rejected {
                reason: Rejection::Protocol,
            },
            HubMsg::Inbound {
                content: "hi".into(),
                meta: [("target_agent".to_owned(), "a1".to_owned())].into(),
            },
            HubMsg::PermissionVerdict {
                request_id: "abcde".into(),
                behavior: Behavior::Allow,
                verdict_id: None,
            },
            HubMsg::PermissionVerdict {
                request_id: "abcde".into(),
                behavior: Behavior::Deny,
                verdict_id: Some(u64::MAX),
            },
            HubMsg::TranscriptRead {
                session_id: "s".into(),
                path: "/p/s.jsonl".into(),
                from: None,
            },
            HubMsg::ConsoleKey {
                key_id: 7,
                key: ConsoleKey::Interrupt,
            },
            HubMsg::ConsoleCommand {
                command_id: 8,
                text: "!echo \u{2014} hi".into(),
            },
            HubMsg::Update {
                update_id: 9,
                release: None,
                sandbox_folder: None,
            },
            HubMsg::Update {
                update_id: 10,
                release: Some("v0.1.3".into()),
                sandbox_folder: None,
            },
            HubMsg::Update {
                update_id: 14,
                release: None,
                sandbox_folder: Some("C:\\work\\app".into()),
            },
            HubMsg::Released {
                update_id: 9,
                session_id: "s".into(),
            },
            HubMsg::FileStart {
                transfer_id: 4,
                name: "photo.jpg".into(),
                size: 3,
                kind: FileKind::Photo,
                content: "caption".into(),
                meta: [("message_id".to_owned(), "5".to_owned())].into(),
                front: true,
            },
            HubMsg::FileChunk(FileChunk {
                transfer_id: 4,
                offset: 0,
                data: "AAEC".into(),
            }),
            HubMsg::FileCancel { transfer_id: 4 },
            HubMsg::FrontFilePublish { transfer_id: 4 },
            HubMsg::FileAnswer {
                transfer_id: 4,
                outcome: FileOutcome::Accepted,
                parts: Vec::new(),
                receipt: None,
            },
            HubMsg::FileAnswer {
                transfer_id: 4,
                outcome: FileOutcome::Sent,
                parts: vec![FileOutcome::Sent, FileOutcome::Failed],
                receipt: None,
            },
            HubMsg::SessionRead {
                read_id: 5,
                session_id: "s".into(),
                ask: SessionAsk::Render {
                    view: TranscriptView::Full,
                    prompts: 2,
                },
            },
            HubMsg::SessionRead {
                read_id: 6,
                session_id: "s".into(),
                ask: SessionAsk::Subagent {
                    agent_id: "a1".into(),
                    agent_type: Some("Explore".into()),
                    description: None,
                    header: None,
                    last: Some("done".into()),
                },
            },
        ]
    }

    fn hook_samples() -> Vec<HookEvent> {
        vec![
            HookEvent::SessionStart {
                source: Some("resume".into()),
                claude_pid: Some(10),
                parent_claude_pid: None,
            },
            HookEvent::SessionEnd {
                reason: Some("prompt_input_exit".into()),
                claude_pid: Some(10),
            },
            HookEvent::UserPromptSubmit {
                prompt_id: Some("p1".into()),
            },
            HookEvent::Stop {
                prompt_id: Some("p1".into()),
                last_assistant_message: Some("done".into()),
                background: Some(BackgroundReport {
                    tasks: vec![BackgroundTask {
                        id: "b1".into(),
                        kind: BackgroundKind::Shell,
                        description: Some("cargo test".into()),
                        agent_type: None,
                    }],
                }),
            },
            HookEvent::SubagentStart {
                agent_id: "a1".into(),
                agent_type: "Explore".into(),
            },
            HookEvent::SubagentStop {
                agent_id: "a1".into(),
                agent_type: "Explore".into(),
                agent_transcript_path: Some("/x/agent-a1.jsonl".into()),
                last_assistant_message: None,
                background: None,
            },
            HookEvent::SubagentHandback {
                agent_id: "a1".into(),
                message: "report".into(),
            },
            HookEvent::ToolStart {
                tool_use_id: "toolu_1".into(),
                line: "• Bash: run tests".into(),
            },
            HookEvent::ToolEnd {
                tool_use_id: "toolu_1".into(),
                background: Some(BackgroundUpdate::Start {
                    task: BackgroundTask {
                        id: "b1".into(),
                        kind: BackgroundKind::Monitor,
                        description: Some("watching CI".into()),
                        agent_type: None,
                    },
                }),
            },
            HookEvent::StatusLine {
                model: Some("Opus".into()),
                effort: Some("high".into()),
                context: Some(50),
                five_hour: Some(3),
                seven_day: None,
                seven_day_window: None,
                limits_stale: None,
            },
            HookEvent::PreCompact {
                trigger: Some("auto".into()),
            },
        ]
    }

    fn kind_of(line: &[u8]) -> String {
        let value: Value = serde_json::from_slice(line).unwrap();
        value["type"].as_str().unwrap().to_owned()
    }

    #[test]
    fn every_link_message_round_trips_as_one_versioned_line() {
        for msg in agent_samples() {
            let line = encode(&msg);
            assert_eq!(line.iter().filter(|&&b| b == b'\n').count(), 1);
            assert!(line.ends_with(b"\n"));
            assert_eq!(serde_json::from_slice::<Value>(&line).unwrap()["v"], 1);
            assert_eq!(decode::<AgentMsg>(&line), Ok(msg));
        }
        for msg in hub_samples() {
            assert_eq!(decode::<HubMsg>(&encode(&msg)), Ok(msg));
        }
    }

    /// TASK-047: the new outcomes are plain names, which a hub before them
    /// reads as `other` (see the `teleported` and `queued` cases).
    #[test]
    fn background_agent_outcomes_have_their_own_names() {
        let update = encode(&AgentMsg::UpdateAnswer {
            update_id: 1,
            outcome: UpdateOutcome::AgentsRunning,
        });
        let command = encode(&AgentMsg::ConsoleCommandTyped {
            command_id: 1,
            outcome: CommandOutcome::AgentsRunning,
            panel: None,
        });
        for line in [update, command] {
            let value: Value = serde_json::from_slice(&line).unwrap();
            assert_eq!(value["outcome"], "agents_running");
        }
    }

    #[test]
    fn kind_lists_match_the_enums() {
        let agent: HashSet<String> = agent_samples()
            .iter()
            .map(|m| kind_of(&encode(m)))
            .collect();
        assert_eq!(
            agent,
            AgentMsg::KINDS.iter().map(|k| k.to_string()).collect()
        );
        let hub: HashSet<String> = hub_samples().iter().map(|m| kind_of(&encode(m))).collect();
        assert_eq!(hub, HubMsg::KINDS.iter().map(|k| k.to_string()).collect());
        let hooks: Vec<&str> = hook_samples().iter().map(HookEvent::kind).collect();
        assert_eq!(hooks, HookEvent::KINDS);
        for event in hook_samples() {
            let value = serde_json::to_value(&event).unwrap();
            assert_eq!(value["type"], event.kind());
        }
    }

    #[test]
    fn bad_lines_are_typed_errors() {
        let cases: [(&[u8], WireError); 8] = [
            (br#"{"v":2,"type":"reply","text":"x"}"#, WireError::Version),
            (br#"{"type":"reply","text":"x"}"#, WireError::Version),
            (
                br#"{"v":"1","type":"reply","text":"x"}"#,
                WireError::Version,
            ),
            (
                br#"{"v":1,"type":"teleport","text":"x"}"#,
                WireError::UnknownKind,
            ),
            (br#"{"v":1,"text":"x"}"#, WireError::Malformed),
            (br#"{"v":1,"type":"reply"}"#, WireError::Malformed),
            (b"not json at all", WireError::Malformed),
            (b"", WireError::Malformed),
        ];
        for (line, want) in cases {
            assert_eq!(
                decode::<AgentMsg>(line),
                Err(want),
                "{}",
                String::from_utf8_lossy(line)
            );
        }
        assert_eq!(
            decode::<HubMsg>(br#"{"v":1,"type":"hello","secret":"x"}"#),
            Err(WireError::UnknownKind)
        );
    }

    #[test]
    fn a_register_without_claude_pid_still_decodes() {
        let line = br#"{"v":1,"type":"register","session_id":"s","host":"h","cwd":"/w"}"#;
        assert_eq!(
            decode::<AgentMsg>(line),
            Ok(AgentMsg::Register(Register {
                front_files: false,
                session_id: "s".into(),
                host: "h".into(),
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
            }))
        );
    }

    #[test]
    fn console_keys_and_status_events_stay_compatible_with_version_one_peers() {
        // An agent before TASK-029 never announces console keys; a hub
        // before it never sends one, so the new kinds stay behind the flag.
        let line = br#"{"v":1,"type":"register","session_id":"s","host":"h","cwd":"/w","console_keys":true}"#;
        assert!(matches!(
            decode::<AgentMsg>(line),
            Ok(AgentMsg::Register(Register {
                front_files: false,
                console_keys: true,
                console_commands: false,
                console_line_chars: 0,
                client: None,
                ..
            }))
        ));
        let key = encode(&HubMsg::ConsoleKey {
            key_id: 3,
            key: ConsoleKey::Interrupt,
        });
        let value: Value = serde_json::from_slice(&key).unwrap();
        assert_eq!(value["v"], 1);
        assert_eq!(value["key"], "interrupt");
        // Esc is the only key.
        for other in ["reboot", "esc"] {
            let line = format!(r#"{{"v":1,"type":"console_key","key_id":3,"key":"{other}"}}"#);
            assert_eq!(decode::<HubMsg>(line.as_bytes()), Err(WireError::Malformed));
        }
        // A command outcome of a newer agent is still an answer.
        let typed = br#"{"v":1,"type":"console_command_typed","command_id":4,"outcome":"queued"}"#;
        assert_eq!(
            decode::<AgentMsg>(typed),
            Ok(AgentMsg::ConsoleCommandTyped {
                command_id: 4,
                outcome: CommandOutcome::Other,
                panel: None,
            })
        );
        // TASK-087: `refused` round-trips; a hub without the variant reads
        // it as an outcome of a newer agent.
        let refused = AgentMsg::ConsoleCommandTyped {
            command_id: 5,
            outcome: CommandOutcome::Refused,
            panel: None,
        };
        let line = encode(&refused);
        assert!(String::from_utf8_lossy(&line).contains(r#""outcome":"refused""#));
        assert_eq!(decode::<AgentMsg>(&line), Ok(refused));
        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum OldOutcome {
            Sent,
            Draft,
            AgentsRunning,
            Failed,
            #[serde(other)]
            Other,
        }
        assert_eq!(
            serde_json::from_str::<OldOutcome>(r#""refused""#).unwrap(),
            OldOutcome::Other
        );
        // A status line without numbers is still one event; the TASK-110
        // fields of an old peer are absent, not null.
        let id = EventId::new();
        let body = json!({ "v": 1, "event_id": id.as_str(), "host": "h", "session_id": "s",
            "event": { "type": "status_line" } });
        assert_eq!(
            decode_hook(&serde_json::to_vec(&body).unwrap()).map(|post| post.event),
            Ok(HookEvent::StatusLine {
                model: None,
                effort: None,
                context: None,
                five_hour: None,
                seven_day: None,
                seven_day_window: None,
                limits_stale: None,
            })
        );
        // The TASK-110 fields round-trip, and their absence keeps the old
        // bytes (the status file compares them).
        let substituted = HookEvent::StatusLine {
            model: None,
            effort: None,
            context: None,
            five_hour: Some(82),
            seven_day: Some(15),
            seven_day_window: Some(SecondWindow::Month),
            limits_stale: Some(true),
        };
        let line = serde_json::to_vec(&substituted).unwrap();
        assert_eq!(
            serde_json::from_slice::<HookEvent>(&line).unwrap(),
            substituted
        );
        let plain = HookEvent::StatusLine {
            model: None,
            effort: None,
            context: None,
            five_hour: None,
            seven_day: None,
            seven_day_window: None,
            limits_stale: None,
        };
        let line = String::from_utf8(serde_json::to_vec(&plain).unwrap()).unwrap();
        assert!(
            !line.contains("seven_day_window") && !line.contains("limits_stale"),
            "{line}"
        );
        assert!(
            HookEvent::ToolEnd {
                tool_use_id: "t".into(),
                background: None,
            }
            .is_frequent()
        );
        assert!(!HookEvent::UserPromptSubmit { prompt_id: None }.is_frequent());
    }

    #[test]
    fn verdict_acks_stay_compatible_with_version_one_peers() {
        // A hub before TASK-014 sends no id; an agent before it reads past one.
        let legacy =
            br#"{"v":1,"type":"permission_verdict","request_id":"abcde","behavior":"allow"}"#;
        assert_eq!(
            decode::<HubMsg>(legacy),
            Ok(HubMsg::PermissionVerdict {
                request_id: "abcde".into(),
                behavior: Behavior::Allow,
                verdict_id: None,
            })
        );
        let without_id = encode(&HubMsg::PermissionVerdict {
            request_id: "abcde".into(),
            behavior: Behavior::Allow,
            verdict_id: None,
        });
        assert_eq!(without_id, [&legacy[..], b"\n"].concat());
        let with_id = encode(&HubMsg::PermissionVerdict {
            request_id: "abcde".into(),
            behavior: Behavior::Deny,
            verdict_id: Some(7),
        });
        let value: Value = serde_json::from_slice(&with_id).unwrap();
        assert_eq!(value["v"], 1);
        assert_eq!(value["verdict_id"], 7);
        let line = br#"{"v":1,"type":"register","session_id":"s","host":"h","cwd":"/w","verdict_ack":true}"#;
        assert!(matches!(
            decode::<AgentMsg>(line),
            Ok(AgentMsg::Register(Register {
                front_files: false,
                reply_permits: false,
                verdict_ack: true,
                ..
            }))
        ));
        assert_eq!(
            decode::<AgentMsg>(br#"{"v":1,"type":"permission_ack"}"#),
            Err(WireError::Malformed)
        );
    }

    #[test]
    fn transcript_chunks_stay_readable_across_agent_versions() {
        // A kind from a newer agent is skipped, not a broken chunk.
        let line = br#"{"v":1,"type":"transcript_chunk","session_id":"s","from":0,"to":9,"lines":[{"end":9,"items":[{"kind":"diff","x":1},{"kind":"channel","message_id":3}]}]}"#;
        assert_eq!(
            decode::<AgentMsg>(line),
            Ok(AgentMsg::TranscriptChunk {
                session_id: "s".into(),
                from: 0,
                to: 9,
                lines: vec![StreamLine {
                    end: 9,
                    items: vec![
                        StreamItem::Other,
                        StreamItem::Channel {
                            message_id: 3,
                            private: false,
                            prompt_id: None,
                            thread_id: None,
                        }
                    ],
                }],
                missing: false,
                more: false,
                reset: false,
            })
        );
        let read = br#"{"v":1,"type":"transcript_read","session_id":"s","path":"/p"}"#;
        assert!(matches!(
            decode::<HubMsg>(read),
            Ok(HubMsg::TranscriptRead { from: None, .. })
        ));
    }

    /// TASK-049: the heartbeat is announced both ways; a peer before it sees
    /// the lines it saw before and never gets a `ping`.
    #[test]
    fn heartbeats_stay_compatible_with_version_one_peers() {
        assert_eq!(
            encode(&HubMsg::Ping),
            b"{\"v\":1,\"type\":\"ping\"}
"
        );
        assert_eq!(
            encode(&AgentMsg::Ping),
            b"{\"v\":1,\"type\":\"ping\"}
"
        );
        // A hub before it: no heartbeat.
        assert_eq!(
            decode::<HubMsg>(br#"{"v":1,"type":"registered","files":true}"#),
            Ok(HubMsg::Registered {
                files: true,
                heartbeat: false,
                albums: false,
                reply_permits: None,
                file_grant: false,
            })
        );
        // An agent before it: no heartbeat.
        let old = br#"{"v":1,"type":"register","session_id":"s","host":"h","cwd":"/w"}"#;
        match decode::<AgentMsg>(old) {
            Ok(AgentMsg::Register(register)) => assert!(!register.heartbeat),
            other => panic!("{other:?}"),
        }
        let line =
            br#"{"v":1,"type":"register","session_id":"s","host":"h","cwd":"/w","heartbeat":true}"#;
        assert!(matches!(
            decode::<AgentMsg>(line),
            Ok(AgentMsg::Register(Register {
                front_files: false,
                heartbeat: true,
                ..
            }))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn liveness_pings_when_quiet_and_dies_when_deaf() {
        assert_eq!(Liveness::new(None).next(), None);
        let heartbeat = Heartbeat {
            interval: Duration::from_secs(3),
            timeout: Duration::from_secs(9),
        };
        let start = Instant::now();
        let mut live = Liveness::new(Some(heartbeat));
        assert_eq!(live.next(), Some((start + heartbeat.interval, Beat::Ping)));
        tokio::time::advance(Duration::from_secs(8)).await;
        live.said();
        // One second to the timeout, three to the next ping.
        assert_eq!(live.next(), Some((start + heartbeat.timeout, Beat::Dead)));
        live.heard();
        assert_eq!(
            live.next(),
            Some((start + Duration::from_secs(11), Beat::Ping))
        );
        assert_eq!(beat(live.next()).await, Beat::Ping);
        assert_eq!(Instant::now(), start + Duration::from_secs(11));
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let line = br#"{"v":1,"type":"registered","extra":{"a":1}}"#;
        assert_eq!(
            decode::<HubMsg>(line),
            Ok(HubMsg::Registered {
                files: false,
                heartbeat: false,
                albums: false,
                reply_permits: None,
                file_grant: false,
            })
        );
        let line = br#"{"v":1,"type":"reply","text":"t","later":true}"#;
        assert_eq!(
            decode::<AgentMsg>(line),
            Ok(AgentMsg::Reply { text: "t".into() })
        );
    }

    #[test]
    fn client_builds_and_updates_stay_compatible_with_version_one_peers() {
        // An agent before TASK-040 sends no client; the hub reads it as None.
        let legacy = br#"{"v":1,"type":"register","session_id":"s","host":"h","cwd":"/w"}"#;
        match decode::<AgentMsg>(legacy) {
            Ok(AgentMsg::Register(register)) => assert_eq!(register.client, None),
            other => panic!("{other:?}"),
        }
        let register = Register {
            front_files: false,
            session_id: "s".into(),
            host: "h".into(),
            cwd: "/w".into(),
            claude_pid: None,
            reply_permits: false,
            verdict_ack: true,
            transcript_reads: true,
            console_keys: true,
            console_commands: false,
            console_line_chars: 0,
            files: false,
            session_reads: false,
            status_lines: false,
            private_place: false,
            enrolled: None,
            heartbeat: false,
            client: Some(Client {
                version: "0.1.0".into(),
                build: "ab".repeat(32),
                self_update: true,
                codex_updates: None,
                permission_modes: true,
            }),
            sandbox: None,
        };
        let line = encode(&AgentMsg::Register(register.clone()));
        assert_eq!(decode::<AgentMsg>(&line), Ok(AgentMsg::Register(register)));
        assert!(!String::from_utf8_lossy(&line).contains("codex_updates"));
        let old: Client =
            serde_json::from_str(r#"{"version":"0.1.0","build":"abc","self_update":false}"#)
                .unwrap();
        assert!(old.codex_updates.is_none());
        // Without a client the field stays out of the line: older hubs see
        // exactly what they saw before.
        let bare = encode(&AgentMsg::Register(Register {
            front_files: false,
            client: None,
            ..match decode::<AgentMsg>(legacy) {
                Ok(AgentMsg::Register(register)) => register,
                other => panic!("{other:?}"),
            }
        }));
        assert!(!String::from_utf8_lossy(&bare).contains("client"));
        // An outcome a newer agent invents is read, not refused.
        let newer = br#"{"v":1,"type":"update_answer","update_id":3,"outcome":"teleported"}"#;
        assert_eq!(
            decode::<AgentMsg>(newer),
            Ok(AgentMsg::UpdateAnswer {
                update_id: 3,
                outcome: UpdateOutcome::Other
            })
        );
        // A hub without a release tag sends the line hubs before TASK-050
        // sent; an agent of then ignores a tag (no unknown-field refusal).
        assert_eq!(
            encode(&HubMsg::Update {
                update_id: 4,
                release: None,
                sandbox_folder: None,
            }),
            b"{\"v\":1,\"type\":\"update\",\"update_id\":4}\n"
        );
        let tagged = br#"{"v":1,"type":"update","update_id":5,"release":"v0.1.3"}"#;
        assert_eq!(
            decode::<HubMsg>(tagged),
            Ok(HubMsg::Update {
                update_id: 5,
                release: Some("v0.1.3".into()),
                sandbox_folder: None,
            })
        );
        for (name, outcome) in [
            ("download_failed", UpdateOutcome::DownloadFailed),
            ("checksum_mismatch", UpdateOutcome::ChecksumMismatch),
            ("no_release_build", UpdateOutcome::NoReleaseBuild),
        ] {
            let line =
                format!(r#"{{"v":1,"type":"update_answer","update_id":6,"outcome":"{name}"}}"#);
            assert_eq!(
                decode::<AgentMsg>(line.as_bytes()),
                Ok(AgentMsg::UpdateAnswer {
                    update_id: 6,
                    outcome
                })
            );
        }
        // Hook posts carry the hook's version; older ones leave it out.
        let post = HookPost::new(
            "h".into(),
            "s".into(),
            String::new(),
            String::new(),
            HookEvent::UserPromptSubmit { prompt_id: None },
        );
        assert_eq!(
            post.client_version.as_deref(),
            Some(env!("CARGO_PKG_VERSION"))
        );
        let mut old = serde_json::to_value(&post).unwrap();
        old.as_object_mut().unwrap().remove("client_version");
        let old = decode_hook(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(old.client_version, None);
    }

    /// TASK-090: the sandbox switch is additive. An agent before it sends no
    /// `sandbox`, a hub before it sends no `sandbox_folder`, and an outcome
    /// a newer agent invents is read as `other`.
    #[test]
    fn the_sandbox_switch_stays_compatible_with_version_one_peers() {
        let legacy = br#"{"v":1,"type":"register","session_id":"s","host":"h","cwd":"/w"}"#;
        let Ok(AgentMsg::Register(bare)) = decode::<AgentMsg>(legacy) else {
            panic!("legacy register");
        };
        assert_eq!(bare.sandbox, None);
        assert!(
            !String::from_utf8_lossy(&encode(&AgentMsg::Register(bare.clone())))
                .contains("sandbox")
        );
        let state = SandboxState {
            active: true,
            wanted: false,
            inherited: true,
        };
        let with = Register {
            front_files: false,
            sandbox: Some(state),
            ..bare
        };
        let line = encode(&AgentMsg::Register(with.clone()));
        assert_eq!(decode::<AgentMsg>(&line), Ok(AgentMsg::Register(with)));
        // `inherited` may be left out.
        let short = br#"{"v":1,"type":"register","session_id":"s","host":"h","cwd":"/w","sandbox":{"active":false,"wanted":true}}"#;
        let Ok(AgentMsg::Register(short)) = decode::<AgentMsg>(short) else {
            panic!("short register");
        };
        assert_eq!(
            short.sandbox,
            Some(SandboxState {
                active: false,
                wanted: true,
                inherited: false
            })
        );
        assert_eq!(
            decode::<HubMsg>(br#"{"v":1,"type":"update","update_id":4}"#),
            Ok(HubMsg::Update {
                update_id: 4,
                release: None,
                sandbox_folder: None,
            })
        );
        let newer = br#"{"v":1,"type":"sandbox_answer","request_id":3,"outcome":"something_new"}"#;
        assert_eq!(
            decode::<AgentMsg>(newer),
            Ok(AgentMsg::SandboxAnswer {
                request_id: 3,
                outcome: SandboxOutcome::Other,
                reason: None,
                state: None,
                folder: None,
                restart: false,
            })
        );
        let set = encode(&HubMsg::SandboxSet {
            request_id: 5,
            on: true,
        });
        assert_eq!(
            set,
            b"{\"v\":1,\"type\":\"sandbox_set\",\"request_id\":5,\"on\":true}\n"
        );
    }

    #[test]
    fn files_stay_compatible_with_version_one_peers() {
        // A hub before TASK-032 answers the bare registration line, which a
        // newer agent reads as a hub that takes no files; an older agent
        // reads a newer hub's line as before.
        let legacy = br#"{"v":1,"type":"registered"}"#;
        assert_eq!(
            decode::<HubMsg>(legacy),
            Ok(HubMsg::Registered {
                files: false,
                heartbeat: false,
                albums: false,
                reply_permits: None,
                file_grant: false,
            })
        );
        assert_eq!(
            encode(&HubMsg::Registered {
                files: false,
                heartbeat: false,
                albums: false,
                reply_permits: None,
                file_grant: false,
            }),
            [
                &legacy[..],
                b"
"
            ]
            .concat()
        );
        let newer: Value = serde_json::from_slice(&encode(&HubMsg::Registered {
            files: true,
            heartbeat: false,
            albums: true,
            reply_permits: None,
            file_grant: true,
        }))
        .unwrap();
        assert_eq!((&newer["v"], &newer["files"]), (&json!(1), &json!(true)));
        // A hub before the publish grant leaves the flag out (TASK-112); an
        // older agent reads the line as before.
        assert_eq!(
            decode::<HubMsg>(br#"{"v":1,"type":"registered","files":true}"#),
            Ok(HubMsg::Registered {
                files: true,
                heartbeat: false,
                albums: false,
                reply_permits: None,
                file_grant: false,
            })
        );
        // An agent before TASK-032 never announces files.
        let old = br#"{"v":1,"type":"register","session_id":"s","host":"h","cwd":"/w"}"#;
        match decode::<AgentMsg>(old) {
            Ok(AgentMsg::Register(register)) => assert!(!register.files),
            other => panic!("{other:?}"),
        }
        // Kinds and outcomes of a newer peer are read, not refused.
        let start =
            br#"{"v":1,"type":"file_start","transfer_id":1,"name":"n","size":0,"kind":"sticker"}"#;
        assert!(matches!(
            decode::<HubMsg>(start),
            Ok(HubMsg::FileStart { kind: FileKind::Other, ref content, .. }) if content.is_empty()
        ));
        let answer = br#"{"v":1,"type":"file_answer","transfer_id":1,"outcome":"queued"}"#;
        assert_eq!(
            decode::<HubMsg>(answer),
            Ok(HubMsg::FileAnswer {
                transfer_id: 1,
                outcome: FileOutcome::Other,
                parts: Vec::new(),
                receipt: None,
            })
        );
        // TASK-059: albums are additive. A hub before it says nothing of
        // them; a single file's offer and answer lines stay as they were.
        assert!(matches!(
            decode::<HubMsg>(br#"{"v":1,"type":"registered","files":true}"#),
            Ok(HubMsg::Registered {
                files: true,
                albums: false,
                ..
            })
        ));
        // An agent before TASK-059 reads `albums` as an unknown field, which
        // never fails a line: pinned with a field no version knows.
        assert!(matches!(
            decode::<HubMsg>(
                br#"{"v":1,"type":"registered","files":true,"albums":true,"later":[1]}"#
            ),
            Ok(HubMsg::Registered {
                files: true,
                albums: true,
                ..
            })
        ));
        let single = encode(&AgentMsg::FileOffer {
            transfer_id: 1,
            name: "n".into(),
            size: 1,
            caption: None,
            parts: Vec::new(),
            report: false,
        });
        assert_eq!(
            single,
            b"{\"v\":1,\"type\":\"file_offer\",\"transfer_id\":1,\"name\":\"n\",\"size\":1}
"
        );
        let sent = encode(&HubMsg::FileAnswer {
            transfer_id: 1,
            outcome: FileOutcome::Sent,
            parts: Vec::new(),
            receipt: None,
        });
        assert!(!String::from_utf8_lossy(&sent).contains("parts"));
        // Both directions carry the same flat chunk line.
        let chunk = FileChunk {
            transfer_id: 2,
            offset: 7,
            data: "QQ==".into(),
        };
        let line = encode(&AgentMsg::FileChunk(chunk.clone()));
        assert_eq!(line, encode(&HubMsg::FileChunk(chunk)));
        assert!(
            String::from_utf8_lossy(&line)
                .starts_with(r#"{"v":1,"type":"file_chunk","transfer_id":2,"offset":7"#)
        );
        assert_eq!(FileKind::Voice.as_str(), "voice");
    }

    #[test]
    fn session_reads_stay_compatible_with_version_one_peers() {
        // An agent before TASK-034 never announces session reads.
        let old = br#"{"v":1,"type":"register","session_id":"s","host":"h","cwd":"/w"}"#;
        match decode::<AgentMsg>(old) {
            Ok(AgentMsg::Register(register)) => assert!(!register.session_reads),
            other => panic!("{other:?}"),
        }
        // An ask or an answer of a newer peer is read, not refused; the
        // `path` an earlier hub sends is dropped unread.
        let ask = br#"{"v":1,"type":"session_read","read_id":1,"session_id":"s","path":"p","ask":{"kind":"diff","x":1}}"#;
        assert!(matches!(
            decode::<HubMsg>(ask),
            Ok(HubMsg::SessionRead {
                ask: SessionAsk::Other,
                ..
            })
        ));
        let answer = br#"{"v":1,"type":"session_answer","read_id":1,"answer":{"kind":"queued"}}"#;
        assert_eq!(
            decode::<AgentMsg>(answer),
            Ok(AgentMsg::SessionAnswer {
                read_id: 1,
                answer: SessionAnswer::Other
            })
        );
        // TASK-077: a compression ask round-trips; an agent that does not
        // know it reads it as another ask (and answers `unsupported`).
        let compress = HubMsg::SessionRead {
            read_id: 3,
            session_id: "s".into(),
            ask: SessionAsk::Compress {
                text: "Анна: да".into(),
                limit: 4000,
            },
        };
        let line = encode(&compress);
        assert!(
            String::from_utf8_lossy(&line)
                .contains(r#""ask":{"kind":"compress","text":"Анна: да","limit":4000}"#)
        );
        assert_eq!(decode::<HubMsg>(&line), Ok(compress));
        // TASK-100: an items ask and its page round-trip; an item of a newer
        // adapter is read as another item.
        let items = HubMsg::SessionRead {
            read_id: 4,
            session_id: "s".into(),
            ask: SessionAsk::Items { from: 7 },
        };
        let line = encode(&items);
        assert!(String::from_utf8_lossy(&line).contains(r#""ask":{"kind":"items","from":7}"#));
        assert_eq!(decode::<HubMsg>(&line), Ok(items));
        let page = transcript::ItemPage {
            from: 7,
            to: 90,
            items: vec![transcript::Item {
                offset: 7,
                index: 0,
                at: Some("2026-11-27T10:00:00.000Z".into()),
                body: transcript::ItemBody::Notice {
                    kind: transcript::NoticeKind::Service,
                    text: "note".into(),
                },
            }],
            more: true,
            reset: false,
            missing: false,
        };
        let answer = AgentMsg::SessionAnswer {
            read_id: 4,
            answer: SessionAnswer::Items(page),
        };
        let line = encode(&answer);
        assert_eq!(decode::<AgentMsg>(&line), Ok(answer));
        let future = br#"{"v":1,"type":"session_answer","read_id":5,"answer":{"kind":"items","from":0,"to":9,"items":[{"offset":0,"index":0,"body":{"type":"future_x","a":1}}]}}"#;
        match decode::<AgentMsg>(future) {
            Ok(AgentMsg::SessionAnswer {
                answer: SessionAnswer::Items(page),
                ..
            }) => {
                assert_eq!(page.to, 9);
                assert_eq!(page.items[0].body, transcript::ItemBody::Other);
            }
            other => panic!("{other:?}"),
        }
        // TASK-102: an ask at a place, of the main log or a subagent's;
        // an agent before it reads it as another ask.
        for agent_id in [None, Some("a0000000000000002".to_owned())] {
            let at = HubMsg::SessionRead {
                read_id: 6,
                session_id: "s".into(),
                ask: SessionAsk::ItemsAt {
                    agent_id: agent_id.clone(),
                    at: transcript::PageAt::Before { to: Some(9) },
                },
            };
            let line = encode(&at);
            let text = String::from_utf8_lossy(&line).into_owned();
            assert!(
                text.contains(r#""kind":"items_at""#)
                    && text.contains(r#""at":{"dir":"before","to":9}"#),
                "{text}"
            );
            assert_eq!(text.contains("agent_id"), agent_id.is_some());
            assert_eq!(decode::<HubMsg>(&line), Ok(at));
        }
        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum OldAsk {
            Items {
                from: u64,
            },
            #[serde(other)]
            Other,
        }
        assert_eq!(
            serde_json::from_str::<OldAsk>(
                r#"{"kind":"items_at","agent_id":"a1","at":{"dir":"from","from":0}}"#
            )
            .unwrap(),
            OldAsk::Other
        );
        // The last piece of a text leaves `more` out.
        let last =
            br#"{"v":1,"type":"session_answer","read_id":2,"answer":{"kind":"text","text":"x"}}"#;
        assert_eq!(
            decode::<AgentMsg>(last),
            Ok(AgentMsg::SessionAnswer {
                read_id: 2,
                answer: SessionAnswer::Text {
                    text: "x".into(),
                    more: false
                }
            })
        );
    }

    #[test]
    fn errors_and_debug_never_show_the_secret() {
        let line = format!(r#"{{"v":1,"type":"register","session_id":7,"host":"{SECRET}"}}"#);
        let error = decode::<AgentMsg>(line.as_bytes()).unwrap_err();
        assert_eq!(error, WireError::Malformed);
        assert!(!format!("{error} {error:?}").contains(SECRET));
        let hello = AgentMsg::Hello { secret: secret() };
        assert!(!format!("{hello:?}").contains(SECRET));
        assert!(!format!("{:?}", secret()).contains(SECRET));
        let join = JoinPost {
            v: VERSION,
            code: SECRET.into(),
            name: "box".into(),
            role: Role::Agent,
        };
        assert!(!format!("{join:?}").contains(SECRET));
        let answer = JoinAnswer {
            device_id: "0123abcd".into(),
            name: "box".into(),
            secret: secret(),
            role: Role::Frontend,
            display_name: Some("Анна".into()),
        };
        let shown = format!("{answer:?}");
        assert!(
            !shown.contains(SECRET) && !shown.contains("Анна"),
            "{shown}"
        );
    }

    #[test]
    fn join_posts_round_trip_and_check_the_version() {
        let post = JoinPost {
            v: VERSION,
            code: "ABCD-EFGH-JKMN-PQRS".into(),
            name: "box".into(),
            role: Role::Agent,
        };
        assert_eq!(decode_join(&serde_json::to_vec(&post).unwrap()), Ok(post));
        assert_eq!(
            decode_join(br#"{"v":1,"code":"X"}"#).map(|post| post.name),
            Ok(String::new())
        );
        assert_eq!(
            decode_join(br#"{"v":2,"code":"X"}"#),
            Err(WireError::Version)
        );
        assert_eq!(decode_join(br#"{"v":1}"#), Err(WireError::Malformed));
        assert_eq!(decode_join(b"code"), Err(WireError::Malformed));
    }

    /// TASK-097: the role rides a join post and answer only for a
    /// frontend; an older client's body is an agent's.
    #[test]
    fn join_roles_round_trip_and_agents_look_as_before() {
        let post = JoinPost {
            v: VERSION,
            code: "ABCD-EFGH-JKMN-PQRS".into(),
            name: "box".into(),
            role: Role::Frontend,
        };
        let bytes = serde_json::to_vec(&post).unwrap();
        assert!(String::from_utf8_lossy(&bytes).contains(r#""role":"frontend""#));
        assert_eq!(decode_join(&bytes), Ok(post));
        let old = decode_join(br#"{"v":1,"code":"ABCD","name":"box"}"#).unwrap();
        assert_eq!(old.role, Role::Agent);
        let agent = serde_json::to_string(&old).unwrap();
        assert!(!agent.contains("role"), "{agent}");

        let answer = JoinAnswer {
            device_id: "0123abcd".into(),
            name: "box".into(),
            secret: secret(),
            role: Role::Agent,
            display_name: None,
        };
        let text = serde_json::to_string(&answer).unwrap();
        assert!(
            !text.contains("role") && !text.contains("display_name"),
            "{text}"
        );
        assert_eq!(serde_json::from_str::<JoinAnswer>(&text).unwrap(), answer);
        let frontend = JoinAnswer {
            role: Role::Frontend,
            display_name: Some("Анна".into()),
            ..answer
        };
        let text = serde_json::to_string(&frontend).unwrap();
        assert!(
            text.contains(r#""role":"frontend""#) && text.contains("Анна"),
            "{text}"
        );
        assert_eq!(serde_json::from_str::<JoinAnswer>(&text).unwrap(), frontend);
    }

    #[test]
    fn secret_rules_and_comparison() {
        assert_eq!(Secret::parse("short"), Err(SecretError::TooShort));
        assert_eq!(
            Secret::parse("has a space in it!!"),
            Err(SecretError::Charset)
        );
        assert_eq!(
            Secret::parse("кириллица-кириллица"),
            Err(SecretError::Charset)
        );
        let parsed = Secret::parse(&format!("  {SECRET}\n")).unwrap();
        assert_eq!(parsed.expose(), SECRET);
        assert!(parsed.matches(SECRET.as_bytes()));
        assert!(!parsed.matches(&SECRET.as_bytes()[1..]));
        assert!(!parsed.matches(b"0123456789abcdef-secreT"));
        assert!(!parsed.matches(b""));
    }

    #[tokio::test]
    async fn lines_are_read_one_at_a_time() {
        let mut reader = tokio::io::BufReader::new(&b"{\"a\":1}\n{\"b\":2}\ntail"[..]);
        let mut buf = Vec::new();
        read_line(&mut reader, &mut buf).await.unwrap();
        assert_eq!(buf, b"{\"a\":1}\n");
        buf.clear();
        read_line(&mut reader, &mut buf).await.unwrap();
        assert_eq!(buf, b"{\"b\":2}\n");
        buf.clear();
        // A line cut by EOF is a closed connection, not a message.
        assert_eq!(
            read_line(&mut reader, &mut buf).await,
            Err(WireError::Closed)
        );
        assert_eq!(
            read_line(&mut reader, &mut buf).await,
            Err(WireError::Closed)
        );
    }

    #[tokio::test]
    async fn a_cancelled_read_keeps_its_partial_line() {
        let (mut write, read) = tokio::io::duplex(64);
        let mut reader = tokio::io::BufReader::new(read);
        let mut buf = Vec::new();

        write.write_all(b"{\"a\":").await.unwrap();
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(20),
                read_line(&mut reader, &mut buf),
            )
            .await
            .is_err()
        );
        assert_eq!(buf, b"{\"a\":");

        write.write_all(b"1}\n").await.unwrap();
        read_line(&mut reader, &mut buf).await.unwrap();
        assert_eq!(buf, b"{\"a\":1}\n");
    }

    #[tokio::test]
    async fn an_endless_line_stops_at_the_limit() {
        // `repeat` never ends and never sends a newline.
        let mut reader = tokio::io::BufReader::new(tokio::io::repeat(b'a'));
        let mut buf = Vec::new();
        assert_eq!(
            read_line(&mut reader, &mut buf).await,
            Err(WireError::TooLong)
        );
        assert_eq!(buf.len(), MAX_LINE);
        assert!(buf.capacity() <= 2 * MAX_LINE, "{}", buf.capacity());

        let mut exact = vec![b'a'; MAX_LINE - 1];
        exact.push(b'\n');
        let mut reader = tokio::io::BufReader::new(&exact[..]);
        buf.clear();
        read_line(&mut reader, &mut buf).await.unwrap();
        assert_eq!(buf.len(), MAX_LINE);
    }

    #[test]
    fn hook_posts_round_trip_and_keep_their_event_id() {
        for event in hook_samples() {
            let post = HookPost::new(
                "box".into(),
                "s1".into(),
                "/w".into(),
                "/w/s1.jsonl".into(),
                event,
            );
            let body = serde_json::to_vec(&post).unwrap();
            let decoded = decode_hook(&body).unwrap();
            assert_eq!(decoded.event_id, post.event_id);
            assert_eq!(decoded, post);
            // No list: no key on the wire (an older hub never sees one).
            assert!(
                !String::from_utf8(body)
                    .unwrap()
                    .contains("live_claude_pids")
            );
            let mut listed = post.clone();
            listed.live_claude_pids = Some(vec![10, 42]);
            let body = serde_json::to_vec(&listed).unwrap();
            assert_eq!(decode_hook(&body).unwrap(), listed);
        }
    }

    #[test]
    fn bad_hook_bodies_are_typed_errors() {
        let id = EventId::new();
        let body = |v: Value| serde_json::to_vec(&v).unwrap();
        let base = |event: Value| json!({ "v": 1, "event_id": id.as_str(), "host": "h", "session_id": "s", "event": event });
        assert_eq!(
            decode_hook(&body(base(json!({ "type": "session_end" })))).map(|p| p.event),
            Ok(HookEvent::SessionEnd {
                reason: None,
                claude_pid: None,
            })
        );
        let mut v2 = base(json!({ "type": "stop" }));
        v2["v"] = json!(2);
        assert_eq!(decode_hook(&body(v2)), Err(WireError::Version));
        assert_eq!(
            decode_hook(&body(base(json!({ "type": "post_compact" })))),
            Err(WireError::UnknownKind)
        );
        // A compaction without its trigger is still one event.
        assert_eq!(
            decode_hook(&body(base(json!({ "type": "pre_compact" })))).map(|p| p.event),
            Ok(HookEvent::PreCompact { trigger: None })
        );
        assert_eq!(
            decode_hook(&body(base(json!({ "type": "subagent_start" })))),
            Err(WireError::Malformed)
        );
        let mut bad_id = base(json!({ "type": "stop" }));
        bad_id["event_id"] = json!("session-5e551017");
        assert_eq!(decode_hook(&body(bad_id)), Err(WireError::Malformed));
        assert_eq!(decode_hook(b"{"), Err(WireError::Malformed));
    }

    #[test]
    fn permission_posts_round_trip_and_check_the_version() {
        let post = PermissionPost {
            v: VERSION,
            host: "box".into(),
            session_id: "s".into(),
            tool_name: "Bash".into(),
            description: "d".into(),
            input_preview: "{}".into(),
        };
        let body = serde_json::to_vec(&post).unwrap();
        assert_eq!(decode_permission(&body), Ok(post));
        let short = br#"{"v":1,"host":"h","session_id":"s","tool_name":"Bash"}"#;
        assert_eq!(
            decode_permission(short).map(|p| p.description),
            Ok(String::new())
        );
        let v2 = br#"{"v":2,"host":"h","session_id":"s","tool_name":"Bash"}"#;
        assert_eq!(decode_permission(v2), Err(WireError::Version));
        assert_eq!(
            decode_permission(br#"{"v":1,"host":"h"}"#),
            Err(WireError::Malformed)
        );
        let answer = serde_json::to_string(&PermissionAnswer {
            behavior: Behavior::Deny,
        })
        .unwrap();
        assert_eq!(answer, r#"{"behavior":"deny"}"#);
    }

    #[test]
    fn question_posts_round_trip_and_are_checked() {
        let question = |text: &str, labels: &[&str]| AskedQuestion {
            question: text.into(),
            header: "H".into(),
            multi_select: false,
            options: labels
                .iter()
                .map(|label| AskedOption {
                    label: (*label).into(),
                    description: String::new(),
                })
                .collect(),
        };
        let post = QuestionPost {
            v: VERSION,
            host: "box".into(),
            session_id: "s".into(),
            questions: vec![question("Which?", &["A", "B"])],
        };
        let body = serde_json::to_vec(&post).unwrap();
        assert_eq!(decode_question(&body), Ok(post.clone()));
        let short = br#"{"v":1,"host":"h","session_id":"s","questions":[{"question":"Q","options":[{"label":"A"}]}]}"#;
        let decoded = decode_question(short).unwrap();
        assert_eq!(decoded.questions[0].header, "");
        assert!(!decoded.questions[0].multi_select);
        let mut v2 = serde_json::to_value(&post).unwrap();
        v2["v"] = json!(2);
        assert_eq!(
            decode_question(&serde_json::to_vec(&v2).unwrap()),
            Err(WireError::Version)
        );
        let many: Vec<String> = (0..=MAX_OPTIONS).map(|n| n.to_string()).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        for questions in [
            vec![],
            vec![question("Q", &["A"]); MAX_QUESTIONS + 1],
            vec![question(" ", &["A"])],
            vec![question("Q", &[])],
            vec![question("Q", &many)],
            vec![question("Q", &["A", " "])],
        ] {
            let bad = QuestionPost {
                questions,
                ..post.clone()
            };
            let body = serde_json::to_vec(&bad).unwrap();
            assert_eq!(decode_question(&body), Err(WireError::Malformed));
        }
        let answer = serde_json::to_string(&QuestionAnswer {
            answers: vec![
                Answered {
                    options: vec![0, 2],
                    text: Some("и свой".into()),
                },
                Answered {
                    options: vec![1],
                    text: None,
                },
            ],
        })
        .unwrap();
        assert_eq!(
            answer,
            r#"{"answers":[{"options":[0,2],"text":"и свой"},{"options":[1]}]}"#
        );
    }

    #[test]
    fn event_ids_are_fresh_hex() {
        let ids: HashSet<EventId> = (0..10_000).map(|_| EventId::new()).collect();
        assert_eq!(ids.len(), 10_000);
        for id in ids.iter().take(10) {
            assert!(EventId::try_from(id.as_str().to_owned()).is_ok());
        }
        assert!(EventId::try_from("A".repeat(32)).is_err());
        assert!(EventId::try_from("a".repeat(31)).is_err());
    }

    /// TASK-061: a channel record of the group goes on the wire as before
    /// (old hubs read it), a private one names itself, and an old agent's
    /// record reads as the group.
    #[test]
    fn a_channel_item_is_the_group_unless_it_says_private() {
        let group = StreamItem::Channel {
            message_id: 7,
            private: false,
            prompt_id: None,
            thread_id: None,
        };
        assert_eq!(
            serde_json::to_string(&group).unwrap(),
            r#"{"kind":"channel","message_id":7}"#
        );
        let private = StreamItem::Channel {
            message_id: 7,
            private: true,
            prompt_id: None,
            thread_id: None,
        };
        let bound = StreamItem::Channel {
            message_id: 7,
            private: true,
            prompt_id: Some("turn".into()),
            thread_id: Some(3),
        };
        assert_eq!(
            serde_json::to_string(&bound).unwrap(),
            r#"{"kind":"channel","message_id":7,"private":true,"prompt_id":"turn","thread_id":3}"#
        );
        let text = serde_json::to_string(&private).unwrap();
        assert_eq!(text, r#"{"kind":"channel","message_id":7,"private":true}"#);
        assert_eq!(serde_json::from_str::<StreamItem>(&text).unwrap(), private);
        assert_eq!(
            serde_json::from_str::<StreamItem>(r#"{"kind":"channel","message_id":7}"#).unwrap(),
            group
        );
    }

    #[test]
    fn file_reports_and_receipts_stay_compatible_with_version_one_peers() {
        // A legacy offer and answer keep exactly their old bytes.
        let old_offer = encode(&AgentMsg::FileOffer {
            transfer_id: 7,
            name: "a".into(),
            size: 3,
            caption: None,
            parts: Vec::new(),
            report: false,
        });
        assert_eq!(
            old_offer,
            b"{\"v\":1,\"type\":\"file_offer\",\"transfer_id\":7,\"name\":\"a\",\"size\":3}\n"
        );
        assert_eq!(
            decode::<AgentMsg>(old_offer.strip_suffix(b"\n").unwrap()),
            Ok(AgentMsg::FileOffer {
                transfer_id: 7,
                name: "a".into(),
                size: 3,
                caption: None,
                parts: Vec::new(),
                report: false,
            })
        );
        // Opt-in adds one field; an old hub ignores it as an unknown field.
        let report = encode(&AgentMsg::FileOffer {
            transfer_id: 7,
            name: "a".into(),
            size: 3,
            caption: None,
            parts: Vec::new(),
            report: true,
        });
        assert!(String::from_utf8_lossy(&report).contains(r#""report":true"#));
        let old_answer = encode(&HubMsg::FileAnswer {
            transfer_id: 7,
            outcome: FileOutcome::Sent,
            parts: Vec::new(),
            receipt: None,
        });
        assert!(!String::from_utf8_lossy(&old_answer).contains("receipt"));
        // A new receipt round-trips and true bits are the only ones encoded.
        let receipt = FileReceipt {
            is_final: true,
            parts: vec![
                FilePartReceipt {
                    confirmed: true,
                    rejected: true,
                    ..Default::default()
                },
                FilePartReceipt {
                    unknown: true,
                    ..Default::default()
                },
            ],
        };
        let line = encode(&HubMsg::FileAnswer {
            transfer_id: 9,
            outcome: FileOutcome::Other,
            parts: Vec::new(),
            receipt: Some(receipt.clone()),
        });
        let text = String::from_utf8_lossy(&line);
        assert!(text.contains(r#""final":true"#), "{text}");
        assert!(text.contains(r#""confirmed":true"#), "{text}");
        assert!(!text.contains(r#""pending":false"#), "{text}");
        assert_eq!(
            decode::<HubMsg>(line.strip_suffix(b"\n").unwrap()),
            Ok(HubMsg::FileAnswer {
                transfer_id: 9,
                outcome: FileOutcome::Other,
                parts: Vec::new(),
                receipt: Some(receipt),
            })
        );
        // An old hub's answer has no receipt field.
        assert_eq!(
            decode::<HubMsg>(br#"{"v":1,"type":"file_answer","transfer_id":1,"outcome":"sent"}"#),
            Ok(HubMsg::FileAnswer {
                transfer_id: 1,
                outcome: FileOutcome::Sent,
                parts: Vec::new(),
                receipt: None,
            })
        );
    }
}
