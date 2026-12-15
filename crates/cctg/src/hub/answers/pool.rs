//! No I/O while holding this lock. The actor owns unused permits: drop on
//! disconnect/rebind or at `expires`. Transferring one to the writer consumes
//! it; abandoning the HTTP response does not cancel a transferred answer.
use super::*;
use crate::hub::chat::Chat;
use std::collections::HashMap;
use std::sync::Mutex;
use tokio::sync::watch;

// 8 MiB total: 2 multipart, 1 writer body, 1 index + codec, 4 shared.
// A writer can have one temporary message; keep its slot out of the pool.
pub const SHARED_BYTES: usize = 4 << 20;
const BACKGROUND_CHAT_BYTES: usize = 1 << 20;
const SLOTS: usize = MAX_QUEUED_MESSAGES - 1;
const OVERHEAD: usize = 1024; // lease, admission key, waiter/channel, bookkeeping

#[derive(Clone, Copy)]
pub enum Lane {
    Background(Chat),
    Feedback(Chat),
    Status(Chat),
    Admission,
    Delivery(Chat),
    Interactive(Chat),
}

#[derive(Default)]
struct Usage {
    count: usize,
    #[cfg(test)]
    peak: (usize, usize),
    bytes: usize,
    background: HashMap<Chat, (usize, usize)>,
    background_bytes: usize,
    joining: HashMap<Key, Joining>,
    volatile: (usize, usize),
}

struct Joining {
    binding: Binding,
    bytes: usize,
    result: watch::Sender<Option<Result<Ack, Error>>>,
}

#[derive(Clone, Default)]
pub struct Pool(Arc<Mutex<Usage>>);

pub struct Lease {
    pool: Pool,
    bytes: usize,
    slots: usize,
    lane: Lane,
    volatile: bool,
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Pool")
    }
}

/// Shared by the producer, its scheduler permit (including fallback parts)
/// and the owner of the terminal event. No early refund on task cancellation.
#[derive(Clone)]
pub struct Ticket(Arc<Mutex<Lease>>);

impl std::fmt::Debug for Ticket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Ticket")
    }
}

impl Ticket {
    pub fn new(lease: Lease) -> Self {
        Self(Arc::new(Mutex::new(lease)))
    }

    /// Distinguish an intrinsically oversized command from temporary
    /// contention for a chat's share. Include the old buffer during growth.
    pub fn fits_command(bytes: usize) -> bool {
        bytes <= BACKGROUND_CHAT_BYTES - OVERHEAD
    }

    /// Grow before allocating, shrink only after releasing the old buffer.
    pub fn resize(&self, bytes: usize) -> Result<(), Error> {
        let mut lease = self.0.lock().expect("ticket");
        let bytes = bytes
            .checked_add(OVERHEAD * lease.slots)
            .ok_or(Error::Full)?;
        let mut usage = lease.pool.0.lock().expect("answer quota");
        if bytes > lease.bytes {
            usage.add(lease.lane, 0, bytes - lease.bytes)?;
        } else {
            usage.remove(lease.lane, 0, lease.bytes - bytes);
        }
        drop(usage);
        lease.bytes = bytes;
        Ok(())
    }
}

impl Pool {
    #[cfg(test)]
    pub fn peak(&self) -> (usize, usize) {
        self.0.lock().expect("answer quota").peak
    }

    pub fn ticket(&self, lane: Lane, slots: usize, bytes: usize) -> Result<Ticket, Error> {
        let mut usage = self.0.lock().expect("answer quota");
        self.reserve(&mut usage, lane, slots, bytes)
            .map(Ticket::new)
    }
    pub fn usage(&self) -> (usize, usize) {
        let usage = self.0.lock().expect("answer quota");
        (usage.count, usage.bytes)
    }

    /// Charge retained capacity (not just length), including temporary copies.
    /// Headroom is subtracted here, never added per producer or destination.
    pub fn charge(&self, lane: Lane, bytes: usize) -> Result<Lease, Error> {
        let mut usage = self.0.lock().expect("answer quota");
        self.charge_locked(&mut usage, lane, bytes)
    }

    fn charge_locked(&self, usage: &mut Usage, lane: Lane, bytes: usize) -> Result<Lease, Error> {
        self.reserve(usage, lane, 1, bytes)
    }

    fn reserve(
        &self,
        usage: &mut Usage,
        lane: Lane,
        slots: usize,
        bytes: usize,
    ) -> Result<Lease, Error> {
        if !(1..=SLOTS).contains(&slots) {
            return Err(Error::Full);
        }
        let bytes = bytes.checked_add(OVERHEAD * slots).ok_or(Error::Full)?;
        usage.add(lane, slots, bytes)?;
        Ok(Lease {
            pool: self.clone(),
            bytes,
            slots,
            lane,
            volatile: false,
        })
    }
}

impl Usage {
    fn add(&mut self, lane: Lane, slots: usize, bytes: usize) -> Result<(), Error> {
        let (limit, ceiling) = match lane {
            // Bound background traffic itself, not unrelated leases. A slow
            // answer or status must not consume another chat's stream budget.
            Lane::Background(_) => {
                if bytes > (1536usize << 10).saturating_sub(self.background_bytes) {
                    return Err(Error::Full);
                }
                (SLOTS - 48, SHARED_BYTES - MAX_HOOK_BODY - (256 << 10))
            }
            // Delayed answer parts count against total memory, not just background
            // traffic. Let feedback use delivery headroom, never the prompt reserve.
            Lane::Feedback(_) | Lane::Status(_) => (SLOTS - 16, SHARED_BYTES - (256 << 10)),
            Lane::Admission => (
                SLOTS - 16,
                SHARED_BYTES - (128 << 10) - MAX_HOOK_BODY - 2 * OVERHEAD,
            ),
            Lane::Delivery(_) => (SLOTS - 8, SHARED_BYTES - (128 << 10)),
            Lane::Interactive(_) => (SLOTS, SHARED_BYTES),
        };
        if self.count + slots > limit || bytes > ceiling.saturating_sub(self.bytes) {
            return Err(Error::Full);
        }
        if let Lane::Background(chat) | Lane::Feedback(chat) | Lane::Status(chat) = lane {
            let (n, used) = self.background.get(&chat).copied().unwrap_or_default();
            // Leave room for turn content in the chat itself. Live status
            // revisions can be regenerated; streams must retry in order.
            let chat_bytes = if matches!(lane, Lane::Status(_)) {
                BACKGROUND_CHAT_BYTES / 2
            } else {
                BACKGROUND_CHAT_BYTES
            };
            if n + slots > MAX_QUEUED_MESSAGES / 2 || used + bytes > chat_bytes {
                return Err(Error::Full);
            }
            self.background.insert(chat, (n + slots, used + bytes));
            if matches!(lane, Lane::Background(_)) {
                self.background_bytes += bytes;
            }
        }
        self.count += slots;
        self.bytes += bytes;
        #[cfg(test)]
        {
            self.peak.0 = self.peak.0.max(self.count);
            self.peak.1 = self.peak.1.max(self.bytes);
        }
        Ok(())
    }

    fn remove(&mut self, lane: Lane, slots: usize, bytes: usize) {
        self.count -= slots;
        self.bytes -= bytes;
        if let Lane::Background(chat) | Lane::Feedback(chat) | Lane::Status(chat) = lane {
            if matches!(lane, Lane::Background(_)) {
                self.background_bytes -= bytes;
            }
            let item = self.background.get_mut(&chat).expect("leased");
            item.0 -= slots;
            item.1 -= bytes;
            if item.0 == 0 {
                self.background.remove(&chat);
            }
        }
    }
}

impl Pool {
    /// Called before transferring the body. Concurrent duplicates consume
    /// bounded waiter slots but never allocate another body at this boundary.
    pub fn begin(
        &self,
        key: Key,
        binding: Binding,
        bytes: usize,
        expires: Instant,
    ) -> Result<Admission, Error> {
        if bytes == 0 || bytes > key.max_bytes() || key.reply != binding.conn.is_some() {
            return Err(Error::Invalid);
        }
        if expires <= Instant::now() {
            return Err(Error::Stale);
        }
        let mut usage = self.0.lock().expect("answer quota");
        if let Some(join) = usage.joining.get_mut(&key) {
            if join.binding != binding || join.bytes != bytes {
                return Err(Error::Stale);
            }
            if join.result.receiver_count() >= 8 {
                return Err(Error::Full);
            }
            let rx = join.result.subscribe();
            let wait = self.charge_locked(&mut usage, Lane::Admission, 0)?;
            return Ok(Admission::Following(Follower { rx, _lease: wait }));
        }
        let lease = self.charge_locked(&mut usage, Lane::Admission, bytes)?;
        let (result, _) = watch::channel(None);
        usage.joining.insert(
            key,
            Joining {
                binding,
                bytes,
                result,
            },
        );
        Ok(Admission::First(Permit {
            pool: self.clone(),
            key,
            binding,
            bytes,
            expires,
            lease: Some(lease),
            result: Err(Error::Stale),
        }))
    }
}

impl Lease {
    /// A legacy body was already charged by the dedicated TCP reader.
    /// Transfer that charge, never re-acquire (or wait for) room in Slots.
    pub(in crate::hub) fn into_reply(
        self,
        binding: Binding,
        expires: Instant,
    ) -> Result<(Key, Permit), Error> {
        let key = Key::reply();
        let bytes = self.bytes - OVERHEAD;
        if !matches!(self.lane, Lane::Admission)
            || bytes == 0
            || bytes > key.max_bytes()
            || binding.conn.is_none()
        {
            return Err(Error::Invalid);
        }
        Ok((
            key,
            Permit {
                pool: self.pool.clone(),
                key,
                binding,
                bytes,
                expires,
                lease: Some(self),
                result: Err(Error::Stale),
            },
        ))
    }

    /// A stalled RAM-only backlog must not consume the last staging space
    /// for a full-sized durable answer. The cap follows the last body owner.
    pub(super) fn retain_memory(&mut self) -> Result<(), Error> {
        let mut usage = self.pool.0.lock().expect("answer quota");
        let (count, bytes) = &mut usage.volatile;
        if *count >= MAX_QUEUED_MESSAGES / 2 || *bytes + self.bytes > 1536 << 10 {
            return Err(Error::Full);
        }
        *count += 1;
        *bytes += self.bytes;
        self.volatile = true;
        Ok(())
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut usage = self.pool.0.lock().expect("answer quota");
        if self.volatile {
            usage.volatile.0 -= 1;
            usage.volatile.1 -= self.bytes;
        }
        usage.remove(self.lane, self.slots, self.bytes);
    }
}

pub enum Admission {
    First(Permit),
    Following(Follower),
}

pub struct Follower {
    rx: watch::Receiver<Option<Result<Ack, Error>>>,
    _lease: Lease,
}

impl Follower {
    pub async fn result(mut self) -> Result<Ack, Error> {
        self.rx.changed().await.map_err(|_| Error::Stale)?;
        (*self.rx.borrow()).unwrap_or(Err(Error::Stale))
    }
}

pub struct Permit {
    pool: Pool,
    pub(super) key: Key,
    binding: Binding,
    bytes: usize,
    pub expires: Instant,
    pub(super) lease: Option<Lease>,
    pub(super) result: Result<Ack, Error>,
}

impl Permit {
    pub(super) fn check(
        &self,
        pool: &Pool,
        binding: Binding,
        capacity: usize,
    ) -> Result<(), Error> {
        if !Arc::ptr_eq(&self.pool.0, &pool.0)
            || binding != self.binding
            || Instant::now() >= self.expires
        {
            return Err(Error::Stale);
        }
        if capacity > self.bytes {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let joining = self
            .pool
            .0
            .lock()
            .expect("answer quota")
            .joining
            .remove(&self.key);
        if let Some(join) = joining {
            join.result
                .send_replace(Some(self.result.map(|_| Ack::Duplicate)));
        }
    }
}
