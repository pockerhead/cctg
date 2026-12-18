//! Native Codex integration. The app-server is the only conversation
//! writer. cctg speaks its v2 protocol and launches an unmodified remote
//! terminal, or attaches to an explicitly selected loaded thread.

mod commands;
mod interactions;
mod items;
mod journal;
mod rpc;
mod session;
mod transport;
mod updates;

pub(crate) use updates::stable;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use crate::agent::codex_files as file_tools;
use crate::device::{self, DeviceConfig};
use crate::sandbox::Guard;
use crate::tls::HubAddr;
use crate::wire::{Secret, is_thread_id};
use rpc::{Bootstrap, Router};
use transport::Peer;

/// Also printed by the installed wrapper, which forwards arguments after --.
pub const LAUNCH_HELP: &str = "cctg codex [--] [Codex arguments]
  codex-cctg                       Open a native Codex TUI in this folder
  codex-cctg resume UUID           Reopen a saved thread
  codex-cctg --list [-C DIR]       List saved threads
  codex-cctg --list-live [-C DIR]  List loaded threads on the local server
  codex-cctg --attach UUID         Join a loaded root thread on that server
  codex-cctg --headless [resume UUID] [OPTIONS]
    -C DIR, -m MODEL, -s read-only|workspace-write, -a untrusted|on-request|never
    -c KEY=VALUE, --enable FEATURE, --disable FEATURE, --strict-config

Put the cctg mode first. Set CCTG_CODEX to the absolute native executable path
if Codex is not on PATH. Use CCTG_CODEX_SOCKET for a private control socket,
or CCTG_CODEX_ENDPOINT and CCTG_CODEX_TOKEN for authenticated loopback.
See docs/codex.md for device setup and Telegram commands.";

#[derive(Clone)]
struct Device {
    host: String,
    agent: HubAddr,
    hook: HubAddr,
    state: PathBuf,
    secret: Secret,
    installation: updates::Installation,
}

impl Device {
    fn load(program: Option<&Path>) -> Result<Self> {
        let config = DeviceConfig::load();
        let problem = |e| anyhow::anyhow!("{e}");
        Ok(Self {
            agent: config.hub(&config.agent_addr).map_err(problem)?,
            hook: config.hub(&config.hook_addr).map_err(problem)?,
            host: config.host,
            state: config
                .state_dir
                .context("cctg state directory unavailable")?,
            secret: config.secret.map_err(problem)?,
            installation: updates::Installation::detect(program),
        })
    }
}

fn limit(text: &str, bytes: usize) -> String {
    if text.len() <= bytes {
        return text.to_owned();
    }
    let end = text.floor_char_boundary(bytes.saturating_sub('…'.len_utf8()));
    format!("{}…", &text[..end])
}

fn guarded(cwd: &Path) -> bool {
    let mut guard = Guard::from_env();
    guard.root = cwd.to_owned();
    guard.on()
}

fn directory(args: &[String]) -> Result<String> {
    let mut dir = std::env::current_dir()?;
    for (i, arg) in args.iter().enumerate() {
        if arg == "--" {
            break;
        }
        if matches!(arg.as_str(), "-C" | "--cd") {
            dir = PathBuf::from(args.get(i + 1).context("missing Codex working directory")?);
        } else if let Some(value) = arg
            .strip_prefix("--cd=")
            .or_else(|| arg.strip_prefix("-C="))
        {
            dir = value.into();
        }
    }
    ensure!(dir.is_dir(), "invalid Codex working directory");
    Ok(device::canonical_cwd(
        dir.to_str().context("non-UTF-8 Codex working directory")?,
    ))
}

async fn listing(boot: &mut Bootstrap, cwd: &str, live: bool) -> Result<()> {
    let loaded = boot.loaded().await?;
    if live {
        // Freshly opened threads do not yet exist in thread/list.
        let mut ids: Vec<_> = loaded.iter().filter(|id| is_thread_id(id)).collect();
        ids.sort();
        for id in ids {
            let Ok(result) = boot.call("thread/read", json!({"threadId":id})).await else {
                continue;
            };
            let thread = &result["thread"];
            if thread["id"] == *id
                && rpc::root(thread)
                && thread["cwd"]
                    .as_str()
                    .is_some_and(|dir| device::canonical_cwd(dir) == cwd)
            {
                let name = thread["name"]
                    .as_str()
                    .map(items::tool_text)
                    .and_then(crate::background::clean_label)
                    .unwrap_or_default();
                println!("{id}  loaded  {name}");
            }
        }
        return Ok(());
    }
    let mut cursor = Value::Null;
    let mut count = 0;
    for _ in 0..10 {
        let reply = boot
            .call(
                "thread/list",
                json!({
                    "cwd":cwd, "limit":100, "cursor":cursor, "archived":false,
                }),
            )
            .await?;
        for entry in reply["data"].as_array().context("missing Codex threads")? {
            let Some(id) = entry["id"].as_str().filter(|id| is_thread_id(id)) else {
                continue;
            };
            if !rpc::root(entry) {
                continue;
            }
            let state = if loaded.contains(id) {
                "loaded"
            } else {
                "saved"
            };
            let name = entry["name"]
                .as_str()
                .map(items::tool_text)
                .and_then(crate::background::clean_label)
                .unwrap_or_default();
            println!("{id}  {state}  {name}");
            count += 1;
        }
        cursor = reply["nextCursor"].clone();
        if cursor.is_null() {
            break;
        }
    }
    if count == 0 {
        println!("No saved Codex threads in this directory.");
    }
    Ok(())
}

async fn external(program: &Path) -> Result<Peer> {
    if let Ok(url) = std::env::var("CCTG_CODEX_ENDPOINT") {
        let addr: SocketAddr = url
            .strip_prefix("ws://")
            .context("expected ws://127.0.0.1:PORT")?
            .trim_end_matches('/')
            .parse()
            .context("invalid Codex loopback address")?;
        let key = std::env::var("CCTG_CODEX_TOKEN").context("CCTG_CODEX_TOKEN is required")?;
        return Peer::attach(addr, &key).await;
    }
    let mut args = vec!["proxy".to_owned()];
    if let Ok(socket) = std::env::var("CCTG_CODEX_SOCKET") {
        ensure!(
            Path::new(&socket).is_absolute(),
            "CCTG_CODEX_SOCKET must be absolute"
        );
        args.extend(["--sock".into(), socket]);
    }
    Peer::proxy(program, &args).await
}

fn server_args(args: &[String]) -> Result<Vec<String>> {
    let mut out = vec!["--stdio".into()];
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--" => break,
            "-c" | "--config" | "--enable" | "--disable" => {
                out.push(arg.clone());
                out.push(
                    iter.next()
                        .context("missing Codex configuration value")?
                        .clone(),
                );
            }
            "--strict-config" => out.push(arg.clone()),
            _ if arg.starts_with("-c=") => out.extend(["-c".into(), arg[3..].into()]),
            _ if arg.starts_with("--remote") || arg == "--cloud" => {
                bail!("use cctg codex --attach THREAD_ID for a running local app-server")
            }
            _ if arg.starts_with("--config=")
                || arg.starts_with("--enable=")
                || arg.starts_with("--disable=") =>
            {
                out.push(arg.clone())
            }
            _ => {}
        }
    }
    Ok(out)
}

/// In non-TUI mode no native CLI parser sees the extra arguments.
/// Reject unknown flags instead of silently dropping a sandbox request.
fn headless_options(args: &[String]) -> Result<Value> {
    let mut params = json!({});
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let (key, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
        if key == "--strict-config" {
            ensure!(inline.is_none(), "--strict-config takes no value");
            continue;
        }
        let value = inline
            .or_else(|| iter.next().map(String::as_str))
            .context("missing headless option value")?;
        match key {
            "-C" | "--cd" => params["cwd"] = json!(directory(args)?),
            "-c" | "--config" | "--enable" | "--disable" => {}
            "-m" | "--model" => params["model"] = json!(value),
            "-s" | "--sandbox" if matches!(value, "read-only" | "workspace-write") => {
                params["sandbox"] = json!(value);
            }
            "-a" | "--ask-for-approval"
                if matches!(value, "on-request" | "untrusted" | "never") =>
            {
                params["approvalPolicy"] = json!(value);
            }
            _ => bail!("unsupported headless option, see cctg codex --help"),
        }
    }
    Ok(params)
}

pub async fn run(mut args: Vec<String>) -> Result<i32> {
    let help = |arg: &str| matches!(arg, "-h" | "--help");
    if matches!(args.as_slice(), [flag] if help(flag))
        || matches!(args.as_slice(), [mode, flag] if mode == "--headless" && help(flag))
    {
        println!("{LAUNCH_HELP}");
        return Ok(0);
    }
    let program = transport::program()?;
    let cwd = directory(&args)?;
    let first = args.first().map(String::as_str);
    if matches!(first, Some("--list" | "--list-live")) {
        let peer = if first == Some("--list-live") {
            external(&program).await?
        } else {
            Peer::stdio(&program, &server_args(&args)?)?
        };
        listing(
            &mut Bootstrap::new(peer).await?,
            &cwd,
            first == Some("--list-live"),
        )
        .await?;
        return Ok(0);
    }
    let device = Device::load((first != Some("--attach")).then_some(&program))?;
    ensure!(
        !guarded(Path::new(&cwd)),
        "cctg folder sandbox requires the Claude launcher"
    );
    if matches!(first, Some("--headless" | "--attach")) {
        let attach = first == Some("--attach");
        let peer = if attach {
            external(&program).await?
        } else {
            Peer::stdio(&program, &server_args(&args)?)?
        };
        let mut boot = Bootstrap::new(peer).await?;
        let resume = if attach {
            Some(args.get(1).context("missing loaded thread id")?)
        } else if args
            .get(1)
            .is_some_and(|s| s == "resume" || s == "--resume")
        {
            Some(args.get(2).context("missing saved thread id")?)
        } else {
            None
        };
        let mut params = if attach {
            ensure!(args.len() == 2, "--attach takes one loaded thread UUID");
            json!({})
        } else {
            headless_options(&args[if resume.is_some() { 3 } else { 1 }..])?
        };
        let result = if let Some(id) = resume {
            ensure!(is_thread_id(id), "expected a Codex thread UUID");
            if attach {
                ensure!(
                    boot.loaded().await?.contains(id),
                    "Codex thread is not loaded on this server"
                );
            }
            let metadata = boot.call("thread/read", json!({"threadId":id})).await?;
            let thread = &metadata["thread"];
            ensure!(
                thread["id"] == *id && rpc::root(thread),
                "select a durable top-level Codex thread"
            );
            let dir = thread["cwd"]
                .as_str()
                .context("missing Codex working directory")?;
            ensure!(
                !guarded(Path::new(&device::canonical_cwd(dir))),
                "cctg folder sandbox requires the Claude launcher"
            );
            params["threadId"] = json!(id);
            params["excludeTurns"] = json!(true);
            let resumed = boot.call("thread/resume", params).await?;
            if resumed.is_null() {
                ensure!(
                    attach && thread["status"]["type"] == "idle" && thread["preview"] == "",
                    "no saved conversation found for this thread"
                );
                metadata
            } else {
                resumed
            }
        } else {
            params["cwd"] = json!(cwd);
            params["threadSource"] = json!("user");
            file_tools::install(&mut params);
            boot.call("thread/start", params).await?
        };
        let client = if attach {
            rpc::Client::Attached
        } else {
            rpc::Client::Headless
        };
        let mut router = Router::new(boot.server, client, device);
        router.open(&result, resume.is_some()).await?;
        let id = result["thread"]["id"]
            .as_str()
            .filter(|id| is_thread_id(id))
            .context("missing thread")?;
        println!("Codex {id}");
        router.run(boot.events).await?;
        return Ok(0);
    }
    if first == Some("--resume") {
        args[0] = "resume".into();
    }
    let server = Peer::stdio(&program, &server_args(&args)?)?;
    let (terminal, mut child) = transport::terminal(&program, &args).await?;
    let router = Router::new(server, rpc::Client::Terminal(Box::new(terminal)), device);
    let result = router.run(Vec::new()).await;
    let exit = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
    if let Some(thread) = result? {
        eprintln!("cctg: codex-cctg resume {thread}");
    }
    Ok(exit
        .ok()
        .and_then(Result::ok)
        .and_then(|s| s.code())
        .unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn headless_inline_directory_and_config_reach_the_server() {
        let cwd = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for flag in ["-C", "--cd"] {
            let args = [
                format!("{flag}={}", cwd.display()),
                "-c=model=\"example\"".into(),
            ];
            assert_eq!(
                headless_options(&args).unwrap()["cwd"],
                directory(&args).unwrap()
            );
            assert_eq!(
                directory(&args).unwrap(),
                device::canonical_cwd(cwd.to_str().unwrap())
            );
            assert_eq!(
                server_args(&args).unwrap(),
                ["--stdio", "-c", "model=\"example\""]
            );
        }
        assert!(headless_options(&["--strict-config=no".into()]).is_err());
    }

    #[test]
    fn headless_launch_does_not_ignore_sandbox_options() {
        let args = ["-m", "example", "--sandbox=read-only", "-a", "on-request"].map(String::from);
        assert_eq!(
            headless_options(&args).unwrap(),
            json!({
                "model":"example","sandbox":"read-only","approvalPolicy":"on-request"
            })
        );
        for bad in [
            "--sandbox=unknown",
            "--sandbox=danger-full-access",
            "--unknown",
            "--remote=x",
        ] {
            assert!(headless_options(&[bad.into()]).is_err());
        }
    }
}
