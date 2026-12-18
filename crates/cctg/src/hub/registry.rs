//! Slot registry: which forum topic belongs to which `(device, folder,
//! ordinal)` slot and which session currently lives in it.
//!
//! Pure state and decisions, no IO: the `slots` actor feeds it events and
//! turns [`Registry::topic_work`] into Bot API calls. A slot owns its topic
//! forever; sessions succeed each other inside it. Nested runs and subagents
//! never get a slot, they only point at their parent's.
//!
//! A slot shows in one or more chats, each its own [`View`] with its own
//! topic, name, icon, separator and status message (TASK-061): the group's,
//! and with topics in private chats (TASK-063) its owner's private chat. A
//! slot made while its owner's private chat is usable shows there alone
//! ([`Registry::make_private`]); one made in the group keeps its group view.
//! The session is answered in the primary view ([`Registry::primary_view`]:
//! the private one once it has a topic); the other views mirror it.
//!
//! Several groups (TASK-069): views and places carry their chat, a group
//! by its id ([`GroupChat`]). The group of `CCTG_CHAT_ID` is the default one
//! ([`Registry::default_group`]): fallback views and new slots without a
//! private chat show there, and it is always usable. Other groups are
//! [`Registry::groups`] records; a group the bot left is `left`, its views
//! are not usable and stay for its return. `registry.json` version 3 names
//! the group of every stored chat; a version 2 file is migrated
//! ([`migrate_v2`]) into the default group.
//!
//! Sharing a slot to the group (TASK-064) is a property of the slot: a group
//! view that is no fallback. It holds for every later session of the slot.
//! A group view made by a share starts its topic with the share line
//! ([`View::opening`], [`share_line`]); an unshare removes the view and keeps
//! its topic in [`Registry::unshared`] until Telegram deleted it.
//!
//! Each person's menu in their private chat and their settings for it
//! (TASK-073) are kept in [`Registry::people`], by private chat. The people
//! owners added to the allowlist from the menu (TASK-081) are
//! [`Registry::members`].
//!
//! Paths, folder names and titles are private: nothing here logs them.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use transcript::telegram_len;

use super::buffer::Buffer;
use super::chat::{Chat, GroupChat, MessageKey, Place, PrivateChat};
use super::groups::{DEFAULT_GROUP_TITLE, Group, fallback_title};
use super::mention::Backlog;
use super::menu::Person;
use super::people::Member;
use super::status::Metrics;
use crate::wire::{HookEvent, HookPost};

/// 2 since TASK-061 (a slot's topic moved into its views, stored message ids
/// carry their chat), 3 since TASK-069 (a group chat carries its id).
/// Version 1 and 2 files are migrated on load ([`migrate_v1`],
/// [`migrate_v2`]); an older hub refuses a newer file. A file with an
/// archived slot or a topic waiting for its cleanup is [`ARCHIVE_VERSION`]
/// ([`Registry::settle_version`]).
pub const VERSION: u32 = 3;
/// A file with an archived slot or a queued cleanup (TASK-074): hub v0.1.27
/// and older do not read it, so they make no topics for archived slots.
/// Once neither is left the file is [`VERSION`] again.
pub const ARCHIVE_VERSION: u32 = 4;
/// Telegram limit for a topic name. Measured in UTF-16 units, which is never
/// less than the character count.
pub const MAX_TITLE: usize = 128;
/// A host name longer than this is cut, so `[host]` never eats the title.
const MAX_HOST: usize = 32;
/// Ended sessions that no slot shows any more are forgotten beyond this count.
pub const MAX_SESSIONS: usize = 1024;
const SHORT_ID: usize = 8;
const CLEAR_HANDOFF_TTL: Duration = Duration::from_secs(60);
/// A session started this recently is never ended by a device's list of live
/// claude pids: its SessionStart can overtake the POST of a list taken before
/// its process existed. A hook sends within 0.8 s of its snapshot.
const REAP_GRACE: Duration = Duration::from_secs(5);

const FILE_NAME: &str = "registry.json";
const TEMP_NAME: &str = "registry.json.tmp";
/// A version 1 file as the migration found it, for a rollback (TASK-061).
const V1_COPY_NAME: &str = "registry.v1.json";
const V1_COPY_TEMP_NAME: &str = "registry.v1.json.tmp";
/// A version 2 file as the migration found it, for a rollback (TASK-069).
const V2_COPY_NAME: &str = "registry.v2.json";
const V2_COPY_TEMP_NAME: &str = "registry.v2.json.tmp";

/// Preferred icons, from `getForumTopicIconStickers` (2026-09-23, 112
/// stickers). Used only while Telegram offers them, see [`Icons::from_offered`].
pub const ICON_ALIVE: &str = "5312016608254762256"; // ⚡️
pub const ICON_DEAD: &str = "5408906741125490282"; // 🏁
pub const ICON_WAITING: &str = "5377316857231450742"; // ❓
pub const ICON_NO_CHANNEL: &str = "5357121491508928442"; // 👀

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotState {
    Alive,
    Dead,
    Waiting,
    NoChannel,
}

/// `icon_custom_emoji_id` per state; `None` leaves the icon alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Icons {
    pub alive: Option<String>,
    pub dead: Option<String>,
    pub waiting: Option<String>,
    pub no_channel: Option<String>,
}

impl Default for Icons {
    fn default() -> Self {
        Self {
            alive: Some(ICON_ALIVE.to_owned()),
            dead: Some(ICON_DEAD.to_owned()),
            waiting: Some(ICON_WAITING.to_owned()),
            no_channel: Some(ICON_NO_CHANNEL.to_owned()),
        }
    }
}

impl Icons {
    pub fn for_state(&self, state: SlotState) -> Option<&str> {
        match state {
            SlotState::Alive => self.alive.as_deref(),
            SlotState::Dead => self.dead.as_deref(),
            SlotState::Waiting => self.waiting.as_deref(),
            SlotState::NoChannel => self.no_channel.as_deref(),
        }
    }

    /// Icons from the ids `getForumTopicIconStickers` offers: the preferred
    /// id of a state when it is offered, otherwise the smallest offered id
    /// that no state prefers. Returns the names of the substituted states.
    /// Fewer than four usable ids is an error: an id Telegram does not offer
    /// is never sent.
    pub fn from_offered(
        offered: impl IntoIterator<Item = String>,
    ) -> Result<(Self, Vec<&'static str>), IconError> {
        let offered: BTreeSet<String> = offered.into_iter().filter(|id| !id.is_empty()).collect();
        let preferred = [
            ("alive", ICON_ALIVE),
            ("dead", ICON_DEAD),
            ("waiting", ICON_WAITING),
            ("no_channel", ICON_NO_CHANNEL),
        ];
        let too_few = IconError::TooFew(offered.len());
        let mut spare = offered
            .iter()
            .filter(|id| !preferred.iter().any(|(_, wanted)| wanted == id));
        let mut chosen = Vec::new();
        let mut substituted = Vec::new();
        for (state, wanted) in preferred {
            if offered.contains(wanted) {
                chosen.push(Some(wanted.to_owned()));
            } else {
                let id = spare.next().ok_or_else(|| too_few.clone())?;
                chosen.push(Some(id.clone()));
                substituted.push(state);
            }
        }
        let [alive, dead, waiting, no_channel] =
            <[Option<String>; 4]>::try_from(chosen).map_err(|_| too_few)?;
        let icons = Self {
            alive,
            dead,
            waiting,
            no_channel,
        };
        Ok((icons, substituted))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IconError {
    #[error("getForumTopicIconStickers offered {0} icons; four distinct usable ones are needed")]
    TooFew(usize),
}

/// Strips the `\\?\` prefix, turns `\` into `/` and drops trailing
/// separators. Keeps the original case.
fn lexical(cwd: &str) -> String {
    let unprefixed = if let Some(rest) = cwd
        .get(..8)
        .filter(|head| head.eq_ignore_ascii_case(r"\\?\UNC\"))
        .and_then(|_| cwd.get(8..))
    {
        format!(r"\\{rest}")
    } else {
        cwd.strip_prefix(r"\\?\").unwrap_or(cwd).to_owned()
    };
    let mut path = unprefixed.replace('\\', "/");
    while path.len() > 1 && path.ends_with('/') {
        path.pop();
    }
    path
}

fn is_windows_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || path.starts_with("//")
}

/// Slot identity of a folder: lexical only, case-folded for Windows paths
/// (drive letter or UNC). Symlinks, junctions and 8.3 names are resolved by
/// the reporting device, never here: the hub cannot see another machine.
pub fn folder_key(cwd: &str) -> String {
    let path = lexical(cwd);
    if is_windows_path(&path) {
        path.to_lowercase()
    } else {
        path
    }
}

/// Last component of `cwd` as it was spelled, for the topic title.
pub fn folder_name(cwd: &str) -> String {
    let path = lexical(cwd);
    match path.rsplit('/').next() {
        Some(last) if !last.is_empty() => last.to_owned(),
        _ => path,
    }
}

fn short(session_id: &str) -> &str {
    session_id
        .char_indices()
        .nth(SHORT_ID)
        .map_or(session_id, |(end, _)| &session_id[..end])
}

/// Control characters (newlines included) become spaces, runs of whitespace one.
fn one_line(text: &str) -> String {
    text.split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// At most `limit` UTF-16 units; a cut text ends with `…`.
pub(crate) fn cut(text: &str, limit: usize) -> String {
    if telegram_len(text) <= limit {
        return text.to_owned();
    }
    if limit == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 1; // the ellipsis
    for c in text.chars() {
        if used + c.len_utf16() > limit {
            break;
        }
        used += c.len_utf16();
        out.push(c);
    }
    out.push('…');
    out
}

/// `[host] folder #N · label`, at most [`MAX_TITLE`] UTF-16 units. `#N` only
/// for `ordinal > 1`. The label goes first when space runs out, then the
/// folder; `[host]` and `#N` always stay.
pub fn topic_title(host: &str, folder: &str, ordinal: u32, label: Option<&str>) -> String {
    let head = format!("[{}]", cut(&one_line(host), MAX_HOST));
    let suffix = if ordinal > 1 {
        format!(" #{ordinal}")
    } else {
        String::new()
    };
    let folder_room = MAX_TITLE - telegram_len(&head) - 1 - telegram_len(&suffix);
    let mut title = format!("{head} {}{suffix}", cut(&one_line(folder), folder_room));
    if let Some(label) = label.map(one_line).filter(|label| !label.is_empty()) {
        let room = MAX_TITLE.saturating_sub(telegram_len(&title) + telegram_len(" · "));
        if room > 1 {
            title.push_str(" · ");
            title.push_str(&cut(&label, room));
        }
    }
    title
}

/// Posted once into the topics of a slot a split session was taken out of
/// when a registry of hub v0.1.33 or older is healed (TASK-093).
pub const RELEASED_NOTE: &str =
    "Эта тема больше не связана с сессией: она вернулась в свою прежнюю тему.";
/// Last line of a block whose subagent or nested run is still working.
pub const BLOCK_RUNNING: &str = "в работе…";
/// Last line of a block whose session ended before its result arrived.
pub const BLOCK_LOST: &str = "итог не получен";
/// Tries of one block send or edit before it is given up.
pub const MAX_BLOCK_ATTEMPTS: u32 = 5;
/// Subagent records kept; beyond this the oldest settled one is forgotten
/// (a reply to its block then carries no `target_agent`).
pub const MAX_SUBAGENTS: usize = 1024;

/// `<type> <short id>` of a block: the type from a subagent header
/// `↳ <type> <id>[: <description>]`, `nested` for a nested run.
fn block_label(key: &BlockKey, header: &str) -> String {
    match key {
        BlockKey::Agent(id) => {
            let kind = header
                .strip_prefix("↳ ")
                .and_then(|rest| rest.split_once(&format!(" {id}")))
                .map_or("agent", |(kind, _)| kind);
            format!("{kind} {}", short(id))
        }
        BlockKey::Nested(session) => format!("nested {}", short(session)),
    }
}

/// `⇣ nested <short id>`, the header of a nested run's block.
pub fn nested_header(session_id: &str) -> String {
    format!("⇣ nested {}", short(session_id))
}

pub fn separator(session_id: &str, resumed: bool) -> String {
    let how = if resumed { "resumed" } else { "new" };
    format!("── session {} · {how} ──", short(session_id))
}

/// How a [`share_line`] starts.
const SHARE_LINE_START: &str = "── общий доступ: ";

/// The first line of a group topic made by a share (TASK-064): `name` is
/// who shared the slot.
pub fn share_line(name: &str) -> String {
    format!("{SHARE_LINE_START}{name} ──")
}

/// What of separator text `pending` is still to post once `sent` reached
/// the topic: without the lines both begin with, else without `sent` at its
/// end. A share line joined before or after a separator on its way, or a
/// new session's separator put after a share line on its way (TASK-064),
/// never goes twice. `None`: nothing is left.
fn unsent(pending: &str, sent: &str) -> Option<String> {
    let pending: Vec<&str> = pending.split('\n').collect();
    let sent: Vec<&str> = sent.split('\n').collect();
    let common = pending
        .iter()
        .zip(&sent)
        .take_while(|(left, right)| left == right)
        .count();
    let rest = if common > 0 {
        &pending[common..]
    } else if pending.ends_with(&sent) {
        &pending[..pending.len() - sent.len()]
    } else {
        &pending[..]
    };
    (!rest.is_empty()).then(|| rest.join("\n"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SlotId(pub usize);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Slot {
    pub host: String,
    /// [`folder_key`] of the folder: the identity.
    pub folder_key: String,
    /// [`folder_name`] as first spelled: the display.
    pub folder_name: String,
    pub ordinal: u32,
    #[serde(default)]
    pub current_session: Option<String>,
    /// Monotonic in-memory generation of the slot's root (TASK-128): every
    /// change of `current_session` or archive bumps it, so an A -> B -> A
    /// return cannot revive an old attachment binding.
    #[serde(skip)]
    pub root_epoch: u64,
    /// Topic messages no session of the slot could take yet (TASK-017).
    #[serde(default, skip_serializing_if = "Buffer::is_idle")]
    pub buffer: Buffer,
    /// The chats the slot shows in, at most one view per chat, in the
    /// order they came: a slot made in the group has the group's first; one
    /// made while its owner's private chat was usable has only that
    /// (TASK-063; a hub before that answers in the first). Never empty (the
    /// loader refuses a slot without one).
    pub views: Vec<View>,
    /// Unix seconds since the hub first saw the slot dead (TASK-074).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dead_since: Option<u64>,
    /// Its topics were cleaned away (TASK-074): no topic until a session
    /// takes it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub archived: bool,
}

impl PartialEq for Slot {
    fn eq(&self, other: &Self) -> bool {
        self.host == other.host
            && self.folder_key == other.folder_key
            && self.folder_name == other.folder_name
            && self.ordinal == other.ordinal
            && self.current_session == other.current_session
            && self.buffer == other.buffer
            && self.views == other.views
            && self.dead_since == other.dead_since
            && self.archived == other.archived
    }
}

impl Slot {
    /// The caller sets [`Registry::dirty`] when it changes a saved field.
    pub fn view_mut(&mut self, chat: Chat) -> Option<&mut View> {
        self.views.iter_mut().find(|view| view.chat == chat)
    }
}

/// A slot in one chat: its topic there and what Telegram shows of it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct View {
    pub chat: Chat,
    #[serde(default)]
    pub topic_id: Option<i64>,
    /// Name and icon Telegram shows now, as far as the hub knows.
    #[serde(default)]
    pub applied_title: Option<String>,
    #[serde(default)]
    pub applied_icon: Option<String>,
    /// Separator to post once the topic exists.
    #[serde(default)]
    pub pending_separator: Option<String>,
    /// The status message in the topic (TASK-029); its id is one of `chat`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<StatusMessage>,
    /// The group view of a slot that shows in the group only because its
    /// owner's private chat was not usable (TASK-063): it goes once that
    /// chat takes the session again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fallback: bool,
    /// The line this view's topic starts with once it is made (the share
    /// line, TASK-064).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opening: Option<String>,
    /// The group view of a shared slot: messages kept for the agent's next
    /// mention (TASK-077).
    #[serde(default, skip_serializing_if = "Backlog::is_empty")]
    pub backlog: Backlog,
    /// The group view of a shared slot hands every message to the session,
    /// not only mentions of the agent (TASK-077).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub every_message: bool,
    /// The topic was told once that the agent answers only mentions.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mention_told: bool,
    /// A topic call for this view is in flight.
    #[serde(skip)]
    pub busy: bool,
    /// Name and icon a call already failed with; not retried until they
    /// change or [`Registry::retry_failed`] runs.
    #[serde(skip)]
    pub failed: Option<(String, Option<String>)>,
}

impl View {
    pub fn new(chat: Chat) -> Self {
        Self {
            chat,
            topic_id: None,
            applied_title: None,
            applied_icon: None,
            pending_separator: None,
            status: None,
            fallback: false,
            opening: None,
            backlog: Backlog::default(),
            every_message: false,
            mention_told: false,
            busy: false,
            failed: None,
        }
    }

    /// Its topic, once it has one.
    pub fn place(&self) -> Option<Place> {
        self.topic_id.map(|topic| Place::topic(self.chat, topic))
    }

    /// Its status message, once it has one.
    pub fn status_message(&self) -> Option<MessageKey> {
        self.status
            .map(|status| MessageKey::new(self.chat, status.message_id))
    }
}

/// The status message of a slot: the last message of its topic (TASK-062).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusMessage {
    pub message_id: i64,
    /// A hub before TASK-062 pinned it (TASK-029): it is replaced by a new
    /// status message at the end of the topic once, and unpinned when it
    /// cannot be deleted. The hub never pins now.
    #[serde(default)]
    pub pinned: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionKind {
    TopLevel,
    /// A nested `claude -p`. `parent: None` is "nested, parent unknown":
    /// still never a slot of its own.
    Nested {
        parent: Option<String>,
    },
}

/// The audience when each native turn began. A turn entirely offline
/// may use only the intersection of the audiences known since attach.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct CodexAudience {
    pub offline: Vec<Place>,
    pub turns: Vec<(String, Vec<Place>)>,
}

impl CodexAudience {
    pub(crate) fn remember(&mut self, turn: &str, places: Vec<Place>) {
        self.offline.retain(|place| places.contains(place));
        if self.turns.iter().any(|(id, _)| id == turn) {
            return;
        }
        // One active turn plus the device's undelivered answers.
        if self.turns.len() > crate::wire::MAX_REPLAY_TURNS {
            self.turns.remove(0);
        }
        self.turns.push((turn.to_owned(), places));
    }

    pub(crate) fn for_turn(&self, turn: &str) -> Vec<Place> {
        self.turns
            .iter()
            .find(|(id, _)| id == turn)
            .map_or_else(|| self.offline.clone(), |(_, places)| places.clone())
    }
}

/// An adapter replacement may carry already spooled turn answers across
/// one generation, only to the same physical topics. No answer text on disk.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct CodexRecovery {
    pub instance: u64,
    pub slot: SlotId,
    pub audience: CodexAudience,
    pub events: Vec<crate::wire::EventId>,
    pub until_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEntry {
    pub host: String,
    pub kind: SessionKind,
    /// Own slot for a top-level session, the parent's slot for a nested one.
    #[serde(default)]
    pub slot: Option<SlotId>,
    #[serde(default)]
    pub transcript_path: String,
    /// Recovered only after the agent confirms the same tool invocations.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) shell_runs: Vec<crate::background::ShellRun>,
    /// The authenticated device and adapter generation of a native thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) codex: Option<(Option<String>, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) codex_audience: Option<CodexAudience>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) codex_recovery: Option<CodexRecovery>,
    /// Each active child keeps its spawning input's address even if the
    /// parent's turn finishes or a different Telegram topic sends a prompt.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) codex_children: BTreeMap<String, Option<(Place, i64)>>,
    /// Last user message actually handed to this run, for an open turn's
    /// permission alerts. Keep its exact view across a hub restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) alert_reply: Option<(Place, i64)>,
    /// A newly linked group starts at the next input. In particular reconnect
    /// must never replay a pending local approval into a newly linked topic.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) wait_for_public_turn: bool,
    /// Generated names can contain words of an earlier local-only prompt.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) private_prefix: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) panel_device: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) local_requests: Vec<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) local_turns: Vec<String>,
    #[serde(default)]
    pub claude_pid: Option<u32>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub ended: bool,
    /// Registry sequence number of the last event; orders pruning.
    #[serde(default)]
    pub seen: u64,
    /// Agent connection number; connections do not survive a hub restart.
    #[serde(skip)]
    pub agent: Option<u64>,
    #[serde(skip)]
    pub waiting: bool,
    /// The topic was told once that this session's questions wait in the
    /// terminal because its client has no question hook (TASK-038).
    #[serde(skip)]
    pub question_hint: bool,
    /// The `⇣ nested` block of a nested run in its parent's topic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<Block>,
    /// The live transcript stream of a top-level session (TASK-016).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<Stream>,
    /// The last status line numbers of a live top-level session (TASK-029).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics: Option<Metrics>,
    /// The hub build this session's topic was last warned about: its agent
    /// runs another cctg build (TASK-040). One warning per hub build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_warned: Option<String>,
    /// A client restart cut off this session's work: its next bound agent
    /// gets one channel message to go on (TASK-047).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restart_interrupted: bool,
    /// A resume could have reclaimed an earlier slot but for the reap grace.
    /// Retry on hub restart once the earlier session is actually ended.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    deferred_slot_heal: bool,
    /// The background subagents that restart stopped, by agent id: the
    /// message names them (TASK-047).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restart_agents: Vec<String>,
}

/// What survives a restart of a session's transcript stream.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stream {
    /// Transcript bytes whose stream messages Telegram has accepted (the
    /// next read after a restart starts here). `None`: nothing read yet;
    /// the first read starts at the end of the file, so a session resumed
    /// from before the hub knew it does not replay its history.
    #[serde(default)]
    pub offset: Option<u64>,
    /// Tool calls of the turn at `offset` whose line is not sent yet: no
    /// result yet, or an earlier call has none.
    #[serde(default)]
    #[serde(with = "call_snapshot")]
    pub calls: PendingCalls,
    /// Telegram messages handed to the session's agent that show 👀 and wait
    /// for their channel record to turn ✍.
    #[serde(default)]
    pub receipts: Vec<MessageKey>,
    /// A receipt's thread is evidence, not a way to infer its chat.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub receipt_places: Vec<(MessageKey, Place)>,
    /// The delivery cursor above belongs to this view. Legacy state has
    /// only the common cursor and seeds all already published views once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<Place>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mirrors: Vec<StreamCursor>,
    /// Session effects observed through this byte (not a delivery ack).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed: Option<u64>,
    /// Receipts that stand for a burst handed as one inbound (TASK-048):
    /// receipt -> the burst's other messages, which turn ✍ with it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<(MessageKey, Vec<MessageKey>)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamCursor {
    pub place: Place,
    pub offset: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[serde(with = "call_snapshot")]
    pub calls: PendingCalls,
}

/// A prefix, its outstanding writes, and the registry saver must not each
/// own another copy of the tool descriptions. On disk these remain ordinary
/// arrays of records, including for registries predating per-view cursors.
pub type PendingCalls = Vec<std::sync::Arc<PendingCall>>;

mod call_snapshot {
    use super::*;

    pub fn serialize<S: serde::Serializer>(calls: &PendingCalls, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(calls.iter().map(AsRef::as_ref))
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<PendingCalls, D::Error> {
        Vec::<PendingCall>::deserialize(d)
            .map(|calls| calls.into_iter().map(std::sync::Arc::new).collect())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingCall {
    pub id: String,
    /// The `/brief` line of the call.
    pub line: String,
    /// Its result is in.
    #[serde(default)]
    pub done: bool,
    /// The first line of a failed result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A subagent matched to an `Agent` call of its parent: it has a block in
/// the topic of the parent's slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentEntry {
    pub parent_session: String,
    #[serde(default)]
    pub slot: Option<SlotId>,
    #[serde(default)]
    pub block: Block,
    /// Registry sequence number of the confirmation; orders eviction.
    #[serde(default)]
    pub seen: u64,
}

/// One collapsed message in a topic: a subagent or a nested run. The
/// registry keeps the text Telegram should show until Telegram took it, so a
/// restart neither loses nor repeats it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Block {
    /// `↳ <type> <id>[: <description>]` or `⇣ nested <id>`.
    #[serde(default)]
    pub header: String,
    /// The topic the message went to.
    #[serde(default)]
    pub place: Option<Place>,
    /// The message there, an id of `place`'s chat.
    #[serde(default)]
    pub message_id: Option<i64>,
    /// Text to send or edit to; `None` once Telegram shows it.
    #[serde(default)]
    pub pending: Option<String>,
    /// The block still ends with [`BLOCK_RUNNING`].
    #[serde(default)]
    pub running: bool,
    /// The first send is out without an answer. Found so after a restart,
    /// the block is never sent again: Telegram may have it already.
    #[serde(default)]
    pub sending: bool,
    /// A nested run's last turn answer, shown when the run ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    /// The "finished" reply to this block was handed out; never again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub notified: bool,
    #[serde(skip)]
    pub busy: bool,
    /// Waits for the retry tick.
    #[serde(skip)]
    pub failed: bool,
    #[serde(skip)]
    pub attempts: u32,
}

impl Block {
    /// Its message, once Telegram took it.
    pub fn message(&self) -> Option<MessageKey> {
        Some(MessageKey::new(self.place?.chat, self.message_id?))
    }

    fn running(header: String) -> Self {
        Self {
            pending: Some(format!("{header}\n{BLOCK_RUNNING}")),
            header,
            running: true,
            ..Self::default()
        }
    }
}

/// A short reply to a block that has just shown its final text, so the
/// topic gets a notification (an edit gives none).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockNotice {
    pub place: Place,
    pub reply_to: i64,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum BlockKey {
    /// By agent id.
    Agent(String),
    /// By the nested run's session id.
    Nested(String),
}

/// A block message the actor should send or edit. At most one per block is
/// in flight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockJob {
    Send {
        key: BlockKey,
        place: Place,
        text: String,
    },
    Edit {
        key: BlockKey,
        message: MessageKey,
        text: String,
    },
}

/// A topic call the actor should make for the view of `chat`. At most one per
/// view is in flight: the view is marked busy until the matching `topic_*`
/// result comes back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopicJob {
    Create {
        slot: SlotId,
        chat: Chat,
        name: String,
        icon: Option<String>,
    },
    Edit {
        slot: SlotId,
        chat: Chat,
        thread_id: i64,
        /// `None` keeps the current name or icon.
        name: Option<String>,
        icon: Option<String>,
    },
    Separator {
        slot: SlotId,
        chat: Chat,
        thread_id: i64,
        text: String,
    },
}

impl TopicJob {
    /// The slot and view it is for.
    pub fn view(&self) -> (SlotId, Chat) {
        match self {
            Self::Create { slot, chat, .. }
            | Self::Edit { slot, chat, .. }
            | Self::Separator { slot, chat, .. } => (*slot, *chat),
        }
    }

    /// The topic it is about; `None` for a create.
    pub fn thread(&self) -> Option<i64> {
        match self {
            Self::Create { .. } => None,
            Self::Edit { thread_id, .. } | Self::Separator { thread_id, .. } => Some(*thread_id),
        }
    }
}

/// What a hook event or an agent registration asks of the actor.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Followup {
    /// Read the ai-title from this transcript for this session.
    pub read_title: Option<(String, String)>,
    /// Sessions ended or pruned by this transition. The slots actor uses the
    /// ids to close prompts even when pruning removed the registry entries.
    pub ended_sessions: Vec<String>,
    /// The part of `ended_sessions` ended because their claude process was
    /// missing from the device's list of live pids.
    pub reaped: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Registry {
    pub version: u32,
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub slots: Vec<Slot>,
    #[serde(default)]
    pub sessions: BTreeMap<String, SessionEntry>,
    /// Personal indexes for owners who negotiated unread counts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) readers: Vec<super::unread::ReaderState>,
    #[serde(default)]
    pub subagents: BTreeMap<String, SubagentEntry>,
    /// `"<host>/<claude pid>"` -> session id; filled on SessionStart, cleared
    /// on SessionEnd (pids are reused).
    #[serde(default)]
    pub pids: BTreeMap<String, String>,
    /// Slot released by a just-ended `/clear`, keyed by host/pid. This is
    /// deliberately transient: pids are reused and the matching SessionStart
    /// follows immediately.
    #[serde(skip)]
    recent_clears: BTreeMap<String, (SlotId, Instant)>,
    /// Sessions whose SessionStart came within [`REAP_GRACE`]. Transient: a
    /// hub restart takes longer than the grace.
    #[serde(skip)]
    recent_starts: BTreeMap<String, Instant>,
    /// Set by every change that must reach `registry.json`.
    #[serde(skip)]
    pub dirty: bool,
    /// Views in private chats count: the bot has topics there (TASK-063).
    #[serde(skip)]
    pub private: bool,
    /// Scopes menu message IDs to their bot. Private slot views keep ownership
    /// and historical bindings, but are never delivery destinations in this mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) control_bot: Option<u64>,
    /// Private chats the bot cannot write to now (403: the user never
    /// pressed Start, or blocked the bot); their views wait (TASK-063).
    #[serde(skip)]
    pub closed: HashSet<PrivateChat>,
    /// Twins of the lasting messages of primary topics, newest last
    /// (TASK-063): a subagent block or a Resume offer is edited long after
    /// it went, also after a restart of the hub.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub twins: Vec<TwinLink>,
    /// Group topics of slots taken out of the group (TASK-064) that
    /// Telegram has not deleted yet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unshared: Vec<UnsharedTopic>,
    /// The menu and the settings of each person, by their private chat
    /// (TASK-073).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub people: Vec<Person>,
    /// The people owners added to the allowlist from the menu (TASK-081),
    /// in the order they were added.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<Member>,
    /// The last member key given (TASK-081 review): keys are never given
    /// twice, so a 🗑 drawn before a removal never hits the next person.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub member_keys: u32,
    /// The groups the hub knows (TASK-069), the default one among them
    /// once a hub loaded the file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<Group>,
    /// The group of `CCTG_CHAT_ID`, set by [`RegistryStore::load`]; a
    /// registry no hub loaded (unit tests) has [`unset_group`].
    #[serde(skip, default = "unset_group")]
    pub default_group: GroupChat,
    /// Topics of archived slots (TASK-074) that wait for their
    /// `deleteForumTopic`, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cleanup: Vec<CleanupTopic>,
}

/// A topic of an archived slot waiting for its delete (TASK-074), with the
/// view it was: a message written there before the delete brings it back
/// ([`Registry::revive_topic`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CleanupTopic {
    pub place: Place,
    pub slot: SlotId,
    pub view: View,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// The default group of a registry no hub loaded: 0 is no Telegram chat id.
fn unset_group() -> GroupChat {
    GroupChat::of(0)
}

/// What [`Registry::join_group`] changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupChange {
    /// A new group; `ready`: sessions may show there.
    Added { ready: bool },
    /// A known group became ready or stopped being so.
    ReadyChanged(bool),
    /// A group the bot had left is back.
    Returned { ready: bool },
    /// Nothing that needs telling.
    Quiet,
}

/// The group topic of a slot taken out of the group (TASK-064), to delete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsharedTopic {
    pub place: Place,
    /// Its status message (a twin), for when the topic stays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<i64>,
}

/// What a share did (TASK-064).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shared {
    /// A new group view, its topic to be made.
    Added,
    /// The fallback group view became the shared one, its topic kept.
    Adopted,
    Already,
}

/// What an unshare did (TASK-064).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unshared {
    /// The group view is gone; its topic, if any, is in
    /// [`Registry::unshared`].
    Removed,
    NotShared,
    /// Its topic is being made: removing the view now would leave that
    /// topic without anyone to delete it.
    Creating,
}

/// A message of a primary topic and its twin in a mirror topic (TASK-063).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TwinLink {
    pub primary: MessageKey,
    pub twin: MessageKey,
    /// The twin's topic (TASK-064), forgotten with it when the topic stops
    /// being a view; a hub before that named none
    /// ([`Registry::lasting_twin_thread`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<i64>,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            version: VERSION,
            seq: 0,
            slots: Vec::new(),
            sessions: BTreeMap::new(),
            readers: Vec::new(),
            subagents: BTreeMap::new(),
            pids: BTreeMap::new(),
            recent_clears: BTreeMap::new(),
            recent_starts: BTreeMap::new(),
            dirty: false,
            private: false,
            control_bot: None,
            closed: HashSet::new(),
            twins: Vec::new(),
            unshared: Vec::new(),
            people: Vec::new(),
            members: Vec::new(),
            member_keys: 0,
            groups: Vec::new(),
            default_group: unset_group(),
            cleanup: Vec::new(),
        }
    }
}

fn pid_key(host: &str, pid: u32) -> String {
    format!("{host}/{pid}")
}

impl Registry {
    fn touch(&mut self) -> u64 {
        self.seq += 1;
        self.dirty = true;
        self.seq
    }

    pub fn slot(&self, id: SlotId) -> Option<&Slot> {
        self.slots.get(id.0)
    }

    /// The person of private chat `chat` (TASK-073), once they have a menu.
    pub fn person(&self, chat: PrivateChat) -> Option<&Person> {
        self.people.iter().find(|person| person.chat == chat)
    }

    /// The person of private chat `chat`, made when missing; marks the
    /// registry dirty.
    pub fn person_mut(&mut self, chat: PrivateChat) -> &mut Person {
        self.dirty = true;
        let at = match self.people.iter().position(|person| person.chat == chat) {
            Some(at) => at,
            None => {
                self.people.push(Person::new(chat));
                self.people.len() - 1
            }
        };
        &mut self.people[at]
    }

    /// The member of private chat `chat` (TASK-081).
    pub fn member(&self, chat: PrivateChat) -> Option<&Member> {
        self.members.iter().find(|member| member.chat == chat)
    }

    /// Adds a member; its key is one past every key given before (1 for
    /// the first), a removed member's too. The caller checks that `chat` is
    /// no member yet.
    pub fn add_member(&mut self, chat: PrivateChat, name: String, username: Option<String>) -> u32 {
        let key = self
            .members
            .iter()
            .map(|member| member.key)
            .fold(self.member_keys, u32::max)
            .saturating_add(1);
        self.member_keys = key;
        self.members.push(Member {
            chat,
            name,
            username,
            key,
        });
        self.dirty = true;
        key
    }

    /// Removes the member with `key`.
    pub fn remove_member(&mut self, key: u32) -> Option<Member> {
        let at = self.members.iter().position(|member| member.key == key)?;
        self.dirty = true;
        Some(self.members.remove(at))
    }

    /// Keeps the members `keep` takes.
    pub fn retain_members(&mut self, mut keep: impl FnMut(&Member) -> bool) {
        let before = self.members.len();
        self.members.retain(|member| keep(member));
        if self.members.len() != before {
            self.dirty = true;
        }
    }

    /// The caller sets [`Registry::dirty`] when it changes a saved field.
    pub fn slot_mut(&mut self, id: SlotId) -> Option<&mut Slot> {
        self.slots.get_mut(id.0)
    }

    pub(super) fn groups_only(&self) -> bool {
        self.control_bot.is_some()
    }

    fn set_control_bot(&mut self, next: Option<u64>) {
        if self.control_bot != next {
            self.control_bot = next;
            for person in &mut self.people {
                person.settings.codex_files = false;
                person.menu = None;
                person.on_request = true;
            }
            self.dirty = true;
        }
    }

    /// The slot of topic `place`; General (no topic) is no slot's.
    pub fn slot_by_topic(&self, place: Place) -> Option<SlotId> {
        place.thread?;
        if self.groups_only() && place.chat.is_private() {
            return None;
        }
        self.slots
            .iter()
            .position(|slot| {
                slot.views.iter().any(|view| {
                    (!self.groups_only() || !view.fallback) && view.place() == Some(place)
                })
            })
            .map(SlotId)
    }

    /// The bot writes to `chat` now: a known group it has not left, the
    /// default group also without a record (TASK-069), or a private chat
    /// while private chats are on and it is not closed (TASK-063).
    pub fn usable(&self, chat: Chat) -> bool {
        match chat {
            Chat::Group(group) => self
                .group(group)
                .map_or(group == self.default_group, |known| !known.left),
            Chat::Private(private) => {
                self.private && !self.groups_only() && !self.closed.contains(&private)
            }
        }
    }

    /// `chat` is a known group the bot left (TASK-069): nothing goes there.
    /// A group without a record is not: a `/connect` there is answered.
    pub fn left(&self, chat: Chat) -> bool {
        matches!(chat, Chat::Group(group) if self.group(group).is_some_and(|known| known.left))
    }

    /// The default group (`CCTG_CHAT_ID`) as a chat.
    pub fn default_chat(&self) -> Chat {
        Chat::Group(self.default_group)
    }

    /// The record of group `chat` (TASK-069).
    pub fn group(&self, chat: GroupChat) -> Option<&Group> {
        self.groups.iter().find(|group| group.chat == chat)
    }

    /// Group `chat`'s number in the registry, from 1: what logs name it by.
    pub fn group_number(&self, chat: GroupChat) -> Option<usize> {
        self.groups
            .iter()
            .position(|group| group.chat == chat)
            .map(|at| at + 1)
    }

    /// The bot is in group `chat` (TASK-069): its record made or updated
    /// with its title (when known), readiness and right to delete; a group
    /// it had left is back.
    pub fn join_group(
        &mut self,
        chat: GroupChat,
        title: Option<String>,
        ready: bool,
        can_delete: bool,
    ) -> GroupChange {
        let Some(group) = self.groups.iter_mut().find(|group| group.chat == chat) else {
            self.groups.push(Group {
                chat,
                title,
                ready,
                can_delete,
                left: false,
            });
            self.dirty = true;
            return GroupChange::Added { ready };
        };
        let before = group.clone();
        if title.is_some() {
            group.title = title;
        }
        group.can_delete = can_delete;
        group.ready = ready;
        let returned = std::mem::take(&mut group.left);
        let change = if returned {
            GroupChange::Returned { ready }
        } else if before.ready != ready {
            GroupChange::ReadyChanged(ready)
        } else {
            GroupChange::Quiet
        };
        if *group != before {
            self.dirty = true;
        }
        change
    }

    /// The bot is no longer in group `chat`; `true` when that is news.
    pub fn leave_group(&mut self, chat: GroupChat) -> bool {
        let Some(group) = self.groups.iter_mut().find(|group| group.chat == chat) else {
            return false;
        };
        if group.left {
            return false;
        }
        group.left = true;
        self.dirty = true;
        true
    }

    /// The groups `slot` may be shared to or taken out of (TASK-069), each
    /// with whether it shows there: the default group first, then the
    /// ready groups the bot is in, in the order they came, and any group
    /// the slot is shared to.
    pub fn share_targets(&self, id: SlotId) -> Vec<(GroupChat, bool)> {
        let known = self
            .groups
            .iter()
            .map(|group| group.chat)
            .filter(|chat| *chat != self.default_group);
        std::iter::once(self.default_group)
            .chain(known)
            .filter_map(|chat| {
                let shared = self.shared(id, Chat::Group(chat));
                let open = chat == self.default_group
                    || self
                        .group(chat)
                        .is_some_and(|group| group.ready && !group.left);
                (open || shared).then_some((chat, shared))
            })
            .collect()
    }

    /// How group `chat` is named to people: its title, else a fixed name.
    pub fn group_title(&self, chat: GroupChat) -> String {
        if let Some(title) = self.group(chat).and_then(|group| group.title.clone()) {
            return title;
        }
        if chat == self.default_group {
            return DEFAULT_GROUP_TITLE.to_owned();
        }
        fallback_title(self.group_number(chat).unwrap_or(self.groups.len() + 1))
    }

    /// The view the slot's session is answered in: a usable view with a
    /// topic, a private one first (TASK-063: the owner's view; the group
    /// mirrors it). `None` while no usable view has its topic yet.
    pub fn primary_view(&self, id: SlotId) -> Option<&View> {
        let views = &self.slot(id)?.views;
        let ready = |view: &&View| view.topic_id.is_some() && self.usable_view(view);
        views
            .iter()
            .filter(ready)
            .find(|view| view.chat.is_private())
            .or_else(|| views.iter().find(ready))
    }

    /// The topic of the twin of a lasting link kept without one (by a hub
    /// before TASK-064): the view in the twin's chat of the slot whose block
    /// or Resume offer the primary message is.
    pub fn lasting_twin_thread(&self, link: &TwinLink) -> Option<i64> {
        let agents = self.subagents.values().map(|entry| &entry.block);
        let nested = self
            .sessions
            .values()
            .filter_map(|entry| entry.block.as_ref());
        let slot = agents
            .chain(nested)
            .filter(|block| block.message() == Some(link.primary))
            .find_map(|block| self.slot_by_topic(block.place?))
            .or_else(|| {
                self.slots
                    .iter()
                    .position(|slot| {
                        slot.buffer.resume.as_ref().and_then(|note| note.message)
                            == Some(link.primary)
                    })
                    .map(SlotId)
            })?;
        self.slots[slot.0]
            .views
            .iter()
            .find(|view| view.chat == link.twin.chat)?
            .topic_id
    }

    /// The topic of the slot's primary view, where its session's messages go.
    pub fn place(&self, id: SlotId) -> Option<Place> {
        self.primary_view(id)?.place()
    }

    /// The topics that mirror the primary one (TASK-063): the slot's other
    /// usable views with a topic.
    pub fn mirrors(&self, id: SlotId) -> Vec<Place> {
        let Some(primary) = self.place(id) else {
            return Vec::new();
        };
        self.slot(id)
            .into_iter()
            .flat_map(|slot| &slot.views)
            .filter(|view| self.usable_view(view))
            .filter_map(View::place)
            .filter(|place| *place != primary)
            .collect()
    }

    /// Old automatic fallback topics stay in the registry. Only an explicit
    /// selection can grant a group access when management is separate.
    pub(super) fn usable_view(&self, view: &View) -> bool {
        self.usable(view.chat) && (!self.groups_only() || !view.fallback)
    }

    /// A slot just made shows in `chat` alone (TASK-063: its owner's private
    /// chat; the group only by a share, TASK-064): its one view, the group's
    /// placeholder, is replaced while it has no topic and no call in flight.
    /// `false`: the slot is not such a one.
    pub fn make_private(&mut self, id: SlotId, chat: Chat) -> bool {
        let Some(slot) = self.slots.get_mut(id.0) else {
            return false;
        };
        match slot.views.as_slice() {
            [view] if view.chat != chat && view.topic_id.is_none() && !view.busy => {
                slot.views = vec![View::new(chat)];
                self.dirty = true;
                true
            }
            _ => false,
        }
    }

    /// The slot shows in `chat` too (TASK-063: its owner's private chat, or
    /// the group when no view of it is usable); `false` when it did already.
    pub fn add_view(&mut self, id: SlotId, chat: Chat) -> bool {
        let Some(slot) = self.slots.get_mut(id.0) else {
            return false;
        };
        if slot.views.iter().any(|view| view.chat == chat) {
            return false;
        }
        slot.views.push(View::new(chat));
        self.dirty = true;
        true
    }

    /// `view`, taken out by [`Self::remove_view`], is the slot's again
    /// (TASK-069: a fallback view held while its owner picks a group).
    /// `false`: no such slot, or it has a view in that chat already.
    /// A topic call in flight when it was taken out was answered while it
    /// was away: it is not busy, as after a restart (TASK-069 review 3).
    pub fn put_back_view(&mut self, id: SlotId, mut view: View) -> bool {
        let Some(slot) = self.slots.get_mut(id.0) else {
            return false;
        };
        if slot.views.iter().any(|kept| kept.chat == view.chat) {
            return false;
        }
        view.busy = false;
        view.failed = None;
        slot.views.push(view);
        self.dirty = true;
        true
    }

    /// The slot no longer shows in `chat` (TASK-063: a fallback group view
    /// once the private chat took the session again): the view removed.
    /// `None` when it is not there or the slot's only view.
    pub fn remove_view(&mut self, id: SlotId, chat: Chat) -> Option<View> {
        let slot = self.slots.get_mut(id.0)?;
        if slot.views.len() < 2 {
            return None;
        }
        let at = slot.views.iter().position(|view| view.chat == chat)?;
        self.dirty = true;
        Some(slot.views.remove(at))
    }

    /// The slot is shared to `chat` (TASK-064): it has a view there that is
    /// no fallback.
    pub fn shared(&self, id: SlotId, chat: Chat) -> bool {
        self.slot(id)
            .is_some_and(|slot| slot.views.iter().any(|v| v.chat == chat && !v.fallback))
    }

    /// Shares the slot to `chat` (TASK-064): a new view whose topic starts
    /// with `line`, or the fallback view kept as the shared one (its topic
    /// gets `line` next). `None`: no such slot.
    /// A new view takes the slot's mention mode (TASK-077) from its other
    /// shared group views (TASK-069: one mode per slot).
    pub fn share(&mut self, id: SlotId, chat: Chat, line: String) -> Option<Shared> {
        let slot = self.slots.get_mut(id.0)?;
        let every_message = slot.views.iter().any(|view| {
            matches!(view.chat, Chat::Group(_))
                && view.chat != chat
                && !view.fallback
                && view.every_message
        });
        let Some(view) = slot.view_mut(chat) else {
            slot.views.push(View {
                opening: Some(line),
                every_message,
                ..View::new(chat)
            });
            self.dirty = true;
            return Some(Shared::Added);
        };
        if !view.fallback {
            return Some(Shared::Already);
        }
        view.fallback = false;
        if view.topic_id.is_some() {
            view.pending_separator = Some(match view.pending_separator.take() {
                Some(separator) => format!("{line}\n{separator}"),
                None => line,
            });
        } else {
            view.opening = Some(line);
        }
        self.dirty = true;
        Some(Shared::Adopted)
    }

    /// Takes the slot out of `chat` (TASK-064): its shared view goes, and
    /// its topic waits in [`Registry::unshared`] to be deleted.
    pub fn unshare(&mut self, id: SlotId, chat: Chat) -> Unshared {
        if !self.shared(id, chat) {
            return Unshared::NotShared;
        }
        let creating = self.slots[id.0]
            .views
            .iter()
            .any(|view| view.chat == chat && view.topic_id.is_none() && view.busy);
        if creating {
            return Unshared::Creating;
        }
        let Some(view) = self.remove_view(id, chat) else {
            return Unshared::NotShared;
        };
        if let Some(place) = view.place() {
            self.unshared.push(UnsharedTopic {
                place,
                status: view.status.map(|status| status.message_id),
            });
        }
        Unshared::Removed
    }

    /// A slot is free when no session that is still running holds it.
    fn is_free(&self, id: SlotId) -> bool {
        match self.slots[id.0].current_session.as_deref() {
            None => true,
            Some(session) => self.sessions.get(session).is_none_or(|entry| entry.ended),
        }
    }

    pub fn state(&self, id: SlotId) -> SlotState {
        let entry = self.slots[id.0]
            .current_session
            .as_deref()
            .and_then(|session| self.sessions.get(session));
        match entry {
            None => SlotState::Dead,
            Some(entry) if entry.ended => SlotState::Dead,
            Some(entry) if entry.agent.is_none() => SlotState::NoChannel,
            Some(entry) if entry.waiting => SlotState::Waiting,
            Some(_) => SlotState::Alive,
        }
    }

    pub fn desired_title(&self, id: SlotId) -> String {
        let slot = &self.slots[id.0];
        let label = slot.current_session.as_deref().map(|session| {
            self.sessions
                .get(session)
                .and_then(|entry| entry.title.clone())
                .unwrap_or_else(|| short(session).to_owned())
        });
        topic_title(
            &slot.host,
            &slot.folder_name,
            slot.ordinal,
            label.as_deref(),
        )
    }

    fn publication_title(&self, id: SlotId) -> String {
        let slot = &self.slots[id.0];
        if let Some(session) = slot.current_session.as_deref()
            && self.sessions.get(session).is_some_and(|s| s.private_prefix)
        {
            return topic_title(
                &slot.host,
                &slot.folder_name,
                slot.ordinal,
                Some(short(session)),
            );
        }
        self.desired_title(id)
    }

    /// The slot for a top-level session, in this order: the slot it holds
    /// or held, if it is still its own or free, wherever its cwd is now
    /// (TASK-093); on `/clear` (`clear_pid`), the slot of the previous
    /// session of the same claude process on the same host, which that
    /// session gives up; the first free slot of its folder (its slot's
    /// folder when it has a slot on this host, else its cwd's); a new
    /// ordinal of that folder.
    fn allocate(
        &mut self,
        session: &str,
        host: &str,
        cwd: &str,
        enrolled: Option<&str>,
        clear_pid: Option<u32>,
        clear_slot: Option<SlotId>,
    ) -> SlotId {
        let own = self
            .sessions
            .get(session)
            // A nested run borrowed its parent's slot; it never owned it.
            .filter(|entry| entry.kind == SessionKind::TopLevel)
            .and_then(|entry| entry.slot)
            .filter(|id| self.slots.get(id.0).is_some_and(|slot| slot.host == host));
        if let Some(own) = own
            && (self.slots[own.0].current_session.as_deref() == Some(session)
                || (!self.groups_only() && self.is_free(own)))
        {
            return own;
        }
        // A known session's folder is its slot's, wherever its cwd went
        // (worktree, `/cd`, resume from elsewhere, TASK-093).
        let (key, name) = match own {
            Some(own) => (
                self.slots[own.0].folder_key.clone(),
                self.slots[own.0].folder_name.clone(),
            ),
            // Never inherit a Claude topic's sharing, buffer, transcript
            // reader or ordinal. Two enrolled machines may share a hostname.
            None if crate::wire::codex_thread(session).is_some() => (
                format!(
                    "codex://{}/{}",
                    enrolled.unwrap_or("shared"),
                    folder_key(cwd)
                ),
                format!("Codex · {}", folder_name(cwd)),
            ),
            None => (folder_key(cwd), folder_name(cwd)),
        };
        let same_folder = |slot: &Slot| slot.host == host && slot.folder_key == key;
        if !self.groups_only()
            && let Some(id) = clear_slot
            && self.slots.get(id.0).is_some_and(|slot| slot.host == host)
            && self.is_free(id)
        {
            return id;
        }
        let previous = clear_pid
            .and_then(|pid| self.pids.get(&pid_key(host, pid)))
            .filter(|previous| previous.as_str() != session)
            .cloned();
        if let Some(previous) = previous
            && let Some(id) = self.sessions.get(&previous).and_then(|entry| entry.slot)
            && self.slots[id.0].host == host
            && self.slots[id.0].current_session.as_deref() == Some(previous.as_str())
        {
            if let Some(entry) = self.sessions.get_mut(&previous) {
                entry.ended = true;
                entry.waiting = false;
            }
            if !self.groups_only() {
                return id;
            }
        }
        let mut ordinals: Vec<(u32, SlotId)> = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| same_folder(slot))
            .map(|(index, slot)| (slot.ordinal, SlotId(index)))
            .collect();
        ordinals.sort();
        // A group grant is for a particular conversation. A fresh UUID,
        // including /clear, cannot inherit the last occupant's audience.
        if let Some(&(_, id)) = ordinals.iter().find(|(_, id)| {
            let slot = &self.slots[id.0];
            self.is_free(*id)
                && (!self.groups_only()
                    || slot.archived
                    || (slot.buffer.is_idle()
                        && matches!(slot.views.as_slice(), [view]
                            if view.chat.is_private() && view.topic_id.is_none() && !view.busy)
                        && slot
                            .current_session
                            .as_ref()
                            .and_then(|s| self.sessions.get(s))
                            .is_some_and(|s| s.panel_device.as_deref() == enrolled)))
        }) {
            return id;
        }
        let ordinal = ordinals.last().map_or(1, |(ordinal, _)| ordinal + 1);
        self.slots.push(Slot {
            host: host.to_owned(),
            folder_key: key,
            folder_name: name,
            ordinal,
            current_session: None,
            root_epoch: 0,
            buffer: Buffer::default(),
            views: vec![View::new(self.default_chat())],
            dead_since: None,
            archived: false,
        });
        SlotId(self.slots.len() - 1)
    }

    fn occupy(&mut self, id: SlotId, session: &str, resumed: bool) {
        let slot = &mut self.slots[id.0];
        match slot.current_session.as_deref() {
            Some(current) if current == session => {}
            Some(_) => {
                let text = separator(session, resumed);
                for view in &mut slot.views {
                    // A share line not posted yet stays the topic's first
                    // (TASK-064); an older separator is replaced.
                    let line = view
                        .pending_separator
                        .as_deref()
                        .and_then(|pending| pending.split('\n').next())
                        .filter(|line| line.starts_with(SHARE_LINE_START));
                    view.pending_separator = Some(match line {
                        Some(line) => format!("{line}\n{text}"),
                        None => text.clone(),
                    });
                }
                slot.current_session = Some(session.to_owned());
                slot.root_epoch = slot.root_epoch.wrapping_add(1);
            }
            None => {
                slot.current_session = Some(session.to_owned());
                slot.root_epoch = slot.root_epoch.wrapping_add(1);
            }
        }
    }

    /// Releases every slot but `keep` whose current session is `session`: a
    /// session is current in one slot at most (TASK-093). A released slot is
    /// free and dead; nothing else of it changes.
    fn release_elsewhere(&mut self, session: &str, keep: SlotId) {
        for (index, slot) in self.slots.iter_mut().enumerate() {
            if index != keep.0 && slot.current_session.as_deref() == Some(session) {
                slot.current_session = None;
                slot.root_epoch = slot.root_epoch.wrapping_add(1);
            }
        }
    }

    /// Find a reclaimable earlier slot for the folder's sole running session.
    /// `missing_in_grace` is only used to recognize a *possible* deferred
    /// heal on resume; a real move requires every sibling to be free.
    fn folder_heal_target(
        &self,
        session: &str,
        missing_in_grace: impl Fn(&str, &SessionEntry) -> bool,
    ) -> Option<(SlotId, SlotId)> {
        if self.groups_only() {
            return None;
        }
        let entry = self.sessions.get(session)?;
        let from = entry
            .slot
            .filter(|_| !entry.ended && entry.kind == SessionKind::TopLevel)?;
        let source = &self.slots[from.0];
        if source.ordinal == 1
            || source.current_session.as_deref() != Some(session)
            || !source.buffer.messages.is_empty()
            || source.archived
        {
            return None;
        }
        let mut target: Option<SlotId> = None;
        for (index, slot) in self.slots.iter().enumerate() {
            if index == from.0 || slot.host != source.host || slot.folder_key != source.folder_key {
                continue;
            }
            let Some((id, sibling)) = slot
                .current_session
                .as_deref()
                .and_then(|id| self.sessions.get_key_value(id))
            else {
                continue;
            };
            if !sibling.ended && !missing_in_grace(id, sibling) {
                return None;
            }
            // Reclaim a former session's topic, not a cleaned/unused slot.
            // Sharing belongs to the slot: never change the session's
            // audience (or the group's delivery mode) during a repair.
            if slot.ordinal < source.ordinal
                && !slot.archived
                && slot.views.len() == source.views.len()
                && slot.views.iter().zip(&source.views).all(|(v, old)| {
                    old.chat == v.chat
                        && old.fallback == v.fallback
                        && old.every_message == v.every_message
                })
                && target.is_none_or(|other| slot.ordinal < self.slots[other.0].ordinal)
            {
                target = Some(SlotId(index));
            }
        }
        Some((from, target?))
    }

    /// Reconcile at a restart boundary, not during active use of the topic.
    fn heal_folder_slot(&mut self, session: &str) -> bool {
        let Some((from, to)) = self.folder_heal_target(session, |_, _| false) else {
            return false;
        };
        self.occupy(to, session, true);
        self.slots[to.0].dead_since = None;
        self.release_split(from.0);
        let entry = self.sessions.get_mut(session).expect("current session");
        entry.slot = Some(to);
        entry.deferred_slot_heal = false;
        self.bind_unread(session, to, false);
        self.dirty = true;
        true
    }

    /// Heals a registry in which a top-level session is current in several
    /// slots (hub v0.1.33 and older, TASK-093: a start from a worktree took
    /// a second slot, and the session's entry points at the later one).
    /// The earliest of them keeps it, the topic the session lived in first
    /// and the user writes to, and its entry moves there; each other one is
    /// released and its topics get [`RELEASED_NOTE`] once. Returns how many
    /// were released.
    pub(crate) fn heal_split_sessions(&mut self) -> usize {
        let mut holding: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (index, slot) in self.slots.iter().enumerate() {
            if let Some(session) = &slot.current_session {
                holding.entry(session.clone()).or_default().push(index);
            }
        }
        let mut released = 0;
        for (session, slots) in holding {
            let [keep, rest @ ..] = slots.as_slice() else {
                continue;
            };
            let Some(entry) = self
                .sessions
                .get_mut(&session)
                .filter(|entry| entry.kind == SessionKind::TopLevel)
            else {
                continue;
            };
            if rest.is_empty() {
                continue;
            }
            entry.slot = Some(SlotId(*keep));
            self.bind_unread(&session, SlotId(*keep), false);
            for &index in rest {
                self.release_split(index);
                released += 1;
            }
        }
        released
    }

    /// Releases slot `index` of a healed split; each of its topics is told
    /// once, the way a session separator is posted.
    fn release_split(&mut self, index: usize) {
        let slot = &mut self.slots[index];
        slot.current_session = None;
        slot.root_epoch = slot.root_epoch.wrapping_add(1);
        if slot.archived {
            return;
        }
        for view in slot.views.iter_mut().filter(|view| view.topic_id.is_some()) {
            view.pending_separator = Some(match view.pending_separator.take() {
                Some(pending) => format!("{pending}\n{RELEASED_NOTE}"),
                None => RELEASED_NOTE.to_owned(),
            });
        }
    }

    /// Nesting from the pid the device reports as the next claude ancestor.
    /// An ancestor the registry does not know is "nested, parent unknown".
    fn nesting(&self, host: &str, parent_pid: Option<u32>) -> SessionKind {
        let Some(pid) = parent_pid else {
            return SessionKind::TopLevel;
        };
        SessionKind::Nested {
            parent: self.pids.get(&pid_key(host, pid)).cloned(),
        }
    }

    fn take_clear_slot(&mut self, host: &str, pid: u32) -> Option<SlotId> {
        let now = Instant::now();
        self.recent_clears.retain(|_, (_, expires)| *expires > now);
        let (slot, _) = self.recent_clears.remove(&pid_key(host, pid))?;
        self.slots
            .get(slot.0)
            .is_some_and(|entry| entry.host == host)
            .then_some(slot)
    }

    /// Registers a session start. Top-level sessions get a slot, nested ones
    /// only a reference to the parent's.
    pub fn session_started(
        &mut self,
        post: &HookPost,
        source: Option<&str>,
        claude_pid: Option<u32>,
        parent_pid: Option<u32>,
    ) -> SlotOrParent {
        let session = post.session_id.as_str();
        if parent_pid.is_some_and(|pid| {
            self.pids.get(&pid_key(&post.host, pid)).map(String::as_str) == Some(session)
        }) {
            // The ancestor is this very session: a stale CLAUDE_PID on the
            // device, or a nested resume of the parent's own id. It proves
            // nothing about top-level: nested with an unknown parent, and the
            // session's existing record stays as it is.
            return SlotOrParent::Parent(None);
        }
        if !post.attended
            && parent_pid.is_some()
            && self
                .sessions
                .get(session)
                .is_some_and(|entry| entry.kind == SessionKind::TopLevel)
        {
            // A nested invocation may resume an id that is also a real
            // top-level session. Route this invocation to its parent without
            // rewriting the durable identity or releasing its own slot.
            let slot = parent_pid
                .and_then(|pid| self.pids.get(&pid_key(&post.host, pid)))
                .and_then(|parent| self.sessions.get(parent))
                .and_then(|entry| entry.slot);
            return SlotOrParent::Parent(slot);
        }
        let clear = source == Some("clear");
        let clear_slot = match (source, claude_pid) {
            (Some("clear"), Some(pid)) => self.take_clear_slot(&post.host, pid),
            (_, Some(pid)) => {
                self.recent_clears.remove(&pid_key(&post.host, pid));
                None
            }
            _ => None,
        };
        if !clear
            && let Some(previous) = claude_pid
                .and_then(|pid| self.pids.get(&pid_key(&post.host, pid)))
                .filter(|previous| previous.as_str() != session)
                .cloned()
            && let Some(entry) = self.sessions.get_mut(&previous)
        {
            // A reused pid: that process is gone and its SessionEnd was lost.
            // Only `/clear` hands its slot on; this start takes the first free.
            entry.ended = true;
            entry.waiting = false;
        }
        let kind = match self.sessions.get(session) {
            // An interactive terminal may have been launched by another
            // session's shell. Its process ancestor is not its topic owner.
            _ if post.attended => SessionKind::TopLevel,
            // A missing ancestor alone might just be a broken process chain.
            Some(entry) if parent_pid.is_none() => entry.kind.clone(),
            _ => self.nesting(&post.host, parent_pid),
        };
        let mut deferred_slot_heal = false;
        let slot = match &kind {
            SessionKind::TopLevel => {
                // A new process resumed the ID without an intervening End
                // (taskkill/crash). Reap has already run for this snapshot.
                let previous_run = self.sessions.get(session).filter(|entry| {
                    !entry.ended && entry.host == post.host && entry.kind == SessionKind::TopLevel
                });
                deferred_slot_heal = if let Some(entry) = previous_run {
                    if source == Some("resume")
                        && claude_pid.is_some()
                        && entry.claude_pid != claude_pid
                    {
                        !self.heal_folder_slot(session)
                            && self.slot_heal_blocked_by_grace(post, claude_pid)
                    } else {
                        (claude_pid.is_none() || entry.claude_pid == claude_pid)
                            && entry.deferred_slot_heal
                    }
                } else {
                    false
                };
                let clear_pid = claude_pid.filter(|_| clear);
                let id = self.allocate(
                    session,
                    &post.host,
                    &post.cwd,
                    post.enrolled.as_deref(),
                    clear_pid,
                    clear_slot,
                );
                self.occupy(id, session, source == Some("resume"));
                self.release_elsewhere(session, id);
                // A session takes an archived slot back (TASK-074).
                let slot = &mut self.slots[id.0];
                slot.archived = false;
                slot.dead_since = None;
                self.settle_version();
                Some(id)
            }
            SessionKind::Nested { parent } => parent
                .as_deref()
                .and_then(|parent| self.sessions.get(parent))
                .and_then(|entry| entry.slot),
        };
        // A replayed startup or a promotion can already have a history, even
        // without a stream or an unread index for this owner.
        let new_file =
            matches!(source, Some("startup" | "clear")) && !self.sessions.contains_key(session);
        let seen = self.touch();
        let groups_only = self.groups_only();
        let hide_nested = groups_only && slot.is_some_and(|id| self.local_slot(id));
        let entry = self
            .sessions
            .entry(session.to_owned())
            .or_insert_with(|| SessionEntry {
                host: post.host.clone(),
                kind: kind.clone(),
                slot,
                transcript_path: String::new(),
                shell_runs: Vec::new(),
                codex: None,
                codex_audience: None,
                codex_recovery: None,
                codex_children: BTreeMap::new(),
                alert_reply: None,
                wait_for_public_turn: false,
                private_prefix: false,
                panel_device: None,
                local_requests: Vec::new(),
                local_turns: Vec::new(),
                claude_pid: None,
                title: None,
                ended: false,
                seen,
                agent: None,
                waiting: false,
                question_hint: false,
                block: None,
                stream: None,
                metrics: None,
                update_warned: None,
                restart_interrupted: false,
                deferred_slot_heal: false,
                restart_agents: Vec::new(),
            });
        if entry.ended || (claude_pid.is_some() && entry.claude_pid != claude_pid) {
            entry.shell_runs.clear();
            entry.alert_reply = None;
        }
        let promoted = entry.kind != kind && kind == SessionKind::TopLevel;
        if promoted {
            entry.block = None;
        }
        entry.kind = kind.clone();
        entry.slot = slot;
        if groups_only && post.enrolled.is_some() {
            entry.panel_device.clone_from(&post.enrolled);
        }
        entry.ended = false;
        entry.deferred_slot_heal = deferred_slot_heal;
        entry.waiting = false;
        entry.seen = seen;
        if !post.transcript_path.is_empty() {
            entry.transcript_path.clone_from(&post.transcript_path);
        }
        if claude_pid.is_some() {
            entry.claude_pid = claude_pid;
        }
        if kind == SessionKind::TopLevel && entry.stream.is_none() {
            // A new transcript is streamed from its first byte; any other
            // start of a session the stream never saw begins at the end.
            let fresh = !promoted && matches!(source, Some("startup" | "clear"));
            entry.stream = Some(Stream {
                offset: fresh.then_some(0),
                ..Stream::default()
            });
        }
        if let SessionKind::Nested { parent: Some(_) } = &kind
            && slot.is_some()
            && !hide_nested
        {
            // One block per nested run, however often it starts.
            match &mut entry.block {
                None => entry.block = Some(Block::running(nested_header(session))),
                Some(block) if !block.running => {
                    block.pending = Some(format!("{}\n{BLOCK_RUNNING}", block.header));
                    block.running = true;
                }
                Some(_) => {}
            }
        }
        if let Some(pid) = claude_pid {
            // A missed End left the previous run's PID mapped to this ID.
            // Its reuse must not end the run that just resumed.
            self.pids.retain(|_, owner| owner != session);
            self.pids
                .insert(pid_key(&post.host, pid), session.to_owned());
        }
        self.prune();
        match kind {
            SessionKind::TopLevel => {
                let id = slot.expect("top-level sessions get a slot");
                self.bind_unread(session, id, new_file);
                SlotOrParent::Own(id)
            }
            SessionKind::Nested { .. } => SlotOrParent::Parent(slot),
        }
    }

    /// Handles one hook event. A `SessionStart`/`SessionEnd` that brings its
    /// device's live claude pids first ends that host's sessions whose
    /// process is gone ([`Self::reap`]), so a start takes their slots.
    pub fn apply_hook(&mut self, post: &HookPost) -> Followup {
        let reaped = self.reap(post);
        let mut followup = self.apply_event(post);
        for session in &reaped {
            if !followup.ended_sessions.contains(session) {
                followup.ended_sessions.push(session.clone());
            }
        }
        followup.reaped = reaped;
        followup
    }

    fn slot_heal_blocked_by_grace(&self, post: &HookPost, own: Option<u32>) -> bool {
        let Some(live) = Self::live_pid_listing(post, own) else {
            return false;
        };
        self.folder_heal_target(&post.session_id, |id, sibling| {
            // Reap left these siblings alone despite their PIDs being absent.
            sibling.host == post.host
                && self.recent_starts.contains_key(id)
                && sibling.claude_pid.is_some_and(|pid| !live.contains(&pid))
        })
        .is_some()
    }

    fn live_pid_listing(post: &HookPost, own: Option<u32>) -> Option<&[u32]> {
        post.live_claude_pids
            .as_deref()
            .filter(|live| own.is_some_and(|pid| live.contains(&pid)))
    }

    /// Ends the sessions of `post.host`, top-level and nested, that have a
    /// `claude_pid` missing from `post.live_claude_pids`: their process died
    /// without a SessionEnd (window closed, killed, crashed). The end is the
    /// one a SessionEnd makes, without the `/clear` hand-on. Untouched: the
    /// posting session, other hosts, sessions without a pid, and starts within
    /// [`REAP_GRACE`]. A list without the posting process's own pid is not a
    /// view of this device's claudes and ends nothing.
    fn reap(&mut self, post: &HookPost) -> Vec<String> {
        let own = match &post.event {
            HookEvent::SessionStart { claude_pid, .. }
            | HookEvent::SessionEnd { claude_pid, .. } => *claude_pid,
            _ => None,
        };
        let Some(live) = Self::live_pid_listing(post, own) else {
            return Vec::new();
        };
        let live: HashSet<u32> = live.iter().copied().collect();
        let now = Instant::now();
        self.recent_starts
            .retain(|_, started| now.duration_since(*started) < REAP_GRACE);
        let dead: Vec<(String, u32)> = self
            .sessions
            .iter()
            .filter(|(id, entry)| {
                !entry.ended
                    && entry.host == post.host
                    && id.as_str() != post.session_id
                    && !self.recent_starts.contains_key(id.as_str())
            })
            .filter_map(|(id, entry)| {
                entry
                    .claude_pid
                    .filter(|pid| !live.contains(pid))
                    .map(|pid| (id.clone(), pid))
            })
            .collect();
        for (session, pid) in &dead {
            if let Some(entry) = self.sessions.get_mut(session) {
                entry.ended = true;
                entry.waiting = false;
                entry.agent = None;
            }
            let key = pid_key(&post.host, *pid);
            if self.pids.get(&key) == Some(session) {
                self.pids.remove(&key);
            }
        }
        if !dead.is_empty() {
            self.touch();
        }
        dead.into_iter().map(|(session, _)| session).collect()
    }

    /// Every start so far is past [`REAP_GRACE`].
    #[cfg(test)]
    pub(crate) fn forget_recent_starts(&mut self) {
        self.recent_starts.clear();
    }

    fn apply_event(&mut self, post: &HookPost) -> Followup {
        let session = post.session_id.as_str();
        match &post.event {
            HookEvent::SessionStart {
                source,
                claude_pid,
                parent_claude_pid,
            } => {
                let before: Vec<(String, bool)> = self
                    .sessions
                    .iter()
                    .map(|(id, entry)| (id.clone(), entry.ended))
                    .collect();
                self.session_started(post, source.as_deref(), *claude_pid, *parent_claude_pid);
                let now = Instant::now();
                self.recent_starts
                    .retain(|_, started| now.duration_since(*started) < REAP_GRACE);
                self.recent_starts.insert(session.to_owned(), now);
                let ended_sessions = before
                    .into_iter()
                    .filter_map(|(id, was_ended)| match self.sessions.get(&id) {
                        None => Some(id),
                        Some(entry) if !was_ended && entry.ended => Some(id),
                        Some(_) => None,
                    })
                    .collect();
                Followup {
                    ended_sessions,
                    ..Followup::default()
                }
            }
            HookEvent::SessionEnd { reason, claude_pid } => {
                let Some(entry) = self.sessions.get_mut(session) else {
                    return Followup::default();
                };
                if claude_pid.is_some()
                    && entry.claude_pid.is_some()
                    && *claude_pid != entry.claude_pid
                {
                    // A nested `claude -p --resume <id>` of this session ended,
                    // not the session's own run.
                    return Followup::default();
                }
                entry.ended = true;
                entry.waiting = false;
                // The run's agent goes with it: a resume starts a new claude
                // and a new agent, and the old link, still open for a moment,
                // must not take the slot's kept messages (TASK-017). After
                // `/clear` the agent follows its pid (`Slots::follow_pid`).
                entry.agent = None;
                // A nested entry's slot is its parent's: never handed on.
                let clear = entry
                    .claude_pid
                    .zip(entry.slot)
                    .filter(|_| entry.kind == SessionKind::TopLevel)
                    .map(|(pid, slot)| (pid_key(&entry.host, pid), slot));
                if let Some(pid) = entry.claude_pid {
                    let key = pid_key(&entry.host, pid);
                    if self.pids.get(&key).map(String::as_str) == Some(session) {
                        self.pids.remove(&key);
                    }
                }
                if let Some((key, slot)) = clear {
                    // Taken already: the next session's SessionStart came first.
                    let pid_free = !self.pids.contains_key(&key);
                    self.recent_clears.remove(&key);
                    if reason.as_deref() == Some("clear") && pid_free {
                        self.recent_clears
                            .insert(key, (slot, Instant::now() + CLEAR_HANDOFF_TTL));
                    }
                }
                self.touch();
                Followup {
                    ended_sessions: vec![session.to_owned()],
                    ..Followup::default()
                }
            }
            HookEvent::UserPromptSubmit { .. } | HookEvent::Stop { .. } => {
                // Only a SessionStart tells top-level from nested: a session
                // whose start was never seen gets nothing until its next one.
                let Some(entry) = self.sessions.get_mut(session) else {
                    return Followup::default();
                };
                entry.waiting = false;
                if entry.transcript_path.is_empty() && !post.transcript_path.is_empty() {
                    entry.transcript_path.clone_from(&post.transcript_path);
                    self.dirty = true;
                }
                let wants_title = entry.title.is_none()
                    && entry.kind == SessionKind::TopLevel
                    && !entry.transcript_path.is_empty();
                Followup {
                    read_title: wants_title
                        .then(|| (session.to_owned(), entry.transcript_path.clone())),
                    ..Followup::default()
                }
            }
            // A subagent is recorded only once the slots actor matched it to
            // an `Agent` call of its parent ([`Registry::confirm_subagent`]):
            // Claude Code's internal agents must leave no trace.
            HookEvent::SubagentStart { .. }
            | HookEvent::SubagentStop { .. }
            | HookEvent::SubagentHandback { .. } => Followup::default(),
            // What a session does now lives in the slots actor only.
            HookEvent::ToolStart { .. }
            | HookEvent::ToolEnd { .. }
            | HookEvent::PreCompact { .. } => Followup::default(),
            HookEvent::StatusLine {
                model,
                effort,
                context,
                five_hour,
                seven_day,
                seven_day_window,
                limits_stale,
            } => {
                let metrics = Metrics {
                    model: model.clone(),
                    effort: effort.clone(),
                    context: *context,
                    five_hour: *five_hour,
                    seven_day: *seven_day,
                    seven_day_window: *seven_day_window,
                    limits_stale: *limits_stale,
                };
                if let Some(entry) = self.sessions.get_mut(session)
                    && !entry.ended
                    && entry.kind == SessionKind::TopLevel
                    && entry.metrics.as_ref() != Some(&metrics)
                {
                    entry.metrics = Some(metrics);
                    self.dirty = true;
                }
                Followup::default()
            }
        }
    }

    /// An agent registered. `false`: the session is unknown; the caller keeps
    /// the agent waiting for its SessionStart and never adopts it (without a
    /// SessionStart a nested run cannot be told from a top-level one). The
    /// agent of a nested run is never bound: it is not a channel of any slot.
    pub fn agent_connected(&mut self, session: &str, conn: u64) -> bool {
        match self.sessions.get_mut(session) {
            Some(entry) if entry.kind == SessionKind::TopLevel => {
                entry.agent = Some(conn);
                true
            }
            _ => false,
        }
    }

    /// The running top-level session of a claude process, if the registry
    /// knows one. After `/clear` this is the new session of the same process.
    pub fn live_session_of_pid(&self, host: &str, pid: u32) -> Option<&str> {
        let session = self.pids.get(&pid_key(host, pid))?;
        self.sessions
            .get(session)
            .filter(|entry| !entry.ended && entry.kind == SessionKind::TopLevel)
            .map(|_| session.as_str())
    }

    /// A known top-level session that has not ended.
    pub fn is_live_top_level(&self, session: &str) -> bool {
        self.sessions
            .get(session)
            .is_some_and(|entry| !entry.ended && entry.kind == SessionKind::TopLevel)
    }

    pub fn agent_disconnected(&mut self, session: &str, conn: u64) {
        if let Some(entry) = self.sessions.get_mut(session)
            && entry.agent == Some(conn)
        {
            entry.agent = None;
            entry.waiting = false;
        }
    }

    pub fn set_waiting(&mut self, session: &str, waiting: bool) {
        if let Some(entry) = self.sessions.get_mut(session) {
            entry.waiting = waiting;
        }
    }

    pub fn set_title(&mut self, session: &str, title: &str) {
        let title = one_line(title);
        if let Some(entry) = self.sessions.get_mut(session)
            && !title.is_empty()
            && entry.title.as_deref() != Some(title.as_str())
        {
            entry.title = Some(title);
            self.dirty = true;
        }
    }

    /// After a restart no agent is connected and nothing is in flight.
    /// `default` is the default group (TASK-069); its record is made when
    /// missing (a new file, or `CCTG_CHAT_ID` changed: the old group stays a
    /// known one).
    fn adopt_default_group(&mut self, default: GroupChat) {
        self.default_group = default;
        if self.group(default).is_none() {
            self.groups.push(Group {
                chat: default,
                title: None,
                ready: true,
                can_delete: false,
                left: false,
            });
            self.dirty = true;
        }
    }

    pub fn after_restart(&mut self) {
        for (session, entry) in &mut self.sessions {
            entry.agent = None;
            entry.waiting = false;
            // A hand-repaired nested record can already own its topic but
            // still lack a stream. Start at EOF; never rewind a saved cursor.
            if entry.stream.is_none()
                && !entry.ended
                && entry.kind == SessionKind::TopLevel
                && entry
                    .slot
                    .and_then(|id| self.slots.get(id.0))
                    .is_some_and(|slot| slot.current_session.as_ref() == Some(session))
            {
                entry.stream = Some(Stream::default());
                self.dirty = true;
            }
        }
        for view in self.slots.iter_mut().flat_map(|slot| &mut slot.views) {
            view.busy = false;
            view.failed = None;
        }
        for block in self.blocks_mut() {
            block.busy = false;
            block.failed = false;
            block.attempts = 0;
        }
    }

    fn blocks_mut(&mut self) -> impl Iterator<Item = &mut Block> {
        let agents = self.subagents.values_mut().map(|entry| &mut entry.block);
        let nested = self
            .sessions
            .values_mut()
            .filter_map(|entry| entry.block.as_mut());
        agents.chain(nested)
    }

    pub fn block(&self, key: &BlockKey) -> Option<&Block> {
        match key {
            BlockKey::Agent(id) => self.subagents.get(id).map(|entry| &entry.block),
            BlockKey::Nested(session) => self.sessions.get(session)?.block.as_ref(),
        }
    }

    fn block_mut(&mut self, key: &BlockKey) -> Option<&mut Block> {
        match key {
            BlockKey::Agent(id) => self.subagents.get_mut(id).map(|entry| &mut entry.block),
            BlockKey::Nested(session) => self.sessions.get_mut(session)?.block.as_mut(),
        }
    }

    pub fn block_slot(&self, key: &BlockKey) -> Option<SlotId> {
        match key {
            BlockKey::Agent(id) => self.subagents.get(id)?.slot,
            BlockKey::Nested(session) => self.sessions.get(session)?.slot,
        }
    }

    pub(super) fn local_slot(&self, slot: SlotId) -> bool {
        self.groups_only()
            && (self.place(slot).is_none()
                || self
                    .slot(slot)
                    .and_then(|s| s.current_session.as_ref())
                    .and_then(|id| self.sessions.get(id))
                    .is_none_or(|s| s.wait_for_public_turn))
    }

    /// Invalidate private blocks as well as late body reads for those blocks.
    pub(super) fn detach_blocks(&mut self, slot: SlotId) {
        for agent in self.subagents.values_mut().filter(|a| a.slot == Some(slot)) {
            agent.slot = None;
            agent.block.pending = None;
            agent.block.running = false;
        }
        for entry in self
            .sessions
            .values_mut()
            .filter(|s| s.slot == Some(slot) && matches!(s.kind, SessionKind::Nested { .. }))
        {
            entry.block = None;
        }
        self.dirty = true;
    }

    /// Records a subagent matched to an `Agent` call of `parent`, with a
    /// running block. `false`: it has a block already (a repeated hook, a
    /// restart), or the parent is not a top-level session with a slot.
    pub fn confirm_subagent(&mut self, agent_id: &str, parent: &str, header: String) -> bool {
        if self.subagents.contains_key(agent_id)
            || self.groups_only()
                && self
                    .sessions
                    .get(parent)
                    .and_then(|e| e.slot)
                    .is_none_or(|slot| self.local_slot(slot))
        {
            return false;
        }
        let Some(slot) = self
            .sessions
            .get(parent)
            .filter(|entry| entry.kind == SessionKind::TopLevel)
            .and_then(|entry| entry.slot)
        else {
            return false;
        };
        if self.subagents.len() >= MAX_SUBAGENTS {
            // The oldest block with nothing left to show goes; when every
            // block still works or waits for Telegram, the new one is refused.
            let settled = self
                .subagents
                .iter()
                .filter(|(_, entry)| {
                    !entry.block.running && entry.block.pending.is_none() && !entry.block.busy
                })
                .min_by_key(|(_, entry)| entry.seen)
                .map(|(id, _)| id.clone());
            let Some(oldest) = settled else {
                return false;
            };
            self.subagents.remove(&oldest);
        }
        let seen = self.touch();
        self.subagents.insert(
            agent_id.to_owned(),
            SubagentEntry {
                parent_session: parent.to_owned(),
                slot: Some(slot),
                block: Block::running(header),
                seen,
            },
        );
        true
    }

    /// Keeps a nested run's last answer for its end. `false`: not a nested
    /// run with a block.
    pub fn set_nested_answer(&mut self, session: &str, answer: &str) -> bool {
        let Some(block) = self
            .sessions
            .get_mut(session)
            .filter(|entry| matches!(entry.kind, SessionKind::Nested { .. }))
            .and_then(|entry| entry.block.as_mut())
        else {
            return false;
        };
        block.answer = Some(answer.to_owned());
        self.dirty = true;
        true
    }

    /// Takes the answer kept by [`Registry::set_nested_answer`].
    pub fn take_nested_answer(&mut self, session: &str) -> Option<String> {
        let answer = self
            .sessions
            .get_mut(session)?
            .block
            .as_mut()?
            .answer
            .take();
        if answer.is_some() {
            self.dirty = true;
        }
        answer
    }

    /// The block shall show `text`; `running` says whether it still works.
    pub fn show_block(&mut self, key: &BlockKey, text: String, running: bool) {
        if let Some(block) = self.block_mut(key) {
            block.pending = Some(text);
            block.running = running;
            block.failed = false;
            block.attempts = 0;
            self.dirty = true;
        }
    }

    /// Running blocks that belong to `ended` sessions end as [`BLOCK_LOST`]:
    /// the subagents of those sessions, the nested runs themselves and the
    /// nested runs whose parent is among them. A later result still wins.
    pub fn lose_blocks(&mut self, ended: &[String]) {
        if ended.is_empty() {
            return;
        }
        let ended: HashSet<&str> = ended.iter().map(String::as_str).collect();
        let mut lost = Vec::new();
        for (id, entry) in &self.subagents {
            if entry.block.running && ended.contains(entry.parent_session.as_str()) {
                lost.push(BlockKey::Agent(id.clone()));
            }
        }
        for (id, entry) in &self.sessions {
            let parent_ended = matches!(&entry.kind, SessionKind::Nested { parent: Some(parent) }
                if ended.contains(parent.as_str()));
            if entry.block.as_ref().is_some_and(|block| block.running)
                && (ended.contains(id.as_str()) || parent_ended)
            {
                lost.push(BlockKey::Nested(id.clone()));
            }
        }
        for key in lost {
            if let Some(header) = self.block(&key).map(|block| block.header.clone()) {
                self.show_block(&key, format!("{header}\n{BLOCK_LOST}"), false);
            }
            if let BlockKey::Nested(session) = &key {
                self.take_nested_answer(session);
            }
        }
    }

    /// At most `limit` block sends and edits that are due; the rest wait in
    /// the registry. A first send needs the slot's topic; a block whose first
    /// send may have reached Telegram (`sending` without an answer, e.g. cut
    /// off by a restart) is never sent again: its text is dropped.
    pub fn block_work(&mut self, limit: usize) -> Vec<BlockJob> {
        let keys: Vec<BlockKey> = self
            .subagents
            .iter()
            .filter(|(_, entry)| entry.block.pending.is_some())
            .map(|(id, _)| BlockKey::Agent(id.clone()))
            .chain(
                self.sessions
                    .iter()
                    .filter(|(_, entry)| {
                        entry
                            .block
                            .as_ref()
                            .is_some_and(|block| block.pending.is_some())
                    })
                    .map(|(id, _)| BlockKey::Nested(id.clone())),
            )
            .collect();
        let mut jobs = Vec::new();
        for key in keys {
            if jobs.len() >= limit {
                break;
            }
            let slot = self.block_slot(&key);
            if self.groups_only()
                && (slot.is_none_or(|id| self.local_slot(id))
                    || self
                        .block(&key)
                        .and_then(|b| b.place)
                        .is_some_and(|p| self.slot_by_topic(p) != slot))
            {
                continue;
            }
            let topic = slot.and_then(|slot| self.place(slot));
            let Some(block) = self.block_mut(&key) else {
                continue;
            };
            if block.busy || block.failed {
                continue;
            }
            let Some(text) = block.pending.clone() else {
                continue;
            };
            match block.message() {
                Some(message) => {
                    block.busy = true;
                    jobs.push(BlockJob::Edit { key, message, text });
                }
                None if block.sending => {
                    block.pending = None;
                    block.running = false;
                    self.dirty = true;
                }
                None => {
                    let Some(place) = topic else {
                        continue;
                    };
                    block.busy = true;
                    block.sending = true;
                    block.place = Some(place);
                    self.dirty = true;
                    jobs.push(BlockJob::Send { key, place, text });
                }
            }
        }
        jobs
    }

    /// Telegram shows `text`; `message_id` is set for a first send. The
    /// first time a block shows its final text, the reply that announces it.
    pub fn block_done(
        &mut self,
        key: &BlockKey,
        text: &str,
        message_id: Option<i64>,
    ) -> Option<BlockNotice> {
        let block = self.block_mut(key)?;
        block.busy = false;
        block.sending = false;
        block.attempts = 0;
        if message_id.is_some() {
            block.message_id = message_id;
        }
        if block.pending.as_deref() == Some(text) {
            block.pending = None;
        }
        self.dirty = true;
        let block = self.block(key)?;
        if block.notified || block.running || block.pending.is_some() {
            return None;
        }
        let (place, reply_to) = (block.place?, block.message_id?);
        let lost = text
            == format!(
                "{}
{BLOCK_LOST}",
                block.header
            );
        let label = block_label(key, &block.header);
        self.block_mut(key)?.notified = true;
        Some(BlockNotice {
            place,
            reply_to,
            text: if lost {
                format!("✗ {label} {BLOCK_LOST}")
            } else {
                format!("✓ {label} закончил")
            },
        })
    }

    /// A send or edit failed: tried again on the retry tick, given up after
    /// [`MAX_BLOCK_ATTEMPTS`]. `true` when it was given up now.
    pub fn block_failed(&mut self, key: &BlockKey) -> bool {
        let Some(block) = self.block_mut(key) else {
            return false;
        };
        block.busy = false;
        block.sending = false;
        block.attempts += 1;
        let given_up = block.attempts >= MAX_BLOCK_ATTEMPTS;
        if given_up {
            block.pending = None;
            block.attempts = 0;
        } else {
            block.failed = true;
        }
        self.dirty = true;
        given_up
    }

    /// A first send got no clear answer: Telegram may show it, so it is
    /// never sent again (at most once); the block keeps no text to show.
    pub fn block_send_unclear(&mut self, key: &BlockKey) {
        if let Some(block) = self.block_mut(key) {
            block.busy = false;
            block.pending = None;
            block.running = false;
            self.dirty = true;
        }
    }

    /// The agent id of the subagent block `message_id` in topic `place`, when
    /// that subagent belongs to `session`.
    pub fn subagent_of_message(
        &self,
        place: Place,
        message_id: i64,
        session: &str,
    ) -> Option<&str> {
        self.subagents
            .iter()
            .find(|(_, entry)| {
                entry.parent_session == session
                    && entry.block.message_id == Some(message_id)
                    && entry.block.place == Some(place)
            })
            .map(|(id, _)| id.as_str())
    }

    /// Forgets the oldest ended sessions that no slot shows, beyond
    /// [`MAX_SESSIONS`], with their subagents.
    fn prune(&mut self) {
        if self.sessions.len() <= MAX_SESSIONS {
            return;
        }
        let current: HashSet<&str> = self
            .slots
            .iter()
            .filter_map(|slot| slot.current_session.as_deref())
            .collect();
        let mut candidates: Vec<(u64, String)> = self
            .sessions
            .iter()
            .filter(|(id, entry)| entry.ended && !current.contains(id.as_str()))
            .map(|(id, entry)| (entry.seen, id.clone()))
            .collect();
        candidates.sort();
        let excess = self.sessions.len() - MAX_SESSIONS;
        let gone: HashSet<String> = candidates
            .into_iter()
            .take(excess)
            .map(|(_, id)| id)
            .collect();
        self.sessions.retain(|id, _| !gone.contains(id));
        for reader in &mut self.readers {
            reader.prune(&gone);
        }
        self.subagents
            .retain(|_, agent| !gone.contains(&agent.parent_session));
        self.pids.retain(|_, session| !gone.contains(session));
        self.dirty = true;
    }

    /// Marks when each slot was first seen dead, `now` in Unix seconds
    /// (TASK-074); a slot that lives again loses its mark.
    pub fn note_dead(&mut self, now: u64) {
        for index in 0..self.slots.len() {
            let dead = self.state(SlotId(index)) == SlotState::Dead;
            let slot = &mut self.slots[index];
            match (dead, slot.dead_since) {
                (true, None) => slot.dead_since = Some(now),
                (false, Some(_)) => slot.dead_since = None,
                _ => continue,
            }
            self.dirty = true;
        }
    }

    /// Slots whose topics a cleanup may take (TASK-074): not archived, dead
    /// since `cutoff` (Unix seconds) or earlier, no kept messages, at least
    /// one topic and no topic call in flight.
    pub fn cleanup_candidates(&self, cutoff: u64) -> Vec<SlotId> {
        (0..self.slots.len())
            .map(SlotId)
            .filter(|&id| {
                let slot = &self.slots[id.0];
                !slot.archived
                    && self.state(id) == SlotState::Dead
                    && slot.dead_since.is_some_and(|at| at <= cutoff)
                    && slot.buffer.messages.is_empty()
                    && slot.views.iter().any(|view| view.topic_id.is_some())
                    && !slot.views.iter().any(|view| view.busy)
            })
            .collect()
    }

    /// Archives slot `id` (TASK-074): it keeps no topic and gets the shape
    /// of a new slot (one view of the default group, no topic, empty
    /// buffer), and [`Self::topic_work`] skips it until a session takes it.
    /// Its topics in chats of `deletable` wait in [`Self::cleanup`] with
    /// their views; the others stay as they are. The file is
    /// [`ARCHIVE_VERSION`] while it has either. Returns every topic the
    /// slot had.
    pub fn archive_slot(&mut self, id: SlotId, deletable: &HashSet<Chat>) -> Vec<Place> {
        let default = self.default_chat();
        let Some(slot) = self.slots.get_mut(id.0) else {
            return Vec::new();
        };
        let old = std::mem::replace(&mut slot.views, vec![View::new(default)]);
        let places: Vec<Place> = old.iter().filter_map(View::place).collect();
        slot.buffer = Buffer::default();
        slot.archived = true;
        slot.root_epoch = slot.root_epoch.wrapping_add(1);
        // Its blocks show in topics that go: nothing is sent or edited there.
        for block in self.blocks_mut() {
            if block.place.is_some_and(|place| places.contains(&place)) {
                block.pending = None;
                block.running = false;
            }
        }
        for view in old {
            let Some(place) = view.place() else {
                continue;
            };
            if deletable.contains(&place.chat) && !self.cleanup.iter().any(|t| t.place == place) {
                self.cleanup.push(CleanupTopic {
                    place,
                    slot: id,
                    view,
                });
            }
        }
        self.dirty = true;
        self.settle_version();
        places
    }

    /// Private topic `place`, waiting for its cleanup, is its slot's again
    /// (TASK-074 review: a message was written there), only while that slot
    /// is still archived: it becomes the slot's one view and the slot is no
    /// longer archived. Other queued topics of the slot stay queued; a group
    /// topic never comes back (the cleanup ended the share). `None`: not
    /// queued, a group topic, or its slot was taken by a session since.
    pub fn revive_topic(&mut self, place: Place) -> Option<SlotId> {
        if !place.chat.is_private() {
            return None;
        }
        let at = self.cleanup.iter().position(|t| t.place == place)?;
        let id = self.cleanup[at].slot;
        if !self.slots.get(id.0)?.archived {
            return None;
        }
        let mut view = self.cleanup.remove(at).view;
        view.busy = false;
        view.failed = None;
        let slot = &mut self.slots[id.0];
        slot.views = vec![view];
        slot.archived = false;
        if let Some(session) = slot.current_session.clone() {
            self.bind_unread(&session, id, false);
        }
        self.dirty = true;
        self.settle_version();
        Some(id)
    }

    /// The version the file is written as (TASK-074 review): 4 while a slot
    /// is archived or a topic waits for its cleanup (a hub up to v0.1.27
    /// would make topics for them), else 3.
    pub fn settle_version(&mut self) {
        let wanted = if self.cleanup.is_empty() && !self.slots.iter().any(|slot| slot.archived) {
            VERSION
        } else {
            ARCHIVE_VERSION
        };
        if self.version != wanted {
            self.version = wanted;
            self.dirty = true;
        }
    }

    #[cfg(test)]
    pub fn topic_work(&mut self, icons: &Icons, edits: bool) -> Vec<TopicJob> {
        self.topic_work_except(icons, edits, &HashSet::new())
    }

    /// Topic calls needed to make Telegram match the registry. Marks the
    /// slots busy. `edits`: false during the start-up grace, when agents are
    /// still reconnecting and icons would flicker. `draining`: places whose
    /// topic still gets messages of a session that left them; their
    /// separator (and what comes after it) waits.
    pub fn topic_work_except(
        &mut self,
        icons: &Icons,
        edits: bool,
        draining: &HashSet<Place>,
    ) -> Vec<TopicJob> {
        let mut jobs = Vec::new();
        for index in 0..self.slots.len() {
            // No topic until a session takes it (TASK-074).
            if self.slots[index].archived {
                continue;
            }
            let id = SlotId(index);
            let name = self.publication_title(id);
            let icon = icons.for_state(self.state(id)).map(str::to_owned);
            let wanted = (name.clone(), icon.clone());
            // A closed private chat waits (TASK-063).
            let usable: Vec<bool> = self.slots[index]
                .views
                .iter()
                .map(|view| self.usable_view(view))
                .collect();
            let unoccupied = self.slots[index].current_session.is_none()
                && self.slots[index].buffer.messages.is_empty();
            for (view, usable) in self.slots[index].views.iter_mut().zip(usable) {
                if !usable || view.busy || view.failed.as_ref() == Some(&wanted) {
                    continue;
                }
                let chat = view.chat;
                let (name, icon) = wanted.clone();
                let Some(thread_id) = view.topic_id else {
                    // A deleted spare stays absent until it has a session again.
                    if unoccupied {
                        continue;
                    }
                    view.busy = true;
                    jobs.push(TopicJob::Create {
                        slot: id,
                        chat,
                        name,
                        icon,
                    });
                    continue;
                };
                // One call per view at a time; the separator stays pending
                // until Telegram took it.
                if let Some(text) = view.pending_separator.clone() {
                    if draining.contains(&Place::topic(chat, thread_id)) {
                        continue;
                    }
                    view.busy = true;
                    jobs.push(TopicJob::Separator {
                        slot: id,
                        chat,
                        thread_id,
                        text,
                    });
                    continue;
                }
                if !edits {
                    continue;
                }
                let new_name =
                    (view.applied_title.as_deref() != Some(name.as_str())).then_some(name);
                let new_icon =
                    icon.filter(|icon| view.applied_icon.as_deref() != Some(icon.as_str()));
                if new_name.is_some() || new_icon.is_some() {
                    view.busy = true;
                    jobs.push(TopicJob::Edit {
                        slot: id,
                        chat,
                        thread_id,
                        name: new_name,
                        icon: new_icon,
                    });
                }
            }
        }
        jobs
    }

    pub fn topic_created(
        &mut self,
        id: SlotId,
        chat: Chat,
        thread_id: i64,
        name: &str,
        icon: Option<&str>,
    ) {
        let Some(view) = self.slots[id.0].view_mut(chat) else {
            return;
        };
        view.busy = false;
        view.failed = None;
        view.topic_id = Some(thread_id);
        view.applied_title = Some(name.to_owned());
        view.applied_icon = icon.map(str::to_owned);
        // A new topic starts with its first session, and a topic made by
        // a share with its line (TASK-064).
        view.pending_separator = view.opening.take();
        self.dirty = true;
    }

    /// The separator of the view of `chat` whose topic was just made
    /// (TASK-064: the share line), handed out at once so it is the first
    /// message there. Marks the view busy.
    pub fn separator_job(&mut self, id: SlotId, chat: Chat) -> Option<TopicJob> {
        let usable = self.usable(chat);
        let view = self.slots.get_mut(id.0)?.view_mut(chat)?;
        if !usable || view.busy || view.failed.is_some() {
            return None;
        }
        let (thread_id, text) = (view.topic_id?, view.pending_separator.clone()?);
        view.busy = true;
        Some(TopicJob::Separator {
            slot: id,
            chat,
            thread_id,
            text,
        })
    }

    /// Records a successful (or not-modified) edit of `thread_id`. A result
    /// for a topic the slot no longer has is stale and changes nothing.
    pub fn topic_edited(
        &mut self,
        id: SlotId,
        chat: Chat,
        thread_id: i64,
        name: Option<&str>,
        icon: Option<&str>,
    ) {
        let Some(view) = self.slots[id.0]
            .view_mut(chat)
            .filter(|view| view.topic_id == Some(thread_id))
        else {
            return;
        };
        view.busy = false;
        view.failed = None;
        if let Some(name) = name {
            view.applied_title = Some(name.to_owned());
        }
        if let Some(icon) = icon {
            view.applied_icon = Some(icon.to_owned());
        }
        self.dirty = true;
    }

    /// The separator `text` reached `thread_id`; what was joined to it
    /// meanwhile stays pending ([`unsent`]). A stale result changes nothing.
    pub fn topic_separated(&mut self, id: SlotId, chat: Chat, thread_id: i64, text: &str) {
        let Some(view) = self.slots[id.0]
            .view_mut(chat)
            .filter(|view| view.topic_id == Some(thread_id))
        else {
            return;
        };
        view.busy = false;
        view.failed = None;
        if let Some(pending) = view.pending_separator.take() {
            let rest = unsent(&pending, text);
            if rest.as_deref() != Some(pending.as_str()) {
                self.dirty = true;
            }
            view.pending_separator = rest;
        }
    }

    /// A create, edit or separator of topic `thread` (`None`: a create)
    /// failed for another reason than a gone topic: the slot's work is not
    /// tried again until its name or icon changes or
    /// [`Registry::retry_failed`] runs. A result for a topic the view no
    /// longer has (TASK-064: a view unshared and shared again) is stale and
    /// changes nothing.
    pub fn topic_failed(&mut self, id: SlotId, chat: Chat, thread: Option<i64>, icons: &Icons) {
        let wanted = (
            self.publication_title(id),
            icons.for_state(self.state(id)).map(str::to_owned),
        );
        if let Some(view) = self.slots[id.0]
            .view_mut(chat)
            .filter(|view| view.topic_id == thread)
        {
            view.busy = false;
            view.failed = Some(wanted);
        }
    }

    /// Telegram says `thread_id` is gone. Only the slot still bound to that
    /// topic forgets it, once; the next [`Registry::topic_work`] creates
    /// exactly one replacement. A late report of an old topic changes
    /// nothing, not even `busy`: the replacement may be in flight.
    pub fn topic_invalid(&mut self, id: SlotId, chat: Chat, thread_id: i64) {
        if let Some(view) = self.slots[id.0]
            .view_mut(chat)
            .filter(|view| view.topic_id == Some(thread_id))
        {
            // Its status message went with the topic, and so did the
            // messages its backlog kept (the new topic gets the mention
            // hint again); the owner's mode choice stays (TASK-077).
            *view = View {
                fallback: view.fallback,
                opening: view.opening.take(),
                every_message: view.every_message,
                ..View::new(chat)
            };
            self.dirty = true;
        }
    }

    pub fn retry_failed(&mut self) {
        for view in self.slots.iter_mut().flat_map(|slot| &mut slot.views) {
            view.failed = None;
        }
        for block in self.blocks_mut() {
            block.failed = false;
        }
    }
}

/// Turns a version 1 `registry.json` into version 2, as JSON: a slot's
/// topic, name, icon, separator and status message move into its group
/// view, and the stored ids of messages (stream receipts, block messages,
/// kept messages, Resume messages) get their chat, the group, the only one
/// a version 1 hub knew. `None`: not the shape of a version 1 file.
fn migrate_v1(registry: &mut serde_json::Value) -> Option<()> {
    use serde_json::{Map, Value, json};
    let group = || json!("group");
    let key = |id: Value| json!({ "chat": "group", "id": id });
    let block = |block: &mut Map<String, Value>| {
        if let Some(thread) = block.remove("thread_id").filter(|thread| !thread.is_null()) {
            block.insert("place".into(), json!({ "chat": "group", "thread": thread }));
        }
    };
    let root = registry.as_object_mut()?;
    for slot in root
        .get_mut("slots")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        let slot = slot.as_object_mut()?;
        let mut view = Map::from_iter([("chat".to_owned(), group())]);
        for field in [
            "topic_id",
            "applied_title",
            "applied_icon",
            "pending_separator",
            "status",
        ] {
            if let Some(value) = slot.remove(field) {
                view.insert(field.to_owned(), value);
            }
        }
        slot.insert("views".into(), json!([view]));
        let Some(buffer) = slot.get_mut("buffer") else {
            continue;
        };
        let buffer = buffer.as_object_mut()?;
        for parked in buffer
            .get_mut("messages")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            parked.as_object_mut()?.insert("chat".into(), group());
        }
        if let Some(resume) = buffer.get_mut("resume").and_then(Value::as_object_mut)
            && let Some(id) = resume.remove("message_id").filter(|id| !id.is_null())
        {
            resume.insert("message".into(), key(id));
        }
    }
    for entry in root
        .get_mut("sessions")
        .and_then(Value::as_object_mut)
        .into_iter()
        .flat_map(|sessions| sessions.values_mut())
    {
        let entry = entry.as_object_mut()?;
        if let Some(found) = entry.get_mut("block").and_then(Value::as_object_mut) {
            block(found);
        }
        let Some(stream) = entry.get_mut("stream").and_then(Value::as_object_mut) else {
            continue;
        };
        if let Some(receipts) = stream.get_mut("receipts").and_then(Value::as_array_mut) {
            for receipt in receipts.iter_mut() {
                *receipt = key(receipt.take());
            }
        }
        if let Some(parts) = stream.get_mut("parts").and_then(Value::as_array_mut) {
            for part in parts.iter_mut() {
                let [receipt, others] = part.as_array_mut()?.as_mut_slice() else {
                    return None;
                };
                *receipt = key(receipt.take());
                for other in others.as_array_mut()? {
                    *other = key(other.take());
                }
            }
        }
    }
    for agent in root
        .get_mut("subagents")
        .and_then(Value::as_object_mut)
        .into_iter()
        .flat_map(|agents| agents.values_mut())
    {
        if let Some(found) = agent
            .as_object_mut()?
            .get_mut("block")
            .and_then(Value::as_object_mut)
        {
            block(found);
        }
    }
    root.insert("version".into(), json!(2));
    Some(())
}

/// Turns a version 2 `registry.json` into version 3, as JSON (TASK-069):
/// every stored chat `"group"` becomes the default group `{"group": <id>}`,
/// the only group a version 2 hub knew. Nothing else is touched (a
/// person's `chat` is a number, their `settings.group` no chat).
fn migrate_v2(registry: &mut serde_json::Value, default: GroupChat) {
    use serde_json::{Value, json};
    fn walk(value: &mut Value, group: &Value) {
        match value {
            Value::Object(map) => {
                for (key, value) in map.iter_mut() {
                    if key == "chat" && value.as_str() == Some("group") {
                        *value = group.clone();
                    } else {
                        walk(value, group);
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| walk(item, group)),
            _ => {}
        }
    }
    walk(registry, &json!({ "group": default.expose() }));
    if let Some(root) = registry.as_object_mut() {
        root.insert("version".into(), json!(3));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotOrParent {
    Own(SlotId),
    /// Nested run: the parent's slot, if the parent is known.
    Parent(Option<SlotId>),
}

#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("cannot read {FILE_NAME} ({0:?})")]
    Read(io::ErrorKind),
    /// No serde text: it would quote registry contents (private paths).
    #[error("{FILE_NAME} is not a valid registry; fix or move it away")]
    Invalid,
    #[error("{FILE_NAME} has version {0}, this hub reads versions up to {ARCHIVE_VERSION}")]
    Version(u32),
    /// The version 1 file could not be kept for a rollback; nothing is
    /// migrated then.
    #[error("cannot keep the version 1 {FILE_NAME} as {V1_COPY_NAME} ({0:?})")]
    KeepV1(io::ErrorKind),
    /// The version 2 file could not be kept for a rollback (TASK-069).
    #[error("cannot keep the version 2 {FILE_NAME} as {V2_COPY_NAME} ({0:?})")]
    KeepV2(io::ErrorKind),
}

/// `registry.json` in the hub state directory.
#[derive(Debug, Clone)]
pub struct RegistryStore {
    dir: PathBuf,
}

impl RegistryStore {
    pub fn open(dir: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        Ok(Self {
            dir: dir.to_owned(),
        })
    }

    /// An empty registry when there is no file. A file that does not parse
    /// is an error: starting empty would create a second topic per folder.
    /// A version 1 file (v0.1.12 and older) is migrated ([`migrate_v1`],
    /// then [`migrate_v2`]) and a version 2 file (v0.1.22 and older,
    /// TASK-069) with [`migrate_v2`] into `default`, the group of
    /// `CCTG_CHAT_ID`, and marked dirty, so the actor writes it as version 3
    /// at once; before that its bytes are kept as `registry.v1.json` or
    /// `registry.v2.json`, which a rollback to an older hub puts back
    /// (docs/remote-hub.md). `default` is the registry's default group; its
    /// record is made when missing.
    pub fn load(&self, default: GroupChat) -> Result<Registry, LoadError> {
        self.load_for_bot(default, None)
    }

    pub(super) fn load_for_bot(
        &self,
        default: GroupChat,
        control_bot: Option<u64>,
    ) -> Result<Registry, LoadError> {
        let bytes = match std::fs::read(self.dir.join(FILE_NAME)) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let mut registry = Registry::default();
                registry.set_control_bot(control_bot);
                registry.adopt_default_group(default);
                return Ok(registry);
            }
            Err(error) => return Err(LoadError::Read(error.kind())),
        };
        let mut value: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|_| LoadError::Invalid)?;
        let version = value
            .get("version")
            .and_then(serde_json::Value::as_u64)
            .ok_or(LoadError::Invalid)?;
        let migrated = match version {
            1 => {
                migrate_v1(&mut value).ok_or(LoadError::Invalid)?;
                migrate_v2(&mut value, default);
                Some(1)
            }
            2 => {
                migrate_v2(&mut value, default);
                Some(2)
            }
            3 => None,
            archive if archive == u64::from(ARCHIVE_VERSION) => None,
            other => return Err(LoadError::Version(u32::try_from(other).unwrap_or(u32::MAX))),
        };
        let mut registry: Registry =
            serde_json::from_value(value).map_err(|_| LoadError::Invalid)?;
        let slots = registry.slots.len();
        let bad_slot = |slot: Option<SlotId>| slot.is_some_and(|id| id.0 >= slots);
        let mut topics = HashSet::new();
        let mut identities = BTreeSet::new();
        let duplicate_slot = registry.slots.iter().any(|slot| {
            let mut chats = HashSet::new();
            !identities.insert((&slot.host, &slot.folder_key, slot.ordinal))
                || slot.views.is_empty()
                || slot.views.iter().any(|view| {
                    !chats.insert(view.chat)
                        || view.place().is_some_and(|place| !topics.insert(place))
                })
        });
        let mut groups = HashSet::new();
        let duplicate_group = !registry
            .groups
            .iter()
            .all(|group| groups.insert(group.chat));
        if registry.sessions.values().any(|entry| bad_slot(entry.slot))
            || registry
                .subagents
                .values()
                .any(|agent| bad_slot(agent.slot))
            || registry
                .cleanup
                .iter()
                .any(|topic| bad_slot(Some(topic.slot)))
            || duplicate_slot
            || duplicate_group
            || !registry.valid_readers()
        {
            return Err(LoadError::Invalid);
        }
        // Records written before subagents were matched to `Agent` calls have
        // no block header; they may be Claude Code's internal agents.
        registry
            .subagents
            .retain(|_, agent| !agent.block.header.is_empty());
        match migrated {
            Some(1) => self
                .replace(V1_COPY_TEMP_NAME, V1_COPY_NAME, &bytes)
                .map_err(|error| LoadError::KeepV1(error.kind()))?,
            Some(_) => self
                .replace(V2_COPY_TEMP_NAME, V2_COPY_NAME, &bytes)
                .map_err(|error| LoadError::KeepV2(error.kind()))?,
            None => {}
        }
        registry.set_control_bot(control_bot);
        let released = registry.heal_split_sessions();
        if released > 0 {
            tracing::info!(
                released,
                "slots of a session current in several slots released"
            );
        }
        registry.dirty |= released > 0;
        // Older hubs left the previous PID mapped to a session that resumed
        // without End. Repair such a run just as on its resume hook. An
        // ended #1 beside a live #2 alone is NOT proof: they may have run
        // concurrently and #2 still owns its perfectly healthy topic.
        let mut interrupted = BTreeSet::new();
        registry.pids.retain(|key, session| {
            if let Some(pid) = registry
                .sessions
                .get(session)
                .and_then(|entry| entry.claude_pid)
                && !key.ends_with(&format!("/{pid}"))
            {
                interrupted.insert(session.clone());
                return false;
            }
            true
        });
        registry.dirty |= !interrupted.is_empty();
        // A fast resume can precede the snapshot that finally reaps its
        // sibling. Keep retrying at startup without ending anything here;
        // there are no in-flight topic writes to the released slot yet.
        interrupted.extend(
            registry
                .sessions
                .iter()
                .filter(|(_, entry)| entry.deferred_slot_heal && !entry.ended)
                .map(|(session, _)| session.clone()),
        );
        for session in interrupted {
            registry.heal_folder_slot(&session);
        }
        registry.after_restart();
        registry.dirty |= migrated.is_some();
        registry.adopt_default_group(default);
        Ok(registry)
    }

    pub fn encode(registry: &Registry) -> Vec<u8> {
        serde_json::to_vec_pretty(registry)
            .expect("the registry has string keys and always serializes")
    }

    /// Temp file, fsync, rename: an interrupted save leaves the previous file.
    pub fn save(&self, bytes: &[u8]) -> io::Result<()> {
        self.replace(TEMP_NAME, FILE_NAME, bytes)
    }

    /// Writes `bytes` to `temp`, fsyncs it and renames it over `name`.
    fn replace(&self, temp: &str, name: &str, bytes: &[u8]) -> io::Result<()> {
        let temp = self.dir.join(temp);
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, self.dir.join(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::testdir::TempDir;

    const A: &str = "aaaaaaaa-0000-4000-8000-000000000001";
    const B: &str = "bbbbbbbb-0000-4000-8000-000000000002";
    const C: &str = "cccccccc-0000-4000-8000-000000000003";
    const N: &str = "dddddddd-0000-4000-8000-000000000004";
    const CWD: &str = r"C:\Work\Project";

    fn post(session: &str, cwd: &str, event: HookEvent) -> HookPost {
        HookPost::new(
            "box".into(),
            session.into(),
            cwd.into(),
            format!("/t/{session}.jsonl"),
            event,
        )
    }

    fn start(session: &str, cwd: &str, pid: Option<u32>, parent: Option<u32>) -> HookPost {
        start_from(session, cwd, pid, parent, "startup")
    }

    fn start_from(
        session: &str,
        cwd: &str,
        pid: Option<u32>,
        parent: Option<u32>,
        source: &str,
    ) -> HookPost {
        post(
            session,
            cwd,
            HookEvent::SessionStart {
                source: Some(source.into()),
                claude_pid: pid,
                parent_claude_pid: parent,
            },
        )
    }

    fn end(session: &str) -> HookPost {
        end_by(session, None)
    }

    fn end_by(session: &str, pid: Option<u32>) -> HookPost {
        post(
            session,
            CWD,
            HookEvent::SessionEnd {
                reason: None,
                claude_pid: pid,
            },
        )
    }

    fn clear_end(session: &str) -> HookPost {
        post(
            session,
            CWD,
            HookEvent::SessionEnd {
                reason: Some("clear".into()),
                claude_pid: None,
            },
        )
    }

    /// `post` as sent with the device's live claude pids.
    fn listing(mut post: HookPost, live: &[u32]) -> HookPost {
        post.live_claude_pids = Some(live.to_vec());
        post
    }

    fn slot_of(registry: &Registry, session: &str) -> Option<SlotId> {
        registry.sessions[session].slot
    }

    /// Runs `topic_work` and answers every job as Telegram would, numbering
    /// new topics from 100. Returns the jobs.
    fn settle(registry: &mut Registry, next_topic: &mut i64) -> Vec<TopicJob> {
        let jobs = registry.topic_work(&Icons::default(), true);
        for job in &jobs {
            match job {
                TopicJob::Create {
                    slot, name, icon, ..
                } => {
                    registry.topic_created(*slot, Chat::GROUP, *next_topic, name, icon.as_deref());
                    *next_topic += 1;
                }
                TopicJob::Edit {
                    slot,
                    thread_id,
                    name,
                    icon,
                    ..
                } => registry.topic_edited(
                    *slot,
                    Chat::GROUP,
                    *thread_id,
                    name.as_deref(),
                    icon.as_deref(),
                ),
                TopicJob::Separator {
                    slot,
                    thread_id,
                    text,
                    ..
                } => registry.topic_separated(*slot, Chat::GROUP, *thread_id, text),
            }
        }
        jobs
    }

    fn creates(jobs: &[TopicJob]) -> usize {
        jobs.iter()
            .filter(|job| matches!(job, TopicJob::Create { .. }))
            .count()
    }

    fn separators(jobs: &[TopicJob]) -> Vec<String> {
        jobs.iter()
            .filter_map(|job| match job {
                TopicJob::Separator { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    /// TASK-063 (decision 2026-09-28): a slot just made shows in its owner's
    /// private chat alone; one with a topic or a call in flight keeps its
    /// view.
    #[test]
    fn a_new_slot_can_show_in_the_private_chat_alone() {
        let owner = Chat::Private(PrivateChat::of_user(7));
        let mut registry = Registry {
            private: true,
            ..Registry::default()
        };
        registry.apply_hook(&start(A, CWD, Some(1), None));
        let slot = slot_of(&registry, A).unwrap();
        assert!(registry.make_private(slot, owner));
        assert!(!registry.make_private(slot, owner), "once");
        assert_eq!(registry.slots[slot.0].views, [View::new(owner)]);
        let jobs = registry.topic_work(&Icons::default(), true);
        assert!(
            matches!(jobs.as_slice(), [TopicJob::Create { chat, .. }] if *chat == owner),
            "{jobs:?}"
        );
        // One made in the group before keeps its topic.
        registry.apply_hook(&start(B, "/work/other", Some(2), None));
        let other = slot_of(&registry, B).unwrap();
        let mut next = 100;
        settle(&mut registry, &mut next);
        assert!(!registry.make_private(other, owner));
        assert_eq!(registry.slots[other.0].views[0].chat, Chat::GROUP);
    }

    /// TASK-063: a slot answers in its owner's private view once that has a
    /// topic, and the group mirrors it; a closed private chat, or private
    /// chats off, leave the group primary and make no private topic.
    #[test]
    fn the_private_view_is_primary_once_it_has_a_topic() {
        let owner = Chat::Private(PrivateChat::of_user(7));
        let mut registry = Registry {
            private: true,
            ..Registry::default()
        };
        registry.apply_hook(&start(A, CWD, Some(1), None));
        let slot = slot_of(&registry, A).unwrap();
        let mut next = 100;
        settle(&mut registry, &mut next);
        let group = registry.place(slot).unwrap();
        assert_eq!(group.chat, Chat::GROUP);
        assert!(registry.add_view(slot, owner));
        assert!(!registry.add_view(slot, owner), "one view per chat");
        assert_eq!(registry.slots[slot.0].views[0].chat, Chat::GROUP);
        // Its topic is not made yet: the group answers, nothing mirrors.
        assert_eq!(registry.place(slot), Some(group));
        assert!(registry.mirrors(slot).is_empty());
        let jobs = registry.topic_work(&Icons::default(), true);
        assert!(
            matches!(jobs.as_slice(), [TopicJob::Create { chat, .. }] if *chat == owner),
            "{jobs:?}"
        );
        registry.topic_created(slot, owner, 700, "t", None);
        assert_eq!(registry.place(slot), Some(Place::topic(owner, 700)));
        assert_eq!(registry.mirrors(slot), [group]);
        assert_eq!(registry.slot_by_topic(Place::topic(owner, 700)), Some(slot));
        // Closed (403): the group answers again, the private view waits.
        let Chat::Private(private) = owner else {
            unreachable!()
        };
        registry.closed.insert(private);
        assert_eq!(registry.place(slot), Some(group));
        assert!(registry.mirrors(slot).is_empty());
        registry.slots[slot.0].views[1].applied_title = None;
        assert!(
            registry
                .topic_work(&Icons::default(), true)
                .iter()
                .all(|job| job.view().1 == Chat::GROUP),
            "no call into a closed chat"
        );
        registry.closed.clear();
        registry.private = false;
        assert_eq!(registry.place(slot), Some(group), "private chats off");
        // Saved and loaded: the private view stays, after the group's.
        let saved: Registry = serde_json::from_slice(&RegistryStore::encode(&registry)).unwrap();
        assert_eq!(saved.slots[slot.0].views[1].chat, owner);
        assert_eq!(saved.slots[slot.0].views[1].topic_id, Some(700));
    }

    /// A registry with slot A in the private chat alone, its topic made.
    fn private_slot() -> (Registry, SlotId, Chat) {
        let owner = Chat::Private(PrivateChat::of_user(7));
        let mut registry = Registry {
            private: true,
            ..Registry::default()
        };
        registry.apply_hook(&start(A, CWD, Some(1), None));
        let slot = slot_of(&registry, A).unwrap();
        assert!(registry.make_private(slot, owner));
        registry.topic_created(slot, owner, 700, "t", None);
        (registry, slot, owner)
    }

    /// TASK-064: a share adds a group view whose new topic starts with the
    /// share line, handed out once.
    #[test]
    fn a_share_opens_the_new_group_topic_with_its_line() {
        let (mut registry, slot, owner) = private_slot();
        let line = share_line("Анна");
        assert_eq!(line, "── общий доступ: Анна ──");
        assert!(!registry.shared(slot, Chat::GROUP));
        assert_eq!(
            registry.share(slot, Chat::GROUP, line.clone()),
            Some(Shared::Added)
        );
        assert!(registry.shared(slot, Chat::GROUP));
        assert_eq!(registry.share(SlotId(9), Chat::GROUP, line.clone()), None);
        let jobs = registry.topic_work(&Icons::default(), true);
        assert!(
            jobs.iter().any(|job| matches!(
                job,
                TopicJob::Create {
                    chat: Chat::GROUP,
                    ..
                }
            )),
            "{jobs:?}"
        );
        registry.topic_created(slot, Chat::GROUP, 100, "t", None);
        let group = &registry.slots[slot.0].views[1];
        assert_eq!(group.pending_separator.as_deref(), Some(line.as_str()));
        assert_eq!(group.opening, None);
        let job = registry.separator_job(slot, Chat::GROUP);
        assert_eq!(
            job,
            Some(TopicJob::Separator {
                slot,
                chat: Chat::GROUP,
                thread_id: 100,
                text: line.clone(),
            })
        );
        assert_eq!(registry.separator_job(slot, Chat::GROUP), None, "once");
        assert_eq!(registry.separator_job(slot, owner), None, "none there");
        registry.topic_separated(slot, Chat::GROUP, 100, &line);
        assert_eq!(registry.slots[slot.0].views[1].pending_separator, None);
        assert_eq!(registry.place(slot), Some(Place::topic(owner, 700)));
        assert_eq!(registry.mirrors(slot), [Place::topic(Chat::GROUP, 100)]);
    }

    /// TASK-064: a share keeps a fallback group view as the shared one: its
    /// topic gets the line next (before a separator that waits), or starts
    /// with it when it is not made yet.
    #[test]
    fn a_share_makes_a_fallback_group_view_explicit_and_keeps_its_topic() {
        let (mut registry, slot, _) = private_slot();
        let line = share_line("Анна");
        assert!(registry.add_view(slot, Chat::GROUP));
        registry.slots[slot.0].views[1].fallback = true;
        assert!(!registry.shared(slot, Chat::GROUP));
        registry.slots[slot.0].views[1].topic_id = Some(100);
        registry.slots[slot.0].views[1].pending_separator = Some(separator(B, false));
        assert_eq!(
            registry.share(slot, Chat::GROUP, line.clone()),
            Some(Shared::Adopted)
        );
        let group = &registry.slots[slot.0].views[1];
        assert!(!group.fallback);
        assert_eq!(group.topic_id, Some(100));
        assert_eq!(
            group.pending_separator,
            Some(format!("{line}\n{}", separator(B, false)))
        );
        assert_eq!(
            registry.share(slot, Chat::GROUP, line.clone()),
            Some(Shared::Already)
        );
        // Without its topic yet: the topic starts with the line.
        registry.slots[slot.0].views[1] = View {
            fallback: true,
            ..View::new(Chat::GROUP)
        };
        assert_eq!(
            registry.share(slot, Chat::GROUP, line.clone()),
            Some(Shared::Adopted)
        );
        assert_eq!(registry.slots[slot.0].views[1].opening, Some(line));
    }

    /// TASK-064: an unshare removes the shared group view and keeps its
    /// topic to delete; a fallback view is not shared, a topic being made
    /// waits, and a slot's only view stays.
    #[test]
    fn an_unshare_forgets_the_group_view_and_keeps_its_topic_to_delete() {
        let (mut registry, slot, owner) = private_slot();
        assert!(registry.add_view(slot, Chat::GROUP));
        registry.slots[slot.0].views[1].fallback = true;
        assert_eq!(registry.unshare(slot, Chat::GROUP), Unshared::NotShared);
        registry.slots[slot.0].views[1].fallback = false;
        registry.topic_created(slot, Chat::GROUP, 100, "t", None);
        registry.slots[slot.0].views[1].status = Some(StatusMessage {
            message_id: 900,
            pinned: false,
        });
        let group = Place::topic(Chat::GROUP, 100);
        assert_eq!(registry.slot_by_topic(group), Some(slot));
        assert_eq!(registry.unshare(slot, Chat::GROUP), Unshared::Removed);
        assert_eq!(
            registry.unshared,
            [UnsharedTopic {
                place: group,
                status: Some(900)
            }]
        );
        assert_eq!(registry.slot_by_topic(group), None);
        assert_eq!(
            registry.primary_view(slot).map(|view| view.chat),
            Some(owner)
        );
        assert_eq!(registry.unshare(slot, Chat::GROUP), Unshared::NotShared);
        // Its topic being made: nothing changes.
        registry.unshared.clear();
        registry.share(slot, Chat::GROUP, share_line("x"));
        registry.slots[slot.0].views[1].busy = true;
        assert_eq!(registry.unshare(slot, Chat::GROUP), Unshared::Creating);
        assert_eq!(registry.slots[slot.0].views.len(), 2);
        // Not made and not being made: nothing to delete.
        registry.slots[slot.0].views[1].busy = false;
        assert_eq!(registry.unshare(slot, Chat::GROUP), Unshared::Removed);
        assert!(registry.unshared.is_empty());
        // A slot in the group alone is not taken out of it.
        registry.apply_hook(&start(B, "/work/other", Some(2), None));
        let other = slot_of(&registry, B).unwrap();
        assert_eq!(registry.unshare(other, Chat::GROUP), Unshared::NotShared);
        assert_eq!(registry.slots[other.0].views.len(), 1);
    }

    /// TASK-064: the share state survives `registry.json`; a file of a hub
    /// before it loads, and an empty state writes nothing new.
    #[test]
    fn share_state_round_trips_and_an_older_hub_reads_it() {
        let dir = TempDir::new("registry-share");
        let store = RegistryStore::open(dir.path()).unwrap();
        let (mut registry, slot, _) = private_slot();
        let plain = String::from_utf8(RegistryStore::encode(&registry)).unwrap();
        assert!(!plain.contains("opening") && !plain.contains("unshared"));
        // As v0.1.16 wrote it: loads.
        store.save(plain.as_bytes()).unwrap();
        let old = store.load(GroupChat::UNIT).unwrap();
        assert_eq!(old.slots, registry.slots);
        assert!(old.unshared.is_empty());
        registry.share(slot, Chat::GROUP, share_line("Анна"));
        registry.unshared.push(UnsharedTopic {
            place: Place::topic(Chat::GROUP, 55),
            status: None,
        });
        store.save(&RegistryStore::encode(&registry)).unwrap();
        let loaded = store.load(GroupChat::UNIT).unwrap();
        assert_eq!(
            loaded.slots[slot.0].views[1].opening,
            Some(share_line("Анна"))
        );
        assert_eq!(loaded.unshared, registry.unshared);
    }

    /// TASK-073: each person's menu and settings survive `registry.json`; a
    /// file of v0.1.17 (no `people`) loads, and no people write nothing.
    #[test]
    fn people_round_trip_and_an_older_hub_reads_the_file() {
        use crate::hub::menu::{Detail, Quiet, Settings, Sound, TurnView};
        let dir = TempDir::new("registry-people");
        let store = RegistryStore::open(dir.path()).unwrap();
        let (mut registry, _, _) = private_slot();
        let plain = String::from_utf8(RegistryStore::encode(&registry)).unwrap();
        assert!(!plain.contains("people"), "{plain}");
        // As v0.1.17 wrote it: loads with nobody.
        store.save(plain.as_bytes()).unwrap();
        assert!(store.load(GroupChat::UNIT).unwrap().people.is_empty());

        let anna = PrivateChat::of_user(7);
        let boris = PrivateChat::of_user(8);
        assert!(registry.person(anna).is_none());
        registry.dirty = false;
        registry.person_mut(anna).menu = Some(41);
        assert!(registry.dirty, "a new person is saved");
        registry.dirty = false;
        registry.person_mut(anna).settings = Settings {
            detail: Detail::Answers,
            thinking: false,
            turn: TurnView::Compact,
            sound: Sound::Off,
            quiet: Some(Quiet { from: 22, to: 7 }),
            tz: Some(-570),
            group: Default::default(),
            rich: true,
            history: Default::default(),
            codex_files: false,
        };
        assert!(registry.dirty, "a change of a known person too");
        registry.person_mut(boris);
        assert_eq!(registry.people.len(), 2);
        store.save(&RegistryStore::encode(&registry)).unwrap();
        let loaded = store.load(GroupChat::UNIT).unwrap();
        assert_eq!(loaded.people, registry.people);
        assert_eq!(loaded.person(anna).unwrap().menu, Some(41));
        assert_eq!(loaded.person(boris).unwrap().settings, Settings::default());
    }

    #[test]
    fn codex_file_consent_survives_only_with_the_same_control_bot() {
        let dir = TempDir::new("registry-file-consent");
        let store = RegistryStore::open(dir.path()).unwrap();
        let owner = PrivateChat::of_user(7);
        let mut registry = store.load_for_bot(GroupChat::UNIT, Some(99)).unwrap();
        registry.person_mut(owner).settings.codex_files = true;
        store.save(&RegistryStore::encode(&registry)).unwrap();
        for bot in [Some(99), None, Some(100)] {
            let loaded = store.load_for_bot(GroupChat::UNIT, bot).unwrap();
            assert_eq!(
                loaded.person(owner).unwrap().settings.codex_files,
                bot == Some(99)
            );
        }
    }

    /// TASK-081: the members survive `registry.json` in version 3; a file
    /// without them loads with none and none write nothing; keys grow.
    #[test]
    fn members_round_trip_and_keys_grow() {
        let dir = TempDir::new("registry-members");
        let store = RegistryStore::open(dir.path()).unwrap();
        let (mut registry, _, _) = private_slot();
        let plain = String::from_utf8(RegistryStore::encode(&registry)).unwrap();
        assert!(!plain.contains("members"), "{plain}");
        store.save(plain.as_bytes()).unwrap();
        assert!(store.load(GroupChat::UNIT).unwrap().members.is_empty());

        let anna = PrivateChat::of_user(7);
        let boris = PrivateChat::of_user(8);
        registry.dirty = false;
        assert_eq!(
            registry.add_member(anna, "Анна".into(), Some("anna".into())),
            1
        );
        assert!(registry.dirty);
        assert_eq!(registry.add_member(boris, "Борис".into(), None), 2);
        registry.dirty = false;
        assert_eq!(
            registry.remove_member(2).map(|member| member.chat),
            Some(boris)
        );
        assert!(registry.dirty);
        assert!(registry.remove_member(2).is_none());
        assert_eq!(
            registry.add_member(boris, "Борис".into(), None),
            3,
            "a removed member's key is never given again"
        );
        registry.dirty = false;
        registry.retain_members(|_| true);
        assert!(!registry.dirty, "nothing went");
        assert_eq!(registry.member(anna).map(|member| member.key), Some(1));

        store.save(&RegistryStore::encode(&registry)).unwrap();
        let loaded = store.load(GroupChat::UNIT).unwrap();
        assert_eq!(loaded.version, VERSION);
        assert_eq!(loaded.members, registry.members);
        assert_eq!(
            loaded.member(anna).unwrap().username.as_deref(),
            Some("anna")
        );

        let mut loaded = loaded;
        loaded.retain_members(|member| member.chat != anna);
        assert!(loaded.dirty && loaded.member(anna).is_none());
        // The counter is saved: with nobody left the next key is still new.
        loaded.retain_members(|_| false);
        assert_eq!(loaded.add_member(anna, "Анна".into(), None), 4);
    }

    #[test]
    fn folder_key_normalizes_windows_spellings_only() {
        let key = folder_key(r"C:\Work\Project");
        for spelling in [
            r"c:/work/project/",
            r"\\?\C:\Work\Project",
            r"C:\WORK\PROJECT\\",
            "C:/Work/Project",
        ] {
            assert_eq!(folder_key(spelling), key, "{spelling}");
        }
        assert_eq!(key, "c:/work/project");
        assert_eq!(
            folder_key(r"\\?\UNC\Server\Share\Dir"),
            folder_key(r"\\server\share\dir\")
        );
        assert_eq!(folder_key(r"\\Server\Share"), "//server/share");
        // POSIX paths are case-sensitive.
        assert_ne!(folder_key("/home/u/App"), folder_key("/home/u/app"));
        assert_eq!(folder_key("/home/u/app/"), "/home/u/app");
        assert_eq!(folder_key("/"), "/");
        assert_eq!(folder_key(r"C:\"), "c:");
    }

    #[test]
    fn folder_name_keeps_the_original_spelling() {
        assert_eq!(folder_name(r"C:\Work\Project"), "Project");
        assert_eq!(folder_name(r"\\?\C:\Work\MyApp\"), "MyApp");
        assert_eq!(folder_name("/home/u/App/"), "App");
        assert_eq!(folder_name(r"C:\"), "C:");
        assert_eq!(folder_name("/"), "/");
    }

    #[test]
    fn titles_fit_and_keep_host_and_ordinal() {
        assert_eq!(topic_title("box", "app", 1, None), "[box] app");
        assert_eq!(
            topic_title("box", "app", 2, Some("aaaaaaaa")),
            "[box] app #2 · aaaaaaaa"
        );
        assert_eq!(
            topic_title("box", "app", 1, Some("Fix\nthe  bug")),
            "[box] app · Fix the bug"
        );
        let long = "я".repeat(300);
        let emoji = "😀".repeat(200);
        for (host, folder, label) in [
            ("box", long.as_str(), Some(long.as_str())),
            ("box", "app", Some(emoji.as_str())),
            (long.as_str(), long.as_str(), Some("t")),
            ("box", emoji.as_str(), None),
        ] {
            for ordinal in [1, 2, 37, u32::MAX] {
                let title = topic_title(host, folder, ordinal, label);
                assert!(
                    telegram_len(&title) <= MAX_TITLE,
                    "{} {title}",
                    telegram_len(&title)
                );
                assert!(title.starts_with('['));
                if host == "box" {
                    assert!(title.starts_with("[box] "), "{title}");
                }
                if ordinal > 1 {
                    assert!(title.contains(&format!(" #{ordinal}")), "{title}");
                }
            }
        }
        // The label is cut before the folder.
        let title = topic_title("box", "app", 3, Some(&long));
        assert!(title.starts_with("[box] app #3 · я"), "{title}");
        assert!(title.ends_with('…'));
        assert_eq!(telegram_len(&title), MAX_TITLE);
    }

    #[test]
    fn short_id_becomes_the_ai_title() {
        let mut registry = Registry::default();
        registry.apply_hook(&start(A, CWD, Some(10), None));
        let id = slot_of(&registry, A).unwrap();
        assert_eq!(registry.desired_title(id), "[box] Project · aaaaaaaa");
        registry.set_title(A, "Slot registry\ndesign");
        assert_eq!(
            registry.desired_title(id),
            "[box] Project · Slot registry design"
        );
    }

    #[test]
    fn a_session_after_a_dead_one_reuses_the_slot_with_one_separator() {
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        assert_eq!(creates(&settle(&mut registry, &mut topic)), 1);
        registry.apply_hook(&end(A));
        let jobs = settle(&mut registry, &mut topic);
        assert!(separators(&jobs).is_empty());
        registry.apply_hook(&start(B, r"c:\work\project\", Some(11), None));
        let jobs = settle(&mut registry, &mut topic);
        assert_eq!(creates(&jobs), 0);
        assert_eq!(separators(&jobs), ["── session bbbbbbbb · new ──"]);
        assert_eq!(slot_of(&registry, A), slot_of(&registry, B));
        assert_eq!(registry.slots.len(), 1);
        // Nothing more on the next pass.
        assert!(separators(&settle(&mut registry, &mut topic)).is_empty());
    }

    #[test]
    fn two_starts_after_a_death_take_the_old_slot_and_one_new_ordinal() {
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        settle(&mut registry, &mut topic);
        registry.apply_hook(&end(A));
        // B and C both start before any topic call goes out.
        registry.apply_hook(&start(B, CWD, Some(11), None));
        registry.apply_hook(&start(C, CWD, Some(12), None));
        let jobs = settle(&mut registry, &mut topic);
        assert_eq!(creates(&jobs), 1, "{jobs:?}");
        assert_eq!(separators(&jobs), ["── session bbbbbbbb · new ──"]);
        assert_eq!(slot_of(&registry, B), slot_of(&registry, A));
        assert_eq!(registry.slots[slot_of(&registry, C).unwrap().0].ordinal, 2);
        let jobs = settle(&mut registry, &mut topic);
        assert_eq!(creates(&jobs), 0);
        assert!(separators(&jobs).is_empty());
        assert_eq!(registry.slots.len(), 2);
    }

    #[test]
    fn concurrent_sessions_get_new_ordinals_and_free_slots_are_reused_first() {
        let mut registry = Registry::default();
        let mut topic = 100;
        for (session, pid) in [(A, 10), (B, 11), (C, 12)] {
            registry.apply_hook(&start(session, CWD, Some(pid), None));
        }
        let jobs = settle(&mut registry, &mut topic);
        let names: Vec<String> = jobs
            .iter()
            .filter_map(|job| match job {
                TopicJob::Create { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            names,
            [
                "[box] Project · aaaaaaaa",
                "[box] Project #2 · bbbbbbbb",
                "[box] Project #3 · cccccccc"
            ]
        );
        // #2 dies; the next session takes #2, not a new #4.
        registry.apply_hook(&end(B));
        registry.apply_hook(&start(N, CWD, Some(13), None));
        let jobs = settle(&mut registry, &mut topic);
        assert_eq!(creates(&jobs), 0);
        assert_eq!(registry.slots[slot_of(&registry, N).unwrap().0].ordinal, 2);
        // Another folder or another host is another slot.
        registry.apply_hook(&start("e1", r"C:\Work\Other", Some(14), None));
        let mut other_host = start("e2", CWD, Some(15), None);
        other_host.host = "laptop".into();
        registry.apply_hook(&other_host);
        assert_eq!(creates(&settle(&mut registry, &mut topic)), 2);
        assert_eq!(registry.slots.len(), 5);
    }

    #[test]
    fn folder_spellings_share_one_slot() {
        let mut registry = Registry::default();
        registry.apply_hook(&start(A, r"C:\Work\Project", Some(10), None));
        registry.apply_hook(&end(A));
        registry.apply_hook(&start(B, r"\\?\C:\Work\Project", Some(11), None));
        registry.apply_hook(&end(B));
        registry.apply_hook(&start(C, "c:/work/project/", Some(12), None));
        assert_eq!(registry.slots.len(), 1);
        assert_eq!(registry.slots[0].folder_name, "Project");
    }

    #[test]
    fn nested_runs_and_subagents_get_no_slot() {
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        settle(&mut registry, &mut topic);
        let parent_slot = slot_of(&registry, A);
        // Nested run in another folder: still the parent's slot.
        registry.apply_hook(&start(N, r"C:\Elsewhere", Some(20), Some(10)));
        assert_eq!(
            registry.sessions[N].kind,
            SessionKind::Nested {
                parent: Some(A.to_owned())
            }
        );
        assert_eq!(slot_of(&registry, N), parent_slot);
        // A nested run of the nested run points at the same slot.
        registry.apply_hook(&start(C, CWD, Some(30), Some(20)));
        assert_eq!(slot_of(&registry, C), parent_slot);
        // Ancestor not in the registry: nested, parent unknown, no slot.
        registry.apply_hook(&start(B, CWD, Some(40), Some(99)));
        assert_eq!(
            registry.sessions[B].kind,
            SessionKind::Nested { parent: None }
        );
        assert_eq!(slot_of(&registry, B), None);
        // Subagent hooks alone record nothing; a confirmed match records the
        // subagent against the parent's slot, once.
        for (agent, kind) in [("a1", "Explore"), ("a2", "")] {
            registry.apply_hook(&post(
                A,
                CWD,
                HookEvent::SubagentStart {
                    agent_id: agent.into(),
                    agent_type: kind.into(),
                },
            ));
        }
        assert!(registry.subagents.is_empty());
        assert!(registry.confirm_subagent("a1", A, "↳ Explore a1".into()));
        assert!(!registry.confirm_subagent("a1", A, "↳ Explore a1".into()));
        assert_eq!(registry.subagents["a1"].slot, parent_slot);
        assert_eq!(registry.subagents["a1"].parent_session, A);
        // A nested run's subagents get no block of their own.
        assert!(!registry.confirm_subagent("a3", N, "↳ Explore a3".into()));
        assert_eq!(creates(&settle(&mut registry, &mut topic)), 0);
        assert_eq!(registry.slots.len(), 1);
        // The parent's slot is still free for nobody else: nested runs do not hold it.
        assert_eq!(registry.slots[0].current_session.as_deref(), Some(A));
    }

    #[test]
    fn an_attended_resume_reclaims_the_first_free_topic_of_its_own_folder() {
        for ancestor in [None, Some(10)] {
            let mut registry = Registry::default();
            registry.apply_hook(&start(A, "/helper", Some(10), None));
            registry.apply_hook(&start(B, "/project", Some(11), None));
            registry.apply_hook(&start(C, "/project", Some(12), None));
            let own = slot_of(&registry, B).unwrap();
            registry.topic_created(own, Chat::GROUP, 101, "project", None);
            registry.apply_hook(&end(B));
            registry.apply_hook(&end(C));
            registry.apply_hook(&start(N, "/project", Some(13), Some(10)));
            assert!(registry.sessions[N].block.is_some());
            assert!(registry.sessions[N].stream.is_none());
            // Even a resume in another folder with a broken process chain
            // is not evidence that a headless runner now owns a terminal.
            let mut resume = start_from(N, "/project", Some(14), ancestor, "resume");
            registry.apply_hook(&resume);
            assert_eq!(
                registry.sessions[N].kind,
                SessionKind::Nested {
                    parent: Some(A.into())
                }
            );
            resume.attended = true;
            registry.apply_hook(&resume);
            let entry = &registry.sessions[N];
            assert_eq!(entry.kind, SessionKind::TopLevel);
            assert_eq!(entry.slot, Some(own));
            assert!(entry.block.is_none());
            assert_eq!(entry.stream, Some(Stream::default()));
            assert_eq!(registry.slots[own.0].current_session.as_deref(), Some(N));
            assert_eq!(registry.slots[own.0].dead_since, None);
            assert_eq!(registry.primary_view(own).unwrap().topic_id, Some(101));
            assert_eq!(
                registry.slots[slot_of(&registry, A).unwrap().0]
                    .current_session
                    .as_deref(),
                Some(A)
            );
            assert!(registry.agent_connected(N, 1));
        }
    }

    #[test]
    fn an_attended_start_from_another_sessions_shell_gets_its_own_topic() {
        let mut registry = Registry::default();
        registry.apply_hook(&start(A, "/helper", Some(10), None));
        let mut post = start(N, "/project", Some(11), Some(10));
        post.attended = true;
        registry.apply_hook(&post);
        assert_eq!(creates(&settle(&mut registry, &mut 100)), 2);
        let own = slot_of(&registry, N).unwrap();
        assert_eq!(registry.slots[own.0].folder_key, "/project");
        assert!(registry.primary_view(own).is_some());
    }

    #[test]
    fn loading_a_hand_repaired_current_session_restores_its_missing_stream() {
        let dir = TempDir::new("registry-missing-stream");
        let store = RegistryStore::open(dir.path()).unwrap();
        let mut registry = store.load(GroupChat::UNIT).unwrap();
        registry.apply_hook(&start(A, CWD, Some(10), None));
        registry.sessions.get_mut(A).unwrap().stream = None;
        registry.apply_hook(&start(N, CWD, Some(11), Some(10)));
        store.save(&RegistryStore::encode(&registry)).unwrap();
        let back = store.load(GroupChat::UNIT).unwrap();
        assert_eq!(back.sessions[A].stream, Some(Stream::default()));
        assert!(back.sessions[N].stream.is_none());
        assert!(back.dirty);
    }

    /// Answers every block job as Telegram would, numbering messages from 500.
    fn settle_blocks(registry: &mut Registry, next_message: &mut i64) -> Vec<BlockJob> {
        let jobs = registry.block_work(usize::MAX);
        for job in &jobs {
            match job {
                BlockJob::Send { key, text, .. } => {
                    registry.block_done(key, text, Some(*next_message));
                    *next_message += 1;
                }
                BlockJob::Edit { key, text, .. } => {
                    registry.block_done(key, text, None);
                }
            }
        }
        jobs
    }

    #[test]
    fn a_nested_run_gets_one_block_in_its_parents_topic() {
        let mut registry = Registry::default();
        let mut topic = 100;
        let mut message = 500;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        // The parent's topic does not exist yet: the block waits for it.
        registry.apply_hook(&start(N, CWD, Some(20), Some(10)));
        assert!(registry.block_work(usize::MAX).is_empty());
        settle(&mut registry, &mut topic);
        let jobs = settle_blocks(&mut registry, &mut message);
        assert_eq!(
            jobs,
            [BlockJob::Send {
                key: BlockKey::Nested(N.to_owned()),
                place: Place::topic(Chat::GROUP, 100),
                text: format!("⇣ nested dddddddd\n{BLOCK_RUNNING}"),
            }]
        );
        // Another start of the same run keeps its one block.
        registry.apply_hook(&start_from(N, CWD, Some(21), Some(10), "resume"));
        assert!(settle_blocks(&mut registry, &mut message).is_empty());
        // Parent unknown: no block anywhere.
        registry.apply_hook(&start(B, CWD, Some(40), Some(99)));
        assert!(registry.sessions[B].block.is_none());
        // Ending the parent ends the running block deterministically.
        registry.lose_blocks(&[A.to_owned()]);
        let jobs = settle_blocks(&mut registry, &mut message);
        assert_eq!(
            jobs,
            [BlockJob::Edit {
                key: BlockKey::Nested(N.to_owned()),
                message: MessageKey::new(Chat::GROUP, 500),
                text: format!("⇣ nested dddddddd\n{BLOCK_LOST}"),
            }]
        );
        assert_eq!(creates(&settle(&mut registry, &mut topic)), 0);
        assert_eq!(registry.slots.len(), 1);
    }

    #[test]
    fn blocks_survive_a_restart_without_a_second_send() {
        let dir = TempDir::new("registry-blocks");
        let store = RegistryStore::open(dir.path()).unwrap();
        let mut registry = Registry::default();
        let mut topic = 100;
        let mut message = 500;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        settle(&mut registry, &mut topic);
        for agent in ["a1", "a2", "a3"] {
            registry.confirm_subagent(agent, A, format!("↳ Explore {agent}"));
        }
        // a1 and a2 were shown; a3's first send was out when the hub stopped.
        let jobs = registry.block_work(usize::MAX);
        assert_eq!(jobs.len(), 3);
        for job in &jobs[..2] {
            let BlockJob::Send { key, text, .. } = job else {
                panic!("{job:?}");
            };
            registry.block_done(key, text, Some(message));
            message += 1;
        }
        registry.show_block(
            &BlockKey::Agent("a1".into()),
            "↳ Explore a1\ndone".into(),
            false,
        );
        store.save(&RegistryStore::encode(&registry)).unwrap();

        let mut registry = store.load(GroupChat::UNIT).unwrap();
        assert_eq!(registry.subagents.len(), 3);
        assert!(!registry.confirm_subagent("a2", A, "↳ Explore a2".into()));
        // Only a1's pending edit goes out; a3 is never sent again.
        let jobs = settle_blocks(&mut registry, &mut message);
        assert_eq!(
            jobs,
            [BlockJob::Edit {
                key: BlockKey::Agent("a1".into()),
                message: MessageKey::new(Chat::GROUP, 500),
                text: "↳ Explore a1\ndone".into(),
            }]
        );
        assert!(settle_blocks(&mut registry, &mut message).is_empty());
        assert_eq!(registry.subagents["a3"].block.message_id, None);
        // The unfinished a2 ends as lost when its session is found ended.
        registry.apply_hook(&end(A));
        registry.lose_blocks(&[A.to_owned()]);
        let jobs = settle_blocks(&mut registry, &mut message);
        assert_eq!(
            jobs,
            [BlockJob::Edit {
                key: BlockKey::Agent("a2".into()),
                message: MessageKey::new(Chat::GROUP, 501),
                text: format!("↳ Explore a2\n{BLOCK_LOST}"),
            }]
        );
    }

    /// [`settle_blocks`], returning the notices of the answered jobs.
    fn settle_notices(registry: &mut Registry, next_message: &mut i64) -> Vec<BlockNotice> {
        let mut notices = Vec::new();
        for job in registry.block_work(usize::MAX) {
            let notice = match &job {
                BlockJob::Send { key, text, .. } => {
                    *next_message += 1;
                    registry.block_done(key, text, Some(*next_message - 1))
                }
                BlockJob::Edit { key, text, .. } => registry.block_done(key, text, None),
            };
            notices.extend(notice);
        }
        notices
    }

    fn notice(reply_to: i64, text: &str) -> BlockNotice {
        BlockNotice {
            place: Place::topic(Chat::GROUP, 100),
            reply_to,
            text: text.to_owned(),
        }
    }

    #[test]
    fn a_finished_block_is_announced_once_by_a_reply() {
        let dir = TempDir::new("registry-block-notice");
        let store = RegistryStore::open(dir.path()).unwrap();
        let mut registry = Registry::default();
        let mut topic = 100;
        let mut message = 500;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        settle(&mut registry, &mut topic);
        let a1 = BlockKey::Agent("a0000000000000001".into());
        registry.confirm_subagent(
            "a0000000000000001",
            A,
            "↳ Explore a0000000000000001: look".into(),
        );
        // Running: no notice.
        assert!(settle_notices(&mut registry, &mut message).is_empty());
        registry.show_block(&a1, "↳ Explore a0000000000000001: look\ndone".into(), false);
        assert_eq!(
            settle_notices(&mut registry, &mut message),
            [notice(500, "✓ Explore a0000000 закончил")]
        );
        // A later edit of the same block: no second notice.
        registry.show_block(
            &a1,
            "↳ Explore a0000000000000001: look\nlater".into(),
            false,
        );
        assert!(settle_notices(&mut registry, &mut message).is_empty());

        // A nested run: once, even when it runs and ends again.
        registry.apply_hook(&start(N, CWD, Some(20), Some(10)));
        assert!(settle_notices(&mut registry, &mut message).is_empty());
        let nested = BlockKey::Nested(N.to_owned());
        registry.show_block(&nested, "⇣ nested dddddddd\nanswer".into(), false);
        assert_eq!(
            settle_notices(&mut registry, &mut message),
            [notice(501, "✓ nested dddddddd закончил")]
        );
        registry.apply_hook(&start_from(N, CWD, Some(21), Some(10), "resume"));
        registry.show_block(&nested, "⇣ nested dddddddd\nagain".into(), false);
        assert!(settle_notices(&mut registry, &mut message).is_empty());

        // Finished before its first send: the send itself is announced.
        registry.confirm_subagent("a2", A, "↳ Plan a2".into());
        registry.show_block(
            &BlockKey::Agent("a2".into()),
            "↳ Plan a2\ndone".into(),
            false,
        );
        assert_eq!(
            settle_notices(&mut registry, &mut message),
            [notice(502, "✓ Plan a2 закончил")]
        );

        // A tombstone (first send without an answer) is never announced.
        registry.confirm_subagent("a3", A, "↳ Explore a3".into());
        let a3 = BlockKey::Agent("a3".into());
        assert_eq!(registry.block_work(usize::MAX).len(), 1);
        registry.block_send_unclear(&a3);
        registry.show_block(&a3, "↳ Explore a3\ndone".into(), false);
        assert!(settle_notices(&mut registry, &mut message).is_empty());

        // a4 is shown running when the hub stops; after the restart it is
        // lost and announced so, while a1 is not announced again.
        registry.confirm_subagent("a4", A, "↳ Explore a4".into());
        assert!(settle_notices(&mut registry, &mut message).is_empty());
        store.save(&RegistryStore::encode(&registry)).unwrap();
        let mut registry = store.load(GroupChat::UNIT).unwrap();
        assert!(registry.subagents["a0000000000000001"].block.notified);
        registry.show_block(
            &a1,
            "↳ Explore a0000000000000001: look\nagain".into(),
            false,
        );
        registry.apply_hook(&end(A));
        registry.lose_blocks(&[A.to_owned()]);
        assert_eq!(
            settle_notices(&mut registry, &mut message),
            [notice(503, "✗ Explore a4 итог не получен")]
        );
    }

    #[test]
    fn a_failed_block_waits_for_the_tick_and_is_given_up_in_the_end() {
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        settle(&mut registry, &mut topic);
        registry.confirm_subagent("a1", A, "↳ Explore a1".into());
        let key = BlockKey::Agent("a1".into());
        for attempt in 1..=MAX_BLOCK_ATTEMPTS {
            assert_eq!(
                registry.block_work(usize::MAX).len(),
                1,
                "attempt {attempt}"
            );
            let given_up = registry.block_failed(&key);
            assert_eq!(given_up, attempt == MAX_BLOCK_ATTEMPTS);
            // Not again before the tick.
            assert!(registry.block_work(usize::MAX).is_empty());
            registry.retry_failed();
        }
        assert!(registry.block_work(usize::MAX).is_empty());
        assert_eq!(registry.subagents["a1"].block.pending, None);
    }

    #[test]
    fn a_legacy_subagent_record_is_dropped_on_load() {
        let dir = TempDir::new("registry-legacy-subagent");
        let store = RegistryStore::open(dir.path()).unwrap();
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        settle(&mut registry, &mut topic);
        registry.confirm_subagent("a1", A, "↳ Explore a1".into());
        registry.confirm_subagent("a2", A, "↳ Explore a2".into());
        // TASK-011 wrote `{ parent_session, slot }` for every typed hook.
        let mut json: serde_json::Value =
            serde_json::from_slice(&RegistryStore::encode(&registry)).unwrap();
        json["subagents"]["a2"]
            .as_object_mut()
            .unwrap()
            .remove("block");
        store.save(&serde_json::to_vec(&json).unwrap()).unwrap();
        let loaded = store.load(GroupChat::UNIT).unwrap();
        assert_eq!(loaded.subagents.keys().collect::<Vec<_>>(), ["a1"]);
    }

    #[test]
    fn an_unclear_first_send_is_never_repeated() {
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        settle(&mut registry, &mut topic);
        registry.confirm_subagent("a1", A, "↳ Explore a1".into());
        let key = BlockKey::Agent("a1".into());
        assert_eq!(registry.block_work(usize::MAX).len(), 1);
        registry.block_send_unclear(&key);
        // Neither its result nor its session's end sends it again.
        registry.show_block(&key, "↳ Explore a1\ndone".into(), false);
        assert!(registry.block_work(usize::MAX).is_empty());
        registry.retry_failed();
        registry.lose_blocks(&[A.to_owned()]);
        assert!(registry.block_work(usize::MAX).is_empty());
        let block = &registry.subagents["a1"].block;
        assert!(block.sending && block.pending.is_none() && block.message_id.is_none());
    }

    #[test]
    fn block_work_hands_out_at_most_its_limit() {
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        settle(&mut registry, &mut topic);
        for agent in ["a1", "a2", "a3"] {
            registry.confirm_subagent(agent, A, format!("↳ Explore {agent}"));
        }
        assert_eq!(registry.block_work(2).len(), 2);
        assert_eq!(registry.block_work(2).len(), 1);
        assert!(registry.block_work(2).is_empty());
    }

    #[test]
    fn subagent_records_are_bounded_oldest_settled_first() {
        let mut registry = Registry::default();
        let mut topic = 100;
        let mut message = 500;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        settle(&mut registry, &mut topic);
        let id = |i: usize| format!("a{i}");
        for i in 0..MAX_SUBAGENTS {
            assert!(registry.confirm_subagent(&id(i), A, format!("↳ Explore {}", id(i))));
        }
        settle_blocks(&mut registry, &mut message);
        // Every block still works: a new one is refused, none is dropped.
        assert!(!registry.confirm_subagent("new", A, "↳ Explore new".into()));
        // a5 and a3 finished (in that order of confirmation: a3 is older).
        for i in [5, 3] {
            let key = BlockKey::Agent(id(i));
            registry.show_block(&key, "done".into(), false);
        }
        settle_blocks(&mut registry, &mut message);
        assert!(registry.confirm_subagent("new", A, "↳ Explore new".into()));
        assert_eq!(registry.subagents.len(), MAX_SUBAGENTS);
        assert!(!registry.subagents.contains_key("a3"));
        assert!(registry.subagents.contains_key("a5"));
    }

    #[test]
    fn a_nested_answer_is_kept_in_the_registry_until_the_run_ends() {
        let dir = TempDir::new("registry-nested-answer");
        let store = RegistryStore::open(dir.path()).unwrap();
        let mut registry = Registry::default();
        registry.apply_hook(&start(A, CWD, Some(10), None));
        registry.apply_hook(&start(N, CWD, Some(20), Some(10)));
        assert!(!registry.set_nested_answer(A, "top-level answers are turn answers"));
        assert!(registry.set_nested_answer(N, "first"));
        assert!(registry.set_nested_answer(N, "last"));
        store.save(&RegistryStore::encode(&registry)).unwrap();
        let mut registry = store.load(GroupChat::UNIT).unwrap();
        assert_eq!(registry.take_nested_answer(N).as_deref(), Some("last"));
        assert_eq!(registry.take_nested_answer(N), None);
        // A run lost with its parent keeps no answer.
        registry.set_nested_answer(N, "late");
        registry.lose_blocks(&[A.to_owned()]);
        assert_eq!(registry.take_nested_answer(N), None);
    }

    #[test]
    fn a_reply_finds_only_its_own_sessions_subagent_block() {
        let mut registry = Registry::default();
        let mut topic = 100;
        let mut message = 500;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        settle(&mut registry, &mut topic);
        registry.confirm_subagent("a1", A, "↳ Explore a1".into());
        settle_blocks(&mut registry, &mut message);
        let topic = |id| Place::topic(Chat::GROUP, id);
        assert_eq!(registry.subagent_of_message(topic(100), 500, A), Some("a1"));
        assert_eq!(registry.subagent_of_message(topic(100), 500, B), None);
        assert_eq!(registry.subagent_of_message(topic(101), 500, A), None);
        assert_eq!(registry.subagent_of_message(topic(100), 501, A), None);
    }

    #[test]
    fn a_parent_pid_that_is_the_session_itself_is_nested_unknown_parent() {
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        settle(&mut registry, &mut topic);
        let before = registry.sessions[A].clone();
        let slots_before = registry.slots.clone();
        // A second start of A whose next claude ancestor is A's own process.
        for (pid, parent) in [(20, 10), (10, 10)] {
            let outcome = registry.session_started(
                &start_from(A, r"C:\Elsewhere", Some(pid), Some(parent), "resume"),
                Some("resume"),
                Some(pid),
                Some(parent),
            );
            assert_eq!(outcome, SlotOrParent::Parent(None));
        }
        // No slot, and A's own record and slot are left alone.
        assert_eq!(registry.sessions[A].kind, SessionKind::TopLevel);
        assert_eq!(registry.sessions[A].slot, before.slot);
        assert_eq!(registry.sessions[A].claude_pid, Some(10));
        assert!(!registry.pids.contains_key("box/20"));
        assert_eq!(registry.slots, slots_before);
        let jobs = settle(&mut registry, &mut topic);
        assert_eq!(creates(&jobs), 0);
        assert!(separators(&jobs).is_empty());
        // A plain restart of A still finds its own slot.
        registry.apply_hook(&end(A));
        registry.apply_hook(&start_from(A, CWD, Some(30), None, "resume"));
        assert_eq!(registry.sessions[A].kind, SessionKind::TopLevel);
        assert_eq!(registry.sessions[A].slot, before.slot);
    }

    #[test]
    fn the_pid_of_a_cleared_process_names_the_new_session() {
        let mut registry = Registry::default();
        registry.apply_hook(&start(A, CWD, Some(10), None));
        assert_eq!(registry.live_session_of_pid("box", 10), Some(A));
        assert!(registry.is_live_top_level(A));
        registry.apply_hook(&clear_end(A));
        assert_eq!(registry.live_session_of_pid("box", 10), None);
        assert!(!registry.is_live_top_level(A));
        registry.apply_hook(&start_from(B, CWD, Some(10), None, "clear"));
        assert_eq!(registry.live_session_of_pid("box", 10), Some(B));
        assert_eq!(registry.live_session_of_pid("other", 10), None);
        // A nested run's own pid never names a channel session.
        registry.apply_hook(&start(N, CWD, Some(20), Some(10)));
        assert_eq!(registry.live_session_of_pid("box", 20), None);
        assert!(!registry.is_live_top_level(N));
    }

    #[test]
    fn the_agent_of_a_nested_run_is_never_bound() {
        let mut registry = Registry::default();
        registry.apply_hook(&start(A, CWD, Some(10), None));
        registry.apply_hook(&start(N, CWD, Some(20), Some(10)));
        assert!(!registry.agent_connected(N, 5));
        assert_eq!(registry.sessions[N].agent, None);
        assert!(registry.agent_connected(A, 6));
    }

    #[test]
    fn clear_without_a_handoff_then_taskkill_and_continue_recovers_the_original_topic() {
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        // Missing end and no PID on the clear Start: at this point the hub
        // cannot prove that A gave up its slot.
        registry.apply_hook(&start_from(B, CWD, None, None, "clear"));
        settle(&mut registry, &mut topic);
        assert_eq!(slot_of(&registry, B), Some(SlotId(1)));
        assert!(registry.agent_connected(B, 1));
        registry.agent_disconnected(B, 1); // taskkill: no End for B either
        registry.forget_recent_starts();
        registry.apply_hook(&listing(
            start_from(B, CWD, Some(20), None, "resume"),
            &[20],
        ));
        assert!(registry.sessions[A].ended);
        assert!(registry.agent_connected(B, 2));
        assert_eq!(registry.state(SlotId(0)), SlotState::Alive);
        assert_eq!(slot_of(&registry, B), Some(SlotId(0)));
        assert_eq!(registry.slots[0].views[0].topic_id, Some(100));
        assert_eq!(registry.slots[1].current_session, None);
        // The user deleted the duplicate: do not recreate an empty spare.
        registry.topic_invalid(SlotId(1), Chat::GROUP, 101);
        assert_eq!(creates(&settle(&mut registry, &mut topic)), 0);
    }

    #[test]
    fn fast_continue_recovers_the_original_topic_on_restart_after_reap() {
        let mut registry = Registry::default();
        registry.apply_hook(&start(A, CWD, Some(10), None));
        registry.apply_hook(&start_from(B, CWD, None, None, "clear"));
        settle(&mut registry, &mut 100);
        assert_eq!(slot_of(&registry, B), Some(SlotId(1)));
        assert!(registry.agent_connected(B, 1));
        registry.agent_disconnected(B, 1); // no End

        registry.recent_starts.insert(A.into(), Instant::now());
        registry.apply_hook(&listing(
            start_from(B, CWD, Some(20), None, "resume"),
            &[20],
        ));
        assert!(!registry.sessions[A].ended, "respect the reap grace");
        assert!(registry.agent_connected(B, 2));
        assert_eq!(slot_of(&registry, B), Some(SlotId(1)));

        let dir = TempDir::new("registry-fast-continue");
        let store = RegistryStore::open(dir.path()).unwrap();
        let reload = |r: &Registry| {
            store.save(&RegistryStore::encode(r)).unwrap();
            store.load(GroupChat::UNIT).unwrap()
        };
        let restarted = reload(&registry);
        assert!(
            !restarted.sessions[A].ended,
            "restart is not proof of death"
        );
        assert_eq!(slot_of(&restarted, B), Some(SlotId(1)));

        // The next trustworthy listing can come from an unrelated folder.
        let other = Path::new(CWD).join("other");
        for mut registry in [registry, restarted] {
            registry.forget_recent_starts();
            registry.apply_hook(&listing(
                start(C, other.to_str().unwrap(), Some(30), None),
                &[20, 30],
            ));
            assert!(registry.sessions[A].ended);
            let mut registry = reload(&registry);
            assert!(registry.agent_connected(B, 3));
            assert_eq!(slot_of(&registry, B), Some(SlotId(0)));
            assert_eq!(registry.slots[0].views[0].topic_id, Some(100));
            assert_eq!(registry.slots[1].current_session, None);
        }
    }

    #[test]
    fn restart_does_not_heal_a_resume_with_a_live_sibling_or_untrusted_listing() {
        for live in [&[10, 20][..], &[30], &[]] {
            let mut registry = Registry::default();
            registry.apply_hook(&start(A, CWD, Some(10), None));
            registry.apply_hook(&start(B, CWD, Some(11), None));
            settle(&mut registry, &mut 100);
            registry.recent_starts.insert(A.into(), Instant::now());
            registry.apply_hook(&listing(start_from(B, CWD, Some(20), None, "resume"), live));
            assert!(!registry.sessions[A].ended);
            registry.forget_recent_starts();
            let other = Path::new(CWD).join("other");
            registry.apply_hook(&listing(
                start(C, other.to_str().unwrap(), Some(30), None),
                &[20, 30],
            ));
            assert!(registry.sessions[A].ended);

            let dir = TempDir::new("registry-parallel-continue");
            let store = RegistryStore::open(dir.path()).unwrap();
            store.save(&RegistryStore::encode(&registry)).unwrap();
            let registry = store.load(GroupChat::UNIT).unwrap();
            assert_eq!(slot_of(&registry, B), Some(SlotId(1)), "{live:?}");
            assert_eq!(registry.slots[1].views[0].topic_id, Some(101));
        }
    }

    #[test]
    fn reusing_the_pid_before_continue_does_not_end_the_new_run() {
        let mut registry = Registry::default();
        registry.apply_hook(&start(A, CWD, Some(10), None));
        registry.apply_hook(&start_from(B, CWD, Some(10), None, "clear"));
        registry.apply_hook(&start_from(B, CWD, Some(20), None, "resume"));
        registry.apply_hook(&start(C, CWD, Some(10), None));
        assert!(!registry.sessions[B].ended);
        assert_eq!(slot_of(&registry, B), Some(SlotId(0)));
        assert_eq!(slot_of(&registry, C), Some(SlotId(1)));
    }

    #[test]
    fn restart_repairs_an_ended_primary_only_with_one_live_session_and_same_audience() {
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        registry.apply_hook(&start(B, CWD, Some(20), None));
        settle(&mut registry, &mut topic);
        let dir = TempDir::new("registry-ended-primary");
        let store = RegistryStore::open(dir.path()).unwrap();
        let reload = |r: &Registry| {
            store.save(&RegistryStore::encode(r)).unwrap();
            store.load(GroupChat::UNIT).unwrap()
        };
        assert_eq!(slot_of(&reload(&registry), B), Some(SlotId(1)));
        registry.apply_hook(&end(A));
        // Healthy #2 does not move simply because #1 ended before a hub restart.
        assert_eq!(slot_of(&reload(&registry), B), Some(SlotId(1)));
        // An older hub kept the previous PID after B resumed as PID 20.
        registry.pids.insert(pid_key("box", 19), B.into());
        registry.slots[1].views[0].every_message = true;
        assert_eq!(slot_of(&reload(&registry), B), Some(SlotId(1)));
        registry.slots[1].views[0].every_message = false;
        let mut repaired = reload(&registry);
        assert!(repaired.dirty);
        assert!(repaired.agent_connected(B, 5));
        assert_eq!(slot_of(&repaired, B), Some(SlotId(0)));
        assert_eq!(repaired.slots[0].views[0].topic_id, Some(100));
        assert_eq!(repaired.slots[1].current_session, None);
        settle(&mut repaired, &mut topic);
        let again = reload(&repaired);
        assert_eq!(again.slots, repaired.slots);
    }

    #[test]
    fn clear_in_one_process_stays_in_its_slot() {
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None)); // #1
        registry.apply_hook(&start(B, CWD, Some(11), None)); // #2
        settle(&mut registry, &mut topic);
        registry.apply_hook(&end(A)); // #1 free now
        // `/clear` in B's process: SessionStart of C arrives before B's SessionEnd.
        registry.apply_hook(&start_from(C, CWD, Some(11), None, "clear"));
        assert_eq!(slot_of(&registry, C), slot_of(&registry, B));
        assert!(registry.sessions[B].ended);
        // B's late SessionEnd hands nothing on: the pid is C's now.
        registry.apply_hook(&clear_end(B));
        assert!(registry.recent_clears.is_empty());
        let jobs = settle(&mut registry, &mut topic);
        assert_eq!(separators(&jobs), ["── session cccccccc · new ──"]);
    }

    #[test]
    fn clear_end_before_start_stays_in_its_slot() {
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None)); // #1
        registry.apply_hook(&start(B, CWD, Some(11), None)); // #2
        settle(&mut registry, &mut topic);
        registry.apply_hook(&end(A)); // #1 is the first free slot
        let b_slot = slot_of(&registry, B).unwrap();

        registry.apply_hook(&clear_end(B));
        registry.apply_hook(&start_from(C, CWD, Some(11), None, "clear"));

        assert_eq!(slot_of(&registry, C), Some(b_slot));
        let jobs = settle(&mut registry, &mut topic);
        assert_eq!(separators(&jobs), ["── session cccccccc · new ──"]);
    }

    /// A worktree of [`CWD`] as Claude Code's `EnterWorktree` makes it.
    const WORKTREE: &str = r"C:\Work\Project\.claude\worktrees\tasks";

    /// TASK-093: a known session keeps its slot when its cwd moves into a
    /// worktree (compaction, resume) and back.
    #[test]
    fn a_session_that_moves_into_a_worktree_keeps_its_slot() {
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        settle(&mut registry, &mut topic);
        let slot = slot_of(&registry, A);

        registry.apply_hook(&start_from(A, WORKTREE, Some(10), None, "compact"));
        assert_eq!(slot_of(&registry, A), slot);
        assert_eq!(registry.slots.len(), 1);
        let jobs = settle(&mut registry, &mut topic);
        assert_eq!(creates(&jobs), 0);
        assert!(separators(&jobs).is_empty(), "{jobs:?}");

        registry.apply_hook(&end(A));
        registry.apply_hook(&start_from(A, WORKTREE, Some(20), None, "resume"));
        assert_eq!(slot_of(&registry, A), slot);
        assert_eq!(creates(&settle(&mut registry, &mut topic)), 0);

        registry.apply_hook(&start_from(A, CWD, Some(20), None, "compact"));
        assert_eq!(slot_of(&registry, A), slot);
        assert_eq!(registry.slots.len(), 1);
    }

    /// TASK-093: a moved session whose slot another session took gets the
    /// next ordinal of its own folder, not a slot of the worktree.
    #[test]
    fn a_moved_session_whose_slot_was_taken_gets_the_next_ordinal_of_its_own_folder() {
        let mut registry = Registry::default();
        registry.apply_hook(&start(A, CWD, Some(10), None));
        registry.apply_hook(&end(A));
        registry.apply_hook(&start(B, CWD, Some(11), None)); // #1
        registry.apply_hook(&start_from(A, WORKTREE, Some(12), None, "resume"));
        let slot = &registry.slots[slot_of(&registry, A).unwrap().0];
        assert_eq!(slot.ordinal, 2);
        assert_eq!(slot.folder_name, "Project");
        assert_eq!(slot.folder_key, folder_key(CWD));
        assert!(
            !registry
                .slots
                .iter()
                .any(|slot| slot.folder_name == "tasks")
        );
    }

    /// TASK-093: `/clear` inside a worktree stays in the process's slot, in
    /// both orders of the end and the start.
    #[test]
    fn clear_in_a_worktree_stays_in_its_slot() {
        // The start before the end.
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None)); // #1
        registry.apply_hook(&start(B, CWD, Some(11), None)); // #2
        settle(&mut registry, &mut topic);
        registry.apply_hook(&end(A)); // #1 free now
        registry.apply_hook(&start_from(C, WORKTREE, Some(11), None, "clear"));
        assert_eq!(slot_of(&registry, C), slot_of(&registry, B));
        let jobs = settle(&mut registry, &mut topic);
        assert_eq!(separators(&jobs), ["── session cccccccc · new ──"]);

        // The end before the start.
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None)); // #1
        registry.apply_hook(&start(B, CWD, Some(11), None)); // #2
        settle(&mut registry, &mut topic);
        registry.apply_hook(&end(A)); // #1 is the first free slot
        let b_slot = slot_of(&registry, B).unwrap();
        registry.apply_hook(&post(
            B,
            WORKTREE,
            HookEvent::SessionEnd {
                reason: Some("clear".into()),
                claude_pid: None,
            },
        ));
        registry.apply_hook(&start_from(C, WORKTREE, Some(11), None, "clear"));
        assert_eq!(slot_of(&registry, C), Some(b_slot));
        let jobs = settle(&mut registry, &mut topic);
        assert_eq!(separators(&jobs), ["── session cccccccc · new ──"]);
    }

    /// TASK-093: a session the hub does not know yet that starts right in a
    /// worktree gets a slot of that folder, by the usual rules.
    #[test]
    fn a_new_session_in_a_worktree_folder_gets_a_slot_of_that_folder() {
        let mut registry = Registry::default();
        registry.apply_hook(&start(A, CWD, Some(10), None));
        registry.apply_hook(&start(N, WORKTREE, Some(30), None));
        let slot = slot_of(&registry, N).unwrap();
        assert_ne!(Some(slot), slot_of(&registry, A));
        assert_eq!(registry.slots[slot.0].folder_name, "tasks");
        assert_eq!(registry.slots[slot.0].ordinal, 1);
    }

    /// TASK-093: a start of a top-level session leaves it current in its
    /// own slot alone.
    #[test]
    fn a_session_is_current_in_one_slot_only() {
        let mut registry = Registry::default();
        registry.apply_hook(&start(A, CWD, Some(10), None));
        registry.apply_hook(&start(B, r"C:\Work\Other", Some(11), None));
        registry.apply_hook(&end(B));
        let slot_a = slot_of(&registry, A).unwrap();
        let slot_b = slot_of(&registry, B).unwrap();
        // As a hub of v0.1.33 left it, with views in a private chat and
        // another group, a kept message and the archive mark.
        let other = &mut registry.slots[slot_b.0];
        other.current_session = Some(A.into());
        other.views[0].topic_id = Some(700);
        other
            .views
            .push(View::new(Chat::Private(PrivateChat::of_user(7))));
        other
            .views
            .push(View::new(Chat::Group(GroupChat::of(-1002))));
        other.buffer.messages.push_back(crate::hub::buffer::Parked {
            continuation: None,
            chat: Chat::GROUP,
            message_id: 5,
            thread_id: 700,
            text: "kept".into(),
            reply_to: None,
            quote: None,
            forwarded: false,
            file: None,
            from_name: None,
            from_username: false,
            history: None,
            mention: false,
            voice: None,
        });
        other.archived = true;
        let mut expected = other.clone();
        expected.current_session = None;

        registry.apply_hook(&start_from(A, CWD, Some(10), None, "compact"));
        // Released, nothing else of it touched: no note on a live start.
        assert_eq!(registry.slots[slot_b.0], expected);
        registry.slots[slot_b.0].archived = false;
        let holding: Vec<usize> = registry
            .slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.current_session.as_deref() == Some(A))
            .map(|(index, _)| index)
            .collect();
        assert_eq!(holding, [slot_a.0]);
        assert_eq!(registry.slots[slot_b.0].current_session, None);
        assert_eq!(registry.state(slot_b), SlotState::Dead);
        assert_eq!(
            registry.desired_title(slot_b),
            topic_title("box", "Other", 1, None)
        );
    }

    /// TASK-093: the own slot is the same host's only; a start on another
    /// host gets a slot there and releases the old one.
    #[test]
    fn a_session_on_another_host_gets_a_slot_there_and_releases_its_old_one() {
        let mut registry = Registry::default();
        registry.apply_hook(&start(A, CWD, Some(10), None));
        let old = slot_of(&registry, A).unwrap();
        let mut moved = start(A, CWD, Some(10), None);
        moved.host = "laptop".into();
        registry.apply_hook(&moved);
        let new = slot_of(&registry, A).unwrap();
        assert_ne!(new, old);
        assert_eq!(registry.slots[new.0].host, "laptop");
        assert_eq!(registry.slots[old.0].current_session, None);
    }

    /// TASK-093: the registries hub v0.1.33 itself wrote after a compaction
    /// inside a worktree (made with its code from `ed5179e`): the session's
    /// entry points at the later "tasks" slot (`split`), or, after a restart
    /// at home, at the first one (`restarted`). Both heal into the first
    /// topic, the one the user writes to; "tasks" is released and its topic
    /// told once. A healed file loads clean and is not told again.
    #[test]
    fn a_v0133_worktree_split_heals_into_the_sessions_first_topic() {
        const SPLIT: &str =
            include_str!("../../tests/fixtures/registry-v0.1.33-worktree-split.json");
        const RESTARTED: &str =
            include_str!("../../tests/fixtures/registry-v0.1.33-worktree-split-restarted.json");
        for (name, file, entry_slot) in [("split", SPLIT, 1), ("restarted", RESTARTED, 0)] {
            let raw: Registry = serde_json::from_str(file).unwrap();
            assert_eq!(raw.sessions[A].slot, Some(SlotId(entry_slot)), "{name}");
            assert!(
                raw.slots
                    .iter()
                    .all(|slot| slot.current_session.as_deref() == Some(A)),
                "{name}: the old hub's split"
            );
            let dir = TempDir::new("registry-heal-v0133");
            let store = RegistryStore::open(dir.path()).unwrap();
            store.save(file.as_bytes()).unwrap();
            let mut loaded = store.load(GroupChat::UNIT).unwrap();
            assert!(loaded.dirty, "{name}");
            assert_eq!(loaded.slots[0].folder_name, "Project");
            assert_eq!(
                loaded.slots[0].current_session.as_deref(),
                Some(A),
                "{name}"
            );
            assert_eq!(loaded.slots[1].current_session, None, "{name}");
            assert_eq!(slot_of(&loaded, A), Some(SlotId(0)), "{name}");
            assert_eq!(loaded.slots[0].views[0].pending_separator, None, "{name}");
            assert_eq!(
                loaded.slots[1].views[0].pending_separator.as_deref(),
                Some(RELEASED_NOTE),
                "{name}"
            );
            // The note goes to the "tasks" topic once, as a separator does.
            let jobs = loaded.topic_work(&Icons::default(), false);
            let notes: Vec<_> = jobs
                .iter()
                .filter_map(|job| match job {
                    TopicJob::Separator {
                        slot,
                        thread_id,
                        text,
                        ..
                    } => Some((*slot, *thread_id, text.as_str())),
                    _ => None,
                })
                .collect();
            assert_eq!(notes, [(SlotId(1), 101, RELEASED_NOTE)], "{name}");
            loaded.topic_separated(SlotId(1), Chat::GROUP, 101, RELEASED_NOTE);
            store.save(&RegistryStore::encode(&loaded)).unwrap();
            let again = store.load(GroupChat::UNIT).unwrap();
            assert!(!again.dirty, "{name}");
            assert_eq!(again.slots[1].views[0].pending_separator, None, "{name}");
            assert_eq!(again.state(SlotId(1)), SlotState::Dead, "{name}");
            // The session's next start stays in its first topic.
            let mut again = again;
            again.apply_hook(&start_from(A, WORKTREE, Some(10), None, "compact"));
            assert_eq!(slot_of(&again, A), Some(SlotId(0)), "{name}");
            assert_eq!(again.slots[1].current_session, None, "{name}");
        }
    }

    /// TASK-093: a registry with sessions current in several slots heals
    /// each into its earliest slot, wherever its entry pointed; a session
    /// current in one slot is not touched.
    #[test]
    fn a_split_registry_is_healed_at_load() {
        const D: &str = "eeeeeeee-0000-4000-8000-000000000005";
        let dir = TempDir::new("registry-heal");
        let store = RegistryStore::open(dir.path()).unwrap();
        let mut registry = store.load(GroupChat::UNIT).unwrap();
        registry.apply_hook(&start(A, CWD, Some(10), None));
        registry.apply_hook(&start(B, r"C:\Work\Other", Some(11), None));
        registry.apply_hook(&start(C, r"C:\Work\T", Some(12), None));
        registry.apply_hook(&end(C));
        registry.apply_hook(&start(D, r"C:\Work\D1", Some(13), None));
        registry.apply_hook(&start(N, r"C:\Work\D2", Some(14), None));
        registry.apply_hook(&end(N));
        let (f, b) = (
            slot_of(&registry, A).unwrap(),
            slot_of(&registry, B).unwrap(),
        );
        let (t, d1, d2) = (
            slot_of(&registry, C).unwrap(),
            slot_of(&registry, D).unwrap(),
            slot_of(&registry, N).unwrap(),
        );
        // A's entry at the later slot (as v0.1.33 leaves it), D's at a slot
        // that does not even hold it.
        registry.slots[t.0].current_session = Some(A.into());
        registry.sessions.get_mut(A).unwrap().slot = Some(t);
        registry.slots[d2.0].current_session = Some(D.into());
        registry.sessions.get_mut(D).unwrap().slot = Some(b);
        store.save(&RegistryStore::encode(&registry)).unwrap();

        let loaded = store.load(GroupChat::UNIT).unwrap();
        let current = |slot: SlotId| loaded.slots[slot.0].current_session.as_deref();
        assert_eq!(current(f), Some(A));
        assert_eq!(current(t), None);
        assert_eq!(slot_of(&loaded, A), Some(f));
        assert_eq!(current(b), Some(B));
        assert_eq!(slot_of(&loaded, B), Some(b));
        assert_eq!(current(d1), Some(D));
        assert_eq!(current(d2), None);
        assert_eq!(slot_of(&loaded, D), Some(d1));
        assert!(loaded.dirty);

        store.save(&RegistryStore::encode(&loaded)).unwrap();
        assert!(!store.load(GroupChat::UNIT).unwrap().dirty);
    }

    #[test]
    fn a_clear_hand_off_is_only_for_a_clear_start_in_time() {
        let setup = |b_end: HookPost| {
            let mut registry = Registry::default();
            let mut topic = 100;
            registry.apply_hook(&start(A, CWD, Some(10), None)); // #1
            registry.apply_hook(&start(B, CWD, Some(11), None)); // #2
            settle(&mut registry, &mut topic);
            registry.apply_hook(&end(A));
            registry.apply_hook(&b_end);
            registry
        };
        let c_ordinal =
            |registry: &Registry| registry.slots[slot_of(registry, C).unwrap().0].ordinal;

        // A plain SessionEnd hands nothing on: the first free slot.
        let mut registry = setup(end(B));
        registry.apply_hook(&start_from(C, CWD, Some(11), None, "clear"));
        assert_eq!(c_ordinal(&registry), 1);

        // Not a clear start (the pid was reused): the first free slot.
        let mut registry = setup(clear_end(B));
        registry.apply_hook(&start_from(C, CWD, Some(11), None, "startup"));
        assert_eq!(c_ordinal(&registry), 1);

        // Expired.
        let mut registry = setup(clear_end(B));
        for (_, expires) in registry.recent_clears.values_mut() {
            *expires = Instant::now();
        }
        registry.apply_hook(&start_from(C, CWD, Some(11), None, "clear"));
        assert_eq!(c_ordinal(&registry), 1);

        // In time: its own slot.
        let mut registry = setup(clear_end(B));
        registry.apply_hook(&start_from(C, CWD, Some(11), None, "clear"));
        assert_eq!(c_ordinal(&registry), 2);
    }

    #[test]
    fn nested_start_of_a_known_top_level_does_not_take_its_slot() {
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        registry.apply_hook(&start(B, r"C:\Work\Other", Some(11), None));
        settle(&mut registry, &mut topic);
        let b_slot = slot_of(&registry, B);
        registry.apply_hook(&end(B));
        settle(&mut registry, &mut topic);

        // `claude -p --resume B` from a Bash tool of A.
        let nested = registry.session_started(
            &start_from(B, r"C:\Work\Other", Some(20), Some(10), "resume"),
            Some("resume"),
            Some(20),
            Some(10),
        );
        assert_eq!(nested, SlotOrParent::Parent(slot_of(&registry, A)));
        assert_eq!(registry.sessions[B].kind, SessionKind::TopLevel);
        assert_eq!(slot_of(&registry, B), b_slot);
        assert!(
            settle(&mut registry, &mut topic).is_empty(),
            "no topic work"
        );
        registry.apply_hook(&end(B)); // the nested run ends

        registry.apply_hook(&start_from(B, r"C:\Work\Other", Some(30), None, "resume"));
        assert_eq!(registry.sessions[B].kind, SessionKind::TopLevel);
        assert_eq!(slot_of(&registry, B), b_slot);
    }

    #[test]
    fn the_end_of_a_nested_resume_of_a_live_session_does_not_end_it() {
        const OTHER: &str = r"C:\Work\Other";
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        registry.apply_hook(&start(B, OTHER, Some(20), None));
        settle(&mut registry, &mut topic);
        let b_slot = slot_of(&registry, B).unwrap();

        // `claude -p --resume B` from a Bash tool of A, then its SessionEnd.
        registry.apply_hook(&start_from(B, OTHER, Some(30), Some(10), "resume"));
        registry.apply_hook(&end_by(B, Some(30)));
        assert!(!registry.sessions[B].ended);
        assert_ne!(registry.state(b_slot), SlotState::Dead);

        // B still runs: a new session in its folder gets `#2`.
        registry.apply_hook(&start(C, OTHER, Some(50), None));
        let c_slot = slot_of(&registry, C).unwrap();
        assert_ne!(c_slot, b_slot);
        assert_eq!(registry.slots[c_slot.0].ordinal, 2);

        // B's own end still ends it.
        registry.apply_hook(&end_by(B, Some(20)));
        assert!(registry.sessions[B].ended);
    }

    #[test]
    fn the_end_of_a_nested_resume_of_the_parent_itself_does_not_end_it() {
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        settle(&mut registry, &mut topic);
        let a_slot = slot_of(&registry, A).unwrap();

        // `claude -p --resume A` from A's own Bash: the ancestor is A.
        registry.apply_hook(&start_from(A, CWD, Some(30), Some(10), "resume"));
        registry.apply_hook(&end_by(A, Some(30)));
        registry.apply_hook(&post(
            A,
            CWD,
            HookEvent::Stop {
                prompt_id: None,
                last_assistant_message: None,
                background: None,
            },
        ));
        assert!(!registry.sessions[A].ended);
        assert!(
            settle(&mut registry, &mut topic).is_empty(),
            "no icon change"
        );

        registry.apply_hook(&start(C, CWD, Some(50), None));
        assert_ne!(slot_of(&registry, C), Some(a_slot));
    }

    #[test]
    fn a_session_end_ends_a_session_whose_start_had_no_pid() {
        let mut registry = Registry::default();
        registry.apply_hook(&start(A, CWD, None, None));
        registry.apply_hook(&end_by(A, Some(10)));
        assert!(registry.sessions[A].ended);
    }

    #[test]
    fn a_reused_pid_after_a_lost_end_takes_the_first_free_slot() {
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(1), None)); // #1
        registry.apply_hook(&start(B, CWD, Some(2), None)); // #2
        settle(&mut registry, &mut topic);
        let b_slot = slot_of(&registry, B).unwrap();
        registry.apply_hook(&end(A));
        // B crashed without a SessionEnd; Windows gives pid 2 to a new claude.
        registry.apply_hook(&start(C, CWD, Some(2), None));

        assert_eq!(registry.slots[slot_of(&registry, C).unwrap().0].ordinal, 1);
        assert!(registry.sessions[B].ended);
        assert_eq!(registry.state(b_slot), SlotState::Dead);
    }

    #[test]
    fn a_start_takes_the_slot_of_a_session_whose_process_died() {
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(1), None));
        settle(&mut registry, &mut topic);
        let a_slot = slot_of(&registry, A).unwrap();
        registry.forget_recent_starts();
        // A's window was closed: no SessionEnd, pid 1 is gone.
        let followup = registry.apply_hook(&listing(start(C, CWD, Some(5), None), &[5, 9]));

        assert_eq!(followup.reaped, [A]);
        assert_eq!(followup.ended_sessions, [A]);
        assert!(registry.sessions[A].ended);
        assert!(!registry.pids.contains_key(&pid_key("box", 1)));
        assert_eq!(slot_of(&registry, C), Some(a_slot));
        assert_eq!(registry.slots[a_slot.0].ordinal, 1);
        assert_eq!(registry.slots.len(), 1, "no #2");
        assert_eq!(registry.state(a_slot), SlotState::NoChannel);
    }

    #[test]
    fn only_dead_pids_of_the_reporting_host_end_sessions() {
        const L: &str = "11111111-0000-4000-8000-000000000011";
        const R: &str = "22222222-0000-4000-8000-000000000022";
        const P: &str = "33333333-0000-4000-8000-000000000033";
        let mut registry = Registry::default();
        registry.apply_hook(&start(A, CWD, Some(1), None)); // dead
        registry.apply_hook(&start(L, CWD, Some(2), None)); // alive
        registry.apply_hook(&start(N, CWD, Some(3), Some(2))); // nested in L, dead
        registry.apply_hook(&start(P, CWD, None, None)); // no pid
        let mut far = start(R, CWD, Some(1), None); // pid 1 of another device
        far.host = "far".into();
        registry.apply_hook(&far);
        assert_eq!(
            registry.sessions[N].kind,
            SessionKind::Nested {
                parent: Some(L.into())
            }
        );
        registry.forget_recent_starts();
        let followup =
            registry.apply_hook(&listing(start(C, "/elsewhere", Some(5), None), &[2, 5]));

        let mut reaped = followup.reaped.clone();
        reaped.sort();
        assert_eq!(reaped, [A, N]);
        for (session, ended) in [
            (A, true),
            (N, true),
            (L, false),
            (P, false),
            (R, false),
            (C, false),
        ] {
            assert_eq!(registry.sessions[session].ended, ended, "{session}");
        }
        assert_eq!(
            registry.pids.get(&pid_key("far", 1)).map(String::as_str),
            Some(R)
        );
        assert_eq!(
            registry.pids.get(&pid_key("box", 2)).map(String::as_str),
            Some(L)
        );
    }

    #[test]
    fn a_start_within_the_grace_is_not_ended_by_an_older_list() {
        let mut registry = Registry::default();
        registry.apply_hook(&start(A, CWD, Some(1), None));
        // B's list was taken before A's process existed; A's start came first.
        let followup = registry.apply_hook(&listing(start(B, CWD, Some(2), None), &[2]));
        assert!(followup.reaped.is_empty());
        assert!(!registry.sessions[A].ended);
        assert_eq!(registry.slots[slot_of(&registry, B).unwrap().0].ordinal, 2);
    }

    #[test]
    fn a_list_ends_nothing_unless_it_shows_the_reporting_process() {
        let mut registry = Registry::default();
        registry.apply_hook(&start(A, CWD, Some(1), None));
        registry.forget_recent_starts();
        // No list, a list without the own pid, no own pid, a turn event.
        registry.apply_hook(&start(B, CWD, Some(2), None));
        registry.apply_hook(&listing(start(C, "/c", Some(3), None), &[2]));
        registry.apply_hook(&listing(start(N, "/n", None, None), &[2, 3]));
        let stop = post(
            B,
            CWD,
            HookEvent::Stop {
                prompt_id: None,
                last_assistant_message: None,
                background: None,
            },
        );
        registry.apply_hook(&listing(stop, &[2, 3]));
        assert!(!registry.sessions[A].ended);
        // A SessionEnd with a list does end it.
        registry.forget_recent_starts();
        let followup = registry.apply_hook(&listing(end_by(B, Some(2)), &[2, 3]));
        assert_eq!(followup.reaped, [A]);
        let mut ended = followup.ended_sessions.clone();
        ended.sort();
        assert_eq!(ended, [A, B]);
        assert!(!registry.sessions[C].ended);
    }

    #[test]
    fn a_resume_in_a_new_process_is_not_ended_by_its_own_list() {
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(1), None));
        settle(&mut registry, &mut topic);
        let a_slot = slot_of(&registry, A).unwrap();
        registry.forget_recent_starts();
        // `claude --resume A` after A's process was killed.
        let followup =
            registry.apply_hook(&listing(start_from(A, CWD, Some(7), None, "resume"), &[7]));
        assert!(followup.reaped.is_empty());
        assert!(!registry.sessions[A].ended);
        assert_eq!(slot_of(&registry, A), Some(a_slot));
        assert_eq!(registry.sessions[A].claude_pid, Some(7));
    }

    #[test]
    fn rapid_session_changes_keep_only_the_latest_separator() {
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        settle(&mut registry, &mut topic);
        registry.apply_hook(&end(A));
        registry.apply_hook(&start(B, CWD, Some(11), None));
        registry.apply_hook(&end(B));
        registry.apply_hook(&start(C, CWD, Some(12), None));

        let jobs = registry.topic_work(&Icons::default(), true);
        assert_eq!(separators(&jobs), ["── session cccccccc · new ──"]);
    }

    #[test]
    fn a_new_transcript_streams_from_its_start_and_a_resume_keeps_its_offset() {
        let mut registry = Registry::default();
        registry.apply_hook(&start("s1", "/w", Some(1), None));
        let offset = |registry: &Registry, id: &str| {
            registry.sessions[id]
                .stream
                .as_ref()
                .map(|stream| stream.offset)
        };
        assert_eq!(offset(&registry, "s1"), Some(Some(0)));
        registry
            .sessions
            .get_mut("s1")
            .unwrap()
            .stream
            .as_mut()
            .unwrap()
            .offset = Some(420);
        registry.apply_hook(&end("s1"));
        registry.apply_hook(&start_from("s1", "/w", Some(2), None, "resume"));
        assert_eq!(offset(&registry, "s1"), Some(Some(420)));
        // A resume the hub never saw starts at the end of the file.
        registry.apply_hook(&start_from("s2", "/w", Some(3), None, "resume"));
        assert_eq!(offset(&registry, "s2"), Some(None));
        // Nested runs are not streamed.
        registry.apply_hook(&start("s3", "/w", Some(4), Some(3)));
        assert_eq!(offset(&registry, "s3"), None);
        let bytes = RegistryStore::encode(&registry);
        let back: Registry = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(offset(&back, "s1"), Some(Some(420)));
    }

    #[test]
    fn a_resumed_session_returns_to_its_slot() {
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None)); // #1
        registry.apply_hook(&start(B, CWD, Some(11), None)); // #2
        settle(&mut registry, &mut topic);
        registry.apply_hook(&end(A));
        registry.apply_hook(&end(B));
        registry.apply_hook(&start_from(B, CWD, Some(12), None, "resume"));
        assert_eq!(registry.slots[slot_of(&registry, B).unwrap().0].ordinal, 2);
        // Same session again in its slot: no separator.
        assert!(separators(&settle(&mut registry, &mut topic)).is_empty());
        registry.apply_hook(&end(B));
        registry.apply_hook(&start(C, CWD, Some(13), None));
        registry.apply_hook(&end(C));
        registry.apply_hook(&start_from(B, CWD, Some(14), None, "resume"));
        // C took #1; B's #2 is free, B goes back there.
        assert_eq!(registry.slots[slot_of(&registry, B).unwrap().0].ordinal, 2);
    }

    #[test]
    fn states_map_to_icons_from_the_list() {
        let icons = Icons::default();
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        let id = slot_of(&registry, A).unwrap();
        assert_eq!(registry.state(id), SlotState::NoChannel);
        settle(&mut registry, &mut topic);
        assert!(registry.agent_connected(A, 7));
        assert_eq!(registry.state(id), SlotState::Alive);
        registry.set_waiting(A, true);
        assert_eq!(registry.state(id), SlotState::Waiting);
        registry.apply_hook(&post(
            A,
            CWD,
            HookEvent::Stop {
                prompt_id: None,
                last_assistant_message: None,
                background: None,
            },
        ));
        assert_eq!(registry.state(id), SlotState::Alive);
        registry.agent_disconnected(A, 6); // an older connection: ignored
        assert_eq!(registry.state(id), SlotState::Alive);
        registry.agent_disconnected(A, 7);
        assert_eq!(registry.state(id), SlotState::NoChannel);
        registry.apply_hook(&end(A));
        assert_eq!(registry.state(id), SlotState::Dead);
        let jobs = registry.topic_work(&icons, true);
        assert_eq!(
            jobs,
            [TopicJob::Edit {
                slot: id,
                chat: Chat::GROUP,
                thread_id: 100,
                name: None,
                icon: Some(ICON_DEAD.to_owned())
            }]
        );
    }

    #[test]
    fn icons_come_from_the_offered_set() {
        let preferred = [ICON_ALIVE, ICON_DEAD, ICON_WAITING, ICON_NO_CHANNEL].map(str::to_owned);
        let (icons, substituted) = Icons::from_offered(preferred.clone()).unwrap();
        assert_eq!(icons, Icons::default());
        assert!(substituted.is_empty());

        // The waiting and dead icons are gone: the smallest spare ids stand in.
        let offered = [
            ICON_ALIVE.to_owned(),
            ICON_NO_CHANNEL.to_owned(),
            "900".to_owned(),
            "800".to_owned(),
            "700".to_owned(),
            String::new(),
        ];
        let (icons, substituted) = Icons::from_offered(offered.clone()).unwrap();
        assert_eq!(substituted, ["dead", "waiting"]);
        assert_eq!(icons.alive.as_deref(), Some(ICON_ALIVE));
        assert_eq!(icons.dead.as_deref(), Some("700"));
        assert_eq!(icons.waiting.as_deref(), Some("800"));
        assert_eq!(icons.no_channel.as_deref(), Some(ICON_NO_CHANNEL));
        let chosen: HashSet<String> = [icons.alive, icons.dead, icons.waiting, icons.no_channel]
            .into_iter()
            .map(Option::unwrap)
            .collect();
        assert_eq!(chosen.len(), 4);
        assert!(chosen.iter().all(|id| offered.contains(id)));

        // Too few distinct usable ids: an error, never an unchecked id.
        assert_eq!(
            Icons::from_offered(["1", "2", "2", ""].map(str::to_owned)),
            Err(IconError::TooFew(2))
        );
        assert_eq!(Icons::from_offered(Vec::new()), Err(IconError::TooFew(0)));
    }

    #[test]
    fn a_gone_topic_is_replaced_exactly_once() {
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        registry.apply_hook(&start(B, CWD, Some(11), None));
        settle(&mut registry, &mut topic); // topics 100 and 101
        let id = slot_of(&registry, A).unwrap();
        registry.topic_invalid(id, Chat::GROUP, 100);
        registry.topic_invalid(id, Chat::GROUP, 100); // a second failure report of the same topic
        let jobs = registry.topic_work(&Icons::default(), true);
        assert_eq!(creates(&jobs), 1);
        registry.topic_created(id, Chat::GROUP, 200, "x", None);
        registry.topic_invalid(id, Chat::GROUP, 100); // late report of the old topic
        assert_eq!(registry.slots[id.0].views[0].topic_id, Some(200));
        assert_eq!(creates(&registry.topic_work(&Icons::default(), true)), 0);
        // The other slot keeps its topic.
        assert_eq!(
            registry.slots[slot_of(&registry, B).unwrap().0].views[0].topic_id,
            Some(101)
        );
    }

    #[test]
    fn a_late_gone_report_during_a_replacement_changes_nothing() {
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        settle(&mut registry, &mut topic);
        let id = slot_of(&registry, A).unwrap();
        // `/clear`: a separator and a title edit are both due.
        registry.apply_hook(&start_from(B, CWD, Some(10), None, "clear"));
        let jobs = registry.topic_work(&Icons::default(), true);
        assert_eq!(jobs.len(), 1, "one call per slot: {jobs:?}");
        assert_eq!(separators(&jobs).len(), 1);
        registry.topic_invalid(id, Chat::GROUP, 100);
        let jobs = registry.topic_work(&Icons::default(), true);
        assert_eq!(creates(&jobs), 1);
        // Late reports about topic 100 while the replacement is in flight.
        registry.topic_invalid(id, Chat::GROUP, 100);
        registry.topic_edited(id, Chat::GROUP, 100, Some("x"), None);
        registry.topic_separated(id, Chat::GROUP, 100, "x");
        assert!(registry.slots[id.0].views[0].busy);
        assert!(registry.topic_work(&Icons::default(), true).is_empty());
        registry.topic_created(id, Chat::GROUP, 200, "y", None);
        let mut total = 1;
        for _ in 0..3 {
            total += creates(&settle(&mut registry, &mut topic));
        }
        assert_eq!(total, 1);
        assert_eq!(registry.slots[id.0].views[0].topic_id, Some(200));
    }

    #[test]
    fn a_separator_stays_pending_until_it_is_delivered() {
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        settle(&mut registry, &mut topic);
        registry.apply_hook(&end(A));
        settle(&mut registry, &mut topic);
        registry.apply_hook(&start(B, CWD, Some(11), None));
        let id = slot_of(&registry, B).unwrap();
        let text = "── session bbbbbbbb · new ──";
        let jobs = registry.topic_work(&Icons::default(), true);
        assert_eq!(separators(&jobs), [text]);
        assert_eq!(jobs.len(), 1, "the edit waits for the separator: {jobs:?}");
        // In flight, it is still what a save writes.
        assert_eq!(
            registry.slots[id.0].views[0].pending_separator.as_deref(),
            Some(text)
        );
        assert!(registry.topic_work(&Icons::default(), true).is_empty());
        // Refused: kept, not repeated until the retry.
        registry.topic_failed(id, Chat::GROUP, Some(100), &Icons::default());
        assert_eq!(
            registry.slots[id.0].views[0].pending_separator.as_deref(),
            Some(text)
        );
        assert!(registry.topic_work(&Icons::default(), true).is_empty());
        registry.retry_failed();
        let jobs = registry.topic_work(&Icons::default(), true);
        assert_eq!(separators(&jobs), [text]);
        registry.topic_separated(id, Chat::GROUP, 100, text);
        assert_eq!(registry.slots[id.0].views[0].pending_separator, None);
        let jobs = registry.topic_work(&Icons::default(), true);
        assert!(separators(&jobs).is_empty());
        assert!(
            matches!(&jobs[..], [TopicJob::Edit { name: Some(name), .. }] if name == "[box] Project · bbbbbbbb")
        );
    }

    #[test]
    fn a_failed_call_is_not_repeated_until_retry() {
        let mut registry = Registry::default();
        registry.apply_hook(&start(A, CWD, Some(10), None));
        let jobs = registry.topic_work(&Icons::default(), true);
        let TopicJob::Create { slot, .. } = jobs[0].clone() else {
            panic!("create expected");
        };
        assert!(
            registry.topic_work(&Icons::default(), true).is_empty(),
            "busy"
        );
        registry.topic_failed(slot, Chat::GROUP, None, &Icons::default());
        assert!(registry.topic_work(&Icons::default(), true).is_empty());
        registry.retry_failed();
        assert_eq!(creates(&registry.topic_work(&Icons::default(), true)), 1);
    }

    #[test]
    fn edits_wait_for_the_grace_but_creations_do_not() {
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        settle(&mut registry, &mut topic);
        registry.apply_hook(&end(A));
        assert!(registry.topic_work(&Icons::default(), false).is_empty());
        registry.apply_hook(&start(B, CWD, Some(11), None));
        registry.apply_hook(&start(C, CWD, Some(12), None));
        let jobs = registry.topic_work(&Icons::default(), false);
        // The separator for B and the topic for C, no edit.
        assert_eq!(separators(&jobs).len(), 1);
        assert_eq!(creates(&jobs), 1);
        assert_eq!(jobs.len(), 2);
    }

    #[test]
    fn a_hook_only_session_is_bound_by_its_agent_later() {
        let mut registry = Registry::default();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        let jobs = settle(&mut registry, &mut topic);
        assert!(
            matches!(&jobs[0], TopicJob::Create { icon, .. } if icon.as_deref() == Some(ICON_NO_CHANNEL))
        );
        assert!(registry.agent_connected(A, 1));
        let jobs = settle(&mut registry, &mut topic);
        assert_eq!(creates(&jobs), 0);
        assert_eq!(registry.slots.len(), 1);
        // An agent of an unknown session is not adopted.
        assert!(!registry.agent_connected(B, 2));
        assert!(!registry.sessions.contains_key(B));
        assert!(registry.topic_work(&Icons::default(), true).is_empty());
    }

    #[test]
    fn prompt_hooks_of_an_unknown_session_create_nothing() {
        let mut registry = Registry::default();
        for event in [
            HookEvent::UserPromptSubmit { prompt_id: None },
            HookEvent::Stop {
                prompt_id: None,
                last_assistant_message: None,
                background: None,
            },
        ] {
            let followup = registry.apply_hook(&post(A, CWD, event));
            assert_eq!(followup, Followup::default());
        }
        assert!(registry.sessions.is_empty());
        assert!(registry.slots.is_empty());
        assert!(registry.topic_work(&Icons::default(), true).is_empty());
        // Known and top-level: the prompt hook asks for the title once.
        registry.apply_hook(&start(A, CWD, Some(10), None));
        let followup = registry.apply_hook(&post(
            A,
            CWD,
            HookEvent::UserPromptSubmit { prompt_id: None },
        ));
        assert_eq!(
            followup.read_title,
            Some((A.to_owned(), format!("/t/{A}.jsonl")))
        );
        registry.set_title(A, "t");
        let followup = registry.apply_hook(&post(
            A,
            CWD,
            HookEvent::Stop {
                prompt_id: None,
                last_assistant_message: None,
                background: None,
            },
        ));
        assert_eq!(followup.read_title, None);
        // SessionEnd of an unknown session creates nothing.
        registry.apply_hook(&end(B));
        assert!(!registry.sessions.contains_key(B));
    }

    #[test]
    fn old_ended_sessions_are_pruned_but_current_ones_stay() {
        let mut registry = Registry::default();
        let reader = PrivateChat::of_user(7);
        registry.register_reader(reader);
        registry.apply_hook(&start(A, CWD, Some(1), None));
        assert!(registry.unread_stamp(reader, A).is_some());
        registry.apply_hook(&end(A));
        for i in 0..MAX_SESSIONS + 5 {
            let session = format!("s{i:05}");
            registry.apply_hook(&start(&session, CWD, Some(1000 + i as u32), None));
            registry.apply_hook(&end(&session));
        }
        assert!(registry.sessions.len() <= MAX_SESSIONS);
        let current = registry.slots[0].current_session.clone().unwrap();
        assert!(registry.sessions.contains_key(&current));
        assert!(!registry.sessions.contains_key(A));
        assert!(registry.unread_stamp(reader, &current).is_some());
        assert!(registry.valid_readers(), "no orphaned unread indexes");
    }

    #[test]
    fn saves_are_atomic_and_round_trip() {
        let dir = TempDir::new("registry-store");
        let store = RegistryStore::open(dir.path()).unwrap();
        // TASK-069: a new registry has the record of its default group.
        let fresh = || {
            let mut registry = Registry::default();
            registry.adopt_default_group(GroupChat::UNIT);
            registry
        };
        let empty = store.load(GroupChat::UNIT).unwrap();
        assert!(empty.dirty, "the default group's record is written");
        assert_eq!(empty, fresh());
        let mut registry = fresh();
        let mut topic = 100;
        registry.apply_hook(&start(A, CWD, Some(10), None));
        settle(&mut registry, &mut topic);
        store.save(&RegistryStore::encode(&registry)).unwrap();

        // An interrupted save: the temp file was written (or half written),
        // the rename never happened. The previous file is what loads.
        std::fs::write(
            dir.path().join(TEMP_NAME),
            b"{\"version\":1,\"slots\":[{\"ho",
        )
        .unwrap();
        let mut loaded = store.load(GroupChat::UNIT).unwrap();
        loaded.dirty = registry.dirty;
        assert!(loaded.recent_starts.is_empty(), "never saved");
        loaded.recent_starts.clone_from(&registry.recent_starts);
        assert_eq!(loaded, registry);
        assert_eq!(loaded.slots[0].views[0].topic_id, Some(100));

        store.save(&RegistryStore::encode(&fresh())).unwrap();
        let loaded = store.load(GroupChat::UNIT).unwrap();
        assert!(!loaded.dirty, "nothing to write");
        assert_eq!(
            loaded,
            Registry {
                dirty: false,
                ..fresh()
            }
        );
        assert!(!dir.path().join(TEMP_NAME).exists());
    }

    #[test]
    fn a_restart_forgets_connections_but_keeps_slots() {
        let dir = TempDir::new("registry-restart");
        let store = RegistryStore::open(dir.path()).unwrap();
        let mut registry = Registry::default();
        registry.apply_hook(&start(A, CWD, Some(10), None));
        registry.agent_connected(A, 3);
        registry.set_waiting(A, true);
        registry.slots[0].views[0].busy = true;
        store.save(&RegistryStore::encode(&registry)).unwrap();
        let loaded = store.load(GroupChat::UNIT).unwrap();
        assert_eq!(loaded.sessions[A].agent, None);
        assert!(!loaded.sessions[A].waiting);
        assert!(!loaded.slots[0].views[0].busy);
        assert_eq!(loaded.state(SlotId(0)), SlotState::NoChannel);
    }

    #[test]
    fn a_slot_buffer_survives_a_restart_and_an_older_file_loads_without_one() {
        use crate::hub::buffer::{Parked, ResumeNote};
        let dir = TempDir::new("registry-buffer");
        let store = RegistryStore::open(dir.path()).unwrap();
        let mut registry = Registry::default();
        registry.apply_hook(&start(A, CWD, Some(10), None));
        registry.apply_hook(&start(B, CWD, Some(11), None));
        // An idle buffer is not written: the file looks like a TASK-011 one.
        let idle = String::from_utf8(RegistryStore::encode(&registry)).unwrap();
        assert!(!idle.contains("\"buffer\""), "{idle}");
        std::fs::write(dir.path().join(FILE_NAME), &idle).unwrap();
        assert!(
            store
                .load(GroupChat::UNIT)
                .unwrap()
                .slots
                .iter()
                .all(|slot| slot.buffer.is_idle())
        );

        let buffer = &mut registry.slots[0].buffer;
        buffer.push(
            Parked {
                continuation: None,
                chat: Chat::GROUP,
                message_id: 5,
                thread_id: 100,
                text: "kept".into(),
                reply_to: Some(4),
                quote: None,
                forwarded: false,
                file: None,
                from_name: None,
                from_username: false,
                history: None,
                mention: false,
                voice: None,
            },
            false,
        );
        buffer.overflow_told = true;
        buffer.resume = Some(ResumeNote {
            session: A.into(),
            number: 1,
            message: Some(MessageKey::new(Chat::GROUP, 900)),
        });
        store.save(&RegistryStore::encode(&registry)).unwrap();
        let loaded = store.load(GroupChat::UNIT).unwrap();
        assert_eq!(loaded.slots[0].buffer, registry.slots[0].buffer);
        assert!(loaded.slots[1].buffer.is_idle());
    }

    #[test]
    fn a_broken_or_foreign_file_refuses_to_load_without_quoting_it() {
        let dir = TempDir::new("registry-broken");
        let store = RegistryStore::open(dir.path()).unwrap();
        let secret_path = r"C:\Users\private-name\dev";
        std::fs::write(
            dir.path().join(FILE_NAME),
            format!(
                "{{\"version\":1,\"slots\":\"{}",
                secret_path.replace('\\', "\\\\")
            ),
        )
        .unwrap();
        let error = store.load(GroupChat::UNIT).unwrap_err();
        assert!(matches!(error, LoadError::Invalid));
        assert!(!error.to_string().contains("private-name"));
        // TASK-074: version 4 is this hub's too; 5 is a later hub's.
        std::fs::write(dir.path().join(FILE_NAME), b"{\"version\":5}").unwrap();
        assert!(matches!(
            store.load(GroupChat::UNIT),
            Err(LoadError::Version(5))
        ));
        std::fs::write(
            dir.path().join(FILE_NAME),
            b"{\"version\":1,\"sessions\":{\"s\":{\"host\":\"h\",\"kind\":{\"kind\":\"top_level\"},\"slot\":3}}}",
        )
        .unwrap();
        assert!(matches!(
            store.load(GroupChat::UNIT),
            Err(LoadError::Invalid)
        ));
    }

    #[test]
    fn duplicate_topic_ids_and_slot_identities_refuse_to_load() {
        let dir = TempDir::new("registry-duplicates");
        let store = RegistryStore::open(dir.path()).unwrap();
        let mut registry = Registry::default();
        registry.apply_hook(&start(A, CWD, Some(10), None));
        registry.apply_hook(&start(B, CWD, Some(11), None));
        registry.slots[0].views[0].topic_id = Some(100);
        registry.slots[1].views[0].topic_id = Some(100);
        store.save(&RegistryStore::encode(&registry)).unwrap();
        assert!(matches!(
            store.load(GroupChat::UNIT),
            Err(LoadError::Invalid)
        ));

        registry.slots[1].views[0].topic_id = Some(101);
        registry.slots[1].ordinal = registry.slots[0].ordinal;
        store.save(&RegistryStore::encode(&registry)).unwrap();
        assert!(matches!(
            store.load(GroupChat::UNIT),
            Err(LoadError::Invalid)
        ));
    }

    /// The `registry.json` the v0.1.12 encoder wrote for a registry that
    /// uses every stored topic and message id (TASK-061 planner, generated on
    /// main b0457d0).
    const V1: &str = include_str!("../../tests/fixtures/registry-v0.1.12.json");

    /// TASK-061: a v0.1.12 file loads into group views and group message
    /// keys, is marked for saving, saves as version 3 (TASK-069: through
    /// version 2, its groups the default one) without the old keys and
    /// loads again unchanged.
    #[test]
    fn a_v0_1_12_registry_migrates_into_group_views() {
        let dir = TempDir::new("registry-v1");
        std::fs::write(dir.path().join(FILE_NAME), V1).unwrap();
        let store = RegistryStore::open(dir.path()).unwrap();
        let loaded = store.load(GroupChat::UNIT).unwrap();
        assert!(loaded.dirty, "written as version 3 at once");
        // The old file stays, byte for byte, for a rollback.
        let copy = dir.path().join(V1_COPY_NAME);
        assert_eq!(std::fs::read(&copy).unwrap(), V1.as_bytes());
        assert!(!dir.path().join(V1_COPY_TEMP_NAME).exists());
        assert_eq!(
            std::fs::read(dir.path().join(FILE_NAME)).unwrap(),
            V1.as_bytes()
        );
        assert_eq!(loaded.version, 3);
        assert!(
            !dir.path().join(V2_COPY_NAME).exists(),
            "only the version 1 file is kept"
        );
        let group = |id| MessageKey::new(Chat::GROUP, id);
        let topic = |id| Place::topic(Chat::GROUP, id);

        let views = &loaded.slots[0].views;
        assert_eq!(views.len(), 1);
        let view = &views[0];
        assert_eq!(view.chat, Chat::GROUP);
        assert_eq!(view.place(), Some(topic(100)));
        assert_eq!(
            view.applied_title.as_deref(),
            Some("[box] Project · aaaaaaaa")
        );
        assert_eq!(view.applied_icon.as_deref(), Some(ICON_NO_CHANNEL));
        assert_eq!(view.status_message(), Some(group(500)));
        assert!(view.status.is_some_and(|status| status.pinned));
        assert_eq!(view.pending_separator, None);
        let second = &loaded.slots[1].views[0];
        assert_eq!(second.place(), Some(topic(101)));
        assert_eq!(
            second.pending_separator.as_deref(),
            Some("── session bbbbbbbb · resumed ──")
        );
        assert_eq!(loaded.slots[2].views, [View::new(Chat::GROUP)]);
        assert_eq!(loaded.place(SlotId(1)), Some(topic(101)));
        assert_eq!(loaded.slot_by_topic(topic(101)), Some(SlotId(1)));

        let buffer = &loaded.slots[0].buffer;
        assert_eq!(buffer.messages.len(), 2);
        assert_eq!(buffer.messages[0].key(), group(7));
        assert_eq!(buffer.messages[0].place(), topic(100));
        assert_eq!(buffer.messages[0].reply_to, Some(6));
        assert!(buffer.messages[1].file.is_some());
        assert!(buffer.queued_told);
        let resume = buffer.resume.as_ref().unwrap();
        assert_eq!((resume.number, resume.message), (1, Some(group(900))));

        let stream = loaded.sessions[A].stream.as_ref().unwrap();
        assert_eq!(stream.offset, Some(4096));
        assert_eq!(stream.calls.len(), 1);
        assert_eq!(stream.receipts, [group(5), group(8)]);
        assert_eq!(stream.parts, [(group(8), vec![group(6), group(7)])]);
        let nested = loaded.sessions["dddddddd-0000-4000-8000-000000000009"]
            .block
            .as_ref()
            .unwrap();
        assert_eq!(nested.place, Some(topic(100)));
        assert_eq!(nested.message(), Some(group(502)));
        let agent = &loaded.subagents["a1"].block;
        assert_eq!(agent.message(), Some(group(501)));
        assert_eq!(agent.pending.as_deref(), Some("↳ Explore a1: look\ndone"));
        assert_eq!(loaded.subagent_of_message(topic(100), 501, A), Some("a1"));
        assert_eq!(loaded.pids.len(), 4);

        store.save(&RegistryStore::encode(&loaded)).unwrap();
        let text = std::fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["version"], 3);
        for old in [
            "topic_id",
            "applied_title",
            "applied_icon",
            "pending_separator",
            "status",
        ] {
            assert!(value["slots"][0].get(old).is_none(), "{old} left the slot");
        }
        assert_eq!(
            value["slots"][0]["views"][0]["chat"],
            serde_json::json!({ "group": 0 })
        );
        assert!(
            value["subagents"]["a1"]["block"].get("thread_id").is_none(),
            "{text}"
        );
        std::fs::remove_file(&copy).unwrap();
        let again = store.load(GroupChat::UNIT).unwrap();
        assert!(!again.dirty, "a version 3 file is not written again");
        assert!(!copy.exists(), "only a version 1 file is kept");
        assert_eq!(again.slots, loaded.slots);
        assert_eq!(again.sessions, loaded.sessions);
        assert_eq!(again.subagents, loaded.subagents);
    }

    /// A version 1 file of another shape is refused, never half migrated;
    /// so is a slot without a view or with two views of one chat.
    #[test]
    fn a_broken_old_file_or_a_slot_without_one_view_per_chat_is_refused() {
        let dir = TempDir::new("registry-v1-broken");
        let store = RegistryStore::open(dir.path()).unwrap();
        // A checkout with core.autocrlf gives the fixture CRLF line ends.
        let v1 = V1.replace("\r\n", "\n");
        let parts = v1.replacen("[\n            8,\n            [", "[\n            [", 1);
        assert_ne!(parts, v1);
        for text in [parts, v1.replacen("\"slots\": [", "\"slots\": [7, ", 1)] {
            std::fs::write(dir.path().join(FILE_NAME), text).unwrap();
            assert!(matches!(
                store.load(GroupChat::UNIT),
                Err(LoadError::Invalid)
            ));
        }
        assert!(
            !dir.path().join(V1_COPY_NAME).exists(),
            "a file that is not migrated is not kept"
        );
        let mut registry = Registry::default();
        registry.apply_hook(&start(A, CWD, Some(10), None));
        registry.slots[0].views.clear();
        store.save(&RegistryStore::encode(&registry)).unwrap();
        assert!(matches!(
            store.load(GroupChat::UNIT),
            Err(LoadError::Invalid)
        ));
        registry.slots[0].views = vec![View::new(Chat::GROUP), View::new(Chat::GROUP)];
        store.save(&RegistryStore::encode(&registry)).unwrap();
        assert!(matches!(
            store.load(GroupChat::UNIT),
            Err(LoadError::Invalid)
        ));
    }

    /// TASK-061: a version 1 file that cannot be kept for a rollback is not
    /// migrated: the hub does not start, `registry.json` stays as it was.
    #[test]
    fn a_v1_file_that_cannot_be_kept_is_not_migrated() {
        let dir = TempDir::new("registry-v1-keep");
        std::fs::write(dir.path().join(FILE_NAME), V1).unwrap();
        // A folder in the copy's place: the rename onto it fails everywhere.
        std::fs::create_dir_all(dir.path().join(V1_COPY_NAME).join("x")).unwrap();
        let store = RegistryStore::open(dir.path()).unwrap();
        assert!(matches!(
            store.load(GroupChat::UNIT),
            Err(LoadError::KeepV1(_))
        ));
        assert_eq!(
            std::fs::read(dir.path().join(FILE_NAME)).unwrap(),
            V1.as_bytes()
        );
        // The next start, with the way cleared, migrates and keeps the copy.
        std::fs::remove_dir_all(dir.path().join(V1_COPY_NAME)).unwrap();
        assert!(store.load(GroupChat::UNIT).unwrap().dirty);
        assert_eq!(
            std::fs::read(dir.path().join(V1_COPY_NAME)).unwrap(),
            V1.as_bytes()
        );
    }

    /// TASK-061: topic ids are numbered per chat. The same id in the group
    /// and in a private chat is two topics: each finds its own slot, both
    /// load, and a topic result of one chat never touches the other's view.
    #[test]
    fn one_topic_id_in_two_chats_is_two_topics() {
        use crate::hub::chat::PrivateChat;
        let private = Chat::Private(PrivateChat::of_user(7_319_402_518));
        let dir = TempDir::new("registry-two-chats");
        let store = RegistryStore::open(dir.path()).unwrap();
        let mut registry = Registry::default();
        registry.apply_hook(&start(A, CWD, Some(10), None));
        registry.apply_hook(&start(B, CWD, Some(11), None));
        registry.slots[1].views.push(View::new(private));
        registry.topic_created(SlotId(0), Chat::GROUP, 100, "a", None);
        registry.topic_created(SlotId(1), private, 100, "b", None);
        assert_eq!(
            registry.slot_by_topic(Place::topic(Chat::GROUP, 100)),
            Some(SlotId(0))
        );
        assert_eq!(
            registry.slot_by_topic(Place::topic(private, 100)),
            Some(SlotId(1))
        );
        assert_eq!(registry.slot_by_topic(Place::new(private, None)), None);
        // A gone report of the private topic 100 leaves the group's alone.
        registry.topic_invalid(SlotId(0), private, 100);
        assert_eq!(registry.slots[0].views[0].topic_id, Some(100));
        registry.topic_invalid(SlotId(1), Chat::GROUP, 100);
        assert_eq!(registry.slots[1].views[1].topic_id, Some(100));
        store.save(&RegistryStore::encode(&registry)).unwrap();
        let loaded = store.load(GroupChat::UNIT).unwrap();
        assert_eq!(
            loaded.slots[1].views[1].place(),
            Some(Place::topic(private, 100))
        );
    }

    /// TASK-077: the mention mode fields of a group view are saved only when
    /// set and load back; a view without them loads as before; a replaced
    /// group topic keeps the owner's mode but not the old topic's backlog.
    #[test]
    fn a_group_views_mention_fields_round_trip_and_survive_a_new_topic_by_mode_only() {
        let dir = TempDir::new("registry-mentions");
        let store = RegistryStore::open(dir.path()).unwrap();
        let mut registry = Registry::default();
        registry.apply_hook(&start(A, CWD, Some(10), None));
        registry.topic_created(SlotId(0), Chat::GROUP, 100, "a", None);
        let plain = serde_json::to_string(&registry.slots[0].views[0]).unwrap();
        for key in ["backlog", "every_message", "mention_told"] {
            assert!(!plain.contains(key), "{plain}");
        }
        let view = registry.slots[0].view_mut(Chat::GROUP).unwrap();
        view.backlog.push("Анна: a".into());
        view.every_message = true;
        view.mention_told = true;
        store.save(&RegistryStore::encode(&registry)).unwrap();
        let loaded = store.load(GroupChat::UNIT).unwrap();
        let view = &loaded.slots[0].views[0];
        assert_eq!(view.backlog.parts, ["Анна: a"]);
        assert!(view.every_message && view.mention_told);
        registry.topic_invalid(SlotId(0), Chat::GROUP, 100);
        let view = &registry.slots[0].views[0];
        assert_eq!(view.topic_id, None);
        assert!(view.every_message, "the mode stays");
        assert!(view.backlog.is_empty() && !view.mention_told);
    }

    /// Code review F2 (repro R1): a new session in a shared slot keeps a
    /// share line that has not reached the new group topic yet before its
    /// separator, and a line on its way when the session came is posted
    /// once.
    #[test]
    fn an_unsent_share_line_survives_a_new_session() {
        let line = share_line("Анна");
        let separator_b = separator(B, false);
        // Its first try failed: it waits for the retry tick.
        let (mut registry, slot, _) = private_slot();
        registry.share(slot, Chat::GROUP, line.clone());
        registry.topic_created(slot, Chat::GROUP, 100, "t", None);
        assert!(registry.separator_job(slot, Chat::GROUP).is_some());
        registry.topic_failed(slot, Chat::GROUP, Some(100), &Icons::default());
        registry.apply_hook(&end(A));
        registry.apply_hook(&start(B, CWD, Some(2), None));
        assert_eq!(slot_of(&registry, B), Some(slot));
        let joined = format!("{line}\n{separator_b}");
        assert_eq!(
            registry.slots[slot.0].views[1].pending_separator.as_deref(),
            Some(joined.as_str())
        );
        assert_eq!(
            registry.slots[slot.0].views[0].pending_separator.as_deref(),
            Some(separator_b.as_str()),
            "the private topic gets the separator alone"
        );
        registry.retry_failed();
        let jobs = registry.topic_work(&Icons::default(), true);
        assert!(
            jobs.iter().any(|job| matches!(job,
                TopicJob::Separator { chat: Chat::GROUP, text, .. } if *text == joined)),
            "{jobs:?}"
        );
        registry.topic_separated(slot, Chat::GROUP, 100, &joined);
        assert_eq!(registry.slots[slot.0].views[1].pending_separator, None);

        // On its way when the session came: only the separator is left.
        for sent in [line.clone(), format!("{line}\n{}", separator(C, false))] {
            let (mut registry, slot, _) = private_slot();
            registry.share(slot, Chat::GROUP, line.clone());
            registry.topic_created(slot, Chat::GROUP, 100, "t", None);
            registry.slots[slot.0].views[1].pending_separator = Some(sent.clone());
            assert!(registry.separator_job(slot, Chat::GROUP).is_some());
            registry.apply_hook(&end(A));
            registry.apply_hook(&start(B, CWD, Some(2), None));
            assert_eq!(
                registry.slots[slot.0].views[1].pending_separator.as_deref(),
                Some(joined.as_str())
            );
            registry.topic_separated(slot, Chat::GROUP, 100, &sent);
            assert_eq!(
                registry.slots[slot.0].views[1].pending_separator.as_deref(),
                Some(separator_b.as_str()),
                "sent {sent:?}"
            );
        }
    }

    /// Code review F3 (repro R2): a share that adopts a fallback group view
    /// while its session separator is on its way posts that separator once;
    /// only the share line is left.
    #[test]
    fn an_adopted_separator_on_its_way_is_posted_once() {
        let (mut registry, slot, _) = private_slot();
        assert!(registry.add_view(slot, Chat::GROUP));
        registry.slots[slot.0].views[1].fallback = true;
        registry.topic_created(slot, Chat::GROUP, 100, "t", None);
        let separator = separator(B, false);
        registry.slots[slot.0].views[1].pending_separator = Some(separator.clone());
        let jobs = registry.topic_work(&Icons::default(), true);
        assert!(
            jobs.iter().any(|job| matches!(job,
                TopicJob::Separator { chat: Chat::GROUP, text, .. } if *text == separator)),
            "{jobs:?}"
        );
        let line = share_line("Анна");
        assert_eq!(
            registry.share(slot, Chat::GROUP, line.clone()),
            Some(Shared::Adopted)
        );
        registry.topic_separated(slot, Chat::GROUP, 100, &separator);
        assert_eq!(
            registry.slots[slot.0].views[1].pending_separator,
            Some(line)
        );
    }

    #[test]
    fn only_what_was_not_sent_of_a_separator_stays() {
        assert_eq!(unsent("a", "a"), None);
        assert_eq!(unsent("a\nb", "a\nb"), None);
        assert_eq!(unsent("a\nb", "a").as_deref(), Some("b"));
        assert_eq!(unsent("a\nb", "b").as_deref(), Some("a"));
        assert_eq!(unsent("a\nb", "a\nc").as_deref(), Some("b"));
        assert_eq!(unsent("a", "b").as_deref(), Some("a"), "stale: kept");
    }

    /// Code review F4 (repro R4): the failure of a topic call of a group
    /// view that was unshared lands on nothing when the slot is shared
    /// again meanwhile: the new view's create in flight stays the only one.
    #[test]
    fn a_stale_failure_of_an_unshared_view_leaves_the_new_create_alone() {
        let (mut registry, slot, _) = private_slot();
        registry.share(slot, Chat::GROUP, share_line("Анна"));
        registry.topic_created(slot, Chat::GROUP, 100, "t", None);
        registry.slots[slot.0].views[1].pending_separator = None;
        // A rename of the group topic goes out.
        registry.slots[slot.0].views[1].applied_title = Some("old".into());
        let jobs = registry.topic_work(&Icons::default(), true);
        assert!(
            jobs.iter().any(|job| matches!(
                job,
                TopicJob::Edit {
                    chat: Chat::GROUP,
                    ..
                }
            )),
            "{jobs:?}"
        );
        // Unshared and shared again while it is on its way.
        assert_eq!(registry.unshare(slot, Chat::GROUP), Unshared::Removed);
        assert_eq!(
            registry.share(slot, Chat::GROUP, share_line("Анна")),
            Some(Shared::Added)
        );
        let creates = |jobs: &[TopicJob]| {
            jobs.iter()
                .filter(|job| {
                    matches!(
                        job,
                        TopicJob::Create {
                            chat: Chat::GROUP,
                            ..
                        }
                    )
                })
                .count()
        };
        assert_eq!(creates(&registry.topic_work(&Icons::default(), true)), 1);
        // The old rename fails (not "topic gone").
        registry.topic_failed(slot, Chat::GROUP, Some(100), &Icons::default());
        registry.retry_failed();
        assert_eq!(
            creates(&registry.topic_work(&Icons::default(), true)),
            0,
            "a second createForumTopic while the first is on its way"
        );
        // The new create's own failure still counts.
        registry.topic_failed(slot, Chat::GROUP, None, &Icons::default());
        assert_eq!(creates(&registry.topic_work(&Icons::default(), true)), 0);
        registry.retry_failed();
        assert_eq!(creates(&registry.topic_work(&Icons::default(), true)), 1);
    }

    /// The `registry.json` the v0.1.22 encoder wrote for a registry with a
    /// chat in every place one is stored (TASK-069 step 1, generated on
    /// v0.1.22 44875f5 before `Chat` changed).
    const V2: &str = include_str!("../../tests/fixtures/registry-v0.1.22.json");

    /// TASK-069: a v0.1.22 file migrates into version 3: every stored chat
    /// `"group"` becomes the default group with its id, nothing else
    /// changes, the old bytes are kept as `registry.v2.json` before
    /// anything is written, and the saved file loads without a change.
    #[test]
    fn a_v0_1_22_registry_migrates_into_version_3() {
        const ID: i64 = -100_777;
        let default = GroupChat::of(ID);
        let dir = TempDir::new("registry-v2");
        std::fs::write(dir.path().join(FILE_NAME), V2).unwrap();
        let store = RegistryStore::open(dir.path()).unwrap();
        let loaded = store.load(default).unwrap();
        assert!(loaded.dirty, "written as version 3 at once");
        assert_eq!(loaded.version, 3);
        assert_eq!(loaded.default_group, default);
        assert_eq!(
            std::fs::read(dir.path().join(V2_COPY_NAME)).unwrap(),
            V2.as_bytes()
        );
        assert!(!dir.path().join(V2_COPY_TEMP_NAME).exists());
        assert!(!dir.path().join(V1_COPY_NAME).exists());
        assert_eq!(
            std::fs::read(dir.path().join(FILE_NAME)).unwrap(),
            V2.as_bytes(),
            "not written by the load"
        );
        assert_eq!(
            loaded.groups,
            [Group {
                chat: default,
                title: None,
                ready: true,
                can_delete: false,
                left: false,
            }]
        );

        let group = Chat::Group(default);
        let views = &loaded.slots[0].views;
        assert_eq!(views[1].chat, group);
        assert!(views[1].every_message && views[1].mention_told);
        assert_eq!(views[1].backlog.parts.len(), 2);
        assert_eq!(views[1].backlog.dropped, 1);
        assert_eq!(views[1].status_message(), Some(MessageKey::new(group, 500)));
        assert!(loaded.slots[1].views[1].fallback);
        assert_eq!(loaded.slots[2].views[0].chat, group);
        let buffer = &loaded.slots[0].buffer;
        assert!(buffer.messages.iter().all(|parked| parked.chat == group));
        assert!(buffer.messages[1].pending());
        assert_eq!(
            buffer.resume.as_ref().and_then(|note| note.message),
            Some(MessageKey::new(group, 900))
        );
        let stream = loaded.sessions[A].stream.as_ref().unwrap();
        assert_eq!(stream.receipts[0], MessageKey::new(group, 5));
        assert!(stream.receipts[1].chat.is_private());
        assert_eq!(stream.parts[0].1[1], MessageKey::new(group, 4));
        assert_eq!(
            loaded.sessions[N].block.as_ref().unwrap().message(),
            Some(MessageKey::new(group, 502))
        );
        assert_eq!(
            loaded.subagents["a1"].block.message(),
            Some(MessageKey::new(group, 501))
        );
        assert!(loaded.twins.iter().all(|link| link.twin.chat == group));
        assert_eq!(loaded.unshared[0].place, Place::topic(group, 103));
        let person = &loaded.people[0];
        assert_eq!(
            person.settings.history,
            crate::hub::menu::HistoryLimit::Long
        );
        assert!(!person.settings.group.rich && !person.settings.rich);
        assert_eq!(person.settings.tz, Some(180));

        store.save(&RegistryStore::encode(&loaded)).unwrap();
        let text = std::fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
        let before = V2.matches("\"chat\": \"group\"").count();
        assert!(before > 10, "{before}");
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["version"], 3);
        assert!(!text.contains("\"chat\": \"group\""), "{text}");
        let old: serde_json::Value = serde_json::from_str(V2).unwrap();
        // The person's chat and group settings are no chats.
        assert_eq!(value["people"], old["people"]);
        let mut chats = 0;
        count_group(&value, &serde_json::json!({ "group": ID }), &mut chats);
        assert_eq!(chats, before);

        std::fs::remove_file(dir.path().join(V2_COPY_NAME)).unwrap();
        let again = store.load(default).unwrap();
        assert!(!again.dirty, "a version 3 file is not written again");
        assert!(!dir.path().join(V2_COPY_NAME).exists());
        assert_eq!(again.slots, loaded.slots);
        assert_eq!(again.sessions, loaded.sessions);
        assert_eq!(again.groups, loaded.groups);
    }

    /// The values of key `chat` equal to `group` in `value`.
    fn count_group(value: &serde_json::Value, group: &serde_json::Value, count: &mut usize) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, value) in map {
                    if key == "chat" && value == group {
                        *count += 1;
                    } else {
                        count_group(value, group, count);
                    }
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    count_group(item, group, count);
                }
            }
            _ => {}
        }
    }

    /// TASK-069: a version 2 file that cannot be kept for a rollback is not
    /// migrated; the next load with the way clear migrates it.
    #[test]
    fn a_v2_file_that_cannot_be_kept_is_not_migrated() {
        let dir = TempDir::new("registry-v2-keep");
        std::fs::write(dir.path().join(FILE_NAME), V2).unwrap();
        std::fs::create_dir_all(dir.path().join(V2_COPY_NAME).join("x")).unwrap();
        let store = RegistryStore::open(dir.path()).unwrap();
        let error = store.load(GroupChat::of(-100_777)).unwrap_err();
        assert!(matches!(error, LoadError::KeepV2(_)), "{error}");
        assert!(error.to_string().contains("registry.v2.json"));
        assert_eq!(
            std::fs::read(dir.path().join(FILE_NAME)).unwrap(),
            V2.as_bytes()
        );
        std::fs::remove_dir_all(dir.path().join(V2_COPY_NAME)).unwrap();
        assert!(store.load(GroupChat::of(-100_777)).unwrap().dirty);
        assert_eq!(
            std::fs::read(dir.path().join(V2_COPY_NAME)).unwrap(),
            V2.as_bytes()
        );
    }

    /// TASK-069: `CCTG_CHAT_ID` changed: the old group stays a known one,
    /// the new one is the default; two records of one group refuse to load.
    #[test]
    fn a_new_default_group_is_added_and_duplicates_refuse_to_load() {
        let (old, new) = (GroupChat::of(-1001), GroupChat::of(-1002));
        let dir = TempDir::new("registry-groups");
        let store = RegistryStore::open(dir.path()).unwrap();
        let first = store.load(old).unwrap();
        store.save(&RegistryStore::encode(&first)).unwrap();
        let loaded = store.load(new).unwrap();
        assert!(loaded.dirty);
        assert_eq!(loaded.default_group, new);
        let chats: Vec<GroupChat> = loaded.groups.iter().map(|group| group.chat).collect();
        assert_eq!(chats, [old, new]);
        assert!(loaded.usable(Chat::Group(old)) && loaded.usable(Chat::Group(new)));
        let mut twice = loaded.clone();
        twice.groups.push(twice.groups[0].clone());
        store.save(&RegistryStore::encode(&twice)).unwrap();
        assert!(matches!(store.load(new), Err(LoadError::Invalid)));
    }

    /// TASK-069: the default group is usable without a record, an unknown
    /// group is not, nor a group the bot left; a left group's view is no
    /// primary view.
    #[test]
    fn which_groups_are_usable() {
        let (b, c) = (GroupChat::of(-1002), GroupChat::of(-1003));
        let mut registry = Registry::default();
        assert!(registry.usable(Chat::GROUP));
        assert!(!registry.usable(Chat::Group(b)));
        assert_eq!(
            registry.join_group(b, Some("B".into()), true, true),
            GroupChange::Added { ready: true }
        );
        assert!(registry.usable(Chat::Group(b)));
        assert!(!registry.usable(Chat::Group(c)));
        registry.apply_hook(&start(A, CWD, Some(10), None));
        let slot = slot_of(&registry, A).unwrap();
        registry.slots[slot.0].views = vec![View::new(Chat::Group(b))];
        registry.topic_created(slot, Chat::Group(b), 100, "t", None);
        assert_eq!(
            registry.place(slot),
            Some(Place::topic(Chat::Group(b), 100))
        );
        assert!(registry.leave_group(b));
        assert!(!registry.leave_group(b), "once");
        assert!(!registry.usable(Chat::Group(b)));
        assert_eq!(registry.place(slot), None);
        assert!(registry.topic_work(&Icons::default(), true).is_empty());
    }

    /// TASK-069: joining a group tells what changed once.
    #[test]
    fn joining_a_group_tells_only_changes() {
        let b = GroupChat::of(-1002);
        let mut registry = Registry::default();
        assert_eq!(
            registry.join_group(b, Some("B".into()), false, false),
            GroupChange::Added { ready: false }
        );
        registry.dirty = false;
        assert_eq!(
            registry.join_group(b, None, false, false),
            GroupChange::Quiet
        );
        assert!(!registry.dirty, "nothing changed");
        assert_eq!(registry.group(b).unwrap().title.as_deref(), Some("B"));
        assert_eq!(
            registry.join_group(b, Some("B2".into()), true, true),
            GroupChange::ReadyChanged(true)
        );
        assert!(registry.dirty);
        assert_eq!(registry.group_title(b), "B2");
        assert!(registry.leave_group(b));
        assert_eq!(
            registry.join_group(b, None, true, true),
            GroupChange::Returned { ready: true }
        );
        assert!(!registry.group(b).unwrap().left);
        assert_eq!(registry.group_number(b), Some(1));
        assert_eq!(registry.group_title(GroupChat::UNIT), DEFAULT_GROUP_TITLE);
        registry.groups[0].title = None;
        assert_eq!(registry.group_title(b), "группа 1");
    }

    /// TASK-069: the groups a slot may go to: the default one first, then
    /// ready groups the bot is in; one it is shared to stays for the
    /// unshare. A new share takes the slot's mention mode.
    #[test]
    fn share_targets_and_the_mode_of_a_new_share() {
        let (b, c, d) = (
            GroupChat::of(-1002),
            GroupChat::of(-1003),
            GroupChat::of(-1004),
        );
        let (mut registry, slot, _) = private_slot();
        registry.join_group(b, None, true, true);
        registry.join_group(c, None, false, true);
        registry.join_group(d, None, true, true);
        assert_eq!(
            registry.share_targets(slot),
            [(GroupChat::UNIT, false), (b, false), (d, false)]
        );
        registry.share(slot, Chat::Group(b), share_line("Анна"));
        registry.share(slot, Chat::Group(c), share_line("Анна"));
        registry.leave_group(d);
        assert_eq!(
            registry.share_targets(slot),
            [(GroupChat::UNIT, false), (b, true), (c, true)],
            "a shared group that is not ready stays for the unshare"
        );
        registry.slots[slot.0]
            .view_mut(Chat::Group(b))
            .unwrap()
            .every_message = true;
        registry.share(slot, Chat::GROUP, share_line("Анна"));
        assert!(
            registry.slots[slot.0]
                .view_mut(Chat::GROUP)
                .unwrap()
                .every_message,
            "the new share takes the slot's mode"
        );
    }

    /// TASK-074: the first time a slot is seen dead is kept; a live slot
    /// has no mark.
    #[test]
    fn a_slot_remembers_since_when_it_is_dead() {
        let (mut registry, slot, _) = private_slot();
        registry.dirty = false;
        registry.note_dead(100);
        assert_eq!(registry.slots[slot.0].dead_since, None, "live");
        assert!(!registry.dirty);
        registry.apply_hook(&end(A));
        registry.note_dead(200);
        assert_eq!(registry.slots[slot.0].dead_since, Some(200));
        assert!(registry.dirty);
        registry.dirty = false;
        registry.note_dead(300);
        assert_eq!(
            registry.slots[slot.0].dead_since,
            Some(200),
            "the first time"
        );
        assert!(!registry.dirty);
        // Alive again: a start clears it, and so would the next sweep.
        registry.apply_hook(&start(A, CWD, Some(1), None));
        assert_eq!(registry.slots[slot.0].dead_since, None);
        registry.slots[slot.0].dead_since = Some(5);
        registry.note_dead(400);
        assert_eq!(registry.slots[slot.0].dead_since, None);
    }

    /// TASK-074: a cleanup takes dead slots with a topic, dead since the
    /// cutoff, with no kept message and no topic call in flight.
    #[test]
    fn cleanup_candidates_are_old_dead_idle_slots_with_topics() {
        let (mut registry, slot, _) = private_slot();
        // A live slot of another folder, with a topic.
        registry.apply_hook(&start(B, "/work/other", Some(2), None));
        let live = slot_of(&registry, B).unwrap();
        registry.topic_created(live, Chat::GROUP, 800, "t", None);
        // A dead slot of a third folder that never got a topic.
        registry.apply_hook(&start(C, "/work/third", Some(3), None));
        registry.apply_hook(&end(C));
        registry.apply_hook(&end(A));
        registry.note_dead(1000);
        assert_eq!(registry.cleanup_candidates(999), []);
        assert_eq!(registry.cleanup_candidates(1000), [slot], "live, no topic");
        registry.slots[slot.0].views[0].busy = true;
        assert_eq!(registry.cleanup_candidates(1000), [], "a call in flight");
        registry.slots[slot.0].views[0].busy = false;
        registry.slots[slot.0]
            .buffer
            .messages
            .push_back(crate::hub::buffer::Parked {
                continuation: None,
                chat: Chat::GROUP,
                message_id: 5,
                thread_id: 700,
                text: "kept".into(),
                reply_to: None,
                quote: None,
                forwarded: false,
                file: None,
                from_name: None,
                from_username: false,
                history: None,
                mention: false,
                voice: None,
            });
        assert_eq!(registry.cleanup_candidates(1000), [], "a kept message");
        registry.slots[slot.0].buffer = Buffer::default();
        registry.archive_slot(slot, &HashSet::new());
        assert_eq!(registry.cleanup_candidates(u64::MAX), [], "archived");
    }

    /// TASK-074: an archived slot has the shape of a new one and no topic
    /// work; its deletable topics wait in `cleanup`, once each; the next
    /// session of the folder takes it and gets one new topic.
    #[test]
    fn an_archived_slot_waits_topicless_for_its_next_session() {
        let (mut registry, slot, owner) = private_slot();
        registry.share(slot, Chat::GROUP, share_line("Анна"));
        registry.topic_created(slot, Chat::GROUP, 900, "t", None);
        registry.apply_hook(&end(A));
        registry.note_dead(1000);
        let private_topic = Place::topic(owner, 700);
        let group_topic = Place::topic(Chat::GROUP, 900);
        let private_view = registry.slots[slot.0].views[0].clone();
        let places = registry.archive_slot(slot, &HashSet::from([owner]));
        assert_eq!(places, [private_topic, group_topic]);
        assert_eq!(
            registry.cleanup,
            [CleanupTopic {
                place: private_topic,
                slot,
                view: private_view,
            }],
            "not the group's"
        );
        let archived = &registry.slots[slot.0];
        assert!(archived.archived);
        assert_eq!(archived.views, [View::new(Chat::GROUP)]);
        assert!(archived.buffer.is_idle());
        assert_eq!(archived.dead_since, Some(1000));
        assert_eq!(registry.version, ARCHIVE_VERSION);
        assert_eq!(registry.slot_by_topic(private_topic), None);
        assert!(registry.topic_work(&Icons::default(), true).is_empty());

        // Saved and loaded: still archived, the queue kept, version 4.
        let dir = TempDir::new("registry-archive");
        let store = RegistryStore::open(dir.path()).unwrap();
        store.save(&RegistryStore::encode(&registry)).unwrap();
        let mut loaded = store.load(GroupChat::UNIT).unwrap();
        assert_eq!(loaded.version, ARCHIVE_VERSION);
        assert!(loaded.slots[slot.0].archived);
        assert_eq!(loaded.slots[slot.0].dead_since, Some(1000));
        assert_eq!(loaded.cleanup, registry.cleanup);
        assert!(loaded.topic_work(&Icons::default(), true).is_empty());

        // The next session of the folder takes it back; the queue still
        // waits, so the file stays version 4.
        loaded.apply_hook(&start(B, CWD, Some(2), None));
        assert_eq!(slot_of(&loaded, B), Some(slot));
        assert!(!loaded.slots[slot.0].archived);
        assert_eq!(loaded.slots[slot.0].dead_since, None);
        let jobs = loaded.topic_work(&Icons::default(), true);
        assert_eq!(creates(&jobs), 1, "{jobs:?}");
        assert_eq!(jobs.len(), 1, "{jobs:?}");
        assert_eq!(loaded.version, ARCHIVE_VERSION);
        // Its old topic deleted: nothing needs version 4 any more.
        loaded.cleanup.clear();
        loaded.settle_version();
        assert_eq!(loaded.version, VERSION);
        let saved: serde_json::Value =
            serde_json::from_slice(&RegistryStore::encode(&loaded)).unwrap();
        assert_eq!(saved["version"], 3);
    }

    /// TASK-074 review: only a private topic of a slot still archived comes
    /// back, as the slot's one view; its other queued topics and a group
    /// topic stay queued; nothing comes back to a slot a session took.
    #[test]
    fn only_a_private_topic_of_an_archived_slot_comes_back() {
        let (mut registry, slot, owner) = private_slot();
        registry.share(slot, Chat::GROUP, share_line("Анна"));
        registry.topic_created(slot, Chat::GROUP, 900, "t", None);
        registry.apply_hook(&end(A));
        let private_topic = Place::topic(owner, 700);
        let group_topic = Place::topic(Chat::GROUP, 900);
        let kept = registry.clone();
        registry.archive_slot(slot, &HashSet::from([owner, Chat::GROUP]));
        // A second private topic of the slot, from an earlier cleanup.
        let mut older = registry.cleanup[0].clone();
        older.place = Place::topic(owner, 690);
        older.view.topic_id = Some(690);
        registry.cleanup.push(older);
        assert_eq!(registry.revive_topic(Place::topic(owner, 701)), None);
        assert_eq!(registry.revive_topic(group_topic), None, "never the group");
        assert!(registry.slots[slot.0].archived);
        assert_eq!(registry.revive_topic(private_topic), Some(slot));
        assert!(!registry.slots[slot.0].archived);
        assert_eq!(
            registry.slots[slot.0].views,
            kept.slots[slot.0].views[..1],
            "the private view alone"
        );
        let left: Vec<Place> = registry.cleanup.iter().map(|t| t.place).collect();
        assert_eq!(left, [group_topic, Place::topic(owner, 690)]);
        assert_eq!(
            registry.revive_topic(Place::topic(owner, 690)),
            None,
            "not archived any more"
        );
        assert_eq!(registry.version, ARCHIVE_VERSION, "topics still queued");

        // Taken by the next session: nothing comes back.
        let mut taken = kept;
        taken.archive_slot(slot, &HashSet::from([owner]));
        taken.apply_hook(&start(B, CWD, Some(2), None));
        assert_eq!(taken.revive_topic(private_topic), None);
        assert_eq!(taken.cleanup.len(), 1);
        let chats: Vec<Chat> = taken.slots[slot.0].views.iter().map(|v| v.chat).collect();
        assert_eq!(chats, [Chat::GROUP]);
    }

    /// TASK-074: a file without the new fields writes none and stays
    /// version 3.
    #[test]
    fn a_registry_without_cleanups_stays_version_3() {
        let (mut registry, _, _) = private_slot();
        registry.apply_hook(&end(A));
        let written = String::from_utf8(RegistryStore::encode(&registry)).unwrap();
        for key in ["\"archived\"", "\"dead_since\"", "\"cleanup\""] {
            assert!(!written.contains(key), "{key}: {written}");
        }
        let dir = TempDir::new("registry-v3-kept");
        let store = RegistryStore::open(dir.path()).unwrap();
        store.save(written.as_bytes()).unwrap();
        let loaded = store.load(GroupChat::UNIT).unwrap();
        assert_eq!(loaded.version, VERSION);
        let saved: serde_json::Value =
            serde_json::from_slice(&RegistryStore::encode(&loaded)).unwrap();
        assert_eq!(saved["version"], 3);
    }
}
