//! Physical Telegram attempts. One lock for the final check, aggregate
//! debit and accounting; never held over I/O. A scheduler's readiness
//! check is advisory: another producer can win the same interval.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until};

use super::api::ApiError;
use super::chat::{Chat, GroupChat};
use super::config::FloodScope;
use super::scheduler::{Bucket, BucketConfig, Limits};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct BotKey(pub u64);

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) enum Method {
    GetMe,
    GetChatMember,
    GetChat,
    LeaveChat,
    GetUpdates,
    SendMessage,
    SendRichMessage,
    EditMessageText,
    SendDocument,
    SendPhoto,
    SendMediaGroup,
    GetFile,
    Download,
    SetMessageReaction,
    PinChatMessage,
    UnpinChatMessage,
    DeleteMessage,
    AnswerCallbackQuery,
    CreateForumTopic,
    EditForumTopic,
    DeleteForumTopic,
    GetForumTopicIconStickers,
}

impl Method {
    pub fn name(self) -> &'static str {
        match self {
            Self::GetMe => "getMe",
            Self::GetChatMember => "getChatMember",
            Self::GetChat => "getChat",
            Self::LeaveChat => "leaveChat",
            Self::GetUpdates => "getUpdates",
            Self::SendMessage => "sendMessage",
            Self::SendRichMessage => "sendRichMessage",
            Self::EditMessageText => "editMessageText",
            Self::SendDocument => "sendDocument",
            Self::SendPhoto => "sendPhoto",
            Self::SendMediaGroup => "sendMediaGroup",
            Self::GetFile => "getFile",
            Self::Download => "download",
            Self::SetMessageReaction => "setMessageReaction",
            Self::PinChatMessage => "pinChatMessage",
            Self::UnpinChatMessage => "unpinChatMessage",
            Self::DeleteMessage => "deleteMessage",
            Self::AnswerCallbackQuery => "answerCallbackQuery",
            Self::CreateForumTopic => "createForumTopic",
            Self::EditForumTopic => "editForumTopic",
            Self::DeleteForumTopic => "deleteForumTopic",
            Self::GetForumTopicIconStickers => "getForumTopicIconStickers",
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash, Debug)]
pub(super) enum Class {
    Private,
    Group,
    #[default]
    None,
}

impl From<Option<Chat>> for Class {
    fn from(chat: Option<Chat>) -> Self {
        match chat {
            Some(Chat::Private(_)) => Self::Private,
            Some(Chat::Group(_)) => Self::Group,
            None => Self::None,
        }
    }
}

#[derive(Clone, Copy, Default)]
pub struct Queue {
    pub depth: usize,
    // Only a label. A callback goes to a query, never to its source chat.
    pub(super) source: Class,
}

#[derive(Clone, Copy)]
pub(super) struct Attempt {
    bot: BotKey,
    method: Method,
    chat: Option<Chat>,
    class: Class,
    depth: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Scope {
    Bot(BotKey),
    Chat(BotKey, Chat),
    Forum(GroupChat),
}

impl Scope {
    fn budget(bot: BotKey, chat: Chat) -> Self {
        match chat {
            Chat::Group(group) => Self::Forum(group),
            Chat::Private(_) => Self::Chat(bot, chat),
        }
    }
}

#[derive(Default)]
struct Count {
    attempts: u64,
    depth: usize,
}

struct State {
    policy: FloodScope,
    group: Option<BucketConfig>,
    private: Option<BucketConfig>,
    budgets: HashMap<Scope, Bucket>,
    // An unrepresentable wait is a hold, never an instant retry.
    pauses: HashMap<Scope, Option<Instant>>,
    counts: HashMap<(BotKey, Method, Class), Count>,
}

#[derive(Clone)]
pub(super) struct Gate {
    bot: BotKey,
    shared: Arc<Mutex<State>>,
}

pub(super) struct Ready {
    pub at: Instant,
    pub paused: bool,
    pub refill_per_min: f64,
}

const RECHECK: Duration = Duration::from_secs(86_400);

impl State {
    fn ready(&mut self, bot: BotKey, chat: Option<Chat>, now: Instant) -> Ready {
        let mut at = now;
        let mut apply = |scope| {
            if let Some(deadline) = self.pauses.get(&scope) {
                at = at.max(deadline.unwrap_or(now + RECHECK));
            }
        };
        apply(Scope::Bot(bot));
        if let Some(chat) = chat {
            apply(Scope::Chat(bot, chat));
            if let Chat::Group(group) = chat {
                apply(Scope::Forum(group));
            }
        }
        let paused = at > now;
        let mut refill_per_min = 0.0;
        if let Some(bucket) = chat.and_then(|key| self.budgets.get_mut(&Scope::budget(bot, key))) {
            at = at.max(bucket.ready_at(now));
            refill_per_min = bucket.refill_per_min();
        }
        Ready {
            at,
            paused,
            refill_per_min,
        }
    }

    fn extend(&mut self, scope: Scope, until: Option<Instant>) -> Option<Instant> {
        let end = self.pauses.entry(scope).or_insert(until);
        *end = end.zip(until).map(|(a, b)| a.max(b));
        *end
    }
}

impl Gate {
    pub fn new(bot: BotKey, policy: FloodScope, group: Limits, private: Limits) -> Self {
        Self {
            bot,
            shared: Arc::new(Mutex::new(State {
                policy,
                group: group.group,
                private: private.group,
                budgets: HashMap::new(),
                pauses: HashMap::new(),
                counts: HashMap::new(),
            })),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Scheduler test configurations may disable the aggregate. Never
    /// replace a bucket that has already admitted a bootstrap call.
    pub fn configure(&self, group: Limits, private: Limits) {
        let mut state = self.state();
        state.group = group.group;
        state.private = private.group;
    }

    pub fn ready(&self, chat: Option<Chat>, now: Instant) -> Ready {
        self.state().ready(self.bot, chat, now)
    }

    pub fn start(
        &self,
        method: Method,
        chat: Option<Chat>,
        queue: Queue,
    ) -> Result<Attempt, ApiError> {
        let mut state = self.state();
        let now = Instant::now();
        let ready = state.ready(self.bot, chat, now);
        if ready.at > now {
            return Err(ApiError::Deferred(ready.at));
        }
        if let Some(chat) = chat {
            let config = if chat.is_private() {
                state.private
            } else {
                state.group
            };
            if let Some(config) = config {
                state
                    .budgets
                    .entry(Scope::budget(self.bot, chat))
                    .or_insert_with(|| Bucket::new(config, now))
                    .take(now);
            }
        }
        let attempt = Attempt {
            bot: self.bot,
            method,
            chat,
            class: if method == Method::AnswerCallbackQuery {
                queue.source
            } else {
                chat.into()
            },
            depth: queue.depth.max(1),
        };
        let count = state
            .counts
            .entry((attempt.bot, attempt.method, attempt.class))
            .or_default();
        count.attempts = count.attempts.saturating_add(1);
        count.depth = attempt.depth;
        Ok(attempt)
    }

    pub fn pause(&self, attempt: Attempt, wait: Duration) {
        let mut state = self.state();
        let now = Instant::now();
        let until = now.checked_add(wait.max(Duration::from_secs(1)));
        let scope = match (state.policy, attempt.chat) {
            (FloodScope::Auto, Some(chat)) => Scope::Chat(attempt.bot, chat),
            _ => Scope::Bot(attempt.bot),
        };
        let mut end = state.extend(scope, until);
        if let Some(Chat::Group(group)) = attempt.chat {
            end = state.extend(Scope::Forum(group), end);
        }
        if let Some(bucket) = attempt
            .chat
            .and_then(|chat| state.budgets.get_mut(&Scope::budget(attempt.bot, chat)))
        {
            bucket.slow_down(end.unwrap_or(now + RECHECK));
        }
    }

    #[cfg(test)]
    pub fn count(&self, method: Method, class: Class) -> (u64, usize) {
        self.state()
            .counts
            .get(&(self.bot, method, class))
            .map_or((0, 0), |c| (c.attempts, c.depth))
    }
}

/// Network workers park the original job, not a future holding the worker.
/// The delayed list is bounded by the input capacity. A closed input still
/// drains accepted work. Earliest deadline first, FIFO for ties.
pub(super) struct Pending<T> {
    jobs: mpsc::Receiver<T>,
    later: Vec<(Instant, T)>,
    open: bool,
}

impl<T> Pending<T> {
    pub fn new(jobs: mpsc::Receiver<T>) -> Self {
        Self {
            jobs,
            later: Vec::new(),
            open: true,
        }
    }

    pub fn defer(&mut self, at: Instant, job: T) {
        self.later.push((at, job));
    }

    pub fn depth(&self) -> usize {
        self.jobs.len() + self.later.len()
    }

    pub async fn next(&mut self) -> Option<T> {
        loop {
            let Some((index, &(at, _))) =
                self.later.iter().enumerate().min_by_key(|(_, (at, _))| *at)
            else {
                return self.jobs.recv().await;
            };
            tokio::select! {
                biased;
                () = sleep_until(at) => return Some(self.later.remove(index).1),
                next = self.jobs.recv(), if self.open && self.later.len() < self.jobs.max_capacity() => match next {
                    Some(job) => return Some(job),
                    None => self.open = false,
                }
            }
        }
    }
}

/// A locally denied attempt already has an absolute wakeup. A test
/// transport may only report a relative 429. Neither is a failed file.
pub(super) fn retry_at(error: &ApiError) -> Option<Instant> {
    match error {
        ApiError::Deferred(at) => Some(*at),
        ApiError::RetryAfter(wait) => {
            let now = Instant::now();
            Some(
                now.checked_add((*wait).max(Duration::from_secs(1)))
                    .unwrap_or(now + RECHECK),
            )
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::chat::PrivateChat;

    #[tokio::test(start_paused = true)]
    async fn physical_admission_is_atomic_and_scope_is_not_inferred_from_duration() {
        let gate = Gate::new(
            BotKey(1),
            FloodScope::Auto,
            Limits::default(),
            Limits::private(),
        );
        let second = Gate {
            bot: BotKey(2),
            shared: gate.shared.clone(),
        };
        let chat = Some(Chat::GROUP);
        let other = Some(Chat::Private(PrivateChat::of_user(7)));
        let q = Queue {
            depth: 4,
            ..Default::default()
        };
        let start = Instant::now();
        assert_eq!(gate.ready(chat, start).at, start);
        assert_eq!(second.ready(chat, start).at, start);
        let first = gate.start(Method::GetChat, chat, q).unwrap();
        assert!(
            matches!(second.start(Method::EditForumTopic, chat, q), Err(ApiError::Deferred(at)) if at > start)
        );
        assert_eq!(second.count(Method::EditForumTopic, Class::Group), (0, 0));
        assert_eq!(gate.count(Method::GetChat, Class::Group), (1, 4));
        let sent = gate.start(Method::GetUpdates, None, q).unwrap();
        gate.pause(first, Duration::from_secs(33_264));
        assert!(gate.start(Method::SendMessage, other, q).is_ok());
        let callback = Queue {
            source: Class::Group,
            depth: 2,
        };
        assert!(
            gate.start(Method::AnswerCallbackQuery, None, callback)
                .is_ok()
        );
        assert_eq!(
            gate.count(Method::AnswerCallbackQuery, Class::Group),
            (1, 2)
        );
        gate.pause(sent, Duration::from_secs(45));
        assert_eq!(gate.ready(other, start).at, start + Duration::from_secs(45));
        assert_eq!(
            gate.ready(chat, start).at,
            start + Duration::from_secs(33_264)
        );
        assert_eq!(
            second.ready(chat, start).at,
            start + Duration::from_secs(33_264)
        );
        assert!(second.start(Method::GetMe, None, q).is_ok());
        assert!(gate.start(Method::GetMe, None, q).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn physical_bot_policy_never_shortens_a_wider_pause() {
        let gate = Gate::new(
            BotKey(1),
            FloodScope::Bot,
            Limits::default(),
            Limits::private(),
        );
        let q = Queue::default();
        let group = gate.start(Method::LeaveChat, Some(Chat::GROUP), q).unwrap();
        let file = gate.start(Method::GetFile, None, q).unwrap();
        let start = Instant::now();
        gate.pause(group, Duration::from_secs(33_264));
        gate.pause(file, Duration::from_secs(1));
        let other = Some(Chat::Private(PrivateChat::of_user(2)));
        for chat in [None, Some(Chat::GROUP), other] {
            assert_eq!(
                gate.ready(chat, start).at,
                start + Duration::from_secs(33_264)
            );
        }
        tokio::time::advance(Duration::from_secs(33_264)).await;
        assert!(gate.start(Method::SendDocument, other, q).is_ok());
        assert!(gate.start(Method::SendMediaGroup, other, q).is_err());
    }
}
