//! One blocking writer for admission and per-destination transitions. The
//! actor owns routing and ordering, never a second copy of the input text.
pub(super) mod parts;
use super::*;
use crate::hub::answers::{
    self, Ack, Binding, Key, Part, Store, Target,
    pool::{Admission, Permit, Pool},
};
use crate::hub::ingress::{HookInput, StopAck};
use parts::Copy;

use crate::hub::ingress::replies::{Grant, Port, ReplyAck, ReplyInput, Request};

const REPLY_TTL: Duration = Duration::from_secs(5);

enum Source {
    Stop(Box<HookPost>, StopAck),
    Reply(Key, ReplyAck),
}
struct Proposal {
    source: Source,
    binding: Binding,
    key: Key,
}

enum Write {
    Admit(Box<Proposal>, Permit, String, Vec<Target>),
    Start(Key, Target),
    Finish(Part, answers::Outcome),
    Cancel(Key, Target),
}

enum Report {
    Admitted(Box<Proposal>, Result<Ack, answers::Error>),
    Started(Key, Target, Result<answers::Dispatch, answers::Error>),
    Finished(Part, answers::Outcome, Result<(), answers::Error>),
}

pub(super) struct Written(Box<Report>);

impl std::fmt::Debug for Written {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Answer admission")
    }
}

fn writer(mut store: Store, mut rx: mpsc::Receiver<Write>, done: mpsc::UnboundedSender<Done>) {
    while let Some(write) = rx.blocking_recv() {
        let report = match write {
            Write::Admit(proposal, permit, text, targets) => {
                // No producer clears arbitrary assistant text for disk.
                let result = store.admit(
                    permit,
                    proposal.binding,
                    text,
                    answers::Retention::Memory,
                    &targets,
                );
                Report::Admitted(proposal, result)
            }
            Write::Start(key, target) => Report::Started(key, target, store.start(key, target)),
            Write::Finish(part, outcome) => {
                Report::Finished(part, outcome, store.finish(part, outcome))
            }
            Write::Cancel(key, target) => {
                if store.cancel(key, target).is_err() {
                    warn!("cannot persist withdrawal; answer remains fenced");
                }
                continue;
            }
        };
        let _ = done.send(Done::StopWritten(Written(Box::new(report))));
    }
}

pub(super) struct Stops {
    pub(super) pool: Pool,
    writes: mpsc::Sender<Write>,
    pub(super) worker: JoinHandle<()>,
    copies: VecDeque<Copy>,
    writing: usize,
    grants: HashMap<u64, (Binding, Instant, Port)>,
    topics: Vec<(Binding, Chat, Instant, HookInput)>,
}

impl Slots {
    pub(in crate::hub) fn stop_admission(&mut self, store: Store) -> Pool {
        let pool = store.pool();
        self.mirror.pool = Some(pool.clone());
        let (writes, rx) = mpsc::channel(MAX_QUEUED_MESSAGES);
        let done = self.done_tx.clone();
        let worker = tokio::task::spawn_blocking(move || writer(store, rx, done));
        self.stops = Some(Stops {
            pool: pool.clone(),
            writes,
            worker,
            copies: VecDeque::new(),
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
        if !self.matches_slot_device(
            &input.post.session_id,
            &input.post.host,
            input.post.enrolled.as_deref(),
        ) {
            return;
        }
        self.offer_stop(input, false);
    }

    fn offer_stop(&mut self, input: HookInput, new_topic: bool) {
        let current = self.current_codex_stop(&input.post);
        let destinations = if crate::wire::codex_thread(&input.post.session_id).is_some() {
            let Some(places) = self.codex_stop_destinations(&input.post) else {
                return;
            };
            if input.stop.is_none() {
                return;
            }
            Some(places)
        } else {
            None
        };
        let HookInput { mut post, stop } = input;
        let Some(ack) = stop else {
            self.on_hook(&post);
            return;
        };
        let session = &post.session_id;
        if self.registry.groups_only()
            && (self.local_only(session)
                || destinations.as_ref().is_some_and(Vec::is_empty)
                || self.local_stop(&post))
        {
            // Terminal-only turns are complete here. Refusing them would
            // spool their answer for an unrelated future audience.
            if let HookEvent::Stop {
                last_assistant_message,
                ..
            } = &mut post.event
            {
                *last_assistant_message = None;
            }
            if current {
                self.on_hook(&post);
            }
            ack.complete(true);
            return;
        }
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
                        .find(|view| self.registry.usable_view(view))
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
            background,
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
            .filter(|_| current)
            .and_then(|id| self.origins.get(session)?.peek(id));
        let mut targets = self.answer_targets(place, text, origin, new_topic);
        if let Some(places) = destinations {
            targets.retain(|t| places.contains(&t.place));
        }
        let text = std::mem::take(text);
        post.event = HookEvent::Stop {
            prompt_id: prompt_id.take(),
            last_assistant_message: None,
            background: background.take(),
        };
        let session_name = short(session).to_owned();
        let source = Source::Stop(Box::new(post), ack);
        self.offer_answer(source, binding, permit, text, targets, session_name);
    }

    pub(super) fn reply_deadline(&self, deadline: Instant) -> Instant {
        let Some(stops) = &self.stops else {
            return deadline;
        };
        let deadline = stops.retry_deadline(deadline);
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
        let targets = self.answer_targets(place, &text, None, false);
        self.offer_answer(
            Source::Reply(key, ack),
            binding,
            permit,
            text,
            targets,
            short(session).to_owned(),
        );
    }

    fn offer_answer(
        &mut self,
        source: Source,
        binding: Binding,
        permit: Permit,
        text: String,
        mut targets: Vec<Target>,
        session_name: String,
    ) {
        let Some(stops) = &self.stops else { return };
        let retained = text.capacity() + targets.len() * 1536 + 2048;
        let wanted = targets.len();
        targets.retain(|t| stops.can_retain(t.place.chat, retained));
        if targets.len() < wanted && !targets.is_empty() {
            warn!(
                omitted = wanted - targets.len(),
                "answer backlog full in slow chats; admitting only available copies"
            );
        }
        // If no destination can take even the first part, refuse BEFORE
        // committing. A single saturated queue never vetoes the other views.
        if !targets.iter().any(|t| self.answer_room(t.place)) {
            return;
        }
        let key = match &source {
            Source::Stop(post, _) => Key::stop(&post.event_id),
            Source::Reply(key, _) => *key,
        };
        let mut separating = HashSet::new();
        for t in &targets {
            if self.registry.slots[binding.slot.0]
                .views
                .iter()
                .any(|v| v.place() == Some(t.place) && v.pending_separator.is_some())
            {
                separating.insert(t.place);
                self.mark_waiting(binding.slot, t.place, Instant::now());
            }
        }
        let Some(stops) = &mut self.stops else { return };
        let proposal = Box::new(Proposal {
            source,
            binding,
            key,
        });
        // Keep the masks, origin/stream holds and barriers charged until the
        // last copy retires, including waits behind a previous answer.
        let Ok(copy_budget) = stops.pool.ticket(
            crate::hub::answers::pool::Lane::Admission,
            1,
            targets.len() * 1536,
        ) else {
            return;
        };
        let copies: Vec<_> = targets
            .iter()
            .map(|&target| {
                Copy::held(
                    key,
                    target,
                    binding.slot,
                    &session_name,
                    copy_budget.clone(),
                    retained,
                    separating.contains(&target.place),
                )
            })
            .collect();
        if stops
            .writes
            .try_send(Write::Admit(proposal, permit, text, targets))
            .is_ok()
        {
            stops.writing += 1;
            // Register before the writer answers: unshare can race the fsync.
            stops.copies.extend(copies);
        }
    }

    pub(super) fn stop_written(&mut self, Written(report): Written) {
        let (proposal, result) = match *report {
            Report::Admitted(proposal, result) => (proposal, result),
            Report::Started(key, target, result) => {
                return self.answer_started(key, target, result);
            }
            Report::Finished(part, outcome, result) => {
                return self.answer_finished(part, outcome, result);
            }
        };
        let stops = self.stops.as_mut().expect("enabled");
        stops.writing -= 1;
        let Proposal {
            source,
            binding,
            key,
        } = *proposal;
        if !matches!(result, Ok(Ack::Stored)) {
            stops.copies.retain(|c| c.key != key || c.committed);
            match result {
                Ok(Ack::Duplicate) => {
                    if let Source::Stop(_, ack) = source {
                        ack.complete(true);
                    }
                }
                Err(error) => warn!(?error, "answer admission refused"),
                _ => unreachable!(),
            }
            return;
        }
        for copy in stops.copies.iter_mut().filter(|c| c.key == key) {
            copy.committed = true;
        }
        match source {
            Source::Stop(post, ack) => {
                if self.stop_binding(&post.session_id) == Some(binding)
                    && self.current_codex_stop(&post)
                {
                    self.on_hook(&post);
                    if let HookEvent::Stop { prompt_id, .. } = &post.event {
                        // Only the key traverses the origin/turn/separator holds.
                        self.on_turn_answer(&post.session_id, "", prompt_id.as_deref(), Some(key));
                    }
                } else {
                    // A committed answer still belongs to the old slot, never
                    // to whatever session or new publication is current now.
                    self.release_answer(key, None, None);
                }
                ack.complete(true);
            }
            Source::Reply(_, ack) => {
                self.release_answer(key, None, None);
                ack.accepted();
            }
        }
    }
}
