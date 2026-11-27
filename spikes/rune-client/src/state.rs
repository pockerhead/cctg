//! App state. Every scene starts from `State::init` and changes only fields of it.

use rune::edit::TextEdit;
use rune::prefs::Prefs;
use rune::{Live, LiveText, Tx};
use rune_kit::Kit;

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
}

/// Restart-mode persistence (Q1): `detail`, `selected_session` and the conversation's scroll
/// offset, only on native and only when `SPIKE_PERSIST_DIR` is set. Tests and snapshots never
/// read it.
pub struct Persist {
    pub prefs: Prefs,
    /// Scroll offset last seen by `poll`, when it was first seen, and the one saved.
    seen: f32,
    since: f64,
    saved: f32,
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
        let saved = prefs.get::<f32>(SCROLL_KEY).unwrap_or(0.0);
        Persist {
            prefs,
            seen: saved,
            since: 0.0,
            saved,
        }
    }

    pub fn saved_scroll(&self) -> Option<f32> {
        self.prefs
            .is_persistent()
            .then_some(self.saved)
            .filter(|y| *y > 0.0)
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
        State {
            msgs: fixture(DEFAULT_N, SEED),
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
    } else if t - p.since >= 0.5 && y != p.saved {
        let _ = p.prefs.set(SCROLL_KEY, &y);
        p.saved = y;
    }
    false
}
