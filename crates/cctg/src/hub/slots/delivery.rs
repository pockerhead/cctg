//! Slots owns every logical id until its terminal completion, including
//! jobs waiting locally, in a scheduler, merged, or waiting in done_rx.
//! No task is spawned for an offer that did not fit.
use super::*;
use crate::hub::answers::pool::{Lane, Ticket};
use crate::hub::handoff::weight;
use crate::hub::scheduler::{Backlog, Fence, Permit, QUEUE_CAPACITY};

// Even one stalled chat with a full message, mirror and reaction backlog
// cannot take every credit. Reserve the last slots for interactive jobs.
const PER_CHAT: usize = QUEUE_CAPACITY / 2;
const INTERACTIVE: usize = 32;
pub(super) const LIVE_BYTES: usize = 96 << 10;

struct Active {
    closing_keyboard: bool,
    _ticket: Option<Ticket>,
    chat: Option<Chat>,
    place: Option<Place>,
    fence: Fence,
}

pub(super) struct Dispatch {
    pub(super) outbox: Outbox,
    tx: mpsc::Sender<Request>,
    done: mpsc::UnboundedSender<Done>,
    active: HashMap<u64, Active>,
    // The writer can take several round trips for one answer. A later
    // separator or stream post must not slip between its parts.
    barriers: tokio::sync::watch::Sender<HashMap<Place, u64>>,
    counts: HashMap<Option<Chat>, usize>,
    #[cfg(test)]
    pub(super) capture: Option<mpsc::UnboundedSender<(Work, Op)>>,
}

struct Request {
    pending: Backlog,
    ticket: Option<Ticket>,
    seq: u64,
    order: u64,
    work: Work,
    op: Op,
    fence: Fence,
}

impl Dispatch {
    pub(super) fn new(outbox: Outbox, done: mpsc::UnboundedSender<Done>) -> Self {
        let (tx, rx) = mpsc::channel(QUEUE_CAPACITY);
        let (barriers, order) = tokio::sync::watch::channel(HashMap::new());
        tokio::spawn(dispatch_loop(outbox.clone(), rx, done.clone(), order));
        Self {
            outbox,
            tx,
            done,
            active: HashMap::new(),
            barriers,
            counts: HashMap::new(),
            #[cfg(test)]
            capture: None,
        }
    }

    pub(super) fn room(&self, chat: Option<Chat>, urgent: bool) -> bool {
        let reserve = if urgent { 0 } else { INTERACTIVE };
        self.active.len() < QUEUE_CAPACITY - reserve
            && self.counts.get(&chat).copied().unwrap_or(0) < PER_CHAT - reserve
    }

    pub(super) fn barrier(&self, place: Place, first: Option<u64>) {
        self.barriers.send_modify(|map| match first {
            Some(order) => {
                map.insert(place, order);
            }
            None => {
                map.remove(&place);
            }
        });
    }

    pub(super) fn push_answer(
        &mut self,
        seq: u64,
        order: u64,
        op: Op,
        fence: Fence,
        ticket: Ticket,
    ) {
        self.enqueue(
            op.place(),
            Request {
                pending: self.outbox.waiting(op.chat()),
                seq,
                order,
                work: Work::Content,
                op,
                fence,
                ticket: Some(ticket),
            },
        );
    }

    pub(super) fn push(
        &mut self,
        seq: u64,
        work: Work,
        op: Op,
        place: Option<Place>,
        ticket: Option<Ticket>,
    ) {
        self.enqueue(
            place,
            Request {
                pending: self.outbox.waiting(op.chat()),
                seq,
                order: seq,
                work,
                op,
                fence: Fence::default(),
                ticket,
            },
        );
    }

    fn enqueue(&mut self, place: Option<Place>, request: Request) {
        let seq = request.seq;
        #[cfg(test)]
        if let Some(capture) = &self.capture {
            let _ = capture.send((request.work, request.op));
            return;
        }
        let chat = request.op.chat();
        self.active.insert(
            seq,
            Active {
                closing_keyboard: false,
                _ticket: request.ticket.clone(),
                chat,
                place,
                fence: request.fence.clone(),
            },
        );
        *self.counts.entry(chat).or_default() += 1;
        // Channel capacity is covered by active; only shutdown can fail.
        if let Err(error) = self.tx.try_send(request) {
            let job = error.into_inner();
            complete(&self.done, seq, job.work, job.op.posts(), chat, None);
        }
    }

    /// Cancellation fences both queued work and replies to calls that
    /// already left. A paused journal lease isn't a revoked publication.
    pub(super) fn stale(&self, seq: u64) -> bool {
        self.active
            .get(&seq)
            .is_some_and(|a| !a.closing_keyboard && !a.fence.tracked() && a.fence.cancelled())
    }

    pub(super) fn finish(&mut self, seq: u64) -> bool {
        let Some(active) = self.active.remove(&seq) else {
            return false;
        };
        let count = self
            .counts
            .get_mut(&active.chat)
            .expect("active destination");
        *count -= 1;
        if *count == 0 {
            self.counts.remove(&active.chat);
        }
        true
    }

    /// Stop queued attempts, but unlike publication withdrawal keep the
    /// completion: a successful HTTP request still needs its buttons closed.
    pub(super) fn cancel_keyboard(&mut self, seq: u64) {
        if let Some(active) = self.active.get_mut(&seq)
            && !active.fence.cancelled()
        {
            active.closing_keyboard = true;
            active.fence.cancel();
            self.outbox.invalidate();
        }
    }

    pub(super) fn pause_answers(&self, chat: Chat) {
        for active in self.active.values() {
            if active.chat == Some(chat) && active.fence.tracked() {
                active.fence.cancel();
            }
        }
        self.outbox.invalidate();
    }

    pub(super) fn cancel(&self, chat: Chat, topic: Option<Place>) {
        let mut changed = false;
        for active in self.active.values() {
            if active.chat == Some(chat) && (topic.is_none() || active.place == topic) {
                active.fence.cancel();
                changed = true;
            }
        }
        if changed {
            self.outbox.invalidate();
        }
    }
}

impl Slots {
    // The production actor always has Stop admission installed. Standalone
    // legacy actors have no Store or additional producers sharing its pool.
    pub(super) fn reserve_dispatch(
        &self,
        chat: Option<Chat>,
        op: &Op,
        urgent: bool,
        shared_file: bool,
        live: bool,
    ) -> Result<Option<Ticket>, ()> {
        if !self.dispatch.room(chat, urgent) {
            return Err(());
        }
        let Some(stops) = &self.stops else {
            return Ok(None);
        };
        let chat = chat.unwrap_or(self.registry.default_chat());
        let lane = if urgent {
            Lane::Interactive(chat)
        } else if live {
            Lane::Status(chat)
        } else if matches!(op, Op::React { .. }) {
            Lane::Feedback(chat)
        } else {
            Lane::Background(chat)
        };
        let (slots, bytes) = weight(op, shared_file);
        // LiveText can replace the queued revision up to the physical call.
        let bytes = if live { bytes.max(LIVE_BYTES) } else { bytes };
        stops
            .pool
            .ticket(lane, slots, bytes)
            .map(Some)
            .map_err(|_| ())
    }
}

impl Request {
    fn offer(self, outbox: &Outbox, mut permit: Permit, done: mpsc::UnboundedSender<Done>) {
        permit.ticket = self.ticket;
        permit.pending = Some(self.pending);
        let status = match &self.work {
            Work::Status {
                job:
                    StatusJob::Create { content, .. }
                    | StatusJob::Replace { content, .. }
                    | StatusJob::Edit { content, .. },
                ..
            }
            | Work::Twin {
                status: Some(content),
                ..
            } => Some(content.clone()),
            _ => None,
        };
        let priority = self.work.priority(&self.op);
        let source = match self.work {
            Work::Query(class) => class,
            _ => crate::hub::flood::Class::None,
        };
        let chat = self.op.chat();
        let posts = self.op.posts();
        let answer = outbox.offer(permit, self.op, priority, status, source, self.fence);
        tokio::spawn(async move {
            complete(&done, self.seq, self.work, posts, chat, answer.await.ok());
        });
    }
}

// A full destination keeps its head. Other heads remain eligible. The
// subscription precedes the first offer so that a racing release is seen.
async fn dispatch_loop(
    outbox: Outbox,
    mut rx: mpsc::Receiver<Request>,
    done: mpsc::UnboundedSender<Done>,
    mut barriers: tokio::sync::watch::Receiver<HashMap<Place, u64>>,
) {
    let mut capacity = outbox.capacity_changes();
    let mut waiting = VecDeque::<Request>::new();
    let mut open = true;
    while open || !waiting.is_empty() {
        tokio::select! {
            _ = done.closed() => return,
            next = rx.recv(), if open => match next {
                Some(job) => waiting.push_back(job),
                None => open = false,
            },
            _ = capacity.changed(), if !waiting.is_empty() => {},
            Ok(()) = barriers.changed(), if !waiting.is_empty() => {},
        }
        while let Ok(job) = rx.try_recv() {
            waiting.push_back(job);
        }
        let mut blocked = HashSet::new();
        for _ in 0..waiting.len() {
            let job = waiting.pop_front().expect("current pass");
            let chat = job.op.chat();
            if job.fence.cancelled() {
                complete(&done, job.seq, job.work, job.op.posts(), chat, None);
            } else if job.op.posts().is_some_and(|place| {
                barriers
                    .borrow()
                    .get(&place)
                    .is_some_and(|first| job.order > *first)
            }) {
                waiting.push_back(job);
            } else if !blocked.contains(&chat)
                && let Some(permit) = outbox.try_reserve(chat)
            {
                job.offer(&outbox, permit, done.clone());
            } else {
                blocked.insert(chat);
                waiting.push_back(job);
            }
        }
    }
}

fn complete(
    done: &mpsc::UnboundedSender<Done>,
    seq: u64,
    work: Work,
    posts: Option<Place>,
    chat: Option<Chat>,
    delivery: Option<Delivery>,
) {
    let event = result(seq, work, posts, chat, delivery, |event| {
        let _ = done.send(event);
    });
    let _ = done.send(Done::Dispatched {
        seq,
        event: Box::new(event),
    });
}

pub(super) fn result(
    seq: u64,
    work: Work,
    posts: Option<Place>,
    chat: Option<Chat>,
    delivery: Option<Delivery>,
    mut emit: impl FnMut(Done),
) -> Done {
    let posts = posts.filter(|_| !matches!(work, Work::Twin { .. }));
    if let Some(place) = posts {
        let message_id = match &delivery {
            Some(Ok(Outcome::Sent(message))) if message.message_id != 0 => Some(message.message_id),
            _ => None,
        };
        emit(Done::Posted {
            seq,
            place,
            message_id,
        });
        let landed = landed_of(&work, place.chat, delivery.as_ref(), message_id);
        emit(Done::Landed {
            place,
            seq,
            landed,
            gone: delivery.as_ref().is_some_and(topic_gone),
            // A people message (TASK-081) closes no chat: its
            // person may never have pressed Start.
            closed: delivery.as_ref().is_some_and(forbidden)
                && !matches!(work, Work::Menu(MenuJob::People | MenuJob::Proposal { .. })),
        });
    }
    match work {
        Work::Twin {
            id, place, turn, ..
        } => Done::Twin {
            id,
            place,
            turn,
            delivery,
        },
        Work::Topic(job) => Done::Topic { job, delivery },
        Work::Delete => Done::Delete(delivery),
        Work::Message | Work::Answer | Work::Content => Done::Message { chat, delivery },
        Work::Heard { message } => Done::Heard {
            message,
            chat,
            delivery,
        },
        Work::Permission(key) => Done::Permission { key, seq, delivery },
        Work::PromptEdit(key) => Done::PromptEdit { key, seq, delivery },
        Work::Question { key, version } => Done::Question {
            key,
            version,
            seq,
            delivery,
        },
        Work::QuestionEdit { key, version } => Done::QuestionEdit {
            seq,
            key,
            version,
            delivery,
        },
        Work::Callback | Work::Query(_) | Work::Dismiss => Done::Callback(delivery),
        Work::Resume { slot, number, chat } => Done::Resume {
            slot,
            number,
            chat,
            delivery,
        },
        Work::Block(job) => Done::Block { job, delivery },
        Work::Stream {
            session, number, ..
        } => Done::Stream {
            session,
            number,
            chat,
            delivery,
        },
        Work::Reaction => Done::Reaction { chat, delivery },
        Work::Status { slot, job } => Done::Status {
            slot,
            job,
            delivery,
        },
        Work::Retire(retire) => Done::Retire { retire, delivery },
        Work::File {
            conn,
            transfer_id,
            size,
        } => Done::File {
            conn,
            transfer_id,
            size,
            chat,
            delivery,
        },
        Work::Album {
            conn,
            transfer_id,
            size,
            parts,
        } => Done::Album {
            conn,
            transfer_id,
            size,
            parts,
            chat,
            delivery,
        },
        Work::DeleteTopic(place) => Done::TopicDeleted { place, delivery },
        Work::CleanTopic(place) => Done::TopicCleaned { place, delivery },
        Work::Menu(job) => Done::Menu { job, delivery },
        Work::Picker => Done::Picker(delivery),
    }
}
