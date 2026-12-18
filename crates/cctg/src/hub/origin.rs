//! Per-run evidence for a Stop reply. A transcript prompt id identifies the
//! turn; the inbound book supplies the concrete chat hidden by the tag's
//! `group` / `private` label. Neither text nor a reaction receipt is a key.
use std::collections::VecDeque;

use super::scheduler::AnswerOrigin;
use crate::wire::StreamItem;

const KEEP: usize = 32;

#[derive(Default)]
pub(super) struct Origins {
    handed: VecDeque<(AnswerOrigin, bool)>,
    // IDs are per chat. Eviction must not turn a collision into a unique hit.
    evicted_through: [i64; 2],
    bound: VecDeque<(String, Option<AnswerOrigin>)>,
    // Replayed lines cannot create a fresh binding after eviction or delivery.
    through: u64,
}

impl Origins {
    pub fn hand(&mut self, origin: AnswerOrigin) {
        if let Some((_, pending)) = self.handed.iter_mut().find(|(known, _)| *known == origin) {
            *pending = true;
            return;
        }
        self.handed.push_back((origin, true));
        if self.handed.len() > KEEP
            && let Some((old, _)) = self.handed.pop_front()
        {
            let high = &mut self.evicted_through[usize::from(old.place.chat.is_private())];
            *high = (*high).max(old.id);
        }
    }

    pub fn has_inputs(&self) -> bool {
        self.handed.iter().any(|(_, pending)| *pending)
    }

    pub fn observe(&mut self, end: u64, items: &[StreamItem]) {
        if end <= self.through {
            return;
        }
        self.through = end;
        for item in items {
            self.channel(item);
        }
    }

    /// Bind an authenticated native input before a request can overtake
    /// transcript polling. The ordinary stream can confirm it again.
    pub fn channel(&mut self, item: &StreamItem) -> Option<AnswerOrigin> {
        let StreamItem::Channel {
            private,
            message_id,
            thread_id,
            prompt_id,
        } = item
        else {
            return None;
        };
        let prompt = prompt_id
            .as_ref()
            .filter(|id| !id.is_empty() && id.len() <= crate::wire::MAX_PROMPT_ID)?;
        if *message_id <= self.evicted_through[usize::from(*private)] {
            return None;
        }
        let mut candidates = self.handed.iter_mut().filter(|(o, _)| {
            o.id == *message_id
                && o.place.chat.is_private() == *private
                && thread_id.is_none_or(|t| o.place.thread == Some(t))
        });
        let target = candidates
            .next()
            .filter(|_| candidates.next().is_none())
            .map(|(origin, pending)| {
                *pending = false;
                *origin
            });
        if let Some((_, known)) = self.bound.iter_mut().find(|(id, _)| id == prompt) {
            if *known != target {
                *known = None;
            }
        } else {
            self.bound.push_back((prompt.clone(), target));
            if self.bound.len() > KEEP {
                self.bound.pop_front();
            }
        }
        target
    }

    /// Admission may fail; only the accepted turn consumes this evidence.
    pub fn peek(&self, prompt: &str) -> Option<AnswerOrigin> {
        self.bound.iter().find(|(id, _)| id == prompt)?.1
    }

    pub fn take(&mut self, prompt: &str) -> Option<AnswerOrigin> {
        let at = self.bound.iter().position(|(id, _)| id == prompt)?;
        self.bound.remove(at)?.1
    }
}
