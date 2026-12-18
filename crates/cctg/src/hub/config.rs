//! Hub configuration from the process environment and an optional `.env` file.
//!
//! Values are never echoed back: errors name the variable, not its content.

use std::collections::HashMap;
use std::fmt;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard};

use super::chat::PrivateChat;
use super::scheduler::GroupRate;
use crate::tls::{CERT_VAR, KEY_VAR};
use crate::wire::{Secret, SecretError};

pub const TOKEN_VAR: &str = "CCTG_BOT_TOKEN";
pub const CONTROL_TOKEN_VAR: &str = "CCTG_CONTROL_BOT_TOKEN";
pub const CHAT_VAR: &str = "CCTG_CHAT_ID";
pub const PRIVATE_RATE_VAR: &str = "CCTG_PRIVATE_REQUESTS_PER_MINUTE";
pub const FLOOD_SCOPE_VAR: &str = "CCTG_TELEGRAM_429_SCOPE";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FloodScope {
    Auto,
    Bot,
}

pub const GROUP_RATE_VAR: &str = "CCTG_GROUP_REQUESTS_PER_MINUTE";
pub const ALLOWLIST_VAR: &str = "CCTG_ALLOWED_USER_IDS";
/// Optional: hub state directory (the saved `getUpdates` offset); defaults to `.cctg`.
pub const STATE_VAR: &str = "CCTG_STATE_DIR";
pub const DEFAULT_STATE_DIR: &str = ".cctg";
/// Shared secret of agents and hooks; required by `cctg hub` while
/// [`SHARED_VAR`] is on.
pub const SECRET_VAR: &str = "CCTG_HUB_SECRET";
/// Optional, `on` (default) or `off`: whether the hub still takes
/// [`SECRET_VAR`] from agents and hooks. Off once every device has its own
/// secret (TASK-045, `cctg join`).
pub const SHARED_VAR: &str = "CCTG_SHARED_SECRET";
/// Optional: agent TCP listener `ip:port`; defaults to loopback.
pub const AGENT_LISTEN_VAR: &str = "CCTG_AGENT_LISTEN";
/// Optional: hook HTTP listener `ip:port`; defaults to loopback.
pub const HOOK_LISTEN_VAR: &str = "CCTG_HOOK_LISTEN";
pub const DEFAULT_AGENT_LISTEN: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 47291));
pub const DEFAULT_HOOK_LISTEN: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 47292));
/// Optional, test only: Bot API base URL; defaults to Telegram. Tests point
/// it at a fake. Plain `http://` only to a loopback host: the token travels
/// in the URL path.
pub const API_URL_VAR: &str = "CCTG_BOT_API_URL";
/// Optional, with [`PUBLIC_HOOK_VAR`]: how other devices reach the agent
/// listener (`host:port`), for the install line `/join` gives (TASK-046).
/// install.sh --hub writes both.
pub const PUBLIC_AGENT_VAR: &str = "CCTG_PUBLIC_AGENT_ADDR";
/// Optional, with [`PUBLIC_AGENT_VAR`]: how other devices reach the hook
/// listener.
pub const PUBLIC_HOOK_VAR: &str = "CCTG_PUBLIC_HOOK_ADDR";
/// Optional in the env file: the proxy of the Bot API client when the
/// process environment names none (TASK-046, a hub started at logon).
pub const PROXY_VAR: &str = "HTTPS_PROXY";
/// Optional, with [`VOICE_MODEL_VAR`] (TASK-085): the `cctg-voice` helper
/// that turns voice messages into text; the hub image sets both. Unset or
/// empty: voice messages go to the session as files only.
pub const VOICE_HELPER_VAR: &str = "CCTG_VOICE_HELPER";
/// Optional, with [`VOICE_HELPER_VAR`]: the helper's model directory.
pub const VOICE_MODEL_VAR: &str = "CCTG_VOICE_MODEL";
/// Optional (TASK-101): `ip:port` of the WebSocket listener of browser
/// frontends, always TLS; unset: no such listener.
pub const FRONT_WS_LISTEN_VAR: &str = "CCTG_FRONT_WS_LISTEN";
/// Optional web bundle served by the frontend WebSocket listener (TASK-103).
pub const WEB_DIR_VAR: &str = "CCTG_FRONT_WEB_DIR";
/// With [`FRONT_WS_LISTEN_VAR`]: the DNS name its Let's Encrypt certificate
/// is for (`<ip-with-dashes>.sslip.io`); the hub gets and renews it itself.
pub const FRONT_WS_NAME_VAR: &str = "CCTG_FRONT_WS_NAME";
/// With [`FRONT_WS_LISTEN_VAR`], instead of [`FRONT_WS_NAME_VAR`]: an own
/// trusted certificate (PEM) and its key.
pub const FRONT_WS_CERT_VAR: &str = "CCTG_FRONT_WS_CERT";
pub const FRONT_WS_KEY_VAR: &str = "CCTG_FRONT_WS_KEY";
/// Optional, with [`FRONT_WS_NAME_VAR`]: where the ACME HTTP-01 challenge
/// is answered; defaults to port 80 of every address.
pub const ACME_HTTP_LISTEN_VAR: &str = "CCTG_ACME_HTTP_LISTEN";
pub const DEFAULT_ACME_HTTP_LISTEN: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 80));
/// Optional, with [`FRONT_WS_NAME_VAR`]: the ACME directory; defaults to
/// Let's Encrypt production (staging for a first try:
/// `https://acme-staging-v02.api.letsencrypt.org/directory`).
pub const ACME_DIRECTORY_VAR: &str = "CCTG_ACME_DIRECTORY";

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("{0} is not set")]
    Missing(&'static str),
    #[error("{TOKEN_VAR} does not look like a bot token (expected <bot id>:<secret>)")]
    Token,
    #[error("{CONTROL_TOKEN_VAR} must be a token of a different Telegram bot")]
    ControlToken,
    #[error(
        "{CHAT_VAR} must be the Bot API supergroup id in the -100<id> form \
         (the web client shows it without the 100 prefix)"
    )]
    ChatId,
    #[error("{GROUP_RATE_VAR} must be an integer from 1 to 19")]
    GroupRate,
    #[error("{PRIVATE_RATE_VAR} must be an integer from 1 to 19")]
    PrivateRate,
    #[error("{FLOOD_SCOPE_VAR} must be auto or bot")]
    FloodScope,
    #[error("{ALLOWLIST_VAR} entry #{0} is not a numeric Telegram user id")]
    AllowlistEntry(usize),
    #[error("{ALLOWLIST_VAR} is empty; list the Telegram user ids allowed to talk to the hub")]
    AllowlistEmpty,
    /// Carries no `dotenvy::Error`: its parse error quotes the file contents.
    #[error("cannot load env file {path}: {reason} (contents are not shown)")]
    EnvFile { path: String, reason: &'static str },
    #[error("{SECRET_VAR} is invalid: {0}")]
    Secret(SecretError),
    #[error("{SHARED_VAR} must be on or off")]
    Shared,
    #[error("{0} must be an ip:port address such as 127.0.0.1:47291 (host names are not resolved)")]
    ListenAddr(&'static str),
    #[error("{API_URL_VAR} must start with https://, or http:// to a loopback host")]
    ApiUrl,
    #[error("{CERT_VAR} and {KEY_VAR} go together: set both for TLS, or neither")]
    TlsPair,
    #[error("{PUBLIC_AGENT_VAR} and {PUBLIC_HOOK_VAR} go together: set both, or neither")]
    PublicPair,
    #[error("{0} must be host:port (letters, digits, '.', '-', '_', an [IPv6] in brackets)")]
    PublicAddr(&'static str),
    #[error("{PROXY_VAR} in the env file is not a proxy URL (http://[user:password@]host:port)")]
    Proxy,
    #[error(
        "{FRONT_WS_NAME_VAR}, {FRONT_WS_CERT_VAR} and {FRONT_WS_KEY_VAR} need {FRONT_WS_LISTEN_VAR}"
    )]
    FrontWsListen,
    #[error("{WEB_DIR_VAR} needs {FRONT_WS_LISTEN_VAR}")]
    WebDirNeedsWs,
    #[error(
        "{FRONT_WS_LISTEN_VAR} needs either {FRONT_WS_NAME_VAR} or both {FRONT_WS_CERT_VAR} and {FRONT_WS_KEY_VAR}"
    )]
    FrontWsCert,
    #[error("{FRONT_WS_NAME_VAR} must be a DNS name such as 1-2-3-4.sslip.io")]
    FrontWsName,
    #[error("{ACME_DIRECTORY_VAR} must start with https://")]
    AcmeDirectory,
}

/// A proxy URL; it can carry a user and a password: `Debug` never prints it.
#[derive(Clone)]
pub struct ProxyUrl(String);

impl ProxyUrl {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ProxyUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ProxyUrl(<redacted>)")
    }
}

/// Bot token. `Debug` never prints it.
#[derive(Clone)]
pub struct BotToken(String);

impl BotToken {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for BotToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BotToken(<redacted>)")
    }
}

/// Telegram user ids allowed to reach handlers: the owners, in the order of
/// `CCTG_ALLOWED_USER_IDS` (TASK-063: the first one owns the devices no
/// `/join` gave an owner), and the members owners added from the menu
/// (TASK-081, kept in `registry.json`). A shared handle: the slots actor
/// writes the members, the update poll reads them for each update, so a
/// change counts at once. `Debug` prints only the counts.
#[derive(Clone, Default)]
pub struct Allowlist(Arc<RwLock<Lists>>);

#[derive(Default)]
struct Lists {
    owners: Vec<i64>,
    members: Vec<i64>,
    /// Changes whenever the member list changes: a legacy/shared source
    /// proof tied to the sole-user premise never becomes valid again.
    generation: u64,
}

impl Allowlist {
    fn lists(&self) -> RwLockReadGuard<'_, Lists> {
        self.0.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// An owner or a member.
    pub fn contains(&self, user_id: i64) -> bool {
        let lists = self.lists();
        lists.owners.contains(&user_id) || lists.members.contains(&user_id)
    }

    /// More than one person may write (TASK-036): messages and button
    /// answers then carry their author's name.
    pub fn is_team(&self) -> bool {
        let lists = self.lists();
        lists.owners.len() + lists.members.len() > 1
    }

    /// The first owner (TASK-063): the owner of every device whose owner
    /// no `/join` recorded, and with one user of all of them.
    pub fn first(&self) -> Option<i64> {
        self.lists().owners.first().copied()
    }

    /// One of `CCTG_ALLOWED_USER_IDS` (TASK-081): only they manage the
    /// members and devices.
    pub fn is_owner(&self, user_id: i64) -> bool {
        self.lists().owners.contains(&user_id)
    }

    /// The user of private chat `chat` is an owner or a member.
    pub fn allows(&self, chat: PrivateChat) -> bool {
        self.contains(chat.expose())
    }

    pub fn owners_len(&self) -> usize {
        self.lists().owners.len()
    }

    pub fn members_len(&self) -> usize {
        self.lists().members.len()
    }

    /// A nonpersistent counter of member-list changes (TASK-128).
    pub fn generation(&self) -> u64 {
        self.lists().generation
    }

    /// The members are `members` now; owners and repeats among them are
    /// dropped.
    pub fn set_members(&self, members: impl IntoIterator<Item = PrivateChat>) {
        let mut lists = self.0.write().unwrap_or_else(PoisonError::into_inner);
        let mut kept: Vec<i64> = Vec::new();
        for id in members.into_iter().map(PrivateChat::expose) {
            if !lists.owners.contains(&id) && !kept.contains(&id) {
                kept.push(id);
            }
        }
        if lists.members != kept {
            lists.members = kept;
            lists.generation = lists.generation.wrapping_add(1);
        }
    }
}

impl FromIterator<i64> for Allowlist {
    /// The owners; keeps the first of repeated ids.
    fn from_iter<I: IntoIterator<Item = i64>>(iter: I) -> Self {
        let mut ids = Vec::new();
        for id in iter {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        Self(Arc::new(RwLock::new(Lists {
            owners: ids,
            members: Vec::new(),
            generation: 0,
        })))
    }
}

impl fmt::Debug for Allowlist {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let lists = self.lists();
        write!(
            f,
            "Allowlist({} owners, {} members)",
            lists.owners.len(),
            lists.members.len()
        )
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub token: BotToken,
    /// When present, only this bot receives private updates. Sessions go to groups only.
    pub control_token: Option<BotToken>,
    /// Supergroup id in the Bot API `-100...` form.
    pub chat_id: i64,
    pub group_rate: GroupRate,
    pub telegram_status: bool,
    pub telegram_status_forum_only: bool,
    pub private_rate: GroupRate,
    pub flood_scope: FloodScope,
    pub allowlist: Allowlist,
    pub state_dir: PathBuf,
    /// `None` when `CCTG_HUB_SECRET` is unset; `cctg hub` refuses to start
    /// then, unless `shared_secret` is off.
    pub hub_secret: Option<Secret>,
    /// [`SHARED_VAR`]: agents and hooks may use `hub_secret`.
    pub shared_secret: bool,
    /// Loopback unless configured; any other address is an explicit choice.
    pub agent_listen: SocketAddr,
    pub hook_listen: SocketAddr,
    /// Bot API base URL, [`super::api::TELEGRAM_API`] unless configured.
    pub api_url: String,
    /// `CCTG_TLS_CERT` and `CCTG_TLS_KEY`: both listeners take TLS with
    /// them ([`crate::tls`]); `None`: plain TCP.
    pub tls: Option<TlsFiles>,
    /// [`PUBLIC_AGENT_VAR`] and [`PUBLIC_HOOK_VAR`]: the addresses other
    /// devices use; `None`: only this machine is known.
    pub public: Option<PublicAddrs>,
    /// `HTTPS_PROXY` of the env file, taken only when the process
    /// environment names no proxy (then reqwest takes that one, as before).
    pub proxy: Option<ProxyUrl>,
    /// [`VOICE_HELPER_VAR`] and [`VOICE_MODEL_VAR`], both set: voice
    /// messages are recognized.
    pub voice: Option<VoiceFiles>,
    /// [`FRONT_WS_LISTEN_VAR`] and its certificate (TASK-101); `None`: no
    /// WebSocket listener.
    pub front_ws: Option<FrontWs>,
    pub front_web: Option<PathBuf>,
}

/// The WebSocket listener of browser frontends (TASK-101).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrontWs {
    pub listen: SocketAddr,
    pub cert: WsCert,
}

/// Where its certificate comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsCert {
    /// Let's Encrypt, got and renewed by the hub ([`crate::acme`]).
    Acme(crate::acme::AcmeConfig),
    /// Own PEM files, loaded once at start.
    Files { cert: PathBuf, key: PathBuf },
}

/// The voice recognition helper and its model (TASK-085).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceFiles {
    pub helper: PathBuf,
    pub model: PathBuf,
}

impl VoiceFiles {
    /// The helper is a file and the model a folder. Here, with the rest of
    /// the hub's own setup: no other hub module probes files (TASK-034).
    pub fn present(&self) -> bool {
        self.helper.is_file() && self.model.is_dir()
    }
}

/// How other devices reach the hub: `host:port` each, checked to be safe
/// in a shell line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicAddrs {
    pub agent: String,
    pub hook: String,
}

/// PEM files of the hub certificate and its private key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsFiles {
    pub cert: PathBuf,
    pub key: PathBuf,
}

impl Config {
    /// Reads `env_file` (or `./.env` when it exists) without changing the process
    /// environment. Already-set process variables take precedence over the file.
    pub fn load(env_file: Option<&Path>) -> Result<Self, ConfigError> {
        let file_vars = match env_file {
            Some(path) => load_env_file(path)?,
            None => {
                let default = Path::new(".env");
                if default.is_file() {
                    load_env_file(default)?
                } else {
                    HashMap::new()
                }
            }
        };
        let mut config = Self::from_vars(|name| {
            std::env::var(name)
                .ok()
                .or_else(|| file_vars.get(name).cloned())
        })?;
        config.proxy = file_proxy(&file_vars, proxy_in_env())?;
        Ok(config)
    }

    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let optional = |name: &str| {
            var(name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        let required = |name: &'static str| optional(name).ok_or(ConfigError::Missing(name));

        let token = required(TOKEN_VAR)?;
        let bot_id = |token: &str| {
            let (id, secret) = token.split_once(':')?;
            (!secret.is_empty())
                .then(|| id.parse::<u64>().ok())
                .flatten()
        };
        let primary = bot_id(&token).ok_or(ConfigError::Token)?;
        let control_token = optional(CONTROL_TOKEN_VAR)
            .map(|value| {
                // Rotated credentials for the same bot still share its update stream.
                let id = bot_id(&value).ok_or(ConfigError::ControlToken)?;
                if id == 0
                    || id == primary
                    || !value
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b':' | b'_' | b'-'))
                    || value.matches(':').count() != 1
                {
                    return Err(ConfigError::ControlToken);
                }
                Ok(BotToken(value))
            })
            .transpose()?;

        let chat = required(CHAT_VAR)?;
        let chat_id = chat
            .strip_prefix("-100")
            .filter(|rest| !rest.is_empty())
            .and_then(|_| chat.parse::<i64>().ok())
            .ok_or(ConfigError::ChatId)?;

        let rate = |name, error| {
            optional(name).map_or(Ok(GroupRate::DEFAULT), |value| {
                value.parse().ok().and_then(GroupRate::new).ok_or(error)
            })
        };
        let group_rate = rate(GROUP_RATE_VAR, ConfigError::GroupRate)?;
        let private_rate = rate(PRIVATE_RATE_VAR, ConfigError::PrivateRate)?;
        let flood_scope = match optional(FLOOD_SCOPE_VAR).as_deref() {
            None | Some("auto") => FloodScope::Auto,
            Some("bot") => FloodScope::Bot,
            _ => return Err(ConfigError::FloodScope),
        };
        let allowlist = required(ALLOWLIST_VAR).map_err(|_| ConfigError::AllowlistEmpty)?;
        let allowlist = allowlist
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .enumerate()
            .map(|(index, entry)| {
                entry
                    .parse::<i64>()
                    .map_err(|_| ConfigError::AllowlistEntry(index + 1))
            })
            .collect::<Result<Allowlist, _>>()?;
        if allowlist.owners_len() == 0 {
            return Err(ConfigError::AllowlistEmpty);
        }

        let state_dir = PathBuf::from(optional(STATE_VAR).as_deref().unwrap_or(DEFAULT_STATE_DIR));
        let hub_secret = optional(SECRET_VAR)
            .map(|value| Secret::parse(&value).map_err(ConfigError::Secret))
            .transpose()?;
        let shared_secret = match optional(SHARED_VAR).map(|value| value.to_ascii_lowercase()) {
            None => true,
            Some(value) if value == "on" => true,
            Some(value) if value == "off" => false,
            Some(_) => return Err(ConfigError::Shared),
        };
        let listen = |name: &'static str, default: SocketAddr| {
            optional(name).map_or(Ok(default), |value| {
                value.parse().map_err(|_| ConfigError::ListenAddr(name))
            })
        };
        let agent_listen = listen(AGENT_LISTEN_VAR, DEFAULT_AGENT_LISTEN)?;
        let hook_listen = listen(HOOK_LISTEN_VAR, DEFAULT_HOOK_LISTEN)?;
        let api_url = optional(API_URL_VAR).unwrap_or_else(|| super::api::TELEGRAM_API.to_owned());
        if !(api_url.starts_with("https://") || is_loopback_http(&api_url)) {
            return Err(ConfigError::ApiUrl);
        }
        let tls = match (optional(CERT_VAR), optional(KEY_VAR)) {
            (Some(cert), Some(key)) => Some(TlsFiles {
                cert: PathBuf::from(cert),
                key: PathBuf::from(key),
            }),
            (None, None) => None,
            _ => return Err(ConfigError::TlsPair),
        };
        let public = match (optional(PUBLIC_AGENT_VAR), optional(PUBLIC_HOOK_VAR)) {
            (Some(agent), Some(hook)) => Some(PublicAddrs {
                agent: public_addr(PUBLIC_AGENT_VAR, agent)?,
                hook: public_addr(PUBLIC_HOOK_VAR, hook)?,
            }),
            (None, None) => None,
            _ => return Err(ConfigError::PublicPair),
        };
        let voice = match (optional(VOICE_HELPER_VAR), optional(VOICE_MODEL_VAR)) {
            (Some(helper), Some(model)) => Some(VoiceFiles {
                helper: PathBuf::from(helper),
                model: PathBuf::from(model),
            }),
            _ => None,
        };
        let front_ws = front_ws(&optional)?;
        let front_web = optional(WEB_DIR_VAR).map(PathBuf::from);
        if front_web.is_some() && front_ws.is_none() {
            return Err(ConfigError::WebDirNeedsWs);
        }

        Ok(Self {
            token: BotToken(token),
            control_token,
            chat_id,
            group_rate,
            private_rate,
            flood_scope,
            telegram_status: optional("CCTG_DISABLE_TELEGRAM_STATUS").as_deref() != Some("1"),
            telegram_status_forum_only: optional("CCTG_TELEGRAM_STATUS_FORUM_ONLY").as_deref()
                == Some("1"),
            allowlist,
            state_dir,
            hub_secret,
            shared_secret,
            agent_listen,
            hook_listen,
            api_url,
            tls,
            public,
            proxy: None,
            voice,
            front_ws,
            front_web,
        })
    }
}

/// [`FRONT_WS_LISTEN_VAR`] with either [`FRONT_WS_NAME_VAR`] or both
/// [`FRONT_WS_CERT_VAR`] and [`FRONT_WS_KEY_VAR`].
fn front_ws(optional: &impl Fn(&str) -> Option<String>) -> Result<Option<FrontWs>, ConfigError> {
    let name = optional(FRONT_WS_NAME_VAR);
    let files = (optional(FRONT_WS_CERT_VAR), optional(FRONT_WS_KEY_VAR));
    let Some(listen) = optional(FRONT_WS_LISTEN_VAR) else {
        return match (&name, &files) {
            (None, (None, None)) => Ok(None),
            _ => Err(ConfigError::FrontWsListen),
        };
    };
    let listen = listen
        .parse()
        .map_err(|_| ConfigError::ListenAddr(FRONT_WS_LISTEN_VAR))?;
    let cert = match (name, files) {
        (Some(name), (None, None)) => {
            let http_listen =
                optional(ACME_HTTP_LISTEN_VAR).map_or(Ok(DEFAULT_ACME_HTTP_LISTEN), |value| {
                    value
                        .parse()
                        .map_err(|_| ConfigError::ListenAddr(ACME_HTTP_LISTEN_VAR))
                })?;
            let directory = optional(ACME_DIRECTORY_VAR)
                .unwrap_or_else(|| crate::acme::LETS_ENCRYPT.to_owned());
            if !directory.starts_with("https://") {
                return Err(ConfigError::AcmeDirectory);
            }
            WsCert::Acme(crate::acme::AcmeConfig {
                name: dns_name(&name).ok_or(ConfigError::FrontWsName)?,
                directory,
                http_listen,
            })
        }
        (None, (Some(cert), Some(key))) => WsCert::Files {
            cert: PathBuf::from(cert),
            key: PathBuf::from(key),
        },
        _ => return Err(ConfigError::FrontWsCert),
    };
    Ok(Some(FrontWs { listen, cert }))
}

/// `name` in lower case when it is a DNS name a certificate can be got for:
/// ASCII, at most 253 characters, two labels or more, each 1-63 of
/// `[a-z0-9-]` without `-` at either end; no wildcard.
fn dns_name(name: &str) -> Option<String> {
    let name = name.to_ascii_lowercase();
    let label_ok = |label: &str| {
        (1..=63).contains(&label.len())
            && label
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    };
    (name.len() <= 253 && name.contains('.') && name.split('.').all(label_ok)).then_some(name)
}

/// A proxy variable of the process environment that reqwest (the Bot API
/// client) takes on its own (TASK-035 decision 2: a server that reaches
/// Telegram only through a local proxy). Only whether one is set.
pub fn proxy_in_env() -> bool {
    [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ]
    .iter()
    .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
}

/// [`PROXY_VAR`] of the env file, unless the environment has a proxy.
fn file_proxy(
    file_vars: &HashMap<String, String>,
    env_has_proxy: bool,
) -> Result<Option<ProxyUrl>, ConfigError> {
    if env_has_proxy {
        return Ok(None);
    }
    let Some(url) = file_vars
        .get(PROXY_VAR)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    reqwest::Proxy::https(url).map_err(|_| ConfigError::Proxy)?;
    Ok(Some(ProxyUrl(url.to_owned())))
}

/// `host:port` with a host of letters, digits, `.`, `-`, `_` or an IPv6 in
/// brackets, and a port 1..65535: it goes into a shell command line.
fn public_addr(var: &'static str, value: String) -> Result<String, ConfigError> {
    let bad = || ConfigError::PublicAddr(var);
    let (host, port) = value.rsplit_once(':').ok_or_else(bad)?;
    let host_ok = match host.strip_prefix('[').and_then(|v6| v6.strip_suffix(']')) {
        Some(v6) => v6.parse::<std::net::Ipv6Addr>().is_ok(),
        None => {
            !host.is_empty()
                && host
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
        }
    };
    let port_ok = port.bytes().all(|byte| byte.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|port| port > 0);
    if host_ok && port_ok {
        Ok(value)
    } else {
        Err(bad())
    }
}

/// The hub state directory alone ([`STATE_VAR`], process environment first,
/// then `env_file` or `./.env`), for `cctg hub code`: it needs neither the
/// token nor the other settings.
pub fn state_dir(env_file: Option<&Path>) -> Result<PathBuf, ConfigError> {
    let file_vars = match env_file {
        Some(path) => load_env_file(path)?,
        None if Path::new(".env").is_file() => load_env_file(Path::new(".env"))?,
        None => HashMap::new(),
    };
    let value = std::env::var(STATE_VAR)
        .ok()
        .or_else(|| file_vars.get(STATE_VAR).cloned())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    Ok(PathBuf::from(value.as_deref().unwrap_or(DEFAULT_STATE_DIR)))
}

/// `http://localhost`, `http://127.x.x.x` or `http://[::1]`, any port and path.
fn is_loopback_http(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => authority.split(':').next().unwrap_or_default(),
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn env_file_error(path: &Path, error: dotenvy::Error) -> ConfigError {
    ConfigError::EnvFile {
        path: path.display().to_string(),
        reason: match error {
            dotenvy::Error::LineParse(..) => "a line cannot be parsed, check quotes",
            error if error.not_found() => "file not found",
            _ => "the file cannot be read",
        },
    }
}

fn load_env_file(path: &Path) -> Result<HashMap<String, String>, ConfigError> {
    let iter = dotenvy::from_path_iter(path).map_err(|error| env_file_error(path, error))?;
    iter.map(|entry| entry.map_err(|error| env_file_error(path, error)))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    fn vars<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        }
    }

    const TOKEN: &str = "123:test-secret";

    #[test]
    fn management_requires_a_different_bot_id_and_redacts_credentials() {
        let config = |second: &str| {
            Config::from_vars(vars(&[
                (TOKEN_VAR, TOKEN),
                (CHAT_VAR, "-1001234"),
                (ALLOWLIST_VAR, "11"),
                (CONTROL_TOKEN_VAR, second),
            ]))
        };
        for value in [
            TOKEN,
            "0123:rotated",
            "124:",
            "0:invalid",
            "123",
            "124:secret/file",
        ] {
            let error = config(value).unwrap_err();
            assert_eq!(error, ConfigError::ControlToken);
            assert!(!error.to_string().contains(value));
        }
        let other = config("124:private-desk").unwrap();
        assert_eq!(
            other.control_token.as_ref().unwrap().expose(),
            "124:private-desk"
        );
        assert!(!format!("{other:?}").contains("private-desk"));
        assert!(config("").unwrap().control_token.is_none());
    }

    #[test]
    fn reads_a_complete_config() {
        let config = Config::from_vars(vars(&[
            (TOKEN_VAR, TOKEN),
            (CHAT_VAR, "-1001234"),
            (ALLOWLIST_VAR, " 11, 22 ,"),
        ]))
        .unwrap();
        assert_eq!(config.chat_id, -1001234);
        assert!(config.allowlist.contains(11) && config.allowlist.contains(22));
        assert!(!config.allowlist.contains(33));
        // The first id owns the devices without a recorded owner (TASK-063).
        assert_eq!(config.allowlist.first(), Some(11));
        let repeated: Allowlist = [22, 11, 22].into_iter().collect();
        assert_eq!(repeated.first(), Some(22));
        assert!(repeated.is_team() && repeated.contains(11));
        let one: Allowlist = [11, 11].into_iter().collect();
        assert!(!one.is_team());
    }

    #[test]
    fn private_ceiling_is_independent_of_the_forum() {
        for (setting, expected) in [
            (None, 18),
            (Some("  "), 18),
            (Some("1"), 1),
            (Some(" 19 "), 19),
        ] {
            let mut pairs = vec![
                (TOKEN_VAR, TOKEN),
                (CHAT_VAR, "-1001"),
                (ALLOWLIST_VAR, "1"),
                (GROUP_RATE_VAR, "7"),
            ];
            pairs.extend(setting.map(|value| (PRIVATE_RATE_VAR, value)));
            let config = Config::from_vars(vars(&pairs)).unwrap();
            assert_eq!(config.private_rate, GroupRate::new(expected).unwrap());
            assert_eq!(config.group_rate, GroupRate::new(7).unwrap());
        }
    }

    #[test]
    fn private_request_ceiling_rejects_bad_values_separately() {
        for value in ["0", "20", "-1", "1.5", "not-a-rate"] {
            let error = Config::from_vars(vars(&[
                (TOKEN_VAR, TOKEN),
                (CHAT_VAR, "-1001"),
                (ALLOWLIST_VAR, "1"),
                ("CCTG_PRIVATE_REQUESTS_PER_MINUTE", value),
            ]))
            .unwrap_err();
            assert_eq!(
                error.to_string(),
                "CCTG_PRIVATE_REQUESTS_PER_MINUTE must be an integer from 1 to 19"
            );
        }
    }

    #[test]
    fn telegram_status_can_be_disabled_explicitly() {
        let parse = |value: Option<&str>| {
            let mut pairs = vec![
                (TOKEN_VAR, TOKEN),
                (CHAT_VAR, "-1001"),
                (ALLOWLIST_VAR, "1"),
            ];
            pairs.extend(value.map(|value| ("CCTG_DISABLE_TELEGRAM_STATUS", value)));
            Config::from_vars(vars(&pairs)).unwrap().telegram_status
        };
        assert!(parse(None));
        assert!(parse(Some("0")));
        assert!(!parse(Some("1")));
    }

    #[test]
    fn telegram_status_can_be_restricted_to_forums() {
        let parse = |value: &str| {
            Config::from_vars(vars(&[
                (TOKEN_VAR, TOKEN),
                (CHAT_VAR, "-1001"),
                (ALLOWLIST_VAR, "1"),
                ("CCTG_TELEGRAM_STATUS_FORUM_ONLY", value),
            ]))
            .unwrap()
            .telegram_status_forum_only
        };
        assert!(!parse("0"));
        assert!(parse("1"));
    }

    #[test]
    fn forum_request_ceiling_defaults_and_bounds() {
        let parse = |value: Option<&str>| {
            let mut pairs = vec![
                (TOKEN_VAR, TOKEN),
                (CHAT_VAR, "-1001"),
                (ALLOWLIST_VAR, "1"),
            ];
            pairs.extend(value.map(|v| (GROUP_RATE_VAR, v)));
            Config::from_vars(vars(&pairs)).map(|config| config.group_rate)
        };
        for (value, n) in [
            (None, 18),
            (Some("  "), 18),
            (Some("1"), 1),
            (Some("18"), 18),
            (Some("19"), 19),
        ] {
            assert_eq!(parse(value).unwrap(), GroupRate::new(n).unwrap());
        }
        for value in ["0", "20", "-1", "1.5", "not-a-rate"] {
            assert_eq!(parse(Some(value)).unwrap_err(), ConfigError::GroupRate);
        }
        assert!(
            !parse(Some("not-a-rate"))
                .unwrap_err()
                .to_string()
                .contains("not-a-rate")
        );
    }

    /// TASK-081: members added at run time count in every clone at once;
    /// owners stay owners and first.
    #[test]
    fn members_are_live_and_never_owners() {
        let owners: Allowlist = [11, 22].into_iter().collect();
        let poll = owners.clone();
        let member = PrivateChat::of_user(33);
        owners.set_members([
            member,
            member,
            PrivateChat::of_user(11),
            PrivateChat::of_user(44),
        ]);
        assert!(poll.contains(33) && poll.contains(44) && poll.contains(11));
        assert!(poll.allows(member));
        assert_eq!((poll.owners_len(), poll.members_len()), (2, 2));
        assert!(poll.is_owner(11) && !poll.is_owner(33));
        assert_eq!(poll.first(), Some(11));
        let debug = format!("{poll:?}");
        assert_eq!(debug, "Allowlist(2 owners, 2 members)");
        owners.set_members([]);
        assert!(!poll.contains(33) && poll.contains(22));

        let alone: Allowlist = [11].into_iter().collect();
        assert!(!alone.is_team());
        alone.set_members([member]);
        assert!(alone.is_team(), "one owner and one member are a team");
        assert_eq!(alone.first(), Some(11));
    }

    #[test]
    fn paths_have_defaults_and_overrides() {
        let base = [
            (TOKEN_VAR, TOKEN),
            (CHAT_VAR, "-1001"),
            (ALLOWLIST_VAR, "1"),
        ];
        let config = Config::from_vars(vars(&base)).unwrap();
        assert_eq!(config.state_dir, Path::new(DEFAULT_STATE_DIR));

        let overridden = [base.as_slice(), &[(STATE_VAR, " state ")]].concat();
        let config = Config::from_vars(vars(&overridden)).unwrap();
        assert_eq!(config.state_dir, Path::new("state"));
    }

    #[test]
    fn api_url_defaults_to_telegram_and_must_be_http() {
        let base = [
            (TOKEN_VAR, TOKEN),
            (CHAT_VAR, "-1001"),
            (ALLOWLIST_VAR, "1"),
        ];
        let config = Config::from_vars(vars(&base)).unwrap();
        assert_eq!(config.api_url, crate::hub::api::TELEGRAM_API);
        let fake = [base.as_slice(), &[(API_URL_VAR, " http://127.0.0.1:9 ")]].concat();
        let config = Config::from_vars(vars(&fake)).unwrap();
        assert_eq!(config.api_url, "http://127.0.0.1:9");
        for bad in [
            "127.0.0.1:9",
            "http://api.example.org",
            "http://10.0.0.1:8081",
            "http://127.0.0.1.example.org",
            "http://user@example.org",
        ] {
            let bad = [base.as_slice(), &[(API_URL_VAR, bad)]].concat();
            assert_eq!(
                Config::from_vars(vars(&bad)).unwrap_err(),
                ConfigError::ApiUrl
            );
        }
        for good in [
            "https://api.example.org",
            "http://localhost:8081/",
            "http://[::1]:8081",
            "http://127.0.0.2",
        ] {
            let good = [base.as_slice(), &[(API_URL_VAR, good)]].concat();
            assert!(Config::from_vars(vars(&good)).is_ok(), "{good:?}");
        }
    }

    #[test]
    fn chat_id_must_use_the_bot_api_form() {
        for chat in ["-4401", "4401", "-100", "-100abc", "abc"] {
            let result = Config::from_vars(vars(&[
                (TOKEN_VAR, TOKEN),
                (CHAT_VAR, chat),
                (ALLOWLIST_VAR, "1"),
            ]));
            assert_eq!(result.unwrap_err(), ConfigError::ChatId, "{chat}");
        }
    }

    #[test]
    fn missing_and_bad_values_are_named_but_not_echoed() {
        let missing = Config::from_vars(vars(&[])).unwrap_err();
        assert_eq!(missing, ConfigError::Missing(TOKEN_VAR));

        let bad_token = Config::from_vars(vars(&[(TOKEN_VAR, "no-colon-secret")])).unwrap_err();
        assert!(!bad_token.to_string().contains("no-colon-secret"));

        let bad_entry = Config::from_vars(vars(&[
            (TOKEN_VAR, TOKEN),
            (CHAT_VAR, "-1001"),
            (ALLOWLIST_VAR, "5,x77"),
        ]))
        .unwrap_err();
        assert_eq!(bad_entry, ConfigError::AllowlistEntry(2));
        assert!(!bad_entry.to_string().contains("x77"));

        let empty = Config::from_vars(vars(&[
            (TOKEN_VAR, TOKEN),
            (CHAT_VAR, "-1001"),
            (ALLOWLIST_VAR, " , "),
        ]))
        .unwrap_err();
        assert_eq!(empty, ConfigError::AllowlistEmpty);
    }

    #[test]
    fn missing_env_file_is_named() {
        let path = Path::new("no-such-dir-cctg").join("missing.env");
        let error = Config::load(Some(&path)).unwrap_err();
        assert_eq!(
            error,
            ConfigError::EnvFile {
                path: path.display().to_string(),
                reason: "file not found",
            }
        );
    }

    #[test]
    fn env_file_token_does_not_enter_process_environment() {
        const PROCESS_TOKEN: &str = "456:process-value";
        let path = std::env::temp_dir().join(format!(
            "cctg-config-no-env-leak-{}.env",
            std::process::id()
        ));
        std::fs::write(
            &path,
            format!("{TOKEN_VAR}={TOKEN}\n{CHAT_VAR}=-1001\n{ALLOWLIST_VAR}=1\n"),
        )
        .expect("write synthetic env file");

        let test_exe = std::env::current_exe().expect("current test executable");
        let child = || {
            let mut command = Command::new(&test_exe);
            command
                .arg("--exact")
                .arg("hub::config::tests::env_file_token_does_not_enter_process_environment_child")
                .arg("--ignored")
                .env("CCTG_TEST_ENV_FILE", &path)
                .env_remove(CHAT_VAR)
                .env_remove(ALLOWLIST_VAR);
            command
        };

        let output = child()
            .env_remove(TOKEN_VAR)
            .output()
            .expect("run isolated config test");
        let precedence_output = child()
            .env(TOKEN_VAR, PROCESS_TOKEN)
            .env("CCTG_TEST_PROCESS_TOKEN", PROCESS_TOKEN)
            .output()
            .expect("run isolated precedence test");
        std::fs::remove_file(&path).expect("remove synthetic env file");

        assert!(
            output.status.success(),
            "isolated config test failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            precedence_output.status.success(),
            "isolated precedence test failed: {}",
            String::from_utf8_lossy(&precedence_output.stderr)
        );
    }

    #[test]
    #[ignore = "run by env_file_token_does_not_enter_process_environment in an isolated process"]
    fn env_file_token_does_not_enter_process_environment_child() {
        let path = std::env::var_os("CCTG_TEST_ENV_FILE").expect("test env file path");
        let process_token = std::env::var("CCTG_TEST_PROCESS_TOKEN").ok();
        if process_token.is_none() {
            assert!(std::env::var(TOKEN_VAR).is_err());
        }
        let config = Config::load(Some(Path::new(&path))).expect("load synthetic env file");
        if let Some(process_token) = process_token {
            assert!(config.token.expose() == process_token);
            assert!(std::env::var(TOKEN_VAR).is_ok_and(|value| value == process_token));
        } else {
            assert!(config.token.expose() == TOKEN);
            assert!(std::env::var(TOKEN_VAR).is_err());
        }
    }

    #[test]
    fn debug_hides_token_user_ids_and_hub_secret() {
        let config = Config::from_vars(vars(&[
            (TOKEN_VAR, TOKEN),
            (CHAT_VAR, "-1001"),
            (ALLOWLIST_VAR, "987654"),
            (SECRET_VAR, HUB_SECRET),
        ]))
        .unwrap();
        assert!(config.hub_secret.is_some());
        let debug = format!("{config:?}");
        assert!(!debug.contains("test-secret"));
        assert!(!debug.contains("987654"));
        assert!(!debug.contains(HUB_SECRET));
    }

    const HUB_SECRET: &str = "hub-secret-marker-0123456789";

    #[test]
    fn listeners_default_to_loopback() {
        let config = Config::from_vars(vars(&[
            (TOKEN_VAR, TOKEN),
            (CHAT_VAR, "-1001"),
            (ALLOWLIST_VAR, "1"),
        ]))
        .unwrap();
        assert!(config.hub_secret.is_none());
        assert_eq!(config.agent_listen, DEFAULT_AGENT_LISTEN);
        assert_eq!(config.hook_listen, DEFAULT_HOOK_LISTEN);
        assert!(config.agent_listen.ip().is_loopback());
        assert!(config.hook_listen.ip().is_loopback());
        assert_ne!(config.agent_listen.port(), config.hook_listen.port());
    }

    #[test]
    fn non_loopback_listeners_need_an_explicit_address() {
        let config = Config::from_vars(vars(&[
            (TOKEN_VAR, TOKEN),
            (CHAT_VAR, "-1001"),
            (ALLOWLIST_VAR, "1"),
            (AGENT_LISTEN_VAR, " 100.64.0.7:5000 "),
            (HOOK_LISTEN_VAR, "[::]:5001"),
        ]))
        .unwrap();
        assert_eq!(config.agent_listen, "100.64.0.7:5000".parse().unwrap());
        assert!(!config.agent_listen.ip().is_loopback());
        assert_eq!(config.hook_listen, "[::]:5001".parse().unwrap());

        for bad in ["localhost:5000", "0.0.0.0", "5000", "10.0.0.1:99999"] {
            let error = Config::from_vars(vars(&[
                (TOKEN_VAR, TOKEN),
                (CHAT_VAR, "-1001"),
                (ALLOWLIST_VAR, "1"),
                (AGENT_LISTEN_VAR, bad),
            ]))
            .unwrap_err();
            assert_eq!(error, ConfigError::ListenAddr(AGENT_LISTEN_VAR), "{bad}");
        }
    }

    /// TASK-101: the frontend WebSocket listener is off unless asked for,
    /// and then has exactly one source of its certificate.
    #[test]
    fn the_frontend_websocket_needs_a_listener_and_one_certificate() {
        let base = [
            (TOKEN_VAR, TOKEN),
            (CHAT_VAR, "-1001"),
            (ALLOWLIST_VAR, "1"),
        ];
        fn front_ws_of(
            base: &[(&str, &str)],
            extra: &[(&str, &str)],
        ) -> Result<Option<FrontWs>, ConfigError> {
            let all = [base, extra].concat();
            Config::from_vars(vars(&all)).map(|config| config.front_ws)
        }
        let web = (WEB_DIR_VAR, "web-out");
        assert_eq!(
            Config::from_vars(vars(&[base.as_slice(), &[web]].concat())).unwrap_err(),
            ConfigError::WebDirNeedsWs
        );
        let with = |extra: &[(&str, &str)]| front_ws_of(&base, extra);
        assert_eq!(with(&[]), Ok(None));
        // ACME settings alone change nothing.
        assert_eq!(with(&[(ACME_HTTP_LISTEN_VAR, "0.0.0.0:8080")]), Ok(None));

        let listen = (FRONT_WS_LISTEN_VAR, " 0.0.0.0:8443 ");
        let acme = with(&[listen, (FRONT_WS_NAME_VAR, "203-0-113-10.SSLIP.io")]);
        assert_eq!(
            acme,
            Ok(Some(FrontWs {
                listen: "0.0.0.0:8443".parse().unwrap(),
                cert: WsCert::Acme(crate::acme::AcmeConfig {
                    name: "203-0-113-10.sslip.io".into(),
                    directory: crate::acme::LETS_ENCRYPT.into(),
                    http_listen: DEFAULT_ACME_HTTP_LISTEN,
                }),
            }))
        );
        let staging = "https://acme-staging-v02.api.letsencrypt.org/directory";
        let Ok(Some(FrontWs {
            cert: WsCert::Acme(acme),
            ..
        })) = with(&[
            listen,
            (FRONT_WS_NAME_VAR, "a.example"),
            (ACME_HTTP_LISTEN_VAR, "127.0.0.1:8080"),
            (ACME_DIRECTORY_VAR, staging),
        ])
        else {
            panic!("an ACME listener");
        };
        assert_eq!(acme.http_listen, "127.0.0.1:8080".parse().unwrap());
        assert_eq!(acme.directory, staging);

        let files = with(&[
            listen,
            (FRONT_WS_CERT_VAR, "/tls/ws.pem"),
            (FRONT_WS_KEY_VAR, "/tls/ws.key"),
        ]);
        assert_eq!(
            files.unwrap().unwrap().cert,
            WsCert::Files {
                cert: PathBuf::from("/tls/ws.pem"),
                key: PathBuf::from("/tls/ws.key"),
            }
        );

        for alone in [
            (FRONT_WS_NAME_VAR, "a.example"),
            (FRONT_WS_CERT_VAR, "/c"),
            (FRONT_WS_KEY_VAR, "/k"),
        ] {
            assert_eq!(with(&[alone]), Err(ConfigError::FrontWsListen));
        }
        for bad in ["localhost:8443", "8443", "0.0.0.0"] {
            assert_eq!(
                with(&[(FRONT_WS_LISTEN_VAR, bad), (FRONT_WS_NAME_VAR, "a.example")]),
                Err(ConfigError::ListenAddr(FRONT_WS_LISTEN_VAR))
            );
        }
        for certs in [
            &[][..],
            &[(FRONT_WS_CERT_VAR, "/c")],
            &[(FRONT_WS_KEY_VAR, "/k")],
            &[
                (FRONT_WS_NAME_VAR, "a.example"),
                (FRONT_WS_CERT_VAR, "/c"),
                (FRONT_WS_KEY_VAR, "/k"),
            ],
        ] {
            assert_eq!(
                with(&[[listen].as_slice(), certs].concat()),
                Err(ConfigError::FrontWsCert),
                "{certs:?}"
            );
        }
        let long_label = format!("{}.io", "a".repeat(64));
        let long_name = format!("{}.io", "a.".repeat(126));
        for bad in [
            "localhost",
            "*.sslip.io",
            "-a.sslip.io",
            "a-.sslip.io",
            "a..io",
            "a_b.io",
            "ä.io",
            "a.io.",
            long_label.as_str(),
            long_name.as_str(),
        ] {
            assert_eq!(
                with(&[listen, (FRONT_WS_NAME_VAR, bad)]),
                Err(ConfigError::FrontWsName),
                "{bad}"
            );
        }
        assert_eq!(
            with(&[
                listen,
                (FRONT_WS_NAME_VAR, "a.example"),
                (ACME_HTTP_LISTEN_VAR, "80"),
            ]),
            Err(ConfigError::ListenAddr(ACME_HTTP_LISTEN_VAR))
        );
        assert_eq!(
            with(&[
                listen,
                (FRONT_WS_NAME_VAR, "a.example"),
                (ACME_DIRECTORY_VAR, "http://acme.example/directory"),
            ]),
            Err(ConfigError::AcmeDirectory)
        );
    }

    #[test]
    fn tls_needs_both_files_or_none() {
        let base = [
            (TOKEN_VAR, TOKEN),
            (CHAT_VAR, "-1001"),
            (ALLOWLIST_VAR, "1"),
        ];
        assert_eq!(Config::from_vars(vars(&base)).unwrap().tls, None);
        let both = [
            base.as_slice(),
            &[(CERT_VAR, " /tls/cert.pem "), (KEY_VAR, "/tls/key.pem")],
        ]
        .concat();
        assert_eq!(
            Config::from_vars(vars(&both)).unwrap().tls,
            Some(TlsFiles {
                cert: PathBuf::from("/tls/cert.pem"),
                key: PathBuf::from("/tls/key.pem"),
            })
        );
        for one in [(CERT_VAR, "/tls/cert.pem"), (KEY_VAR, "/tls/key.pem")] {
            let half = [base.as_slice(), &[one]].concat();
            assert_eq!(
                Config::from_vars(vars(&half)).unwrap_err(),
                ConfigError::TlsPair
            );
        }
    }

    /// TASK-085: recognition only with both the helper and the model.
    #[test]
    fn voice_recognition_needs_the_helper_and_the_model() {
        let base = [
            (TOKEN_VAR, TOKEN),
            (CHAT_VAR, "-1001"),
            (ALLOWLIST_VAR, "1"),
        ];
        assert_eq!(Config::from_vars(vars(&base)).unwrap().voice, None);
        let both = [
            base.as_slice(),
            &[
                (VOICE_HELPER_VAR, " /usr/local/bin/cctg-voice "),
                (VOICE_MODEL_VAR, "/usr/local/share/cctg/voice-ru"),
            ],
        ]
        .concat();
        assert_eq!(
            Config::from_vars(vars(&both)).unwrap().voice,
            Some(VoiceFiles {
                helper: PathBuf::from("/usr/local/bin/cctg-voice"),
                model: PathBuf::from("/usr/local/share/cctg/voice-ru"),
            })
        );
        for one in [
            [(VOICE_HELPER_VAR, "/bin/cctg-voice"), (VOICE_MODEL_VAR, "")],
            [(VOICE_HELPER_VAR, "  "), (VOICE_MODEL_VAR, "/model")],
        ] {
            let half = [base.as_slice(), &one].concat();
            assert_eq!(Config::from_vars(vars(&half)).unwrap().voice, None);
        }
        let helper_only = [base.as_slice(), &[(VOICE_HELPER_VAR, "/bin/cctg-voice")]].concat();
        assert_eq!(Config::from_vars(vars(&helper_only)).unwrap().voice, None);
        // Present: the helper a file, the model a folder.
        let exe = std::env::current_exe().unwrap();
        let folder = exe.parent().unwrap().to_owned();
        let files = |helper: &Path, model: &Path| VoiceFiles {
            helper: helper.to_owned(),
            model: model.to_owned(),
        };
        assert!(files(&exe, &folder).present());
        assert!(!files(&folder, &folder).present());
        assert!(!files(&exe, &exe).present());
        assert!(!files(&exe, &folder.join("no-such-model-085")).present());
    }

    #[test]
    fn the_env_file_proxy_is_used_only_without_one_in_the_environment() {
        let file = |value: &str| HashMap::from([(PROXY_VAR.to_owned(), value.to_owned())]);
        let proxy = file_proxy(&file(" http://u:p@127.0.0.1:3128 "), false)
            .unwrap()
            .unwrap();
        assert_eq!(proxy.expose(), "http://u:p@127.0.0.1:3128");
        assert!(!format!("{proxy:?}").contains("u:p"));
        assert!(
            file_proxy(&file("http://u:p@127.0.0.1:3128"), true)
                .unwrap()
                .is_none()
        );
        assert!(file_proxy(&file("  "), false).unwrap().is_none());
        assert!(file_proxy(&HashMap::new(), false).unwrap().is_none());
        let error = file_proxy(&file("not a url"), false).unwrap_err();
        assert_eq!(error, ConfigError::Proxy);
        assert!(!error.to_string().contains("not a url"));
    }

    #[test]
    fn public_addresses_go_together_and_are_shell_safe() {
        let base = [
            (TOKEN_VAR, TOKEN),
            (CHAT_VAR, "-1001"),
            (ALLOWLIST_VAR, "1"),
        ];
        assert_eq!(Config::from_vars(vars(&base)).unwrap().public, None);
        let both = [
            base.as_slice(),
            &[
                (PUBLIC_AGENT_VAR, " hub.example.org:52191 "),
                (PUBLIC_HOOK_VAR, "[2001:db8::1]:52192"),
            ],
        ]
        .concat();
        assert_eq!(
            Config::from_vars(vars(&both)).unwrap().public,
            Some(PublicAddrs {
                agent: "hub.example.org:52191".into(),
                hook: "[2001:db8::1]:52192".into(),
            })
        );
        for one in [(PUBLIC_AGENT_VAR, "a:1"), (PUBLIC_HOOK_VAR, "a:1")] {
            let half = [base.as_slice(), &[one]].concat();
            assert_eq!(
                Config::from_vars(vars(&half)).unwrap_err(),
                ConfigError::PublicPair
            );
        }
        for bad in [
            "hub.example.org",
            "hub;rm -rf ~:1",
            "hub$(x):1",
            ":47291",
            "hub:0",
            "hub:70000",
            "hub:+1",
            "[nope]:1",
        ] {
            let pairs = [
                base.as_slice(),
                &[(PUBLIC_AGENT_VAR, bad), (PUBLIC_HOOK_VAR, "a:1")],
            ]
            .concat();
            let error = Config::from_vars(vars(&pairs)).unwrap_err();
            assert_eq!(error, ConfigError::PublicAddr(PUBLIC_AGENT_VAR), "{bad}");
        }
    }

    #[test]
    fn the_shared_secret_is_on_unless_turned_off() {
        let base = [
            (TOKEN_VAR, "123:abc"),
            (CHAT_VAR, "-1001"),
            (ALLOWLIST_VAR, "1"),
        ];
        let with = |extra: &[(&'static str, &'static str)]| {
            let pairs: Vec<_> = base.iter().chain(extra).copied().collect();
            Config::from_vars(vars(&pairs))
        };
        assert!(with(&[]).unwrap().shared_secret);
        assert!(with(&[(SHARED_VAR, " On ")]).unwrap().shared_secret);
        assert!(!with(&[(SHARED_VAR, "OFF")]).unwrap().shared_secret);
        let error = with(&[(SHARED_VAR, "maybe-secret-value")]).unwrap_err();
        assert_eq!(error, ConfigError::Shared);
        assert!(!error.to_string().contains("maybe-secret-value"));
    }

    #[test]
    fn a_bad_hub_secret_is_named_but_not_echoed() {
        for (value, reason) in [
            ("short-sec", SecretError::TooShort),
            ("with space inside the secret", SecretError::Charset),
        ] {
            let error = Config::from_vars(vars(&[
                (TOKEN_VAR, TOKEN),
                (CHAT_VAR, "-1001"),
                (ALLOWLIST_VAR, "1"),
                (SECRET_VAR, value),
            ]))
            .unwrap_err();
            assert_eq!(error, ConfigError::Secret(reason));
            assert!(error.to_string().contains(SECRET_VAR));
            assert!(!error.to_string().contains(value));
        }
    }

    #[test]
    fn physical_scope_rejects_unknown_policy() {
        for (value, expected) in [
            (None, FloodScope::Auto),
            (Some("auto"), FloodScope::Auto),
            (Some("bot"), FloodScope::Bot),
        ] {
            let config = Config::from_vars(|name| match name {
                TOKEN_VAR => Some(TOKEN.into()),
                CHAT_VAR => Some("-1001".into()),
                ALLOWLIST_VAR => Some("1".into()),
                FLOOD_SCOPE_VAR => value.map(str::to_owned),
                _ => None,
            })
            .unwrap();
            assert_eq!(config.flood_scope, expected);
        }
        assert!(
            Config::from_vars(vars(&[
                (TOKEN_VAR, TOKEN),
                (CHAT_VAR, "-1001"),
                (ALLOWLIST_VAR, "1"),
                ("CCTG_TELEGRAM_429_SCOPE", "group")
            ]))
            .is_err()
        );
    }
}
