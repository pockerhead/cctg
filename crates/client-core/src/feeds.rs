use std::{
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};

use crate::{
    Detail, Fleet, Row, RowId, Unread,
    item::{Item, ItemBody, ItemPage, PageAt},
    proto::{AnswerId, FrontMsg, ReadError},
    protocol_fleet::ChildKind,
};

const MAX_FEEDS: usize = 4;
const MAX_READS: usize = 4;
const MAX_ITEMS: usize = 2048;
const MAX_BYTES: usize = 64 << 20;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FeedKey {
    pub session: String,
    pub agent: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Work {
    Initial,
    Older,
    Follow,
    Watch,
    Preview,
}

#[derive(Debug, Clone, Copy)]
enum Retry {
    At(u64),
    OnFleet,
    OnFleetOrAt(u64),
    Stop,
    Scheduled,
}

#[derive(Clone)]
pub struct ProjectedRows {
    pub rows: Arc<[Row]>,
    pub ids: Arc<[RowId]>,
}

type RowsCache = RefCell<[Option<(u64, ProjectedRows)>; 2]>;

#[derive(Default, PartialEq, Eq)]
enum Binding {
    // Items may arrive before the first private replacement on this link.
    #[default]
    Unbound,
    // A cached window from a link with no generation proof.
    Unverified,
    File {
        epoch: u64,
        generation: u64,
    },
}

#[derive(Default)]
pub struct Feed {
    binding: Binding,
    pub items: BTreeMap<(u64, u32), Item>,
    pub low: u64,
    pub high: u64,
    pub more_before: bool,
    pub missing: bool,
    pub watching: bool,
    pub failed: Option<ReadError>,
    pub bytes: usize,
    pub rev: u64,
    pub removed: bool,
    generation: u64,
    loaded: bool,
    follow_after_initial: bool,
    trimmed: bool,
    line_bytes: BTreeMap<u64, usize>,
    queued: VecDeque<Work>,
    pending: Option<u64>,
    fleet_rev: u64,
    watch_fleet_rev: u64,
    retries: BTreeMap<Work, (ReadError, Retry)>,
    attempt: u32,
    rows: RowsCache,
}

impl Feed {
    fn queue(&mut self, work: Work) {
        if !self.queued.contains(&work) {
            self.queued.push_back(work);
        }
    }

    fn follow_when_ready(&mut self) {
        if !self.retries.contains_key(&Work::Follow) {
            if self.loaded {
                self.queue(Work::Follow);
            } else if self.pending.is_some() {
                self.follow_after_initial = true;
            }
        }
    }

    pub fn can_load_older(&self) -> bool {
        self.more_before && !self.removed && !self.history_limited()
    }

    pub fn history_limited(&self) -> bool {
        self.trimmed || self.bytes >= MAX_BYTES || self.items.len() >= MAX_ITEMS
    }

    pub fn rows(&self, detail: Detail) -> Arc<[Row]> {
        self.projected_rows(detail).rows
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn projected_rows(&self, detail: Detail) -> ProjectedRows {
        let index = usize::from(detail == Detail::Full);
        let mut cache = self.rows.borrow_mut();
        if let Some((rev, projection)) = &cache[index]
            && *rev == self.rev
        {
            return projection.clone();
        }
        let items: Vec<_> = self.items.values().cloned().collect();
        let (rows, ids): (Vec<_>, Vec<_>) = transcript::item_rows_with_ids(&items, detail)
            .into_iter()
            .unzip();
        let projection = ProjectedRows {
            rows: rows.into(),
            ids: ids.into(),
        };
        cache[index] = Some((self.rev, projection.clone()));
        projection
    }

    /// Brief and Full use the same answer classification; neither a
    /// service row nor an unfinished marker is an answer address.
    pub(crate) fn answers(&self) -> impl Iterator<Item = AnswerId> + use<> {
        let projection = self.projected_rows(Detail::Brief);
        (0..projection.rows.len()).filter_map(move |i| {
            match (&projection.rows[i], projection.ids[i]) {
                (Row::Answer { text, .. }, RowId::Item { offset, index })
                    if !text.trim().is_empty() =>
                {
                    Some(AnswerId { offset, index })
                }
                _ => None,
            }
        })
    }

    fn clear(&mut self, generation: u64) {
        self.generation = generation;
        self.items.clear();
        self.line_bytes.clear();
        *self.rows.get_mut() = Default::default();
        self.low = 0;
        self.high = 0;
        self.more_before = false;
        self.bytes = 0;
        self.loaded = false;
        self.follow_after_initial = false;
        self.trimmed = false;
        self.retries.clear();
        self.attempt = 0;
        self.failed = None;
        self.rev += 1;
    }

    fn insert(&mut self, items: Vec<Item>) {
        let mut changed = false;
        for item in items {
            self.items
                .entry((item.offset, item.index))
                .or_insert_with(|| {
                    changed = true;
                    let size = weight(&item);
                    self.bytes += size;
                    *self.line_bytes.entry(item.offset).or_default() += size;
                    item
                });
        }
        while self.bytes > MAX_BYTES || self.items.len() > MAX_ITEMS {
            let Some((&(offset, _), _)) = self.items.first_key_value() else {
                break;
            };
            self.bytes -= self.line_bytes.remove(&offset).unwrap_or(0);
            while self
                .items
                .first_key_value()
                .is_some_and(|(&(first, _), _)| first == offset)
            {
                self.items.pop_first();
            }
            self.low = self
                .items
                .first_key_value()
                .map_or(self.high, |(&(first, _), _)| first);
            self.trimmed = true;
            self.more_before = true;
        }
        if changed {
            *self.rows.get_mut() = Default::default();
            self.rev += 1;
        }
    }

    fn success(&mut self, work: Work) {
        self.retries.remove(&work);
        self.failed = self.retries.values().next_back().map(|(why, _)| *why);
        if self.failed.is_none() {
            self.attempt = 0;
        }
    }

    fn retry_ready(&mut self, ready: impl Fn(Retry) -> bool) {
        for (&work, (_, retry)) in &mut self.retries {
            if ready(*retry) {
                *retry = Retry::Scheduled;
                if !self.queued.contains(&work) {
                    self.queued.push_back(work);
                }
            }
        }
    }
}

/// The echo tokens of the page items the feed KEPT, as `(root session,
/// token)` pairs (TASK-112); a child feed (`root` false) confirms nothing.
/// Looked up after the insert: an item the merge deduplicated (an older
/// copy of the record stays) or the trim evicted confirms nothing.
fn surviving_echo_tokens(
    feed: &Feed,
    root: bool,
    session: &str,
    keys: &[(u64, u32)],
) -> Vec<(String, String)> {
    if !root {
        return Vec::new();
    }
    keys.iter()
        .filter_map(|key| feed.items.get(key))
        .filter_map(|item| match &item.body {
            ItemBody::UserMessage {
                echo: Some(token), ..
            } => Some((session.to_owned(), token.clone())),
            _ => None,
        })
        .collect()
}

fn weight(item: &Item) -> usize {
    let body = match &item.body {
        ItemBody::UserMessage { text, .. }
        | ItemBody::AgentText { text, .. }
        | ItemBody::Thought { text }
        | ItemBody::Notice { text, .. } => text.len(),
        ItemBody::ToolCall {
            id,
            name,
            title,
            input,
            diffs,
            cut,
            ..
        } => {
            let input = if *cut {
                input.as_str().map_or(0, str::len)
            } else {
                input.to_string().len()
            };
            id.len()
                + name.len()
                + title.len()
                + input
                + diffs
                    .iter()
                    .map(|d| d.path.len() + d.old.as_deref().map_or(0, str::len) + d.new.len())
                    .sum::<usize>()
        }
        ItemBody::ToolUpdate {
            id, output, child, ..
        } => id.len() + output.len() + child.as_deref().map_or(0, str::len),
        ItemBody::Other => 0,
    };
    body + item.at.as_deref().map_or(0, str::len)
}

struct Read {
    key: FeedKey,
    work: Work,
    fleet_rev: u64,
}

/// A single, explicitly requested page. It never becomes a continuation
/// of the regular transcript or owns a watch, retry timer or LRU entry.
pub enum Preview {
    Loading,
    Ready(Box<Feed>),
    Failed(ReadError),
}

struct Jump {
    key: FeedKey,
    generation: u64,
    first: AnswerId,
    req: Option<u64>,
    state: Preview,
}

#[derive(Default)]
pub struct Feeds {
    jump: Option<Jump>,
    entries: BTreeMap<FeedKey, Feed>,
    lru: VecDeque<FeedKey>,
    reads: BTreeMap<u64, Option<Read>>,
    next_req: u64,
    next_generation: u64,
}

impl Feeds {
    pub(crate) fn empty_account(&self) -> Self {
        Self {
            next_req: self.next_req,
            next_generation: self.next_generation,
            ..Self::default()
        }
    }

    pub fn get(&self, key: &FeedKey) -> Option<&Feed> {
        self.entries.get(key)
    }
    pub fn rows(&self, key: &FeedKey, detail: Detail) -> Option<Arc<[Row]>> {
        self.get(key).map(|feed| feed.rows(detail))
    }

    pub fn preview(&self, key: &FeedKey) -> Option<&Preview> {
        self.jump
            .as_ref()
            .filter(|jump| jump.key == *key)
            .map(|jump| &jump.state)
    }

    /// The displayed source for row projection and visibility samples. Use
    /// `get` instead for the ordinary tail, its position and pagination.
    pub fn window(&self, key: &FeedKey) -> Option<&Feed> {
        match self.preview(key) {
            None => self.get(key),
            Some(Preview::Ready(page)) => Some(page),
            Some(Preview::Loading | Preview::Failed(_)) => None,
        }
    }

    pub(crate) fn cancel_preview(&mut self) -> bool {
        self.invalidate_preview();
        self.jump.take().is_some()
    }

    pub(crate) fn jump(&mut self, key: &FeedKey, generation: u64, first: AnswerId) {
        if self.jump.as_ref().is_some_and(|jump| {
            jump.key == *key
                && jump.generation == generation
                && match &jump.state {
                    Preview::Loading => jump.first == first,
                    Preview::Ready(feed) => feed.answers().any(|id| id == first),
                    Preview::Failed(_) => false,
                }
        }) {
            return;
        }
        self.cancel_preview();
        if self
            .get(key)
            .is_some_and(|feed| feed.answers().any(|id| id == first))
        {
            return;
        }
        self.jump = Some(Jump {
            key: key.clone(),
            generation,
            first,
            req: None,
            state: Preview::Loading,
        });
    }

    fn reconcile_jump(&mut self, fleet: &Fleet, unread: &Unread) {
        let Some(jump) = &mut self.jump else { return };
        let topic = fleet
            .sessions
            .get(&jump.key.session)
            .and_then(|root| unread.topic(root.slot, &jump.key.session));
        let Some(topic) = topic else {
            self.cancel_preview();
            return;
        };
        if topic.generation != jump.generation
            || matches!(jump.state, Preview::Loading)
                && (unread.fresh(topic.slot, &topic.session).is_none()
                    || topic.first != Some(jump.first))
        {
            // Do not silently fall through to a different visible answer
            // underneath the jump. Wait for explicit retry or return.
            self.invalidate_preview();
        }
    }

    pub(crate) fn invalidate_preview(&mut self) {
        let Some(jump) = &mut self.jump else { return };
        if let Some(req) = jump.req.take()
            && let Some(read) = self.reads.get_mut(&req)
        {
            *read = None;
        }
        jump.state = Preview::Failed(ReadError::Unknown);
    }

    fn preview_page(&mut self, req: u64, page: ItemPage) {
        let Some(jump) = self.jump.as_mut().filter(|j| j.req == Some(req)) else {
            return;
        };
        jump.req = None;
        if page.reset
            || page.missing
            || page.from != jump.first.offset
            || page.to <= page.from
            || page
                .items
                .iter()
                .any(|item| !(page.from..page.to).contains(&item.offset))
        {
            jump.state = Preview::Failed(ReadError::Unavailable);
            return;
        }
        let mut feed = Box::new(Feed {
            generation: new_generation(&mut self.next_generation),
            low: page.from,
            high: page.to,
            loaded: true,
            ..Feed::default()
        });
        feed.insert(page.items);
        jump.state = if feed.answers().any(|id| id == jump.first) {
            Preview::Ready(feed)
        } else {
            Preview::Failed(ReadError::Unknown)
        };
    }

    pub(crate) fn open(&mut self, key: FeedKey) -> Option<FrontMsg> {
        if self.jump.as_ref().is_some_and(|jump| jump.key != key) {
            self.cancel_preview();
        }
        self.lru.retain(|entry| *entry != key);
        let evicted = if self.lru.len() == MAX_FEEDS {
            self.lru.pop_front().and_then(|old| self.close(&old))
        } else {
            None
        };
        self.lru.push_back(key.clone());
        self.entries.entry(key).or_insert_with(|| {
            let mut feed = Feed {
                generation: new_generation(&mut self.next_generation),
                ..Feed::default()
            };
            feed.queue(Work::Initial);
            feed
        });
        evicted
    }

    pub(crate) fn close(&mut self, key: &FeedKey) -> Option<FrontMsg> {
        if self.preview(key).is_some() {
            self.cancel_preview();
        }
        self.lru.retain(|entry| entry != key);
        let feed = self.entries.remove(key)?;
        self.retire(&feed);
        feed.watching.then(|| FrontMsg::Unwatch {
            session: key.session.clone(),
        })
    }

    fn retire(&mut self, feed: &Feed) {
        if let Some(req) = feed.pending
            && let Some(read) = self.reads.get_mut(&req)
        {
            *read = None;
        }
    }

    pub(crate) fn older(&mut self, key: &FeedKey) {
        if let Some(feed) = self.entries.get_mut(key)
            && feed.can_load_older()
        {
            if let Some((_, retry @ Retry::OnFleetOrAt(_))) = feed.retries.get_mut(&Work::Older) {
                *retry = Retry::Scheduled;
            }
            feed.queue(Work::Older);
        }
    }

    pub(crate) fn visible_keys(&self, fleet: &Fleet) -> Vec<FeedKey> {
        self.entries
            .keys()
            .filter(|key| fleet.contains_feed(key))
            .cloned()
            .collect()
    }

    pub(crate) fn reconcile(
        &mut self,
        fleet: &Fleet,
        previously_visible: &[FeedKey],
        authoritative: bool,
        removed_session: Option<&str>,
    ) -> Vec<FrontMsg> {
        let mut frames = Vec::new();
        for (key, feed) in &mut self.entries {
            let was_visible = previously_visible.contains(key);
            if !fleet.contains_feed(key) {
                // An inline transcript child may not have a fleet entry yet.
                // Only a snapshot can rule it out without an explicit removal.
                if !authoritative && !was_visible && removed_session != Some(key.session.as_str()) {
                    continue;
                }
                if feed.watching {
                    frames.push(FrontMsg::Unwatch {
                        session: key.session.clone(),
                    });
                }
                feed.watching = false;
                feed.removed = true;
                feed.follow_after_initial = false;
                feed.queued.clear();
                feed.retries.clear();
                feed.attempt = 0;
                feed.failed = None;
                if let Some(req) = feed.pending.take()
                    && let Some(read) = self.reads.get_mut(&req)
                {
                    *read = None;
                }
            } else if feed.removed {
                feed.removed = false;
                resume(key, feed, fleet);
            } else if !was_visible && feed.loaded && fleet.watchable(key) {
                // A slot can name the session before its SessionUpsert arrives.
                feed.queue(Work::Watch);
            }
        }
        frames
    }

    pub(crate) fn reconcile_snapshot(&mut self, previous: &Fleet, fleet: &Fleet) -> Vec<FrontMsg> {
        if self.entries.is_empty() {
            return Vec::new();
        }
        let visible = self.visible_keys(previous);
        let frames = self.reconcile(fleet, &visible, true, None);
        // The snapshot replaces missed events. A cursor advance alone is not
        // a session event, so an unchanged snapshot must not wake a retry.
        let changed: Vec<_> = fleet
            .sessions
            .iter()
            .filter(|(id, view)| previous.sessions.get(*id) != Some(*view))
            .map(|(id, _)| id.as_str())
            .chain(
                previous
                    .sessions
                    .keys()
                    .filter(|id| !fleet.sessions.contains_key(*id))
                    .map(String::as_str),
            )
            .chain(
                fleet
                    .slots
                    .iter()
                    .filter(|(id, slot)| previous.slots.get(*id) != Some(*slot))
                    .filter_map(|(_, slot)| slot.current_session.as_deref()),
            )
            .collect();
        self.fleet_changed(fleet, &changed);
        frames
    }

    pub(crate) fn fleet_changed(&mut self, fleet: &Fleet, changed: &[&str]) {
        for (key, feed) in &mut self.entries {
            if feed.removed {
                continue;
            }
            let related = changed.contains(&key.session.as_str())
                || key.agent.is_none()
                    && changed
                        .iter()
                        .filter_map(|id| fleet.sessions.get(*id))
                        .any(|session| {
                            session.children.iter().any(|child| {
                                child.kind == ChildKind::Nested && child.id == key.session
                            })
                        });
            if !related {
                continue;
            }
            // The hub may use a folder reader even when this session has
            // no channel. A related fleet change is a signal, not proof.
            feed.fleet_rev += 1;
            feed.retry_ready(|retry| matches!(retry, Retry::OnFleet | Retry::OnFleetOrAt(_)));
            if !fleet.watchable(key) {
                feed.follow_when_ready();
            }
        }
    }

    pub(crate) fn read_key(&self, req: u64) -> Option<&FeedKey> {
        self.reads.get(&req)?.as_ref().map(|read| &read.key)
    }

    pub(crate) fn forget_bindings(&mut self) {
        for feed in self.entries.values_mut() {
            feed.binding = Binding::Unverified;
        }
    }

    /// Only a previously opened window can need a reload. Never create a
    /// feed, touch the LRU, or advance a cursor merely to count answers.
    pub(crate) fn bind(&mut self, fleet: &Fleet, unread: &Unread) -> Vec<FrontMsg> {
        let mut frames = Vec::new();
        self.reconcile_jump(fleet, unread);
        let Some(cursor) = fleet.cursor().filter(|_| unread.supported()) else {
            return frames;
        };
        for (key, feed) in &mut self.entries {
            if key.agent.is_some() {
                continue;
            }
            let topic = fleet
                .sessions
                .get(&key.session)
                .and_then(|root| unread.topic(root.slot, &key.session));
            let Some(topic) = topic.filter(|_| !feed.removed) else {
                if matches!(feed.binding, Binding::File { .. }) {
                    feed.binding = Binding::Unverified;
                }
                continue;
            };
            // A new read started during catch-up must remember the last
            // known file. Do not reload from a stale estimate, though.
            if !unread.synced() && feed.binding != Binding::Unbound {
                continue;
            }
            let binding = Binding::File {
                epoch: cursor.epoch,
                generation: topic.generation,
            };
            if feed.binding != Binding::Unbound && feed.binding != binding {
                if feed.watching {
                    frames.push(FrontMsg::Unwatch {
                        session: key.session.clone(),
                    });
                    feed.watching = false;
                }
                if let Some(req) = feed.pending.take()
                    && let Some(read) = self.reads.get_mut(&req)
                {
                    *read = None;
                }
                feed.clear(new_generation(&mut self.next_generation));
                feed.missing = false;
                feed.queued.clear();
                feed.queue(Work::Initial);
            }
            feed.binding = binding;
        }
        frames
    }

    pub(crate) fn disconnected(&mut self) {
        self.cancel_preview();
        for feed in self.entries.values_mut() {
            if feed.binding == Binding::Unbound && feed.loaded {
                feed.binding = Binding::Unverified;
            }
        }
        for Read { key, work, .. } in std::mem::take(&mut self.reads).into_values().flatten() {
            if let Some(feed) = self.entries.get_mut(&key) {
                feed.pending = None;
                feed.queue(work);
            }
        }
        for feed in self.entries.values_mut() {
            feed.watching = false;
            // Resume the work on attach, not on a deadline from the old link.
            feed.retry_ready(|retry| matches!(retry, Retry::OnFleetOrAt(_)));
        }
    }

    pub(crate) fn attached(&mut self, fleet: &Fleet) {
        for (key, feed) in &mut self.entries {
            if !feed.removed {
                resume(key, feed, fleet);
            }
        }
    }

    pub(crate) fn wake(&self) -> Option<u64> {
        self.entries
            .values()
            .flat_map(|feed| feed.retries.values())
            .filter_map(|(_, retry)| match retry {
                Retry::At(at) | Retry::OnFleetOrAt(at) => Some(*at),
                _ => None,
            })
            .min()
    }

    pub(crate) fn tick(&mut self, now: u64) {
        for feed in self.entries.values_mut() {
            feed.retry_ready(
                |retry| matches!(retry, Retry::At(at) | Retry::OnFleetOrAt(at) if now >= at),
            );
        }
    }

    pub(crate) fn pump(&mut self, fleet: &Fleet) -> Vec<FrontMsg> {
        let mut frames = Vec::new();
        for key in &self.lru {
            let Some(feed) = self.entries.get_mut(key) else {
                continue;
            };
            if feed.removed {
                continue;
            }
            // There can be at most four watches: one per open feed.
            if feed.queued.contains(&Work::Watch) {
                feed.queued.retain(|work| *work != Work::Watch);
                if fleet.watchable(key) {
                    feed.watching = true;
                    feed.watch_fleet_rev = feed.fleet_rev;
                    frames.push(FrontMsg::Watch {
                        session: key.session.clone(),
                        from: feed.high,
                    });
                }
            }
            if self.reads.len() == MAX_READS || feed.pending.is_some() {
                continue;
            }
            if !feed.can_load_older() {
                feed.queued.retain(|work| *work != Work::Older);
                if feed.retries.contains_key(&Work::Older) {
                    feed.success(Work::Older);
                }
            }
            let Some(work) = feed.queued.pop_front() else {
                continue;
            };
            let at = match work {
                Work::Initial => PageAt::Before { to: None },
                Work::Older => PageAt::Before { to: Some(feed.low) },
                Work::Follow => PageAt::From { from: feed.high },
                Work::Watch | Work::Preview => continue,
            };
            self.next_req += 1;
            let req = self.next_req;
            feed.pending = Some(req);
            self.reads.insert(
                req,
                Some(Read {
                    key: key.clone(),
                    work,
                    fleet_rev: feed.fleet_rev,
                }),
            );
            frames.push(FrontMsg::ReadItems {
                req,
                session: key.session.clone(),
                agent: key.agent.clone(),
                at,
            });
        }
        if self.reads.len() < MAX_READS
            && let Some(jump) = &mut self.jump
            && matches!(jump.state, Preview::Loading)
            && jump.req.is_none()
        {
            self.next_req += 1;
            let req = self.next_req;
            jump.req = Some(req);
            self.reads.insert(
                req,
                Some(Read {
                    key: jump.key.clone(),
                    work: Work::Preview,
                    fleet_rev: 0,
                }),
            );
            frames.push(FrontMsg::ReadItems {
                req,
                session: jump.key.session.clone(),
                agent: None,
                at: PageAt::From {
                    from: jump.first.offset,
                },
            });
        }
        frames
    }

    /// The frames to send and the echo tokens of the items the page really
    /// put into a ROOT feed (TASK-112): a rejected page (an unknown or
    /// retired `req`, a reset that only clears) confirms nothing, and a
    /// child feed's page never confirms the root session's echo.
    pub(crate) fn read(
        &mut self,
        req: u64,
        page: ItemPage,
        fleet: &Fleet,
    ) -> (Vec<FrontMsg>, Vec<(String, String)>) {
        let Some(Read { key, work, .. }) = self.reads.remove(&req).flatten() else {
            return (Vec::new(), Vec::new());
        };
        if work == Work::Preview {
            self.preview_page(req, page);
            return (Vec::new(), Vec::new());
        }
        if page.reset && self.preview(&key).is_some() {
            self.invalidate_preview();
        }
        let Some(feed) = self.entries.get_mut(&key) else {
            return (Vec::new(), Vec::new());
        };
        feed.pending = None;
        if page.reset {
            let unwatch = feed.watching.then_some(FrontMsg::Unwatch {
                session: key.session,
            });
            feed.watching = false;
            feed.clear(new_generation(&mut self.next_generation));
            feed.queued.clear();
            feed.queue(Work::Initial);
            return (unwatch.into_iter().collect(), Vec::new());
        }
        match work {
            Work::Initial => {
                feed.low = page.from;
                feed.high = page.to;
                feed.more_before = page.more;
                feed.loaded = true;
                let follow = std::mem::take(&mut feed.follow_after_initial);
                if fleet.watchable(&key) {
                    feed.queue(Work::Watch);
                } else if follow {
                    feed.queue(Work::Follow);
                }
            }
            Work::Older => {
                if !feed.can_load_older() {
                    feed.success(work);
                    return (Vec::new(), Vec::new());
                }
                feed.low = page.from;
                feed.more_before = page.more;
            }
            Work::Follow => {
                feed.high = feed.high.max(page.to);
                if page.more && page.to > page.from {
                    feed.queue(Work::Follow);
                }
            }
            Work::Watch | Work::Preview => return (Vec::new(), Vec::new()),
        }
        feed.missing = page.missing;
        feed.success(work);
        let keys: Vec<(u64, u32)> = page
            .items
            .iter()
            .map(|item| (item.offset, item.index))
            .collect();
        feed.insert(page.items);
        let tokens = surviving_echo_tokens(feed, key.agent.is_none(), &key.session, &keys);
        (Vec::new(), tokens)
    }

    /// The echo tokens of the items the page really put into the root feed
    /// (TASK-112); a rejected page (no watch, a gap) confirms nothing.
    pub(crate) fn live(&mut self, session: String, mut page: ItemPage) -> Vec<(String, String)> {
        let Some(feed) = self.entries.get_mut(&FeedKey {
            session: session.clone(),
            agent: None,
        }) else {
            return Vec::new();
        };
        if !feed.watching {
            return Vec::new();
        }
        if page.reset {
            feed.clear(new_generation(&mut self.next_generation));
            feed.loaded = true;
            feed.queued.retain(|work| *work != Work::Older);
            if let Some(req) = feed.pending.take()
                && let Some(read) = self.reads.get_mut(&req)
            {
                *read = None;
            }
        }
        // Old and new watches share the wire id. Never skip a gap or rewind
        // the cursor on an old page; the replacement watch fills the gap.
        if !page.reset && page.from > feed.high {
            return Vec::new();
        }
        feed.high = feed.high.max(page.to);
        feed.missing = page.missing;
        page.items.retain(|item| item.offset >= feed.low);
        feed.success(Work::Watch);
        let keys: Vec<(u64, u32)> = page
            .items
            .iter()
            .map(|item| (item.offset, item.index))
            .collect();
        feed.insert(page.items);
        surviving_echo_tokens(feed, true, &session, &keys)
    }

    pub(crate) fn failed(
        &mut self,
        req: u64,
        why: ReadError,
        wake: impl FnOnce(u32, ReadError) -> Option<u64>,
    ) {
        let Some(Read {
            key,
            work,
            fleet_rev,
        }) = self.reads.remove(&req).flatten()
        else {
            return;
        };
        if work == Work::Preview {
            if let Some(jump) = self.jump.as_mut().filter(|j| j.req == Some(req)) {
                jump.req = None;
                jump.state = Preview::Failed(why);
            }
        } else if let Some(feed) = self.entries.get_mut(&key) {
            feed.pending = None;
            fail(feed, work, why, fleet_rev, wake);
        }
    }

    pub(crate) fn watch_ended(
        &mut self,
        session: String,
        why: ReadError,
        wake: impl FnOnce(u32, ReadError) -> Option<u64>,
    ) {
        if let Some(feed) = self.entries.get_mut(&FeedKey {
            session,
            agent: None,
        }) && feed.watching
        {
            feed.watching = false;
            fail(feed, Work::Watch, why, feed.watch_fleet_rev, wake);
        }
    }
}

// Evicting and reopening a feed must not reuse its old row identities either.
fn new_generation(counter: &mut u64) -> u64 {
    *counter += 1;
    *counter
}

fn resume(key: &FeedKey, feed: &mut Feed, fleet: &Fleet) {
    let follow = if !feed.loaded {
        Work::Initial
    } else if fleet.watchable(key) {
        Work::Watch
    } else {
        Work::Follow
    };
    if let Some((_, retry)) = feed.retries.get_mut(&follow) {
        if matches!(*retry, Retry::Stop) {
            return;
        }
        *retry = Retry::Scheduled;
    }
    feed.queue(follow);
}

fn fail(
    feed: &mut Feed,
    work: Work,
    why: ReadError,
    fleet_rev: u64,
    wake: impl FnOnce(u32, ReadError) -> Option<u64>,
) {
    feed.failed = Some(why);
    let retry = match why {
        ReadError::NoAnswer | ReadError::Busy | ReadError::Failed => {
            wake(feed.attempt, why).map_or(Retry::Stop, Retry::At)
        }
        // A related update may have arrived while this operation was in flight.
        // Dispatch stamps the retry with the current revision so it cannot reuse that signal.
        ReadError::Unavailable | ReadError::Unsupported if fleet_rev != feed.fleet_rev => {
            Retry::Scheduled
        }
        ReadError::Unavailable => {
            wake(feed.attempt, why).map_or(Retry::OnFleet, Retry::OnFleetOrAt)
        }
        ReadError::Unsupported => Retry::OnFleet,
        ReadError::Unknown | ReadError::NotLive | ReadError::TooMany | ReadError::Other => {
            Retry::Stop
        }
    };
    feed.retries.insert(work, (why, retry));
    feed.queued.retain(|w| *w != work);
    if matches!(retry, Retry::Scheduled) {
        feed.queue(work);
    }
    feed.attempt = feed.attempt.saturating_add(1);
}
