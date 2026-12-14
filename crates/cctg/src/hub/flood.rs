//! Physical Telegram attempts. One lock for the final check, aggregate
//! debit and accounting; never held over I/O. A scheduler's readiness
//! check is advisory: another producer can win the same interval.

mod diagnostics;
#[cfg(test)]
#[path = "flood/tests.rs"]
mod durable_tests;
mod health;
mod store;

pub(super) use diagnostics::{Label, WaitSource};

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

// Includes two keys per forum, chat gaps, active requests and the
// conservative catch-all. Never evict a live restriction to make room.
const MAX_KEYS: usize = 1024;
const REVISIT: Duration = Duration::from_secs(1);
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until};

use super::api::ApiError;
use super::chat::{Chat, GroupChat};
use super::config::FloodScope;
use super::scheduler::{Bucket, BucketConfig, Limits};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
    // Dense indices for the diagnostic ring, in declaration order.
    const ALL: [Self; Self::GetForumTopicIconStickers as usize + 1] = [
        Self::GetMe,
        Self::GetChatMember,
        Self::GetChat,
        Self::LeaveChat,
        Self::GetUpdates,
        Self::SendMessage,
        Self::SendRichMessage,
        Self::EditMessageText,
        Self::SendDocument,
        Self::SendPhoto,
        Self::SendMediaGroup,
        Self::GetFile,
        Self::Download,
        Self::SetMessageReaction,
        Self::PinChatMessage,
        Self::UnpinChatMessage,
        Self::DeleteMessage,
        Self::AnswerCallbackQuery,
        Self::CreateForumTopic,
        Self::EditForumTopic,
        Self::DeleteForumTopic,
        Self::GetForumTopicIconStickers,
    ];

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
    started: Instant,
    bot: BotKey,
    method: Method,
    chat: Option<Chat>,
    class: Class,
    depth: usize,
    recent: diagnostics::Snapshot,
    pub(super) wait_source: WaitSource,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
enum Scope {
    All,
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

#[cfg(test)]
#[derive(Default)]
struct Count {
    attempts: u64,
    depth: usize,
}

#[derive(Clone, Copy)]
pub(super) enum PausePhase {
    Headers,
    FinishBody,
    Standalone,
}

struct State {
    policy: FloodScope,
    group: Option<BucketConfig>,
    private: Option<BucketConfig>,
    budgets: HashMap<Scope, Bucket>,
    idle: HashMap<Scope, Instant>,
    gaps: HashMap<Scope, Option<Instant>>,
    store: Option<store::Ledger>,
    failed: bool,
    verifying: bool,
    unchecked: HashSet<GroupChat>,
    reservations: Arc<tokio::sync::Mutex<()>>,
    // An unrepresentable wait is a hold, never an instant retry.
    pauses: HashMap<Scope, Option<Instant>>,
    // One entry per affected scope, bounded by live HTTP responses, not timers.
    pending_bodies: HashMap<Scope, usize>,
    health: health::Health,
    recent: diagnostics::Recent,
    #[cfg(test)]
    counts: HashMap<(BotKey, Method, Class), Count>,
}

#[derive(Clone)]
pub(super) struct Gate {
    bot: BotKey,
    shared: Arc<Mutex<State>>,
}

impl std::fmt::Debug for Gate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Gate(..)")
    }
}

/// A read of one explicitly selected destination. Never confuse the
/// scheduler's next check (which includes pacing) with a Telegram expiry.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Hold {
    Untrusted,
    Verification,
    Committing,
    Telegram(Instant),
}

pub(super) struct Ready {
    pub at: Instant,
    pub hold: Option<Hold>,
    pub refill_per_min: f64,
}

const RECHECK: Duration = Duration::from_secs(86_400);

impl State {
    fn fail(&mut self) {
        if !self.failed {
            tracing::error!(
                "Telegram cooldown state unavailable; requests blocked until state recovery and restart"
            );
            self.failed = true;
            self.health.changes.send_replace(());
        }
    }

    fn prune(&mut self, now: Instant) {
        self.recent.prune(now);
        self.pauses.retain(|scope, at| {
            if let Some(end) = *at
                && end <= now
            {
                self.health.remember(*scope, end);
                return false;
            }
            true
        });
        self.gaps.retain(|_, at| at.is_none_or(|at| at > now));
        self.idle.retain(|scope, at| {
            if *at > now {
                return true;
            }
            self.budgets.remove(scope);
            false
        });
    }

    fn restrictions(
        &self,
        bot: BotKey,
        chat: Option<Chat>,
        now: Instant,
        check: bool,
    ) -> (Instant, Option<Hold>) {
        let mut at = now;
        let mut hold = None;
        if self.failed {
            at = now + RECHECK;
            hold = Some(Hold::Untrusted);
        } else if self
            .store
            .as_ref()
            .is_some_and(|store| !store.trustworthy(now))
        {
            at = now + REVISIT;
            hold = Some(Hold::Untrusted);
        } else if !check
            && (self.verifying
                || matches!(chat, Some(Chat::Group(g)) if self.unchecked.contains(&g)))
        {
            at = now + REVISIT;
            hold = Some(Hold::Verification);
        }
        let mut apply = |scope| {
            if self.pending_bodies.contains_key(&scope)
                || self
                    .store
                    .as_ref()
                    .is_some_and(|store| store.committing_pause(scope))
            {
                at = at.max(now + REVISIT);
                hold.get_or_insert(Hold::Committing);
            }
            if let Some(deadline) = self.pauses.get(&scope) {
                at = at.max(deadline.unwrap_or(now + RECHECK));
                match *deadline {
                    None => hold = Some(Hold::Untrusted),
                    Some(end) if end > now && hold != Some(Hold::Untrusted) => {
                        hold = Some(Hold::Telegram(match hold {
                            Some(Hold::Telegram(prev)) => end.max(prev),
                            _ => end,
                        }));
                    }
                    _ => {}
                }
            }
        };
        apply(Scope::All);
        apply(Scope::Bot(bot));
        if let Some(chat) = chat {
            apply(Scope::Chat(bot, chat));
            if let Chat::Group(group) = chat {
                apply(Scope::Forum(group));
            }
        }
        if let Some(gap) = chat.and_then(|key| self.gaps.get(&Scope::budget(bot, key))) {
            if gap.is_none() {
                hold = Some(Hold::Untrusted);
            }
            at = at.max(gap.unwrap_or(now + RECHECK));
        }
        (at, hold)
    }

    fn ready(&mut self, bot: BotKey, chat: Option<Chat>, now: Instant, check: bool) -> Ready {
        let (mut at, hold) = self.restrictions(bot, chat, now, check);
        let mut refill_per_min = 0.0;
        if let Some(bucket) = chat.and_then(|key| self.budgets.get_mut(&Scope::budget(bot, key))) {
            at = at.max(bucket.ready_at(now));
            refill_per_min = bucket.refill_per_min();
        }
        Ready {
            at,
            hold,
            refill_per_min,
        }
    }

    fn record(&mut self, scope: Scope, gap: bool, now: Instant, at: Option<Instant>) -> bool {
        if let Some(store) = &mut self.store
            && !store.record(scope, gap, now, at)
        {
            let end = store.collapse(at, now);
            self.pauses.clear();
            self.gaps.clear();
            self.extend(Scope::All, end);
            return false;
        }
        true
    }

    fn extend(&mut self, scope: Scope, until: Option<Instant>) -> Option<Instant> {
        let end = self.pauses.entry(scope).or_insert(until);
        self.health.changes.send_replace(());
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
                idle: HashMap::new(),
                gaps: HashMap::new(),
                store: None,
                failed: false,
                verifying: false,
                unchecked: HashSet::new(),
                reservations: Arc::default(),
                pauses: HashMap::new(),
                pending_bodies: HashMap::new(),
                health: health::Health::default(),
                recent: diagnostics::Recent::new(),
                #[cfg(test)]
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
        self.state().ready(self.bot, chat, now, false)
    }

    pub fn failed(&self) -> bool {
        self.state().failed
    }

    pub fn label(&self, chat: Option<Chat>) -> Label {
        diagnostics::label(self.bot, chat)
    }

    pub fn bot_key(&self) -> BotKey {
        self.bot
    }

    pub fn matches(&self, id: i64) -> bool {
        id > 0 && id as u64 == self.bot.0
    }

    pub fn begin_bootstrap(&self, group: GroupChat) {
        let mut state = self.state();
        state.verifying = true;
        state.health.changes.send_replace(());
        state.unchecked.insert(group);
    }

    pub fn fence_restored_groups(&self, groups: impl Iterator<Item = GroupChat>) {
        let mut state = self.state();
        for group in groups {
            if state.pauses.contains_key(&Scope::Forum(group)) {
                state.unchecked.insert(group);
            }
        }
    }

    pub fn verified(&self, group: Option<GroupChat>) {
        let mut state = self.state();
        state.health.changes.send_replace(());
        match group {
            None => state.verifying = false,
            Some(g) => {
                state.unchecked.remove(&g);
            }
        }
    }

    // Reserve a conservative start window on disk. Recheck all gates
    // after fsync: no quota debit or HTTP when a concurrent 429 won.
    pub async fn admit(
        &self,
        method: Method,
        chat: Option<Chat>,
        queue: Queue,
        check: bool,
    ) -> Result<Attempt, ApiError> {
        let lock = {
            let state = self.state();
            (chat.is_some() && state.store.is_some()).then(|| state.reservations.clone())
        };
        let (Some(chat), Some(lock)) = (chat, lock) else {
            return self.start_checked(method, chat, queue, check, None);
        };
        let _reservation = lock.lock().await;
        let expires = {
            let mut state = self.state();
            let now = Instant::now();
            state.prune(now);
            let ready = state.ready(self.bot, Some(chat), now, check);
            if ready.at > now {
                return Err(ApiError::Deferred(ready.at));
            }
            let config = if chat.is_private() {
                state.private
            } else {
                state.group
            };
            let scope = Scope::budget(self.bot, chat);
            let expires = now + REVISIT;
            if let Some(config) = config {
                let mut projected = state
                    .budgets
                    .get(&scope)
                    .cloned()
                    .unwrap_or_else(|| Bucket::new(config, now));
                projected.take(now);
                let until = projected.ready_at(now).checked_add(REVISIT);
                state.record(scope, true, now, until);
            }
            expires
        };
        self.flush().await;
        self.start_checked(method, Some(chat), queue, check, Some(expires))
    }

    pub fn start(
        &self,
        method: Method,
        chat: Option<Chat>,
        queue: Queue,
    ) -> Result<Attempt, ApiError> {
        self.start_checked(method, chat, queue, false, None)
    }

    fn start_checked(
        &self,
        method: Method,
        chat: Option<Chat>,
        queue: Queue,
        check: bool,
        expires: Option<Instant>,
    ) -> Result<Attempt, ApiError> {
        let mut state = self.state();
        let now = Instant::now();
        // The view may have been withdrawn while its chat-gap reservation
        // was on disk. Check before both debit and HTTP, including retries.
        if super::scheduler::ATTEMPT_FENCE
            .try_with(|f| f.cancelled())
            .unwrap_or(false)
            || expires.is_some_and(|end| now >= end)
        {
            return Err(ApiError::Deferred(now + REVISIT));
        }
        let ready = state.ready(self.bot, chat, now, check);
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
                let scope = Scope::budget(self.bot, chat);
                if state.budgets.len() >= MAX_KEYS && !state.budgets.contains_key(&scope) {
                    state.prune(now);
                    if state.budgets.len() >= MAX_KEYS {
                        return Err(ApiError::Deferred(
                            state.idle.values().copied().min().unwrap_or(now + REVISIT),
                        ));
                    }
                }
                // After ten idle minutes even the slowest rate has recovered.
                state.idle.insert(scope, now + Duration::from_secs(600));
                state
                    .budgets
                    .entry(Scope::budget(self.bot, chat))
                    .or_insert_with(|| Bucket::new(config, now))
                    .take(now);
            }
        }
        let attempt = Attempt {
            started: now,
            bot: self.bot,
            method,
            chat,
            class: if method == Method::AnswerCallbackQuery {
                queue.source
            } else {
                chat.into()
            },
            depth: super::scheduler::current_depth(chat)
                .unwrap_or(queue.depth)
                .max(1),
            recent: state.recent.record(now, self.bot, chat, method),
            wait_source: WaitSource::Transport,
        };
        #[cfg(test)]
        {
            let count = state
                .counts
                .entry((attempt.bot, attempt.method, attempt.class))
                .or_default();
            count.attempts = count.attempts.saturating_add(1);
            count.depth = attempt.depth;
        }
        let _ = super::scheduler::ATTEMPT_FENCE.try_with(|f| f.mark_attempt(true));
        Ok(attempt)
    }

    pub fn pause(&self, attempt: Attempt, wait: Duration) {
        self.apply_pause(attempt, wait, Instant::now(), PausePhase::Standalone);
    }

    // Headers already forbid admission. Only the final observation (including
    // cancellation) adjusts the adaptive rate and emits the diagnostic.
    pub(super) fn apply_pause(
        &self,
        attempt: Attempt,
        wait: Duration,
        received: Instant,
        phase: PausePhase,
    ) {
        let mut state = self.state();
        let now = Instant::now();
        state.prune(now);
        let wait = wait.max(Duration::from_secs(1));
        let until = u64::try_from(wait.as_nanos())
            .ok()
            .and_then(|_| received.checked_add(wait));
        let scope = match (state.policy, attempt.chat) {
            (FloodScope::Auto, Some(chat)) => Scope::Chat(attempt.bot, chat),
            _ => Scope::Bot(attempt.bot),
        };
        let until = until.filter(|end| {
            state
                .store
                .as_ref()
                .is_none_or(|store| store.representable(now, *end))
        });
        // Replace the in-flight fence with the final deadline under one lock.
        let mut apply = |scope, until| {
            match phase {
                PausePhase::Headers => *state.pending_bodies.entry(scope).or_default() += 1,
                PausePhase::FinishBody => {
                    let count = state
                        .pending_bodies
                        .get_mut(&scope)
                        .expect("paired 429 headers");
                    *count -= 1;
                    if *count == 0 {
                        state.pending_bodies.remove(&scope);
                    }
                }
                PausePhase::Standalone => {}
            }
            let end = state.extend(scope, until);
            state.record(scope, false, now, end);
            end
        };
        let mut end = apply(scope, until);
        if let Some(Chat::Group(group)) = attempt.chat {
            end = apply(Scope::Forum(group), end);
        }
        if matches!(phase, PausePhase::Headers) {
            return;
        }
        if let Some(bucket) = attempt
            .chat
            .and_then(|chat| state.budgets.get_mut(&Scope::budget(attempt.bot, chat)))
        {
            let until = end.unwrap_or(now + RECHECK);
            bucket.slow_down(until);
            if let Some(chat) = attempt.chat {
                state.idle.insert(
                    Scope::budget(attempt.bot, chat),
                    until.checked_add(Duration::from_secs(600)).unwrap_or(until),
                );
            }
        }
        let policy = state.policy;
        drop(state);
        attempt.report(policy, wait);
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
