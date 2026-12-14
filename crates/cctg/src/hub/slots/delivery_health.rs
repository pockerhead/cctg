//! Personal delivery replacements. Neither membership of the fleet nor its
//! replay cursor grants access to a destination. Keep deadlines monotonic up
//! to the link writer, including when a replay takes time or has no events.
use super::*;
use crate::hub::devices::Who;
use cctg_front::proto::{DeliveryState, HubFrontMsg, TelegramDestination};

pub type DeliveryFeed = watch::Receiver<Arc<Projection>>;

#[derive(PartialEq, Eq)]
pub struct Projection {
    epoch: u64,
    rows: Vec<(TelegramDestination, Option<Instant>)>,
}

impl Projection {
    pub(in crate::hub) fn frame(&self, revision: u64) -> HubFrontMsg {
        let now = Instant::now();
        let destinations = self
            .rows
            .iter()
            .map(|(row, until)| {
                let mut row = row.clone();
                if row.state == DeliveryState::Telegram
                    && let Some(end) = until
                {
                    row.remaining_ms = end
                        .saturating_duration_since(now)
                        .as_nanos()
                        .div_ceil(1_000_000) as u64;
                    if row.remaining_ms == 0 {
                        row.state = DeliveryState::Expired;
                    }
                }
                row
            })
            .collect();
        HubFrontMsg::TelegramDelivery {
            epoch: self.epoch,
            revision,
            destinations,
        }
    }
}

#[derive(Default)]
pub(super) struct Subscriptions {
    feeds: Vec<(Who, watch::Sender<Arc<Projection>>)>,
    next: Option<Instant>,
}

impl Subscriptions {
    pub(super) fn active(&self) -> bool {
        !self.feeds.is_empty()
    }

    pub(super) fn deadline(&self, other: Instant) -> Instant {
        self.next.map_or(other, |at| at.min(other))
    }
}

impl Slots {
    pub(super) fn subscribe_delivery(&mut self, who: Who, reply: oneshot::Sender<DeliveryFeed>) {
        let Who::Frontend { owner, .. } = who else {
            return;
        };
        let Some(bus) = &self.fleet else { return };
        let projection = self.delivery_projection(owner, bus.epoch(), Instant::now());
        let (tx, rx) = watch::channel(Arc::new(projection));
        if reply.send(rx).is_ok() {
            self.delivery_health.feeds.push((who, tx));
        }
    }

    pub(super) fn publish_delivery(&mut self) {
        if !self.delivery_health.active() {
            return;
        }
        let Some(bus) = &self.fleet else { return };
        let now = Instant::now();
        let mut current = HashMap::new();
        let mut feeds = std::mem::take(&mut self.delivery_health.feeds);
        let mut next = None;
        feeds.retain(|(who, tx)| {
            let Who::Frontend { owner, .. } = who else {
                return false;
            };
            if tx.is_closed()
                || !self.options.allowlist.is_owner(owner.expose())
                || !self
                    .options
                    .devices
                    .as_ref()
                    .is_some_and(|d| d.is_active(who))
            {
                return false;
            }
            let projection = current.entry(*owner).or_insert_with(|| {
                let projection = self.delivery_projection(*owner, bus.epoch(), now);
                next = projection
                    .rows
                    .iter()
                    .filter_map(|(_, at)| *at)
                    .chain(next)
                    .min();
                Arc::new(projection)
            });
            if tx.borrow().as_ref() != projection.as_ref() {
                tx.send_replace(projection.clone());
            }
            true
        });
        self.delivery_health = Subscriptions { feeds, next };
    }

    fn delivery_projection(&self, owner: PrivateChat, epoch: u64, now: Instant) -> Projection {
        let private = Chat::Private(owner);
        let primary = self.registry.default_chat();
        let legacy = self.options.allowlist.owners_len() == 1;
        let team = self.options.allowlist.is_team();
        let mut chats = HashSet::new();
        if self.registry.usable(private) {
            chats.insert(private);
        }
        if legacy && self.registry.usable(primary) {
            chats.insert(primary);
        }
        for (i, slot) in self.registry.slots.iter().enumerate() {
            if slot.archived
                || slot
                    .views
                    .iter()
                    .any(|v| v.chat.is_private() && v.chat != private)
            {
                continue;
            }
            // No fallback to the first user or a matching host/path on team hubs.
            // A legacy private view alone is not device ownership evidence.
            if !slot
                .views
                .iter()
                .any(|v| !v.chat.is_private() && v.topic_id.is_some())
            {
                continue;
            }
            let enrolled = self
                .live_agent(SlotId(i))
                .and_then(|(_, conn)| self.conns.get(&conn))
                .and_then(|conn| conn.enrolled.as_deref());
            let bound = enrolled.and_then(|id| self.options.devices.as_ref()?.owner(id));
            if bound.is_some_and(|known| known != owner)
                || (!legacy && bound != Some(owner))
                || (team && !slot.views.iter().any(|v| v.chat == private))
            {
                continue;
            }
            for view in &slot.views {
                if !view.chat.is_private()
                    && view.topic_id.is_some()
                    && self.registry.usable(view.chat)
                {
                    chats.insert(view.chat);
                }
            }
        }
        let outbox = &self.dispatch.outbox;
        let mut rows = Vec::new();
        for chat in chats {
            let depth = outbox.backlog_depth(chat);
            let Some((state, until)) = outbox.gate.health(chat, now, depth) else {
                continue;
            };
            let key = outbox.gate.label(Some(chat)).to_string();
            let label = if chat == private {
                "Личный чат".to_owned()
            } else if chat == primary {
                "Основной форум".to_owned()
            } else {
                // No registry indices (which reveal other groups), topic titles or paths.
                format!("Форум · {}", &key[..6])
            };
            rows.push((
                TelegramDestination {
                    key,
                    label,
                    state,
                    remaining_ms: 0,
                    backlog: depth as u32,
                },
                until,
            ));
        }
        rows.sort_unstable_by(|a, b| a.0.key.cmp(&b.0.key));
        Projection { epoch, rows }
    }
}
