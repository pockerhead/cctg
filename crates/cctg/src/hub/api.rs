//! Thin Telegram Bot API client: one POST per method, narrow response types.
//!
//! The token lives only in the request URL, and in the URL of a file download
//! (`<api>/file/bot<token>/<file_path>`). Every `reqwest::Error` is stripped
//! of its URL before it leaves this module, and response bodies are decoded by
//! hand, so no error value can carry the token.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{StreamExt, stream};
use http_body_util::{BodyStream, Full, StreamBody};
use serde::Deserialize;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde_json::{Value, json};

use super::chat::{Chat, Place};
use super::config::{BotToken, FloodScope, ProxyUrl};
use super::flood::{Attempt, BotKey, Class, Gate, Method, PausePhase, Queue, WaitSource};
use super::scheduler::Limits;

pub const TELEGRAM_API: &str = "https://api.telegram.org";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DOCUMENT_TIMEOUT: Duration = Duration::from_secs(120);
/// Extra time on top of the long-poll timeout before the HTTP request gives up.
const POLL_GRACE: Duration = Duration::from_secs(15);
/// Used only when Telegram answers 429 without `retry_after`.
const FALLBACK_RETRY_AFTER: Duration = Duration::from_secs(5);
const MIN_RETRY_AFTER: Duration = Duration::from_secs(1);

// Keep typed fields for fallback decisions, but never render untrusted
// descriptions, serde values or HTTP sources, even through anyhow chains.
#[derive(thiserror::Error)]
pub enum ApiError {
    #[error("telegram request failed")]
    Http(reqwest::Error),
    #[error("telegram flood control: retry after {0:?}")]
    RetryAfter(Duration),
    /// No request started. Reconsider the job at this monotonic deadline.
    #[error("telegram request deferred before dispatch")]
    Deferred(tokio::time::Instant),
    #[error("telegram error {status}", status = safe_status(*.code))]
    Telegram { code: i64, description: String },
    #[error("unexpected telegram response")]
    Decode(serde_json::Error),
}

fn safe_status(code: i64) -> i64 {
    if (100..=599).contains(&code) { code } else { 0 }
}

impl fmt::Debug for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl ApiError {
    fn http(error: reqwest::Error) -> Self {
        Self::Http(error.without_url())
    }
}

#[derive(Debug, Deserialize)]
struct Envelope<T> {
    #[serde(default)]
    ok: bool,
    result: Option<T>,
    #[serde(default)]
    error_code: Option<i64>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    parameters: Option<ResponseParameters>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ResponseParameters {
    retry_after: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct User {
    pub id: i64,
    pub is_bot: bool,
    pub username: Option<String>,
    pub first_name: Option<String>,
    /// With the first name, signs a share line (TASK-064).
    pub last_name: Option<String>,
    /// The bot has topics in private chats (Threaded Mode in @BotFather);
    /// only `getMe` says it (Bot API 9.3, TASK-063).
    pub has_topics_enabled: bool,
    /// Users may create and delete topics in their private chat with the
    /// bot; only `getMe` says it (Bot API 9.4).
    pub allows_users_to_create_topics: bool,
}

/// The chat of a message as Telegram describes it.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct MessageChat {
    pub id: i64,
    /// `private`, `group`, `supergroup` or `channel`.
    #[serde(rename = "type")]
    pub kind: String,
    /// A group's title (TASK-069); never logged.
    pub title: Option<String>,
    /// A supergroup with topics.
    pub is_forum: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Message {
    pub message_id: i64,
    pub message_thread_id: Option<i64>,
    pub is_topic_message: bool,
    /// Boxed: keeps `Message` (a scheduler `Outcome`) small.
    pub from: Option<Box<User>>,
    pub chat: MessageChat,
    pub text: Option<String>,
    /// In a forum topic every message that is not an explicit reply points
    /// at the topic root (the `forum_topic_created` message). Boxed: it
    /// keeps `Message` (a scheduler `Outcome`) small.
    pub reply_to_message: Option<Box<MessageRef>>,
    /// The part of the replied message the user selected (`TextQuote`).
    pub quote: Option<TextQuote>,
    /// Present on a forwarded message: who wrote it first (TASK-081: a
    /// forward in an owner's General adds that person). Boxed: it keeps
    /// `Message` small.
    pub forward_origin: Option<Box<MessageOrigin>>,
    pub forum_topic_created: Option<IgnoredAny>,
    pub forum_topic_edited: Option<IgnoredAny>,
    pub forum_topic_closed: Option<IgnoredAny>,
    pub forum_topic_reopened: Option<IgnoredAny>,
    /// A `pinned_message` service message: the message that was pinned.
    pub pinned_message: Option<MessageRef>,
    /// The file of the message and its caption (TASK-032), a rich message's
    /// blocks (TASK-079), and the sendMediaGroup receipt. Boxed: a sent
    /// message in every scheduler answer stays small.
    #[serde(flatten)]
    pub media: Box<MessageMedia>,
}

/// Which messages a `sendMediaGroup` answer carried (TASK-128): the
/// requested count and, per requested position, its own positive id, or 0
/// for no id / a shared (duplicate) id. An empty `ids` means the answer did
/// not match the request at all, so no position can be trusted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AlbumReceipt {
    pub expected: usize,
    pub ids: Vec<i64>,
}

/// The author of a forwarded message (`MessageOrigin`), only what the hub
/// reads: `user` with `sender_user`, `hidden_user` with a name alone (the
/// person hides their account in forwards), or `chat` / `channel`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct MessageOrigin {
    #[serde(rename = "type")]
    pub kind: String,
    pub sender_user: Option<User>,
    pub sender_user_name: Option<String>,
}

/// The file fields of a message, and its rich content.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct MessageMedia {
    /// A rich message (TASK-079: Telegram Desktop 7.x sends them) has no
    /// `text`, only these blocks (`RichMessage`).
    pub rich_message: Option<Value>,
    /// The words that came with a file.
    pub caption: Option<String>,
    /// The album the file belongs to: its files come as messages of their
    /// own, the caption on one of them (TASK-077).
    pub media_group_id: Option<String>,
    /// Every size of a photo, the largest usually last.
    pub photo: Option<Vec<PhotoSize>>,
    /// A GIF or a silent video; Telegram also fills `document` for it.
    pub animation: Option<FileInfo>,
    pub document: Option<FileInfo>,
    pub video: Option<FileInfo>,
    pub voice: Option<FileInfo>,
    pub audio: Option<FileInfo>,
    /// Receipt of `sendMediaGroup` by requested position (TASK-128). Built
    /// only from our own request/response; never read from JSON or from an
    /// incoming update.
    #[serde(skip)]
    pub album: Option<AlbumReceipt>,
}

/// The fields of `Document`, `Video`, `Voice`, `Audio` and `Animation` the
/// hub reads.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct FileInfo {
    pub file_id: String,
    pub file_name: Option<String>,
    pub file_size: Option<u64>,
    /// Seconds, as the sender set it (read for voice messages, TASK-085).
    pub duration: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct PhotoSize {
    pub file_id: String,
    pub width: u64,
    pub height: u64,
    pub file_size: Option<u64>,
}

/// A `getFile` answer: where to download the file.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct File {
    pub file_size: Option<u64>,
    pub file_path: Option<String>,
}

/// What Telegram answers when a bot asks for a file bigger than it may
/// download; a download past the limit fails the same way.
pub const FILE_TOO_BIG: &str = "Bad Request: file is too big";

impl ApiError {
    /// The file is bigger than a bot may download.
    pub fn is_too_big(&self) -> bool {
        matches!(self, Self::Telegram { code: 400, description } if description.to_ascii_lowercase().contains("file is too big"))
    }

    /// A 400 about the picture itself (`PHOTO_INVALID_DIMENSIONS`,
    /// `IMAGE_PROCESS_FAILED`, ...): the same file may still go as a
    /// document. A missing topic or chat is not one.
    pub fn is_photo_refusal(&self) -> bool {
        matches!(self, Self::Telegram { code: 400, description } if {
            let description = description.to_ascii_uppercase();
            description.contains("PHOTO") || description.contains("IMAGE")
        })
    }
}

/// The receipt of a `sendMediaGroup` answer (TASK-128): usable only when
/// the array has exactly the requested length; positions with a missing,
/// non-positive or duplicated id are 0 (`unknown`).
fn album_receipt(expected: usize, messages: &[Message]) -> AlbumReceipt {
    if messages.is_empty() || messages.len() != expected {
        return AlbumReceipt {
            expected,
            ids: Vec::new(),
        };
    }
    let raw: Vec<i64> = messages.iter().map(|message| message.message_id).collect();
    let ids = raw
        .iter()
        .map(|&id| {
            if id > 0 && raw.iter().filter(|&&other| other == id).count() == 1 {
                id
            } else {
                0
            }
        })
        .collect();
    AlbumReceipt { expected, ids }
}

impl Message {
    /// The sendMediaGroup receipt, when one was built for this message.
    pub fn album(&self) -> Option<&AlbumReceipt> {
        self.media.album.as_ref()
    }
}

/// The id and the words of a message another message refers to.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct MessageRef {
    pub message_id: i64,
    pub text: Option<String>,
    pub caption: Option<String>,
    /// A rich message has no `text` (TASK-075 probe R2c); read for the reply
    /// quote. Boxed: `MessageRef` is twice in `Message`, a scheduler `Outcome`.
    pub rich_message: Option<Box<Value>>,
    /// Who wrote it: a reply to the bot's own message addresses the agent
    /// (TASK-077).
    pub from: Option<RefSender>,
}

/// The sender of a referred message: only its id.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default)]
pub struct RefSender {
    pub id: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct TextQuote {
    pub text: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct CallbackQuery {
    pub id: String,
    pub from: Option<User>,
    pub data: Option<String>,
    /// May be an `InaccessibleMessage` (`date: 0`); only the shared fields are read.
    pub message: Option<Message>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Update {
    pub update_id: i64,
    pub message: Option<Message>,
    pub callback_query: Option<CallbackQuery>,
    /// The bot's own membership in a chat changed (TASK-069).
    pub my_chat_member: Option<ChatMemberUpdated>,
}

/// A change of a chat member (`my_chat_member`): only the fields the hub
/// reads.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ChatMemberUpdated {
    pub chat: MessageChat,
    /// Who made the change.
    pub from: Option<User>,
    pub new_chat_member: ChatMember,
}

/// The fields of a `getChat` answer the hub reads (TASK-069).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ChatInfo {
    /// `private`, `group`, `supergroup` or `channel`.
    #[serde(rename = "type")]
    pub kind: String,
    pub title: Option<String>,
    pub is_forum: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct ChatMember {
    pub status: String,
    pub can_manage_topics: bool,
    pub can_delete_messages: bool,
    pub can_pin_messages: bool,
    /// A `restricted` member is in the chat only with this set.
    pub is_member: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ForumTopic {
    pub message_thread_id: i64,
    pub name: String,
    pub icon_custom_emoji_id: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Sticker {
    pub custom_emoji_id: Option<String>,
    pub emoji: Option<String>,
}

/// A document for `sendDocument`.
#[derive(Debug, Clone)]
pub struct Document {
    pub file_name: String,
    /// An immutable range of the original upload, shared by every destination
    /// and attempt, including the HTTP body. Never materialize it as a Vec.
    pub bytes: Bytes,
    pub caption: Option<String>,
}

// One process-wide 2 MiB share of the 8 MiB auxiliary budget, not one per
// chat/client. Reserve 512 KiB per form before serialization. At most ten
// 1024-character captions (<= 60 KiB JSON-escaped), ten 1 KiB names and
// small fixed fields, with room for JSON growth, headers and transport
// staging. The source files have their own reservation in Slots.
pub(super) const MULTIPART_BYTES: usize = 2 << 20;
const FORM_BYTES: usize = 512 << 10;
const FILE_FRAME: usize = 16 << 10;
static FORMS: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(MULTIPART_BYTES / FORM_BYTES);

fn reserve_form(items: &[Document]) -> Result<tokio::sync::SemaphorePermit<'static>, ApiError> {
    if items.len() > crate::wire::MAX_ALBUM
        || items.iter().any(|item| {
            item.file_name.len() > 1024
                || item
                    .caption
                    .as_deref()
                    .is_some_and(|s| s.chars().nth(1024).is_some())
        })
    {
        return Err(ApiError::Telegram {
            code: 0,
            description: "multipart metadata too large".into(),
        });
    }
    // No HTTP admission or additional queued task when every form is held.
    FORMS
        .try_acquire()
        .map_err(|_| ApiError::Deferred(tokio::time::Instant::now() + Duration::from_millis(250)))
}

impl Document {
    fn part(&self) -> reqwest::multipart::Part {
        let bytes = self.bytes.clone();
        let len = bytes.len();
        // A single large frame may be flattened by a non-vectored HTTP/TLS
        // writer. Hand it bounded slices lazily, preserving Content-Length.
        let frames = stream::iter((0..len).step_by(FILE_FRAME)).flat_map(move |start| {
            BodyStream::new(Full::new(bytes.slice(start..(start + FILE_FRAME).min(len))))
        });
        let body = reqwest::Body::wrap(StreamBody::new(frames));
        reqwest::multipart::Part::stream_with_length(body, len as u64)
            .file_name(self.file_name.clone())
    }
}

/// How far back [`Floods`] counts.
pub const FLOOD_WINDOW: Duration = Duration::from_secs(24 * 3600);
/// Flood answers [`Floods`] remembers at most; the oldest go first.
const MAX_FLOODS: usize = 4096;

/// The 429 answers of the last [`FLOOD_WINDOW`] (TASK-074: the Hub tab of
/// the menu shows them). Cheap to clone: the clones share the count.
#[derive(Clone, Default)]
pub struct Floods(Arc<Mutex<VecDeque<Instant>>>);

impl fmt::Debug for Floods {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Floods { .. }")
    }
}

impl Floods {
    /// One more 429 at `now`.
    pub fn note(&self, now: Instant) {
        let mut floods = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        forget_old(&mut floods, now);
        if floods.len() >= MAX_FLOODS {
            floods.pop_front();
        }
        floods.push_back(now);
    }

    /// The 429 answers of the [`FLOOD_WINDOW`] before `now`.
    pub fn count(&self, now: Instant) -> usize {
        let mut floods = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        forget_old(&mut floods, now);
        floods.len()
    }
}

/// Drops the marks older than [`FLOOD_WINDOW`] before `now`.
fn forget_old(floods: &mut VecDeque<Instant>, now: Instant) {
    while floods
        .front()
        .is_some_and(|at| now.saturating_duration_since(*at) > FLOOD_WINDOW)
    {
        floods.pop_front();
    }
}

/// Bot API client of one bot; every call names its [`Chat`], which carries
/// its id (TASK-061, TASK-069).
#[derive(Clone)]
pub struct BotApi {
    pub(super) gate: Gate,
    queue: Queue,
    bootstrap: bool,
    destination: Option<Class>,
    http: reqwest::Client,
    /// `<api>/bot<token>`; never logged, see the manual `Debug`.
    base: Arc<str>,
    /// `<api>/file/bot<token>`, for downloads; never logged either.
    file_base: Arc<str>,
    /// The 429 answers of every call (TASK-074).
    floods: Floods,
}

// A poll can be dropped at any body-read await. Keep the known refusal
// durable independently of the caller and finalize it exactly once on drop.
struct Pending429<'a> {
    api: &'a BotApi,
    attempt: Attempt,
    received: tokio::time::Instant,
    wait: Duration,
}

impl Drop for Pending429<'_> {
    fn drop(&mut self) {
        self.api.gate.apply_pause(
            self.attempt,
            self.wait,
            self.received,
            PausePhase::FinishBody,
        );
        self.api.floods.note(Instant::now());
    }
}

impl fmt::Debug for BotApi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BotApi { .. }")
    }
}

impl BotApi {
    pub fn new(token: &BotToken) -> Result<Self, ApiError> {
        Self::with_api_url(TELEGRAM_API, token, None)
    }

    /// Same as [`BotApi::new`] against another Bot API server (tests, local
    /// server); `proxy`: the env file's proxy ([`super::config::Config::proxy`]).
    pub fn with_api_url(
        api_url: &str,
        token: &BotToken,
        proxy: Option<&ProxyUrl>,
    ) -> Result<Self, ApiError> {
        Self::configured(
            api_url,
            token,
            proxy,
            FloodScope::Auto,
            Limits::default(),
            Limits::private(),
        )
    }

    pub(super) fn configured(
        api_url: &str,
        token: &BotToken,
        proxy: Option<&ProxyUrl>,
        scope: FloodScope,
        group: Limits,
        private: Limits,
    ) -> Result<Self, ApiError> {
        // Config validates this prefix. It keys limits, not authentication.
        let id = token
            .expose()
            .split_once(':')
            .and_then(|(id, _)| id.parse().ok())
            .ok_or_else(|| ApiError::Telegram {
                code: 0,
                description: "invalid bot identity".into(),
            })?;
        let mut builder = reqwest::Client::builder()
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(Duration::from_secs(10));
        if let Some(proxy) = proxy {
            // An explicit proxy turns reqwest's environment proxies off; there
            // are none then (config::proxy_in_env).
            builder = builder.proxy(reqwest::Proxy::https(proxy.expose()).map_err(ApiError::http)?);
        }
        let http = builder.build().map_err(ApiError::http)?;
        let api_url = api_url.trim_end_matches('/');
        Ok(Self {
            http,
            gate: Gate::new(BotKey(id), scope, group, private),
            queue: Queue::default(),
            bootstrap: false,
            destination: None,
            base: format!("{api_url}/bot{}", token.expose()).into(),
            file_base: format!("{api_url}/file/bot{}", token.expose()).into(),
            floods: Floods::default(),
        })
    }

    /// Also covers queued replies and cleanup work restored from before a mode switch.
    pub(super) fn restrict(mut self, class: Class) -> Self {
        self.destination = Some(class);
        self
    }

    /// The count of this client's 429 answers (TASK-074).
    pub fn floods(&self) -> Floods {
        self.floods.clone()
    }

    /// Share the client, bot identity and gate, but never a mutable request
    /// context across concurrent calls.
    pub(super) fn queued(&self, queue: Queue) -> Self {
        Self {
            queue,
            ..self.clone()
        }
    }

    /// Only for identity and group verification probes. This bypasses the
    /// verification fence, not a single rate or storage check.
    pub(super) fn verifier(&self) -> Self {
        Self {
            bootstrap: true,
            ..self.clone()
        }
    }

    async fn committed<T>(
        &self,
        attempt: Attempt,
        result: Result<T, ApiError>,
        pending: Option<Pending429<'_>>,
    ) -> Result<T, ApiError> {
        let result = if let Some(mut pending) = pending {
            if let Err(ApiError::RetryAfter(wait)) = &result {
                pending.wait = *wait;
                pending.attempt.wait_source = attempt.wait_source;
                // A relative header starts at header receipt, not after a slow body.
                if !matches!(attempt.wait_source, WaitSource::Header) {
                    pending.received = tokio::time::Instant::now();
                }
            }
            drop(pending);
            result
        } else {
            self.noted(attempt, result)
        };
        if matches!(result, Err(ApiError::RetryAfter(_))) {
            self.gate.flush().await;
            if self.gate.failed() {
                return Err(ApiError::Deferred(
                    tokio::time::Instant::now() + Duration::from_secs(86_400),
                ));
            }
        }
        result
    }

    fn noted<T>(&self, attempt: Attempt, result: Result<T, ApiError>) -> Result<T, ApiError> {
        if let Err(ApiError::RetryAfter(wait)) = &result {
            self.gate.pause(attempt, *wait);
            self.floods.note(Instant::now());
        } else if result.is_ok() {
            self.gate.succeeded(attempt);
        }
        result
    }

    fn begin_429(&self, attempt: Attempt, header: Duration) -> Pending429<'_> {
        let received = tokio::time::Instant::now();
        // A valid JSON hint may be shorter than the malformed-body fallback.
        self.gate.apply_pause(
            attempt,
            header.max(MIN_RETRY_AFTER),
            received,
            PausePhase::Headers,
        );
        let mut attempt = attempt;
        attempt.wait_source = if header > FALLBACK_RETRY_AFTER {
            WaitSource::Header
        } else {
            WaitSource::Fallback
        };
        Pending429 {
            api: self,
            attempt,
            received,
            wait: header.max(FALLBACK_RETRY_AFTER),
        }
    }

    async fn start(
        &self,
        method: Method,
        chat: Option<Chat>,
        request: reqwest::RequestBuilder,
    ) -> Result<(Attempt, reqwest::Response, Duration, Option<Pending429<'_>>), ApiError> {
        if let (Some(allowed), Some(_)) = (self.destination, chat)
            && Class::from(chat) != allowed
        {
            return Err(ApiError::Telegram {
                code: 400,
                description: "chat disabled for this bot".into(),
            });
        }
        let request = request.build().map_err(ApiError::http)?;
        let attempt = self
            .gate
            .admit(method, chat, self.queue, self.bootstrap)
            .await?;
        let response = self.http.execute(request).await.map_err(ApiError::http)?;
        let header = retry_header(&response);
        let pending = (response.status().as_u16() == 429).then(|| self.begin_429(attempt, header));
        #[cfg(test)]
        let _ = tests::HEADERS.try_with(|seen| seen.notify_one());
        Ok((attempt, response, header, pending))
    }

    async fn post<T: DeserializeOwned>(
        &self,
        method: Method,
        chat: Option<Chat>,
        request: reqwest::RequestBuilder,
    ) -> Result<T, ApiError> {
        let (mut attempt, response, header, pending) = self.start(method, chat, request).await?;
        let result = decode(response, header, &mut attempt.wait_source).await;
        self.committed(attempt, result, pending).await
    }

    /// The Bot API `chat_id` of `chat`; only request bodies carry it.
    fn id_of(&self, chat: Chat) -> i64 {
        match chat {
            Chat::Group(group) => group.expose(),
            Chat::Private(private) => private.expose(),
        }
    }

    pub async fn get_me(&self) -> Result<User, ApiError> {
        self.call(Method::GetMe, None, json!({}), None).await
    }

    pub async fn get_chat_member(&self, chat: Chat, user_id: i64) -> Result<ChatMember, ApiError> {
        let body = json!({ "chat_id": self.id_of(chat), "user_id": user_id });
        self.call(Method::GetChatMember, Some(chat), body, None)
            .await
    }

    /// `getChat` (TASK-069): a group's kind, title and topics.
    pub async fn get_chat(&self, chat: Chat) -> Result<ChatInfo, ApiError> {
        let body = json!({ "chat_id": self.id_of(chat) });
        self.call(Method::GetChat, Some(chat), body, None).await
    }

    /// `leaveChat` (TASK-069): the bot leaves a group.
    pub async fn leave_chat(&self, chat: Chat) -> Result<bool, ApiError> {
        let body = json!({ "chat_id": self.id_of(chat) });
        self.call(Method::LeaveChat, Some(chat), body, None).await
    }

    /// Long polling. Returns raw updates so that one malformed update cannot
    /// fail the whole batch; see `updates::route_batch`.
    pub async fn get_updates(
        &self,
        offset: Option<i64>,
        timeout: Duration,
    ) -> Result<Vec<Value>, ApiError> {
        self.call(
            Method::GetUpdates,
            None,
            updates_body(offset, timeout),
            Some(timeout + POLL_GRACE),
        )
        .await
    }

    /// `parse_mode`: `Some("HTML")` sends `text` as Telegram HTML; `None` as plain text.
    /// `reply_to`: the message this one answers; Telegram refuses the send
    /// when that message is gone.
    /// `notify: false` sends it with `disable_notification` (no sound).
    pub async fn send_message(
        &self,
        place: Place,
        text: &str,
        reply_markup: Option<&Value>,
        parse_mode: Option<&str>,
        reply_to: Option<i64>,
        notify: bool,
    ) -> Result<Message, ApiError> {
        let mut body = json!({ "chat_id": self.id_of(place.chat), "text": text });
        if !notify {
            body["disable_notification"] = json!(true);
        }
        if let Some(thread_id) = place.thread {
            body["message_thread_id"] = json!(thread_id);
        }
        if let Some(reply_to) = reply_to {
            body["reply_parameters"] = json!({ "message_id": reply_to });
        }
        if let Some(parse_mode) = parse_mode {
            body["parse_mode"] = json!(parse_mode);
        }
        if let Some(markup) = reply_markup {
            body["reply_markup"] = markup.clone();
        }
        self.call(Method::SendMessage, Some(place.chat), body, None)
            .await
    }

    /// `sendRichMessage` (TASK-075): `markdown` as `rich_message.markdown`;
    /// the other arguments as in [`Self::send_message`].
    pub async fn send_rich_message(
        &self,
        place: Place,
        markdown: &str,
        reply_markup: Option<&Value>,
        reply_to: Option<i64>,
        notify: bool,
    ) -> Result<Message, ApiError> {
        let mut body = json!({
            "chat_id": self.id_of(place.chat),
            "rich_message": { "markdown": markdown },
        });
        if !notify {
            body["disable_notification"] = json!(true);
        }
        if let Some(thread_id) = place.thread {
            body["message_thread_id"] = json!(thread_id);
        }
        if let Some(reply_to) = reply_to {
            body["reply_parameters"] = json!({ "message_id": reply_to });
        }
        if let Some(markup) = reply_markup {
            body["reply_markup"] = markup.clone();
        }
        self.call(Method::SendRichMessage, Some(place.chat), body, None)
            .await
    }

    /// `parse_mode`: as in [`Self::send_message`].
    pub async fn edit_message_text(
        &self,
        chat: Chat,
        message_id: i64,
        text: &str,
        parse_mode: Option<&str>,
        reply_markup: Option<&Value>,
    ) -> Result<(), ApiError> {
        let mut body =
            json!({ "chat_id": self.id_of(chat), "message_id": message_id, "text": text });
        if let Some(parse_mode) = parse_mode {
            body["parse_mode"] = json!(parse_mode);
        }
        if let Some(markup) = reply_markup {
            body["reply_markup"] = markup.clone();
        }
        self.call::<IgnoredAny>(Method::EditMessageText, Some(chat), body, None)
            .await
            .map(drop)
    }

    /// `editMessageText` with `rich_message` (TASK-075): the message's whole
    /// new text as rich markdown.
    pub async fn edit_message_rich(
        &self,
        chat: Chat,
        message_id: i64,
        markdown: &str,
        reply_markup: Option<&Value>,
    ) -> Result<(), ApiError> {
        let mut body = json!({
            "chat_id": self.id_of(chat),
            "message_id": message_id,
            "rich_message": { "markdown": markdown },
        });
        if let Some(markup) = reply_markup {
            body["reply_markup"] = markup.clone();
        }
        self.call::<IgnoredAny>(Method::EditMessageText, Some(chat), body, None)
            .await
            .map(drop)
    }

    /// `notify`: as in [`Self::send_message`].
    pub async fn send_document(
        &self,
        place: Place,
        document: &Document,
        notify: bool,
        reply_to: Option<i64>,
    ) -> Result<Message, ApiError> {
        self.send_file(
            Method::SendDocument,
            "document",
            place,
            document,
            notify,
            reply_to,
        )
        .await
    }

    /// `sendPhoto` of a JPEG, PNG or WebP of at most 10 MB (TASK-032).
    pub async fn send_photo(
        &self,
        place: Place,
        document: &Document,
        notify: bool,
    ) -> Result<Message, ApiError> {
        self.send_file(Method::SendPhoto, "photo", place, document, notify, None)
            .await
    }

    /// `sendMediaGroup` (TASK-059): 2-10 files as one album, all photos
    /// (`photos`) or all documents, which Telegram never mixes; each file is
    /// the multipart field `file<i>`, named by `attach://file<i>`. Answers
    /// the first message of the album.
    pub async fn send_media_group(
        &self,
        place: Place,
        items: &[Document],
        photos: bool,
        notify: bool,
    ) -> Result<Message, ApiError> {
        let _form = reserve_form(items)?;
        let kind = if photos { "photo" } else { "document" };
        let mut media = Vec::with_capacity(items.len());
        let mut form =
            reqwest::multipart::Form::new().text("chat_id", self.id_of(place.chat).to_string());
        for (index, item) in items.iter().enumerate() {
            let field = format!("file{index}");
            let mut entry = json!({ "type": kind, "media": format!("attach://{field}") });
            if let Some(caption) = &item.caption {
                entry["caption"] = json!(caption);
            }
            media.push(entry);
            form = form.part(field, item.part());
        }
        form = form.text("media", Value::Array(media).to_string());
        if !notify {
            form = form.text("disable_notification", "true");
        }
        if let Some(thread_id) = place.thread {
            form = form.text("message_thread_id", thread_id.to_string());
        }
        let method = Method::SendMediaGroup;
        let request = self
            .http
            .post(format!("{}/{}", self.base, method.name()))
            .multipart(form)
            .timeout(DOCUMENT_TIMEOUT);
        let messages: Vec<Message> = self.post(method, Some(place.chat), request).await?;
        let mut first = messages.first().cloned().unwrap_or_default();
        first.media.album = Some(album_receipt(items.len(), &messages));
        Ok(first)
    }

    /// One multipart upload: the bytes as field `field` of `method`.
    async fn send_file(
        &self,
        method: Method,
        field: &str,
        place: Place,
        document: &Document,
        notify: bool,
        reply_to: Option<i64>,
    ) -> Result<Message, ApiError> {
        let _form = reserve_form(std::slice::from_ref(document))?;
        let mut form = reqwest::multipart::Form::new()
            .text("chat_id", self.id_of(place.chat).to_string())
            .part(field.to_owned(), document.part());
        if !notify {
            form = form.text("disable_notification", "true");
        }
        if let Some(thread_id) = place.thread {
            form = form.text("message_thread_id", thread_id.to_string());
        }
        if let Some(id) = reply_to {
            form = form.text(
                "reply_parameters",
                serde_json::json!({"message_id": id}).to_string(),
            );
        }
        if let Some(caption) = &document.caption {
            form = form.text("caption", caption.clone());
        }
        let request = self
            .http
            .post(format!("{}/{}", self.base, method.name()))
            .multipart(form)
            .timeout(DOCUMENT_TIMEOUT);
        self.post(method, Some(place.chat), request).await
    }

    /// `getFile`: where a file of a message can be downloaded.
    pub async fn get_file(&self, file_id: &str) -> Result<File, ApiError> {
        self.call(Method::GetFile, None, json!({ "file_id": file_id }), None)
            .await
    }

    /// Downloads a file by its `getFile` path; more than `limit` bytes fail
    /// as [`FILE_TOO_BIG`]. Errors never carry the URL.
    pub async fn download(&self, file_path: &str, limit: u64) -> Result<Vec<u8>, ApiError> {
        let too_big = || ApiError::Telegram {
            code: 400,
            description: FILE_TOO_BIG.to_owned(),
        };
        let request = self
            .http
            .get(format!(
                "{}/{}",
                self.file_base,
                file_path.trim_start_matches('/')
            ))
            .timeout(DOCUMENT_TIMEOUT);
        let (mut attempt, mut response, header, pending) =
            self.start(Method::Download, None, request).await?;
        let status = response.status();
        if !status.is_success() {
            // Bound even an error page returned by the file server.
            let mut body = Vec::new();
            while let Ok(Some(piece)) = response.chunk().await {
                if body.len() + piece.len() > 16 * 1024 {
                    break;
                }
                body.extend_from_slice(&piece);
            }
            let error = match response_result::<IgnoredAny>(
                status.as_u16(),
                &body,
                header,
                &mut attempt.wait_source,
            ) {
                Err(error @ ApiError::RetryAfter(_)) => error,
                _ => ApiError::Telegram {
                    code: i64::from(status.as_u16()),
                    description: "file download failed".to_owned(),
                },
            };
            return self.committed(attempt, Err(error), pending).await;
        }
        if response
            .content_length()
            .is_some_and(|length| length > limit)
        {
            return Err(too_big());
        }
        let mut bytes = Vec::new();
        while let Some(piece) = response.chunk().await.map_err(ApiError::http)? {
            if bytes.len() as u64 + piece.len() as u64 > limit {
                return Err(too_big());
            }
            bytes.extend_from_slice(&piece);
        }
        Ok(bytes)
    }

    /// Replaces the bot's reaction on a message with one emoji from the Bot
    /// API list (`👀`, `✍` are in it; bots set at most one reaction).
    pub async fn set_message_reaction(
        &self,
        chat: Chat,
        message_id: i64,
        emoji: &str,
    ) -> Result<(), ApiError> {
        let body = json!({
            "chat_id": self.id_of(chat),
            "message_id": message_id,
            "reaction": [{ "type": "emoji", "emoji": emoji }],
        });
        self.call::<IgnoredAny>(Method::SetMessageReaction, Some(chat), body, None)
            .await
            .map(drop)
    }

    /// Pins one message without a notification (the menu in the General of
    /// a private chat, TASK-073; a private chat needs no right for it).
    pub async fn pin_chat_message(&self, chat: Chat, message_id: i64) -> Result<(), ApiError> {
        let body = json!({
            "chat_id": self.id_of(chat),
            "message_id": message_id,
            "disable_notification": true,
        });
        self.call::<IgnoredAny>(Method::PinChatMessage, Some(chat), body, None)
            .await
            .map(drop)
    }

    /// Unpins one message (the pinned status message of a hub before
    /// TASK-062).
    pub async fn unpin_chat_message(&self, chat: Chat, message_id: i64) -> Result<(), ApiError> {
        let body = json!({ "chat_id": self.id_of(chat), "message_id": message_id });
        self.call::<IgnoredAny>(Method::UnpinChatMessage, Some(chat), body, None)
            .await
            .map(drop)
    }

    pub async fn delete_message(&self, chat: Chat, message_id: i64) -> Result<(), ApiError> {
        let body = json!({ "chat_id": self.id_of(chat), "message_id": message_id });
        self.call::<IgnoredAny>(Method::DeleteMessage, Some(chat), body, None)
            .await
            .map(drop)
    }

    pub async fn answer_callback_query(
        &self,
        query_id: &str,
        text: Option<&str>,
    ) -> Result<(), ApiError> {
        let mut body = json!({ "callback_query_id": query_id });
        if let Some(text) = text {
            body["text"] = json!(text);
        }
        self.call::<IgnoredAny>(Method::AnswerCallbackQuery, None, body, None)
            .await
            .map(drop)
    }

    pub async fn create_forum_topic(
        &self,
        chat: Chat,
        name: &str,
        icon_custom_emoji_id: Option<&str>,
    ) -> Result<ForumTopic, ApiError> {
        let mut body = json!({ "chat_id": self.id_of(chat), "name": name });
        if let Some(icon) = icon_custom_emoji_id {
            body["icon_custom_emoji_id"] = json!(icon);
        }
        self.call(Method::CreateForumTopic, Some(chat), body, None)
            .await
    }

    pub async fn edit_forum_topic(
        &self,
        chat: Chat,
        thread_id: i64,
        name: Option<&str>,
        icon_custom_emoji_id: Option<&str>,
    ) -> Result<(), ApiError> {
        let mut body = json!({ "chat_id": self.id_of(chat), "message_thread_id": thread_id });
        if let Some(name) = name {
            body["name"] = json!(name);
        }
        if let Some(icon) = icon_custom_emoji_id {
            body["icon_custom_emoji_id"] = json!(icon);
        }
        self.call::<IgnoredAny>(Method::EditForumTopic, Some(chat), body, None)
            .await
            .map(drop)
    }

    /// Deletes the topic with all its messages (TASK-064); in the group the
    /// bot needs `can_delete_messages`.
    pub async fn delete_forum_topic(&self, chat: Chat, thread_id: i64) -> Result<(), ApiError> {
        let body = json!({ "chat_id": self.id_of(chat), "message_thread_id": thread_id });
        self.call::<IgnoredAny>(Method::DeleteForumTopic, Some(chat), body, None)
            .await
            .map(drop)
    }

    pub async fn get_forum_topic_icon_stickers(&self) -> Result<Vec<Sticker>, ApiError> {
        self.call(Method::GetForumTopicIconStickers, None, json!({}), None)
            .await
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        chat: Option<Chat>,
        body: Value,
        timeout: Option<Duration>,
    ) -> Result<T, ApiError> {
        let mut request = self
            .http
            .post(format!("{}/{}", self.base, method.name()))
            .json(&body);
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        self.post(method, chat, request).await
    }
}

/// The body of `getUpdates`: `my_chat_member` tells the hub it was added
/// to or removed from a group (TASK-069).
fn updates_body(offset: Option<i64>, timeout: Duration) -> Value {
    let mut body = json!({
        "timeout": timeout.as_secs(),
        "allowed_updates": ["message", "callback_query", "my_chat_member"],
    });
    if let Some(offset) = offset {
        body["offset"] = json!(offset);
    }
    body
}

fn retry_header(response: &reqwest::Response) -> Duration {
    response
        .headers()
        .get_all(reqwest::header::RETRY_AFTER)
        .iter()
        .filter_map(|value| {
            let value = value.to_str().ok()?.trim();
            if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
                return Some(Duration::from_secs(value.parse().unwrap_or(u64::MAX)));
            }
            httpdate::parse_http_date(value)
                .ok()?
                .duration_since(std::time::SystemTime::now())
                .ok()
        })
        .max()
        .unwrap_or_default()
}

async fn decode<T: DeserializeOwned>(
    response: reqwest::Response,
    header: Duration,
    source: &mut WaitSource,
) -> Result<T, ApiError> {
    let status = response.status().as_u16();
    let bytes = match response.bytes().await {
        Ok(body) => body,
        Err(_) if status == 429 => return response_result(status, &[], header, source),
        Err(error) => return Err(ApiError::http(error)),
    };
    response_result(status, &bytes, header, source)
}

fn response_result<T: DeserializeOwned>(
    status: u16,
    body: &[u8],
    header: Duration,
    source: &mut WaitSource,
) -> Result<T, ApiError> {
    *source = WaitSource::Fallback;
    match parse_body(status, body, source) {
        Err(ApiError::RetryAfter(wait)) if header > wait => {
            *source = WaitSource::Header;
            Err(ApiError::RetryAfter(header))
        }
        other => other,
    }
}

fn parameter_wait(seconds: u64, source: &mut WaitSource) -> Duration {
    let wait = Duration::from_secs(seconds);
    *source = if wait < MIN_RETRY_AFTER {
        WaitSource::Minimum
    } else {
        WaitSource::Parameters
    };
    wait.max(MIN_RETRY_AFTER)
}

fn retry_hint(body: &[u8], source: &mut WaitSource) -> Option<Duration> {
    #[derive(Deserialize)]
    struct Hint {
        error_code: Option<Value>,
        parameters: Option<Value>,
    }
    let hint = serde_json::from_slice::<Hint>(body).ok()?;
    if let Some(seconds) = hint.parameters.as_ref().and_then(|p| p.get("retry_after")) {
        if let Some(n) = seconds.as_u64() {
            return Some(parameter_wait(n, source));
        }
        if seconds.as_f64().is_some_and(|n| n >= u64::MAX as f64) {
            *source = WaitSource::Parameters;
            return Some(Duration::MAX);
        }
    }
    (hint.error_code.and_then(|code| code.as_i64()) == Some(429)).then_some(FALLBACK_RETRY_AFTER)
}

/// Maps a Bot API response body to a result. Pure, so it is unit-tested.
#[cfg(test)]
fn parse_envelope<T: DeserializeOwned>(status: u16, body: &[u8]) -> Result<T, ApiError> {
    response_result(status, body, Duration::ZERO, &mut WaitSource::Fallback)
}

fn parse_body<T: DeserializeOwned>(
    status: u16,
    body: &[u8],
    source: &mut WaitSource,
) -> Result<T, ApiError> {
    let envelope: Envelope<T> = match serde_json::from_slice(body) {
        Ok(envelope) => envelope,
        // An invalid result/description or an overflowing JSON integer must
        // not erase an independent flood hint. Never pass the body on.
        Err(error) => {
            if let Some(wait) = retry_hint(body, source) {
                return Err(ApiError::RetryAfter(wait));
            }
            if status == 429 {
                return Err(ApiError::RetryAfter(FALLBACK_RETRY_AFTER));
            }
            if (200..300).contains(&status) {
                return Err(ApiError::Decode(error));
            }

            return Err(ApiError::Telegram {
                code: i64::from(status),
                description: "non-JSON error response".to_owned(),
            });
        }
    };

    let code = envelope.error_code.unwrap_or(i64::from(status));
    let retry_after = envelope.parameters.and_then(|p| p.retry_after);
    if status == 429 || code == 429 || retry_after.is_some() {
        let wait = retry_after
            .map(|seconds| parameter_wait(seconds, source))
            .unwrap_or(FALLBACK_RETRY_AFTER);
        return Err(ApiError::RetryAfter(wait));
    }
    if envelope.ok {
        return envelope.result.ok_or_else(|| ApiError::Telegram {
            code: i64::from(status),
            description: "ok response without result".to_owned(),
        });
    }

    Err(ApiError::Telegram {
        code,
        description: envelope
            .description
            .unwrap_or_else(|| "no description".to_owned()),
    })
}

#[cfg(test)]
pub(super) use tests::{http_answer, recording_server, test_api};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::chat::GroupChat;

    /// TASK-069: `my_chat_member` as the Bot API docs shape it
    /// (`ChatMemberUpdated`): an administrator with its rights, a
    /// restricted member in or out of the chat, a kicked one.
    #[test]
    fn my_chat_member_updates_decode() {
        let update = |member: Value| {
            let raw = json!({ "update_id": 1, "my_chat_member": {
                "chat": { "id": -1_002_000, "type": "supergroup", "title": "Команда", "is_forum": true },
                "from": { "id": 1001, "is_bot": false, "first_name": "Анна" },
                "date": 1,
                "old_chat_member": { "status": "left", "user": { "id": 42, "is_bot": true, "first_name": "b" } },
                "new_chat_member": member,
            }});
            serde_json::from_value::<Update>(raw)
                .unwrap()
                .my_chat_member
                .unwrap()
        };
        let admin = update(json!({
            "status": "administrator", "user": { "id": 42, "is_bot": true, "first_name": "b" },
            "can_be_edited": false, "is_anonymous": false, "can_manage_chat": true,
            "can_delete_messages": true, "can_manage_video_chats": false,
            "can_restrict_members": false, "can_promote_members": false,
            "can_change_info": false, "can_invite_users": true, "can_manage_topics": true,
        }));
        assert_eq!(admin.chat.id, -1_002_000);
        assert_eq!(admin.chat.title.as_deref(), Some("Команда"));
        assert!(admin.chat.is_forum);
        assert_eq!(admin.from.as_ref().map(|from| from.id), Some(1001));
        let member = &admin.new_chat_member;
        assert_eq!(member.status, "administrator");
        assert!(member.can_manage_topics && member.can_delete_messages);
        let restricted = |is_member: bool| {
            update(json!({
                "status": "restricted", "user": { "id": 42, "is_bot": true, "first_name": "b" },
                "is_member": is_member, "can_send_messages": true, "until_date": 0,
            }))
            .new_chat_member
        };
        assert!(restricted(true).is_member);
        assert!(!restricted(false).is_member);
        let kicked = update(json!({
            "status": "kicked", "user": { "id": 42, "is_bot": true, "first_name": "b" },
            "until_date": 0,
        }));
        assert_eq!(kicked.new_chat_member.status, "kicked");
    }

    #[test]
    fn get_updates_asks_for_membership_changes() {
        let body = updates_body(Some(7), Duration::from_secs(50));
        assert_eq!(
            body["allowed_updates"],
            json!(["message", "callback_query", "my_chat_member"])
        );
        assert_eq!(body["offset"], 7);
    }

    #[test]
    fn each_group_is_its_own_chat_id() {
        let api = test_api("http://127.0.0.1:9");
        assert_eq!(api.id_of(Chat::Group(GroupChat::of(-1001))), -1001);
        assert_eq!(api.id_of(Chat::Group(GroupChat::of(-1002))), -1002);
    }

    /// Key set of a real `getChatMember` answer for the bot (2026-09-23),
    /// values replaced.
    const ADMIN_MEMBER: &str = r#"{"ok":true,"result":{
        "user":{"id":42,"is_bot":true,"first_name":"x","username":"x_bot"},
        "status":"administrator","can_be_edited":false,"can_manage_chat":true,
        "can_change_info":true,"can_delete_messages":true,"can_invite_users":true,
        "can_restrict_members":true,"can_pin_messages":true,"can_manage_topics":true,
        "can_promote_members":true,"can_manage_video_chats":true,"can_post_stories":false,
        "can_edit_stories":false,"can_delete_stories":false,"can_manage_tags":false,
        "can_send_welcome_messages":true,"is_anonymous":true,"can_manage_voice_chats":true}}"#;

    #[test]
    fn decodes_ok_result_and_ignores_unknown_fields() {
        let member: ChatMember = parse_envelope(200, ADMIN_MEMBER.as_bytes()).unwrap();
        assert_eq!(member.status, "administrator");
        assert!(member.can_manage_topics && member.can_delete_messages && member.can_pin_messages);
    }

    /// TASK-077: the sender of a replied message is read by its id only.
    #[test]
    fn a_replied_message_carries_its_senders_id() {
        let body = r#"{"ok":true,"result":{"message_id":5,"chat":{"id":-1001},"text":"t",
            "reply_to_message":{"message_id":4,"text":"q",
                "from":{"id":7,"is_bot":true,"first_name":"b","username":"b_bot"}}}}"#;
        let message: Message = parse_envelope(200, body.as_bytes()).unwrap();
        let replied = message.reply_to_message.unwrap();
        assert_eq!(replied.from.map(|from| from.id), Some(7));
        let body = r#"{"ok":true,"result":{"message_id":5,"chat":{"id":-1001},
            "reply_to_message":{"message_id":4}}}"#;
        let message: Message = parse_envelope(200, body.as_bytes()).unwrap();
        assert!(message.reply_to_message.unwrap().from.is_none());
    }

    /// TASK-081: the author of a forward, by the kind of its origin.
    #[test]
    fn forward_origins_decode_by_kind() {
        let origin = |origin: &str| {
            let body = format!(
                r#"{{"ok":true,"result":{{"message_id":5,"chat":{{"id":7}},"text":"t",
                "forward_origin":{origin}}}}}"#
            );
            let message: Message = parse_envelope(200, body.as_bytes()).unwrap();
            message.forward_origin.expect("a forward")
        };
        let user = origin(
            r#"{"type":"user","date":1,"sender_user":{"id":42,"is_bot":false,"first_name":"Анна","username":"anna"}}"#,
        );
        assert_eq!(user.kind, "user");
        let sender = user.sender_user.unwrap();
        assert_eq!((sender.id, sender.is_bot), (42, false));
        assert_eq!(sender.username.as_deref(), Some("anna"));
        let hidden = origin(r#"{"type":"hidden_user","date":1,"sender_user_name":"Анна"}"#);
        assert_eq!(hidden.kind, "hidden_user");
        assert!(hidden.sender_user.is_none());
        assert_eq!(hidden.sender_user_name.as_deref(), Some("Анна"));
        let nameless = origin(r#"{"type":"hidden_user","date":1}"#);
        assert!(nameless.sender_user_name.is_none());
        for (kind, raw) in [
            (
                "chat",
                r#"{"type":"chat","date":1,"sender_chat":{"id":-1001,"type":"supergroup"}}"#,
            ),
            (
                "channel",
                r#"{"type":"channel","date":1,"chat":{"id":-1002,"type":"channel"},"message_id":3}"#,
            ),
            ("future", r#"{"type":"future","date":1}"#),
        ] {
            let other = origin(raw);
            assert_eq!(other.kind, kind);
            assert!(other.sender_user.is_none());
        }
        let bare = origin(r#"{"type":"user","date":1}"#);
        assert!(bare.sender_user.is_none());
    }

    #[tokio::test]
    async fn durable_retry_hint_survives_invalid_result_overflow_and_http_date() {
        let date = "Retry-After: Thu, 31 Dec 2099 23:59:59 GMT\r\n";
        let (url, _) = fake_server(vec![
            http_answer(
                "400 Bad Request",
                "",
                br#"{"result":false,"parameters":{"retry_after":33264}}"#,
            ),
            http_answer(
                "429 Busy",
                "",
                br#"{"parameters":{"retry_after":18446744073709551616}}"#,
            ),
            http_answer("429 Busy", date, b""),
        ])
        .await;
        for min in [33_264, u64::MAX, 86_400] {
            assert!(
                matches!(test_api(&url).get_me().await, Err(ApiError::RetryAfter(d)) if d.as_secs() >= min)
            );
        }
    }

    #[test]
    fn maps_429_to_retry_after() {
        let body = br#"{"ok":false,"error_code":429,"description":"Too Many Requests: retry after 7","parameters":{"retry_after":7}}"#;
        let error = parse_envelope::<IgnoredAny>(429, body).unwrap_err();
        assert!(matches!(error, ApiError::RetryAfter(d) if d == Duration::from_secs(7)));

        let bare = br#"{"ok":false,"error_code":429,"description":"Too Many Requests"}"#;
        let error = parse_envelope::<IgnoredAny>(429, bare).unwrap_err();
        assert!(matches!(error, ApiError::RetryAfter(d) if d == FALLBACK_RETRY_AFTER));

        let zero = br#"{"ok":false,"error_code":429,"parameters":{"retry_after":0}}"#;
        let error = parse_envelope::<IgnoredAny>(429, zero).unwrap_err();
        assert!(matches!(error, ApiError::RetryAfter(d) if d == MIN_RETRY_AFTER));
    }

    #[test]
    fn media_messages_decode_their_files_and_a_too_big_file_is_known() {
        let body = r#"{"ok":true,"result":{"message_id":5,"chat":{"id":-1001},"caption":"c",
            "photo":[{"file_id":"s","file_unique_id":"u1","width":90,"height":60,"file_size":900},
                     {"file_id":"l","file_unique_id":"u2","width":1280,"height":853}],
            "animation":{"file_id":"a","file_unique_id":"u3","file_name":"x.mp4","mime_type":"video/mp4"},
            "document":{"file_id":"a","file_unique_id":"u3","file_size":123,"thumbnail":{}}}}"#;
        let message: Message = parse_envelope(200, body.as_bytes()).unwrap();
        assert_eq!(message.chat.id, -1001);
        let media = message.media;
        assert_eq!(media.caption.as_deref(), Some("c"));
        let photo = media.photo.unwrap();
        assert_eq!(
            (
                photo[1].file_id.as_str(),
                photo[1].width,
                photo[1].file_size
            ),
            ("l", 1280, None)
        );
        assert_eq!(media.animation.unwrap().file_name.as_deref(), Some("x.mp4"));
        assert_eq!(media.document.unwrap().file_size, Some(123));
        let file: File = parse_envelope(
            200,
            br#"{"ok":true,"result":{"file_id":"f","file_unique_id":"u","file_size":7,"file_path":"photos/file_1.jpg"}}"#,
        )
        .unwrap();
        assert_eq!(file.file_path.as_deref(), Some("photos/file_1.jpg"));
        let refused = parse_envelope::<File>(
            400,
            br#"{"ok":false,"error_code":400,"description":"Bad Request: file is too big"}"#,
        )
        .unwrap_err();
        assert!(refused.is_too_big());
        assert!(!ApiError::RetryAfter(Duration::from_secs(1)).is_too_big());
    }

    #[test]
    fn only_a_refusal_of_the_picture_itself_is_a_photo_refusal() {
        let refusal = |code, description: &str| ApiError::Telegram {
            code,
            description: description.to_owned(),
        };
        for description in [
            "Bad Request: PHOTO_INVALID_DIMENSIONS",
            "Bad Request: IMAGE_PROCESS_FAILED",
            "Bad Request: PHOTO_SAVE_FILE_INVALID",
        ] {
            assert!(
                refusal(400, description).is_photo_refusal(),
                "{description}"
            );
        }
        for description in [
            "Bad Request: message thread not found",
            "Bad Request: chat not found",
            "Bad Request: can't parse entities",
        ] {
            assert!(
                !refusal(400, description).is_photo_refusal(),
                "{description}"
            );
        }
        assert!(!refusal(500, "PHOTO_INVALID_DIMENSIONS").is_photo_refusal());
        assert!(!ApiError::RetryAfter(Duration::from_secs(1)).is_photo_refusal());
    }

    #[test]
    fn maps_other_errors_with_description() {
        let body =
            br#"{"ok":false,"error_code":400,"description":"Bad Request: PARTICIPANT_ID_INVALID"}"#;
        let error = parse_envelope::<IgnoredAny>(400, body).unwrap_err();
        assert!(
            matches!(error, ApiError::Telegram { code: 400, ref description } if description.contains("PARTICIPANT_ID_INVALID"))
        );

        let html = parse_envelope::<IgnoredAny>(502, b"<html>bad gateway</html>").unwrap_err();
        assert!(matches!(html, ApiError::Telegram { code: 502, .. }));

        let garbage = parse_envelope::<User>(200, b"{").unwrap_err();
        assert!(matches!(garbage, ApiError::Decode(_)));
    }

    /// A fake Bot API server that answers its `n`-th connection with
    /// `answers[n]` (a whole raw HTTP answer) after reading the request,
    /// then closes it; returns its url and the request lines it saw.
    async fn fake_server(
        answers: Vec<Vec<u8>>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        recording_server(answers, Default::default()).await
    }

    pub(crate) async fn recording_server(
        answers: Vec<Vec<u8>>,
        bodies: Arc<Mutex<Vec<Vec<u8>>>>,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        split_server(answers, bodies, None).await
    }

    tokio::task_local! { pub(super) static HEADERS: Arc<tokio::sync::Notify>; }

    async fn split_server(
        answers: Vec<Vec<u8>>,
        bodies: Arc<Mutex<Vec<Vec<u8>>>>,
        mut delayed: Option<(tokio::sync::oneshot::Receiver<()>, Vec<u8>)>,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let requests = seen.clone();
        tokio::spawn(async move {
            for answer in answers {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let mut stream = BufReader::new(stream);
                let mut request = String::new();
                stream.read_line(&mut request).await.unwrap();
                requests.lock().unwrap().push(request.trim_end().to_owned());
                let (mut length, mut chunked) = (0, false);
                loop {
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    let line = line.trim_end().to_ascii_lowercase();
                    if line.is_empty() {
                        break;
                    }
                    if let Some(value) = line.strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    chunked |= line.starts_with("transfer-encoding:") && line.contains("chunked");
                }
                // The whole body is read before the answer (an early answer
                // can be lost to a reset on Windows).
                let mut body = Vec::new();
                if chunked {
                    while !body.ends_with(b"0\r\n\r\n") {
                        let mut byte = [0u8];
                        stream.read_exact(&mut byte).await.unwrap();
                        body.push(byte[0]);
                    }
                } else {
                    body.resize(length, 0);
                    stream.read_exact(&mut body).await.unwrap();
                }
                bodies.lock().unwrap().push(body);
                let mut stream = stream.into_inner();
                stream.write_all(&answer).await.unwrap();
                if let Some((release, body)) = delayed.take() {
                    if release.await.is_err() {
                        return;
                    }
                    stream.write_all(&body).await.unwrap();
                }
                stream.shutdown().await.unwrap();
            }
        });
        (url, seen)
    }

    /// TASK-074: the window forgets old marks and holds at most its cap.
    #[test]
    fn floods_count_the_last_day_up_to_a_cap() {
        let floods = Floods::default();
        let start = Instant::now();
        assert_eq!(floods.count(start), 0);
        floods.note(start);
        floods.note(start + Duration::from_secs(3600));
        assert_eq!(floods.count(start + Duration::from_secs(3600)), 2);
        let later = start + FLOOD_WINDOW + Duration::from_secs(1);
        assert_eq!(floods.count(later), 1, "the first is older than a day");
        let shared = floods.clone();
        for _ in 0..MAX_FLOODS + 10 {
            shared.note(later);
        }
        assert_eq!(floods.count(later), MAX_FLOODS, "clones share the count");
        assert_eq!(format!("{floods:?}"), "Floods { .. }");
    }

    /// TASK-074: a flood answer counts, with or without a JSON body; other
    /// answers do not.
    #[test]
    fn only_flood_answers_are_counted() {
        let api = test_api("http://127.0.0.1:9");
        let floods = api.floods();
        let mark = |chat| {
            api.gate
                .start(Method::GetChat, Some(chat), Queue::default())
                .unwrap()
        };
        let _ = api.noted::<()>(
            mark(Chat::GROUP),
            Err(ApiError::RetryAfter(Duration::from_secs(3))),
        );
        let _ = api.noted::<()>(
            mark(Chat::Group(GroupChat::of(-1002))),
            parse_envelope(429, b"busy"),
        );
        assert_eq!(floods.count(Instant::now()), 2);
        let _ = api.noted::<()>(
            mark(Chat::Group(GroupChat::of(-1003))),
            parse_envelope(400, b"busy"),
        );
        let _ = api.noted(mark(Chat::Group(GroupChat::of(-1004))), Ok(()));
        assert_eq!(floods.count(Instant::now()), 2);
    }

    pub(crate) fn test_api(url: &str) -> BotApi {
        let token = super::super::config::Config::from_vars(|name| match name {
            "CCTG_BOT_TOKEN" => Some("777:test-token".to_owned()),
            "CCTG_CHAT_ID" => Some("-1001".to_owned()),
            "CCTG_ALLOWED_USER_IDS" => Some("1".to_owned()),
            _ => None,
        })
        .unwrap()
        .token;
        BotApi::with_api_url(url, &token, None).unwrap()
    }

    /// A raw HTTP answer with `head` lines, closing the connection.
    pub(crate) fn http_answer(status: &str, head: &str, body: &[u8]) -> Vec<u8> {
        let mut answer =
            format!("HTTP/1.1 {status}\r\n{head}connection: close\r\n\r\n").into_bytes();
        answer.extend_from_slice(body);
        answer
    }

    #[tokio::test]
    async fn a_download_stops_at_its_limit_by_length_or_by_bytes_and_a_refusal_is_told() {
        let (url, seen) = fake_server(vec![
            http_answer("200 OK", "content-length: 5\r\n", b"hello"),
            // Announced bigger than the limit: refused before any byte (the
            // body is cut short, so reading it would fail instead).
            http_answer("200 OK", "content-length: 1000\r\n", b"hello"),
            // No length: the bytes past the limit end it.
            http_answer("200 OK", "", b"hello world"),
            http_answer("404 Not Found", "content-length: 2\r\n", b"{}"),
        ])
        .await;
        let api = test_api(&url);
        assert_eq!(api.download("/photos/f.jpg", 5).await.unwrap(), b"hello");
        assert!(
            api.download("photos/f.jpg", 10)
                .await
                .unwrap_err()
                .is_too_big()
        );
        assert!(
            api.download("photos/f.jpg", 10)
                .await
                .unwrap_err()
                .is_too_big()
        );
        let refused = api.download("photos/f.jpg", 10).await.unwrap_err();
        assert!(
            matches!(&refused, ApiError::Telegram { code: 404, .. }) && !refused.is_too_big(),
            "{refused:?}"
        );
        assert!(!format!("{refused} {refused:?}").contains("test-token"));
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 4);
        assert_eq!(seen[0], "GET /file/bot777:test-token/photos/f.jpg HTTP/1.1");
    }

    // Record transport entries (not response times) and issue real HTTP to the
    // loopback fake. The number of admissions must equal the wire count.
    type MediaAttempts = Arc<Mutex<Vec<(&'static str, Instant)>>>;
    struct MediaApi(BotApi, MediaAttempts);
    impl crate::hub::scheduler::Transport for MediaApi {
        fn bot_api(&self) -> Option<&BotApi> {
            Some(&self.0)
        }

        async fn execute_queued(
            &self,
            op: &crate::hub::scheduler::Op,
            queue: Queue,
        ) -> crate::hub::scheduler::Delivery {
            Self(self.0.queued(queue), self.1.clone()).execute(op).await
        }

        async fn execute(&self, op: &crate::hub::scheduler::Op) -> crate::hub::scheduler::Delivery {
            use crate::hub::scheduler::Op;
            let kind = match op {
                Op::SendPhoto { .. } => "photo",
                Op::SendDocument { .. } => "document",
                Op::SendAlbum { photos: true, .. } => "photos",
                Op::SendAlbum { photos: false, .. } => "documents",
                _ => panic!("expected a media attempt"),
            };
            self.1.lock().unwrap().push((kind, Instant::now()));
            self.0.execute(op).await
        }
    }

    #[tokio::test]
    async fn multipart_file_frames_are_ranges_of_the_source_including_the_tail() {
        use http_body_util::BodyExt;
        let source = vec![0xff; FILE_FRAME * 3 + 50];
        let start = source.as_ptr();
        let bytes = Bytes::from(source);
        let file = Document {
            bytes: bytes.slice(17..),
            file_name: "file.bin".into(),
            caption: None,
        };
        assert_eq!(file.clone().bytes.as_ptr(), start.wrapping_add(17));
        for field in ["document", "photo", "file0"] {
            let form = reqwest::multipart::Form::new().part(field, file.part());
            let mut request = test_api("http://127.0.0.1:9")
                .http
                .post("http://127.0.0.1:9")
                .multipart(form)
                .build()
                .unwrap();
            let body = request.body_mut().as_mut().unwrap();
            let mut offset = 17;
            while let Some(frame) = body.frame().await {
                let frame = frame.unwrap().into_data().unwrap();
                if frame.first() == Some(&0xff) {
                    assert_eq!(frame.as_ptr(), start.wrapping_add(offset));
                    assert!(frame.len() <= FILE_FRAME);
                    offset += frame.len();
                }
            }
            assert_eq!(offset, bytes.len());
        }
    }

    const MEDIA_GAP: Duration = Duration::from_millis(40);

    fn media_queue(
        url: &str,
    ) -> (
        crate::hub::scheduler::Outbox,
        tokio::task::JoinHandle<()>,
        MediaAttempts,
    ) {
        use crate::hub::scheduler::{BucketConfig, Scheduler};
        let attempts = MediaAttempts::default();
        let api = Arc::new(MediaApi(test_api(url), attempts.clone()));
        let (worker, queue) = Scheduler::new(
            api,
            BucketConfig {
                min_gap: MEDIA_GAP,
                capacity: 100,
                ..BucketConfig::default()
            },
        );
        (queue, tokio::spawn(worker.run()), attempts)
    }

    fn assert_media_admissions(attempts: &MediaAttempts, expected: &[&str]) {
        let attempts = attempts.lock().unwrap();
        assert_eq!(
            attempts.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
            expected
        );
        assert!(
            attempts
                .windows(2)
                .all(|pair| pair[1].1 - pair[0].1 >= MEDIA_GAP - Duration::from_millis(1))
        );
        assert!(attempts[2].1 - attempts[1].1 >= Duration::from_secs(1));
    }

    fn media_flood() -> Vec<u8> {
        let body = br#"{"ok":false,"error_code":429,"parameters":{"retry_after":1},"description":"Too Many Requests"}"#;
        http_answer(
            "429 Too Many Requests",
            &format!("content-length: {}\r\n", body.len()),
            body,
        )
    }

    #[tokio::test]
    async fn only_a_refused_picture_goes_again_as_a_document() {
        use crate::hub::scheduler::Op;
        let json = |status, body: &str| {
            http_answer(
                status,
                &format!("content-length: {}\r\n", body.len()),
                body.as_bytes(),
            )
        };
        let refused = |description: &str| {
            json(
                "400 Bad Request",
                &format!(r#"{{"ok":false,"error_code":400,"description":"{description}"}}"#),
            )
        };
        let (url, seen) = fake_server(vec![
            refused("Bad Request: PHOTO_INVALID_DIMENSIONS"),
            media_flood(),
            json(
                "200 OK",
                r#"{"ok":true,"result":{"message_id":5,"chat":{"id":-1001}}}"#,
            ),
            refused("Bad Request: message thread not found"),
            // Taken only by a fallback that should not happen.
            json(
                "200 OK",
                r#"{"ok":true,"result":{"message_id":6,"chat":{"id":-1001}}}"#,
            ),
        ])
        .await;
        let (queue, worker, attempts) = media_queue(&url);
        let op = Op::SendPhoto {
            chat: Chat::Group(GroupChat::of(-1001)),
            thread_id: Some(100),
            document: Document {
                file_name: "shot.png".into(),
                bytes: Bytes::from_static(b"\x89PNG\r\n\x1a\nbytes"),
                caption: None,
            },
            notify: false,
        };
        let first = queue.submit(op.clone()).await;
        let next = queue.submit(op).await;
        assert!(first.await.unwrap().is_ok());
        let gone = next.await.unwrap().unwrap_err();
        assert!(
            matches!(&gone, ApiError::Telegram { code: 400, description } if description.contains("thread not found")),
            "{gone:?}"
        );
        drop(queue);
        worker.await.unwrap();
        let methods: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|line| line.split(['/', ' ']).nth(3).unwrap_or_default().to_owned())
            .collect();
        assert_eq!(
            methods,
            ["sendPhoto", "sendDocument", "sendDocument", "sendPhoto"]
        );
        assert_media_admissions(&attempts, &["photo", "document", "document", "photo"]);
    }

    /// TASK-059: Telegram refuses a photo album as a whole; on any 400,
    /// whatever its text, the same files then go as a document album in the
    /// same job. A document album and a refusal other than 400 are not sent
    /// again.
    #[tokio::test]
    async fn a_refused_photo_album_goes_again_as_documents() {
        use crate::hub::scheduler::{Op, Outcome};
        let json = |status, body: &str| {
            http_answer(
                status,
                &format!("content-length: {}\r\n", body.len()),
                body.as_bytes(),
            )
        };
        let album = r#"{"ok":true,"result":[{"message_id":7,"chat":{"id":-1001}},{"message_id":8,"chat":{"id":-1001}}]}"#;
        let refused = |description: &str| {
            json(
                "400 Bad Request",
                &format!(r#"{{"ok":false,"error_code":400,"description":"{description}"}}"#),
            )
        };
        let (url, seen) = fake_server(vec![
            refused("Bad Request: IMAGE_PROCESS_FAILED"),
            media_flood(),
            json("200 OK", album),
            // A group refusal that names no picture.
            refused("Bad Request: failed to send the media group"),
            json("200 OK", album),
            json(
                "500 Internal Server Error",
                r#"{"ok":false,"error_code":500,"description":"Internal Server Error"}"#,
            ),
            refused("Bad Request: IMAGE_PROCESS_FAILED"),
            // Taken only by a fallback that should not happen.
            json("200 OK", album),
        ])
        .await;
        let (queue, worker, attempts) = media_queue(&url);
        let items = vec![
            Document {
                file_name: "a.png".into(),
                bytes: Bytes::from_static(b"\x89PNG\r\n\x1a\na"),
                caption: Some("two".into()),
            },
            Document {
                file_name: "b.png".into(),
                bytes: Bytes::from_static(b"\x89PNG\r\n\x1a\nb"),
                caption: None,
            },
        ];
        let photos = Op::SendAlbum {
            chat: Chat::Group(GroupChat::of(-1001)),
            thread_id: Some(100),
            items: items.clone(),
            photos: true,
            notify: false,
        };
        let first = queue.submit(photos.clone()).await;
        let next = queue.submit(photos.clone()).await;
        match first.await.unwrap() {
            Ok(Outcome::Sent(message)) => assert_eq!(message.message_id, 7),
            other => panic!("{other:?}"),
        }
        match next.await.unwrap() {
            Ok(Outcome::Sent(message)) => assert_eq!(message.message_id, 7),
            other => panic!("any 400 falls back: {other:?}"),
        }
        assert!(
            queue.submit(photos).await.await.unwrap().is_err(),
            "not a 400"
        );
        let documents = Op::SendAlbum {
            chat: Chat::Group(GroupChat::of(-1001)),
            thread_id: Some(100),
            items,
            photos: false,
            notify: false,
        };
        assert!(queue.submit(documents).await.await.unwrap().is_err());
        drop(queue);
        worker.await.unwrap();
        let methods: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|line| line.split(['/', ' ']).nth(3).unwrap_or_default().to_owned())
            .collect();
        assert_eq!(methods, ["sendMediaGroup"; 7]);
        assert_media_admissions(
            &attempts,
            &[
                "photos",
                "documents",
                "documents",
                "photos",
                "documents",
                "photos",
                "documents",
            ],
        );
    }

    #[tokio::test]
    async fn transport_errors_never_contain_the_token() {
        // Ephemeral token built at run time; port 9 (discard) on loopback is closed.
        let secret = format!("leak-marker-{}", std::process::id());
        let token = super::super::config::Config::from_vars(|name| match name {
            "CCTG_BOT_TOKEN" => Some(format!("777:{secret}")),
            "CCTG_CHAT_ID" => Some("-1001".to_owned()),
            "CCTG_ALLOWED_USER_IDS" => Some("1".to_owned()),
            _ => None,
        })
        .unwrap()
        .token;
        let api = BotApi::with_api_url("http://127.0.0.1:9", &token, None).unwrap();

        let error = api.get_me().await.unwrap_err();
        assert!(matches!(error, ApiError::Http(_)));
        let download = api.download("photos/file_1.jpg", 10).await.unwrap_err();
        assert!(matches!(download, ApiError::Http(_)));
        let rendered = [
            format!("{error}"),
            format!("{error:?}"),
            format!("{:#}", anyhow::Error::from(error)),
            format!("{download} {download:?}"),
            format!("{api:?}"),
        ];
        for text in rendered {
            assert!(!text.contains(&secret), "token leaked: {text}");
            assert!(!text.contains("777:"), "bot id leaked: {text}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn overlapping_429_bodies_release_independently_at_valid_short_expiry() {
        use crate::hub::flood::Class;
        use tokio::time::{Instant as Clock, advance};
        let api = test_api("http://127.0.0.1");
        let start = || api.gate.start(Method::GetUpdates, None, api.queue).unwrap();
        let mut first = start();
        let mut second = start();
        let one = api.begin_429(first, Duration::ZERO);
        let two = api.begin_429(second, Duration::ZERO);
        let blocked = || api.gate.ready(Some(Chat::GROUP), Clock::now()).at > Clock::now();
        let body = br#"{"ok":false,"parameters":{"retry_after":1}}"#;
        for (attempt, pending) in [(&mut first, one), (&mut second, two)] {
            advance(Duration::from_secs(2)).await;
            assert!(blocked());

            let result =
                response_result::<IgnoredAny>(429, body, Duration::ZERO, &mut attempt.wait_source);
            assert!(
                matches!(api.committed(*attempt, result, Some(pending)).await, Err(ApiError::RetryAfter(d)) if d == MIN_RETRY_AFTER)
            );
            assert!(blocked());
        }
        advance(MIN_RETRY_AFTER).await;
        assert!(!blocked());
        assert_eq!(api.floods().count(Instant::now()), 2);
        assert_eq!(api.gate.count(Method::GetUpdates, Class::None).0, 2);
    }

    async fn delayed_poll(header: &str, body: &[u8], expected: u64) {
        use crate::hub::flood::Class;
        let headers = http_answer(
            "429 Busy",
            &format!("{header}Content-Length: {}\r\n", body.len()),
            b"",
        );
        let (release, barrier) = tokio::sync::oneshot::channel();
        let (url, _) = split_server(
            vec![headers],
            Default::default(),
            Some((barrier, body.to_vec())),
        )
        .await;
        let api = test_api(&url);
        let received = Arc::new(tokio::sync::Notify::new());
        let client = api.clone();
        let call = tokio::spawn(HEADERS.scope(received.clone(), async move {
            client.get_updates(None, Duration::ZERO).await
        }));
        tokio::time::timeout(Duration::from_secs(5), received.notified())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(2300)).await;
        let blocked = matches!(
            api.gate
                .start(Method::GetChat, Some(Chat::GROUP), api.queue),
            Err(ApiError::Deferred(_))
        );
        release.send(()).unwrap();
        assert!(
            matches!(call.await.unwrap(), Err(ApiError::RetryAfter(d)) if d.as_secs() == expected)
        );
        assert_eq!(api.floods().count(Instant::now()), 1);
        assert_eq!(api.gate.count(Method::GetUpdates, Class::None).0, 1);
        assert!(blocked, "admitted before body, expected {expected}");
        let now = tokio::time::Instant::now();
        let left = api.gate.ready(None, now).at - now;
        assert!(left <= Duration::from_secs(expected) && left > Duration::from_secs(expected - 1));
    }

    #[tokio::test]
    async fn delayed_body_without_header() {
        delayed_poll("", b"bad", 5).await;
    }

    #[tokio::test]
    async fn delayed_body_after_short_header() {
        delayed_poll(
            "Retry-After: 2\r\n",
            br#"{"ok":false,"parameters":{"retry_after":40000}}"#,
            40000,
        )
        .await;
    }

    #[tokio::test]
    async fn delayed_body_fences_before_decode_and_survives_poll_cancellation() {
        use crate::hub::flood::Class;
        use crate::hub::testdir::TempDir;
        use tokio::time::{Instant as Clock, timeout};
        for (method, cancel) in [
            (Method::GetUpdates, false),
            (Method::GetUpdates, true),
            (Method::Download, false),
            (Method::SendDocument, false),
        ] {
            let dir = TempDir::new("delayed-429");
            let body = br#"{"ok":false,"parameters":{"retry_after":40000}}"#.to_vec();
            let headers = http_answer(
                "429 Busy",
                &format!("Retry-After: 33264\r\nContent-Length: {}\r\n", body.len()),
                b"",
            );
            let (release, barrier) = tokio::sync::oneshot::channel();
            let (url, seen) =
                split_server(vec![headers], Default::default(), Some((barrier, body))).await;
            let api = test_api(&url);
            api.gate.load(dir.path()).await;
            let received = Arc::new(tokio::sync::Notify::new());
            let place = Place {
                chat: Chat::GROUP,
                thread: None,
            };
            let client = api.clone();
            let call = tokio::spawn(HEADERS.scope(received.clone(), async move {
                match method {
                    Method::GetUpdates => client.get_updates(None, Duration::ZERO).await.map(drop),
                    Method::Download => client.download("test", 64).await.map(drop),
                    Method::SendDocument => client
                        .send_document(
                            place,
                            &Document {
                                file_name: "test".into(),
                                bytes: Bytes::from_static(b"x"),
                                caption: None,
                            },
                            false,
                            None,
                        )
                        .await
                        .map(drop),
                    _ => unreachable!(),
                }
            }));
            timeout(Duration::from_secs(5), received.notified())
                .await
                .unwrap();
            let left = |api: &BotApi| {
                let now = Clock::now();
                (api.gate.ready(Some(place.chat), now).at - now).as_secs()
            };
            assert!(
                (33260..=33264).contains(&left(&api)),
                "remaining: {}",
                left(&api)
            );
            assert!(matches!(
                api.send_message(place, "test", None, None, None, false)
                    .await,
                Err(ApiError::Deferred(_))
            ));
            if cancel {
                call.abort();
                assert!(call.await.unwrap_err().is_cancelled());
                drop(release);
            } else {
                release.send(()).unwrap();
                assert!(
                    matches!(call.await.unwrap(), Err(ApiError::RetryAfter(d)) if d.as_secs()==40000)
                );
            }
            api.gate.flush().await;
            assert_eq!(api.floods().count(Instant::now()), 1);
            let class = if matches!(method, Method::SendDocument) {
                Class::Group
            } else {
                Class::None
            };
            assert_eq!(api.gate.count(method, class).0, 1);
            assert_eq!(api.gate.count(Method::SendMessage, Class::Group).0, 0);
            assert_eq!(seen.lock().unwrap().len(), 1);
            drop(api);
            let reopened = test_api(&url);
            reopened.gate.load(dir.path()).await;
            let expected = if cancel { 33264 } else { 40000 };
            assert!((expected - 4..=expected).contains(&left(&reopened)));
        }
    }

    #[tokio::test]
    async fn physical_pause_from_download_fences_even_poll_and_checks() {
        let answer = http_answer("429 Too Many Requests", "Retry-After: 33264\r\n", b"busy");
        let (url, seen) = fake_server(vec![
            answer,
            http_answer("200 OK", "", br#"{"ok":true,"result":[]}"#),
        ])
        .await;
        let api = test_api(&url);
        let refused = api.download("test", 64).await;
        assert!(
            matches!(refused,Err(ApiError::RetryAfter(wait)) if wait == Duration::from_secs(33_264))
        );
        assert!(api.get_updates(None, Duration::ZERO).await.is_err());
        assert!(api.get_chat(Chat::GROUP).await.is_err());
        assert!(api.get_me().await.is_err());
        assert!(api.answer_callback_query("q", None).await.is_err());
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(api.floods().count(Instant::now()), 1);
    }

    #[tokio::test]
    async fn physical_redirect_is_not_a_hidden_attempt() {
        let (url, seen) = fake_server(vec![
            http_answer("307 Temporary Redirect", "Location: /other\r\n", b""),
            http_answer("200 OK", "", br#"{"ok":true,"result":{"id":1}}"#),
        ])
        .await;
        assert!(test_api(&url).get_me().await.is_err());
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn physical_chat_flood_keeps_queries_and_other_chats_independent() {
        use crate::hub::flood::Class;
        let (url, seen) = fake_server(vec![
            http_answer(
                "400 Bad Request",
                "",
                br#"{"ok":false,"parameters":{"retry_after":33264}}"#,
            ),
            http_answer("200 OK", "", br#"{"ok":true,"result":true}"#),
            http_answer(
                "200 OK",
                "",
                br#"{"ok":true,"result":{"type":"supergroup"}}"#,
            ),
        ])
        .await;
        let api = test_api(&url);
        assert!(
            matches!(api.get_chat_member(Chat::GROUP, 1).await, Err(ApiError::RetryAfter(d)) if d.as_secs() == 33_264)
        );
        assert!(matches!(
            api.leave_chat(Chat::GROUP).await,
            Err(ApiError::Deferred(_))
        ));
        api.queued(Queue {
            source: Class::Group,
            depth: 3,
        })
        .answer_callback_query("q", None)
        .await
        .unwrap();
        api.get_chat(Chat::Group(GroupChat::of(-1002)))
            .await
            .unwrap();
        assert_eq!(
            api.gate.count(Method::AnswerCallbackQuery, Class::Group),
            (1, 3)
        );
        assert_eq!(api.gate.count(Method::LeaveChat, Class::Group).0, 0);
        assert_eq!(seen.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn album_receipt_maps_positions_and_rejects_bad_shapes() {
        let docs = |n: usize| -> Vec<Document> {
            (0..n)
                .map(|i| Document {
                    file_name: format!("{i}.bin"),
                    bytes: Bytes::from_static(b"x"),
                    caption: None,
                })
                .collect()
        };
        let place = Place::new(Chat::GROUP, None);
        let ok = |ids: &[i64]| {
            let result: Vec<Value> = ids
                .iter()
                .map(|id| json!({ "message_id": id, "chat": { "id": -1001 } }))
                .collect();
            http_answer(
                "200 OK",
                "content-type: application/json\r\n",
                json!({ "ok": true, "result": result })
                    .to_string()
                    .as_bytes(),
            )
        };
        let (url, _) = fake_server(vec![
            ok(&[10, 11]),
            ok(&[10, 10]),
            ok(&[10]),
            ok(&[]),
            http_answer(
                "200 OK",
                "content-type: application/json\r\n",
                br#"{"ok":true,"result":{"message_id":1}}"#,
            ),
        ])
        .await;
        let two = docs(2);
        let first = test_api(&url)
            .send_media_group(place, &two, false, false)
            .await
            .unwrap();
        assert_eq!(first.message_id, 10);
        assert_eq!(
            first.album(),
            Some(&AlbumReceipt {
                expected: 2,
                ids: vec![10, 11]
            })
        );
        let duplicated = test_api(&url)
            .send_media_group(place, &two, false, false)
            .await
            .unwrap();
        assert_eq!(
            duplicated.album(),
            Some(&AlbumReceipt {
                expected: 2,
                ids: vec![0, 0]
            }),
            "a duplicate id leaves both positions unknown"
        );
        let short = test_api(&url)
            .send_media_group(place, &two, false, false)
            .await
            .unwrap();
        assert_eq!(
            short.album(),
            Some(&AlbumReceipt {
                expected: 2,
                ids: Vec::new()
            }),
            "a wrong array length cannot be mapped"
        );
        let empty = test_api(&url)
            .send_media_group(place, &two, false, false)
            .await
            .unwrap();
        assert_eq!(
            empty.album(),
            Some(&AlbumReceipt {
                expected: 2,
                ids: Vec::new()
            })
        );
        let malformed = test_api(&url)
            .send_media_group(place, &two, false, false)
            .await
            .unwrap_err();
        assert!(matches!(malformed, ApiError::Decode(_)), "{malformed:?}");
        // The internal receipt never comes from JSON and is never encoded.
        let decoded: Message =
            serde_json::from_str(r#"{"message_id":5,"album":{"expected":1,"ids":[7]}}"#).unwrap();
        assert!(decoded.album().is_none());
        let other: Message =
            serde_json::from_str(r#"{"message_id":5,"album":{"expected":1,"ids":[5]}}"#).unwrap();
        assert!(other.album().is_none());
    }

    #[tokio::test]
    async fn media_group_failures_decide_unknown_without_a_retry() {
        let place = Place::new(Chat::GROUP, Some(100));
        let item = |name: &str| Document {
            file_name: name.into(),
            bytes: Bytes::from_static(b"x"),
            caption: None,
        };
        let items = vec![item("a.png"), item("b.png")];
        let (url, seen) = fake_server(vec![
            http_answer(
                "400 Bad Request",
                "content-type: application/json\r\n",
                br#"{"ok":false,"error_code":400,"description":"Bad Request: PHOTO_INVALID_DIMENSIONS"}"#,
            ),
            http_answer(
                "200 OK",
                "content-type: application/json\r\n",
                br#"{"ok":true,"result":[{"message_id":20},{"message_id":21}]}"#,
            ),
            http_answer(
                "429 Too Many Requests",
                "content-type: application/json\r\nRetry-After: 7\r\n",
                br#"{"ok":false,"error_code":429,"description":"Too Many Requests","parameters":{"retry_after":7}}"#,
            ),
            http_answer(
                "200 OK",
                "content-type: application/json\r\n",
                br#"{"ok":true,"result":[{"message_id":30},{"message_id":31}]}"#,
            ),
            http_answer(
                "502 Bad Gateway",
                "content-type: application/json\r\n",
                br#"{"ok":false,"error_code":502,"description":"Bad Gateway"}"#,
            ),
            http_answer(
                "200 OK",
                "content-type: application/json\r\ncontent-length: 100\r\n",
                br#"[{"message_id":40}"#,
            ),
        ])
        .await;
        assert!(
            api_refusal(test_api(&url), place, &items)
                .await
                .is_photo_refusal()
        );
        let first = test_api(&url);
        let documents = first
            .send_media_group(place, &items, false, false)
            .await
            .unwrap();
        assert_eq!(
            documents.album(),
            Some(&AlbumReceipt {
                expected: 2,
                ids: vec![20, 21]
            })
        );
        assert!(matches!(
            test_api(&url)
                .send_media_group(place, &items, false, false)
                .await,
            Err(ApiError::RetryAfter(d)) if d == Duration::from_secs(7)
        ));
        let after = test_api(&url)
            .send_media_group(place, &items, false, false)
            .await
            .unwrap();
        assert_eq!(
            after.album(),
            Some(&AlbumReceipt {
                expected: 2,
                ids: vec![30, 31]
            })
        );
        assert!(matches!(
            test_api(&url)
                .send_media_group(place, &items, false, false)
                .await,
            Err(ApiError::Telegram { code: 502, .. })
        ));
        assert!(
            test_api(&url)
                .send_media_group(place, &items, false, false)
                .await
                .is_err(),
            "a body cut after its headers is an error, never a success"
        );
        assert_eq!(seen.lock().unwrap().len(), 6);
    }

    async fn api_refusal(api: BotApi, place: Place, items: &[Document]) -> ApiError {
        api.send_media_group(place, items, true, false)
            .await
            .unwrap_err()
    }

    #[tokio::test]
    async fn physical_invalid_request_does_not_spend_an_interval() {
        use crate::hub::flood::Class;
        let api = test_api("not a url");
        assert!(matches!(
            api.get_chat(Chat::GROUP).await,
            Err(ApiError::Http(_))
        ));
        assert_eq!(api.gate.count(Method::GetChat, Class::Group).0, 0);
        let now = tokio::time::Instant::now();
        assert_eq!(api.gate.ready(Some(Chat::GROUP), now).at, now);
    }
}
