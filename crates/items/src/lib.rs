//! Neutral transcript items of every coding harness (TASK-100), shared by
//! `transcript` and `cctg-front` (TASK-102). serde only, no IO, builds for
//! wasm32.
//!
//! The neutral form of a session's transcript: what a person saw happen, in
//! order, with no shape of the coding harness that wrote it. Each harness has
//! its own adapter module that turns its log lines into these items.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Text of a message, a thought or a notice (Q1).
pub const TEXT_LIMIT: usize = 64 << 10;
/// Input of a file-editing call, whose diffs must not be cut (Q1).
pub const EDIT_INPUT_LIMIT: usize = 64 << 10;
/// Any other tool input (its compact JSON) and any tool output (Q1).
pub const IO_LIMIT: usize = 16 << 10;
/// A tool call id, tool name or child id longer than this is not a real one.
pub const ID_LIMIT: usize = 256;

/// The adapter contract of one coding harness: one line of its log and the
/// byte offset where that line starts → the line's items, in order. Pure; an
/// item's id is `(offset, index)`. Claude Code: `transcript::claude::line_items`.
pub type LineItems = fn(&str, u64) -> Vec<Item>;

/// One thing that happened in a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    /// Byte offset of the start of the log line the item comes from.
    pub offset: u64,
    /// Position among the items of that line.
    pub index: u32,
    /// The record's own timestamp, as written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    pub body: ItemBody,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ItemBody {
    UserMessage {
        text: String,
        origin: Origin,
        /// The client's opaque correlation token from the channel tag's
        /// `echo_id` attribute (TASK-112); `None` for terminal, Telegram
        /// and child records and for messages sent without one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        echo: Option<String>,
    },
    /// `answer`: Some(true) the turn's answer, Some(false) text before a tool
    /// call, None unknown.
    AgentText {
        text: String,
        #[serde(default)]
        answer: Option<bool>,
    },
    Thought {
        text: String,
    },
    ToolCall {
        id: String,
        name: String,
        kind: ToolKind,
        /// One line without a leading glyph: the tool name and a short summary.
        title: String,
        /// The raw input, or its compact JSON cut to the limit as a string
        /// when `cut`.
        #[serde(default)]
        input: Value,
        /// Whole diffs, only when the input is not cut.
        #[serde(default)]
        diffs: Vec<Diff>,
        #[serde(default)]
        cut: bool,
    },
    ToolUpdate {
        id: String,
        #[serde(default)]
        failed: bool,
        #[serde(default)]
        output: String,
        /// The subagent the call started.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        child: Option<String>,
        #[serde(default)]
        cut: bool,
    },
    Notice {
        kind: NoticeKind,
        text: String,
    },
    /// An item of a newer adapter.
    #[serde(other)]
    Other,
}

/// Where a user message came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Terminal,
    Channel,
    Command,
    Shell,
    #[serde(other)]
    Other,
}

/// ACP's tool kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    SwitchMode,
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeKind {
    Interrupted,
    Compaction,
    Service,
    Output,
    #[serde(other)]
    Other,
}

/// ACP's diff: `old` None for a new file. A fragment for an edit, not the
/// whole file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diff {
    pub path: String,
    #[serde(default)]
    pub old: Option<String>,
    pub new: String,
}

/// One forward page of a session's items.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemPage {
    /// Where the page starts.
    pub from: u64,
    /// End of the last complete line looked at (the next `from`).
    pub to: u64,
    #[serde(default)]
    pub items: Vec<Item>,
    /// Lines past `to` did not fit; for a `Before` page: lines before `from`
    /// remain.
    #[serde(default)]
    pub more: bool,
    /// `from` is past the end or inside a line: the file was replaced; read
    /// again from 0.
    #[serde(default)]
    pub reset: bool,
    /// No such transcript: a normal state, not an error.
    #[serde(default)]
    pub missing: bool,
}

/// Where one items page sits in a log (TASK-102).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "dir", rename_all = "snake_case")]
pub enum PageAt {
    /// Lines from byte `from` on (a line start).
    From { from: u64 },
    /// Lines that end at byte `to` or before; `None`: up to the end of the
    /// last complete line.
    Before {
        #[serde(default)]
        to: Option<u64>,
    },
    /// A direction of a newer peer.
    #[serde(other)]
    Other,
}
