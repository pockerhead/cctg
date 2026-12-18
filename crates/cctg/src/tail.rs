//! Agent side of the live transcript stream (TASK-016): one `transcript_read`
//! from the hub becomes one `transcript_chunk`.
//!
//! The agent runs on the device that writes the transcript, so the hub never
//! reads files over the network. The hub owns the offsets; the agent only
//! reads what it is asked, complete lines only: a last line without its
//! newline may still be being written and is left for the next read. Each
//! line becomes its [`transcript::stream_events`]; lines without events are
//! passed over but still move `to`. [`read_items`] reads the same lines
//! into a page of neutral items (TASK-100) for a `session_read`.
//! [`read_items_at`] also pages back (`PageAt::Before`) and reads a
//! subagent's `<session>/subagents/agent-<id>.jsonl` (TASK-102).
//!
//! Only a transcript in the agent's own project folder is opened
//! ([`OwnProject`]: `<CLAUDE_CONFIG_DIR|~/.claude>/projects/<project>` of
//! its claude session): `<project>/<session_id>.jsonl`, a path the agent
//! builds from the session id alone (the `path` of a `transcript_read` is
//! never opened) and checks on the canonical path (no symlink or junction
//! way out). Any session id in that folder is served (after `/clear` the id
//! changes, the folder does not); another project's sessions never are
//! (TASK-034 decision 12: the hub may run on another machine). The folder
//! follows the session's transcript: Claude Code moves it into the project
//! folder of a worktree on `EnterWorktree` (and of a new folder on `/cd`)
//! and back on `ExitWorktree` (TASK-093).

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use transcript::{ChannelPlace, StreamEvent};

use crate::wire::{AgentMsg, StreamItem, StreamLine};

pub(crate) mod tasks;

/// File bytes looked at for one chunk; more waits for the next read.
pub const MAX_CHUNK_BYTES: u64 = 4 << 20;
/// Lines with events in one chunk.
pub const MAX_CHUNK_LINES: usize = 64;
/// Items in one chunk.
pub const MAX_CHUNK_ITEMS: usize = 256;
/// Weight of one chunk's items ([`item_len`]): bytes of text plus
/// [`ITEM_OVERHEAD`] each. Even with every byte escaped as `\u00XX` the link
/// line stays under `wire::MAX_LINE`.
pub const MAX_CHUNK_TEXT: usize = 128 << 10;
const ITEM_OVERHEAD: usize = 32;
/// One prompt or note; the hub splits long ones for Telegram.
pub const MAX_ITEM_TEXT: usize = 16 << 10;
/// A tool call id longer than this is not a real one; its item is dropped.
pub const MAX_ID: usize = 256;
/// A longer line is passed over whole: it is a huge tool result, never a
/// line the stream shows.
pub const MAX_RECORD: u64 = 64 << 20;

/// `<CLAUDE_CONFIG_DIR>/projects`, or `~/.claude/projects` without it: the
/// only directory whose transcripts this device's agent reads.
pub fn projects_root() -> Option<PathBuf> {
    crate::sandbox::claude_config_dir(&|name| std::env::var(name).ok())
        .map(|config| config.join("projects"))
}

/// Claude Code keeps a longer project folder name to this many characters
/// and adds `-<hash>`.
const MAX_FOLDER_NAME: usize = 200;

/// The agent's own project folder `<projects root>/<project>` (TASK-034
/// decision 12): where Claude Code keeps the transcript of the agent's claude
/// session (its env `CLAUDE_CODE_SESSION_ID`). Found, not computed: the
/// folder that holds `<session id>.jsonl` ([`Self::folder`]), kept while it
/// holds the session's transcript and looked for again when it does not:
/// Claude Code moves the transcript into the project folder of a worktree on
/// `EnterWorktree` (and of a new folder on `/cd`) and back on `ExitWorktree`
/// (TASK-093). Until it is found Claude Code's names for the cwd
/// ([`project_folder_name`] of the resolved and the given cwd) stand in,
/// never kept: they serve a session that `/clear`ed before its first record,
/// whose env id never gets a transcript.
#[derive(Debug)]
pub struct OwnProject {
    root: PathBuf,
    session_id: String,
    by_cwd: Vec<PathBuf>,
    found: Mutex<Found>,
}

/// The folder found last, and when the projects root was last searched in
/// vain while it was kept.
#[derive(Debug, Default)]
struct Found {
    folder: Option<PathBuf>,
    missed: Option<Instant>,
}

/// A kept folder that lost the session's transcript is not searched for
/// again more often than this: a transcript that is gone or in two folders
/// would otherwise list the projects root on every read (TASK-093).
const RESEARCH_EVERY: Duration = Duration::from_secs(5);

impl OwnProject {
    /// Under the projects directory `root`, for the claude session
    /// `session_id` started in `cwd`. `None` without a plain session id: the
    /// agent then reads nothing. Blocking: it resolves `cwd`.
    pub fn new(root: PathBuf, session_id: Option<&str>, cwd: Option<&str>) -> Option<Self> {
        let session_id = session_id.filter(|id| is_plain_session_id(id))?.to_owned();
        let mut by_cwd = Vec::new();
        if let Some(cwd) = cwd.filter(|cwd| !cwd.is_empty()) {
            // Claude Code names the folder after the resolved cwd; the given
            // spelling comes second (the case of a drive letter changes the
            // hash of a long name).
            for spelling in [crate::device::canonical_cwd(cwd), cwd.to_owned()] {
                let folder = root.join(project_folder_name(&spelling));
                if !by_cwd.contains(&folder) {
                    by_cwd.push(folder);
                }
            }
        }
        Some(Self {
            root,
            session_id,
            by_cwd,
            found: Mutex::default(),
        })
    }

    /// A folder known already (tests), kept from the start.
    pub fn at(folder: PathBuf) -> Self {
        let root = folder.parent().map(Path::to_path_buf).unwrap_or_default();
        Self {
            root,
            session_id: String::new(),
            by_cwd: Vec::new(),
            found: Mutex::new(Found {
                folder: Some(folder),
                missed: None,
            }),
        }
    }

    /// The folder to read from now: the one that holds the session's
    /// transcript (kept while it holds it, looked for again when it does
    /// not, at most every [`RESEARCH_EVERY`]), else the last one found, else
    /// an existing folder named after the cwd, else none. Blocking: it may
    /// list the projects root.
    pub fn folder(&self) -> Option<PathBuf> {
        let (kept, missed) = {
            let found = self.found();
            (found.folder.clone(), found.missed)
        };
        let file = format!("{}.jsonl", self.session_id);
        let holds = |folder: &Path| folder.join(&file).is_file();
        if let Some(kept) = &kept
            && (self.session_id.is_empty()
                || holds(kept)
                || missed.is_some_and(|at| at.elapsed() < RESEARCH_EVERY))
        {
            return Some(kept.clone());
        }
        let found = self
            .by_cwd
            .iter()
            .find(|folder| holds(folder))
            .cloned()
            .or_else(|| {
                let mut holding = std::fs::read_dir(&self.root)
                    .ok()?
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|folder| holds(folder));
                let first = holding.next()?;
                // Claude Code's own lookup gives up on an id in two folders.
                holding.next().is_none().then_some(first)
            });
        match (found, kept) {
            (Some(found), _) => {
                *self.found() = Found {
                    folder: Some(found.clone()),
                    missed: None,
                };
                Some(found)
            }
            // Being moved, gone or in two folders: the last folder stays.
            (None, Some(kept)) => {
                self.found().missed = Some(Instant::now());
                Some(kept)
            }
            (None, None) => self.by_cwd.iter().find(|folder| folder.is_dir()).cloned(),
        }
    }

    /// The lock is held only to read or write [`Found`], never while the
    /// disk is searched.
    fn found(&self) -> std::sync::MutexGuard<'_, Found> {
        self.found.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Opens `<folder>/<parts>` only when the folder sits right in the
    /// projects root, the canonical path is exactly `<canonical
    /// folder>/<parts>` (no link, `..` or other spelling on the way) and it
    /// is a file. `parts` are plain names (session and agent ids checked by
    /// the caller): the agent builds every path itself and never opens one
    /// the hub sent. Blocking.
    pub(crate) fn open(&self, parts: &[&str]) -> Option<File> {
        let folder = self.folder()?;
        let own = std::fs::canonicalize(&folder).ok()?;
        let root = std::fs::canonicalize(&self.root).ok()?;
        if own.parent() != Some(root.as_path()) {
            return None;
        }
        let (mut path, mut want) = (folder, own);
        for part in parts {
            path.push(part);
            want.push(part);
        }
        if std::fs::canonicalize(&path).ok()? != want {
            return None;
        }
        let file = File::open(&want).ok()?;
        file.metadata().ok()?.is_file().then_some(file)
    }
}

/// Claude Code's project folder name for a working folder (its `dx`, read
/// from the 2.1.28x binary in TASK-034): every UTF-16 unit that is not an
/// ASCII letter or digit becomes `-` (`C:\Users\a_b` is `C--Users-a-b`); a
/// name longer than 200 keeps its first 200 characters plus `-<hash>`.
pub fn project_folder_name(cwd: &str) -> String {
    let name: String = cwd
        .encode_utf16()
        .map(|unit| match char::from_u32(u32::from(unit)) {
            Some(c) if c.is_ascii_alphanumeric() => c,
            _ => '-',
        })
        .collect();
    if name.len() <= MAX_FOLDER_NAME {
        return name;
    }
    let hash = base36(js_hash(cwd).unsigned_abs());
    format!("{}-{hash}", &name[..MAX_FOLDER_NAME])
}

/// JavaScript's `h = (h << 5) - h + s.charCodeAt(i) | 0` over the UTF-16
/// units of `text`.
fn js_hash(text: &str) -> i32 {
    text.encode_utf16().fold(0, |hash: i32, unit| {
        hash.wrapping_shl(5)
            .wrapping_sub(hash)
            .wrapping_add(i32::from(unit))
    })
}

/// JavaScript's `n.toString(36)`.
fn base36(mut n: u32) -> String {
    let mut digits = Vec::new();
    loop {
        digits.extend(char::from_digit(n % 36, 36));
        n /= 36;
        if n == 0 {
            return digits.into_iter().rev().collect();
        }
    }
}

/// Reads the chunk the hub asked for from `<own folder>/<session_id>.jsonl`
/// ([`open_transcript`]; the hub's `path` is never used). Never fails: a
/// file that cannot be opened is `missing`, a read error ends the chunk
/// where it happened.
pub fn read_chunk(project: Option<&OwnProject>, session_id: &str, from: Option<u64>) -> AgentMsg {
    let asked = from.unwrap_or(0);
    let empty = |missing: bool, reset: bool| AgentMsg::TranscriptChunk {
        session_id: session_id.to_owned(),
        from: asked,
        to: asked,
        lines: Vec::new(),
        missing,
        more: false,
        reset,
    };
    let Some(mut file) = project.and_then(|project| open_transcript(project, session_id)) else {
        return empty(true, false);
    };
    let len = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    let start = match from {
        // `None` starts at the end, but never inside a line: a last line
        // still being written (or torn) is read once it is whole.
        None => last_line_start(&mut file, len),
        Some(at) if at > len || !at_line_start(&mut file, at) => return empty(false, true),
        Some(at) => at,
    };
    if file.seek(SeekFrom::Start(start)).is_err() {
        return empty(false, false);
    }
    let caps = Caps {
        weight: MAX_CHUNK_TEXT,
    };
    let map = |line: &str, _| {
        transcript::stream_events(line)
            .into_iter()
            .filter_map(item)
            .collect()
    };
    let (taken, pos, more) = read_lines(file, start, len, caps, map, item_len);
    let lines = taken
        .into_iter()
        .map(|(end, items)| StreamLine { end, items })
        .collect();
    AgentMsg::TranscriptChunk {
        session_id: session_id.to_owned(),
        from: start,
        to: pos,
        lines,
        missing: false,
        more,
        reset: false,
    }
}

/// What one read may take: the line, byte and item caps are shared
/// ([`MAX_CHUNK_LINES`], [`MAX_CHUNK_BYTES`], [`MAX_CHUNK_ITEMS`]); the
/// weight cap is the reader's own.
struct Caps {
    weight: usize,
}

/// Complete lines from `start` (the file already seeked there): for each
/// line with items its end and items, the end of the lines looked at, and
/// whether more lines wait. `map` gets a line and the offset of its start.
fn read_lines<T>(
    file: File,
    start: u64,
    len: u64,
    caps: Caps,
    mut map: impl FnMut(&str, u64) -> Vec<T>,
    weight: impl Fn(&T) -> usize,
) -> (Vec<(u64, Vec<T>)>, u64, bool) {
    let mut reader = BufReader::new(file);
    let mut pos = start;
    let mut lines = Vec::new();
    let mut text = 0;
    let mut count = 0;
    let mut line = Vec::new();
    let more = loop {
        if pos - start >= MAX_CHUNK_BYTES
            || lines.len() >= MAX_CHUNK_LINES
            || count >= MAX_CHUNK_ITEMS
            || text >= caps.weight
        {
            break pos < len;
        }
        line.clear();
        let read = match (&mut reader).take(MAX_RECORD).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break false,
            Ok(read) => read as u64,
        };
        if !line.ends_with(b"\n") {
            if read < MAX_RECORD {
                // Still being written: left for the next read.
                break false;
            }
            match skip_line(&mut reader) {
                Some(rest) => {
                    pos += read + rest;
                    continue;
                }
                None => break false,
            }
        }
        let mut items = map(&String::from_utf8_lossy(&line), pos);
        let total: usize = items.iter().map(&weight).sum();
        if !lines.is_empty()
            && (text + total > caps.weight || count + items.len() > MAX_CHUNK_ITEMS)
        {
            // Does not fit behind the lines already taken: the next read.
            break true;
        }
        // Alone, a line keeps only what fits (a record no real session writes).
        let mut kept = 0;
        items.retain(|item| {
            kept += weight(item);
            kept <= caps.weight
        });
        items.truncate(MAX_CHUNK_ITEMS);
        pos += read;
        if !items.is_empty() {
            text += items.iter().map(&weight).sum::<usize>();
            count += items.len();
            lines.push((pos, items));
        }
    };
    (lines, pos, more)
}

/// Sum of the encoded JSON lengths of one items page ([`encoded_len`]). The
/// largest item the adapter makes (64 KiB of text, every byte escaped six
/// times) is under 400 KiB, so every item fits alone; with the answer's
/// envelope the link line stays under `wire::MAX_LINE`.
pub const MAX_PAGE_BYTES: usize = 512 << 10;

/// A forward page of `session_id`'s items ([`transcript::claude::line_items`])
/// from byte `from` of `<own folder>/<session_id>.jsonl`. Never fails: no
/// file is `missing`, `from` past the end or inside a line is `reset`.
pub fn read_items(
    project: Option<&OwnProject>,
    session_id: &str,
    from: u64,
) -> transcript::ItemPage {
    let empty = transcript::ItemPage {
        from,
        to: from,
        ..transcript::ItemPage::default()
    };
    let Some(file) = project.and_then(|project| open_transcript(project, session_id)) else {
        return transcript::ItemPage {
            missing: true,
            ..empty
        };
    };
    items_from(file, from)
}

/// A forward page of an open log from byte `from`: [`read_items`] past the
/// opening of the file.
fn items_from(mut file: File, from: u64) -> transcript::ItemPage {
    let empty = transcript::ItemPage {
        from,
        to: from,
        ..transcript::ItemPage::default()
    };
    let len = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    if from > len || !at_line_start(&mut file, from) {
        return transcript::ItemPage {
            reset: true,
            ..empty
        };
    }
    if file.seek(SeekFrom::Start(from)).is_err() {
        return empty;
    }
    let caps = Caps {
        weight: MAX_PAGE_BYTES,
    };
    let (lines, to, more) = read_lines(
        file,
        from,
        len,
        caps,
        transcript::claude::line_items,
        encoded_len,
    );
    transcript::ItemPage {
        from,
        to,
        items: lines.into_iter().flat_map(|(_, items)| items).collect(),
        more,
        reset: false,
        missing: false,
    }
}

/// A page of items at `at` of `session_id`'s transcript or, with `agent`,
/// of its subagent's `<session_id>/subagents/agent-<agent>.jsonl` in the own
/// folder (TASK-102). Never fails: no file (or an id that is no plain name)
/// is `missing`; a `Before{to}` past the end or inside a line is `reset`. A
/// backward page holds whole lines that end at `to` (or at the end of the
/// last complete line) or before, its items in rising `(offset, index)`
/// order; `more`: lines before its `from` remain.
pub fn read_items_at(
    project: Option<&OwnProject>,
    session_id: &str,
    agent: Option<&str>,
    at: transcript::PageAt,
) -> transcript::ItemPage {
    let file = project.and_then(|project| open_log(project, session_id, agent));
    let Some(mut file) = file else {
        let (from, to) = match at {
            transcript::PageAt::From { from } => (from, from),
            transcript::PageAt::Before { to } => (to.unwrap_or(0), to.unwrap_or(0)),
            transcript::PageAt::Other => (0, 0),
        };
        return transcript::ItemPage {
            from,
            to,
            missing: true,
            ..transcript::ItemPage::default()
        };
    };
    match at {
        transcript::PageAt::From { from } => items_from(file, from),
        transcript::PageAt::Before { to } => {
            let len = file.metadata().map(|meta| meta.len()).unwrap_or(0);
            let end = match to {
                None => last_line_start(&mut file, len),
                Some(t) if t > len || !at_line_start(&mut file, t) => {
                    return transcript::ItemPage {
                        from: t,
                        to: t,
                        reset: true,
                        ..transcript::ItemPage::default()
                    };
                }
                Some(t) => t,
            };
            read_lines_back(&mut file, end, MAX_RECORD)
        }
        // `reads.rs` answers `unsupported` first.
        transcript::PageAt::Other => transcript::ItemPage::default(),
    }
}

/// The main transcript, or the log of subagent `agent` of the session.
fn open_log(project: &OwnProject, session_id: &str, agent: Option<&str>) -> Option<File> {
    let Some(agent) = agent else {
        return open_transcript(project, session_id);
    };
    if !is_plain_session_id(session_id) || !crate::hub::subagents::is_agent_id(agent) {
        return None;
    }
    project.open(&[session_id, "subagents", &format!("agent-{agent}.jsonl")])
}

/// The items one line gives in any page, forward or back: all when they fit
/// a page alone, else always the same prefix.
fn line_page_items(line: &str, offset: u64) -> Vec<transcript::Item> {
    let mut items = transcript::claude::line_items(line, offset);
    let mut kept = 0;
    items.retain(|item| {
        kept += encoded_len(item);
        kept <= MAX_PAGE_BYTES
    });
    items.truncate(MAX_CHUNK_ITEMS);
    items
}

/// The complete lines that end at `end` (a line start) or before, read
/// backwards under the caps of a forward page; a line longer than
/// `max_record` is passed over whole. A read error ends the page where it
/// happened, with `more: false`.
fn read_lines_back(
    file: &mut (impl Read + Seek),
    end: u64,
    max_record: u64,
) -> transcript::ItemPage {
    // Lines with items, latest first.
    let mut lines: Vec<Vec<transcript::Item>> = Vec::new();
    let (mut weight, mut count) = (0, 0);
    let mut stop = end;
    let mut io_error = false;
    let mut block = BackBlock::default();
    let mut bytes = Vec::new();
    while stop > 0 {
        if end - stop >= MAX_CHUNK_BYTES
            || lines.len() >= MAX_CHUNK_LINES
            || count >= MAX_CHUNK_ITEMS
            || weight >= MAX_PAGE_BYTES
        {
            break;
        }
        // Byte `stop - 1` is the line's own newline.
        let Some(start) = block.line_start(file, stop - 1) else {
            io_error = true;
            break;
        };
        if stop - start > max_record {
            stop = start;
            continue;
        }
        let line = match block.get(start, stop) {
            Some(line) => line,
            // The line began in an earlier block than it ends in.
            None => {
                bytes.resize((stop - start) as usize, 0);
                if file.seek(SeekFrom::Start(start)).is_err()
                    || file.read_exact(&mut bytes).is_err()
                {
                    io_error = true;
                    break;
                }
                &bytes[..]
            }
        };
        let items = line_page_items(&String::from_utf8_lossy(line), start);
        let total: usize = items.iter().map(encoded_len).sum();
        if !lines.is_empty()
            && (weight + total > MAX_PAGE_BYTES || count + items.len() > MAX_CHUNK_ITEMS)
        {
            // Does not fit before the lines already taken: the next page.
            break;
        }
        if !items.is_empty() {
            weight += total;
            count += items.len();
            lines.push(items);
        }
        stop = start;
    }
    transcript::ItemPage {
        from: stop,
        to: end,
        items: lines.into_iter().rev().flatten().collect(),
        more: stop > 0 && !io_error,
        reset: false,
        missing: false,
    }
}

/// An item's JSON length plus one for the comma between items.
fn encoded_len(item: &transcript::Item) -> usize {
    serde_json::to_vec(item).map_or(MAX_PAGE_BYTES + 1, |bytes| bytes.len() + 1)
}

/// The transcript `<own folder>/<session_id>.jsonl` of the agent's own
/// project folder ([`OwnProject::open`]), any session id of that folder
/// (after `/clear` the id changes, the folder does not).
pub(crate) fn open_transcript(project: &OwnProject, session_id: &str) -> Option<File> {
    if !is_plain_session_id(session_id) {
        return None;
    }
    project.open(&[&format!("{session_id}.jsonl")])
}

/// A session id that can only name one file: letters, digits and dashes.
pub(crate) fn is_plain_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id.len() <= 64
        && session_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// Offsets the hub keeps are ends of lines: byte `at - 1` is a newline. A
/// file where it is not was replaced or rewritten.
fn at_line_start(file: &mut File, at: u64) -> bool {
    if at == 0 {
        return true;
    }
    let mut byte = [0];
    file.seek(SeekFrom::Start(at - 1)).is_ok()
        && file.read_exact(&mut byte).is_ok()
        && byte[0] == b'\n'
}

/// The start of the line that holds byte `len - 1`, or `len` when that byte
/// is a newline: the end of the last complete line. 0 without any newline;
/// `len` when the file cannot be read.
fn last_line_start(file: &mut File, len: u64) -> u64 {
    line_start(file, len).unwrap_or(len)
}

/// The last block of a file [`read_lines_back`] read, so that walking back
/// line by line reads each block once.
#[derive(Default)]
struct BackBlock {
    begin: u64,
    bytes: Vec<u8>,
}

impl BackBlock {
    /// [`line_start`] through the block: bytes it holds are not read again,
    /// earlier ones are read 64 KiB at a time and become the block.
    fn line_start(&mut self, file: &mut (impl Read + Seek), end: u64) -> Option<u64> {
        let mut end = end;
        loop {
            if self.begin < end && end <= self.begin + self.bytes.len() as u64 {
                let part = &self.bytes[..(end - self.begin) as usize];
                if let Some(at) = part.iter().rposition(|&byte| byte == b'\n') {
                    return Some(self.begin + at as u64 + 1);
                }
                end = self.begin;
            }
            if end == 0 {
                return Some(0);
            }
            let begin = end.saturating_sub(64 << 10);
            self.bytes.resize((end - begin) as usize, 0);
            if file.seek(SeekFrom::Start(begin)).is_err()
                || file.read_exact(&mut self.bytes).is_err()
            {
                self.bytes.clear();
                return None;
            }
            self.begin = begin;
        }
    }

    /// Bytes `[start, stop)` when the block holds all of them.
    fn get(&self, start: u64, stop: u64) -> Option<&[u8]> {
        let block_end = self.begin + self.bytes.len() as u64;
        (self.begin <= start && stop <= block_end)
            .then(|| &self.bytes[(start - self.begin) as usize..(stop - self.begin) as usize])
    }
}

/// One past the last newline in bytes `[0, end)`, 0 without one; `None`
/// when the file cannot be read.
fn line_start(file: &mut (impl Read + Seek), end: u64) -> Option<u64> {
    let mut block = vec![0; 64 << 10];
    let mut end = end;
    while end > 0 {
        let begin = end.saturating_sub(block.len() as u64);
        let part = &mut block[..(end - begin) as usize];
        if file.seek(SeekFrom::Start(begin)).is_err() || file.read_exact(part).is_err() {
            return None;
        }
        if let Some(at) = part.iter().rposition(|&byte| byte == b'\n') {
            return Some(begin + at as u64 + 1);
        }
        end = begin;
    }
    Some(0)
}

/// Discards up to and including the next newline; the bytes discarded, or
/// `None` when the file ends first (the line is still being written).
fn skip_line(reader: &mut impl BufRead) -> Option<u64> {
    let mut skipped = 0;
    loop {
        let (found, used) = match reader.fill_buf() {
            Ok([]) | Err(_) => return None,
            Ok(buf) => match buf.iter().position(|&byte| byte == b'\n') {
                Some(at) => (true, at + 1),
                None => (false, buf.len()),
            },
        };
        reader.consume(used);
        skipped += used as u64;
        if found {
            return Some(skipped);
        }
    }
}

fn item(event: StreamEvent) -> Option<StreamItem> {
    Some(match event {
        StreamEvent::Prompt(text) => StreamItem::Prompt { text: cap(text) },
        StreamEvent::Channel {
            place,
            message_id,
            thread_id,
            prompt_id,
        } => StreamItem::Channel {
            prompt_id: prompt_id
                .filter(|id| !id.is_empty() && id.len() <= crate::wire::MAX_PROMPT_ID),
            thread_id,
            message_id,
            private: place == ChannelPlace::Private,
        },
        StreamEvent::Note(text) => StreamItem::Note { text: cap(text) },
        StreamEvent::Thinking(text) => StreamItem::Thinking { text: cap(text) },
        StreamEvent::Call { id, line } if id.len() <= MAX_ID => StreamItem::Call {
            id,
            line: cap(line),
        },
        StreamEvent::Result { id, error } if id.len() <= MAX_ID => StreamItem::Result {
            id,
            error: error.map(cap),
        },
        StreamEvent::Call { .. } | StreamEvent::Result { .. } => return None,
        StreamEvent::TurnEnd => StreamItem::TurnEnd,
    })
}

fn item_len(item: &StreamItem) -> usize {
    ITEM_OVERHEAD
        + match item {
            StreamItem::Prompt { text }
            | StreamItem::Note { text }
            | StreamItem::Thinking { text } => text.len(),
            StreamItem::Call { id, line } => id.len() + line.len(),
            StreamItem::Result { id, error } => id.len() + error.as_ref().map_or(0, String::len),
            StreamItem::Channel { prompt_id, .. } => prompt_id.as_ref().map_or(0, String::len),
            StreamItem::TurnEnd | StreamItem::Other => 0,
        }
}

/// Cuts on a char boundary and marks the cut.
fn cap(mut text: String) -> String {
    if text.len() > MAX_ITEM_TEXT {
        let cut = text.floor_char_boundary(MAX_ITEM_TEXT - '\u{2026}'.len_utf8());
        text.truncate(cut);
        text.push('\u{2026}');
    }
    text
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;
    use crate::hub::testdir::TempDir;

    const SESSION: &str = "5e551017-0000-4000-8000-000000000001";

    fn prompt(text: &str) -> String {
        format!("{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"{text}\"}}}}\n")
    }

    fn root(dir: &TempDir) -> PathBuf {
        dir.path().join("projects")
    }

    fn transcript(dir: &TempDir) -> String {
        let project = root(dir).join("C--work");
        std::fs::create_dir_all(&project).unwrap();
        let path = project.join(format!("{SESSION}.jsonl"));
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        path.to_string_lossy().into_owned()
    }

    fn append(path: &str, bytes: &str) {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        file.write_all(bytes.as_bytes()).unwrap();
    }

    /// The agent's own project folder in these tests.
    fn project(dir: &TempDir) -> PathBuf {
        root(dir).join("C--work")
    }

    fn read(dir: &TempDir, from: Option<u64>) -> AgentMsg {
        read_chunk(Some(&OwnProject::at(project(dir))), SESSION, from)
    }

    /// (from, to, texts, missing, more, reset)
    fn texts(msg: &AgentMsg) -> (u64, u64, Vec<String>, bool, bool, bool) {
        let AgentMsg::TranscriptChunk {
            from,
            to,
            lines,
            missing,
            more,
            reset,
            ..
        } = msg
        else {
            panic!("{msg:?}");
        };
        let texts = lines
            .iter()
            .flat_map(|line| &line.items)
            .map(|item| match item {
                StreamItem::Prompt { text } => text.clone(),
                other => format!("{other:?}"),
            })
            .collect();
        (*from, *to, texts, *missing, *more, *reset)
    }

    #[test]
    fn only_complete_lines_are_read_and_a_partial_one_waits_whole() {
        let dir = TempDir::new("tail-partial");
        let path = transcript(&dir);
        let one = prompt("one");
        let two = prompt("two");
        append(&path, &one);
        append(&path, &two[..10]);
        let first = read(&dir, Some(0));
        assert_eq!(
            texts(&first),
            (
                0,
                one.len() as u64,
                vec!["one".to_owned()],
                false,
                false,
                false
            )
        );
        append(&path, &two[10..]);
        let second = read(&dir, Some(one.len() as u64));
        assert_eq!(
            texts(&second),
            (
                one.len() as u64,
                (one.len() + two.len()) as u64,
                vec!["two".to_owned()],
                false,
                false,
                false
            )
        );
    }

    #[test]
    fn bom_and_crlf_lines_keep_their_byte_offsets() {
        let dir = TempDir::new("tail-bom");
        let path = transcript(&dir);
        let first = format!("\u{feff}{}", prompt("one").replace('\n', "\r\n"));
        let second = prompt("two").replace('\n', "\r\n");
        append(&path, &first);
        append(&path, &second);
        let (from, to, got, ..) = texts(&read(&dir, Some(0)));
        assert_eq!((from, to), (0, (first.len() + second.len()) as u64));
        assert_eq!(got, ["one", "two"]);
    }

    #[test]
    fn no_offset_starts_at_the_end_and_lines_without_events_still_move_on() {
        let dir = TempDir::new("tail-end");
        let path = transcript(&dir);
        append(&path, &prompt("history"));
        let end = std::fs::metadata(&path).unwrap().len();
        assert_eq!(
            texts(&read(&dir, None)),
            (end, end, vec![], false, false, false)
        );
        let mode = "{\"type\":\"mode\",\"mode\":\"x\"}\n";
        append(&path, mode);
        assert_eq!(
            texts(&read(&dir, Some(end))),
            (end, end + mode.len() as u64, vec![], false, false, false)
        );
    }

    #[test]
    fn no_offset_at_a_torn_end_starts_at_that_line_and_never_before_it() {
        let dir = TempDir::new("tail-torn-end");
        let path = transcript(&dir);
        append(&path, &prompt("history 0"));
        append(&path, &prompt("history 1"));
        let boundary = std::fs::metadata(&path).unwrap().len();
        // Longer than one backward scan block.
        let torn = prompt(&"x".repeat(100 << 10));
        append(&path, &torn[..torn.len() - 10]);
        assert_eq!(
            texts(&read(&dir, None)),
            (boundary, boundary, vec![], false, false, false)
        );
        // Whole now: read from the boundary once, no reset, no history.
        append(&path, &torn[torn.len() - 10..]);
        append(&path, &prompt("new"));
        let (from, to, got, missing, more, reset) = texts(&read(&dir, Some(boundary)));
        let end = std::fs::metadata(&path).unwrap().len();
        assert_eq!(
            (from, to, missing, more, reset),
            (boundary, end, false, false, false)
        );
        assert_eq!(got.len(), 2);
        assert_eq!(got[1], "new");
        assert!(!got.iter().any(|text| text.starts_with("history")));
    }

    #[test]
    fn no_offset_in_a_file_without_a_newline_starts_at_its_start() {
        let dir = TempDir::new("tail-torn-only");
        let path = transcript(&dir);
        let first = prompt("first");
        append(&path, &first[..8]);
        assert_eq!(
            texts(&read(&dir, None)),
            (0, 0, vec![], false, false, false)
        );
    }

    #[test]
    fn a_missing_file_or_an_id_that_is_no_plain_name_is_missing() {
        let dir = TempDir::new("tail-missing");
        let path = transcript(&dir);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            texts(&read(&dir, Some(5))),
            (5, 5, vec![], true, false, false)
        );
        let path = transcript(&dir);
        append(&path, &prompt("mine"));
        let own = OwnProject::at(project(&dir));
        assert!(texts(&read_chunk(None, SESSION, Some(0))).3);
        // Another session's name, or ids that could name another file.
        for id in ["other-session", "../x", "..", "a/b", r"a\b", ""] {
            assert!(texts(&read_chunk(Some(&own), id, Some(0))).3, "{id}");
        }
        // The projects directory itself is no project folder.
        let root_itself = OwnProject::at(root(&dir));
        assert!(texts(&read_chunk(Some(&root_itself), SESSION, Some(0))).3);
        assert_eq!(texts(&read(&dir, Some(0))).2, ["mine"]);
    }

    #[test]
    fn only_transcripts_of_the_agents_own_project_folder_are_served() {
        let dir = TempDir::new("tail-own-project");
        let mine = transcript(&dir);
        append(&mine, &prompt("mine"));
        // Another project's session: the agent never looks outside its
        // own folder.
        let other = "5e551017-0000-4000-8000-000000000003";
        let foreign = root(&dir).join("C--other");
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::write(foreign.join(format!("{other}.jsonl")), prompt("private")).unwrap();
        let own = OwnProject::at(project(&dir));
        assert!(texts(&read_chunk(Some(&own), other, Some(0))).3);
        // A new session id in the same folder (after `/clear`) is served.
        let cleared = "5e551017-0000-4000-8000-000000000002";
        let next = project(&dir).join(format!("{cleared}.jsonl"));
        std::fs::write(&next, prompt("after clear")).unwrap();
        let got = read_chunk(Some(&own), cleared, Some(0));
        assert_eq!(texts(&got).2, ["after clear"]);
    }

    #[test]
    fn claude_codes_folder_names_are_matched_long_ones_cut_with_its_hash() {
        assert_eq!(
            project_folder_name(r"C:\Users\a_b\my dev.x"),
            "C--Users-a-b-my-dev-x"
        );
        assert_eq!(project_folder_name("/home/я/w"), "-home---w");
        // Expected names from Claude Code's own `dx`, run under node
        // (TASK-034 scratch/fixer/claude_folder_name.js).
        let long = format!(r"C:\work\{}", "x".repeat(220));
        assert_eq!(
            project_folder_name(&long),
            format!("C--work-{}-5dl4ti", "x".repeat(192))
        );
        let negative_hash = format!(r"D:\{}", "y".repeat(230));
        assert_eq!(
            project_folder_name(&negative_hash),
            format!("D--{}-ue235m", "y".repeat(197))
        );
        let wide = format!("/home/я/{}", "проект-😀-".repeat(30));
        assert_eq!(
            project_folder_name(&wide),
            format!("-home{}-onm1xj", "-".repeat(195))
        );
        assert_eq!(project_folder_name(&"a".repeat(200)), "a".repeat(200));
    }

    #[test]
    fn the_own_folder_is_found_by_the_sessions_transcript_and_kept_while_it_holds_it() {
        let dir = TempDir::new("tail-own-find");
        let root = root(&dir);
        std::fs::create_dir_all(&root).unwrap();
        let cwd = r"C:\Users\a_b\my dev.x";
        let by_cwd = root.join("C--Users-a-b-my-dev-x");
        // A new session: nothing written, no folder named after the cwd.
        let own = OwnProject::new(root.clone(), Some(SESSION), Some(cwd)).unwrap();
        assert_eq!(own.folder(), None);
        // Once the cwd's folder exists it stands in, not kept.
        std::fs::create_dir_all(&by_cwd).unwrap();
        assert_eq!(own.folder(), Some(by_cwd.clone()));
        // Claude Code wrote the session's first record elsewhere (a
        // junction cwd, a shortened name): that folder is found and kept.
        let real = root.join("C--real-folder");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join(format!("{SESSION}.jsonl")), prompt("one")).unwrap();
        assert_eq!(own.folder(), Some(real.clone()));
        std::fs::write(by_cwd.join(format!("{SESSION}.jsonl")), prompt("x")).unwrap();
        assert_eq!(own.folder(), Some(real.clone()));
        // A resumed session starts with its transcript's folder, the cwd's
        // own folder comes first when it holds it.
        let resumed = OwnProject::new(root.clone(), Some(SESSION), Some(cwd)).unwrap();
        assert_eq!(resumed.folder(), Some(by_cwd));
        let resumed = OwnProject::new(root.clone(), Some(SESSION), None).unwrap();
        assert_eq!(resumed.folder(), None, "an id in two folders is no answer");
        std::fs::remove_file(real.join(format!("{SESSION}.jsonl"))).unwrap();
        assert!(resumed.folder().is_some());
        // Nothing to find it by: no reads at all.
        assert!(OwnProject::new(root.clone(), None, Some(cwd)).is_none());
        assert!(OwnProject::new(root.clone(), Some("../x"), Some(cwd)).is_none());
    }

    /// TASK-093: Claude Code moves the transcript into the project folder of
    /// a worktree on `EnterWorktree` and back on `ExitWorktree`; reads go on
    /// from the same offset wherever it is.
    #[test]
    fn the_own_folder_follows_its_transcript_into_a_worktree_folder_and_back() {
        let dir = TempDir::new("tail-own-move");
        let root = root(&dir);
        let home = root.join("C--repo");
        let worktree = root.join("C--repo--claude-worktrees-tasks");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        let file = format!("{SESSION}.jsonl");
        let at_home = home.join(&file);
        let in_worktree = worktree.join(&file);
        append(&at_home.to_string_lossy(), &prompt("one"));
        let own = OwnProject::new(root.clone(), Some(SESSION), Some(r"C:\repo")).unwrap();
        let (_, first, got, ..) = texts(&read_chunk(Some(&own), SESSION, Some(0)));
        assert_eq!(got, ["one"]);

        // EnterWorktree.
        std::fs::rename(&at_home, &in_worktree).unwrap();
        append(&in_worktree.to_string_lossy(), &prompt("two"));
        let (from, second, got, missing, _, reset) =
            texts(&read_chunk(Some(&own), SESSION, Some(first)));
        assert_eq!(
            (from, got, missing, reset),
            (first, vec!["two".into()], false, false)
        );
        assert_eq!(own.folder(), Some(worktree.clone()));

        // ExitWorktree.
        std::fs::rename(&in_worktree, &at_home).unwrap();
        append(&at_home.to_string_lossy(), &prompt("three"));
        let (from, _, got, ..) = texts(&read_chunk(Some(&own), SESSION, Some(second)));
        assert_eq!((from, got), (second, vec!["three".to_owned()]));
        assert_eq!(own.folder(), Some(home.clone()));

        // A copy elsewhere does not take it away from the folder it is in.
        let copy = root.join("C--copy");
        std::fs::create_dir_all(&copy).unwrap();
        std::fs::copy(&at_home, copy.join(&file)).unwrap();
        assert_eq!(own.folder(), Some(home.clone()));
        std::fs::remove_dir_all(&copy).unwrap();

        // Another project's session is still never served.
        let other = "5e551017-0000-4000-8000-000000000003";
        let foreign = root.join("C--other");
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::write(foreign.join(format!("{other}.jsonl")), prompt("private")).unwrap();
        assert!(texts(&read_chunk(Some(&own), other, Some(0))).3);

        // Gone while it was in the worktree's folder: the last folder stays.
        std::fs::rename(&at_home, &in_worktree).unwrap();
        assert_eq!(own.folder(), Some(worktree.clone()));
        std::fs::remove_file(&in_worktree).unwrap();
        assert_eq!(own.folder(), Some(worktree));
    }

    /// TASK-093 review: a kept folder whose transcript is gone (or in two
    /// other folders) does not list the projects root on every read: one
    /// search per [`RESEARCH_EVERY`].
    #[test]
    fn a_lost_transcript_is_looked_for_at_most_once_per_interval() {
        let dir = TempDir::new("tail-own-backoff");
        let root = root(&dir);
        let home = root.join("C--repo");
        let elsewhere = root.join("C--repo--claude-worktrees-tasks");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let file = format!("{SESSION}.jsonl");
        std::fs::write(home.join(&file), prompt("one")).unwrap();
        let own = OwnProject::new(root.clone(), Some(SESSION), Some(r"C:\repo")).unwrap();
        assert_eq!(own.folder(), Some(home.clone()));
        // Gone: searched once in vain, the kept folder stays.
        std::fs::remove_file(home.join(&file)).unwrap();
        assert_eq!(own.folder(), Some(home.clone()));
        assert!(own.found().missed.is_some());
        // It shows up elsewhere: not looked for until the interval is over.
        std::fs::write(elsewhere.join(&file), prompt("two")).unwrap();
        assert_eq!(own.folder(), Some(home.clone()));
        let past = Instant::now().checked_sub(RESEARCH_EVERY + Duration::from_secs(1));
        own.found().missed = past;
        assert_eq!(own.folder(), Some(elsewhere.clone()));
        assert!(own.found().missed.is_none());
        // In two folders besides the kept one: no answer, the same backoff.
        std::fs::remove_file(elsewhere.join(&file)).unwrap();
        let (one, two) = (root.join("C--one"), root.join("C--two"));
        for folder in [&one, &two] {
            std::fs::create_dir_all(folder).unwrap();
            std::fs::write(folder.join(&file), prompt("x")).unwrap();
        }
        assert_eq!(own.folder(), Some(elsewhere.clone()));
        let missed = own.found().missed;
        assert!(missed.is_some());
        std::fs::remove_file(two.join(&file)).unwrap();
        assert_eq!(own.folder(), Some(elsewhere), "still waiting");
        assert_eq!(own.found().missed, missed, "no search meanwhile");
    }

    #[test]
    fn a_new_session_with_a_long_cwd_is_served_from_claude_codes_folder() {
        let dir = TempDir::new("tail-own-long");
        let root = root(&dir);
        std::fs::create_dir_all(&root).unwrap();
        let cwd = format!(r"C:\work\{}", "x".repeat(220));
        let own = OwnProject::new(root.clone(), Some(SESSION), Some(&cwd)).unwrap();
        // Claude Code writes the first record under its cut name.
        let folder = root.join(format!("C--work-{}-5dl4ti", "x".repeat(192)));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join(format!("{SESSION}.jsonl"));
        append(&path.to_string_lossy(), &prompt("long"));
        assert_eq!(texts(&read_chunk(Some(&own), SESSION, Some(0))).2, ["long"]);
        // Before its first record a `/clear`ed session is served from it too.
        let cleared = "5e551017-0000-4000-8000-000000000002";
        std::fs::remove_file(&path).unwrap();
        let fresh = OwnProject::new(root, Some(SESSION), Some(&cwd)).unwrap();
        append(
            &folder.join(format!("{cleared}.jsonl")).to_string_lossy(),
            &prompt("after clear"),
        );
        assert_eq!(
            texts(&read_chunk(Some(&fresh), cleared, Some(0))).2,
            ["after clear"]
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_new_session_under_a_junction_is_served_from_its_resolved_folder() {
        let dir = TempDir::new("tail-own-junction");
        let real = dir.path().join("real").join("proj");
        std::fs::create_dir_all(&real).unwrap();
        let link = dir.path().join("link");
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(dir.path().join("real"))
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false);
        if !made {
            eprintln!("mklink /J unavailable; skipped");
            return;
        }
        let root = root(&dir);
        std::fs::create_dir_all(&root).unwrap();
        // Agent start: the cwd as given goes through the junction, nothing
        // is written yet.
        let raw_cwd = link.join("proj").to_string_lossy().into_owned();
        let own = OwnProject::new(root.clone(), Some(SESSION), Some(&raw_cwd)).unwrap();
        // Claude Code names its folder after the resolved cwd.
        let resolved = crate::device::canonical_cwd(&real.to_string_lossy());
        let folder = root.join(project_folder_name(&resolved));
        assert_ne!(folder, root.join(project_folder_name(&raw_cwd)));
        std::fs::create_dir_all(&folder).unwrap();
        append(
            &folder.join(format!("{SESSION}.jsonl")).to_string_lossy(),
            &prompt("real"),
        );
        assert_eq!(texts(&read_chunk(Some(&own), SESSION, Some(0))).2, ["real"]);
    }

    /// `link` -> `target`, a folder link: a symlink on Unix, a junction on
    /// Windows. False when it cannot be made.
    fn folder_link(link: &Path, target: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .map(|out| out.status.success())
                .unwrap_or(false)
        }
    }

    /// The macOS shape of TASK-031 CI run 2 on any OS: the cwd is reached
    /// through a link (there the temp dir `/var` -> `/private/var`), so the
    /// linked spelling names another folder than Claude Code's (its
    /// `realpathSync(process.cwd())`), and another project's folder holds
    /// the same session id, so the id alone finds nothing. The agent serves
    /// Claude Code's folder whether its cwd comes resolved (Unix `getcwd`)
    /// or as given (Windows keeps the linked spelling).
    #[test]
    fn a_linked_cwd_is_served_from_the_resolved_folder_when_another_holds_the_id() {
        let dir = TempDir::new("tail-own-link");
        let real = dir.path().join("real");
        std::fs::create_dir_all(real.join("w")).unwrap();
        let link = dir.path().join("link");
        if !folder_link(&link, &real) {
            eprintln!("no folder link; skipped");
            return;
        }
        let root = root(&dir);
        std::fs::create_dir_all(&root).unwrap();
        let linked = link.join("w").to_string_lossy().into_owned();
        let resolved = crate::device::canonical_cwd(&linked);
        let claude = root.join(project_folder_name(&resolved));
        assert_ne!(claude, root.join(project_folder_name(&linked)));
        std::fs::create_dir_all(&claude).unwrap();
        std::fs::write(claude.join(format!("{SESSION}.jsonl")), prompt("own")).unwrap();
        let foreign = root.join("C--another-project");
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::write(foreign.join(format!("{SESSION}.jsonl")), prompt("private")).unwrap();
        for cwd in [&resolved, &linked] {
            let own = OwnProject::new(root.clone(), Some(SESSION), Some(cwd)).unwrap();
            assert_eq!(
                texts(&read_chunk(Some(&own), SESSION, Some(0))).2,
                ["own"],
                "{cwd}"
            );
        }
        // The CI failure itself: a transcript in a folder named after the
        // linked spelling is not the agent's own when its cwd comes
        // resolved, and the id in two folders finds none: "не найден".
        std::fs::remove_file(claude.join(format!("{SESSION}.jsonl"))).unwrap();
        let by_link = root.join(project_folder_name(&linked));
        std::fs::create_dir_all(&by_link).unwrap();
        std::fs::write(by_link.join(format!("{SESSION}.jsonl")), prompt("linked")).unwrap();
        let own = OwnProject::new(root.clone(), Some(SESSION), Some(&resolved)).unwrap();
        assert!(texts(&read_chunk(Some(&own), SESSION, Some(0))).3);
    }

    #[cfg(windows)]
    #[test]
    fn the_own_folder_named_in_another_case_than_on_disk_is_served() {
        // Claude Code may have named the folder after a `c:\` spelling.
        let dir = TempDir::new("tail-own-case");
        let root = root(&dir);
        let on_disk = root.join("c--users-a-proj");
        std::fs::create_dir_all(&on_disk).unwrap();
        append(
            &on_disk.join(format!("{SESSION}.jsonl")).to_string_lossy(),
            &prompt("cased"),
        );
        let own = OwnProject::new(root, Some(SESSION), Some(r"C:\Users\a\proj")).unwrap();
        assert_eq!(
            texts(&read_chunk(Some(&own), SESSION, Some(0))).2,
            ["cased"]
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_junction_out_of_the_projects_root_is_not_followed() {
        let dir = TempDir::new("tail-junction");
        transcript(&dir);
        let outside = dir.path().join("elsewhere");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join(format!("{SESSION}.jsonl")), prompt("private")).unwrap();
        std::fs::create_dir_all(root(&dir)).unwrap();
        let link = root(&dir).join("C--link");
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false);
        if !made {
            eprintln!("mklink /J unavailable; skipped");
            return;
        }
        // An own folder that is a junction out of the projects root.
        let own = OwnProject::at(link);
        assert!(texts(&read_chunk(Some(&own), SESSION, Some(0))).3);
    }

    #[test]
    fn a_shorter_or_rewritten_file_is_reset_and_read_again_from_its_start() {
        let dir = TempDir::new("tail-reset");
        let path = transcript(&dir);
        let one = prompt("one");
        append(&path, &one);
        append(&path, &prompt("two"));
        let end = std::fs::metadata(&path).unwrap().len();
        // Truncated below the offset.
        std::fs::write(&path, prompt("new")).unwrap();
        assert_eq!(
            texts(&read(&dir, Some(end))),
            (end, end, vec![], false, false, true)
        );
        // Replaced by a longer file whose offset falls inside a line.
        std::fs::write(&path, prompt("a much longer first line")).unwrap();
        append(&path, &prompt("more"));
        let (.., reset) = texts(&read(&dir, Some(one.len() as u64)));
        assert!(reset);
        // From its start it reads like any file.
        assert_eq!(
            texts(&read(&dir, Some(0))).2,
            ["a much longer first line", "more"]
        );
    }

    #[test]
    fn a_long_backlog_comes_in_bounded_chunks_in_order() {
        let dir = TempDir::new("tail-backlog");
        let path = transcript(&dir);
        for n in 0..(MAX_CHUNK_LINES + 3) {
            append(&path, &prompt(&format!("p{n}")));
        }
        let first = texts(&read(&dir, Some(0)));
        assert_eq!(first.2.len(), MAX_CHUNK_LINES);
        assert!(first.4, "more");
        let second = texts(&read(&dir, Some(first.1)));
        assert_eq!(second.2, ["p64", "p65", "p66"]);
        assert!(!second.4);
    }

    #[test]
    fn no_record_makes_a_chunk_longer_than_a_link_line() {
        let dir = TempDir::new("tail-frame");
        let path = transcript(&dir);
        // Control characters are escaped six times their size on the link.
        let text: String = "\u{1}".repeat(MAX_ITEM_TEXT * 2);
        let id: String = "\u{1}".repeat(MAX_ID);
        let blocks: Vec<String> = (0..2000)
            .map(|n| {
                format!(
                    "{{\"type\":\"tool_use\",\"id\":\"{}{n}\",\"name\":\"Bash\",\"input\":{{\"description\":\"{}\"}}}}",
                    &id[..MAX_ID - 4],
                    &text[..200]
                )
            })
            .collect();
        let huge_call = format!(
            "{{\"type\":\"assistant\",\"message\":{{\"role\":\"assistant\",\"stop_reason\":\"tool_use\",\"content\":[{}]}}}}\n",
            blocks.join(",")
        )
        .replace('\u{1}', "\\u0001");
        // Seven notes of a full item each: two such lines never fit together.
        let block = format!("{{\"type\":\"text\",\"text\":\"{text}\"}}");
        let note = format!(
            "{{\"type\":\"assistant\",\"message\":{{\"role\":\"assistant\",\"stop_reason\":\"tool_use\",\"content\":[{}]}}}}\n",
            vec![block; 7].join(",")
        )
        .replace('\u{1}', "\\u0001");
        for _ in 0..20 {
            append(&path, &note);
        }
        append(&path, &huge_call);
        let mut from = 0;
        let end = std::fs::metadata(&path).unwrap().len();
        let mut reads = 0;
        while from < end {
            let chunk = read(&dir, Some(from));
            let bytes = crate::wire::encode(&chunk);
            assert!(bytes.len() < crate::wire::MAX_LINE, "{}", bytes.len());
            let (_, to, ..) = texts(&chunk);
            assert!(to > from, "every read moves on");
            from = to;
            reads += 1;
        }
        assert!(reads > 1);
    }

    const STREAM: &str = include_str!("../../transcript/tests/fixtures/stream.jsonl");

    fn items_page(dir: &TempDir, from: u64) -> transcript::ItemPage {
        read_items(Some(&OwnProject::at(project(dir))), SESSION, from)
    }

    /// The link line of one items answer.
    fn answer_line(page: transcript::ItemPage) -> usize {
        crate::wire::encode(&AgentMsg::SessionAnswer {
            read_id: u64::MAX,
            answer: crate::wire::SessionAnswer::Items(page),
        })
        .len()
    }

    #[test]
    fn items_of_a_missing_torn_or_replaced_file_say_so() {
        let dir = TempDir::new("tail-items-edges");
        let page = items_page(&dir, 0);
        assert!(
            page.missing && !page.reset && page.items.is_empty(),
            "{page:?}"
        );
        assert!(read_items(None, SESSION, 0).missing);
        let path = transcript(&dir);
        let one = prompt("one");
        let two = prompt("two");
        append(&path, &one);
        append(&path, &two[..10]);
        // The last line is still being written: the page stops before it.
        let page = items_page(&dir, 0);
        assert_eq!((page.from, page.to), (0, one.len() as u64));
        assert!(!page.more && !page.missing && !page.reset);
        assert_eq!(page.items.len(), 1);
        assert_eq!(
            page.items[0].body,
            transcript::ItemBody::UserMessage {
                text: "one".into(),
                origin: transcript::Origin::Terminal,
                echo: None,
            }
        );
        // Inside a line and past the end: read again from 0.
        let inside = items_page(&dir, 3);
        assert!(inside.reset && inside.items.is_empty() && inside.to == 3);
        assert!(items_page(&dir, 10_000).reset);
        // The file is cut shorter than an offset kept: reset.
        append(&path, &two[10..]);
        let whole = items_page(&dir, 0);
        assert_eq!(whole.to, (one.len() + two.len()) as u64);
        std::fs::write(&path, &one[..5]).unwrap();
        assert!(items_page(&dir, whole.to).reset);
    }

    #[test]
    fn items_pages_from_the_middle_keep_the_offsets_of_the_whole_file() {
        let dir = TempDir::new("tail-items-pages");
        let path = transcript(&dir);
        let mut one = STREAM.to_owned();
        if !one.ends_with('\n') {
            one.push('\n');
        }
        let with_items = transcript::claude::items(&one)
            .iter()
            .map(|item| item.offset)
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        assert!(with_items > 0);
        let copies = 2 * MAX_CHUNK_LINES / with_items + 2;
        let whole = one.repeat(copies);
        append(&path, &whole);
        let want = transcript::claude::items(&whole);
        let mut got = Vec::new();
        let (mut from, mut pages) = (0, 0);
        loop {
            let page = items_page(&dir, from);
            assert_eq!(page.from, from);
            assert!(!page.reset && !page.missing);
            assert!(answer_line(page.clone()) < crate::wire::MAX_LINE);
            got.extend(page.items);
            pages += 1;
            from = page.to;
            if !page.more {
                break;
            }
        }
        assert!(pages > 1, "{pages}");
        assert_eq!(from, whole.len() as u64);
        assert_eq!(got, want);
        // From the start of the k-th line: the tail of the same items.
        let k = whole.split_inclusive('\n').count() / 2 + 1;
        let start: u64 = whole
            .split_inclusive('\n')
            .take(k)
            .map(|line| line.len() as u64)
            .sum();
        let page = items_page(&dir, start);
        let tail: Vec<_> = want.iter().filter(|item| item.offset >= start).collect();
        assert!(!page.items.is_empty());
        assert_eq!(
            page.items.iter().collect::<Vec<_>>(),
            tail[..page.items.len()]
        );
    }

    #[test]
    fn the_largest_edit_fits_a_page_and_no_page_outgrows_a_link_line() {
        let dir = TempDir::new("tail-items-size");
        let path = transcript(&dir);
        // An `Edit` whose input is exactly the limit: kept whole, not cut.
        let input = |pad: usize| {
            serde_json::json!({
                "file_path": "a.rs",
                "old_string": "x".repeat(pad),
                "new_string": "y",
            })
        };
        let base = input(0).to_string().len();
        let edit_input = input(transcript::EDIT_INPUT_LIMIT - base);
        assert_eq!(edit_input.to_string().len(), transcript::EDIT_INPUT_LIMIT);
        let edit = serde_json::json!({
            "type": "assistant",
            "message": { "role": "assistant", "stop_reason": "tool_use", "content": [{
                "type": "tool_use", "id": "toolu_1", "name": "Edit", "input": edit_input,
            }]},
        });
        append(&path, &format!("{edit}\n"));
        let page = items_page(&dir, 0);
        assert_eq!(page.items.len(), 1, "{:?}", page.to);
        match &page.items[0].body {
            transcript::ItemBody::ToolCall { cut, diffs, .. } => {
                assert!(!cut);
                assert_eq!(diffs.len(), 1);
            }
            other => panic!("{other:?}"),
        }
        let after_edit = page.to;
        // Three thoughts of 64 KiB, every byte escaped six times: alone,
        // the line keeps what fits, and the answer stays one link line.
        let thought = serde_json::json!({ "type": "thinking", "thinking": "\u{1}".repeat(transcript::TEXT_LIMIT) });
        let thoughts = serde_json::json!({
            "type": "assistant",
            "message": { "role": "assistant", "content": [thought.clone(), thought.clone(), thought] },
        });
        append(&path, &format!("{thoughts}\n"));
        let page = items_page(&dir, after_edit);
        assert!(
            !page.items.is_empty() && page.items.len() < 3,
            "{}",
            page.items.len()
        );
        let line = answer_line(page.clone());
        assert!(line < crate::wire::MAX_LINE, "{line}");
        assert!(!page.more);
        // From the start both lines do not fit together: two pages.
        let first = items_page(&dir, 0);
        assert_eq!(
            (first.items.len(), first.to, first.more),
            (1, after_edit, true)
        );
    }

    // TASK-102: pages back and subagent files.

    fn page_at(dir: &TempDir, agent: Option<&str>, at: transcript::PageAt) -> transcript::ItemPage {
        read_items_at(Some(&OwnProject::at(project(dir))), SESSION, agent, at)
    }

    fn before(to: Option<u64>) -> transcript::PageAt {
        transcript::PageAt::Before { to }
    }

    /// `STREAM` repeated past two forward pages of lines with items.
    fn long_stream() -> String {
        let mut one = STREAM.to_owned();
        if !one.ends_with('\n') {
            one.push('\n');
        }
        let with_items = transcript::claude::items(&one)
            .iter()
            .map(|item| item.offset)
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        one.repeat(2 * MAX_CHUNK_LINES / with_items + 2)
    }

    fn rising(items: &[transcript::Item]) -> bool {
        items
            .windows(2)
            .all(|pair| (pair[0].offset, pair[0].index) < (pair[1].offset, pair[1].index))
    }

    #[test]
    fn pages_back_from_the_end_give_every_item_in_order() {
        let dir = TempDir::new("tail-items-back");
        let path = transcript(&dir);
        let whole = long_stream();
        append(&path, &whole);
        let mut pages = Vec::new();
        let mut at = before(None);
        loop {
            let page = page_at(&dir, None, at);
            assert!(!page.reset && !page.missing, "{:?}", (page.from, page.to));
            assert!(rising(&page.items));
            assert_eq!(page.more, page.from > 0);
            assert!(answer_line(page.clone()) < crate::wire::MAX_LINE);
            if let Some(last) = pages.last() {
                let last: &transcript::ItemPage = last;
                assert_eq!(page.to, last.from);
            } else {
                assert_eq!(page.to, whole.len() as u64);
            }
            at = before(Some(page.from));
            let more = page.more;
            pages.push(page);
            if !more {
                break;
            }
        }
        assert!(pages.len() > 1, "{}", pages.len());
        assert_eq!(pages.last().map(|page| page.from), Some(0));
        let got: Vec<_> = pages
            .into_iter()
            .rev()
            .flat_map(|page| page.items)
            .collect();
        assert_eq!(got, transcript::claude::items(&whole));
    }

    #[test]
    fn a_line_gives_the_same_items_forward_back_and_alone() {
        let dir = TempDir::new("tail-items-line");
        let path = transcript(&dir);
        let whole = long_stream();
        append(&path, &whole);
        let mut offset = 0;
        for line in whole.split_inclusive('\n') {
            let forward: Vec<_> = items_page(&dir, offset)
                .items
                .into_iter()
                .filter(|item| item.offset == offset)
                .collect();
            assert_eq!(forward, line_page_items(line, offset), "{offset}");
            offset += line.len() as u64;
        }
        // Three thoughts of 64 KiB, every byte escaped six times: the same
        // prefix forward, back and alone.
        let thought = serde_json::json!({ "type": "thinking", "thinking": "\u{1}".repeat(transcript::TEXT_LIMIT) });
        let thoughts = serde_json::json!({
            "type": "assistant",
            "message": { "role": "assistant", "content": [thought.clone(), thought.clone(), thought] },
        });
        let line = format!("{thoughts}\n");
        append(&path, &line);
        let alone = line_page_items(&line, offset);
        assert!(!alone.is_empty() && alone.len() < 3, "{}", alone.len());
        let forward = items_page(&dir, offset);
        assert_eq!(forward.items, alone);
        let back = page_at(&dir, None, before(None));
        assert_eq!(back.to, offset + line.len() as u64);
        assert!(back.from <= offset && back.more);
        let back_line: Vec<_> = back
            .items
            .iter()
            .filter(|item| item.offset == offset)
            .cloned()
            .collect();
        assert_eq!(back_line, alone);
        assert!(answer_line(back) < crate::wire::MAX_LINE);
    }

    #[test]
    fn pages_back_of_a_torn_replaced_missing_or_empty_file() {
        let dir = TempDir::new("tail-items-back-edges");
        // No file.
        let page = page_at(&dir, None, before(Some(7)));
        assert!(page.missing && (page.from, page.to) == (7, 7), "{page:?}");
        assert!(page_at(&dir, None, before(None)).missing);
        assert!(read_items_at(None, SESSION, None, before(None)).missing);
        let missing = page_at(&dir, None, transcript::PageAt::From { from: 5 });
        assert!(missing.missing && (missing.from, missing.to) == (5, 5));
        // Empty file.
        let path = transcript(&dir);
        let page = page_at(&dir, None, before(None));
        assert_eq!(
            page,
            transcript::ItemPage {
                from: 0,
                to: 0,
                ..transcript::ItemPage::default()
            }
        );
        // A last line still being written is not taken.
        let one = prompt("one");
        let two = prompt("two");
        append(&path, &one);
        append(&path, &two[..10]);
        let page = page_at(&dir, None, before(None));
        assert_eq!((page.from, page.to), (0, one.len() as u64));
        assert!(!page.more && !page.reset && !page.missing);
        assert_eq!(page.items.len(), 1);
        // Inside a line or past the end: the file was replaced.
        let inside = page_at(&dir, None, before(Some(3)));
        assert!(inside.reset && inside.items.is_empty() && (inside.from, inside.to) == (3, 3));
        assert!(page_at(&dir, None, before(Some(10_000))).reset);
        // `to` at a line end inside the file is fine.
        let at_end = page_at(&dir, None, before(Some(one.len() as u64)));
        assert_eq!(at_end, page);
    }

    #[test]
    fn a_line_longer_than_a_record_is_passed_over_back() {
        let dir = TempDir::new("tail-items-back-long");
        let path = transcript(&dir);
        let (a, long, b) = (prompt("a"), prompt(&"x".repeat(200)), prompt("b"));
        append(&path, &a);
        append(&path, &long);
        append(&path, &b);
        let mut file = File::open(&path).unwrap();
        let end = (a.len() + long.len() + b.len()) as u64;
        let page = read_lines_back(&mut file, end, 100);
        assert_eq!((page.from, page.to, page.more), (0, end, false));
        let offsets: Vec<u64> = page.items.iter().map(|item| item.offset).collect();
        assert_eq!(offsets, [0, (a.len() + long.len()) as u64]);
        // With the real record cap all three come.
        assert_eq!(read_lines_back(&mut file, end, MAX_RECORD).items.len(), 3);
    }

    /// The read-back of slice 2 (a 64 KiB `line_start` per line), the oracle
    /// for [`read_lines_back`].
    fn read_lines_back_by_line(
        file: &mut (impl Read + Seek),
        end: u64,
        max_record: u64,
    ) -> transcript::ItemPage {
        let mut lines: Vec<Vec<transcript::Item>> = Vec::new();
        let (mut weight, mut count) = (0, 0);
        let mut stop = end;
        let mut io_error = false;
        while stop > 0 {
            if end - stop >= MAX_CHUNK_BYTES
                || lines.len() >= MAX_CHUNK_LINES
                || count >= MAX_CHUNK_ITEMS
                || weight >= MAX_PAGE_BYTES
            {
                break;
            }
            let Some(start) = line_start(file, stop - 1) else {
                io_error = true;
                break;
            };
            if stop - start > max_record {
                stop = start;
                continue;
            }
            let mut bytes = vec![0; (stop - start) as usize];
            if file.seek(SeekFrom::Start(start)).is_err() || file.read_exact(&mut bytes).is_err() {
                io_error = true;
                break;
            }
            let items = line_page_items(&String::from_utf8_lossy(&bytes), start);
            let total: usize = items.iter().map(encoded_len).sum();
            if !lines.is_empty()
                && (weight + total > MAX_PAGE_BYTES || count + items.len() > MAX_CHUNK_ITEMS)
            {
                break;
            }
            if !items.is_empty() {
                weight += total;
                count += items.len();
                lines.push(items);
            }
            stop = start;
        }
        transcript::ItemPage {
            from: stop,
            to: end,
            items: lines.into_iter().rev().flatten().collect(),
            more: stop > 0 && !io_error,
            reset: false,
            missing: false,
        }
    }

    /// A file in memory that counts the bytes read from it.
    struct Counted {
        file: std::io::Cursor<Vec<u8>>,
        read: u64,
    }

    impl Counted {
        fn new(bytes: &str) -> Self {
            Self {
                file: std::io::Cursor::new(bytes.as_bytes().to_vec()),
                read: 0,
            }
        }
    }

    impl Read for Counted {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.file.read(buf)?;
            self.read += n as u64;
            Ok(n)
        }
    }

    impl Seek for Counted {
        fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
            self.file.seek(pos)
        }
    }

    /// Every line start of `text`, including 0 and its length.
    fn line_ends(text: &str) -> Vec<u64> {
        let mut ends = vec![0];
        let mut at = 0;
        for line in text.split_inclusive('\n') {
            at += line.len() as u64;
            ends.push(at);
        }
        ends
    }

    #[test]
    fn pages_back_by_block_equal_pages_back_by_line() {
        let mut short = long_stream();
        // Lines over a block, across block borders and over a small record cap.
        let mut long = String::new();
        for (n, size) in [10usize, 70_000, 300, 65_536, 5, 200_000, 64_000, 1]
            .into_iter()
            .enumerate()
        {
            long.push_str(&prompt(&format!("{n}{}", "y".repeat(size))));
            long.push_str(&prompt(&format!("{n}")));
        }
        short.push_str(&long);
        for text in [short.as_str(), long.as_str()] {
            let ends = line_ends(text);
            for (i, &end) in ends.iter().enumerate() {
                // Every line end of the long text, every fifth of the rest.
                if text.len() > long.len() && i % 5 != 0 && end != text.len() as u64 {
                    continue;
                }
                for max_record in [MAX_RECORD, 1000] {
                    let new = read_lines_back(&mut Counted::new(text), end, max_record);
                    let old = read_lines_back_by_line(&mut Counted::new(text), end, max_record);
                    assert_eq!(new, old, "end {end} cap {max_record}");
                }
            }
        }
    }

    #[test]
    fn a_page_back_of_short_lines_reads_each_block_once() {
        // 300-byte lines without items: the page scans its whole 4 MiB.
        let filler = format!("{{\"type\":\"mode\",\"pad\":\"{}\"}}\n", "z".repeat(270));
        let mut text = prompt("first");
        text.push_str(&filler.repeat((MAX_CHUNK_BYTES as usize) / filler.len() + 100));
        let end = text.len() as u64;
        let mut new_file = Counted::new(&text);
        let new = read_lines_back(&mut new_file, end, MAX_RECORD);
        let mut old_file = Counted::new(&text);
        let old = read_lines_back_by_line(&mut old_file, end, MAX_RECORD);
        assert_eq!(new, old);
        let scanned = new.to - new.from;
        assert!(scanned >= MAX_CHUNK_BYTES && new.more, "{scanned}");
        eprintln!(
            "page back of {} lines ({scanned} bytes): block reads {} bytes, line reads {} bytes",
            scanned / filler.len() as u64,
            new_file.read,
            old_file.read
        );
        // Each byte once, plus at most the block that runs past the page.
        assert!(new_file.read <= scanned + (64 << 10), "{}", new_file.read);
    }

    #[test]
    fn a_subagent_file_is_read_both_ways_and_bad_ids_are_missing() {
        let dir = TempDir::new("tail-items-agent");
        let agent = "a0000000000000002";
        let subagents = project(&dir).join(SESSION).join("subagents");
        std::fs::create_dir_all(&subagents).unwrap();
        let mut log = STREAM.to_owned();
        if !log.ends_with('\n') {
            log.push('\n');
        }
        std::fs::write(subagents.join(format!("agent-{agent}.jsonl")), &log).unwrap();
        let want = transcript::claude::items(&log);
        assert!(!want.is_empty());
        let forward = page_at(&dir, Some(agent), transcript::PageAt::From { from: 0 });
        assert!(!forward.more && !forward.missing);
        assert_eq!(forward.items, want);
        let back = page_at(&dir, Some(agent), before(None));
        assert!(!back.more && !back.missing && back.from == 0);
        assert_eq!(back.items, want);
        assert!(answer_line(back) < crate::wire::MAX_LINE);
        // The session's own transcript is not there: that is another file.
        assert!(page_at(&dir, None, before(None)).missing);
        for bad in ["../x", &"a".repeat(65), ""] {
            assert!(
                page_at(&dir, Some(bad), transcript::PageAt::From { from: 0 }).missing,
                "{bad}"
            );
        }
        let other = read_items_at(
            Some(&OwnProject::at(project(&dir))),
            "../other",
            Some(agent),
            before(None),
        );
        assert!(other.missing);
    }
}
