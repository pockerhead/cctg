//! Observation only: reading delivery health must not refill a bucket, sample a
//! different chat's queue, or turn the passage of time into a successful send.
use super::*;
use cctg_front::proto::DeliveryState;
use tokio::sync::watch;

const SHOW_RECOVERY: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct Health {
    pub(super) changes: watch::Sender<()>,
    local: HashSet<Chat>,
    // Diagnostic history only. Active restrictions always come from State.
    ended: HashMap<Scope, Instant>,
    confirmed: HashMap<Chat, Instant>,
}

impl Health {
    pub(super) fn remember(&mut self, scope: Scope, end: Instant) {
        if self.ended.len() >= MAX_KEYS
            && !self.ended.contains_key(&scope)
            && let Some(old) = self
                .ended
                .iter()
                .min_by_key(|(_, end)| **end)
                .map(|(key, _)| *key)
        {
            self.ended.remove(&old);
        }
        self.ended.insert(scope, end);
    }
}

impl State {
    fn last_pause(&self, bot: BotKey, chat: Chat) -> Option<Instant> {
        [
            Scope::All,
            Scope::Bot(bot),
            Scope::Chat(bot, chat),
            Scope::budget(bot, chat),
        ]
        .into_iter()
        .filter_map(|scope| {
            self.pauses
                .get(&scope)
                .copied()
                .flatten()
                .or_else(|| self.health.ended.get(&scope).copied())
        })
        .max()
    }
}

impl Gate {
    pub(in crate::hub) fn changes(&self) -> watch::Receiver<()> {
        self.state().health.changes.subscribe()
    }

    pub(in crate::hub) fn local(&self, chat: Chat, waiting: bool) {
        let mut state = self.state();
        let changed = if waiting {
            state.health.local.insert(chat)
        } else {
            state.health.local.remove(&chat)
        };
        if changed {
            state.health.changes.send_replace(());
        }
    }

    /// Only an acknowledged mutation started after the applicable pause can
    /// prove recovery. A delayed pre-pause response, poll or probe cannot.
    pub(in crate::hub) fn succeeded(&self, attempt: Attempt) {
        let Some(chat) = attempt.chat else { return };
        if matches!(
            attempt.method,
            Method::GetChat | Method::GetChatMember | Method::LeaveChat
        ) {
            return;
        }
        let mut state = self.state();
        let Some(end) = state.last_pause(attempt.bot, chat) else {
            return;
        };
        if attempt.started < end
            || state
                .health
                .confirmed
                .get(&chat)
                .is_some_and(|at| *at >= end)
        {
            return;
        }
        let confirmed = &mut state.health.confirmed;
        if confirmed.len() >= MAX_KEYS
            && !confirmed.contains_key(&chat)
            && let Some(old) = confirmed
                .iter()
                .min_by_key(|(_, at)| **at)
                .map(|(key, _)| *key)
        {
            confirmed.remove(&old);
        }
        confirmed.insert(chat, Instant::now());
        state.health.changes.send_replace(());
    }

    /// Absolute monotonic deadlines are private to the hub. Only Telegram's
    /// remaining interval (not a local gap or a probe timer) goes on the wire.
    pub(in crate::hub) fn health(
        &self,
        chat: Chat,
        now: Instant,
        depth: usize,
    ) -> Option<(DeliveryState, Option<Instant>)> {
        let state = self.state();
        let (_, hold) = state.restrictions(self.bot, Some(chat), now, false);
        let simple = |status| Some((status, None));
        match hold {
            Some(Hold::Untrusted) => return simple(DeliveryState::Untrusted),
            Some(Hold::Telegram(end)) => return Some((DeliveryState::Telegram, Some(end))),
            Some(Hold::Verification | Hold::Committing) => return simple(DeliveryState::Verifying),
            None => {}
        }
        if state.health.local.contains(&chat) && depth > 0 {
            return simple(DeliveryState::Local);
        }
        if let Some(end) = state.last_pause(self.bot, chat) {
            let Some(&ack) = state.health.confirmed.get(&chat).filter(|at| **at >= end) else {
                return simple(DeliveryState::Expired);
            };
            if now < ack + SHOW_RECOVERY {
                return Some((DeliveryState::Recovered, Some(ack + SHOW_RECOVERY)));
            }
        }
        // A single outstanding send is not by itself a backlog.
        (depth > 1).then_some((DeliveryState::Queued, None))
    }
}
