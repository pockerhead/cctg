//! Personal indexes of root transcripts. The scan cursor advances over whole
//! records independently of the set of answers the reader has actually seen.
//! No text, connection state or timing information belongs in the registry.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use cctg_front::proto::{AnswerId, UnreadState, UnreadTopic};
use serde::{Deserialize, Deserializer, Serialize};
use transcript::{Item, ItemBody, ItemPage, NoticeKind, Origin, PageAt};

use super::chat::PrivateChat;
use super::fleet::{self, Viewer};
use super::registry::{Registry, SessionKind, SlotId};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct ReaderState {
    owner: PrivateChat,
    // Never derive a generation from a slot or the number of surviving files:
    // an old receipt can outlive pruning and reuse of a session id.
    issued: u64,
    sessions: BTreeMap<String, Index>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Index {
    host: String,
    slot: SlotId,
    generation: u64,
    next: Option<u64>,
    #[serde(deserialize_with = "ordered_ids")]
    unread: BTreeSet<AnswerId>,
    #[serde(deserialize_with = "ordered_ids")]
    pending: BTreeSet<AnswerId>,
}

// A plain BTreeSet deserializer would silently repair duplicates and disorder.
fn ordered_ids<'de, D: Deserializer<'de>>(de: D) -> Result<BTreeSet<AnswerId>, D::Error> {
    let ids = Vec::<AnswerId>::deserialize(de)?;
    if ids.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err(serde::de::Error::custom("unordered answer ids"));
    }
    Ok(ids.into_iter().collect())
}

impl ReaderState {
    fn bind(&mut self, session: &str, host: &str, slot: SlotId, fresh: bool) -> bool {
        // Never persist an unusable hook identity that would fail validation
        // on the next restart.
        if session.is_empty() {
            return false;
        }
        if let Some(index) = self.sessions.get_mut(session)
            && index.host == host
        {
            let moved = index.slot != slot;
            index.slot = slot;
            return moved;
        }
        self.issued = self.issued.wrapping_add(1);
        self.sessions.insert(
            session.to_owned(),
            Index {
                host: host.to_owned(),
                slot,
                generation: self.issued,
                next: fresh.then_some(0),
                unread: BTreeSet::new(),
                pending: BTreeSet::new(),
            },
        );
        true
    }

    pub(super) fn prune(&mut self, gone: &HashSet<String>) {
        self.sessions.retain(|session, _| !gone.contains(session));
    }
}

/// The durable part of an index request. The actor additionally checks the
/// connection and its transient work version when the answer comes back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    pub owner: PrivateChat,
    pub session: String,
    pub slot: SlotId,
    pub generation: u64,
    pub next: Option<u64>,
}

impl Stamp {
    pub fn at(&self) -> PageAt {
        match self.next {
            None => PageAt::Before { to: None },
            Some(from) => PageAt::From { from },
        }
    }
}

fn visible(registry: &Registry, session: &str, slot: SlotId) -> bool {
    u32::try_from(slot.0).is_ok_and(|n| fleet::sees(Viewer::Owner, Some(n)))
        && registry
            .slot(slot)
            .is_some_and(|s| !s.archived && s.current_session.as_deref() == Some(session))
        && registry
            .sessions
            .get(session)
            .is_some_and(|entry| entry.kind == SessionKind::TopLevel && entry.slot == Some(slot))
}

/// The actor owns retry timing, request barriers and the transient freshness
/// of each root. In particular, a gap is not a license to skip to `page.from`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Stale,
    Unavailable,
    Gap,
    /// A confirmed replacement: request a new baseline, not a forward replay.
    Reset,
    /// Read forward again (also after establishing a baseline).
    More,
    /// At EOF with unclassified text: wait for a boundary or a settled EOF.
    Pending,
    Eof,
}

fn id(item: &Item) -> AnswerId {
    AnswerId {
        offset: item.offset,
        index: item.index,
    }
}

fn valid_page(page: &ItemPage) -> bool {
    page.from <= page.to
        && (!page.more || page.to > page.from)
        && page
            .items
            .iter()
            .all(|item| (page.from..page.to).contains(&item.offset))
        && page
            .items
            .windows(2)
            .all(|pair| id(&pair[0]) < id(&pair[1]))
}

impl Index {
    fn confirm_pending(&mut self) {
        self.unread.extend(std::mem::take(&mut self.pending));
    }

    // Forward equivalent of transcript::rows::tool_after. The answer flag
    // wins over the heuristic; a call anywhere in this record takes priority
    // over a prompt in it for the preceding undecided text.
    fn record(&mut self, items: &[Item]) {
        let has_tool = items
            .iter()
            .any(|item| matches!(item.body, ItemBody::ToolCall { .. }));
        let boundary = items.iter().any(|item| {
            matches!(
                item.body,
                ItemBody::UserMessage {
                    origin: Origin::Terminal | Origin::Channel | Origin::Command | Origin::Other,
                    ..
                } | ItemBody::Notice {
                    kind: NoticeKind::Interrupted,
                    ..
                }
            )
        });
        if has_tool {
            self.pending.clear();
        } else if boundary {
            self.confirm_pending();
        }
        for item in items {
            if let ItemBody::AgentText { text, answer } = &item.body
                && !text.trim().is_empty()
            {
                match answer {
                    Some(true) => {
                        self.unread.insert(id(item));
                    }
                    None if !has_tool => {
                        self.pending.insert(id(item));
                    }
                    _ => {}
                }
            }
        }
    }

    fn advance(&mut self, page: &ItemPage, settled: bool) -> Progress {
        let Some(next) = self.next else {
            // Before(None): `more` means older history, never follow it back.
            self.next = Some(page.to);
            return Progress::More;
        };
        if page.from > next {
            return Progress::Gap;
        }
        if page.to < next || (page.to == next && page.from < next) {
            return Progress::Stale;
        }
        let start = page.items.partition_point(|item| item.offset < next);
        for record in page.items[start..].chunk_by(|a, b| a.offset == b.offset) {
            self.record(record);
        }
        self.next = Some(page.to);
        if page.more {
            return Progress::More;
        }
        if settled {
            self.confirm_pending();
        }
        if self.pending.is_empty() {
            Progress::Eof
        } else {
            Progress::Pending
        }
    }
}

impl Registry {
    /// Only for a request issued at `stamp.at()` on the current root, not a
    /// user's history read. `settled` requires an ended root or the actor's
    /// final EOF check after Stop/idle recovery with no intervening activity.
    /// Errors without a page need no mutation: publish Unavailable instead.
    pub fn apply_unread(&mut self, stamp: &Stamp, page: &ItemPage, settled: bool) -> Progress {
        let Some(index) = self.unread_index(stamp.owner, &stamp.session) else {
            return Progress::Stale;
        };
        if index.slot != stamp.slot
            || index.generation != stamp.generation
            || index.next != stamp.next
        {
            return Progress::Stale;
        }
        if page.missing || !valid_page(page) {
            return Progress::Unavailable;
        }
        let reader = self
            .readers
            .iter_mut()
            .find(|r| r.owner == stamp.owner)
            .expect("checked reader");
        let index = reader
            .sessions
            .get_mut(&stamp.session)
            .expect("checked index");
        if page.reset {
            if stamp.next != Some(page.from) || page.from != page.to || page.more {
                return Progress::Unavailable;
            }
            reader.issued = reader.issued.wrapping_add(1);
            index.generation = reader.issued;
            index.unread.clear();
            index.pending.clear();
            index.next = None;
            self.dirty = true;
            return Progress::Reset;
        }
        let pending = index.pending.len();
        let progress = index.advance(page, settled);
        self.dirty |= index.next != stamp.next || index.pending.len() != pending;
        progress
    }

    /// The caller checks the link and fleet epoch. A receipt proves nothing
    /// about holes between the IDs, undecided text, or future messages.
    pub fn mark_viewed(
        &mut self,
        owner: PrivateChat,
        slot: SlotId,
        session: &str,
        generation: u64,
        ids: &[AnswerId],
    ) -> bool {
        if !visible(self, session, slot) {
            return false;
        }
        let Some(index) = self
            .readers
            .iter_mut()
            .find(|r| r.owner == owner)
            .and_then(|r| r.sessions.get_mut(session))
            .filter(|index| {
                index.slot == slot
                    && index.generation == generation
                    && self.slots[slot.0].host == index.host
            })
        else {
            return false;
        };
        let before = index.unread.len();
        for id in ids {
            index.unread.remove(id);
        }
        let changed = index.unread.len() != before;
        self.dirty |= changed;
        changed
    }

    pub(super) fn valid_readers(&self) -> bool {
        let mut owners = HashSet::new();
        self.readers.iter().all(|reader| {
            owners.insert(reader.owner)
                && reader.sessions.iter().all(|(session, index)| {
                    // A displaced or archived root may still resume with this file.
                    !session.is_empty()
                        && self.sessions.get(session).is_some_and(|entry| {
                            entry.kind == SessionKind::TopLevel && entry.slot == Some(index.slot)
                        })
                        && self
                            .slot(index.slot)
                            .is_some_and(|slot| slot.host == index.host)
                        && index.generation <= reader.issued
                        && index.unread.is_disjoint(&index.pending)
                        && [index.unread.last(), index.pending.last()]
                            .into_iter()
                            .flatten()
                            .all(|id| Some(id.offset) < index.next)
                })
        })
    }

    pub(super) fn retain_readers(&mut self, keep: impl Fn(PrivateChat) -> bool) {
        let before = self.readers.len();
        self.readers.retain(|reader| keep(reader.owner));
        self.dirty |= self.readers.len() != before;
    }

    pub fn unread_owners(&self) -> impl Iterator<Item = PrivateChat> + '_ {
        self.readers.iter().map(|reader| reader.owner)
    }

    /// Called only for an authenticated owner opting in. Even a reader whose
    /// fleet is empty must be remembered for the next new session.
    pub fn register_reader(&mut self, owner: PrivateChat) {
        let at = match self.readers.iter().position(|r| r.owner == owner) {
            Some(at) => at,
            None => {
                self.readers.push(ReaderState {
                    owner,
                    issued: 0,
                    sessions: BTreeMap::new(),
                });
                self.dirty = true;
                self.readers.len() - 1
            }
        };
        for (i, slot) in self.slots.iter().enumerate() {
            if let Some(session) = slot.current_session.as_deref()
                && visible(self, session, SlotId(i))
            {
                self.dirty |= self.readers[at].bind(session, &slot.host, SlotId(i), false);
            }
        }
    }

    pub(super) fn bind_unread(&mut self, session: &str, slot: SlotId, fresh: bool) {
        if self.readers.is_empty()
            || !self.sessions.get(session).is_some_and(|entry| {
                entry.kind == SessionKind::TopLevel && entry.slot == Some(slot)
            })
        {
            return;
        }
        let host = &self.slots[slot.0].host;
        for reader in &mut self.readers {
            self.dirty |= reader.bind(session, host, slot, fresh);
        }
    }

    fn unread_index(&self, owner: PrivateChat, session: &str) -> Option<&Index> {
        let reader = self.readers.iter().find(|r| r.owner == owner)?;
        let index = reader.sessions.get(session)?;
        (visible(self, session, index.slot) && self.slot(index.slot)?.host == index.host)
            .then_some(index)
    }

    pub fn unread_stamp(&self, owner: PrivateChat, session: &str) -> Option<Stamp> {
        let index = self.unread_index(owner, session)?;
        Some(Stamp {
            owner,
            session: session.to_owned(),
            slot: index.slot,
            generation: index.generation,
            next: index.next,
        })
    }

    /// The caller supplies transient availability; an unfinished index can
    /// never certify an exact count, even if a reader just reached EOF.
    pub fn unread_topic(
        &self,
        owner: PrivateChat,
        session: &str,
        mut state: UnreadState,
    ) -> Option<UnreadTopic> {
        let index = self.unread_index(owner, session)?;
        if state == UnreadState::Fresh && (index.next.is_none() || !index.pending.is_empty()) {
            state = UnreadState::CatchingUp;
        }
        Some(UnreadTopic {
            slot: u32::try_from(index.slot.0).ok()?,
            session: session.to_owned(),
            generation: index.generation,
            count: index.unread.len() as u64,
            first: index.unread.first().copied(),
            last: index.unread.last().copied(),
            state,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::chat::GroupChat;
    use crate::hub::registry::{LoadError, RegistryStore};
    use crate::hub::testdir::TempDir;
    use crate::tail::{OwnProject, read_items_at};
    use crate::wire::{HookEvent, HookPost};
    use transcript::{Detail, Row, RowId, ToolKind, item_rows_with_ids};

    const A: &str = "session-a";
    const B: &str = "session-b";

    fn owner() -> PrivateChat {
        PrivateChat::of_user(7)
    }

    fn start(session: &str) -> HookPost {
        HookPost::new(
            "box".into(),
            session.into(),
            "/project".into(),
            String::new(),
            HookEvent::SessionStart {
                source: Some("startup".into()),
                claude_pid: None,
                parent_claude_pid: None,
            },
        )
    }

    fn fresh() -> Registry {
        let mut r = Registry::default();
        r.register_reader(owner());
        r.apply_hook(&start(A));
        r.dirty = false;
        r
    }

    fn stamp(r: &Registry) -> Stamp {
        r.unread_stamp(owner(), A).unwrap()
    }
    fn topic(r: &Registry) -> UnreadTopic {
        r.unread_topic(owner(), A, UnreadState::Fresh).unwrap()
    }
    fn apply(r: &mut Registry, page: &ItemPage, settled: bool) -> Progress {
        r.apply_unread(&stamp(r), page, settled)
    }
    fn item(offset: u64, index: u32, body: ItemBody) -> Item {
        Item {
            offset,
            index,
            at: None,
            body,
        }
    }
    fn text(answer: Option<bool>) -> ItemBody {
        ItemBody::AgentText {
            text: "same answer".into(),
            answer,
        }
    }
    fn answer(offset: u64, index: u32) -> Item {
        item(offset, index, text(Some(true)))
    }
    fn tool() -> ItemBody {
        ItemBody::ToolCall {
            id: "call".into(),
            name: "tool".into(),
            kind: ToolKind::Other,
            title: String::new(),
            input: Default::default(),
            diffs: vec![],
            cut: false,
        }
    }
    fn page(from: u64, to: u64, items: Vec<Item>) -> ItemPage {
        ItemPage {
            from,
            to,
            items,
            ..ItemPage::default()
        }
    }

    #[test]
    fn one_backward_baseline_ignores_old_pages_and_stops_before_a_torn_line() {
        let dir = TempDir::new("unread-baseline");
        let project = OwnProject::at(dir.path().into());
        let file = dir.path().join(format!("{A}.jsonl"));
        let line = r#"{"type":"assistant","message":{"content":"old","stop_reason":"end_turn"}}"#;
        let history = format!("{line}\n").repeat(600);
        std::fs::write(&file, format!("{history}{line}")).unwrap();
        let mut r = Registry::default();
        r.apply_hook(&start(A));
        r.apply_hook(&start(B));
        r.register_reader(owner());
        assert_eq!(r.unread_stamp(owner(), B).unwrap().next, None);
        assert_eq!(stamp(&r).at(), PageAt::Before { to: None });
        assert_eq!(topic(&r).state, UnreadState::CatchingUp);
        let read = |r: &Registry| read_items_at(Some(&project), A, None, stamp(r).at());
        let baseline = read(&r);
        assert!(baseline.more && !baseline.items.is_empty());
        assert_eq!(apply(&mut r, &baseline, false), Progress::More);
        let from = history.len() as u64;
        assert_eq!(stamp(&r).at(), PageAt::From { from });
        assert_eq!(topic(&r).count, 0);
        r.dirty = false;
        r.register_reader(owner());
        let torn = read(&r);
        assert_eq!(apply(&mut r, &torn, false), Progress::Eof);
        assert!(!r.dirty);
        std::fs::write(&file, format!("{history}{line}\n")).unwrap();
        let complete = read(&r);
        assert_eq!(apply(&mut r, &complete, false), Progress::Eof);
        assert_eq!(
            topic(&r).first,
            Some(AnswerId {
                offset: from,
                index: 0
            })
        );
        assert_eq!(topic(&r).count, 1);
    }

    #[test]
    fn pages_match_brief_for_whole_records_and_cross_page_tool_boundaries() {
        let prompt = |origin| ItemBody::UserMessage {
            origin,
            echo: Some("echo".into()),
            text: "prompt".into(),
        };
        let mut records = vec![
            vec![text(None)],
            vec![prompt(Origin::Shell)],
            vec![tool()],
            vec![text(None), tool()],
            vec![tool(), text(None), text(Some(true))],
            vec![
                text(Some(false)),
                ItemBody::Thought {
                    text: "thought".into(),
                },
            ],
            vec![text(None)],
            vec![prompt(Origin::Channel), tool()],
            vec![text(None)],
            vec![ItemBody::Notice {
                kind: NoticeKind::Interrupted,
                text: "stop".into(),
            }],
        ];
        for origin in [
            Origin::Terminal,
            Origin::Channel,
            Origin::Command,
            Origin::Other,
        ] {
            records.extend([vec![text(None)], vec![prompt(origin)], vec![tool()]]);
        }
        records.push(vec![text(None), text(None)]);
        let mut all = vec![];
        let mut r = fresh();
        for (n, record) in records.into_iter().enumerate() {
            let from = n as u64;
            let mut p = page(
                from,
                from + 1,
                record
                    .into_iter()
                    .enumerate()
                    .map(|(i, body)| item(from, i as u32, body))
                    .collect(),
            );
            all.extend_from_slice(&p.items);
            p.more = true;
            assert_eq!(apply(&mut r, &p, true), Progress::More);
        }
        let to = stamp(&r).next.unwrap();
        let eof = page(to, to, vec![]);
        r.dirty = false;
        assert_eq!(apply(&mut r, &eof, false), Progress::Pending);
        assert!(!r.dirty);
        assert_eq!(topic(&r).state, UnreadState::CatchingUp);
        assert_eq!(topic(&r).count, 6);
        assert_eq!(apply(&mut r, &eof, true), Progress::Eof);
        assert!(r.dirty);
        let expected: BTreeSet<_> = item_rows_with_ids(&all, Detail::Brief)
            .into_iter()
            .filter_map(|(row, id)| match (row, id) {
                (Row::Answer { .. }, RowId::Item { offset, index }) => {
                    Some(AnswerId { offset, index })
                }
                _ => None,
            })
            .collect();
        assert_eq!(expected.len(), 8);
        assert_eq!(r.unread_index(owner(), A).unwrap().unread, expected);
        r.dirty = false;
        assert_eq!(apply(&mut r, &eof, true), Progress::Eof);
        assert!(!r.dirty);
    }

    #[test]
    fn receipts_remove_exact_ids_without_resurrection_or_credit_for_future_answers() {
        let mut r = fresh();
        let first = stamp(&r);
        let p = page(0, 10, vec![answer(0, 0), answer(0, 1)]);
        assert_eq!(r.apply_unread(&first, &p, false), Progress::Eof);
        let (a, b, c) = (id(&answer(0, 0)), id(&answer(0, 1)), id(&answer(10, 0)));
        assert_eq!(topic(&r).count, 2);
        let view = |r: &mut Registry, ids: &[AnswerId]| {
            r.mark_viewed(owner(), first.slot, A, first.generation, ids)
        };
        r.dirty = false;
        assert!(view(&mut r, &[b, b, c]) && r.dirty);
        assert_eq!(topic(&r).first, Some(a));
        assert_eq!(topic(&r).last, Some(a));
        r.dirty = false;
        assert!(!view(&mut r, &[b]));
        assert_eq!(r.apply_unread(&first, &p, false), Progress::Stale);
        assert_eq!(apply(&mut r, &p, false), Progress::Stale);
        assert!(!r.dirty);
        let mut edited = answer(0, 1);
        edited.body = ItemBody::AgentText {
            text: "edited".into(),
            answer: Some(true),
        };
        assert_eq!(
            apply(&mut r, &page(0, 20, vec![edited, answer(10, 0)]), false),
            Progress::Eof
        );
        assert_eq!(topic(&r).count, 2);
        assert!(view(&mut r, &[a, b]));
        assert_eq!(topic(&r).first, Some(c));
        assert_eq!(topic(&r).count, 1);
        assert!(view(&mut r, &[c]));
        assert_eq!((topic(&r).first, topic(&r).last), (None, None));
        r.dirty = false;
        let blank = item(
            20,
            0,
            ItemBody::AgentText {
                text: "  ".into(),
                answer: Some(true),
            },
        );
        apply(&mut r, &page(20, 25, vec![blank]), false);
        assert_eq!(topic(&r).count, 0);
        r.dirty = false;
        apply(&mut r, &page(25, 30, vec![]), false);
        assert!(r.dirty && stamp(&r).next == Some(30));
    }

    #[test]
    fn save_load_preserves_personal_holes_and_unsettled_tail_without_text() {
        let dir = TempDir::new("unread-restart");
        let store = RegistryStore::open(dir.path()).unwrap();
        let mut r = store.load(GroupChat::UNIT).unwrap();
        let legacy = RegistryStore::encode(&r);
        assert!(!String::from_utf8_lossy(&legacy).contains("readers"));
        store.save(&legacy).unwrap();
        let version = r.version;
        r = store.load(GroupChat::UNIT).unwrap();
        assert!(r.unread_owners().next().is_none());
        let other = PrivateChat::of_user(8);
        r.register_reader(owner());
        r.register_reader(other);
        r.apply_hook(&start(A));
        let p = page(
            0,
            10,
            vec![answer(0, 0), answer(0, 1), item(5, 0, text(None))],
        );
        for reader in [owner(), other] {
            let request = r.unread_stamp(reader, A).unwrap();
            assert_eq!(r.apply_unread(&request, &p, false), Progress::Pending);
        }
        let s = stamp(&r);
        assert!(r.mark_viewed(
            owner(),
            s.slot,
            A,
            s.generation,
            &[id(&p.items[1]), id(&p.items[2])]
        ));
        let bytes = RegistryStore::encode(&r);
        assert!(!String::from_utf8_lossy(&bytes).contains("same answer"));
        store.save(&bytes).unwrap();
        let mut back = store.load(GroupChat::UNIT).unwrap();
        assert_eq!(back.version, version);
        assert_eq!(stamp(&back), s);
        assert_eq!(topic(&back).count, 1);
        assert_eq!(
            back.unread_topic(other, A, UnreadState::Unavailable)
                .unwrap()
                .count,
            2
        );
        assert_eq!(topic(&back).state, UnreadState::CatchingUp);
        assert_eq!(apply(&mut back, &page(10, 10, vec![]), true), Progress::Eof);
        assert_eq!(topic(&back).last, Some(id(&p.items[2])));
        assert_eq!(topic(&back).count, 2);
        // A different recovery: activity before the final idle check.
        let mut busy = store.load(GroupChat::UNIT).unwrap();
        assert_eq!(
            apply(&mut busy, &page(10, 20, vec![item(10, 0, tool())]), false),
            Progress::Eof
        );
        assert_eq!(topic(&busy).count, 1);
        assert_eq!(topic(&busy).state, UnreadState::Fresh);
    }

    #[test]
    fn invalid_registry_indexes_are_not_silently_normalized() {
        use serde_json::json;
        let dir = TempDir::new("unread-invalid");
        let store = RegistryStore::open(dir.path()).unwrap();
        let mut r = fresh();
        apply(
            &mut r,
            &page(0, 10, vec![answer(0, 0), answer(1, 0)]),
            false,
        );
        let saved = serde_json::to_value(&r).unwrap();
        let reject = |value| {
            store.save(&serde_json::to_vec(&value).unwrap()).unwrap();
            assert!(matches!(
                store.load(GroupChat::UNIT),
                Err(LoadError::Invalid)
            ));
        };
        let mut v = saved.clone();
        let reader = &saved["readers"][0];
        v["readers"] = json!([reader, reader]);
        reject(v);
        let a = id(&answer(0, 0));
        let b = id(&answer(1, 0));
        for (field, bad) in [
            ("slot", json!(3)),
            ("host", json!("another")),
            ("next", json!(1)),
            ("next", json!(null)),
            ("unread", json!([b, a])),
            ("unread", json!([a, a])),
            ("pending", json!([a])),
            ("pending", json!([id(&answer(10, 0))])),
        ] {
            let mut v = saved.clone();
            v["readers"][0]["sessions"][A][field] = bad;
            reject(v);
        }
        let mut orphan = saved;
        orphan["sessions"] = json!({});
        reject(orphan);
    }

    #[test]
    fn only_a_new_root_starts_at_zero_not_promotion_import_or_replayed_start() {
        let mut r = fresh();
        let missing = ItemPage {
            missing: true,
            ..ItemPage::default()
        };
        assert_eq!(apply(&mut r, &missing, false), Progress::Unavailable);
        assert_eq!(stamp(&r).next, Some(0));
        apply(&mut r, &page(0, 10, vec![answer(0, 0)]), false);
        r.apply_hook(&start(A));
        assert_eq!(stamp(&r).next, Some(10));
        r.session_started(&start(B), Some("startup"), None, Some(123));
        assert!(r.unread_stamp(owner(), B).is_none());
        let mut promoted = start(B);
        promoted.attended = true;
        r.apply_hook(&promoted);
        assert_eq!(r.unread_stamp(owner(), B).unwrap().next, None);
        r.apply_hook(&promoted);
        assert_eq!(r.unread_stamp(owner(), B).unwrap().next, None);
        for (name, source, expected) in [
            ("clear", Some("clear"), Some(0)),
            ("resumed", Some("resume"), None),
            ("import", None, None),
        ] {
            r.session_started(&start(name), source, None, None);
            assert_eq!(r.unread_stamp(owner(), name).unwrap().next, expected);
        }
        r.session_started(&start(""), Some("startup"), None, None);
        r.register_reader(owner());
        assert!(r.unread_stamp(owner(), "").is_none());
        assert!(r.valid_readers());
    }

    #[test]
    fn displaced_roots_resume_once_on_the_same_host_but_not_across_hosts() {
        let mut r = fresh();
        apply(&mut r, &page(0, 10, vec![answer(0, 0)]), false);
        let s = stamp(&r);
        let mut end = start(A);
        end.event = HookEvent::SessionEnd {
            reason: None,
            claude_pid: None,
        };
        r.apply_hook(&end);
        assert_eq!(topic(&r).count, 1);
        r.archive_slot(s.slot, &HashSet::new());
        assert!(r.unread_stamp(owner(), A).is_none());
        r.apply_hook(&start(B));
        assert_eq!(r.unread_stamp(owner(), B).unwrap().slot, s.slot);
        assert_eq!(
            r.unread_topic(owner(), B, UnreadState::Fresh)
                .unwrap()
                .count,
            0
        );
        assert_eq!(
            r.apply_unread(&s, &page(10, 20, vec![]), true),
            Progress::Stale
        );
        assert!(!r.mark_viewed(owner(), s.slot, A, s.generation, &[id(&answer(0, 0))]));
        r.session_started(&start(A), Some("resume"), None, None);
        assert_ne!(stamp(&r).slot, s.slot);
        assert_eq!(stamp(&r).generation, s.generation);
        assert_eq!(stamp(&r).next, s.next);
        assert_eq!(topic(&r).count, 1);
        assert!(r.valid_readers());
        let mut moved = start(A);
        moved.host = "other".into();
        r.session_started(&moved, Some("resume"), None, None);
        assert_ne!(stamp(&r).generation, s.generation);
        assert_eq!(stamp(&r).next, None);
        assert_eq!(topic(&r).count, 0);
        assert!(r.valid_readers());
    }

    #[test]
    fn long_queue_serializes_only_remaining_ids_and_summary_stays_small() {
        let mut r = fresh();
        let empty = RegistryStore::encode(&r).len();
        for start in (0..10_000).step_by(200) {
            let items = (start..start + 200)
                .map(|offset| answer(offset, 0))
                .collect();
            apply(&mut r, &page(start, start + 200, items), false);
        }
        let full = RegistryStore::encode(&r).len();
        let summary = serde_json::to_vec(&topic(&r)).unwrap().len();
        assert_eq!(topic(&r).count, 10_000);
        assert!(summary < 256);
        let s = stamp(&r);
        let ids = (0..10_000)
            .map(|offset| AnswerId { offset, index: 0 })
            .collect::<Vec<_>>();
        assert!(r.mark_viewed(owner(), s.slot, A, s.generation, &ids));
        let read = RegistryStore::encode(&r).len();
        assert!(read <= empty + 8);
        println!(
            "10k unread: registry bytes empty={empty}, full={full}, read={read}; topic={summary}"
        );
    }

    #[test]
    fn invalid_pages_are_atomic_only_current_cursor_reset_replaces_the_file() {
        let mut r = fresh();
        let old = stamp(&r);
        let answers = page(0, 10, vec![answer(0, 0), item(1, 0, text(None))]);
        apply(&mut r, &answers, false);
        r.dirty = false;
        let before = r.clone();
        let reset = |at| ItemPage {
            reset: true,
            ..page(at, at, vec![])
        };
        let missing = ItemPage {
            missing: true,
            ..ItemPage::default()
        };
        for bad in [
            missing.clone(),
            reset(0),
            page(10, 9, vec![]),
            ItemPage {
                more: true,
                ..page(10, 10, vec![])
            },
            page(10, 20, vec![answer(9, 0)]),
            page(10, 20, vec![answer(10, 0), answer(20, 0)]),
            page(10, 20, vec![answer(10, 1), answer(10, 0)]),
            page(10, 20, vec![answer(10, 0), answer(10, 0)]),
        ] {
            assert_eq!(apply(&mut r, &bad, true), Progress::Unavailable);
        }
        assert_eq!(apply(&mut r, &page(11, 20, vec![]), true), Progress::Gap);
        assert_eq!(r.apply_unread(&old, &reset(0), false), Progress::Stale);
        assert_eq!(r, before);
        let prior = stamp(&r);
        assert_eq!(apply(&mut r, &reset(10), true), Progress::Reset);
        assert!(r.dirty);
        assert_ne!(stamp(&r).generation, old.generation);
        assert_eq!(stamp(&r).next, None);
        assert_eq!(topic(&r).count, 0);
        assert_eq!(apply(&mut r, &missing, false), Progress::Unavailable);
        assert_eq!(stamp(&r).next, None);
        assert_eq!(apply(&mut r, &ItemPage::default(), false), Progress::More);
        assert_eq!(r.apply_unread(&old, &answers, false), Progress::Stale);
        apply(&mut r, &answers, true);
        assert_eq!(r.apply_unread(&prior, &reset(10), true), Progress::Stale);
        assert!(!r.mark_viewed(owner(), old.slot, A, old.generation, &[id(&answer(0, 0))]));
        assert_eq!(topic(&r).count, 2);
    }
}
