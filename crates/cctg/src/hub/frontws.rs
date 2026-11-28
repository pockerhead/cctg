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
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tracing::{debug, info, warn};

use super::devices::{JoinError, Who};
use super::front::{self, Front, Out, Up};
use super::ingress::{
    AUTH_FAIL_DELAY, HANDSHAKE_TIMEOUT, MAX_HELLO_LINE, PeerPlace, PerPeer, WRITE_TIMEOUT,
    WarnGate, pre_auth,
};
use super::people::NO_NAME;
use crate::tls::{Acceptor, Incoming, ReadTask};
use crate::wire::{self, AgentMsg, Role};

/// The one path of the listener; any other is answered 404.
pub const WS_PATH: &str = "/v1/front";
/// Connections before their first frame, and of one peer address.
const MAX_PENDING: usize = 16;
const MAX_PENDING_PER_PEER: usize = 4;
/// Connection numbers of this listener start here: they never meet the
/// agent listener's in the log.
const FIRST_CONN: u64 = 1 << 32;

/// Accepts browser frontends until the task is dropped.
pub async fn serve_frontends_ws(tcp: TcpListener, acceptor: Acceptor, front: Front) {
    let incoming = Incoming::tls(acceptor);
    let pending = Arc::new(Semaphore::new(MAX_PENDING));
    let per_peer = PerPeer::new(MAX_PENDING_PER_PEER);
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
                links.spawn(connection(tcp, peer, conn, incoming.clone(), front.clone(), pre_auth));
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

/// 404 for any path but [`WS_PATH`].
// The shape is tungstenite's `Callback`.
#[allow(clippy::result_large_err)]
fn check_path(request: &Request, response: Response) -> Result<Response, ErrorResponse> {
    if request.uri().path() == WS_PATH {
        return Ok(response);
    }
    let mut refused = ErrorResponse::new(None);
    *refused.status_mut() = StatusCode::NOT_FOUND;
    Err(refused)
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
) {
    let deadline = pre_auth.deadline;
    let stream = match tokio::time::timeout_at(deadline, incoming.accept(tcp)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => return debug!(conn, %peer, kind = ?error.kind(), "TLS handshake failed"),
        Err(_) => return debug!(conn, %peer, "TLS handshake timed out"),
    };
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_UP))
        .max_frame_size(Some(MAX_UP));
    let upgrade = tokio_tungstenite::accept_hdr_async_with_config(stream, check_path, Some(config));
    let ws = match tokio::time::timeout_at(deadline, upgrade).await {
        Ok(Ok(ws)) => ws,
        Ok(Err(_)) => return debug!(conn, %peer, "WebSocket upgrade refused"),
        Err(_) => return debug!(conn, %peer, "WebSocket upgrade timed out"),
    };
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
