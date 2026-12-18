//! TASK-058: the status line numbers reach a hub that is slower than the
//! status line may wait, through the real `cctg agent` of the session. The
//! real `cctg statusline` keeps them in `<state>/status/<session>.json`; the
//! agent sends them over its link after the hub told it its session
//! (`bound`). The hub here is a hand-written one that answers the handshake
//! only after [`DELAY`], well past the 80 ms the status line gives a POST.
//! With a hub that never says `bound` (built before TASK-058) the status
//! line posts the numbers itself, as before, to a hub on this machine.

use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr, TcpListener as StdListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cctg::wire::{self, AgentMsg, HubMsg, SecondWindow};
use tokio::io::BufReader;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

mod common;

const SECRET: &str = "statusline-agent-secret-0123456789";
const SESSION: &str = "5e551017-0000-4000-8000-000000000058";
/// The hub's answer to the handshake comes this late.
const DELAY: Duration = Duration::from_millis(300);
const WAIT: Duration = Duration::from_secs(20);
const INPUT: &str = "{\"session_id\":\"5e551017-0000-4000-8000-000000000058\",\"model\":{\"display_name\":\"Opus 5.5\"},\"effort\":{\"level\":\"high\"},\"context_window\":{\"used_percentage\":50.4},\"rate_limits\":{\"five_hour\":{\"used_percentage\":3},\"seven_day\":{\"used_percentage\":91.6}}}";

/// A hub that accepts one agent, answers its handshake after [`DELAY`],
/// says `bound` for [`SESSION`] when `bound`, and hands every agent message
/// to the returned receiver.
async fn slow_hub(bound: bool) -> (String, mpsc::Receiver<AgentMsg>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (tx, rx) = mpsc::channel(64);
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);
        let mut line = Vec::new();
        loop {
            line.clear();
            if wire::read_line(&mut reader, &mut line).await.is_err() {
                return;
            }
            let Ok(msg) = wire::decode::<AgentMsg>(&line) else {
                continue;
            };
            let register = matches!(msg, AgentMsg::Register(_));
            if tx.send(msg).await.is_err() {
                return;
            }
            if register {
                tokio::time::sleep(DELAY).await;
                let registered = HubMsg::Registered {
                    files: false,
                    heartbeat: false,
                    albums: false,
                    reply_permits: None,
                    file_grant: false,
                };
                wire::write_msg(&mut write, &registered).await.unwrap();
                if bound {
                    tokio::time::sleep(DELAY).await;
                    let bound = HubMsg::Bound {
                        watch_shells: true,
                        session_id: SESSION.into(),
                    };
                    wire::write_msg(&mut write, &bound).await.unwrap();
                }
            }
        }
    });
    (addr, rx)
}

/// A hook endpoint on this machine that counts the connections made to it.
fn counting_hook() -> (String, Arc<AtomicUsize>) {
    let listener = StdListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let count = Arc::new(AtomicUsize::new(0));
    let counted = count.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            counted.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    (addr, count)
}

fn home(test: &str, agent_addr: &str, hook_addr: &str) -> PathBuf {
    let home = common::own_tmp().join(format!("statusline-agent-{test}"));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join(".cctg")).unwrap();
    std::fs::write(
        home.join(".cctg").join("device.env"),
        format!(
            "CCTG_HUB_SECRET={SECRET}\nCCTG_HUB_AGENT_ADDR={agent_addr}\n\
             CCTG_HUB_HOOK_ADDR={hook_addr}\nCCTG_HOST=box\n"
        ),
    )
    .unwrap();
    home
}

fn status_file(home: &Path, ext: &str) -> PathBuf {
    home.join(".cctg")
        .join("status")
        .join(format!("{SESSION}.{ext}"))
}

/// The session's `cctg agent`; its stdin stays open until the caller drops it.
fn agent(home: &Path) -> Child {
    common::spawn(
        common::cctg(home)
            .arg("agent")
            .current_dir(home)
            .env("CLAUDE_CODE_SESSION_ID", SESSION)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )
    .expect("cctg agent starts")
}

/// Runs `cctg statusline` with `input`: its exit code and how long it took.
fn statusline(home: &Path, input: &str) -> (Option<i32>, Duration) {
    let started = Instant::now();
    let mut child = common::spawn(
        common::cctg(home)
            .current_dir(home)
            .env("GIT_CEILING_DIRECTORIES", home.parent().unwrap())
            .arg("statusline")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )
    .expect("cctg statusline starts");
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.as_bytes()).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(!String::from_utf8_lossy(&output.stderr).contains(SECRET));
    (output.status.code(), started.elapsed())
}

/// Ends the agent the way Claude Code does: closes its stdin.
fn stop(mut agent: Child) {
    drop(agent.stdin.take());
    let started = Instant::now();
    while agent.try_wait().unwrap().is_none() {
        assert!(started.elapsed() < WAIT, "the agent did not end");
        std::thread::sleep(Duration::from_millis(20));
    }
}

async fn wait_for(what: &str, ready: impl Fn() -> bool) {
    let started = Instant::now();
    while !ready() {
        assert!(started.elapsed() < WAIT, "{what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The next message of the agent that is not a ping.
async fn next(messages: &mut mpsc::Receiver<AgentMsg>, wait: Duration) -> Option<AgentMsg> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        match tokio::time::timeout_at(deadline, messages.recv()).await {
            Ok(Some(AgentMsg::Ping)) => {}
            Ok(msg) => return msg,
            Err(_) => return None,
        }
    }
}

/// The limits of the agent's next `StatusLine` frame.
async fn limits(
    messages: &mut mpsc::Receiver<AgentMsg>,
) -> (Option<u32>, Option<u32>, Option<SecondWindow>, Option<bool>) {
    match next(messages, WAIT).await {
        Some(AgentMsg::StatusLine {
            five_hour,
            seven_day,
            seven_day_window,
            limits_stale,
            ..
        }) => (five_hour, seven_day, seven_day_window, limits_stale),
        other => panic!("no numbers: {other:?}"),
    }
}

/// A hub that was offline for more than a completed-id ring must still
/// learn the earliest completion. No transcript_read, frontend or Stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_recovery_reports_each_page_and_only_after_bound() {
    let (agent_addr, mut messages) = slow_hub(true).await;
    let (hook_addr, posts) = counting_hook();
    let home = home("shells", &agent_addr, &hook_addr);
    let project = home.join(".claude/projects/own");
    std::fs::create_dir_all(&project).unwrap();
    let path = project.join(format!("{SESSION}.jsonl"));
    let mut file = std::fs::File::create(&path).unwrap();
    let notice = |n: usize| {
        let prompt = format!(
            "<task-notification>\n<task-id>s{n}</task-id>\n<tool-use-id>c{n}</tool-use-id>\n<status>completed</status>\n<summary>private output</summary>\n</task-notification>"
        );
        serde_json::json!({"sessionId":SESSION,"type":"attachment","attachment":{
            "type":"queued_command", "commandMode":"task-notification", "prompt":prompt,
            "origin":{"kind":"task-notification","producer":"session-task"}
        }})
    };
    for n in 0..=350 {
        let call = format!("c{n}");
        let start = serde_json::json!({"sessionId":SESSION,"type":"assistant","uuid":call,
            "message":{"role":"assistant","content":[{"type":"tool_use","id":call,"name":"Bash"}]}});
        let result = serde_json::json!({"sessionId":SESSION,"type":"user","sourceToolAssistantUUID":call,
            "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":call}]},
            "toolUseResult":{"backgroundTaskId":format!("s{n}")}});
        writeln!(file, "{start}\n{result}").unwrap();
        if n < 350 {
            writeln!(file, "{}", notice(n)).unwrap();
        }
    }
    file.flush().unwrap();
    let agent = agent(&home);
    assert!(matches!(
        next(&mut messages, WAIT).await,
        Some(AgentMsg::Hello { .. })
    ));
    assert!(matches!(
        next(&mut messages, WAIT).await,
        Some(AgentMsg::Register(_))
    ));
    let mut ended = std::collections::BTreeSet::new();
    loop {
        let Some(AgentMsg::ShellState {
            session_id,
            live,
            finished,
            ..
        }) = next(&mut messages, WAIT).await
        else {
            panic!("missing shell page")
        };
        assert_eq!(session_id, SESSION);
        for pair in finished {
            assert!(
                ended.insert(pair),
                "a completion repeated within one connection"
            );
        }
        if !live.is_empty() {
            assert_eq!(live, [("s350".into(), "c350".into())]);
            break;
        }
    }
    assert_eq!(ended.len(), 350);
    assert!(ended.contains(&("s0".into(), "c0".into())));
    writeln!(file, "{}", notice(350)).unwrap();
    file.flush().unwrap();
    assert!(
        matches!(next(&mut messages,WAIT).await,Some(AgentMsg::ShellState {live,finished,..})
        if live.is_empty() && finished == [("s350".into(),"c350".into())])
    );
    assert_eq!(posts.load(Ordering::SeqCst), 0);
    tokio::task::spawn_blocking(move || stop(agent))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_hub_gets_the_numbers_through_the_agent_and_no_post_is_made() {
    let (agent_addr, mut messages) = slow_hub(true).await;
    let (hook_addr, posts) = counting_hook();
    let home = home("slow", &agent_addr, &hook_addr);
    let agent = agent(&home);
    assert!(matches!(
        next(&mut messages, WAIT).await,
        Some(AgentMsg::Hello { .. })
    ));
    match next(&mut messages, WAIT).await {
        Some(AgentMsg::Register(register)) => {
            assert_eq!(register.session_id, SESSION);
            assert!(register.status_lines);
        }
        other => panic!("no register: {other:?}"),
    }
    // The agent marks the session once the hub said `bound`.
    wait_for("the agent's mark", || status_file(&home, "agent").is_file()).await;

    let (code, took) = {
        let home = home.clone();
        tokio::task::spawn_blocking(move || statusline(&home, INPUT))
            .await
            .unwrap()
    };
    assert_eq!(code, Some(0));
    // No hub is waited for: only the process and its own line.
    assert!(took < Duration::from_secs(2), "{took:?}");
    match next(&mut messages, WAIT).await {
        Some(AgentMsg::StatusLine {
            session_id,
            model,
            effort,
            context,
            five_hour,
            seven_day,
            seven_day_window,
            limits_stale,
        }) => {
            assert_eq!(session_id, SESSION);
            assert_eq!(model.as_deref(), Some("Opus 5.5"));
            assert_eq!(effort.as_deref(), Some("high"));
            assert_eq!(
                (context, five_hour, seven_day),
                (Some(50), Some(3), Some(92))
            );
            assert_eq!((seven_day_window, limits_stale), (None, None));
        }
        other => panic!("no numbers: {other:?}"),
    }
    // The same numbers again are not sent twice, and nothing was posted.
    let (code, _) = {
        let home = home.clone();
        tokio::task::spawn_blocking(move || statusline(&home, INPUT))
            .await
            .unwrap()
    };
    assert_eq!(code, Some(0));
    assert_eq!(next(&mut messages, Duration::from_millis(2500)).await, None);
    assert_eq!(posts.load(Ordering::SeqCst), 0);
    // The file holds the numbers and the session id only.
    let kept = std::fs::read_to_string(status_file(&home, "json")).unwrap();
    assert!(!kept.contains(SECRET) && !kept.contains('@'), "{kept}");

    // The agent leaves with its session's files.
    tokio::task::spawn_blocking(move || stop(agent))
        .await
        .unwrap();
    assert!(!status_file(&home, "json").exists());
    assert!(!status_file(&home, "agent").exists());
}

/// TASK-110: a session on a third-party backend has no `rate_limits` in
/// its status line input; the numbers come from `usage_cache.json`, with
/// the stale mark while the last poll failed, and a fresh cache with the
/// same numbers is a new frame without the mark.
#[tokio::test(flavor = "multi_thread")]
async fn a_third_party_backend_gets_the_cache_numbers_and_the_stale_mark() {
    const KIMI_INPUT: &str = "{\"session_id\":\"5e551017-0000-4000-8000-000000000058\",\"model\":{\"id\":\"kimi-for-coding\",\"display_name\":\"Kimi for Coding\"}}";
    let (agent_addr, mut messages) = slow_hub(true).await;
    let (hook_addr, posts) = counting_hook();
    let home = home("kimi", &agent_addr, &hook_addr);
    let agent = agent(&home);
    assert!(matches!(
        next(&mut messages, WAIT).await,
        Some(AgentMsg::Hello { .. })
    ));
    assert!(matches!(
        next(&mut messages, WAIT).await,
        Some(AgentMsg::Register(_))
    ));
    wait_for("the agent's mark", || status_file(&home, "agent").is_file()).await;

    // The poller ran just now but the provider failed: old numbers, `ok:
    // false`, a fresh `fetched_at` — the terminal's `?` case.
    let cache = |ok: bool| {
        let dir = home.join(".claude");
        std::fs::create_dir_all(&dir).unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        std::fs::write(
            dir.join("usage_cache.json"),
            format!(
                "{{\"kimi\": {{\"5h\": 82, \"mo\": 15, \"ok\": {ok}}}, \"fetched_at\": {now}}}"
            ),
        )
        .unwrap();
    };
    cache(false);
    let (code, _) = {
        let home = home.clone();
        tokio::task::spawn_blocking(move || statusline(&home, KIMI_INPUT))
            .await
            .unwrap()
    };
    assert_eq!(code, Some(0));
    assert_eq!(
        limits(&mut messages).await,
        (Some(82), Some(15), Some(SecondWindow::Month), Some(true))
    );
    // The same numbers from a fresh cache: a new frame, the stale mark
    // gone; `Some(false)` still says the numbers came from the cache.
    cache(true);
    let (code, _) = {
        let home = home.clone();
        tokio::task::spawn_blocking(move || statusline(&home, KIMI_INPUT))
            .await
            .unwrap()
    };
    assert_eq!(code, Some(0));
    assert_eq!(
        limits(&mut messages).await,
        (Some(82), Some(15), Some(SecondWindow::Month), Some(false))
    );
    // The agent took them all: nothing was posted.
    assert_eq!(posts.load(Ordering::SeqCst), 0);
    tokio::task::spawn_blocking(move || stop(agent))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn with_a_hub_before_task_058_the_status_line_posts_as_before() {
    let (agent_addr, mut messages) = slow_hub(false).await;
    let (hook_addr, posts) = counting_hook();
    let home = home("old-hub", &agent_addr, &hook_addr);
    let agent = agent(&home);
    assert!(matches!(
        next(&mut messages, WAIT).await,
        Some(AgentMsg::Hello { .. })
    ));
    assert!(matches!(
        next(&mut messages, WAIT).await,
        Some(AgentMsg::Register(_))
    ));
    let (code, _) = {
        let home = home.clone();
        tokio::task::spawn_blocking(move || statusline(&home, INPUT))
            .await
            .unwrap()
    };
    assert_eq!(code, Some(0));
    // No `bound`, no mark: the status line posts to the hub on this machine,
    // and the agent sends nothing the old hub would not know.
    wait_for("the status line's post", || {
        posts.load(Ordering::SeqCst) > 0
    })
    .await;
    assert!(!status_file(&home, "agent").exists());
    assert_eq!(next(&mut messages, Duration::from_millis(2500)).await, None);
    tokio::task::spawn_blocking(move || stop(agent))
        .await
        .unwrap();
}
