//! Criterion 10a: the client without a mouse. Tab / Shift-Tab cycle the regions (sessions,
//! feed, answer dock, composer; rune's focus order, one Tab stop per region). Inside a region
//! its own handler runs first (`El::on_key`, before rune's focus navigation), and what it leaves
//! goes to `global`, as does what the window's `on_key` hears (nothing focused, or a text field
//! passed the key on). Every shortcut is a `Chord`: `mod` is Cmd on macOS and Ctrl elsewhere.

use rune::{Chord, KeyEvent, Tx};

use crate::state::{SESSIONS, State};

/// Region keys: `Tx::focus` targets and `Tx::focus_within` scopes.
pub const FEED: &str = "conversation";
pub const COMPOSER: &str = "composer";
pub const DOCK: &str = "dock";
pub const SESSIONS_LIST: &str = "sessions-list";

pub fn session_key(i: usize) -> String {
    format!("session-{i}")
}

pub fn dock_key(i: usize) -> String {
    format!("dock-{i}")
}

/// A chord from a literal in this file.
fn chord(spec: &str) -> Chord {
    Chord::parse(spec).unwrap_or_else(|e| panic!("bad chord {spec}: {e:?}"))
}

fn is(ev: &KeyEvent, tx: &Tx, spec: &str) -> bool {
    chord(spec).matches_tx(ev, tx)
}

/// The palette's commands: id, label, and the keys shown beside it.
pub fn commands() -> Vec<(&'static str, &'static str, String)> {
    let label = |spec: &str| chord(spec).label();
    let mut out = vec![
        ("feed", "Go to feed", "G F".to_string()),
        ("sessions", "Go to sessions", "G S".to_string()),
        ("composer", "Focus composer", label("/")),
        ("detail", "Toggle brief / full", String::new()),
        ("diff-mode", "Diff: toggle split / unified", String::new()),
        ("interrupt", "Interrupt the turn", label("mod+.")),
        ("allow", "Allow the pending request", label("a")),
        ("deny", "Deny the pending request", label("d")),
    ];
    out.extend([
        ("session-0", "Open session: cctg · hub slots", String::new()),
        ("session-1", "Open session: cctg · rune spike", String::new()),
        ("session-2", "Open session: claude-tyan · overlay", String::new()),
        ("session-3", "Open session: dotfiles", String::new()),
        ("session-4", "Open session: voice · whisper", String::new()),
    ]);
    debug_assert_eq!(SESSIONS.len(), 5);
    out
}

/// Runs a palette command (also what the shortcuts call).
pub fn run(s: &mut State, id: &str, tx: &mut Tx) {
    match id {
        "feed" => open_feed(s, tx),
        "sessions" => tx.focus(session_key(s.selected_session), true),
        "composer" => tx.focus(COMPOSER, true),
        "detail" => {
            let next = match s.detail {
                crate::state::Detail::Brief => crate::state::Detail::Full,
                crate::state::Detail::Full => crate::state::Detail::Brief,
            };
            s.set_detail(next);
        }
        "diff-mode" => s.toggle_diff_mode(),
        "interrupt" => s.interrupts += 1,
        "allow" => answer(s, "allow".into()),
        "deny" => answer(s, "deny".into()),
        other => {
            if let Some(i) = other.strip_prefix("session-").and_then(|i| i.parse().ok()) {
                s.select_session(i);
                open_feed(s, tx);
            }
        }
    }
}

/// A palette pick. A command that moves no focus hands it back to where it was when the palette
/// opened: closing the popover alone would leave it on the composer.
pub fn choose(s: &mut State, id: &str, tx: &mut Tx) {
    run(s, id, tx);
    let moves_focus = matches!(id, "feed" | "sessions" | "composer") || id.starts_with("session-");
    if !moves_focus {
        match s.palette_return.take() {
            Some(key) => tx.focus(key, true),
            None => tx.blur(),
        }
    }
}

/// Focus the feed with the keyboard cursor on the last message (where a chat opens).
fn open_feed(s: &mut State, tx: &mut Tx) {
    if s.cursor.is_none() && !s.msgs.is_empty() {
        s.cursor = Some(s.msgs.len() - 1);
    }
    tx.focus(FEED, true);
}

fn answer(s: &mut State, answer: String) {
    s.dock.answer(answer);
}

/// Keys that work wherever the keyboard is, unless a text field took them.
pub fn global(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let pending = std::mem::take(&mut s.g_pending);
    if is(ev, tx, "mod+k") {
        if !s.palette.is_open() {
            s.palette_return = tx.focused().map(str::to_owned);
        }
        s.palette
            .step(rune_kit::ComboboxEvent::Toggle { current: None });
        return true;
    }
    if is(ev, tx, "mod+.") {
        run(s, "interrupt", tx);
        return true;
    }
    if is(ev, tx, "escape") {
        // Back one level: the dock to the feed (the composer does it in `composer`, the feed
        // goes to the sessions in `feed`).
        if tx.focus_within(DOCK) {
            run(s, "feed", tx);
            return true;
        }
        return false;
    }
    if pending {
        if is(ev, tx, "f") {
            run(s, "feed", tx);
            return true;
        }
        if is(ev, tx, "s") {
            run(s, "sessions", tx);
            return true;
        }
    }
    if is(ev, tx, "g") {
        s.g_pending = true;
        return true;
    }
    if is(ev, tx, "/") {
        run(s, "composer", tx);
        return true;
    }
    false
}

/// The window's `on_key` (`AppSpec::on_key`).
pub fn on_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    global(s, ev, tx)
}

/// The composer field's `on_input_key` (before its editor, which would take Escape): Escape
/// goes back to the feed. Everything else is the field's.
pub fn composer(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if is(ev, tx, "escape") {
        run(s, "feed", tx);
        return true;
    }
    false
}

/// The session list: Up/Down or j/k move the selection, Enter opens the session in the feed.
pub fn sessions(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let n = SESSIONS.len();
    let step = if is(ev, tx, "down") || is(ev, tx, "j") {
        Some(1)
    } else if is(ev, tx, "up") || is(ev, tx, "k") {
        Some(n - 1)
    } else {
        None
    };
    if let Some(step) = step
        && !s.g_pending
    {
        let i = (s.selected_session + step) % n;
        s.select_session(i);
        tx.focus(session_key(i), true);
        return true;
    }
    if is(ev, tx, "enter") {
        run(s, "feed", tx);
        return true;
    }
    global(s, ev, tx)
}

/// The feed: Up/Down or j/k move the cursor a message and keep it in view, Escape goes back to
/// the sessions.
pub fn feed(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let n = s.msgs.len();
    if n > 0 && !s.g_pending {
        let at = s.cursor.unwrap_or(n - 1);
        let to = if is(ev, tx, "down") || is(ev, tx, "j") {
            Some((at + 1).min(n - 1))
        } else if is(ev, tx, "up") || is(ev, tx, "k") {
            Some(at.saturating_sub(1))
        } else {
            None
        };
        if let Some(to) = to {
            s.cursor = Some(to);
            tx.scroll_into_view(format!("msg-{}", s.msgs[to].id));
            return true;
        }
    }
    if is(ev, tx, "escape") {
        run(s, "sessions", tx);
        return true;
    }
    global(s, ev, tx)
}

/// The answer dock: `a` allows, `d` denies a permission; `1`-`9` pick a question's option.
pub fn dock(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let options = s.dock.current().options;
    if options.is_empty() {
        if is(ev, tx, "a") {
            run(s, "allow", tx);
            tx.focus(dock_key(0), true);
            return true;
        }
        if is(ev, tx, "d") {
            run(s, "deny", tx);
            tx.focus(dock_key(0), true);
            return true;
        }
    } else {
        for (i, option) in options.iter().enumerate().take(9) {
            if is(ev, tx, &(i + 1).to_string()) {
                answer(s, (*option).to_string());
                tx.focus(dock_key(0), true);
                return true;
            }
        }
    }
    global(s, ev, tx)
}
