//! A single writer owns the replace sequence. Notifications carry revisions,
//! not snapshots: a cancelled HTTP future cannot cancel a queued commit.
use super::*;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Weak;
use tokio::sync::watch;

pub(super) type Clock = Arc<dyn Fn() -> Option<Duration> + Send + Sync>;
const FILE: &str = "flood.json";
const PENDING: &str = "flood.pending";
const INITIALIZED: &str = "flood.initialized";
const MAX_BYTES: u64 = 512 * 1024;

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stamp {
    scope: Scope,
    gap: bool,
    received_ns: u64,
    // None is an indefinite hold, not an expired deadline.
    not_before_ns: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    version: u8,
    entries: Vec<Stamp>,
    crc32: u32,
}

fn checksum(entries: &[Stamp]) -> io::Result<u32> {
    let mut crc = !0u32;
    for byte in serde_json::to_vec(entries)? {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb88320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    Ok(!crc)
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

fn load(dir: &Path) -> io::Result<Vec<Stamp>> {
    if dir.join(PENDING).try_exists()? {
        return Err(invalid());
    }
    let file = match File::open(dir.join(FILE)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound && !dir.join(INITIALIZED).try_exists()? => {
            return Ok(Vec::new());
        }
        other => other?,
    };
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(invalid());
    }
    let snapshot: Snapshot = serde_json::from_slice(&bytes)?;
    if snapshot.version != 1
        || snapshot.entries.len() > MAX_KEYS
        || snapshot.crc32 != checksum(&snapshot.entries)?
    {
        return Err(invalid());
    }
    let mut keys = std::collections::HashSet::new();
    for stamp in &snapshot.entries {
        if !keys.insert((stamp.scope, stamp.gap))
            || stamp.not_before_ns.is_some_and(|at| at < stamp.received_ns)
        {
            return Err(invalid());
        }
    }
    Ok(snapshot.entries)
}

fn create(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn sync_dir(_dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(_dir)?.sync_all()?;
    Ok(())
}

fn save(dir: &Path, entries: Vec<Stamp>, revision: u64) -> io::Result<()> {
    let pending = dir.join(PENDING);
    create(&pending)?.sync_all()?;
    sync_dir(dir)?;
    let temp = dir.join(format!("flood.{}.{}.tmp", std::process::id(), revision));
    let mut file = create(&temp)?;
    let crc32 = checksum(&entries)?;
    file.write_all(&serde_json::to_vec(&Snapshot {
        version: 1,
        entries,
        crc32,
    })?)?;
    file.sync_all()?;
    drop(file);
    fs::rename(temp, dir.join(FILE))?;
    if !dir.join(INITIALIZED).try_exists()? {
        create(&dir.join(INITIALIZED))?.sync_all()?;
    }
    sync_dir(dir)?;
    fs::remove_file(pending)?;
    sync_dir(dir)
}

fn nanos(time: Duration) -> Option<u64> {
    time.as_nanos().try_into().ok()
}

pub(super) struct Ledger {
    clock: Clock,
    anchor: (Instant, Duration),
    entries: HashMap<(Scope, bool), (Stamp, Option<Instant>)>,
    changes: watch::Sender<u64>,
    saved: watch::Receiver<u64>,
    committing: HashMap<Scope, u64>,
}

impl Ledger {
    fn changed(&self) {
        self.changes.send_modify(|rev| *rev += 1);
    }

    pub(super) fn committing_pause(&self, scope: Scope) -> bool {
        self.committing
            .get(&scope)
            .is_some_and(|revision| *revision > *self.saved.borrow())
    }

    pub(super) fn trustworthy(&self, now: Instant) -> bool {
        let expected = self
            .anchor
            .1
            .checked_add(now.saturating_duration_since(self.anchor.0));
        (self.clock)()
            .zip(expected)
            .is_some_and(|(wall, expected)| wall.abs_diff(expected) <= Duration::from_secs(5))
    }

    pub(super) fn representable(&self, now: Instant, at: Instant) -> bool {
        self.trustworthy(now)
            && (self.clock)()
                .and_then(nanos)
                .and_then(|utc| utc.checked_add(nanos(at.saturating_duration_since(now))?))
                .is_some()
    }

    pub(super) fn record(
        &mut self,
        scope: Scope,
        gap: bool,
        now: Instant,
        at: Option<Instant>,
    ) -> bool {
        if !self.entries.contains_key(&(scope, gap)) && self.entries.len() >= MAX_KEYS - 1 {
            return false;
        }
        let utc = self
            .trustworthy(now)
            .then(|| (self.clock)().and_then(nanos))
            .flatten();
        let until = at.and_then(|end| utc?.checked_add(nanos(end.saturating_duration_since(now))?));
        let stamp = Stamp {
            scope,
            gap,
            received_ns: utc.unwrap_or(0),
            not_before_ns: until,
        };
        self.entries.insert((scope, gap), (stamp, until.and(at)));
        self.changed();
        if !gap {
            let ack = *self.saved.borrow();
            self.committing.retain(|_, revision| *revision > ack);
            self.committing.insert(scope, *self.changes.borrow());
        }
        true
    }

    pub(super) fn collapse(&mut self, until: Option<Instant>, now: Instant) -> Option<Instant> {
        let latest = self
            .entries
            .values()
            .fold(until, |end, (_, at)| end.zip(*at).map(|(a, b)| a.max(b)));
        self.entries.clear();
        self.committing.clear();
        self.record(Scope::All, false, now, latest);
        latest
    }

    fn prune(&mut self, now: Instant) {
        let old = self.entries.len();
        self.entries
            .retain(|_, (_, at)| at.is_none_or(|at| at > now));
        if self.entries.len() != old {
            self.changed();
        }
    }
}

impl Gate {
    pub(in crate::hub) async fn load(&self, dir: &Path) {
        self.restore(
            dir,
            Arc::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()
            }),
        )
        .await;
    }

    pub(super) async fn restore(&self, dir: &Path, clock: Clock) {
        let path = dir.to_owned();
        let loaded = tokio::task::spawn_blocking(move || load(&path)).await;
        let (Ok(Ok(entries)), Some(wall)) = (loaded, clock().and_then(nanos)) else {
            self.state().fail();
            return;
        };
        let now = Instant::now();
        let (changes, rx) = watch::channel(0);
        let (ack, saved) = watch::channel(0);
        let mut ledger = Ledger {
            clock,
            anchor: (now, Duration::from_nanos(wall)),
            entries: HashMap::new(),
            changes,
            saved,
            committing: HashMap::new(),
        };
        {
            let mut state = self.state();
            for stamp in entries {
                let at = stamp
                    .not_before_ns
                    .and_then(|ns| now.checked_add(Duration::from_nanos(ns.saturating_sub(wall))));
                // A boot before a recorded receipt cannot trust the clock.
                // Hold every operation at least until that receipt; never
                // replace the original expiration with a fresh relative wait.
                if stamp.received_ns > wall {
                    state.extend(
                        Scope::All,
                        now.checked_add(Duration::from_nanos(stamp.received_ns - wall)),
                    );
                    tracing::error!("Telegram clock precedes a recorded receipt; requests held");
                }
                ledger.entries.insert((stamp.scope, stamp.gap), (stamp, at));
                if stamp.gap {
                    state.gaps.insert(stamp.scope, at);
                } else {
                    state.extend(stamp.scope, at);
                }
            }
            ledger.prune(now);
            // No Telegram call, even a bot-level one, before proving that
            // this directory can hold an atomic snapshot and a dirty marker.
            ledger.changed();
            state.store = Some(ledger);
            state.prune(now);
        }
        tokio::spawn(writer(
            Arc::downgrade(&self.shared),
            dir.to_owned(),
            rx,
            ack,
        ));
        self.flush().await;
    }

    pub(in crate::hub) async fn flush(&self) {
        let (revision, mut saved) = {
            let state = self.state();
            let Some(store) = &state.store else {
                return;
            };
            let revision = *store.changes.borrow();
            (revision, store.saved.clone())
        };
        if saved.wait_for(|ack| *ack >= revision).await.is_err() {
            self.state().fail();
        }
    }
}

async fn writer(
    shared: Weak<Mutex<State>>,
    dir: PathBuf,
    mut changes: watch::Receiver<u64>,
    ack: watch::Sender<u64>,
) {
    loop {
        let (revision, snapshot, next) = {
            let Some(shared) = shared.upgrade() else {
                return;
            };
            let mut state = shared.lock().unwrap_or_else(PoisonError::into_inner);
            let now = Instant::now();
            state.prune(now);
            let idle = state.idle.values().copied().min();
            let store = state.store.as_mut().expect("writer started after restore");
            store.prune(now);
            let revision = *changes.borrow_and_update();
            let snapshot = (revision > *ack.borrow())
                .then(|| store.entries.values().map(|(stamp, _)| *stamp).collect());
            let next = store
                .entries
                .values()
                .filter_map(|(_, at)| *at)
                .chain(idle)
                .min();
            (revision, snapshot, next)
        };
        if let Some(entries) = snapshot {
            let path = dir.clone();
            if !matches!(
                tokio::task::spawn_blocking(move || save(&path, entries, revision)).await,
                Ok(Ok(()))
            ) {
                if let Some(shared) = shared.upgrade() {
                    shared.lock().unwrap_or_else(PoisonError::into_inner).fail();
                }
                return;
            }
            ack.send_replace(revision);
            continue;
        }
        tokio::select! {
            result = changes.changed() => if result.is_err() { return; },
            () = async { match next { Some(at) => sleep_until(at).await, None => std::future::pending().await } } => {}
        }
    }
}
