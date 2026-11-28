//! The WebSocket listener of browser frontends (TASK-101,
//! `CCTG_FRONT_WS_LISTEN`).
//!
//! A browser cannot open raw TLS with a pinned certificate, so it reaches
//! the hub at `wss://<name>:<port>/v1/front`: always TLS, with a
//! certificate a browser trusts ([`crate::acme`], or own files). Each text
//! message is one frame of [`cctg_front::proto`], the same frames as on the
//! agent listener's link (`hub::front`).
//!
//! The first message is either `hello{secret}` of the agent wire with a
//! frontend secret (TASK-097), followed by the frontend link, or `redeem`:
//! a frontend join code traded for a secret, after which the connection
//! closes and the client comes back with `hello`. An agent secret, the
//! shared secret or anything else opens nothing. The secret travels in a
//! frame, never in a cookie, so the `Origin` header is not checked (OWASP
//! WebSocket cheat sheet: no ambient credential to ride on). There is no
//! proxy in front of the listener: the TCP peer is the real peer.
//!
//! Connections before their secret are bounded as on the agent listener,
//! and from one peer address more so. Nothing here logs secrets, codes,
//! names or frame texts.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use cctg_front::proto::{self, Bye, ErrorCode, FrontMsg, HubFrontMsg, MAX_UP};
use futures_util::StreamExt;
use http::header::{self, HeaderName, HeaderValue};
use http::{HeaderMap, Method, StatusCode, Version};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::server::{Request, create_response, write_response};
use tokio_tungstenite::tungstenite::protocol::{Role as WsRole, WebSocketConfig};
use tracing::{debug, info, warn};

use super::devices::{JoinError, Who};
use super::front::{self, Front, Out, Up};
use super::ingress::{
    AUTH_FAIL_DELAY, HANDSHAKE_TIMEOUT, MAX_HELLO_LINE, PeerPlace, PerPeer, WRITE_TIMEOUT,
    WarnGate, pre_auth,
};
use super::people::NO_NAME;
use crate::tls::{Acceptor, Incoming, ReadTask, Stream};
use crate::webroot::{self, WebRoot};
use crate::wire::{self, AgentMsg, Role};

/// The path of the WebSocket upgrade.
pub const WS_PATH: &str = "/v1/front";
/// Connections before their first frame, and of one peer address.
const MAX_PENDING: usize = 16;
/// A browser opens up to six HTTP/1.1 connections per host at once.
const MAX_PENDING_WS_PER_PEER: usize = 8;
const MAX_PAGE_RESPONSES: usize = 32;
const MAX_HEAD: usize = 8 << 10;
const PAGE_CHUNK: usize = 64 << 10;

#[derive(Clone)]
struct Pages {
    root: Option<WebRoot>,
    cap: Arc<Semaphore>,
}
/// Connection numbers of this listener start here: they never meet the
/// agent listener's in the log.
const FIRST_CONN: u64 = 1 << 32;

/// Accepts browser frontends and serves their optional web bundle until dropped.
pub async fn serve_frontends_ws(
    tcp: TcpListener,
    acceptor: Acceptor,
    front: Front,
    web: Option<WebRoot>,
) {
    let incoming = Incoming::tls(acceptor);
    let pending = Arc::new(Semaphore::new(MAX_PENDING));
    let per_peer = PerPeer::new(MAX_PENDING_WS_PER_PEER);
    let pages = Pages {
        root: web,
        cap: Arc::new(Semaphore::new(MAX_PAGE_RESPONSES)),
    };
    let gate = WarnGate::default();
    let next_conn = AtomicU64::new(FIRST_CONN);
    let mut links = JoinSet::new();
    loop {
        tokio::select! {
            accepted = tcp.accept() => {
                let (tcp, peer) = match accepted {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        warn!(kind = ?error.kind(), "frontend WebSocket accept failed");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let Some(peer_place) = per_peer.take(peer.ip()) else {
                    debug!(%peer, "too many unauthenticated frontend connections from one address; closed");
                    continue;
                };
                let Ok(unauthenticated) = pending.clone().try_acquire_owned() else {
                    debug!(%peer, "too many unauthenticated frontend connections; closed");
                    continue;
                };
                let conn = next_conn.fetch_add(1, Ordering::Relaxed);
                let pre_auth = PreAuth {
                    deadline: Instant::now() + HANDSHAKE_TIMEOUT,
                    peer_place,
                    unauthenticated,
                    gate: gate.clone(),
                };
                links.spawn(connection(tcp, peer, conn, incoming.clone(), front.clone(), pre_auth, pages.clone()));
            }
            Some(_) = links.join_next() => {}
        }
    }
}

/// A connection before its secret: one deadline for TLS, the WebSocket
/// upgrade, the first frame and `attach_frontend`, and its places.
struct PreAuth {
    deadline: Instant,
    peer_place: PeerPlace,
    unauthenticated: OwnedSemaphorePermit,
    gate: WarnGate,
}

/// Reads one bounded HTTP head, keeping bytes already read after it for WS.
async fn read_head(stream: &mut Stream) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut bytes = Vec::new();
    let mut search = 0;
    let mut chunk = [0; 1024];
    loop {
        if let Some(at) = bytes[search..].windows(4).position(|w| w == b"\r\n\r\n") {
            let end = search + at + 4;
            if end > MAX_HEAD {
                return None;
            }
            let rest = bytes.split_off(end);
            bytes.truncate(end - 4);
            return Some((bytes, rest));
        }
        if bytes.len() >= MAX_HEAD {
            return None;
        }
        search = bytes.len().saturating_sub(3);
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        bytes.extend_from_slice(&chunk[..n]);
    }
}

fn parse_head(bytes: &[u8]) -> Option<Request> {
    let mut lines = std::str::from_utf8(bytes).ok()?.split("\r\n");
    let mut parts = lines.next()?.split(' ');
    let method = Method::from_bytes(parts.next()?.as_bytes()).ok()?;
    let target = parts.next()?;
    if !target.starts_with('/')
        || target.contains('#')
        || parts.next() != Some("HTTP/1.1")
        || parts.next().is_some()
    {
        return None;
    }
    let mut request = Request::builder()
        .method(method)
        .uri(target)
        .version(Version::HTTP_11)
        .body(())
        .ok()?;
    for line in lines {
        let (name, value) = line.split_once(':')?;
        let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
        let value = HeaderValue::from_str(value.trim_matches([' ', '\t'])).ok()?;
        request.headers_mut().append(name, value);
    }
    Some(request)
}

fn has_token(headers: &HeaderMap, name: HeaderName, token: &str) -> bool {
    headers
        .get_all(name)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|value| {
            value
                .split(',')
                .any(|part| part.trim_matches([' ', '\t']).eq_ignore_ascii_case(token))
        })
}

/// Use tungstenite's upgrade validation, including the shape of the key.
fn upgrade(mut request: Request) -> Option<Vec<u8>> {
    let headers = request.headers_mut();
    if !has_token(headers, header::CONNECTION, "upgrade")
        || headers.get_all(header::SEC_WEBSOCKET_KEY).iter().count() != 1
        || headers
            .get_all(header::SEC_WEBSOCKET_VERSION)
            .iter()
            .count()
            != 1
    {
        return None;
    }
    // The caller found the websocket token. Pass it and the connection
    // token in the single-value form expected by the library.
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    let mut reply = Vec::new();
    write_response(&mut reply, &create_response(&request).ok()?).ok()?;
    Some(reply)
}

async fn empty_reply(stream: &mut Stream, status: StatusCode) {
    let extra = if status == StatusCode::METHOD_NOT_ALLOWED {
        "Allow: GET, HEAD\r\n"
    } else {
        ""
    };
    let reply =
        format!("HTTP/1.1 {status}\r\n{extra}Content-Length: 0\r\nConnection: close\r\n\r\n");
    let _ = tokio::time::timeout(WRITE_TIMEOUT, async {
        stream.write_all(reply.as_bytes()).await?;
        stream.shutdown().await
    })
    .await;
}

async fn serve_page(
    mut stream: Stream,
    conn: u64,
    request: Request,
    pages: Pages,
    pre_auth: PreAuth,
) {
    let reject =
        |status: StatusCode| debug!(conn, status = status.as_u16(), "frontend page request");
    let head = request.method() == Method::HEAD;
    if request.method() != Method::GET && !head {
        reject(StatusCode::METHOD_NOT_ALLOWED);
        return empty_reply(&mut stream, StatusCode::METHOD_NOT_ALLOWED).await;
    }
    let Some(page) = pages.root.as_ref().and_then(|root| {
        let path = request.uri().path().strip_prefix('/')?;
        if path.is_empty() {
            root.get("index.html")
        } else if path.split('/').all(webroot::segment) {
            root.get(path)
        } else {
            None
        }
    }) else {
        reject(StatusCode::NOT_FOUND);
        return empty_reply(&mut stream, StatusCode::NOT_FOUND).await;
    };
    drop(pre_auth);
    let Ok(_place) = pages.cap.try_acquire_owned() else {
        reject(StatusCode::SERVICE_UNAVAILABLE);
        return empty_reply(&mut stream, StatusCode::SERVICE_UNAVAILABLE).await;
    };
    let not_modified = request
        .headers()
        .get(header::IF_NONE_MATCH)
        .is_some_and(|tag| tag.as_bytes() == page.etag.as_bytes());
    let vary = if page.gzip.is_some() {
        "Vary: Accept-Encoding\r\n"
    } else {
        ""
    };
    let (body, encoding) = match &page.gzip {
        Some(gzip) if has_token(request.headers(), header::ACCEPT_ENCODING, "gzip") => {
            (gzip, "Content-Encoding: gzip\r\n")
        }
        _ => (&page.body, ""),
    };
    let mut reply = if not_modified {
        reject(StatusCode::NOT_MODIFIED);
        "HTTP/1.1 304 Not Modified\r\n".to_owned()
    } else {
        reject(StatusCode::OK);
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\n{encoding}",
            page.kind,
            body.len()
        )
    };
    use std::fmt::Write as _;
    let _ = write!(
        reply,
        "ETag: {}\r\n{vary}Cache-Control: no-cache\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        page.etag
    );
    let wrote = |result| matches!(result, Ok(Ok(())));
    if !wrote(tokio::time::timeout(WRITE_TIMEOUT, stream.write_all(reply.as_bytes())).await) {
        return;
    }
    if !head && !not_modified {
        for chunk in body.chunks(PAGE_CHUNK) {
            if !wrote(tokio::time::timeout(WRITE_TIMEOUT, stream.write_all(chunk)).await) {
                return;
            }
        }
    }
    let _ = tokio::time::timeout(WRITE_TIMEOUT, stream.shutdown()).await;
}

/// Sends `msg`, capped at [`WRITE_TIMEOUT`]; then closes.
async fn last_word(out: &mut Out, msg: &HubFrontMsg) {
    let _ = tokio::time::timeout(WRITE_TIMEOUT, out.send(proto::encode(msg))).await;
    out.close().await;
}

async fn connection(
    tcp: TcpStream,
    peer: SocketAddr,
    conn: u64,
    incoming: Incoming,
    front: Front,
    pre_auth: PreAuth,
    pages: Pages,
) {
    let deadline = pre_auth.deadline;
    let mut stream = match tokio::time::timeout_at(deadline, incoming.accept(tcp)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => return debug!(conn, %peer, kind = ?error.kind(), "TLS handshake failed"),
        Err(_) => return debug!(conn, %peer, "TLS handshake timed out"),
    };
    let Ok(Some((head, rest))) = tokio::time::timeout_at(deadline, read_head(&mut stream)).await
    else {
        return;
    };
    let Some(request) = parse_head(&head) else {
        return empty_reply(&mut stream, StatusCode::BAD_REQUEST).await;
    };
    if !has_token(request.headers(), header::UPGRADE, "websocket") {
        return serve_page(stream, conn, request, pages, pre_auth).await;
    }
    if request.uri().path() != WS_PATH {
        return empty_reply(&mut stream, StatusCode::NOT_FOUND).await;
    }
    let Some(reply) = upgrade(request) else {
        return empty_reply(&mut stream, StatusCode::BAD_REQUEST).await;
    };
    let sent = tokio::time::timeout_at(deadline, async {
        stream.write_all(&reply).await?;
        stream.flush().await
    })
    .await;
    if !matches!(sent, Ok(Ok(()))) {
        return debug!(conn, %peer, "WebSocket upgrade response not sent");
    }
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_UP))
        .max_frame_size(Some(MAX_UP));
    let ws = WebSocketStream::from_partially_read(stream, rest, WsRole::Server, Some(config)).await;
    let (sink, stream) = ws.split();
    let mut out = Out::Ws(sink);
    let (tx, mut up) = mpsc::channel(16);
    let reader = ReadTask::spawn(front::read_ws(stream, tx));
    let first = match tokio::time::timeout_at(deadline, up.recv()).await {
        Ok(Some(Up::Frame(first))) if first.len() <= MAX_HELLO_LINE => first,
        _ => {
            debug!(conn, %peer, "frontend WebSocket closed before its secret");
            out.close().await;
            return reader.stop().await;
        }
    };
    let redeem = serde_json::from_slice::<serde_json::Value>(&first)
        .ok()
        .is_some_and(|value| value.get("type").and_then(|kind| kind.as_str()) == Some("redeem"));
    if redeem {
        redeem_code(&first, conn, peer, &front, &mut out, pre_auth).await;
        return reader.stop().await;
    }
    let who = match wire::decode::<AgentMsg>(&first) {
        Ok(AgentMsg::Hello { secret }) => front.devices.check(secret.expose().as_bytes()),
        _ => None,
    };
    let Some(who @ Who::Frontend { .. }) = who else {
        pre_auth!(pre_auth.gate, peer, conn, %peer, "frontend WebSocket rejected");
        tokio::time::sleep(AUTH_FAIL_DELAY).await;
        let refused = HubFrontMsg::Error {
            code: ErrorCode::Other,
            about: None,
        };
        last_word(&mut out, &refused).await;
        return reader.stop().await;
    };
    drop(pre_auth.unauthenticated);
    drop(pre_auth.peer_place);
    let Ok(place) = front.cap.clone().try_acquire_owned() else {
        info!(conn, %peer, "too many frontend links; refused");
        last_word(&mut out, &HubFrontMsg::Bye { reason: Bye::Busy }).await;
        return reader.stop().await;
    };
    front::run_link(conn, peer, who, deadline, up, out, front).await;
    reader.stop().await;
    drop(place);
}

/// `redeem{code, name}`: a frontend join code for a secret, then the
/// connection closes. A refused code is answered after [`AUTH_FAIL_DELAY`].
async fn redeem_code(
    first: &[u8],
    conn: u64,
    peer: SocketAddr,
    front: &Front,
    out: &mut Out,
    pre_auth: PreAuth,
) {
    let Ok(FrontMsg::Redeem { code, name }) = proto::decode_up(first) else {
        pre_auth!(pre_auth.gate, peer, conn, %peer, "frontend redeem frame malformed");
        let malformed = HubFrontMsg::Error {
            code: ErrorCode::Malformed,
            about: None,
        };
        return last_word(out, &malformed).await;
    };
    let devices = front.devices.clone();
    let joined =
        tokio::task::spawn_blocking(move || devices.join_as(&code, &name, Role::Frontend)).await;
    let refused = match joined {
        Ok(Ok(enrolled)) => {
            info!(conn, "frontend enrolled with a join code over WebSocket");
            let redeemed = HubFrontMsg::Redeemed {
                frontend_id: enrolled.id,
                name: enrolled.name,
                secret: enrolled.secret.expose().to_owned(),
                display_name: enrolled.display_name.unwrap_or_else(|| NO_NAME.to_owned()),
            };
            return last_word(out, &redeemed).await;
        }
        Ok(Err(JoinError::Refused)) => {
            pre_auth!(pre_auth.gate, peer, conn, %peer, "frontend join code refused");
            "refused"
        }
        Ok(Err(JoinError::Full)) => "full",
        Ok(Err(JoinError::OwnerFull)) => "owner_full",
        Ok(Err(JoinError::Io(_))) | Err(_) => {
            warn!(conn, "frontend join code not served");
            "unavailable"
        }
    };
    tokio::time::sleep(AUTH_FAIL_DELAY).await;
    let refused = HubFrontMsg::Error {
        code: ErrorCode::Refused,
        about: Some(refused.to_owned()),
    };
    last_word(out, &refused).await;
}
