//! `cctg agent` as Claude Code runs it: JSON-RPC over the real stdin and
//! stdout of the binary. stdout must carry one JSON object per line and
//! nothing else, also while the hub link fails and logs.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

mod common;

const SECRET: &str = "agent-stdio-secret-0123456789";

/// A hub address that accepts and hangs up at once: the agent's handshake
/// fails fast and it logs a warning.
fn slamming_hub() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr").to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            drop(stream);
        }
    });
    addr
}

/// A port with no listener, held so none can come (TASK-066). On Windows
/// the connect may remain pending until the agent timeout; MCP stdio must
/// keep progressing independently.
fn unreachable_hub() -> (tokio::net::TcpSocket, String) {
    let (held, port) = common::held_port();
    (held, format!("127.0.0.1:{port}"))
}

/// Completes the two agent writes, then rejects the wire version. The agent
/// retries while its MCP stdio loop must remain usable.
fn version_rejecting_hub() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr").to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                continue;
            }
            line.clear();
            if reader.read_line(&mut line).is_err() {
                continue;
            }
            let mut stream = stream;
            let _ = stream.write_all(b"{\"v\":1,\"type\":\"rejected\",\"reason\":\"version\"}\n");
            let _ = stream.flush();
        }
    });
    addr
}

struct Run {
    status_ok: bool,
    stdout: Vec<Value>,
    stdout_raw: String,
    stderr: String,
}

/// Upper bound for a log line the test waits for; a stall shows up as a
/// hang, so a generous bound only protects against a loaded host.
const WAIT: Duration = Duration::from_secs(60);

/// Runs the agent on `lines`, then closes its stdin: once its stderr
/// contains `logged` (the hub link's failure, which a loaded host can delay
/// by seconds: TASK-071), or after a short pause when nothing is awaited.
fn run_agent(envs: &[(&str, &str)], lines: &[&str], logged: Option<&str>) -> Run {
    let home = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("agent-stdio-home");
    std::fs::create_dir_all(&home).expect("home");
    // Never the developer's own device config or session.
    let mut command = common::cctg(&home);
    command
        .arg("agent")
        .current_dir(&home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in envs {
        command.env(key, value);
    }
    let mut child = common::spawn(&mut command).expect("cctg starts");
    let stderr = Arc::new(Mutex::new(Vec::new()));
    let reader = {
        let mut pipe = child.stderr.take().expect("stderr");
        let stderr = stderr.clone();
        std::thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                stderr.lock().unwrap().extend_from_slice(&chunk[..n]);
            }
        })
    };
    let logged_text = || String::from_utf8_lossy(&stderr.lock().unwrap()).into_owned();
    let mut stdin = child.stdin.take().expect("stdin");
    for line in lines {
        stdin.write_all(line.as_bytes()).expect("write");
        stdin.write_all(b"\n").expect("write");
    }
    stdin.flush().expect("flush");
    match logged {
        Some(needle) => {
            let asked = Instant::now();
            while !logged_text().contains(needle) {
                assert!(
                    asked.elapsed() < WAIT,
                    "no {needle:?} in stderr: {}",
                    logged_text()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        None => std::thread::sleep(Duration::from_millis(200)),
    }
    drop(stdin);
    let started = Instant::now();
    let output = child.wait_with_output().expect("cctg ends");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "closing stdin ends the agent"
    );
    reader.join().expect("stderr read");
    let stdout_raw = String::from_utf8(output.stdout).expect("utf-8 stdout");
    let stdout = stdout_raw
        .lines()
        .map(|line| {
            let value: Value = serde_json::from_str(line)
                .unwrap_or_else(|_| panic!("stdout line is not JSON: {line:?}"));
            assert!(value.is_object(), "{line}");
            assert_eq!(value["jsonrpc"], "2.0", "{line}");
            value
        })
        .collect();
    Run {
        status_ok: output.status.success(),
        stdout,
        stdout_raw,
        stderr: logged_text(),
    }
}

const SCRIPT: &[&str] = &[
    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{}}}"#,
    r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    r#"{"jsonrpc":"2.0","id":6,"method":"ping"}"#,
    r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
    r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"reply","arguments":{"text":"hi"}}}"#,
    r#"{"jsonrpc":"2.0","id":4,"method":"prompts/list"}"#,
    "this is not json {",
    "",
    r#"{"id":7,"method":"tools/list"}"#,
    r#"{"jsonrpc":"2.0","id":8,"method":"tools/list","params":5}"#,
    r#"{"jsonrpc":"2.0","id":5,"method":"tools/list"}"#,
];

fn by_id(run: &Run, id: i64) -> &Value {
    run.stdout
        .iter()
        .find(|value| value["id"] == id)
        .unwrap_or_else(|| panic!("no answer for id {id}: {}", run.stdout_raw))
}

fn assert_mcp_stayed_usable(run: &Run) {
    assert!(run.status_ok, "{}", run.stderr);
    assert_eq!(run.stdout.len(), 9, "{}", run.stdout_raw);
    assert_eq!(by_id(run, 2)["result"]["tools"][0]["name"], "reply");
    assert_eq!(by_id(run, 5)["result"]["tools"][0]["name"], "reply");
    assert_eq!(by_id(run, 6)["result"], serde_json::json!({}));
    assert!(!run.stdout_raw.contains(SECRET));
    assert!(!run.stderr.contains(SECRET));
}

#[test]
fn a_full_session_with_a_failing_hub_keeps_stdout_pure() {
    let hub = slamming_hub();
    let run = run_agent(
        &[
            ("CCTG_HUB_SECRET", SECRET),
            ("CCTG_HUB_AGENT_ADDR", &hub),
            (
                "CLAUDE_CODE_SESSION_ID",
                "5e551017-0000-4000-8000-00000000abcd",
            ),
            ("CLAUDE_CODE_ENTRYPOINT", "cli"),
        ],
        SCRIPT,
        Some("hub link"),
    );
    assert!(run.status_ok, "{}", run.stderr);
    // Nine answers (ids 1-6 and 8, one parse error, one invalid request
    // without an id), no notification.
    assert_eq!(run.stdout.len(), 9, "{}", run.stdout_raw);
    assert_eq!(
        by_id(&run, 1)["result"]["capabilities"]["experimental"]["claude/channel"],
        serde_json::json!({})
    );
    assert_eq!(by_id(&run, 2)["result"]["tools"][0]["name"], "reply");
    // No registration yet: the tool cannot promise admission or queue
    // a legacy body that would bypass negotiation on a subsequent link.
    let reply = &by_id(&run, 3)["result"];
    assert_eq!(reply["isError"], true);
    assert!(
        reply["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("not accepted")
    );
    assert_eq!(by_id(&run, 4)["error"]["code"], -32601);
    assert_eq!(by_id(&run, 5)["result"]["tools"][0]["name"], "reply");
    assert_eq!(by_id(&run, 6)["result"], serde_json::json!({}));
    assert_eq!(by_id(&run, 8)["error"]["code"], -32600);
    for code in [-32700, -32600] {
        assert!(
            run.stdout
                .iter()
                .any(|value| value["id"].is_null() && value["error"]["code"] == code),
            "{}",
            run.stdout_raw
        );
    }
    // The failing link did log, and only to stderr.
    assert!(run.stderr.contains("hub link"), "{}", run.stderr);
    for leaked in ["hub link", "WARN", "INFO", SECRET] {
        assert!(!run.stdout_raw.contains(leaked), "{leaked} on stdout");
    }
    assert!(!run.stderr.contains(SECRET));
}

#[test]
fn headless_and_unconfigured_agents_answer_without_a_hub() {
    let hub = slamming_hub();
    for envs in [
        vec![
            ("CCTG_HUB_SECRET", SECRET),
            ("CCTG_HUB_AGENT_ADDR", hub.as_str()),
            (
                "CLAUDE_CODE_SESSION_ID",
                "5e551017-0000-4000-8000-00000000abcd",
            ),
            ("CLAUDE_CODE_ENTRYPOINT", "sdk-cli"),
        ],
        vec![(
            "CLAUDE_CODE_SESSION_ID",
            "5e551017-0000-4000-8000-00000000abcd",
        )],
        vec![("CCTG_HUB_SECRET", SECRET)],
    ] {
        let run = run_agent(&envs, SCRIPT, None);
        assert!(run.status_ok, "{}", run.stderr);
        assert_eq!(run.stdout.len(), 9, "{}", run.stdout_raw);
        assert_eq!(by_id(&run, 3)["result"]["isError"], true);
        assert!(
            !run.stderr.contains("hub link not established"),
            "{}",
            run.stderr
        );
    }
}

#[test]
fn an_unreachable_listener_does_not_block_mcp_stdio() {
    let (_held, hub) = unreachable_hub();
    let run = run_agent(
        &[
            ("CCTG_HUB_SECRET", SECRET),
            ("CCTG_HUB_AGENT_ADDR", &hub),
            (
                "CLAUDE_CODE_SESSION_ID",
                "5e551017-0000-4000-8000-00000000abcd",
            ),
            ("CLAUDE_CODE_ENTRYPOINT", "cli"),
        ],
        SCRIPT,
        None,
    );
    assert_mcp_stayed_usable(&run);
}

#[test]
fn a_hub_version_rejection_does_not_block_mcp_stdio() {
    let hub = version_rejecting_hub();
    let run = run_agent(
        &[
            ("CCTG_HUB_SECRET", SECRET),
            ("CCTG_HUB_AGENT_ADDR", &hub),
            (
                "CLAUDE_CODE_SESSION_ID",
                "5e551017-0000-4000-8000-00000000abcd",
            ),
            ("CLAUDE_CODE_ENTRYPOINT", "cli"),
        ],
        SCRIPT,
        Some("Version"),
    );
    assert_mcp_stayed_usable(&run);
    assert!(run.stderr.contains("Version"), "{}", run.stderr);
}
