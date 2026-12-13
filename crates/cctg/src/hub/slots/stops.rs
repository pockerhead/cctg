//! Stop and Reply acceptance is separate from delivery. One bounded writer, one result
//! per event. Until independent dispatch lands, observe the existing turn
//! pipeline's primary and twin completions; never submit a second copy.
use super::*;
use crate::hub::answers::{
    self, Binding, Key, Part, StopBundle, Store, Target,
    pool::{Admission, Lane, Lease, Permit, Pool},
};
use crate::hub::ingress::{HookInput, StopAck};

use crate::hub::ingress::replies::{Grant, Port, ReplyAck, ReplyInput, Request};

const REPLY_TTL: Duration = Duration::from_secs(5);

enum Source {
    Stop(Box<HookPost>, StopAck),
    Reply(Key, ReplyAck),
}
struct Proposal {
    source: Source,
    binding: Binding,
    place: Place,
    count: usize,
    leases: Vec<Lease>,
}

enum Write {
    Admit(Box<Proposal>, Permit, String, Vec<Target>),
    Finish(Vec<(Part, answers::Outcome)>),
}

pub(super) struct Written(Box<Proposal>, Result<Option<StopBundle>, answers::Error>);

impl std::fmt::Debug for Written {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Answer admission")
    }
}

fn writer(mut store: Store, mut rx: mpsc::Receiver<Write>, done: mpsc::UnboundedSender<Done>) {
    while let Some(write) = rx.blocking_recv() {
        match write {
            Write::Admit(proposal, permit, text, targets) => {
                let result = store.admit_handoff(permit, proposal.binding, text, &targets);
                let _ = done.send(Done::StopWritten(Written(proposal, result)));
            }
            Write::Finish(outcomes) => {
                for (part, outcome) in outcomes {
                    if store.finish(part, outcome).is_err() {
                        warn!("cannot persist answer completion; answer remains fenced");
                        break;
                    }
                }
            }
        }
    }
}

struct Receipt {
    parts: Vec<Part>,
    // Each legacy operation is either the primary dispatch or a mirror id.
    pending: HashMap<(bool, u64), Place>,
    confirmed: HashMap<Place, usize>,
    expected: usize,
    _leases: Vec<Lease>,
}

pub(super) struct Stops {
    pool: Pool,
    writes: mpsc::Sender<Write>,
    pub(super) worker: JoinHandle<()>,
    receipts: HashMap<Key, Receipt>,
    sending: Option<Key>,
    writing: usize,
    grants: HashMap<u64, (Binding, Instant, Port)>,
    topics: Vec<(Binding, Chat, Instant, HookInput)>,
}

impl Stops {
    pub(super) fn allows(&self, place: Place) -> bool {
        self.sending.is_none_or(|key| {
            self.receipts
                .get(&key)
                .is_some_and(|r| r.parts.iter().any(|p| p.target.place == place))
        })
    }

    pub(super) fn track(&mut self, twin: bool, id: u64, place: Place) {
        if let Some(receipt) = self.sending.and_then(|key| self.receipts.get_mut(&key)) {
            receipt.pending.insert((twin, id), place);
        }
    }

    pub(super) fn answered(&mut self, twin: bool, id: u64, sent: bool) {
        let Some((&key, receipt)) = self
            .receipts
            .iter_mut()
            .find(|(_, r)| r.pending.contains_key(&(twin, id)))
        else {
            return;
        };
        let place = receipt.pending.remove(&(twin, id)).expect("tracked send");
        if sent {
            *receipt.confirmed.entry(place).or_default() += 1;
        }
        self.settle(key);
    }

    fn settle(&mut self, key: Key) {
        if !self
            .receipts
            .get(&key)
            .is_some_and(|r| r.pending.is_empty())
        {
            return;
        }
        let receipt = self.receipts.remove(&key).expect("settled receipt");
        let outcomes = receipt
            .parts
            .into_iter()
            .map(|part| {
                let confirmed =
                    receipt.confirmed.get(&part.target.place) == Some(&receipt.expected);
                (
                    part,
                    if confirmed {
                        answers::Outcome::Confirmed
                    } else {
                        answers::Outcome::Unknown
                    },
                )
            })
            .collect();
        // At most one command per held answer. The RAM cap is half the
        // channel bound; producers cannot consume the completion reserve.
        if self.writes.try_send(Write::Finish(outcomes)).is_err() {
            warn!("Answer writer unavailable; answer remains fenced");
        }
    }
}

impl Slots {
    pub(in crate::hub) fn stop_admission(&mut self, store: Store) -> Pool {
        let pool = store.pool();
        let (writes, rx) = mpsc::channel(MAX_QUEUED_MESSAGES);
        let done = self.done_tx.clone();
        let worker = tokio::task::spawn_blocking(move || writer(store, rx, done));
        self.stops = Some(Stops {
            pool: pool.clone(),
            writes,
            worker,
            receipts: HashMap::new(),
            sending: None,
            writing: 0,
            grants: HashMap::new(),
            topics: Vec::new(),
        });
        pool
    }

    /// Only after closing ingress: don't drop an already committed writer
    /// result (and answer 503) while shutting down. Never wait for Telegram.
    pub(super) async fn drain_admissions(&mut self, done: &mut mpsc::UnboundedReceiver<Done>) {
        while let Some(stops) = &self.stops
            && stops.writing != 0
        {
            tokio::select! {
                Some(result) = done.recv() => self.on_done(result),
                () = stops.writes.closed() => break,
            }
        }
    }

    pub(super) fn admit_new_topics(&mut self) {
        let Some(stops) = &mut self.stops else { return };
        for (binding, chat, until, input) in std::mem::take(&mut stops.topics) {
            if self.stop_binding(&input.post.session_id) != Some(binding) || Instant::now() >= until
            {
                continue;
            }
            match self.registry.place(binding.slot) {
                Some(place) if place.chat == chat => self.offer_stop(input, true),
                None => self
                    .stops
                    .as_mut()
                    .expect("enabled")
                    .topics
                    .push((binding, chat, until, input)),
                _ => {} // A fallback or newly shared forum was not authorized.
            }
        }
    }

    fn stop_binding(&self, session: &str) -> Option<Binding> {
        let slot = self.current_slot(session)?;
        let run = self.registry.sessions.get(session)?.seen;
        Some(Binding::new(slot, session, run, None))
    }

    pub(super) fn accept_input(&mut self, input: HookInput) {
        self.offer_stop(input, false);
    }

    fn offer_stop(&mut self, input: HookInput, new_topic: bool) {
        let HookInput { mut post, stop } = input;
        let Some(ack) = stop else {
            self.on_hook(&post);
            return;
        };
        let session = &post.session_id;
        let Some(binding) = self.stop_binding(session) else {
            // Unknown/ended sessions have no turn publication. A nested run
            // still updates its parent's existing block, never its own topic.
            self.on_hook(&post);
            ack.complete(true);
            return;
        };
        let Some(place) = self.registry.place(binding.slot) else {
            // Before the first topic exists the old private path waited for
            // creation. Keep only a staged proposal, never a successful id.
            if self.registry.private
                && let Some(stops) = &mut self.stops
                && stops.topics.len() < 8
                && let Some(view) = self.registry.slot(binding.slot).and_then(|slot| {
                    slot.views
                        .iter()
                        .find(|view| self.registry.usable(view.chat))
                })
            {
                stops.topics.push((
                    binding,
                    view.chat,
                    Instant::now() + Duration::from_secs(5),
                    HookInput {
                        post,
                        stop: Some(ack),
                    },
                ));
            }
            return;
        };
        let HookEvent::Stop {
            last_assistant_message: Some(text),
            prompt_id,
        } = &mut post.event
        else {
            return;
        };
        let Some(stops) = &self.stops else { return };
        let key = Key::stop(&post.event_id);
        let Ok(Admission::First(permit)) = stops.pool.begin(
            key,
            binding,
            text.capacity(),
            Instant::now() + Duration::from_secs(5),
        ) else {
            return;
        };
        let origin = prompt_id
            .as_deref()
            .and_then(|id| self.origins.get(session)?.peek(id));
        let targets: Vec<_> = std::iter::once(place)
            .chain(
                self.primary_mirrors(place)
                    .into_iter()
                    .filter(|_| !new_topic),
            )
            .map(|at| Target {
                place: at,
                generation: 0,
                parts: 1,
                rich: self.rich_in(at),
                reply_to: origin.filter(|o| o.place == at).map(|o| o.id),
            })
            .collect();
        let count = text_ops(
            place,
            session,
            text,
            TextKind::Answer(origin),
            self.rich_anywhere(place),
        )
        .len();
        let text = std::mem::take(text);
        post.event = HookEvent::Stop {
            prompt_id: prompt_id.take(),
            last_assistant_message: None,
        };
        let source = Source::Stop(Box::new(post), ack);
        self.offer_answer(source, binding, permit, text, targets, count);
    }

    pub(super) fn reply_deadline(&self, deadline: Instant) -> Instant {
        let Some(stops) = &self.stops else {
            return deadline;
        };
        stops
            .grants
            .values()
            .map(|(_, at, _)| *at)
            .fold(deadline, Instant::min)
    }

    pub(super) fn expire_replies(&mut self) {
        let Some(stops) = &mut self.stops else { return };
        let now = Instant::now();
        stops.grants.retain(|conn, (binding, expires, port)| {
            let valid = now < *expires
                && port.unused()
                && self.conns.get(conn).is_some_and(|c| {
                    self.registry.sessions.get(&c.session).is_some_and(|entry| {
                        entry.agent == Some(*conn)
                            && self.registry.is_live_top_level(&c.session)
                            && entry.slot == Some(binding.slot)
                            && self
                                .registry
                                .slot(binding.slot)
                                .is_some_and(|s| s.current_session.as_ref() == Some(&c.session))
                            && *binding
                                == Binding::new(binding.slot, &c.session, entry.seen, Some(*conn))
                    })
                });
            if !valid {
                port.revoke()
            }
            valid
        });
    }

    pub(super) fn offer_reply(
        &mut self,
        conn: u64,
        session: &str,
        ReplyInput(request, ack): ReplyInput,
    ) {
        let Some((_, slot)) = self.live_reply_slot(conn, session) else {
            return;
        };
        let Some(place) = self.registry.place(slot) else {
            return;
        };
        let binding = Binding::new(
            slot,
            session,
            self.registry.sessions[session].seen,
            Some(conn),
        );
        let expires = Instant::now() + REPLY_TTL;
        let Some(stops) = &mut self.stops else { return };
        let (key, permit, text) = match request {
            Request::Reserve { id, bytes, port } => {
                if stops
                    .grants
                    .get(&conn)
                    .is_some_and(|(_, until, p)| *until > Instant::now() && p.unused())
                {
                    return;
                }
                let key = Key::reply();
                let Ok(Admission::First(permit)) = stops.pool.begin(key, binding, bytes, expires)
                else {
                    return;
                };
                let token = crate::wire::random_u64();
                port.install(Grant {
                    id,
                    token,
                    limit: bytes,
                    binding,
                    key,
                    permit,
                });
                if ack.grant(id, token) {
                    stops.grants.insert(conn, (binding, expires, port));
                } else {
                    port.revoke()
                }
                return;
            }
            Request::Body { grant, text } => {
                if grant.binding != binding || Instant::now() >= grant.permit.expires {
                    return;
                }
                (grant.key, grant.permit, text)
            }
            Request::Legacy { lease, text } => {
                let Ok((key, permit)) = lease.into_reply(binding, expires) else {
                    return;
                };
                (key, permit, text)
            }
        };
        self.finish_origin_read(session);
        let targets = std::iter::once(place)
            .chain(self.primary_mirrors(place))
            .map(|at| Target {
                place: at,
                generation: 0,
                parts: 1,
                rich: self.rich_in(at),
                reply_to: None,
            })
            .collect();
        let count = text_ops(
            place,
            session,
            &text,
            TextKind::Reply(None),
            self.rich_anywhere(place),
        )
        .len();
        self.offer_answer(
            Source::Reply(key, ack),
            binding,
            permit,
            text,
            targets,
            count,
        );
    }

    fn offer_answer(
        &mut self,
        source: Source,
        binding: Binding,
        permit: Permit,
        text: String,
        targets: Vec<Target>,
        count: usize,
    ) {
        let Some(stops) = &self.stops else { return };
        let place = targets[0].place;
        // Reserve the legacy primary queue across the write; refuse the
        // whole answer before committing if any reservation fails.
        if count == 0 || self.queued_for(Some(place.chat)) + count > MAX_QUEUED_MESSAGES {
            return;
        }
        let mut leases = Vec::new();
        for target in &targets {
            for _ in 0..count {
                let Ok(lease) = stops.pool.charge(Lane::Delivery(target.place.chat), 256) else {
                    return;
                };
                leases.push(lease);
            }
        }
        let proposal = Box::new(Proposal {
            source,
            binding,
            place,
            count,
            leases,
        });
        if stops
            .writes
            .try_send(Write::Admit(proposal, permit, text, targets))
            .is_ok()
        {
            self.stops.as_mut().expect("enabled").writing += 1;
            self.count_queued(Some(place.chat), count);
        }
    }

    pub(super) fn stop_written(&mut self, Written(proposal, result): Written) {
        self.stops.as_mut().expect("enabled").writing -= 1;
        let Proposal {
            source,
            binding,
            place,
            count,
            leases,
        } = *proposal;
        self.uncount_queued(Some(place.chat), count);
        let bundle = match result {
            Err(error) => {
                warn!(?error, "answer admission refused");
                return;
            }
            Ok(None) => {
                if let Source::Stop(_, ack) = source {
                    ack.complete(true);
                }
                return;
            }
            Ok(Some(bundle)) => bundle,
        };
        let key = match &source {
            Source::Stop(post, _) => Key::stop(&post.event_id),
            Source::Reply(key, _) => *key,
        };
        let Some(stops) = &mut self.stops else { return };
        let text = bundle.text();
        stops.receipts.insert(
            key,
            Receipt {
                parts: bundle.parts.clone(),
                pending: HashMap::new(),
                confirmed: HashMap::new(),
                expected: count,
                _leases: leases,
            },
        );
        match source {
            Source::Stop(post, ack) => {
                if self.stop_binding(&post.session_id) == Some(binding)
                    && self.registry.place(binding.slot) == Some(place)
                {
                    // The post no longer carries a body: no second enqueue.
                    self.on_hook(&post);
                    if let HookEvent::Stop { prompt_id, .. } = &post.event {
                        self.on_turn_answer(
                            &post.session_id,
                            text,
                            prompt_id.as_deref(),
                            Some(key),
                        );
                    }
                } else {
                    self.end_stop_send(Some(key));
                }
                ack.complete(true);
            }
            Source::Reply(_, ack) => {
                // The old link may already be gone. A committed body belongs
                // to that run, not to whichever agent subsequently connects.
                let session = self
                    .registry
                    .slot(binding.slot)
                    .and_then(|s| s.current_session.clone());
                if let Some(session) = session
                    && let Some(mut current) = self.stop_binding(&session)
                    && {
                        current.conn = binding.conn;
                        current == binding
                    }
                    && self.registry.place(binding.slot) == Some(place)
                {
                    let kind = TextKind::Reply(Some(key));
                    if self.behind_drain(binding.slot, Instant::now()) {
                        self.hold_after_separator(binding.slot, place, &session, text, kind);
                    } else {
                        self.send_text(place, &session, text, kind);
                    }
                } else {
                    self.end_stop_send(Some(key));
                }
                ack.accepted();
            }
        }
    }

    pub(super) fn begin_stop_send(&mut self, key: Option<Key>, place: Place, count: usize) -> bool {
        let Some(key) = key else { return true };
        let Some(stops) = &mut self.stops else {
            return false;
        };
        let Some(receipt) = stops.receipts.get_mut(&key) else {
            return false;
        };
        if !receipt.pending.is_empty() {
            return false;
        }
        if receipt
            .parts
            .first()
            .is_none_or(|p| p.target.place != place)
        {
            stops.settle(key);
            return false;
        }
        receipt.expected = count;
        stops.sending = Some(key);
        true
    }

    pub(super) fn end_stop_send(&mut self, key: Option<Key>) {
        if let (Some(key), Some(stops)) = (key, &mut self.stops) {
            stops.sending = None;
            stops.settle(key);
        }
    }
}
