//! Bounded answer admission and pending copies (TASK-127).
//!
//! `Pool` is the no-I/O side. A single blocking writer owns `Store`; never
//! call its disk methods on Slots or inside the multiplexed ingress loop.
//! Submit only an actor-authorized, frozen set of views. Before starting a
//! part the actor must still check the live slot, access and view generation.
//! A permit is NOT an acceptance; only `admit`'s successful result is.

mod journal;
pub mod pool;
#[cfg(test)]
mod tests;

use super::chat::Place;
use super::flood::BotKey;
use super::ingress::DEDUP_MAX;
use super::registry::SlotId;
use super::slots::MAX_QUEUED_MESSAGES;
use crate::wire::{EventId, MAX_HOOK_BODY};
use aws_lc_rs::digest::{SHA256, digest};
use journal::Journal;
use pool::{Lane, Lease, Permit, Pool};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Weak};
use tokio::time::Instant;

const MAX_RECORDS: usize = 768;
const MAX_COPIES: usize = 2048;
const MAX_TARGETS: usize = 32;
const HEADER: usize = 16 << 10;
// Account for the complete replacement alongside its predecessor, as well
// as the small, bodyless dedup receipts. No second 64 MiB snapshot.
const JOURNAL_BYTES: usize = 64 << 20;
const RECORD_LIMIT: usize = JOURNAL_BYTES - (MAX_HOOK_BODY + HEADER) - (DEDUP_MAX + 1) * 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Invalid,
    Stale,
    Full,
    Storage,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Ack {
    Stored,
    Duplicate,
}

#[derive(Clone, Copy, Default)]
pub enum Retention {
    /// Unclassified input, including arbitrary tool output, stays in RAM.
    #[default]
    Memory,
    /// Only for text positively cleared by the producer as non-sensitive.
    /// The local veto below is defense in depth, NOT a secret classifier.
    Reviewed,
}

impl Retention {
    fn allows(self, text: &str) -> bool {
        matches!(self, Self::Reviewed)
            && text.split_whitespace().all(|word| {
                // A long visible ASCII run could itself be an opaque credential.
                if word.len() > 64
                    || word.as_bytes().windows(16).any(|s| s.is_ascii())
                    || !word
                        .chars()
                        .all(|c| c.is_alphabetic() || matches!(c, ',' | '!' | '?' | '-' | '—'))
                {
                    return false;
                }
                let lower = word.to_lowercase();
                ![
                    "secret",
                    "token",
                    "password",
                    "bearer",
                    "key",
                    "authorization",
                    "private",
                    "пароль",
                    "токен",
                    "ключ",
                ]
                .iter()
                .any(|marker| lower.contains(marker))
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Key {
    reply: bool,
    id: [u8; 16],
}

impl Key {
    pub fn stop(id: &EventId) -> Self {
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&digest(&SHA256, id.as_str().as_bytes()).as_ref()[..16]);
        Self {
            reply: false,
            id: bytes,
        }
    }

    /// Mint once per accepted local proposal, not from a connection number
    /// (which can repeat on reboot) or by hashing a possibly repeated text.
    pub fn reply() -> Self {
        Self {
            reply: true,
            ..Self::stop(&EventId::new())
        }
    }

    pub fn is_reply(self) -> bool {
        self.reply
    }

    fn max_bytes(self) -> usize {
        if self.reply {
            crate::channel::MAX_REPLY
        } else {
            MAX_HOOK_BODY
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub slot: SlotId,
    session: [u8; 32],
    pub run: u64,
    pub conn: Option<u64>,
}

impl Binding {
    pub fn new(slot: SlotId, session: &str, run: u64, conn: Option<u64>) -> Self {
        let mut hash = [0; 32];
        hash.copy_from_slice(digest(&SHA256, session.as_bytes()).as_ref());
        Self {
            slot,
            session: hash,
            run,
            conn,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub place: Place,
    pub generation: u64,
    pub parts: u8,
    pub rich: bool,
    /// Local to `place`. No quoted text or keyboard is journalled.
    pub reply_to: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum State {
    Ready,
    InFlight,
    Confirmed,
    Cancelled,
    Unknown,
    /// A restart lost volatile text; do not reconstruct it from a new turn.
    Missing,
}

/// Parts are strictly sequential within a view. `confirmed` is an immutable
/// prefix, `state` describes the next part; later ones cannot overtake it.
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CopyState {
    pub target: Target,
    pub confirmed: u8,
    pub state: State,
    attempt: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pending {
    pub key: Key,
    pub binding: Binding,
    pub copies: Box<[CopyState]>,
    durable: bool,
}

impl Pending {
    fn valid(&self) -> bool {
        self.key.reply == self.binding.conn.is_some()
            && (1..=MAX_TARGETS).contains(&self.copies.len())
            && self.copies.iter().enumerate().all(|(i, c)| {
                let target = c.target;
                target.parts > 0
                    && target.place.thread.is_some_and(|id| id > 0)
                    && target.reply_to.is_none_or(|id| id > 0)
                    && !self.copies[..i]
                        .iter()
                        .any(|other| other.target.place == target.place)
                    && if c.state == State::Confirmed {
                        c.confirmed == target.parts
                    } else {
                        c.confirmed < target.parts && (c.state != State::Missing || !self.durable)
                    }
            })
    }

    fn done(&self) -> bool {
        self.copies
            .iter()
            .all(|c| matches!(c.state, State::Confirmed | State::Cancelled))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Part {
    pub key: Key,
    pub target: Target,
    pub index: u8,
    attempt: u64,
}

#[derive(Clone, Copy)]
pub enum Outcome {
    Confirmed,
    /// Positive evidence that Telegram did not accept the part.
    NotSent,
    Unknown,
}

struct Body {
    text: String,
    _lease: Lease,
}

/// A single hand-off to the existing turn pipeline, not a second sender.
/// Until independent dispatch each view gets one logical bundle (possibly
/// several Telegram operations). A crash cannot safely replay any of them.
pub struct StopBundle {
    pub parts: Vec<Part>,
    body: Arc<Body>,
}

impl StopBundle {
    pub fn text(&self) -> &str {
        &self.body.text
    }
}

pub struct Dispatch {
    pub part: Part,
    body: Arc<Body>,
    _dispatch: Lease,
}

impl Dispatch {
    pub fn text(&self) -> &str {
        &self.body.text
    }
}

struct Entry {
    seq: u64,
    pending: Pending,
    bytes: usize,
    checksum: [u8; 32],
    memory: Option<Arc<Body>>,
    // While any dispatch is alive, mirrors and retries share its backing.
    cached: Weak<Body>,
}

pub struct Store {
    pool: Pool,
    journal: Journal,
    next: u64,
    entries: Vec<Entry>,
    completed: VecDeque<(u64, Key)>,
    used: usize,
    limit: usize,
}

impl Store {
    pub fn open(state_dir: &Path, bot: BotKey) -> Result<Self, Error> {
        let journal = Journal::open(state_dir, bot)?;
        let mut store = Self {
            pool: Pool::default(),
            journal,
            next: 1,
            entries: Vec::with_capacity(MAX_RECORDS),
            completed: VecDeque::with_capacity(DEDUP_MAX + 1),
            used: 0,
            limit: RECORD_LIMIT,
        };
        for seq in store.journal.sequences()? {
            let (record, text, checksum) = store.journal.read(seq)?;
            if store.contains(record.key) {
                return Err(Error::Storage);
            }
            store.next = seq.checked_add(1).ok_or(Error::Storage)?;
            let Some(mut pending) = record.pending else {
                if !text.is_empty() || store.completed.len() > DEDUP_MAX {
                    return Err(Error::Storage);
                }
                store.completed.push_back((seq, record.key));
                continue;
            };
            if pending.key != record.key
                || !pending.valid()
                || pending.done()
                || pending.durable == text.is_empty()
                || text.len() > pending.key.max_bytes()
                || !store.fits(pending.copies.len(), text.len())
            {
                return Err(Error::Storage);
            }
            for copy in &mut pending.copies {
                match copy.state {
                    State::InFlight => copy.state = State::Unknown,
                    State::Ready if !pending.durable => copy.state = State::Missing,
                    _ => {}
                }
            }
            store.used += HEADER + text.len();
            store.entries.push(Entry {
                seq,
                pending,
                bytes: text.len(),
                checksum,
                memory: None,
                cached: Weak::new(),
            });
        }
        store.prune()?;
        Ok(store)
    }

    pub fn pool(&self) -> Pool {
        self.pool.clone()
    }

    pub fn pending(&self) -> impl Iterator<Item = &Pending> {
        self.entries.iter().map(|e| &e.pending)
    }

    pub fn contains(&self, key: Key) -> bool {
        self.completed.iter().any(|(_, k)| *k == key) || self.pending().any(|p| p.key == key)
    }

    fn fits(&self, copies: usize, bytes: usize) -> bool {
        self.entries.len() < MAX_RECORDS
            && self.used + HEADER + bytes <= self.limit
            && self.pending().map(|p| p.copies.len()).sum::<usize>() + copies <= MAX_COPIES
    }

    pub fn admit(
        &mut self,
        mut permit: Permit,
        binding: Binding,
        text: String,
        retention: Retention,
        targets: &[Target],
    ) -> Result<Ack, Error> {
        let result = self.insert(&mut permit, binding, text, retention, targets, false);
        permit.result = result;
        result
    }

    /// Neither hook nor agent supplies clearance to write arbitrary assistant text.
    /// Reserve RAM and commit the dedup key and in-flight markers in the SAME
    /// write: there is no fallible second start between acceptance and handoff.
    pub fn admit_handoff(
        &mut self,
        mut permit: Permit,
        binding: Binding,
        text: String,
        targets: &[Target],
    ) -> Result<Option<StopBundle>, Error> {
        if permit.key.is_reply() != binding.conn.is_some() || targets.iter().any(|t| t.parts != 1) {
            return Err(Error::Invalid);
        }
        let result = self.insert(&mut permit, binding, text, Retention::Memory, targets, true);
        permit.result = result;
        if result? == Ack::Duplicate {
            return Ok(None);
        }
        let entry = self.entries.last().expect("inserted answer");
        Ok(Some(StopBundle {
            body: entry.memory.clone().expect("RAM-only answer"),
            parts: entry
                .pending
                .copies
                .iter()
                .map(|copy| Part {
                    key: permit.key,
                    target: copy.target,
                    index: 0,
                    attempt: copy.attempt,
                })
                .collect(),
        }))
    }

    fn insert(
        &mut self,
        permit: &mut Permit,
        binding: Binding,
        text: String,
        retention: Retention,
        targets: &[Target],
        handoff: bool,
    ) -> Result<Ack, Error> {
        permit.check(&self.pool, binding, text.capacity())?;
        if text.trim().is_empty() {
            return Err(Error::Invalid);
        }
        let key = permit.key;
        if let Some(known) = self.pending().find(|p| p.key == key) {
            return if known.binding == binding {
                Ok(Ack::Duplicate)
            } else {
                Err(Error::Stale)
            };
        }
        if self.completed.iter().any(|(_, k)| *k == key) {
            return Ok(Ack::Duplicate);
        }
        if targets.len() > MAX_TARGETS {
            return Err(Error::Full);
        }
        let pending = Pending {
            key,
            binding,
            durable: retention.allows(&text),
            copies: targets
                .iter()
                .map(|&target| CopyState {
                    target,
                    confirmed: 0,
                    state: if handoff {
                        State::InFlight
                    } else {
                        State::Ready
                    },
                    attempt: u64::from(handoff),
                })
                .collect(),
        };
        if !pending.valid() {
            return Err(Error::Invalid);
        }
        if !pending.durable {
            permit
                .lease
                .as_mut()
                .expect("one-shot reservation")
                .retain_memory()?;
        }
        let body = if pending.durable { text.as_str() } else { "" };
        let bytes = body.len();
        if !self.fits(targets.len(), bytes) {
            return Err(Error::Full);
        }
        let seq = self.next;
        let next = seq.checked_add(1).ok_or(Error::Full)?;
        let checksum = self.journal.write(seq, key, Some(&pending), body)?;
        let memory = (!pending.durable).then(|| {
            Arc::new(Body {
                text,
                _lease: permit.lease.take().expect("one-shot reservation"),
            })
        });
        self.entries.push(Entry {
            seq,
            pending,
            bytes,
            checksum,
            memory,
            cached: Weak::new(),
        });
        self.next = next;
        self.used += HEADER + bytes;
        Ok(Ack::Stored)
    }

    fn locate(&self, key: Key, target: Target) -> Result<(usize, usize), Error> {
        let i = self
            .entries
            .iter()
            .position(|e| e.pending.key == key)
            .ok_or(Error::Stale)?;
        let j = self.entries[i]
            .pending
            .copies
            .iter()
            .position(|c| c.target == target)
            .ok_or(Error::Stale)?;
        Ok((i, j))
    }

    fn read_body(&self, i: usize) -> Result<String, Error> {
        let entry = &self.entries[i];
        let (_, text, checksum) = self.journal.read(entry.seq)?;
        if checksum != entry.checksum {
            return Err(Error::Storage);
        }
        Ok(text)
    }

    /// The in-flight marker must be durable *before* handing out the text.
    pub fn start(&mut self, key: Key, target: Target) -> Result<Dispatch, Error> {
        let (i, j) = self.locate(key, target)?;
        let entry = &self.entries[i];
        let mut pending = entry.pending.clone();
        let copy = &mut pending.copies[j];
        if copy.state != State::Ready {
            return Err(Error::Stale);
        }
        copy.attempt = copy.attempt.checked_add(1).ok_or(Error::Full)?;
        copy.state = State::InFlight;
        let part = Part {
            key,
            target,
            index: copy.confirmed,
            attempt: copy.attempt,
        };
        let lane = Lane::Delivery(target.place.chat);
        let dispatch = self.pool.charge(lane, 0)?;
        let body = if let Some(shared) = entry.memory.clone().or_else(|| entry.cached.upgrade()) {
            // Even a cache hit must not overwrite missing or damaged state.
            drop(self.read_body(i)?);
            shared
        } else {
            let lease = self.pool.charge(lane, entry.bytes)?;
            Arc::new(Body {
                text: self.read_body(i)?,
                _lease: lease,
            })
        };
        self.replace(
            i,
            pending,
            if entry.memory.is_some() {
                ""
            } else {
                &body.text
            },
        )?;
        self.entries[i].cached = Arc::downgrade(&body);
        Ok(Dispatch {
            part,
            body,
            _dispatch: dispatch,
        })
    }

    pub fn finish(&mut self, part: Part, outcome: Outcome) -> Result<(), Error> {
        let (i, j) = self.locate(part.key, part.target)?;
        let mut pending = self.entries[i].pending.clone();
        let copy = &mut pending.copies[j];
        if copy.state != State::InFlight
            || copy.confirmed != part.index
            || copy.attempt != part.attempt
        {
            return Err(Error::Stale);
        }
        copy.state = match outcome {
            Outcome::Confirmed => {
                copy.confirmed += 1;
                if copy.confirmed == copy.target.parts {
                    State::Confirmed
                } else {
                    State::Ready
                }
            }
            Outcome::NotSent => State::Ready,
            Outcome::Unknown => State::Unknown,
        };
        self.replace(i, pending, &self.read_body(i)?)
    }

    /// For an explicitly revoked view only. Never resolve an ambiguous send.
    pub fn cancel(&mut self, key: Key, target: Target) -> Result<(), Error> {
        let (i, j) = self.locate(key, target)?;
        let mut pending = self.entries[i].pending.clone();
        if pending.copies[j].state != State::Ready {
            return Err(Error::Stale);
        }
        pending.copies[j].state = State::Cancelled;
        self.replace(i, pending, &self.read_body(i)?)
    }

    fn replace(&mut self, i: usize, pending: Pending, text: &str) -> Result<(), Error> {
        let seq = self.entries[i].seq;
        if pending.done() {
            self.journal.write(seq, pending.key, None, "")?;
            self.used -= HEADER + self.entries.remove(i).bytes;
            self.completed.push_back((seq, pending.key));
            self.prune()?;
        } else {
            let checksum = self.journal.write(seq, pending.key, Some(&pending), text)?;
            self.entries[i].pending = pending;
            self.entries[i].checksum = checksum;
        }
        Ok(())
    }

    fn prune(&mut self) -> Result<(), Error> {
        if self.completed.len() > DEDUP_MAX {
            let (seq, _) = self.completed[0];
            self.journal.remove(seq)?;
            self.completed.pop_front();
        }
        Ok(())
    }
}
