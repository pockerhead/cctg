//! Owner-private replacements, separate from the replayable fleet and the action outbox.
use std::collections::{BTreeMap, BTreeSet};

use crate::proto::{self, AnswerId, FrontMsg, UnreadState, UnreadTopic};
use crate::protocol_fleet::{Cursor, SessionKind};
use crate::{Feed, Fleet};

struct Replacement {
    cursor: Cursor,
    revision: u64,
    topics: Vec<UnreadTopic>,
}

/// Proof of which projection the UI sampled, not proof of visibility. The
/// caller must still check focus and measure the actual answer bodies.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ReadWindow {
    sample: u64,
    generation: u64,
    rev: u64,
}

#[derive(Default)]
pub struct Unread {
    supported: bool,
    synced: bool,
    applied: Option<(u64, u64)>, // fleet epoch, private revision
    topics: BTreeMap<u32, UnreadTopic>,
    pending: Option<Replacement>,
    sample: u64,
    sent_window: Option<u64>,
    sent: BTreeSet<AnswerId>,
}

fn current(fleet: &Fleet, topic: &UnreadTopic) -> bool {
    fleet
        .slots
        .get(&topic.slot)
        .and_then(|s| s.current_session.as_ref())
        == Some(&topic.session)
        && fleet
            .sessions
            .get(&topic.session)
            .is_some_and(|s| s.slot == topic.slot && s.kind == SessionKind::TopLevel)
}

impl Unread {
    /// Whether the last attached peer supports private counts. Survives
    /// ordinary transport loss so the UI can still show stale estimates.
    pub fn supported(&self) -> bool {
        self.supported
    }

    /// A replacement on this link has caught up with fleet. Individual
    /// readers can still be unavailable; see `fresh`.
    pub fn synced(&self) -> bool {
        self.synced
    }

    /// Last estimate, possibly stale. Absence does not mean zero.
    pub fn topic(&self, slot: u32, session: &str) -> Option<&UnreadTopic> {
        self.topics.get(&slot).filter(|t| t.session == session)
    }

    pub fn fresh(&self, slot: u32, session: &str) -> Option<&UnreadTopic> {
        self.topic(slot, session)
            .filter(|t| self.synced && t.state == UnreadState::Fresh)
    }

    fn invalidate(&mut self) {
        self.sample = self.sample.wrapping_add(1);
        self.sent_window = None;
        self.sent.clear();
    }

    pub(crate) fn suspend(&mut self) {
        self.invalidate();
        self.pending = None;
        self.synced = false;
    }

    pub(crate) fn attach(&mut self, supported: bool) {
        self.suspend();
        self.supported = supported;
        if !supported {
            self.applied = None;
            self.topics.clear();
        }
    }

    pub(crate) fn reset(&mut self, slot: u32, session: &str) {
        // Both estimates predate this reset, even if the second one is
        // still waiting on fleet. Only a later replacement can re-enable
        // the root. A nested session sharing the slot cannot block it.
        for topic in self
            .topics
            .get_mut(&slot)
            .into_iter()
            .chain(self.pending.iter_mut().flat_map(|p| &mut p.topics))
        {
            if topic.slot == slot && topic.session == session && topic.state == UnreadState::Fresh {
                topic.state = UnreadState::CatchingUp;
            }
        }
        self.invalidate();
    }

    pub(crate) fn receive(
        &mut self,
        fleet: &Fleet,
        cursor: Cursor,
        revision: u64,
        topics: Vec<UnreadTopic>,
    ) {
        if !self.supported
            || (!fleet.awaiting_snapshot && fleet.cursor().is_some_and(|c| c.epoch != cursor.epoch))
            || self.applied.is_some_and(|(epoch, rev)| {
                epoch == cursor.epoch && (revision < rev || revision == rev && self.synced)
            })
            || self
                .pending
                .as_ref()
                .is_some_and(|p| p.cursor.epoch == cursor.epoch && p.revision >= revision)
        {
            return;
        }
        self.synced = false;
        self.pending = Some(Replacement {
            cursor,
            revision,
            topics,
        });
        self.reconcile(fleet);
    }

    pub(crate) fn reconcile(&mut self, fleet: &Fleet) {
        let Some(cursor) = fleet.cursor().filter(|_| !fleet.awaiting_snapshot) else {
            return;
        };
        if self.applied.is_some_and(|(epoch, _)| epoch != cursor.epoch) {
            self.applied = None;
            self.topics.clear();
            self.synced = false;
            self.invalidate();
        }
        // Destructive filtering: a slot that comes back cannot revive an
        // estimate from before its removal merely by changing fleet again.
        let before = self.topics.len();
        self.topics.retain(|_, t| current(fleet, t));
        if self.topics.len() != before {
            self.invalidate();
        }
        let Some(next) = &self.pending else { return };
        if next.cursor.epoch != cursor.epoch {
            self.pending = None;
            return;
        }
        if next.cursor.seq > cursor.seq {
            return;
        }
        let Some(next) = self.pending.take() else {
            return;
        };
        self.applied = Some((cursor.epoch, next.revision));
        self.topics = next
            .topics
            .into_iter()
            .filter(|t| current(fleet, t))
            .map(|t| (t.slot, t))
            .collect();
        self.synced = true;
        self.invalidate();
    }

    pub(crate) fn window(&self, feed: &Feed) -> ReadWindow {
        ReadWindow {
            sample: self.sample,
            generation: feed.generation(),
            rev: feed.rev,
        }
    }

    pub(crate) fn viewed(
        &mut self,
        feed: &Feed,
        slot: u32,
        session: &str,
        window: ReadWindow,
        ids: &[AnswerId],
    ) -> Vec<FrontMsg> {
        if window != self.window(feed) {
            return Vec::new();
        }
        let Some((epoch, _)) = self.applied else {
            return Vec::new();
        };
        let Some(topic) = self.fresh(slot, session) else {
            return Vec::new();
        };
        let (Some(first), Some(last)) = (topic.first, topic.last) else {
            return Vec::new();
        };
        let generation = topic.generation;
        if self.sent_window != Some(window.generation) {
            self.sent_window = Some(window.generation);
            self.sent.clear();
        }
        let mut wanted: BTreeSet<_> = ids
            .iter()
            .copied()
            .filter(|id| (first..=last).contains(id) && !self.sent.contains(id))
            .collect();
        if wanted.is_empty() {
            return Vec::new();
        }
        // Intersect with the actual projection, not the item map (which
        // includes prompts, tool text and rows hidden by Brief).
        let ids: Vec<_> = feed.answers().filter(|id| wanted.remove(id)).collect();
        let Some(frames) = proto::viewed_frames(epoch, slot, session, generation, &ids) else {
            return Vec::new();
        };
        self.sent.extend(ids);
        frames
    }
}
