//! Outbound scheduler: every Bot API write goes through one queue.
//!
//! Among ready queue heads, prompts and their keyboard edits precede direct
//! work, then background updates. A retry competes again at its original
//! priority. Topic dependencies, debounce and bounded fairness still apply.
//! Within those constraints the lanes compete as follows:
//! 1. a permission prompt from `Message` that has no older message of its topic
//!    queued (stream lines do not count); metered. With a debounce, the
//!    `merge` lines of its topic queued before it go first, at once, as one
//!    message where they fit (they happened before the prompt).
//! 2. `answerCallbackQuery` from `Edit`; no token.
//! 3. `Topic` - `createForumTopic`, `editForumTopic`, `deleteForumTopic`,
//!    `deleteMessage`, `pinChatMessage`, `unpinChatMessage` - and foreground `Edit` - `editMessageText` and
//!    `setMessageReaction` that show what a user did or asked for
//!    (decisions, questions, subagent blocks, reactions, ⏹). When both
//!    wait they take turns, so neither waits behind more than one of the
//!    other, and neither ever waits behind a background edit.
//!    A due stream message that turns a status message into turn content
//!    (`Op::Stream::into`, not `merge`, TASK-062) counts as a foreground
//!    edit.
//! 4. background `Edit` - the periodic refresh of a status message
//!    (`Op::Edit::background`) - and due stream messages that grow a turn
//!    message (`Op::Stream::into`, `merge`, TASK-062), the one queued
//!    longest first: only the edit budget foreground edits left.
//!    Edits and reactions are coalesced per message (the newest text wins,
//!    in the oldest one's place, foreground when either was), so the
//!    background queue holds one edit per message and is served oldest
//!    first: round-robin over the status messages, one slot cannot hog it.
//! 5. `Message` - `sendMessage`, `sendDocument`, `sendPhoto`, `sendMediaGroup`
//!    (one token per album) and transcript stream lines; metered, FIFO per
//!    topic. Permission prompts live here too, so they never
//!    overtake their own topic's ordinary messages; they do overtake its
//!    stream lines, except its debounced ones (1.). A new status message of
//!    their topic still queued ([`Outbox::submit_status`]) never holds them
//!    back: it is answered `Superseded` when the prompt comes (TASK-062).
//!
//! Stream lines marked `merge` (one tool call each) are debounced (TASK-054):
//! the first line of a topic waits until no further mergeable line of that
//! topic came for `Limits::debounce`, at most `Limits::debounce_max` after it
//! was handed over, and then takes the lines of its topic queued right after
//! it (up to the first other message of that topic) into one message, in
//! order, while it fits Telegram's limit. A queued message of the topic that
//! cannot join (an answer, a prompt, a loud line after quiet ones) ends the
//! wait at once. A waiting line holds back only its own topic; permission
//! prompts never wait. Without a debounce, lines go one per message while the
//! group budget has room and merge only when more messages wait than there
//! are tokens.
//!
//! In the `Topic` queue a `createForumTopic` goes first; the other topic
//! calls, deletes included, keep their order (TASK-062).
//!
//! A stream message written into an existing message (`into`, TASK-062)
//! waits in the `Message` lane and is debounced like a line, in order with
//! the other writes into that message only: it changes what is above, so it
//! neither waits for the new messages of its topic nor holds them back (a
//! new status message does not wait behind the turn message growing). It
//! takes an edit token, or a message token while no edit token is there
//! (turn lines were new messages before TASK-062: the message budget keeps
//! room for them). The `merge` ones queued after it for the same
//! message carry its text and more, so they replace its text and are
//! answered `Merged`. It also supersedes an `Edit` of that message still
//! queued (a status refresh must not overwrite the content).
//!
//! A stream line Telegram does not take (any error but a 4xx, which the
//! stream skips) breaks its topic's stream: the lines of that topic queued
//! after it, and those that come later, are answered unsent until a line
//! marked `restart` comes. So a later line never shows before the one the
//! stream sends again.
//!
//! A message with `html` goes out as Telegram HTML. When Telegram cannot parse
//! it (`400 can't parse entities`), the same job goes again once, at the head
//! of its lane, as its plain `text` without the markup.
//!
//! A message with `rich` goes as `sendRichMessage` (a write `into` as
//! `editMessageText` with `rich_message`, TASK-075). When Telegram refuses it
//! (see [`is_rich_refusal`]), its markdown is dropped and the same job goes
//! again at the head of its lane as today's messages: `before` as jobs of
//! their own, then its own text/html, each as HTML with the plain-text
//! fallback above. A message whose rich edit was refused is written without
//! rich from then on.
//!
//! A ready ordinary message is served after a bounded run of unmetered jobs,
//! while a ready permission prompt always remains first. On a shared chat
//! budget every fifth attempt also checks for a minute-old message head:
//! direct traffic must not starve tools and the answers behind them forever.
//!
//! Metered ops (new messages) take a token from the group message bucket.
//! Edits, reactions and topic mutations have no published limit, but they
//! count against the same group (429s were seen live with them unbounded):
//! each takes a token from a second bucket, `Limits::edits`. On top of both,
//! every request but a callback answer takes a token of one budget for the
//! whole group, `Limits::group` (TASK-068: with only the two, the group saw
//! up to 40 requests a minute and a 429 about every minute). Inside it the
//! order above holds, except that a status refresh takes only what the new
//! messages and growing turn messages leave (those go oldest first), and
//! one after every four other requests while it waits.
//! Callback answers go to the pressing user, not into the group, and take no
//! token: they go ahead of edits that wait for theirs. Under a steady load of
//! background refreshes a lone topic call or foreground edit waits at most
//! for the next edit token (two when the other class waits too).
//! Everything is serialized (one request in flight).
//! Any 429 pauses the whole queue for `retry_after` and puts the job back at
//! the head of its lane; an edit or reaction whose message got a newer one
//! queued meanwhile is answered `Superseded` instead. It also halves the
//! group's rate (down to a quarter), which comes back by a tenth of the full
//! rate a minute: a real limit below the guess costs a 429 now and then, not
//! one a minute.
//!
//! One scheduler paces one chat. With private chats on (TASK-063) the hub
//! uses [`Outbox::per_chat`]: every chat gets a scheduler of its own, the
//! group with [`Limits::for_group`], each private chat with
//! [`Limits::for_private`], and callback answers one more. A chatless 429
//! pauses the bot; a chat-bound one pauses that chat (or the configured
//! wider scope). Lookups and all other HTTP share the same gate.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, sleep_until};
use tracing::{info, warn};

use super::answers::pool::{Pool, Ticket};
use super::api::{ApiError, BotApi, Document, ForumTopic, Message};
use super::chat::{Chat, MessageKey, Place};
use super::config::FloodScope;
pub use super::flood::Queue;
use super::flood::{BotKey, Class, Gate, Hold, Label, Method};

pub(super) const QUEUE_CAPACITY: usize = 1024;
// Leave independent destinations room even when one HTTP call never returns.
const CHAT_WINDOW: usize = QUEUE_CAPACITY / 8;
/// Messages whose rich edit Telegram refused (TASK-075); when full it is
/// cleared: a forgotten one costs one more refused request.
const MAX_RICH_REFUSED: usize = 1024;
const MAX_CONSECUTIVE_UNMETERED: usize = 4;
/// The group's rate after 429s is at least this share of `Limits::group`.
const SLOWEST_RATE: f64 = 0.25;
/// Share of the full rate the group's rate gains back per minute: from half
/// to full in five minutes.
const RECOVERY_PER_MINUTE: f64 = 0.1;

/// A confirmed user message, not a bot message whose twins should be looked up.
/// Keep its complete address through layout and topic recreation; only the
/// final HTTP destination decides whether this send is a reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnswerOrigin {
    pub place: Place,
    pub id: i64,
}

/// Every op but a callback answer names its chat (TASK-061): topics and
/// messages are numbered per chat.
#[derive(Debug, Clone)]
pub enum Op {
    Send {
        origin: Option<AnswerOrigin>,
        chat: Chat,
        thread_id: Option<i64>,
        /// Plain text; the fallback when `html` is set and refused.
        text: String,
        /// `text` as Telegram HTML (`parse_mode: HTML`), sent instead of it.
        html: Option<String>,
        /// TASK-075: sent as a rich message while `markdown` is set; see
        /// [`Rich`].
        rich: Option<Box<Rich>>,
        reply_markup: Option<Value>,
        /// Permission prompts jump ahead of ordinary messages of other topics,
        /// never ahead of older messages of their own topic but a status
        /// message, which they supersede (TASK-062).
        permission: bool,
        /// The message this one answers (`reply_parameters`).
        reply_to: Option<i64>,
        /// With a sound; `false` sends it with `disable_notification`.
        notify: bool,
    },
    SendDocument {
        origin: Option<AnswerOrigin>,
        chat: Chat,
        thread_id: Option<i64>,
        document: Document,
        /// As in `Send`.
        notify: bool,
    },
    /// `sendPhoto` (TASK-032); a picture Telegram refuses as a photo (400:
    /// dimensions, format) goes as a document in the same job.
    SendPhoto {
        chat: Chat,
        thread_id: Option<i64>,
        document: Document,
        /// As in `Send`.
        notify: bool,
    },
    /// `sendMediaGroup` (TASK-059): 2-10 files as one album, one message
    /// token. `photos`: a photo album; when Telegram refuses a picture of
    /// it (the whole album fails), the same files go again as a document
    /// album in the same job, as `SendPhoto` does for one picture.
    SendAlbum {
        chat: Chat,
        thread_id: Option<i64>,
        items: Vec<Document>,
        photos: bool,
        /// As in `Send`.
        notify: bool,
    },
    Edit {
        chat: Chat,
        message_id: i64,
        text: String,
        reply_markup: Option<Value>,
        /// The periodic refresh of a status message: it takes only the edit
        /// budget that every other edit left. Everything else a user does
        /// or waits for is foreground.
        background: bool,
    },
    AnswerCallback {
        query_id: String,
        text: Option<String>,
    },
    Delete {
        chat: Chat,
        message_id: i64,
    },
    /// `unpinChatMessage`: a status message a hub pinned before TASK-062
    /// that could not be deleted, or an old menu (TASK-073).
    Unpin {
        chat: Chat,
        message_id: i64,
    },
    /// `pinChatMessage` without a notification: the menu in the General of a
    /// private chat (TASK-073).
    Pin {
        chat: Chat,
        message_id: i64,
    },
    CreateTopic {
        chat: Chat,
        name: String,
        icon_custom_emoji_id: Option<String>,
    },
    EditTopic {
        chat: Chat,
        thread_id: i64,
        name: Option<String>,
        icon_custom_emoji_id: Option<String>,
    },
    /// TASK-064: unshare; `deleteForumTopic` deletes the topic with all its
    /// messages (in the group the bot needs `can_delete_messages`).
    DeleteTopic {
        chat: Chat,
        thread_id: i64,
    },
    /// A message of the live transcript stream (TASK-016). `merge`: a one-line
    /// tool call that may share a message with the lines queued after it.
    /// `restart`: the first line of a stream (again); it ends a break of its
    /// topic's stream.
    Stream {
        origin: Option<AnswerOrigin>,
        chat: Chat,
        thread_id: i64,
        text: String,
        /// As in `Send`.
        html: Option<String>,
        /// As in `Send`.
        rich: Option<Box<Rich>>,
        merge: bool,
        restart: bool,
        /// As in `Send`; only lines of equal `notify` share a message.
        notify: bool,
        /// TASK-062: the message of the topic this is written into
        /// (`editMessageText` without buttons) instead of a new message: the
        /// status message turning into turn content, or the turn message
        /// growing. `text` is then that message's whole new text, and a
        /// later `merge` line into the same message replaces it. It takes a
        /// token of the edit budget, not of the message one, and answers
        /// `Sent` with that message's id.
        into: Option<i64>,
    },
    /// `setMessageReaction` with one emoji; a newer one for the same message
    /// replaces a queued one.
    React {
        chat: Chat,
        message_id: i64,
        emoji: String,
    },
}

/// TASK-075: agent markdown as one rich message.
#[derive(Debug, Clone)]
pub struct Rich {
    /// `transcript::rich_markdown` of the text; `None` once Telegram refused
    /// it or in a view without rich messages: the op then goes as today's
    /// messages, `before` first.
    pub markdown: Option<String>,
    /// Today's messages (text, HTML) before this op's own `text`/`html`,
    /// which are today's last one.
    pub before: Vec<(String, String)>,
    /// Today's form of the text is this document (more than four
    /// messages): what a view without rich messages gets instead (the
    /// slots actor decides; the scheduler never sends it).
    pub file: Option<Document>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lane {
    /// Index of the job to send in the `Edit` queue.
    Edit(usize),
    Topic,
    /// Index of the job to send in the `Message` queue.
    Message(usize),
}

impl Op {
    pub(super) fn set_origin(&mut self, value: Option<AnswerOrigin>) {
        match self {
            Self::Send { origin, .. }
            | Self::Stream { origin, .. }
            | Self::SendDocument { origin, .. } => *origin = value,
            _ => {}
        }
    }

    pub(super) fn answer_target(&self) -> Option<i64> {
        let origin = match self {
            Self::Send { origin, .. }
            | Self::Stream { origin, .. }
            | Self::SendDocument { origin, .. } => origin.as_ref()?,
            _ => return None,
        };
        (self.posts() == Some(origin.place)).then_some(origin.id)
    }

    fn lane(&self) -> Lane {
        match self {
            Op::Send { .. }
            | Op::SendDocument { .. }
            | Op::SendPhoto { .. }
            | Op::SendAlbum { .. }
            | Op::Stream { .. } => Lane::Message(0),
            Op::Edit { .. } | Op::AnswerCallback { .. } | Op::React { .. } => Lane::Edit(0),
            Op::Delete { .. }
            | Op::Unpin { .. }
            | Op::Pin { .. }
            | Op::CreateTopic { .. }
            | Op::EditTopic { .. }
            | Op::DeleteTopic { .. } => Lane::Topic,
        }
    }

    /// Only new messages count against the group message limit.
    fn metered(&self) -> bool {
        matches!(
            self,
            Op::Send { .. }
                | Op::SendDocument { .. }
                | Op::SendPhoto { .. }
                | Op::SendAlbum { .. }
                | Op::Stream { into: None, .. }
        )
    }

    /// The topic this op puts a new message into (TASK-062): every send, a
    /// stream message not written into an existing one.
    pub fn posts(&self) -> Option<Place> {
        self.metered().then(|| self.place()).flatten()
    }

    /// The order a `Message` job keeps: new messages of a topic go in the
    /// order they came, and so do the writes into one existing message
    /// (TASK-062). A write into a message above waits for no new message
    /// and holds none back: it changes what is above either way.
    fn queue(&self) -> (Option<Place>, Option<i64>) {
        let into = match self {
            Op::Stream { into, .. } => *into,
            _ => None,
        };
        (self.place(), into)
    }

    /// Requests into the group other than new messages: they take a token
    /// from the edit bucket. A callback answer goes to the user who pressed.
    fn edit_metered(&self) -> bool {
        !self.metered() && !matches!(self, Op::AnswerCallback { .. })
    }

    fn background(&self) -> bool {
        matches!(
            self,
            Op::Edit {
                background: true,
                ..
            }
        )
    }

    /// An edit or a reaction of the same message as `other`: the newer one
    /// replaces the older one.
    fn replaces(&self, other: &Op) -> bool {
        match (self, other) {
            (Op::Edit { .. }, Op::Edit { .. }) | (Op::React { .. }, Op::React { .. }) => {
                self.message().is_some() && self.message() == other.message()
            }
            _ => false,
        }
    }

    /// The message an edit or a reaction is for.
    pub fn message(&self) -> Option<MessageKey> {
        match self {
            Op::Edit {
                chat, message_id, ..
            }
            | Op::React {
                chat, message_id, ..
            } => Some(MessageKey::new(*chat, *message_id)),
            _ => None,
        }
    }

    /// The fake transport has no request builder. Count each execute with
    /// the same method that this revision of the op would put on the wire.
    fn method(&self) -> Method {
        match self {
            Self::Stream { into: Some(_), .. } | Self::Edit { .. } => Method::EditMessageText,
            Self::Send { rich, .. } | Self::Stream { rich, .. } => {
                if rich.as_ref().is_some_and(|r| r.markdown.is_some()) {
                    Method::SendRichMessage
                } else {
                    Method::SendMessage
                }
            }
            Self::SendDocument { .. } => Method::SendDocument,
            Self::SendPhoto { .. } => Method::SendPhoto,
            Self::SendAlbum { .. } => Method::SendMediaGroup,
            Self::AnswerCallback { .. } => Method::AnswerCallbackQuery,
            Self::Delete { .. } => Method::DeleteMessage,
            Self::Unpin { .. } => Method::UnpinChatMessage,
            Self::Pin { .. } => Method::PinChatMessage,
            Self::CreateTopic { .. } => Method::CreateForumTopic,
            Self::EditTopic { .. } => Method::EditForumTopic,
            Self::DeleteTopic { .. } => Method::DeleteForumTopic,
            Self::React { .. } => Method::SetMessageReaction,
        }
    }

    /// The chat the op writes to; `None` for a callback answer.
    pub fn chat(&self) -> Option<Chat> {
        match self {
            Op::Send { chat, .. }
            | Op::SendDocument { chat, .. }
            | Op::SendPhoto { chat, .. }
            | Op::SendAlbum { chat, .. }
            | Op::Edit { chat, .. }
            | Op::Delete { chat, .. }
            | Op::Unpin { chat, .. }
            | Op::Pin { chat, .. }
            | Op::CreateTopic { chat, .. }
            | Op::EditTopic { chat, .. }
            | Op::DeleteTopic { chat, .. }
            | Op::Stream { chat, .. }
            | Op::React { chat, .. } => Some(*chat),
            Op::AnswerCallback { .. } => None,
        }
    }

    /// The chat and topic of a new message.
    pub fn place(&self) -> Option<Place> {
        match self {
            Op::Send {
                chat, thread_id, ..
            }
            | Op::SendDocument {
                chat, thread_id, ..
            }
            | Op::SendPhoto {
                chat, thread_id, ..
            }
            | Op::SendAlbum {
                chat, thread_id, ..
            } => Some(Place::new(*chat, *thread_id)),
            Op::Stream {
                chat, thread_id, ..
            } => Some(Place::topic(*chat, *thread_id)),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum Outcome {
    Sent(Message),
    Topic(ForumTopic),
    Done,
    /// A newer edit of the same message replaced this one before it was sent.
    Superseded,
    /// This stream line went out inside the message of an earlier line of its
    /// topic, which got the actual answer. Only after that message was
    /// accepted: when it fails, the merged lines' receivers are dropped.
    Merged,
}

pub type Delivery = Result<Outcome, ApiError>;

/// What actually talks to Telegram. `BotApi` in production, a fake in tests.
pub trait Transport: Send + Sync + 'static {
    /// Real requests debit inside BotApi, not on entry to execute.
    fn bot_api(&self) -> Option<&BotApi> {
        None
    }

    fn execute(&self, op: &Op) -> impl Future<Output = Delivery> + Send;

    /// Forwarders can observe the call without creating another gate.
    fn execute_queued(&self, op: &Op, _queue: Queue) -> impl Future<Output = Delivery> + Send {
        self.execute(op)
    }
}

impl Transport for BotApi {
    fn bot_api(&self) -> Option<&BotApi> {
        Some(self)
    }

    async fn execute_queued(&self, op: &Op, queue: Queue) -> Delivery {
        self.queued(queue).execute(op).await
    }

    async fn execute(&self, op: &Op) -> Delivery {
        if let Some(delivery) = execute_rich(self, op).await {
            return delivery;
        }
        match op {
            Op::Send {
                chat,
                thread_id,
                text,
                html,
                reply_markup,
                reply_to,
                notify,
                ..
            } => {
                let (text, parse_mode) = formatted(text, html.as_deref());
                self.send_message(
                    Place::new(*chat, *thread_id),
                    text,
                    reply_markup.as_ref(),
                    parse_mode,
                    op.answer_target().or(*reply_to),
                    *notify,
                )
                .await
                .map(Outcome::Sent)
            }
            Op::SendDocument {
                chat,
                thread_id,
                document,
                notify,
                ..
            } => self
                .send_document(
                    Place::new(*chat, *thread_id),
                    document,
                    *notify,
                    op.answer_target(),
                )
                .await
                .map(Outcome::Sent),
            Op::SendPhoto {
                chat,
                thread_id,
                document,
                notify,
            } => self
                .send_photo(Place::new(*chat, *thread_id), document, *notify)
                .await
                .map(Outcome::Sent),
            Op::SendAlbum {
                chat,
                thread_id,
                items,
                photos,
                notify,
            } => self
                .send_media_group(Place::new(*chat, *thread_id), items, *photos, *notify)
                .await
                .map(Outcome::Sent),
            Op::Edit {
                chat,
                message_id,
                text,
                reply_markup,
                ..
            } => self
                .edit_message_text(*chat, *message_id, text, None, reply_markup.as_ref())
                .await
                .map(|()| Outcome::Done),
            Op::AnswerCallback { query_id, text } => self
                .answer_callback_query(query_id, text.as_deref())
                .await
                .map(|()| Outcome::Done),
            Op::Delete { chat, message_id } => self
                .delete_message(*chat, *message_id)
                .await
                .map(|()| Outcome::Done),
            Op::Unpin { chat, message_id } => self
                .unpin_chat_message(*chat, *message_id)
                .await
                .map(|()| Outcome::Done),
            Op::Pin { chat, message_id } => self
                .pin_chat_message(*chat, *message_id)
                .await
                .map(|()| Outcome::Done),
            Op::CreateTopic {
                chat,
                name,
                icon_custom_emoji_id,
            } => self
                .create_forum_topic(*chat, name, icon_custom_emoji_id.as_deref())
                .await
                .map(Outcome::Topic),
            Op::EditTopic {
                chat,
                thread_id,
                name,
                icon_custom_emoji_id,
            } => self
                .edit_forum_topic(
                    *chat,
                    *thread_id,
                    name.as_deref(),
                    icon_custom_emoji_id.as_deref(),
                )
                .await
                .map(|()| Outcome::Done),
            Op::DeleteTopic { chat, thread_id } => self
                .delete_forum_topic(*chat, *thread_id)
                .await
                .map(|()| Outcome::Done),
            Op::Stream {
                chat,
                text,
                html,
                into: Some(message_id),
                ..
            } => {
                let (text, parse_mode) = formatted(text, html.as_deref());
                // An explicit empty keyboard: the ⏹ of a status message
                // turning into turn content must go.
                self.edit_message_text(
                    *chat,
                    *message_id,
                    text,
                    parse_mode,
                    Some(&super::permissions::no_keyboard()),
                )
                .await
                .map(|()| {
                    Outcome::Sent(Message {
                        message_id: *message_id,
                        ..Message::default()
                    })
                })
            }
            Op::Stream {
                chat,
                thread_id,
                text,
                html,
                notify,
                into: None,
                ..
            } => {
                let (text, parse_mode) = formatted(text, html.as_deref());
                self.send_message(
                    Place::topic(*chat, *thread_id),
                    text,
                    None,
                    parse_mode,
                    op.answer_target(),
                    *notify,
                )
                .await
                .map(Outcome::Sent)
            }
            Op::React {
                chat,
                message_id,
                emoji,
            } => self
                .set_message_reaction(*chat, *message_id, emoji)
                .await
                .map(|()| Outcome::Done),
        }
    }
}

/// A message op that still has its rich markdown (TASK-075) as a rich
/// message; `None` for every other op.
async fn execute_rich(api: &BotApi, op: &Op) -> Option<Delivery> {
    let delivery = match op {
        Op::Send {
            chat,
            thread_id,
            rich: Some(rich),
            reply_markup,
            reply_to,
            notify,
            ..
        } => {
            let markdown = rich.markdown.as_deref()?;
            api.send_rich_message(
                Place::new(*chat, *thread_id),
                markdown,
                reply_markup.as_ref(),
                op.answer_target().or(*reply_to),
                *notify,
            )
            .await
            .map(Outcome::Sent)
        }
        Op::Stream {
            chat,
            rich: Some(rich),
            into: Some(message_id),
            ..
        } => {
            let markdown = rich.markdown.as_deref()?;
            // An explicit empty keyboard, as for the HTML write.
            api.edit_message_rich(
                *chat,
                *message_id,
                markdown,
                Some(&super::permissions::no_keyboard()),
            )
            .await
            .map(|()| {
                Outcome::Sent(Message {
                    message_id: *message_id,
                    ..Message::default()
                })
            })
        }
        Op::Stream {
            chat,
            thread_id,
            rich: Some(rich),
            notify,
            into: None,
            ..
        } => {
            let markdown = rich.markdown.as_deref()?;
            api.send_rich_message(
                Place::topic(*chat, *thread_id),
                markdown,
                None,
                op.answer_target(),
                *notify,
            )
            .await
            .map(Outcome::Sent)
        }
        _ => return None,
    };
    Some(delivery)
}

/// The text to send and its `parse_mode`: the HTML when there is one.
fn formatted<'a>(text: &'a str, html: Option<&'a str>) -> (&'a str, Option<&'static str>) {
    match html {
        Some(html) => (html, Some("HTML")),
        None => (text, None),
    }
}

/// Telegram could not parse the HTML of a message:
/// `400 Bad Request: can't parse entities: ...`.
fn is_bad_markup(error: &ApiError) -> bool {
    matches!(
        error,
        ApiError::Telegram { code: 400, description }
            if description.to_ascii_lowercase().contains("can't parse entities")
    )
}

/// Telegram did not take a rich message (TASK-075): a 404 (a Bot API server
/// without the method) or a 400. The list of `RICH_MESSAGE_*` refusals is not
/// closed, so any 400 falls back but an error of the target itself: HTML
/// would get the same one, and the slots read those as they are.
pub(super) fn is_rich_refusal(error: &ApiError) -> bool {
    const TARGET: [&str; 8] = [
        "message is not modified",
        "message to edit not found",
        "message can't be edited",
        "message thread not found",
        "topic_id_invalid",
        "topic_deleted",
        "message to be replied not found",
        "chat not found",
    ];
    match error {
        ApiError::Telegram { code: 404, .. } => true,
        ApiError::Telegram {
            code: 400,
            description,
        } => {
            let description = description.to_ascii_lowercase();
            !TARGET.iter().any(|target| description.contains(target))
        }
        _ => false,
    }
}

/// Drops the rich markdown of a message op; true when it had some.
fn drop_rich(op: &mut Op) -> bool {
    match op {
        Op::Send {
            rich: Some(rich), ..
        }
        | Op::Stream {
            rich: Some(rich), ..
        } => rich.markdown.take().is_some(),
        _ => false,
    }
}

/// The rich markdown of a one-message op: `None` without one or with
/// earlier messages (`Rich::before`).
fn single_markdown(rich: Option<&Rich>) -> Option<&str> {
    rich.filter(|rich| rich.before.is_empty())?
        .markdown
        .as_deref()
}

fn html_or_escaped(text: &str, html: Option<&str>) -> String {
    html.map_or_else(|| transcript::escape_html(text), str::to_owned)
}

/// Drops the HTML of a message op; true when it had some.
fn drop_html(op: &mut Op) -> bool {
    match op {
        Op::Send { html, .. } | Op::Stream { html, .. } => html.take().is_some(),
        _ => false,
    }
}

/// Token bucket for requests into the group.
///
/// Requests in any 60 s window are at most `capacity + 60 s / refill_every`.
/// The default is the one for new messages: 20 per minute, the documented
/// group limit, and `min_gap` keeps ~1 message/s per chat.
#[derive(Debug, Clone, Copy)]
pub struct BucketConfig {
    pub capacity: u32,
    pub refill_every: Duration,
    pub min_gap: Duration,
}

impl Default for BucketConfig {
    fn default() -> Self {
        Self {
            capacity: 5,
            refill_every: Duration::from_secs(4),
            min_gap: Duration::from_secs(1),
        }
    }
}

/// Edits, reactions and topic mutations of the whole group: at most 5 + 15 =
/// 20 per minute. Telegram publishes no number for them; with sends at 20
/// per minute and these unbounded, the live hub got three 429s in three
/// minutes (TASK-054). This allowance equals the message one, so the group
/// sees at most 40 requests per minute. Status refreshes are coalesced per
/// message and go round-robin in what foreground edits leave, so with N busy
/// status messages each one shows its newest text about every N × 4 s, while
/// a topic call or a foreground edit waits one or two tokens (4-8 s).
pub const EDIT_BUCKET: BucketConfig = BucketConfig {
    capacity: 5,
    refill_every: Duration::from_secs(4),
    min_gap: Duration::ZERO,
};

/// Maximum requests per half-open minute, across all topics of one chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupRate(u8);

impl GroupRate {
    pub const DEFAULT: Self = Self(18);

    pub fn new(requests_per_minute: u8) -> Option<Self> {
        (1..=19)
            .contains(&requests_per_minute)
            .then_some(Self(requests_per_minute))
    }

    const fn min_gap(self) -> Duration {
        Duration::from_nanos(60_000_000_000u64.div_ceil(self.0 as u64))
    }
}

/// All requests into the forum share this bucket. The gap bounds bursts;
/// once its five tokens are spent, refill permits only 15 requests/min.
pub const GROUP_BUCKET: BucketConfig = BucketConfig {
    capacity: 5,
    refill_every: Duration::from_secs(4),
    min_gap: GroupRate::DEFAULT.min_gap(),
};

/// Quiet time a tool-call line waits for the next line of its topic: calls
/// of one step (parallel reads, a quick search) finish well within it, so a
/// burst becomes one message, and a lone line still shows within 1.5 s.
pub const DEBOUNCE: Duration = Duration::from_millis(1500);

/// Longest wait of a tool-call line: lines that never pause for 1.5 s still
/// show every 4 s, one message each time (15 per minute for such a topic,
/// below the group's 20).
pub const DEBOUNCE_MAX: Duration = Duration::from_secs(4);

/// How the scheduler paces the group.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// New messages: `sendMessage`, `sendDocument`, `sendPhoto`, stream lines.
    pub messages: BucketConfig,
    /// Edits, reactions and topic mutations; `None` leaves them unmetered.
    pub edits: Option<BucketConfig>,
    /// Every request into the group but a callback answer, on top of the
    /// two above (TASK-068); `None`: only those.
    pub group: Option<BucketConfig>,
    /// Configured per-chat ceiling for local pacing diagnostics.
    aggregate_rate: Option<GroupRate>,
    /// Quiet time a `merge` stream line waits for more lines of its topic;
    /// zero turns the debounce off.
    pub debounce: Duration,
    /// Longest such wait, from the moment the line was handed over.
    pub debounce_max: Duration,
}

/// Per-class buckets remain in place, under the stricter aggregate below.
pub const PRIVATE_MESSAGES: BucketConfig = BucketConfig {
    capacity: 10,
    refill_every: Duration::from_secs(1),
    min_gap: Duration::from_millis(400),
};

/// Edits, reactions and topic calls in one private chat.
pub const PRIVATE_EDITS: BucketConfig = BucketConfig {
    capacity: 10,
    refill_every: Duration::from_secs(1),
    min_gap: Duration::ZERO,
};

/// Local policy, not a Telegram guarantee. One immediate attempt, then a
/// full interval between attempts across all topics, including after idle.
pub const PRIVATE_BUCKET: BucketConfig = private_bucket(GroupRate::DEFAULT);

const fn private_bucket(rate: GroupRate) -> BucketConfig {
    BucketConfig {
        capacity: 1,
        refill_every: rate.min_gap(),
        min_gap: rate.min_gap(),
    }
}

impl Limits {
    pub fn private() -> Self {
        Self::for_private(GroupRate::DEFAULT)
    }

    pub fn for_private(rate: GroupRate) -> Self {
        Self {
            messages: PRIVATE_MESSAGES,
            edits: Some(PRIVATE_EDITS),
            group: Some(private_bucket(rate)),
            aggregate_rate: Some(rate),
            debounce: DEBOUNCE,
            debounce_max: DEBOUNCE_MAX,
        }
    }

    pub fn for_group(rate: GroupRate) -> Self {
        Self {
            messages: BucketConfig::default(),
            edits: Some(EDIT_BUCKET),
            group: Some(BucketConfig {
                min_gap: rate.min_gap(),
                ..GROUP_BUCKET
            }),
            aggregate_rate: Some(rate),
            debounce: DEBOUNCE,
            debounce_max: DEBOUNCE_MAX,
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self::for_group(GroupRate::DEFAULT)
    }
}

impl From<BucketConfig> for Limits {
    /// Only the message bucket, as before TASK-054: no debounce, edits
    /// unmetered. For tests that need a fast or a special message bucket.
    fn from(messages: BucketConfig) -> Self {
        Self {
            messages,
            edits: None,
            group: None,
            aggregate_rate: None,
            debounce: Duration::ZERO,
            debounce_max: Duration::ZERO,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct Bucket {
    config: BucketConfig,
    tokens: f64,
    refilled_at: Instant,
    last_take: Option<Instant>,
    /// Share of the configured refill rate, below 1 after a 429 (TASK-068).
    rate: f64,
}

impl Bucket {
    pub(super) fn new(config: BucketConfig, now: Instant) -> Self {
        Self {
            config,
            tokens: f64::from(config.capacity),
            refilled_at: now,
            last_take: None,
            rate: 1.0,
        }
    }

    pub(super) fn refill_per_min(&self) -> f64 {
        60.0 * self.rate / self.config.refill_every.as_secs_f64()
    }

    fn refill(&mut self, now: Instant) {
        // A 429 pause still running refills nothing (`slow_down`).
        if now <= self.refilled_at {
            return;
        }
        let elapsed = now.duration_since(self.refilled_at).as_secs_f64();
        let gained = elapsed * self.rate / self.config.refill_every.as_secs_f64();
        self.tokens = (self.tokens + gained).min(f64::from(self.config.capacity));
        self.rate = (self.rate + elapsed / 60.0 * RECOVERY_PER_MINUTE).min(1.0);
        self.refilled_at = now;
    }

    /// Earliest instant a metered op may go out.
    pub(super) fn ready_at(&mut self, now: Instant) -> Instant {
        self.refill(now);
        let token_at = if self.tokens >= 1.0 {
            now
        } else {
            now + self
                .config
                .refill_every
                .mul_f64((1.0 - self.tokens) / self.rate)
        };
        match self.last_take {
            Some(last) => token_at.max(last + self.config.min_gap),
            None => token_at,
        }
    }

    pub(super) fn take(&mut self, now: Instant) {
        self.refill(now);
        self.tokens -= 1.0;
        self.last_take = Some(now);
    }

    /// Telegram answered 429 and the queue waits until `until` (TASK-068):
    /// the rate halves, down to [`SLOWEST_RATE`]; one token is there when
    /// the pause ends, for the refused request, and the next ones come at
    /// the new rate from then.
    pub(super) fn slow_down(&mut self, until: Instant) {
        self.rate = (self.rate / 2.0).max(SLOWEST_RATE);
        self.tokens = 1.0;
        self.refilled_at = until;
    }
}

/// The text and buttons of a status message (TASK-062), new or edited, read
/// when the call goes out, not when it was queued: after a wait for the
/// group's budget it shows the status of that moment. The sender keeps a
/// clone to change it meanwhile and to learn what went out.
#[derive(Debug, Clone)]
pub struct LiveText(Arc<Mutex<LiveContent>>);

#[derive(Debug)]
struct LiveContent {
    current: (String, Value),
    sent: Option<(String, Value)>,
    /// It is not to go any more ([`LiveText::cancel`]).
    cancelled: bool,
}

impl LiveText {
    pub fn new(text: String, keyboard: Value) -> Self {
        Self(Arc::new(Mutex::new(LiveContent {
            current: (text, keyboard),
            sent: None,
            cancelled: false,
        })))
    }

    fn lock(&self) -> MutexGuard<'_, LiveContent> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What the message is to show when it goes.
    pub fn set(&self, text: String, keyboard: Value) {
        self.lock().current = (text, keyboard);
    }

    /// The accepted snapshot, or the current revision while not accepted.
    pub fn shown(&self) -> (String, Value) {
        let content = self.lock();
        content
            .sent
            .clone()
            .unwrap_or_else(|| content.current.clone())
    }

    /// Telegram accepted a revision: nothing left to keep current.
    pub fn went(&self) -> bool {
        self.lock().sent.is_some()
    }

    /// It is not to go any more (TASK-063: the twin of a status message
    /// that was taken away before its twin went): while still queued it is
    /// answered `Superseded` without a request or a token.
    pub fn cancel(&self) {
        self.lock().cancelled = true;
    }

    /// [`Self::cancel`] was called.
    pub fn cancelled(&self) -> bool {
        self.lock().cancelled
    }

    /// The same text: `other` is a clone of this one.
    pub fn is(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Puts the newest text and buttons into `op`, a `Send` or an `Edit`.
    fn fill(&self, op: &mut Op) {
        if let Op::Send {
            text, reply_markup, ..
        }
        | Op::Edit {
            text, reply_markup, ..
        } = op
        {
            let content = self.lock();
            text.clone_from(&content.current.0);
            *reply_markup = Some(content.current.1.clone());
        }
    }

    /// Use the actual attempt, not `current`: it may have changed in flight.
    fn finish(&self, op: &Op, result: &Delivery) {
        let applied = matches!(result, Ok(Outcome::Sent(_) | Outcome::Done))
            || matches!((op, result), (Op::Edit { .. }, Err(ApiError::Telegram {code: 400, description}))
                if description.to_ascii_lowercase().contains("message is not modified"));
        if applied
            && let Op::Send {
                text,
                reply_markup: Some(keys),
                ..
            }
            | Op::Edit {
                text,
                reply_markup: Some(keys),
                ..
            } = op
        {
            self.lock().sent = Some((text.clone(), keys.clone()));
        } else {
            self.cancel();
        }
    }
}

/// Scheduling purpose supplied by the producer, independent of sound,
/// formatting and the text or keyboard sent to Telegram.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Priority {
    Prompt,
    Direct,
    Background,
}

impl Priority {
    pub(super) fn status(op: &Op) -> Self {
        match op {
            // An immediate edit after a stop press, not a periodic refresh.
            Op::Edit {
                background: false, ..
            } => Self::Direct,
            _ => Self::Background,
        }
    }
}

// Capacity follows a request through the inbox, internal lanes, coalescing,
// retries and the physical attempt. A dropped receiver is fire-and-forget,
// not a reason to refund a still queued job.
#[derive(Default, Debug)]
struct Counts {
    total: usize,
    chats: HashMap<Option<Chat>, usize>,
    // Pending deliveries, not permits: includes pre-offer waiters, merged
    // replies and laid-out parts. No extra entry for a retry of the same job.
    backlog: HashMap<Option<Chat>, usize>,
}

pub(super) struct Backlog {
    capacity: Arc<Capacity>,
    chat: Option<Chat>,
}

impl Backlog {
    fn new(capacity: &Arc<Capacity>, chat: Option<Chat>) -> Self {
        let mut used = capacity.used.lock().unwrap_or_else(PoisonError::into_inner);
        *used.backlog.entry(chat).or_default() += 1;
        capacity.backlog_changes.send_replace(());
        Self {
            capacity: capacity.clone(),
            chat,
        }
    }

    fn depth(&self) -> usize {
        self.capacity.depth(self.chat)
    }
}

impl Drop for Backlog {
    fn drop(&mut self) {
        let mut used = self
            .capacity
            .used
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let n = used.backlog.get_mut(&self.chat).expect("owned delivery");
        *n -= 1;
        if *n == 0 {
            used.backlog.remove(&self.chat);
        }
        self.capacity.backlog_changes.send_replace(());
    }
}

impl Capacity {
    fn depth(&self, chat: Option<Chat>) -> usize {
        self.used
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .backlog
            .get(&chat)
            .copied()
            .unwrap_or(0)
    }
}

tokio::task_local! {
    // Same lifetime as ATTEMPT_FENCE. Sample again after fsync and when
    // a response arrives: more jobs may have arrived during either await.
    static CURRENT_BACKLOG: Arc<Capacity>;
}

pub(super) fn current_depth(chat: Option<Chat>) -> Option<usize> {
    CURRENT_BACKLOG
        .try_with(|capacity| capacity.depth(chat))
        .ok()
}

#[derive(Debug, Default)]
struct Capacity {
    used: Mutex<Counts>,
    freed: watch::Sender<()>,
    backlog_changes: watch::Sender<()>,
    cancelled: watch::Sender<()>,
}

pub(super) struct Permit {
    pub(super) ticket: Option<Ticket>,
    pub(super) pending: Option<Backlog>,
    capacity: Arc<Capacity>,
    chat: Option<Chat>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut used = self
            .capacity
            .used
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        used.total -= 1;
        let count = used.chats.get_mut(&self.chat).expect("owned reservation");
        *count -= 1;
        if *count == 0 {
            used.chats.remove(&self.chat);
        }
        drop(used);
        self.capacity.freed.send_replace(());
    }
}

/// One-way fence. Re-publishing the same thread cannot revive old work.
#[derive(Clone, Default)]
pub(super) struct Fence {
    cancelled: Arc<std::sync::atomic::AtomicBool>,
    // Only admitted answers distinguish a cancelled queued operation from
    // a lost completion after the physical attempt began.
    attempted: Option<Arc<std::sync::atomic::AtomicBool>>,
}

tokio::task_local! {
    // A Transport may wrap BotApi. Scope the fence to this single future,
    // including the async fsync inside Gate::admit, never to the worker.
    pub(super) static ATTEMPT_FENCE: Fence;
}

impl Fence {
    // The actor journals every physical answer part, including rich fallback.
    pub(super) fn answer() -> Self {
        Self {
            attempted: Some(Default::default()),
            ..Self::default()
        }
    }

    pub(super) fn tracked(&self) -> bool {
        self.attempted.is_some()
    }

    pub(super) fn mark_attempt(&self, started: bool) {
        if let Some(flag) = &self.attempted {
            flag.store(started, std::sync::atomic::Ordering::Release);
        }
    }

    pub(super) fn cancelled_unsent(&self) -> bool {
        self.cancelled()
            && self
                .attempted
                .as_ref()
                .is_some_and(|flag| !flag.load(std::sync::atomic::Ordering::Acquire))
    }

    pub(super) fn cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(super) fn cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

struct Reply {
    tx: oneshot::Sender<Delivery>,
    backlog: Backlog,
    _permit: Arc<Permit>,
    fence: Fence,
}

impl Reply {
    fn send(self, result: Delivery) {
        let _ = self.tx.send(result);
    }
}

struct Job {
    source: Class,
    op: Op,
    priority: Priority,
    /// When it was handed over; the debounce counts from here.
    queued_at: Instant,
    reply: Reply,
    /// Stream lines sent inside this job's message.
    merged: Vec<Reply>,
    /// Goes again as plain text after Telegram refused its HTML: never takes
    /// more lines in, so it cannot become HTML and be refused a second time.
    plain_retry: bool,
    /// A status message (TASK-062): its text is read when it goes, and a
    /// permission prompt of its topic answers a new one `Superseded` while it
    /// waits.
    status: Option<LiveText>,
    /// A message of a laid-out job (TASK-075): nobody waits for its answer.
    part: bool,
    /// Its rich form was refused (TASK-075): the message it makes is
    /// remembered in `Scheduler::rich_refused`.
    rich_refused: bool,
}

impl Job {
    // Decisions are not replaceable revisions. A scheduler has just one
    // author; Op::replaces also checks chat, message and operation kind.
    fn replaces(&self, older: &Self) -> bool {
        self.priority != Priority::Prompt
            && older.priority != Priority::Prompt
            && self.op.replaces(&older.op)
    }

    fn supersede(self) {
        if let Some(status) = self.status {
            status.cancel();
        }
        self.reply.send(Ok(Outcome::Superseded));
    }
}

/// Cloneable handle that enqueues outbound operations.
#[derive(Clone, Debug)]
pub struct Outbox {
    pub(super) gate: Gate,
    pub(super) pool: Pool,
    ticket: Option<Ticket>,
    route: Route,
    capacity: Arc<Capacity>,
}

#[derive(Clone)]
enum Route {
    /// One scheduler for every op ([`Scheduler::new`]).
    One(mpsc::Sender<Job>),
    /// A scheduler per chat ([`Outbox::per_chat`]).
    Chats(Arc<Chats>),
}

impl std::fmt::Debug for Route {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::One(_) => f.write_str("One"),
            Self::Chats(_) => f.write_str("Chats"),
        }
    }
}

// Empty workers give up their tasks and channels. Keep recent class
// buckets and stream history separately; authoritative retry deadlines and
// chat gaps live in the shared Gate, never in this cache.
struct Idle {
    bucket: Bucket,
    edits: Option<Bucket>,
    broken: HashSet<Place>,
    rich_refused: HashSet<MessageKey>,
}

#[derive(Default)]
struct Workers {
    live: HashMap<Option<Chat>, mpsc::Sender<Job>>,
    idle: VecDeque<(Option<Chat>, Idle)>,
}

type Start = Box<
    dyn Fn(Option<Chat>, Option<Idle>, std::sync::Weak<Chats>) -> mpsc::Sender<Job> + Send + Sync,
>;
struct Chats {
    start: Start,
    workers: Mutex<Workers>,
}

impl Chats {
    fn offer(self: &Arc<Self>, job: Job) {
        let chat = job.op.chat();
        // Serialize the last empty check with lookup + offer. No sender
        // escapes this lock, so retirement cannot strand a racing offer.
        let mut workers = self.workers.lock().unwrap_or_else(PoisonError::into_inner);
        let Workers { live, idle } = &mut *workers;
        let tx = live.entry(chat).or_insert_with(|| {
            let saved = idle
                .iter()
                .position(|(key, _)| *key == chat)
                .and_then(|i| idle.remove(i))
                .map(|(_, state)| state);
            (self.start)(chat, saved, Arc::downgrade(self))
        });
        // The global permit covers the inbox too: it cannot be full.
        if tx.try_send(job).is_err() {
            live.remove(&chat);
        }
    }
}

impl Outbox {
    /// A scheduler per chat (TASK-063), each started on the runtime the
    /// first op for its chat is submitted on: `group` paces each group
    /// (TASK-069: every group its own scheduler), `private` each private
    /// chat, each with its own budgets and its own rate after a 429
    /// (TASK-068); callback answers go unmetered on a scheduler of their
    /// own. A 429 pauses and slows only the chat that got it.
    pub fn per_chat<T: Transport>(transport: Arc<T>, group: Limits, private: Limits) -> Self {
        let gate = gate_for(transport.as_ref(), group, private);
        let capacity = Arc::new(Capacity::default());
        let shared = capacity.clone();
        let observer = gate.clone();
        let start: Start = Box::new(move |chat, saved, owner| {
            let limits = match chat {
                Some(Chat::Private(_)) => private,
                Some(Chat::Group(_)) => group,
                None => Limits::from(BucketConfig::default()),
            };
            let (mut scheduler, outbox) =
                Scheduler::with_gate(transport.clone(), limits, gate.clone());
            scheduler.owner = Some((owner, chat));
            scheduler.cancelled = shared.cancelled.subscribe();
            if let Some(state) = saved {
                scheduler.bucket = state.bucket;
                scheduler.edit_bucket = state.edits;
                scheduler.broken = state.broken;
                scheduler.rich_refused = state.rich_refused;
            }
            tokio::spawn(scheduler.run());
            match outbox.route {
                Route::One(tx) => tx,
                Route::Chats(_) => unreachable!("Scheduler::new makes one queue"),
            }
        });
        Self {
            gate: observer,
            pool: Pool::default(),
            ticket: None,
            capacity,
            route: Route::Chats(Arc::new(Chats {
                start,
                workers: Mutex::default(),
            })),
        }
    }

    /// Match the physical worker topology: a legacy single-worker queue
    /// preserves one FIFO, while production has a separate callback lane.
    pub(super) fn delivery_lane(&self, chat: Option<Chat>) -> Option<Chat> {
        match self.route {
            Route::One(_) => None,
            Route::Chats(_) => chat,
        }
    }

    pub(super) fn charged(&self, ticket: Ticket) -> Self {
        Self {
            ticket: Some(ticket),
            ..self.clone()
        }
    }

    pub(super) fn backlog_depth(&self, chat: Chat) -> usize {
        self.capacity.depth(Some(chat))
    }

    pub(super) fn backlog_changes(&self) -> watch::Receiver<()> {
        self.capacity.backlog_changes.subscribe()
    }

    pub(super) fn capacity_changes(&self) -> watch::Receiver<()> {
        self.capacity.freed.subscribe()
    }

    pub(super) fn invalidate(&self) {
        self.capacity.cancelled.send_replace(());
        self.capacity.freed.send_replace(());
    }

    pub(super) fn waiting(&self, chat: Option<Chat>) -> Backlog {
        Backlog::new(&self.capacity, chat)
    }

    pub(super) fn try_reserve(&self, chat: Option<Chat>) -> Option<Permit> {
        let mut used = self
            .capacity
            .used
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if used.total >= QUEUE_CAPACITY
            || (matches!(self.route, Route::Chats(_))
                && used.chats.get(&chat).copied().unwrap_or_default() >= CHAT_WINDOW)
        {
            return None;
        }
        used.total += 1;
        *used.chats.entry(chat).or_default() += 1;
        Some(Permit {
            pending: None,
            ticket: self.ticket.clone(),
            capacity: self.capacity.clone(),
            chat,
        })
    }

    /// Commit an already reserved offer, without waiting or cloning its body.
    pub(super) fn offer(
        &self,
        mut permit: Permit,
        op: Op,
        priority: Priority,
        status: Option<LiveText>,
        source: Class,
        fence: Fence,
    ) -> oneshot::Receiver<Delivery> {
        debug_assert_eq!(permit.chat, op.chat());
        let (tx, receiver) = oneshot::channel();
        let job = Job {
            source,
            op,
            priority,
            queued_at: Instant::now(),
            reply: Reply {
                tx,
                backlog: permit
                    .pending
                    .take()
                    .unwrap_or_else(|| self.waiting(permit.chat)),
                _permit: Arc::new(permit),
                fence,
            },
            merged: Vec::new(),
            plain_retry: false,
            status,
            part: false,
            rich_refused: false,
        };
        match &self.route {
            Route::One(tx) => {
                let _ = tx.try_send(job);
            }
            Route::Chats(chats) => chats.offer(job),
        }
        receiver
    }

    /// Enqueues `op`. The receiver resolves when Telegram answered; it errors
    /// only if the scheduler has stopped. Dropping it makes the op fire-and-forget.
    pub async fn submit(&self, op: Op) -> oneshot::Receiver<Delivery> {
        let priority = match op {
            Op::Send {
                permission: true, ..
            } => Priority::Prompt,
            Op::Edit {
                background: true, ..
            } => Priority::Background,
            _ => Priority::Direct,
        };
        self.submit_as(op, priority, None).await
    }

    /// Enqueues a new status message, a `Send`, or an `Edit` of one
    /// (TASK-062): it goes with the text `status` holds then. A new status
    /// message never holds a permission prompt (or question) of its topic
    /// back: when one comes while it waits, it is answered `Superseded` and
    /// its sender sends it again below the prompt.
    pub async fn submit_status(&self, op: Op, status: LiveText) -> oneshot::Receiver<Delivery> {
        let priority = Priority::status(&op);
        self.submit_as(op, priority, Some(status)).await
    }

    pub(super) async fn submit_as(
        &self,
        op: Op,
        priority: Priority,
        status: Option<LiveText>,
    ) -> oneshot::Receiver<Delivery> {
        self.submit_from(op, priority, status, Class::None).await
    }

    pub(super) async fn submit_from(
        &self,
        op: Op,
        priority: Priority,
        status: Option<LiveText>,
        source: Class,
    ) -> oneshot::Receiver<Delivery> {
        let mut capacity = self.capacity_changes();
        let pending = self.waiting(op.chat());
        loop {
            if let Some(mut permit) = self.try_reserve(op.chat()) {
                permit.pending = Some(pending);
                return self.offer(permit, op, priority, status, source, Fence::default());
            }
            let _ = capacity.changed().await;
        }
    }
}

// One episode per continuously backlogged chat, not one per token. Its
// end says nothing about a particular request's delivery or acceptance.
struct Throttle {
    gate: Gate,
    chat: Chat,
    bot: Label,
    key: Label,
    start: Instant,
}

impl Drop for Throttle {
    fn drop(&mut self) {
        self.gate.local(self.chat, false);
        info!(event = "local_throttle", phase = "end", class = self.chat.label(),
            bot_key = %self.bot, scope_key = %self.key,
            episode_ms = self.start.elapsed().as_millis() as u64,
            "telegram local budget episode ended");
    }
}

pub struct Scheduler<T> {
    transport: Arc<T>,
    rx: mpsc::Receiver<Job>,
    owner: Option<(std::sync::Weak<Chats>, Option<Chat>)>,
    cancelled: watch::Receiver<()>,
    open: bool,
    bucket: Bucket,
    /// Edits, reactions and topic mutations; `None`: unmetered.
    edit_bucket: Option<Bucket>,
    /// Every request but a callback answer (TASK-068); `None`: unmetered.
    gate: Gate,
    group: Option<BucketConfig>,
    aggregate_rate: Option<GroupRate>,
    throttle: Option<Throttle>,
    debounce: Duration,
    debounce_max: Duration,
    deferred_until: Option<Instant>,
    consecutive_unmetered: usize,
    since_fifo: usize,
    /// Requests into the group since the last status refresh went.
    since_refresh: usize,
    /// When topic calls and foreground edits both wait, a topic call goes
    /// next; they take turns.
    topic_turn: bool,
    /// Topics whose stream broke: their lines wait for a `restart` line.
    broken: HashSet<Place>,
    /// Messages Telegram refused a rich write of (TASK-075): they are
    /// written as HTML; at most [`MAX_RICH_REFUSED`], kept in memory only.
    rich_refused: HashSet<MessageKey>,
    edit: VecDeque<Job>,
    topic: VecDeque<Job>,
    message: VecDeque<Job>,
}

enum Pick {
    Now(Lane),
    At(Instant),
    Idle,
}

fn gate_for(transport: &impl Transport, group: Limits, private: Limits) -> Gate {
    if let Some(api) = transport.bot_api() {
        api.gate.configure(group, private);
        api.gate.clone()
    } else {
        Gate::new(BotKey(0), FloodScope::Auto, group, private)
    }
}

impl<T: Transport> Scheduler<T> {
    /// `limits`: [`Limits::default`] in the hub; a bare [`BucketConfig`]
    /// paces new messages only.
    pub fn new(transport: Arc<T>, limits: impl Into<Limits>) -> (Self, Outbox) {
        let limits = limits.into();
        let gate = gate_for(transport.as_ref(), limits, limits);
        Self::with_gate(transport, limits, gate)
    }

    fn with_gate(transport: Arc<T>, limits: Limits, gate: Gate) -> (Self, Outbox) {
        let now = Instant::now();
        let (tx, rx) = mpsc::channel(QUEUE_CAPACITY);
        let capacity = Arc::new(Capacity::default());
        let scheduler = Self {
            cancelled: capacity.cancelled.subscribe(),
            owner: None,
            transport,
            rx,
            open: true,
            bucket: Bucket::new(limits.messages, now),
            edit_bucket: limits.edits.map(|edits| Bucket::new(edits, now)),
            group: limits.group,
            gate,
            aggregate_rate: limits.aggregate_rate,
            throttle: None,
            debounce: limits.debounce,
            debounce_max: limits.debounce_max,
            deferred_until: None,
            consecutive_unmetered: 0,
            since_fifo: 0,
            since_refresh: 0,
            topic_turn: true,
            broken: HashSet::new(),
            rich_refused: HashSet::new(),
            edit: VecDeque::new(),
            topic: VecDeque::new(),
            message: VecDeque::new(),
        };
        let outbox = Outbox {
            gate: scheduler.gate.clone(),
            pool: Pool::default(),
            ticket: None,
            capacity,
            route: Route::One(tx),
        };
        (scheduler, outbox)
    }

    /// Runs until every `Outbox` is dropped and the queue is empty.
    pub async fn run(mut self) {
        loop {
            while let Ok(job) = self.rx.try_recv() {
                self.enqueue(job);
            }
            if self.cancelled.has_changed().unwrap_or(false) {
                self.cancelled.borrow_and_update();
                self.purge_cancelled();
            }
            match self.pick(Instant::now()) {
                Pick::Now(lane) => self.dispatch(lane).await,
                Pick::At(when) if self.open => {
                    tokio::select! {
                        job = self.rx.recv() => self.receive(job),
                        Ok(()) = self.cancelled.changed() => self.purge_cancelled(),
                        () = sleep_until(when) => {}
                    }
                }
                Pick::At(when) => sleep_until(when).await,
                Pick::Idle if self.open => {
                    if self.retire() {
                        return;
                    }
                    let job = self.rx.recv().await;
                    self.receive(job);
                }
                Pick::Idle => return,
            }
        }
    }

    fn purge_cancelled(&mut self) {
        while let Ok(job) = self.rx.try_recv() {
            self.enqueue(job);
        }
        for lane in [&mut self.message, &mut self.topic, &mut self.edit] {
            lane.retain(|job| !job.reply.fence.cancelled());
        }
        if self.message.is_empty() && self.topic.is_empty() && self.edit.is_empty() {
            self.deferred_until = None;
        }
    }

    fn retire(&mut self) -> bool {
        let Some((owner, chat)) = &self.owner else {
            return false;
        };
        let Some(owner) = owner.upgrade() else {
            return false;
        };
        let mut workers = owner.workers.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.rx.is_empty() {
            return false;
        }
        workers.live.remove(chat);
        if workers.idle.len() >= QUEUE_CAPACITY {
            workers.idle.pop_front();
        }
        workers.idle.push_back((
            *chat,
            Idle {
                bucket: self.bucket.clone(),
                edits: self.edit_bucket.clone(),
                broken: std::mem::take(&mut self.broken),
                rich_refused: std::mem::take(&mut self.rich_refused),
            },
        ));
        true
    }

    fn receive(&mut self, job: Option<Job>) {
        match job {
            Some(job) => self.enqueue(job),
            None => self.open = false,
        }
    }

    fn lane_mut(&mut self, lane: Lane) -> &mut VecDeque<Job> {
        match lane {
            Lane::Edit(_) => &mut self.edit,
            Lane::Topic => &mut self.topic,
            Lane::Message(_) => &mut self.message,
        }
    }

    /// The oldest queued permission prompt with no older message of its
    /// topic, or with a debounce the first stream line of its topic when that
    /// is a `merge` line: it goes first, with the lines that join it.
    fn next_permission(&self) -> Option<usize> {
        let mut busy_topics = HashSet::new();
        // The first stream line of each topic and whether it is `merge`.
        let mut first_lines = HashMap::new();
        for (index, job) in self.message.iter().enumerate() {
            let Some(place) = job.op.place() else {
                continue;
            };
            let permission = match &job.op {
                Op::Send { .. } => job.priority == Priority::Prompt,
                Op::SendDocument { .. } | Op::SendPhoto { .. } | Op::SendAlbum { .. } => false,
                // A write into a message above neither waits for a prompt
                // nor holds it back.
                Op::Stream { into: Some(_), .. } => continue,
                // Stream lines yield to a prompt of their own topic, except
                // tool-call lines the debounce holds: those came first.
                Op::Stream { merge, .. } => {
                    first_lines.entry(place).or_insert((index, *merge));
                    continue;
                }
                _ => continue,
            };
            if permission && !busy_topics.contains(&place) {
                return match first_lines.get(&place) {
                    Some(&(line, true)) if !self.debounce.is_zero() => Some(line),
                    _ => Some(index),
                };
            }
            busy_topics.insert(place);
        }
        None
    }

    fn enqueue(&mut self, job: Job) {
        if job.reply.fence.cancelled() {
            return;
        }
        if let (Op::Stream { restart, .. }, Some(place)) = (&job.op, job.op.place()) {
            if *restart {
                self.broken.remove(&place);
            } else if self.broken.contains(&place) {
                // Dropped unsent: its receiver closes without an answer.
                return;
            }
        }
        if matches!(job.op, Op::React { .. } | Op::Edit { .. })
            && let Some(queued) = self.edit.iter_mut().find(|queued| job.replaces(queued))
        {
            let mut latest = job;
            latest.queued_at = queued.queued_at;
            latest.priority = latest.priority.min(queued.priority);
            if let (
                Op::Edit { background, .. },
                Op::Edit {
                    background: old, ..
                },
            ) = (&mut latest.op, &queued.op)
            {
                *background &= *old;
            }
            // Reusing the live handle must not cancel the replacement.
            if let (Some(old), Some(new)) = (&queued.status, &latest.status)
                && old.is(new)
            {
                queued.status = None;
            }
            std::mem::replace(queued, latest).supersede();
            return;
        }
        if let Op::Stream {
            chat,
            into: Some(message_id),
            ..
        } = &job.op
        {
            // A status refresh or a ⏹ edit still queued for the message this
            // content goes into would overwrite it.
            let target = Some(MessageKey::new(*chat, *message_id));
            let mut index = 0;
            while index < self.edit.len() {
                if (self.edit[index].status.is_some() || self.edit[index].op.background())
                    && self.edit[index].priority != Priority::Prompt
                    && self.edit[index].op.message() == target
                    && let Some(old) = self.edit.remove(index)
                {
                    old.supersede();
                } else {
                    index += 1;
                }
            }
        }
        if job.priority == Priority::Prompt
            && matches!(job.op, Op::Send { origin: None, .. })
            && let Some(place) = job.op.place()
        {
            // A status message of the prompt's topic still queued would hold
            // it back (TASK-062): it goes again below the prompt. One put
            // back after a 429 is queued again before the prompt, which came
            // while it was out, is taken in.
            let mut index = 0;
            while index < self.message.len() {
                if self.message[index].status.is_some()
                    && self.message[index].op.place() == Some(place)
                    && let Some(old) = self.message.remove(index)
                {
                    old.supersede();
                } else {
                    index += 1;
                }
            }
        }
        let lane = job.op.lane();
        self.lane_mut(lane).push_back(job);
    }

    fn pick(&mut self, now: Instant) -> Pick {
        if let Some(until) = self.deferred_until {
            if now < until {
                return Pick::At(until);
            }
            self.deferred_until = None;
        }
        // Every request waits for the group's token too.
        let messages = self.bucket.ready_at(now);
        let edits = self.edit_bucket.as_mut().map_or(now, |b| b.ready_at(now));
        let pick = self.choose_ready(now, messages, edits);
        let Pick::Now(lane) = pick else {
            if matches!(pick, Pick::Idle) {
                self.throttle = None;
            }
            return pick;
        };
        let job = match lane {
            Lane::Message(i) => &self.message[i],
            Lane::Edit(i) => &self.edit[i],
            Lane::Topic => &self.topic[self.topic_index()],
        };
        let destination = job.op.chat();
        if self
            .throttle
            .as_ref()
            .is_some_and(|t| Some(t.chat) != destination)
        {
            self.throttle = None;
        }
        if job.reply.fence.cancelled() || job.status.as_ref().is_some_and(LiveText::cancelled) {
            // Dispatch discards it without a request, so there is no local wait.
            return pick;
        }
        let ready = self.gate.ready(destination, now);
        if let Some(hold) = ready.hold {
            self.throttle = None;
            // A short Telegram pause can end before the local gap. Re-evaluate
            // then so the remaining local wait isn't attributed to Telegram.
            return Pick::At(match hold {
                Hold::Telegram(end) => end,
                _ => ready.at,
            });
        }
        if ready.at > now {
            if self.throttle.is_none()
                && let (Some(limit), Some(chat)) = (self.aggregate_rate, destination)
            {
                let bot = self.gate.label(None);
                let key = self.gate.label(destination);
                let message = if chat.is_private() {
                    "telegram private budget delaying requests"
                } else {
                    "telegram group budget delaying requests"
                };
                info!(
                    event = "local_throttle", phase = "start", class = chat.label(),
                    bot_key = %bot, scope_key = %key, queue_depth = job.reply.backlog.depth(),
                    limit_per_min = limit.0,
                    refill_per_min = ready.refill_per_min,
                    wait_ms = (ready.at - now).as_millis() as u64,
                    "{message}"
                );
                self.gate.local(chat, true);
                self.throttle = Some(Throttle {
                    gate: self.gate.clone(),
                    chat,
                    bot,
                    key,
                    start: now,
                });
            }
            return Pick::At(ready.at);
        }
        pick
    }

    fn choose_ready(&self, now: Instant, message_ready: Instant, edit_ready: Instant) -> Pick {
        let permission = self.next_permission();
        if let Some(index) = permission
            && self.ready_at(index, message_ready, edit_ready) <= now
        {
            return Pick::Now(Lane::Message(index));
        }
        // An edit removes or changes the controls on a question/prompt.
        // Unlike a new prompt it has no earlier topic posts to wait for.
        if edit_ready <= now
            && let Some(index) = self
                .edit
                .iter()
                .position(|job| job.priority == Priority::Prompt)
        {
            return Pick::Now(Lane::Edit(index));
        }
        if self.since_fifo == MAX_CONSECUTIVE_UNMETERED {
            let mut queues = HashSet::new();
            if let Some((index, _)) = self
                .message
                .iter()
                .enumerate()
                .filter(|(index, job)| {
                    queues.insert(job.op.queue())
                        && now.duration_since(job.queued_at) >= Duration::from_secs(60)
                        && self
                            .ready_at(*index, message_ready, edit_ready)
                            .max(self.due(*index))
                            <= now
                })
                .min_by_key(|(_, job)| job.queued_at)
            {
                return Pick::Now(Lane::Message(index));
            }
        }
        let message = self.next_message(now, message_ready, edit_ready);
        // With one budget for the group (TASK-068) turn content written into
        // a message is no new message here: it waits its turn below.
        if let Some((at, index)) = message
            && at <= now
            && self.consecutive_unmetered >= MAX_CONSECUTIVE_UNMETERED
            && (self.group.is_none() || self.message[index].op.metered())
        {
            return Pick::Now(Lane::Message(index));
        }
        // Due stream messages written into an existing one compete for the
        // edit token: one that is not `merge` (the status message turning
        // into turn content, TASK-062) with the foreground edits, the others
        // (the turn message growing) with the background ones.
        let content = [true, false].map(|first| self.due_content(now, edit_ready, first));
        // A message token no new message wants: the turn content takes it,
        // and the edit token goes to a status refresh. Not with one budget
        // for the group: both would take its token.
        let spare = self.group.is_none()
            && message_ready <= now
            && message.is_none_or(|(at, index)| at > now || !self.message[index].op.metered());
        // With one budget for the group (TASK-068) a growing turn message
        // does not share the status refreshes' turn: it goes with the new
        // messages, below.
        let shared = [content[0], content[1].filter(|_| self.group.is_none())];
        if let Some(lane) = self.next_edit(edit_ready <= now, shared, spare) {
            // A background job must not consume the shared token ahead of
            // direct content. Keep the existing one-in-five refresh turn.
            if let Some(index) = self.group_content(message, content[1], now) {
                let other = match lane {
                    Lane::Message(i) => &self.message[i],
                    Lane::Edit(i) => &self.edit[i],
                    Lane::Topic => &self.topic[self.topic_index()],
                };
                let yield_token = if other.op.background() {
                    self.since_refresh < MAX_CONSECUTIVE_UNMETERED
                } else {
                    other.priority > self.message[index].priority
                };
                if yield_token {
                    return Pick::Now(Lane::Message(index));
                }
            }
            return Pick::Now(lane);
        }
        if let Some(index) = self.group_content(message, content[1], now) {
            return Pick::Now(Lane::Message(index));
        }
        // Edits or topic mutations left wait for the edit bucket.
        let edits_at = (!self.edit.is_empty() || !self.topic.is_empty()).then_some(edit_ready);
        match message {
            Some((at, index)) if at <= now => Pick::Now(Lane::Message(index)),
            message => match message.map(|(at, _)| at).into_iter().chain(edits_at).min() {
                Some(at) => Pick::At(at),
                None => Pick::Idle,
            },
        }
    }

    /// With a shared budget: compare the due new message and growing turn
    /// by priority, then age. Neither can bypass its own queue head.
    fn group_content(
        &self,
        message: Option<(Instant, usize)>,
        growing: Option<usize>,
        now: Instant,
    ) -> Option<usize> {
        self.group.as_ref()?;
        message
            .filter(|&(at, index)| at <= now && self.message[index].op.metered())
            .map(|(_, index)| index)
            .into_iter()
            .chain(growing)
            .min_by_key(|&index| (self.message[index].priority, self.message[index].queued_at))
    }

    /// When the token the `Message` job at `index` takes is there: a new
    /// message's or, for one written into an existing message, an edit's or
    /// a spare message token (see [`Self::spills`]).
    fn ready_at(&self, index: usize, message_ready: Instant, edit_ready: Instant) -> Instant {
        if self.message[index].op.metered() {
            message_ready
        } else {
            edit_ready.min(message_ready)
        }
    }

    /// Turn content (a stream message written into an existing message)
    /// takes a message token when no edit token is there (TASK-062): turn
    /// lines used to be new messages, and with them in edits the message
    /// budget has room while the edit budget has none. The group still sees
    /// at most the two budgets together.
    fn spills(&mut self, op: &Op, now: Instant) -> bool {
        matches!(op, Op::Stream { into: Some(_), .. })
            && self
                .edit_bucket
                .as_mut()
                .is_some_and(|bucket| bucket.ready_at(now) > now)
    }

    /// The first due `Message` job, first of its queue ([`Op::queue`]), that
    /// is written into an existing message: a `first` one (not `merge`) or a
    /// growing one.
    fn due_content(&self, now: Instant, edit_ready: Instant, first: bool) -> Option<usize> {
        let mut queues = HashSet::new();
        (0..self.message.len())
            .filter(|&index| {
                let job = &self.message[index];
                queues.insert(job.op.queue())
                    && matches!(&job.op, Op::Stream { into: Some(_), merge, .. } if *merge != first)
                    && self.due(index).max(edit_ready) <= now
            })
            .min_by_key(|&index| self.message[index].priority)
    }

    /// The unmetered job to send: the oldest callback answer (no token), and
    /// with a token a topic call or the oldest foreground edit - or else
    /// `content[0]`, a status message turning into turn content (TASK-062) -
    /// (in turns when both wait), else the oldest of the background edits
    /// and `content[1]`, a turn message growing; the background edit when a
    /// `spare` message token can take the growing turn message instead.
    fn next_edit(
        &self,
        bucket_ready: bool,
        content: [Option<usize>; 2],
        spare: bool,
    ) -> Option<Lane> {
        if let Some(index) = self.edit.iter().position(|job| !job.op.edit_metered()) {
            return Some(Lane::Edit(index));
        }
        if !bucket_ready {
            return None;
        }
        let foreground = self
            .edit
            .iter()
            .position(|job| job.priority != Priority::Background)
            .map(Lane::Edit)
            .or(content[0]
                .filter(|&i| self.message[i].priority != Priority::Background)
                .map(Lane::Message));
        match (self.topic.is_empty(), foreground) {
            (false, Some(lane))
                if !self.topic_turn
                    || self.topic[self.topic_index()].priority == Priority::Background =>
            {
                Some(lane)
            }
            (false, _) => Some(Lane::Topic),
            (true, Some(lane)) => Some(lane),
            // Turn content and status refreshes share what is left, oldest
            // first: neither starves the other.
            (true, None) if content[0].is_some() => content[0].map(Lane::Message),
            (true, None) if spare && !self.edit.is_empty() => Some(Lane::Edit(0)),
            (true, None) => self
                .edit
                .front()
                .map(|job| (job.queued_at, Lane::Edit(0)))
                .into_iter()
                .chain(
                    content[1].map(|index| (self.message[index].queued_at, Lane::Message(index))),
                )
                .min_by_key(|(queued_at, _)| *queued_at)
                .map(|(_, lane)| lane),
        }
    }

    /// Consider only queue heads ([`Op::queue`]). Pick a due new message
    /// by priority then FIFO, otherwise a due write or the earliest wake.
    fn next_message(
        &self,
        now: Instant,
        message_ready: Instant,
        edit_ready: Instant,
    ) -> Option<(Instant, usize)> {
        let mut queues = HashSet::new();
        let mut soonest: Option<(Instant, usize)> = None;
        // Turn content that is due goes only when no new message is: it
        // takes what the new messages leave of the message budget.
        let mut content = None;
        let mut background = None;
        for (index, job) in self.message.iter().enumerate() {
            if !queues.insert(job.op.queue()) {
                continue;
            }
            let due = self
                .due(index)
                .max(self.ready_at(index, message_ready, edit_ready));
            if due <= now && job.op.metered() {
                if job.priority != Priority::Background {
                    return Some((due, index));
                }
                background.get_or_insert((due, index));
            } else if due <= now {
                content.get_or_insert((due, index));
            }
            if soonest.is_none_or(|(at, _)| due < at) {
                soonest = Some((due, index));
            }
        }
        background.or(content).or(soonest)
    }

    /// When the message at `index`, the first of its queue ([`Op::queue`]),
    /// may go: a `merge` line waits for a quiet `debounce` after the last
    /// line that would join it, at most `debounce_max` after it came, and not
    /// at all once a message of its queue that cannot join (a prompt
    /// included) is queued; anything else at once.
    fn due(&self, index: usize) -> Instant {
        let job = &self.message[index];
        let Op::Stream {
            merge: true,
            notify,
            into,
            ..
        } = &job.op
        else {
            return job.queued_at;
        };
        let queue = job.op.queue();
        if self.debounce.is_zero() || job.plain_retry {
            return job.queued_at;
        }
        let mut last = job.queued_at;
        for later in self.message.iter().skip(index + 1) {
            if later.op.queue() != queue {
                continue;
            }
            match &later.op {
                Op::Stream {
                    merge: true,
                    notify: later_notify,
                    into: later_into,
                    ..
                } if later_notify == notify && later_into == into => last = later.queued_at,
                // A prompt of the topic (it lets the lines before it go
                // first, at once), or anything else that cannot join: no
                // reason to wait, and nothing after it joins the message.
                _ => return job.queued_at,
            }
        }
        (last + self.debounce).min(job.queued_at + self.debounce_max)
    }

    // Creation precedes cleanup. Other mutations retain their relative order.
    fn topic_index(&self) -> usize {
        self.topic
            .iter()
            .position(|job| matches!(job.op, Op::CreateTopic { .. }))
            .unwrap_or(0)
    }

    fn debit_class(&mut self, op: &Op, lane: Lane, started: Instant) {
        if !matches!(op, Op::AnswerCallback { .. }) && self.group.is_some() {
            self.since_fifo = (self.since_fifo + 1) % (MAX_CONSECUTIVE_UNMETERED + 1);
            self.since_refresh = if op.background() {
                0
            } else {
                self.since_refresh.saturating_add(1)
            };
        }
        if op.metered() || self.spills(op, started) {
            self.bucket.take(started);
            self.consecutive_unmetered = 0;
        } else {
            if op.edit_metered()
                && let Some(bucket) = &mut self.edit_bucket
            {
                bucket.take(started);
            }
            self.consecutive_unmetered = self.consecutive_unmetered.saturating_add(1);
            match lane {
                Lane::Topic => self.topic_turn = false,
                Lane::Edit(_) if op.edit_metered() && !op.background() => {
                    self.topic_turn = true;
                }
                Lane::Message(_) if matches!(op, Op::Stream { merge: false, .. }) => {
                    self.topic_turn = true;
                }
                _ => {}
            }
        }
    }

    async fn dispatch(&mut self, lane: Lane) {
        let index = match lane {
            Lane::Message(index) | Lane::Edit(index) => index,
            Lane::Topic => self.topic_index(),
        };
        let Some(job) = self.lane_mut(lane).remove(index) else {
            return;
        };
        if job.reply.fence.cancelled() {
            return;
        }
        if job.status.as_ref().is_some_and(LiveText::cancelled) {
            job.reply.send(Ok(Outcome::Superseded));
            return;
        }
        let Some(mut job) = self.lay_out(lane, job) else {
            return;
        };
        if matches!(lane, Lane::Message(_)) {
            self.merge_lines(&mut job, Instant::now());
        }
        if let Op::Stream {
            chat,
            rich: Some(rich),
            into: Some(id),
            ..
        } = &mut job.op
            && self.rich_refused.contains(&MessageKey::new(*chat, *id))
        {
            // Telegram refused a rich write of this message: HTML at once.
            rich.markdown = None;
        }
        if let Some(status) = &job.status {
            status.fill(&mut job.op);
        }
        if self.throttle.is_some()
            && self.message.is_empty()
            && self.edit.is_empty()
            && self.topic.is_empty()
            && self.rx.is_empty()
        {
            // The last ready job can leave now. A slow HTTP response isn't
            // local throttling (and may itself be the next Telegram 429).
            self.throttle = None;
        }
        let queue = Queue {
            depth: job.reply.backlog.depth(),
            source: job.source,
        };
        let started = Instant::now();
        // Never cancel an HTTP request that may already have taken effect.
        // While it is open we can still release *other* queued requests
        // revoked by the actor. Pin once: a wakeup never resends the job.
        let result = {
            let transport = self.transport.clone();
            let gate = self.gate.clone();
            let request = async {
                match transport.bot_api() {
                    Some(_) => transport.execute_queued(&job.op, queue).await,
                    None => match gate.start(job.op.method(), job.op.chat(), queue) {
                        Err(error) => Err(error),
                        Ok(attempt) => {
                            let result = transport.execute(&job.op).await;
                            if let Err(ApiError::RetryAfter(wait)) = &result {
                                gate.pause(attempt, *wait);
                            } else if result.is_ok() {
                                gate.succeeded(attempt);
                            }
                            result
                        }
                    },
                }
            };
            let request = CURRENT_BACKLOG.scope(job.reply.backlog.capacity.clone(), request);
            let request = ATTEMPT_FENCE.scope(job.reply.fence.clone(), request);
            tokio::pin!(request);
            loop {
                tokio::select! {
                    result = &mut request => break result,
                    Ok(()) = self.cancelled.changed() => self.purge_cancelled(),
                }
            }
        };
        if let Err(ApiError::Deferred(at)) = result {
            if job.reply.fence.cancelled() {
                return;
            }
            // Lost the interval after pick. No attempt, class token or
            // fairness turn was spent; let newer work compete at wakeup.
            // Re-enter pick for a lost chat interval or concurrent pause so
            // diagnostics see the actual reason. Only park here for a
            // non-gate deferral (e.g. unavailable multipart reservation).
            let now = Instant::now();
            if self.gate.ready(job.op.chat(), now).at < at {
                self.deferred_until = Some(at);
            }
            self.lane_mut(lane).push_front(job);
            return;
        }
        if !matches!(&result, Err(ApiError::Http(error)) if error.is_builder()) {
            self.debit_class(&job.op, lane, started);
        }
        if matches!(
            &result,
            Err(ApiError::RetryAfter(_)
                | ApiError::Telegram {
                    code: 400..=499,
                    ..
                })
        ) {
            job.reply.fence.mark_attempt(false);
        }
        if job.reply.fence.cancelled() && result.is_err() {
            // No fallback, retry or topic invalidation for a withdrawn
            // view. The Gate already recorded any Telegram pause. A real
            // error after transmission must not look like queue cancellation.
            if job.reply.fence.tracked() {
                job.reply.send(result);
            }
            return;
        }
        if matches!(&result, Err(ApiError::Telegram { code: 400, description }) if description.to_ascii_lowercase().contains("message to be replied not found"))
            && job.op.answer_target().is_some()
        {
            job.op.set_origin(None);
            self.lane_mut(lane).push_front(job);
            return;
        }
        // A refused picture gets a new admission; keep the same reply and
        // owned bytes, including when a later 429 requeues the document.
        if let Err(error) = &result
            && error.is_photo_refusal()
            && let Op::SendPhoto {
                chat,
                thread_id,
                document,
                notify,
            } = job.op
        {
            job.op = Op::SendDocument {
                origin: None,
                chat,
                thread_id,
                document,
                notify,
            };
            warn!("telegram did not take a picture as a photo; sending it as a document");
            self.lane_mut(lane).push_front(job);
            return;
        }
        if matches!(&result, Err(ApiError::Telegram { code: 400, .. }))
            && let Op::SendAlbum { photos, .. } = &mut job.op
            && *photos
        {
            // Telegram need not name the offending item in an album.
            *photos = false;
            warn!("telegram did not take a photo album; sending it as documents");
            self.lane_mut(lane).push_front(job);
            return;
        }
        if matches!(&result, Err(error) if is_rich_refusal(error)) && drop_rich(&mut job.op) {
            if job.reply.fence.tracked() {
                // No invisible Rich::before jobs for a journalled answer.
                job.reply.send(result);
                return;
            }
            // Once: the next pass lays it out as today's messages.
            warn!("telegram did not take a rich message; sending it as today's messages");
            match &job.op {
                Op::Stream {
                    chat,
                    into: Some(id),
                    ..
                } => self.refused_rich(MessageKey::new(*chat, *id)),
                Op::Stream { into: None, .. } => job.rich_refused = true,
                _ => {}
            }
            job.plain_retry = true;
            self.lane_mut(lane).push_front(job);
            return;
        }
        if matches!(&result, Err(error) if is_bad_markup(error)) && drop_html(&mut job.op) {
            // Once: the op has no HTML left to refuse.
            warn!("telegram could not parse a formatted message; sending it as plain text");
            job.plain_retry = true;
            self.lane_mut(lane).push_front(job);
            return;
        }
        match result {
            Err(ApiError::RetryAfter(_)) => {
                self.throttle = None;
                if let Some(newer) = self.edit.iter_mut().find(|q| q.replaces(&job)) {
                    if let (
                        Op::Edit { background, .. },
                        Op::Edit {
                            background: old, ..
                        },
                    ) = (&mut newer.op, &job.op)
                    {
                        *background &= *old;
                    }
                    newer.priority = newer.priority.min(job.priority);
                    job.supersede();
                    return;
                }
                // Safe for a prompt or a line taken from the middle: nothing
                // older of its topic was queued, so the head keeps every
                // topic's order.
                self.lane_mut(lane).push_front(job);
            }
            result => {
                if let Some(status) = &job.status {
                    status.finish(&job.op, &result);
                }
                let accepted = result.is_ok();
                if let (Op::Stream { chat, .. }, Ok(Outcome::Sent(message))) = (&job.op, &result)
                    && job.rich_refused
                {
                    // Its later writes go as HTML at once.
                    self.refused_rich(MessageKey::new(*chat, message.message_id));
                }
                if job.part && result.is_err() {
                    warn!("telegram did not take a part of a message sent as today's messages");
                }
                if let (Op::Stream { .. }, Some(place), Err(error)) =
                    (&job.op, job.op.place(), &result)
                    && !matches!(error, ApiError::Telegram { code, .. } if (400..500).contains(code))
                {
                    self.break_stream(place);
                }
                job.reply.send(result);
                // A refused message carried its merged lines with it: their
                // receivers close unanswered, never `Merged`.
                if accepted {
                    for merged in job.merged {
                        merged.send(Ok(Outcome::Merged));
                    }
                }
            }
        }
    }

    /// A job whose rich form is gone (refused, or a view without rich
    /// messages, TASK-075) goes as today's messages: the earlier ones
    /// (`Rich::before`) as jobs of their own at the head of `lane`, then the
    /// job itself with the last one, which answers its sender; `None` when
    /// it was put back so. Anything else comes back as it is.
    fn lay_out(&mut self, lane: Lane, mut job: Job) -> Option<Job> {
        let (Op::Send { rich, .. } | Op::Stream { rich, .. }) = &mut job.op else {
            return Some(job);
        };
        if rich.as_ref().is_none_or(|rich| rich.markdown.is_some()) {
            return Some(job);
        }
        let before = rich.take().map(|rich| rich.before).unwrap_or_default();
        if before.is_empty() {
            return Some(job);
        }
        job.plain_retry = true;
        // The first message of a stream (again) is the first part now.
        let restart = match &mut job.op {
            Op::Stream { restart, .. } => std::mem::take(restart),
            _ => false,
        };
        let parts: Vec<Job> = before
            .into_iter()
            .enumerate()
            .map(|(index, (part_text, part_html))| {
                let mut op = job.op.clone();
                op.set_origin(None);
                match &mut op {
                    Op::Send {
                        text,
                        html,
                        reply_markup,
                        reply_to,
                        ..
                    } => {
                        *text = part_text;
                        *html = Some(part_html);
                        *reply_markup = None;
                        *reply_to = None;
                    }
                    Op::Stream {
                        text,
                        html,
                        merge,
                        restart: part_restart,
                        ..
                    } => {
                        *text = part_text;
                        *html = Some(part_html);
                        *merge = false;
                        *part_restart = restart && index == 0;
                    }
                    _ => {}
                }
                Job {
                    source: job.source,
                    op,
                    priority: job.priority,
                    queued_at: job.queued_at,
                    reply: Reply {
                        tx: oneshot::channel().0,
                        backlog: Backlog::new(&job.reply.backlog.capacity, job.reply.backlog.chat),
                        _permit: job.reply._permit.clone(),
                        fence: job.reply.fence.clone(),
                    },
                    merged: Vec::new(),
                    plain_retry: true,
                    status: None,
                    part: true,
                    rich_refused: false,
                }
            })
            .collect();
        let queue = self.lane_mut(lane);
        queue.push_front(job);
        for part in parts.into_iter().rev() {
            queue.push_front(part);
        }
        None
    }

    /// Telegram refused a rich write of `message` (TASK-075): it is written
    /// as HTML from now on.
    fn refused_rich(&mut self, message: MessageKey) {
        if self.rich_refused.len() >= MAX_RICH_REFUSED {
            self.rich_refused.clear();
        }
        self.rich_refused.insert(message);
    }

    /// Drops the queued lines of `place`'s stream up to its next
    /// `restart` line, and every later one until such a line comes.
    fn break_stream(&mut self, place: Place) {
        self.broken.insert(place);
        let mut broken = true;
        self.message.retain(|job| match &job.op {
            Op::Stream { restart, .. } if job.op.place() == Some(place) => {
                broken &= !*restart;
                !broken
            }
            _ => true,
        });
        if !broken {
            self.broken.remove(&place);
        }
    }

    /// Joins the stream lines of `job`'s topic queued right after it into
    /// its text: always with a debounce, else when more messages wait than
    /// the bucket has tokens.
    fn merge_lines(&mut self, job: &mut Job, now: Instant) {
        if job.plain_retry {
            return;
        }
        let queue = job.op.queue();
        let Op::Stream {
            text,
            html,
            rich,
            merge: true,
            notify,
            into,
            ..
        } = &mut job.op
        else {
            return;
        };
        if into.is_some() {
            // Written into a message: a later line into the same message
            // carries this text and more.
            let mut index = 0;
            while index < self.message.len() {
                let queued = &self.message[index].op;
                if queued.queue() != queue {
                    index += 1;
                    continue;
                }
                let Op::Stream {
                    text: next,
                    html: next_html,
                    rich: next_rich,
                    merge: true,
                    notify: next_notify,
                    into: next_into,
                    ..
                } = queued
                else {
                    break;
                };
                if next_notify != notify || next_into != into {
                    break;
                }
                text.clone_from(next);
                html.clone_from(next_html);
                // Its rich form too: the old one would drop the new lines.
                rich.clone_from(next_rich);
                let Some(next) = self.message.remove(index) else {
                    break;
                };
                job.merged.push(next.reply);
                job.merged.extend(next.merged);
            }
            return;
        }
        self.bucket.refill(now);
        if self.debounce.is_zero() && (self.message.len() + 1) as f64 <= self.bucket.tokens {
            return;
        }
        let mut index = 0;
        while index < self.message.len() {
            let queued = &self.message[index].op;
            if queued.queue() != queue {
                index += 1;
                continue;
            }
            let Op::Stream {
                text: next,
                html: next_html,
                rich: next_rich,
                merge: true,
                notify: next_notify,
                into: None,
                ..
            } = queued
            else {
                break;
            };
            if next_notify != notify {
                break;
            }
            // Rich only when both are (TASK-075); else the message goes as
            // HTML.
            let joined_rich = match (
                single_markdown(rich.as_deref()),
                single_markdown(next_rich.as_deref()),
            ) {
                (Some(own), Some(next)) => Some(format!("{own}\n\n{next}")),
                _ => None,
            };
            if joined_rich.as_deref().is_some_and(|joined| {
                transcript::telegram_len(joined) > transcript::TELEGRAM_TEXT_LIMIT
            }) {
                break;
            }
            // One formatted line makes the whole message HTML.
            let joined_html = (html.is_some() || next_html.is_some()).then(|| {
                format!(
                    "{}\n{}",
                    html_or_escaped(text, html.as_deref()),
                    html_or_escaped(next, next_html.as_deref())
                )
            });
            let too_long =
                |text: &str| transcript::telegram_len(text) > transcript::TELEGRAM_TEXT_LIMIT;
            if transcript::telegram_len(text) + 1 + transcript::telegram_len(next)
                > transcript::TELEGRAM_TEXT_LIMIT
                || joined_html.as_deref().is_some_and(too_long)
            {
                break;
            }
            text.push('\n');
            text.push_str(next);
            *html = joined_html;
            *rich = joined_rich.map(|markdown| {
                Box::new(Rich {
                    markdown: Some(markdown),
                    before: Vec::new(),
                    file: None,
                })
            });
            let Some(next) = self.message.remove(index) else {
                break;
            };
            job.merged.push(next.reply);
            job.merged.extend(next.merged);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Debug, Clone)]
    struct Call {
        at: Duration,
        op: Op,
    }

    /// Records calls with their (paused-clock) time; answers 429 for the
    /// first `flood` calls and `refuse_code` for a message containing `refuse`.
    struct Fake {
        start: Instant,
        calls: Mutex<Vec<Call>>,
        flood: Mutex<VecDeque<Duration>>,
        delay: Duration,
        refuse: Option<&'static str>,
        refuse_code: i64,
    }

    impl Fake {
        fn new(flood: &[u64]) -> Arc<Self> {
            Self::with_delay(flood, Duration::ZERO)
        }

        fn with_delay(flood: &[u64], delay: Duration) -> Arc<Self> {
            Arc::new(Self {
                start: Instant::now(),
                calls: Mutex::new(Vec::new()),
                flood: Mutex::new(flood.iter().copied().map(Duration::from_secs).collect()),
                delay,
                refuse: None,
                refuse_code: 502,
            })
        }

        fn refusing(text: &'static str) -> Arc<Self> {
            Self::refusing_with(text, 502)
        }

        fn refusing_with(text: &'static str, code: i64) -> Arc<Self> {
            Arc::new(Self {
                start: Instant::now(),
                calls: Mutex::new(Vec::new()),
                flood: Mutex::new(VecDeque::new()),
                delay: Duration::ZERO,
                refuse: Some(text),
                refuse_code: code,
            })
        }

        fn calls(&self) -> Vec<Call> {
            self.calls.lock().map(|c| c.clone()).unwrap_or_default()
        }
    }

    impl Transport for Fake {
        async fn execute(&self, op: &Op) -> Delivery {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push(Call {
                    at: Instant::now() - self.start,
                    op: op.clone(),
                });
            }
            tokio::time::sleep(self.delay).await;
            let flood = self.flood.lock().ok().and_then(|mut f| f.pop_front());
            if let Some(wait) = flood {
                return Err(ApiError::RetryAfter(wait));
            }
            if let (Some(refuse), Op::Stream { text, .. }) = (self.refuse, op)
                && text.contains(refuse)
            {
                return Err(ApiError::Telegram {
                    code: self.refuse_code,
                    description: "refused".to_owned(),
                });
            }
            Ok(match op {
                Op::CreateTopic { .. } => Outcome::Topic(ForumTopic::default()),
                Op::Send { .. } | Op::SendDocument { .. } | Op::Stream { .. } => {
                    Outcome::Sent(Message::default())
                }
                _ => Outcome::Done,
            })
        }
    }

    /// Refuse exactly the first matching attempt. A chatless 429 is the
    /// wider-pause case, not evidence about the scope of a chat's 429.
    struct ChatFlood {
        start: Instant,
        refusal: Mutex<Option<(Option<Chat>, Duration)>>,
        refused: tokio::sync::Notify,
        calls: Mutex<Vec<(Option<Chat>, Duration)>>,
    }

    impl ChatFlood {
        fn new(flooded: Chat) -> Arc<Self> {
            Self::once(Some(flooded), Duration::from_secs(30))
        }

        fn once(target: Option<Chat>, wait: Duration) -> Arc<Self> {
            Arc::new(Self {
                start: Instant::now(),
                refusal: Mutex::new(Some((target, wait))),
                refused: tokio::sync::Notify::new(),
                calls: Mutex::new(Vec::new()),
            })
        }

        fn at(&self, chat: Option<Chat>) -> Vec<Duration> {
            let calls = self.calls.lock().unwrap();
            calls
                .iter()
                .filter(|(of, _)| *of == chat)
                .map(|(_, at)| *at)
                .collect()
        }
    }

    impl Transport for ChatFlood {
        async fn execute(&self, op: &Op) -> Delivery {
            let chat = op.chat();
            self.calls
                .lock()
                .unwrap()
                .push((chat, Instant::now() - self.start));
            let mut refusal = self.refusal.lock().unwrap();
            if let Some((_, wait)) = refusal.take_if(|(target, _)| *target == chat) {
                self.refused.notify_one();
                return Err(ApiError::RetryAfter(wait));
            }
            Ok(match op {
                Op::AnswerCallback { .. } => Outcome::Done,
                _ => Outcome::Sent(Message::default()),
            })
        }
    }

    fn send_in(chat: Chat, text: &str) -> Op {
        Op::Send {
            origin: None,
            chat,
            thread_id: Some(7),
            text: text.to_owned(),
            html: None,
            rich: None,
            reply_markup: None,
            permission: false,
            reply_to: None,
            notify: false,
        }
    }

    /// TASK-063: with a scheduler per chat, a 429 pauses only the chat that
    /// got it: the private chat's pause holds back neither the group nor a
    /// callback answer, and the group's pause not the private chat.
    #[tokio::test(start_paused = true)]
    async fn a_429_in_one_chat_holds_back_no_other_chat() {
        let private = Chat::Private(crate::hub::chat::PrivateChat::of_user(77));
        for (flooded, other) in [(private, Chat::GROUP), (Chat::GROUP, private)] {
            let fake = ChatFlood::new(flooded);
            let outbox = Outbox::per_chat(fake.clone(), Limits::default(), Limits::private());
            let first = outbox.submit(send_in(flooded, "a")).await;
            tokio::time::sleep(Duration::from_millis(10)).await;
            let second = outbox.submit(send_in(other, "b")).await;
            let pressed = outbox
                .submit(Op::AnswerCallback {
                    query_id: "q".to_owned(),
                    text: None,
                })
                .await;
            assert!(matches!(second.await, Ok(Ok(Outcome::Sent(_)))));
            assert!(matches!(pressed.await, Ok(Ok(Outcome::Done))));
            assert!(matches!(first.await, Ok(Ok(Outcome::Sent(_)))));
            let (flooded_at, other_at) = (fake.at(Some(flooded)), fake.at(Some(other)));
            assert!(other_at[0] < Duration::from_secs(1), "{other_at:?}");
            assert!(fake.at(None)[0] < Duration::from_secs(1));
            assert_eq!(flooded_at.len(), 2, "sent again after the pause");
            assert!(flooded_at[1] >= Duration::from_secs(30), "{flooded_at:?}");
        }
    }

    const LONG_PAUSE: Duration = Duration::from_secs(33_264);

    #[tokio::test(start_paused = true)]
    async fn cancellation_releases_a_full_window_but_not_its_telegram_pause() {
        let chat = private();
        let fake = ChatFlood::once(Some(chat), LONG_PAUSE);
        let outbox = Outbox::per_chat(fake.clone(), Limits::default(), Limits::private());
        let fence = Fence::default();
        let mut replies = Vec::new();
        for _ in 0..CHAT_WINDOW {
            let permit = outbox.try_reserve(Some(chat)).unwrap();
            replies.push(outbox.offer(
                permit,
                send_in(chat, "cancel"),
                Priority::Direct,
                None,
                Class::None,
                fence.clone(),
            ));
        }
        fake.refused.notified().await;
        assert!(outbox.try_reserve(Some(chat)).is_none());
        assert!(outbox.try_reserve(Some(Chat::GROUP)).is_some());
        fence.cancel();
        outbox.invalidate();
        for rx in replies {
            assert!(
                tokio::time::timeout(Duration::from_secs(1), rx)
                    .await
                    .unwrap()
                    .is_err()
            );
        }
        let Route::Chats(chats) = &outbox.route else {
            unreachable!()
        };
        assert!(chats.workers.lock().unwrap().live.is_empty());
        assert_eq!(outbox.capacity.used.lock().unwrap().total, 0);
        let first = outbox.submit(send_in(chat, "after")).await;
        let second = outbox.submit(send_in(chat, "next")).await;
        tokio::time::advance(LONG_PAUSE - Duration::from_secs(1)).await;
        assert_eq!(fake.at(Some(chat)), [Duration::ZERO]);
        assert!(first.await.unwrap().is_ok());
        assert!(second.await.unwrap().is_ok());
        let times = fake.at(Some(chat));
        assert_eq!(times.len(), 3);
        assert!(times[1] >= LONG_PAUSE);
        assert!(times[2] - times[1] >= GroupRate::DEFAULT.min_gap());
    }

    #[tokio::test(start_paused = true)]
    async fn aggregate_capacity_is_shared_even_before_workers_start() {
        let fake = ChatFlood::new(private());
        let outbox = Outbox::per_chat(fake, Limits::default(), Limits::private());
        let mut permits = Vec::new();
        for n in 0..QUEUE_CAPACITY {
            let chat = Chat::Private(crate::hub::chat::PrivateChat::of_user(
                1 + (n / CHAT_WINDOW) as i64,
            ));
            permits.push(outbox.try_reserve(Some(chat)).unwrap());
        }
        assert!(outbox.try_reserve(Some(Chat::GROUP)).is_none());
        permits.pop();
        assert!(outbox.try_reserve(Some(Chat::GROUP)).is_some());
        drop(permits);
        assert!(outbox.capacity.used.lock().unwrap().chats.is_empty());
    }

    /// TASK-127: drive UTC from the same paused clock as the attempt trace;
    /// time::advance does not advance SystemTime::now(). No disk state here.
    #[tokio::test(start_paused = true)]
    async fn long_chat_pause_leaves_other_physical_chats_ready() {
        use crate::hub::chat::PrivateChat;
        let chats = [
            Chat::Private(PrivateChat::of_user(7)),
            Chat::Private(PrivateChat::of_user(8)),
            Chat::GROUP,
        ];
        for blocked in chats {
            let fake = ChatFlood::once(Some(blocked), LONG_PAUSE);
            let epoch = std::time::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
            let utc = || epoch + fake.start.elapsed();
            let outbox = Outbox::per_chat(fake.clone(), Limits::default(), Limits::private());
            let mut pending = outbox.submit(send_in(blocked, "first")).await;
            tokio::time::timeout(Duration::from_secs(1), fake.refused.notified())
                .await
                .unwrap();
            assert_eq!(fake.at(Some(blocked)), [Duration::ZERO]);
            let deadline = utc() + LONG_PAUSE;
            let mut sibling = send_in(blocked, "other topic");
            if let Op::Send { thread_id, .. } = &mut sibling {
                *thread_id = Some(8);
            }
            let later = outbox.submit(sibling).await;
            for other in chats.into_iter().filter(|chat| *chat != blocked) {
                let sent = outbox.submit(send_in(other, "ready")).await;
                assert!(matches!(sent.await, Ok(Ok(Outcome::Sent(_)))));
                assert_eq!(fake.at(Some(other)), [Duration::ZERO]);
            }
            tokio::time::advance(Duration::from_secs(17_004)).await;
            assert_eq!(deadline.duration_since(utc()).unwrap().as_secs(), 16_260);
            assert!(matches!(
                pending.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            assert_eq!(fake.at(Some(blocked)), [Duration::ZERO]);
            for answer in [pending, later] {
                assert!(matches!(answer.await, Ok(Ok(Outcome::Sent(_)))));
            }
            let attempts = fake.at(Some(blocked));
            assert_eq!(attempts.len(), 3);
            assert!(attempts[1..].iter().all(|at| epoch + *at >= deadline));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn chatless_429_holds_the_callback_lane_until_expiry() {
        let fake = ChatFlood::once(None, LONG_PAUSE);
        let outbox = Outbox::per_chat(fake.clone(), Limits::default(), Limits::private());
        let answer = outbox
            .submit(Op::AnswerCallback {
                query_id: "q".into(),
                text: None,
            })
            .await;
        assert!(matches!(answer.await, Ok(Ok(Outcome::Done))));
        let attempts = fake.at(None);
        assert_eq!(attempts.len(), 2);
        assert!(attempts[1] - attempts[0] >= LONG_PAUSE);
    }

    /// TASK-063 on TASK-068: a 429 pauses and slows only its own chat. The
    /// other chat's requests go exactly when they go without any 429, and
    /// the chat that got it ends later than its pause alone explains (its
    /// rate halved).
    #[tokio::test(start_paused = true)]
    async fn a_429_slows_no_other_chat() {
        let private = Chat::Private(crate::hub::chat::PrivateChat::of_user(77));
        let nobody = Chat::Private(crate::hub::chat::PrivateChat::of_user(1));
        let run = |flooded: Chat| async move {
            let fake = ChatFlood::new(flooded);
            let outbox = Outbox::per_chat(fake.clone(), Limits::default(), Limits::private());
            let mut answers = Vec::new();
            for n in 0..12i64 {
                for chat in [private, Chat::GROUP] {
                    answers.push(outbox.submit(send_in(chat, &format!("s{n}"))).await);
                    let edit = Op::Edit {
                        chat,
                        message_id: n,
                        text: "e".to_owned(),
                        reply_markup: None,
                        background: false,
                    };
                    answers.push(outbox.submit(edit).await);
                }
            }
            for answer in answers {
                assert!(matches!(answer.await, Ok(Ok(_))));
            }
            fake
        };
        let calm = run(nobody).await;
        for (flooded, other) in [(private, Chat::GROUP), (Chat::GROUP, private)] {
            let fake = run(flooded).await;
            assert_eq!(
                fake.at(Some(other)),
                calm.at(Some(other)),
                "{other:?} goes as if nothing happened"
            );
            let (got, alone) = (fake.at(Some(flooded)), calm.at(Some(flooded)));
            assert_eq!(got.len(), alone.len() + 1, "the refused request again");
            let (last, calm_last) = (got[got.len() - 1], alone[alone.len() - 1]);
            assert!(
                last > calm_last + Duration::from_secs(30),
                "{flooded:?} slower after its pause: {last:?} vs {calm_last:?}"
            );
        }
    }

    /// TASK-063: a status message cancelled while it waits never goes and
    /// takes no token: the next message goes when it would have gone.
    #[tokio::test(start_paused = true)]
    async fn a_cancelled_status_message_never_goes() {
        async fn run(cancel: bool) -> Vec<(String, Duration)> {
            let fake = Fake::new(&[]);
            let (scheduler, outbox) = Scheduler::new(fake.clone(), Limits::default());
            let handle = tokio::spawn(scheduler.run());
            let mut answers = Vec::new();
            for i in 0..5 {
                answers.push(outbox.submit(send(1, &format!("b{i}"))).await);
            }
            let status = LiveText::new("status".to_owned(), serde_json::json!({}));
            let old = outbox.submit_status(send(2, "old"), status.clone()).await;
            // Same topic: the direct send depends on the earlier status.
            let next = outbox.submit(send(2, "next")).await;
            if cancel {
                status.cancel();
            }
            let old = old.await;
            assert!(matches!(next.await, Ok(Ok(Outcome::Sent(_)))));
            for answer in answers {
                assert!(matches!(answer.await, Ok(Ok(Outcome::Sent(_)))));
            }
            if cancel {
                assert!(matches!(old, Ok(Ok(Outcome::Superseded))));
                assert!(!status.went());
            }
            handle.abort();
            fake.calls()
                .into_iter()
                .map(|call| (text_of(&call.op).to_owned(), call.at))
                .collect()
        }
        let calm = run(false).await;
        let cancelled = run(true).await;
        let at = |calls: &[(String, Duration)], text: &str| {
            calls.iter().find(|(t, _)| t == text).map(|(_, at)| *at)
        };
        assert_eq!(at(&cancelled, "status"), None, "{cancelled:?}");
        assert_eq!(at(&cancelled, "next"), at(&calm, "status"), "{calm:?}");
    }

    /// Independent private chats can start together, but topics in one
    /// private chat share the same gap from the very first attempt.
    #[tokio::test(start_paused = true)]
    async fn a_private_chat_has_its_own_message_budget() {
        let private = Chat::Private(crate::hub::chat::PrivateChat::of_user(77));
        let other = Chat::Private(crate::hub::chat::PrivateChat::of_user(2));
        let fake = ChatFlood::new(Chat::Private(crate::hub::chat::PrivateChat::of_user(1)));
        let outbox = Outbox::per_chat(
            fake.clone(),
            Limits::for_group(GroupRate::new(1).unwrap()),
            Limits::private(),
        );
        let mut answers = Vec::new();
        for n in 0..10 {
            for chat in [private, other, Chat::GROUP] {
                answers.push(outbox.submit(in_chat(chat, send(n % 3, "text"))).await);
            }
        }
        for answer in answers {
            assert!(matches!(answer.await, Ok(Ok(Outcome::Sent(_)))));
        }
        let times = fake.at(Some(private));
        assert_eq!(times.len(), 10);
        assert_eq!(times[0], Duration::ZERO);
        assert_eq!(times, fake.at(Some(other)));
        let gap = Duration::from_nanos(3_333_333_334);
        assert!(
            times
                .windows(2)
                .all(|p| (gap..=gap + ms(2)).contains(&(p[1] - p[0]))),
            "{times:?}"
        );
        assert_eq!(fake.at(Some(Chat::GROUP))[9], Duration::from_secs(540));
    }

    #[tokio::test(start_paused = true)]
    async fn private_status_retry_is_live_until_accepted_and_reenters_selection() {
        let fake = Fake::with_delay(&[10], ms(500));
        let (scheduler, outbox) = Scheduler::new(fake.clone(), Limits::private());
        let (op, live) = status(1, "old");
        let posted = outbox
            .submit_status(in_chat(private(), op), live.clone())
            .await;
        let task = tokio::spawn(scheduler.run());
        tokio::time::sleep(ms(750)).await;
        assert_eq!(texts(&fake), ["old"]);
        assert!(!live.went(), "429 is not a successful post");
        let direct = outbox.submit(in_chat(private(), send(2, "reply"))).await;
        live.set("latest".into(), serde_json::json!({"inline_keyboard": []}));
        direct.await.unwrap().unwrap();
        assert!(!live.went());
        tokio::time::sleep(ms(6300)).await;
        assert_eq!(texts(&fake), ["old", "reply", "latest"]);
        live.set("after".into(), serde_json::json!({}));
        posted.await.unwrap().unwrap();
        assert!(live.went());
        assert_eq!(live.shown().0, "latest");
        let calls = fake.calls();
        assert!(calls[1].at >= ms(10500));
        assert!(calls[2].at - calls[1].at > Duration::from_secs(6));
        drop(outbox);
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn private_minute_counts_every_attempt_including_retry_across_topics() {
        for rate in [1u8, 12, 18, 19] {
            let gap = Duration::from_nanos(60_000_000_000u64.div_ceil(u64::from(rate)));
            let limits = Limits::for_private(GroupRate::new(rate).unwrap());
            let aggregate = limits.group.unwrap();
            assert_eq!(aggregate.capacity, 1);
            assert_eq!((aggregate.refill_every, aggregate.min_gap), (gap, gap));
            let fake = Fake::new(&[1]);
            let (scheduler, outbox) = Scheduler::new(fake.clone(), limits);
            let task = tokio::spawn(scheduler.run());
            outbox
                .submit(in_chat(private(), send(1, "retry")))
                .await
                .await
                .unwrap()
                .unwrap();
            tokio::time::sleep(Duration::from_secs(900)).await;
            let resumed = fake.start.elapsed();
            let (_, cancelled) = status(1, "cancelled");
            cancelled.cancel();
            let skip = outbox
                .submit_status(in_chat(private(), send(1, "cancelled")), cancelled)
                .await;
            let mut replies = Vec::new();
            for i in 0..10 {
                for op in [
                    in_chat(private(), send(i % 3, "answer")),
                    in_chat(private(), edit(i, "edit")),
                    Op::React {
                        chat: private(),
                        message_id: i,
                        emoji: "👀".into(),
                    },
                    Op::Delete {
                        chat: private(),
                        message_id: 100 + i,
                    },
                ] {
                    replies.push(outbox.submit(op).await);
                }
            }
            drop(outbox);
            task.await.unwrap();
            assert!(matches!(skip.await, Ok(Ok(Outcome::Superseded))));
            for reply in replies {
                reply.await.unwrap().unwrap();
            }
            let calls = fake.calls();
            assert_eq!(calls.len(), 42);
            assert_eq!(calls[0].at, Duration::ZERO);
            assert_eq!(text_of(&calls[1].op), "retry");
            assert_eq!(calls[2].at, resumed, "no charge for cancellation");
            for pair in calls.windows(2) {
                assert!(pair[1].at - pair[0].at >= gap, "{rate}: {pair:?}");
            }
            for window in calls.windows(usize::from(rate) + 1) {
                assert!(window.last().unwrap().at - window[0].at >= Duration::from_secs(60));
            }
            if rate == 12 {
                assert_eq!(calls[14].at - calls[2].at, Duration::from_secs(60));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stall_direct_traffic_cannot_starve_a_tool_and_the_answer_behind_it() {
        let fake = Fake::new(&[]);
        let (scheduler, outbox) = Scheduler::new(fake.clone(), Limits::private());
        let tool = in_chat(private(), line(1, "tool"));
        drop(outbox.submit_as(tool, Priority::Background, None).await);
        drop(outbox.submit(in_chat(private(), send(1, "answer"))).await);
        for _ in 0..180 {
            drop(outbox.submit(in_chat(private(), send(2, "traffic"))).await);
        }
        drop(outbox);
        scheduler.run().await;
        let calls = fake.calls();
        let times = calls
            .iter()
            .filter(|c| c.op.place() == Some(Place::topic(private(), 1)))
            .map(|c| c.at)
            .collect::<Vec<_>>();
        assert_eq!(sent_texts(&fake, 1), ["tool", "answer"]);
        assert!(times[1] < Duration::from_secs(120), "{times:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn explicit_priority_preserves_dependencies_and_decisions() {
        use Priority::*;
        let fake = Fake::new(&[]);
        let (scheduler, outbox) = Scheduler::new(fake.clone(), Limits::private());
        let mut replies = Vec::new();
        for (priority, op) in [
            (Background, send(1, "mirror")),
            (Background, edit(21, "refresh")),
            (Direct, send(2, "reply")),
            (Direct, send(1, "after mirror")),
            (Direct, edit(22, "button")),
            (Prompt, edit(23, "remove keys")),
            // No sound or permission flag: the producer supplied the role.
            (Prompt, send(3, "ask")),
            (Prompt, edit(23, "decision")),
        ] {
            replies.push(
                outbox
                    .submit_as(in_chat(private(), op), priority, None)
                    .await,
            );
        }
        drop(outbox);
        scheduler.run().await;
        for reply in replies {
            assert!(matches!(
                reply.await,
                Ok(Ok(Outcome::Done | Outcome::Sent(_)))
            ));
        }
        let attempted = texts(&fake);
        assert_eq!(&attempted[..3], ["ask", "remove keys", "decision"]);
        let index = |text| attempted.iter().position(|v| v == text).unwrap();
        for interactive in ["reply", "button"] {
            for background in ["mirror", "refresh"] {
                assert!(index(interactive) < index(background), "{attempted:?}");
            }
        }
        assert!(index("mirror") < index("after mirror"));
    }

    /// TASK-069: every group has its own scheduler: a 429 of group A holds
    /// back neither group B nor a private chat.
    #[tokio::test(start_paused = true)]
    async fn a_429_in_one_group_holds_back_no_other_group() {
        use crate::hub::chat::{GroupChat, PrivateChat};
        let (a, b) = (
            Chat::Group(GroupChat::of(-1001)),
            Chat::Group(GroupChat::of(-1002)),
        );
        let private = Chat::Private(PrivateChat::of_user(77));
        let fake = ChatFlood::new(a);
        let outbox = Outbox::per_chat(fake.clone(), Limits::default(), Limits::private());
        let first = outbox.submit(send_in(a, "a")).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        let others = [
            outbox.submit(send_in(b, "b")).await,
            outbox.submit(send_in(private, "p")).await,
        ];
        for other in others {
            assert!(matches!(other.await, Ok(Ok(Outcome::Sent(_)))));
        }
        assert!(matches!(first.await, Ok(Ok(Outcome::Sent(_)))));
        assert!(fake.at(Some(b))[0] < Duration::from_secs(1));
        assert!(fake.at(Some(private))[0] < Duration::from_secs(1));
        let flooded = fake.at(Some(a));
        assert_eq!(flooded.len(), 2, "sent again after the pause");
        assert!(flooded[1] >= Duration::from_secs(30), "{flooded:?}");
    }

    /// TASK-069: each group has its own message budget: 25 messages into
    /// each of two groups, at most 20 of each in the first minute, more
    /// than 20 of both together.
    #[tokio::test(start_paused = true)]
    async fn each_group_has_its_own_message_budget() {
        use crate::hub::chat::{GroupChat, PrivateChat};
        let (a, b) = (
            Chat::Group(GroupChat::of(-1001)),
            Chat::Group(GroupChat::of(-1002)),
        );
        let fake = ChatFlood::new(Chat::Private(PrivateChat::of_user(1)));
        let outbox = Outbox::per_chat(fake.clone(), Limits::default(), Limits::private());
        let mut answers = Vec::new();
        for n in 0..25 {
            answers.push(outbox.submit(send_in(a, &format!("a{n}"))).await);
            answers.push(outbox.submit(send_in(b, &format!("b{n}"))).await);
        }
        for answer in answers {
            assert!(matches!(answer.await, Ok(Ok(Outcome::Sent(_)))));
        }
        let minute = Duration::from_secs(60);
        let in_minute = |chat| {
            fake.at(Some(chat))
                .iter()
                .filter(|at| **at < minute)
                .count()
        };
        let (in_a, in_b) = (in_minute(a), in_minute(b));
        assert!(in_a <= 20 && in_b <= 20, "{in_a} {in_b}");
        assert!(in_a + in_b > 20, "{in_a} {in_b}");
    }

    fn send(thread: i64, text: &str) -> Op {
        Op::Send {
            origin: None,
            chat: Chat::GROUP,
            thread_id: Some(thread),
            text: text.to_owned(),
            html: None,
            rich: None,
            reply_markup: None,
            permission: false,
            reply_to: None,
            notify: false,
        }
    }

    fn edit(message_id: i64, text: &str) -> Op {
        Op::Edit {
            chat: Chat::GROUP,
            message_id,
            text: text.to_owned(),
            reply_markup: None,
            background: false,
        }
    }

    /// A periodic status refresh.
    fn refresh(message_id: i64, text: &str) -> Op {
        Op::Edit {
            chat: Chat::GROUP,
            message_id,
            text: text.to_owned(),
            reply_markup: None,
            background: true,
        }
    }

    fn text_of(op: &Op) -> &str {
        match op {
            Op::Send { text, .. } | Op::Edit { text, .. } => text,
            Op::CreateTopic { name, .. } => name,
            Op::SendDocument { document, .. } => &document.file_name,
            _ => "",
        }
    }

    /// Enqueues everything first, then runs the scheduler to completion with
    /// the message bucket only (no debounce, edits unmetered).
    async fn run(fake: &Arc<Fake>, ops: Vec<Op>) -> Vec<Delivery> {
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        let mut receivers = Vec::new();
        for op in ops {
            receivers.push(outbox.submit(op).await);
        }
        drop(outbox);
        scheduler.run().await;
        let mut results = Vec::new();
        for receiver in receivers {
            if let Ok(result) = receiver.await {
                results.push(result);
            }
        }
        results
    }

    #[test]
    fn default_bucket_fits_twenty_per_minute() {
        let config = BucketConfig::default();
        let refills = Duration::from_secs(60).as_secs_f64() / config.refill_every.as_secs_f64();
        assert!(f64::from(config.capacity) + refills <= 20.0);
        assert!(config.min_gap >= Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn group_limit_and_topic_order_hold() {
        let fake = Fake::new(&[]);
        let ops = (0..60)
            .map(|i| send(i % 3, &format!("{}:{}", i % 3, i / 3)))
            .collect();
        let results = run(&fake, ops).await;
        assert_eq!(results.len(), 60);
        assert!(results.iter().all(|r| matches!(r, Ok(Outcome::Sent(_)))));

        let calls = fake.calls();
        assert_eq!(calls.len(), 60);
        for (i, call) in calls.iter().enumerate() {
            let in_window = calls[i..]
                .iter()
                .take_while(|later| later.at < call.at + Duration::from_secs(60))
                .count();
            assert!(
                in_window <= 20,
                "{in_window} sends in the minute after {:?}",
                call.at
            );
        }
        for pair in calls.windows(2) {
            assert!(pair[1].at - pair[0].at >= Duration::from_secs(1));
        }
        for thread in 0..3 {
            let seq: Vec<u32> = calls
                .iter()
                .filter_map(|c| text_of(&c.op).split_once(':'))
                .filter(|(t, _)| *t == thread.to_string())
                .filter_map(|(_, n)| n.parse().ok())
                .collect();
            assert_eq!(seq, (0..20).collect::<Vec<_>>(), "thread {thread}");
        }
        // Not slower than needed: 5 burst + 55 refills of 4 s.
        assert!(calls[59].at <= Duration::from_secs(4 * 55 + 5));
    }

    #[tokio::test(start_paused = true)]
    async fn permission_prompt_jumps_the_queue() {
        let fake = Fake::new(&[]);
        let mut ops: Vec<Op> = (0..10).map(|i| send(1, &format!("m{i}"))).collect();
        ops.push(Op::Send {
            origin: None,
            chat: Chat::GROUP,
            thread_id: Some(2),
            text: "permission".to_owned(),
            html: None,
            rich: None,
            reply_markup: None,
            permission: true,
            reply_to: None,
            notify: true,
        });
        run(&fake, ops).await;
        let calls = fake.calls();
        assert_eq!(text_of(&calls[0].op), "permission");
        assert_eq!(text_of(&calls[1].op), "m0");
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_edits_of_one_message_coalesce() {
        let fake = Fake::new(&[]);
        let results = run(
            &fake,
            vec![edit(7, "a"), edit(8, "x"), edit(7, "b"), edit(7, "c")],
        )
        .await;
        let calls = fake.calls();
        let sent: Vec<&str> = calls.iter().map(|c| text_of(&c.op)).collect();
        assert_eq!(sent, ["c", "x"]);
        assert!(matches!(results[0], Ok(Outcome::Superseded)));
        assert!(matches!(results[1], Ok(Outcome::Done)));
        assert!(matches!(results[2], Ok(Outcome::Superseded)));
        assert!(matches!(results[3], Ok(Outcome::Done)));
    }

    #[tokio::test(start_paused = true)]
    async fn sustained_edits_do_not_starve_a_ready_message() {
        let fake = Fake::with_delay(&[], Duration::from_millis(200));
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        let _first_edit = outbox.submit(edit(1, "e0")).await;
        let message = outbox.submit(send(1, "message")).await;

        let producer_outbox = outbox.clone();
        let producer = tokio::spawn(async move {
            for id in 2..=601 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                drop(producer_outbox.submit(edit(id, "flowing")).await);
            }
        });
        drop(outbox);
        let scheduler = tokio::spawn(scheduler.run());

        let delivery = tokio::time::timeout(Duration::from_secs(3), message)
            .await
            .expect("a ready message must be served within a few seconds")
            .expect("scheduler must still be running");
        assert!(matches!(delivery, Ok(Outcome::Sent(_))));
        assert!(
            producer.await.is_ok(),
            "edits should flow for the full 60 s"
        );

        let message_at = fake
            .calls()
            .into_iter()
            .find(|call| text_of(&call.op) == "message")
            .map(|call| call.at);
        assert!(message_at.is_some_and(|at| at <= Duration::from_secs(3)));
        scheduler.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn topic_mutations_and_edits_do_not_spend_message_tokens() {
        let fake = Fake::new(&[]);
        let mut ops: Vec<Op> = (0..6).map(|i| send(1, &format!("m{i}"))).collect();
        for i in 0..10 {
            ops.push(Op::CreateTopic {
                chat: Chat::GROUP,
                name: format!("t{i}"),
                icon_custom_emoji_id: None,
            });
            ops.push(Op::EditTopic {
                chat: Chat::GROUP,
                thread_id: i,
                name: None,
                icon_custom_emoji_id: Some("5".to_owned()),
            });
            ops.push(Op::Delete {
                chat: Chat::GROUP,
                message_id: i,
            });
            ops.push(edit(100 + i, "e"));
        }
        run(&fake, ops).await;
        let calls = fake.calls();
        let unmetered: Vec<&Call> = calls.iter().filter(|c| !c.op.metered()).collect();
        let sends: Vec<&Call> = calls.iter().filter(|c| c.op.metered()).collect();
        assert_eq!(unmetered.len(), 40);
        // Unmetered ops never wait for the bucket or the 1 s gap.
        assert!(unmetered.iter().all(|c| c.at == Duration::ZERO));
        // The full burst of 5 is still available to messages afterwards.
        let burst: Vec<Duration> = sends.iter().map(|c| c.at).take(5).collect();
        assert_eq!(burst, (0..5).map(Duration::from_secs).collect::<Vec<_>>());
    }

    #[tokio::test(start_paused = true)]
    async fn retry_after_pauses_everything_and_retries_once() {
        let fake = Fake::new(&[7]);
        let ops = vec![
            send(1, "first"),
            send(1, "second"),
            Op::CreateTopic {
                chat: Chat::GROUP,
                name: "topic".to_owned(),
                icon_custom_emoji_id: None,
            },
        ];
        let results = run(&fake, ops).await;
        assert!(results.iter().all(Result::is_ok));
        let calls = fake.calls();
        let order: Vec<(&str, Duration)> = calls.iter().map(|c| (text_of(&c.op), c.at)).collect();
        // The topic op goes first (unmetered lane before messages) and eats the 429.
        assert_eq!(
            order,
            [
                ("topic", Duration::ZERO),
                ("topic", Duration::from_secs(7)),
                ("first", Duration::from_secs(7)),
                ("second", Duration::from_secs(8)),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_429_is_one_attempt_per_retry_after() {
        let fake = Fake::new(&[3, 3, 3]);
        let results = run(&fake, vec![send(1, "only"), send(2, "next")]).await;
        assert!(results.iter().all(Result::is_ok));
        let times: Vec<Duration> = fake.calls().iter().map(|c| c.at).collect();
        assert_eq!(
            times,
            [0, 3, 6, 9, 10].map(Duration::from_secs).to_vec(),
            "exactly one attempt per retry_after, no storm"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn zero_retry_after_still_pauses_for_one_second() {
        let fake = Fake::new(&[0]);
        let results = run(&fake, vec![edit(1, "edit")]).await;
        assert!(results.iter().all(Result::is_ok));
        let times: Vec<Duration> = fake.calls().iter().map(|call| call.at).collect();
        assert_eq!(times, [Duration::ZERO, Duration::from_secs(1)]);
    }

    fn permission(thread: i64, text: &str) -> Op {
        Op::Send {
            origin: None,
            chat: Chat::GROUP,
            thread_id: Some(thread),
            text: text.to_owned(),
            html: None,
            rich: None,
            reply_markup: None,
            permission: true,
            reply_to: None,
            notify: true,
        }
    }

    fn texts(fake: &Fake) -> Vec<String> {
        fake.calls()
            .iter()
            .map(|c| text_of(&c.op).to_owned())
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn permission_never_overtakes_its_own_topic() {
        let fake = Fake::new(&[]);
        let document = Op::SendDocument {
            origin: None,
            chat: Chat::GROUP,
            thread_id: Some(7),
            document: Document {
                file_name: "doc".to_owned(),
                bytes: Vec::new().into(),
                caption: None,
            },
            notify: false,
        };
        run(
            &fake,
            vec![send(7, "ordinary"), document, permission(7, "prompt")],
        )
        .await;
        assert_eq!(texts(&fake), ["ordinary", "doc", "prompt"]);
    }

    #[tokio::test(start_paused = true)]
    async fn permission_overtakes_other_topics_only() {
        let fake = Fake::new(&[]);
        let ops = vec![
            send(1, "m0"),
            send(2, "x"),
            permission(2, "p2"),
            send(1, "m1"),
            send(1, "m2"),
            permission(3, "p3"),
        ];
        run(&fake, ops).await;
        // p3 has nothing older in topic 3; p2 waits for x, then jumps m1 and m2.
        assert_eq!(texts(&fake), ["p3", "m0", "x", "p2", "m1", "m2"]);
    }

    #[tokio::test(start_paused = true)]
    async fn mixed_chain_in_one_topic_keeps_enqueue_order() {
        let fake = Fake::new(&[]);
        let ops = vec![
            permission(5, "p1"),
            send(5, "o"),
            permission(5, "p2"),
            send(6, "z"),
        ];
        run(&fake, ops).await;
        assert_eq!(texts(&fake), ["p1", "o", "p2", "z"]);
    }

    #[tokio::test(start_paused = true)]
    async fn retried_permission_keeps_topic_order() {
        let fake = Fake::new(&[3]);
        let ops = vec![send(1, "m0"), permission(2, "p"), send(2, "after")];
        let results = run(&fake, ops).await;
        assert!(results.iter().all(Result::is_ok));
        let order: Vec<(String, Duration)> = fake
            .calls()
            .iter()
            .map(|c| (text_of(&c.op).to_owned(), c.at))
            .collect();
        let expected = [("p", 0), ("p", 3), ("m0", 4), ("after", 5)]
            .map(|(text, at)| (text.to_owned(), Duration::from_secs(at)));
        assert_eq!(order, expected);
    }

    /// A new status message of `thread` (TASK-062), as the slots actor
    /// hands it over.
    fn status(thread: i64, text: &str) -> (Op, LiveText) {
        let keyboard = serde_json::json!({"inline_keyboard": []});
        let mut op = send(thread, text);
        if let Op::Send { reply_markup, .. } = &mut op {
            *reply_markup = Some(keyboard.clone());
        }
        (op, LiveText::new(text.to_owned(), keyboard))
    }

    /// TASK-062: a status message never holds a permission prompt of its
    /// topic back; another topic's status survives, behind direct sends.
    #[tokio::test(start_paused = true)]
    async fn a_permission_prompt_supersedes_the_queued_status_message_of_its_topic() {
        let fake = Fake::new(&[]);
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        let m0 = outbox.submit(send(1, "m0")).await;
        let (op, text) = status(2, "s2");
        let s2 = outbox.submit_status(op, text).await;
        let (op, text) = status(3, "s3");
        let s3 = outbox.submit_status(op, text).await;
        let m1 = outbox.submit(send(1, "m1")).await;
        let p2 = outbox.submit(permission(2, "p2")).await;
        drop(outbox);
        scheduler.run().await;
        assert!(matches!(s2.await, Ok(Ok(Outcome::Superseded))));
        for sent in [m0, s3, m1, p2] {
            assert!(matches!(sent.await, Ok(Ok(Outcome::Sent(_)))));
        }
        assert_eq!(texts(&fake), ["p2", "m0", "m1", "s3"]);
    }

    /// TASK-062: a status message goes with the text it holds when it goes,
    /// not the one it was queued with, and tells what went.
    #[tokio::test(start_paused = true)]
    async fn a_status_message_goes_with_the_text_of_when_it_goes() {
        let fake = Fake::new(&[]);
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        let (op, text) = status(2, "❓ Ждёт разрешения");
        let sent = outbox.submit_status(op, text.clone()).await;
        let keyboard = serde_json::json!({"inline_keyboard": [[{"text": "⏹"}]]});
        text.set("💤 Ждёт вас".to_owned(), keyboard.clone());
        drop(outbox);
        scheduler.run().await;
        assert!(matches!(sent.await, Ok(Ok(Outcome::Sent(_)))));
        let calls = fake.calls();
        assert!(
            matches!(
                &calls[0].op,
                Op::Send { text, reply_markup: Some(markup), .. }
                    if text == "💤 Ждёт вас" && *markup == keyboard
            ),
            "{calls:?}"
        );
        text.set("later".to_owned(), serde_json::json!({}));
        assert_eq!(text.shown(), ("💤 Ждёт вас".to_owned(), keyboard));
    }

    #[tokio::test(start_paused = true)]
    async fn an_unsent_status_crosses_a_flood_pause_once_with_its_latest_buttons() {
        let fake = Fake::new(&[30]);
        let (scheduler, outbox) = Scheduler::new(fake.clone(), Limits::default());
        let answer = outbox.submit(send(1, "answer")).await;
        let running = tokio::spawn(scheduler.run());
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(texts(&fake), ["answer"]);
        let (op, live) = status(2, "initial");
        let status = outbox.submit_status(op, live.clone()).await;
        let file = outbox
            .submit(Op::SendDocument {
                origin: None,
                chat: Chat::GROUP,
                thread_id: Some(1),
                notify: false,
                document: Document {
                    file_name: "file.txt".into(),
                    bytes: vec![1].into(),
                    caption: None,
                },
            })
            .await;
        let line = outbox.submit(stream_op(1, "line", false)).await;
        let prompt = outbox.submit(permission(3, "prompt")).await;
        for label in ["middle", "latest"] {
            live.set(
                label.into(),
                serde_json::json!({"inline_keyboard":[[{"text":label}]]}),
            );
            tokio::time::sleep(Duration::from_secs(14)).await;
        }
        assert_eq!(
            texts(&fake),
            ["answer"],
            "nothing else attempted during retry_after"
        );
        drop(outbox);
        running.await.unwrap();
        for ack in [answer, status, file, line, prompt] {
            assert!(matches!(ack.await, Ok(Ok(Outcome::Sent(_)))));
        }
        let calls = fake.calls();
        assert_eq!(calls.len(), 6);
        assert!(calls[1..].iter().all(|c| c.at >= Duration::from_secs(30)));
        assert_eq!(
            calls.iter().filter(|c| text_of(&c.op) == "answer").count(),
            2
        );
        assert!(calls.iter().any(|c| matches!(&c.op, Op::Send {thread_id: Some(2), text, reply_markup: Some(keys), ..} if text == "latest" && keys["inline_keyboard"][0][0]["text"] == "latest")));
        assert!(calls.iter().any(|c| text_of(&c.op) == "file.txt"));
        assert!(
            calls
                .iter()
                .any(|c| matches!(&c.op, Op::Stream {text, ..} if text == "line"))
        );
        assert!(
            calls.iter().any(
                |c| matches!(&c.op, Op::Send {permission: true, text, ..} if text == "prompt")
            )
        );
    }

    /// TASK-062: a status message that got a 429 does not go again ahead of
    /// a prompt of its topic that came while it was out.
    #[tokio::test(start_paused = true)]
    async fn a_status_message_refused_by_flood_control_yields_to_a_prompt_that_came_meanwhile() {
        let fake = Fake::with_delay(&[1], Duration::from_secs(1));
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        let running = tokio::spawn(scheduler.run());
        let (op, text) = status(2, "s2");
        let s2 = outbox.submit_status(op, text).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let p2 = outbox.submit(permission(2, "p2")).await;
        drop(outbox);
        running.await.unwrap();
        assert!(matches!(s2.await, Ok(Ok(Outcome::Superseded))));
        assert!(matches!(p2.await, Ok(Ok(Outcome::Sent(_)))));
        assert_eq!(texts(&fake), ["s2", "p2"]);
    }

    /// TASK-062 code review: a status refresh goes with the text it holds
    /// when it goes; one that replaces it in the queue brings its own text.
    #[tokio::test(start_paused = true)]
    async fn a_status_refresh_goes_with_the_text_of_when_it_goes() {
        let keyboard = serde_json::json!({"inline_keyboard": []});
        let live = |text: &str| LiveText::new(text.to_owned(), keyboard.clone());
        let fake = Fake::new(&[]);
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        // Message 7: its text changes while it waits.
        let first = live("❓ Ждёт разрешения");
        let r7 = outbox
            .submit_status(refresh(7, "❓ Ждёт разрешения"), first.clone())
            .await;
        first.set("💤 Ждёт вас".to_owned(), keyboard.clone());
        // Message 8: a newer status edit replaces the queued one. Message 9:
        // an edit without a live text (an old status message emptied) does.
        let old = live("❓ old");
        let _r8 = outbox
            .submit_status(refresh(8, "❓ old"), old.clone())
            .await;
        let newer = live("⏹ newer");
        let _r8b = outbox
            .submit_status(edit(8, "⏹ newer"), newer.clone())
            .await;
        old.set("❓ stale".to_owned(), keyboard.clone());
        newer.set("⚙️ newest".to_owned(), keyboard.clone());
        let r9 = outbox
            .submit_status(refresh(9, "❓ s9"), live("❓ s9"))
            .await;
        let _r9b = outbox.submit(edit(9, "emptied")).await;
        drop(outbox);
        scheduler.run().await;
        assert!(matches!(r7.await, Ok(Ok(Outcome::Done))));
        assert!(matches!(r9.await, Ok(Ok(Outcome::Superseded))));
        let calls = fake.calls();
        let mut sent: Vec<(i64, &str)> = calls
            .iter()
            .filter_map(|call| match &call.op {
                Op::Edit { message_id, .. } => Some((*message_id, text_of(&call.op))),
                _ => None,
            })
            .collect();
        sent.sort_unstable();
        assert_eq!(sent, [(7, "💤 Ждёт вас"), (8, "⚙️ newest"), (9, "emptied")]);
        assert_eq!(first.shown(), ("💤 Ждёт вас".to_owned(), keyboard));
    }

    #[tokio::test(start_paused = true)]
    async fn failed_attempts_spend_tokens() {
        // Five 429s of 1 s, then 25 more sends: every attempt, failed or not,
        // counts against 20 per minute.
        let fake = Fake::new(&[1; 5]);
        let ops = (0..26).map(|i| send(i % 2, &format!("m{i}"))).collect();
        let results = run(&fake, ops).await;
        assert_eq!(results.len(), 26);
        let calls = fake.calls();
        assert_eq!(calls.len(), 31);
        for (i, call) in calls.iter().enumerate() {
            let in_window = calls[i..]
                .iter()
                .take_while(|later| later.at < call.at + Duration::from_secs(60))
                .count();
            assert!(
                in_window <= 20,
                "{in_window} attempts in the minute after {:?}",
                call.at
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stops_after_outbox_is_dropped_and_queue_drained() {
        let fake = Fake::new(&[]);
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        let handle = tokio::spawn(scheduler.run());
        let receiver = outbox.submit(send(1, "x")).await;
        drop(outbox);
        assert!(matches!(receiver.await, Ok(Ok(Outcome::Sent(_)))));
        assert!(handle.await.is_ok());
    }

    fn line(thread: i64, text: &str) -> Op {
        Op::Stream {
            origin: None,
            chat: Chat::GROUP,
            thread_id: thread,
            text: text.to_owned(),
            html: None,
            rich: None,
            merge: true,
            restart: false,
            notify: false,
            into: None,
        }
    }

    fn sent_texts(fake: &Fake, thread: i64) -> Vec<String> {
        fake.calls()
            .iter()
            .filter_map(|call| match &call.op {
                Op::Stream {
                    thread_id, text, ..
                } if *thread_id == thread => Some(text.clone()),
                Op::Send {
                    thread_id: Some(t),
                    text,
                    ..
                } if *t == thread => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn stream_lines_go_one_per_message_while_the_budget_has_room() {
        let fake = Fake::new(&[]);
        let ops = vec![line(1, "a ✓"), line(1, "b ✓"), line(1, "c ✓")];
        let results = run(&fake, ops).await;
        assert!(results.iter().all(|r| matches!(r, Ok(Outcome::Sent(_)))));
        assert_eq!(sent_texts(&fake, 1), ["a ✓", "b ✓", "c ✓"]);
    }

    #[tokio::test(start_paused = true)]
    async fn stream_lines_held_back_by_the_limit_merge_in_order_without_loss() {
        let fake = Fake::new(&[]);
        let mut ops: Vec<Op> = (0..20).map(|i| line(1, &format!("t1-{i}"))).collect();
        ops.push(send(1, "answer"));
        ops.extend((20..30).map(|i| line(1, &format!("t1-{i}"))));
        ops.extend((0..5).map(|i| line(2, &format!("t2-{i}"))));
        let count = ops.len();
        let results = run(&fake, ops).await;
        assert_eq!(results.len(), count, "every line got an answer");
        assert!(
            results
                .iter()
                .all(|r| matches!(r, Ok(Outcome::Sent(_) | Outcome::Merged)))
        );
        let topic: Vec<String> = sent_texts(&fake, 1);
        assert!(topic.len() < 21, "lines were merged: {topic:?}");
        let lines: Vec<&str> = topic.iter().flat_map(|text| text.split('\n')).collect();
        let mut want: Vec<String> = (0..20).map(|i| format!("t1-{i}")).collect();
        want.push("answer".to_owned());
        want.extend((20..30).map(|i| format!("t1-{i}")));
        assert_eq!(lines, want, "same lines, same order");
        // Nothing merges across the ordinary message of the topic.
        assert!(topic.contains(&"answer".to_owned()), "{topic:?}");
        let other: Vec<&str> = sent_texts(&fake, 2)
            .iter()
            .flat_map(|text| text.split('\n').map(str::to_owned).collect::<Vec<_>>())
            .map(|line| {
                if line.starts_with("t2-") {
                    "ok"
                } else {
                    "wrong"
                }
            })
            .collect();
        assert_eq!(other, ["ok"; 5]);
    }

    #[tokio::test(start_paused = true)]
    async fn loud_and_quiet_lines_never_share_a_message() {
        let fake = Fake::new(&[]);
        let loud = |text: &str| {
            let mut op = line(1, text);
            if let Op::Stream { notify, .. } = &mut op {
                *notify = true;
            }
            op
        };
        let mut ops: Vec<Op> = (0..10).map(|i| line(1, &format!("q{i}"))).collect();
        ops.extend((0..3).map(|i| loud(&format!("l{i}"))));
        ops.extend((10..20).map(|i| line(1, &format!("q{i}"))));
        run(&fake, ops).await;
        let messages: Vec<(bool, String)> = fake
            .calls()
            .into_iter()
            .filter_map(|call| match call.op {
                Op::Stream { notify, text, .. } => Some((notify, text)),
                _ => None,
            })
            .collect();
        assert!(messages.len() < 23, "lines were merged: {messages:?}");
        for (notify, text) in &messages {
            let prefix = if *notify { 'l' } else { 'q' };
            assert!(
                text.split('\n').all(|line| line.starts_with(prefix)),
                "{notify} {text:?}"
            );
        }
        let lines: Vec<String> = messages
            .iter()
            .flat_map(|(_, text)| text.split('\n').map(str::to_owned))
            .collect();
        let want: Vec<String> = (0..10)
            .map(|i| format!("q{i}"))
            .chain((0..3).map(|i| format!("l{i}")))
            .chain((10..20).map(|i| format!("q{i}")))
            .collect();
        assert_eq!(lines, want, "same lines, same order");
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_merged_message_answers_none_of_its_lines_as_merged() {
        let fake = Fake::refusing("t-7\n");
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        let mut receivers = Vec::new();
        for i in 0..20 {
            receivers.push(outbox.submit(line(1, &format!("t-{i}"))).await);
        }
        drop(outbox);
        scheduler.run().await;
        let mut answers = Vec::new();
        for receiver in receivers {
            answers.push(receiver.await.ok());
        }
        let refused = fake
            .calls()
            .into_iter()
            .find_map(|call| match call.op {
                Op::Stream { text, .. } if text.contains("t-7\n") => Some(text),
                _ => None,
            })
            .expect("t-7 went out merged with the next line");
        let first_refused = (0..20)
            .find(|i| refused.split('\n').any(|line| line == format!("t-{i}")))
            .expect("refused lines");
        for (i, answer) in answers.iter().enumerate() {
            // The refused message and every line after it (its stream broke)
            // are answered unsent, never `Merged`.
            match answer {
                Some(Ok(Outcome::Sent(_) | Outcome::Merged)) => {
                    assert!(i < first_refused, "t-{i}");
                }
                Some(Err(_)) | None => assert!(i >= first_refused, "t-{i}: {answer:?}"),
                other => panic!("t-{i}: {other:?}"),
            }
        }
        let last = fake.calls().last().map(|call| call.op.clone());
        assert!(
            matches!(&last, Some(Op::Stream { text, .. }) if *text == refused),
            "nothing was sent after the refused message"
        );
    }

    fn stream_op(thread: i64, text: &str, restart: bool) -> Op {
        Op::Stream {
            origin: None,
            chat: Chat::GROUP,
            thread_id: thread,
            text: text.to_owned(),
            html: None,
            rich: None,
            merge: false,
            restart,
            notify: false,
            into: None,
        }
    }

    fn stream_calls(fake: &Fake, thread: i64) -> Vec<String> {
        fake.calls()
            .into_iter()
            .filter_map(|call| match call.op {
                Op::Stream {
                    thread_id, text, ..
                } if thread_id == thread => Some(text),
                _ => None,
            })
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn after_a_refused_line_its_topic_sends_nothing_until_a_restart_line() {
        let fake = Fake::refusing("s-1");
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        let handle = tokio::spawn(scheduler.run());
        let mut early = Vec::new();
        for op in [
            stream_op(1, "s-0", true),
            stream_op(1, "s-1", false),
            stream_op(1, "s-2", false),
            stream_op(2, "other", false),
            stream_op(1, "s-3", false),
        ] {
            early.push(outbox.submit(op).await);
        }
        let mut answers = Vec::new();
        for receiver in early {
            answers.push(receiver.await.ok());
        }
        assert!(matches!(answers[0], Some(Ok(Outcome::Sent(_)))));
        assert!(matches!(answers[1], Some(Err(_))), "s-1 refused");
        assert!(answers[2].is_none(), "s-2 dropped unsent");
        assert!(
            matches!(answers[3], Some(Ok(Outcome::Sent(_)))),
            "other topics go on"
        );
        assert!(answers[4].is_none(), "s-3 dropped unsent");
        // Handed over after the refusal was answered, before the stream
        // starts again: not sent either.
        let late = outbox.submit(stream_op(1, "s-4", false)).await;
        assert!(late.await.is_err(), "s-4 dropped unsent");
        let again = outbox.submit(stream_op(1, "again", true)).await;
        let next = outbox.submit(stream_op(1, "next", false)).await;
        assert!(matches!(again.await, Ok(Ok(Outcome::Sent(_)))));
        assert!(matches!(next.await, Ok(Ok(Outcome::Sent(_)))));
        drop(outbox);
        assert!(handle.await.is_ok());
        assert_eq!(stream_calls(&fake, 1), ["s-0", "s-1", "again", "next"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_line_telegram_rejects_with_a_4xx_does_not_break_its_stream() {
        let fake = Fake::refusing_with("s-1", 400);
        let ops = vec![
            stream_op(1, "s-0", true),
            stream_op(1, "s-1", false),
            stream_op(1, "s-2", false),
        ];
        let results = run(&fake, ops).await;
        assert_eq!(results.len(), 3, "every line answered");
        assert!(matches!(results[2], Ok(Outcome::Sent(_))));
        assert_eq!(stream_calls(&fake, 1), ["s-0", "s-1", "s-2"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_merged_message_stays_within_the_telegram_limit() {
        let fake = Fake::new(&[]);
        let long = "x".repeat(1500);
        let ops: Vec<Op> = (0..12).map(|_| line(1, &long)).collect();
        run(&fake, ops).await;
        let topic = sent_texts(&fake, 1);
        assert!(
            topic
                .iter()
                .all(|text| transcript::telegram_len(text) <= transcript::TELEGRAM_TEXT_LIMIT)
        );
        assert_eq!(
            topic
                .iter()
                .map(|text| text.split('\n').count())
                .sum::<usize>(),
            12
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_permission_prompt_overtakes_the_stream_lines_of_its_topic() {
        let fake = Fake::new(&[]);
        let mut ops: Vec<Op> = (0..8)
            .map(|i| Op::Stream {
                origin: None,
                chat: Chat::GROUP,
                thread_id: 1,
                text: format!("s{i}"),
                html: None,
                rich: None,
                merge: false,
                restart: false,
                notify: false,
                into: None,
            })
            .collect();
        ops.push(permission(1, "prompt"));
        run(&fake, ops).await;
        assert_eq!(texts(&fake)[0], "prompt");
    }

    #[tokio::test(start_paused = true)]
    async fn reactions_are_unmetered_and_the_newest_one_per_message_wins() {
        let fake = Fake::new(&[]);
        let react = |id: i64, emoji: &str| Op::React {
            chat: Chat::GROUP,
            message_id: id,
            emoji: emoji.to_owned(),
        };
        let mut ops: Vec<Op> = (0..6).map(|i| send(1, &format!("m{i}"))).collect();
        ops.extend([react(5, "👀"), react(6, "👀"), react(5, "✍")]);
        let results = run(&fake, ops).await;
        assert!(matches!(results[6], Ok(Outcome::Superseded)));
        let reacts: Vec<(i64, String, Duration)> = fake
            .calls()
            .iter()
            .filter_map(|call| match &call.op {
                Op::React {
                    chat: Chat::GROUP,
                    message_id,
                    emoji,
                } => Some((*message_id, emoji.clone(), call.at)),
                _ => None,
            })
            .collect();
        assert_eq!(
            reacts,
            [
                (5, "✍".to_owned(), Duration::ZERO),
                (6, "👀".to_owned(), Duration::ZERO)
            ]
        );
    }

    /// Refuses every message with HTML as Telegram does when it cannot parse
    /// it, and with `plain_too` the plain retry as well.
    #[derive(Default)]
    struct BadMarkup {
        calls: Mutex<Vec<Op>>,
        plain_too: bool,
    }

    impl Transport for BadMarkup {
        async fn execute(&self, op: &Op) -> Delivery {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push(op.clone());
            }
            let html = matches!(
                op,
                Op::Send { html: Some(_), .. } | Op::Stream { html: Some(_), .. }
            );
            if html || self.plain_too {
                return Err(ApiError::Telegram {
                    code: 400,
                    description: "Bad Request: can't parse entities: Unsupported start tag \"x\" at byte offset 0".to_owned(),
                });
            }
            Ok(Outcome::Sent(Message::default()))
        }
    }

    fn formatted_send(text: &str, html: &str) -> Op {
        Op::Send {
            origin: None,
            chat: Chat::GROUP,
            thread_id: Some(1),
            text: text.to_owned(),
            html: Some(html.to_owned()),
            rich: None,
            reply_markup: None,
            permission: false,
            reply_to: None,
            notify: false,
        }
    }

    fn sent(fake: &BadMarkup) -> Vec<(String, Option<String>)> {
        fake.calls
            .lock()
            .map(|calls| calls.clone())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|op| match op {
                Op::Send { text, html, .. } | Op::Stream { text, html, .. } => Some((text, html)),
                _ => None,
            })
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn html_telegram_cannot_parse_goes_again_once_as_its_plain_text() {
        let fake = Arc::new(BadMarkup::default());
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        let answer = outbox.submit(formatted_send("**a**", "<b>a</b>")).await;
        let line = outbox
            .submit(Op::Stream {
                origin: None,
                chat: Chat::GROUP,
                thread_id: 1,
                text: "_b_".to_owned(),
                html: Some("<i>b</i>".to_owned()),
                rich: None,
                merge: false,
                restart: true,
                notify: false,
                into: None,
            })
            .await;
        let next = outbox.submit(send(1, "after")).await;
        drop(outbox);
        scheduler.run().await;
        for receiver in [answer, line, next] {
            assert!(matches!(receiver.await, Ok(Ok(Outcome::Sent(_)))));
        }
        let own = |text: &str, html: Option<&str>| (text.to_owned(), html.map(str::to_owned));
        assert_eq!(
            sent(&fake),
            [
                own("**a**", Some("<b>a</b>")),
                own("**a**", None),
                own("_b_", Some("<i>b</i>")),
                own("_b_", None),
                own("after", None),
            ],
            "each refused message goes again at once, before the next one"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_plain_message_telegram_cannot_parse_is_not_sent_again() {
        let fake = Arc::new(BadMarkup {
            plain_too: true,
            ..BadMarkup::default()
        });
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        let formatted = outbox.submit(formatted_send("**a**", "<b>a</b>")).await;
        let plain = outbox.submit(send(1, "plain")).await;
        drop(outbox);
        scheduler.run().await;
        for receiver in [formatted, plain] {
            assert!(matches!(
                receiver.await,
                Ok(Err(ApiError::Telegram { code: 400, .. }))
            ));
        }
        assert_eq!(sent(&fake).len(), 3, "one retry for the HTML one only");
    }

    #[tokio::test(start_paused = true)]
    async fn a_formatted_line_merged_with_plain_lines_makes_one_html_message() {
        let fake = Fake::new(&[]);
        let formatted = Op::Stream {
            origin: None,
            chat: Chat::GROUP,
            thread_id: 1,
            text: "\u{1F4AD} **x**".to_owned(),
            html: Some("\u{1F4AD} <b>x</b>".to_owned()),
            rich: None,
            merge: true,
            restart: false,
            notify: false,
            into: None,
        };
        let mut ops: Vec<Op> = (0..8).map(|i| line(1, &format!("• a<{i}> ✓"))).collect();
        ops.insert(6, formatted);
        run(&fake, ops).await;
        let merged = fake
            .calls()
            .into_iter()
            .find_map(|call| match call.op {
                Op::Stream {
                    text,
                    html: Some(html),
                    ..
                } => Some((text, html)),
                _ => None,
            })
            .expect("the formatted line went out");
        assert!(merged.0.contains("• a<5> ✓\n\u{1F4AD} **x**"), "{merged:?}");
        assert!(
            merged.1.contains("• a&lt;5&gt; ✓\n\u{1F4AD} <b>x</b>"),
            "plain lines are escaped: {merged:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_plain_retry_never_merges_formatted_lines_back_into_html() {
        // Five formatted lines and five tokens: the first goes alone, and its
        // plain retry finds fewer tokens than waiting lines, so it would merge.
        let fake = Arc::new(BadMarkup::default());
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        let mut receivers = Vec::new();
        for i in 0..5 {
            let op = Op::Stream {
                origin: None,
                chat: Chat::GROUP,
                thread_id: 1,
                text: format!("**l{i}**"),
                html: Some(format!("<b>l{i}</b>")),
                rich: None,
                merge: true,
                restart: false,
                notify: false,
                into: None,
            };
            receivers.push(outbox.submit(op).await);
        }
        drop(outbox);
        scheduler.run().await;
        for receiver in receivers {
            assert!(matches!(
                receiver.await,
                Ok(Ok(Outcome::Sent(_) | Outcome::Merged))
            ));
        }
        let calls = sent(&fake);
        assert!(calls.len().is_multiple_of(2), "{calls:?}");
        for pair in calls.chunks(2) {
            assert!(pair[0].1.is_some(), "an HTML attempt first: {calls:?}");
            assert_eq!(
                pair[1],
                (pair[0].0.clone(), None),
                "then its own plain text"
            );
        }
        let lines: Vec<String> = calls
            .iter()
            .filter(|(_, html)| html.is_none())
            .flat_map(|(text, _)| text.split('\n').map(str::to_owned).collect::<Vec<_>>())
            .collect();
        let want: Vec<String> = (0..5).map(|i| format!("**l{i}**")).collect();
        assert_eq!(lines, want, "every line once, in order");
    }

    /// Submits each op at its offset from the start with the hub's pacing,
    /// runs until everything is answered, and returns the answers in order.
    async fn run_timed(fake: &Arc<Fake>, ops: Vec<(u64, Op)>) -> Vec<Option<Delivery>> {
        run_limited(fake, ops, Limits::default()).await
    }

    /// The pre-ceiling burst profile. These tests pin priority and debounce
    /// timing with an immediately available group token, not forum pacing.
    async fn run_bursty(fake: &Arc<Fake>, ops: Vec<(u64, Op)>) -> Vec<Option<Delivery>> {
        let limits = Limits {
            group: Some(BucketConfig {
                min_gap: Duration::ZERO,
                ..GROUP_BUCKET
            }),
            aggregate_rate: None,
            ..Limits::default()
        };
        run_limited(fake, ops, limits).await
    }

    /// [`run_timed`] with the hub's two class budgets but not the group's
    /// one (TASK-068): for the rules between the classes.
    async fn run_classes(fake: &Arc<Fake>, ops: Vec<(u64, Op)>) -> Vec<Option<Delivery>> {
        let limits = Limits {
            group: None,
            ..Limits::default()
        };
        run_limited(fake, ops, limits).await
    }

    async fn run_limited(
        fake: &Arc<Fake>,
        ops: Vec<(u64, Op)>,
        limits: Limits,
    ) -> Vec<Option<Delivery>> {
        let (scheduler, outbox) = Scheduler::new(fake.clone(), limits);
        let handle = tokio::spawn(scheduler.run());
        let start = Instant::now();
        let mut receivers = Vec::new();
        for (at_ms, op) in ops {
            sleep_until(start + Duration::from_millis(at_ms)).await;
            receivers.push(outbox.submit(op).await);
        }
        drop(outbox);
        let mut answers = Vec::new();
        for receiver in receivers {
            answers.push(receiver.await.ok());
        }
        assert!(handle.await.is_ok());
        answers
    }

    fn stream_times(fake: &Fake) -> Vec<(String, Duration)> {
        fake.calls()
            .into_iter()
            .filter_map(|call| match call.op {
                Op::Stream { text, .. } => Some((text, call.at)),
                Op::Send { text, .. } => Some((text, call.at)),
                _ => None,
            })
            .collect()
    }

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    #[test]
    fn default_edit_budget_fits_twenty_per_minute() {
        let limits = Limits::default();
        let edits = limits.edits.expect("the hub meters edits");
        let refills = Duration::from_secs(60).as_secs_f64() / edits.refill_every.as_secs_f64();
        assert!(f64::from(edits.capacity) + refills <= 20.0);
        assert!(limits.debounce <= limits.debounce_max);
    }

    #[tokio::test(start_paused = true)]
    async fn configured_forum_ceiling_spaces_a_burst_of_sends() {
        let fake = Fake::new(&[]);
        let ops = (0..30).map(|i| (0, send(1, &i.to_string()))).collect();
        let answers = run_limited(&fake, ops, Limits::for_group(GroupRate::new(12).unwrap())).await;
        assert!(
            answers
                .iter()
                .all(|a| matches!(a, Some(Ok(Outcome::Sent(_)))))
        );
        let calls = fake.calls();
        assert_eq!(calls.len(), 30);
        for (i, call) in calls.iter().enumerate() {
            assert_eq!(text_of(&call.op), i.to_string());
            assert_eq!(call.at, Duration::from_secs(i as u64 * 5));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn forum_ceiling_covers_every_attempt_across_topics_even_after_idle() {
        let fake = Fake::new(&[]);
        let mut ops = Vec::new();
        for at in [0, 360_000] {
            for i in 0..10 {
                let thread = i % 3;
                ops.extend([
                    (at, send(thread, &i.to_string())),
                    (
                        at,
                        Op::SendDocument {
                            origin: None,
                            chat: Chat::GROUP,
                            thread_id: Some(thread),
                            document: Document {
                                file_name: format!("{i}.txt"),
                                bytes: vec![].into(),
                                caption: None,
                            },
                            notify: false,
                        },
                    ),
                    (at, edit(i, "edit")),
                    (
                        at,
                        Op::React {
                            chat: Chat::GROUP,
                            message_id: i,
                            emoji: "👀".into(),
                        },
                    ),
                    (
                        at,
                        Op::Delete {
                            chat: Chat::GROUP,
                            message_id: i,
                        },
                    ),
                    (
                        at,
                        Op::EditTopic {
                            chat: Chat::GROUP,
                            thread_id: thread,
                            name: Some("rename".into()),
                            icon_custom_emoji_id: None,
                        },
                    ),
                ]);
            }
        }
        let answers = run_limited(&fake, ops, Limits::default()).await;
        assert!(
            answers
                .iter()
                .all(|a| matches!(a, Some(Ok(Outcome::Sent(_) | Outcome::Done))))
        );
        let calls = fake.calls();
        assert_eq!(calls.len(), 120);
        assert_eq!(calls[60].at, Duration::from_secs(360));
        for pair in calls.windows(2) {
            assert!(pair[1].at - pair[0].at >= GroupRate::DEFAULT.min_gap());
        }
        for window in calls.windows(19) {
            assert!(window[18].at - window[0].at >= Duration::from_secs(60));
        }
        for burst in calls.chunks_exact(60) {
            let files: Vec<_> = burst
                .iter()
                .filter_map(|call| match &call.op {
                    Op::SendDocument { document, .. } => Some(document.file_name.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                files,
                (0..10).map(|i| format!("{i}.txt")).collect::<Vec<_>>()
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn group_retry_obeys_both_pause_and_remaining_gap() {
        for wait in [1, 1724] {
            let fake = Fake::new(&[wait]);
            let answers = run_limited(
                &fake,
                vec![(0, send(1, "a")), (0, send(1, "b"))],
                Limits::default(),
            )
            .await;
            assert!(
                answers
                    .iter()
                    .all(|a| matches!(a, Some(Ok(Outcome::Sent(_)))))
            );
            let calls = fake.calls();
            let expected = Duration::from_secs(wait).max(GroupRate::DEFAULT.min_gap());
            assert_eq!(
                calls.iter().map(|c| text_of(&c.op)).collect::<Vec<_>>(),
                ["a", "a", "b"]
            );
            assert!((expected..=expected + ms(1)).contains(&calls[1].at));
            assert!(calls[2].at - calls[1].at >= GroupRate::DEFAULT.min_gap());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_short_429_at_the_minute_boundary_does_not_restore_a_burst() {
        let fake = Fake::new(&[]);
        let limits = Limits::for_group(GroupRate::new(12).unwrap());
        let (worker, queue) = Scheduler::new(fake.clone(), limits);
        let worker = tokio::spawn(worker.run());
        for _ in 0..12 {
            queue.submit(send(1, "ok")).await.await.unwrap().unwrap();
        }
        fake.flood.lock().unwrap().push_back(Duration::from_secs(1));
        queue.submit(send(1, "retry")).await.await.unwrap().unwrap();
        drop(queue);
        worker.await.unwrap();
        let calls = fake.calls();
        assert_eq!(calls.len(), 14);
        assert_eq!(calls[12].at, Duration::from_secs(60));
        assert_eq!(calls[13].at, Duration::from_secs(65));
    }

    /// TASK-064: an unshare's topic delete is a topic call that takes a
    /// token of the group's edit budget, not of its message one.
    #[test]
    fn a_topic_delete_rides_the_topic_lane_and_takes_an_edit_token() {
        let op = Op::DeleteTopic {
            chat: Chat::GROUP,
            thread_id: 100,
        };
        assert_eq!(op.lane(), Lane::Topic);
        assert!(op.edit_metered());
        assert!(!op.metered());
        assert_eq!(op.posts(), None);
        assert_eq!(op.chat(), Some(Chat::GROUP));
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_of_lines_goes_as_one_message_with_budget_to_spare() {
        let fake = Fake::new(&[]);
        let answers = run_timed(
            &fake,
            vec![
                (0, line(1, "a ✓")),
                (500, line(1, "b ✓")),
                (1000, line(1, "c ✓")),
            ],
        )
        .await;
        assert_eq!(
            stream_times(&fake),
            [("a ✓\nb ✓\nc ✓".to_owned(), ms(2500))],
            "one message, 1.5 s after the last line"
        );
        assert!(matches!(answers[0], Some(Ok(Outcome::Sent(_)))));
        assert!(matches!(answers[1], Some(Ok(Outcome::Merged))));
        assert!(matches!(answers[2], Some(Ok(Outcome::Merged))));
    }

    #[tokio::test(start_paused = true)]
    async fn a_lone_line_goes_after_the_quiet_window() {
        let fake = Fake::new(&[]);
        run_timed(&fake, vec![(0, line(1, "a ✓"))]).await;
        assert_eq!(stream_times(&fake), [("a ✓".to_owned(), DEBOUNCE)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_steady_trickle_of_lines_still_shows_every_few_seconds() {
        let fake = Fake::new(&[]);
        let ops = (0..12)
            .map(|i| (i * 1000 + 100, line(1, &format!("l{i}"))))
            .collect();
        run_timed(&fake, ops).await;
        let sent = stream_times(&fake);
        assert_eq!(sent[0].1, ms(100) + DEBOUNCE_MAX, "{sent:?}");
        assert!(sent.len() < 12, "lines were merged: {sent:?}");
        let lines: Vec<String> = sent
            .iter()
            .flat_map(|(text, _)| text.split('\n').map(str::to_owned).collect::<Vec<_>>())
            .collect();
        let want: Vec<String> = (0..12).map(|i| format!("l{i}")).collect();
        assert_eq!(lines, want, "every line once, in order");
    }

    #[tokio::test(start_paused = true)]
    async fn a_permission_prompt_lets_the_held_lines_of_its_topic_go_first_at_once() {
        let fake = Fake::new(&[]);
        run_bursty(
            &fake,
            vec![
                (0, line(1, "a ✓")),
                (50, line(1, "b ✓")),
                (100, permission(1, "prompt")),
                (200, line(1, "c ✓")),
            ],
        )
        .await;
        // The lines before the prompt go at once, as one message, then the
        // prompt after the 1 s gap; the line after it waits its debounce.
        assert_eq!(
            stream_times(&fake),
            [
                ("a ✓\nb ✓".to_owned(), ms(100)),
                ("prompt".to_owned(), ms(1100)),
                ("c ✓".to_owned(), ms(2100))
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_prompt_of_another_topic_still_goes_before_waiting_lines() {
        let fake = Fake::new(&[]);
        run_bursty(
            &fake,
            vec![(0, line(1, "a ✓")), (100, permission(2, "other"))],
        )
        .await;
        assert_eq!(
            stream_times(&fake),
            [("other".to_owned(), ms(100)), ("a ✓".to_owned(), DEBOUNCE)]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn lines_held_before_a_prompt_go_when_the_budget_allows_not_after_the_debounce() {
        let fake = Fake::new(&[]);
        run_bursty(
            &fake,
            vec![
                (0, send(9, "x")),
                (100, line(1, "a ✓")),
                (200, permission(1, "prompt")),
            ],
        )
        .await;
        // The 1 s gap after "x" is the only wait: not 100 ms + 1.5 s.
        assert_eq!(
            stream_times(&fake),
            [
                ("x".to_owned(), ms(0)),
                ("a ✓".to_owned(), ms(1000)),
                ("prompt".to_owned(), ms(2000))
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiting_line_holds_back_only_its_own_topic() {
        let fake = Fake::new(&[]);
        run_bursty(
            &fake,
            vec![
                (0, line(1, "a ✓")),
                (0, send(2, "other")),
                (0, send(1, "x")),
            ],
        )
        .await;
        // "x" cannot join the line, so the line does not wait for it.
        assert_eq!(
            stream_times(&fake),
            [
                ("a ✓".to_owned(), ms(0)),
                ("other".to_owned(), ms(1000)),
                ("x".to_owned(), ms(2000)),
            ]
        );
        let fake = Fake::new(&[]);
        run_bursty(&fake, vec![(0, line(1, "a ✓")), (0, send(2, "other"))]).await;
        assert_eq!(
            stream_times(&fake),
            [("other".to_owned(), ms(0)), ("a ✓".to_owned(), DEBOUNCE)]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_queued_after_the_lines_ends_their_wait() {
        let fake = Fake::new(&[]);
        run_bursty(
            &fake,
            vec![
                (0, line(1, "a ✓")),
                (300, line(1, "b ✓")),
                (400, stream_op(1, "answer", false)),
            ],
        )
        .await;
        assert_eq!(
            stream_times(&fake),
            [
                ("a ✓\nb ✓".to_owned(), ms(400)),
                ("answer".to_owned(), ms(1400))
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_debounced_message_refused_with_429_goes_again_after_the_pause() {
        let fake = Fake::new(&[5]);
        let answers = run_timed(&fake, vec![(0, line(1, "a ✓")), (200, line(1, "b ✓"))]).await;
        assert_eq!(
            stream_times(&fake),
            [
                ("a ✓\nb ✓".to_owned(), ms(1700)),
                ("a ✓\nb ✓".to_owned(), ms(6700))
            ]
        );
        assert!(matches!(answers[0], Some(Ok(Outcome::Sent(_)))));
        assert!(matches!(answers[1], Some(Ok(Outcome::Merged))));
    }

    #[tokio::test(start_paused = true)]
    async fn edits_reactions_and_topic_mutations_stay_within_the_edit_budget() {
        let fake = Fake::new(&[]);
        let mut ops = Vec::new();
        for i in 0..40 {
            ops.push((0, edit(i, "status")));
            ops.push((
                0,
                Op::React {
                    chat: Chat::GROUP,
                    message_id: 1000 + i,
                    emoji: "👀".to_owned(),
                },
            ));
            ops.push((
                0,
                Op::EditTopic {
                    chat: Chat::GROUP,
                    thread_id: i,
                    name: None,
                    icon_custom_emoji_id: Some("5".to_owned()),
                },
            ));
            ops.push((0, send(i % 4, &format!("m{i}"))));
        }
        let answers = run_bursty(&fake, ops).await;
        assert!(answers.iter().all(|a| matches!(a, Some(Ok(_)))));
        let calls = fake.calls();
        assert_eq!(calls.len(), 160);
        let edit_bucket = EDIT_BUCKET;
        let messages = BucketConfig::default();
        let allowed = |bucket: BucketConfig| {
            f64::from(bucket.capacity) + 60.0 / bucket.refill_every.as_secs_f64()
        };
        // TASK-068: everything together within the group's budget.
        let group = allowed(GROUP_BUCKET);
        for (i, call) in calls.iter().enumerate() {
            let window: Vec<&Call> = calls[i..]
                .iter()
                .take_while(|later| later.at < call.at + Duration::from_secs(60))
                .collect();
            let edits = window.iter().filter(|c| c.op.edit_metered()).count();
            let sends = window.iter().filter(|c| c.op.metered()).count();
            assert!(
                edits as f64 <= allowed(edit_bucket),
                "{edits} edits after {:?}",
                call.at
            );
            assert!(
                sends as f64 <= allowed(messages),
                "{sends} sends after {:?}",
                call.at
            );
            assert!(
                window.len() as f64 <= group,
                "{} requests after {:?}",
                window.len(),
                call.at
            );
        }
        // The group's tokens go to the foreground edits and topic calls
        // first, and to a waiting message after every
        // `MAX_CONSECUTIVE_UNMETERED` of them: the fifth token, the burst's
        // at 0 s, then one every 5 x 4 s.
        let sends: Vec<Duration> = calls
            .iter()
            .filter(|c| c.op.metered())
            .map(|c| c.at)
            .take(5)
            .collect();
        let every = GROUP_BUCKET.refill_every * (MAX_CONSECUTIVE_UNMETERED as u32 + 1);
        assert_eq!(
            sends,
            (0..5u32).map(|k| every * k).collect::<Vec<_>>(),
            "{sends:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn callback_answers_do_not_wait_for_the_edit_budget() {
        let fake = Fake::new(&[]);
        let mut ops: Vec<(u64, Op)> = (0..20).map(|i| (0, edit(i, "status"))).collect();
        ops.push((
            100,
            Op::AnswerCallback {
                query_id: "q".to_owned(),
                text: None,
            },
        ));
        run_timed(&fake, ops).await;
        let calls = fake.calls();
        let answered = calls
            .iter()
            .find(|c| matches!(c.op, Op::AnswerCallback { .. }))
            .map(|c| c.at);
        assert_eq!(answered, Some(ms(100)));
        let last_edit = calls.iter().rev().find(|c| c.op.edit_metered());
        assert!(last_edit.is_some_and(|c| c.at >= Duration::from_secs(60)));
    }

    /// Status messages `100..100 + count` refreshed forever the way
    /// `pump_status` does it: one refresh per message handed over at a time,
    /// the next one 5 s after the last one was handed over. Each refresh
    /// records `(message, submitted, answered)`.
    fn refresh_forever(outbox: &Outbox, count: i64) -> Arc<Mutex<Vec<(i64, Instant, Instant)>>> {
        let log = Arc::new(Mutex::new(Vec::new()));
        for message in 100..100 + count {
            let outbox = outbox.clone();
            let log = log.clone();
            tokio::spawn(async move {
                for tick in 0u64.. {
                    let submitted = Instant::now();
                    let answer = outbox.submit(refresh(message, &format!("{tick}"))).await;
                    if answer.await.is_err() {
                        return;
                    }
                    if let Ok(mut log) = log.lock() {
                        log.push((message, submitted, Instant::now()));
                    }
                    sleep_until(submitted + Duration::from_secs(5)).await;
                }
            });
        }
        log
    }

    /// Hands `op` over and waits for its answer: how long it took. A starved
    /// op fails after a minute instead of hanging the test.
    async fn waited(outbox: &Outbox, op: Op) -> Duration {
        let start = Instant::now();
        let answer = outbox.submit(op.clone()).await;
        let answer = tokio::time::timeout(Duration::from_secs(60), answer).await;
        assert!(
            matches!(answer, Ok(Ok(Ok(_)))),
            "{op:?} not answered within a minute"
        );
        Instant::now() - start
    }

    #[tokio::test(start_paused = true)]
    async fn topic_calls_and_foreground_edits_never_wait_behind_status_refreshes() {
        let fake = Fake::new(&[]);
        let (scheduler, outbox) = Scheduler::new(fake.clone(), Limits::default());
        let handle = tokio::spawn(scheduler.run());
        // Ten busy slots ask for 120 refreshes a minute; the budget is 20.
        let refreshes = refresh_forever(&outbox, 10);
        tokio::time::sleep(Duration::from_secs(20)).await;
        let ops = [
            Op::CreateTopic {
                chat: Chat::GROUP,
                name: "new session".to_owned(),
                icon_custom_emoji_id: None,
            },
            edit(900, "✅ Разрешено"),
            Op::EditTopic {
                chat: Chat::GROUP,
                thread_id: 5,
                name: None,
                icon_custom_emoji_id: Some("5".to_owned()),
            },
            Op::React {
                chat: Chat::GROUP,
                message_id: 901,
                emoji: "👀".to_owned(),
            },
            Op::Unpin {
                chat: Chat::GROUP,
                message_id: 902,
            },
            Op::Delete {
                chat: Chat::GROUP,
                message_id: 903,
            },
            edit(904, "↳ Explore: итог"),
        ];
        // One at a time, at uneven moments, for three minutes.
        for round in 0..3u64 {
            for (index, op) in ops.iter().enumerate() {
                tokio::time::sleep(Duration::from_millis(3100 + 700 * index as u64)).await;
                let wait = waited(&outbox, op.clone()).await;
                assert!(
                    wait <= EDIT_BUCKET.refill_every,
                    "round {round}: {op:?} waited {wait:?}"
                );
            }
        }
        let calls = fake.calls();
        for (i, call) in calls.iter().enumerate() {
            let edits = calls[i..]
                .iter()
                .take_while(|later| later.at < call.at + Duration::from_secs(60))
                .filter(|c| c.op.edit_metered())
                .count();
            assert!(
                edits <= 20,
                "{edits} edits in the minute after {:?}",
                call.at
            );
        }
        assert!(
            refreshes.lock().map(|log| log.len()).unwrap_or(0) > 10,
            "refreshes went on meanwhile"
        );
        handle.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn topic_calls_and_foreground_edits_take_turns_ahead_of_refreshes() {
        let fake = Fake::new(&[]);
        let (scheduler, outbox) = Scheduler::new(fake.clone(), Limits::default());
        let handle = tokio::spawn(scheduler.run());
        let _refreshes = refresh_forever(&outbox, 10);
        tokio::time::sleep(Duration::from_secs(20)).await;
        let mut receivers = Vec::new();
        for i in 0..3 {
            receivers.push(
                outbox
                    .submit(Op::Unpin {
                        chat: Chat::GROUP,
                        message_id: 900 + i,
                    })
                    .await,
            );
            receivers.push(outbox.submit(edit(950 + i, "decision")).await);
        }
        for receiver in receivers {
            let answer = tokio::time::timeout(Duration::from_secs(60), receiver).await;
            assert!(matches!(answer, Ok(Ok(Ok(_)))));
        }
        let order: Vec<char> = fake
            .calls()
            .iter()
            .filter_map(|call| match &call.op {
                Op::Unpin {
                    chat: Chat::GROUP,
                    message_id,
                } if *message_id >= 900 => Some('T'),
                Op::Edit {
                    message_id,
                    background: false,
                    ..
                } if *message_id >= 950 => Some('F'),
                Op::Edit {
                    background: true, ..
                } => Some('b'),
                _ => None,
            })
            .skip_while(|kind| *kind == 'b')
            .take(6)
            .collect();
        assert!(
            order == ['T', 'F', 'T', 'F', 'T', 'F'] || order == ['F', 'T', 'F', 'T', 'F', 'T'],
            "{order:?}"
        );
        handle.abort();
    }

    /// TASK-073: the pin of the menu is a topic call like an unpin: no
    /// message token, one edit token, no new message.
    #[test]
    fn a_pin_rides_the_topic_lane_and_takes_an_edit_token() {
        let chat = Chat::Private(crate::hub::chat::PrivateChat::of_user(7));
        let pin = Op::Pin {
            chat,
            message_id: 5,
        };
        assert_eq!(pin.lane(), Lane::Topic);
        assert!(!pin.metered());
        assert!(pin.edit_metered());
        assert!(!pin.background());
        assert_eq!(pin.chat(), Some(chat));
        assert_eq!(pin.posts(), None);
        assert_eq!(pin.message(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn every_status_refresh_goes_within_a_bound_and_the_slots_share_the_rest() {
        let fake = Fake::new(&[]);
        let (scheduler, outbox) = Scheduler::new(fake.clone(), Limits::default());
        let handle = tokio::spawn(scheduler.run());
        let refreshes = refresh_forever(&outbox, 10);
        // A foreground edit every 10 s takes 6 of the 15 tokens a minute;
        // ten refreshing slots share the other 9.
        let start = Instant::now();
        for id in 0..30u32 {
            sleep_until(start + Duration::from_secs(10 * u64::from(id))).await;
            drop(outbox.submit(edit(900 + i64::from(id), "x")).await);
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
        let log = refreshes.lock().map(|log| log.clone()).unwrap_or_default();
        let mut counts = HashMap::new();
        for (message, submitted, answered) in &log {
            *counts.entry(*message).or_insert(0usize) += 1;
            let wait = *answered - *submitted;
            assert!(
                wait <= Duration::from_secs(90),
                "message {message} waited {wait:?}"
            );
        }
        assert_eq!(counts.len(), 10, "every slot refreshed: {counts:?}");
        let (least, most) = (
            counts.values().min().copied().unwrap_or(0),
            counts.values().max().copied().unwrap_or(0),
        );
        assert!(least >= 3, "{counts:?}");
        assert!(most - least <= 1, "round-robin: {counts:?}");
        handle.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_foreground_edit_takes_over_a_queued_refresh_of_its_message() {
        let fake = Fake::new(&[]);
        let mut ops: Vec<(u64, Op)> = (0..5).map(|i| (0, refresh(10 + i, "drain"))).collect();
        ops.push((0, refresh(2, "r2")));
        ops.push((0, refresh(1, "old")));
        ops.push((100, edit(1, "⏹ confirm")));
        let answers = run_bursty(&fake, ops).await;
        let calls: Vec<(String, Duration)> = fake
            .calls()
            .iter()
            .skip(5)
            .map(|c| (text_of(&c.op).to_owned(), c.at))
            .collect();
        // It goes in the refresh's place, ahead of every refresh.
        assert_eq!(
            calls,
            [
                ("⏹ confirm".to_owned(), Duration::from_secs(4)),
                ("r2".to_owned(), Duration::from_secs(8))
            ]
        );
        assert!(matches!(answers[6], Some(Ok(Outcome::Superseded))));
        assert!(matches!(answers[7], Some(Ok(Outcome::Done))));
    }

    #[tokio::test(start_paused = true)]
    async fn a_refresh_refused_with_429_gives_way_to_the_newer_edit_of_its_message() {
        let fake = Fake::with_delay(&[5], ms(100));
        let answers = run_timed(&fake, vec![(0, refresh(1, "old")), (50, edit(1, "new"))]).await;
        let calls: Vec<(String, Duration)> = fake
            .calls()
            .iter()
            .map(|c| (text_of(&c.op).to_owned(), c.at))
            .collect();
        assert_eq!(
            calls,
            [("old".to_owned(), ms(0)), ("new".to_owned(), ms(5100))],
            "the older text never overwrites the newer one"
        );
        assert!(matches!(answers[0], Some(Ok(Outcome::Superseded))));
        assert!(matches!(answers[1], Some(Ok(Outcome::Done))));
    }

    /// TASK-061: ids are numbered per chat. Edits, reactions and topics of
    /// the same number in the group and in a private chat never mix.
    fn private() -> Chat {
        Chat::Private(crate::hub::chat::PrivateChat::of_user(7_319_402_518))
    }

    fn in_chat(chat: Chat, mut op: Op) -> Op {
        match &mut op {
            Op::Send { chat: at, .. }
            | Op::Edit { chat: at, .. }
            | Op::Stream { chat: at, .. }
            | Op::React { chat: at, .. } => *at = chat,
            _ => unreachable!("not used here"),
        }
        op
    }

    #[tokio::test(start_paused = true)]
    async fn edits_and_reactions_of_one_id_in_two_chats_stay_two() {
        let fake = Fake::new(&[]);
        let react = |chat, emoji: &str| Op::React {
            chat,
            message_id: 7,
            emoji: emoji.to_owned(),
        };
        let results = run(
            &fake,
            vec![
                edit(7, "group a"),
                in_chat(private(), edit(7, "private")),
                edit(7, "group b"),
                react(Chat::GROUP, "👀"),
                react(private(), "👀"),
                react(Chat::GROUP, "✍"),
            ],
        )
        .await;
        let calls = fake.calls();
        let edits: Vec<(Chat, &str)> = calls
            .iter()
            .filter_map(|call| match &call.op {
                Op::Edit { chat, text, .. } => Some((*chat, text.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(edits, [(Chat::GROUP, "group b"), (private(), "private")]);
        let reactions: Vec<(Chat, &str)> = calls
            .iter()
            .filter_map(|call| match &call.op {
                Op::React { chat, emoji, .. } => Some((*chat, emoji.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(reactions, [(Chat::GROUP, "✍"), (private(), "👀")]);
        assert!(matches!(results[0], Ok(Outcome::Superseded)));
        assert!(matches!(results[1], Ok(Outcome::Done)));
        assert!(matches!(results[4], Ok(Outcome::Done)));
    }

    #[tokio::test(start_paused = true)]
    async fn topics_of_one_id_in_two_chats_keep_their_own_order_and_stream() {
        // A prompt waits for older messages of its own topic only.
        let fake = Fake::new(&[]);
        run(
            &fake,
            vec![
                send(7, "group"),
                in_chat(private(), permission(7, "private prompt")),
            ],
        )
        .await;
        assert_eq!(texts(&fake), ["private prompt", "group"]);

        // A refused line breaks the stream of its own topic only.
        let fake = Fake::refusing("g-1");
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        let handle = tokio::spawn(scheduler.run());
        let mut answers = Vec::new();
        for op in [
            stream_op(1, "g-0", true),
            stream_op(1, "g-1", false),
            stream_op(1, "g-2", false),
            in_chat(private(), stream_op(1, "p-0", false)),
        ] {
            answers.push(outbox.submit(op).await);
        }
        let mut delivered = Vec::new();
        for answer in answers {
            delivered.push(answer.await.ok());
        }
        drop(outbox);
        assert!(handle.await.is_ok());
        assert!(delivered[2].is_none(), "g-2 dropped with its broken stream");
        assert!(
            matches!(delivered[3], Some(Ok(Outcome::Sent(_)))),
            "the private topic 1 goes on"
        );
    }

    // ------------------------------------------------------------ TASK-062

    /// A turn line written into message `message` of topic 1: `text` is
    /// the message's whole new text.
    fn into(message: i64, text: &str) -> Op {
        match line(1, text) {
            Op::Stream {
                chat,
                thread_id,
                text,
                html,
                merge,
                restart,
                notify,
                ..
            } => Op::Stream {
                origin: None,
                chat,
                thread_id,
                text,
                html,
                rich: None,
                merge,
                restart,
                notify,
                into: Some(message),
            },
            other => other,
        }
    }

    #[test]
    fn a_stream_message_into_a_message_posts_nothing_and_takes_an_edit_token() {
        let op = into(7, "a");
        assert_eq!(op.posts(), None);
        assert!(!op.metered() && op.edit_metered());
        assert_eq!(line(1, "a").posts(), Some(Place::topic(Chat::GROUP, 1)));
        assert_eq!(send(2, "x").posts(), Some(Place::topic(Chat::GROUP, 2)));
        assert_eq!(edit(7, "x").posts(), None);
    }

    /// Lines written into one message in a burst go as one edit with the
    /// newest text; the others are answered `Merged` once it is in.
    #[tokio::test(start_paused = true)]
    async fn lines_into_one_message_go_as_one_edit_with_the_newest_text() {
        let fake = Fake::new(&[]);
        let answers = run_timed(
            &fake,
            vec![
                (0, into(7, "a ✓")),
                (500, into(7, "a ✓\nb ✓")),
                (1000, into(7, "a ✓\nb ✓\nc ✓")),
            ],
        )
        .await;
        assert_eq!(
            stream_times(&fake),
            [("a ✓\nb ✓\nc ✓".to_owned(), ms(2500))],
            "one edit, 1.5 s after the last line"
        );
        assert!(matches!(answers[0], Some(Ok(Outcome::Sent(_)))));
        assert!(matches!(answers[1], Some(Ok(Outcome::Merged))));
        assert!(matches!(answers[2], Some(Ok(Outcome::Merged))));
    }

    /// With the group's message budget spent, content written into an
    /// existing message still goes on the edit budget; a new message waits.
    /// The two classes alone: the group's budget (TASK-068), which both
    /// take, is spent as soon as the message one is.
    #[tokio::test(start_paused = true)]
    async fn content_into_a_message_does_not_wait_for_the_message_budget() {
        let fake = Fake::new(&[]);
        let mut ops: Vec<(u64, Op)> = (0..6).map(|i| (0, send(2, &format!("s{i}")))).collect();
        ops.push((5500, into(7, "a ✓")));
        run_classes(&fake, ops).await;
        let times = stream_times(&fake);
        let at = |text: &str| times.iter().find(|(t, _)| t == text).map(|(_, at)| *at);
        // s5 needs a refill: 5 burst sends, the next token 4 s after the first.
        assert!(at("s5").unwrap() >= ms(4000), "{times:?}");
        assert_eq!(at("a ✓"), Some(ms(7000)), "only its debounce: {times:?}");
    }

    /// A status refresh still queued for the message that becomes turn
    /// content would overwrite it: it is answered `Superseded` and never goes.
    #[tokio::test(start_paused = true)]
    async fn content_into_a_message_drops_a_refresh_of_it_that_waits() {
        let fake = Fake::new(&[]);
        let (scheduler, outbox) = Scheduler::new(fake.clone(), Limits::default());
        let handle = tokio::spawn(scheduler.run());
        // Spend the edit budget so the refresh waits.
        for i in 0..5 {
            drop(outbox.submit(edit(900 + i, "x")).await);
        }
        let waiting = outbox.submit(refresh(7, "💭 Думает")).await;
        let other = outbox.submit(refresh(8, "💭 Думает")).await;
        let content = outbox.submit(into(7, "> go")).await;
        assert!(matches!(waiting.await, Ok(Ok(Outcome::Superseded))));
        assert!(matches!(content.await, Ok(Ok(Outcome::Sent(_)))));
        assert!(matches!(other.await, Ok(Ok(Outcome::Done))));
        drop(outbox);
        assert!(handle.await.is_ok());
        let seven: Vec<Op> = fake
            .calls()
            .into_iter()
            .map(|call| call.op)
            .filter(|op| {
                matches!(
                    op,
                    Op::Edit { message_id: 7, .. } | Op::Stream { into: Some(7), .. }
                )
            })
            .collect();
        assert!(matches!(seven.as_slice(), [Op::Stream { .. }]), "{seven:?}");
    }

    /// Turn content and status refreshes share the budget that foreground
    /// edits leave: with ten status messages refreshed for good, a turn's
    /// lines still show every few tokens, and the refreshes still go.
    #[tokio::test(start_paused = true)]
    async fn turn_content_and_status_refreshes_share_the_edit_budget() {
        let fake = Fake::new(&[]);
        let (scheduler, outbox) = Scheduler::new(fake.clone(), Limits::default());
        let handle = tokio::spawn(scheduler.run());
        let refreshes = refresh_forever(&outbox, 10);
        tokio::time::sleep(Duration::from_secs(20)).await;
        let mut text = String::new();
        let mut waits = Vec::new();
        for step in 0..30 {
            text.push_str(&format!("step {step} ✓\n"));
            let wait = waited(&outbox, into(7, text.trim_end())).await;
            waits.push(wait);
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        // With the group's budget (TASK-068) the turn message goes before
        // the refreshes but for one in five: it waits for its debounce, a
        // refresh's token at most and its own.
        let longest = waits.iter().max().copied().unwrap_or_default();
        let bound = DEBOUNCE + GROUP_BUCKET.refill_every * 2;
        assert!(longest <= bound, "{waits:?}");
        let before = refreshes.lock().map(|log| log.len()).unwrap_or(0);
        tokio::time::sleep(Duration::from_secs(60)).await;
        let after = refreshes.lock().map(|log| log.len()).unwrap_or(0);
        assert!(after > before, "refreshes go on");
        handle.abort();
    }

    /// With the edit budget spent, turn content takes spare message tokens
    /// (TASK-062): lines used to be new messages. The two classes alone, as
    /// above.
    #[tokio::test(start_paused = true)]
    async fn turn_content_takes_spare_message_tokens_when_the_edit_budget_is_spent() {
        let fake = Fake::new(&[]);
        let mut ops: Vec<(u64, Op)> = (0..5).map(|i| (0, edit(900 + i, "x"))).collect();
        for i in 0..5 {
            let mut line = into(10 + i, "a ✓");
            if let Op::Stream { merge, .. } = &mut line {
                *merge = false;
            }
            ops.push((100, line));
        }
        run_classes(&fake, ops).await;
        let at: Vec<Duration> = fake
            .calls()
            .into_iter()
            .filter(|call| matches!(call.op, Op::Stream { .. }))
            .map(|call| call.at)
            .collect();
        assert_eq!(at.len(), 5);
        assert!(at[4] <= ms(5000), "one per message token: {at:?}");
    }

    /// Ten topics whose turn messages grow every 2 s and ten status
    /// messages refreshed for good share the group's budget (TASK-068):
    /// every turn message still shows its new lines within a bound, and
    /// the refreshes still go.
    #[tokio::test(start_paused = true)]
    async fn ten_growing_turn_messages_share_the_group_budget() {
        let fake = Fake::new(&[]);
        let (scheduler, outbox) = Scheduler::new(fake.clone(), Limits::default());
        let handle = tokio::spawn(scheduler.run());
        let _refreshes = refresh_forever(&outbox, 10);
        let mut writers = Vec::new();
        for topic in 0..10i64 {
            let outbox = outbox.clone();
            writers.push(tokio::spawn(async move {
                let mut text = String::new();
                for step in 0..150 {
                    text.push_str(&format!("{topic}-{step}\n"));
                    let mut op = into(500 + topic, text.trim_end());
                    if let Op::Stream { thread_id, .. } = &mut op {
                        *thread_id = topic;
                    }
                    drop(outbox.submit(op).await);
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }));
        }
        tokio::time::sleep(Duration::from_secs(300)).await;
        let calls = fake.calls();
        for topic in 0..10i64 {
            let at: Vec<Duration> = calls
                .iter()
                .filter(
                    |call| matches!(call.op, Op::Stream { into: Some(m), .. } if m == 500 + topic),
                )
                .map(|call| call.at)
                .collect();
            let gap = at
                .windows(2)
                .map(|pair| pair[1] - pair[0])
                .max()
                .unwrap_or_default();
            // The ten turn messages take four of every five tokens (a status
            // refresh the fifth), oldest first: each comes around within
            // ceil(10 x 5 / 4) = 13 tokens of 4 s, a debounce after its
            // line at most; 300 s give 5 + 75 tokens, six each.
            let bound = GROUP_BUCKET.refill_every * 13 + DEBOUNCE;
            assert!(at.len() >= 3, "topic {topic}: {} writes", at.len());
            assert!(gap <= bound, "topic {topic}: {gap:?} between writes");
        }
        let refreshes = calls.iter().filter(|call| call.op.background()).count();
        assert!(refreshes >= 10, "{refreshes} refreshes");
        handle.abort();
    }
    /// A delete (an old status message, a service message) keeps its place
    /// among the topic calls: eleven slots editing their topics without a
    /// pause do not hold it back for good (TASK-062 plan review); only a new
    /// topic goes ahead of it.
    #[tokio::test(start_paused = true)]
    async fn a_delete_is_not_held_back_by_topic_edits_queued_after_it() {
        let fake = Fake::new(&[]);
        let (scheduler, outbox) = Scheduler::new(fake.clone(), Limits::default());
        let handle = tokio::spawn(scheduler.run());
        let mut editors = Vec::new();
        for slot in 0..11i64 {
            let outbox = outbox.clone();
            editors.push(tokio::spawn(async move {
                for i in 0u64.. {
                    let answer = outbox
                        .submit(Op::EditTopic {
                            chat: Chat::GROUP,
                            thread_id: 10 + slot,
                            name: None,
                            icon_custom_emoji_id: Some(format!("{i}")),
                        })
                        .await;
                    if answer.await.is_err() {
                        return;
                    }
                }
            }));
        }
        tokio::time::sleep(ms(100)).await;
        let delete = waited(
            &outbox,
            Op::Delete {
                chat: Chat::GROUP,
                message_id: 77,
            },
        )
        .await;
        // Behind the eleven edits queued before it, one token each (48 s
        // measured), where the planner's order never sent it.
        assert!(delete <= Duration::from_secs(60), "{delete:?}");
        let create = waited(
            &outbox,
            Op::CreateTopic {
                chat: Chat::GROUP,
                name: "new".to_owned(),
                icon_custom_emoji_id: None,
            },
        )
        .await;
        assert!(create <= EDIT_BUCKET.refill_every, "{create:?}");
        for editor in editors {
            editor.abort();
        }
        handle.abort();
    }

    // ------------------------------------------------------------ TASK-068

    /// Ten status messages refreshed for good keep the group's budget busy:
    /// a new message still takes the next token of the group, not the fifth.
    #[tokio::test(start_paused = true)]
    async fn a_new_message_takes_the_groups_token_before_status_refreshes() {
        let fake = Fake::new(&[]);
        let (scheduler, outbox) = Scheduler::new(fake.clone(), Limits::default());
        let handle = tokio::spawn(scheduler.run());
        let refreshes = refresh_forever(&outbox, 10);
        tokio::time::sleep(Duration::from_secs(20)).await;
        for i in 0..6i64 {
            tokio::time::sleep(Duration::from_millis(5300)).await;
            let wait = waited(&outbox, send(i, &format!("m{i}"))).await;
            assert!(wait <= GROUP_BUCKET.refill_every, "m{i} waited {wait:?}");
        }
        assert!(
            refreshes.lock().map(|log| log.len()).unwrap_or(0) > 10,
            "refreshes went on meanwhile"
        );
        handle.abort();
    }

    /// A 429 halves the group's rate: the refused request goes when the
    /// pause ends, the next ones one token per 8 s instead of 4 s, and the
    /// rate comes back by a tenth a minute, full after five minutes.
    #[tokio::test(start_paused = true)]
    async fn a_429_halves_the_groups_rate_and_it_comes_back_slowly() {
        let fake = Fake::new(&[10]);
        let ops = (0..110).map(|i| (0, edit(i, "x"))).collect();
        let answers = run_timed(&fake, ops).await;
        assert!(answers.iter().all(|a| matches!(a, Some(Ok(_)))));
        let at: Vec<Duration> = fake.calls().iter().map(|call| call.at).collect();
        assert_eq!(
            at[..2],
            [ms(0), ms(10_000)],
            "the retry when the pause ends"
        );
        let gap = at[2] - at[1];
        assert!(
            (ms(7_900)..=ms(8_000)).contains(&gap),
            "half the rate after the 429: {gap:?}"
        );
        // Half the rate plus a tenth a minute: full five minutes after the
        // pause, 4 s a token from then.
        let full = ms(10_000) + Duration::from_secs(300);
        let later: Vec<Duration> = at
            .windows(2)
            .filter(|pair| pair[0] >= full)
            .map(|pair| pair[1] - pair[0])
            .collect();
        assert!(!later.is_empty(), "the run lasts past the recovery: {at:?}");
        assert!(
            later
                .iter()
                .all(|gap| *gap <= GROUP_BUCKET.refill_every + ms(1)),
            "full rate again: {later:?}"
        );
        let slow: Vec<Duration> = at
            .windows(2)
            .skip(1)
            .map(|pair| pair[1] - pair[0])
            .collect();
        assert!(
            slow.windows(2).all(|pair| pair[1] <= pair[0] + ms(1)),
            "the gaps only shrink: {slow:?}"
        );
    }

    /// TASK-078 review finding 1: two new messages of a mirror topic's own
    /// turn stream queued back to back (as `hand_mirror_op` makes them)
    /// would go as one, the second answered `Merged` without an id; the
    /// mirror turn marks the second one not `merge` while the first waits,
    /// and then each is a message of its own.
    #[tokio::test(start_paused = true)]
    async fn a_mirror_turn_message_not_merge_is_never_joined() {
        let mirror = |text: &str, merge: bool| Op::Stream {
            origin: None,
            chat: Chat::GROUP,
            thread_id: 1,
            text: text.to_owned(),
            html: None,
            rich: None,
            merge,
            restart: true,
            notify: false,
            into: None,
        };
        let long = "y".repeat(2000);
        for (merge, messages) in [(true, 1), (false, 2)] {
            let fake = Fake::new(&[]);
            let answers = run_timed(
                &fake,
                vec![(0, mirror("Looking.", true)), (600, mirror(&long, merge))],
            )
            .await;
            let sent = stream_times(&fake);
            assert_eq!(sent.len(), messages, "merge {merge}: {sent:?}");
            assert!(matches!(answers[0], Some(Ok(Outcome::Sent(_)))));
            if merge {
                assert_eq!(sent[0].0, format!("Looking.\n{long}"));
                assert!(matches!(answers[1], Some(Ok(Outcome::Merged))));
            } else {
                assert_eq!(sent[1].0, long);
                assert!(matches!(answers[1], Some(Ok(Outcome::Sent(_)))));
            }
        }
    }

    // ------------------------------------------------------------ TASK-075

    /// Records every op; refuses a rich one with a `RICH_MESSAGE_*` 400 when
    /// `refuse_rich`, HTML with `can't parse entities` when `bad_markup`,
    /// and answers the call of an index in `errors` with that error (429:
    /// `retry_after` 1 s). New messages get ids 1, 2, ... in order; a write
    /// into a message answers with that message.
    #[derive(Default)]
    struct RichFake {
        calls: Mutex<Vec<Op>>,
        refuse_rich: bool,
        bad_markup: bool,
        errors: Mutex<HashMap<usize, (i64, &'static str)>>,
        made: Mutex<i64>,
    }

    impl RichFake {
        fn refusing() -> Arc<Self> {
            Arc::new(Self {
                refuse_rich: true,
                ..Self::default()
            })
        }

        fn failing(errors: &[(usize, i64, &'static str)]) -> Arc<Self> {
            Arc::new(Self {
                errors: Mutex::new(
                    errors
                        .iter()
                        .map(|&(index, code, description)| (index, (code, description)))
                        .collect(),
                ),
                ..Self::default()
            })
        }

        fn calls(&self) -> Vec<Op> {
            self.calls.lock().map(|c| c.clone()).unwrap_or_default()
        }
    }

    impl Transport for RichFake {
        async fn execute(&self, op: &Op) -> Delivery {
            let index = {
                let mut calls = self.calls.lock().unwrap();
                calls.push(op.clone());
                calls.len() - 1
            };
            if let Some((code, description)) = self.errors.lock().unwrap().remove(&index) {
                return Err(match code {
                    429 => ApiError::RetryAfter(Duration::from_secs(1)),
                    code => ApiError::Telegram {
                        code,
                        description: description.to_owned(),
                    },
                });
            }
            let rich = rich_md(op).is_some();
            if rich && self.refuse_rich {
                return Err(ApiError::Telegram {
                    code: 400,
                    description: "Bad Request: RICH_MESSAGE_BLOCKS_TOO_MANY".to_owned(),
                });
            }
            let html = matches!(
                op,
                Op::Send { html: Some(_), .. } | Op::Stream { html: Some(_), .. }
            );
            if !rich && html && self.bad_markup {
                return Err(ApiError::Telegram {
                    code: 400,
                    description: "Bad Request: can't parse entities: x".to_owned(),
                });
            }
            let message_id = match op {
                Op::Stream { into: Some(id), .. } => *id,
                _ => {
                    let mut made = self.made.lock().unwrap();
                    *made += 1;
                    *made
                }
            };
            Ok(Outcome::Sent(Message {
                message_id,
                ..Message::default()
            }))
        }
    }

    /// The markdown an op goes with, when it goes rich.
    fn rich_md(op: &Op) -> Option<&str> {
        match op {
            Op::Send {
                rich: Some(rich), ..
            }
            | Op::Stream {
                rich: Some(rich), ..
            } => rich.markdown.as_deref(),
            _ => None,
        }
    }

    /// Each call as (rich markdown, text, html).
    fn rich_calls(fake: &RichFake) -> Vec<(Option<String>, String, Option<String>)> {
        fake.calls()
            .iter()
            .filter_map(|op| match op {
                Op::Send { text, html, .. } | Op::Stream { text, html, .. } => {
                    Some((rich_md(op).map(str::to_owned), text.clone(), html.clone()))
                }
                _ => None,
            })
            .collect()
    }

    fn rich(markdown: Option<&str>, before: &[&str]) -> Option<Box<Rich>> {
        Some(Box::new(Rich {
            markdown: markdown.map(str::to_owned),
            before: before
                .iter()
                .map(|text| ((*text).to_owned(), format!("<b>{text}</b>")))
                .collect(),
            file: None,
        }))
    }

    fn rich_send(markdown: Option<&str>, before: &[&str], text: &str) -> Op {
        Op::Send {
            origin: None,
            chat: Chat::GROUP,
            thread_id: Some(1),
            text: text.to_owned(),
            html: Some(format!("<b>{text}</b>")),
            rich: rich(markdown, before),
            reply_markup: Some(serde_json::json!({ "inline_keyboard": [] })),
            permission: false,
            reply_to: Some(9),
            notify: true,
        }
    }

    fn rich_stream(into: Option<i64>, markdown: Option<&str>, text: &str, merge: bool) -> Op {
        Op::Stream {
            origin: None,
            chat: Chat::GROUP,
            thread_id: 1,
            text: text.to_owned(),
            html: Some(format!("<b>{text}</b>")),
            rich: rich(markdown, &[]),
            merge,
            restart: false,
            notify: false,
            into,
        }
    }

    fn sent_id(delivery: Result<Delivery, oneshot::error::RecvError>) -> i64 {
        match delivery {
            Ok(Ok(Outcome::Sent(message))) => message.message_id,
            other => panic!("not sent: {other:?}"),
        }
    }

    /// (a) A refused rich answer goes as today's messages, in order; its
    /// sender gets the last one; only that one keeps the buttons and reply.
    #[tokio::test(start_paused = true)]
    async fn a_refused_rich_message_goes_as_its_html_messages_in_order() {
        let fake = RichFake::refusing();
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        let answer = outbox
            .submit(rich_send(Some("# md"), &["a", "b"], "c"))
            .await;
        drop(outbox);
        scheduler.run().await;
        assert_eq!(sent_id(answer.await), 3);
        let calls = rich_calls(&fake);
        assert_eq!(
            calls,
            [
                (
                    Some("# md".to_owned()),
                    "c".to_owned(),
                    Some("<b>c</b>".to_owned())
                ),
                (None, "a".to_owned(), Some("<b>a</b>".to_owned())),
                (None, "b".to_owned(), Some("<b>b</b>".to_owned())),
                (None, "c".to_owned(), Some("<b>c</b>".to_owned())),
            ]
        );
        let ops = fake.calls();
        for part in &ops[1..3] {
            assert!(matches!(
                part,
                Op::Send {
                    reply_markup: None,
                    reply_to: None,
                    ..
                }
            ));
        }
        assert!(matches!(
            &ops[3],
            Op::Send {
                reply_markup: Some(_),
                reply_to: Some(9),
                ..
            }
        ));
    }

    /// (b) A refused rich write goes as one HTML write, and later rich
    /// writes of that message go as HTML at once.
    #[tokio::test(start_paused = true)]
    async fn a_message_whose_rich_write_was_refused_is_written_as_html() {
        let fake = RichFake::refusing();
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        let running = tokio::spawn(scheduler.run());
        let first = outbox
            .submit(rich_stream(Some(5), Some("md 1"), "one", true))
            .await;
        assert_eq!(sent_id(first.await), 5);
        let second = outbox
            .submit(rich_stream(Some(5), Some("md 2"), "two", true))
            .await;
        assert_eq!(sent_id(second.await), 5);
        drop(outbox);
        running.await.unwrap();
        let calls = rich_calls(&fake);
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert_eq!(calls[0].0.as_deref(), Some("md 1"));
        assert_eq!((calls[1].0.as_deref(), calls[1].1.as_str()), (None, "one"));
        assert_eq!((calls[2].0.as_deref(), calls[2].1.as_str()), (None, "two"));
    }

    /// (c) A new message whose rich send was refused went as HTML: its
    /// later writes go as HTML at once.
    #[tokio::test(start_paused = true)]
    async fn a_new_message_sent_as_html_after_a_refusal_is_written_as_html() {
        let fake = RichFake::refusing();
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        let running = tokio::spawn(scheduler.run());
        let made = outbox
            .submit(rich_stream(None, Some("md 1"), "one", false))
            .await;
        let id = sent_id(made.await);
        let write = outbox
            .submit(rich_stream(Some(id), Some("md 2"), "two", true))
            .await;
        assert_eq!(sent_id(write.await), id);
        drop(outbox);
        running.await.unwrap();
        let calls = rich_calls(&fake);
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert!(calls[0].0.is_some());
        assert!(calls[1].0.is_none() && calls[2].0.is_none(), "{calls:?}");
        assert!(matches!(fake.calls()[2], Op::Stream { into: Some(i), .. } if i == id));
    }

    /// (d) An error of the target is no refusal of the rich form: no
    /// fallback, the sender gets it.
    #[tokio::test(start_paused = true)]
    async fn a_target_error_of_a_rich_write_is_answered_as_it_is() {
        for description in [
            "Bad Request: message is not modified",
            "Bad Request: message to edit not found",
        ] {
            let fake = RichFake::failing(&[(0, 400, description)]);
            let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
            let write = outbox
                .submit(rich_stream(Some(5), Some("md"), "one", true))
                .await;
            drop(outbox);
            scheduler.run().await;
            assert!(
                matches!(write.await, Ok(Err(ApiError::Telegram { code: 400, .. }))),
                "{description}"
            );
            assert_eq!(fake.calls().len(), 1, "{description}");
        }
    }

    /// (e) After a refused rich form, HTML Telegram cannot parse still goes
    /// as plain text.
    #[tokio::test(start_paused = true)]
    async fn a_refused_rich_message_still_falls_back_to_plain_text() {
        let fake = Arc::new(RichFake {
            refuse_rich: true,
            bad_markup: true,
            ..RichFake::default()
        });
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        let answer = outbox.submit(rich_send(Some("md"), &[], "c")).await;
        drop(outbox);
        scheduler.run().await;
        assert_eq!(sent_id(answer.await), 1);
        let calls = rich_calls(&fake);
        assert_eq!(
            calls,
            [
                (
                    Some("md".to_owned()),
                    "c".to_owned(),
                    Some("<b>c</b>".to_owned())
                ),
                (None, "c".to_owned(), Some("<b>c</b>".to_owned())),
                (None, "c".to_owned(), None),
            ]
        );
    }

    /// (f) A 429 on a part puts it back at the head: the order holds.
    #[tokio::test(start_paused = true)]
    async fn a_flood_wait_on_a_part_keeps_the_order() {
        let fake = Arc::new(RichFake {
            refuse_rich: true,
            errors: Mutex::new([(2, (429, ""))].into_iter().collect()),
            ..RichFake::default()
        });
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        let answer = outbox.submit(rich_send(Some("md"), &["a", "b"], "c")).await;
        drop(outbox);
        scheduler.run().await;
        assert_eq!(sent_id(answer.await), 3);
        let texts: Vec<String> = rich_calls(&fake)
            .into_iter()
            .skip(1)
            .map(|(_, text, _)| text)
            .collect();
        assert_eq!(texts, ["a", "b", "b", "c"]);
    }

    /// (g) A job without markdown but with earlier messages (a view without
    /// rich messages) goes as today's messages without a rich attempt.
    #[tokio::test(start_paused = true)]
    async fn a_job_without_markdown_goes_as_its_messages_at_once() {
        let fake = RichFake::refusing();
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        let answer = outbox.submit(rich_send(None, &["a", "b"], "c")).await;
        drop(outbox);
        scheduler.run().await;
        assert_eq!(sent_id(answer.await), 3);
        let calls = rich_calls(&fake);
        assert!(
            calls
                .iter()
                .all(|(rich, _, html)| rich.is_none() && html.is_some())
        );
        let texts: Vec<&str> = calls.iter().map(|(_, text, _)| text.as_str()).collect();
        assert_eq!(texts, ["a", "b", "c"]);
    }

    /// (h) Writes into one message joined: the newest rich form goes.
    #[tokio::test(start_paused = true)]
    async fn joined_writes_into_a_message_go_with_the_newest_rich_form() {
        let fake = Arc::new(RichFake::default());
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        let first = outbox
            .submit(rich_stream(Some(5), Some("md 1"), "one", true))
            .await;
        let second = outbox
            .submit(rich_stream(Some(5), Some("md 2"), "one two", true))
            .await;
        drop(outbox);
        scheduler.run().await;
        assert_eq!(sent_id(first.await), 5);
        assert!(matches!(second.await, Ok(Ok(Outcome::Merged))));
        let calls = rich_calls(&fake);
        assert_eq!(
            calls,
            [(
                Some("md 2".to_owned()),
                "one two".to_owned(),
                Some("<b>one two</b>".to_owned())
            )]
        );
    }

    /// (i) Two new rich lines joined: their markdown blocks one below the
    /// other; with one of them not rich, the message goes as HTML.
    #[tokio::test(start_paused = true)]
    async fn joined_new_lines_are_rich_only_when_both_are() {
        for (second, want) in [(Some("B"), Some("A\n\nB")), (None, None)] {
            let fake = Arc::new(RichFake::default());
            let (scheduler, outbox) = Scheduler::new(fake.clone(), Limits::default());
            let first = outbox.submit(rich_stream(None, Some("A"), "a", true)).await;
            let next = outbox.submit(rich_stream(None, second, "b", true)).await;
            drop(outbox);
            scheduler.run().await;
            assert_eq!(sent_id(first.await), 1);
            assert!(matches!(next.await, Ok(Ok(Outcome::Merged))));
            let calls = rich_calls(&fake);
            assert_eq!(
                calls,
                [(
                    want.map(str::to_owned),
                    "a\nb".to_owned(),
                    Some("<b>a</b>\n<b>b</b>".to_owned())
                )],
                "{second:?}"
            );
        }
    }

    /// (k) A part of a stream answer Telegram did not take (not a 4xx)
    /// breaks the stream: the rest is dropped, the sender gets no answer.
    #[tokio::test(start_paused = true)]
    async fn a_failed_part_of_a_stream_answer_breaks_its_stream() {
        let fake = Arc::new(RichFake {
            refuse_rich: true,
            errors: Mutex::new([(1, (502, "Bad Gateway"))].into_iter().collect()),
            ..RichFake::default()
        });
        let (scheduler, outbox) = Scheduler::new(fake.clone(), BucketConfig::default());
        let answer = Op::Stream {
            origin: None,
            chat: Chat::GROUP,
            thread_id: 1,
            text: "c".to_owned(),
            html: Some("<b>c</b>".to_owned()),
            rich: rich(Some("md"), &["a", "b"]),
            merge: false,
            restart: true,
            notify: true,
            into: None,
        };
        let answer = outbox.submit(answer).await;
        drop(outbox);
        scheduler.run().await;
        assert!(answer.await.is_err(), "closed without an answer");
        let ops = fake.calls();
        assert_eq!(ops.len(), 2, "{ops:?}");
        assert!(matches!(&ops[1], Op::Stream { text, restart: true, .. } if text == "a"));
    }
    #[tokio::test(start_paused = true)]
    async fn chatless_429_must_also_stop_chat_attempts() {
        let fake = ChatFlood::once(None, LONG_PAUSE);
        let outbox = Outbox::per_chat(fake.clone(), Limits::default(), Limits::private());
        let first = outbox
            .submit(Op::AnswerCallback {
                query_id: "q".into(),
                text: None,
            })
            .await;
        tokio::time::timeout(Duration::from_secs(1), fake.refused.notified())
            .await
            .unwrap();
        assert_eq!(fake.at(None), [Duration::ZERO]);
        assert!(fake.refusal.lock().unwrap().is_none());
        let chats = [
            Chat::GROUP,
            Chat::Private(crate::hub::chat::PrivateChat::of_user(7)),
        ];
        let mut sent = Vec::new();
        for chat in chats {
            sent.push(outbox.submit(send_in(chat, "later")).await);
        }
        assert!(matches!(first.await, Ok(Ok(Outcome::Done))));
        for rx in sent {
            assert!(matches!(rx.await, Ok(Ok(Outcome::Sent(_)))));
        }
        let times = chats.map(|c| fake.at(Some(c)));

        assert!(
            times.iter().all(|t| t.len() == 1 && t[0] >= LONG_PAUSE),
            "calls escaped wider pause"
        );
    }

    #[tokio::test]
    async fn physical_http_counts_rich_parts_lost_reply_and_markup_retries_once() {
        use crate::hub::api::{http_answer, recording_server, test_api};
        let refused = |description: &str| {
            http_answer(
                "400 Bad Request",
                "",
                &serde_json::to_vec(
                    &serde_json::json!({"ok":false,"error_code":400,"description":description}),
                )
                .unwrap(),
            )
        };
        let ok = || http_answer("200 OK", "", br#"{"ok":true,"result":{"message_id":8}}"#);
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let (url, seen) = recording_server(
            vec![
                refused("Bad Request: message to be replied not found"),
                refused("Bad Request: RICH_MESSAGE_BLOCKS_TOO_MANY"),
                ok(),
                refused("Bad Request: can't parse entities: invalid"),
                ok(),
            ],
            bodies.clone(),
        )
        .await;
        let api = Arc::new(test_api(&url));
        let (worker, outbox) = Scheduler::new(
            api.clone(),
            BucketConfig {
                min_gap: Duration::ZERO,
                ..BucketConfig::default()
            },
        );
        let mut op = rich_send(Some("md"), &["first"], "last");
        if let Op::Send { reply_to, .. } = &mut op {
            *reply_to = None;
        }
        op.set_origin(Some(AnswerOrigin {
            place: Place::topic(Chat::GROUP, 1),
            id: 3,
        }));
        let answer = outbox.submit(op).await;
        drop(outbox);
        worker.run().await;
        assert_eq!(sent_id(answer.await), 8);
        assert_eq!(seen.lock().unwrap().len(), 5);
        assert_eq!(
            api.gate.count(Method::SendRichMessage, Class::Group),
            (2, 1)
        );
        assert_eq!(api.gate.count(Method::SendMessage, Class::Group), (3, 1));
        let bodies: Vec<Value> = bodies
            .lock()
            .unwrap()
            .iter()
            .map(|b| serde_json::from_slice(b).unwrap())
            .collect();
        assert_eq!(bodies[0]["reply_parameters"]["message_id"], 3);
        assert!(
            bodies[1..]
                .iter()
                .all(|body| body.get("reply_parameters").is_none())
        );
        assert_eq!(bodies[2]["text"], "<b>first</b>");
        assert_eq!(bodies[3]["parse_mode"], "HTML");
        assert_eq!(bodies[4]["text"], "last");
        assert!(bodies[4].get("parse_mode").is_none());
    }

    #[tokio::test]
    async fn physical_lookup_winning_after_pick_spends_no_send_token_and_no_http() {
        use crate::hub::api::{http_answer, recording_server, test_api};
        let ok = http_answer(
            "200 OK",
            "",
            br#"{"ok":true,"result":{"type":"supergroup"}}"#,
        );
        let (url, seen) = recording_server(vec![ok], Default::default()).await;
        let api = Arc::new(test_api(&url));
        let (mut scheduler, outbox) = Scheduler::new(api.clone(), Limits::default());
        let mut answer = outbox.submit(send(1, "queued")).await;
        let job = scheduler.rx.recv().await.unwrap();
        scheduler.enqueue(job);
        let Pick::Now(lane) = scheduler.pick(Instant::now()) else {
            panic!("initially ready")
        };
        api.get_chat(Chat::GROUP).await.unwrap();
        scheduler.dispatch(lane).await;
        assert_eq!(scheduler.bucket.last_take, None);
        assert!(matches!(scheduler.pick(Instant::now()),Pick::At(at) if at > Instant::now()));
        assert_eq!(scheduler.message.len(), 1);
        assert!(matches!(
            answer.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(api.gate.count(Method::GetChat, Class::Group).0, 1);
        assert_eq!(api.gate.count(Method::SendMessage, Class::Group).0, 0);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn diagnostic_depth_counts_waiters_and_parts_not_retries_or_other_chats() {
        #[derive(Default)]
        struct Trace(Mutex<Vec<usize>>);
        impl Transport for Trace {
            async fn execute(&self, op: &Op) -> Delivery {
                let mut trace = self.0.lock().unwrap();
                trace.push(current_depth(op.chat()).unwrap());
                if trace.len() == 1 {
                    return Err(ApiError::RetryAfter(Duration::from_secs(12)));
                }
                Ok(Outcome::Sent(Message::default()))
            }
        }
        let trace = Arc::new(Trace::default());
        let (worker, queue) = Scheduler::new(trace.clone(), Limits::default());
        let local = queue.waiting(Some(Chat::GROUP));
        let other = queue.waiting(Some(private()));
        let first = queue.submit(line(1, "a")).await;
        let merged = queue.submit(line(1, "b")).await;
        let parts = queue.submit(rich_send(None, &["p"], "q")).await;
        assert_eq!(local.depth(), 4);
        drop(queue);
        worker.run().await;
        assert!(matches!(first.await, Ok(Ok(Outcome::Sent(_)))));
        assert!(matches!(merged.await, Ok(Ok(Outcome::Merged))));
        parts.await.unwrap().unwrap();
        assert_eq!(*trace.0.lock().unwrap(), [4, 4, 3, 2]);
        assert_eq!(local.depth(), 1);
        assert_eq!(other.depth(), 1);
        let capacity = local.capacity.clone();
        drop((local, other));
        assert!(capacity.used.lock().unwrap().backlog.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn physical_fake_skips_cancelled_coalesced_and_layout_only_work() {
        let fake = Fake::new(&[]);
        let (worker, queue) = Scheduler::new(fake.clone(), BucketConfig::default());
        let gate = worker.gate.clone();
        let first = queue.submit(edit(2, "old")).await;
        let second = queue.submit(edit(2, "new")).await;
        let status = LiveText::new("cancelled".into(), Value::Null);
        status.cancel();
        let cancelled = queue.submit_status(send(3, "stale"), status).await;
        let parts = queue.submit(rich_send(None, &["a"], "b")).await;
        drop(queue);
        worker.run().await;
        assert!(matches!(first.await, Ok(Ok(Outcome::Superseded))));
        assert!(matches!(cancelled.await, Ok(Ok(Outcome::Superseded))));
        second.await.unwrap().unwrap();
        parts.await.unwrap().unwrap();
        assert_eq!(fake.calls().len(), 3);
        assert_eq!(gate.count(Method::EditMessageText, Class::Group).0, 1);
        assert_eq!(gate.count(Method::SendMessage, Class::Group).0, 2);
    }
}
