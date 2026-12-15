//! The journal owns the only body. Each frozen view advances independently;
//! its next part waits for the previous durable finish, not for other views.
use super::*;
use crate::hub::answers::pool::{Lane, Ticket};
use crate::hub::handoff::weight;

// A rich message holds at most 32768 UTF-16 units. Larger plain
// answers cannot fit four chunks either: don't materialize their HTML.
fn as_file(text: &str) -> bool {
    text.len() > TELEGRAM_RICH_LIMIT * 3 || telegram_len(text) > TELEGRAM_RICH_LIMIT
}

pub(in crate::hub::slots) fn scratch_bytes(text: &str) -> usize {
    if as_file(text) {
        return 4096;
    }
    // Dense short lines can cost more than escaped strings. The rich parser
    // retains (&str, offset) per nonempty line in one paragraph; allow three
    // times its length while Vec grows. A paragraph has at most 16384 such
    // lines, and the HTML renderer handles at most 4096 units at a time.
    let lines = (1 + text.matches('\n').count()).min(TELEGRAM_RICH_LIMIT / 2);
    let tables = 3 * size_of::<(&str, usize)>() * lines;
    // Markup expansion is driven by characters, not the UTF-8 width of
    // untouched text. Still reserve the byte-based buffers and line tables.
    let working = (24 * telegram_len(text)).max(12 * text.len() + tables);
    (working + 8192).max(32 << 10)
}

// A journalled rich attempt cannot merge or retry as HTML in the scheduler.
// Only markdown enters JSON: count the retained strings, the Value copy and
// a growing Vec (old + new capacity, up to 6 escaped bytes per UTF-16 unit).
pub(in crate::hub::slots) fn delivery_bytes(op: &Op) -> usize {
    if let Op::Send {
        text,
        html,
        rich: Some(rich),
        ..
    } = op
        && let Some(markdown) = &rich.markdown
    {
        return 8192
            + text.capacity()
            + html.as_ref().map_or(0, String::capacity)
            + markdown.capacity()
            + markdown.len()
            + 18 * telegram_len(markdown);
    }
    weight(op, true).1
}

use crate::hub::answers::{Dispatch, Error, Outcome as ResultOf};
use crate::hub::scheduler::{Fence, is_rich_refusal};

pub(super) struct Copy {
    _copy_budget: Ticket,
    retained: usize,
    pub(super) key: Key,
    pub(super) committed: bool,
    target: Target,
    slot: SlotId,
    name: String,
    order: Option<u64>,
    // Snapshot at admission, not when the writer returns. An old answer
    // must not wait behind the next session's separator (or vice versa).
    separating: bool,
    origin: Option<i64>,
    stream: Option<(String, u64)>,
    /// A faster view observed the end. This one may still enqueue its own
    /// earlier lines up to the original hold deadline, never a new timeout.
    after: Option<(String, u64, Instant)>,
    revoked: bool,
    fallback_parts: u8,
    stage: Stage,
    retry: Option<Instant>,
}

enum Stage {
    Ready,
    Starting,
    Sending(u64, Dispatch, Fence),
    Finish(Part, ResultOf),
    Finishing(Part),
    // No evidence of a transient failure: don't loop on a permanent 4xx.
    Parked,
}

impl Copy {
    pub(super) fn held(
        key: Key,
        target: Target,
        slot: SlotId,
        name: &str,
        copy_budget: Ticket,
        retained: usize,
        separating: bool,
    ) -> Self {
        Self {
            _copy_budget: copy_budget,
            retained,
            key,
            committed: false,
            target,
            slot,
            name: name.into(),
            order: None,
            separating,
            origin: target.reply_to,
            stream: None,
            after: None,
            revoked: false,
            fallback_parts: 1,
            stage: Stage::Ready,
            retry: None,
        }
    }

    fn withdraw(&mut self) {
        self.revoked = true;
        if let Stage::Sending(_, _, fence) = &self.stage {
            fence.cancel();
        }
    }

    fn render(&mut self, send: &Dispatch) -> Op {
        let place = self.target.place;
        let notify = !self.key.is_reply();
        let origin = self
            .origin
            .filter(|_| send.part.index + 1 == self.target.parts)
            .map(|id| AnswerOrigin { place, id });
        let (text, html, rich) = if self.target.rich {
            // No hidden split jobs: a definitive refusal comes back to the
            // actor for a journalled change of layout, before any HTML send.
            let (markdown, before, last, _) = rich_parts(send.text()).expect("frozen rich layout");
            self.fallback_parts = u8::try_from(before.len() + 1).unwrap_or(1);
            (
                last.text,
                Some(last.html),
                Some(Box::new(Rich {
                    markdown: Some(markdown),
                    before: Vec::new(),
                    file: None,
                })),
            )
        } else {
            let split = (!as_file(send.text())).then(|| {
                split_markdown_for_telegram(
                    send.text(),
                    if self.target.parts > 1 {
                        SplitOptions {
                            max_chunks: usize::MAX,
                        }
                    } else {
                        SplitOptions::default()
                    },
                )
            });
            let Some(split) = split.filter(|split| !split.prefer_file) else {
                let kind = if notify { "answer" } else { "reply" };
                return Op::SendDocument {
                    origin,
                    chat: place.chat,
                    thread_id: place.thread,
                    document: Document {
                        file_name: format!("{kind}-{}.txt", self.name),
                        bytes: send.file(),
                        caption: None,
                    },
                    notify,
                };
            };
            let part = split
                .chunks
                .into_iter()
                .nth(send.part.index as usize)
                .expect("frozen answer layout");
            (part.text, Some(part.html), None)
        };
        Op::Send {
            origin,
            chat: place.chat,
            thread_id: place.thread,
            text,
            html,
            rich,
            reply_markup: None,
            permission: false,
            reply_to: None,
            notify,
        }
    }
}

fn plain_parts(text: &str) -> u8 {
    if as_file(text) {
        return 1;
    }
    let split = split_markdown_for_telegram(text, SplitOptions::default());
    if split.prefer_file {
        1
    } else {
        split.chunks.len() as u8
    }
}

impl Stops {
    // Each outstanding destination can become the sole owner of the whole
    // body and mask. Bound that debt before freezing a new audience, across
    // all topics in the same chat. Allow a lone large answer on an idle chat.
    pub(super) fn can_retain(&self, chat: Chat, bytes: usize) -> bool {
        // A forum can legitimately have an entire burst of sessions waiting
        // for its next token. Never trim its audience at the private debt cap.
        if !chat.is_private() {
            return true;
        }
        let mut count = 0;
        let mut total = bytes;
        for copy in self.copies.iter().filter(|c| c.target.place.chat == chat) {
            count += 1;
            total += copy.retained;
            if count >= MAX_QUEUED_MESSAGES / 16 || total > 384 << 10 {
                return false;
            }
        }
        true
    }

    pub(super) fn retry_deadline(&self, deadline: Instant) -> Instant {
        self.copies
            .iter()
            .flat_map(|c| {
                c.retry
                    .filter(|_| matches!(c.stage, Stage::Ready))
                    .into_iter()
                    .chain(c.after.as_ref().map(|(_, _, at)| *at))
            })
            .fold(deadline, Instant::min)
    }

    pub(in crate::hub::slots) fn follows_end(&self, session: &str, place: Place, end: u64) -> bool {
        self.copies.iter().any(|copy| {
            copy.target.place == place
                && copy
                    .after
                    .as_ref()
                    .is_some_and(|(s, at, _)| s == session && *at == end)
        })
    }

    fn first(&self, place: Place) -> Option<u64> {
        self.copies
            .iter()
            .filter(|c| c.target.place == place && !c.separating)
            .filter_map(|c| c.order)
            .min()
    }

    fn find(&self, key: Key, target: Target) -> Option<usize> {
        self.copies
            .iter()
            .position(|c| c.key == key && c.target == target)
    }
}

impl Slots {
    fn can_deliver_answer(&self, place: Place) -> bool {
        self.registry.usable(place.chat)
            && match place.chat {
                Chat::Private(user) => self.options.allowlist.allows(user),
                Chat::Group(group) => self.registry.group(group).is_none_or(|g| g.ready),
            }
    }

    pub(super) fn answer_targets(
        &mut self,
        place: Place,
        text: &str,
        origin: Option<AnswerOrigin>,
        new_topic: bool,
    ) -> Vec<Target> {
        self.handed += 1;
        let generation = self.handed;
        let Some(stops) = &self.stops else {
            return Vec::new();
        };
        let Ok(_scratch) = stops
            .pool
            .charge(Lane::Delivery(place.chat), scratch_bytes(text))
        else {
            return Vec::new();
        };
        let plain = plain_parts(text);
        let rich_form = rich_parts(text).is_some();
        std::iter::once(place)
            .chain(
                self.primary_mirrors(place)
                    .into_iter()
                    .filter(|_| !new_topic),
            )
            .filter(|&p| self.can_deliver_answer(p))
            .map(|at| {
                let rich = rich_form && self.rich_in(at);
                Target {
                    place: at,
                    generation,
                    parts: if rich { 1 } else { plain },
                    rich,
                    reply_to: origin.filter(|o| o.place == at).map(|o| o.id),
                }
            })
            .collect()
    }

    pub(super) fn answer_room(&self, place: Place) -> bool {
        self.queued_for(Some(place.chat)) < MAX_QUEUED_MESSAGES
            && self.twin_posts_in(place.chat) < MAX_TWIN_POSTS
            && self.dispatch.room(Some(place.chat), false)
    }

    pub(in crate::hub::slots) fn restore_answers(&mut self, chat: Chat) {
        let Some(stops) = &mut self.stops else { return };
        for copy in &mut stops.copies {
            if copy.target.place.chat == chat && matches!(copy.stage, Stage::Parked) {
                copy.stage = Stage::Ready;
            }
        }
    }

    pub(in crate::hub::slots) fn withdraw_answers(&mut self, chat: Chat, place: Option<Place>) {
        let Some(stops) = &mut self.stops else { return };
        for copy in &mut stops.copies {
            if copy.target.place.chat == chat && place.is_none_or(|p| p == copy.target.place) {
                copy.withdraw();
            }
        }
    }

    pub(in crate::hub::slots) fn release_answer(
        &mut self,
        key: Key,
        origin: Option<AnswerOrigin>,
        stream: Option<(&str, u64, Place)>,
    ) {
        let Some(stops) = &mut self.stops else { return };
        self.handed += 1;
        let order = self.handed;
        let mut attached = false;
        let boundary = stream.and_then(|(session, number, _)| {
            let live = self.streams.get(session)?;
            let (end, until) = live.answer_boundary(number)?;
            (Instant::now() < until).then_some((session, end, until, live.read_at))
        });
        for copy in stops
            .copies
            .iter_mut()
            .filter(|c| c.key == key && c.order.is_none())
        {
            let place = copy.target.place;
            if let Some((session, end, until, primary_at)) = boundary
                && let Some(readers) = self.stream_views.get(session)
                && let Some(at) = readers
                    .tracks
                    .get(&place)
                    .map(|t| t.at)
                    .unwrap_or(primary_at)
                && at < end
            {
                copy.after = Some((session.into(), end, until));
            } else {
                copy.order = Some(order);
            }
            if let Some(o) = origin.filter(|o| o.place == place) {
                copy.origin = Some(o.id);
            }
            if let Some((session, number, _)) = stream.filter(|&(_, _, p)| p == place) {
                copy.stream = Some((session.to_owned(), number));
                attached = true;
            }
        }
        for copy in stops.copies.iter().filter(|c| c.order == Some(order)) {
            let at = copy.target.place;
            self.dispatch.barrier(at, stops.first(at));
        }
        if !attached
            && let Some((session, number, _)) = stream
            && let Some(live) = self.streams.get_mut(session)
        {
            live.detach_marker(number);
        }
    }

    /// Install a place's barrier between its own lines and the next turn.
    /// The copy is already admitted: expiry releases it, never deletes it.
    pub(in crate::hub::slots) fn release_stream_copies(
        &mut self,
        reached: Option<(&str, Place, u64)>,
    ) {
        let Some(stops) = &mut self.stops else { return };
        let now = Instant::now();
        let mut changed = Vec::new();
        for copy in &mut stops.copies {
            let Some((session, end, until)) = &copy.after else {
                continue;
            };
            let place = copy.target.place;
            let ready = match reached {
                Some((s, p, at)) => s == session && p == place && at >= *end,
                None => now >= *until || !self.streams.contains_key(session),
            };
            if ready {
                self.handed += 1;
                copy.order = Some(self.handed);
                copy.after = None;
                changed.push(place);
            }
        }
        for place in changed {
            self.dispatch.barrier(place, stops.first(place));
        }
    }

    /// Install a held answer's order only after its own separator. Installing
    /// it before dispatching that separator would deadlock this destination.
    pub(in crate::hub::slots) fn answer_separator(&mut self, slot: SlotId, at: Place) {
        let Some(stops) = &mut self.stops else { return };
        if self.registry.slots[slot.0]
            .views
            .iter()
            .any(|v| v.place() == Some(at) && v.pending_separator.is_none())
        {
            for c in &mut stops.copies {
                if c.slot == slot && c.target.place == at {
                    c.separating = false;
                }
            }
            self.dispatch.barrier(at, stops.first(at));
        }
    }

    fn retire_copy(&mut self, index: usize) {
        let stops = self.stops.as_mut().expect("enabled");
        let copy = stops.copies.remove(index).expect("tracked copy");
        let place = copy.target.place;
        self.dispatch.barrier(place, stops.first(place));
        if let Some((session, number)) = copy.stream {
            // The journal, not a stream rewind, now owns the outcome. Even
            // an ambiguous part must never be resubmitted by Live::resend.
            if !self.former_stream_done(&session, number, Some(place.chat), true)
                && let Some(live) = self.streams.get_mut(&session)
                && live.op_of(number).and_then(Op::place) == Some(place)
            {
                live.answered(number, true);
            }
            self.stream_answered(&session);
        }
    }

    pub(in crate::hub::slots) fn pump_answers(&mut self) {
        self.release_stream_copies(None);
        let Some(stops) = &self.stops else { return };
        let now = Instant::now();
        let mut first = HashMap::new();
        // Telegram serializes a physical chat. Keep its tail as unrendered
        // Ready records instead of renting an InFlight buffer for every topic.
        let mut busy = HashSet::new();
        for copy in &stops.copies {
            if matches!(copy.stage, Stage::Starting | Stage::Sending(..)) {
                busy.insert(copy.target.place.chat);
            }
            if let Some(order) = copy.order.filter(|_| !copy.separating) {
                let entry = first.entry(copy.target.place).or_insert(order);
                *entry = order.min(*entry);
            }
        }
        let mut i = 0;
        while i < self.stops.as_ref().expect("enabled").copies.len() {
            let index = i;
            i += 1;
            let copy = &self.stops.as_ref().expect("enabled").copies[index];
            if !copy.committed {
                continue;
            }
            let target = copy.target;
            let at = target.place;
            let missing = self.registry.slot_by_topic(at) != Some(copy.slot);
            let allowed = self.can_deliver_answer(at);
            // The body is already charged. Later posts can fill the legacy
            // counter behind our barrier; they must never deadlock its head.
            let room = self.dispatch.room(Some(at.chat), true);
            let stops = self.stops.as_mut().expect("enabled");
            let copy = &mut stops.copies[index];
            if missing {
                copy.withdraw();
            }
            // Until Finish is durable this is also the evidence that a
            // NotSent was transient. A slow fsync must not turn it permanent.
            if matches!(copy.stage, Stage::Ready) && copy.retry.is_some_and(|t| t <= now) {
                copy.retry = None;
            }
            match &copy.stage {
                Stage::Finish(part, outcome)
                    if stops
                        .writes
                        .try_send(Write::Finish(*part, *outcome))
                        .is_ok() =>
                {
                    copy.stage = Stage::Finishing(*part);
                }
                Stage::Ready | Stage::Parked
                    if copy.revoked
                        && stops
                            .writes
                            .try_send(Write::Cancel(copy.key, target))
                            .is_ok() =>
                {
                    self.retire_copy(index);
                    i -= 1;
                }
                Stage::Ready
                    if !copy.revoked
                        && allowed
                        && room
                        && copy.retry.is_none()
                        && copy.order.is_some()
                        && !busy.contains(&at.chat)
                        && copy.order == first.get(&at).copied()
                        && stops
                            .writes
                            .try_send(Write::Start(copy.key, target))
                            .is_ok() =>
                {
                    busy.insert(at.chat);
                    copy.stage = Stage::Starting;
                }
                _ => {}
            }
        }
    }

    pub(super) fn answer_started(
        &mut self,
        key: Key,
        target: Target,
        result: Result<Dispatch, Error>,
    ) {
        let at = target.place;
        let allowed = self.can_deliver_answer(at);
        let room = self.dispatch.room(Some(at.chat), true);
        let Some(stops) = &mut self.stops else { return };
        let Some(index) = stops.find(key, target) else {
            return;
        };
        let copy = &mut stops.copies[index];
        if !matches!(copy.stage, Stage::Starting) {
            return;
        }
        let send = match result {
            Ok(send) => send,
            Err(Error::Full) => {
                copy.stage = Stage::Ready;
                copy.retry = Some(Instant::now() + Duration::from_secs(1));
                return;
            }
            Err(error) => {
                warn!(?error, "cannot start answer; delivery fenced");
                self.retire_copy(index);
                return;
            }
        };
        if copy.revoked || !allowed || !room || self.registry.slot_by_topic(at) != Some(copy.slot) {
            copy.retry = Some(Instant::now() + Duration::from_secs(1));
            copy.stage = Stage::Finish(send.part, ResultOf::NotSent);
            return;
        }
        let order = copy.order.expect("released");
        let ticket = send.ticket.clone();
        let scratch = scratch_bytes(send.text());
        if ticket.resize(scratch).is_err() {
            copy.retry = Some(Instant::now() + Duration::from_secs(1));
            copy.stage = Stage::Finish(send.part, ResultOf::NotSent);
            return;
        }
        let op = copy.render(&send);
        // The layout is frozen. Only retain the op, not parser scratch for
        // the entire duration of a Telegram pause.
        if ticket.resize(delivery_bytes(&op)).is_err() {
            copy.retry = Some(Instant::now() + Duration::from_secs(1));
            copy.stage = Stage::Finish(send.part, ResultOf::NotSent);
            return;
        }
        self.handed += 1;
        let seq = self.handed;
        let fence = Fence::answer();
        copy.stage = Stage::Sending(seq, send, fence.clone());
        // Dispatch owns the Store delivery lease, not a second legacy credit.
        self.bottoms.entry(at).or_default().posting += 1;
        self.close_turn_message(at);
        let op = self.voiced(&Work::Content, op);
        self.dispatch.push_answer(seq, order, op, fence, ticket);
    }

    pub(in crate::hub::slots) fn answer_result(
        &mut self,
        seq: u64,
        delivery: Option<&Delivery>,
    ) -> bool {
        let Some(stops) = &mut self.stops else {
            return false;
        };
        let Some(copy) = stops
            .copies
            .iter_mut()
            .find(|c| matches!(c.stage, Stage::Sending(n, ..) if n == seq))
        else {
            return false;
        };
        let Stage::Sending(_, send, fence) = &copy.stage else {
            unreachable!()
        };
        let outcome = match delivery {
            Some(Ok(Outcome::Sent(m))) if m.message_id > 0 => ResultOf::Confirmed,
            Some(Err(e)) if copy.target.rich && is_rich_refusal(e) => {
                ResultOf::Fallback(copy.fallback_parts)
            }
            None if fence.cancelled_unsent() => ResultOf::NotSent,
            Some(Err(ApiError::RetryAfter(_))) => ResultOf::NotSent,
            _ if send_refused(delivery) => {
                if matches!(delivery, Some(Err(ApiError::Http(_)))) {
                    copy.retry = Some(Instant::now() + self.options.retry_every);
                }
                ResultOf::NotSent
            }
            _ => ResultOf::Unknown,
        };
        if matches!(outcome, ResultOf::NotSent) && fence.cancelled() && !copy.revoked {
            copy.retry = Some(Instant::now() + Duration::from_secs(1));
        }
        copy.stage = Stage::Finish(send.part, outcome);
        true
    }

    pub(super) fn answer_finished(
        &mut self,
        part: Part,
        outcome: ResultOf,
        result: Result<(), Error>,
    ) {
        let allowed = self.can_deliver_answer(part.target.place);
        let Some(stops) = &mut self.stops else { return };
        let Some(index) = stops.find(part.key, part.target) else {
            return;
        };
        let copy = &mut stops.copies[index];
        if !matches!(copy.stage, Stage::Finishing(p) if p == part) {
            return;
        }
        if let Err(error) = result {
            warn!(?error, "cannot persist answer completion; delivery fenced");
            self.retire_copy(index);
            return;
        }
        copy.stage = Stage::Ready;
        match outcome {
            ResultOf::Confirmed if part.index + 1 < part.target.parts => {}
            ResultOf::Confirmed | ResultOf::Unknown => self.retire_copy(index),
            ResultOf::Fallback(parts) => {
                copy.target.rich = false;
                copy.target.parts = parts;
            }
            ResultOf::NotSent if allowed && !copy.revoked && copy.retry.is_none() => {
                warn!("Telegram refused answer; holding undelivered part");
                copy.stage = Stage::Parked;
            }
            ResultOf::NotSent => {}
        }
    }
}
