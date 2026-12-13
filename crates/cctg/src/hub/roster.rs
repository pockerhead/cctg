//! `/devices` in General and its «Отозвать» buttons (TASK-045), and `/join`
//! in General (TASK-046): a fresh one-time code inside a ready client
//! install line.
//!
//! One worker, like the transcript commands: `/devices` sends the list of
//! enrolled devices with one button per device; a press asks once more
//! («Да, отозвать» / «Отмена») on the same message, and the confirmation
//! revokes the device at once ([`Devices::revoke`]) and edits the message
//! back into the list. Only allowlisted users get here (the poll drops the
//! rest), and only owners (`CCTG_ALLOWED_USER_IDS`) are served: a member
//! added from the menu (TASK-081) is told so. Logs carry device ids, never
//! names, codes or secrets.
//!
//! `/join` answers with `curl .../<release>/install.sh | sh -s -- <hub
//! address> [--pin <sha256>] --join <code>`; the address and pin say how
//! devices reach the hub ([`JoinInfo`]), no secret is in it. The message
//! stays in the group's history, so it is edited to say the code was used
//! (device name and id) or, after [`CODE_TTL`], expired. A hub restart
//! loses those edits (its codes expire all the same). The user who asked
//! for the code owns the device it enrolls (TASK-063): its sessions show
//! in that user's private chat too.
//!
//! `/join client` (or `/join frontend`, TASK-097) is an owner's only and
//! only in their private chat: a frontend code bound to them, inside a
//! `cctg://join?...` link ([`JoinInfo::frontend_link`]) plus a photo with
//! the link's QR code. The client trades the code like a device
//! (`POST /v1/join` with `role: "frontend"`) and is that owner's at once;
//! the used or expired edit goes to the text, the photo is deleted.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::SystemTime;

use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::{info, warn};

use super::answers::pool::{Lane, Ticket};
use super::api::Document;
use super::chat::{Chat, MessageKey, PrivateChat};
use super::config::{Allowlist, PublicAddrs};
use super::devices::{
    CODE_TTL, Devices, Listed, MAX_CODES, MAX_FRONTENDS_PER_OWNER, MintError, SharedState, code_key,
};
use super::handoff::{Handoff, Inbox, weight};
use super::people;
use super::qr;
use super::scheduler::Fence;
use super::scheduler::{Op, Outbox, Outcome, Priority};
use super::updates::{CallbackInput, Inbound};
use crate::tls::CertPin;
use crate::wire::Role;

const PREFIX: &str = "dev";
const ASK: &str = "r";
const YES: &str = "y";
const NO: &str = "n";

/// What the worker takes.
#[derive(Debug)]
pub enum Input {
    Command(Inbound),
    Press(CallbackInput),
    /// «➕ Добавить устройство» of an owner's menu (TASK-074): a `/join`
    /// answered into their private chat.
    Join(PrivateChat),
    /// «🖥 Подключить клиент» of an owner's menu (TASK-097): `/join client`
    /// answered into their private chat; `name` is theirs as Telegram
    /// shows it.
    JoinFrontend {
        owner: PrivateChat,
        name: Option<String>,
    },
}

/// Where the install script of a release is: `<RAW_BASE>/<tag>/install.sh`.
pub const RAW_BASE: &str = "https://raw.githubusercontent.com/pockerhead/cctg";
/// The ports install.sh takes for `--hub-host`.
const AGENT_PORT: u16 = 47291;
const HOOK_PORT: u16 = 47292;
/// What the `/join` message says once its code expired.
pub const EXPIRED: &str = "Код из этого сообщения истёк. Новый: /join.";
/// The answer to a member's `/join`, `/devices` or press (TASK-081).
pub const OWNERS_ONLY: &str = "Подключать и отзывать устройства может только владелец.";

/// The answer to `/join client` outside the owner's private chat.
pub const FRONTEND_PRIVATE_ONLY: &str =
    "Ссылка для клиента выдаётся только в личном чате с ботом: клиент будет привязан к вам.";
/// What the `/join client` message says once its code expired.
pub const EXPIRED_FRONTEND: &str = "Код клиента из этого сообщения истёк. Новый: /join client.";
/// The caption of the QR photo under the `/join client` message.
const QR_CAPTION: &str =
    "QR-код ссылки выше: отсканируйте его в клиенте. Код одноразовый, 10 минут.";

/// What the `/join client` message says once a client took its code.
fn used_frontend_text(id: &str, name: &str) -> String {
    format!(
        "Код использован: подключён клиент «{name}» ({id}). Отозвать: «💻 Устройства» в меню или /devices."
    )
}

/// The answer to `/join client` of an owner with all their clients.
fn owner_full_text() -> String {
    format!(
        "У вас уже {MAX_FRONTENDS_PER_OWNER} клиентов: отзовите один в «💻 Устройства» или /devices."
    )
}

/// What the `/join` message says once a device took its code.
fn used_text(id: &str, name: &str) -> String {
    format!(
        "Код из этого сообщения использован: подключено устройство «{name}» ({id}). Новый код: /join."
    )
}

/// The command of a General text: `devices` or `join` (`/name`,
/// optionally `@bot`, any case).
fn command_name(input: &Inbound) -> Option<&'static str> {
    if input.thread_id.is_some() {
        return None;
    }
    let name = input
        .text
        .as_deref()
        .and_then(|text| text.split_whitespace().next())
        .and_then(|word| word.strip_prefix('/'))
        .map(|head| head.split_once('@').map_or(head, |(name, _)| name))?;
    ["devices", "join"]
        .into_iter()
        .find(|known| name.eq_ignore_ascii_case(known))
}

/// `/join client` or `/join frontend` (any case): a frontend code, not a
/// device's.
fn wants_frontend(input: &Inbound) -> bool {
    input
        .text
        .as_deref()
        .and_then(|text| text.split_whitespace().nth(1))
        .is_some_and(|word| {
            word.eq_ignore_ascii_case("client") || word.eq_ignore_ascii_case("frontend")
        })
}

/// `/devices` or `/join` (optionally `@bot`) in General. The same text in a
/// topic is a message for its session, like every other slash text there
/// (TASK-021).
pub fn is_command(input: &Inbound) -> bool {
    command_name(input).is_some()
}

/// What `/join` puts in the install line besides the code.
#[derive(Debug, Clone)]
pub struct JoinInfo {
    /// The release of this hub's build: the install script of that tag
    /// installs the same build. `None`: a local build (`main` then).
    pub release: Option<String>,
    /// How other devices reach the hub ([`super::config::PUBLIC_AGENT_VAR`]).
    pub public: Option<PublicAddrs>,
    /// The listeners as the hub's own machine reaches them.
    pub agent_listen: SocketAddr,
    pub hook_listen: SocketAddr,
    /// The certificate's sha256 when the listeners speak TLS.
    pub pin: Option<CertPin>,
    /// `wss://name:port/v1/front` of the frontend WebSocket listener
    /// (TASK-101) when it has a public name; the browser client dials it.
    pub ws: Option<String>,
}

impl JoinInfo {
    /// A line for other machines needs their address and TLS: a device
    /// talks to another machine only with a pin.
    fn for_other_machines(&self) -> bool {
        self.public.is_some() && self.pin.is_some()
    }

    /// The agent and hook addresses a new device or client dials.
    fn addrs(&self) -> (String, String) {
        match &self.public {
            Some(public) if self.for_other_machines() => {
                (public.agent.clone(), public.hook.clone())
            }
            _ => (local_addr(self.agent_listen), local_addr(self.hook_listen)),
        }
    }

    /// The certificate's sha256 as lowercase hex without colons.
    fn pin_hex(&self) -> Option<String> {
        self.pin
            .as_ref()
            .map(|pin| pin.to_string().replace(':', "").to_ascii_lowercase())
    }

    /// The install line with `code`.
    pub fn line(&self, code: &str) -> String {
        let tag = self.release.as_deref().unwrap_or("main");
        let (agent, hook) = self.addrs();
        let mut args = hub_args(&agent, &hook);
        if let Some(hex) = self.pin_hex() {
            args.push_str(&format!(" --pin {hex}"));
        }
        format!("curl -fsSL {RAW_BASE}/{tag}/install.sh | sh -s -- {args} --join {code}")
    }

    /// The link of a frontend code (TASK-097):
    /// `cctg://join?v=1&agent=..&hook=..[&pin=..][&ws=..]&code=..`. For TCP:
    /// the code is traded on the hook listener, the client's link will be on
    /// the agent one.
    pub fn frontend_link(&self, code: &str) -> String {
        let (agent, hook) = self.addrs();
        let mut link = format!("cctg://join?v=1&agent={}&hook={}", pct(&agent), pct(&hook));
        if let Some(hex) = self.pin_hex() {
            link.push_str(&format!("&pin={hex}"));
        }
        if let Some(ws) = &self.ws {
            link.push_str(&format!("&ws={}", pct(ws)));
        }
        link.push_str(&format!("&code={}", pct(code)));
        link
    }
}

/// `value` percent-encoded for a query: RFC 3986 unreserved bytes as they
/// are, any other one `%XX`.
fn pct(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// A listener as the hub's machine reaches it: a wildcard or loopback
/// address is 127.0.0.1, or [::1] for IPv6 (on Windows `[::]` takes IPv6
/// only).
fn local_addr(listen: SocketAddr) -> String {
    let ip = match listen.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() || ip.is_loopback() => {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        }
        IpAddr::V6(ip) if ip.is_unspecified() || ip.is_loopback() => {
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        }
        ip => ip,
    };
    SocketAddr::new(ip, listen.port()).to_string()
}

/// A shell word: an [IPv6] address is quoted, it is a glob pattern
/// otherwise (zsh fails on it). The values are checked shell-safe
/// (config::public_addr), so single quotes suffice.
fn word(value: &str) -> String {
    if value.contains('[') {
        format!("'{value}'")
    } else {
        value.to_owned()
    }
}

/// `--hub-host H` when both are on one host at the usual ports, else both
/// addresses.
fn hub_args(agent: &str, hook: &str) -> String {
    let split = |addr: &str| {
        addr.rsplit_once(':')
            .map(|(host, port)| (host.to_owned(), port.parse::<u16>().ok()))
    };
    match (split(agent), split(hook)) {
        (Some((a, Some(AGENT_PORT))), Some((h, Some(HOOK_PORT)))) if a == h => {
            format!("--hub-host {}", word(&a))
        }
        _ => format!("--agent-addr {} --hook-addr {}", word(agent), word(hook)),
    }
}

/// The `/join` answer: plain text and its HTML (the line in a code block,
/// one tap copies it).
fn join_message(info: &JoinInfo, code: &str) -> (String, String) {
    let line = info.line(code);
    let minutes = CODE_TTL.as_secs() / 60;
    let before = if info.for_other_machines() {
        format!(
            "Установка cctg на новую машину: выполните строку на ней (Linux, macOS; Windows в Git Bash). Код в строке одноразовый и действует {minutes} минут; это сообщение видят все участники группы."
        )
    } else {
        format!(
            "Этот hub пускает устройства только со своей машины: у него нет адреса для других машин или TLS. Строка для машины hub (код одноразовый, {minutes} минут):"
        )
    };
    let mut after = Vec::new();
    if !info.for_other_machines() {
        after.push("Для других машин нужен hub с TLS и адресом: install.sh --hub --local --public-host ХОСТ или hub на сервере (install.sh --hub).");
    }
    if info.release.is_none() {
        after.push("Hub собран не из релиза: скрипт с main ставит последний релиз, сборка клиента будет другой.");
    }
    let mut text = format!(
        "{before}

{line}"
    );
    let mut html = format!(
        "{}

<pre>{}</pre>",
        transcript::escape_html(&before),
        transcript::escape_html(&line)
    );
    for note in after {
        text.push_str(&format!(
            "

{note}"
        ));
        html.push_str(&format!(
            "

{}",
            transcript::escape_html(note)
        ));
    }
    (text, html)
}

/// The `/join client` answer: plain text and its HTML (the link in a code
/// block, one tap copies it).
fn frontend_message(info: &JoinInfo, code: &str) -> (String, String) {
    let link = info.frontend_link(code);
    let minutes = CODE_TTL.as_secs() / 60;
    let before = format!(
        "Подключение десктоп-клиента cctg: вставьте ссылку в клиент или отсканируйте QR-код ниже. Код в ней одноразовый и действует {minutes} минут; клиент будет вашим."
    );
    let mut text = format!("{before}\n\n{link}");
    let mut html = format!(
        "{}\n\n<pre>{}</pre>",
        transcript::escape_html(&before),
        transcript::escape_html(&link)
    );
    if !info.for_other_machines() {
        let note = "Этот hub пускает клиентов только со своей машины: у него нет адреса для других машин или TLS.";
        text.push_str(&format!("\n\n{note}"));
        html.push_str(&format!("\n\n{}", transcript::escape_html(note)));
    }
    (text, html)
}

/// A button of this worker.
pub fn is_callback(input: &CallbackInput) -> bool {
    input.data.as_deref().and_then(parse_callback).is_some()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Press {
    Ask(String),
    Yes(String),
    No,
}

fn parse_callback(data: &str) -> Option<Press> {
    let mut parts = data.split(':');
    if parts.next()? != PREFIX {
        return None;
    }
    let press = match (parts.next()?, parts.next()) {
        (ASK, Some(id)) if is_id(id) => Press::Ask(id.to_owned()),
        (YES, Some(id)) if is_id(id) => Press::Yes(id.to_owned()),
        (NO, None) => return Some(Press::No),
        _ => return None,
    };
    parts.next().is_none().then_some(press)
}

fn is_id(id: &str) -> bool {
    id.len() == 8 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Record ownership at mint, not after Telegram replies: use can race even
/// the first HTTP acknowledgement. Only the roster worker mutates this map.
struct Waiting {
    owner: PrivateChat,
    frontend: bool,
    until: Instant,
    ticket: Ticket,
    fence: Fence,
    delivered: Option<Option<Post>>,
    closed: Option<String>,
}

struct Post {
    message: MessageKey,
    photo: Option<MessageKey>,
}

enum Report {
    Done,
    Link(String, Option<Post>),
}

struct Worker {
    outbox: Outbox,
    devices: Devices,
    join: JoinInfo,
    bot: Option<String>,
    allowlist: Allowlist,
    waiting: HashMap<String, Waiting>,
    deliveries: Handoff<Report>,
}

pub async fn serve(
    inputs: mpsc::UnboundedReceiver<Input>,
    outbox: Outbox,
    devices: Devices,
    join: JoinInfo,
    bot_username: Option<String>,
    allowlist: Allowlist,
) {
    serve_queued(
        Inbox::Legacy(inputs),
        outbox,
        devices,
        join,
        bot_username,
        allowlist,
    )
    .await;
}

pub(super) async fn serve_queued(
    mut inputs: Inbox<Input>,
    outbox: Outbox,
    devices: Devices,
    join: JoinInfo,
    bot: Option<String>,
    allowlist: Allowlist,
) {
    let mut spent = devices.spent();
    let mut worker = Worker {
        outbox,
        devices,
        join,
        bot,
        allowlist,
        waiting: HashMap::new(),
        deliveries: Handoff::new(),
    };
    let mut open = true;
    let mut spent_open = true;
    while open || !worker.waiting.is_empty() || !worker.deliveries.idle() {
        let next = worker
            .waiting
            .values()
            .filter(|w| w.closed.is_none())
            .map(|w| w.until)
            .min();
        tokio::select! {
            item = inputs.recv(&worker.outbox.pool), if open => match item {
                Some((input,ticket)) => worker.prepare(input,ticket).await,
                None => open = false,
            },
            result = worker.deliveries.next(), if !worker.deliveries.idle() => {
                if let Report::Link(key,post) = result && let Some(w) = worker.waiting.get_mut(&key) {
                    w.delivered = Some(post);
                    worker.settle(&key);
                }
            }
            used = spent.recv(), if spent_open => match used {
                Ok(used) => {
                    if let Some(w) = worker.waiting.get_mut(&used.key) && w.closed.is_none() {
                        info!(device_id = used.id, "join message marked used");
                        w.closed = Some(if used.role == Role::Frontend {
                            used_frontend_text(&used.id,&used.name)
                        } else {
                            own(&worker.devices,&used.id,w.owner).await;
                            used_text(&used.id,&used.name)
                        });
                        worker.settle(&used.key);
                    }
                }
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => spent_open = false,
            },
            () = tokio::time::sleep_until(next.unwrap_or_else(Instant::now)), if next.is_some() => {
                let now = Instant::now();
                let due: Vec<_> = worker.waiting.iter().filter(|(_,w)| w.closed.is_none() && w.until <= now).map(|(key,_)| key.clone()).collect();
                for key in due {
                    let w = worker.waiting.get_mut(&key).expect("due");
                    w.closed = Some(if w.frontend { EXPIRED_FRONTEND } else { EXPIRED }.to_owned());
                    worker.settle(&key);
                }
            }
        }
    }
}

impl Worker {
    fn settle(&mut self, key: &str) {
        let Some(w) = self.waiting.get(key) else {
            return;
        };
        if w.closed.is_none() {
            return;
        }
        // Cancel only unsent work. If the HTTP request is already in flight
        // its real id must still come back for the closing edit.
        w.fence.cancel();
        self.outbox.invalidate();
        if w.delivered.is_none() {
            return;
        }
        let w = self.waiting.remove(key).expect("closed");
        if let (Some(Some(post)), Some(text)) = (w.delivered, w.closed) {
            let outbox = self.outbox.charged(w.ticket);
            self.deliveries
                .push(outbox.delivery_lane(Some(post.message.chat)), async move {
                    edit(&outbox, post.message, text).await;
                    if let Some(photo) = post.photo {
                        delete(&outbox, photo).await;
                    }
                    Report::Done
                });
        }
    }

    fn queue(&mut self, ticket: Ticket, op: Op, source: Option<Chat>) {
        if ticket.resize(weight(&op, false).1).is_err() {
            warn!("device list delivery backlog full");
            return;
        }
        let outbox = self.outbox.charged(ticket);
        self.deliveries
            .push(outbox.delivery_lane(op.chat()), async move {
                submit_from(&outbox, op, source).await;
                Report::Done
            });
    }

    async fn prepare(&mut self, input: Input, ticket: Ticket) {
        let (owner, chat, frontend, name) = match input {
            Input::Press(press) => {
                let source = press.chat;
                let (answer, edit) = if self.allowlist.is_owner(press.sender.expose()) {
                    let Some(pair) = on_press(&self.devices, press).await else {
                        return;
                    };
                    pair
                } else {
                    (
                        Op::AnswerCallback {
                            query_id: press.query_id,
                            text: Some(OWNERS_ONLY.to_owned()),
                        },
                        None,
                    )
                };
                self.queue(ticket, answer, source);
                if let Some(edit) = edit
                    && let Some(chat) = edit.chat()
                {
                    match self
                        .outbox
                        .pool
                        .ticket(Lane::Background(chat), 1, weight(&edit, false).1)
                    {
                        Ok(ticket) => self.queue(ticket, edit, None),
                        Err(_) => warn!("device list edit backlog full"),
                    }
                }
                return;
            }
            Input::Command(input) => {
                if addressed_elsewhere(input.text.as_deref(), self.bot.as_deref()) {
                    return;
                }
                if !self.allowlist.is_owner(input.sender.expose()) {
                    self.queue(ticket, plain(input.chat, OWNERS_ONLY.to_owned()), None);
                    return;
                }
                if command_name(&input) != Some("join") {
                    let (text, keyboard) = list(&self.devices, None);
                    let mut op = plain(input.chat, text);
                    if let Op::Send { reply_markup, .. } = &mut op {
                        *reply_markup = keyboard;
                    }
                    self.queue(ticket, op, None);
                    return;
                }
                (
                    input.sender,
                    input.chat,
                    wants_frontend(&input),
                    input.display_name,
                )
            }
            Input::Join(owner) => (owner, Chat::Private(owner), false, None),
            Input::JoinFrontend { owner, name } => (owner, Chat::Private(owner), true, name),
        };
        if !self.allowlist.is_owner(owner.expose()) {
            return;
        }
        if frontend && chat != Chat::Private(owner) {
            self.queue(ticket, plain(chat, FRONTEND_PRIVATE_ONLY.to_owned()), None);
            return;
        }
        if frontend && self.devices.frontends_of(owner) >= MAX_FRONTENDS_PER_OWNER {
            self.queue(ticket, plain(chat, owner_full_text()), None);
            return;
        }
        // Reserve before mint. Never queue a new code without room for its
        // pending result and its eventual used/expired cleanup.
        if self.waiting.len() >= MAX_CODES || ticket.resize(64 << 10).is_err() {
            self.queue(ticket, plain(chat, mint_error_text(&MintError::Full)), None);
            return;
        }
        let devices = self.devices.clone();
        let until = Instant::now() + CODE_TTL;
        let minted = tokio::task::spawn_blocking(move || {
            if frontend {
                devices.mint_frontend_code(owner, name.as_deref().unwrap_or(people::NO_NAME))
            } else {
                devices.mint_code()
            }
        })
        .await
        .unwrap_or(Err(MintError::NoHub));
        let code = match minted {
            Ok(code) => code,
            Err(error) => {
                warn!(%error,"no join code for /join");
                self.queue(ticket, plain(chat, mint_error_text(&error)), None);
                return;
            }
        };
        let Some(key) = code_key(&code) else { return };
        let (text, html) = if frontend {
            frontend_message(&self.join, &code)
        } else {
            join_message(&self.join, &code)
        };
        let link = frontend.then(|| self.join.frontend_link(&code));
        let mut op = plain(chat, text);
        if let Op::Send { html: body, .. } = &mut op {
            *body = Some(html);
        }
        if ticket
            .resize((weight(&op, false).1 + 8192).max(32 << 10))
            .is_err()
        {
            warn!("join message exceeds reserved space");
            return;
        }
        let fence = Fence::default();
        let outbox = self.outbox.charged(ticket.clone());
        self.waiting.insert(
            key.clone(),
            Waiting {
                owner,
                frontend,
                until,
                ticket,
                fence: fence.clone(),
                delivered: None,
                closed: None,
            },
        );
        self.deliveries
            .push(outbox.delivery_lane(Some(chat)), async move {
                let post = if let Some(message) = sent(&outbox, chat, op, &fence).await {
                    let photo = match link {
                        Some(link) if !fence.cancelled() => {
                            send_qr(&outbox, chat, &link, &fence).await
                        }
                        _ => None,
                    };
                    Some(Post { message, photo })
                } else {
                    None
                };
                Report::Link(key, post)
            });
    }
}

async fn send_qr(outbox: &Outbox, chat: Chat, link: &str, fence: &Fence) -> Option<MessageKey> {
    let Ok(ticket) = outbox.pool.ticket(Lane::Delivery(chat), 1, 128 << 10) else {
        return None;
    };
    let Some(bytes) = qr::bounded_png(link, |size| ticket.resize(size).is_ok()) else {
        warn!("frontend QR exceeds available space");
        return None;
    };
    ticket.resize(bytes.capacity() + 8192).ok()?;
    let op = Op::SendPhoto {
        chat,
        thread_id: None,
        document: Document {
            file_name: "cctg-join.png".into(),
            bytes: bytes.into(),
            caption: Some(QR_CAPTION.into()),
        },
        notify: false,
    };
    sent(&outbox.charged(ticket), chat, op, fence).await
}

/// Device `id` belongs to `owner` now, the user whose `/join` enrolled it.
async fn own(devices: &Devices, id: &str, owner: PrivateChat) {
    let (owning, target) = (devices.clone(), id.to_owned());
    match tokio::task::spawn_blocking(move || owning.set_owner(&target, owner)).await {
        Ok(Ok(true)) => info!(device_id = id, "device owner recorded"),
        Ok(Ok(false)) => {}
        Ok(Err(error)) => {
            warn!(device_id = id, kind = ?error.kind(), "device owner not saved");
        }
        Err(_) => warn!(device_id = id, "device owner not saved"),
    }
}

async fn edit(outbox: &Outbox, message: MessageKey, text: String) {
    submit(
        outbox,
        Op::Edit {
            chat: message.chat,
            message_id: message.id,
            text,
            reply_markup: None,
            background: false,
        },
    )
    .await;
}

async fn delete(outbox: &Outbox, message: MessageKey) {
    submit(
        outbox,
        Op::Delete {
            chat: message.chat,
            message_id: message.id,
        },
    )
    .await;
}

/// A plain message of this worker into `chat`.
fn plain(chat: Chat, text: String) -> Op {
    Op::Send {
        origin: None,
        chat,
        thread_id: None,
        text,
        html: None,
        rich: None,
        reply_markup: None,
        permission: false,
        reply_to: None,
        notify: false,
    }
}

/// `/devices@other_bot`.
fn addressed_elsewhere(text: Option<&str>, bot: Option<&str>) -> bool {
    let target = text
        .and_then(|text| text.split_whitespace().next())
        .and_then(|word| word.split_once('@'))
        .map(|(_, target)| target);
    matches!((target, bot), (Some(target), Some(bot)) if !target.eq_ignore_ascii_case(bot))
}

/// Why a code was not minted, for the person who asked.
fn mint_error_text(error: &MintError) -> String {
    match error {
        MintError::Full => {
            format!("Уже ждут {MAX_CODES} неиспользованных кодов; новый будет, когда они истекут.")
        }
        MintError::NoHub | MintError::Io(_) => {
            "Код сделать не вышло: hub не может записать его в свой каталог состояния (подробности в логе hub).".to_owned()
        }
    }
}

/// The message `op` made in `chat`, when it went out.
async fn sent(outbox: &Outbox, chat: Chat, op: Op, fence: &Fence) -> Option<MessageKey> {
    let mut capacity = outbox.capacity_changes();
    let receiver = loop {
        if fence.cancelled() {
            return None;
        }
        if let Some(permit) = outbox.try_reserve(Some(chat)) {
            break outbox.offer(
                permit,
                op,
                Priority::Direct,
                None,
                super::flood::Class::None,
                fence.clone(),
            );
        }
        capacity.changed().await.ok()?;
    };
    match receiver.await {
        Ok(Ok(Outcome::Sent(message))) => Some(MessageKey::new(chat, message.message_id)),
        Ok(Ok(_)) => None,
        Ok(Err(error)) => {
            warn!(%error, "frontend join message not delivered");
            None
        }
        Err(_) => {
            warn!("frontend join message dropped: the scheduler stopped");
            None
        }
    }
}

async fn on_press(devices: &Devices, input: CallbackInput) -> Option<(Op, Option<Op>)> {
    let pressed = input.message();
    let press = input.data.as_deref().and_then(parse_callback)?;
    let (answer, edit) = match press {
        Press::Ask(id) => match devices.list().0.into_iter().find(|entry| entry.id == id) {
            Some(entry) => (None, confirm(&id, &entry.name, entry.role)),
            None => (Some("Этого устройства уже нет."), list(devices, None)),
        },
        Press::No => (None, list(devices, None)),
        Press::Yes(id) => {
            let revoking = devices.clone();
            let target = id.clone();
            let revoked = tokio::task::spawn_blocking(move || revoking.revoke(&target))
                .await
                .ok()
                .flatten();
            match revoked {
                Some(revoked) => {
                    info!(
                        device_id = id,
                        saved = revoked.saved,
                        "device revoked from Telegram"
                    );
                    let mut notice = format!("«{}» отозвано", revoked.name);
                    if let Some(by) = &input.from_name {
                        notice.push_str(&format!(" ({by})"));
                    }
                    notice.push('.');
                    if !revoked.saved {
                        notice.push_str(
                            " Записать это на диск не вышло: после перезапуска hub устройство вернётся, отзовите его ещё раз.",
                        );
                    }
                    (Some("Отозвано"), list(devices, Some(&notice)))
                }
                None => (Some("Этого устройства уже нет."), list(devices, None)),
            }
        }
    };
    let answer = Op::AnswerCallback {
        query_id: input.query_id,
        text: answer.map(str::to_owned),
    };
    let edit = pressed.map(|message| {
        let (text, keyboard) = edit;
        Op::Edit {
            chat: message.chat,
            message_id: message.id,
            text,
            reply_markup: Some(keyboard.unwrap_or_else(|| json!({ "inline_keyboard": [] }))),
            background: false,
        }
    });
    Some((answer, edit))
}

async fn submit(outbox: &Outbox, op: Op) {
    submit_from(outbox, op, None).await;
}

async fn submit_from(outbox: &Outbox, op: Op, source: Option<Chat>) {
    match outbox
        .submit_from(op, Priority::Direct, None, source.into())
        .await
        .await
    {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => warn!(%error, "device list message not delivered"),
        Err(_) => warn!("device list message dropped: the scheduler stopped"),
    }
}

/// The confirmation of a revoke.
fn confirm(id: &str, name: &str, role: Role) -> (String, Option<Value>) {
    let text = match role {
        Role::Agent => format!(
            "Отозвать «{name}» ({id})? Его агенты сразу потеряют связь с hub, хуки перестанут приниматься. Вернуть устройство можно только новым кодом."
        ),
        Role::Frontend => format!(
            "Отозвать клиент «{name}» ({id})? Клиент сразу потеряет связь с hub. Вернуть его можно только новым кодом: /join client."
        ),
    };
    let keyboard = json!({ "inline_keyboard": [[
        { "text": "Да, отозвать", "callback_data": format!("{PREFIX}:{YES}:{id}") },
        { "text": "Отмена", "callback_data": format!("{PREFIX}:{NO}") },
    ]] });
    (text, Some(keyboard))
}

/// The list message: `notice` first, the devices, the shared secret's
/// state and how to add a device; one «Отозвать» button per device.
fn list(devices: &Devices, notice: Option<&str>) -> (String, Option<Value>) {
    let (listed, shared) = devices.list();
    let text = render(&listed, shared, notice, SystemTime::now());
    let rows: Vec<Value> = listed
        .iter()
        .map(|entry| {
            json!([{
                "text": format!("Отозвать {}", entry.name),
                "callback_data": format!("{PREFIX}:{ASK}:{}", entry.id),
            }])
        })
        .collect();
    let keyboard = (!rows.is_empty()).then(|| json!({ "inline_keyboard": rows }));
    (text, keyboard)
}

fn render(listed: &[Listed], shared: SharedState, notice: Option<&str>, now: SystemTime) -> String {
    let mut text = String::new();
    if let Some(notice) = notice {
        text.push_str(notice);
        text.push_str("\n\n");
    }
    if listed.is_empty() {
        text.push_str("Своих секретов у устройств пока нет.\n");
    } else {
        text.push_str(&format!("Устройства ({}):\n", listed.len()));
    }
    for (index, entry) in listed.iter().enumerate() {
        let seen = match entry.seen {
            Some(at) => format!("последний вход {}", ago(now, at)),
            None => "с запуска hub не входило".to_owned(),
        };
        let mark = match entry.role {
            Role::Frontend => "🖥 ",
            Role::Agent => "",
        };
        text.push_str(&format!(
            "{}. {mark}{} · {} · с {} · {seen}\n",
            index + 1,
            entry.name,
            entry.id,
            crate::files::date(entry.joined),
        ));
    }
    text.push('\n');
    text.push_str(&shared_line(shared, now));
    text.push_str(&format!(
        "\n\nНовое устройство: /join здесь даёт строку установки с кодом на {} минут (или «cctg hub code» на машине hub, в Docker: docker compose exec hub cctg hub code; на устройстве install.sh --join КОД или cctg join КОД). Клиент: /join client в личке с ботом.",
        CODE_TTL.as_secs() / 60
    ));
    text
}

/// What `/devices` and the devices tab of the menu (TASK-074) say about the
/// shared secret.
pub(crate) fn shared_line(shared: SharedState, now: SystemTime) -> String {
    match shared {
        SharedState::Off => "Общий секрет hub (CCTG_HUB_SECRET) отключён.".to_owned(),
        SharedState::On(seen) => format!(
            "Общий секрет hub (CCTG_HUB_SECRET) принимается; {}. Когда все устройства получат свои секреты, отключите его: CCTG_SHARED_SECRET=off в hub.env и перезапуск hub.",
            match seen {
                Some(at) => format!("последний вход с ним {}", ago(now, at)),
                None => "с запуска hub с ним не входили".to_owned(),
            }
        ),
    }
}

/// «только что», «5 мин назад», «3 ч назад», «2 дн назад».
pub(crate) fn ago(now: SystemTime, at: SystemTime) -> String {
    let secs = now.duration_since(at).map_or(0, |since| since.as_secs());
    match secs {
        0..60 => "только что".to_owned(),
        60..3600 => format!("{} мин назад", secs / 60),
        3600..86_400 => format!("{} ч назад", secs / 3600),
        _ => format!("{} дн назад", secs / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::*;
    use crate::hub::api::Message;
    use crate::hub::devices::{MAX_DEVICES, NAME_LIMIT, mint_code};
    use crate::hub::scheduler::{BucketConfig, Delivery, Outcome, Scheduler, Transport};
    use crate::hub::testdir::TempDir;
    use crate::wire::Secret;

    #[derive(Default)]
    struct Fake(Mutex<Vec<Op>>);

    /// Sent messages and photos get ids 501, 502, ...
    impl Transport for Fake {
        async fn execute(&self, op: &Op) -> Delivery {
            let mut ops = self.0.lock().unwrap();
            ops.push(op.clone());
            let sent = ops
                .iter()
                .filter(|op| matches!(op, Op::Send { .. } | Op::SendPhoto { .. }))
                .count();
            Ok(Outcome::Sent(Message {
                message_id: 500 + sent as i64,
                ..Message::default()
            }))
        }
    }

    struct Held {
        fake: Fake,
        chat: Chat,
        release: tokio::sync::Notify,
        started: std::sync::atomic::AtomicBool,
    }

    impl Transport for Held {
        async fn execute(&self, op: &Op) -> Delivery {
            let result = self.fake.execute(op).await;
            if op.chat() == Some(self.chat)
                && !self.started.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                self.release.notified().await;
            }
            result
        }
    }

    impl Held {
        fn new(chat: Chat) -> (Arc<Self>, Outbox) {
            let fake = Arc::new(Self {
                fake: Fake::default(),
                chat,
                release: Default::default(),
                started: Default::default(),
            });
            let limits = BucketConfig {
                capacity: 100,
                refill_every: Duration::from_millis(1),
                min_gap: Duration::ZERO,
            };
            let outbox = Outbox::per_chat(fake.clone(), limits.into(), limits.into());
            (fake, outbox)
        }

        async fn wait(&self, check: impl Fn(&[Op]) -> bool) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !check(&self.fake.0.lock().unwrap()) {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .expect("healthy destination progressed");
        }
    }

    struct Render;
    impl crate::hub::commands::TranscriptSource for Render {
        async fn prepare(
            &self,
            _: crate::hub::chat::Place,
            cmd: crate::hub::commands::TranscriptCommand,
        ) -> crate::hub::commands::Prepared {
            crate::hub::commands::transcript_reply(
                &cmd,
                "synthetic",
                format!("{}-{}", cmd.prompts, "x".repeat(5000)),
            )
        }
    }

    #[tokio::test]
    async fn handoff_order_and_shared_pressure_both_directions() {
        use crate::hub::{
            answers::pool::SHARED_BYTES,
            commands,
            handoff::{Sink, channel},
        };
        let dm = Chat::Private(PrivateChat::of_user(OWNER));
        for (blocked, healthy) in [(dm, Chat::GROUP), (Chat::GROUP, dm)] {
            let dir = TempDir::new("handoff-order");
            let devices = Devices::open(dir.path(), None).unwrap();
            let (fake, outbox) = Held::new(blocked);
            let pool = outbox.pool.clone();
            let (requests, rx) = channel(pool.clone());
            let (roster, inputs) = channel(pool.clone());
            let task = tokio::spawn(commands::serve_queued(
                rx,
                outbox.clone(),
                Arc::new(Render),
                None,
            ));
            let lists = tokio::spawn(serve_queued(
                inputs,
                outbox,
                devices,
                join_info(),
                None,
                allowlist(),
            ));
            for (chat, n) in [(blocked, 1), (blocked, 2), (healthy, 3)] {
                requests
                    .send(Inbound {
                        chat,
                        ..command(&format!("/full {n}"), Some(17))
                    })
                    .unwrap();
            }
            fake.wait(|ops| ops.iter().filter(|op| op.chat() == Some(healthy)).count() == 2)
                .await;
            roster
                .send(Input::Command(Inbound {
                    chat: blocked,
                    ..command("/devices", None)
                }))
                .unwrap();
            roster
                .send(Input::Command(Inbound {
                    chat: healthy,
                    ..command("/devices", None)
                }))
                .unwrap();
            fake.wait(|ops| {
                ops.iter()
                    .any(|op| matches!(op,Op::Send{chat,thread_id:None,..} if *chat==healthy))
            })
            .await;
            assert_eq!(
                fake.fake
                    .0
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|op| op.chat() == Some(blocked))
                    .count(),
                1
            );
            let held = pool.usage();
            assert!(held.0 >= 3 && held.1 > 2 * 5000);
            let mut background = Vec::new();
            for at in [blocked, healthy] {
                while let Ok(ticket) = pool.ticket(Lane::Background(at), 1, 4096) {
                    background.push(ticket);
                }
            }
            let admission = pool.charge(Lane::Admission, 16 << 10).unwrap();
            let answer = pool.charge(Lane::Delivery(healthy), 1 << 20).unwrap();
            let prompt = pool.charge(Lane::Interactive(healthy), 32 << 10).unwrap();
            let peak = pool.peak();
            assert!(peak.0 >= 200 && peak.0 < 256);
            assert!(peak.1 > 1 << 20 && peak.1 <= SHARED_BYTES);
            assert!(peak.1 + crate::hub::api::MULTIPART_BYTES + (2 << 20) <= 8 << 20);
            drop((admission, answer, prompt, background, requests, roster));
            fake.release.notify_one();
            task.await.unwrap();
            lists.await.unwrap();
            let sent = fake.fake.0.lock().unwrap();
            let text: Vec<_> = sent
                .iter()
                .filter_map(|op| match op {
                    Op::Send {
                        chat,
                        thread_id: Some(17),
                        text,
                        ..
                    } if *chat == blocked => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(text.len(), 4);
            assert_eq!(
                text.concat(),
                format!("1-{}2-{}", "x".repeat(5000), "x".repeat(5000))
            );
            assert_eq!(pool.usage(), (0, 0));
        }
    }

    #[tokio::test]
    async fn handoff_owns_a_used_code_even_before_the_link_ack() {
        use crate::hub::handoff::{Sink, channel};
        let dir = TempDir::new("handoff-join");
        let devices = Devices::open(dir.path(), None).unwrap();
        let owner = PrivateChat::of_user(OWNER);
        let (fake, outbox) = Held::new(Chat::Private(owner));
        let pool = outbox.pool.clone();
        let (tx, rx) = channel(pool.clone());
        let worker = tokio::spawn(serve_queued(
            rx,
            outbox,
            devices.clone(),
            join_info(),
            None,
            allowlist(),
        ));
        tx.send(Input::Join(owner)).unwrap();
        fake.wait(|ops| !ops.is_empty()).await;
        let code = {
            let ops = fake.fake.0.lock().unwrap();
            let Op::Send { text, .. } = &ops[0] else {
                panic!()
            };
            text.lines()
                .find(|line| line.starts_with("curl "))
                .unwrap()
                .split_whitespace()
                .last()
                .unwrap()
                .to_owned()
        };
        let enrolled = devices.join(&code, "synthetic").unwrap();
        tx.send(Input::Command(command("/devices", None))).unwrap();
        fake.wait(|ops| {
            devices.owner(&enrolled.id) == Some(owner)
                && ops.iter().any(|op| op.chat() == Some(Chat::GROUP))
        })
        .await;
        fake.release.notify_one();
        drop(tx);
        worker.await.unwrap();
        let ops = fake.fake.0.lock().unwrap();
        assert_eq!(ops.iter().filter(|op|matches!(op,Op::Edit{message_id:501,text,..} if text.contains("использован"))).count(),1);
        assert_eq!(pool.usage(), (0, 0));
    }

    fn command(text: &str, thread_id: Option<i64>) -> Inbound {
        Inbound {
            display_name: None,
            chat: Chat::GROUP,
            sender: crate::hub::chat::PrivateChat::of_user(1001),
            message_id: 1,
            thread_id,
            text: Some(text.to_owned()),
            reply_to: None,
            quote: None,
            forwarded: false,
            media: None,
            from_name: None,
            from_username: false,
            author: None,
            reply_from: None,
        }
    }

    fn press(data: &str) -> CallbackInput {
        CallbackInput {
            chat: Some(Chat::GROUP),
            query_id: "q".into(),
            data: Some(data.into()),
            message_id: Some(77),
            thread_id: None,
            from_name: Some("Иван".into()),
            display_name: None,
            sender: PrivateChat::of_user(OWNER),
        }
    }

    /// The owner of these tests (`CCTG_ALLOWED_USER_IDS`); [`MEMBER`] was
    /// added from the menu (TASK-081).
    const OWNER: i64 = 1001;
    const MEMBER: i64 = 3003;

    fn allowlist() -> Allowlist {
        let allowlist: Allowlist = [OWNER].into_iter().collect();
        allowlist.set_members([PrivateChat::of_user(MEMBER)]);
        allowlist
    }

    async fn run(devices: &Devices, inputs: Vec<Input>) -> Vec<Op> {
        let fake = Arc::new(Fake::default());
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        let scheduler = tokio::spawn(scheduler.run());
        let (tx, rx) = mpsc::unbounded_channel();
        for input in inputs {
            tx.send(input).unwrap();
        }
        drop(tx);
        serve(
            rx,
            outbox,
            devices.clone(),
            join_info(),
            Some("cctg_bot".into()),
            allowlist(),
        )
        .await;
        scheduler.await.unwrap();
        fake.0.lock().unwrap().clone()
    }

    /// sha256 bytes 0, 1, 2, ...: `000102...1f` in a line.
    fn pin() -> CertPin {
        let hex: String = (0..32u8).map(|byte| format!("{byte:02x}")).collect();
        CertPin::parse(&hex).unwrap()
    }

    /// A hub on a server: TLS, the usual ports, a release build.
    #[test]
    fn frontend_link_includes_the_encoded_websocket_before_the_code() {
        let mut join = join_info();
        let previous = join.frontend_link("example");
        join.ws = Some("wss://hub.example.org:8443/v1/front".into());
        assert_eq!(
            join.frontend_link("example"),
            previous.replace(
                "&code=",
                "&ws=wss%3A%2F%2Fhub.example.org%3A8443%2Fv1%2Ffront&code="
            )
        );
    }

    fn join_info() -> JoinInfo {
        JoinInfo {
            ws: None,
            release: Some("v9.9.9".into()),
            public: Some(PublicAddrs {
                agent: "hub.example.org:47291".into(),
                hook: "hub.example.org:47292".into(),
            }),
            agent_listen: "0.0.0.0:47291".parse().unwrap(),
            hook_listen: "0.0.0.0:47292".parse().unwrap(),
            pin: Some(pin()),
        }
    }

    fn enroll(dir: &TempDir, devices: &Devices, name: &str) -> (String, Secret) {
        let code = mint_code(dir.path(), SystemTime::now()).unwrap();
        let joined = devices.join(&code, name).unwrap();
        (joined.id, joined.secret)
    }

    #[test]
    fn commands_and_buttons_are_recognised() {
        assert!(is_command(&command("/join", None)));
        assert!(is_command(&command("/Join@cctg_bot", None)));
        assert!(!is_command(&command("/join", Some(7))));
        assert!(!is_command(&command("/joined", None)));
        assert!(is_command(&command("/devices", None)));
        assert!(is_command(&command("/Devices@cctg_bot", None)));
        assert!(
            !is_command(&command("/devices", Some(7))),
            "a topic's text is the session's"
        );
        assert!(!is_command(&command("/brief", None)));
        assert_eq!(
            parse_callback("dev:r:0123abcd"),
            Some(Press::Ask("0123abcd".into()))
        );
        assert_eq!(
            parse_callback("dev:y:0123abcd"),
            Some(Press::Yes("0123abcd".into()))
        );
        assert_eq!(parse_callback("dev:n"), Some(Press::No));
        for other in [
            "dev:r:xyz",
            "dev:y:0123abcd:1",
            "dev:n:1",
            "allow:abcde",
            "status:stop",
            "dev",
        ] {
            assert_eq!(parse_callback(other), None, "{other}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_list_asks_before_it_revokes_and_the_revoke_cuts_the_device() {
        let dir = TempDir::new("roster-revoke");
        let devices = Devices::open(
            dir.path(),
            Some(Secret::parse("shared-secret-0123456789").unwrap()),
        )
        .unwrap();
        let (id, secret) = enroll(&dir, &devices, "laptop");
        let (other, _) = enroll(&dir, &devices, "mac");
        assert!(devices.check(secret.expose().as_bytes()).is_some());

        let ops = run(
            &devices,
            vec![
                Input::Command(command("/devices", None)),
                Input::Command(command("/devices@other_bot", None)),
                Input::Press(press(&format!("dev:r:{id}"))),
                Input::Press(press("dev:n")),
                Input::Press(press(&format!("dev:y:{id}"))),
                Input::Press(press(&format!("dev:y:{id}"))),
            ],
        )
        .await;
        let Op::Send {
            thread_id: None,
            text,
            reply_markup: Some(keyboard),
            ..
        } = &ops[0]
        else {
            panic!("{ops:?}");
        };
        assert!(text.contains("Устройства (2)") && text.contains("laptop") && text.contains(&id));
        assert!(text.contains("принимается"), "{text}");
        assert!(!text.contains(secret.expose()));
        assert_eq!(
            keyboard["inline_keyboard"][0][0]["callback_data"],
            format!("dev:r:{id}")
        );
        assert_eq!(
            keyboard["inline_keyboard"][1][0]["callback_data"],
            format!("dev:r:{other}")
        );
        // `/devices@other_bot` is not ours: nothing sent for it.
        let edits: Vec<&String> = ops
            .iter()
            .filter_map(|op| match op {
                Op::Edit {
                    message_id: 77,
                    text,
                    ..
                } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(edits.len(), 4, "{ops:?}");
        assert!(edits[0].starts_with("Отозвать «laptop»"), "{}", edits[0]);
        assert!(
            edits[1].starts_with("Устройства (2)"),
            "cancel: {}",
            edits[1]
        );
        assert!(
            edits[2].starts_with("«laptop» отозвано (Иван)."),
            "{}",
            edits[2]
        );
        assert!(edits[2].contains("Устройства (1)") && !edits[2].contains(&id));
        assert!(
            !edits[3].contains("отозвано"),
            "a second yes changes nothing: {}",
            edits[3]
        );
        let answers: Vec<Option<String>> = ops
            .iter()
            .filter_map(|op| match op {
                Op::AnswerCallback { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            answers,
            [
                None,
                None,
                Some("Отозвано".into()),
                Some("Этого устройства уже нет.".into())
            ]
        );
        assert_eq!(devices.check(secret.expose().as_bytes()), None);
        assert_eq!(Devices::open(dir.path(), None).unwrap().list().0.len(), 1);
    }

    #[test]
    fn the_install_line_says_how_devices_reach_the_hub() {
        let hex: String = (0..32u8).map(|byte| format!("{byte:02x}")).collect();
        let code = "ABCD-EFGH-JKMN-PQRS";
        // A server hub at the usual ports.
        assert_eq!(
            join_info().line(code),
            format!(
                "curl -fsSL https://raw.githubusercontent.com/pockerhead/cctg/v9.9.9/install.sh \
                 | sh -s -- --hub-host hub.example.org --pin {hex} --join {code}"
            )
        );
        // Other host ports (a changed compose.yml).
        let other_ports = JoinInfo {
            ws: None,
            public: Some(PublicAddrs {
                agent: "hub.example.org:52191".into(),
                hook: "hub.example.org:47292".into(),
            }),
            ..join_info()
        };
        assert!(
            other_ports.line(code).ends_with(&format!(
                "| sh -s -- --agent-addr hub.example.org:52191 --hook-addr hub.example.org:47292 --pin {hex} --join {code}"
            )),
            "{}",
            other_ports.line(code)
        );
        // No TLS: only the hub's own machine, on loopback, whatever the
        // public addresses say; a local build takes main's script.
        let plain = JoinInfo {
            ws: None,
            release: None,
            pin: None,
            ..join_info()
        };
        assert_eq!(
            plain.line(code),
            format!(
                "curl -fsSL https://raw.githubusercontent.com/pockerhead/cctg/main/install.sh \
                 | sh -s -- --hub-host 127.0.0.1 --join {code}"
            )
        );
        // TLS without an address for others: loopback with the pin; an IPv6
        // wildcard is reached on [::1] (on Windows it takes IPv6 only).
        let local_tls = JoinInfo {
            ws: None,
            public: None,
            agent_listen: "0.0.0.0:5000".parse().unwrap(),
            hook_listen: "[::]:5001".parse().unwrap(),
            ..join_info()
        };
        assert!(
            local_tls.line(code).ends_with(&format!(
                "--agent-addr 127.0.0.1:5000 --hook-addr '[::1]:5001' --pin {hex} --join {code}"
            )),
            "{}",
            local_tls.line(code)
        );
        // An [IPv6] address is quoted: unquoted it is a glob pattern.
        let v6 = JoinInfo {
            ws: None,
            public: Some(PublicAddrs {
                agent: "[2001:db8::1]:47291".into(),
                hook: "[2001:db8::1]:47292".into(),
            }),
            ..join_info()
        };
        assert!(
            v6.line(code)
                .contains("| sh -s -- --hub-host '[2001:db8::1]' --pin "),
            "{}",
            v6.line(code)
        );
        let v6_ports = JoinInfo {
            ws: None,
            public: Some(PublicAddrs {
                agent: "[2001:db8::1]:52191".into(),
                hook: "[2001:db8::1]:47292".into(),
            }),
            ..join_info()
        };
        assert!(
            v6_ports.line(code).contains(
                "| sh -s -- --agent-addr '[2001:db8::1]:52191' --hook-addr '[2001:db8::1]:47292' --pin "
            ),
            "{}",
            v6_ports.line(code)
        );
        let v6_listener = JoinInfo {
            ws: None,
            public: None,
            agent_listen: "[2001:db8::5]:5000".parse().unwrap(),
            hook_listen: "[::1]:5001".parse().unwrap(),
            ..join_info()
        };
        assert!(
            v6_listener
                .line(code)
                .contains("--agent-addr '[2001:db8::5]:5000' --hook-addr '[::1]:5001' "),
            "{}",
            v6_listener.line(code)
        );

        let (text, html) = join_message(&join_info(), code);
        assert!(
            text.contains("одноразовый") && text.contains("видят все участники"),
            "{text}"
        );
        assert!(
            html.contains(&format!("<pre>{}</pre>", join_info().line(code))),
            "{html}"
        );
        assert!(!text.contains("не из релиза") && !text.contains("только со своей машины"));
        let (text, _) = join_message(&plain, code);
        assert!(
            text.contains("только со своей машины") && text.contains("не из релиза"),
            "{text}"
        );
        assert!(transcript::telegram_len(&text) < 4096);
    }

    #[tokio::test(start_paused = true)]
    async fn join_answers_with_a_working_code_that_expires_in_the_message() {
        let dir = TempDir::new("roster-join");
        let devices = Devices::open(dir.path(), None).unwrap();
        let started = tokio::time::Instant::now();
        let ops = run(
            &devices,
            vec![
                Input::Command(command("/join@other_bot", None)),
                Input::Command(command("/join", None)),
            ],
        )
        .await;
        let [
            Op::Send {
                thread_id: None,
                text,
                html: Some(html),
                reply_markup: None,
                ..
            },
            Op::Edit {
                text: expired,
                reply_markup: None,
                ..
            },
        ] = ops.as_slice()
        else {
            panic!("{ops:?}");
        };
        assert!(
            started.elapsed() >= CODE_TTL,
            "edited only once the code expired"
        );
        assert_eq!(expired, EXPIRED);
        let line = text.lines().find(|line| line.starts_with("curl ")).unwrap();
        assert!(html.contains(line), "{html}");
        let code = line.rsplit(' ').next().unwrap();
        assert!(devices.join(code, "new box").is_ok(), "{line}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_used_code_marks_its_message_with_the_device() {
        let dir = TempDir::new("roster-used");
        let devices = Devices::open(dir.path(), None).unwrap();
        let fake = Arc::new(Fake::default());
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        let scheduler = tokio::spawn(scheduler.run());
        let (tx, rx) = mpsc::unbounded_channel();
        let worker = tokio::spawn(serve(
            rx,
            outbox,
            devices.clone(),
            join_info(),
            Some("cctg_bot".into()),
            allowlist(),
        ));
        let ops = || fake.0.lock().unwrap().clone();
        let started = Instant::now();

        tx.send(Input::Command(command("/join", None))).unwrap();
        let line = loop {
            let sent = ops().into_iter().find_map(|op| match op {
                Op::Send { text, .. } => Some(text),
                _ => None,
            });
            if let Some(text) = sent {
                break text
                    .lines()
                    .find(|line| line.starts_with("curl "))
                    .unwrap()
                    .to_owned();
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        };
        let code = line.rsplit(' ').next().unwrap();
        // A code minted past `/join` edits nothing when it is taken.
        let side = mint_code(dir.path(), SystemTime::now()).unwrap();
        devices.join(&side, "side box").unwrap();
        let enrolled = devices.join(code, "new box").unwrap();
        while ops().len() < 2 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        drop(tx);
        worker.await.unwrap();
        scheduler.await.unwrap();
        let ops = ops();
        let [
            Op::Send { .. },
            Op::Edit {
                message_id: 501,
                text,
                reply_markup: None,
                ..
            },
        ] = ops.as_slice()
        else {
            panic!("{ops:?}");
        };
        assert!(
            text.contains("использован")
                && text.contains("«new box»")
                && text.contains(&enrolled.id),
            "{text}"
        );
        assert!(
            started.elapsed() < CODE_TTL,
            "no expiry edit after the used one"
        );
        // TASK-063: who asked for the code owns the device; the side one
        // has no owner.
        let asker = crate::hub::chat::PrivateChat::of_user(1001);
        assert_eq!(devices.owner(&enrolled.id), Some(asker));
        let (listed, _) = devices.list();
        let side_box = listed
            .iter()
            .find(|entry| entry.name == "side box")
            .unwrap();
        assert_eq!(devices.owner(&side_box.id), None);
    }

    /// TASK-074: «➕ Добавить устройство» of an owner's menu is a `/join`
    /// into their private chat: the line, the used edit and the owner; a
    /// member's (refused by the menu already) gets nothing.
    #[tokio::test(start_paused = true)]
    async fn the_menu_join_answers_in_the_owners_private_chat() {
        let dir = TempDir::new("roster-menu-join");
        let devices = Devices::open(dir.path(), None).unwrap();
        let fake = Arc::new(Fake::default());
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        let scheduler = tokio::spawn(scheduler.run());
        let (tx, rx) = mpsc::unbounded_channel();
        let worker = tokio::spawn(serve(
            rx,
            outbox,
            devices.clone(),
            join_info(),
            Some("cctg_bot".into()),
            allowlist(),
        ));
        let ops = || fake.0.lock().unwrap().clone();
        let owner = PrivateChat::of_user(OWNER);
        tx.send(Input::Join(PrivateChat::of_user(MEMBER))).unwrap();
        tx.send(Input::Join(owner)).unwrap();
        let (chat, html) = loop {
            let sent = ops().into_iter().find_map(|op| match op {
                Op::Send {
                    chat,
                    thread_id: None,
                    html: Some(html),
                    ..
                } => Some((chat, html)),
                _ => None,
            });
            if let Some(sent) = sent {
                break sent;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        };
        assert_eq!(chat, Chat::Private(owner));
        let line = html
            .split("<pre>")
            .nth(1)
            .and_then(|rest| rest.split("</pre>").next())
            .unwrap()
            .to_owned();
        let code = line.rsplit(' ').next().unwrap();
        let enrolled = devices.join(code, "menu box").unwrap();
        while ops().len() < 2 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        drop(tx);
        worker.await.unwrap();
        scheduler.await.unwrap();
        let ops = ops();
        let [
            Op::Send { .. },
            Op::Edit {
                chat: edited, text, ..
            },
        ] = ops.as_slice()
        else {
            panic!("{ops:?}");
        };
        assert_eq!(*edited, Chat::Private(owner));
        assert!(text.contains("использован"), "{text}");
        assert_eq!(devices.owner(&enrolled.id), Some(owner));
    }

    /// TASK-081: a member's `/join` and `/devices` get one refusal and no
    /// code; their press revokes nothing, also under an owner's list.
    #[tokio::test(start_paused = true)]
    async fn only_owners_join_and_revoke_devices() {
        let dir = TempDir::new("roster-owners");
        let devices = Devices::open(dir.path(), None).unwrap();
        let (id, _) = enroll(&dir, &devices, "laptop");
        let member = PrivateChat::of_user(MEMBER);
        let by_member = |text: &str| Inbound {
            sender: member,
            ..command(text, None)
        };
        let member_press = |data: &str| CallbackInput {
            sender: member,
            ..press(data)
        };
        let codes = || {
            std::fs::read_dir(dir.path().join("join"))
                .map(|entries| entries.count())
                .unwrap_or(0)
        };
        let before = codes();
        let ops = run(
            &devices,
            vec![
                Input::Command(by_member("/join")),
                Input::Command(by_member("/devices")),
                Input::Press(member_press(&format!("dev:r:{id}"))),
                Input::Press(member_press(&format!("dev:y:{id}"))),
            ],
        )
        .await;
        assert_eq!(codes(), before, "no code minted");
        assert!(devices.name(&id).is_some(), "not revoked");
        let sends: Vec<&String> = ops
            .iter()
            .filter_map(|op| match op {
                Op::Send {
                    text,
                    thread_id: None,
                    reply_markup: None,
                    ..
                } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(sends, [OWNERS_ONLY, OWNERS_ONLY], "{ops:?}");
        let answers: Vec<Option<String>> = ops
            .iter()
            .filter_map(|op| match op {
                Op::AnswerCallback { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            answers,
            [Some(OWNERS_ONLY.to_owned()), Some(OWNERS_ONLY.to_owned())]
        );
        assert!(
            !ops.iter().any(|op| matches!(op, Op::Edit { .. })),
            "{ops:?}"
        );

        // The owner as before.
        let ops = run(&devices, vec![Input::Press(press(&format!("dev:y:{id}")))]).await;
        assert!(devices.name(&id).is_none(), "{ops:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn join_without_a_state_directory_says_why_and_has_no_line() {
        let devices = Devices::from(Secret::parse("shared-secret-0123456789").unwrap());
        let ops = run(&devices, vec![Input::Command(command("/join", None))]).await;
        let [
            Op::Send {
                text, html: None, ..
            },
        ] = ops.as_slice()
        else {
            panic!("{ops:?}");
        };
        assert!(
            text.starts_with("Код сделать не вышло") && !text.contains("curl"),
            "{text}"
        );
    }

    #[test]
    fn a_full_list_fits_one_message() {
        let now = SystemTime::now();
        // TASK-097: a list of clients only is the longest (their 🖥 mark).
        for role in [Role::Agent, Role::Frontend] {
            let listed: Vec<Listed> = (0..MAX_DEVICES)
                .map(|index| Listed {
                    id: format!("{index:08x}"),
                    name: "Ж".repeat(NAME_LIMIT),
                    joined: now,
                    seen: Some(now - Duration::from_secs(90_000)),
                    owner: None,
                    role,
                })
                .collect();
            let text = render(
                &listed,
                SharedState::On(Some(now)),
                Some(&format!("«{}» отозвано (Иван).", "Ж".repeat(NAME_LIMIT))),
                now,
            );
            assert!(
                transcript::telegram_len(&text) <= 4096,
                "{role:?}: {}",
                transcript::telegram_len(&text)
            );
            assert!(
                text.ends_with("Клиент: /join client в личке с ботом."),
                "{text}"
            );
            assert_eq!(
                text.contains("1. 🖥 Ж"),
                role == Role::Frontend,
                "{role:?}: {text}"
            );
        }
    }

    /// The owner's `/join client` in their private chat.
    fn join_client() -> Inbound {
        Inbound {
            chat: Chat::Private(PrivateChat::of_user(OWNER)),
            display_name: Some("Анна".into()),
            ..command("/join client", None)
        }
    }

    /// Join codes waiting in `dir`.
    fn codes(dir: &TempDir) -> usize {
        std::fs::read_dir(dir.path().join("join"))
            .map(|entries| entries.count())
            .unwrap_or(0)
    }

    /// TASK-097: `/join client` of an owner in their private chat sends the
    /// link and its QR; the client that takes the code is the owner's, the
    /// text says so and the photo goes. A member's menu press sends nothing.
    #[tokio::test(start_paused = true)]
    async fn join_client_sends_a_link_and_its_qr_bound_to_the_owner() {
        let dir = TempDir::new("roster-join-client");
        let devices = Devices::open(dir.path(), None).unwrap();
        let fake = Arc::new(Fake::default());
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        let scheduler = tokio::spawn(scheduler.run());
        let (tx, rx) = mpsc::unbounded_channel();
        let worker = tokio::spawn(serve(
            rx,
            outbox,
            devices.clone(),
            join_info(),
            Some("cctg_bot".into()),
            allowlist(),
        ));
        let ops = || fake.0.lock().unwrap().clone();
        let owner = PrivateChat::of_user(OWNER);
        tx.send(Input::JoinFrontend {
            owner: PrivateChat::of_user(MEMBER),
            name: Some("Член".into()),
        })
        .unwrap();
        tx.send(Input::Command(join_client())).unwrap();
        while ops().len() < 2 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let sent = ops();
        let [
            Op::Send {
                chat,
                thread_id: None,
                text,
                html: Some(html),
                ..
            },
            Op::SendPhoto {
                chat: photo_chat,
                thread_id: None,
                document,
                ..
            },
        ] = sent.as_slice()
        else {
            panic!("{sent:?}");
        };
        assert_eq!(*chat, Chat::Private(owner));
        assert_eq!(*photo_chat, Chat::Private(owner));
        assert!(document.bytes.starts_with(b"\x89PNG"), "a PNG");
        let link = text
            .lines()
            .find(|line| line.starts_with("cctg://"))
            .unwrap();
        assert!(
            html.contains(&format!("<pre>{}</pre>", transcript::escape_html(link))),
            "{html}"
        );
        let hex: String = (0..32u8).map(|byte| format!("{byte:02x}")).collect();
        let code = link.rsplit("&code=").next().unwrap();
        assert_eq!(
            link,
            format!(
                "cctg://join?v=1&agent=hub.example.org%3A47291&hook=hub.example.org%3A47292&pin={hex}&code={code}"
            )
        );
        assert!(devices.join(code, "agent box").is_err(), "no device code");
        let enrolled = devices.join_as(code, "desk", Role::Frontend).unwrap();
        assert_eq!(enrolled.display_name.as_deref(), Some("Анна"));
        while ops().len() < 4 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        drop(tx);
        worker.await.unwrap();
        scheduler.await.unwrap();
        let ops = ops();
        let [
            _,
            _,
            Op::Edit {
                chat: edited,
                message_id: 501,
                text,
                ..
            },
            Op::Delete {
                chat: deleted,
                message_id: 502,
            },
        ] = ops.as_slice()
        else {
            panic!("{ops:?}");
        };
        assert_eq!(*edited, Chat::Private(owner));
        assert_eq!(*deleted, Chat::Private(owner));
        assert_eq!(*text, used_frontend_text(&enrolled.id, "desk"));
        assert_eq!(devices.owner(&enrolled.id), Some(owner));
    }

    /// TASK-097: a member's `/join client` and menu press, the owner's in
    /// the group and the owner with all their clients mint no code.
    #[tokio::test(start_paused = true)]
    async fn join_client_is_an_owners_own_chat_only_and_capped() {
        let dir = TempDir::new("roster-join-client-refused");
        let devices = Devices::open(dir.path(), None).unwrap();
        let member = PrivateChat::of_user(MEMBER);
        let before = codes(&dir);
        let ops = run(
            &devices,
            vec![
                Input::Command(Inbound {
                    chat: Chat::Private(member),
                    sender: member,
                    ..join_client()
                }),
                Input::JoinFrontend {
                    owner: member,
                    name: None,
                },
                Input::Command(Inbound {
                    chat: Chat::GROUP,
                    ..join_client()
                }),
            ],
        )
        .await;
        assert_eq!(codes(&dir), before, "no code minted");
        let sends: Vec<(Chat, &str)> = ops
            .iter()
            .filter_map(|op| match op {
                Op::Send { chat, text, .. } => Some((*chat, text.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            sends,
            [
                (Chat::Private(member), OWNERS_ONLY),
                (Chat::GROUP, FRONTEND_PRIVATE_ONLY)
            ],
            "{ops:?}"
        );
        assert_eq!(ops.len(), 2, "{ops:?}");

        // Eight clients of the owner: a ninth code is refused up front.
        let owner = PrivateChat::of_user(OWNER);
        for index in 0..MAX_FRONTENDS_PER_OWNER {
            let code = devices.mint_frontend_code(owner, "Анна").unwrap();
            devices
                .join_as(&code, &format!("desk {index}"), Role::Frontend)
                .unwrap();
        }
        let before = codes(&dir);
        let ops = run(&devices, vec![Input::Command(join_client())]).await;
        assert_eq!(codes(&dir), before, "no code minted");
        let [
            Op::Send {
                chat,
                text,
                html: None,
                ..
            },
        ] = ops.as_slice()
        else {
            panic!("{ops:?}");
        };
        assert_eq!(*chat, Chat::Private(owner));
        assert_eq!(*text, owner_full_text());
    }

    /// TASK-097: an unused client code expires in its message, and its QR
    /// photo goes.
    #[tokio::test(start_paused = true)]
    async fn an_expired_client_code_says_so_and_deletes_its_qr() {
        let dir = TempDir::new("roster-join-client-expired");
        let devices = Devices::open(dir.path(), None).unwrap();
        let started = tokio::time::Instant::now();
        let ops = run(&devices, vec![Input::Command(join_client())]).await;
        let [
            Op::Send { .. },
            Op::SendPhoto { .. },
            Op::Edit {
                message_id: 501,
                text,
                ..
            },
            Op::Delete {
                message_id: 502, ..
            },
        ] = ops.as_slice()
        else {
            panic!("{ops:?}");
        };
        assert!(started.elapsed() >= CODE_TTL);
        assert_eq!(text, EXPIRED_FRONTEND);
    }

    /// TASK-097: the client link percent-encodes its addresses, has a pin
    /// only with TLS, and the install line stays as it was.
    #[test]
    fn the_client_link_says_how_to_reach_the_hub() {
        let hex: String = (0..32u8).map(|byte| format!("{byte:02x}")).collect();
        let code = "ABCD-EFGH-JKMN-PQRS";
        let v6 = JoinInfo {
            ws: None,
            public: Some(PublicAddrs {
                agent: "[2001:db8::1]:52191".into(),
                hook: "[2001:db8::1]:52192".into(),
            }),
            ..join_info()
        };
        assert_eq!(
            v6.frontend_link(code),
            format!(
                "cctg://join?v=1&agent=%5B2001%3Adb8%3A%3A1%5D%3A52191&hook=%5B2001%3Adb8%3A%3A1%5D%3A52192&pin={hex}&code={code}"
            )
        );
        let plain = JoinInfo {
            ws: None,
            pin: None,
            ..join_info()
        };
        assert_eq!(
            plain.frontend_link(code),
            format!("cctg://join?v=1&agent=127.0.0.1%3A47291&hook=127.0.0.1%3A47292&code={code}")
        );
        let (text, html) = frontend_message(&plain, code);
        assert!(text.contains("только со своей машины"), "{text}");
        assert!(html.contains("&amp;code="), "{html}");
        let (text, _) = frontend_message(&join_info(), code);
        assert!(
            text.contains("клиент будет вашим") && !text.contains("только со своей машины"),
            "{text}"
        );
        assert_eq!(pct("a-Z_0.9~ /é"), "a-Z_0.9~%20%2F%C3%A9");
        let (agent, _) = confirm("0123abcd", "laptop", Role::Agent);
        assert!(agent.contains("Его агенты сразу потеряют связь"), "{agent}");
        let (client, _) = confirm("0123abcd", "desk", Role::Frontend);
        assert!(
            client.starts_with("Отозвать клиент «desk»")
                && client.contains("Клиент сразу потеряет связь"),
            "{client}"
        );
    }

    #[test]
    fn ages_read_as_words() {
        let now = SystemTime::now();
        let ago_by = |secs| ago(now, now - Duration::from_secs(secs));
        assert_eq!(ago_by(5), "только что");
        assert_eq!(ago_by(300), "5 мин назад");
        assert_eq!(ago_by(7200), "2 ч назад");
        assert_eq!(ago_by(200_000), "2 дн назад");
    }
}
