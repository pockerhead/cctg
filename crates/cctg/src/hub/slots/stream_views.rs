//! One agent read per session. A read leases a set of *existing* publications;
//! delivery, replay and the saved prefix are local to each of those places.
use super::*;
use crate::hub::registry::{PendingCalls, Stream, StreamCursor};

#[derive(Default)]
pub(super) struct Readers {
    pub tracks: HashMap<Place, Track>,
    pub asked: Option<Request>,
    last: Option<Place>,
    // Compatibility actors without admission have no journal copies. Keep
    // only split turns here, once, until their slower readers reach the end.
    legacy: VecDeque<Legacy>,
}

struct Legacy {
    held: Held,
    waiting: Vec<Place>,
}

pub(super) struct Request {
    pub from: Option<u64>,
    pub places: Vec<Place>,
}

/// The primary uses Live's barriers. MirrorTurn may coalesce *while* a send
/// is in flight, so its barriers also distinguish the outstanding call from
/// the write that will carry subsequent growth.
#[derive(Default)]
pub(super) struct Track {
    pub at: Option<u64>,
    pub calls: PendingCalls,
    pub next: Option<Instant>,
    pending: VecDeque<Barrier>,
    retry: Option<Instant>,
    former: Option<Box<Live>>,
    pub restart: bool,
    // Published after the request was issued. It receives none of that
    // response and starts beyond it (or at EOF after a lost response).
    pub joining: bool,
}

struct Barrier {
    end: u64,
    waiting: Vec<u64>,
    growth: Vec<u64>,
    refused: bool,
}

impl Track {
    fn new(at: Option<u64>, calls: PendingCalls) -> Self {
        Self {
            at,
            calls,
            restart: true,
            ..Self::default()
        }
    }

    pub fn retrying(&self) -> bool {
        self.retry.is_some()
    }

    pub fn ready(&self) -> bool {
        self.former.is_none()
            && self.retry.is_none()
            // Only the tail barrier may own pending calls. If it is
            // awaiting a write, leave later lines in the transcript rather
            // than accumulating MAX_WAITING distinct sets of large strings.
            && (self.pending.is_empty() || self.calls.is_empty())
            && self.pending.len() < stream::MAX_WAITING
            && self.pending.iter().map(|b| b.waiting.len()).sum::<usize>() < stream::MAX_WAITING
    }

    pub fn barrier(&mut self, end: u64, waiting: Vec<u64>, growth: Vec<u64>) {
        self.at = Some(end);
        if waiting.is_empty()
            && let Some(last) = self.pending.back_mut()
            && growth == last.growth
        {
            last.end = end;
            return;
        }
        self.pending.push_back(Barrier {
            end,
            waiting,
            growth,
            refused: false,
        });
    }

    fn done(&mut self, number: u64, next: Option<u64>, accepted: bool, retry: Instant) -> bool {
        let mut found = false;
        for b in &mut self.pending {
            let grew = b.growth.contains(&number);
            if !grew && !b.waiting.contains(&number) {
                continue;
            }
            found = true;
            b.waiting.retain(|n| *n != number);
            if grew {
                b.growth.retain(|n| *n != number);
                b.waiting.extend(next);
            }
            if !accepted || (grew && next.is_none()) {
                b.refused = true;
                self.retry = Some(retry);
            }
        }
        found
    }

    fn can_rewind(&self, now: Instant) -> bool {
        self.retry.is_some_and(|at| at <= now)
            && self
                .pending
                .iter()
                .all(|b| b.waiting.is_empty() && b.growth.is_empty())
    }

    pub fn advance(&mut self, stream: &mut Stream, place: Place) -> bool {
        let mut last = None;
        while self
            .pending
            .front()
            .is_some_and(|b| !b.refused && b.waiting.is_empty() && b.growth.is_empty())
        {
            last = self.pending.pop_front();
        }
        last.is_some_and(|b| {
            let calls = if self.pending.is_empty() {
                self.calls.clone()
            } else {
                Vec::new()
            };
            save(stream, place, b.end, calls)
        })
    }
}

fn save(stream: &mut Stream, place: Place, end: u64, pending: PendingCalls) -> bool {
    let (offset, calls) = if stream.primary == Some(place) {
        (&mut stream.offset, &mut stream.calls)
    } else if let Some(view) = stream.mirrors.iter_mut().find(|c| c.place == place) {
        (&mut view.offset, &mut view.calls)
    } else {
        return false;
    };
    if *offset == Some(end) && *calls == pending {
        return false;
    }
    *offset = Some(end);
    *calls = pending;
    true
}

impl Slots {
    /// A legacy answer in a split read cannot be broadcast by the primary:
    /// its twin could precede the very lines it answers (or vice versa).
    /// Ordered point sends have no secondary fan-out. The journal path
    /// already has a frozen set of copies and never enters here.
    pub(super) fn split_legacy(&mut self, session: &str, mut held: Held) {
        let Some(end) = held.end else { return };
        if held.answer.trim().is_empty() {
            return;
        }
        let Some(live) = self.streams.get(session) else {
            return;
        };
        let Some(places) = held.legacy_places.take() else {
            return;
        };
        let Some(readers) = self.stream_views.get_mut(session) else {
            return;
        };
        let (ready, waiting): (Vec<_>, Vec<_>) = places.into_iter().partition(|p| {
            readers
                .tracks
                .get(p)
                .map(|t| t.at)
                .unwrap_or(live.read_at)
                .is_some_and(|at| at >= end)
        });
        let mut split = Legacy { held, waiting };
        let oldest = if !split.waiting.is_empty() && readers.legacy.len() >= stream::MAX_HELD {
            readers.legacy.pop_front()
        } else {
            None
        };
        if let Some(oldest) = oldest {
            self.legacy_posts(session, &oldest.held, oldest.waiting);
        }
        self.legacy_posts(session, &split.held, ready);
        if !split.waiting.is_empty()
            && let Some(readers) = self.stream_views.get_mut(session)
        {
            split.held.prompt = None;
            readers.legacy.push_back(split);
        }
    }

    pub(super) fn legacy_posts(&mut self, session: &str, held: &Held, places: Vec<Place>) {
        let Some(slot) = self.registry.sessions.get(session).and_then(|e| e.slot) else {
            return;
        };
        if held.answer.trim().is_empty() {
            return;
        }
        for at in places {
            if !self.registry.usable(at.chat) || self.registry.slot_by_topic(at) != Some(slot) {
                continue;
            }
            let origin = held.origin.filter(|o| o.place == at);
            let ops = text_ops(
                at,
                session,
                &held.answer,
                TextKind::Answer(origin),
                self.rich_in(at),
            );
            self.send_as(true, ops);
        }
    }

    pub(super) fn release_legacy(
        &mut self,
        session: &str,
        reached: Option<(Place, u64)>,
        drain: bool,
    ) {
        let Some(readers) = self.stream_views.get_mut(session) else {
            return;
        };
        if readers.legacy.is_empty() {
            return;
        }
        let now = Instant::now();
        for mut split in std::mem::take(&mut readers.legacy) {
            let (ready, waiting) = split.waiting.into_iter().partition(|&p| match reached {
                Some((place, at)) => p == place && split.held.end.is_some_and(|end| end <= at),
                None => drain || now >= split.held.until,
            });
            self.legacy_posts(session, &split.held, ready);
            split.waiting = waiting;
            if !split.waiting.is_empty()
                && let Some(readers) = self.stream_views.get_mut(session)
            {
                readers.legacy.push_back(split);
            }
        }
    }

    /// Freeze pre-existing publications before adding one, even if the
    /// agent hasn't reconnected since upgrading a legacy registry.
    pub(super) fn before_stream_share(&mut self, slot: SlotId) {
        let Some(primary) = self.registry.place(slot) else {
            return;
        };
        let mirrors = self.registry.mirrors(slot);
        let Some(session) = self.registry.slots[slot.0].current_session.as_ref() else {
            return;
        };
        let Some(stream) = self
            .registry
            .sessions
            .get_mut(session)
            .and_then(|e| e.stream.as_mut())
        else {
            return;
        };
        if stream.primary.is_some() {
            return;
        }
        stream.primary = Some(primary);
        stream.observed = stream.offset;
        stream.mirrors = mirrors
            .into_iter()
            .map(|place| StreamCursor {
                place,
                offset: stream.offset,
                calls: stream.calls.clone(),
            })
            .collect();
        self.registry.dirty = true;
    }

    /// Rejoining a revoked chat is not permission to replay the gap. A
    /// temporary throttle never uses this path. Leave other views intact.
    pub(super) fn revoke_stream_chat(&mut self, chat: Chat) {
        self.forget_deliveries(|p| p.chat == chat);
        self.mirror_turns.retain(|p, _| p.chat != chat);
        for live in self.streams.values_mut() {
            for places in live
                .held
                .iter_mut()
                .filter_map(|h| h.legacy_places.as_mut())
            {
                places.retain(|p| p.chat != chat);
            }
        }
        for readers in self.stream_views.values_mut() {
            for split in &mut readers.legacy {
                split.waiting.retain(|p| p.chat != chat);
            }
            readers.legacy.retain(|s| !s.waiting.is_empty());
            readers.tracks.retain(|p, _| p.chat != chat);
            if let Some(request) = &mut readers.asked {
                request.places.retain(|p| p.chat != chat);
            }
        }
        for (session, entry) in &mut self.registry.sessions {
            let Some(stream) = entry.stream.as_mut() else {
                continue;
            };
            stream.mirrors.retain(|c| c.place.chat != chat);
            if stream.primary.is_some_and(|p| p.chat == chat) {
                stream.offset = None;
                stream.calls.clear();
                if let Some(live) = self.streams.get_mut(session) {
                    live.move_delivery(None, Vec::new());
                }
            }
        }
        self.registry.dirty = true;
    }

    fn forget_deliveries(&mut self, revoked: impl Fn(Place) -> bool) {
        self.mirror_shown.retain(|(_, at), _| !revoked(*at));
        self.shown
            .retain(|slot, _| !self.primaries.get(slot).is_some_and(|p| revoked(*p)));
        self.bottoms.retain(|p, _| !revoked(*p));
        for held in std::mem::take(&mut self.after_separator) {
            if revoked(held.place) {
                self.uncount_queued(Some(held.place.chat), held.parts);
            } else {
                self.after_separator.push(held);
            }
        }
    }

    pub(super) fn forget_stream_view(&mut self, place: Place) {
        self.forget_deliveries(|p| p == place);
        self.mirror_turns.remove(&place);
        for live in self.streams.values_mut() {
            for places in live
                .held
                .iter_mut()
                .filter_map(|h| h.legacy_places.as_mut())
            {
                places.retain(|p| *p != place);
            }
        }
        for readers in self.stream_views.values_mut() {
            for split in &mut readers.legacy {
                split.waiting.retain(|p| *p != place);
            }
            readers.legacy.retain(|s| !s.waiting.is_empty());
            readers.tracks.remove(&place);
            if let Some(request) = &mut readers.asked {
                request.places.retain(|p| *p != place);
            }
        }
        for entry in self.registry.sessions.values_mut() {
            if let Some(stream) = &mut entry.stream {
                let before = stream.mirrors.len();
                stream.mirrors.retain(|c| c.place != place);
                self.registry.dirty |= before != stream.mirrors.len();
            }
        }
    }

    /// Restore the old common boundary once. A later subscription gets no
    /// old pending calls, even if its first visible line is a tool result.
    pub(super) fn sync_stream_views(&mut self, session: &str, slot: SlotId) {
        let Some(primary) = self.registry.place(slot) else {
            return;
        };
        let mirrors = self.registry.mirrors(slot);
        let Some(stream) = self
            .registry
            .sessions
            .get_mut(session)
            .and_then(|e| e.stream.as_mut())
        else {
            return;
        };
        let Some(live) = self.streams.get_mut(session) else {
            return;
        };
        let readers = self.stream_views.entry(session.to_owned()).or_default();
        let boundary = stream.observed.max(live.read_at).max(stream.offset);
        let legacy = stream.primary.is_none();
        let native = crate::wire::codex_thread(session).is_some();
        let joining = !legacy && readers.asked.is_some();
        if let Some(old) = stream.primary
            && old != primary
        {
            let old_cursor = StreamCursor {
                place: old,
                offset: stream.offset,
                calls: std::mem::take(&mut stream.calls),
            };
            let promoted = stream
                .mirrors
                .iter()
                .position(|v| v.place == primary)
                .map(|i| stream.mirrors.remove(i));
            (stream.offset, stream.calls) = match promoted {
                Some(c) => (c.offset, c.calls),
                // A replacement Codex topic does not own the offline part
                // of the journal, even if it is in the very same forum.
                None if native => (None, Vec::new()),
                None if old.chat == primary.chat => (old_cursor.offset, old_cursor.calls.clone()),
                None => (boundary, Vec::new()),
            };
            let (at, calls) = readers
                .tracks
                .get(&primary)
                .map(|t| (t.at, t.calls.clone()))
                .unwrap_or_else(|| (stream.offset, stream.calls.clone()));
            let previous = live.move_delivery(at, calls);
            if mirrors.contains(&old) {
                let mut track = Track::new(previous.read_at, previous.calls.clone());
                if previous.unanswered() != 0 {
                    track.former = Some(Box::new(previous));
                } else if previous.stuck() {
                    track = Track::new(old_cursor.offset, old_cursor.calls.clone());
                }
                readers.tracks.insert(old, track);
                stream.mirrors.push(old_cursor);
            }
            self.registry.dirty = true;
        }
        if legacy {
            stream.observed = boundary;
            self.registry.dirty = true;
        }
        stream.primary = Some(primary);
        let len = stream.mirrors.len();
        stream.mirrors.retain(|c| mirrors.contains(&c.place));
        self.registry.dirty |= len != stream.mirrors.len();
        readers
            .tracks
            .retain(|p, t| mirrors.contains(p) || (*p == primary && !t.pending.is_empty()));
        for place in mirrors {
            let mut added = false;
            let cursor = match stream.mirrors.iter().find(|c| c.place == place) {
                Some(c) => c,
                None => {
                    added = true;
                    stream.mirrors.push(StreamCursor {
                        place,
                        offset: if legacy {
                            stream.offset
                        } else if joining || native {
                            None
                        } else {
                            boundary
                        },
                        calls: if legacy {
                            stream.calls.clone()
                        } else {
                            Vec::new()
                        },
                    });
                    self.registry.dirty = true;
                    stream.mirrors.last().expect("inserted cursor")
                }
            };
            readers.tracks.entry(place).or_insert_with(|| Track {
                joining: added && joining,
                ..Track::new(cursor.offset, cursor.calls.clone())
            });
        }
    }

    pub(super) fn ask_stream(
        &mut self,
        session: &str,
        slot: SlotId,
        conn: u64,
        path: String,
        now: Instant,
    ) {
        self.sync_stream_views(session, slot);
        let Some(primary) = self.registry.place(slot) else {
            return;
        };
        let Some(readers) = self.stream_views.get(session) else {
            return;
        };
        let live = &self.streams[session];
        if live.reading.is_some() {
            return;
        }
        let Some(stream) = self.registry.sessions[session].stream.as_ref() else {
            return;
        };
        let mut places = self.registry.mirrors(slot);
        places.insert(0, primary);
        if let Some(i) = places.iter().position(|p| Some(*p) == readers.last) {
            let len = places.len();
            places.rotate_left((i + 1) % len);
        }
        let room: Vec<_> = places
            .into_iter()
            .filter(|p| {
                self.registry.slots[slot.0]
                    .views
                    .iter()
                    .any(|v| v.place() == Some(*p) && v.pending_separator.is_none())
                    && self.queued_for(Some(p.chat)) < STREAM_QUEUE
                    && (*p == primary || self.twin_posts_in(p.chat) < MAX_TWIN_POSTS)
            })
            .collect();
        let readers = self.stream_views.get_mut(session).expect("synced");
        let live = self.streams.get_mut(session).expect("live");
        // The previous read may have timed out. A joining cursor with
        // no known boundary now asks for EOF, never byte zero.
        for track in readers.tracks.values_mut() {
            track.joining = false;
        }
        let mut ready = Vec::new();
        for place in room {
            let from = if place == primary {
                if let Some(track) = readers.tracks.get(&place) {
                    if track.can_rewind(now) && live.unanswered() == 0 {
                        live.move_delivery(stream.offset, stream.calls.clone());
                        readers.tracks.remove(&place);
                    } else {
                        continue;
                    }
                }
                if live.unanswered() >= stream::MAX_WAITING || live.open_pending() {
                    continue;
                }
                match live.rewind_at {
                    Some(at) if now < at || !live.stuck() => continue,
                    Some(_) => stream.offset,
                    None => live.read_at,
                }
            } else {
                let Some(track) = readers.tracks.get_mut(&place) else {
                    continue;
                };
                if track.can_rewind(now)
                    && let Some(cursor) = stream.mirrors.iter().find(|c| c.place == place)
                {
                    *track = Track::new(cursor.offset, cursor.calls.clone());
                    self.mirror_turns.remove(&place);
                }
                if !track.ready()
                    || self
                        .mirror_turns
                        .get(&place)
                        .is_some_and(stream::MirrorTurn::full)
                {
                    continue;
                }
                track.at
            };
            ready.push((place, from));
        }
        // A Stop can make one consumer due before its peers. Select by
        // deadline, then include every unblocked peer at the same byte.
        let Some(&(first, from)) = ready.iter().find(|(place, _)| {
            let next = if *place == primary {
                live.next_read
            } else {
                readers.tracks[place].next
            };
            next.is_none_or(|at| at <= now)
        }) else {
            return;
        };
        let places = ready
            .into_iter()
            .filter_map(|(p, at)| (at == from).then_some(p))
            .collect();
        let read = HubMsg::TranscriptRead {
            session_id: session.to_owned(),
            path,
            from,
        };
        if self
            .conns
            .get(&conn)
            .is_some_and(|bound| bound.to_agent.try_send(read).is_ok())
        {
            readers.last = Some(first);
            readers.asked = Some(Request { from, places });
            live.reading = Some((conn, now));
        } else {
            let next = Some(now + self.options.stream_every);
            live.next_read = next;
            for track in readers.tracks.values_mut() {
                track.next = next;
            }
        }
    }

    pub(super) fn mirror_barrier_done(
        &mut self,
        place: Place,
        number: u64,
        next: Option<u64>,
        accepted: bool,
    ) {
        let retry = Instant::now() + self.options.stream_retry;
        for (session, readers) in &mut self.stream_views {
            let Some(track) = readers.tracks.get_mut(&place) else {
                continue;
            };
            if !track.done(number, next, accepted, retry) {
                continue;
            }
            if let Some(stream) = self
                .registry
                .sessions
                .get_mut(session)
                .and_then(|e| e.stream.as_mut())
            {
                self.registry.dirty |= track.advance(stream, place);
                if stream.primary == Some(place) && track.pending.is_empty() {
                    readers.tracks.remove(&place);
                    if let Some((at, calls)) = self.streams.get_mut(session).and_then(Live::advance)
                    {
                        self.registry.dirty |= save(stream, place, at, calls);
                    }
                }
            }
            break;
        }
    }

    pub(super) fn former_op(&self, session: &str, number: u64, sent: Option<Chat>) -> Option<&Op> {
        self.stream_views
            .get(session)?
            .tracks
            .iter()
            .find_map(|(place, track)| {
                if Some(place.chat) != sent {
                    return None;
                }
                track.former.as_ref()?.op_of(number)
            })
    }

    pub(super) fn former_stream_done(
        &mut self,
        session: &str,
        number: u64,
        sent: Option<Chat>,
        accepted: bool,
    ) -> bool {
        let Some(readers) = self.stream_views.get_mut(session) else {
            return false;
        };
        for (&place, track) in &mut readers.tracks {
            let Some(old) = &mut track.former else {
                continue;
            };
            if Some(place.chat) != sent || old.op_of(number).is_none() {
                continue;
            }
            old.answered(number, accepted);
            if let Some(stream) = self
                .registry
                .sessions
                .get_mut(session)
                .and_then(|e| e.stream.as_mut())
                && let Some((end, calls)) = old.advance()
            {
                self.registry.dirty |= save(stream, place, end, calls);
            }
            if old.unanswered() == 0 {
                if old.stuck() {
                    track.retry = Some(Instant::now() + self.options.stream_retry);
                }
                track.former = None;
            }
            return true;
        }
        false
    }
}

impl Readers {
    pub fn follows_end(&self, place: Place, end: u64) -> bool {
        self.legacy
            .iter()
            .any(|s| s.held.end == Some(end) && s.waiting.contains(&place))
    }

    /// When a session leaves there is no reader to rewind. Keep only the
    /// destinations that still owe a completion (including rolling growth).
    pub fn draining(&self) -> impl Iterator<Item = Place> + '_ {
        self.tracks.iter().filter_map(|(&place, t)| {
            (t.former.is_some()
                || t.pending
                    .iter()
                    .any(|b| !b.waiting.is_empty() || !b.growth.is_empty()))
            .then_some(place)
        })
    }

    pub fn in_flight(&self) -> bool {
        self.draining().next().is_some()
    }

    pub fn wakes(&self) -> impl Iterator<Item = Instant> + '_ {
        self.tracks
            .values()
            .flat_map(|t| t.next.into_iter().chain(t.retry))
            .chain(self.legacy.iter().map(|s| s.held.until))
    }
}
