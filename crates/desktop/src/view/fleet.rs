use crate::state::State;
use cctg_client_core::{
    Fleet, SlotNode,
    protocol_fleet::{
        Body, ChildKind, InteractionState, InteractionView, SessionKind, SessionView, SlotPhase,
    },
};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Status {
    Waiting,
    Working,
    Idle,
    Ended,
    Offline,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Self::Waiting => "Ждёт ответа",
            Self::Working => "Работает",
            Self::Idle => "На связи",
            Self::Ended => "Завершена",
            Self::Offline => "Нет канала",
        }
    }

    fn rank(self) -> u8 {
        match self {
            Self::Waiting => 0,
            Self::Working => 1,
            Self::Idle => 2,
            Self::Ended | Self::Offline => 3,
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Filter {
    Waiting,
    Working,
    #[default]
    All,
}

impl Filter {
    pub fn includes(self, status: Status) -> bool {
        match self {
            Self::Waiting => status == Status::Waiting,
            Self::Working => status == Status::Working,
            Self::All => true,
        }
    }
}

pub(crate) fn root<'a>(fleet: &'a Fleet, slot: &SlotNode) -> Option<&'a SessionView> {
    let root = fleet.sessions.get(slot.session.as_ref()?)?;
    (root.slot == slot.slot && root.kind == SessionKind::TopLevel).then_some(root)
}

fn valid(fleet: &Fleet, slot: &SlotNode, i: &InteractionView) -> bool {
    if fleet.awaiting_snapshot
        || slot.state == SlotPhase::Dead
        || i.slot != slot.slot
        || matches!(&i.body, Body::Question { questions, step, .. } if i.state == InteractionState::Open && questions.get(*step).is_none())
    {
        return false;
    }
    let Some(root) = root(fleet, slot).filter(|root| !root.ended) else {
        return false;
    };
    i.session == root.id || (slot.children.iter().any(|c| {
        c.kind == ChildKind::Nested && c.running && c.id == i.session
    }) && fleet.sessions.get(&i.session).is_none_or(|nested| {
        !nested.ended && nested.slot == slot.slot
            && matches!(&nested.kind, SessionKind::Nested { parent: Some(id) } if id == &root.id)
    }))
}

pub(crate) fn requests<'a>(
    s: &'a State,
    slot: &'a SlotNode,
) -> impl Iterator<Item = &'a InteractionView> {
    let fleet = s.client.fleet();
    fleet
        .interactions
        .values()
        .filter(move |i| i.state == InteractionState::Open && valid(fleet, slot, i))
}

pub(crate) fn dock_requests(s: &State) -> impl Iterator<Item = &InteractionView> {
    s.selected
        .and_then(|id| s.slot(id))
        .into_iter()
        .flat_map(move |slot| {
            requests(s, slot).filter(move |i| {
                s.open.as_ref().is_some_and(|key| {
                    key.agent.is_none()
                        && (slot.session.as_ref() == Some(&key.session) || i.session == key.session)
                })
            })
        })
}

/// Answered permissions of the open session (TASK-107): the compact
/// "who answered" lines under the open cards.
pub(crate) fn settled_requests(s: &State) -> impl Iterator<Item = &InteractionView> {
    s.selected
        .and_then(|id| s.slot(id))
        .into_iter()
        .flat_map(move |slot| {
            let fleet = s.client.fleet();
            fleet.interactions.values().filter(move |i| {
                matches!(
                    i.state,
                    InteractionState::Selected { .. } | InteractionState::Decided { .. }
                ) && valid(fleet, slot, i)
                    && s.open.as_ref().is_some_and(|key| {
                        key.agent.is_none()
                            && (slot.session.as_ref() == Some(&key.session)
                                || i.session == key.session)
                    })
            })
        })
}

pub(crate) fn status(s: &State, slot: &SlotNode) -> Status {
    let root = root(s.client.fleet(), slot);
    if slot.state == SlotPhase::Dead || root.is_some_and(|r| r.ended) {
        Status::Ended
    } else if slot.state == SlotPhase::Waiting
        || root.is_some_and(|r| r.waiting)
        || requests(s, slot).next().is_some()
    {
        Status::Waiting
    } else if slot.state == SlotPhase::NoChannel {
        Status::Offline
    } else if root.is_some_and(|r| r.turn || !r.running.is_empty() || r.compacting.is_some()) {
        Status::Working
    } else {
        Status::Idle
    }
}

pub(crate) struct Card<'a> {
    pub slot: &'a SlotNode,
    pub host: &'a str,
    pub folder: &'a str,
    pub status: Status,
}

pub(crate) fn cards(s: &State) -> Vec<Card<'_>> {
    let mut cards: Vec<_> = s
        .tree
        .iter()
        .flat_map(|host| {
            host.folders.iter().flat_map(move |folder| {
                folder.slots.iter().map(move |slot| Card {
                    slot,
                    host: &host.name,
                    folder: &folder.name,
                    status: status(s, slot),
                })
            })
        })
        .collect();
    cards.sort_by_key(|c| {
        (
            c.status.rank(),
            c.host,
            c.folder,
            c.slot.ordinal,
            c.slot.slot,
        )
    });
    cards
}

/// Private totals use the whole authorized projection, not the filtered tree.
#[derive(Default)]
pub(crate) struct Totals {
    pub all: Count,
    pub domains: std::collections::HashMap<String, Count>,
    pub slots: std::collections::HashMap<u32, Count>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Count {
    pub value: u128,
    pub incomplete: bool,
}

impl Count {
    fn add(&mut self, other: Self) {
        self.value += other.value;
        self.incomplete |= other.incomplete;
    }

    pub fn display(self, compact: bool) -> Option<String> {
        match (self.value, self.incomplete) {
            (0, false) => None,
            (0, true) => Some("?".into()),
            (n, stale) => {
                let digits = if compact && n > 99 {
                    "99+".into()
                } else {
                    n.to_string()
                };
                Some(format!("{digits}{}", if stale { "?" } else { "" }))
            }
        }
    }

    pub fn label(self, title: &str) -> String {
        match self.display(false) {
            None => title.to_owned(),
            Some(n) if self.incomplete => {
                format!("{title} · Непрочитанные: {n} (данные неполные или устарели)")
            }
            Some(n) => format!("{title} · Непрочитанные: {n}"),
        }
    }
}

impl Totals {
    pub fn collect(s: &State) -> Self {
        let unread = s.client.unread();
        let mut totals = Self::default();
        if !unread.supported() {
            return totals;
        }
        totals.all.incomplete = !unread.synced();
        for card in cards(s) {
            let slot = card.slot;
            let domain = slot.domain.as_ref().map(|d| {
                totals.domains.entry(d.key.clone()).or_insert(Count {
                    incomplete: !unread.synced(),
                    ..Default::default()
                })
            });
            let Some(root) = root(s.client.fleet(), slot) else {
                continue;
            };
            let count = Count {
                value: unread
                    .topic(slot.slot, &root.id)
                    .map_or(0, |t| u128::from(t.count)),
                incomplete: unread.fresh(slot.slot, &root.id).is_none(),
            };
            totals.slots.insert(slot.slot, count);
            totals.all.add(count);
            if let Some(domain) = domain {
                domain.add(count);
            }
        }
        totals
    }

    pub fn domain(&self, key: &str) -> Count {
        self.domains.get(key).copied().unwrap_or_default()
    }
}

pub(crate) fn normalized(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}
