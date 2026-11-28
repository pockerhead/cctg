use std::collections::BTreeMap;

use crate::FeedKey;
use crate::proto::DeviceView;
use crate::protocol_fleet::{
    ChildKind, Cursor, Event, InteractionKey, InteractionView, SessionKind, SessionView, SlotView,
    Snapshot,
};

#[derive(Default)]
pub struct Fleet {
    cursor: Option<Cursor>,
    pub slots: BTreeMap<u32, SlotView>,
    pub sessions: BTreeMap<String, SessionView>,
    pub interactions: BTreeMap<InteractionKey, InteractionView>,
    pub devices: Vec<DeviceView>,
    pub awaiting_snapshot: bool,
}

impl Fleet {
    pub fn cursor(&self) -> Option<Cursor> {
        self.cursor
    }

    pub(crate) fn reset_cursor(&mut self) {
        self.cursor = None;
        self.awaiting_snapshot = true;
    }

    pub(crate) fn snapshot(&mut self, new: Snapshot, devices: Vec<DeviceView>) -> Self {
        let next = Self {
            cursor: Some(new.cursor),
            slots: new.slots.into_iter().map(|s| (s.slot, s)).collect(),
            sessions: new
                .sessions
                .into_iter()
                .map(|s| (s.id.clone(), s))
                .collect(),
            interactions: new
                .interactions
                .into_iter()
                .map(|i| (i.key.clone(), i))
                .collect(),
            devices,
            awaiting_snapshot: false,
        };
        std::mem::replace(self, next)
    }

    pub(crate) fn apply(&mut self, seq: u64, event: Event) -> bool {
        let Some(cursor) = self.cursor.as_mut() else {
            return false;
        };
        if self.awaiting_snapshot || seq <= cursor.seq {
            return false;
        }
        cursor.seq = seq;
        match event {
            Event::SlotUpsert(s) => {
                self.slots.insert(s.slot, s);
            }
            Event::SlotRemoved { slot } => {
                self.slots.remove(&slot);
            }
            Event::SessionUpsert(s) => {
                self.sessions.insert(s.id.clone(), *s);
            }
            Event::SessionRemoved { id } => {
                self.sessions.remove(&id);
            }
            Event::InteractionUpsert(i) => {
                self.interactions.insert(i.key.clone(), *i);
            }
            Event::InteractionRemoved { key } => {
                self.interactions.remove(&key);
            }
        }
        true
    }

    pub(crate) fn watchable(&self, key: &FeedKey) -> bool {
        key.agent.is_none()
            && self
                .sessions
                .get(&key.session)
                .is_some_and(|s| s.kind == SessionKind::TopLevel)
    }

    pub(crate) fn contains_feed(&self, key: &FeedKey) -> bool {
        if let Some(agent) = &key.agent {
            return self.sessions.get(&key.session).is_some_and(|p| {
                p.children
                    .iter()
                    .any(|c| c.kind == ChildKind::Subagent && c.id == *agent)
            });
        }
        self.sessions.contains_key(&key.session)
            || self.sessions.values().any(|p| {
                p.children
                    .iter()
                    .any(|c| c.kind == ChildKind::Nested && c.id == key.session)
            })
    }
}
