//! One private app-server stdio stream, plus a native remote TUI. Only that
//! TUI receives the random WebSocket credential. No listener on the LAN, no
//! persistent credential, no app-server token inherited by tools.

use std::env;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::protocol::{Message, WebSocketConfig};
use tokio_tungstenite::{WebSocketStream, accept_hdr_async_with_config, client_async_with_config};

use crate::tls::ReadTask;
use crate::wire;

const TOKEN_ENV: &str = "CCTG_CODEX_TUI_TOKEN";
const MAX_FRAME: usize = 64 * 1024 * 1024;
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) fn program() -> Result<PathBuf> {
    if let Some(path) = env::var_os("CCTG_CODEX").filter(|p| !p.is_empty()) {
        let path = PathBuf::from(path);
        ensure!(
            path.is_absolute() && path.is_file(),
            "CCTG_CODEX must name an absolute executable"
        );
        #[cfg(windows)]
        ensure!(
            path.extension()
                .is_some_and(|s| s.eq_ignore_ascii_case("exe")),
            "CCTG_CODEX must name codex.exe"
        );
        return Ok(path);
    }
    let path = env::var_os("PATH").unwrap_or_default();
    for dir in env::split_paths(&path).filter(|dir| dir.is_absolute()) {
        let exe = dir.join(if cfg!(windows) { "codex.exe" } else { "codex" });
        if exe.is_file() {
            return Ok(exe);
        }
        // npm puts only .cmd and .ps1 on PATH. Resolve the real binary so
        // arbitrary CLI arguments never pass through a command interpreter.
        #[cfg(windows)]
        if dir.join("codex.cmd").is_file() {
            let (arch, target) = if cfg!(target_arch = "aarch64") {
                ("arm64", "aarch64-pc-windows-msvc")
            } else {
                ("x64", "x86_64-pc-windows-msvc")
            };
            let npm = dir.join("node_modules/@openai/codex");
            let package = npm.join(format!("node_modules/@openai/codex-win32-{arch}"));
            for root in [&package, &npm] {
                for sub in ["bin", "codex"] {
                    let exe = root.join("vendor").join(target).join(sub).join("codex.exe");
                    if exe.is_file() {
                        return Ok(exe);
                    }
                }
            }
        }
    }
    bail!("Codex CLI not found. Install Codex or set CCTG_CODEX to its absolute path")
}

pub(super) fn command(program: &Path) -> Command {
    let mut child = Command::new(program);
    child.kill_on_drop(true);
    for (name, _) in env::vars_os() {
        let key = name.to_string_lossy().to_ascii_uppercase();
        if key.starts_with("CCTG_") || matches!(key.as_str(), "TELEGRAM_BOT_TOKEN" | "BOT_TOKEN") {
            child.env_remove(name);
        }
    }
    child
}

pub(super) fn token() -> Result<String> {
    let mut bytes = [0; 32];
    aws_lc_rs::rand::fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("random generator unavailable"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME))
        .max_frame_size(Some(MAX_FRAME))
}

type SocketWriter = Box<
    dyn futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error> + Send + Unpin,
>;

enum Writer {
    Stdio(ChildStdin),
    Socket(SocketWriter),
}

pub(super) struct Peer {
    pub incoming: mpsc::Receiver<Value>,
    writer: Writer,
    _reader: ReadTask,
    _child: Option<Child>,
}

impl Peer {
    fn pipes(program: &Path, args: &[String]) -> Result<(Child, ChildStdin, ChildStdout)> {
        let mut cmd = command(program);
        cmd.arg("app-server")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        let mut child = cmd.spawn().context("could not start codex app-server")?;
        let stdin = child.stdin.take().context("app-server stdin unavailable")?;
        let stdout = child
            .stdout
            .take()
            .context("app-server stdout unavailable")?;
        Ok((child, stdin, stdout))
    }

    /// The CLI's proxy transparently relays the control socket's bytes.
    /// The socket speaks WebSocket even though the proxy uses stdio.
    pub async fn proxy(program: &Path, args: &[String]) -> Result<Self> {
        let (child, stdin, stdout) = Self::pipes(program, args)?;
        let socket = tokio::io::join(stdout, stdin);
        let (ws, _) = timeout(
            Duration::from_secs(5),
            client_async_with_config("ws://localhost/", socket, Some(config())),
        )
        .await
        .context("Codex control socket handshake timed out")?
        .map_err(|_| {
            anyhow::anyhow!("no running Codex app-server at the selected control socket")
        })?;
        let mut peer = Self::socket(ws);
        peer._child = Some(child);
        Ok(peer)
    }

    pub fn stdio(program: &Path, args: &[String]) -> Result<Self> {
        let (child, stdin, stdout) = Self::pipes(program, args)?;
        let (tx, incoming) = mpsc::channel(16);
        let reader = ReadTask::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut line = Vec::new();
            while wire::read_line_max(&mut reader, &mut line, MAX_FRAME)
                .await
                .is_ok()
            {
                let Ok(msg) = serde_json::from_slice(&line) else {
                    break;
                };
                if tx.send(msg).await.is_err() {
                    break;
                }
                line.clear();
            }
        });
        Ok(Self {
            incoming,
            writer: Writer::Stdio(stdin),
            _reader: reader,
            _child: Some(child),
        })
    }

    fn socket<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(ws: WebSocketStream<S>) -> Self {
        let (writer, mut frames) = ws.split();
        let (tx, incoming) = mpsc::channel(16);
        let reader = ReadTask::spawn(async move {
            while let Some(Ok(frame)) = frames.next().await {
                let Message::Text(text) = frame else {
                    if frame.is_close() || frame.is_binary() {
                        break;
                    }
                    continue;
                };
                let Ok(msg) = serde_json::from_str(&text) else {
                    break;
                };
                if tx.send(msg).await.is_err() {
                    break;
                }
            }
        });
        Self {
            incoming,
            writer: Writer::Socket(Box::new(writer)),
            _reader: reader,
            _child: None,
        }
    }

    /// An explicitly selected, already running server. Never resolve a
    /// hostname, follow redirects, or put its credential on a command line.
    pub async fn attach(addr: SocketAddr, key: &str) -> Result<Self> {
        ensure!(
            addr.ip().is_loopback() && !key.trim().is_empty(),
            "expected authenticated loopback app-server"
        );
        let mut req = format!("ws://{addr}/").into_client_request()?;
        let auth = format!("Bearer {key}")
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid app-server credential"))?;
        req.headers_mut().insert(http::header::AUTHORIZATION, auth);
        let (ws, _) = timeout(Duration::from_secs(5), async {
            let tcp = TcpStream::connect(addr).await?;
            client_async_with_config(req, tcp, Some(config())).await
        })
        .await?
        .map_err(|_| anyhow::anyhow!("app-server connection failed"))?;
        Ok(Self::socket(ws))
    }

    pub async fn send(&mut self, frame: &Value) -> Result<()> {
        let mut raw = serde_json::to_string(frame)?;
        ensure!(raw.len() < MAX_FRAME, "Codex frame too large");
        timeout(WRITE_TIMEOUT, async {
            match &mut self.writer {
                Writer::Stdio(stdin) => {
                    raw.push('\n');
                    stdin.write_all(raw.as_bytes()).await?;
                    stdin.flush().await?;
                }
                Writer::Socket(ws) => {
                    ws.send(Message::Text(raw.into()))
                        .await
                        .map_err(|_| anyhow::anyhow!("Codex socket closed"))?;
                }
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("Codex write timed out")?
    }
}

/// A single authenticated TUI connection. A failed handshake never consumes
/// the slot. The listener is dropped as soon as the real client connects.
pub(super) async fn terminal(program: &Path, args: &[String]) -> Result<(Peer, Child)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let key = token()?;
    let addr = listener.local_addr()?;
    let mut tui = command(program)
        .env(TOKEN_ENV, &key)
        .arg("--remote")
        .arg(format!("ws://{addr}"))
        .args(["--remote-auth-token-env", TOKEN_ENV])
        .args(args)
        .spawn()
        .context("could not start the Codex terminal")?;
    let expected = format!("Bearer {key}");
    let handshake = async {
        loop {
            let (tcp, _) = listener.accept().await?;
            // The handshake callback's error type is tungstenite's HTTP response.
            #[allow(clippy::result_large_err)]
            let auth = |req: &Request, response: Response| {
                let allowed = !req.headers().contains_key(http::header::ORIGIN)
                    && req.uri().path() == "/"
                    && req
                        .headers()
                        .get(http::header::AUTHORIZATION)
                        .is_some_and(|auth| bool::from(auth.as_bytes().ct_eq(expected.as_bytes())));
                if allowed {
                    Ok(response)
                } else {
                    let mut denied = http::Response::new(None);
                    *denied.status_mut() = http::StatusCode::UNAUTHORIZED;
                    Err(denied)
                }
            };
            let attempt = accept_hdr_async_with_config(tcp, auth, Some(config()));
            if let Ok(Ok(ws)) = timeout(Duration::from_secs(2), attempt).await {
                return Ok::<_, anyhow::Error>(Peer::socket(ws));
            }
        }
    };
    let peer = tokio::select! {
        result = timeout(Duration::from_secs(90), handshake) => result.context("Codex terminal did not connect")??,
        result = tui.wait() => bail!("Codex terminal exited before connecting ({})", result?),
    };
    Ok((peer, tui))
}
