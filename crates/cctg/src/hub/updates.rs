//! Inbound side: long polling, allowlist gate, service-message classification.
//!
//! `Routed` values carry no Telegram user id, so nothing downstream can log one.
//! A private chat is a [`Chat::Private`], whose id never prints; so is a
//! group's ([`GroupChat`]). Messages and presses come only from the groups
//! the hub knows ([`KnownGroups`], TASK-069); from another group only the
//! bot's own membership changes (`my_chat_member`) and `/connect` of an
//! allowlisted user get through.
//!
//! A rich message (TASK-079, Telegram Desktop 7.x) has no `text`; its blocks
//! are read as markdown ([`rich_markdown`]), at most [`RICH_TEXT_LIMIT`].
//! Media blocks remain visible in reading order. Up to 20 files, each with
//! its caption, follow through the normal size- and availability-limited download path.

use std::future::Future;
use std::io;
use std::pin::pin;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;
use tracing::{debug, warn};

use super::api::{
    ApiError, BotApi, ChatMember, FileInfo, Message, MessageChat, MessageOrigin, PhotoSize, Update,
    User,
};
use super::buffer::Attachment;
use super::chat::{Chat, GroupChat, MessageKey, Place, PrivateChat};
use super::config::Allowlist;
use super::groups::KnownGroups;
use super::offset::OffsetStore;
use super::people;
use super::registry::cut;
use crate::wire::FileKind;

const POLL_TIMEOUT: Duration = Duration::from_secs(50);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const STALLED_BATCH_BACKOFF: Duration = Duration::from_secs(1);
/// UTF-16 units kept of a replied message quoted for the session.
pub const QUOTE_LIMIT: usize = 500;
/// Nesting of a rich message's blocks read for a quote (TASK-075) or as
/// markdown (TASK-079), at most.
const RICH_DEPTH: usize = 32;
/// Bytes of a rich message's markdown kept, at most (TASK-079): nested list
/// indents can make one message valid for Telegram (32768 characters) into
/// megabytes, and one inbound must fit an agent-link line
/// ([`crate::wire::MAX_LINE`]) even with every byte JSON-escaped.
const RICH_TEXT_LIMIT: usize = 64 * 1024;
/// Waits before the second and third attempt to save the offset (a file held
/// open by a scanner or indexer on Windows makes the rename fail for a moment).
const SAVE_RETRY_WAITS: [Duration; 2] = [Duration::from_millis(100), Duration::from_millis(500)];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Routed {
    /// A message from an allowlisted user in the group (or, once private
    /// chats are on, in an allowlisted user's private chat).
    Input(Inbound),
    /// A button press from an allowlisted user.
    Callback(CallbackInput),
    /// A forum service message. Never user input; the hub may delete it.
    Service(ServiceMessage),
    /// The bot's membership in a group changed (`my_chat_member`,
    /// TASK-069), known group or not.
    Member(MemberUpdate),
    /// `/connect` from an allowlisted user in a group, known or not
    /// (TASK-069).
    Connect(ConnectInput),
    /// A forward in the General of an allowlisted user's private chat
    /// (TASK-081): the person to add.
    Forward(ForwardInput),
    /// `/start inv_<code>` of someone not allowlisted in their private chat
    /// with the bot (TASK-081).
    Invite(InviteInput),
    Ignored(Ignored),
}

/// A forward in the General of `chat` (TASK-081). Never logged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardInput {
    pub chat: PrivateChat,
    pub message_id: i64,
    pub origin: Origin,
}

/// Who wrote a forwarded message first (TASK-081).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// A user Telegram names: their private chat, their [`display_name`]
    /// and cleaned username.
    User {
        user: PrivateChat,
        is_bot: bool,
        name: Option<String>,
        username: Option<String>,
    },
    /// A user who hides their account in forwards.
    Hidden,
    /// A chat, a channel, or a kind the hub does not know.
    Other,
}

/// `/start inv_<code>` from `user` (TASK-081). Never logged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InviteInput {
    pub user: PrivateChat,
    pub code: InviteCode,
    pub name: Option<String>,
    pub username: Option<String>,
}

/// An invite code without its prefix. `Debug` never prints it.
#[derive(Clone, PartialEq, Eq)]
pub struct InviteCode(String);

impl InviteCode {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for InviteCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InviteCode(..)")
    }
}

/// The bot's new membership in a group (TASK-069). Who changed it is only
/// `by_allowed` and `by`; neither is ever logged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberUpdate {
    pub chat: GroupChat,
    /// A supergroup, not a plain group.
    pub supergroup: bool,
    /// Its title ([`group_title`]); never logged.
    pub title: Option<String>,
    pub is_forum: bool,
    pub member: ChatMember,
    /// An allowlisted user made the change.
    pub by_allowed: bool,
    /// That allowlisted user (TASK-081: one removed meanwhile does not
    /// count). Never logged.
    pub by: Option<PrivateChat>,
}

/// `/connect` in a group (TASK-069).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectInput {
    pub chat: GroupChat,
    pub supergroup: bool,
    pub title: Option<String>,
    pub is_forum: bool,
    /// Its topic, as [`Inbound::thread_id`].
    pub thread_id: Option<i64>,
    /// The bot `/connect@<name>` names; `None` for a bare `/connect`.
    pub target: Option<String>,
    /// Who sent it (TASK-081: one removed meanwhile is dropped). Never
    /// logged.
    pub sender: PrivateChat,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inbound {
    /// The chat of the message: every id here is one of this chat.
    pub chat: Chat,
    /// Who wrote it, as the private chat with them (TASK-063: `/join`
    /// makes its sender the owner of the device it enrolls). Never logged.
    pub sender: PrivateChat,
    pub message_id: i64,
    /// `None` for the General topic.
    pub thread_id: Option<i64>,
    /// The message's text; a rich message's [`rich_markdown`] (TASK-079).
    pub text: Option<String>,
    /// The message this one explicitly answers. `None` for the implicit
    /// reply to the topic root that Telegram sets on every topic message.
    pub reply_to: Option<i64>,
    /// The sender id of the message [`Inbound::reply_to`] answers, when
    /// Telegram gave it: a reply to the bot's own message addresses the
    /// agent (TASK-077). Never logged.
    pub reply_from: Option<i64>,
    /// The words an explicit reply answers: the fragment the user selected,
    /// else the start of the replied text or caption, at most
    /// [`QUOTE_LIMIT`]. Never logged.
    pub quote: Option<String>,
    /// A forwarded message: someone else's words, not the user's.
    pub forwarded: bool,
    /// Classic media or the attachments of the rendered rich body.
    pub media: Option<InboundMedia>,
    /// The sender's [`author_name`], only when the allowlist is a team
    /// (TASK-036). Never logged.
    pub from_name: Option<String>,
    /// `from_name` is the sender's username, so `@` plus it mentions them.
    pub from_username: bool,
    /// The sender's [`author_name`] always: it signs the echo of the message
    /// in the slot's other views (TASK-063). Never logged.
    pub author: Option<String>,
    /// The sender's [`display_name`]: it signs the share line of `/share`
    /// (TASK-064). Never logged.
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboundMedia {
    Classic(Media),
    /// Present even when every media block lacked a usable file ID.
    Rich {
        files: Vec<Media>,
        /// A capped body may have lost a mention even from a block without
        /// a deliverable file. In-memory admission data, never parked.
        unfiled_captions: Vec<String>,
    },
}

impl InboundMedia {
    pub fn classic(&self) -> Option<&Media> {
        match self {
            Self::Classic(media) => Some(media),
            Self::Rich { .. } => None,
        }
    }
}

impl Inbound {
    pub fn control_text(&self) -> Option<&str> {
        control_text(self.text.as_deref(), self.media.as_ref())
    }
}

fn control_text<'a>(text: Option<&'a str>, media: Option<&InboundMedia>) -> Option<&'a str> {
    text.filter(|_| !matches!(media, Some(InboundMedia::Rich { .. })))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Media {
    pub file: Attachment,
    pub caption: Option<String>,
    /// Telegram's `media_group_id`: the album of the file (TASK-077).
    /// Never logged.
    pub album: Option<String>,
    /// Seconds of a voice message, as its sender set it (TASK-085).
    pub duration: Option<u64>,
}

/// The file of a message: an animation before its `document` twin, the
/// largest size of a photo. Stickers, video notes and other kinds are none.
fn media(message: &mut Message) -> Option<Media> {
    let file = |kind: FileKind, info: FileInfo| Attachment {
        kind,
        file_id: info.file_id,
        name: info.file_name,
        size: info.file_size,
    };
    let photo = message.media.photo.take().and_then(|sizes| {
        sizes
            .into_iter()
            .max_by_key(|size| (size.width.saturating_mul(size.height), size.file_size))
            .map(|largest| Attachment {
                kind: FileKind::Photo,
                file_id: largest.file_id,
                name: None,
                size: largest.file_size,
            })
    });
    let duration = message.media.voice.as_ref().and_then(|info| info.duration);
    let file = message
        .media
        .animation
        .take()
        .map(|info| file(FileKind::Animation, info))
        .or(photo)
        .or_else(|| {
            message
                .media
                .video
                .take()
                .map(|info| file(FileKind::Video, info))
        })
        .or_else(|| {
            message
                .media
                .voice
                .take()
                .map(|info| file(FileKind::Voice, info))
        })
        .or_else(|| {
            message
                .media
                .audio
                .take()
                .map(|info| file(FileKind::Audio, info))
        })
        .or_else(|| {
            message
                .media
                .document
                .take()
                .map(|info| file(FileKind::Document, info))
        })
        .filter(|file| !file.file_id.is_empty())?;
    Some(Media {
        duration: duration.filter(|_| file.kind == FileKind::Voice),
        file,
        caption: message.media.caption.take(),
        album: message.media.media_group_id.take(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallbackInput {
    pub query_id: String,
    pub data: Option<String>,
    /// The chat of the pressed message; `None` when Telegram did not say.
    pub chat: Option<Chat>,
    pub message_id: Option<i64>,
    /// The topic of the pressed message, as [`Inbound::thread_id`]: `None`
    /// in General or when Telegram did not say.
    pub thread_id: Option<i64>,
    /// Who pressed, as [`Inbound::from_name`].
    pub from_name: Option<String>,
    /// Who pressed, as [`Inbound::display_name`]: it signs the share line
    /// (TASK-064). Never logged.
    pub display_name: Option<String>,
    /// Who pressed, as the private chat with them (TASK-081: only owners
    /// manage people and devices). Never logged.
    pub sender: PrivateChat,
}

/// UTF-16 units kept of an author's name.
pub const NAME_LIMIT: usize = 32;
/// UTF-16 units kept of a group's title (TASK-069).
pub const GROUP_TITLE_LIMIT: usize = 64;

/// How a team member is shown to the session and in signed answers: the
/// username, else the first name. Line breaks and other whitespace become
/// one space; control characters, invisible formatting ones (bidi
/// overrides, zero-width) and `<>"` are dropped; at most [`NAME_LIMIT`].
/// `None` when nothing is left. Never the user id.
pub fn author_name(from: &User) -> Option<String> {
    from.username
        .as_deref()
        .and_then(|name| clean_name(name, NAME_LIMIT))
        .or_else(|| {
            from.first_name
                .as_deref()
                .and_then(|name| clean_name(name, NAME_LIMIT))
        })
}

/// How a person is named in a share line (TASK-064): the first and last
/// name, else the username; cleaned and bounded as [`author_name`].
pub fn display_name(from: &User) -> Option<String> {
    let name: Vec<&str> = [from.first_name.as_deref(), from.last_name.as_deref()]
        .into_iter()
        .flatten()
        .collect();
    clean_name(&name.join(" "), NAME_LIMIT).or_else(|| {
        from.username
            .as_deref()
            .and_then(|name| clean_name(name, NAME_LIMIT))
    })
}

/// A group's title as the hub shows it (TASK-069): cleaned like
/// [`author_name`], at most [`GROUP_TITLE_LIMIT`].
pub fn group_title(raw: &str) -> Option<String> {
    clean_name(raw, GROUP_TITLE_LIMIT)
}

/// [`author_name`]'s cleaning of one name, at most `limit` UTF-16 units.
fn clean_name(raw: &str, limit: usize) -> Option<String> {
    let invisible = |c: char| {
        matches!(c, '\u{00AD}' | '\u{061C}' | '\u{180E}' | '\u{FEFF}'
            | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}')
    };
    let kept: String = raw
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|&c| !c.is_control() && !invisible(c) && !matches!(c, '<' | '>' | '"'))
        .collect();
    let name = kept.split_whitespace().collect::<Vec<_>>().join(" ");
    (!name.is_empty()).then(|| cut(&name, limit))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceMessage {
    pub chat: Chat,
    pub kind: ServiceKind,
    pub message_id: i64,
    pub thread_id: Option<i64>,
    /// Who did it (the bot for its own topic edits and pins). Never logged.
    pub from: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceKind {
    TopicCreated,
    TopicEdited,
    TopicClosed,
    TopicReopened,
    /// A message was pinned: its id (TASK-029).
    Pinned(i64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ignored {
    /// Sender is not in the allowlist.
    NotAllowed,
    /// No `from` (channel posts and similar).
    NoSender,
    /// A chat the hub does not know: no known group, no allowlisted user's
    /// private chat.
    OtherChat,
    /// An allowlisted user's private chat while the hub serves none (the
    /// bot has no topics in private chats, TASK-063).
    PrivateChat,
    /// An update type the hub does not handle.
    Unsupported,
    /// The update did not match the expected shape.
    Malformed,
}

fn service_kind(message: &Message) -> Option<ServiceKind> {
    if message.forum_topic_created.is_some() {
        Some(ServiceKind::TopicCreated)
    } else if message.forum_topic_edited.is_some() {
        Some(ServiceKind::TopicEdited)
    } else if message.forum_topic_closed.is_some() {
        Some(ServiceKind::TopicClosed)
    } else if message.forum_topic_reopened.is_some() {
        Some(ServiceKind::TopicReopened)
    } else {
        message
            .pinned_message
            .as_ref()
            .map(|pinned| ServiceKind::Pinned(pinned.message_id))
    }
}

/// The chat of a message: a known group, or the private chat of an
/// allowlisted user (a private chat's id is its user's id). Anything else is
/// no chat of the hub.
fn chat_of(chat: &MessageChat, groups: &KnownGroups, allowlist: &Allowlist) -> Option<Chat> {
    if chat.kind != "private" && groups.contains(chat.id) {
        return Some(Chat::Group(GroupChat::of(chat.id)));
    }
    (chat.kind == "private" && allowlist.contains(chat.id))
        .then(|| Chat::Private(PrivateChat::of_user(chat.id)))
}

/// A group or supergroup chat (TASK-069).
fn is_group(chat: &MessageChat) -> bool {
    matches!(chat.kind.as_str(), "group" | "supergroup")
}

/// The bot a `/connect` text names: `Some(None)` for a bare `/connect`,
/// `Some(Some(name))` for `/connect@name`; `None` for any other text.
fn connect_target(text: &str) -> Option<Option<String>> {
    let word = text.split_whitespace().next()?;
    let (command, target) = match word.split_once('@') {
        Some((command, target)) => (command, Some(target.to_owned())),
        None => (word, None),
    };
    command.eq_ignore_ascii_case("/connect").then_some(target)
}

/// `/connect` of an allowlisted user in a group, known or not (TASK-069).
fn connect_of(message: &Message, allowlist: &Allowlist) -> Option<ConnectInput> {
    if !is_group(&message.chat) || message.forward_origin.is_some() {
        return None;
    }
    let target = connect_target(message.text.as_deref()?)?;
    let sender = message
        .from
        .as_ref()
        .filter(|from| allowlist.contains(from.id))?
        .id;
    Some(ConnectInput {
        chat: GroupChat::of(message.chat.id),
        supergroup: message.chat.kind == "supergroup",
        title: message.chat.title.as_deref().and_then(group_title),
        is_forum: message.chat.is_forum,
        thread_id: message
            .message_thread_id
            .filter(|_| message.is_topic_message),
        target,
        sender: PrivateChat::of_user(sender),
    })
}

/// Who first wrote a forwarded message (TASK-081). A `user` origin without
/// a real user id is no user.
fn origin_of(origin: &MessageOrigin) -> Origin {
    match origin.kind.as_str() {
        "user" => match &origin.sender_user {
            Some(user) if user.id > 0 => Origin::User {
                user: PrivateChat::of_user(user.id),
                is_bot: user.is_bot,
                name: display_name(user),
                username: user
                    .username
                    .as_deref()
                    .and_then(|name| clean_name(name, NAME_LIMIT)),
            },
            _ => Origin::Other,
        },
        "hidden_user" => Origin::Hidden,
        _ => Origin::Other,
    }
}

/// `/start inv_<code>` (TASK-081): someone not allowlisted, no bot, in their
/// own private chat with the bot, typed (not forwarded), exactly two words.
fn invite_of(message: &Message, allowlist: &Allowlist) -> Option<InviteInput> {
    let from = message.from.as_ref()?;
    if message.chat.kind != "private"
        || from.id != message.chat.id
        || from.is_bot
        || allowlist.contains(from.id)
        || message.forward_origin.is_some()
    {
        return None;
    }
    let mut words = message.text.as_deref()?.split_whitespace();
    let (Some("/start"), Some(payload), None) = (words.next(), words.next(), words.next()) else {
        return None;
    };
    if !people::is_invite_payload(payload) {
        return None;
    }
    Some(InviteInput {
        user: PrivateChat::of_user(from.id),
        code: InviteCode(payload[people::INVITE_PREFIX.len()..].to_owned()),
        name: display_name(from),
        username: from
            .username
            .as_deref()
            .and_then(|name| clean_name(name, NAME_LIMIT)),
    })
}

/// Classifies one parsed update. Service messages are recognised before the
/// allowlist check because the bot itself is their sender.
pub fn classify(update: Update, groups: &KnownGroups, allowlist: &Allowlist) -> Routed {
    if let Some(mut message) = update.message {
        let rich_media = message.media.rich_message.take().and_then(|rich| {
            let (body, media) = rich_markdown(&rich);
            if media.is_some() || message.text.is_none() {
                message.text = Some(body).filter(|text| !text.trim().is_empty());
            }
            media
        });
        if control_text(message.text.as_deref(), rich_media.as_ref()).is_some() {
            if let Some(connect) = connect_of(&message, allowlist) {
                return Routed::Connect(connect);
            }
            if let Some(invite) = invite_of(&message, allowlist) {
                return Routed::Invite(invite);
            }
        }
        let Some(chat) = chat_of(&message.chat, groups, allowlist) else {
            return Routed::Ignored(Ignored::OtherChat);
        };
        if let Some(kind) = service_kind(&message) {
            return Routed::Service(ServiceMessage {
                chat,
                kind,
                message_id: message.message_id,
                thread_id: message.message_thread_id,
                from: message.from.as_ref().map(|from| from.id),
            });
        }
        let Some(from) = message.from.take() else {
            return Routed::Ignored(Ignored::NoSender);
        };
        if !allowlist.contains(from.id) {
            return Routed::Ignored(Ignored::NotAllowed);
        }
        let author = author_name(&from);
        let from_name = author.clone().filter(|_| allowlist.is_team());
        let from_username = from_name.is_some() && from.username.is_some();
        let display_name = display_name(&from);
        let media = rich_media.or_else(|| media(&mut message).map(InboundMedia::Classic));
        let thread_id = message
            .message_thread_id
            .filter(|_| message.is_topic_message);
        // A forward in the General of a private chat names a person to add
        // (TASK-081); in a topic or a group it is a message as any other.
        if let (Chat::Private(private), None, Some(origin)) =
            (chat, thread_id, message.forward_origin.as_deref())
        {
            return Routed::Forward(ForwardInput {
                chat: private,
                message_id: message.message_id,
                origin: origin_of(origin),
            });
        }
        let replied = message
            .reply_to_message
            .filter(|replied| replied.message_id != 0 && Some(replied.message_id) != thread_id);
        let reply_to = replied.as_ref().map(|replied| replied.message_id);
        let reply_from = replied
            .as_ref()
            .and_then(|replied| replied.from)
            .map(|from| from.id);
        let quote = replied.and_then(|replied| {
            let replied = *replied;
            let words = |text: Option<String>| text.filter(|text| !text.trim().is_empty());
            words(message.quote.map(|quote| quote.text))
                .or_else(|| words(replied.text))
                .or_else(|| words(replied.caption))
                // A rich message has no `text` (TASK-075).
                .or_else(|| words(replied.rich_message.as_deref().map(rich_words)))
                .map(|text| cut(&text, QUOTE_LIMIT))
        });
        return Routed::Input(Inbound {
            chat,
            sender: PrivateChat::of_user(from.id),
            message_id: message.message_id,
            thread_id,
            text: message.text,
            reply_to,
            reply_from,
            quote,
            forwarded: message.forward_origin.is_some(),
            media,
            from_name,
            from_username,
            author,
            display_name,
        });
    }

    if let Some(query) = update.callback_query {
        let chat = match &query.message {
            Some(message) => match chat_of(&message.chat, groups, allowlist) {
                Some(chat) => Some(chat),
                None => return Routed::Ignored(Ignored::OtherChat),
            },
            None => None,
        };
        let Some(from) = query.from else {
            return Routed::Ignored(Ignored::NoSender);
        };
        if !allowlist.contains(from.id) {
            return Routed::Ignored(Ignored::NotAllowed);
        }
        let thread_id = query.message.as_ref().and_then(|message| {
            message
                .message_thread_id
                .filter(|_| message.is_topic_message)
        });
        return Routed::Callback(CallbackInput {
            query_id: query.id,
            data: query.data,
            chat,
            message_id: query.message.map(|message| message.message_id),
            thread_id,
            from_name: author_name(&from).filter(|_| allowlist.is_team()),
            display_name: display_name(&from),
            sender: PrivateChat::of_user(from.id),
        });
    }

    if let Some(changed) = update.my_chat_member {
        let chat = &changed.chat;
        if chat.kind == "private" {
            return Routed::Ignored(Ignored::Unsupported);
        }
        if !is_group(chat) {
            return Routed::Ignored(Ignored::OtherChat);
        }
        let by = changed
            .from
            .as_ref()
            .filter(|from| allowlist.contains(from.id))
            .map(|from| PrivateChat::of_user(from.id));
        return Routed::Member(MemberUpdate {
            chat: GroupChat::of(chat.id),
            supergroup: chat.kind == "supergroup",
            title: chat.title.as_deref().and_then(group_title),
            is_forum: chat.is_forum,
            member: changed.new_chat_member,
            by_allowed: by.is_some(),
            by,
        });
    }

    Routed::Ignored(Ignored::Unsupported)
}

/// Without topics in private chats the hub serves only the group:
/// everything from a private chat is ignored, as before TASK-061.
fn group_only(routed: Routed) -> Routed {
    let private = match &routed {
        Routed::Input(input) => input.chat.is_private(),
        Routed::Callback(input) => input.chat.is_some_and(Chat::is_private),
        Routed::Service(service) => service.chat.is_private(),
        Routed::Forward(_) | Routed::Invite(_) => true,
        Routed::Member(_) | Routed::Connect(_) | Routed::Ignored(_) => false,
    };
    if private {
        Routed::Ignored(Ignored::PrivateChat)
    } else {
        routed
    }
}

impl Inbound {
    /// Where the message was written.
    pub fn place(&self) -> Place {
        Place::new(self.chat, self.thread_id)
    }

    pub fn key(&self) -> MessageKey {
        MessageKey::new(self.chat, self.message_id)
    }
}

impl CallbackInput {
    /// The pressed message, when Telegram named it.
    pub fn message(&self) -> Option<MessageKey> {
        Some(MessageKey::new(self.chat?, self.message_id?))
    }

    /// The topic of the pressed message, when Telegram named it.
    pub fn topic(&self) -> Option<Place> {
        Some(Place::topic(self.chat?, self.thread_id?))
    }
}

/// Routes a raw `getUpdates` batch. Returns the next offset and the routed
/// updates. A malformed update is skipped, not fatal, and still advances the
/// offset so it is not fetched again.
///
/// The next offset is one past the highest `update_id` of this batch, even
/// when that is below `offset`: after a week without updates Telegram picks
/// the next id at random, and keeping the old, higher offset would fetch and
/// handle the same update again on every call.
pub fn route_batch(
    raw: Vec<Value>,
    offset: Option<i64>,
    groups: &KnownGroups,
    allowlist: &Allowlist,
) -> (Option<i64>, Vec<Routed>) {
    route_batch_with(raw, offset, groups, allowlist, false)
}

/// [`route_batch`]; `private`: the private chats of allowlisted users are
/// served too (TASK-063, the bot has topics there).
pub fn route_batch_with(
    raw: Vec<Value>,
    offset: Option<i64>,
    groups: &KnownGroups,
    allowlist: &Allowlist,
    private: bool,
) -> (Option<i64>, Vec<Routed>) {
    let mut highest: Option<i64> = None;
    let mut routed = Vec::with_capacity(raw.len());
    for value in raw {
        if let Some(id) = value.get("update_id").and_then(Value::as_i64) {
            highest = Some(highest.map_or(id, |current| current.max(id)));
        }
        let item = match serde_json::from_value::<Update>(value) {
            Ok(update) if private => classify(update, groups, allowlist),
            Ok(update) => group_only(classify(update, groups, allowlist)),
            Err(_) => Routed::Ignored(Ignored::Malformed),
        };
        match &item {
            Routed::Ignored(reason) => debug!(?reason, "update ignored"),
            Routed::Service(service) => debug!(kind = ?service.kind, "forum service message"),
            Routed::Input(_)
            | Routed::Callback(_)
            | Routed::Member(_)
            | Routed::Connect(_)
            | Routed::Forward(_)
            | Routed::Invite(_) => {}
        }
        routed.push(item);
    }
    let next = highest.map(|id| id.saturating_add(1)).or(offset);
    (next, routed)
}

/// Where updates come from: `BotApi` in production, a fake in tests.
pub trait UpdateSource {
    fn get_updates(
        &self,
        offset: Option<i64>,
        timeout: Duration,
    ) -> impl Future<Output = Result<Vec<Value>, ApiError>> + Send;
}

impl UpdateSource for BotApi {
    async fn get_updates(
        &self,
        offset: Option<i64>,
        timeout: Duration,
    ) -> Result<Vec<Value>, ApiError> {
        BotApi::get_updates(self, offset, timeout).await
    }
}

fn stalled_batch_backoff(
    batch_len: usize,
    previous: Option<i64>,
    next: Option<i64>,
) -> Option<Duration> {
    (batch_len > 0 && next == previous).then_some(STALLED_BATCH_BACKOFF)
}

/// Saves `offset`, retrying twice. A save that still fails is logged and the
/// poll goes on: an unwritable state directory must not stop the hub; the
/// cost is that a restart before the next successful save repeats the batch.
async fn save_offset_once(store: &OffsetStore, offset: i64) -> io::Result<()> {
    let store = store.clone();
    tokio::task::spawn_blocking(move || store.save(offset))
        .await
        .map_err(|_| io::Error::other("offset save worker failed"))?
}

async fn save_offset(store: &OffsetStore, offset: i64) {
    let mut result = save_offset_once(store, offset).await;
    for wait in SAVE_RETRY_WAITS {
        if result.is_ok() {
            return;
        }
        tokio::time::sleep(wait).await;
        result = save_offset_once(store, offset).await;
    }
    if let Err(error) = result {
        warn!(kind = ?error.kind(), "cannot save the getUpdates offset; a restart may repeat this batch");
    }
}

/// Long-polls forever and hands every routed update to `handle`. Errors never
/// stop the loop: 429 waits `retry_after`, other errors back off up to 30 s.
///
/// Starts from the offset in `store` and saves each new offset before the
/// batch is handled: a crash in between skips those updates instead of
/// handling them twice (at most once, so a command is never answered twice).
pub async fn poll<S: UpdateSource>(
    source: &S,
    groups: &KnownGroups,
    allowlist: &Allowlist,
    store: &OffsetStore,
    handle: impl FnMut(Routed),
) {
    poll_until(
        source,
        groups,
        allowlist,
        false,
        store,
        handle,
        std::future::pending(),
    )
    .await;
}

/// [`poll`] until `stop` completes. It is only noticed while no batch is
/// being handled: a batch whose offset was saved is always handed out whole,
/// and an interrupted `getUpdates` confirms nothing, so its updates come again.
/// `private`: as in [`route_batch_with`]; `groups`: read for each batch, so
/// a group the actor adds counts from the next one.
pub async fn poll_until<S: UpdateSource>(
    source: &S,
    groups: &KnownGroups,
    allowlist: &Allowlist,
    private: bool,
    store: &OffsetStore,
    mut handle: impl FnMut(Routed),
    stop: impl Future<Output = ()>,
) {
    let mut stop = pin!(stop);
    let mut offset = store.load();
    let mut backoff = Duration::from_secs(1);
    loop {
        let result = tokio::select! {
            biased;
            () = &mut stop => return,
            result = source.get_updates(offset, POLL_TIMEOUT) => result,
        };
        let wait = match result {
            Ok(raw) => {
                backoff = Duration::from_secs(1);
                let batch_len = raw.len();
                let previous = offset;
                let (next, routed) = route_batch_with(raw, offset, groups, allowlist, private);
                offset = next;
                if next != previous
                    && let Some(next) = next
                {
                    save_offset(store, next).await;
                }
                routed.into_iter().for_each(&mut handle);
                let wait = stalled_batch_backoff(batch_len, previous, next);
                if let Some(wait) = wait {
                    warn!(?wait, "getUpdates batch did not contain an update_id");
                }
                wait
            }
            Err(error) => {
                if let Some(at) = super::flood::retry_at(&error) {
                    // The gate rechecks wider/extended pauses at the next start.
                    tokio::select! {
                        biased;
                        () = &mut stop => return,
                        () = tokio::time::sleep_until(at) => {}
                    }
                    continue;
                }
                warn!(?backoff, "getUpdates failed");
                let wait = backoff;
                backoff = (backoff * 2).min(MAX_BACKOFF);
                Some(wait)
            }
        };
        if let Some(wait) = wait {
            tokio::select! {
                biased;
                () = &mut stop => return,
                () = tokio::time::sleep(wait) => {}
            }
        }
    }
}

/// The words of a rich message (TASK-075) for a reply quote: the text of
/// its blocks in order, one line each (a table row as its cells joined by
/// ` | `), blank ones left out. Its `text` is a string, or inline parts
/// (strings and objects with a `text` of their own) in an array.
fn rich_words(rich: &Value) -> String {
    let mut lines = Vec::new();
    rich_lines(rich, 0, &mut lines);
    lines.join("\n")
}

fn rich_lines(value: &Value, depth: usize, lines: &mut Vec<String>) {
    if depth > RICH_DEPTH {
        return;
    }
    match value {
        Value::Array(blocks) => {
            for block in blocks {
                rich_lines(block, depth + 1, lines);
            }
        }
        Value::Object(block) => {
            let mut push = |line: String| {
                if !line.trim().is_empty() {
                    lines.push(line);
                }
            };
            push(inline_words(value, depth));
            if let Some(Value::Array(rows)) = block.get("cells") {
                for row in rows {
                    let cells: Vec<String> = row
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|cell| inline_words(cell, depth + 1))
                        .collect();
                    push(cells.join(" | "));
                }
            }
            for key in ["blocks", "items"] {
                if let Some(nested) = block.get(key) {
                    rich_lines(nested, depth + 1, lines);
                }
            }
        }
        _ => {}
    }
}

/// The inline text of a block or part: its `text` (a formula's
/// `expression`), recursively.
fn inline_words(value: &Value, depth: usize) -> String {
    if depth > RICH_DEPTH {
        return String::new();
    }
    match value {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .map(|part| inline_words(part, depth + 1))
            .collect(),
        Value::Object(part) => match (part.get("text"), part.get("expression")) {
            (Some(text), _) => inline_words(text, depth + 1),
            (None, Some(Value::String(expression))) => expression.clone(),
            _ => String::new(),
        },
        _ => String::new(),
    }
}

/// Render the visible body and collect only the message's own media in the
/// same traversal. The text bound never limits discovery of later files.
fn rich_markdown(rich: &Value) -> (String, Option<InboundMedia>) {
    let mut media = RichMedia::default();
    let mut body = md_blocks(rich.get("blocks"), 0, &mut media).join("\n\n");
    let overflow_notice = match media.count.saturating_sub(RICH_MEDIA_LIMIT) {
        0 => String::new(),
        extra => format!("\n\nещё {extra} вложений не доставлено"),
    };
    if body.len() <= RICH_TEXT_LIMIT - overflow_notice.len() {
        media.unfiled_captions.clear(); // every marker will be visible
    }
    cap(&mut body, RICH_TEXT_LIMIT - overflow_notice.len());
    body.push_str(&overflow_notice);
    (
        body,
        (media.count != 0).then_some(InboundMedia::Rich {
            files: media.files,
            unfiled_captions: media.unfiled_captions,
        }),
    )
}

fn cap(text: &mut String, limit: usize) {
    if text.len() > limit {
        text.truncate(text.floor_char_boundary(limit - '…'.len_utf8()));
        text.push('…');
    }
}

const RICH_MEDIA_LIMIT: usize = 20;

#[derive(Default)]
struct RichMedia {
    count: usize,
    unfiled_captions: Vec<String>,
    files: Vec<Media>,
}

fn rich_attachment(block: &Value, kind: FileKind) -> Option<Attachment> {
    if kind == FileKind::Photo {
        let photo = block
            .get("photo")?
            .as_array()?
            .iter()
            .filter_map(|v| PhotoSize::deserialize(v).ok())
            .filter(|p| !p.file_id.trim().is_empty())
            .max_by_key(|p| (p.width.saturating_mul(p.height), p.file_size))?;
        Some(Attachment {
            kind,
            file_id: photo.file_id,
            size: photo.file_size,
            name: None,
        })
    } else {
        let info = FileInfo::deserialize(block.get(str_of(block, "type"))?).ok()?;
        (!info.file_id.trim().is_empty()).then_some(Attachment {
            kind,
            file_id: info.file_id,
            size: info.file_size,
            name: info.file_name,
        })
    }
}

/// The markdown of each block of `blocks` that shows something.
fn md_blocks(blocks: Option<&Value>, depth: usize, media: &mut RichMedia) -> Vec<String> {
    blocks
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|block| md_block(block, depth + 1, media))
        .filter(|block| !block.trim().is_empty())
        .collect()
}

fn md_block(block: &Value, depth: usize, media: &mut RichMedia) -> String {
    if depth > RICH_DEPTH {
        return String::new();
    }
    let kind = str_of(block, "type");
    match kind {
        "heading" => {
            let size = block.get("size").and_then(Value::as_u64).unwrap_or(1);
            let text = md_prose_with(|mode| inline(block.get("text"), depth, mode), true);
            match text {
                text if text.trim().is_empty() => String::new(),
                text => format!("{} {text}", "#".repeat(size.clamp(1, 6) as usize)),
            }
        }
        "pre" => {
            let code = inline(block.get("text"), depth, InlineMode::Plain);
            let fence = "`".repeat(longest_run(&code, '`').max(2) + 1);
            format!("{fence}{}\n{code}\n{fence}", str_of(block, "language"))
        }
        "divider" => "---".to_owned(),
        "mathematical_expression" => {
            let expr = str_of(block, "expression");
            let fence = "`".repeat(longest_run(expr, '`').max(2) + 1);
            format!("{fence}math\n{expr}\n{fence}")
        }
        "list" => md_list(block, depth, media),
        "table" => md_table(block, depth),
        "blockquote" | "expandable_blockquote" | "pullquote" => {
            let mut parts = md_blocks(block.get("blocks"), depth, media);
            if parts.is_empty() {
                parts.push(md_prose(block.get("text"), depth));
            }
            parts.push(md_prose(block.get("credit"), depth));
            parts.retain(|part| !part.trim().is_empty());
            parts
                .join("\n\n")
                .lines()
                .map(|line| format!("> {line}").trim_end().to_owned())
                .collect::<Vec<_>>()
                .join("\n")
        }
        "anchor" => String::new(),
        "buttons" => md_prose_with(
            |mode| {
                block["buttons"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|button| inline(button.get("text"), depth, mode))
                    .collect::<Vec<_>>()
                    .join(" · ")
            },
            false,
        ),
        "photo" | "video" | "animation" | "audio" | "document" | "voice_note" | "map" => {
            let (file_kind, label) = match kind {
                "photo" => (Some(FileKind::Photo), "фото"),
                "video" => (Some(FileKind::Video), "видео"),
                "animation" => (Some(FileKind::Animation), "анимация"),
                "audio" => (Some(FileKind::Audio), "аудио"),
                "document" => (Some(FileKind::Document), "документ"),
                "voice_note" => (Some(FileKind::Voice), "голосовое"),
                _ => (None, "карта"),
            };
            let mut caption = md_caption(block, depth, md_inline);
            cap(&mut caption, RICH_TEXT_LIMIT);
            // No literal line starts in the body: the caption and credit
            // are folded into one line after the generated placeholder prefix.
            let line = caption_line(&caption);
            let mut marker = label.to_owned();
            if let Some(kind) = file_kind {
                media.count += 1;
                let within_limit = media.count <= RICH_MEDIA_LIMIT;
                if let Some(file) = within_limit.then(|| rich_attachment(block, kind)).flatten() {
                    media.files.push(Media {
                        file,
                        caption: (!caption.is_empty()).then_some(caption),
                        album: None,
                        duration: None,
                    });
                } else {
                    if within_limit {
                        marker.push_str(" — файл недоступен");
                    }
                    if caption.contains('@') {
                        media.unfiled_captions.push(caption);
                    }
                }
            }
            if !line.is_empty() {
                marker.push_str(": ");
                marker.push_str(&line);
            }
            format!("[{marker}]")
        }
        // A paragraph, a footer, details, a collage and kinds yet unknown:
        // their text, summary, blocks and caption.
        _ => {
            let mut parts = vec![
                md_prose(block.get("text").or_else(|| block.get("expression")), depth),
                md_prose(block.get("summary"), depth),
            ];
            parts.extend(md_blocks(block.get("blocks"), depth, media));
            parts.push(md_caption(block, depth, md_prose));
            parts.retain(|part| !part.trim().is_empty());
            if parts.is_empty()
                && !matches!(
                    kind,
                    "paragraph" | "footer" | "details" | "collage" | "slideshow" | "thinking"
                )
            {
                return "[неизвестный блок]".to_owned();
            }
            parts.join("\n\n")
        }
    }
}

/// A list: `-` or `<value>.` per item, `[ ]`/`[x]` for a checkbox, the
/// item's further lines indented under its first.
fn md_list(list: &Value, depth: usize, media: &mut RichMedia) -> String {
    let items = list.get("items").and_then(Value::as_array);
    let item = |item: &Value| {
        let label = str_of(item, "label");
        let (marker, literal_label) = match (item.get("value").and_then(Value::as_i64), label) {
            (Some(value), _)
                if label.is_empty() || label.trim_end_matches('.').parse::<i64>().is_ok() =>
            {
                (format!("{value}."), false)
            }
            (_, "" | "•" | "-" | "*") => ("-".to_owned(), false),
            (_, "+") => ("+".to_owned(), false),
            _ => {
                let ordered = label.strip_suffix(['.', ')']).is_some_and(|digits| {
                    (1..=9).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
                });
                (label.to_owned(), !ordered)
            }
        };
        let flag = |key| item.get(key).and_then(Value::as_bool).unwrap_or(false);
        let check = match (flag("has_checkbox"), flag("is_checked")) {
            (true, true) => "[x] ",
            (true, false) => "[ ] ",
            (false, _) => "",
        };
        let body = md_blocks(item.get("blocks"), depth, media).join("\n");
        let indent = " ".repeat(marker.chars().count().min(20) + 1);
        let mut lines = body.lines();
        let mut out = format!("{marker} {check}{}", lines.next().unwrap_or_default());
        if literal_label {
            // Look at the emitted line, but only escape punctuation from the
            // custom label, not from already-rendered item content.
            out = escape_prose(&out, &out, 0..marker.len()).unwrap_or(out);
        }
        for line in lines {
            out.push('\n');
            if !line.is_empty() {
                out.push_str(&indent);
                out.push_str(line);
            }
        }
        out
    };
    items
        .into_iter()
        .flatten()
        .map(item)
        .collect::<Vec<_>>()
        .join("\n")
}

/// A GFM table: the first row is the head if marked, else the head is empty;
/// `|` in a cell escaped, line breaks as spaces (`colspan` and `rowspan`
/// are not kept: a spanned cell is one). Its caption after it.
fn md_table(table: &Value, depth: usize) -> String {
    let rows: Vec<&Vec<Value>> = table
        .get("cells")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        .collect();
    let width = rows.iter().map(|row| row.len()).max().unwrap_or(0);
    let caption = md_caption(table, depth, md_prose);
    let Some(head) = rows.first().filter(|_| width > 0) else {
        return caption;
    };
    let cell = |cell: Option<&Value>| {
        inline(
            cell.and_then(|cell| cell.get("text")),
            depth,
            InlineMode::TableCell,
        )
        .replace(['\r', '\n'], " ")
        .replace('|', "\\|")
    };
    let line = |row: &[Value]| {
        let cells: Vec<String> = (0..width).map(|at| cell(row.get(at))).collect();
        format!("| {} |", cells.join(" | "))
    };
    let rule: Vec<&str> = (0..width)
        .map(|at| match head.get(at).map(|cell| str_of(cell, "align")) {
            Some("center") => ":---:",
            Some("right") => "---:",
            _ => "---",
        })
        .collect();
    let header = head
        .iter()
        .any(|cell| cell["is_header"].as_bool() == Some(true));
    let mut lines = vec![
        if header { line(head) } else { line(&[]) },
        format!("| {} |", rule.join(" | ")),
    ];
    lines.extend(rows[usize::from(header)..].iter().map(|row| line(row)));
    if rows.iter().flat_map(|row| row.iter()).any(|cell| {
        ["rowspan", "colspan"]
            .iter()
            .any(|k| cell[k].as_u64().unwrap_or(1) > 1)
    }) {
        lines.push("\n(Объединённые ячейки показаны без объединения.)".to_owned());
    }
    if !caption.trim().is_empty() {
        lines.push(String::new());
        lines.push(caption);
    }
    lines.join("\n")
}

/// The one-line form of a caption used inside its markdown placeholder.
pub(super) fn caption_line(caption: &str) -> String {
    caption.replace("\r\n", " ").replace(['\n', '\r'], " ")
}

/// The caption of a block: a `RichBlockCaption`'s text (an object without
/// a `type`), or a table's own rich text.
fn md_caption(block: &Value, depth: usize, render: fn(Option<&Value>, usize) -> String) -> String {
    match block.get("caption") {
        Some(caption) if caption.is_object() && caption.get("type").is_none() => ["text", "credit"]
            .iter()
            .map(|k| render(caption.get(k), depth))
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        caption => render(caption, depth),
    }
}

/// Render text at block level before adding structural prefixes, such as a
/// list bullet or a quote marker. Check assembled lines: a marker can span
/// several adjacent literal fragments.
fn md_prose(value: Option<&Value>, depth: usize) -> String {
    md_prose_with(|mode| inline(value, depth, mode), false)
}

fn md_prose_with(render: impl Fn(InlineMode) -> String, skip_first_line: bool) -> String {
    let text = render(InlineMode::Markdown);
    // A heading's first line follows its generated ATX prefix. Continuation
    // lines, unlike that title, stand on their own.
    let start = if skip_first_line {
        text.find(['\r', '\n']).map_or(text.len(), |at| at + 1)
    } else {
        0
    };
    // Mask generated inline syntax when finding escapes, not in the output.
    let masked;
    let source = if text.contains(['`', '*', '<']) {
        if !text[start..]
            .split(['\r', '\n'])
            .any(|line| block_escape_at(line).is_some())
        {
            return text;
        }
        masked = render(InlineMode::BlockMask);
        &masked
    } else {
        &text
    };
    escape_prose(&text, source, start..text.len()).unwrap_or(text)
}

/// Escape block punctuation only in `literal`, using an offset-preserving
/// mask when the source includes generated inline syntax.
fn escape_prose(text: &str, source: &str, literal: std::ops::Range<usize>) -> Option<String> {
    let mut offset = literal.start;
    let mut from = 0;
    let mut escaped = String::new();
    for line in source[offset..].split_inclusive(['\r', '\n']) {
        if offset >= literal.end {
            break;
        }
        if let Some(at) = block_escape_at(line)
            .map(|at| offset + at)
            .filter(|&at| at < literal.end)
        {
            if escaped.is_empty() {
                escaped.reserve(text.len() + 1);
            }
            escaped.push_str(&text[from..at]);
            if text.as_bytes()[at] == b'<' {
                escaped.push_str("&lt;");
                from = at + 1;
            } else {
                escaped.push('\\');
                from = at;
            }
        }
        offset += line.len();
    }
    if escaped.is_empty() {
        return None;
    }
    escaped.push_str(&text[from..]);
    Some(escaped)
}

/// Byte offset of the punctuation that would introduce a GFM block.
fn block_escape_at(line: &str) -> Option<usize> {
    let line = line.trim_end_matches(['\r', '\n']);
    let marker = line.trim_start_matches(' ');
    let indent = line.len() - marker.len();
    if indent > 3 {
        return None;
    }
    let bytes = marker.as_bytes();
    let (&first, rest) = bytes.split_first()?;
    let space = |b| matches!(b, b' ' | b'\t');
    let spaced = |rest: &[u8]| rest.first().copied().is_some_and(space);
    match first {
        b'#' => {
            let hashes = bytes.iter().take_while(|&&b| b == b'#').count();
            (hashes <= 6 && spaced(&bytes[hashes..])).then_some(indent)
        }
        b'-' | b'+' | b'*' | b'>' if spaced(rest) => Some(indent),
        b'-' | b'*' | b'_' if bytes.iter().all(|&b| b == first || space(b)) => {
            (bytes.iter().filter(|&&b| b == first).count() >= 3).then_some(indent)
        }
        b'=' if rest.iter().skip_while(|&&b| b == b'=').all(|&b| space(b)) => Some(indent),
        b'<' if rest
            .first()
            .is_some_and(|b| b.is_ascii_alphabetic() || matches!(b, b'!' | b'/' | b'?')) =>
        {
            Some(indent)
        }
        b'0'..=b'9' => {
            let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
            // Escape the delimiter, not the digit (which GFM cannot escape).
            (digits <= 9 && matches!(bytes[digits..], [b'.' | b')', b' ' | b'\t', ..]))
                .then_some(indent + digits)
        }
        _ => None,
    }
}

/// Rich text as inline markdown.
fn md_inline(text: Option<&Value>, depth: usize) -> String {
    inline(text, depth, InlineMode::Markdown)
}

#[derive(Clone, Copy)]
enum InlineMode {
    Markdown,
    // Same byte offsets as Markdown, with generated stars, code and tags masked.
    BlockMask,
    TableCell,
    Plain,
}

fn inline(text: Option<&Value>, depth: usize, mode: InlineMode) -> String {
    if depth > RICH_DEPTH {
        return String::new();
    }
    let literal = |text: &str| match mode {
        // The table parser strips the escape before each pipe first. The
        // inline parser then needs two backslashes per literal one, except
        // inside code spans, whose contents are rendered in Plain mode.
        InlineMode::TableCell => text.replace('\\', "\\\\"),
        _ => text.to_owned(),
    };
    match text {
        Some(Value::String(text)) => literal(text),
        Some(Value::Array(parts)) => parts
            .iter()
            .map(|part| inline(Some(part), depth + 1, mode))
            .collect(),
        Some(part @ Value::Object(_)) => {
            let inner = || {
                inline(
                    part.get("text").or_else(|| part.get("expression")),
                    depth + 1,
                    mode,
                )
            };
            match str_of(part, "type") {
                "anchor" => String::new(),
                "button" => inline(part["button"].get("text"), depth + 1, mode),
                "custom_emoji" => literal(str_of(part, "alternative_text")),
                _ if matches!(mode, InlineMode::Plain) => inner(),
                kind @ ("underline" | "subscript" | "superscript") => {
                    let tag = match kind {
                        "underline" => "u",
                        "subscript" => "sub",
                        _ => "sup",
                    };
                    let open = if matches!(mode, InlineMode::BlockMask) {
                        'x'
                    } else {
                        '<'
                    };
                    format!("{open}{tag}>{}{open}/{tag}>", inner())
                }
                "spoiler" => wrap("||", &inner()),
                "marked" => wrap("==", &inner()),
                kind @ ("email_address" | "phone_number") => {
                    let scheme = if kind == "email_address" {
                        "mailto"
                    } else {
                        "tel"
                    };
                    format!("[{}]({scheme}:{})", inner(), str_of(part, kind))
                }
                kind @ ("bold" | "italic") => {
                    let marker = match (kind, mode) {
                        ("bold", InlineMode::BlockMask) => "xx",
                        ("italic", InlineMode::BlockMask) => "x",
                        ("bold", _) => "**",
                        _ => "*",
                    };
                    wrap(marker, &inner())
                }
                "strikethrough" => wrap("~~", &inner()),
                "code" => {
                    let code = code_span(&inline(part.get("text"), depth + 1, InlineMode::Plain));
                    if matches!(mode, InlineMode::BlockMask) {
                        "x".repeat(code.len())
                    } else {
                        code
                    }
                }
                "url" => {
                    let label_text = inner();
                    let url = str_of(part, "url");
                    let label = literal(url);
                    // The mask must make the same bare-link choice as Markdown.
                    let bare = label_text.is_empty()
                        || if matches!(mode, InlineMode::BlockMask) {
                            inline(
                                part.get("text").or_else(|| part.get("expression")),
                                depth + 1,
                                InlineMode::Markdown,
                            ) == label
                        } else {
                            label_text == label
                        };
                    if bare {
                        label
                    } else {
                        format!("[{label_text}]({url})")
                    }
                }
                "mathematical_expression" => format!("${}$", str_of(part, "expression")),
                _ if part.get("text").is_none() && part.get("expression").is_none() => {
                    "[неизвестный текст]".to_owned()
                }
                _ => inner(),
            }
        }
        _ => String::new(),
    }
}

/// `inner` between two `marker`s, its edge whitespace kept outside them.
fn wrap(marker: &str, inner: &str) -> String {
    let core = inner.trim();
    if core.is_empty() {
        return inner.to_owned();
    }
    let start = inner.len() - inner.trim_start().len();
    let end = start + core.len();
    format!("{}{marker}{core}{marker}{}", &inner[..start], &inner[end..])
}

/// `code` as a code span, fenced by more backticks than it holds in a row.
fn code_span(code: &str) -> String {
    // CommonMark replaces each line ending with one space in a span. Do it
    // before block parsing can mistake a continuation for a setext underline.
    let normalized;
    let code = if code.contains(['\r', '\n']) {
        normalized = code.replace("\r\n", " ").replace(['\r', '\n'], " ");
        normalized.as_str()
    } else {
        code
    };
    match longest_run(code, '`') {
        _ if code.is_empty() => String::new(),
        0 => format!("`{code}`"),
        run => {
            let ticks = "`".repeat(run + 1);
            format!("{ticks} {code} {ticks}")
        }
    }
}

/// The most `c` in a row in `text`.
fn longest_run(text: &str, c: char) -> usize {
    text.split(|other| other != c)
        .map(str::len)
        .max()
        .unwrap_or(0)
}

/// A string field of a rich object, empty when it is none.
fn str_of<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const CHAT: i64 = -1000000000001;
    const GROUP: Chat = Chat::Group(GroupChat::of(CHAT));
    const ALLOWED: i64 = 1001;
    const STRANGER: i64 = 2002;
    const BOT: i64 = 3003;

    fn allowlist() -> Allowlist {
        [ALLOWED].into_iter().collect()
    }

    fn groups() -> KnownGroups {
        KnownGroups::of([GroupChat::of(CHAT)])
    }

    fn message(from: i64, extra: Value) -> Value {
        let mut message = json!({
            "message_id": 10,
            "message_thread_id": 7,
            "is_topic_message": true,
            "date": 1,
            "from": { "id": from, "is_bot": false, "first_name": "x" },
            "chat": { "id": CHAT, "type": "supergroup", "is_forum": true },
        });
        if let (Some(target), Some(extra)) = (message.as_object_mut(), extra.as_object()) {
            target.extend(extra.clone());
        }
        message
    }

    fn route_one(update: Value) -> Routed {
        let (_, mut routed) = route_batch(vec![update], None, &groups(), &allowlist());
        routed.remove(0)
    }

    #[test]
    fn allowlisted_text_is_input_and_strangers_are_dropped() {
        let ok = route_one(
            json!({ "update_id": 1, "message": message(ALLOWED, json!({ "text": "hi" })) }),
        );
        assert_eq!(
            ok,
            Routed::Input(Inbound {
                chat: GROUP,
                sender: PrivateChat::of_user(ALLOWED),
                message_id: 10,
                thread_id: Some(7),
                text: Some("hi".to_owned()),
                reply_to: None,
                quote: None,
                forwarded: false,
                media: None,
                from_name: None,
                from_username: false,
                author: Some("x".to_owned()),
                display_name: Some("x".to_owned()),
                reply_from: None,
            })
        );

        let stranger = route_one(
            json!({ "update_id": 2, "message": message(STRANGER, json!({ "text": "hi" })) }),
        );
        assert_eq!(stranger, Routed::Ignored(Ignored::NotAllowed));

        let callback = |from: i64| {
            json!({ "update_id": 3, "callback_query": {
                "id": "q1", "from": { "id": from, "is_bot": false, "first_name": "x" },
                "chat_instance": "c", "data": "allow:abcde",
                "message": message(BOT, json!({ "text": "prompt" })),
            }})
        };
        assert_eq!(
            route_one(callback(STRANGER)),
            Routed::Ignored(Ignored::NotAllowed)
        );
        assert_eq!(
            route_one(callback(ALLOWED)),
            Routed::Callback(CallbackInput {
                chat: Some(GROUP),
                query_id: "q1".to_owned(),
                data: Some("allow:abcde".to_owned()),
                message_id: Some(10),
                thread_id: Some(7),
                from_name: None,
                display_name: Some("x".to_owned()),
                sender: PrivateChat::of_user(ALLOWED),
            })
        );
    }

    #[test]
    fn a_team_names_the_author_of_messages_and_presses_and_one_person_does_not() {
        const MATE: i64 = 1002;
        let team: Allowlist = [ALLOWED, MATE].into_iter().collect();
        let route = |update: Value, allowlist: &Allowlist| {
            let (_, mut routed) = route_batch(vec![update], None, &groups(), allowlist);
            routed.remove(0)
        };
        let from =
            json!({ "id": MATE, "is_bot": false, "first_name": "Анна", "username": "anna_k" });
        let mut text = message(MATE, json!({ "text": "hi" }));
        text["from"] = from.clone();
        let press = json!({ "update_id": 2, "callback_query": {
            "id": "q1", "from": from, "chat_instance": "c", "data": "allow:abcde",
            "message": message(BOT, json!({ "text": "prompt" })),
        }});
        let text = json!({ "update_id": 1, "message": text });
        match route(text.clone(), &team) {
            Routed::Input(input) => {
                assert_eq!(input.from_name.as_deref(), Some("anna_k"));
                assert!(input.from_username);
            }
            other => panic!("{other:?}"),
        }
        let mut unnamed = text.clone();
        unnamed["message"]["from"]["username"].take();
        match route(unnamed, &team) {
            Routed::Input(input) => {
                assert_eq!(input.from_name.as_deref(), Some("Анна"));
                assert!(!input.from_username, "a first name mentions nobody");
            }
            other => panic!("{other:?}"),
        }
        match route(press.clone(), &team) {
            Routed::Callback(input) => assert_eq!(input.from_name.as_deref(), Some("anna_k")),
            other => panic!("{other:?}"),
        }
        // One person: no names, as before the team mode.
        let alone: Allowlist = [MATE].into_iter().collect();
        assert!(matches!(
            route(text.clone(), &alone),
            Routed::Input(Inbound {
                from_name: None,
                from_username: false,
                ..
            })
        ));
        // The name, not the username, signs a share line either way
        // (TASK-064).
        assert!(matches!(
            route(press, &alone),
            Routed::Callback(CallbackInput {
                from_name: None,
                display_name: Some(ref name),
                ..
            }) if name == "Анна"
        ));
        assert!(matches!(
            route(text, &alone),
            Routed::Input(Inbound {
                author: Some(ref author),
                display_name: Some(ref name),
                ..
            }) if author == "anna_k" && name == "Анна"
        ));
    }

    #[test]
    fn a_display_name_is_the_name_else_the_username() {
        let user = |username: Option<&str>, first: Option<&str>, last: Option<&str>| User {
            id: 987654321,
            is_bot: false,
            username: username.map(str::to_owned),
            first_name: first.map(str::to_owned),
            last_name: last.map(str::to_owned),
            ..User::default()
        };
        assert_eq!(
            display_name(&user(Some("anna_k"), Some("Анна"), Some("Кузнецова"))).as_deref(),
            Some("Анна Кузнецова")
        );
        assert_eq!(
            display_name(&user(Some("anna_k"), None, Some("Кузнецова"))).as_deref(),
            Some("Кузнецова")
        );
        assert_eq!(
            display_name(&user(Some("anna_k"), Some("\u{200B}"), None)).as_deref(),
            Some("anna_k")
        );
        assert_eq!(
            display_name(&user(None, Some(" Иван\n"), Some("<Петров>"))).as_deref(),
            Some("Иван Петров")
        );
        assert_eq!(display_name(&user(None, None, None)), None);
    }

    #[test]
    fn an_author_name_is_cleaned_and_bounded() {
        let user = |username: Option<&str>, first_name: Option<&str>| User {
            id: 987654321,
            is_bot: false,
            username: username.map(str::to_owned),
            first_name: first_name.map(str::to_owned),
            ..User::default()
        };
        assert_eq!(
            author_name(&user(Some("anna_k"), Some("Анна"))).as_deref(),
            Some("anna_k")
        );
        assert_eq!(
            author_name(&user(None, Some("Анна"))).as_deref(),
            Some("Анна")
        );
        // Line breaks, tabs, controls, bidi overrides, zero-width and tag
        // characters go; runs of spaces become one.
        assert_eq!(
            author_name(&user(
                None,
                Some("  Иван\n\tПетров\u{0007}\u{202E}\u{200B} <b>\"x\"  ")
            ))
            .as_deref(),
            Some("Иван Петров bx")
        );
        // Nothing visible left: the next choice, else no name at all.
        assert_eq!(
            author_name(&user(Some("\u{200B}"), Some("Анна"))).as_deref(),
            Some("Анна")
        );
        assert_eq!(author_name(&user(Some(" "), Some("\n"))), None);
        assert_eq!(author_name(&user(None, None)), None);
        let long = author_name(&user(None, Some(&"😀".repeat(100)))).unwrap();
        assert!(transcript::telegram_len(&long) <= NAME_LIMIT, "{long}");
        assert!(long.ends_with('…'));
    }

    #[test]
    fn only_an_explicit_reply_is_a_reply() {
        let reply_to = |extra: Value| match route_one(
            json!({ "update_id": 1, "message": message(ALLOWED, extra) }),
        ) {
            Routed::Input(input) => input.reply_to,
            other => panic!("not input: {other:?}"),
        };
        // Telegram points every topic message at the topic root (id 7 here).
        assert_eq!(
            reply_to(json!({ "text": "hi", "reply_to_message": { "message_id": 7 } })),
            None
        );
        assert_eq!(
            reply_to(
                json!({ "text": "hi", "reply_to_message": { "message_id": 42, "text": "bot" } })
            ),
            Some(42)
        );
        assert_eq!(reply_to(json!({ "text": "hi" })), None);
        // General: no thread, so any replied id is explicit.
        assert_eq!(
            reply_to(
                json!({ "text": "hi", "is_topic_message": false, "message_thread_id": null,
                "reply_to_message": { "message_id": 42 } })
            ),
            Some(42)
        );
    }

    /// TASK-077: the sender of an explicitly replied message is kept by id;
    /// the implicit reply to the topic root (the bot made it) has none.
    #[test]
    fn an_explicit_reply_keeps_the_replied_senders_id() {
        let reply_from = |extra: Value| input(extra).reply_from;
        assert_eq!(
            reply_from(json!({ "text": "hi", "reply_to_message": {
                "message_id": 42, "text": "t", "from": { "id": 7, "is_bot": false, "first_name": "a" } } })),
            Some(7)
        );
        assert_eq!(
            reply_from(json!({ "text": "hi", "reply_to_message": {
                "message_id": 7, "from": { "id": BOT, "is_bot": true, "first_name": "bot" } } })),
            None,
            "the topic root"
        );
        assert_eq!(
            reply_from(json!({ "text": "hi", "reply_to_message": { "message_id": 42 } })),
            None
        );
        assert_eq!(reply_from(json!({ "text": "hi" })), None);
        assert_eq!(
            reply_from(json!({ "text": "hi", "reply_to_message": replied(42, json!({})) })),
            Some(BOT)
        );
    }

    fn input(extra: Value) -> Inbound {
        match route_one(json!({ "update_id": 1, "message": message(ALLOWED, extra) })) {
            Routed::Input(input) => input,
            other => panic!("not input: {other:?}"),
        }
    }

    /// The replied message as Telegram nests it: a bot message in topic 7.
    fn replied(message_id: i64, words: Value) -> Value {
        let mut replied = json!({
            "message_id": message_id, "message_thread_id": 7, "is_topic_message": true,
            "date": 1, "from": { "id": BOT, "is_bot": true, "first_name": "bot" },
            "chat": { "id": CHAT, "type": "supergroup", "is_forum": true },
        });
        if let (Some(target), Some(words)) = (replied.as_object_mut(), words.as_object()) {
            target.extend(words.clone());
        }
        replied
    }

    #[test]
    fn an_explicit_reply_carries_the_selected_quote_or_the_start_of_the_message() {
        let selected = input(json!({
            "text": "Удаляй",
            "reply_to_message": replied(42, json!({ "text": "Удалить build/ и dist/?" })),
            "quote": { "text": "dist/", "position": 17, "is_manual": true },
        }));
        assert_eq!(selected.reply_to, Some(42));
        assert_eq!(selected.quote.as_deref(), Some("dist/"));

        let whole = input(json!({
            "text": "да",
            "reply_to_message": replied(42, json!({ "text": "Удалить build/?" })),
        }));
        assert_eq!(whole.quote.as_deref(), Some("Удалить build/?"));

        let caption = input(json!({
            "text": "да",
            "reply_to_message": replied(43, json!({
                "photo": [{ "file_id": "f", "file_unique_id": "u", "width": 1, "height": 1 }],
                "caption": "схема",
            })),
        }));
        assert_eq!(caption.quote.as_deref(), Some("схема"));

        let long = "я".repeat(QUOTE_LIMIT + 100);
        let cut = input(json!({
            "text": "да", "reply_to_message": replied(44, json!({ "text": long })),
        }))
        .quote
        .unwrap_or_default();
        assert_eq!(cut.chars().count(), QUOTE_LIMIT);
        assert!(cut.ends_with("я…"), "{cut}");

        // A replied message without words (a sticker) gives no quote.
        let bare = input(json!({
            "text": "?", "reply_to_message": replied(45, json!({ "sticker": {} })),
        }));
        assert_eq!((bare.reply_to, bare.quote), (Some(45), None));
    }

    /// TASK-075: a rich message has no `text`; its quote comes from its
    /// blocks (the shape of probe R1), a selected fragment still first.
    #[test]
    fn a_reply_to_a_rich_message_quotes_its_blocks() {
        let rich = json!({ "blocks": [
            { "type": "heading", "text": "Итог", "size": 1 },
            { "type": "paragraph", "text": ["Абзац с ", { "type": "bold", "text": "жирным" },
                " и ", { "type": "url", "text": "ссылкой", "url": "https://example.com" }, "."] },
            { "type": "table", "cells": [
                [{ "text": "Файл", "is_header": true }, { "text": "Строк", "is_header": true }],
                [{ "text": { "type": "code", "text": "api.rs" } }, { "text": "1109" }],
            ] },
            { "type": "list", "items": [{ "label": "1.", "blocks": [
                { "type": "paragraph", "text": "Первый" },
                { "type": "list", "items": [{ "label": "•", "blocks": [
                    { "type": "paragraph", "text": "вложенный" },
                ] }] },
            ] }] },
            { "type": "mathematical_expression", "expression": "x^2" },
            { "type": "divider" },
        ] });
        let quoted = input(json!({
            "text": "да",
            "reply_to_message": replied(46, json!({ "rich_message": rich })),
        }));
        assert_eq!(quoted.reply_to, Some(46));
        assert_eq!(
            quoted.quote.as_deref(),
            Some(
                "Итог\nАбзац с жирным и ссылкой.\nФайл | Строк\napi.rs | 1109\nПервый\nвложенный\nx^2"
            )
        );

        let long =
            json!({ "blocks": [{ "type": "paragraph", "text": "я".repeat(QUOTE_LIMIT + 100) }] });
        let cut = input(json!({
            "text": "да", "reply_to_message": replied(47, json!({ "rich_message": long })),
        }))
        .quote
        .unwrap_or_default();
        assert_eq!(cut.chars().count(), QUOTE_LIMIT);

        let selected = input(json!({
            "text": "да",
            "reply_to_message": replied(48, json!({ "rich_message": rich })),
            "quote": { "text": "жирным", "position": 8, "is_manual": true },
        }));
        assert_eq!(selected.quote.as_deref(), Some("жирным"));
    }

    /// TASK-079: the blocks Telegram returned for a GFM rich message (probe
    /// TASK-075 R1, recorded 2026-09-28) come back as that markdown.
    #[test]
    fn a_rich_message_reads_as_the_markdown_of_its_blocks() {
        let rich = json!({ "blocks": [
            { "type": "heading", "text": "Заголовок 1", "size": 1 },
            { "type": "heading", "text": "Заголовок 2", "size": 2 },
            { "type": "paragraph", "text": ["Абзац с ", { "type": "bold", "text": "жирным" }, ", ",
                { "type": "italic", "text": "курсивом" }, ", ", { "type": "code", "text": "кодом" },
                ", ", { "type": "strikethrough", "text": "зачёркнутым" }, " и ",
                { "type": "url", "text": "ссылкой", "url": "https://example.com/path_with_underscores" },
                "."] },
            { "type": "table", "cells": [
                [{ "text": "Файл", "is_header": true, "align": "left", "valign": "middle" },
                 { "text": "Строк", "is_header": true, "align": "right", "valign": "middle" },
                 { "text": "Статус", "is_header": true, "align": "center", "valign": "middle" }],
                [{ "text": { "type": "code", "text": "crates/hub/api.rs" }, "align": "left", "valign": "middle" },
                 { "text": "1109", "align": "right", "valign": "middle" },
                 { "text": "✅", "align": "center", "valign": "middle" }],
            ], "is_bordered": true, "is_striped": true },
            { "type": "list", "items": [
                { "label": "1.", "blocks": [
                    { "type": "paragraph", "text": "Первый пункт" },
                    { "type": "list", "items": [{ "label": "•", "blocks": [
                        { "type": "paragraph", "text": "вложенный" },
                        { "type": "list", "items": [{ "label": "1.", "blocks": [
                            { "type": "paragraph", "text": "нумерованный внутри" },
                        ], "type": "1", "value": 1 }] },
                    ] }] },
                ], "type": "1", "value": 1 },
                { "label": "2.", "blocks": [{ "type": "paragraph", "text": "Второй пункт" }],
                  "type": "1", "value": 2 },
            ] },
            { "type": "list", "items": [
                { "label": "•", "blocks": [{ "type": "paragraph", "text": "задача" }],
                  "has_checkbox": true },
                { "label": "•", "blocks": [{ "type": "paragraph", "text": "сделано" }],
                  "has_checkbox": true, "is_checked": true },
            ] },
            { "type": "blockquote", "blocks": [{ "type": "paragraph", "text": "Цитата из ответа" }] },
            { "type": "pre", "text": "fn main() {\n    println!(\"{:?}\", v);\n}", "language": "rust" },
            { "type": "divider" },
            { "type": "paragraph", "text": "Конец." },
        ] });
        let read = input(json!({ "rich_message": rich }));
        assert_eq!(
            read.text.as_deref(),
            Some(
                "# Заголовок 1\n\n## Заголовок 2\n\n\
                 Абзац с **жирным**, *курсивом*, `кодом`, ~~зачёркнутым~~ и \
                 [ссылкой](https://example.com/path_with_underscores).\n\n\
                 | Файл | Строк | Статус |\n| --- | ---: | :---: |\n| `crates/hub/api.rs` | 1109 | ✅ |\n\n\
                 1. Первый пункт\n   - вложенный\n     1. нумерованный внутри\n2. Второй пункт\n\n\
                 - [ ] задача\n- [x] сделано\n\n\
                 > Цитата из ответа\n\n\
                 ```rust\nfn main() {\n    println!(\"{:?}\", v);\n}\n```\n\n\
                 ---\n\nКонец."
            )
        );
        assert!(read.media.is_none());
        // `text`, when a message has one, stays the text.
        let both = input(json!({ "text": "слова", "rich_message": rich }));
        assert_eq!(both.text.as_deref(), Some("слова"));
    }

    /// TASK-079: the rarer blocks and parts: edge spaces stay outside the
    /// markers, a `|` in a cell and backticks in code are kept apart, media
    /// and a formula read as their words, an anchor as nothing; a rich
    /// message with nothing to read has no text.
    #[test]
    fn rich_markdown_reads_every_kind_of_block() {
        let rich = json!({ "blocks": [
            { "type": "paragraph", "text": [{ "type": "bold", "text": " жир " }, "|",
                { "type": "code", "text": "a`b" }, { "type": "mention", "text": "@cctg_bot",
                "username": "cctg_bot" }, " ", { "type": "url", "text": "https://x.io", "url": "https://x.io" },
                { "type": "custom_emoji", "custom_emoji_id": "5", "alternative_text": "🙂" },
                { "type": "mathematical_expression", "expression": "x^2" }] },
            { "type": "table", "cells": [[{ "text": "a|b" }, { "text": "c\nd" }], [{ "text": "1" }]],
              "caption": { "type": "italic", "text": "подпись" } },
            { "type": "expandable_blockquote", "text": "свёрнуто", "credit": "автор" },
            { "type": "details", "summary": "Итог", "blocks": [{ "type": "paragraph", "text": "внутри" }] },
            { "type": "photo", "photo": [], "caption": { "text": "кот" } },
            { "type": "document", "document": {} },
            { "type": "pre", "text": "```\nx" },
            { "type": "anchor", "name": "a" },
            { "type": "mathematical_expression", "expression": "E=mc^2" },
            { "type": "heading", "text": "h", "size": 9 },
        ] });
        assert_eq!(
            rich_markdown(&rich).0,
            " **жир** |`` a`b ``@cctg_bot https://x.io🙂$x^2$\n\n\
             |  |  |\n| --- | --- |\n| a\\|b | c d |\n| 1 |  |\n\n*подпись*\n\n\
             > свёрнуто\n>\n> автор\n\n\
             Итог\n\nвнутри\n\n\
             [фото — файл недоступен: кот]\n\n[документ — файл недоступен]\n\n\
             ````\n```\nx\n````\n\n\
             ```math\nE=mc^2\n```\n\n###### h"
        );

        let empty = route_one(json!({ "update_id": 1, "message": message(ALLOWED,
            json!({ "rich_message": { "blocks": [{ "type": "anchor", "name": "a" }] } })) }));
        assert!(matches!(
            empty,
            Routed::Input(Inbound {
                text: None,
                media: None,
                ..
            })
        ));
        let deep = (0..100).fold(
            json!({ "type": "paragraph", "text": "дно" }),
            |inner, _| json!({ "type": "blockquote", "blocks": [inner] }),
        );
        assert_eq!(rich_markdown(&json!({ "blocks": [deep] })).0, "");
        // An empty heading is nothing.
        let headings = json!({ "blocks": [{ "type": "heading", "text": " ", "size": 2 },
            { "type": "paragraph", "text": "x" }] });
        assert_eq!(rich_markdown(&headings).0, "x");
    }

    fn routed_rich_body(blocks: Value) -> String {
        let update = json!({
            "update_id": 1,
            "message": message(ALLOWED, json!({"rich_message": {"blocks": blocks}})),
        });
        let Routed::Input(input) = route_one(update) else {
            panic!("expected a routed rich message");
        };
        input.text.expect("rendered rich body")
    }

    #[test]
    fn literal_paragraph_is_not_a_divider() {
        assert_eq!(
            routed_rich_body(json!([{"type":"paragraph", "text":"---"}])),
            r"\---"
        );
    }

    #[test]
    fn literal_line_starts_across_rich_block_arms() {
        let child = json!({"type":"paragraph", "text":"---"});
        let caption = json!({"text":"---", "credit":"---"});
        let mut cases = vec![
            (
                json!({"type":"buttons", "buttons":[{"text":"---", "url":"https://example.com"}]}),
                r"\---",
            ),
            (
                json!({"type":"buttons", "buttons":[{"text":"Open"}, {"text":"---\n---"}]}),
                "Open · ---\n\\---",
            ),
            (
                json!({"type":"heading", "size":2, "text":"---\n---"}),
                "## ---\n\\---",
            ),
            (
                json!({"type":"list", "items":[{"label":"---", "blocks":[]}]}),
                "\\--- ",
            ),
            (
                json!({"type":"list", "items":[{"label":"1)", "blocks":[child]}]}),
                r"1) \---",
            ),
            (json!({"type":"paragraph", "text":"---"}), r"\---"),
            (json!({"type":"footer", "text":"---"}), r"\---"),
            (json!({"type":"thinking", "text":"---"}), r"\---"),
            (
                json!({"type":"details", "summary":"---", "blocks":[child]}),
                "\\---\n\n\\---",
            ),
            (json!({"type":"collage", "caption":caption}), "\\---\n\\---"),
            (
                json!({"type":"slideshow", "caption":caption}),
                "\\---\n\\---",
            ),
            (
                json!({"type":"table", "cells":[[{"text":"---", "is_header":true}]], "caption":"---"}),
                "| --- |\n| --- |\n\n\\---",
            ),
            (
                json!({"type":"blockquote", "blocks":[child], "credit":"---"}),
                "> \\---\n>\n> \\---",
            ),
            (
                json!({"type":"expandable_blockquote", "blocks":[child], "credit":"---"}),
                "> \\---\n>\n> \\---",
            ),
            (
                json!({"type":"expandable_blockquote", "text":"---"}),
                r"> \---",
            ),
            (
                json!({"type":"pullquote", "text":"---", "credit":"---"}),
                "> \\---\n>\n> \\---",
            ),
            (
                json!({"type":"future", "expression":"---", "summary":"---", "caption":caption}),
                "\\---\n\n\\---\n\n\\---\n\\---",
            ),
            // Fences protect their content; divider and anchor have no visible literal field.
            (json!({"type":"pre", "text":"---"}), "```\n---\n```"),
            (
                json!({"type":"mathematical_expression", "expression":"---"}),
                "```math\n---\n```",
            ),
            (json!({"type":"divider", "text":"---"}), "---"),
            (json!({"type":"anchor", "name":"---"}), ""),
        ];
        // Both caption lines are folded inside the generated placeholder.
        cases.extend([
            (
                json!({"type":"photo", "caption":caption}),
                "[фото — файл недоступен: --- ---]",
            ),
            (
                json!({"type":"video", "caption":caption}),
                "[видео — файл недоступен: --- ---]",
            ),
            (
                json!({"type":"animation", "caption":caption}),
                "[анимация — файл недоступен: --- ---]",
            ),
            (
                json!({"type":"audio", "caption":caption}),
                "[аудио — файл недоступен: --- ---]",
            ),
            (
                json!({"type":"document", "caption":caption}),
                "[документ — файл недоступен: --- ---]",
            ),
            (
                json!({"type":"voice_note", "caption":caption}),
                "[голосовое — файл недоступен: --- ---]",
            ),
            (json!({"type":"map", "caption":caption}), "[карта: --- ---]"),
        ]);

        // The input is open-ended, so Rust cannot enforce exhaustiveness. Check
        // the fixture kinds against the explicit string patterns in md_block's
        // rustfmt-formatted match: a new arm must have a literal regression case.
        let source = include_str!("updates.rs").replace("\r\n", "\n");
        let (_, md_block) = source.split_once("\nfn md_block(").unwrap();
        let (_, arms) = md_block.split_once("\n    match kind {\n").unwrap();
        let (arms, _) = arms.split_once("\n    }\n}").unwrap();
        let covered: std::collections::BTreeSet<_> = cases
            .iter()
            .map(|(block, _)| str_of(block, "type"))
            .collect();
        for line in arms
            .lines()
            .filter_map(|line| line.strip_prefix("        "))
        {
            if line.starts_with('"') || line.trim_start().starts_with("| \"") {
                let pattern = line.split("=>").next().unwrap();
                for kind in pattern.split('"').skip(1).step_by(2) {
                    assert!(
                        covered.contains(kind),
                        "missing literal regression case for {kind}"
                    );
                }
            } else if line.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_') {
                assert!(
                    line.starts_with("_ =>"),
                    "unrecognized md_block arm: {line}"
                );
            }
        }

        let mut failures = Vec::new();
        for (block, expected) in cases {
            let kind = str_of(&block, "type").to_owned();
            let body = rich_markdown(&json!({"blocks":[block]})).0;
            if body != expected {
                failures.push(format!("{kind}: expected {expected:?}, got {body:?}"));
            }
            if !matches!(kind.as_str(), "pre" | "mathematical_expression" | "divider")
                && body.lines().any(|line| line.trim() == "---")
            {
                failures.push(format!("{kind}: bare thematic-break line in {body:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    const LITERAL_BLOCK_LINES: &[(&str, &str)] = &[
        ("# one", r"\# one"),
        ("## two", r"\## two"),
        ("### three", r"\### three"),
        ("#### four", r"\#### four"),
        ("##### five", r"\##### five"),
        ("###### six", r"\###### six"),
        ("- minus", r"\- minus"),
        ("+ plus", r"\+ plus"),
        ("* star", r"\* star"),
        ("> quote", r"\> quote"),
        ("1. dot", r"1\. dot"),
        ("12) paren", r"12\) paren"),
        ("---", r"\---"),
        ("* * *", r"\* * *"),
        ("_ __ _", r"\_ __ _"),
        ("   - - -  ", r"   \- - -  "),
        ("Diagnostics\n===", "Diagnostics\n\\==="),
        ("<div>x", "&lt;div>x"),
        ("<!-- x", "&lt;!-- x"),
        ("</div>", "&lt;/div>"),
        ("<?note?>", "&lt;?note?>"),
        ("a\n   =\t", "a\n   \\=\t"),
        ("a\n= =", "a\n= ="),
        ("< 2", "< 2"),
    ];

    #[test]
    fn only_literal_rich_block_line_starts_are_escaped() {
        for &(literal, escaped) in LITERAL_BLOCK_LINES {
            assert_eq!(
                routed_rich_body(json!([{"type":"paragraph", "text":literal}])),
                escaped
            );
        }
        let body = routed_rich_body(json!([
            {"type":"paragraph", "text":["#", ["##", " split"], "\r\n1", ". split\r> next"]},
            {"type":"future", "expression":"+ fallback", "summary":"_ _ _"},
            {"type":"pullquote", "text":"# literal\n> literal", "credit":"---"},
            {"type":"blockquote", "blocks":[
                {"type":"paragraph", "text":"> literal"}, {"type":"divider"}
            ]},
            {"type":"list", "items":[{"blocks":[
                {"type":"paragraph", "text":"- literal\n2) literal"},
                {"type":"list", "items":[{"value":1, "blocks":[
                    {"type":"paragraph", "text":"nested"}
                ]}]}
            ]}]},
            {"type":"heading", "size":2, "text":"Real heading"},
            {"type":"divider"},
            {"type":"pre", "text":"# code\n---"},
            {"type":"paragraph", "text":[
                {"type":"code", "text":"before\n2. after"}, " and ",
                {"type":"bold", "text":"strong"}, " HTML and ",
                {"type":"url", "text":"link", "url":"https://example.com/#fragment"}
            ]},
            {"type":"paragraph", "text":"/command @someone\n####### not an ATX heading\nMidline # heading, 1. item and ---\n--\n_-_"}
        ]));
        assert_eq!(
            body,
            concat!(
                "\\### split\r\n1\\. split\r\\> next\n\n",
                "\\+ fallback\n\n\\_ _ _\n\n",
                "> \\# literal\n> \\> literal\n>\n> \\---\n\n",
                "> \\> literal\n>\n> ---\n\n",
                "- \\- literal\n  2\\) literal\n  1. nested\n\n",
                "## Real heading\n\n---\n\n```\n# code\n---\n```\n\n",
                "`before 2. after` and **strong** HTML and [link](https://example.com/#fragment)\n\n",
                "/command @someone\n####### not an ATX heading\nMidline # heading, 1. item and ---\n--\n_-_",
            )
        );
    }

    #[test]
    fn rich_inline_code_normalizes_line_endings_but_pre_preserves_them() {
        assert_eq!(
            routed_rich_body(json!([
                {"type":"paragraph", "text":{"type":"code", "text":"before\n---\nafter"}}
            ])),
            "`before --- after`"
        );
        assert_eq!(
            routed_rich_body(json!([
                {"type":"paragraph", "text":{"type":"code", "text":["one\r", "\n", r"two\``", "\rthree\n\n four"]}},
                {"type":"pre", "text":{"type":"code", "text":"before\n---\nafter"}}
            ])),
            "``` one two\\`` three   four ```\n\n```\nbefore\n---\nafter\n```"
        );
    }

    #[test]
    #[ignore = "requires Pandoc on PATH; run explicitly to check GFM rendering"]
    fn rich_literal_and_generated_blocks_render_as_intended_in_gfm() {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let mut blocks: Vec<Value> = LITERAL_BLOCK_LINES
            .iter()
            .map(|(literal, _)| json!({"type":"paragraph", "text":literal}))
            .collect();
        blocks.extend([
            json!({"type":"heading", "size":2, "text":"Real heading"}),
            json!({"type":"divider"}),
            json!({"type":"paragraph", "text":{"type":"underline", "text":"Styled"}}),
            json!({"type":"buttons", "buttons":[{"text":"---", "url":"https://example.com"}]}),
            json!({"type":"buttons", "buttons":[{"text":"Open"}, {"text":"---"}]}),
            json!({"type":"paragraph", "text":{"type":"code", "text":"before\n2. after"}}),
            json!({"type":"paragraph", "text":{"type":"code", "text":"before\n---\nafter"}}),
        ]);
        let body = routed_rich_body(json!(blocks));
        let mut pandoc = Command::new("pandoc")
            .args(["-f", "gfm", "-t", "html"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start Pandoc");
        pandoc
            .stdin
            .take()
            .unwrap()
            .write_all(body.as_bytes())
            .unwrap();
        let rendered = pandoc.wait_with_output().unwrap();
        assert!(rendered.status.success());
        let html = String::from_utf8(rendered.stdout).unwrap();
        for &(literal, _) in LITERAL_BLOCK_LINES {
            let visible = literal
                .split_ascii_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            assert!(html.contains(&format!("<p>{visible}</p>")), "{html}");
        }
        assert!(html.contains("<p><u>Styled</u></p>"), "{html}");
        assert!(
            html.contains("<h2 id=\"real-heading\">Real heading</h2>"),
            "{html}"
        );
        assert_eq!(html.matches("<hr />").count(), 1, "{html}");
        // The paragraph and the standalone button each keep their own text.
        assert_eq!(html.matches("<p>---</p>").count(), 2, "{html}");
        assert!(html.contains("<p>Open · ---</p>"), "{html}");
        assert!(!html.contains("https://example.com"), "{html}");
        assert!(html.contains("<code>before 2. after</code>"), "{html}");
        assert!(html.contains("<code>before --- after</code>"), "{html}");
    }

    #[test]
    fn rich_table_keeps_backslashes_and_pipes_in_text_and_code() {
        let rich = json!({ "blocks": [{ "type": "table", "cells": [
            [{ "text": r"A\|B", "is_header": true }, { "text": "C|D", "is_header": true }],
            [{ "text": { "type": "bold", "text": [r"A\\", "|B"] } },
             { "text": { "type": "code", "text": r"A\|B" } }],
            [{ "text": { "type": "code", "text": "A|B" } },
             { "text": { "type": "code", "text": r"A\`|B" } }]
        ] }] });
        let body = input(json!({ "rich_message": rich })).text.unwrap();
        // The table parser consumes the escape for each pipe before parsing
        // inline Markdown. Only normal text needs doubled backslashes.
        assert_eq!(
            body,
            [
                r"| A\\\|B | C\|D |",
                "| --- | --- |",
                r"| **A\\\\\|B** | `A\\|B` |",
                r"| `A\|B` | `` A\`\|B `` |",
            ]
            .join("\n")
        );
    }

    /// TASK-079 review: 15 nested lists with ten-digit item numbers around
    /// 16000 lines (32000 characters, 31 blocks: inside Telegram's rich
    /// limits) render to about 2.9 MB; the markdown is cut to
    /// [`RICH_TEXT_LIMIT`], and its inbound, every byte JSON-escaped, twice
    /// over (a burst may add as much again), fits an agent-link line.
    #[test]
    fn a_rich_message_is_cut_to_its_limit_and_fits_a_link_line() {
        let lines = "\u{1}\n".repeat(16_000);
        let nested = (0..15).fold(json!({ "type": "paragraph", "text": lines }), |inner, _| {
            json!({ "type": "list", "items": [{ "label": "1.", "value": 1_000_000_000,
                "blocks": [inner] }] })
        });
        let read = input(json!({ "rich_message": { "blocks": [nested] } }));
        let text = read.text.expect("the markdown");
        assert!(text.len() <= RICH_TEXT_LIMIT, "{}", text.len());
        assert!(text.len() > RICH_TEXT_LIMIT - 64, "{}", text.len());
        assert!(
            text.starts_with("1000000000. 1000000000. "),
            "{}",
            &text[..40]
        );
        assert!(text.ends_with('…'));
        // The worst content of that size: every byte a control character,
        // escaped as `\u0001` (6 bytes).
        for content in [text.repeat(2), "\u{1}".repeat(2 * RICH_TEXT_LIMIT)] {
            let inbound = crate::wire::HubMsg::Inbound {
                content,
                meta: std::collections::BTreeMap::from([("from_name".into(), "anna".into())]),
            };
            let line = crate::wire::encode(&inbound);
            assert!(line.len() <= crate::wire::MAX_LINE, "{}", line.len());
        }

        // A cut never splits a character.
        let wide = json!({ "blocks": [{ "type": "paragraph", "text": "я".repeat(40_000) }] });
        let cut = rich_markdown(&wide).0;
        assert!(
            cut.len() <= RICH_TEXT_LIMIT && cut.ends_with("я…"),
            "{}",
            cut.len()
        );
    }

    /// TASK-079 review: a link's URL is part of the markdown, so an `@bot`
    /// in it counts as a mention (accepted: the sender is allowlisted).
    #[test]
    fn an_at_bot_in_a_rich_link_url_counts_as_a_mention() {
        let rich = json!({ "blocks": [{ "type": "paragraph", "text": ["глянь ",
            { "type": "url", "text": "ссылку", "url": "https://t.me/@cctg_bot" }] }] });
        let text = input(json!({ "rich_message": rich })).text.unwrap();
        assert_eq!(text, "глянь [ссылку](https://t.me/@cctg_bot)");
        assert!(super::super::mention::mentions(&text, "cctg_bot"));
    }

    #[test]
    fn the_implicit_reply_to_the_topic_root_carries_no_quote() {
        let root = input(json!({
            "text": "hi",
            "reply_to_message": replied(7, json!({
                "forum_topic_created": { "name": "[box] p", "icon_color": 7322096 },
            })),
        }));
        assert_eq!((root.reply_to, root.quote), (None, None));
        let plain = input(json!({ "text": "hi" }));
        assert_eq!((plain.quote, plain.forwarded), (None, false));
    }

    #[test]
    fn a_forwarded_message_is_marked() {
        for origin in [
            json!({ "type": "hidden_user", "sender_user_name": "someone", "date": 1 }),
            json!({ "type": "channel", "date": 1, "message_id": 5,
                "chat": { "id": -1009, "type": "channel", "title": "c" } }),
        ] {
            let forwarded = input(json!({ "text": "чужие слова", "forward_origin": origin }));
            assert!(forwarded.forwarded, "{forwarded:?}");
            assert_eq!(forwarded.text.as_deref(), Some("чужие слова"));
        }
    }

    #[test]
    fn rich_media_walks_only_own_blocks_in_reading_order() {
        let caption = json!({"text":["many\n", {"type":"bold","text":"words"}], "credit":"source"});
        let items: Vec<_> = ["photo","video","animation","document","audio","voice_note"].iter().map(|&kind| {
            let object = if kind == "photo" { json!([
                {"file_id":"small","width":5,"height":5}, {"file_id":"","width":100,"height":100},
                {"file_id":false,"width":80,"height":80},{"file_id":"big","width":50,"height":50,"file_size":91}
            ]) } else { json!({"file_id":"same", "file_name":"data.bin", "file_size":17, "duration":42,
                "thumbnail":{"file_id":"ignored"}}) };
            json!({"type":kind,kind:object,"caption":if kind=="photo" {caption.clone()} else {json!({"text":kind})}})
        }).collect();
        let rich = json!({"blocks":[{"type":"list","items":[{"label":"i.","blocks":[
            {"type":"blockquote","blocks":[items[0],items[1]]}, {"type":"details","summary":"summary","blocks":[items[2],
            {"type":"photo","photo":"bad"}, {"type":"slideshow","blocks":[items[3]]} ]},
            {"type":"future","blocks":[{"type":"collage","blocks":[items[4],items[5]],"caption":{"text":"gallery", "credit":"credit"}}]}]}]}]});
        let extra = json!({"rich_message":rich,"text":"/brief","document":{"file_id":"not classic"},
                "reply_to_message":replied(90,json!({"rich_message":{"blocks":[{"type":"document","document":{"file_id":"quoted"}}]}}))});
        let msg = input(extra.clone());
        assert_eq!(msg.control_text(), None);
        let body = msg.text.unwrap();
        assert!(body.starts_with("i. > [фото: many **words** source]"));
        assert!(
            body.contains("файл недоступен") && body.contains("gallery") && body.contains("credit")
        );
        let Some(InboundMedia::Rich { files, .. }) = msg.media else {
            panic!("expected rich files")
        };
        assert_eq!(files.len(), 6);
        for (i, (media, kind)) in files
            .iter()
            .zip([
                FileKind::Photo,
                FileKind::Video,
                FileKind::Animation,
                FileKind::Document,
                FileKind::Audio,
                FileKind::Voice,
            ])
            .enumerate()
        {
            assert_eq!(media.file.kind, kind);
            let expected = if i == 0 {
                ("big", None, Some(91), "many\n**words**\nsource")
            } else {
                (
                    "same",
                    Some("data.bin"),
                    Some(17),
                    items[i]["type"].as_str().unwrap(),
                )
            };
            assert_eq!(
                (
                    media.file.file_id.as_str(),
                    media.file.name.as_deref(),
                    media.file.size,
                    media.caption.as_deref().unwrap()
                ),
                expected
            );
            assert!(media.album.is_none() && media.duration.is_none());
        }
        assert_eq!(
            route_one(json!({"update_id":1,"message":message(STRANGER,extra)})),
            Routed::Ignored(Ignored::NotAllowed)
        );
        assert!(
            input(
                json!({"text":"reply", "reply_to_message":replied(90,json!({"rich_message":rich}))})
            )
            .media
            .is_none()
        );
        let invalid = input(
            json!({"text":"/menu","rich_message":{"blocks":[{"type":"document","document":{"file_id":" "}}]}, "document":{"file_id":"classic"}}),
        );
        assert!(matches!(invalid.media,Some(InboundMedia::Rich { files:v, .. }) if v.is_empty()));
        let classic = input(json!({"rich_message":{"blocks":[]},"document":{"file_id":"classic"}}));
        assert!(matches!(classic.media, Some(InboundMedia::Classic(_))));
    }

    #[test]
    fn rich_media_limits_count_blocks_not_ids_and_keep_the_tail() {
        let doc = json!({"type":"document", "document":{"file_id":"doc"},"caption":{"text":"cap"}});
        for (n, overflow) in [(20, 0), (21, 1), (50, 30)] {
            let mut blocks = vec![doc.clone(); n];
            blocks.push(json!({"type":"footer","text":"last"}));
            let (body, Some(InboundMedia::Rich { files, .. })) =
                rich_markdown(&json!({"blocks":blocks}))
            else {
                panic!("rich")
            };
            assert_eq!(files.len(), 20);
            assert_eq!(body.matches("[документ: cap]").count(), n);
            if overflow == 0 {
                assert!(body.ends_with("last"));
            } else {
                assert!(body.ends_with(&format!("last\n\nещё {overflow} вложений не доставлено")));
            }
        }
        let mut blocks = vec![json!({"type":"paragraph","text":"я".repeat(40_000)})];
        blocks.extend(vec![doc; 21]);
        blocks[3]["document"]["file_id"] = json!("");
        blocks[20]["document"]["file_id"] = json!("twentieth");
        blocks[20]["caption"] = json!({"text":"\u{1}".repeat(70_000)});
        let (body, Some(InboundMedia::Rich { files, .. })) =
            rich_markdown(&json!({"blocks":blocks}))
        else {
            panic!("rich")
        };
        assert_eq!(files.len(), 19);
        assert!(
            body.len() <= RICH_TEXT_LIMIT && body.ends_with("я…\n\nещё 1 вложений не доставлено")
        );
        let last = files.last().unwrap();
        assert_eq!(last.file.file_id, "twentieth");
        let caption = last.caption.clone().unwrap();
        assert_eq!(caption.len(), RICH_TEXT_LIMIT);
        assert!(caption.ends_with('…'));
        let start = crate::wire::HubMsg::FileStart {
            transfer_id: 1,
            kind: FileKind::Document,
            size: 1,
            name: "test.bin".into(),
            content: caption,
            meta: Default::default(),
            front: false,
        };
        assert!(crate::wire::encode(&start).len() <= crate::wire::MAX_LINE);
    }

    #[test]
    fn rich_10_5_displays_labels_not_action_or_identity_fields() {
        let label = json!(["open",{"type":"custom_emoji","alternative_text":"🙂"},{"type":"date_time","text":"now"}]);
        let button = json!({"text":label,"callback_data":"hidden"});
        let inline = json!({"type":"button","button":button});
        let tokens = json!([{"type":"anchor","name":"hidden"},{"type":"bank_card_number","text":"card","bank_card_number":"hidden"},
          {"type":"ton_address","text":"TON","address":"hidden"},{"type":"reference_link","text":"ref"},
          {"type":"future","expression":"formula"}]);
        let blocks = json!([
            {"type":"buttons","buttons":[button,{"text":"next","url":"hidden"}]},
            {"type":"thinking","text":inline}, {"type":"pre","text":[inline,{"type":"bold","text":"plain"}]},
            {"type":"paragraph","text":{"type":"code","text":label}}, {"type":"footer","text":tokens},
            {"type":"expandable_blockquote","blocks":[{"type":"paragraph","text":"current"}],"credit":"signed"},
            {"type":"expandable_blockquote","text":"old"}, {"type":"future","expression":"equation"},{"type":"future"},
            {"type":"map","caption":{"text":"map","credit":"atlas"}},
            {"type":"paragraph","text":[{"type":"underline","text":"u"},{"type":"spoiler","text":"s"},
            {"type":"marked","text":"m"},{"type":"subscript","text":"b"},{"type":"superscript","text":"p"},
            {"type":"email_address","text":"mail","email_address":"demo@example.org"},{"type":"phone_number","text":"tel","phone_number":"+0"}]},
            {"type":"table","cells":[[{"text":"first","colspan":2}],[{"text":"second","rowspan":2}]],"caption":"caption"}
        ]);
        let (body, media) = rich_markdown(&json!({"blocks":blocks}));
        assert!(media.is_none() && !body.contains("hidden"));
        for text in [
            "open🙂now · next\n\nopen🙂now",
            "```\nopen🙂nowplain\n```",
            "`open🙂now`",
            "cardTONrefformula",
            "> current\n>\n> signed",
            "> old",
            "equation\n\n[неизвестный блок]",
            "[карта: map atlas]",
            "<u>u</u>||s||==m==<sub>b</sub><sup>p</sup>[mail](mailto:demo@example.org)[tel](tel:+0)",
            "|  |\n| --- |\n| first |\n| second |",
        ] {
            assert!(body.contains(text), "{text}: {body}");
        }
        assert_eq!(body.matches("Объединённые").count(), 1);
        assert!(body.ends_with("caption"));
    }

    #[test]
    fn a_photo_of_any_announced_dimensions_is_taken() {
        let photo = input(json!({
            "photo": [
                { "file_id": "small", "file_unique_id": "u1", "width": 90, "height": 60 },
                { "file_id": "odd", "file_unique_id": "u2", "width": u64::MAX, "height": 3 },
            ],
        }));
        assert_eq!(
            photo
                .media
                .as_ref()
                .and_then(InboundMedia::classic)
                .unwrap()
                .file
                .file_id,
            "odd"
        );
    }

    #[test]
    fn a_media_message_carries_its_file_and_caption_and_no_text() {
        let photo = input(json!({
            "caption": "/brief",
            "photo": [
                { "file_id": "small", "file_unique_id": "u1", "width": 90, "height": 60, "file_size": 900 },
                { "file_id": "large", "file_unique_id": "u2", "width": 1280, "height": 853, "file_size": 90000 },
                { "file_id": "mid", "file_unique_id": "u3", "width": 320, "height": 213 },
            ],
        }));
        // A caption is never a command: the text stays empty.
        assert_eq!(photo.text, None);
        let media = photo
            .media
            .as_ref()
            .and_then(InboundMedia::classic)
            .unwrap();
        assert_eq!(media.caption.as_deref(), Some("/brief"));
        assert_eq!(media.album, None);
        let album = input(json!({
            "media_group_id": "13579",
            "photo": [{ "file_id": "p", "file_unique_id": "u", "width": 1, "height": 1 }],
        }));
        assert_eq!(
            album
                .media
                .as_ref()
                .and_then(InboundMedia::classic)
                .unwrap()
                .album
                .as_deref(),
            Some("13579")
        );
        assert_eq!(
            media.file,
            Attachment {
                kind: FileKind::Photo,
                file_id: "large".into(),
                name: None,
                size: Some(90000),
            }
        );
        let kind = |extra: Value| {
            input(extra)
                .media
                .as_ref()
                .and_then(InboundMedia::classic)
                .map(|media| (media.file.kind, media.file.file_id.clone()))
        };
        let info = |id: &str| json!({ "file_id": id, "file_unique_id": "u", "file_name": "n.bin", "file_size": 5 });
        assert_eq!(
            kind(json!({ "document": info("d") })),
            Some((FileKind::Document, "d".into()))
        );
        assert_eq!(
            kind(json!({ "video": info("v") })),
            Some((FileKind::Video, "v".into()))
        );
        assert_eq!(
            kind(json!({ "voice": info("o") })),
            Some((FileKind::Voice, "o".into()))
        );
        assert_eq!(
            kind(json!({ "audio": info("a") })),
            Some((FileKind::Audio, "a".into()))
        );
        // Telegram fills `document` for an animation too.
        assert_eq!(
            kind(json!({ "animation": info("g"), "document": info("g") })),
            Some((FileKind::Animation, "g".into()))
        );
        let named = input(json!({ "document": info("d") }))
            .media
            .as_ref()
            .and_then(InboundMedia::classic)
            .unwrap()
            .file
            .clone();
        assert_eq!(
            (named.name.as_deref(), named.size),
            (Some("n.bin"), Some(5))
        );
        // Kinds the session does not take carry nothing.
        for other in [
            json!({ "sticker": { "file_id": "s" } }),
            json!({ "video_note": { "file_id": "n" } }),
            json!({ "location": { "latitude": 1.0, "longitude": 2.0 } }),
            json!({ "document": { "file_unique_id": "no id" } }),
        ] {
            let other = input(other);
            assert_eq!((other.text, other.media), (None, None));
        }
        // Text keeps its old shape.
        assert_eq!(input(json!({ "text": "hi" })).media, None);
        // TASK-085: a voice message's length, as its sender set it.
        let voice = input(json!({
            "voice": { "file_id": "o", "file_unique_id": "u", "duration": 42 },
        }));
        assert_eq!(
            voice
                .media
                .as_ref()
                .and_then(InboundMedia::classic)
                .unwrap()
                .duration,
            Some(42)
        );
        assert_eq!(media.duration, None);
        let audio = input(json!({
            "audio": { "file_id": "a", "file_unique_id": "u", "duration": 42 },
        }));
        assert_eq!(
            audio
                .media
                .as_ref()
                .and_then(InboundMedia::classic)
                .unwrap()
                .duration,
            None
        );
    }

    #[test]
    fn other_chats_and_senderless_messages_are_ignored() {
        let mut other = message(ALLOWED, json!({ "text": "hi" }));
        other["chat"]["id"] = json!(-1009);
        assert_eq!(
            route_one(json!({ "update_id": 1, "message": other })),
            Routed::Ignored(Ignored::OtherChat)
        );

        let mut senderless = message(ALLOWED, json!({ "text": "hi" }));
        senderless.as_object_mut().map(|m| m.remove("from"));
        assert_eq!(
            route_one(json!({ "update_id": 1, "message": senderless })),
            Routed::Ignored(Ignored::NoSender)
        );
    }

    /// TASK-061: a private chat of an allowlisted user is recognised (its
    /// chat id is the user id) but ignored until TASK-063 serves it; another
    /// user's private chat is no chat of the hub.
    #[test]
    fn a_private_chat_is_known_but_not_served_yet() {
        let private = |from: i64, extra: Value| {
            let mut message = message(from, extra);
            message["chat"] = json!({ "id": from, "type": "private", "first_name": "x" });
            message
        };
        let text = private(ALLOWED, json!({ "text": "hi" }));
        let classified = classify(
            serde_json::from_value(json!({ "update_id": 1, "message": text.clone() })).unwrap(),
            &groups(),
            &allowlist(),
        );
        let Routed::Input(input) = &classified else {
            panic!("{classified:?}");
        };
        assert_eq!(input.chat, Chat::Private(PrivateChat::of_user(ALLOWED)));
        assert_eq!(input.key(), MessageKey::new(input.chat, 10));
        assert!(!format!("{classified:?}").contains(&ALLOWED.to_string()));
        assert_eq!(
            route_one(json!({ "update_id": 1, "message": text })),
            Routed::Ignored(Ignored::PrivateChat)
        );
        let press = json!({ "update_id": 2, "callback_query": {
            "id": "q1", "from": { "id": ALLOWED, "is_bot": false, "first_name": "x" },
            "chat_instance": "c", "data": "allow:abcde",
            "message": private(ALLOWED, json!({ "text": "prompt" })),
        }});
        assert_eq!(route_one(press), Routed::Ignored(Ignored::PrivateChat));
        // The bot edits a topic of the owner's private chat.
        let mut service = private(ALLOWED, json!({ "forum_topic_edited": {} }));
        service["from"]["id"] = json!(BOT);
        assert_eq!(
            route_one(json!({ "update_id": 3, "message": service })),
            Routed::Ignored(Ignored::PrivateChat)
        );
        let stranger = private(STRANGER, json!({ "text": "hi" }));
        assert_eq!(
            route_one(json!({ "update_id": 4, "message": stranger })),
            Routed::Ignored(Ignored::OtherChat)
        );
        // A group whose id happens to be an allowlisted user's is no private chat.
        let mut group = message(ALLOWED, json!({ "text": "hi" }));
        group["chat"]["id"] = json!(ALLOWED);
        assert_eq!(
            route_one(json!({ "update_id": 5, "message": group })),
            Routed::Ignored(Ignored::OtherChat)
        );
    }

    /// TASK-063: with topics in private chats the hub serves the private
    /// chat of an allowlisted user: its messages, presses and service
    /// messages go on with the chat, and nobody else's private chat does.
    #[test]
    fn a_private_chat_is_served_when_the_bot_has_topics_there() {
        let route = |update: Value| {
            let (_, mut routed) =
                route_batch_with(vec![update], None, &groups(), &allowlist(), true);
            routed.remove(0)
        };
        let private = |from: i64, extra: Value| {
            let mut message = message(from, extra);
            message["chat"] = json!({ "id": from, "type": "private", "first_name": "x" });
            message
        };
        let owner = Chat::Private(PrivateChat::of_user(ALLOWED));
        let text =
            route(json!({ "update_id": 1, "message": private(ALLOWED, json!({ "text": "hi" })) }));
        assert!(
            matches!(&text, Routed::Input(Inbound { chat, thread_id: Some(7), .. }) if *chat == owner),
            "{text:?}"
        );
        let press = route(json!({ "update_id": 2, "callback_query": {
            "id": "q1", "from": { "id": ALLOWED, "is_bot": false, "first_name": "x" },
            "chat_instance": "c", "data": "allow:abcde",
            "message": private(ALLOWED, json!({ "text": "prompt" })),
        }}));
        assert!(
            matches!(&press, Routed::Callback(CallbackInput { chat: Some(chat), .. }) if *chat == owner),
            "{press:?}"
        );
        let mut service = private(ALLOWED, json!({ "forum_topic_edited": {} }));
        service["from"]["id"] = json!(BOT);
        assert!(matches!(
            route(json!({ "update_id": 3, "message": service })),
            Routed::Service(ServiceMessage {
                kind: ServiceKind::TopicEdited,
                ..
            })
        ));
        assert_eq!(
            route(json!({ "update_id": 4, "message": private(STRANGER, json!({ "text": "hi" })) })),
            Routed::Ignored(Ignored::OtherChat)
        );
    }

    /// TASK-073: a menu press of someone not allowlisted, or on a message of
    /// someone else's private chat, never reaches the slot actor.
    #[test]
    fn a_strangers_menu_press_is_ignored() {
        let route = |update: Value| {
            let (_, mut routed) =
                route_batch_with(vec![update], None, &groups(), &allowlist(), true);
            routed.remove(0)
        };
        let private = |of: i64| {
            let mut message = message(of, json!({ "text": "menu" }));
            message["chat"] = json!({ "id": of, "type": "private", "first_name": "x" });
            message
        };
        let press = |from: i64, of: i64| {
            json!({ "update_id": 2, "callback_query": {
                "id": "q1", "from": { "id": from, "is_bot": false, "first_name": "x" },
                "chat_instance": "c", "data": "menu:dl:a",
                "message": private(of),
            }})
        };
        assert_eq!(
            route(press(STRANGER, STRANGER)),
            Routed::Ignored(Ignored::OtherChat)
        );
        assert_eq!(
            route(press(STRANGER, ALLOWED)),
            Routed::Ignored(Ignored::NotAllowed)
        );
        let owner = Chat::Private(PrivateChat::of_user(ALLOWED));
        let own = route(press(ALLOWED, ALLOWED));
        assert!(
            matches!(&own, Routed::Callback(CallbackInput { chat: Some(chat), data: Some(data), .. })
                if *chat == owner && data == "menu:dl:a"),
            "{own:?}"
        );
    }

    /// TASK-081: a forward in the General of an allowlisted user's private
    /// chat names a person to add; anywhere else it is a message.
    #[test]
    fn a_forward_in_a_private_general_names_its_author() {
        let route = |update: Value, private: bool| {
            let (_, mut routed) =
                route_batch_with(vec![update], None, &groups(), &allowlist(), private);
            routed.remove(0)
        };
        let general = |origin: Value| {
            let mut message = message(
                ALLOWED,
                json!({ "text": "их слова", "forward_origin": origin }),
            );
            message["chat"] = json!({ "id": ALLOWED, "type": "private", "first_name": "x" });
            message.as_object_mut().unwrap().remove("message_thread_id");
            message["is_topic_message"] = json!(false);
            json!({ "update_id": 1, "message": message })
        };
        let owner = PrivateChat::of_user(ALLOWED);
        let user = json!({ "type": "user", "date": 1, "sender_user": {
            "id": STRANGER, "is_bot": false, "first_name": "Анна", "last_name": "К",
            "username": "anna\u{202E}" } });
        assert_eq!(
            route(general(user.clone()), true),
            Routed::Forward(ForwardInput {
                chat: owner,
                message_id: 10,
                origin: Origin::User {
                    user: PrivateChat::of_user(STRANGER),
                    is_bot: false,
                    name: Some("Анна К".into()),
                    username: Some("anna".into()),
                },
            })
        );
        let bot = json!({ "type": "user", "date": 1, "sender_user": {
            "id": BOT, "is_bot": true, "first_name": "b" } });
        assert!(matches!(
            route(general(bot), true),
            Routed::Forward(ForwardInput {
                origin: Origin::User { is_bot: true, .. },
                ..
            })
        ));
        for (origin, want) in [
            (
                json!({ "type": "hidden_user", "date": 1, "sender_user_name": "Анна" }),
                Origin::Hidden,
            ),
            (json!({ "type": "hidden_user", "date": 1 }), Origin::Hidden),
            (
                json!({ "type": "chat", "date": 1, "sender_chat": { "id": CHAT, "type": "supergroup" } }),
                Origin::Other,
            ),
            (json!({ "type": "channel", "date": 1 }), Origin::Other),
            (json!({ "type": "user", "date": 1 }), Origin::Other),
            (
                json!({ "type": "user", "date": 1, "sender_user": { "first_name": "x" } }),
                Origin::Other,
            ),
        ] {
            assert_eq!(
                route(general(origin.clone()), true),
                Routed::Forward(ForwardInput {
                    chat: owner,
                    message_id: 10,
                    origin: want,
                }),
                "{origin}"
            );
        }
        // Without topics in private chats the private chat is not served.
        assert_eq!(
            route(general(user.clone()), false),
            Routed::Ignored(Ignored::PrivateChat)
        );
        // In a topic of the private chat and in the group: a forwarded message.
        let mut topic = message(
            ALLOWED,
            json!({ "text": "t", "forward_origin": user.clone() }),
        );
        topic["chat"] = json!({ "id": ALLOWED, "type": "private", "first_name": "x" });
        assert!(matches!(
            route(json!({ "update_id": 2, "message": topic }), true),
            Routed::Input(Inbound {
                forwarded: true,
                thread_id: Some(7),
                ..
            })
        ));
        let group = message(ALLOWED, json!({ "text": "t", "forward_origin": user }));
        assert!(matches!(
            route(json!({ "update_id": 3, "message": group }), true),
            Routed::Input(Inbound {
                forwarded: true,
                ..
            })
        ));
    }

    /// TASK-081: `/start inv_<code>` of someone not allowlisted in their own
    /// private chat is an invite; nothing else of a stranger is.
    #[test]
    fn only_a_typed_start_with_an_invite_code_of_a_stranger_is_an_invite() {
        const CODE: &str = "AbCdEfGhIjKlMnOpQr-_09";
        let route = |update: Value, private: bool| {
            let (_, mut routed) =
                route_batch_with(vec![update], None, &groups(), &allowlist(), private);
            routed.remove(0)
        };
        let start = |from: i64, text: &str| {
            let mut message = message(from, json!({ "text": text }));
            message["chat"] = json!({ "id": from, "type": "private", "first_name": "x" });
            message["from"]["username"] = json!("anna");
            json!({ "update_id": 1, "message": message })
        };
        let invite = route(start(STRANGER, &format!("/start inv_{CODE}")), true);
        let Routed::Invite(input) = &invite else {
            panic!("{invite:?}");
        };
        assert_eq!(input.user, PrivateChat::of_user(STRANGER));
        assert_eq!(input.code.as_str(), CODE);
        assert_eq!(input.name.as_deref(), Some("x"));
        assert_eq!(input.username.as_deref(), Some("anna"));
        let shown = format!("{invite:?}");
        assert!(
            !shown.contains(CODE) && !shown.contains(&STRANGER.to_string()),
            "{shown}"
        );
        // Topics are off: the private chat is not served.
        assert_eq!(
            route(start(STRANGER, &format!("/start inv_{CODE}")), false),
            Routed::Ignored(Ignored::PrivateChat)
        );
        for text in [
            "/start".to_owned(),
            "/start inv_short".to_owned(),
            "/start inv_AbCdEfGhIjKlMnOpQr-_0!".to_owned(),
            format!("/start inv_{CODE} extra"),
            format!("/menu inv_{CODE}"),
        ] {
            assert_eq!(
                route(start(STRANGER, &text), true),
                Routed::Ignored(Ignored::OtherChat),
                "{text}"
            );
        }
        // An allowlisted user's is their message.
        assert!(matches!(
            route(start(ALLOWED, &format!("/start inv_{CODE}")), true),
            Routed::Input(_)
        ));
        // In a group, from a bot, forwarded: nothing.
        let group = message(STRANGER, json!({ "text": format!("/start inv_{CODE}") }));
        assert_eq!(
            route(json!({ "update_id": 2, "message": group }), true),
            Routed::Ignored(Ignored::NotAllowed)
        );
        let mut bot = start(STRANGER, &format!("/start inv_{CODE}"));
        bot["message"]["from"]["is_bot"] = json!(true);
        assert_eq!(route(bot, true), Routed::Ignored(Ignored::OtherChat));
        let mut forwarded = start(STRANGER, &format!("/start inv_{CODE}"));
        forwarded["message"]["forward_origin"] = json!({ "type": "hidden_user", "date": 1 });
        assert_eq!(route(forwarded, true), Routed::Ignored(Ignored::OtherChat));
    }

    /// TASK-081: a member added at run time writes from the next update on,
    /// named as in a team; removed, they are dropped again.
    #[test]
    fn members_count_from_the_next_update() {
        let allowlist = allowlist();
        let route = |allowlist: &Allowlist| {
            let update =
                json!({ "update_id": 1, "message": message(STRANGER, json!({ "text": "hi" })) });
            let (_, mut routed) = route_batch(vec![update], None, &groups(), allowlist);
            routed.remove(0)
        };
        assert_eq!(route(&allowlist), Routed::Ignored(Ignored::NotAllowed));
        allowlist.set_members([PrivateChat::of_user(STRANGER)]);
        assert!(matches!(
            route(&allowlist),
            Routed::Input(Inbound { from_name: Some(ref name), .. }) if name == "x"
        ));
        let press = json!({ "update_id": 2, "callback_query": {
            "id": "q1", "from": { "id": STRANGER, "is_bot": false, "first_name": "x" },
            "chat_instance": "c", "data": "allow:abcde",
            "message": message(BOT, json!({ "text": "prompt" })),
        }});
        let (_, mut routed) = route_batch(vec![press.clone()], None, &groups(), &allowlist);
        assert!(matches!(
            routed.remove(0),
            Routed::Callback(CallbackInput { sender, .. }) if sender == PrivateChat::of_user(STRANGER)
        ));
        allowlist.set_members([]);
        assert_eq!(route(&allowlist), Routed::Ignored(Ignored::NotAllowed));
        let (_, mut routed) = route_batch(vec![press], None, &groups(), &allowlist);
        assert_eq!(routed.remove(0), Routed::Ignored(Ignored::NotAllowed));
    }

    #[test]
    fn forum_service_messages_are_never_input() {
        let cases = [
            (
                "forum_topic_created",
                json!({ "name": "t", "icon_color": 7322096 }),
                ServiceKind::TopicCreated,
            ),
            (
                "forum_topic_edited",
                json!({ "icon_custom_emoji_id": "5" }),
                ServiceKind::TopicEdited,
            ),
            ("forum_topic_closed", json!({}), ServiceKind::TopicClosed),
            (
                "forum_topic_reopened",
                json!({}),
                ServiceKind::TopicReopened,
            ),
            (
                "pinned_message",
                json!({ "message_id": 42, "date": 1, "chat": { "id": CHAT, "type": "supergroup" } }),
                ServiceKind::Pinned(42),
            ),
        ];
        for (field, payload, kind) in cases {
            // Sent by the bot (not allowlisted) and by an allowlisted admin.
            for from in [BOT, ALLOWED] {
                let update =
                    json!({ "update_id": 1, "message": message(from, json!({ field: payload })) });
                assert_eq!(
                    route_one(update),
                    Routed::Service(ServiceMessage {
                        chat: GROUP,
                        kind,
                        message_id: 10,
                        thread_id: Some(7),
                        from: Some(from),
                    }),
                    "{field}"
                );
            }
        }
    }

    #[test]
    fn unknown_types_fields_and_bad_shapes_do_not_stop_the_batch() {
        let batch = vec![
            json!({ "update_id": 5, "message_reaction": { "chat": { "id": CHAT } } }),
            json!({ "update_id": 6, "message": message(ALLOWED, json!({
                "text": "ok", "brand_new_field": { "nested": [1, 2] }, "rich_message": {}
            })) }),
            json!({ "update_id": 7, "message": message(ALLOWED, json!({ "text": 5 })) }),
            json!({ "no_update_id": true }),
            json!(["not", "an", "object"]),
            json!({ "update_id": 8, "message": message(ALLOWED, json!({ "text": "last" })) }),
        ];
        let (next, routed) = route_batch(batch, Some(3), &groups(), &allowlist());
        assert_eq!(next, Some(9));
        assert_eq!(routed.len(), 6);
        assert_eq!(routed[0], Routed::Ignored(Ignored::Unsupported));
        assert!(matches!(&routed[1], Routed::Input(input) if input.text.as_deref() == Some("ok")));
        assert_eq!(routed[2], Routed::Ignored(Ignored::Malformed));
        assert_eq!(routed[3], Routed::Ignored(Ignored::Unsupported));
        assert_eq!(routed[4], Routed::Ignored(Ignored::Malformed));
        assert!(
            matches!(&routed[5], Routed::Input(input) if input.text.as_deref() == Some("last"))
        );

        let (next, routed) = route_batch(Vec::new(), Some(3), &groups(), &allowlist());
        assert_eq!((next, routed.len()), (Some(3), 0));
    }

    #[test]
    fn next_offset_follows_the_batch_even_below_the_old_one() {
        // Telegram restarts ids at random after a week without updates.
        let batch = vec![json!({ "update_id": 40 }), json!({ "update_id": 42 })];
        let (next, _) = route_batch(batch, Some(9000), &groups(), &allowlist());
        assert_eq!(next, Some(43));
        let (next, _) = route_batch(vec![json!({ "x": 1 })], Some(9000), &groups(), &allowlist());
        assert_eq!(next, Some(9000));
    }

    /// Answers like Telegram: every update at or above `offset`, or waits out
    /// the long poll when there is none. It never forgets an update, which is
    /// what Telegram does for an update that was not yet confirmed.
    struct FakeTelegram(Vec<Value>);

    impl UpdateSource for FakeTelegram {
        async fn get_updates(
            &self,
            offset: Option<i64>,
            timeout: Duration,
        ) -> Result<Vec<Value>, ApiError> {
            let batch: Vec<Value> = self
                .0
                .iter()
                .filter(|update| {
                    let id = update["update_id"].as_i64().unwrap_or_default();
                    offset.is_none_or(|offset| id >= offset)
                })
                .cloned()
                .collect();
            if batch.is_empty() {
                tokio::time::sleep(timeout).await;
            }
            Ok(batch)
        }
    }

    fn text_update(id: i64, text: &str) -> Value {
        json!({ "update_id": id, "message": message(ALLOWED, json!({ "text": text })) })
    }

    /// Polls `updates` for a few simulated minutes; returns the handled texts.
    async fn handled(updates: Vec<Value>, store: &OffsetStore) -> Vec<String> {
        let mut texts = Vec::new();
        let source = FakeTelegram(updates);
        let allowlist = allowlist();
        let groups = groups();
        let polling = poll(&source, &groups, &allowlist, store, |routed| {
            if let Routed::Input(input) = routed {
                texts.push(input.text.unwrap_or_default());
            }
        });
        let _ = tokio::time::timeout(Duration::from_secs(180), polling).await;
        texts
    }

    #[tokio::test(start_paused = true)]
    async fn saved_offset_prevents_handling_an_update_twice_after_restart() {
        let dir = crate::hub::testdir::TempDir::new("poll-restart");
        let first_run = OffsetStore::open(dir.path()).unwrap();
        assert_eq!(
            handled(vec![text_update(5, "/brief")], &first_run).await,
            ["/brief"]
        );

        // Restart: a new store over the same directory, and Telegram still
        // holds update 5 because no later getUpdates confirmed it.
        let restarted = OffsetStore::open(dir.path()).unwrap();
        assert_eq!(restarted.load(), Some(6));
        let pending = vec![text_update(5, "/brief"), text_update(6, "/full")];
        assert_eq!(handled(pending.clone(), &restarted).await, ["/full"]);

        // Control: without the saved offset the old command runs again.
        let empty = crate::hub::testdir::TempDir::new("poll-no-offset");
        let fresh = OffsetStore::open(empty.path()).unwrap();
        assert_eq!(handled(pending, &fresh).await, ["/brief", "/full"]);
    }

    /// Keeps returning its updates until `getUpdates` is called with an offset
    /// above them, whatever offset it was called with before: what a bot saw
    /// after a week-long pause, when Telegram restarted ids below the offset.
    struct RestartedIds(Vec<Value>, std::sync::Mutex<i64>);

    impl UpdateSource for RestartedIds {
        async fn get_updates(
            &self,
            offset: Option<i64>,
            timeout: Duration,
        ) -> Result<Vec<Value>, ApiError> {
            // Only an offset just above the update confirms it; the stale
            // 5000 does not (the observed behaviour this models).
            let confirmed = {
                let mut confirmed = self.1.lock().unwrap();
                if let Some(offset) = offset.filter(|offset| *offset < 1000) {
                    *confirmed = (*confirmed).max(offset);
                }
                *confirmed
            };
            let batch: Vec<Value> = self
                .0
                .iter()
                .filter(|update| update["update_id"].as_i64().unwrap_or_default() >= confirmed)
                .cloned()
                .collect();
            if batch.is_empty() {
                tokio::time::sleep(timeout).await;
            }
            Ok(batch)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ids_restarted_below_the_saved_offset_are_handled_once() {
        let dir = crate::hub::testdir::TempDir::new("poll-restarted-ids");
        let store = OffsetStore::open(dir.path()).unwrap();
        store.save(5000).unwrap();
        let mut texts = Vec::new();
        let source = RestartedIds(vec![text_update(7, "/brief")], std::sync::Mutex::new(0));
        let allowlist = allowlist();
        let groups = groups();
        let polling = poll(&source, &groups, &allowlist, &store, |routed| {
            if let Routed::Input(input) = routed {
                texts.push(input.text.unwrap_or_default());
            }
        });
        let _ = tokio::time::timeout(Duration::from_secs(180), polling).await;
        assert_eq!(texts, ["/brief"]);
        assert_eq!(store.load(), Some(8));
    }

    #[tokio::test(start_paused = true)]
    async fn offset_is_saved_before_the_batch_is_handled() {
        let dir = crate::hub::testdir::TempDir::new("poll-save-first");
        let store = OffsetStore::open(dir.path()).unwrap();
        let mut seen = Vec::new();
        let source = FakeTelegram(vec![text_update(5, "/brief")]);
        let allowlist = allowlist();
        let groups = groups();
        let polling = poll(&source, &groups, &allowlist, &store, |_| {
            seen.push(store.load())
        });
        let _ = tokio::time::timeout(Duration::from_secs(180), polling).await;
        assert_eq!(seen, [Some(6)]);
    }

    /// Makes `offset` a non-empty directory, so every save fails.
    fn block_saves(dir: &std::path::Path) -> std::path::PathBuf {
        let blocker = dir.join("offset");
        std::fs::create_dir_all(blocker.join("inside")).unwrap();
        blocker
    }

    #[tokio::test(start_paused = true)]
    async fn failing_offset_saves_do_not_stop_polling() {
        let dir = crate::hub::testdir::TempDir::new("poll-save-fails");
        let store = OffsetStore::open(dir.path()).unwrap();
        block_saves(dir.path());
        let updates = vec![text_update(5, "/brief"), text_update(6, "/full")];
        // Both handled once: the in-memory offset still moves on.
        assert_eq!(handled(updates, &store).await, ["/brief", "/full"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_briefly_failing_offset_save_is_retried() {
        let dir = crate::hub::testdir::TempDir::new("poll-save-retry");
        let store = OffsetStore::open(dir.path()).unwrap();
        let blocker = block_saves(dir.path());
        // Unblocked after the first attempt, before the retry 100 ms later.
        let unblock = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            std::fs::remove_dir_all(blocker).unwrap();
        });
        assert_eq!(
            handled(vec![text_update(5, "/brief")], &store).await,
            ["/brief"]
        );
        unblock.await.unwrap();
        assert_eq!(store.load(), Some(6));
    }

    #[test]
    fn nonempty_batch_without_update_ids_gets_a_short_backoff() {
        assert_eq!(
            stalled_batch_backoff(2, Some(3), Some(3)),
            Some(Duration::from_secs(1))
        );
        assert_eq!(stalled_batch_backoff(0, Some(3), Some(3)), None);
        assert_eq!(stalled_batch_backoff(2, Some(3), Some(4)), None);
    }

    /// TASK-069: messages, presses and service messages count only from a
    /// known group; another group is `OtherChat`.
    #[test]
    fn only_known_groups_get_through() {
        const OTHER: i64 = -1000000000002;
        let known = KnownGroups::of([GroupChat::of(CHAT), GroupChat::of(OTHER)]);
        let in_chat = |id: i64, extra: Value| {
            let mut message = message(ALLOWED, extra);
            message["chat"]["id"] = json!(id);
            message
        };
        let route = |update: Value, groups: &KnownGroups| {
            let (_, mut routed) = route_batch(vec![update], None, groups, &allowlist());
            routed.remove(0)
        };
        let text = json!({ "update_id": 1, "message": in_chat(OTHER, json!({ "text": "hi" })) });
        match route(text.clone(), &known) {
            Routed::Input(input) => {
                assert_eq!(input.chat, Chat::Group(GroupChat::of(OTHER)));
                assert_ne!(input.chat, GROUP);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(route(text, &groups()), Routed::Ignored(Ignored::OtherChat));
        let press = json!({ "update_id": 2, "callback_query": {
            "id": "q1", "from": { "id": ALLOWED, "is_bot": false, "first_name": "x" },
            "chat_instance": "c", "data": "allow:abcde",
            "message": in_chat(OTHER, json!({ "text": "prompt" })),
        }});
        assert_eq!(route(press, &groups()), Routed::Ignored(Ignored::OtherChat));
        let service = json!({ "update_id": 3,
            "message": in_chat(OTHER, json!({ "forum_topic_edited": { "name": "x" } })) });
        assert_eq!(
            route(service, &groups()),
            Routed::Ignored(Ignored::OtherChat)
        );
    }

    fn member_update(chat: Value, from: i64, status: &str) -> Value {
        json!({ "update_id": 1, "my_chat_member": {
            "chat": chat,
            "from": { "id": from, "is_bot": false, "first_name": "x" },
            "date": 1,
            "old_chat_member": { "status": "left", "user": { "id": BOT, "is_bot": true, "first_name": "b" } },
            "new_chat_member": { "status": status, "user": { "id": BOT, "is_bot": true, "first_name": "b" },
                "can_manage_topics": true, "can_delete_messages": true },
        }})
    }

    /// TASK-069: the bot's membership changes of any group reach the actor
    /// with whether an allowlisted user made them; a private chat's (a
    /// block) and a channel's do not.
    #[test]
    fn membership_changes_of_any_group_get_through() {
        const NEW: i64 = -1000000000009;
        let group = json!({ "id": NEW, "type": "supergroup", "title": "Команда\n\u{202E}x", "is_forum": true });
        let Routed::Member(added) =
            route_one(member_update(group.clone(), ALLOWED, "administrator"))
        else {
            panic!("not a member update");
        };
        assert_eq!(added.chat, GroupChat::of(NEW));
        assert!(added.supergroup && added.is_forum && added.by_allowed);
        assert_eq!(added.title.as_deref(), Some("Команда x"));
        assert_eq!(added.member.status, "administrator");
        assert!(added.member.can_manage_topics);
        let Routed::Member(by_stranger) = route_one(member_update(group, STRANGER, "member"))
        else {
            panic!("not a member update");
        };
        assert!(!by_stranger.by_allowed);
        let basic = json!({ "id": NEW, "type": "group", "title": "g" });
        let Routed::Member(basic) = route_one(member_update(basic, ALLOWED, "member")) else {
            panic!("not a member update");
        };
        assert!(!basic.supergroup && !basic.is_forum);
        let private = json!({ "id": ALLOWED, "type": "private", "first_name": "x" });
        assert_eq!(
            route_one(member_update(private, ALLOWED, "kicked")),
            Routed::Ignored(Ignored::Unsupported)
        );
        let channel = json!({ "id": NEW, "type": "channel", "title": "c" });
        assert_eq!(
            route_one(member_update(channel, ALLOWED, "administrator")),
            Routed::Ignored(Ignored::OtherChat)
        );
    }

    /// TASK-069: `/connect` of an allowlisted user in any group is its own
    /// input, also in a topic of a known group; a stranger's is dropped
    /// like any message there; in a private chat it is a plain message.
    #[test]
    fn connect_comes_from_allowlisted_users_in_any_group() {
        const NEW: i64 = -1000000000009;
        let connect = |from: i64, chat: Value, text: &str| {
            let mut message = message(from, json!({ "text": text }));
            message["chat"] = chat;
            json!({ "update_id": 1, "message": message })
        };
        let unknown =
            json!({ "id": NEW, "type": "supergroup", "title": "Новая", "is_forum": false });
        assert_eq!(
            route_one(connect(STRANGER, unknown.clone(), "/connect")),
            Routed::Ignored(Ignored::OtherChat)
        );
        assert_eq!(
            route_one(connect(ALLOWED, unknown.clone(), "/connect")),
            Routed::Connect(ConnectInput {
                chat: GroupChat::of(NEW),
                supergroup: true,
                title: Some("Новая".to_owned()),
                is_forum: false,
                thread_id: Some(7),
                target: None,
                sender: PrivateChat::of_user(ALLOWED),
            })
        );
        match route_one(connect(ALLOWED, unknown, "/CONNECT@Other_Bot please")) {
            Routed::Connect(input) => assert_eq!(input.target.as_deref(), Some("Other_Bot")),
            other => panic!("{other:?}"),
        }
        let known = json!({ "id": CHAT, "type": "supergroup", "is_forum": true });
        match route_one(connect(ALLOWED, known.clone(), "/connect@cctg_bot")) {
            Routed::Connect(input) => {
                assert_eq!(input.chat, GroupChat::of(CHAT));
                assert_eq!(input.thread_id, Some(7));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            route_one(connect(STRANGER, known.clone(), "/connect")),
            Routed::Ignored(Ignored::NotAllowed)
        );
        assert!(matches!(
            route_one(connect(ALLOWED, known, "/connected")),
            Routed::Input(_)
        ));
        let private = json!({ "id": ALLOWED, "type": "private", "first_name": "x" });
        let (_, mut routed) = route_batch_with(
            vec![connect(ALLOWED, private, "/connect")],
            None,
            &groups(),
            &allowlist(),
            true,
        );
        assert!(matches!(routed.remove(0), Routed::Input(_)));
    }

    #[test]
    fn a_group_title_is_cleaned_and_bounded() {
        let long = "Группа ".repeat(20);
        let title = group_title(&long).unwrap();
        assert!(
            transcript::telegram_len(&title) <= GROUP_TITLE_LIMIT,
            "{title}"
        );
        assert!(title.ends_with('…'));
        assert_eq!(group_title("a\u{0000}b\n c").as_deref(), Some("ab c"));
        assert_eq!(group_title(" \u{200B} "), None);
    }
}
