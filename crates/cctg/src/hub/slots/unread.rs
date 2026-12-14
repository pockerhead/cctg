//! Private read state lives outside the fleet ring. Scans are driven by changes
//! in the available roots/readers, attach barriers, hooks and pulse evidence.

use super::*;
use crate::hub::devices::Who;
use crate::hub::unread::{Progress, Stamp};
use cctg_front::proto::{AnswerId, HubFrontMsg, UnreadState};

pub type UnreadFeed = watch::Receiver<Arc<HubFrontMsg>>;

/// Requests for the actor's private feeds. Delivery and unread are negotiated independently.
pub enum UnreadAsk {
    Delivery {
        who: Who,
        reply: oneshot::Sender<DeliveryFeed>,
    },
    Subscribe {
        who: Who,
        reply: oneshot::Sender<UnreadFeed>,
    },
    Viewed {
        who: Who,
        epoch: u64,
        slot: u32,
        session: String,
        generation: u64,
        ids: Vec<AnswerId>,
    },
}

#[derive(Default)]
pub(super) struct Unread {
    scans: HashMap<(PrivateChat, String), Scan>,
    feeds: HashMap<PrivateChat, watch::Sender<Arc<HubFrontMsg>>>,
    subscribing: Option<(PrivateChat, oneshot::Sender<UnreadFeed>)>,
    turn: u64,
}

struct Flight {
    version: u64,
    final_check: bool,
    reply: oneshot::Receiver<ItemsReply>,
}

// One active binding per owner/root. Displacing it drops its receiver, never
// the durable index or another consumer of the same read.
struct Scan {
    stamp: Stamp,
    conn: Option<u64>,
    ended: bool,
    version: u64,
    flight: Option<Flight>,
    state: UnreadState,
    ready: bool,
    wake: Option<Instant>,
    settle: Option<Instant>,
    recover_idle: bool,
    retried_gap: bool,
    last_turn: u64,
}

impl Scan {
    fn new(stamp: Stamp, conn: Option<u64>, ended: bool) -> Self {
        Self {
            stamp,
            conn,
            ended,
            version: 0,
            flight: None,
            state: if conn.is_some() {
                UnreadState::CatchingUp
            } else {
                UnreadState::Unavailable
            },
            ready: conn.is_some(),
            wake: None,
            settle: None,
            recover_idle: true,
            retried_gap: false,
            last_turn: 0,
        }
    }

    fn signal(&mut self, reconcile: bool) {
        self.version = self.version.wrapping_add(1);
        self.ready = self.conn.is_some();
        self.wake = None;
        self.retried_gap = false;
        if reconcile {
            self.recover_idle = true;
            if self.ready {
                self.state = UnreadState::CatchingUp;
            }
        }
    }

    fn poll(&mut self, registry: &mut Registry, now: Instant, options: &Options, working: bool) {
        if working {
            self.settle = None;
            self.recover_idle = false;
        }
        if self.wake.is_some_and(|at| at <= now) {
            self.wake = None;
            self.ready = true;
        }
        let Some(flight) = &mut self.flight else {
            return;
        };
        let result = match flight.reply.try_recv() {
            Err(oneshot::error::TryRecvError::Empty) => return,
            Err(oneshot::error::TryRecvError::Closed) => ItemsReply::Failed(ReadError::Unavailable),
            Ok(result) => result,
        };
        let current = flight.version == self.version;
        let final_check = current && flight.final_check && self.settle.is_some() && !working;
        self.flight = None;
        let unsupported = matches!(result, ItemsReply::Failed(ReadError::Unsupported));
        let progress = match result {
            ItemsReply::Page(page) => {
                registry.apply_unread(&self.stamp, &page, current && (self.ended || final_check))
            }
            ItemsReply::Failed(ReadError::Busy) if current => {
                self.wake = Some(now + options.stream_every);
                return;
            }
            ItemsReply::Failed(_) => Progress::Unavailable,
        };
        // A pre-barrier response can advance a contiguous prefix, but cannot
        // finish the reconciliation requested by a later subscriber or Stop.
        if !current {
            return;
        }
        if progress != Progress::Gap {
            self.retried_gap = false;
        }
        match progress {
            Progress::More | Progress::Reset => {
                self.ready = true;
                self.state = UnreadState::CatchingUp;
                return;
            }
            Progress::Gap if !self.retried_gap => {
                self.retried_gap = true;
                self.ready = true;
                self.state = UnreadState::CatchingUp;
                return;
            }
            Progress::Pending => {
                self.state = UnreadState::CatchingUp;
                if self.recover_idle && !working && self.settle.is_none() {
                    self.settle = Some(now + options.hold_answer);
                }
            }
            Progress::Eof => self.state = UnreadState::Fresh,
            _ => self.state = UnreadState::Unavailable,
        }
        self.recover_idle = false;
        if final_check || unsupported {
            self.settle = None;
        } else if let Some(until) = self.settle {
            // Even an early empty EOF needs a read *started* after the window.
            self.wake = Some((now + options.stream_every).min(until));
            if self.state == UnreadState::Fresh {
                self.state = UnreadState::CatchingUp;
            }
        }
    }
}

impl Unread {
    pub(super) fn deadline(&self, deadline: Instant) -> Instant {
        self.scans
            .values()
            .filter_map(|s| s.wake)
            .fold(deadline, Instant::min)
    }

    pub(super) fn hook(&mut self, session: &str, event: &HookEvent, hold: Duration) {
        for scan in self
            .scans
            .values_mut()
            .filter(|s| s.stamp.session == session)
        {
            match event {
                HookEvent::Stop { .. } => {
                    scan.signal(true);
                    scan.settle = Some(Instant::now() + hold);
                }
                HookEvent::SessionStart { .. } => {
                    scan.settle = None;
                    scan.signal(true);
                }
                HookEvent::UserPromptSubmit { .. } | HookEvent::ToolStart { .. } => {
                    scan.settle = None;
                    scan.recover_idle = false;
                }
                _ => {}
            }
        }
    }

    pub(super) fn page(
        &mut self,
        session: &str,
        page: &transcript::ItemPage,
        source: Option<&ReadKey>,
    ) {
        if page.missing || (!page.reset && page.to <= page.from) {
            return;
        }
        for scan in self
            .scans
            .values_mut()
            .filter(|s| s.stamp.session == session)
        {
            // The matching index waiter already gets this reset. In particular
            // an invalid reset must not keep scheduling its own retry.
            if scan.flight.is_some()
                && source
                    .is_some_and(|key| Some(key.conn) == scan.conn && key.at == scan.stamp.at())
            {
                continue;
            }
            if page.reset || scan.stamp.next.is_none_or(|next| page.to > next) {
                scan.signal(page.reset);
            }
        }
    }
}

impl Slots {
    pub fn unread_asks(&mut self) -> mpsc::Sender<UnreadAsk> {
        let (tx, rx) = mpsc::channel(64);
        self.unread_asks = Some(rx);
        tx
    }

    pub(super) fn on_unread_ask(&mut self, ask: UnreadAsk) {
        let who = match &ask {
            UnreadAsk::Delivery { who, .. }
            | UnreadAsk::Subscribe { who, .. }
            | UnreadAsk::Viewed { who, .. } => who,
        };
        let Who::Frontend { owner, .. } = who else {
            return;
        };
        let owner = *owner;
        if !self.options.allowlist.is_owner(owner.expose())
            || !self
                .options
                .devices
                .as_ref()
                .is_some_and(|devices| devices.is_active(who))
        {
            return;
        }
        let Some(bus) = &self.fleet else { return };
        match ask {
            UnreadAsk::Delivery { who, reply } => self.subscribe_delivery(who, reply),
            UnreadAsk::Subscribe { reply, .. } => {
                self.registry.register_reader(owner);
                for scan in self
                    .unread
                    .scans
                    .values_mut()
                    .filter(|s| s.stamp.owner == owner)
                {
                    scan.signal(true);
                }
                // The run loop publishes after pump, before accepting another ask.
                self.unread.subscribing = Some((owner, reply));
            }
            UnreadAsk::Viewed {
                epoch,
                slot,
                session,
                generation,
                ids,
                ..
            } => {
                if bus.epoch() == epoch && !ids.is_empty() {
                    self.registry.mark_viewed(
                        owner,
                        SlotId(slot as usize),
                        &session,
                        generation,
                        &ids,
                    );
                }
            }
        }
    }

    pub(super) fn pump_unread(&mut self) {
        if self.registry.readers.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut old = std::mem::take(&mut self.unread.scans);
        self.unread.scans.reserve(old.len());
        let mut ready = Vec::new();
        // Batch the fallback half of folder_reader: after trying the root's
        // own reader, all roots in a folder prefer the lowest live ordinal.
        // In particular, do not rescan the entire fleet per ended root.
        let mut folders = HashMap::new();
        for (index, slot) in self.registry.slots.iter().enumerate() {
            if let Some((session, conn)) = self.live_agent(SlotId(index))
                && self.reader(&session) == Some(conn)
            {
                let best = folders
                    .entry((&slot.host, &slot.folder_key))
                    .or_insert((slot.ordinal, conn));
                if slot.ordinal < best.0 {
                    *best = (slot.ordinal, conn);
                }
            }
        }
        for (index, slot) in self.registry.slots.iter().enumerate() {
            let Some(session) = slot.current_session.as_ref().filter(|_| !slot.archived) else {
                continue;
            };
            if self
                .registry
                .sessions
                .get(session)
                .and_then(|entry| entry.slot)
                != Some(SlotId(index))
            {
                continue;
            }
            let ended = !self.registry.is_live_top_level(session);
            let conn = self
                .current_slot(session)
                .and_then(|_| self.reader(session))
                .or_else(|| {
                    folders
                        .get(&(&slot.host, &slot.folder_key))
                        .map(|&(_, conn)| conn)
                });
            for owner in self.registry.unread_owners() {
                let Some(stamp) = self.registry.unread_stamp(owner, session) else {
                    continue;
                };
                let key = (owner, session.clone());
                let mut scan = old
                    .remove(&key)
                    .filter(|s| s.stamp == stamp)
                    .unwrap_or_else(|| Scan::new(stamp, conn, ended));
                if scan.conn != conn || scan.ended != ended {
                    // A Stop window belongs to the file, not to the reader. A
                    // replacement may return before the final line is flushed.
                    scan.conn = conn;
                    scan.ended = ended;
                    scan.flight = None;
                    scan.signal(true);
                }
                if conn.is_none() {
                    scan.state = UnreadState::Unavailable;
                    self.unread.scans.insert(key, scan);
                } else if scan.ready
                    || scan.flight.is_some()
                    || scan.wake.is_some_and(|at| at <= now)
                {
                    ready.push((key, scan));
                } else {
                    self.unread.scans.insert(key, scan);
                }
            }
        }
        // Fair among siblings borrowing one reader, including long multi-page
        // catchups. Do not fill the client queue with work waiting for capacity.
        ready.sort_by_key(|(_, scan)| scan.last_turn);
        for (binding, mut scan) in ready {
            let working = self.activity.get(&binding.1).is_some_and(Activity::working);
            scan.poll(&mut self.registry, now, &self.options, working);
            if scan.flight.is_none() {
                // The next pump must still recognize this completed scan.
                let Some(stamp) = self.registry.unread_stamp(binding.0, &binding.1) else {
                    continue;
                };
                scan.stamp = stamp;
            }
            if scan.ready
                && scan.flight.is_none()
                && let Some(conn) = scan.conn
            {
                self.queue_scan(&mut scan, conn, now);
            }
            self.unread.scans.insert(binding, scan);
        }
    }

    fn queue_scan(&mut self, scan: &mut Scan, conn: u64, now: Instant) {
        let key = ReadKey {
            conn,
            session: scan.stamp.session.clone(),
            agent: None,
            at: scan.stamp.at(),
        };
        // Never borrow a page already sent before the baseline, attach,
        // reset or final-EOF barrier. A not-yet-sent key is safe to share.
        if self.item_reads.contains_key(&key) {
            return;
        }
        if !self.item_queue.iter().any(|(k, _)| k == &key) {
            let load = self.item_load.get(&conn).copied().unwrap_or(0)
                + self
                    .item_queue
                    .iter()
                    .filter(|(k, _)| k.conn == conn)
                    .count();
            if load >= MAX_AGENT_ITEM_READS || self.item_queue.len() >= MAX_QUEUED_ITEM_READS {
                return;
            }
        }
        let (reply, rx) = oneshot::channel();
        self.share_item_read(key, reply, true);
        self.unread.turn += 1;
        scan.last_turn = self.unread.turn;
        scan.ready = false;
        scan.flight = Some(Flight {
            version: scan.version,
            final_check: scan.settle.is_some_and(|until| now >= until),
            reply: rx,
        });
    }

    pub(super) fn publish_unread(&mut self) {
        let Some(bus) = &self.fleet else { return };
        for owner in self.registry.unread_owners() {
            let topics: Vec<_> = bus
                .current()
                .roots_for(fleet::Viewer::Owner)
                .filter_map(|session| {
                    let scan = self.unread.scans.get(&(owner, session.to_owned()))?;
                    self.registry.unread_topic(owner, session, scan.state)
                })
                .collect();
            let cursor = bus.cursor();
            let stream = self.unread.feeds.entry(owner);
            match stream {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(
                        watch::channel(Arc::new(HubFrontMsg::Unread {
                            cursor,
                            revision: 1,
                            topics,
                        }))
                        .0,
                    );
                }
                std::collections::hash_map::Entry::Occupied(entry) => {
                    let tx = entry.get();
                    let revision = match tx.borrow().as_ref() {
                        HubFrontMsg::Unread {
                            revision,
                            topics: old,
                            ..
                        } if old != &topics => revision + 1,
                        _ => continue,
                    };
                    tx.send_replace(Arc::new(HubFrontMsg::Unread {
                        cursor,
                        revision,
                        topics,
                    }));
                }
            }
        }
        if let Some((owner, reply)) = self.unread.subscribing.take()
            && let Some(tx) = self.unread.feeds.get(&owner)
        {
            let _ = reply.send(tx.subscribe());
        }
    }
}
