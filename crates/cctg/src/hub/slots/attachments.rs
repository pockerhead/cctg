//! Private downloadable attachments of an agent's `send_file` (TASK-128).
//!
//! A file is stored only while a frontend can prove it belongs to the
//! source's owner, the slot's continuous root binding still holds and the
//! source record is active. Lists are full replacements of one selected
//! session; blocks are read on demand with a global read permit, never by
//! any client-supplied path.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;
use cctg_front::proto::{
    AttachmentEntry, AttachmentFailure, AttachmentKind, HubFrontMsg, TelegramFileState,
};
use tokio::sync::OwnedSemaphorePermit;

pub(super) mod store;

use super::super::devices::{SourceProof, Who};
use super::*;
pub use store::{AttachmentStore, Prepared};

pub type AttachmentsFeed = watch::Receiver<Arc<HubFrontMsg>>;

/// Requests from frontend links through the slots actor.
pub enum AttachmentAsk {
    Subscribe {
        conn: u64,
        who: Who,
        req: u64,
        session: String,
        reply: oneshot::Sender<Option<AttachmentsFeed>>,
    },
    Unwatch {
        conn: u64,
        req: u64,
    },
    Read {
        conn: u64,
        who: Who,
        req: u64,
        watch_req: u64,
        session: String,
        id: String,
        offset: u64,
        reply: oneshot::Sender<Result<AttachmentChunk, AttachmentFailure>>,
    },
}

/// One read block on its way to a frontend link; the read permit rides with
/// it until the frame is sent or dropped.
pub struct AttachmentChunk {
    pub offset: u64,
    pub data: Vec<u8>,
    pub permit: OwnedSemaphorePermit,
}

/// A blocking read result, with `Debug` that prints only its shape.
pub struct ReadDone(pub Result<Option<Vec<u8>>, ()>);

impl std::fmt::Debug for ReadDone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Ok(Some(bytes)) => write!(f, "ReadDone(Ok({} bytes))", bytes.len()),
            Ok(None) => f.write_str("ReadDone(Ok(None))"),
            Err(()) => f.write_str("ReadDone(Err)"),
        }
    }
}

/// The proven attachment grant captured at an offer (TASK-128).
#[derive(Clone)]
pub(super) struct Grant {
    pub conn: u64,
    pub slot: SlotId,
    pub session: String,
    pub binding: u64,
    pub proof: SourceProof,
    /// The allowlist generation at the offer, for proofs that rest on the
    /// sole-user premise: any change invalidates them for good.
    pub allowlist_generation: Option<u64>,
    pub transfer_id: u64,
}

/// Sanitized metadata of one offered part.
#[derive(Clone)]
pub(super) struct PartPlan {
    pub index: usize,
    pub group: Option<u32>,
    pub name: String,
    pub caption: Option<String>,
    pub size: u64,
    pub kind: String,
}

/// Storage side of one accepted upload held between offer and assembly.
pub(super) struct AttachmentUpload {
    pub grant: Grant,
    pub prepared: Prepared,
    pub write_permit: Option<OwnedSemaphorePermit>,
    pub budget_permit: Option<OwnedSemaphorePermit>,
    pub parts: Vec<PartPlan>,
}

struct PartRecord {
    wire_id: String,
    index: usize,
    group: Option<u32>,
    name: String,
    caption: Option<String>,
    size: u64,
    kind: String,
    sha256: Option<String>,
}

struct AttachmentRecord {
    grant: Grant,
    parts: Vec<PartRecord>,
    store_group: Option<u64>,
    ready: bool,
    fence: Arc<AtomicBool>,
    expires_at: Option<Instant>,
    receipt: Option<u64>,
    telegram: Vec<FilePartReceipt>,
}

struct Subscription {
    who: Who,
    req: u64,
    session: String,
    tx: watch::Sender<Arc<HubFrontMsg>>,
    revision: u64,
    last: Vec<AttachmentEntry>,
}

struct PendingWrite {
    record: u64,
}

struct PendingRead {
    conn: u64,
    who: Who,
    watch_req: u64,
    session: String,
    record: u64,
    part: usize,
    offset: u64,
    permit: Option<OwnedSemaphorePermit>,
    reply: Option<oneshot::Sender<Result<AttachmentChunk, AttachmentFailure>>>,
}

#[derive(Default)]
pub(super) struct Attachments {
    pub store: Option<AttachmentStore>,
    next_record: u64,
    next_token: u64,
    records: HashMap<u64, AttachmentRecord>,
    by_wire: HashMap<String, (u64, usize)>,
    subs: HashMap<u64, Subscription>,
    writes: HashMap<u64, PendingWrite>,
    reads: HashMap<u64, PendingRead>,
    dirty: bool,
}

impl Attachments {
    /// Records need pruning on a rights change even with no subscriber.
    pub(super) fn active(&self) -> bool {
        self.store.is_some()
            && (!self.records.is_empty() || !self.writes.is_empty() || !self.reads.is_empty())
    }

    pub(super) fn has_service(&self) -> bool {
        self.store.is_some()
    }

    #[cfg(test)]
    pub(super) fn record_count(&self) -> usize {
        self.records.len()
    }

    #[cfg(test)]
    pub(super) fn first_expiry(&self) -> Option<Instant> {
        self.records.values().find_map(|record| record.expires_at)
    }

    fn token(&mut self) -> u64 {
        self.next_token += 1;
        self.next_token
    }

    fn new_wire_id(&mut self) -> String {
        loop {
            let id = format!(
                "{:016x}{:016x}",
                crate::wire::random_u64(),
                crate::wire::random_u64()
            );
            if !self.by_wire.contains_key(&id) {
                return id;
            }
        }
    }

    fn forget_record(&mut self, id: u64) {
        if let Some(record) = self.records.remove(&id) {
            for part in &record.parts {
                self.by_wire.remove(&part.wire_id);
            }
        }
    }

    /// Removes records whose groups were evicted by the store; returns
    /// their file-receipt id and part count so storage becomes unavailable.
    pub(super) fn forget_groups(&mut self, groups: &[u64]) -> Vec<(u64, usize)> {
        if groups.is_empty() {
            return Vec::new();
        }
        let gone: Vec<u64> = self
            .records
            .iter()
            .filter(|(_, record)| {
                record
                    .store_group
                    .is_some_and(|group| groups.contains(&group))
            })
            .map(|(&id, _)| id)
            .collect();
        let mut receipts = Vec::new();
        for id in gone {
            if let Some(record) = self.records.remove(&id) {
                for part in &record.parts {
                    self.by_wire.remove(&part.wire_id);
                }
                if let Some(receipt) = record.receipt {
                    receipts.push((receipt, record.parts.len()));
                }
            }
            self.dirty = true;
        }
        receipts
    }
}

impl Slots {
    /// Initializes the attachment store and ask channel before the actor
    /// runs (TASK-128). `None` when the private state directory cannot be
    /// created: only the attachment feature is disabled.
    pub fn attachment_asks(
        &mut self,
        state_dir: std::path::PathBuf,
    ) -> Option<mpsc::Sender<AttachmentAsk>> {
        match AttachmentStore::new(&state_dir) {
            Ok(store) => {
                self.attachments.store = Some(store);
                let (asks, asks_rx) = mpsc::channel(super::super::front::MAX_FRONT_LINKS);
                self.attachment_asks = Some(asks_rx);
                Some(asks)
            }
            Err(_) => {
                warn!("attachment storage is off: private state directory is not usable");
                None
            }
        }
    }

    fn sole_owner(&self) -> Option<PrivateChat> {
        (self.options.allowlist.owners_len() == 1 && self.options.allowlist.members_len() == 0)
            .then(|| self.options.allowlist.first().map(PrivateChat::of_user))
            .flatten()
    }

    /// Captures the proven source of an offer; `None` when no frontend may
    /// ever be shown its files (Telegram alone continues).
    pub(super) fn attachment_grant(
        &self,
        conn: u64,
        frame_session: &str,
        transfer_id: u64,
    ) -> Option<Grant> {
        self.attachments.store.as_ref()?;
        let (session, slot) = self.live_reply_slot(conn, frame_session)?;
        if session != frame_session {
            return None;
        }
        let entry = self.registry.sessions.get(&session)?;
        if entry.kind != SessionKind::TopLevel {
            return None;
        }
        let bound = self.conns.get(&conn)?;
        let slot_entry = self.registry.slot(slot)?;
        if slot_entry.archived || slot_entry.current_session.as_deref() != Some(&session) {
            return None;
        }
        let devices = self.options.devices.as_ref()?;
        let sole_owner = self.sole_owner();
        let proof = devices.source_proof(bound.enrolled.as_deref(), sole_owner)?;
        if !no_conflicting_private_view(slot_entry, proof.owner) {
            return None;
        }
        let allowlist_generation = proof
            .sole_premise
            .then(|| self.options.allowlist.generation());
        Some(Grant {
            conn,
            slot,
            session,
            binding: slot_entry.root_epoch,
            proof,
            allowlist_generation,
            transfer_id,
        })
    }

    /// The continuous-root and source check, without a live connection
    /// (TASK-128): an ended session's file stays available while that same
    /// session is still the slot's root, the binding is continuous and the
    /// source record is active with the same owner.
    pub(super) fn attachment_owned(&self, grant: &Grant) -> bool {
        let Some(slot) = self.registry.slot(grant.slot) else {
            return false;
        };
        if slot.archived
            || slot.current_session.as_deref() != Some(&grant.session)
            || slot.root_epoch != grant.binding
            || !no_conflicting_private_view(slot, grant.proof.owner)
        {
            return false;
        }
        let Some(entry) = self.registry.sessions.get(&grant.session) else {
            return false;
        };
        if entry.kind != SessionKind::TopLevel || entry.slot != Some(grant.slot) {
            return false;
        }
        let Some(devices) = self.options.devices.as_ref() else {
            return false;
        };
        if grant
            .allowlist_generation
            .is_some_and(|generation| generation != self.options.allowlist.generation())
        {
            return false;
        }
        devices.source_active(&grant.proof, self.sole_owner())
    }

    /// Whether an active conn/session still matches the grant before a
    /// chunk is accepted.
    pub(super) fn attachment_grant_valid(
        &self,
        grant: &Grant,
        conn: u64,
        frame_session: &str,
    ) -> bool {
        if grant.conn != conn || grant.session != frame_session {
            return false;
        }
        if self.live_reply_slot(conn, frame_session) != Some((grant.session.clone(), grant.slot)) {
            return false;
        }
        self.attachment_owned(grant)
    }

    /// Whether `who` may see or read `record` right now.
    fn attachment_allowed(&self, record: &AttachmentRecord, who: &Who) -> bool {
        let Who::Frontend { owner, .. } = who else {
            return false;
        };
        if !self.options.allowlist.is_owner(owner.expose()) {
            return false;
        }
        let Some(devices) = self.options.devices.as_ref() else {
            return false;
        };
        if !devices.is_active(who) {
            return false;
        }
        if record.grant.proof.owner != *owner {
            return false;
        }
        self.attachment_owned(&record.grant)
    }

    /// Starts a storage write on a blocking thread; returns the attachment
    /// record id. `inner` is the one shared backing; the write permit and
    /// ingress budget ride in the closure.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_attachment_write(
        &mut self,
        upload: AttachmentUpload,
        parts: Vec<PartPlan>,
        inner: Bytes,
        receipt: Option<u64>,
        telegram: Vec<FilePartReceipt>,
        _now: Instant,
    ) -> Option<u64> {
        self.attachments.store.as_ref()?;
        let AttachmentUpload {
            grant,
            prepared,
            write_permit,
            budget_permit,
            ..
        } = upload;
        let group_id = prepared.group();
        self.attachments.next_record += 1;
        let id = self.attachments.next_record;
        let mut records = Vec::with_capacity(parts.len());
        for plan in parts {
            let wire_id = self.attachments.new_wire_id();
            records.push(PartRecord {
                wire_id,
                index: plan.index,
                group: plan.group,
                name: plan.name,
                caption: plan.caption,
                size: plan.size,
                kind: plan.kind,
                sha256: None,
            });
        }
        for (slot, part) in records.iter().enumerate() {
            self.attachments
                .by_wire
                .insert(part.wire_id.clone(), (id, slot));
        }
        let fence = Arc::new(AtomicBool::new(false));
        self.attachments.records.insert(
            id,
            AttachmentRecord {
                grant,
                parts: records,
                store_group: Some(group_id),
                ready: false,
                fence: fence.clone(),
                expires_at: None,
                receipt,
                telegram,
            },
        );
        let token = self.attachments.token();
        self.attachments
            .writes
            .insert(token, PendingWrite { record: id });
        let done = self.done_tx.clone();
        tokio::task::spawn_blocking(move || {
            let result = AttachmentStore::write_blocking(prepared, inner, fence);
            drop(write_permit);
            drop(budget_permit);
            let _ = done.send(Done::AttachmentWritten { token, result });
        });
        Some(id)
    }

    /// Handles the blocking write result; returns the reply to send when
    /// the storage state changed a closed receipt.
    pub(super) fn on_attachment_written(
        &mut self,
        token: u64,
        result: Option<Arc<store::StoredGroup>>,
    ) -> Option<file_receipts::Reply> {
        let Some(pending) = self.attachments.writes.remove(&token) else {
            // Late result of a forgotten write: never publish it.
            if let Some(group) = result
                && let Some(store) = &self.attachments.store
            {
                store.discard(group.group(), Instant::now());
            }
            return None;
        };
        let id = pending.record;
        let now = Instant::now();
        let Some(record) = self.attachments.records.get(&id) else {
            if let Some(group) = result
                && let Some(store) = &self.attachments.store
            {
                store.discard(group.group(), now);
            }
            return None;
        };
        let fence = record.fence.clone();
        let owned = self.attachments.records.get(&id).is_some_and(|record| {
            !fence.load(Ordering::Acquire) && self.attachment_owned(&record.grant)
        });
        let receipt = record.receipt;
        let count = record.parts.len();
        match (owned, result) {
            (true, Some(group)) => {
                if let Some(record) = self.attachments.records.get_mut(&id) {
                    for part in &mut record.parts {
                        if let Some(info) = group.part(part.index) {
                            part.sha256 = Some(info.sha256.clone());
                        }
                    }
                    record.ready = true;
                    record.expires_at = Some(group.expires_at());
                }
                self.attachments.dirty = true;
                let states = vec![FileStorageState::Available; count];
                let reply = receipt.and_then(|r| self.file_receipts.set_storage(r, states, now));
                self.send_file_replies(reply);
            }
            (_, other) => {
                if let Some(group) = other
                    && let Some(store) = &self.attachments.store
                {
                    store.discard(group.group(), now);
                }
                // Storage is unavailable: forget the record (no list entry).
                self.attachments.forget_record(id);
                self.attachments.dirty = true;
                let states = vec![FileStorageState::Unavailable; count];
                let reply = receipt.and_then(|r| self.file_receipts.set_storage(r, states, now));
                self.send_file_replies(reply);
            }
        }
        None
    }

    /// Invalidates records whose root binding or source ended; drops their
    /// files and lists. Also expires TTL-ended files.
    pub(super) fn prune_attachments(&mut self, now: Instant) {
        if let Some(store) = &self.attachments.store {
            let expired = store.tick(now);
            if !expired.is_empty() {
                let infos: Vec<(u64, Option<u64>, usize)> = self
                    .attachments
                    .records
                    .iter()
                    .filter(|(_, record)| {
                        record
                            .store_group
                            .is_some_and(|group| expired.contains(&group))
                    })
                    .map(|(&id, record)| (id, record.receipt, record.parts.len()))
                    .collect();
                for (id, receipt, count) in infos {
                    self.attachments.forget_record(id);
                    self.attachments.dirty = true;
                    if let Some(r) = receipt {
                        let states = vec![FileStorageState::Unavailable; count];
                        let reply = self.file_receipts.set_storage(r, states, now);
                        self.send_file_replies(reply);
                    }
                }
            }
        }
        let invalid: Vec<u64> = self
            .attachments
            .records
            .iter()
            .filter(|(_, record)| {
                record.expires_at.is_some_and(|at| at <= now)
                    || !self.attachment_owned(&record.grant)
            })
            .map(|(&id, _)| id)
            .collect();
        for id in invalid {
            let info = self.attachments.records.get(&id).map(|record| {
                record.fence.store(true, Ordering::Release);
                (
                    record.store_group,
                    record.receipt,
                    record.grant.conn,
                    record.grant.transfer_id,
                    record.parts.len(),
                )
            });
            if let Some((group, receipt, conn, transfer_id, count)) = info {
                if let (Some(group), Some(store)) = (group, self.attachments.store.as_ref()) {
                    store.discard(group, now);
                }
                self.attachments.forget_record(id);
                self.attachments.dirty = true;
                if let Some(r) = receipt {
                    let states = vec![FileStorageState::Unavailable; count];
                    let reply = self.file_receipts.set_storage(r, states, now);
                    self.send_file_replies(reply);
                } else {
                    let _ = (conn, transfer_id);
                }
            }
        }
    }

    fn attachment_entries(&self, who: &Who, session: &str, now: Instant) -> Vec<AttachmentEntry> {
        let mut entries = Vec::new();
        let Some(current) = self.current_slot_is_root(session) else {
            return entries;
        };
        for record in self.attachments.records.values() {
            if record.grant.session != session || record.grant.slot != current || !record.ready {
                continue;
            }
            if !self.attachment_allowed(record, who) {
                continue;
            }
            let Some(expires) = record.expires_at else {
                continue;
            };
            if expires <= now {
                continue;
            }
            let remaining_ms = expires
                .saturating_duration_since(now)
                .as_millis()
                .min(u64::MAX as u128) as u64;
            for part in &record.parts {
                let Some(sha256) = &part.sha256 else {
                    continue;
                };
                let telegram = record
                    .telegram
                    .get(part.index)
                    .map(telegram_state)
                    .unwrap_or(TelegramFileState::Unknown);
                entries.push(AttachmentEntry {
                    id: part.wire_id.clone(),
                    index: part.index as u32,
                    group: part.group,
                    name: part.name.clone(),
                    size: part.size,
                    caption: part.caption.clone(),
                    kind: if part.kind == "photo" {
                        AttachmentKind::Photo
                    } else {
                        AttachmentKind::Document
                    },
                    sha256: sha256.clone(),
                    available: true,
                    remaining_ms,
                    telegram,
                });
            }
        }
        entries.sort_by(|a, b| (a.index, a.id.as_str()).cmp(&(b.index, b.id.as_str())));
        entries
    }

    fn current_slot_is_root(&self, session: &str) -> Option<SlotId> {
        let entry = self.registry.sessions.get(session)?;
        if entry.kind != SessionKind::TopLevel {
            return None;
        }
        let slot = entry.slot?;
        let slot_entry = self.registry.slot(slot)?;
        (!slot_entry.archived && slot_entry.current_session.as_deref() == Some(session))
            .then_some(slot)
    }

    pub(super) fn on_attachment_ask(&mut self, ask: AttachmentAsk) {
        let now = Instant::now();
        self.prune_attachments(now);
        match ask {
            AttachmentAsk::Subscribe {
                conn,
                who,
                req,
                session,
                reply,
            } => {
                let Who::Frontend { owner, .. } = &who else {
                    return;
                };
                let ok = self.options.allowlist.is_owner(owner.expose())
                    && self
                        .options
                        .devices
                        .as_ref()
                        .is_some_and(|devices| devices.is_active(&who));
                if !ok || !items::plain_session_id(&session) || self.attachments.store.is_none() {
                    return;
                }
                let entries = self.attachment_entries(&who, &session, now);
                let cursor = self
                    .fleet
                    .as_ref()
                    .map(|bus| bus.cursor())
                    .unwrap_or(crate::fleet::Cursor { epoch: 0, seq: 0 });
                let revision = 1;
                let frame = HubFrontMsg::Attachments {
                    req,
                    cursor,
                    revision,
                    session: session.clone(),
                    entries: entries.clone(),
                };
                let (tx, rx) = watch::channel(Arc::new(frame));
                if reply.send(Some(rx)).is_err() {
                    return;
                }
                self.attachments.subs.insert(
                    conn,
                    Subscription {
                        who,
                        req,
                        session,
                        tx,
                        revision,
                        last: entries,
                    },
                );
            }
            AttachmentAsk::Unwatch { conn, req } => {
                if self
                    .attachments
                    .subs
                    .get(&conn)
                    .is_some_and(|sub| sub.req == req)
                {
                    self.attachments.subs.remove(&conn);
                }
            }
            AttachmentAsk::Read {
                conn,
                who,
                req,
                watch_req,
                session,
                id,
                offset,
                reply,
            } => {
                self.start_attachment_read(
                    conn, who, req, watch_req, session, id, offset, reply, now,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start_attachment_read(
        &mut self,
        conn: u64,
        who: Who,
        _req: u64,
        watch_req: u64,
        session: String,
        id: String,
        offset: u64,
        reply: oneshot::Sender<Result<AttachmentChunk, AttachmentFailure>>,
        now: Instant,
    ) {
        let mut reply = Some(reply);
        macro_rules! fail {
            ($why:expr) => {{
                if let Some(tx) = reply.take() {
                    let _ = tx.send(Err($why));
                }
                return;
            }};
        }
        let Some(sub) = self.attachments.subs.get(&conn) else {
            fail!(AttachmentFailure::Unavailable);
        };
        if sub.req != watch_req || sub.session != session {
            fail!(AttachmentFailure::Unavailable);
        }
        let Some(&(record_id, part_slot)) = self.attachments.by_wire.get(&id) else {
            fail!(AttachmentFailure::Unavailable);
        };
        let Some(record) = self.attachments.records.get(&record_id) else {
            fail!(AttachmentFailure::Unavailable);
        };
        if record.grant.session != session || !self.attachment_allowed(record, &who) {
            fail!(AttachmentFailure::Unavailable);
        }
        let Some(part) = record.parts.get(part_slot) else {
            fail!(AttachmentFailure::Unavailable);
        };
        if offset >= part.size {
            fail!(AttachmentFailure::Invalid);
        }
        if !record.ready || record.fence.load(Ordering::Acquire) {
            fail!(AttachmentFailure::Unavailable);
        }
        let Some(group_id) = record.store_group else {
            fail!(AttachmentFailure::Unavailable);
        };
        let Some(store) = self.attachments.store.clone() else {
            fail!(AttachmentFailure::Unavailable);
        };
        let Some(group) = store.open(group_id, now) else {
            self.attachments.forget_record(record_id);
            self.attachments.dirty = true;
            fail!(AttachmentFailure::Unavailable);
        };
        let Ok(permit) = store.reads.clone().try_acquire_owned() else {
            fail!(AttachmentFailure::Busy);
        };
        let fence = record.fence.clone();
        let part_index = part.index;
        let token = self.attachments.token();
        let done = self.done_tx.clone();
        self.attachments.reads.insert(
            token,
            PendingRead {
                conn,
                who,
                watch_req,
                session,
                record: record_id,
                part: part_slot,
                offset,
                permit: Some(permit),
                reply,
            },
        );
        tokio::task::spawn_blocking(move || {
            let result = if fence.load(Ordering::Acquire) {
                Err(())
            } else {
                group.read_at(part_index, offset, store::READ_BLOCK)
            };
            let _ = done.send(Done::AttachmentRead {
                token,
                result: ReadDone(result),
            });
        });
    }

    pub(super) fn on_attachment_read_done(&mut self, token: u64, result: ReadDone) {
        let Some(mut pending) = self.attachments.reads.remove(&token) else {
            return;
        };
        let now = Instant::now();
        macro_rules! invalid {
            ($why:expr) => {{
                if let Some(tx) = pending.reply.take() {
                    let _ = tx.send(Err($why));
                }
                return;
            }};
        }
        // The subscription may have been replaced, unwatched or revoked
        // while the disk read ran.
        let Some(sub) = self.attachments.subs.get(&pending.conn) else {
            invalid!(AttachmentFailure::Unavailable);
        };
        if sub.req != pending.watch_req || sub.session != pending.session {
            invalid!(AttachmentFailure::Unavailable);
        }
        let Some(record) = self.attachments.records.get(&pending.record) else {
            invalid!(AttachmentFailure::Unavailable);
        };
        if record.grant.session != pending.session
            || record.fence.load(Ordering::Acquire)
            || !self.attachment_allowed(record, &pending.who)
        {
            invalid!(AttachmentFailure::Unavailable);
        }
        let Some(part) = record.parts.get(pending.part) else {
            invalid!(AttachmentFailure::Unavailable);
        };
        let Some(store) = &self.attachments.store else {
            invalid!(AttachmentFailure::Unavailable);
        };
        let still = record
            .store_group
            .and_then(|group| store.open(group, now))
            .is_some();
        if !still {
            self.attachments.forget_record(pending.record);
            self.attachments.dirty = true;
            invalid!(AttachmentFailure::Unavailable);
        }
        let data = match result.0 {
            Ok(Some(bytes)) if !bytes.is_empty() => bytes,
            Ok(None) => invalid!(AttachmentFailure::Invalid),
            Ok(Some(_)) | Err(()) => invalid!(AttachmentFailure::Unavailable),
        };
        if pending.offset.saturating_add(data.len() as u64) > part.size {
            invalid!(AttachmentFailure::Invalid);
        }
        let Some(permit) = pending.permit.take() else {
            invalid!(AttachmentFailure::Busy);
        };
        if let Some(tx) = pending.reply.take() {
            let _ = tx.send(Ok(AttachmentChunk {
                offset: pending.offset,
                data,
                permit,
            }));
        }
    }

    /// Publishes attachment replacements to active subscriptions when
    /// something changed. Called after `publish_fleet`, so `cursor` follows
    /// the fleet batch.
    pub(super) fn publish_attachments(&mut self) {
        if !self.attachments.has_service() {
            return;
        }
        self.attachments.subs.retain(|_, sub| !sub.tx.is_closed());
        let now = Instant::now();
        self.prune_attachments(now);
        if !self.attachments.dirty || self.attachments.subs.is_empty() {
            self.attachments.dirty = false;
            return;
        }
        let cursor = self
            .fleet
            .as_ref()
            .map(|bus| bus.cursor())
            .unwrap_or(crate::fleet::Cursor { epoch: 0, seq: 0 });
        let mut sends = Vec::new();
        let ids: Vec<u64> = self.attachments.subs.keys().copied().collect();
        for conn in ids {
            let Some(sub) = self.attachments.subs.get(&conn) else {
                continue;
            };
            if sub.tx.is_closed() {
                self.attachments.subs.remove(&conn);
                continue;
            }
            let entries = self.attachment_entries(&sub.who, &sub.session, now);
            if same_entries(&sub.last, &entries) {
                continue;
            }
            sends.push((conn, entries));
        }
        for (conn, entries) in sends {
            if let Some(sub) = self.attachments.subs.get_mut(&conn) {
                sub.revision += 1;
                sub.last = entries.clone();
                let frame = HubFrontMsg::Attachments {
                    req: sub.req,
                    cursor,
                    revision: sub.revision,
                    session: sub.session.clone(),
                    entries,
                };
                sub.tx.send_replace(Arc::new(frame));
            }
        }
        self.attachments.dirty = false;
    }

    /// Updates the Telegram aggregate of an attachment record from the
    /// per-part state of a transfer (TASK-128), including a silent state
    /// update that sends no answer to a legacy agent.
    pub(super) fn observe_file_reply(
        &mut self,
        conn: u64,
        transfer_id: u64,
        state: &[FilePartReceipt],
    ) {
        let mut changed = false;
        for record in self.attachments.records.values_mut() {
            if record.grant.conn != conn || record.grant.transfer_id != transfer_id {
                continue;
            }
            if state.len() == record.telegram.len() && record.telegram != state {
                record.telegram = state.to_vec();
                changed = true;
            }
        }
        if changed {
            self.attachments.dirty = true;
        }
    }

    pub(super) fn attachments_deadline(&self, deadline: Instant) -> Instant {
        let Some(store) = &self.attachments.store else {
            return deadline;
        };
        let _ = store;
        let records = self
            .attachments
            .records
            .values()
            .filter_map(|record| record.expires_at)
            .filter(|at| *at > Instant::now());
        records.fold(deadline, Instant::min)
    }
}

fn telegram_state(part: &FilePartReceipt) -> TelegramFileState {
    if part.confirmed {
        if part.rejected || part.pending || part.unknown {
            TelegramFileState::Partial
        } else {
            TelegramFileState::Confirmed
        }
    } else if part.pending && part.unknown {
        TelegramFileState::Unknown
    } else if part.pending {
        TelegramFileState::Pending
    } else if part.unknown {
        TelegramFileState::Unknown
    } else if part.rejected {
        TelegramFileState::Rejected
    } else {
        TelegramFileState::Unknown
    }
}

fn same_entries(a: &[AttachmentEntry], b: &[AttachmentEntry]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).all(|(a, b)| {
        let mut a = a.clone();
        let mut b = b.clone();
        a.remaining_ms = 0;
        b.remaining_ms = 0;
        a == b
    })
}

/// Sanitizes an attachment filename (TASK-128): `files::clean_name`, then a
/// second pass after shortening; active/executable extensions become
/// `.bin`, `.md` stays.
pub(super) fn safe_attachment_name(raw: &str) -> String {
    let cleaned = files::clean_name(raw, "file");
    let cleaned = files::clean_name(&cleaned, "file");
    let lower = cleaned.to_ascii_lowercase();
    let ext = lower.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("");
    const ACTIVE: &[&str] = &[
        "html", "htm", "xhtml", "svg", "xml", "js", "mjs", "cjs", "exe", "com", "bat", "cmd",
        "ps1", "psm1", "sh", "bash", "zsh", "scr", "pif", "jar", "msi", "vbs", "vbe", "wsf", "wsh",
        "lnk", "url", "hta", "cpl", "dll", "apk", "app", "pkg", "dmg", "reg", "inf", "swf", "php",
        "phtml", "jsp", "asp", "aspx", "cgi", "pl", "py", "rb", "desktop",
    ];
    if ACTIVE.contains(&ext) {
        let stem = cleaned
            .rsplit_once('.')
            .map(|(stem, _)| stem)
            .unwrap_or(&cleaned);
        return format!("{stem}.bin");
    }
    cleaned
}

/// Plain caption sanitization: no control/bidi characters, bounded length,
/// path/URL/email-like tokens hidden.
pub(super) fn sanitize_caption(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_control()
                || matches!(
                    c,
                    '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
                )
            {
                ' '
            } else {
                c
            }
        })
        .collect();
    let mut out = String::new();
    for word in clean.split_whitespace() {
        if word.contains("://")
            || word.contains('/')
            || word.contains('\\')
            || (word.contains('@') && word.contains('.'))
            || word.starts_with('~')
            || (word.len() >= 2
                && word.as_bytes()[0].is_ascii_alphabetic()
                && word.as_bytes()[1] == b':'
                && (word.len() == 2 || word.as_bytes()[2] == b'\\' || word.as_bytes()[2] == b'/'))
        {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str("[скрыто]");
        } else {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(word);
        }
    }
    const LIMIT: usize = 512;
    if out.len() > LIMIT {
        let cut = out.floor_char_boundary(LIMIT - 1);
        out.truncate(cut);
        out.push('…');
    }
    out
}

/// The source key of the dedup identity: device id or shared.
pub(super) fn source_key(proof: &SourceProof) -> String {
    match &proof.enrolled {
        Some(id) => format!("d:{id}"),
        None => "shared".to_owned(),
    }
}

/// A slot with a private view of another owner is ambiguous for private
/// files: no attachment of it is stored or served (TASK-128).
pub(super) fn no_conflicting_private_view(
    slot: &crate::hub::registry::Slot,
    owner: PrivateChat,
) -> bool {
    let own = Chat::Private(owner);
    slot.views
        .iter()
        .all(|view| !view.chat.is_private() || view.chat == own)
}

/// Sanitized part plans for an offer (no photo detection yet).
pub(super) fn offer_plans(name: &str, caption: Option<&str>, parts: &[FilePart]) -> Vec<PartPlan> {
    if parts.is_empty() {
        return vec![PartPlan {
            index: 0,
            group: None,
            name: safe_attachment_name(name),
            caption: caption.map(sanitize_caption).filter(|c| !c.is_empty()),
            size: 0,
            kind: "document".to_owned(),
        }];
    }
    parts
        .iter()
        .enumerate()
        .map(|(index, part)| PartPlan {
            index,
            group: None,
            name: safe_attachment_name(&part.name),
            caption: if index == 0 {
                caption.map(sanitize_caption).filter(|c| !c.is_empty())
            } else {
                None
            },
            size: part.size,
            kind: "document".to_owned(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::registry::{Slot, View};

    fn slot_with(views: Vec<Chat>) -> Slot {
        Slot {
            host: "box".into(),
            folder_key: "w".into(),
            folder_name: "w".into(),
            ordinal: 1,
            current_session: None,
            root_epoch: 0,
            buffer: Default::default(),
            views: views.into_iter().map(View::new).collect(),
            dead_since: None,
            archived: false,
        }
    }

    #[test]
    fn a_private_view_of_another_owner_is_a_conflict() {
        let anna = PrivateChat::of_user(1);
        let boris = PrivateChat::of_user(2);
        assert!(no_conflicting_private_view(
            &slot_with(vec![Chat::GROUP]),
            anna
        ));
        assert!(no_conflicting_private_view(
            &slot_with(vec![Chat::GROUP, Chat::Private(anna)]),
            anna
        ));
        assert!(!no_conflicting_private_view(
            &slot_with(vec![Chat::GROUP, Chat::Private(boris)]),
            anna
        ));
        assert!(!no_conflicting_private_view(
            &slot_with(vec![Chat::Private(anna), Chat::Private(boris)]),
            anna
        ));
    }
}
