//! Private downloadable attachments of one selected session (TASK-128).
//! Sans IO: the client owns time and request ids; frames are produced here
//! and decoded in `client.rs`.

use std::collections::HashMap;

use sha2::{Digest, Sha256};

use crate::proto::{
    self, AttachmentEntry, AttachmentFailure, AttachmentKind, CAP_ATTACHMENTS, FrontMsg,
    HubFrontMsg, TelegramFileState,
};

/// Most attachments shown for one selected session.
const MAX_ENTRIES: usize = 256;
/// Most finished results kept for one-block pickup.
const MAX_RESULTS: usize = 32;
/// Most total bytes held by finished results: one maximal download. Older
/// results are evicted whole, so a result never sits over the byte cap.
const MAX_RESULT_BYTES: usize = proto::MAX_FRONT_FILE as usize;
/// Most disappeared ids remembered without metadata.
const MAX_MISSING: usize = 64;
/// One download may take at most this long without a block.
pub const DOWNLOAD_TIMEOUT_MS: u64 = 30_000;

/// One downloadable attachment as the UI sees it (sanitized again here).
#[derive(Clone, PartialEq, Eq)]
pub struct AttachmentView {
    pub id: String,
    pub index: u32,
    pub group: Option<u32>,
    pub name: String,
    pub size: u64,
    pub caption: Option<String>,
    pub kind: AttachmentKind,
    pub sha256: String,
    pub remaining_ms: u64,
    pub telegram: TelegramFileState,
}

impl std::fmt::Debug for AttachmentView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AttachmentView")
            .field("id_len", &self.id.len())
            .field("index", &self.index)
            .field("size", &self.size)
            .field("kind", &self.kind)
            .field("remaining_ms", &self.remaining_ms)
            .field("telegram", &self.telegram)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for AttachmentOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ready { id, bytes, .. } => f
                .debug_struct("Ready")
                .field("id_len", &id.len())
                .field("bytes", &bytes.len())
                .finish_non_exhaustive(),
            Self::Failed { id, why } => f
                .debug_struct("Failed")
                .field("id_len", &id.len())
                .field("why", why)
                .finish(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentFailureKind {
    Unavailable,
    Busy,
    Invalid,
    HashMismatch,
    Timeout,
    Cancelled,
    CapabilityLost,
}

impl AttachmentFailureKind {
    fn from_wire(why: AttachmentFailure) -> Self {
        match why {
            AttachmentFailure::Unavailable | AttachmentFailure::Other => Self::Unavailable,
            AttachmentFailure::Busy => Self::Busy,
            AttachmentFailure::Invalid => Self::Invalid,
        }
    }
}

/// The one-shot outcome of a download by attachment id.
#[derive(Clone, PartialEq, Eq)]
pub enum AttachmentOutcome {
    Ready {
        id: String,
        name: String,
        bytes: Vec<u8>,
    },
    Failed {
        id: String,
        why: AttachmentFailureKind,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentProgress {
    pub id: String,
    pub received: u64,
    pub size: u64,
}

struct Download {
    session: String,
    id: String,
    name: String,
    size: u64,
    sha256: String,
    offset: u64,
    buffer: Vec<u8>,
    hasher: Sha256,
    req: u64,
    watch_req: u64,
    deadline: u64,
}

struct HeldFrame {
    req: u64,
    epoch: u64,
    seq: u64,
    revision: u64,
    session: String,
    entries: Vec<AttachmentEntry>,
}

#[derive(Default)]
pub(crate) struct Attachments {
    capable: bool,
    selected: Option<String>,
    watch_req: u64,
    sent_watch: Option<u64>,
    epoch: Option<u64>,
    revision: u64,
    entries: Vec<AttachmentView>,
    missing: Vec<String>,
    pending: Option<HeldFrame>,
    download: Option<Download>,
    results: Vec<AttachmentOutcome>,
}

impl Attachments {
    pub(crate) fn capable(&self) -> bool {
        self.capable
    }

    pub(crate) fn selected(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    pub(crate) fn entries(&self) -> &[AttachmentView] {
        &self.entries
    }

    pub(crate) fn missing(&self) -> &[String] {
        &self.missing
    }

    pub(crate) fn progress(&self) -> Option<AttachmentProgress> {
        self.download.as_ref().map(|download| AttachmentProgress {
            id: download.id.clone(),
            received: download.buffer.len() as u64,
            size: download.size,
        })
    }

    pub(crate) fn result(&self, id: &str) -> Option<&AttachmentOutcome> {
        self.results.iter().find(|result| match result {
            AttachmentOutcome::Ready { id: rid, .. }
            | AttachmentOutcome::Failed { id: rid, .. } => rid == id,
        })
    }

    pub(crate) fn take_result(&mut self, id: &str) -> Option<AttachmentOutcome> {
        let at = self.results.iter().position(|result| match result {
            AttachmentOutcome::Ready { id: rid, .. }
            | AttachmentOutcome::Failed { id: rid, .. } => rid == id,
        })?;
        Some(self.results.remove(at))
    }

    pub(crate) fn wake(&self) -> Option<u64> {
        self.download.as_ref().map(|download| download.deadline)
    }

    pub(crate) fn attached(&mut self, caps: &[String]) {
        self.capable = caps.iter().any(|cap| cap == CAP_ATTACHMENTS);
        if !self.capable {
            self.clear_private();
            self.selected = None;
        }
    }

    /// Link went down: private data, pending reads and finished buffers are
    /// gone; the selected session stays so a snapshot or replay resumes it.
    pub(crate) fn disconnected(&mut self) {
        self.capable = false;
        self.sent_watch = None;
        self.epoch = None;
        self.revision = 0;
        self.clear_private();
    }

    /// A resync starts over: private data, pending reads and ready buffers
    /// go; the selection stays for the full list after the snapshot.
    pub(crate) fn resync(&mut self) {
        self.clear_private();
        self.sent_watch = None;
        self.epoch = None;
        self.revision = 0;
    }

    /// Account forgotten or rights lost.
    pub(crate) fn clear_account(&mut self) {
        self.capable = false;
        self.selected = None;
        self.watch_req = 0;
        self.sent_watch = None;
        self.epoch = None;
        self.revision = 0;
        self.clear_private();
    }

    fn clear_private(&mut self) {
        self.entries.clear();
        self.missing.clear();
        self.pending = None;
        self.download = None;
        self.results.clear();
    }

    fn fail_download(&mut self, why: AttachmentFailureKind) {
        if let Some(download) = self.download.take() {
            self.push_result(AttachmentOutcome::Failed {
                id: download.id,
                why,
            });
        }
    }

    fn push_result(&mut self, result: AttachmentOutcome) {
        push_bounded(&mut self.results, result);
    }

    /// Selects `session` and returns the watch frame, or `None` when the
    /// capability or session root is not available.
    pub(crate) fn select(
        &mut self,
        session: &str,
        req: u64,
        fleet: &crate::Fleet,
        now: u64,
    ) -> Option<FrontMsg> {
        self.tick(now);
        if !self.capable || !is_root_current(fleet, session) {
            let watch = self.sent_watch.take();
            self.clear_private();
            self.selected = None;
            self.epoch = None;
            self.revision = 0;
            return if self.capable {
                watch.map(|old| FrontMsg::UnwatchAttachments { req: old })
            } else {
                None
            };
        }
        self.clear_private();
        self.selected = Some(session.to_owned());
        self.watch_req = req;
        self.sent_watch = Some(req);
        self.epoch = None;
        self.revision = 0;
        Some(FrontMsg::WatchAttachments {
            req,
            session: session.to_owned(),
        })
    }

    pub(crate) fn unwatch(&mut self, req: u64, fleet: &crate::Fleet, now: u64) -> Option<FrontMsg> {
        self.tick(now);
        let watch = self.sent_watch.take();
        self.clear_private();
        self.selected = None;
        self.epoch = None;
        self.revision = 0;
        let _ = fleet;
        if !self.capable {
            return None;
        }
        // The hub drops the subscription of the watch it was sent, not of
        // the fresh request id of this command.
        Some(FrontMsg::UnwatchAttachments {
            req: watch.unwrap_or(req),
        })
    }

    /// After an attached, snapshot or replay: watch the selected root once
    /// more to get a full replacement (never resume a download).
    pub(crate) fn resume(&mut self, fleet: &crate::Fleet, req: u64, now: u64) -> Option<FrontMsg> {
        self.tick(now);
        if !self.capable {
            return None;
        }
        let session = self.selected.clone()?;
        if !is_root_current(fleet, &session) {
            self.clear_private();
            self.selected = None;
            return None;
        }
        self.fail_download(AttachmentFailureKind::Unavailable);
        self.entries.clear();
        self.missing.clear();
        self.pending = None;
        self.watch_req = req;
        self.sent_watch = Some(req);
        self.epoch = None;
        self.revision = 0;
        Some(FrontMsg::WatchAttachments { req, session })
    }

    /// Starts (or ignores a duplicate of) a download; returns the first
    /// read frame. A second press while the same download runs returns
    /// `None` and creates no second buffer.
    pub(crate) fn start_download(
        &mut self,
        session: &str,
        id: &str,
        req: u64,
        fleet: &crate::Fleet,
        now: u64,
    ) -> Option<FrontMsg> {
        self.tick(now);
        if !self.capable || self.selected.as_deref() != Some(session) {
            return None;
        }
        if self
            .download
            .as_ref()
            .is_some_and(|download| download.id == id)
        {
            return None;
        }
        if !is_root_current(fleet, session) {
            self.clear_private();
            self.selected = None;
            return None;
        }
        let entry = self.entries.iter().find(|entry| entry.id == id).cloned()?;
        if entry.size == 0 || entry.size > proto::MAX_FRONT_FILE {
            self.push_result(AttachmentOutcome::Failed {
                id: id.to_owned(),
                why: AttachmentFailureKind::Invalid,
            });
            return None;
        }
        if self.download.is_some() {
            self.fail_download(AttachmentFailureKind::Cancelled);
        }
        let watch_req = self.sent_watch?;
        let mut buffer = Vec::new();
        if buffer.try_reserve_exact(entry.size as usize).is_err() {
            self.push_result(AttachmentOutcome::Failed {
                id: id.to_owned(),
                why: AttachmentFailureKind::Unavailable,
            });
            return None;
        }
        self.download = Some(Download {
            session: session.to_owned(),
            id: id.to_owned(),
            name: entry.name,
            size: entry.size,
            sha256: entry.sha256,
            offset: 0,
            buffer,
            hasher: Sha256::new(),
            req,
            watch_req,
            deadline: now.saturating_add(DOWNLOAD_TIMEOUT_MS),
        });
        Some(FrontMsg::ReadAttachment {
            req,
            session: session.to_owned(),
            id: id.to_owned(),
            offset: 0,
            watch_req,
        })
    }

    pub(crate) fn cancel_download(&mut self) {
        if let Some(download) = self.download.take() {
            self.push_result(AttachmentOutcome::Failed {
                id: download.id,
                why: AttachmentFailureKind::Cancelled,
            });
        }
    }

    pub(crate) fn tick(&mut self, now: u64) -> bool {
        if self
            .download
            .as_ref()
            .is_some_and(|download| now >= download.deadline)
        {
            self.fail_download(AttachmentFailureKind::Timeout);
            return true;
        }
        false
    }

    /// Applies a hub `attachments` replacement when its cursor is reached
    /// by the fleet; a frame ahead of the fleet is held (at most one).
    pub(crate) fn on_attachments(&mut self, msg: HubFrontMsg, fleet: &crate::Fleet, now: u64) {
        let HubFrontMsg::Attachments {
            req,
            cursor,
            revision,
            session,
            entries,
        } = msg
        else {
            return;
        };
        self.tick(now);
        if !self.capable
            || self.sent_watch != Some(req)
            || self.selected.as_deref() != Some(session.as_str())
        {
            return;
        }
        if !is_root_current(fleet, &session) {
            self.clear_private();
            return;
        }
        let Some(current) = fleet.cursor() else {
            self.hold(HeldFrame {
                req,
                epoch: cursor.epoch,
                seq: cursor.seq,
                revision,
                session,
                entries,
            });
            return;
        };
        if current.epoch != cursor.epoch {
            return;
        }
        if current.seq < cursor.seq {
            self.hold(HeldFrame {
                req,
                epoch: cursor.epoch,
                seq: cursor.seq,
                revision,
                session,
                entries,
            });
            return;
        }
        self.apply(HeldFrame {
            req,
            epoch: cursor.epoch,
            seq: cursor.seq,
            revision,
            session,
            entries,
        });
    }

    fn hold(&mut self, frame: HeldFrame) {
        let replace = self.pending.as_ref().is_none_or(|old| {
            frame.epoch > old.epoch
                || (frame.epoch == old.epoch && frame.seq > old.seq)
                || (frame.epoch == old.epoch
                    && frame.seq == old.seq
                    && frame.revision > old.revision)
        });
        if replace {
            self.pending = Some(frame);
        }
    }

    /// After a fleet event or snapshot, apply a held replacement if its
    /// cursor is now reached.
    pub(crate) fn flush(&mut self, fleet: &crate::Fleet) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        let Some(current) = fleet.cursor() else {
            self.pending = Some(pending);
            return;
        };
        if current.epoch != pending.epoch {
            return;
        }
        if current.seq < pending.seq {
            self.pending = Some(pending);
            return;
        }
        if !is_root_current(fleet, &pending.session) {
            self.clear_private();
            return;
        }
        self.apply(pending);
    }

    /// The selected session must still be the root of its slot (or the
    /// fleet must still know it after an end); otherwise clear it and
    /// return the watch request to cancel.
    pub(crate) fn fleet_changed(&mut self, fleet: &crate::Fleet) -> Option<u64> {
        if let Some(session) = self.selected.clone() {
            if !is_root_current(fleet, &session) {
                let old = self.sent_watch.take().or(Some(self.watch_req));
                self.clear_private();
                self.selected = None;
                self.epoch = None;
                self.revision = 0;
                return old;
            }
            self.flush(fleet);
        }
        None
    }

    fn apply(&mut self, frame: HeldFrame) {
        if frame.req != self.watch_req
            || self.selected.as_deref() != Some(frame.session.as_str())
            || self.epoch.is_some_and(|epoch| epoch != frame.epoch)
            || frame.revision <= self.revision
        {
            return;
        }
        self.epoch = Some(frame.epoch);
        self.revision = frame.revision;
        let mut fresh = Vec::new();
        let mut seen = HashMap::new();
        for raw in frame.entries {
            if fresh.len() >= MAX_ENTRIES {
                break;
            }
            let Some(view) = sanitize_entry(&raw) else {
                continue;
            };
            if seen.insert(view.id.clone(), ()).is_some() {
                continue;
            }
            fresh.push(view);
        }
        let fresh_ids: HashMap<&str, &AttachmentView> = fresh
            .iter()
            .map(|entry| (entry.id.as_str(), entry))
            .collect();
        let vanished: Vec<String> = self
            .entries
            .iter()
            .filter(|old| !fresh_ids.contains_key(old.id.as_str()))
            .map(|old| old.id.clone())
            .collect();
        for id in vanished {
            if !self.missing.iter().any(|known| known == &id) {
                if self.missing.len() >= MAX_MISSING {
                    self.missing.remove(0);
                }
                self.missing.push(id.clone());
            }
            if self
                .download
                .as_ref()
                .is_some_and(|download| download.id == id)
            {
                self.fail_download(AttachmentFailureKind::Unavailable);
            }
            self.results.retain(|result| match result {
                AttachmentOutcome::Ready { id: rid, .. }
                | AttachmentOutcome::Failed { id: rid, .. } => rid != &id,
            });
        }
        if let Some(download) = &self.download
            && let Some(entry) = fresh_ids.get(download.id.as_str())
            && (entry.size != download.size || entry.sha256 != download.sha256)
        {
            self.fail_download(AttachmentFailureKind::Unavailable);
        }
        self.missing
            .retain(|id| !fresh_ids.contains_key(id.as_str()));
        self.entries = fresh;
    }

    /// One block from `attachment_chunk`. Returns the next read frame when
    /// more bytes are needed. A stale request is ignored; a wrong answer to
    /// the current request fails the download.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn on_chunk(
        &mut self,
        req: u64,
        session: &str,
        id: &str,
        offset: u64,
        data: &str,
        now: u64,
        next_req: &mut u64,
    ) -> Option<FrontMsg> {
        let Some(download) = &mut self.download else {
            return None;
        };
        if download.req != req {
            return None;
        }
        download.deadline = now.saturating_add(DOWNLOAD_TIMEOUT_MS);
        if download.session != session || download.id != id || download.offset != offset {
            self.fail_download(AttachmentFailureKind::Invalid);
            return None;
        }
        let Some(bytes) = proto::file_chunk_bytes(data) else {
            self.fail_download(AttachmentFailureKind::Invalid);
            return None;
        };
        if download
            .offset
            .checked_add(bytes.len() as u64)
            .is_none_or(|end| end > download.size)
        {
            self.fail_download(AttachmentFailureKind::Invalid);
            return None;
        }
        if download.buffer.len() + bytes.len() > download.buffer.capacity()
            && download.buffer.try_reserve(bytes.len()).is_err()
        {
            self.fail_download(AttachmentFailureKind::Unavailable);
            return None;
        }
        download.buffer.extend_from_slice(&bytes);
        download.hasher.update(&bytes);
        download.offset += bytes.len() as u64;
        let complete = download.offset == download.size;
        if !complete {
            *next_req = next_req.wrapping_add(1);
            let req = *next_req;
            let offset = download.offset;
            let session = download.session.clone();
            let id = download.id.clone();
            let watch_req = download.watch_req;
            download.req = req;
            return Some(FrontMsg::ReadAttachment {
                req,
                session,
                id,
                offset,
                watch_req,
            });
        }
        let download = self.download.take()?;
        let digest = download.hasher.finalize();
        let sha: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        if sha != download.sha256 {
            self.push_result(AttachmentOutcome::Failed {
                id: download.id,
                why: AttachmentFailureKind::HashMismatch,
            });
            return None;
        }
        self.push_result(AttachmentOutcome::Ready {
            id: download.id,
            name: download.name,
            bytes: download.buffer,
        });
        None
    }

    pub(crate) fn on_failed(&mut self, req: u64, why: AttachmentFailure) {
        if self
            .download
            .as_ref()
            .is_some_and(|download| download.req == req)
        {
            self.fail_download(AttachmentFailureKind::from_wire(why));
        }
    }
}

/// Keeps the newest finished results within both the count and total byte
/// caps, evicting the oldest whole results first.
pub(crate) fn push_bounded(results: &mut Vec<AttachmentOutcome>, result: AttachmentOutcome) {
    let bytes = |result: &AttachmentOutcome| match result {
        AttachmentOutcome::Ready { bytes, .. } => bytes.len(),
        AttachmentOutcome::Failed { .. } => 0,
    };
    let incoming = bytes(&result);
    let mut total: usize = results.iter().map(bytes).sum();
    while !results.is_empty()
        && (results.len() >= MAX_RESULTS || total.saturating_add(incoming) > MAX_RESULT_BYTES)
    {
        let old = results.remove(0);
        total = total.saturating_sub(bytes(&old));
    }
    results.push(result);
}

fn is_root_current(fleet: &crate::Fleet, session: &str) -> bool {
    let Some(view) = fleet.sessions.get(session) else {
        return false;
    };
    fleet
        .slots
        .values()
        .any(|slot| slot.slot == view.slot && slot.current_session.as_deref() == Some(session))
}

fn sanitize_entry(raw: &AttachmentEntry) -> Option<AttachmentView> {
    if !raw.available || raw.id.is_empty() || raw.id.len() > 64 {
        return None;
    }
    if raw.size == 0 || raw.size > proto::MAX_FRONT_FILE {
        return None;
    }
    if raw.sha256.len() != 64
        || !raw
            .sha256
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return None;
    }
    let name = safe_name(&raw.name);
    let caption = raw.caption.as_deref().and_then(sanitize_caption);
    Some(AttachmentView {
        id: raw.id.clone(),
        index: raw.index,
        group: raw.group,
        name,
        size: raw.size,
        caption,
        kind: raw.kind,
        sha256: raw.sha256.clone(),
        remaining_ms: raw.remaining_ms,
        telegram: raw.telegram,
    })
}

/// The client checks the filename hint once more: one pathless component,
/// no control/bidi, bounded, dangerous active extensions become `.bin`
/// (`.md` stays).
pub fn safe_name(raw: &str) -> String {
    let last = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let clean: String = last
        .chars()
        .map(|c| {
            if c.is_control()
                || matches!(
                    c,
                    '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
                        | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
                )
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = clean.trim_matches(|c: char| c == '.' || c.is_whitespace());
    let mut name = if trimmed.is_empty() {
        "file".to_owned()
    } else {
        trimmed.to_owned()
    };
    const EXTS: &[&str] = &[
        "html", "htm", "xhtml", "svg", "xml", "js", "mjs", "cjs", "exe", "com", "bat", "cmd",
        "ps1", "psm1", "sh", "bash", "zsh", "scr", "pif", "jar", "msi", "vbs", "vbe", "wsf", "wsh",
        "lnk", "url", "hta", "cpl", "dll", "apk", "app", "pkg", "dmg", "reg", "inf", "swf", "php",
        "phtml", "jsp", "asp", "aspx", "cgi", "pl", "py", "rb", "desktop",
    ];
    let lower = name.to_ascii_lowercase();
    let ext = lower.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("");
    if EXTS.contains(&ext) {
        let stem = name
            .rsplit_once('.')
            .map(|(stem, _)| stem.to_owned())
            .unwrap_or_else(|| name.clone());
        name = format!("{stem}.bin");
    }
    if name.len() > 120 {
        let mut cut = 119;
        while cut > 0 && !name.is_char_boundary(cut) {
            cut -= 1;
        }
        let ext = name
            .rfind('.')
            .filter(|dot| *dot > 0 && name.len() - *dot <= 16)
            .map(|dot| name[dot..].to_owned())
            .unwrap_or_default();
        let room = 120usize.saturating_sub(ext.len());
        let mut stem_cut = room.min(name.len());
        while stem_cut > 0 && !name.is_char_boundary(stem_cut) {
            stem_cut -= 1;
        }
        let stem = name[..stem_cut].trim_matches(|c: char| c == '.' || c.is_whitespace());
        name = format!("{stem}{ext}");
        if name.len() > 120 {
            let mut cut = 120;
            while cut > 0 && !name.is_char_boundary(cut) {
                cut -= 1;
            }
            name.truncate(cut);
        }
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let mut chars = stem.chars();
    let head: String = chars.by_ref().take(3).collect();
    let tail: Vec<char> = chars.collect();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((head == "COM" || head == "LPT")
            && matches!(tail.as_slice(), [digit] if digit.is_ascii_digit() || matches!(digit, '¹' | '²' | '³')));
    if reserved {
        name.insert(0, '_');
    }
    name
}

fn sanitize_caption(raw: &str) -> Option<String> {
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
        let hidden = word.contains("://")
            || word.contains('/')
            || word.contains('\\')
            || (word.contains('@') && word.contains('.'))
            || word.starts_with('~');
        if hidden {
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
    if out.len() > 512 {
        let mut cut = 511;
        while cut > 0 && !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out.push('…');
    }
    (!out.is_empty()).then_some(out)
}
