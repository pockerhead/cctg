//! Neutral fleet events (TASK-099): what a frontend sees of slots, sessions,
//! permission prompts and questions, without anything of Telegram (no chat,
//! topic, message or user ids). The hub's slots actor produces them
//! (`hub::fleet`); the frontend link (TASK-101) carries them.
//!
//! Dependency-free on purpose (serde and std only): it lives in the
//! `cctg-front` crate (TASK-101) that a client core builds for wasm32.

use serde::{Deserialize, Serialize};

/// A point in the event stream: the epoch of one hub run and the number of
/// the last event of that run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct Cursor {
    pub epoch: u64,
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotPhase {
    Alive,
    Dead,
    Waiting,
    NoChannel,
}

/// A slot `(host, folder, ordinal)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct SlotView {
    pub slot: u32,
    pub host: String,
    pub folder: String,
    pub ordinal: u32,
    /// Only a session the stream also has.
    pub current_session: Option<String>,
    pub state: SlotPhase,
    /// The fleet domain (forum) of the slot (TASK-112); absent from a hub
    /// that does not group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<Domain>,
}

/// A fleet domain: a neutral local key plus a human title, never a chat id
/// (TASK-112). `title: None` is a private-chat slot ("Личка").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct Domain {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    TopLevel,
    Nested { parent: Option<String> },
}

/// A tool call that started and did not end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ToolRun {
    pub id: String,
    pub line: String,
}

/// A compaction runs; `auto: None` is a trigger nobody named.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct Compacting {
    pub auto: Option<bool>,
}

/// What the number in `seven_day` is when it is not a 7-day window
/// (TASK-112); an unknown tag never kills the reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecondWindow {
    Month,
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct MetricsView {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub context: Option<u32>,
    pub five_hour: Option<u32>,
    pub seven_day: Option<u32>,
    /// The tag of the second window (TASK-112): cache-derived limits go only
    /// to a link that announced the `limit_windows` capability; a legacy
    /// link gets the two windows and both tags stripped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seven_day_window: Option<SecondWindow>,
    /// The limits came from the usage cache and the cache is stale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits_stale: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildKind {
    Subagent,
    Nested,
}

/// A subagent or a nested run of a session: a descriptor for the tree
/// only, its report is not here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct Child {
    pub id: String,
    pub kind: ChildKind,
    pub label: String,
    pub running: bool,
}

/// The current session of a slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct SessionView {
    pub id: String,
    pub slot: u32,
    pub host: String,
    pub kind: SessionKind,
    pub title: Option<String>,
    pub ended: bool,
    /// An agent (the channel) is connected.
    pub channel: bool,
    /// A permission prompt waits.
    pub waiting: bool,
    /// A turn runs.
    pub turn: bool,
    /// Esc was written into the console during this turn.
    pub interrupt_sent: bool,
    pub running: Vec<ToolRun>,
    pub compacting: Option<Compacting>,
    /// The summary of the last compaction that ended, the exact line the
    /// session's topic got (TASK-112); absent before the first one and from
    /// a hub that does not tell. Never synthesized from a running state
    /// that expired: only a computed result lands here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compacted: Option<String>,
    pub metrics: Option<MetricsView>,
    /// Running children first, finished ones after, newest-first by the
    /// hub's registration order (TASK-112; "порядок учёта", not a
    /// completion time). The Vec's order is the contract; there is no
    /// separate field.
    pub children: Vec<Child>,
}

/// A prompt (`p<n>.<epoch>`) or a question (`q<n>.<epoch>`) of one hub run.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct InteractionKey(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Behavior {
    Allow,
    Deny,
}

/// Where an answer came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Via {
    Telegram,
    /// A frontend record id (TASK-107).
    Frontend {
        frontend: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct QuestionOption {
    pub label: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct Question {
    pub question: String,
    pub header: String,
    pub multi_select: bool,
    pub options: Vec<QuestionOption>,
}

/// The answer to one question: picked options and/or own text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct Answer {
    pub options: Vec<usize>,
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Body {
    Permission {
        tool: String,
        description: String,
        input_preview: String,
        /// Asked by a `PermissionRequest` hook, not relayed by an agent.
        hook: bool,
    },
    Question {
        questions: Vec<Question>,
        /// The question asked now; `questions.len()` once all are answered.
        step: usize,
        answers: Vec<Answer>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionState {
    Open,
    /// A prompt's answer is fixed; the session has not taken it yet.
    Selected {
        behavior: Behavior,
        /// Who answered in a team topic: the Telegram username or display
        /// name of the person who pressed, never a Telegram id (`None`
        /// outside a team). TASK-101 Q11(b): every viewer is an owner for
        /// now and sees it as the topic does; viewers who are not owners
        /// need this decided again.
        by: Option<String>,
        via: Via,
    },
    /// The session took a prompt's answer.
    Decided {
        behavior: Option<Behavior>,
        /// As in [`Self::Selected`].
        by: Option<String>,
        via: Via,
    },
    /// A question was answered.
    Answered,
    /// A question went to the terminal.
    Terminal,
    /// Nobody answered in time.
    Expired,
    /// A question's hook stopped waiting first.
    Gone,
    /// The session ended.
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct InteractionView {
    pub key: InteractionKey,
    pub session: String,
    pub slot: u32,
    pub body: Body,
    pub state: InteractionState,
}

/// One change: an upsert carries the whole new value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    SlotUpsert(SlotView),
    SlotRemoved { slot: u32 },
    SessionUpsert(Box<SessionView>),
    SessionRemoved { id: String },
    InteractionUpsert(Box<InteractionView>),
    InteractionRemoved { key: InteractionKey },
}

/// Everything a viewer sees at `cursor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct Snapshot {
    pub cursor: Cursor,
    pub slots: Vec<SlotView>,
    pub sessions: Vec<SessionView>,
    pub interactions: Vec<InteractionView>,
}

/// Why a frontend must start again from a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resync {
    /// The cursor is of another hub run.
    Restarted,
    /// Events after the cursor are no longer kept.
    Overflow,
    /// The cursor is ahead of the stream.
    Unknown,
    /// The frontend read too slowly and missed events.
    Lagged,
    /// An event number was skipped.
    Gap,
}
