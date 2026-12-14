//! Metadata only. Snapshot the minute at physical admission, including that
//! attempt: a long poll/upload may outlive the window or its chat's cache entry.
use std::fmt;

use aws_lc_rs::hmac;

use super::{Attempt, BotKey, Chat, Class, Duration, FloodScope, HashMap, Instant, Method};

const SECONDS: usize = 60;
const MAX_SCOPES: usize = 128;
const METHODS: usize = Method::GetForumTopicIconStickers as usize + 1;

#[derive(Clone, Copy, Default)]
pub(super) struct Totals([u32; METHODS]);

impl Totals {
    fn total(&self) -> u64 {
        self.0.iter().map(|&v| u64::from(v)).sum()
    }
}

impl fmt::Display for Totals {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut sep = "";
        for method in Method::ALL {
            let n = self.0[method as usize];
            if n != 0 {
                write!(f, "{sep}{}:{n}", method.name())?;
                sep = ",";
            }
        }
        Ok(())
    }
}

// Current second + 59 preceding seconds. Totals fit even if all 60
// individual second counters saturate. No allocation per request.
struct Minute {
    last: u64,
    seconds: [[u16; METHODS]; SECONDS],
    totals: Totals,
}

impl Minute {
    fn new(last: u64) -> Self {
        Self {
            last,
            seconds: [[0; METHODS]; SECONDS],
            totals: Totals::default(),
        }
    }

    fn record(&mut self, second: u64, method: Method) -> Totals {
        if second - self.last >= SECONDS as u64 {
            *self = Self::new(second);
        }
        while self.last < second {
            self.last += 1;
            let old = &mut self.seconds[self.last as usize % SECONDS];
            for (sum, n) in self.totals.0.iter_mut().zip(old) {
                *sum -= u32::from(std::mem::take(n));
            }
        }
        let i = method as usize;
        let n = &mut self.seconds[second as usize % SECONDS][i];
        if *n < u16::MAX {
            *n += 1;
            self.totals.0[i] += 1;
        }
        self.totals
    }
}

pub(super) struct Recent {
    epoch: Instant,
    // Bot keys come only from the locally constructed Gates (one manager),
    // never from Telegram input. Chat churn cannot evict this aggregate.
    bots: HashMap<BotKey, Box<Minute>>,
    chats: HashMap<(BotKey, Chat), Box<Minute>>,
    swept: u64,
    evicted_until: u64,
}

#[derive(Clone, Copy)]
pub(super) struct Snapshot {
    bot: Totals,
    chat: Option<Totals>,
    partial: bool,
}

impl Recent {
    pub(super) fn new() -> Self {
        Self {
            epoch: Instant::now(),
            bots: HashMap::new(),
            chats: HashMap::new(),
            swept: 0,
            evicted_until: 0,
        }
    }

    pub(super) fn prune(&mut self, now: Instant) {
        let second = now.saturating_duration_since(self.epoch).as_secs();
        if second > self.swept {
            self.chats
                .retain(|_, m| second.saturating_sub(m.last) < SECONDS as u64);
            self.swept = second;
        }
    }

    pub(super) fn record(
        &mut self,
        now: Instant,
        bot: BotKey,
        chat: Option<Chat>,
        method: Method,
    ) -> Snapshot {
        self.prune(now);
        let second = now.saturating_duration_since(self.epoch).as_secs();
        let aggregate = self
            .bots
            .entry(bot)
            .or_insert_with(|| Box::new(Minute::new(second)))
            .record(second, method);
        let chat = chat.map(|chat| {
            let key = (bot, chat);
            if self.chats.len() == MAX_SCOPES
                && !self.chats.contains_key(&key)
                && let Some((&oldest, _)) = self.chats.iter().min_by_key(|(_, m)| m.last)
            {
                self.chats.remove(&oldest);
                self.evicted_until = second + SECONDS as u64;
            }
            self.chats
                .entry(key)
                .or_insert_with(|| Box::new(Minute::new(second)))
                .record(second, method)
        });
        Snapshot {
            bot: aggregate,
            chat,
            partial: second < self.evicted_until,
        }
    }
}

impl Class {
    pub(in crate::hub) fn name(self) -> &'static str {
        match self {
            Self::Group => "group",
            Self::Private => "private",
            Self::None => "none",
        }
    }
}

#[derive(Clone, Copy)]
pub(in crate::hub) enum WaitSource {
    Transport,
    Parameters,
    Minimum,
    Header,
    Fallback,
}

impl WaitSource {
    fn name(self) -> &'static str {
        match self {
            Self::Transport => "transport",
            Self::Parameters => "parameters",
            Self::Minimum => "minimum",
            Self::Header => "header",
            Self::Fallback => "fallback",
        }
    }
}

// Separate from credentials and durable state. Stable within a hub process,
// deliberately unlinkable after restart. Never hand a log formatter raw ids.
#[derive(Clone, Copy)]
pub(in crate::hub) struct Label([u8; 12]);

impl fmt::Display for Label {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

pub(super) fn label(bot: BotKey, chat: Option<Chat>) -> Label {
    static KEY: std::sync::LazyLock<hmac::Key> = std::sync::LazyLock::new(|| {
        let mut seed = [0; 32];
        aws_lc_rs::rand::fill(&mut seed).expect("system random for local diagnostics");
        hmac::Key::new(hmac::HMAC_SHA256, &seed)
    });
    let (domain, id) = match chat {
        None => (0, 0),
        Some(Chat::Private(p)) => (1, p.expose()),
        Some(Chat::Group(g)) => (2, g.expose()),
    };
    let mut data = [domain; 17];
    data[1..9].copy_from_slice(&bot.0.to_be_bytes());
    data[9..].copy_from_slice(&id.to_be_bytes());
    let mut key = [0; 12];
    key.copy_from_slice(&hmac::sign(&KEY, &data).as_ref()[..12]);
    Label(key)
}

impl Attempt {
    pub(super) fn report(self, policy: FloodScope, wait: Duration) {
        let chat = match policy {
            FloodScope::Auto => self.chat,
            FloodScope::Bot => None,
        };
        let scope = if chat.is_some() { "chat" } else { "bot" };
        let policy = match policy {
            FloodScope::Auto => "auto",
            FloodScope::Bot => "bot",
        };
        let bot = self.recent.bot;
        let counts = if chat.is_some() {
            self.recent.chat.unwrap_or(bot)
        } else {
            bot
        };
        let depth = crate::hub::scheduler::current_depth(self.chat).unwrap_or(self.depth);
        let bot_key = label(self.bot, None);
        let target = self.chat.map(|c| label(self.bot, Some(c)));
        let scope_key = if chat.is_some() {
            target.unwrap_or(bot_key)
        } else {
            bot_key
        };
        tracing::warn!(
            event = "telegram_429", method = self.method.name(), class = self.class.name(),
            %bot_key, %scope_key, target_key = target.map(tracing::field::display),
            scope, policy, wait_s = wait.as_secs().saturating_add(u64::from(wait.subsec_nanos() != 0)),
            wait_source = self.wait_source.name(), queue_depth = depth, depth_at_start = self.depth,
            scope_60s = counts.total(), scope_methods = %counts,
            scope_partial = chat.is_some() && self.recent.partial,
            bot_60s = bot.total(), bot_methods = %bot,
            "telegram flood control"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::chat::PrivateChat;

    #[test]
    fn minute_expires_saturated_seconds_and_keeps_each_method_distinct() {
        let mut minute = Minute::new(0);
        for (i, method) in Method::ALL.into_iter().enumerate() {
            assert_eq!(i, method as usize);
            minute.record(0, method);
        }
        assert_eq!(minute.totals.total(), METHODS as u64);
        let i = Method::GetMe as usize;
        minute.record(1, Method::GetMe);
        minute.seconds[1][i] = u16::MAX - 1;
        minute.totals.0[i] += u32::from(u16::MAX - 2);
        minute.record(1, Method::GetMe);
        minute.record(1, Method::GetMe);
        assert_eq!(
            minute.record(59, Method::GetUpdates).total(),
            METHODS as u64 + 65536
        );
        assert_eq!(minute.record(60, Method::GetChat).total(), 65537);
        assert_eq!(minute.record(61, Method::GetChat).total(), 3);
        assert_eq!(minute.record(123, Method::GetFile).to_string(), "getFile:1");
    }

    #[tokio::test(start_paused = true)]
    async fn reported_pause_excludes_longer_pacing_and_verification_is_not_a_429() {
        use super::super::{Gate, Hold, Limits, Queue};
        let gate = Gate::new(
            BotKey(1),
            FloodScope::Bot,
            Limits::default(),
            Limits::private(),
        );
        let dm = Some(Chat::Private(PrivateChat::of_user(1)));
        let now = Instant::now();
        let sent = gate
            .start(Method::SendMessage, dm, Queue::default())
            .unwrap();
        let wait = Duration::from_secs(1);
        gate.pause(sent, wait);
        for chat in [None, dm, Some(Chat::GROUP)] {
            assert_eq!(gate.ready(chat, now).hold, Some(Hold::Telegram(now + wait)));
        }
        tokio::time::advance(wait).await;
        let after = gate.ready(dm, Instant::now());
        assert_eq!(after.hold, None);
        assert!(after.at > Instant::now());
        gate.begin_bootstrap(crate::hub::chat::GroupChat::of(-1001));
        assert_eq!(
            gate.ready(dm, Instant::now()).hold,
            Some(Hold::Verification)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn evicting_chats_never_evicts_the_bot_or_changes_an_inflight_snapshot() {
        let mut recent = Recent::new();
        let bot = BotKey(1);
        let now = Instant::now();
        let dm = |n| Some(Chat::Private(PrivateChat::of_user(n)));
        let first = recent.record(now, bot, dm(1), Method::SendMessage);
        for n in 2..=MAX_SCOPES + 1 {
            recent.record(now, bot, dm(n as i64), Method::GetChat);
        }
        assert_eq!(recent.chats.len(), MAX_SCOPES);
        let other = recent.record(now, BotKey(2), dm(1), Method::LeaveChat);
        assert_eq!(other.bot.total(), 1);
        assert_eq!(other.chat.unwrap().total(), 1);
        let last = recent.record(now, bot, dm(1), Method::SendMessage);
        assert!(last.partial);
        assert_eq!(last.bot.total(), MAX_SCOPES as u64 + 2);
        tokio::time::advance(Duration::from_secs(60)).await;
        let poll = recent.record(Instant::now(), bot, None, Method::GetUpdates);
        assert!(recent.chats.is_empty());
        assert_eq!(poll.bot.total(), 1);
        assert_eq!(first.chat.unwrap().to_string(), "sendMessage:1");
        assert_eq!(first.bot.total(), 1);
        assert_ne!(
            label(bot, dm(1)).to_string(),
            label(BotKey(2), dm(1)).to_string()
        );
        assert_ne!(label(bot, dm(1)).to_string(), label(bot, None).to_string());
    }
}
