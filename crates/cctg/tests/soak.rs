//! Multi-slot routing soak (TASK-018), step 4 of the development plan.
//!
//! Five runs on one device: two concurrent top-level sessions in folder A, one
//! in folder B, a nested `claude -p` inside the first A session, and a fifth A
//! session that starts while the hub is down, after the first one ended. Three
//! topics are expected; the fifth session takes the freed `[host] A` slot with
//! one separator.
//!
//! Everything but Telegram and Claude Code is real: `cctg hook` and `cctg
//! agent` processes (home, state and `CLAUDE_CONFIG_DIR` in a temp dir), the
//! hub's `serve_hooks`, `serve_agents`, `Slots`, `Scheduler` and `updates::poll`.
//! Each session is a stand-in process named `claude(.exe)` (a copy of this
//! test binary) that runs its hooks and its agent as children, with the env
//! Claude Code sets (`CLAUDE_PID`, `CLAUDE_CODE_SESSION_ID`, ...). A launcher
//! starts it and exits, so the process tree above a top-level stand-in ends
//! there (as under a terminal) even when this test runs inside Claude Code;
//! the nested run's stand-in is a child of the first A stand-in, so the hook's
//! own process-tree walk (TASK-012) finds its parent.
//!
//! Telegram is a fake by default: it numbers topics and messages, answers
//! `editForumTopic` with a `forum_topic_edited` service update that reaches the
//! hub through the real `updates::poll`, and answers 429 on chosen stream
//! sends. `CCTG_SOAK_LIVE=1` runs the same scenario against the real bot
//! (`CCTG_SOAK_ENV`, default `<repo>/.env`; the hub must not run meanwhile).
//! There it touches only its own three topics, keeps ops on simulated
//! message ids local and deletes the topics at the end, also after a failed
//! check: see `docs/soak.md`.
//!
//! `CCTG_SOAK_STATUS=1` (fake Telegram only) runs the same scenario with the
//! hub's status settings (`status_every: Some(STATUS_EVERY)`, the default
//! stream timings) and pacing (`Limits::default()`), TASK-062. The fake then
//! keeps what each topic shows (sends add, edits and writes change, deletes
//! remove, user and service messages included), and at the end every topic
//! must end with its status message, nothing is pinned, every prompt and tool
//! line shows exactly once and in order, every answer is a loud message
//! of its own, and no status message sent or edited after the decisions
//! (there must be some in both prompts' topics) still shows a decided prompt.
//! Instead of planned 429s its fake answers 429 to any request into the group
//! beyond 20 in 60 s (TASK-068), and the run may see at most one.
//! Several minutes (20 requests a minute). In every fake mode a permission
//! prompt goes within three refills of the group's budget (+3 s) of its
//! request.
//!
//! `CCTG_SOAK_PRIVATE=1` (fake Telegram only, TASK-063) runs the status mode
//! with topics in private chats on: the one allowlisted user owns the
//! device, so every slot also shows in that user's private chat, the
//! primary view, and the group mirrors it; each chat has its own scheduler
//! (the group `Limits::default()`, the private chat `Limits::private()`).
//! The fake numbers topics and messages of both chats with one counter;
//! calls into the private chat show as `p_<kind>`. The planned 429s hit the
//! group only. Every check of the status mode then holds for the group
//! (the mirror) and for the private topics (the primary ones); the prompts
//! are pressed on their twins in the group, one message is written in the
//! private topic of A, and a 429 of the group holds back no call into the
//! private chat.
//!
//! `CCTG_SOAK_PRIVATE=brief` (TASK-078) is the private mode with the owner's
//! private topics on «Кратко» (a `registry.json` with that person is written
//! before the first hub starts) and the group on its default «Всё»: every
//! check expects no tool line in the private topics and every line in the
//! group's. Both private modes also check that the group, which has its own
//! turn stream, never falls behind (no `MIRROR_GAP_NOTICE`, the burst there
//! within the same 120 s), shows every line once and in order with its
//! status message last, and grows its turn messages by at most one write
//! per line; the report counts the requests into the group by kind:
//! `CCTG_SOAK_PRIVATE=brief cargo test -j 1 -p cctg --test soak -- --ignored`.
//!
//! Slow (about a minute), so it runs only when asked:
//! `cargo test -p cctg --test soak -- --ignored`.

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cctg::device::canonical_cwd;
use cctg::hub::api::{ApiError, BotApi, ForumTopic, Message};
use cctg::hub::chat::{Chat, GroupChat, PrivateChat};
use cctg::hub::config::{Allowlist, BotToken, Config};
use cctg::hub::ingress::{serve_agents, serve_hooks};
use cctg::hub::offset::OffsetStore;
use cctg::hub::registry::{
    Icons, RegistryStore, folder_name, nested_header, separator, topic_title,
};
use cctg::hub::scheduler::{
    BucketConfig, Delivery, Limits, Op, Outbox, Outcome, Scheduler, Transport,
};
use cctg::hub::slots::{Control, MIRROR_GAP_NOTICE, Options, Owners, STATUS_EVERY, Slots};
use cctg::hub::updates::{self, Inbound, Routed, ServiceKind, UpdateSource};
use cctg::wire::Secret;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// The id of the default group (TASK-069): the fake's, or the live run's
/// `CCTG_CHAT_ID`.
static GROUP_ID: AtomicI64 = AtomicI64::new(FAKE_CHAT);

/// The default group, as the hub names it.
fn group() -> Chat {
    Chat::Group(GroupChat::of(GROUP_ID.load(Ordering::SeqCst)))
}

mod common;

const SECRET: &str = "soak-secret-0123456789abcdef";
const HOST: &str = "soakbox";
const FAKE_CHAT: i64 = -1000000000001;
const FAKE_USER: i64 = 1001;
const BOT: i64 = 3003;
const ROLE: &str = "CCTG_SOAK_ROLE";
/// Ids of simulated user messages against the real chat start here; they
/// name no real message, so the ops that act on them stay local.
const SYNTHETIC_MESSAGE: i64 = 2_000_000_000;
/// Callback query ids of simulated button presses start with this.
const SYNTHETIC_QUERY: &str = "soak-";
/// Waits are this many times longer against the real bot (20 messages a
/// minute instead of the fake's fast bucket).
static SLOW: AtomicU64 = AtomicU64::new(1);
/// `CCTG_SOAK_PRIVATE`: calls into the private chat of `FAKE_USER` are
/// expected (TASK-063).
static PRIVATE: AtomicBool = AtomicBool::new(false);

const A1: &str = "a1a1a1a1-0000-4000-8000-000000000001";
const A2: &str = "a2a2a2a2-0000-4000-8000-000000000002";
const B1: &str = "b1b1b1b1-0000-4000-8000-000000000003";
const NESTED: &str = "ee0e0e0e-0000-4000-8000-000000000004";
const A5: &str = "a5a5a5a5-0000-4000-8000-000000000005";
/// The status of a session a permission prompt waits for (`status::render`).
const WAITING: &str = "❓ Ждёт разрешения";

fn short(session: &str) -> &str {
    &session[..8]
}

fn main() {
    match std::env::var(ROLE).as_deref() {
        Ok("launch") => return launch(),
        Ok("claude") => return stand_in(),
        _ => {}
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--list") {
        return;
    }
    if !args
        .iter()
        .any(|arg| arg == "--ignored" || arg == "--include-ignored")
    {
        println!("soak: skipped (slow); run `cargo test -p cctg --test soak -- --ignored`");
        return;
    }
    let live = std::env::var("CCTG_SOAK_LIVE").is_ok_and(|value| value == "1");
    // `brief` (TASK-078): the private mode with the owner's topics on «Кратко».
    let private_mode = std::env::var("CCTG_SOAK_PRIVATE").unwrap_or_default();
    let brief = private_mode == "brief";
    let private = private_mode == "1" || brief;
    // The private mode is the status mode with private chats on.
    let status = private || std::env::var("CCTG_SOAK_STATUS").is_ok_and(|value| value == "1");
    assert!(
        !(live && status),
        "CCTG_SOAK_STATUS and CCTG_SOAK_PRIVATE run against the fake Telegram only"
    );
    PRIVATE.store(private, Ordering::SeqCst);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("runtime");
    let report = runtime.block_on(soak(live, status, private, brief));
    println!("{report}");
    if let Ok(path) = std::env::var("CCTG_SOAK_REPORT") {
        std::fs::write(path, &report).expect("write the report");
    }
    println!("soak: ok");
}

// ------------------------------------------------------------ stand-in side

/// The launcher: starts the stand-in with this process's stdio and exits at
/// once, so the stand-in's parent is gone before any hook walks the tree.
#[expect(
    clippy::zombie_processes,
    reason = "the launcher exits at once; the harness talks to the stand-in"
)]
fn launch() {
    common::spawn(
        Command::new(std::env::current_exe().expect("own path"))
            .env(ROLE, "claude")
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::null()),
    )
    .expect("start the stand-in");
}

fn out(session: &str, mut line: Value) {
    line["session"] = session.into();
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "@@{line}");
    let _ = stdout.flush();
}

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_default()
}

/// A Claude Code stand-in: commands on stdin (one JSON object per line),
/// results and the agent's JSON-RPC output on stdout as `@@<json>` lines.
/// With `SOAK_SCRIPT` it runs those hooks and exits (a nested `claude -p`).
fn stand_in() {
    let session = env("SOAK_SESSION");
    let cctg = env("SOAK_CCTG");
    let prepare = |command: &mut Command| {
        command
            .env("CLAUDE_PID", std::process::id().to_string())
            .env("CLAUDE_CODE_SESSION_ID", &session)
            .env("CLAUDE_CODE_ENTRYPOINT", env("SOAK_ENTRYPOINT"))
            .env("CLAUDECODE", "1")
            .env_remove(ROLE)
            .env_remove("SOAK_SCRIPT")
            .current_dir(env("SOAK_CWD"));
    };
    let hook = |event: &str, input: &Value| {
        let started = Instant::now();
        let mut command = Command::new(&cctg);
        prepare(&mut command);
        let child = common::spawn(
            command
                .args(["hook", event])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        );
        let Ok(mut child) = child else {
            return json!({"hook": event, "error": "spawn"});
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(input.to_string().as_bytes());
        }
        let output = child.wait_with_output();
        let (stdout, stderr) = output
            .map(|output| {
                (
                    String::from_utf8_lossy(&output.stdout).into_owned(),
                    String::from_utf8_lossy(&output.stderr).into_owned(),
                )
            })
            .unwrap_or_default();
        json!({
            "hook": event,
            "ms": started.elapsed().as_millis() as u64,
            "stdout": stdout,
            "stderr": stderr,
        })
    };
    if let Ok(script) = std::env::var("SOAK_SCRIPT") {
        let items: Vec<Value> = serde_json::from_str(&script).unwrap_or_default();
        for item in items {
            if let Some(ms) = item["sleep_ms"].as_u64() {
                std::thread::sleep(Duration::from_millis(ms));
            } else if let Some(event) = item["hook"].as_str() {
                out(&session, hook(event, &item["input"]));
            }
        }
        return;
    }
    out(&session, json!({"ready": std::process::id()}));
    let mut agent: Option<(Child, ChildStdin)> = None;
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(command) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(event) = command["hook"].as_str() {
            out(&session, hook(event, &command["input"]));
        } else if command.get("agent").is_some() {
            let mut spawn = Command::new(&cctg);
            prepare(&mut spawn);
            let mut child = common::spawn(
                spawn
                    .arg("agent")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null()),
            )
            .expect("start cctg agent");
            let stdin = child.stdin.take().expect("agent stdin");
            let stdout = child.stdout.take().expect("agent stdout");
            let session = session.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    if let Ok(rpc) = serde_json::from_str::<Value>(&line) {
                        out(&session, json!({"agent": rpc}));
                    }
                }
            });
            agent = Some((child, stdin));
        } else if let Some(rpc) = command.get("rpc") {
            if let Some((_, stdin)) = agent.as_mut() {
                let _ = writeln!(stdin, "{rpc}");
                let _ = stdin.flush();
            }
        } else if let Some(nest) = command.get("nest") {
            let nested = nest["session"].as_str().unwrap_or_default().to_owned();
            let mut child = common::spawn(
                Command::new(std::env::current_exe().expect("own path"))
                    .env(ROLE, "claude")
                    .env("SOAK_SESSION", &nested)
                    .env("SOAK_ENTRYPOINT", "sdk-cli")
                    .env("SOAK_SCRIPT", nest["script"].to_string())
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null()),
            )
            .expect("start the nested stand-in");
            let stdout = child.stdout.take().expect("nested stdout");
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let mut stdout = std::io::stdout().lock();
                let _ = writeln!(stdout, "{line}");
                let _ = stdout.flush();
            }
            let _ = child.wait();
            out(&session, json!({"nest_done": nested}));
        } else if command.get("exit").is_some() {
            break;
        }
    }
    // Claude Code closes the agent's stdin when the session ends.
    if let Some((mut child, stdin)) = agent {
        drop(stdin);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

// ------------------------------------------------------------ harness side

/// One simulated session: its folder, transcript and stand-in.
struct Sim {
    id: &'static str,
    cwd: String,
    transcript: PathBuf,
    stdin: Option<ChildStdin>,
    pid: u32,
    /// Every `@@` line of this stand-in (the nested run's too).
    lines: Arc<Mutex<Vec<Value>>>,
}

impl Sim {
    fn send(&mut self, command: Value) {
        let stdin = self.stdin.as_mut().expect("stand-in running");
        writeln!(stdin, "{command}").expect("stand-in stdin");
        stdin.flush().expect("stand-in stdin");
    }

    fn lines_of(&self, session: &str) -> Vec<Value> {
        self.lines
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line["session"] == session)
            .cloned()
            .collect()
    }

    fn hooks_done(&self, session: &str) -> Vec<Value> {
        self.lines_of(session)
            .into_iter()
            .filter(|line| line.get("hook").is_some())
            .collect()
    }

    fn input(&self, event: &str, extra: Value) -> Value {
        let mut input = json!({
            "session_id": self.id,
            "cwd": self.cwd,
            "transcript_path": self.transcript.to_string_lossy(),
            "hook_event_name": event,
        });
        if let (Some(input), Some(extra)) = (input.as_object_mut(), extra.as_object()) {
            input.extend(extra.clone());
        }
        input
    }

    /// Runs one hook in the stand-in and waits for it; returns its result.
    async fn hook(&mut self, event: &str, extra: Value) -> Value {
        let before = self.hooks_done(self.id).len();
        let input = self.input(event, extra);
        self.send(json!({"hook": event, "input": input}));
        let id = self.id;
        wait_for(&format!("{event} hook of {}", short(id)), 20, || {
            self.hooks_done(id).len() > before
        })
        .await;
        let done = self.hooks_done(id).pop().expect("hook result");
        assert_eq!(done["stdout"], "", "a hook never writes stdout");
        assert!(
            !done["stderr"].as_str().unwrap_or_default().contains(SECRET),
            "{done}"
        );
        done
    }

    fn start_agent(&mut self) {
        self.send(json!({"agent": true}));
        self.rpc(json!({"jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {"protocolVersion": "2025-11-25"}}));
        self.rpc(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    }

    fn rpc(&mut self, rpc: Value) {
        self.send(json!({"rpc": rpc}));
    }

    /// JSON-RPC lines the session's agent wrote.
    fn agent_out(&self) -> Vec<Value> {
        self.lines_of(self.id)
            .into_iter()
            .filter_map(|line| line.get("agent").cloned())
            .collect()
    }

    fn inbound(&self) -> Vec<String> {
        self.agent_out()
            .into_iter()
            .filter(|rpc| rpc["method"] == "notifications/claude/channel")
            .map(|rpc| {
                rpc["params"]["content"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect()
    }

    fn verdicts(&self) -> Vec<(String, String)> {
        self.agent_out()
            .into_iter()
            .filter(|rpc| rpc["method"] == "notifications/claude/channel/permission")
            .map(|rpc| {
                (
                    rpc["params"]["request_id"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    rpc["params"]["behavior"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                )
            })
            .collect()
    }

    fn append(&self, text: &str) {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.transcript)
            .expect("transcript");
        file.write_all(text.as_bytes()).expect("transcript write");
    }

    /// The session ends: the stand-in closes its agent and exits.
    fn close(&mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = writeln!(stdin, "{}", json!({"exit": true}));
        }
    }
}

impl Drop for Sim {
    fn drop(&mut self) {
        self.close();
    }
}

fn prompt_line(text: &str) -> String {
    format!(
        "{}\n",
        json!({"type":"user","isMeta":false,"message":{"role":"user","content":text}})
    )
}

fn tool_lines(id: &str, description: &str) -> String {
    let call = json!({"type":"assistant","message":{"role":"assistant","stop_reason":"tool_use",
        "content":[{"type":"tool_use","id":id,"name":"Bash","input":{"command":"true","description":description}}]}});
    let result = json!({"type":"user","message":{"role":"user",
        "content":[{"type":"tool_result","tool_use_id":id,"content":"ok","is_error":false}]}});
    format!("{call}\n{result}\n")
}

async fn wait_for(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs * SLOW.load(Ordering::Relaxed));
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

// ------------------------------------------------------------ Telegram

#[derive(Debug, Clone)]
struct Call {
    at: Instant,
    run: usize,
    kind: &'static str,
    thread: Option<i64>,
    text: String,
    /// The message id Telegram gave (sends), or the one acted on.
    message_id: Option<i64>,
    outcome: &'static str,
    /// A 429's `retry_after`.
    wait: Duration,
}

/// The chat of the owner, `FAKE_USER` (TASK-063).
fn owner_chat() -> Chat {
    Chat::Private(PrivateChat::of_user(FAKE_USER))
}

/// The kind of a call into the owner's private chat (TASK-063).
fn private_kind(kind: &'static str) -> &'static str {
    match kind {
        "send" => "p_send",
        "permission" => "p_permission",
        "document" => "p_document",
        "photo" => "p_photo",
        "album" => "p_album",
        "stream" => "p_stream",
        "write" => "p_write",
        "edit" => "p_edit",
        "react" => "p_react",
        "delete" => "p_delete",
        "unpin" => "p_unpin",
        "pin" => "p_pin",
        "delete_topic" => "p_delete_topic",
        "create_topic" => "p_create_topic",
        "edit_topic" => "p_edit_topic",
        _ => panic!("unclassified private call"),
    }
}

/// A call of the private chat's kinds (`p_*`).
fn private(kind: &str) -> bool {
    kind.starts_with("p_")
}

/// Two prompts plus the preceding debounced line, with the link/actor
/// allowance described in phase 4. Both gates must admit each attempt.
fn prompt_bound(limits: Limits) -> Duration {
    let interval = |bucket: BucketConfig| bucket.refill_every.max(bucket.min_gap);
    let messages = interval(limits.messages);
    let slowest = limits
        .group
        .map_or(messages, |all| messages.max(interval(all)));
    slowest * 3 + Duration::from_secs(3)
}

/// The capacity-one private gate has no burst allowance. For spacing d,
/// at most ceil(window / d) starts fit in a half-open window. The fake
/// records attempt starts, including refusals, not only delivered messages.
fn private_attempts(calls: &[Call], bucket: BucketConfig) -> usize {
    assert_eq!(bucket.capacity, 1);
    let gap = bucket.min_gap.max(bucket.refill_every);
    let minute = Duration::from_secs(60);
    let allowed = minute.as_nanos().div_ceil(gap.as_nanos()) as usize;
    let attempts: Vec<_> = calls.iter().filter(|call| private(call.kind)).collect();
    assert!(!attempts.is_empty());
    for (i, start) in attempts.iter().enumerate() {
        if let Some(next) = attempts.get(i + 1)
            && next.run == start.run
        {
            // Same recording jitter allowance as the group check below.
            assert!(
                next.at.duration_since(start.at) + Duration::from_millis(5) >= gap,
                "private attempts closer than {gap:?}"
            );
        }
        if let Some(end) = attempts.get(i + allowed)
            && end.run == start.run
        {
            assert!(
                end.at.duration_since(start.at) >= minute,
                "more than {allowed} private attempts in 60 s"
            );
        }
    }
    attempts.len()
}

fn describe(op: &Op) -> (&'static str, Option<i64>, String, Option<i64>) {
    // TASK-063: with private chats on, the owner's chat is the second chat
    // the hub writes to; any other private chat is a crossed route.
    if PRIVATE.load(Ordering::SeqCst) && op.chat() == Some(owner_chat()) {
        let mut in_group = op.clone();
        match &mut in_group {
            Op::Send { chat, .. }
            | Op::SendDocument { chat, .. }
            | Op::SendPhoto { chat, .. }
            | Op::SendAlbum { chat, .. }
            | Op::Edit { chat, .. }
            | Op::Delete { chat, .. }
            | Op::Unpin { chat, .. }
            | Op::Pin { chat, .. }
            | Op::CreateTopic { chat, .. }
            | Op::EditTopic { chat, .. }
            | Op::DeleteTopic { chat, .. }
            | Op::Stream { chat, .. }
            | Op::React { chat, .. } => *chat = group(),
            Op::AnswerCallback { .. } => {}
        }
        let (kind, thread, text, message) = describe(&in_group);
        return (private_kind(kind), thread, text, message);
    }
    match op {
        Op::Send {
            chat: Chat::Group(_),
            thread_id,
            text,
            permission,
            ..
        } => (
            if *permission { "permission" } else { "send" },
            *thread_id,
            text.clone(),
            None,
        ),
        Op::SendDocument {
            chat: Chat::Group(_),
            thread_id,
            document,
            ..
        } => ("document", *thread_id, document.file_name.clone(), None),
        Op::SendPhoto {
            chat: Chat::Group(_),
            thread_id,
            document,
            ..
        } => ("photo", *thread_id, document.file_name.clone(), None),
        Op::SendAlbum {
            chat: Chat::Group(_),
            thread_id,
            items,
            ..
        } => (
            "album",
            *thread_id,
            items
                .iter()
                .map(|item| item.file_name.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            None,
        ),
        Op::Stream {
            chat: Chat::Group(_),
            thread_id,
            text,
            into: None,
            ..
        } => ("stream", Some(*thread_id), text.clone(), None),
        // TASK-062: turn content written into a message of the topic.
        Op::Stream {
            chat: Chat::Group(_),
            thread_id,
            text,
            into: Some(message_id),
            ..
        } => ("write", Some(*thread_id), text.clone(), Some(*message_id)),
        Op::Edit {
            chat: Chat::Group(_),
            message_id,
            text,
            ..
        } => ("edit", None, text.clone(), Some(*message_id)),
        Op::React {
            chat: Chat::Group(_),
            message_id,
            emoji,
        } => ("react", None, emoji.clone(), Some(*message_id)),
        Op::AnswerCallback { query_id, .. } => ("callback", None, query_id.clone(), None),
        Op::Delete {
            chat: Chat::Group(_),
            message_id,
        } => ("delete", None, String::new(), Some(*message_id)),
        Op::Unpin {
            chat: Chat::Group(_),
            message_id,
        } => ("unpin", None, String::new(), Some(*message_id)),
        Op::Pin {
            chat: Chat::Group(_),
            message_id,
        } => ("pin", None, String::new(), Some(*message_id)),
        Op::CreateTopic {
            chat: Chat::Group(_),
            name,
            ..
        } => ("create_topic", None, name.clone(), None),
        Op::EditTopic {
            chat: Chat::Group(_),
            thread_id,
            name,
            icon_custom_emoji_id,
        } => (
            "edit_topic",
            Some(*thread_id),
            format!(
                "{}|{}",
                name.clone().unwrap_or_default(),
                icon_custom_emoji_id.clone().unwrap_or_default()
            ),
            None,
        ),
        Op::DeleteTopic {
            chat: Chat::Group(_),
            thread_id,
        } => ("delete_topic", Some(*thread_id), String::new(), None),
        // TASK-061: a hub without private chats writes only to the group.
        other => panic!("an op outside the group: {other:?}"),
    }
}

/// The Telegram side: a fake, or the real bot with every call recorded.
struct Tg {
    live: Option<BotApi>,
    calls: Mutex<Vec<Call>>,
    run: AtomicUsize,
    next_topic: AtomicI64,
    next_message: AtomicI64,
    /// Stream sends still to go before each planned 429.
    flood: Mutex<VecDeque<usize>>,
    streams_seen: AtomicUsize,
    retry_after: Duration,
    /// Status mode (TASK-068): at most this many requests into the group
    /// (every method but callback answers, which go to the user) in any
    /// 60 s; the next one gets a 429 until the oldest leaves the window.
    group_limit: Option<usize>,
    /// When the group's requests Telegram took went, oldest first.
    group_requests: Mutex<VecDeque<Instant>>,
    updates: Updates,
    /// `forum_topic_edited` service messages Telegram showed: (thread, id).
    service: Mutex<Vec<(Option<i64>, i64)>>,
    /// Fake only: what each topic shows, oldest first.
    topics: Mutex<BTreeMap<Option<i64>, Vec<Shown>>>,
}

/// A message a topic of the fake shows (TASK-062).
#[derive(Debug, Clone)]
struct Shown {
    id: i64,
    text: String,
    by: By,
    /// Sent as a status message (buttons, not a prompt, silent) and not
    /// written into since.
    status: bool,
    /// Sent with a sound.
    loud: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum By {
    Bot,
    User,
    Service,
}

fn not_found(what: &str) -> Delivery {
    Err(ApiError::Telegram {
        code: 400,
        description: format!("Bad Request: message to {what} not found"),
    })
}

impl Tg {
    /// What the topic shows, oldest first.
    fn topic(&self, thread: i64) -> Vec<Shown> {
        self.topics
            .lock()
            .unwrap()
            .get(&Some(thread))
            .cloned()
            .unwrap_or_default()
    }

    fn show(&self, thread: Option<i64>, text: &str, by: By, status: bool, loud: bool) -> i64 {
        let id = self.next_message.fetch_add(1, Ordering::SeqCst);
        self.topics
            .lock()
            .unwrap()
            .entry(thread)
            .or_default()
            .push(Shown {
                id,
                text: text.to_owned(),
                by,
                status,
                loud,
            });
        id
    }

    /// A user's message in a topic: its id, numbered with the bot's.
    fn user_message(&self, thread: i64, text: &str) -> i64 {
        self.show(Some(thread), text, By::User, false, false)
    }

    /// Changes the text of a shown message; `false` when it is not there.
    fn rewrite(&self, message_id: i64, text: &str, turn_content: bool) -> bool {
        let mut topics = self.topics.lock().unwrap();
        let Some(message) = topics
            .values_mut()
            .flatten()
            .find(|message| message.id == message_id)
        else {
            return false;
        };
        message.text = text.to_owned();
        if turn_content {
            message.status = false;
        }
        true
    }

    fn remove(&self, message_id: i64) -> bool {
        let mut topics = self.topics.lock().unwrap();
        topics.values_mut().any(|messages| {
            let before = messages.len();
            messages.retain(|message| message.id != message_id);
            messages.len() < before
        })
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn count(&self, kind: &str) -> usize {
        self.calls()
            .iter()
            .filter(|call| call.kind == kind && call.outcome == "ok")
            .count()
    }

    /// Accepted message texts (sends, prompts, stream lines) of a topic.
    fn texts(&self, thread: i64) -> Vec<String> {
        self.calls()
            .into_iter()
            .filter(|call| {
                call.thread == Some(thread)
                    && call.outcome == "ok"
                    && matches!(
                        call.kind,
                        "send"
                            | "permission"
                            | "stream"
                            | "write"
                            | "p_send"
                            | "p_permission"
                            | "p_stream"
                            | "p_write"
                    )
            })
            .flat_map(|call| call.text.lines().map(str::to_owned).collect::<Vec<_>>())
            .collect()
    }

    /// Status mode: a 429 when `group_limit` requests went in the 60 s
    /// before `at`, with a `retry_after` (whole seconds, as Telegram's) that
    /// ends when the oldest of them leaves the window; else `at` counts.
    /// Only requests into the group count (TASK-063: a private chat has its
    /// own limit, which this fake does not enforce).
    fn group_flood(&self, op: &Op, at: Instant) -> Option<Duration> {
        let limit = self.group_limit?;
        if op.chat() != Some(group()) {
            return None;
        }
        let window = Duration::from_secs(60);
        let mut requests = self.group_requests.lock().unwrap();
        while requests
            .front()
            .is_some_and(|first| at.duration_since(*first) >= window)
        {
            requests.pop_front();
        }
        if requests.len() >= limit {
            let free = window.saturating_sub(at.duration_since(requests[0]));
            return Some(Duration::from_secs(free.as_secs() + 1));
        }
        requests.push_back(at);
        None
    }

    fn arm_flood(&self, after_streams: &[usize]) {
        let seen = self.streams_seen.load(Ordering::SeqCst);
        self.flood
            .lock()
            .unwrap()
            .extend(after_streams.iter().map(|n| seen + n));
    }

    fn fake_execute(&self, op: &Op) -> Delivery {
        let sent = |id| {
            Ok(Outcome::Sent(Message {
                message_id: id,
                ..Message::default()
            }))
        };
        match op {
            Op::CreateTopic { name, .. } => Ok(Outcome::Topic(ForumTopic {
                message_thread_id: self.next_topic.fetch_add(1, Ordering::SeqCst),
                name: name.clone(),
                icon_custom_emoji_id: None,
            })),
            Op::Stream {
                chat,
                thread_id,
                text,
                notify,
                into,
                ..
            } => {
                // The planned 429s hit the group (TASK-063: its pause must
                // not hold the private chat back).
                if *chat == group() {
                    let seen = self.streams_seen.fetch_add(1, Ordering::SeqCst) + 1;
                    let mut flood = self.flood.lock().unwrap();
                    if flood.front() == Some(&seen) {
                        flood.pop_front();
                        return Err(ApiError::RetryAfter(self.retry_after));
                    }
                }
                match into {
                    None => sent(self.show(Some(*thread_id), text, By::Bot, false, *notify)),
                    Some(id) if self.rewrite(*id, text, true) => sent(*id),
                    Some(_) => not_found("edit"),
                }
            }
            Op::Send {
                thread_id,
                text,
                reply_markup,
                permission,
                notify,
                ..
            } => {
                let status = reply_markup.is_some() && !permission && !notify;
                sent(self.show(*thread_id, text, By::Bot, status, *notify))
            }
            Op::SendDocument {
                thread_id,
                document,
                notify,
                ..
            } => sent(self.show(
                *thread_id,
                &format!("[document {}]", document.file_name),
                By::Bot,
                false,
                *notify,
            )),
            Op::Edit {
                message_id, text, ..
            } => {
                if self.rewrite(*message_id, text, false) {
                    Ok(Outcome::Done)
                } else {
                    not_found("edit")
                }
            }
            Op::Delete { message_id, .. } => {
                if self.remove(*message_id) {
                    Ok(Outcome::Done)
                } else {
                    not_found("delete")
                }
            }
            Op::EditTopic {
                chat, thread_id, ..
            } => {
                // Telegram posts a service message into the topic.
                let id = self.show(
                    Some(*thread_id),
                    "[topic edited]",
                    By::Service,
                    false,
                    false,
                );
                self.service.lock().unwrap().push((Some(*thread_id), id));
                self.updates.push(json!({"message": {
                    "message_id": id, "message_thread_id": thread_id, "is_topic_message": true,
                    "date": 1, "chat": chat_json(*chat),
                    "from": {"id": BOT, "is_bot": true, "first_name": "bot"},
                    "forum_topic_edited": {"name": "x"},
                }}));
                Ok(Outcome::Done)
            }
            _ => Ok(Outcome::Done),
        }
    }
}

/// The `chat` of an update of the fake: the group, or the owner's private
/// chat (its id is the user's).
fn chat_json(chat: Chat) -> Value {
    match chat {
        Chat::Group(_) => json!({"id": FAKE_CHAT, "type": "supergroup", "is_forum": true}),
        Chat::Private(_) => json!({"id": FAKE_USER, "type": "private", "first_name": "u"}),
    }
}

/// Ops on a simulated user message or button press. Against the real chat
/// they are answered here and never sent: their ids name nothing real.
fn synthetic(op: &Op) -> bool {
    match op {
        Op::React { message_id, .. } => *message_id >= SYNTHETIC_MESSAGE,
        Op::AnswerCallback { query_id, .. } => query_id.starts_with(SYNTHETIC_QUERY),
        _ => false,
    }
}

impl Transport for Tg {
    async fn execute(&self, op: &Op) -> Delivery {
        let at = Instant::now();
        let local = self.live.is_some() && synthetic(op);
        let result = match &self.live {
            Some(_) if local => Ok(Outcome::Done),
            Some(api) => api.execute(op).await,
            None => match self.group_flood(op, at) {
                Some(wait) => Err(ApiError::RetryAfter(wait)),
                None => self.fake_execute(op),
            },
        };
        let (kind, thread, text, acted_on) = describe(op);
        let message_id = match &result {
            Ok(Outcome::Sent(message)) => Some(message.message_id),
            Ok(Outcome::Topic(topic)) => Some(topic.message_thread_id),
            _ => acted_on,
        };
        let wait = match &result {
            Err(ApiError::RetryAfter(wait)) => *wait,
            _ => Duration::ZERO,
        };
        let outcome = match &result {
            Ok(_) if local => "synthetic",
            Ok(_) => "ok",
            Err(ApiError::RetryAfter(_)) => "429",
            Err(_) => "error",
        };
        self.calls.lock().unwrap().push(Call {
            at,
            run: self.run.load(Ordering::SeqCst),
            kind,
            thread,
            text,
            message_id,
            outcome,
            wait,
        });
        result
    }
}

/// Updates the fake Telegram has for `getUpdates`.
#[derive(Clone)]
struct Updates {
    tx: mpsc::UnboundedSender<Value>,
    rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<Value>>>,
    next: Arc<AtomicI64>,
}

impl Updates {
    fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            tx,
            rx: Arc::new(tokio::sync::Mutex::new(rx)),
            next: Arc::new(AtomicI64::new(1)),
        }
    }

    fn push(&self, mut update: Value) {
        update["update_id"] = self.next.fetch_add(1, Ordering::SeqCst).into();
        let _ = self.tx.send(update);
    }
}

impl UpdateSource for Updates {
    async fn get_updates(&self, _: Option<i64>, _: Duration) -> Result<Vec<Value>, ApiError> {
        let mut rx = self.rx.lock().await;
        let Some(first) = rx.recv().await else {
            return std::future::pending().await;
        };
        let mut batch = vec![first];
        while let Ok(more) = rx.try_recv() {
            batch.push(more);
        }
        Ok(batch)
    }
}

// ------------------------------------------------------------ hub

struct Soak {
    live: bool,
    /// `CCTG_SOAK_STATUS`: the hub's status settings and pacing (TASK-062).
    status: bool,
    /// `CCTG_SOAK_PRIVATE`: private chats on (TASK-063).
    private: bool,
    /// `CCTG_SOAK_PRIVATE=brief`: the owner's private topics on «Кратко»
    /// (TASK-078).
    brief: bool,
    /// Live only: for deleting this run's topics at the end.
    /// Live only, with the group's id.
    token: Option<(BotToken, i64)>,
    root: PathBuf,
    home: PathBuf,
    config_dir: PathBuf,
    state: PathBuf,
    bin: PathBuf,
    agent_port: u16,
    hook_port: u16,
    tg: Arc<Tg>,
    limits: Limits,
    options: Options,
    allowlist: Allowlist,
    /// Live only: ids of simulated user messages.
    next_message: AtomicI64,
}

struct Hub {
    control: mpsc::UnboundedSender<Control>,
    tasks: Vec<JoinHandle<()>>,
}

/// Stopping the hub (also when a failed assertion unwinds the scenario)
/// aborts its tasks, so nothing of it outlives the run.
impl Drop for Hub {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

async fn bind(port: u16) -> TcpListener {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match TcpListener::bind(("127.0.0.1", port)).await {
            Ok(listener) => return listener,
            Err(error) => {
                assert!(Instant::now() < deadline, "rebind {port}: {error}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

impl Soak {
    async fn start_hub(&self, run: usize) -> Hub {
        self.tg.run.store(run, Ordering::SeqCst);
        let agents_listener = bind(self.agent_port).await;
        let hooks_listener = bind(self.hook_port).await;
        let mut tasks = Vec::new();
        // A scheduler per chat with private chats on (TASK-063), as the hub.
        let outbox = if self.private {
            Outbox::per_chat(self.tg.clone(), self.limits, Limits::private())
        } else {
            let (scheduler, outbox) = Scheduler::new(self.tg.clone(), self.limits);
            tasks.push(tokio::spawn(scheduler.run()));
            outbox
        };
        let store = RegistryStore::open(&self.state).expect("registry store");
        let registry = store
            .load(GroupChat::of(GROUP_ID.load(Ordering::SeqCst)))
            .expect("registry loads");
        let slots = Slots::new(registry, store, outbox, self.options.clone());
        let (agents, agents_rx) = mpsc::channel(256);
        let (hooks, hooks_rx) = mpsc::channel(256);
        let (control, control_rx) = mpsc::unbounded_channel();
        let secret = Secret::parse(SECRET).expect("secret");
        tasks.extend([
            tokio::spawn(slots.run(agents_rx, hooks_rx, control_rx)),
            tokio::spawn(serve_agents(agents_listener, secret.clone(), agents)),
            tokio::spawn(serve_hooks(hooks_listener, secret, hooks)),
        ]);
        let offsets = OffsetStore::open(&self.state).expect("offset store");
        let groups = self.options.groups.clone();
        let (allowlist, tg, router) = (self.allowlist.clone(), self.tg.clone(), control.clone());
        let live = self.live;
        let route = move |routed: Routed| match routed {
            Routed::Service(service) if service.kind == ServiceKind::TopicEdited => {
                if live {
                    tg.service
                        .lock()
                        .unwrap()
                        .push((service.thread_id, service.message_id));
                }
                let _ = router.send(Control::TopicEdited {
                    chat: service.chat,
                    thread_id: service.thread_id,
                    message_id: service.message_id,
                });
            }
            // Live: only service messages; the harness speaks for the user.
            Routed::Input(input) if !live => {
                let _ = router.send(Control::Message(input));
            }
            Routed::Callback(input) if !live => {
                let _ = router.send(Control::Callback(input));
            }
            _ => {}
        };
        tasks.push(match &self.tg.live {
            Some(_) => {
                let tg = self.tg.clone();
                tokio::spawn(async move {
                    let api = tg.live.as_ref().expect("live api");
                    updates::poll(api, &groups, &allowlist, &offsets, route).await;
                })
            }
            None => {
                let source = self.tg.updates.clone();
                let private = self.private;
                tokio::spawn(async move {
                    updates::poll_until(
                        &source,
                        &groups,
                        &allowlist,
                        private,
                        &offsets,
                        route,
                        std::future::pending(),
                    )
                    .await;
                })
            }
        });
        Hub { control, tasks }
    }

    /// A user message in a topic.
    fn say(&self, hub: &Hub, thread: i64, text: &str) -> i64 {
        self.say_in(hub, group(), thread, text)
    }

    /// A user message in a topic of `chat` (TASK-063: the owner's private
    /// chat too).
    fn say_in(&self, hub: &Hub, in_chat: Chat, thread: i64, text: &str) -> i64 {
        if self.live {
            let message_id = self.next_message.fetch_add(1, Ordering::SeqCst);
            let _ = hub.control.send(Control::Message(Inbound {
                display_name: None,
                chat: group(),
                sender: cctg::hub::chat::PrivateChat::of_user(1001),
                message_id,
                thread_id: Some(thread),
                text: Some(text.to_owned()),
                reply_to: None,
                quote: None,
                forwarded: false,
                media: None,
                from_name: None,
                from_username: false,
                author: None,
                reply_from: None,
            }));
            return message_id;
        }
        // The fake numbers it with the bot's messages and shows it.
        let message_id = self.tg.user_message(thread, text);
        let chat = chat_json(in_chat);
        self.tg.updates.push(json!({"message": {
            "message_id": message_id, "message_thread_id": thread, "is_topic_message": true,
            "date": 1, "chat": chat, "text": text,
            "from": {"id": FAKE_USER, "is_bot": false, "first_name": "u"},
            "reply_to_message": {"message_id": thread, "date": 1, "chat": chat},
        }}));
        message_id
    }

    /// A press on a permission button.
    fn press(&self, hub: &Hub, message_id: i64, data: &str) {
        let query = format!("{SYNTHETIC_QUERY}{message_id}");
        if self.live {
            let _ = hub.control.send(Control::Callback(updates::CallbackInput {
                chat: Some(group()),
                query_id: query,
                data: Some(data.to_owned()),
                message_id: Some(message_id),
                thread_id: None,
                from_name: None,
                display_name: None,
                sender: cctg::hub::chat::PrivateChat::of_user(FAKE_USER),
            }));
            return;
        }
        let chat = json!({"id": FAKE_CHAT, "type": "supergroup", "is_forum": true});
        self.tg.updates.push(json!({"callback_query": {
            "id": query, "data": data,
            "from": {"id": FAKE_USER, "is_bot": false, "first_name": "u"},
            "message": {"message_id": message_id, "date": 1, "chat": chat},
        }}));
    }

    /// Starts a session's stand-in in `folder` (through the launcher, so its
    /// parent is gone) and waits until it runs.
    async fn launch(&self, id: &'static str, folder: &Path) -> Sim {
        let project = self.config_dir.join("projects").join(format!(
            "C--soak-{}",
            folder.file_name().unwrap().to_string_lossy()
        ));
        std::fs::create_dir_all(&project).unwrap();
        let transcript = project.join(format!("{id}.jsonl"));
        std::fs::write(&transcript, "").unwrap();
        let mut command = Command::new(&self.bin);
        common::isolate(&mut command, &self.home);
        let mut launcher = common::spawn(
            command
                .env(ROLE, "launch")
                .env("SOAK_SESSION", id)
                .env("SOAK_ENTRYPOINT", "cli")
                .env("SOAK_CCTG", env!("CARGO_BIN_EXE_cctg"))
                .env("SOAK_CWD", folder)
                .env("CLAUDE_CONFIG_DIR", &self.config_dir)
                .env_remove("SOAK_SCRIPT")
                .current_dir(folder)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
        )
        .expect("start the launcher");
        let stdin = launcher.stdin.take().expect("launcher stdin");
        let stdout = launcher.stdout.take().expect("launcher stdout");
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = lines.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Some(value) = line
                    .strip_prefix("@@")
                    .and_then(|rest| serde_json::from_str::<Value>(rest).ok())
                {
                    sink.lock().unwrap().push(value);
                }
            }
        });
        assert!(launcher.wait().expect("launcher exits").success());
        let mut sim = Sim {
            id,
            cwd: canonical_cwd(&folder.to_string_lossy()),
            transcript,
            stdin: Some(stdin),
            pid: 0,
            lines,
        };
        wait_for(&format!("stand-in {}", short(id)), 20, || {
            sim.lines_of(id)
                .iter()
                .any(|line| line.get("ready").is_some())
        })
        .await;
        sim.pid = sim
            .lines_of(id)
            .iter()
            .find_map(|line| line["ready"].as_u64())
            .expect("pid") as u32;
        sim
    }

    fn registry(&self) -> Value {
        let text = std::fs::read_to_string(self.state.join("registry.json")).unwrap_or_default();
        serde_json::from_str(&text).unwrap_or(Value::Null)
    }

    fn spool_files(&self, session: &str) -> usize {
        std::fs::read_dir(self.home.join(".cctg").join("spool").join(session))
            .map(|dir| dir.count())
            .unwrap_or(0)
    }
}

/// Waits until Telegram has been quiet for `quiet`.
async fn settle(tg: &Tg, quiet: Duration, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs * SLOW.load(Ordering::Relaxed));
    let quiet = quiet * SLOW.load(Ordering::Relaxed) as u32;
    loop {
        let last = tg.calls().last().map(|call| call.at);
        if last.is_none_or(|at| at.elapsed() >= quiet) {
            return;
        }
        assert!(Instant::now() < deadline, "Telegram never went quiet");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn topic_of(tg: &Tg, name: &str) -> Option<i64> {
    tg.calls()
        .iter()
        .find(|call| call.kind == "create_topic" && call.outcome == "ok" && call.text == name)
        .and_then(|call| call.message_id)
}

/// The ones of `lines` a private topic shows (TASK-078): with the owner's
/// «Кратко» no tool lines.
fn private_lines(brief: bool, lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .filter(|line| !(brief && line.starts_with("• ")))
        .cloned()
        .collect()
}

/// Lines of the turn content, prompts, answers and notices the fake's topic
/// shows, top to bottom (the status message left out).
fn shown_lines(tg: &Tg, thread: i64) -> Vec<String> {
    tg.topic(thread)
        .into_iter()
        .filter(|message| message.by == By::Bot && !message.status)
        .flat_map(|message| message.text.lines().map(str::to_owned).collect::<Vec<_>>())
        .collect()
}

/// TASK-062 layout of a topic at a quiet point: the status message is the
/// last message and the only one; `lines` (prompts and tool lines of its
/// sessions, in transcript order) show exactly once and in that order, no
/// prompt or tool line shows twice; each of `answers` is a loud message of
/// its own; no message is longer than Telegram's limit.
fn check_layout(tg: &Tg, thread: i64, status: i64, lines: &[String], answers: &[String]) -> String {
    let shown = tg.topic(thread);
    let dump = || {
        shown
            .iter()
            .map(|m| {
                format!(
                    "{} {:?} {:?}{}",
                    m.id,
                    m.by,
                    m.text,
                    if m.status { " [status]" } else { "" }
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let last = shown.last().expect("the topic shows something");
    assert_eq!(
        last.id,
        status,
        "topic {thread}: the status message is last:\n{}",
        dump()
    );
    let flagged: Vec<i64> = shown.iter().filter(|m| m.status).map(|m| m.id).collect();
    assert_eq!(
        flagged,
        [status],
        "topic {thread}: one status message:\n{}",
        dump()
    );
    let content = shown_lines(tg, thread);
    for line in &content {
        if line.starts_with("> ") || line.starts_with("• ") {
            assert_eq!(
                content.iter().filter(|other| *other == line).count(),
                1,
                "topic {thread}: {line:?} shows more than once:\n{}",
                dump()
            );
        }
    }
    let got: Vec<&String> = content.iter().filter(|line| lines.contains(line)).collect();
    assert_eq!(
        got,
        lines.iter().collect::<Vec<_>>(),
        "topic {thread}: every line once, in order:\n{}",
        dump()
    );
    for answer in answers {
        let own: Vec<&Shown> = shown.iter().filter(|m| m.text == *answer).collect();
        assert!(
            own.len() == 1 && own[0].loud,
            "topic {thread}: {answer:?} is one loud message of its own:\n{}",
            dump()
        );
        assert_eq!(
            content.iter().filter(|line| *line == answer).count(),
            1,
            "topic {thread}: {answer:?} is in no other message:\n{}",
            dump()
        );
    }
    for message in &shown {
        assert!(
            message.text.encode_utf16().count() <= 4096,
            "topic {thread}: message {} is too long",
            message.id
        );
    }
    let turn_messages = shown
        .iter()
        .filter(|m| m.by == By::Bot && !m.status)
        .filter(|m| {
            m.text
                .lines()
                .any(|line| lines.iter().any(|want| want == line))
        })
        .count();
    format!(
        "topic {thread}: {} messages shown, status {status} last; {} prompt and tool lines in {turn_messages} messages; {} answers on their own",
        shown.len(),
        lines.len(),
        answers.len()
    )
}

/// The icon last set on `thread` in hub run `run`.
fn last_icon(tg: &Tg, thread: i64, run: usize) -> Option<String> {
    tg.calls()
        .iter()
        .rev()
        .filter(|call| call.kind == "edit_topic" && call.outcome == "ok" && call.run == run)
        .filter(|call| call.thread == Some(thread))
        .find_map(|call| {
            let (_, icon) = call.text.split_once('|')?;
            (!icon.is_empty()).then(|| icon.to_owned())
        })
}

// ------------------------------------------------------------ scenario

async fn soak(live: bool, status: bool, private: bool, brief: bool) -> String {
    let started = Instant::now();
    let root = std::env::temp_dir().join(format!("cctg-soak-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // Removes the folder also when the preparation below fails.
    let _root_guard = RemoveOnDrop(root.clone());
    let (home, config_dir, state, work) = (
        root.join("home"),
        root.join("cfg"),
        root.join("state"),
        root.join("work"),
    );
    for dir in [
        &home.join(".cctg"),
        &config_dir,
        &state,
        &work.join("A"),
        &work.join("B"),
        &root.join("bin"),
    ] {
        std::fs::create_dir_all(dir).unwrap();
    }
    // The stand-in: this binary under Claude Code's process name.
    let bin = root.join("bin").join(if cfg!(windows) {
        "claude.exe"
    } else {
        "claude"
    });
    std::fs::copy(std::env::current_exe().unwrap(), &bin).expect("copy the stand-in");
    // TASK-078: the owner chose «Кратко» for their private topics before the
    // hub starts; the group stays on its default.
    if brief {
        std::fs::write(
            state.join("registry.json"),
            format!(
                r#"{{"version":2,"people":[{{"chat":{FAKE_USER},"settings":{{"detail":"brief"}}}}]}}"#
            ),
        )
        .unwrap();
    }
    let (agent_port, hook_port) = {
        let a = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let h = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        (
            a.local_addr().unwrap().port(),
            h.local_addr().unwrap().port(),
        )
    };
    std::fs::write(
        home.join(".cctg").join("device.env"),
        format!(
            "CCTG_HUB_SECRET={SECRET}\nCCTG_HUB_HOOK_ADDR=127.0.0.1:{hook_port}\n\
             CCTG_HUB_AGENT_ADDR=127.0.0.1:{agent_port}\nCCTG_HOST={HOST}\n"
        ),
    )
    .unwrap();

    if live || status {
        SLOW.store(10, Ordering::Relaxed);
    }
    let updates = Updates::new();
    let mut foreign_pending = None;
    let (live_api, token, options, limits, allowlist): (_, _, _, Limits, _) = if live {
        let env_file = std::env::var("CCTG_SOAK_ENV")
            .map(PathBuf::from)
            .unwrap_or_else(|_| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.env"));
        let config = Config::load(Some(&env_file)).expect("live config (values not shown)");
        let api = BotApi::new(&config.token).expect("bot api");
        GROUP_ID.store(config.chat_id, Ordering::SeqCst);
        // The run creates topics, deletes their service messages and at the
        // end the topics themselves.
        let me = api.get_me().await.expect("getMe");
        let member = api
            .get_chat_member(group(), me.id)
            .await
            .expect("getChatMember");
        assert!(
            member.status == "creator" || (member.can_manage_topics && member.can_delete_messages),
            "the bot needs can_manage_topics and can_delete_messages"
        );
        // Updates still pending for the bot (written while the hub was
        // stopped) are read and confirmed by this run's first poll, so the
        // hub never sees them. A read without an offset confirms nothing;
        // only the count is shown (Telegram returns at most 100).
        let pending = api
            .get_updates(None, Duration::ZERO)
            .await
            .expect("getUpdates")
            .len();
        eprintln!("soak: {pending} pending updates of the bot will be consumed by this run");
        foreign_pending = Some(pending);
        let stickers = api
            .get_forum_topic_icon_stickers()
            .await
            .expect("icon stickers");
        let (icons, _) =
            Icons::from_offered(stickers.into_iter().filter_map(|s| s.custom_emoji_id))
                .expect("icons");
        let options = Options {
            icons,
            grace: Duration::ZERO,
            ..Options::default()
        };
        (
            Some(api),
            Some((config.token, config.chat_id)),
            options,
            BucketConfig::default().into(),
            config.allowlist,
        )
    } else if status {
        // The hub's status settings and pacing (`hub::run`); only the grace
        // for a lost agent link is cut, as in the live run. Private: the one
        // allowlisted user owns the device (TASK-063).
        let options = Options {
            grace: Duration::ZERO,
            status_every: Some(STATUS_EVERY),
            can_pin: true,
            // The soak's slots are shared ones (as slots made in the group
            // before TASK-063): it drives the mirror.
            owners: private.then(|| Owners {
                share_new: true,
                first: PrivateChat::of_user(FAKE_USER),
                devices: None,
            }),
            ..Options::default()
        };
        (
            None,
            None,
            options,
            Limits::default(),
            [FAKE_USER].into_iter().collect(),
        )
    } else {
        let options = Options {
            grace: Duration::ZERO,
            retry_every: Duration::from_secs(2),
            stream_every: Duration::from_millis(100),
            hold_answer: Duration::from_secs(1),
            stream_retry: Duration::from_millis(500),
            ..Options::default()
        };
        let bucket = BucketConfig {
            capacity: 4,
            refill_every: Duration::from_millis(150),
            min_gap: Duration::from_millis(30),
        };
        (
            None,
            None,
            options,
            bucket.into(),
            [FAKE_USER].into_iter().collect(),
        )
    };
    let tg = Arc::new(Tg {
        live: live_api,
        calls: Mutex::new(Vec::new()),
        run: AtomicUsize::new(1),
        next_topic: AtomicI64::new(100),
        next_message: AtomicI64::new(1000),
        flood: Mutex::new(VecDeque::new()),
        streams_seen: AtomicUsize::new(0),
        retry_after: Duration::from_secs(1),
        group_limit: status.then_some(20),
        group_requests: Mutex::new(VecDeque::new()),
        updates,
        service: Mutex::new(Vec::new()),
        topics: Mutex::new(BTreeMap::new()),
    });
    let soak = Arc::new(Soak {
        live,
        status,
        private,
        brief,
        token,
        root: root.clone(),
        home,
        config_dir,
        state,
        bin,
        agent_port,
        hook_port,
        tg: tg.clone(),
        limits,
        options,
        allowlist,
        // Ids of simulated user messages; against the real chat they must
        // name no real message (the hub reacts to them with 👀). The fake
        // numbers them with the bot's messages.
        next_message: AtomicI64::new(SYNTHETIC_MESSAGE),
    });
    // The scenario runs as its own task, so a failed assertion inside it
    // comes back here as a `JoinError` and the cleanup below always runs:
    // its hub tasks are aborted and its stand-ins told to exit on unwind
    // (`Drop` of `Hub` and `Sim`).
    let outcome = {
        let soak = soak.clone();
        tokio::spawn(async move { scenario(&soak, started).await }).await
    };
    // `CCTG_SOAK_CALLS=<file>`: every Telegram call of the run, also of a
    // failed one, one line each (seconds from the start, run, kind, thread,
    // message, outcome, text cut to 80 characters).
    if let Ok(path) = std::env::var("CCTG_SOAK_CALLS") {
        let lines: String = soak
            .tg
            .calls()
            .iter()
            .map(|call| {
                format!(
                    "{:8.3} {} {:<12} {:>5} {:>6} {:<9} {:?}\n",
                    call.at.duration_since(started).as_secs_f64(),
                    call.run,
                    call.kind,
                    call.thread.map_or_else(String::new, |t| t.to_string()),
                    call.message_id.map_or_else(String::new, |m| m.to_string()),
                    call.outcome,
                    call.text.chars().take(80).collect::<String>()
                )
            })
            .collect();
        let _ = std::fs::write(path, lines);
    }
    let undeleted = match &soak.token {
        Some((token, chat_id)) => delete_topics(token, *chat_id, &created_topics(&soak.tg)).await,
        None => Vec::new(),
    };
    // Stand-ins close their agents (up to 3 s) and exit; then the copy of
    // this binary can be removed.
    tokio::time::sleep(Duration::from_secs(4)).await;
    for _ in 0..40 {
        if std::fs::remove_dir_all(&soak.root).is_ok() || !soak.root.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    if !undeleted.is_empty() {
        eprintln!("soak: topics of this run not deleted, delete them by hand: {undeleted:?}");
    }
    let mut report = match outcome {
        Ok(report) => report,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(_) => panic!("the scenario was cancelled"),
    };
    assert!(
        undeleted.is_empty(),
        "topics of this run not deleted, delete them by hand: {undeleted:?}"
    );
    if let Some(pending) = foreign_pending {
        report.push_str(&format!(
            "- pending updates of the bot consumed at the start (written before the run, not seen by the stopped hub; at most 100 counted): {pending}\n"
        ));
    }
    report
}

/// Removes a folder when dropped, best effort.
struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Topics this run created, oldest first.
fn created_topics(tg: &Tg) -> Vec<i64> {
    tg.calls()
        .iter()
        .filter(|call| call.kind == "create_topic" && call.outcome == "ok")
        .filter_map(|call| call.message_id)
        .collect()
}

/// Live only: deletes `topics` (newest first) with a direct
/// `deleteForumTopic` call, waiting `retry_after` on 429; returns the ids it
/// could not delete. Errors are dropped unread: a transport error carries the
/// request URL, which holds the token.
async fn delete_topics(token: &BotToken, chat_id: i64, topics: &[i64]) -> Vec<i64> {
    let client = reqwest::Client::new();
    let url = format!(
        "https://api.telegram.org/bot{}/deleteForumTopic",
        token.expose()
    );
    let mut undeleted = Vec::new();
    for &topic in topics.iter().rev() {
        let mut deleted = false;
        for _ in 0..5 {
            let body = json!({"chat_id": chat_id, "message_thread_id": topic});
            let answer = match client
                .post(&url)
                .json(&body)
                .timeout(Duration::from_secs(30))
                .send()
                .await
            {
                Ok(response) => response.json::<Value>().await.unwrap_or(Value::Null),
                Err(_) => Value::Null,
            };
            if answer["ok"] == true {
                deleted = true;
                break;
            }
            let wait = answer["parameters"]["retry_after"].as_u64().unwrap_or(1);
            tokio::time::sleep(Duration::from_secs(wait.max(1))).await;
        }
        if !deleted {
            undeleted.push(topic);
        }
    }
    undeleted
}

async fn scenario(soak: &Soak, started: Instant) -> String {
    let tg = soak.tg.clone();
    let (folder_a, folder_b) = (
        soak.root.join("work").join("A"),
        soak.root.join("work").join("B"),
    );
    let mut notes: Vec<String> = Vec::new();

    // ---- phase 1: three top-level sessions, three topics
    let hub = soak.start_hub(1).await;
    let mut a1 = soak.launch(A1, &folder_a).await;
    let mut a2 = soak.launch(A2, &folder_a).await;
    let mut b1 = soak.launch(B1, &folder_b).await;
    for sim in [&mut a1, &mut a2, &mut b1] {
        let done = sim.hook("SessionStart", json!({"source": "startup"})).await;
        assert!(
            !done["stderr"]
                .as_str()
                .unwrap_or_default()
                .contains("not delivered"),
            "{done}"
        );
        sim.start_agent();
    }
    let title = |sim: &Sim, ordinal| {
        topic_title(HOST, &folder_name(&sim.cwd), ordinal, Some(short(sim.id)))
    };
    let names = [title(&a1, 1), title(&a2, 2), title(&b1, 1)];
    wait_for("three topics", 30, || {
        names.iter().all(|name| topic_of(&tg, name).is_some())
    })
    .await;
    let t_a = topic_of(&tg, &names[0]).unwrap();
    let t_a2 = topic_of(&tg, &names[1]).unwrap();
    let t_b = topic_of(&tg, &names[2]).unwrap();
    // TASK-063: each slot has a topic in the owner's private chat too.
    let private_topic = |name: &str| {
        tg.calls()
            .iter()
            .find(|call| call.kind == "p_create_topic" && call.outcome == "ok" && call.text == name)
            .and_then(|call| call.message_id)
    };
    let (q_a, q_a2, q_b) = if soak.private {
        wait_for("three private topics", 30, || {
            names.iter().all(|name| private_topic(name).is_some())
        })
        .await;
        (
            private_topic(&names[0]).unwrap(),
            private_topic(&names[1]).unwrap(),
            private_topic(&names[2]).unwrap(),
        )
    } else {
        (0, 0, 0)
    };
    // The topics each check covers: the group's, and the private ones.
    let views: Vec<[i64; 3]> = if soak.private {
        vec![[t_a, t_a2, t_b], [q_a, q_a2, q_b]]
    } else {
        vec![[t_a, t_a2, t_b]]
    };
    let alive = soak.options.icons.alive.clone();
    wait_for("three agents bound", 30, || {
        [t_a, t_a2, t_b]
            .iter()
            .all(|&thread| last_icon(&tg, thread, 1) == alive)
    })
    .await;
    let owner: BTreeMap<&str, i64> = [
        (short(A1), t_a),
        (short(A2), t_a2),
        (short(B1), t_b),
        (short(NESTED), t_a),
        (short(A5), t_a),
    ]
    .into_iter()
    .collect();
    let private_owner: BTreeMap<&str, i64> = [
        (short(A1), q_a),
        (short(A2), q_a2),
        (short(B1), q_b),
        (short(NESTED), q_a),
        (short(A5), q_a),
    ]
    .into_iter()
    .collect();

    // ---- phase 2: routing both ways
    for (sim, thread) in [(&a1, t_a), (&a2, t_a2), (&b1, t_b)] {
        soak.say(&hub, thread, &format!("to {}", short(sim.id)));
    }
    for sim in [&a1, &a2, &b1] {
        let want = format!("to {}", short(sim.id));
        wait_for(&format!("inbound of {}", short(sim.id)), 20, || {
            sim.inbound().contains(&want)
        })
        .await;
    }
    // TASK-063: a message in the owner's private topic reaches the session.
    let private_to_a1 = format!("to {} in private", short(A1));
    if soak.private {
        soak.say_in(&hub, owner_chat(), q_a, &private_to_a1);
        wait_for("inbound from the private topic", 20, || {
            a1.inbound().contains(&private_to_a1)
        })
        .await;
    }
    for sim in [&mut a1, &mut a2, &mut b1] {
        let text = format!("reply from {}", short(sim.id));
        sim.rpc(json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call",
            "params": {"name": "reply", "arguments": {"text": text}}}));
        sim.append(&prompt_line(&format!("task {}", short(sim.id))));
        sim.append(&tool_lines(
            &format!("t-{}", short(sim.id)),
            &format!("step {}", short(sim.id)),
        ));
        sim.hook(
            "Stop",
            json!({"last_assistant_message": format!("answer {}", short(sim.id))}),
        )
        .await;
    }
    for (index, topics) in views.iter().enumerate() {
        for (sim, thread) in [(&a1, topics[0]), (&a2, topics[1]), (&b1, topics[2])] {
            let s = short(sim.id);
            let want = [
                format!("reply from {s}"),
                format!("> task {s}"),
                format!("• Bash: step {s} ✓"),
                format!("answer {s}"),
            ];
            // The private view (the second) by the owner's settings.
            let want = private_lines(soak.brief && index == 1, &want);
            wait_for(&format!("topic lines of {s}"), 30, || {
                let got = tg.texts(thread);
                want.iter().all(|line| got.contains(line))
            })
            .await;
        }
    }

    // ---- phase 3: a nested `claude -p` inside A1
    let nested_input = |event: &str, extra: Value| {
        let mut input = json!({
            "session_id": NESTED, "cwd": a1.cwd, "hook_event_name": event,
            "transcript_path": a1.transcript.with_file_name(format!("{NESTED}.jsonl")).to_string_lossy(),
        });
        input
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        input
    };
    let script = json!([
        {"hook": "SessionStart", "input": nested_input("SessionStart", json!({"source": "startup"}))},
        {"sleep_ms": 500},
        {"hook": "Stop", "input": nested_input("Stop", json!({"last_assistant_message": format!("nested answer {}", short(NESTED))}))},
        {"sleep_ms": 300},
        {"hook": "SessionEnd", "input": nested_input("SessionEnd", json!({"reason": "other"}))},
    ]);
    a1.send(json!({"nest": {"session": NESTED, "script": script}}));
    wait_for("nested run done", 30, || {
        a1.lines_of(A1)
            .iter()
            .any(|line| line["nest_done"] == NESTED)
    })
    .await;
    let nested_done = format!("nested answer {}", short(NESTED));
    wait_for("nested block with its answer", 30, || {
        tg.calls().iter().any(|call| {
            matches!(call.kind, "edit" | "send")
                && call.outcome == "ok"
                && call.text.contains(&nested_done)
        })
    })
    .await;
    let header = nested_header(NESTED);
    for topics in &views {
        let thread = topics[0];
        wait_for("the nested block in each view", 30, || {
            tg.texts(thread).iter().any(|line| line == &header)
        })
        .await;
    }
    let nested_kind = json!({"kind": "nested", "parent": A1});
    wait_for("nesting found through the process tree", 20, || {
        soak.registry()["sessions"][NESTED]["kind"] == nested_kind
    })
    .await;
    assert_eq!(tg.count("create_topic"), 3, "a nested run makes no topic");

    // ---- phase 4: a burst under the group limit, 429s, permission first
    let burst_a2 = if soak.live { 8 } else { 30 };
    let burst_b1 = if soak.live { 4 } else { 12 };
    let mut bytes = String::new();
    for n in 0..burst_a2 {
        bytes.push_str(&prompt_line(&format!("burst {} {n:02}", short(A2))));
    }
    for n in 0..burst_a2 {
        bytes.push_str(&tool_lines(
            &format!("m{n}"),
            &format!("merge {} {n:02}", short(A2)),
        ));
    }
    a2.append(&bytes);
    let mut bytes = String::new();
    for n in 0..burst_b1 {
        bytes.push_str(&prompt_line(&format!("burst {} {n:02}", short(B1))));
    }
    b1.append(&bytes);
    let burst_sent = |tg: &Tg| {
        tg.texts(t_a2)
            .iter()
            .filter(|line| line.starts_with(&format!("> burst {}", short(A2))))
            .count()
    };
    // The stream has queued the lines once the first ones went out.
    wait_for("burst under way", 30, || burst_sent(&tg) >= 2).await;
    let t0 = Instant::now();
    let sent_at_t0 = burst_sent(&tg);
    a1.rpc(json!({"jsonrpc": "2.0", "method": "notifications/claude/channel/permission_request",
        "params": {"request_id": "qwert", "tool_name": "Bash",
            "description": format!("soak {}", short(A1)), "input_preview": format!("echo {}", short(A1))}}));
    a2.rpc(json!({"jsonrpc": "2.0", "method": "notifications/claude/channel/permission_request",
        "params": {"request_id": "asdfg", "tool_name": "Bash",
            "description": format!("soak {}", short(A2)), "input_preview": format!("echo {}", short(A2))}}));
    let prompt_of = |thread: i64| {
        tg.calls().into_iter().find(|call| {
            call.kind == "permission" && call.outcome == "ok" && call.thread == Some(thread)
        })
    };
    wait_for("both permission prompts", 30, || {
        prompt_of(t_a).is_some() && prompt_of(t_a2).is_some()
    })
    .await;
    // In the private mode these are the twins in the group; the primary
    // prompts went into the private topics.
    let private_prompt_of = |thread: i64| {
        tg.calls().into_iter().find(|call| {
            call.kind == "p_permission" && call.outcome == "ok" && call.thread == Some(thread)
        })
    };
    let private_latency = if soak.private {
        wait_for("both private prompts", 30, || {
            private_prompt_of(q_a).is_some() && private_prompt_of(q_a2).is_some()
        })
        .await;
        let latest =
            [q_a, q_a2].map(|thread| private_prompt_of(thread).unwrap().at.duration_since(t0));
        Some(latest[0].max(latest[1]))
    } else {
        None
    };
    let (p_a, p_a2) = (prompt_of(t_a).unwrap(), prompt_of(t_a2).unwrap());
    // The 429s go into the rest of the burst, after the prompts: the
    // latencies above measure the priority of a prompt, not a 429 pause.
    // Status mode plans none: its fake answers 429 above the group's rate
    // (TASK-068), and the hub's pacing is to keep below it.
    if !soak.live && !soak.status {
        tg.arm_flood(&[2, 6]);
    }
    let latency_a = p_a.at.duration_since(t0);
    let latency_a2 = p_a2.at.duration_since(t0);
    // The bound, derived from the scheduler's rules (TASK-062 code review):
    // - The burst spent the message bucket at t0; from then a message token
    //   comes every `refill_every`.
    // - Until the hub queues a prompt (agent link, hub actor: L), any job
    //   takes the tokens that come, a new message or turn content written
    //   into a message above that takes a spare one (`spills`). Those tokens
    //   are gone, but they came within L.
    // - Once queued, a prompt takes the next message token before any other
    //   job (`next_permission`, checked before the spill path), unless an
    //   older ordinary message of its topic (a send or document that is not
    //   a status message: those are dropped for it, TASK-062) waits; each of
    //   those takes one token first. Stream lines of its topic yield, except
    //   debounced tool lines that came first: they go first, as one message.
    // - In this scenario A and A #2 have no ordinary message queued then
    //   (answers and lines ride the stream), so from the later request's
    //   queueing at most three messages go up to the later prompt: A's
    //   prompt, A #2's debounced lines, A #2's prompt.
    // So latency <= L + 3 x max(refill_every, min_gap) across gates. L is taken as 3 s (a loaded
    // machine): a heuristic for the manual run, not a guarantee; CI never
    // runs this (`#[ignore]`). Status mode: 3 x 4 s + 3 s = 15 s (it was
    // 128-172 s behind the topic's status move). There every request takes
    // a token of the group's budget too (TASK-068), which a prompt takes
    // first the same way: the slower of the two refills counts. The fake
    // answers no 429 below its limit, so the group's rate stays full.
    if !soak.live {
        let bound = prompt_bound(soak.limits);
        for (name, latency) in [("A", latency_a), ("A #2", latency_a2)] {
            assert!(
                latency <= bound,
                "the prompt of {name} went {} ms after its request (bound {} ms)",
                latency.as_millis(),
                bound.as_millis()
            );
        }
    }
    // At 18/min the private aggregate dominates: 3 x 3.333333334 s + L.
    if let Some(latency) = private_latency {
        let bound = prompt_bound(Limits::private());
        assert!(
            latency <= bound,
            "a private prompt went {} ms after its request (bound {} ms)",
            latency.as_millis(),
            bound.as_millis()
        );
        notes.push(format!(
            "private prompts: the later one {} ms after its request",
            latency.as_millis()
        ));
    }
    soak.press(&hub, p_a.message_id.unwrap(), "allow:qwert");
    soak.press(&hub, p_a2.message_id.unwrap(), "deny:asdfg");
    wait_for("verdicts reach their agents", 30, || {
        a1.verdicts() == [("qwert".to_owned(), "allow".to_owned())]
            && a2.verdicts() == [("asdfg".to_owned(), "deny".to_owned())]
    })
    .await;
    let decided = Instant::now();
    assert!(b1.verdicts().is_empty());
    let want_a2: Vec<String> = (0..burst_a2)
        .map(|n| format!("> burst {} {n:02}", short(A2)))
        .chain((0..burst_a2).map(|n| format!("• Bash: merge {} {n:02} ✓", short(A2))))
        .collect();
    for (index, topics) in views.iter().enumerate() {
        let thread = topics[1];
        let want = private_lines(soak.brief && index == 1, &want_a2);
        wait_for("the burst drained", 120, || {
            let got = tg.texts(thread);
            want.iter().all(|line| got.contains(line))
        })
        .await;
    }
    assert!(
        soak.status || tg.flood.lock().unwrap().is_empty(),
        "both planned 429s fell into the burst"
    );
    let behind_a2 = tg
        .calls()
        .iter()
        .filter(|call| {
            matches!(call.kind, "stream" | "write") && call.outcome == "ok" && call.at > p_a2.at
        })
        .flat_map(|call| call.text.lines().map(str::to_owned).collect::<Vec<_>>())
        .filter(|line| line.starts_with(&format!("> burst {}", short(A2))))
        .count();
    // Every burst line was in A2's transcript before the request was
    // written; `behind_a2` of them reached the topic after the prompt did.
    assert!(
        behind_a2 > 0,
        "the prompt of A2 overtook stream lines of its own topic written before it"
    );
    // Rolling (TASK-062): a write into a turn message above can go after a
    // newer message, so the order is the one the topic shows.
    for (index, topics) in views.iter().enumerate() {
        let thread = topics[1];
        let want = private_lines(soak.brief && index == 1, &want_a2);
        let got_a2: Vec<String> = if soak.status {
            shown_lines(&tg, thread)
        } else {
            tg.texts(thread)
        }
        .into_iter()
        .filter(|line| line.contains("burst") || line.contains("merge"))
        .collect();
        let mut firsts = Vec::new();
        for line in got_a2 {
            if !firsts.contains(&line) {
                firsts.push(line);
            }
        }
        assert_eq!(firsts, want, "FIFO within the topic {thread}, nothing lost");
    }
    notes.push(format!(
        "burst: {} lines in topic A #2, {} in B; {} of A #2 sent before the prompts were asked",
        2 * burst_a2,
        burst_b1,
        sent_at_t0
    ));

    // ---- phase 5: A1 ends, the hub goes down, A5 starts, the hub returns
    a1.hook("SessionEnd", json!({"reason": "other"})).await;
    a1.close();
    wait_for("A1 ended in registry.json", 20, || {
        soak.registry()["sessions"][A1]["ended"] == true
    })
    .await;
    settle(&tg, Duration::from_millis(500), 60).await;
    drop(hub);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut a5 = soak.launch(A5, &folder_a).await;
    let down = a5.hook("SessionStart", json!({"source": "startup"})).await;
    assert!(
        down["stderr"]
            .as_str()
            .unwrap_or_default()
            .contains("kept for the next hook"),
        "{down}"
    );
    assert_eq!(soak.spool_files(A5), 1, "the missed start is kept");
    a5.start_agent();
    a5.append(&prompt_line(&format!("while down {}", short(A5))));
    tokio::time::sleep(Duration::from_millis(500)).await;
    let creates_before = tg.count("create_topic");
    let hub = soak.start_hub(2).await;
    a5.hook(
        "UserPromptSubmit",
        json!({"prompt": "private prompt text", "prompt_id": "p5"}),
    )
    .await;
    wait_for("A5 takes the freed slot", 30, || {
        let registry = soak.registry();
        registry["slots"][0]["current_session"] == A5
    })
    .await;
    let sep = separator(A5, false);
    wait_for("the separator", 30, || tg.texts(t_a).contains(&sep)).await;
    wait_for("every agent bound again", 60, || {
        [t_a, t_a2, t_b]
            .iter()
            .all(|&thread| last_icon(&tg, thread, 2) == alive)
    })
    .await;
    wait_for("the spool is empty", 30, || soak.spool_files(A5) == 0).await;
    soak.say(&hub, t_a, &format!("to {}", short(A5)));
    let pending_a2 = soak.say(&hub, t_a2, &format!("to {} again", short(A2)));
    wait_for("inbound after the restart", 60, || {
        a5.inbound() == [format!("to {}", short(A5))]
            && a2.inbound().contains(&format!("to {} again", short(A2)))
    })
    .await;
    a5.hook(
        "Stop",
        json!({"last_assistant_message": format!("answer {}", short(A5))}),
    )
    .await;
    wait_for("A5's lines in topic A", 30, || {
        let got = tg.texts(t_a);
        got.contains(&format!("> while down {}", short(A5)))
            && got.contains(&format!("answer {}", short(A5)))
    })
    .await;
    settle(&tg, Duration::from_millis(1500), 90).await;

    // ---- final checks
    let calls = tg.calls();
    assert_eq!(tg.count("create_topic"), 3, "five runs, three topics");
    assert_eq!(creates_before, 3);
    if soak.private {
        assert_eq!(
            tg.count("p_create_topic"),
            3,
            "five runs, three private topics"
        );
    }
    let mut separators = 0;
    for topics in &views {
        assert_eq!(
            tg.texts(topics[0])
                .iter()
                .filter(|line| **line == sep)
                .count(),
            1,
            "one separator"
        );
        separators += topics
            .iter()
            .map(|&t| {
                tg.texts(t)
                    .iter()
                    .filter(|line| line.starts_with("── session"))
                    .count()
            })
            .sum::<usize>();
    }
    assert_eq!(separators, views.len(), "no other separator anywhere");
    // No crossed route: every text naming a session is in that session's topic.
    for call in calls.iter().filter(|call| call.outcome == "ok") {
        let Some(thread) = call.thread.filter(|_| {
            matches!(
                call.kind,
                "send"
                    | "permission"
                    | "stream"
                    | "write"
                    | "p_send"
                    | "p_permission"
                    | "p_stream"
                    | "p_write"
            )
        }) else {
            continue;
        };
        let homes = if private(call.kind) {
            &private_owner
        } else {
            &owner
        };
        for (session, &home) in homes {
            if call.text.contains(session) {
                assert_eq!(
                    thread, home,
                    "{} shows in the wrong topic: {:?}",
                    session, call.text
                );
            }
        }
    }
    for sim in [&a2, &b1, &a5] {
        for text in sim.inbound() {
            assert!(
                text.contains(short(sim.id)),
                "{} got {text:?}",
                short(sim.id)
            );
        }
    }
    if soak.private {
        assert_eq!(a1.inbound(), [format!("to {}", short(A1)), private_to_a1]);
    } else {
        assert_eq!(a1.inbound(), [format!("to {}", short(A1))]);
    }
    // Service messages: every forum_topic_edited of this run's topics was
    // deleted (live: the real queue may carry other topics' ones; the hub
    // never touches those, and they are not counted).
    let deleted: Vec<i64> = calls
        .iter()
        .filter(|call| matches!(call.kind, "delete" | "p_delete") && call.outcome == "ok")
        .filter_map(|call| call.message_id)
        .collect();
    let own: Vec<i64> = views.iter().flatten().copied().collect();
    let service: Vec<(Option<i64>, i64)> = tg
        .service
        .lock()
        .unwrap()
        .iter()
        .filter(|(thread, _)| thread.is_some_and(|thread| own.contains(&thread)))
        .copied()
        .collect();
    if soak.live {
        assert!(
            !service.is_empty(),
            "no forum_topic_edited seen: is another getUpdates consumer (the hub) running?"
        );
    } else {
        assert_eq!(
            service.len(),
            tg.count("edit_topic") + tg.count("p_edit_topic"),
            "one per topic edit"
        );
    }
    let left: Vec<_> = service
        .iter()
        .filter(|(_, id)| !deleted.contains(id))
        .collect();
    assert!(
        left.is_empty(),
        "forum_topic_edited left in topics: {left:?}"
    );
    // 429s: the whole queue waited retry_after, the refused job went again
    // first, nothing was tried more than once again.
    let floods: Vec<&Call> = calls.iter().filter(|call| call.outcome == "429").collect();
    for flood in &floods {
        // Of the group: a 429 pauses only its own chat (TASK-063).
        let next = calls
            .iter()
            .find(|call| call.at > flood.at && !private(call.kind) && call.kind != "callback")
            .expect("a call after the 429");
        assert!(
            next.at.duration_since(flood.at) >= flood.wait - Duration::from_millis(20),
            "a call {:?} after a 429",
            next.at.duration_since(flood.at)
        );
        // Status mode: a refused status call may go again with newer text.
        if soak.status {
            continue;
        }
        let tries: Vec<&Call> = calls
            .iter()
            .filter(|call| {
                call.kind == flood.kind && call.thread == flood.thread && call.text == flood.text
            })
            .collect();
        assert_eq!(tries.len(), 2, "one retry, no storm: {tries:?}");
        assert_eq!(tries[1].outcome, "ok", "the retry went through");
    }
    if soak.status {
        // TASK-068: the hub keeps below the group's rate; a guess above
        // Telegram's real one costs one 429 and a slower pace, not more.
        assert!(
            floods.len() <= 1,
            "{} 429s above 20 requests a minute: {:?}",
            floods.len(),
            floods
                .iter()
                .map(|flood| (flood.at.duration_since(started), flood.kind))
                .collect::<Vec<_>>()
        );
    } else if !soak.live {
        assert_eq!(floods.len(), 2, "both planned 429s happened");
    }
    // Metered sends within the bucket (per hub run, any window).
    let metered: Vec<(usize, Instant)> = calls
        .iter()
        .filter(|call| matches!(call.kind, "send" | "permission" | "stream" | "document"))
        .filter(|call| call.outcome == "ok")
        .map(|call| (call.run, call.at))
        .collect();
    let mut worst_window = 0.0f64;
    let mut min_gap = Duration::MAX;
    for (i, (run, at)) in metered.iter().enumerate() {
        if let Some((next_run, next_at)) = metered.get(i + 1)
            && next_run == run
        {
            min_gap = min_gap.min(next_at.duration_since(*at));
        }
        for window in [1, 3, 60].map(Duration::from_secs) {
            let inside = metered[i..]
                .iter()
                .take_while(|(r, t)| r == run && t.duration_since(*at) < window)
                .count() as f64;
            let allowed = f64::from(soak.limits.messages.capacity)
                + window.as_secs_f64() / soak.limits.messages.refill_every.as_secs_f64()
                + 1.0;
            worst_window = worst_window.max(inside / allowed);
            assert!(inside <= allowed, "{inside} metered sends in {window:?}");
        }
    }
    assert!(
        min_gap + Duration::from_millis(5) >= soak.limits.messages.min_gap,
        "sends closer than min_gap: {min_gap:?}"
    );
    if soak.private {
        let attempts =
            private_attempts(&calls, Limits::private().group.expect("private aggregate"));
        notes.push(format!(
            "private chat: {attempts} attempts, {} writes, {} edits, {} deletes; each 429 of the group paused the group only",
            tg.count("p_write"),
            tg.count("p_edit"),
            tg.count("p_delete")
        ));
    }
    // registry.json, field by field.
    let registry = soak.registry();
    let keys = |value: &Value| -> Vec<String> {
        value
            .as_object()
            .map(|object| object.keys().cloned().collect())
            .unwrap_or_default()
    };
    // Private mode keeps the twins of lasting messages (TASK-063: Resume
    // offers, subagent blocks) for a restart: a private primary, a group twin.
    // TASK-069: the record of the default group.
    let mut durable = vec![
        "groups",
        "pids",
        "seq",
        "sessions",
        "slots",
        "subagents",
        "version",
    ];
    if soak.private {
        durable.insert(6, "twins");
        let group = serde_json::to_value(group()).unwrap();
        let twins = registry["twins"].as_array().expect("twins");
        assert!(
            twins
                .iter()
                .all(|link| link["twin"]["chat"] == group && link["primary"]["chat"] != group),
            "{twins:?}"
        );
        notes.push(format!("registry.json: {} lasting twins", twins.len()));
    }
    // TASK-078: the owner's settings, written before the first hub.
    if soak.brief {
        durable.insert(1, "people");
    }
    assert_eq!(keys(&registry), durable, "no other durable state");
    assert_eq!(registry["version"], 3);
    assert!(registry["seq"].as_u64().is_some_and(|seq| seq > 0));
    assert_eq!(registry["subagents"], json!({}), "no subagent records");
    let slots = registry["slots"].as_array().expect("slots");
    assert_eq!(slots.len(), 3);
    // Status mode: the status message of each topic, (thread, id).
    let mut statuses = Vec::new();
    let mut private_statuses = Vec::new();
    for (slot, (folder, ordinal, thread, current)) in slots.iter().zip([
        (&a1.cwd, 1, t_a, A5),
        (&a2.cwd, 2, t_a2, A2),
        (&b1.cwd, 1, t_b, B1),
    ]) {
        assert_eq!(slot["host"], HOST);
        assert_eq!(slot["folder_name"], folder_name(folder));
        assert_eq!(slot["folder_key"], cctg::hub::registry::folder_key(folder));
        assert_eq!(slot["ordinal"], ordinal);
        assert_eq!(slot["current_session"], current);
        assert_eq!(
            keys(slot),
            [
                "current_session",
                "folder_key",
                "folder_name",
                "host",
                "ordinal",
                "views"
            ],
            "no kept messages, nothing else"
        );
        // TASK-061: one view, the group's, with what the slot had; TASK-063:
        // with private chats on the owner's private view after it.
        let slot_views = slot["views"].as_array().expect("views");
        assert_eq!(slot_views.len(), views.len());
        if let Some(private_view) = slot_views.get(1) {
            assert_eq!(private_view["chat"], json!({"private": FAKE_USER}));
            let index = [t_a, t_a2, t_b].iter().position(|t| *t == thread).unwrap();
            let private_thread = views[1][index];
            assert_eq!(private_view["topic_id"], private_thread);
            assert_eq!(private_view["pending_separator"], Value::Null);
            let id = private_view["status"]["message_id"]
                .as_i64()
                .expect("private status id");
            private_statuses.push((private_thread, id));
        }
        let view = &slot_views[0];
        assert_eq!(view["chat"], serde_json::to_value(group()).unwrap());
        assert_eq!(view["topic_id"], thread);
        assert_eq!(view["pending_separator"], Value::Null);
        assert_eq!(
            view["applied_title"],
            topic_title(HOST, &folder_name(folder), ordinal, Some(short(current)))
        );
        assert_eq!(view["applied_icon"], json!(alive), "{current} alive");
        let mut want_keys = vec![
            "applied_icon",
            "applied_title",
            "chat",
            "pending_separator",
            "topic_id",
        ];
        if soak.status {
            // TASK-062: the status message, never pinned by this hub.
            want_keys.insert(4, "status");
            assert_eq!(view["status"]["pinned"], false, "{current}");
            let id = view["status"]["message_id"].as_i64().expect("status id");
            statuses.push((thread, id));
        }
        assert_eq!(keys(view), want_keys);
    }
    let sessions = registry["sessions"].as_object().expect("sessions");
    let mut ids: Vec<&str> = sessions.keys().map(String::as_str).collect();
    ids.sort_unstable();
    assert_eq!(ids, [A1, A2, A5, B1, NESTED]);
    let top = json!({"kind": "top_level"});
    let path = |path: &Path| json!(path.to_string_lossy());
    let mut seen = Vec::new();
    for (sim, slot, ended) in [
        (&a1, 0, true),
        (&a2, 1, false),
        (&b1, 2, false),
        (&a5, 0, false),
    ] {
        let (id, entry) = (sim.id, &sessions[sim.id]);
        let mut fields = vec![
            "claude_pid",
            "ended",
            "host",
            "kind",
            "seen",
            "slot",
            "stream",
            "title",
            "transcript_path",
        ];
        // Only A2 got a new message after reconnect with no subsequent
        // Stop. Its alert must remember the exact originating group topic,
        // even when a private view is primary. Never persist prompt text.
        if id == A2 {
            fields.insert(0, "alert_reply");
            assert_eq!(
                entry["alert_reply"],
                json!([{"chat":group(),"thread":t_a2},pending_a2])
            );
        }
        assert_eq!(keys(entry), fields, "{id}");
        assert_eq!(entry["host"], HOST);
        assert_eq!(entry["kind"], top, "{id}");
        assert_eq!(entry["slot"], slot, "{id}");
        assert_eq!(entry["ended"], ended, "{id}");
        assert_eq!(entry["claude_pid"], sim.pid, "{id}: the stand-in's pid");
        assert_eq!(entry["transcript_path"], path(&sim.transcript), "{id}");
        assert_eq!(
            entry["title"],
            Value::Null,
            "{id}: no ai-title line written"
        );
        seen.push(entry["seen"].as_u64().expect("seen"));
        // The stream read every line of the transcript and has no call open.
        let written = std::fs::metadata(&sim.transcript)
            .expect("transcript")
            .len();
        assert_eq!(entry["stream"]["offset"], written, "{id}: stream offset");
        assert_eq!(entry["stream"]["calls"], json!([]), "{id}: open calls");
        // TASK-061: a receipt is a message of the group (TASK-063: or of
        // the owner's private chat).
        assert!(
            entry["stream"]["receipts"]
                .as_array()
                .is_some_and(|keys| keys
                    .iter()
                    .all(|key| (key["chat"] == serde_json::to_value(group()).unwrap()
                        || (soak.private && key["chat"] == json!({"private": FAKE_USER})))
                        && key["id"].is_i64())),
            "{id}: receipts"
        );
    }
    let nested = &sessions[NESTED];
    assert_eq!(
        keys(nested),
        [
            "block",
            "claude_pid",
            "ended",
            "host",
            "kind",
            "seen",
            "slot",
            "title",
            "transcript_path"
        ],
        "a nested run has no stream"
    );
    assert_eq!(nested["host"], HOST);
    assert_eq!(nested["kind"], json!({"kind": "nested", "parent": A1}));
    assert_eq!(nested["slot"], 0, "nested runs point at the parent's slot");
    assert_eq!(nested["ended"], true);
    assert_eq!(nested["title"], Value::Null);
    assert_eq!(
        nested["transcript_path"],
        path(&a1.transcript.with_file_name(format!("{NESTED}.jsonl")))
    );
    assert!(
        nested["claude_pid"]
            .as_u64()
            .is_some_and(|pid| pid != u64::from(a1.pid)),
        "the nested stand-in's own pid"
    );
    seen.push(nested["seen"].as_u64().expect("seen"));
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), 5, "every session has its own `seen` number");
    let block = &nested["block"];
    assert_eq!(block["header"], nested_header(NESTED));
    let block_place = if soak.private {
        json!({"chat": {"private": FAKE_USER}, "thread": q_a})
    } else {
        json!({"chat": group(), "thread": t_a})
    };
    assert_eq!(
        block["place"], block_place,
        "the block is in the parent's (primary) topic"
    );
    assert!(block["message_id"].is_i64());
    assert_eq!(
        (&block["running"], &block["sending"], &block["pending"]),
        (&json!(false), &json!(false), &Value::Null),
        "the block is finished and delivered"
    );
    let pids = registry["pids"].as_object().expect("pids");
    let mut want_pids = BTreeMap::new();
    for sim in [&a2, &b1, &a5] {
        want_pids.insert(format!("{HOST}/{}", sim.pid), json!(sim.id));
    }
    assert_eq!(
        pids.clone().into_iter().collect::<BTreeMap<_, _>>(),
        want_pids,
        "only running sessions keep a pid"
    );

    // ---- status mode: the layout of every topic (TASK-062)
    let mut layout_notes = Vec::new();
    if soak.status {
        assert_eq!(tg.count("unpin"), 0, "nothing was pinned, nothing unpinned");
        // A new status message, and an edit of one, show the status of when
        // they go, not of when they were queued (TASK-062): no waiting one
        // after the decisions. 1 s covers the verdict's acknowledgement
        // reaching the hub. Status calls are told by the first words of
        // their text (`status::render`).
        let status_text = |text: &str| {
            ["🏁 ", WAITING, "⏹ Esc", "⚙️ ", "💭 ", "💤 ", "🗜 "]
                .iter()
                .any(|head| text.starts_with(head))
        };
        let thread_of: BTreeMap<i64, i64> = calls
            .iter()
            .filter(|call| call.kind == "send")
            .filter_map(|call| Some((call.message_id?, call.thread?)))
            .collect();
        let after: Vec<&Call> = calls
            .iter()
            .filter(|call| {
                matches!(call.kind, "send" | "edit")
                    && call.at > decided + Duration::from_secs(1)
                    && status_text(&call.text)
            })
            .collect();
        let stale: Vec<&&Call> = after
            .iter()
            .filter(|call| call.text.starts_with(WAITING))
            .collect();
        assert!(
            stale.is_empty(),
            "a status message still waiting after the decisions: {stale:?}"
        );
        // Not vacuous: the statuses of both prompts' topics went on after
        // the decisions.
        let in_topics = |topics: &[i64]| {
            after
                .iter()
                .filter(|call| call.outcome == "ok")
                .filter(|call| {
                    let thread = match call.kind {
                        "send" => call.thread,
                        _ => call.message_id.and_then(|id| thread_of.get(&id).copied()),
                    };
                    thread.is_some_and(|thread| topics.contains(&thread))
                })
                .count()
        };
        let (of_a, of_a2) = (in_topics(&[t_a]), in_topics(&[t_a2]));
        assert!(
            of_a > 0 && of_a2 > 0,
            "no status call after the decisions (A {of_a}, A #2 {of_a2}): the check above saw nothing"
        );
        layout_notes.push(format!(
            "status sends and edits after the decisions: {} (A {of_a}, A #2 {of_a2}), none waiting",
            after.len()
        ));
        let (a1s, a2s, b1s, a5s) = (short(A1), short(A2), short(B1), short(A5));
        let mut want_a2 = vec![format!("> task {a2s}"), format!("• Bash: step {a2s} ✓")];
        want_a2.extend((0..burst_a2).map(|n| format!("> burst {a2s} {n:02}")));
        want_a2.extend((0..burst_a2).map(|n| format!("• Bash: merge {a2s} {n:02} ✓")));
        let mut want_b = vec![format!("> task {b1s}"), format!("• Bash: step {b1s} ✓")];
        want_b.extend((0..burst_b1).map(|n| format!("> burst {b1s} {n:02}")));
        let want = [
            (
                t_a,
                vec![
                    format!("> task {a1s}"),
                    format!("• Bash: step {a1s} ✓"),
                    format!("> while down {a5s}"),
                ],
                vec![format!("answer {a1s}"), format!("answer {a5s}")],
            ),
            (t_a2, want_a2, vec![format!("answer {a2s}")]),
            (t_b, want_b, vec![format!("answer {b1s}")]),
        ];
        for (thread, lines, answers) in want {
            let status = statuses
                .iter()
                .find(|(t, _)| *t == thread)
                .map(|(_, id)| *id)
                .expect("a status message");
            layout_notes.push(check_layout(&tg, thread, status, &lines, &answers));
            // The private topic of the slot shows the same (TASK-063).
            if soak.private {
                let index = [t_a, t_a2, t_b].iter().position(|t| *t == thread).unwrap();
                let (private_thread, private_status) = private_statuses[index];
                layout_notes.push(check_layout(
                    &tg,
                    private_thread,
                    private_status,
                    &private_lines(soak.brief, &lines),
                    &answers,
                ));
            }
        }
        // All requests into the group (callback answers go to the user)
        // stay within the group's budget (TASK-068), per hub run and any
        // 60 s: 5 + 15 = 20, the fake's limit.
        let group = soak.limits.group.expect("a group budget");
        let window = Duration::from_secs(60);
        let allowed =
            f64::from(group.capacity) + window.as_secs_f64() / group.refill_every.as_secs_f64();
        let requests: Vec<(usize, Instant)> = calls
            .iter()
            .filter(|call| {
                call.kind != "callback" && call.outcome != "synthetic" && !private(call.kind)
            })
            .map(|call| (call.run, call.at))
            .collect();
        let mut peak = 0;
        for (i, (run, at)) in requests.iter().enumerate() {
            let inside = requests[i..]
                .iter()
                .take_while(|(r, t)| r == run && t.duration_since(*at) < window)
                .count();
            peak = peak.max(inside);
        }
        assert!(
            peak as f64 <= allowed,
            "{peak} requests into the group in 60 s (allowed {allowed})"
        );
        layout_notes.push(format!(
            "requests into the group (all but callback answers): peak {peak} in any 60 s (the group's budget allows {allowed:.0}, the fake answers 429 above 20)"
        ));
        // TASK-078: the group has a turn stream of its own.
        if soak.private {
            for thread in [t_a, t_a2, t_b] {
                assert!(
                    !tg.texts(thread)
                        .iter()
                        .any(|line| line == MIRROR_GAP_NOTICE),
                    "topic {thread}: the group fell behind"
                );
                let lines = shown_lines(&tg, thread)
                    .iter()
                    .filter(|line| line.starts_with("> ") || line.starts_with("• "))
                    .count();
                let writes = calls
                    .iter()
                    .filter(|call| {
                        call.kind == "write" && call.outcome == "ok" && call.thread == Some(thread)
                    })
                    .count();
                assert!(
                    writes <= lines,
                    "topic {thread}: {writes} writes for {lines} lines"
                );
                layout_notes.push(format!(
                    "group topic {thread}: {writes} writes for {lines} prompt and tool lines"
                ));
            }
            if soak.brief {
                for (thread, _) in &private_statuses {
                    let tool = shown_lines(&tg, *thread)
                        .into_iter()
                        .find(|line| line.starts_with("• "));
                    assert_eq!(tool, None, "private topic {thread} is brief");
                }
            }
            let by_kind = |kind: &str| {
                calls
                    .iter()
                    .filter(|call| call.kind == kind && call.outcome == "ok")
                    .count()
            };
            layout_notes.push(format!(
                "requests into the group by kind: send {}, stream {}, write {}, delete {}, edit {} (private topics {})",
                by_kind("send"),
                by_kind("stream"),
                by_kind("write"),
                by_kind("delete"),
                by_kind("edit"),
                if soak.brief { "brief" } else { "full" }
            ));
        }
    }

    // ---- report
    let count = |kind: &str| {
        calls
            .iter()
            .filter(|call| call.kind == kind && call.outcome == "ok")
            .count()
    };
    let stream_lines: usize = calls
        .iter()
        .filter(|call| call.kind == "stream" && call.outcome == "ok")
        .map(|call| call.text.lines().count())
        .sum();
    let mut report = String::new();
    let mode = if soak.live {
        "live (real bot)"
    } else if soak.brief {
        "fake Telegram, private chats on, private topics brief"
    } else if soak.private {
        "fake Telegram, private chats on"
    } else {
        "fake Telegram"
    };
    report.push_str(&format!(
        "# TASK-018 soak report\n\nmode: {mode}; duration {:.1} s; {} Telegram calls; {} hub runs\n\n",
        started.elapsed().as_secs_f64(),
        calls.len(),
        2
    ));
    report.push_str("| operation | Bot API method | accepted |\n|---|---|---|\n");
    let rolling: &[(&str, &str)] = if soak.status {
        &[
            ("write", "editMessageText (turn content, TASK-062)"),
            ("unpin", "unpinChatMessage"),
        ]
    } else {
        &[]
    };
    for &(kind, method) in [
        (
            "send",
            "sendMessage (replies, answers, notices, separators, blocks)",
        ),
        ("permission", "sendMessage (permission prompts)"),
        ("stream", "sendMessage (transcript stream)"),
        ("document", "sendDocument"),
        ("edit", "editMessageText"),
        ("react", "setMessageReaction"),
        ("callback", "answerCallbackQuery"),
        ("create_topic", "createForumTopic"),
        ("edit_topic", "editForumTopic"),
        ("delete", "deleteMessage (service messages)"),
    ]
    .iter()
    .chain(rolling)
    {
        report.push_str(&format!("| {kind} | {method} | {} |\n", count(kind)));
    }
    let errors = calls.iter().filter(|call| call.outcome == "error").count();
    let local = calls
        .iter()
        .filter(|call| call.outcome == "synthetic")
        .count();
    report.push_str(&format!(
        "\n- topics: {} (A, A #2, B); separators: {separators}; service messages: {} shown, {} deleted, {} left\n",
        count("create_topic"),
        service.len(),
        deleted.len(),
        left.len()
    ));
    report.push_str(&format!(
        "- 429: {} (retry_after {:?}), each followed by a pause of the whole queue and one retry; other errors: {errors}; answered locally (live: reactions and callback answers on simulated ids): {local}\n",
        floods.len(),
        floods
            .iter()
            .map(|flood| flood.wait)
            .collect::<Vec<_>>()
    ));
    let paused = floods
        .iter()
        .any(|flood| flood.at < p_a2.at && flood.at + flood.wait > t0);
    report.push_str(&format!(
        "- permission latency (request written to the agent -> sendMessage): A {} ms (other topic), A #2 {} ms (own topic behind its stream){}; A #2 burst lines written before the request and sent after the prompt: {behind_a2}\n",
        latency_a.as_millis(),
        latency_a2.as_millis(),
        if paused { ", includes a 429 pause" } else { "" }
    ));
    report.push_str(&format!(
        "- stream: {stream_lines} lines in {} messages; metered sends peak at {:.0}% of the bucket in any 1, 3 or 60 s window; smallest gap {} ms (bucket {} + 1 per {} ms, min gap {} ms)\n",
        count("stream"),
        worst_window * 100.0,
        min_gap.as_millis(),
        soak.limits.messages.capacity,
        soak.limits.messages.refill_every.as_millis(),
        soak.limits.messages.min_gap.as_millis()
    ));
    if !soak.status {
        report.push_str(
            "- edits and topic calls are counted separately and are not compared with the 20 messages/min group limit: Telegram publishes no number for them\n",
        );
    }
    for note in notes.iter().chain(&layout_notes) {
        report.push_str(&format!("- {note}\n"));
    }
    report.push_str(&format!(
        "- registry.json: 3 slots (A: {}, A #2: {}, B: {}), nested {} -> parent {}\n",
        short(A5),
        short(A2),
        short(B1),
        short(NESTED),
        short(A1)
    ));
    drop(hub);
    drop((a1, a2, b1, a5));
    report
}
