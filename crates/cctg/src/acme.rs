//! The Let's Encrypt certificate of the frontend WebSocket listener
//! (TASK-101, `CCTG_FRONT_WS_NAME`).
//!
//! A browser cannot pin a certificate, and the hub has no domain of its own:
//! it takes a free wildcard-DNS name of its IP (`<ip-with-dashes>.sslip.io`)
//! and gets a certificate for it with the ACME HTTP-01 challenge, answered
//! on port 80 by [`keep_certificate`] itself. The certificate is renewed
//! after two thirds of its lifetime; the listener serves the new one from the
//! next handshake on ([`Reloadable`]).
//!
//! State lives in `<state>/acme/`: `account.json` (the account key),
//! `cert.pem`, `key.pem`, and `retry.json`, the pause after a failed order.
//! The pause outlives a restart, so a hub restarted in a loop does not burn
//! Let's Encrypt's limits (5 failed validations per name per hour, 5
//! certificates per name per 7 days). The ACME server is reached directly,
//! never through a proxy.
//!
//! Nothing here logs keys, key authorizations, tokens, request lines or
//! server answers: log lines carry fixed text, a failure count, a fixed
//! failure kind and dates.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http_body_util::BodyExt;
use instant_acme::{
    Account, AccountCredentials, AuthorizationStatus, BodyWrapper, BytesResponse, ChallengeType,
    HttpClient, Identifier, NewAccount, NewOrder, OrderStatus, RetryPolicy,
};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use crate::tls::Reloadable;

/// Let's Encrypt's production directory.
pub const LETS_ENCRYPT: &str = "https://acme-v02.api.letsencrypt.org/directory";
/// How often the certificate's dates are looked at again at most.
const RENEW_CHECK: Duration = Duration::from_secs(12 * 3600);
/// Longest wait for an order to become ready, and for its certificate.
const ORDER_TIMEOUT: Duration = Duration::from_secs(120);
/// The pause after the first failure; it doubles up to [`MAX_PAUSE`].
const FIRST_PAUSE: Duration = Duration::from_secs(3600);
const MAX_PAUSE: Duration = Duration::from_secs(24 * 3600);
const ACME_DIR: &str = "acme";
const ACCOUNT_FILE: &str = "account.json";
const CERT_FILE: &str = "cert.pem";
const KEY_FILE: &str = "key.pem";
const RETRY_FILE: &str = "retry.json";
/// Longest challenge request head.
const MAX_CHALLENGE_HEAD: usize = 4 * 1024;
/// Time a challenge request has for its head, and its answer to go out.
const CHALLENGE_WAIT: Duration = Duration::from_secs(2);
/// Challenge connections at a time; one more is closed at once.
const MAX_CHALLENGE_CONNS: usize = 16;
const CHALLENGE_PATH: &str = "/.well-known/acme-challenge/";

/// What [`keep_certificate`] gets a certificate for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcmeConfig {
    /// The DNS name, lower case.
    pub name: String,
    /// The ACME directory URL.
    pub directory: String,
    /// Where the HTTP-01 challenge is answered (port 80 outside).
    pub http_listen: SocketAddr,
}

/// The ACME client's HTTP over our reqwest: no proxy (the ACME server is
/// reached directly), no second TLS stack.
struct ReqwestHttp(reqwest::Client);

impl ReqwestHttp {
    fn new() -> Result<Self, reqwest::Error> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(reqwest::Error::without_url)?;
        Ok(Self(client))
    }
}

impl HttpClient for ReqwestHttp {
    fn request(
        &self,
        req: http::Request<BodyWrapper<Bytes>>,
    ) -> Pin<Box<dyn Future<Output = Result<BytesResponse, instant_acme::Error>> + Send>> {
        let client = self.0.clone();
        Box::pin(async move {
            let (parts, body) = req.into_parts();
            let Ok(body) = body.collect().await;
            let req = reqwest::Request::try_from(http::Request::from_parts(parts, body.to_bytes()))
                .map_err(|error| instant_acme::Error::Other(Box::new(error.without_url())))?;
            let response = client
                .execute(req)
                .await
                .map_err(|error| instant_acme::Error::Other(Box::new(error.without_url())))?;
            Ok(BytesResponse::from(http::Response::<reqwest::Body>::from(
                response,
            )))
        })
    }
}

/// Key authorizations by token while an order waits for its challenge.
#[derive(Clone, Default)]
struct Tokens(Arc<Mutex<HashMap<String, String>>>);

impl Tokens {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn get(&self, token: &str) -> Option<String> {
        self.lock().get(token).cloned()
    }
}

/// `200` with the key authorization for a known token, `404` for anything
/// else: `GET /.well-known/acme-challenge/<token> HTTP/1.1` (or 1.0), the
/// token of `[A-Za-z0-9_-]`, at most 128 characters.
fn challenge_reply(head: &[u8], tokens: &Tokens) -> Vec<u8> {
    const NOT_FOUND: &[u8] =
        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let line = head.split(|byte| *byte == b'\n').next().unwrap_or_default();
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let Ok(line) = std::str::from_utf8(line) else {
        return NOT_FOUND.to_vec();
    };
    let parts: Vec<&str> = line.split(' ').collect();
    let [method, path, version] = parts.as_slice() else {
        return NOT_FOUND.to_vec();
    };
    let token = path.strip_prefix(CHALLENGE_PATH).filter(|token| {
        (1..=128).contains(&token.len())
            && token
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    });
    let answer = match token {
        Some(token) if *method == "GET" && matches!(*version, "HTTP/1.1" | "HTTP/1.0") => {
            tokens.get(token)
        }
        _ => None,
    };
    match answer {
        Some(key_authorization) => {
            let mut reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                key_authorization.len()
            )
            .into_bytes();
            reply.extend_from_slice(key_authorization.as_bytes());
            reply
        }
        None => NOT_FOUND.to_vec(),
    }
}

/// The request head up to its empty line; `None`: longer than
/// [`MAX_CHALLENGE_HEAD`] or closed before it ended.
async fn read_head(tcp: &mut TcpStream) -> Option<Vec<u8>> {
    let mut head = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let n = tcp.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        head.extend_from_slice(&chunk[..n]);
        if head.windows(4).any(|window| window == b"\r\n\r\n") {
            return Some(head);
        }
        if head.len() > MAX_CHALLENGE_HEAD {
            return None;
        }
    }
}

async fn answer_challenge(mut tcp: TcpStream, tokens: &Tokens) {
    // The whole head is read before the answer: nothing of a GET is left
    // unread to reset the connection under it.
    let Ok(Some(head)) = tokio::time::timeout(CHALLENGE_WAIT, read_head(&mut tcp)).await else {
        return;
    };
    let reply = challenge_reply(&head, tokens);
    let _ = tokio::time::timeout(CHALLENGE_WAIT, async {
        tcp.write_all(&reply).await?;
        tcp.shutdown().await
    })
    .await;
}

/// Answers challenge requests until the task is dropped.
async fn serve_challenges(listener: TcpListener, tokens: Tokens) {
    let places = Arc::new(Semaphore::new(MAX_CHALLENGE_CONNS));
    let mut conns = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((tcp, peer)) = accepted else {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                let Ok(place) = places.clone().try_acquire_owned() else {
                    continue;
                };
                let tokens = tokens.clone();
                conns.spawn(async move {
                    debug!(%peer, "ACME challenge request");
                    answer_challenge(tcp, &tokens).await;
                    drop(place);
                });
            }
            Some(_) = conns.join_next() => {}
        }
    }
}

/// The challenge listener; on Linux a port below 1024 first raises
/// `CAP_NET_BIND_SERVICE` when the executable is permitted it (the hub
/// image's `setcap cap_net_bind_service=+p`). Capabilities are per thread:
/// raise, bind and lower all run on one blocking thread.
async fn bind_challenge(addr: SocketAddr) -> io::Result<TcpListener> {
    let bound = tokio::task::spawn_blocking(move || {
        #[cfg(target_os = "linux")]
        let raised = addr.port() < 1024 && raise_net_bind_service();
        let bound = std::net::TcpListener::bind(addr);
        #[cfg(target_os = "linux")]
        if raised {
            lower_net_bind_service();
        }
        bound
    })
    .await
    .map_err(|_| io::Error::other("the bind task failed"))??;
    bound.set_nonblocking(true)?;
    TcpListener::from_std(bound)
}

#[cfg(target_os = "linux")]
mod caps {
    #[repr(C)]
    pub struct CapHeader {
        pub version: u32,
        pub pid: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct CapData {
        pub effective: u32,
        pub permitted: u32,
        pub inheritable: u32,
    }

    /// `_LINUX_CAPABILITY_VERSION_3`: two [`CapData`].
    pub const VERSION_3: u32 = 0x2008_0522;
    pub const NET_BIND_SERVICE: u32 = 1 << 10;

    /// This thread's capabilities.
    pub fn get() -> Option<(CapHeader, [CapData; 2])> {
        let mut header = CapHeader {
            version: VERSION_3,
            pid: 0,
        };
        let mut data = [CapData::default(); 2];
        // SAFETY: capget(2) with a version 3 header reads the header and
        // writes two `CapData`; both are valid and live across the call.
        let got = unsafe {
            libc::syscall(
                libc::SYS_capget,
                &mut header as *mut CapHeader,
                data.as_mut_ptr(),
            )
        };
        (got == 0).then_some((header, data))
    }

    /// Sets this thread's capabilities.
    pub fn set(mut header: CapHeader, data: [CapData; 2]) -> bool {
        // SAFETY: capset(2) with a version 3 header reads the header and two
        // `CapData`; both are valid and live across the call.
        let set = unsafe {
            libc::syscall(
                libc::SYS_capset,
                &mut header as *mut CapHeader,
                data.as_ptr(),
            )
        };
        set == 0
    }
}

/// Puts `CAP_NET_BIND_SERVICE` into this thread's effective set; `true`
/// only when this call put it there. `false` when the thread is not
/// permitted it or has it in effect already (root): nothing is changed, and
/// nothing is to be lowered after the bind.
#[cfg(target_os = "linux")]
fn raise_net_bind_service() -> bool {
    let Some((header, mut data)) = caps::get() else {
        return false;
    };
    if data[0].permitted & caps::NET_BIND_SERVICE == 0
        || data[0].effective & caps::NET_BIND_SERVICE != 0
    {
        return false;
    }
    data[0].effective |= caps::NET_BIND_SERVICE;
    caps::set(header, data)
}

/// Takes `CAP_NET_BIND_SERVICE` out of this thread's effective set again.
#[cfg(target_os = "linux")]
fn lower_net_bind_service() {
    if let Some((header, mut data)) = caps::get() {
        data[0].effective &= !caps::NET_BIND_SERVICE;
        let _ = caps::set(header, data);
    }
}

/// The dates of a certificate, unix seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Validity {
    not_before: u64,
    not_after: u64,
}

impl Validity {
    /// Two thirds into its lifetime.
    fn renew_at(self) -> u64 {
        self.not_before + self.not_after.saturating_sub(self.not_before) / 3 * 2
    }
}

/// The dates of the chain's first certificate when it names `name` (a DNS
/// subject alternative name) and is not expired at `now`.
fn usable(chain_pem: &[u8], name: &str, now: u64) -> Option<Validity> {
    let first = CertificateDer::pem_slice_iter(chain_pem).next()?.ok()?;
    let (_, cert) = x509_parser::parse_x509_certificate(first.as_ref()).ok()?;
    let names = cert.subject_alternative_name().ok()??;
    let named = names.value.general_names.iter().any(|general| {
        matches!(general, x509_parser::extensions::GeneralName::DNSName(dns) if dns.eq_ignore_ascii_case(name))
    });
    let validity = cert.validity();
    let dates = Validity {
        not_before: u64::try_from(validity.not_before.timestamp()).ok()?,
        not_after: u64::try_from(validity.not_after.timestamp()).ok()?,
    };
    (named && now < dates.not_after).then_some(dates)
}

/// The pause after failed orders (`retry.json`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Retry {
    /// No order before this, unix seconds.
    not_before: u64,
    failures: u32,
}

impl Retry {
    /// One more failure at `now`: [`FIRST_PAUSE`], doubled per earlier
    /// failure, at most [`MAX_PAUSE`].
    fn failed(self, now: u64) -> Self {
        let failures = self.failures.saturating_add(1);
        let doublings = (failures - 1).min(16);
        let pause = FIRST_PAUSE
            .saturating_mul(1 << doublings)
            .min(MAX_PAUSE)
            .as_secs();
        Self {
            not_before: now + pause,
            failures,
        }
    }

    /// The longer of two pauses: the one on disk and the one this run
    /// remembers (a pause that could not be saved still holds).
    fn longer(self, other: Self) -> Self {
        Self {
            not_before: self.not_before.max(other.not_before),
            failures: self.failures.max(other.failures),
        }
    }
}

/// When the next order is due: the renewal date of a certificate that is
/// still valid at `now` (none: at once), and never inside the pause.
fn order_due(have: Option<Validity>, retry: Retry, now: u64) -> u64 {
    have.filter(|dates| now < dates.not_after)
        .map_or(0, Validity::renew_at)
        .max(retry.not_before)
}

/// `account.json`: the credentials and the directory they belong to.
#[derive(Serialize, Deserialize)]
struct SavedAccount {
    directory: String,
    credentials: AccountCredentials,
}

/// Why an order failed, as logged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    RateLimited,
    Order,
    Network,
    Storage,
}

impl Failure {
    fn of(error: &instant_acme::Error) -> Self {
        match error {
            instant_acme::Error::Api(problem)
                if problem
                    .r#type
                    .as_deref()
                    .is_some_and(|kind| kind == "urn:ietf:params:acme:error:rateLimited") =>
            {
                Self::RateLimited
            }
            instant_acme::Error::Other(_) | instant_acme::Error::Http(_) => Self::Network,
            _ => Self::Order,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::RateLimited => "rate_limited",
            Self::Order => "order",
            Self::Network => "network",
            Self::Storage => "storage",
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Writes `bytes` to `path` through a temporary file (owner-only on unix).
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let dir = path.parent().ok_or_else(|| io::Error::other("no folder"))?;
    std::fs::create_dir_all(dir)?;
    let temp = path.with_extension("tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temp, path)
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| io::Error::other("the file task failed"))?
}

fn read_retry(dir: &Path) -> Retry {
    std::fs::read(dir.join(RETRY_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// The saved credentials of `directory`; `None` (with a warning for a
/// broken file) makes a new account.
fn read_account(dir: &Path, directory: &str) -> Option<AccountCredentials> {
    let bytes = std::fs::read(dir.join(ACCOUNT_FILE)).ok()?;
    match serde_json::from_slice::<SavedAccount>(&bytes) {
        Ok(saved) if saved.directory == directory => Some(saved.credentials),
        Ok(_) => {
            info!("the ACME account file is of another directory; a new account is made");
            None
        }
        Err(_) => {
            warn!("ACME account file unreadable; a new account is made");
            None
        }
    }
}

/// An account of `config.directory`: the saved one, else a new one (saved).
async fn open_account(config: &AcmeConfig, dir: &Path) -> Result<Account, Failure> {
    let http = || ReqwestHttp::new().map_err(|_| Failure::Network);
    let (from, directory) = (dir.to_owned(), config.directory.clone());
    let saved = blocking(move || Ok(read_account(&from, &directory)))
        .await
        .map_err(|_| Failure::Storage)?;
    if let Some(credentials) = saved {
        return Account::builder_with_http(Box::new(http()?))
            .from_credentials(credentials)
            .await
            .map_err(|error| Failure::of(&error));
    }
    let new = NewAccount {
        contact: &[],
        terms_of_service_agreed: true,
        only_return_existing: false,
    };
    let (account, credentials) = Account::builder_with_http(Box::new(http()?))
        .create(&new, config.directory.clone(), None)
        .await
        .map_err(|error| Failure::of(&error))?;
    let saved = SavedAccount {
        directory: config.directory.clone(),
        credentials,
    };
    let bytes = serde_json::to_vec(&saved).map_err(|_| Failure::Storage)?;
    let path = dir.join(ACCOUNT_FILE);
    if blocking(move || write_private(&path, &bytes))
        .await
        .is_err()
    {
        // The account works for this run; the next start makes another.
        warn!("ACME account not saved");
    }
    Ok(account)
}

/// One order for `name`; the certificate chain and its key, PEM.
async fn order(
    account: &Account,
    name: &str,
    tokens: &Tokens,
) -> Result<(String, String), Failure> {
    let failure = |error: instant_acme::Error| Failure::of(&error);
    let identifiers = [Identifier::Dns(name.to_owned())];
    let mut order = account
        .new_order(&NewOrder::new(&identifiers))
        .await
        .map_err(failure)?;
    let mut authorizations = order.authorizations();
    while let Some(authorization) = authorizations.next().await {
        let mut authorization = authorization.map_err(failure)?;
        match authorization.status {
            AuthorizationStatus::Pending => {}
            AuthorizationStatus::Valid => continue,
            _ => return Err(Failure::Order),
        }
        let mut challenge = authorization
            .challenge(ChallengeType::Http01)
            .ok_or(Failure::Order)?;
        tokens.lock().insert(
            challenge.token.clone(),
            challenge.key_authorization().as_str().to_owned(),
        );
        challenge.set_ready().await.map_err(failure)?;
    }
    let retries = RetryPolicy::new().timeout(ORDER_TIMEOUT);
    if order.poll_ready(&retries).await.map_err(failure)? != OrderStatus::Ready {
        return Err(Failure::Order);
    }
    let key_pem = order.finalize().await.map_err(failure)?;
    let chain_pem = order.poll_certificate(&retries).await.map_err(failure)?;
    Ok((chain_pem, key_pem))
}

/// Gets and renews the certificate of `config.name` into `target` while the
/// hub runs. Never returns.
pub async fn keep_certificate(config: AcmeConfig, state_dir: PathBuf, target: Reloadable) {
    let dir = state_dir.join(ACME_DIR);
    let tokens = Tokens::default();
    // Holds the responder; dropping this future stops it.
    let mut responder = JoinSet::new();
    let (from, name) = (dir.clone(), config.name.clone());
    let loaded = blocking(move || {
        let chain = std::fs::read(from.join(CERT_FILE))?;
        let key = std::fs::read(from.join(KEY_FILE))?;
        Ok(usable(&chain, &name, unix_now()).map(|dates| (chain, key, dates)))
    })
    .await
    .ok()
    .flatten();
    let mut have = None;
    if let Some((chain, key, dates)) = loaded
        && target.set(&chain, &key).is_ok()
    {
        info!(not_after = dates.not_after, "ACME certificate loaded");
        have = Some(dates);
    }
    let mut account_now: Option<Account> = None;
    // The last pause of this run: it holds also when `retry.json` cannot be
    // written, so an unwritable folder never orders in a loop.
    let mut paused = Retry::default();
    loop {
        if responder.is_empty() {
            match bind_challenge(config.http_listen).await {
                Ok(listener) => {
                    if let Ok(local) = listener.local_addr() {
                        info!(%local, "ACME challenge responder listening");
                    }
                    responder.spawn(serve_challenges(listener, tokens.clone()));
                }
                Err(error) => {
                    warn!(
                        port = config.http_listen.port(),
                        kind = ?error.kind(),
                        "cannot listen for the ACME challenge; see docs/remote-hub.md"
                    );
                    tokio::time::sleep(FIRST_PAUSE).await;
                    continue;
                }
            }
        }
        let from = dir.clone();
        let retry = blocking(move || Ok(read_retry(&from)))
            .await
            .unwrap_or_default()
            .longer(paused);
        let now = unix_now();
        let due = order_due(have, retry, now);
        if now < due {
            let wake = due.min(now + RENEW_CHECK.as_secs());
            tokio::time::sleep(Duration::from_secs(wake - now)).await;
            continue;
        }
        let attempt = async {
            let account = match account_now.take() {
                Some(account) => account,
                None => open_account(&config, &dir).await?,
            };
            let issued = order(&account, &config.name, &tokens).await;
            account_now = Some(account);
            issued
        };
        let issued = tokio::time::timeout(ORDER_TIMEOUT + Duration::from_secs(60), attempt)
            .await
            .unwrap_or(Err(Failure::Network));
        tokens.lock().clear();
        let issued = match issued {
            Ok((chain, key)) => store(&dir, &config.name, &target, chain, key).await,
            Err(failure) => Err(failure),
        };
        match issued {
            Ok(dates) => {
                info!(not_after = dates.not_after, "ACME certificate issued");
                have = Some(dates);
                paused = Retry::default();
            }
            Err(failure) => {
                let retry = retry.failed(unix_now());
                paused = retry;
                let path = dir.join(RETRY_FILE);
                let bytes = serde_json::to_vec(&retry).unwrap_or_default();
                if blocking(move || write_private(&path, &bytes))
                    .await
                    .is_err()
                {
                    warn!("ACME pause not saved; it holds until the hub restarts");
                }
                warn!(
                    failures = retry.failures,
                    kind = failure.name(),
                    "ACME order failed; next try later"
                );
            }
        }
    }
}

/// Serves a new certificate, saves it and clears the pause. A certificate
/// that is served but could not be saved still counts: a failed save is not
/// a failed order, and ordering again would only burn Let's Encrypt's
/// limits.
async fn store(
    dir: &Path,
    name: &str,
    target: &Reloadable,
    chain: String,
    key: String,
) -> Result<Validity, Failure> {
    let dates = usable(chain.as_bytes(), name, unix_now()).ok_or(Failure::Order)?;
    target
        .set(chain.as_bytes(), key.as_bytes())
        .map_err(|_| Failure::Order)?;
    let dir = dir.to_owned();
    let saved = blocking(move || {
        write_private(&dir.join(KEY_FILE), key.as_bytes())?;
        write_private(&dir.join(CERT_FILE), chain.as_bytes())?;
        match std::fs::remove_file(dir.join(RETRY_FILE)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    })
    .await;
    if saved.is_err() {
        warn!("ACME certificate not saved; served until the hub restarts");
    }
    Ok(dates)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::testdir::TempDir;

    async fn ask(addr: SocketAddr, request: &[u8]) -> Vec<u8> {
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        tcp.write_all(request).await.unwrap();
        let mut answer = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(10), tcp.read_to_end(&mut answer)).await;
        answer
    }

    #[tokio::test]
    async fn the_responder_answers_only_known_tokens() {
        let tokens = Tokens::default();
        tokens.lock().insert("t1".into(), "t1.thumb".into());
        let listener = bind_challenge("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(serve_challenges(listener, tokens));

        let ok = ask(
            addr,
            b"GET /.well-known/acme-challenge/t1 HTTP/1.1\r\nHost: x\r\n\r\n",
        )
        .await;
        let ok = String::from_utf8(ok).unwrap();
        assert!(ok.starts_with("HTTP/1.1 200 OK\r\n"), "{ok}");
        assert!(ok.ends_with("\r\n\r\nt1.thumb"), "{ok}");
        assert!(ok.contains("Content-Length: 8\r\n"));

        for request in [
            &b"GET /.well-known/acme-challenge/t2 HTTP/1.1\r\n\r\n"[..],
            b"POST /.well-known/acme-challenge/t1 HTTP/1.1\r\n\r\n",
            b"GET /.well-known/acme-challenge/t1 HTTP/2\r\n\r\n",
            b"GET  /.well-known/acme-challenge/t1 HTTP/1.1\r\n\r\n",
            b"GET /.well-known/acme-challenge/t1/x HTTP/1.1\r\n\r\n",
            b"GET /other HTTP/1.1\r\n\r\n",
        ] {
            let answer = ask(addr, request).await;
            assert!(
                answer.starts_with(b"HTTP/1.1 404 Not Found\r\n"),
                "{}",
                String::from_utf8_lossy(request)
            );
        }
        // A head over 4 KiB: closed without an answer.
        let mut long = b"GET /.well-known/acme-challenge/t1 HTTP/1.1\r\nX: ".to_vec();
        long.extend(std::iter::repeat_n(b'a', 5000));
        let answer = ask(addr, &long).await;
        assert!(!answer.starts_with(b"HTTP/1.1 200"));
        assert!(answer.is_empty());
        server.abort();
    }

    fn certificate(name: &str, not_before: u64, not_after: u64) -> String {
        let mut params = rcgen::CertificateParams::new(vec![name.to_owned()]).unwrap();
        let at =
            |secs: u64| rcgen::date_time_ymd(1970, 1, 1) + std::time::Duration::from_secs(secs);
        params.not_before = at(not_before);
        params.not_after = at(not_after);
        let key = rcgen::KeyPair::generate().unwrap();
        params.self_signed(&key).unwrap().pem()
    }

    #[test]
    fn renewal_comes_after_two_thirds_of_the_lifetime() {
        let start = 1_800_000_000;
        let day = 86_400;
        let pem = certificate("1-2-3-4.sslip.io", start, start + 90 * day);
        let dates = usable(pem.as_bytes(), "1-2-3-4.sslip.io", start + day).unwrap();
        assert_eq!(dates.renew_at(), start + 60 * day);
        assert!(start + 59 * day < dates.renew_at());
        // Upper case in the configured name is the same name.
        assert!(usable(pem.as_bytes(), "1-2-3-4.SSLIP.io", start + day).is_some());
        // Expired: no certificate.
        assert_eq!(
            usable(pem.as_bytes(), "1-2-3-4.sslip.io", start + 90 * day),
            None
        );
        // Another name: no certificate.
        assert_eq!(
            usable(pem.as_bytes(), "5-6-7-8.sslip.io", start + day),
            None
        );
        assert_eq!(usable(b"not a pem", "1-2-3-4.sslip.io", start), None);
    }

    #[test]
    fn failures_pause_longer_up_to_a_day() {
        let now = 1_000_000;
        let first = Retry::default().failed(now);
        assert_eq!(
            first,
            Retry {
                not_before: now + 3600,
                failures: 1
            }
        );
        let second = first.failed(now);
        assert_eq!(second.not_before, now + 2 * 3600);
        let mut many = second;
        for _ in 0..40 {
            many = many.failed(now);
        }
        assert_eq!(many.not_before, now + 24 * 3600);

        let dir = TempDir::new("acme-retry");
        assert_eq!(read_retry(dir.path()), Retry::default());
        write_private(
            &dir.path().join(RETRY_FILE),
            &serde_json::to_vec(&second).unwrap(),
        )
        .unwrap();
        assert_eq!(read_retry(dir.path()), second);
        std::fs::write(dir.path().join(RETRY_FILE), b"{broken").unwrap();
        assert_eq!(read_retry(dir.path()), Retry::default());
    }

    #[test]
    fn a_broken_account_file_makes_a_new_account() {
        let dir = TempDir::new("acme-account");
        assert!(read_account(dir.path(), LETS_ENCRYPT).is_none());
        std::fs::write(dir.path().join(ACCOUNT_FILE), b"{\"directory\":1").unwrap();
        assert!(read_account(dir.path(), LETS_ENCRYPT).is_none());
    }

    #[test]
    fn rate_limits_are_told_apart() {
        let problem: instant_acme::Problem = serde_json::from_str(
            r#"{"type":"urn:ietf:params:acme:error:rateLimited","detail":"x","status":429}"#,
        )
        .unwrap();
        assert_eq!(
            Failure::of(&instant_acme::Error::Api(problem)),
            Failure::RateLimited
        );
        let problem: instant_acme::Problem =
            serde_json::from_str(r#"{"type":"urn:ietf:params:acme:error:unauthorized"}"#).unwrap();
        assert_eq!(
            Failure::of(&instant_acme::Error::Api(problem)),
            Failure::Order
        );
        assert_eq!(
            Failure::of(&instant_acme::Error::Other("x".into())),
            Failure::Network
        );
    }

    /// Our HTTP client gives the ACME client the status, the headers and the
    /// body, and sends the request body byte for byte.
    #[tokio::test]
    async fn the_acme_http_goes_through_reqwest() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut seen = Vec::new();
            let mut chunk = [0u8; 1024];
            let body = loop {
                let n = tcp.read(&mut chunk).await.unwrap();
                assert!(n > 0, "closed early");
                seen.extend_from_slice(&chunk[..n]);
                let Some(end) = seen.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&seen[..end]).to_ascii_lowercase();
                let length: usize = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                if seen.len() >= end + 4 + length {
                    assert!(head.starts_with("post /new-acct http/1.1"), "{head}");
                    assert!(head.contains("content-type: application/jose+json"));
                    break seen[end + 4..end + 4 + length].to_vec();
                }
            };
            tcp.write_all(
                b"HTTP/1.1 201 Created\r\nReplay-Nonce: n1\r\nLocation: /o/1\r\nContent-Length: 2\r\n\r\n{}",
            )
            .await
            .unwrap();
            body
        });
        let sent = br#"{"protected":"e30","payload":"","signature":"x-y_z"}"#.to_vec();
        let request = http::Request::builder()
            .method("POST")
            .uri(format!("http://{addr}/new-acct"))
            .header("content-type", "application/jose+json")
            .body(BodyWrapper::from(sent.clone()))
            .unwrap();
        let mut response = ReqwestHttp::new().unwrap().request(request).await.unwrap();
        assert_eq!(response.parts.status, 201);
        assert_eq!(response.parts.headers["replay-nonce"], "n1");
        assert_eq!(response.parts.headers["location"], "/o/1");
        assert_eq!(response.body.into_bytes().await.unwrap(), &b"{}"[..]);
        assert_eq!(server.await.unwrap(), sent);
    }

    #[test]
    fn the_next_order_waits_for_the_renewal_and_the_pause() {
        let now = 1_800_000_000;
        let dates = Validity {
            not_before: now - 10,
            not_after: now + 80,
        };
        let paused = Retry {
            not_before: now + 3600,
            failures: 1,
        };
        assert_eq!(order_due(None, Retry::default(), now), 0, "none: at once");
        assert_eq!(
            order_due(Some(dates), Retry::default(), now),
            dates.renew_at()
        );
        assert_eq!(order_due(None, paused, now), now + 3600);
        let expired = Validity {
            not_before: now - 100,
            not_after: now,
        };
        assert_eq!(order_due(Some(expired), Retry::default(), now), 0);
        // A pause this run remembers beats an older or missing one on disk.
        assert_eq!(Retry::default().longer(paused), paused);
        assert_eq!(paused.longer(Retry::default()), paused);
        let older = Retry {
            not_before: now,
            failures: 3,
        };
        assert_eq!(
            older.longer(paused),
            Retry {
                not_before: now + 3600,
                failures: 3
            }
        );
    }

    /// `<state>/acme` as a file: nothing under it can be written.
    fn unwritable(name: &str) -> (TempDir, PathBuf) {
        let dir = TempDir::new(name);
        std::fs::write(dir.path().join(ACME_DIR), b"").unwrap();
        let acme = dir.path().join(ACME_DIR);
        (dir, acme)
    }

    #[tokio::test]
    async fn an_unwritable_folder_does_not_order_in_a_loop() {
        let (state, _) = unwritable("acme-loop");
        // An ACME server that drops every connection: each order fails at
        // once, and its pause cannot be saved.
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let directory = format!("http://{}/directory", server.local_addr().unwrap());
        let asks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&asks);
        let acme_server = tokio::spawn(async move {
            while let Ok((tcp, _)) = server.accept().await {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                drop(tcp);
            }
        });
        let config = AcmeConfig {
            name: "1-2-3-4.sslip.io".into(),
            directory,
            http_listen: "127.0.0.1:0".parse().unwrap(),
        };
        let keep = tokio::spawn(keep_certificate(
            config,
            state.path().to_owned(),
            Reloadable::default(),
        ));
        let first = tokio::time::Instant::now() + Duration::from_secs(10);
        while asks.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            assert!(tokio::time::Instant::now() < first, "the first order");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(
            asks.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the pause holds without retry.json"
        );
        keep.abort();
        acme_server.abort();
    }

    #[tokio::test]
    async fn a_served_certificate_that_cannot_be_saved_counts() {
        let (_state, acme) = unwritable("acme-store");
        let now = unix_now();
        let mut params = rcgen::CertificateParams::new(vec!["1-2-3-4.sslip.io".into()]).unwrap();
        let at = |secs: u64| rcgen::date_time_ymd(1970, 1, 1) + Duration::from_secs(secs);
        params.not_before = at(now - 86_400);
        params.not_after = at(now + 90 * 86_400);
        let key = rcgen::KeyPair::generate().unwrap();
        let chain = params.self_signed(&key).unwrap().pem();
        let target = Reloadable::default();
        let dates = store(
            &acme,
            "1-2-3-4.sslip.io",
            &target,
            chain,
            key.serialize_pem(),
        )
        .await
        .expect("served, so issued");
        assert_eq!(dates.not_after, now + 90 * 86_400);
        assert!(!acme.join(CERT_FILE).exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_raise_is_lowered_only_when_it_changed_the_set() {
        let effective =
            || caps::get().map(|(_, data)| data[0].effective & caps::NET_BIND_SERVICE != 0);
        let before = effective();
        let raised = raise_net_bind_service();
        if before == Some(true) {
            assert!(!raised, "in effect already (root): nothing raised");
        }
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            assert!(!raised, "not permitted: nothing raised");
        }
        if raised {
            assert_eq!(effective(), Some(true));
            lower_net_bind_service();
        }
        assert_eq!(effective(), before, "the thread keeps what it had");
    }
}
