//! Temporary attachment storage (TASK-128): the only file I/O the hub does
//! for agent files. Anonymous temp files in a private state directory, with
//! a hard byte budget, global and per-session part limits, 15-minute TTL,
//! whole-transfer eviction and per-part SHA-256.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::Semaphore;
use tokio::time::Instant;

use super::super::{MAX_ALBUM, MAX_QUEUED_MESSAGES};

/// How long a ready attachment may be downloaded: exactly 15 minutes from
/// becoming ready, never extended by a read.
pub const TTL: Duration = Duration::from_secs(15 * 60);
/// Most attachment bytes held at once, including pending writes and files
/// still held by a reader after eviction: one maximal album series.
pub const MAX_DISK_BYTES: u64 = 500 << 20;
/// Headroom kept free on the state volume for the hub's own state.
pub const STATE_RESERVE: u64 = 500 << 20;
/// Concurrent disk writes and reads over the whole hub.
pub const MAX_WRITES: usize = 2;
pub const MAX_READS: usize = 2;
/// One attachment read block (same as `FRONT_FILE_CHUNK`).
pub const READ_BLOCK: usize = 32 << 10;
/// How long a seen/dedup key or an evicted tombstone is remembered.
pub const SEEN_FOR: Duration = Duration::from_secs(15 * 60);
/// Most seen keys kept.
const MAX_SEEN: usize = MAX_QUEUED_MESSAGES * 2;

/// Why a batch cannot be stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// Limits, quota or entry counts cannot fit it even after eviction.
    Full,
    /// The same source/session/binding/transfer/index was seen already.
    Duplicate,
    /// Bad shape.
    Invalid,
}

/// One part of a batch to store.
#[derive(Debug, Clone)]
pub struct PartSpec {
    pub index: usize,
    pub name: String,
    pub size: u64,
    pub kind: String,
}

/// The dedup identity of one part: never the content hash.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DedupKey {
    pub source: String,
    pub session: String,
    pub binding: u64,
    pub transfer_id: u64,
    pub index: usize,
}

/// What the store kept about a ready part (no path is ever returned).
#[derive(Debug, Clone)]
#[allow(dead_code, reason = "metadata kept with the stored part")]
pub struct PartInfo {
    pub index: usize,
    pub name: String,
    pub size: u64,
    pub kind: String,
    pub sha256: String,
}

/// A committed group of parts, one transfer.
pub struct StoredGroup {
    group: u64,
    session: String,
    parts: Vec<StoredPart>,
    expires_at: Instant,
    _reservation: Reservation,
}

struct StoredPart {
    file: File,
    info: PartInfo,
}

impl std::fmt::Debug for StoredGroup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredGroup")
            .field("group", &self.group)
            .field("parts", &self.parts.len())
            .finish_non_exhaustive()
    }
}

impl StoredGroup {
    pub fn group(&self) -> u64 {
        self.group
    }

    pub fn expires_at(&self) -> Instant {
        self.expires_at
    }

    pub fn part(&self, index: usize) -> Option<&PartInfo> {
        self.parts
            .iter()
            .find(|part| part.info.index == index)
            .map(|part| &part.info)
    }

    /// Reads at most `len` bytes at `offset` without touching a shared seek
    /// position; never crosses into a neighbour. `None` at/after the end.
    pub fn read_at(&self, index: usize, offset: u64, len: usize) -> Result<Option<Vec<u8>>, ()> {
        let Some(part) = self.parts.iter().find(|part| part.info.index == index) else {
            return Err(());
        };
        let size = part.info.size;
        if offset >= size {
            return Ok(None);
        }
        let want = (size - offset).min(len as u64) as usize;
        if want == 0 {
            return Ok(None);
        }
        let mut buf = vec![0u8; want];
        let read = read_positional(&part.file, &mut buf, offset).map_err(|_| ())?;
        if read != want {
            return Err(());
        }
        Ok(Some(buf))
    }
}

#[cfg(unix)]
fn read_positional(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buf, offset)
}

#[cfg(windows)]
fn read_positional(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_read(buf, offset)
}

/// A prepared reservation: holds bytes, disk headroom and entry counts
/// until committed, or releases them when dropped after a failed write.
pub struct Prepared {
    inner: Arc<Inner>,
    group: u64,
    session: String,
    parts: Vec<PartSpec>,
    keys: Vec<DedupKey>,
    reservation: Option<Reservation>,
    committed: bool,
}

impl Prepared {
    pub fn group(&self) -> u64 {
        self.group
    }
}

impl Drop for Prepared {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        self.reservation.take();
        let mut meta = self.inner.meta();
        meta.pending_parts = meta.pending_parts.saturating_sub(self.parts.len());
        if let Some(count) = meta.session_parts.get_mut(&self.session) {
            *count = count.saturating_sub(self.parts.len());
            if *count == 0 {
                meta.session_parts.remove(&self.session);
            }
        }
        let now = Instant::now();
        for key in &self.keys {
            meta.keys.insert(
                key.clone(),
                KeyState::Tombstone {
                    until: now + SEEN_FOR,
                },
            );
        }
        prune_keys(&mut meta, now);
    }
}

struct Reservation {
    inner: Arc<Inner>,
    bytes: u64,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.inner
            .reserved_bytes
            .fetch_sub(self.bytes, Ordering::AcqRel);
        self.inner
            .disk_reserved
            .fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

enum KeyState {
    Pending,
    Available { group: u64 },
    Tombstone { until: Instant },
}

struct Meta {
    next_group: u64,
    groups: HashMap<u64, Arc<StoredGroup>>,
    order: VecDeque<u64>,
    session_parts: HashMap<String, usize>,
    pending_parts: usize,
    committed_parts: usize,
    keys: HashMap<DedupKey, KeyState>,
    seen_order: VecDeque<DedupKey>,
    free_override: Option<u64>,
    max_bytes: u64,
}

struct Inner {
    dir: PathBuf,
    meta: Mutex<Meta>,
    reserved_bytes: AtomicU64,
    disk_reserved: AtomicU64,
}

impl Inner {
    fn meta(&self) -> MutexGuard<'_, Meta> {
        self.meta.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The hub's temporary attachment store. Cheap to clone.
#[derive(Clone)]
pub struct AttachmentStore {
    inner: Arc<Inner>,
    pub writes: Arc<Semaphore>,
    pub reads: Arc<Semaphore>,
}

impl std::fmt::Debug for AttachmentStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AttachmentStore(<private>)")
    }
}

impl AttachmentStore {
    pub fn new(state_dir: &Path) -> io::Result<Self> {
        let dir = state_dir.join("attachments");
        crate::sandbox::create_private_dir(&dir)?;
        Ok(Self {
            inner: Arc::new(Inner {
                dir,
                meta: Mutex::new(Meta {
                    next_group: 0,
                    groups: HashMap::new(),
                    order: VecDeque::new(),
                    session_parts: HashMap::new(),
                    pending_parts: 0,
                    committed_parts: 0,
                    keys: HashMap::new(),
                    seen_order: VecDeque::new(),
                    free_override: None,
                    max_bytes: MAX_DISK_BYTES,
                }),
                reserved_bytes: AtomicU64::new(0),
                disk_reserved: AtomicU64::new(0),
            }),
            writes: Arc::new(Semaphore::new(MAX_WRITES)),
            reads: Arc::new(Semaphore::new(MAX_READS)),
        })
    }

    #[cfg(test)]
    pub fn set_free_for_tests(&self, bytes: Option<u64>) {
        self.inner.meta().free_override = bytes;
    }

    #[cfg(test)]
    pub fn set_disk_limit_for_tests(&self, bytes: u64) {
        self.inner.meta().max_bytes = bytes;
    }

    /// Reserves a whole batch atomically: limits, per-session parts, dedup
    /// keys and logical bytes. Evicts old whole groups (expired first, then
    /// FIFO) if needed; returns their ids for the caller to publish away.
    pub fn prepare(
        &self,
        source: &str,
        session: &str,
        binding: u64,
        transfer_id: u64,
        parts: &[PartSpec],
        now: Instant,
    ) -> Result<(Prepared, Vec<u64>), Refused> {
        if parts.is_empty() || parts.len() > MAX_ALBUM {
            return Err(Refused::Invalid);
        }
        let total: u64 = parts.iter().map(|part| part.size).sum();
        if total == 0 {
            return Err(Refused::Invalid);
        }
        let count = parts.len();
        let keys: Vec<DedupKey> = parts
            .iter()
            .map(|part| DedupKey {
                source: source.to_owned(),
                session: session.to_owned(),
                binding,
                transfer_id,
                index: part.index,
            })
            .collect();
        let mut meta = self.inner.meta();
        prune_keys(&mut meta, now);
        prune_expired(&mut meta, now);
        for key in &keys {
            if meta.keys.contains_key(key) {
                return Err(Refused::Duplicate);
            }
        }
        let mut evicted = Vec::new();
        // Whole batches only: an old group goes completely or stays.
        while meta.committed_parts + meta.pending_parts + count > MAX_QUEUED_MESSAGES
            || meta.session_parts.get(session).copied().unwrap_or(0) + count > MAX_ALBUM
            || self.inner.reserved_bytes.load(Ordering::Acquire) + total > meta.max_bytes
        {
            let Some(group) = evict_oldest(&mut meta, now) else {
                return Err(Refused::Full);
            };
            evicted.push(group);
        }
        meta.next_group += 1;
        let group = meta.next_group;
        meta.pending_parts += count;
        *meta.session_parts.entry(session.to_owned()).or_default() += count;
        self.inner.reserved_bytes.fetch_add(total, Ordering::AcqRel);
        self.inner.disk_reserved.fetch_add(total, Ordering::AcqRel);
        for key in &keys {
            meta.keys.insert(key.clone(), KeyState::Pending);
            meta.seen_order.push_back(key.clone());
        }
        let reservation = Reservation {
            inner: self.inner.clone(),
            bytes: total,
        };
        Ok((
            Prepared {
                inner: self.inner.clone(),
                group,
                session: session.to_owned(),
                parts: parts.to_vec(),
                keys,
                reservation: Some(reservation),
                committed: false,
            },
            evicted,
        ))
    }

    /// Writes `bytes` (the whole assembled backing, split by the parts'
    /// sizes in index order) on a blocking thread. Returns the stored group
    /// or `None` when space, a write or sync failed (nothing is left).
    /// `fence` is checked before writing and again before committing: an
    /// invalidated permission never publishes the file.
    pub fn write_blocking(
        prepared: Prepared,
        bytes: Bytes,
        fence: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Option<Arc<StoredGroup>> {
        if fence.load(Ordering::Acquire) {
            return None;
        }
        let total: u64 = prepared.parts.iter().map(|part| part.size).sum();
        if bytes.len() as u64 != total {
            return None; // Prepared drops: reservation released, key tombstoned
        }
        // Space check outside the actor but under the short metadata lock,
        // counting every live reservation (this one included).
        let space = {
            let meta = prepared.inner.meta();
            let free = match meta.free_override {
                Some(free) => Some(free),
                None => fs2::available_space(&prepared.inner.dir).ok(),
            };
            free.filter(|free| {
                *free
                    >= prepared
                        .inner
                        .disk_reserved
                        .load(Ordering::Acquire)
                        .saturating_add(STATE_RESERVE)
            })
        };
        space?;
        let mut offset = 0usize;
        let mut stored = Vec::with_capacity(prepared.parts.len());
        for spec in &prepared.parts {
            let end = offset.checked_add(spec.size as usize)?;
            let slice = bytes.get(offset..end)?;
            let mut file = tempfile::tempfile_in(&prepared.inner.dir).ok()?;
            file.write_all(slice).ok()?;
            file.sync_data().ok()?;
            let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, slice);
            let sha256 = digest
                .as_ref()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            stored.push(StoredPart {
                file,
                info: PartInfo {
                    index: spec.index,
                    name: spec.name.clone(),
                    size: spec.size,
                    kind: spec.kind.clone(),
                    sha256,
                },
            });
            offset = end;
        }
        if offset != bytes.len() || fence.load(Ordering::Acquire) {
            return None;
        }
        let now = Instant::now();
        let mut prepared = prepared;
        let mut meta = prepared.inner.meta();
        let reservation = prepared.reservation.take()?;
        prepared.committed = true;
        meta.pending_parts = meta.pending_parts.saturating_sub(prepared.parts.len());
        meta.committed_parts += prepared.parts.len();
        let expires_at = now + TTL;
        let group = Arc::new(StoredGroup {
            group: prepared.group,
            session: prepared.session.clone(),
            parts: stored,
            expires_at,
            _reservation: reservation,
        });
        for key in &prepared.keys {
            meta.keys.insert(
                key.clone(),
                KeyState::Available {
                    group: prepared.group,
                },
            );
        }
        meta.groups.insert(prepared.group, group.clone());
        meta.order.push_back(prepared.group);
        Some(group)
    }

    /// Drops a group at once (invalidated permission): no new reads find
    /// it; files still held by a running reader go with that handle.
    pub fn discard(&self, group: u64, now: Instant) -> bool {
        let mut meta = self.inner.meta();
        if let Some(stored) = meta.groups.remove(&group) {
            remove_group_locked(&mut meta, &stored, now);
            true
        } else {
            false
        }
    }

    /// Opens a ready, unexpired group for a read; never renews it. An
    /// expired group stays until [`Self::tick`] so the actor still learns
    /// to clear its list.
    pub fn open(&self, group: u64, now: Instant) -> Option<Arc<StoredGroup>> {
        let meta = self.inner.meta();
        let stored = meta.groups.get(&group)?.clone();
        (stored.expires_at > now).then_some(stored)
    }

    /// Drops expired groups and expired tombstones; returns the expired
    /// group ids so the actor can clear its lists.
    pub fn tick(&self, now: Instant) -> Vec<u64> {
        let mut meta = self.inner.meta();
        let expired = prune_expired(&mut meta, now);
        prune_keys(&mut meta, now);
        expired
    }

    #[cfg(test)]
    pub fn contains(&self, group: u64, now: Instant) -> bool {
        let mut meta = self.inner.meta();
        prune_expired(&mut meta, now);
        meta.groups.contains_key(&group)
    }

    #[cfg(test)]
    pub fn reserved_bytes(&self) -> (u64, u64) {
        (
            self.inner.reserved_bytes.load(Ordering::Acquire),
            self.inner.disk_reserved.load(Ordering::Acquire),
        )
    }
}

fn prune_keys(meta: &mut Meta, now: Instant) {
    let expired: Vec<DedupKey> = meta
        .keys
        .iter()
        .filter_map(|(key, state)| match state {
            KeyState::Tombstone { until } if *until <= now => Some(key.clone()),
            _ => None,
        })
        .collect();
    for key in expired {
        meta.keys.remove(&key);
    }
    if meta.keys.len() > MAX_SEEN {
        let mut tombstones: Vec<(DedupKey, Instant)> = meta
            .keys
            .iter()
            .filter_map(|(key, state)| match state {
                KeyState::Tombstone { until } => Some((key.clone(), *until)),
                _ => None,
            })
            .collect();
        tombstones.sort_by_key(|(_, until)| *until);
        for (key, _) in tombstones {
            if meta.keys.len() <= MAX_SEEN {
                break;
            }
            meta.keys.remove(&key);
        }
    }
    let keys = &meta.keys;
    meta.seen_order.retain(|key| keys.contains_key(key));
}

fn prune_expired(meta: &mut Meta, now: Instant) -> Vec<u64> {
    let expired: Vec<u64> = meta
        .groups
        .iter()
        .filter(|(_, group)| group.expires_at <= now)
        .map(|(&id, _)| id)
        .collect();
    let mut removed = Vec::new();
    for id in expired {
        if let Some(group) = meta.groups.remove(&id) {
            remove_group_locked(meta, &group, now);
            removed.push(id);
        }
    }
    removed
}

fn remove_group_locked(meta: &mut Meta, group: &StoredGroup, now: Instant) {
    meta.order.retain(|id| *id != group.group);
    meta.committed_parts = meta.committed_parts.saturating_sub(group.parts.len());
    if let Some(count) = meta.session_parts.get_mut(&group.session) {
        *count = count.saturating_sub(group.parts.len());
        if *count == 0 {
            meta.session_parts.remove(&group.session);
        }
    }
    for state in meta.keys.values_mut() {
        if let KeyState::Available { group: id } = state
            && *id == group.group
        {
            *state = KeyState::Tombstone {
                until: now + SEEN_FOR,
            };
        }
    }
}

fn evict_oldest(meta: &mut Meta, now: Instant) -> Option<u64> {
    let expired = meta.order.iter().copied().find(|id| {
        meta.groups
            .get(id)
            .is_some_and(|group| group.expires_at <= now)
    });
    let id = expired.or_else(|| meta.order.pop_front())?;
    if let Some(group) = meta.groups.remove(&id) {
        remove_group_locked(meta, &group, now);
    }
    Some(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::testdir::TempDir;

    fn spec(index: usize, size: u64) -> PartSpec {
        PartSpec {
            index,
            name: format!("f{index}.md"),
            size,
            kind: "document".into(),
        }
    }

    fn write_one(
        store: &AttachmentStore,
        session: &str,
        transfer: u64,
        index: usize,
        bytes: &[u8],
    ) -> Option<Arc<StoredGroup>> {
        let specs = [spec(index, bytes.len() as u64)];
        let (prepared, evicted) = store
            .prepare("d:s", session, 1, transfer, &specs, Instant::now())
            .expect("prepared");
        let _ = evicted;
        AttachmentStore::write_blocking(
            prepared,
            Bytes::copy_from_slice(bytes),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
    }

    #[test]
    fn parts_round_trip_with_sha_ttl_and_bytes_until_the_last_reader() {
        let dir = TempDir::new("attach-store-read");
        let store = AttachmentStore::new(dir.path()).unwrap();
        store.set_free_for_tests(Some(STATE_RESERVE + (16 << 20)));
        let parts = [spec(0, 3), spec(1, 3)];
        let (prepared, _) = store
            .prepare("d:a", "s1", 3, 7, &parts, Instant::now())
            .unwrap();
        let group = AttachmentStore::write_blocking(
            prepared,
            Bytes::from_static(b"onetwo"),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .unwrap();
        // Use real hashes from the store rather than a guessed constant.
        let digest0 = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, b"one");
        let expected: String = digest0
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(group.part(0).unwrap().sha256, expected);
        let now = Instant::now();
        let opened = store.open(group.group(), now).unwrap();
        assert_eq!(opened.read_at(0, 0, 10).unwrap(), Some(b"one".to_vec()));
        assert_eq!(opened.read_at(1, 0, 10).unwrap(), Some(b"two".to_vec()));
        assert_eq!(opened.read_at(0, 3, 10).unwrap(), None);
        assert_eq!(store.reserved_bytes().0, 6);
        // Expired: no new open, disk timer reports it, but the open handle
        // keeps its bytes counted until dropped.
        let later = now + TTL + Duration::from_secs(1);
        assert!(store.open(group.group(), later).is_none());
        let expired = store.tick(later);
        assert_eq!(expired, vec![group.group()]);
        assert!(!store.contains(group.group(), later));
        assert_eq!(
            store.reserved_bytes().0,
            6,
            "a reader still holds the files"
        );
        drop(group);
        assert_eq!(store.reserved_bytes().0, 6);
        drop(opened);
        assert_eq!(store.reserved_bytes().0, 0);
    }

    #[test]
    fn each_write_fits_separately_but_together_break_the_state_reserve() {
        let dir = TempDir::new("attach-store-quota");
        let store = AttachmentStore::new(dir.path()).unwrap();
        store.set_free_for_tests(Some(STATE_RESERVE + 500));
        let first = write_one(&store, "s", 1, 0, &[1u8; 300]).expect("first fits alone");
        let second = write_one(&store, "s", 2, 0, &[2u8; 300]);
        assert!(
            second.is_none(),
            "reservations plus the state reserve exceed free space"
        );
        // The failed write released its reservation; the stored one stays.
        assert_eq!(store.reserved_bytes(), (300, 300));
        store.discard(first.group(), Instant::now());
        drop(first);
        assert_eq!(store.reserved_bytes(), (0, 0));
        // A smaller write fits again.
        assert!(write_one(&store, "s", 3, 0, &[3u8; 100]).is_some());
    }

    #[test]
    fn whole_transfers_evict_fifo_and_duplicate_keys_refuse_a_republish() {
        let dir = TempDir::new("attach-store-evict");
        let store = AttachmentStore::new(dir.path()).unwrap();
        store.set_free_for_tests(Some(STATE_RESERVE + (64 << 20)));
        let mut groups = Vec::new();
        for n in 0..MAX_ALBUM as u64 {
            let group = write_one(&store, "sess", n + 1, 0, b"x").unwrap();
            groups.push(group);
        }
        assert_eq!(store.reserved_bytes().0, MAX_ALBUM as u64);
        let specs = [spec(0, 1)];
        let (prepared, evicted) = store
            .prepare("d:s", "sess", 1, 99, &specs, Instant::now())
            .unwrap();
        let first = groups.remove(0).group();
        assert_eq!(evicted, vec![first]);
        assert!(!store.contains(first, Instant::now()));
        let group = AttachmentStore::write_blocking(
            prepared,
            Bytes::from_static(b"y"),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .unwrap();
        assert!(group.group() > first);
        // A duplicate key with any shape is refused, never published anew.
        let again = store.prepare("d:s", "sess", 1, 99, &specs, Instant::now());
        assert!(matches!(again, Err(Refused::Duplicate)));
        let other = store.prepare("d:s", "sess", 1, 100, &specs, Instant::now());
        assert!(other.is_ok());
    }

    #[test]
    fn ttl_is_exactly_fifteen_minutes_and_reads_never_extend_it() {
        let dir = TempDir::new("attach-store-ttl");
        let store = AttachmentStore::new(dir.path()).unwrap();
        store.set_free_for_tests(Some(STATE_RESERVE + (16 << 20)));
        let before = Instant::now();
        let group = write_one(&store, "sess", 1, 0, b"body").unwrap();
        let after = Instant::now();
        let expires = group.expires_at();
        assert!(
            expires >= before + TTL && expires <= after + TTL,
            "the ttl starts at Ready and is exactly 15 minutes"
        );
        let opened = store.open(group.group(), expires - Duration::from_millis(1));
        assert!(opened.is_some());
        assert_eq!(group.expires_at(), expires, "reads never extend the ttl");
        assert_eq!(
            opened.unwrap().read_at(0, 0, 10).unwrap(),
            Some(b"body".to_vec())
        );
        assert!(store.open(group.group(), expires).is_none());
        let expired = store.tick(expires);
        assert_eq!(expired, vec![group.group()]);
        assert!(!store.contains(group.group(), expires));
        // The open handle still pins the reservation until it is dropped.
        assert_eq!(store.reserved_bytes().0, 4);
        drop(group);
        assert_eq!(store.reserved_bytes().0, 0);
    }

    #[test]
    fn a_bytes_quota_evicts_whole_transfers_not_parts() {
        let dir = TempDir::new("attach-store-quota-bytes");
        let store = AttachmentStore::new(dir.path()).unwrap();
        store.set_free_for_tests(Some(STATE_RESERVE + (16 << 20)));
        store.set_disk_limit_for_tests(100);
        let album = [spec(0, 30), spec(1, 30)];
        let (prepared, evicted) = store
            .prepare("d:a", "s1", 1, 1, &album, Instant::now())
            .unwrap();
        assert!(evicted.is_empty());
        let first = AttachmentStore::write_blocking(
            prepared,
            Bytes::from(vec![1u8; 60]),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .unwrap();
        let first_id = first.group();
        drop(first);
        assert_eq!(store.reserved_bytes(), (60, 60));
        let (prepared, evicted) = store
            .prepare("d:a", "s2", 1, 2, &album, Instant::now())
            .unwrap();
        assert_eq!(
            evicted,
            vec![first_id],
            "the oldest whole transfer is evicted"
        );
        assert!(!store.contains(first_id, Instant::now()));
        let second = AttachmentStore::write_blocking(
            prepared,
            Bytes::from(vec![2u8; 60]),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(store.reserved_bytes(), (60, 60));
        assert_eq!(
            second.read_at(0, 0, 10).unwrap(),
            Some(vec![2u8; 10]),
            "both parts of the new transfer stay"
        );
        assert_eq!(second.read_at(1, 0, 10).unwrap(), Some(vec![2u8; 10]));
        assert!(store.discard(second.group(), Instant::now()));
        assert_eq!(store.reserved_bytes(), (60, 60));
        drop(second);
        assert_eq!(store.reserved_bytes(), (0, 0));
    }

    #[test]
    fn a_failed_write_leaves_nothing_and_tombstones_its_keys() {
        let dir = TempDir::new("attach-store-fail");
        let store = AttachmentStore::new(dir.path()).unwrap();
        store.set_free_for_tests(Some(STATE_RESERVE + (1 << 20)));
        let specs = [spec(0, 4)];
        let (prepared, _) = store
            .prepare("d:s", "sess", 1, 50, &specs, Instant::now())
            .unwrap();
        // Wrong length fails before writing.
        let failed = AttachmentStore::write_blocking(
            prepared,
            Bytes::from_static(b"xx"),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        assert!(failed.is_none());
        assert_eq!(store.reserved_bytes(), (0, 0));
        assert!(store.open(1, Instant::now()).is_none());
        let retry = store.prepare("d:s", "sess", 1, 50, &specs, Instant::now());
        assert!(matches!(retry, Err(Refused::Duplicate)));
    }
}
