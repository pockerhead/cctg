//! `cctg statusline` as Claude Code runs it (TASK-029): a process with the
//! status line JSON on stdin, configured through `<home>/.cctg/device.env`,
//! chaining the `statusLine.command` of `<home>/.claude/settings.json`.
//! What it prints is what the terminal shows, so a configured command's
//! output must pass byte for byte.

use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cctg::hub::ingress;
use cctg::wire::{HookEvent, HookPost, SecondWindow, Secret};
use tokio::sync::mpsc;

mod common;

const SECRET: &str = "statusline-cli-secret-0123456789";

/// A status line input with bytes a lossy pass would change: no final
/// newline, non-ASCII text, CRLF inside a string.
const INPUT: &str = "{\"session_id\":\"5e551017-0000-4000-8000-000000000031\",\"model\":{\"display_name\":\"Опус 5.5\"},\"effort\":{\"level\":\"high\"},\"context_window\":{\"used_percentage\":50.4},\"rate_limits\":{\"five_hour\":{\"used_percentage\":3},\"seven_day\":{\"used_percentage\":91.6}},\"note\":\"a\\r\\nb\"}";

/// A home whose `.cctg/device.env` points at `addr` and whose Claude Code
/// user settings carry `command` as the status line.
fn home(test: &str, addr: &str, command: Option<&str>) -> PathBuf {
    let home = common::own_tmp().join(format!("statusline-cli-{test}"));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join(".cctg")).unwrap();
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::write(
        home.join(".cctg").join("device.env"),
        format!("CCTG_HUB_SECRET={SECRET}\nCCTG_HUB_HOOK_ADDR={addr}\nCCTG_HOST=box\n"),
    )
    .unwrap();
    if let Some(command) = command {
        let settings =
            serde_json::json!({ "statusLine": { "type": "command", "command": command } });
        std::fs::write(
            home.join(".claude").join("settings.json"),
            settings.to_string(),
        )
        .unwrap();
    }
    home
}

/// Runs `cctg statusline`; the exit code is left to the caller.
fn run(home: &Path, extra_env: &[(&str, &str)]) -> (Output, Duration) {
    run_input(home, extra_env, INPUT)
}

/// Runs `cctg statusline` in `home` with `input` on stdin. An input
/// without a folder of its own shows `home`'s name, and git looks for no
/// repository above `home` (the test target directory may sit inside a
/// clone).
fn run_input(home: &Path, extra_env: &[(&str, &str)], input: &str) -> (Output, Duration) {
    let started = Instant::now();
    let mut command = common::cctg(home);
    // `common::isolate` removes these by their exact spelling in this
    // process's environment; on Windows their casing may differ.
    command
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CCTG_STATUSLINE");
    command
        .current_dir(home)
        .env("GIT_CEILING_DIRECTORIES", home.parent().unwrap())
        .arg("statusline")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in extra_env {
        command.env(name, value);
    }
    let mut child = common::spawn(&mut command).expect("cctg starts");
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.as_bytes()).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains(SECRET), "{stderr}");
    (output, started.elapsed())
}

async fn hub() -> (String, mpsc::Receiver<HookPost>) {
    let listener = ingress::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (tx, rx) = mpsc::channel(16);
    tokio::spawn(ingress::serve_hooks(
        listener,
        Secret::parse(SECRET).unwrap(),
        tx,
    ));
    (addr, rx)
}

/// Claude Code runs status line commands through Git Bash on Windows; these
/// tests need it (as Claude Code on Windows does).
fn has_shell() -> bool {
    !cfg!(windows)
        || cctg::statusline::git_bash(&|name| std::env::var(name).ok(), &|path| path.is_file())
            .is_some()
}

async fn in_blocking(home: PathBuf, extra_env: Vec<(&'static str, &'static str)>) -> Output {
    tokio::task::spawn_blocking(move || run(&home, &extra_env).0)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_users_command_gets_the_same_stdin_and_its_output_passes_byte_for_byte() {
    if !has_shell() {
        eprintln!("no Git Bash: skipped");
        return;
    }
    let (addr, mut events) = hub().await;
    let home = home("cat", &addr, Some("cat"));
    let output = in_blocking(home, Vec::new()).await;
    assert_eq!(output.stdout, INPUT.as_bytes());
    assert_eq!(output.status.code(), Some(0));
    // The numbers went to the hub, rounded, without the input's other text.
    let post = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("hub got the numbers")
        .unwrap();
    assert_eq!(post.session_id, "5e551017-0000-4000-8000-000000000031");
    assert_eq!(
        post.event,
        HookEvent::StatusLine {
            model: Some("Опус 5.5".into()),
            effort: Some("high".into()),
            context: Some(50),
            five_hour: Some(3),
            seven_day: Some(92),
            seven_day_window: None,
            limits_stale: None,
        }
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn colours_lines_a_failing_exit_and_empty_output_pass_unchanged() {
    if !has_shell() {
        eprintln!("no Git Bash: skipped");
        return;
    }
    let (addr, _events) = hub().await;
    let home = home("ansi", &addr, Some(r"printf 'a\033[31mb\nc'; exit 3"));
    let output = in_blocking(home, Vec::new()).await;
    assert_eq!(output.stdout, b"a\x1b[31mb\nc");
    // Its exit code too: Claude Code blanks the line on a non-zero one.
    assert_eq!(output.status.code(), Some(3));
    // A command that prints nothing shows nothing, not cctg's line.
    let home = self::home("empty", &addr, Some("true"));
    let output = in_blocking(home, Vec::new()).await;
    assert_eq!(output.stdout, b"");
    assert_eq!(output.status.code(), Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_command_or_inside_one_cctg_prints_its_own_line() {
    let (addr, mut events) = hub().await;
    let home = home("own", &addr, None);
    let output = in_blocking(home, Vec::new()).await;
    assert_eq!(output.status.code(), Some(0));
    // No repository, no Claude Code login: no branch, no account.
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "\x1b[1mОпус 5.5\x1b[0m [high] dir:statusline-cli-own ctx:50%\n\
         5h:3% \x1b[33m7d:92%\x1b[0m"
    );
    tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("hub got the numbers");
    // Run from inside the user's command: no chain again, no second POST.
    let home = self::home("nested", &addr, Some("cat"));
    let output = in_blocking(home, vec![("CCTG_STATUSLINE", "1")]).await;
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "\x1b[1mОпус 5.5\x1b[0m [high] dir:statusline-cli-nested ctx:50%\n\
         5h:3% \x1b[33m7d:92%\x1b[0m"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(500), events.recv())
            .await
            .is_err()
    );
}

/// `git` in `dir`, for setting up a repository.
fn git(dir: &Path, args: &[&str]) -> bool {
    common::status(
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )
    .is_ok_and(|status| status.success())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_own_line_shows_the_branch_and_the_account_and_the_hub_never_gets_the_email() {
    const EMAIL: &str = "statusline-cli@example.invalid";
    let (addr, mut events) = hub().await;
    let home = home("account", &addr, None);
    std::fs::write(
        home.join(".claude.json"),
        serde_json::json!({ "numStartups": 1, "oauthAccount": { "emailAddress": EMAIL } })
            .to_string(),
    )
    .unwrap();
    let repo = home.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let _ = std::fs::remove_file(repo.join("new.txt"));
    if !git(&repo, &["init", "-q", "-b", "topic"]) {
        eprintln!("no git: skipped");
        return;
    }
    let mut input: serde_json::Value = serde_json::from_str(INPUT).unwrap();
    input["workspace"] = serde_json::json!({ "current_dir": repo.to_str().unwrap() });
    let input = input.to_string();
    let line = |dirty: &str| {
        format!(
            "\x1b[1mОпус 5.5\x1b[0m [high] \x1b[36mbr:topic{dirty}\x1b[0m dir:repo ctx:50%\n\
             acc:{EMAIL} 5h:3% \x1b[33m7d:92%\x1b[0m"
        )
    };

    // A clean work tree (nothing committed yet), then an untracked file.
    for (dirty, file) in [("", false), ("*", true)] {
        if file {
            std::fs::write(repo.join("new.txt"), "x").unwrap();
        }
        let (output, took) = {
            let (home, input) = (home.clone(), input.clone());
            tokio::task::spawn_blocking(move || run_input(&home, &[], &input))
                .await
                .unwrap()
        };
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(String::from_utf8(output.stdout).unwrap(), line(dirty));
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains("example.invalid"),
            "the email went to the log"
        );
        // git runs under a timeout: the line stays quick.
        assert!(took < Duration::from_secs(3), "{took:?}");
        let post = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("hub got the numbers")
            .unwrap();
        let body = serde_json::to_string(&post).unwrap();
        assert!(!body.contains("example.invalid"), "{body}");
        assert!(!format!("{post:?}").contains("example.invalid"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_hub_adds_well_under_150_ms() {
    let (addr, _events) = hub().await;
    // A port nobody listens on, held so none can come (TASK-066): on
    // Windows a connect there lasts until the client gives up.
    let (_held, closed) = common::held_port();
    let closed = format!("127.0.0.1:{closed}");
    let up = home("up", &addr, None);
    let down = home("down", &closed, None);
    let best = |home: PathBuf| (0..5).map(|_| run(&home, &[]).1).min().unwrap();
    let (up, down) = tokio::task::spawn_blocking(move || (best(up), best(down)))
        .await
        .unwrap();
    let extra = down.saturating_sub(up);
    assert!(
        extra < Duration::from_millis(150),
        "hub up {up:?}, down {down:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_that_prints_too_much_is_cut_without_waiting_for_the_timeout() {
    if !has_shell() {
        eprintln!("no Git Bash: skipped");
        return;
    }
    let (addr, _events) = hub().await;
    let home = home(
        "large",
        &addr,
        Some(r"head -c 300000 /dev/zero | tr '\0' a"),
    );
    let (output, took) = tokio::task::spawn_blocking(move || run(&home, &[]))
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stdout.len(), 64 << 10);
    assert!(output.stdout.iter().all(|byte| *byte == b'a'));
    assert!(took < Duration::from_secs(5), "{took:?}");
}

// ---------------------------------------------------------------- TASK-110
// Third-party backends (kimi, codex) get no `rate_limits` in the status
// line input; the numbers come from `<home>/.claude/usage_cache.json`.

/// A status line input of a third-party session: a `model.id`, no
/// `rate_limits`. The display name is a free label on purpose: the provider
/// is read from the id only.
fn third_party_input(model_id: &str) -> String {
    serde_json::json!({
        "session_id": "5e551017-0000-4000-8000-000000000031",
        "model": { "id": model_id, "display_name": "Чужая подпись" },
    })
    .to_string()
}

/// Writes `<home>/.claude/usage_cache.json` with `fetched_at` of now.
fn usage_cache(home: &Path, entries: &str) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let dir = home.join(".claude");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("usage_cache.json"),
        format!("{{{entries}, \"fetched_at\": {now}}}"),
    )
    .unwrap();
}

/// Runs the status line with `input` and returns the posted event.
async fn posted(home: &Path, events: &mut mpsc::Receiver<HookPost>, input: &str) -> HookEvent {
    let (home, input) = (home.to_owned(), input.to_owned());
    let output = tokio::task::spawn_blocking(move || run_input(&home, &[], &input))
        .await
        .unwrap()
        .0;
    assert_eq!(output.status.code(), Some(0));
    let post = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("hub got the numbers")
        .unwrap();
    post.event
}

#[tokio::test(flavor = "multi_thread")]
async fn kimi_gets_5h_and_mo_codex_gets_7d_from_the_cache() {
    let (addr, mut events) = hub().await;
    let home = home("cache", &addr, None);
    usage_cache(
        &home,
        "\"kimi\": {\"5h\": 82, \"mo\": 15, \"ok\": true}, \"codex\": {\"7d\": 28, \"ok\": true}",
    );
    let kimi = posted(&home, &mut events, &third_party_input("kimi-for-coding")).await;
    assert_eq!(
        kimi,
        HookEvent::StatusLine {
            model: Some("Чужая подпись".into()),
            effort: None,
            context: None,
            five_hour: Some(82),
            seven_day: Some(15),
            seven_day_window: Some(SecondWindow::Month),
            limits_stale: Some(false),
        }
    );
    let codex = posted(&home, &mut events, &third_party_input("gpt-5.1-codex")).await;
    assert_eq!(
        codex,
        HookEvent::StatusLine {
            model: Some("Чужая подпись".into()),
            effort: None,
            context: None,
            five_hour: None,
            seven_day: Some(28),
            seven_day_window: None,
            limits_stale: Some(false),
        }
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn codex_gets_5h_and_7d_from_the_cache() {
    let (addr, mut events) = hub().await;
    let home = home("cache-5h", &addr, None);
    usage_cache(&home, "\"codex\": {\"5h\": 12, \"7d\": 34, \"ok\": true}");
    let codex = posted(&home, &mut events, &third_party_input("gpt-5.1-codex")).await;
    // Both windows arrive; no month tag, so the second renders as `7d`.
    assert_eq!(
        codex,
        HookEvent::StatusLine {
            model: Some("Чужая подпись".into()),
            effort: None,
            context: None,
            five_hour: Some(12),
            seven_day: Some(34),
            seven_day_window: None,
            limits_stale: Some(false),
        }
    );
}

/// A non-regular cache target (a FIFO here) must not hang the status line:
/// the command exits, the numbers are simply absent.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_fifo_cache_is_no_substitution_and_the_status_line_still_runs() {
    let (addr, mut events) = hub().await;
    let home = home("fifo", &addr, None);
    assert!(
        common::status(
            std::process::Command::new("mkfifo").arg(home.join(".claude").join("usage_cache.json"))
        )
        .unwrap()
        .success()
    );
    let (output, took) = {
        let (home, input) = (home.clone(), third_party_input("kimi-for-coding"));
        tokio::task::spawn_blocking(move || run_input(&home, &[], &input))
            .await
            .unwrap()
    };
    assert_eq!(output.status.code(), Some(0));
    assert!(took < Duration::from_secs(5), "{took:?}");
    let post = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("hub got the numbers")
        .unwrap();
    assert!(
        matches!(
            post.event,
            HookEvent::StatusLine {
                five_hour: None,
                seven_day: None,
                seven_day_window: None,
                limits_stale: None,
                ..
            }
        ),
        "{:?}",
        post.event
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_poll_marks_the_cached_numbers_stale() {
    let (addr, mut events) = hub().await;
    let home = home("stale", &addr, None);
    // The poller ran just now but the provider failed: old numbers, a
    // fresh `fetched_at`.
    usage_cache(&home, "\"kimi\": {\"5h\": 82, \"mo\": 15, \"ok\": false}");
    let event = posted(&home, &mut events, &third_party_input("kimi-for-coding")).await;
    assert!(
        matches!(
            event,
            HookEvent::StatusLine {
                five_hour: Some(82),
                seven_day: Some(15),
                seven_day_window: Some(SecondWindow::Month),
                limits_stale: Some(true),
                ..
            }
        ),
        "{event:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn no_cache_or_a_corrupt_one_means_no_numbers_and_no_crash() {
    let (addr, mut events) = hub().await;
    let home = home("nocache", &addr, None);
    let event = posted(&home, &mut events, &third_party_input("kimi-for-coding")).await;
    assert!(
        matches!(
            event,
            HookEvent::StatusLine {
                five_hour: None,
                seven_day: None,
                seven_day_window: None,
                limits_stale: None,
                ..
            }
        ),
        "{event:?}"
    );
    // A torn write of the poller: not JSON at all.
    std::fs::write(home.join(".claude").join("usage_cache.json"), "{ not json").unwrap();
    let event = posted(&home, &mut events, &third_party_input("kimi-for-coding")).await;
    assert!(
        matches!(
            event,
            HookEvent::StatusLine {
                five_hour: None,
                limits_stale: None,
                ..
            }
        ),
        "{event:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_anthropic_session_keeps_its_own_numbers_with_a_cache_around() {
    let (addr, mut events) = hub().await;
    let home = home("anthropic", &addr, None);
    usage_cache(&home, "\"kimi\": {\"5h\": 82, \"mo\": 15, \"ok\": true}");
    // No `rate_limits` and no known provider prefix: no substitution.
    let event = posted(
        &home,
        &mut events,
        &third_party_input("claude-opus-5-5[1m]"),
    )
    .await;
    assert!(
        matches!(
            event,
            HookEvent::StatusLine {
                five_hour: None,
                seven_day: None,
                seven_day_window: None,
                limits_stale: None,
                ..
            }
        ),
        "{event:?}"
    );
    // One native window, even a zero one, wins over the cache.
    let input = serde_json::json!({
        "session_id": "5e551017-0000-4000-8000-000000000031",
        "model": { "id": "kimi-for-coding" },
        "rate_limits": { "five_hour": { "used_percentage": 0 } },
    })
    .to_string();
    let event = posted(&home, &mut events, &input).await;
    assert!(
        matches!(
            event,
            HookEvent::StatusLine {
                five_hour: Some(0),
                seven_day: None,
                seven_day_window: None,
                limits_stale: None,
                ..
            }
        ),
        "{event:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_cache_is_read_from_the_home_folder_not_claude_config_dir() {
    let (addr, mut events) = hub().await;
    let home = home("config-dir", &addr, None);
    usage_cache(&home, "\"kimi\": {\"5h\": 82, \"mo\": 15, \"ok\": true}");
    // A conflicting cache where `$CLAUDE_CONFIG_DIR` points: never read.
    let config = common::own_tmp().join("statusline-cli-config-dir-cache");
    let _ = std::fs::remove_dir_all(&config);
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("usage_cache.json"),
        "{\"kimi\": {\"5h\": 1, \"mo\": 1, \"ok\": true}, \"fetched_at\": 1}",
    )
    .unwrap();
    let (home2, config2) = (home.clone(), config.to_str().unwrap().to_owned());
    let output = tokio::task::spawn_blocking(move || {
        run_input(
            &home2,
            &[("CLAUDE_CONFIG_DIR", config2.as_str())],
            &third_party_input("kimi-for-coding"),
        )
        .0
    })
    .await
    .unwrap();
    assert_eq!(output.status.code(), Some(0));
    let post = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("hub got the numbers")
        .unwrap();
    assert!(
        matches!(
            post.event,
            HookEvent::StatusLine {
                five_hour: Some(82),
                seven_day: Some(15),
                ..
            }
        ),
        "{:?}",
        post.event
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_but_the_percentages_leaves_the_device() {
    let (addr, mut events) = hub().await;
    let home = home("privacy", &addr, None);
    // Sentinels in every field cctg must not pass on.
    usage_cache(
        &home,
        "\"codex\": {\"7d\": 28, \"7d_reset\": 1796489005, \"plan\": \"pro-sentinel\", \
         \"ok\": false, \"err\": \"X-sentinel\"}",
    );
    let (home2, input) = (home.clone(), third_party_input("gpt-5.1-codex"));
    let output = tokio::task::spawn_blocking(move || run_input(&home2, &[], &input))
        .await
        .unwrap()
        .0;
    assert_eq!(output.status.code(), Some(0));
    let post = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("hub got the numbers")
        .unwrap();
    let body = serde_json::to_string(&post).unwrap();
    let kept = std::fs::read_to_string(
        home.join(".cctg")
            .join("status")
            .join("5e551017-0000-4000-8000-000000000031.json"),
    )
    .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    for text in [body.as_str(), kept.as_str(), stderr.as_ref()] {
        for sentinel in ["pro-sentinel", "X-sentinel", "1796489005", "usage_cache"] {
            assert!(!text.contains(sentinel), "{sentinel} in {text}");
        }
    }
    assert!(
        matches!(
            post.event,
            HookEvent::StatusLine {
                seven_day: Some(28),
                limits_stale: Some(true),
                ..
            }
        ),
        "{:?}",
        post.event
    );
}
