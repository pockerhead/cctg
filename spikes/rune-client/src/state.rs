//! App state. Every scene starts from `State::init` and changes only fields of it.

use std::collections::HashMap;

use rune::edit::TextEdit;
use rune::prefs::Prefs;
use rune::{Live, LiveText, Tx};
use rune_kit::diff::{DiffMode, DiffState, FileDiff};
use rune_kit::{ComboboxState, Kit};

use crate::fixture::{Msg, fixture};

pub const SEED: u64 = 7;
/// The default conversation length (scenes `list-500` / `list-5000` change it).
pub const DEFAULT_N: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Detail {
    Brief,
    Full,
}

/// The last click on the background, for the ring. The compositor sees a new `seq` and starts
/// its own clock for it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Ring {
    pub seq: u32,
    pub at: [f32; 2],
}

pub const SESSIONS: &[&str] = &[
    "cctg · hub slots",
    "cctg · rune spike",
    "claude-tyan · overlay",
    "dotfiles",
    "voice · whisper",
];

pub struct State {
    pub msgs: Vec<Msg>,
    pub selected_session: usize,
    pub detail: Detail,
    /// Window point of the pointer over the background (points).
    pub pointer: Live<[f32; 2]>,
    pub ring: Ring,
    /// Scroll offset of the conversation, written by its scroll observer.
    pub scroll_y: Live<f32>,
    pub draft: TextEdit,
    pub sent: Vec<String>,
    pub kit: Kit,
    pub persist: Persist,
    /// GPU backend of the stage's device, set by the compositor on its first frame there.
    pub backend: String,
    /// The frame counter in the corner (`fps · backend`), written by `App::on_frame_drawn`.
    pub hud: LiveText,
    /// Hover entries per sheen card: a new value replays that card's one-shot sheen.
    pub sheen: [u32; 3],
    /// One diff per `Edit` call, by message id (`DiffView` reads it from the state).
    pub diffs: HashMap<String, DiffState>,
    /// Bumped when any diff changes mode, so memoised rows rebuild.
    pub diff_rev: u32,
    /// The message the keyboard is on in the feed (j/k, arrows).
    pub cursor: Option<usize>,
    /// The answer dock: which request is up, which of its buttons Tab enters on, and the log.
    pub dock: Dock,
    /// The Ctrl+K command palette (rune-kit `Combobox`: `PopupList` plus its fuzzy ranking).
    pub palette: ComboboxState,
    /// What had focus when the palette opened, for commands that move no focus themselves.
    pub palette_return: Option<String>,
    /// `g` was pressed: the next key picks a region (`g f`, `g s`).
    pub g_pending: bool,
    /// Ctrl+. presses (interrupt the running turn).
    pub interrupts: u32,
    /// macOS: the root's `system_material` shows the real desktop. Set when a native window is
    /// created (`app()`), so headless runs and test runtimes keep the placeholder stage.
    pub system_material: bool,
}

/// Pending requests the answer dock shows one after another: a permission and a question.
#[derive(Clone, Debug, Default)]
pub struct Dock {
    pub request: usize,
    pub selected: usize,
    pub answers: Vec<String>,
}

pub struct Request {
    pub tool: &'static str,
    pub what: &'static str,
    /// Empty for a permission (Allow / Deny), else the options of a question (1-9).
    pub options: &'static [&'static str],
}

pub const REQUESTS: &[Request] = &[
    Request {
        tool: "Bash",
        what: "cargo test -p hub slots",
        options: &[],
    },
    Request {
        tool: "AskUserQuestion",
        what: "Which slot takes the new session?",
        options: &["#1 (ended)", "#2 (new)", "#3 (new)"],
    },
    Request {
        tool: "Edit",
        what: "crates/hub/src/slots.rs",
        options: &[],
    },
];

impl Dock {
    pub fn current(&self) -> &'static Request {
        &REQUESTS[self.request % REQUESTS.len()]
    }

    /// Answers the current request and brings up the next one.
    pub fn answer(&mut self, answer: String) {
        let r = self.current();
        self.answers.push(format!("{}: {answer}", r.tool));
        self.request += 1;
        self.selected = 0;
    }
}

/// The diffs for the `Edit` calls of `msgs`. Odd edits start split, even ones unified, so one
/// screen shows both; the palette's "Diff: toggle split" flips them all.
pub fn diffs_for(msgs: &[Msg]) -> HashMap<String, DiffState> {
    let mut out = HashMap::new();
    for m in msgs {
        for call in &m.tools {
            if let Some(e) = &call.edit {
                let mut d = DiffState::new(vec![FileDiff::from_texts(&e.path, &e.old, &e.new)]);
                d.set_wrap(true);
                if out.len() % 2 == 1 {
                    d.set_mode(DiffMode::Split);
                }
                out.insert(m.id.clone(), d);
            }
        }
    }
    out
}

/// Restart-mode persistence (Q1): `detail`, `selected_session` and the conversation's scroll
/// offset, only on native and only when `SPIKE_PERSIST_DIR` is set. Tests and snapshots never
/// read it.
pub struct Persist {
    pub prefs: Prefs,
    /// Scroll offset last seen by `poll`, when it was first seen, and the one saved (`None`
    /// until the file holds one; 0.0, the top of the list, is a real value).
    seen: f32,
    since: f64,
    saved: Option<f32>,
}

const DETAIL_KEY: &str = "detail";
const SESSION_KEY: &str = "selected_session";
const SCROLL_KEY: &str = "scroll_y";

impl Persist {
    fn open() -> Persist {
        #[cfg(not(target_arch = "wasm32"))]
        let prefs = match std::env::var_os("SPIKE_PERSIST_DIR") {
            Some(dir) => Prefs::at(std::path::PathBuf::from(dir).join("prefs.json")),
            None => Prefs::memory(),
        };
        #[cfg(target_arch = "wasm32")]
        let prefs = Prefs::memory();
        let saved = prefs.get::<f32>(SCROLL_KEY);
        Persist {
            prefs,
            // NaN: the first offset `poll` sees counts as a move and waits 0.5 s like any other.
            seen: f32::NAN,
            since: 0.0,
            saved,
        }
    }

    pub fn saved_scroll(&self) -> Option<f32> {
        self.saved.filter(|_| self.prefs.is_persistent())
    }
}

impl State {
    pub fn init() -> State {
        let persist = Persist::open();
        let detail = match persist.prefs.get::<String>(DETAIL_KEY).as_deref() {
            Some("full") => Detail::Full,
            _ => Detail::Brief,
        };
        let selected_session = persist
            .prefs
            .get::<usize>(SESSION_KEY)
            .unwrap_or(1)
            .min(SESSIONS.len() - 1);
        let msgs = fixture(DEFAULT_N, SEED);
        State {
            diffs: diffs_for(&msgs),
            diff_rev: 0,
            cursor: None,
            dock: Dock::default(),
            palette: ComboboxState::default(),
            palette_return: None,
            g_pending: false,
            interrupts: 0,
            system_material: false,
            msgs,
            selected_session,
            detail,
            // Off the window until the pointer first moves: no light at rest, as in the prototype.
            pointer: Live::new([-10_000.0, -10_000.0]),
            ring: Ring::default(),
            scroll_y: Live::new(0.0),
            draft: TextEdit::new(""),
            sent: Vec::new(),
            kit: Kit::neutral(true),
            persist,
            backend: String::new(),
            hud: LiveText::new(""),
            sheen: [0; 3],
        }
    }

    /// Replaces the conversation (scenes `list-500` / `list-5000`) with its diffs.
    pub fn set_msgs(&mut self, msgs: Vec<Msg>) {
        self.diffs = diffs_for(&msgs);
        self.msgs = msgs;
        self.cursor = None;
    }

    /// Flips every diff between unified and split.
    pub fn toggle_diff_mode(&mut self) {
        for d in self.diffs.values_mut() {
            d.set_mode(match d.mode() {
                DiffMode::Unified => DiffMode::Split,
                DiffMode::Split => DiffMode::Unified,
            });
        }
        self.diff_rev = self.diff_rev.wrapping_add(1);
    }

    pub fn set_detail(&mut self, detail: Detail) {
        self.detail = detail;
        let name = match detail {
            Detail::Brief => "brief",
            Detail::Full => "full",
        };
        if self.persist.prefs.is_persistent() {
            let _ = self.persist.prefs.set(DETAIL_KEY, name);
        }
    }

    pub fn select_session(&mut self, i: usize) {
        self.selected_session = i;
        if self.persist.prefs.is_persistent() {
            let _ = self.persist.prefs.set(SESSION_KEY, &i);
        }
    }

    pub fn send(&mut self, tx: &mut Tx) {
        let text = self.draft.text.trim().to_string();
        if text.is_empty() {
            return;
        }
        self.sent.push(text);
        self.draft.clear();
        tx.scroll_to_bottom("conversation");
    }
}

/// `AppSpec::poll`: saves the conversation's scroll offset once it has held still for 0.5 s
/// and differs from the saved one. Never changes what the view shows.
pub fn poll(s: &mut State, t: f64, tx: &mut Tx) -> bool {
    let p = &mut s.persist;
    if !p.prefs.is_persistent() {
        return false;
    }
    let y = s.scroll_y.get();
    if y != p.seen {
        p.seen = y;
        p.since = t;
        tx.wake_at(t + 0.5);
    } else if t - p.since >= 0.5 && p.saved != Some(y) {
        let _ = p.prefs.set(SCROLL_KEY, &y);
        p.saved = Some(y);
    }
    false
}
