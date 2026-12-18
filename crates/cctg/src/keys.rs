//! Presses a key in the console of the agent's Claude Code process
//! (TASK-029): Esc, as when typed in the terminal. Since TASK-040 also types
//! `/exit` for a restart ([`type_exit`], which reads the input box back
//! first) and serves `cctg run` its own console ([`visible_lines`],
//! [`write_text`]); since TASK-043 any one-line command from the topic
//! ([`type_line`], the same safe typing), and closes a panel such a command
//! opened after reading it ([`type_command`]). Since TASK-047 nothing is
//! typed while the screen shows Claude Code's agent view or a running
//! background agent ([`agents_block`]), and a `/exit` that opens Claude
//! Code's "Background work is running" dialog is cancelled with Esc
//! ([`exit_dialog`]). Since TASK-057 the trailing faint run of the input box
//! (Claude Code's prompt suggestion, placeholder, the rest of an inline
//! completion) and the completion's first character under the cursor are
//! not taken for a draft where the screen read tells faint text
//! ([`typed_box`], [`typed_shows`]), and a typed line wrapped over several
//! rows of the box is joined back ([`box_shows`]).
//!
//! Channels have no command for it, so on Windows the agent (a child of
//! that claude) attaches to its console and writes the key events into the
//! console input: `FreeConsole` + `AttachConsole(claude pid)` + `CONIN$` +
//! `WriteConsoleInputW`, then `FreeConsole` again. A console is attached per
//! process, so one press at a time. The agent's stdio are pipes and stay
//! untouched. On Linux and macOS (TASK-044) the agent asks the `cctg run`
//! that started its claude, which keeps claude in a pseudo-terminal
//! ([`crate::term`]), for its screen copy and to write into claude's input.
//! Both ways are a [`Target`]; what to type and when is decided on the same
//! screen lines for both.
//!
//! A successful write says only that the key events are in the console
//! input buffer (behind any input that waits there), not that Claude Code
//! read them or that its turn ended.

use std::path::PathBuf;
use std::time::Duration;

use crate::wire::ConsoleKey;

mod permissions;

pub(crate) fn permission_command(text: &str) -> bool {
    matches!(
        text.split_whitespace().next(),
        Some("/permission" | "/permissions")
    )
}

/// Where the agent presses and types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The console of this claude process (Windows only).
    Console(u32),
    /// The terminal of the `cctg run` behind this socket (Unix only).
    Run(PathBuf),
}

/// `(virtual key, scan code, character, control key state)` of `key`.
pub fn key_event(key: ConsoleKey) -> (u16, u16, u16, u32) {
    match key {
        ConsoleKey::Interrupt => (0x1B, 0x01, 0x1B, 0),
    }
}

/// Writes `key` (down and up) into `target`. Blocking and short; `false`
/// when any step failed.
pub fn press(target: &Target, key: ConsoleKey) -> bool {
    match (target, key) {
        (Target::Console(pid), key) => press_console(*pid, key),
        (Target::Run(socket), ConsoleKey::Interrupt) => crate::term::keys(socket, "\u{1b}"),
    }
}

#[cfg(windows)]
fn press_console(claude_pid: u32, key: ConsoleKey) -> bool {
    use windows_sys::Win32::Foundation::{
        CloseHandle, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::{
        AttachConsole, FreeConsole, INPUT_RECORD, KEY_EVENT, SetConsoleCtrlHandler,
        WriteConsoleInputW,
    };

    let _one = one_at_a_time();
    let (vk, scan, ch, state) = key_event(key);
    let mut records = [INPUT_RECORD::default(), INPUT_RECORD::default()];
    for (record, down) in records.iter_mut().zip([1, 0]) {
        record.EventType = KEY_EVENT as u16;
        // SAFETY: `KeyEvent` is the union member that `EventType = KEY_EVENT`
        // selects; every field is plain data.
        let event = unsafe { &mut record.Event.KeyEvent };
        event.bKeyDown = down;
        event.wRepeatCount = 1;
        event.wVirtualKeyCode = vk;
        event.wVirtualScanCode = scan;
        event.uChar.UnicodeChar = ch;
        event.dwControlKeyState = state;
    }
    let conin: Vec<u16> = "CONIN$\0".encode_utf16().collect();
    // SAFETY: plain Win32 calls with valid arguments: a NUL-terminated wide
    // string, a live array of two initialized records and its length, a
    // handle that is closed once. While attached, Ctrl+C in that console is
    // ignored by this process (`SetConsoleCtrlHandler(None, 1)`), so a user's
    // Ctrl+C cannot end the agent.
    unsafe {
        SetConsoleCtrlHandler(None, 1);
        FreeConsole();
        if AttachConsole(claude_pid) == 0 {
            return false;
        }
        let input = CreateFileW(
            conin.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        );
        let mut written = 0u32;
        let ok = input != INVALID_HANDLE_VALUE
            && WriteConsoleInputW(input, records.as_ptr(), records.len() as u32, &mut written) != 0
            && written == records.len() as u32;
        if input != INVALID_HANDLE_VALUE {
            CloseHandle(input);
        }
        FreeConsole();
        ok
    }
}

#[cfg(not(windows))]
fn press_console(_claude_pid: u32, _key: ConsoleKey) -> bool {
    false
}

/// The prompt glyphs of Claude Code's input box: `❯`, or `>` in consoles
/// that make it fall back to ASCII (seen live in cmd.exe, 2026-09-24).
const PROMPTS: [char; 2] = ['\u{276f}', '>'];

/// How long typing waits for the screen: typed keys before the box is read
/// back; after Enter, a [`panel`] ([`type_command`]) and [`exit_dialog`]
/// ([`type_exit`]), how often they are looked for, how long a found panel
/// gets to fill in, and Esc presses to close the dialog at most.
#[derive(Debug, Clone, Copy)]
struct Waits {
    echo: Duration,
    panel: Duration,
    poll: Duration,
    settle: Duration,
    exit_dialog: Duration,
    exit_escapes: usize,
}

const WAITS: Waits = Waits {
    echo: Duration::from_millis(400),
    panel: Duration::from_secs(2),
    poll: Duration::from_millis(250),
    settle: Duration::from_millis(700),
    exit_dialog: Duration::from_secs(2),
    exit_escapes: 3,
};

/// Longest command [`type_line`] types, in characters (200 before
/// TASK-084). Claude Code 2.1.284 takes input that reaches it in one piece
/// longer than 800 UTF-16 units for a paste and shows `[Pasted text #N]`
/// instead of the text (probe TASK-084: 800 characters in one write are
/// typed, 801 become the placeholder, on the console and the byte path);
/// the placeholder would fail the read-back, and one Backspace erases it
/// whole, so the rest would eat the user's draft. Every text goes in as
/// one write or two (`Run`), so no piece of it can pass 800; the margin is
/// for keys that share its read (a user's keystroke, a focus report).
pub const MAX_LINE_CHARS: usize = 750;

/// Why [`type_line`] may not type a text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Untypable {
    /// Nothing but whitespace.
    Blank,
    /// A control character (a newline would submit early, Esc or Backspace
    /// would edit the box), a line or a paragraph separator.
    NotOneLine,
    /// A character outside the Basic Multilingual Plane (an emoji): one key
    /// event per UTF-16 unit, so the typed text could not be erased again
    /// one Backspace per character.
    OutsideBmp,
    /// More than [`MAX_LINE_CHARS`] characters: `chars` of them.
    TooLong { chars: usize },
}

/// Whether [`type_line`] may type `text`: one non-blank line of at most
/// [`MAX_LINE_CHARS`] characters (see [`Untypable`]).
pub fn typable(text: &str) -> bool {
    untypable(text).is_none()
}

/// Why `text` may not be typed, the first rule it breaks in the order of
/// [`Untypable`]; `None` when it may.
pub fn untypable(text: &str) -> Option<Untypable> {
    let chars = text.chars().count();
    if text.trim().is_empty() {
        Some(Untypable::Blank)
    } else if text
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        Some(Untypable::NotOneLine)
    } else if text.chars().any(|c| u32::from(c) > 0xFFFF) {
        Some(Untypable::OutsideBmp)
    } else if chars > MAX_LINE_CHARS {
        Some(Untypable::TooLong { chars })
    } else {
        None
    }
}

/// What [`type_line`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Typed {
    /// The text and Enter went in.
    Sent,
    /// The input box showed something else, a draft of the user's: the typed
    /// text was erased again and nothing was sent (probe TASK-040 P2: a
    /// draft plus `/exit` is submitted as a prompt).
    Draft,
    /// A console step failed or the box was not found; the typed text, if
    /// any, was erased.
    Failed,
    /// The screen showed the agent view or a running background agent
    /// ([`agents_block`]): nothing was typed. Or `/exit` opened
    /// [`exit_dialog`], which was closed again with Esc: claude stays.
    Agents,
}

/// Whether the screen shows Claude Code's agent view (TASK-047): its input
/// box offers `Message @<agent>…` (seen live 2026-09-25), and a typed line
/// would go to that agent. Background agents on the main screen do not block
/// here: `/exit` opens Claude Code's own "Background work is running" dialog,
/// which [`type_exit`] cancels, and the hub holds updates while subagents
/// run; the agent list's markers show the selected view, not a running
/// agent, so they are not read.
pub fn agents_block(screen: &[String]) -> bool {
    // Only the input box: an earlier prompt "Message @…" in the history
    // above must not block (QA TASK-047).
    input_box(screen).is_some_and(|lines| lines.iter().any(|line| agent_view_prompt(line)))
}

/// A prompt glyph followed by the agent view's placeholder `Message @<x>`.
fn agent_view_prompt(line: &str) -> bool {
    line.trim_start()
        .strip_prefix(PROMPTS)
        .map(str::trim_start)
        .and_then(|rest| rest.strip_prefix("Message @"))
        .and_then(|name| name.chars().next())
        .is_some_and(|first| !first.is_whitespace())
}

/// Whether `screen` shows the dialog Claude Code opens for `/exit` while
/// background work runs (probe TASK-047, 2.1.282): a [`panel`] headed
/// "Background work is running" offering "1. Exit and stop tasks" (selected),
/// "2. Move to background and exit", "3. Stay"; Enter would stop the
/// subagents. Only a panel counts (under the last `▔` edge, no input box
/// after it): the same words in the conversation above do not.
pub fn exit_dialog(screen: &[String]) -> bool {
    let Some(top) = screen.iter().rposition(|line| panel_edge(line)) else {
        return false;
    };
    let below = &screen[top..];
    input_box(below).is_none()
        && below
            .iter()
            .any(|line| line.trim() == "Background work is running")
}

/// The top edge of a [`panel`]: 20 or more `▔` at the start of the line.
fn panel_edge(line: &str) -> bool {
    line.trim_start()
        .chars()
        .take_while(|&c| c == '\u{2594}')
        .count()
        >= 20
}

/// The lines strictly between the last two rule lines (`─` only, 20 or more)
/// of `screen`, blank ones left out: Claude Code's input box. `None`
/// without two rules.
pub fn input_box(screen: &[String]) -> Option<Vec<String>> {
    box_rows(screen).map(|rows| non_blank(&screen[rows]))
}

/// The input box as typing reads it back ([`typed_box`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypedBox {
    /// The non-blank rows of the box without its trailing faint run.
    pub lines: Vec<String>,
    /// The faint run starts right after the last character of `lines`, on
    /// its row: that character may be the first of Claude Code's inline
    /// completion, drawn solid under the cursor ([`typed_shows`]).
    pub ghost_follows: bool,
}

/// [`input_box`] of what was typed, without the box's trailing faint run
/// where the screen read can tell ([`crate::term::Rows`]): the rest of the
/// last row with solid text, from where its faint cells start, and the
/// rows after it (all faint). That run is text nobody typed: Claude Code's
/// placeholder or prompt suggestion in an empty box, or the rest of its
/// inline completion after the cursor (probe TASK-057). Faint text with
/// solid text after it stays (Claude Code dims interim dictation, which is
/// part of the user's draft), and so does everything when the read cannot
/// tell faint text.
pub fn typed_box(rows: &crate::term::Rows) -> Option<TypedBox> {
    let found = box_rows(&rows.lines)?;
    let lines = &rows.lines[found.clone()];
    let whole = TypedBox {
        lines: non_blank(lines),
        ghost_follows: false,
    };
    let Some(solid) = rows.solid.as_ref().filter(|s| s.len() == rows.lines.len()) else {
        return Some(whole);
    };
    let solid = &solid[found];
    let Some(last) = solid.iter().rposition(|row| !row.trim().is_empty()) else {
        return Some(TypedBox {
            lines: Vec::new(),
            ghost_follows: false,
        });
    };
    // Every row before the last solid one shows no faint text, and the
    // last one is solid up to where its faint run starts.
    if solid[..last] != lines[..last] || !lines[last].starts_with(solid[last].as_str()) {
        return Some(whole);
    }
    let ghost_follows = lines[last][solid[last].len()..]
        .chars()
        .next()
        .is_some_and(|c| !c.is_whitespace());
    let mut kept = non_blank(&lines[..last]);
    kept.push(solid[last].clone());
    Some(TypedBox {
        lines: kept,
        ghost_follows,
    })
}

/// The box shows exactly the typed `text` ([`box_shows`]), or `text` and
/// the first character of Claude Code's inline completion. That character
/// is drawn under the cursor, plain or inverse, and only the rest of the
/// completion is faint (Claude Code 2.1.283 `Cursor.render`: the first
/// grapheme of the ghost text as is or through `invert`, the rest through
/// `dim`): so one more character right before the trailing faint run, with
/// no whitespace before it, is taken for it. Enter submits the typed value
/// without the completion (only Tab accepts it; probe TASK-057).
pub fn typed_shows(typed: &TypedBox, text: &str) -> bool {
    box_shows(&typed.lines, text)
        || typed.ghost_follows
            && without_cursor_char(&typed.lines).is_some_and(|lines| box_shows(&lines, text))
}

/// `lines` without the last character of its last row, when a character
/// other than whitespace stands before it on that row.
fn without_cursor_char(lines: &[String]) -> Option<Vec<String>> {
    let (last, rest) = lines.split_last()?;
    let mut chars = last.chars();
    chars.next_back()?;
    let before = chars.as_str();
    before.chars().next_back().filter(|c| !c.is_whitespace())?;
    let mut lines = rest.to_vec();
    lines.push(before.to_owned());
    Some(lines)
}

/// The row indexes strictly between the last two rule lines of `screen`.
fn box_rows(screen: &[String]) -> Option<std::ops::Range<usize>> {
    let rules: Vec<usize> = screen
        .iter()
        .enumerate()
        .filter(|(_, line)| {
            let line = line.trim_end();
            line.chars().count() >= 20 && line.chars().all(|c| c == '\u{2500}')
        })
        .map(|(index, _)| index)
        .collect();
    let [.., top, bottom] = rules[..] else {
        return None;
    };
    Some(top + 1..bottom)
}

fn non_blank(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .cloned()
        .collect()
}

/// The box shows exactly the typed `text` and nothing else. Claude Code
/// puts a no-break space after the prompt glyph (probe TASK-040 P2), which
/// `str::trim` removes like any Unicode space. A `!` typed into an empty box
/// switches Claude Code to bash mode, which may show the `!` in place of the
/// glyph: for a text that starts with `!` that form counts too. A text too
/// long for one row goes on in the next rows of the box, indented, broken
/// after a word (the space dropped) or, without one, inside it (probe
/// TASK-057): the rows are joined back.
pub fn box_shows(lines: &[String], text: &str) -> bool {
    let Some((line, rest)) = lines.split_first() else {
        return false;
    };
    let text = text.trim();
    let joined = |first: &str, text: &str| {
        let pieces = std::iter::once(first.trim()).chain(rest.iter().map(|line| line.trim()));
        !first.trim().is_empty() && joins(pieces, text)
    };
    if line
        .strip_prefix(PROMPTS)
        .is_some_and(|shown| joined(shown, text))
    {
        return true;
    }
    match (text.strip_prefix('!'), line.strip_prefix('!')) {
        (Some(command), Some(shown)) => joined(shown, command.trim()),
        _ => false,
    }
}

/// `text` is `pieces` one after another, with any whitespace between two.
fn joins<'a>(pieces: impl Iterator<Item = &'a str>, text: &str) -> bool {
    let mut rest = text;
    for (index, piece) in pieces.enumerate() {
        if index > 0 {
            rest = rest.trim_start();
        }
        let Some(after) = rest.strip_prefix(piece) else {
            return false;
        };
        rest = after;
    }
    rest.is_empty()
}

/// The text of the panel on `screen`: what `/cost` or `/usage` open in
/// place of the input box (probe 2026-09-24, 2.1.282), under a top edge of
/// `▔`. `None` while an input box is on screen or without that edge. Lines
/// lose their common indent, runs of blank lines and the `↓` scroll mark.
pub fn panel(screen: &[String]) -> Option<String> {
    if input_box(screen).is_some() {
        return None;
    }
    let top = screen.iter().rposition(|line| panel_edge(line))?;
    let lines: Vec<&str> = screen[top + 1..]
        .iter()
        .map(|line| line.trim_end())
        .filter(|line| line.trim() != "\u{2193}")
        .collect();
    let indent = lines
        .iter()
        .filter(|line| !line.is_empty())
        .map(|line| line.bytes().take_while(|&b| b == b' ').count())
        .min()
        .unwrap_or(0);
    let mut text = String::new();
    for line in lines {
        if line.is_empty() {
            if !text.is_empty() && !text.ends_with("\n\n") {
                text.push('\n');
            }
        } else {
            text.push_str(&line[indent..]);
            text.push('\n');
        }
    }
    Some(text.trim_end().to_owned())
}

/// Types `/exit` with [`type_line`]. When it opens [`exit_dialog`], the
/// dialog is closed with Esc (never an option picked) and the answer is
/// [`Typed::Agents`]; [`Typed::Failed`] when it stays open.
pub fn type_exit(target: &Target) -> Typed {
    type_and_watch(target, "/exit", After::ExitDialog).0
}

/// What [`type_and_watch`] looks for once the line went in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum After {
    Nothing,
    Panel,
    ExitDialog,
}

/// Types `text` into `target`, reads the input box back and presses Enter
/// only when it shows nothing but `text`; otherwise erases the typed
/// characters (Backspace deletes before the cursor, where they went). A text
/// that is not [`typable`] is not typed. Blocking, under a second.
pub fn type_line(target: &Target, text: &str) -> Typed {
    type_and_watch(target, text, After::Nothing).0
}

/// [`type_line`], then, once sent, watches the screen for a [`panel`]; a
/// panel that shows up is read and closed with Esc (it waits for Esc and
/// blocks the terminal otherwise). Blocking, up to about three seconds.
pub fn type_command(target: &Target, text: &str) -> (Typed, Option<String>) {
    if permission_command(text) {
        let Some(mut terminal) = open(target) else {
            return (Typed::Failed, None);
        };
        let args: Vec<_> = text.split_whitespace().skip(1).collect();
        return permissions::command(terminal.as_mut(), &args, Duration::from_millis(100));
    }
    type_and_watch(target, text, After::Panel)
}

/// Reads `target` and says whether it shows [`agents_block`]; `false` when
/// it cannot be read. Blocking and short.
pub fn agents_on_screen(target: &Target) -> bool {
    open(target)
        .and_then(|mut terminal| terminal.lines())
        .is_some_and(|screen| agents_block(&screen))
}

/// A claude terminal as typing needs it.
trait Terminal {
    /// The visible rows, right trimmed, with their faint text where known.
    fn rows(&mut self) -> Option<crate::term::Rows>;
    /// The visible rows, right trimmed.
    fn lines(&mut self) -> Option<Vec<String>> {
        self.rows().map(|rows| rows.lines)
    }
    /// Writes `text` as key presses: `\r` is Enter, `\u{8}` Backspace,
    /// `\u{1b}` Esc.
    fn write(&mut self, text: &str) -> bool;
    fn cycle_permission(&mut self) -> bool {
        self.write("\x1b[Z")
    }
}

fn open(target: &Target) -> Option<Box<dyn Terminal>> {
    match target {
        Target::Console(pid) => console(*pid),
        Target::Run(socket) => Some(Box::new(Run(socket.clone()))),
    }
}

fn type_and_watch(target: &Target, text: &str, after: After) -> (Typed, Option<String>) {
    if !typable(text) {
        return (Typed::Failed, None);
    }
    match open(target) {
        Some(mut terminal) => watch(terminal.as_mut(), text, after, WAITS),
        None => (Typed::Failed, None),
    }
}

/// The typing of [`type_and_watch`] on an open terminal.
fn watch(
    terminal: &mut dyn Terminal,
    text: &str,
    after: After,
    waits: Waits,
) -> (Typed, Option<String>) {
    let agents = terminal.lines().is_some_and(|screen| agents_block(&screen));
    let typed = if agents {
        Typed::Agents
    } else if terminal.write(text) {
        std::thread::sleep(waits.echo);
        let shown = terminal
            .rows()
            .and_then(|rows| typed_box(&rows))
            .map(|typed| typed_shows(&typed, text));
        if shown == Some(true) && terminal.write("\r") {
            Typed::Sent
        } else {
            terminal.write(&"\u{8}".repeat(text.chars().count()));
            match shown {
                Some(false) => Typed::Draft,
                _ => Typed::Failed,
            }
        }
    } else {
        Typed::Failed
    };
    match (typed, after) {
        (Typed::Sent, After::Panel) => (typed, close_panel(terminal, waits)),
        (Typed::Sent, After::ExitDialog) => (cancel_exit_dialog(terminal, waits), None),
        _ => (typed, None),
    }
}

/// Waits up to `waits.panel` for a [`panel`]; reads a found one after
/// `waits.settle` and presses Esc. Esc goes only to a panel on screen:
/// without one it would interrupt a turn.
fn close_panel(terminal: &mut dyn Terminal, waits: Waits) -> Option<String> {
    let until = std::time::Instant::now() + waits.panel;
    while std::time::Instant::now() < until {
        std::thread::sleep(waits.poll);
        if terminal.lines().as_deref().and_then(panel).is_some() {
            std::thread::sleep(waits.settle);
            let text = terminal.lines().as_deref().and_then(panel);
            if text.is_some() {
                terminal.write("\u{1b}");
            }
            return text;
        }
    }
    None
}

/// Watches the terminal up to `waits.exit_dialog` after `/exit` for
/// [`exit_dialog`]. Without one claude is exiting: [`Typed::Sent`]. A found
/// one gets Esc (cancel, claude stays), again while it is still shown, at
/// most `waits.exit_escapes` times: [`Typed::Agents`] once it is gone,
/// [`Typed::Failed`] when it stays.
fn cancel_exit_dialog(terminal: &mut dyn Terminal, waits: Waits) -> Typed {
    let mut shown = || terminal.lines().is_some_and(|screen| exit_dialog(&screen));
    let until = std::time::Instant::now() + waits.exit_dialog;
    loop {
        std::thread::sleep(waits.poll);
        if shown() {
            break;
        }
        if std::time::Instant::now() >= until {
            return Typed::Sent;
        }
    }
    for _ in 0..waits.exit_escapes {
        terminal.write("\u{1b}");
        std::thread::sleep(waits.echo);
        if !terminal.lines().is_some_and(|screen| exit_dialog(&screen)) {
            return Typed::Agents;
        }
    }
    Typed::Failed
}

/// The terminal of a `cctg run` (Linux, macOS): every read and write is one
/// ask on its socket.
struct Run(PathBuf);

impl Terminal for Run {
    fn rows(&mut self) -> Option<crate::term::Rows> {
        crate::term::rows(&self.0)
    }

    /// A terminal sends DEL for Backspace. A text goes in as its first
    /// character, then the rest: like typing, a leading `!` or `/` reaches
    /// Claude Code alone (a `!` switches the empty box to bash mode).
    fn write(&mut self, text: &str) -> bool {
        let text = text.replace('\u{8}', "\u{7f}");
        let mut chars = text.chars();
        let (Some(first), rest) = (chars.next(), chars.as_str()) else {
            return true;
        };
        if first.is_control() || rest.is_empty() {
            return crate::term::keys(&self.0, &text);
        }
        crate::term::keys(&self.0, first.encode_utf8(&mut [0; 4])) && {
            std::thread::sleep(Duration::from_millis(50));
            crate::term::keys(&self.0, rest)
        }
    }
}

/// This process attached to a claude console (Windows): detached again and
/// the lock released when dropped.
#[cfg(windows)]
struct Attached {
    _one: std::sync::MutexGuard<'static, ()>,
}

#[cfg(windows)]
fn attach(claude_pid: u32) -> Option<Attached> {
    use windows_sys::Win32::System::Console::{AttachConsole, FreeConsole, SetConsoleCtrlHandler};

    let one = one_at_a_time();
    // SAFETY: plain Win32 calls without pointers; see `press_console`.
    unsafe {
        SetConsoleCtrlHandler(None, 1);
        FreeConsole();
        if AttachConsole(claude_pid) == 0 {
            return None;
        }
    }
    Some(Attached { _one: one })
}

#[cfg(windows)]
fn console(claude_pid: u32) -> Option<Box<dyn Terminal>> {
    attach(claude_pid).map(|console| Box::new(console) as Box<dyn Terminal>)
}

#[cfg(not(windows))]
fn console(_claude_pid: u32) -> Option<Box<dyn Terminal>> {
    None
}

#[cfg(windows)]
impl Drop for Attached {
    fn drop(&mut self) {
        // SAFETY: no arguments.
        unsafe {
            windows_sys::Win32::System::Console::FreeConsole();
        }
    }
}

#[cfg(windows)]
impl Terminal for Attached {
    /// No faint text: the console's attribute words do not carry it (probe
    /// TASK-057: Claude Code's faint placeholder reads as 0x0007, like typed
    /// text).
    fn rows(&mut self) -> Option<crate::term::Rows> {
        visible_lines().map(|lines| crate::term::Rows { lines, solid: None })
    }

    fn write(&mut self, text: &str) -> bool {
        write_text(text)
    }

    fn cycle_permission(&mut self) -> bool {
        write_console("\t", true)
    }
}

/// One console attachment at a time in this process: [`press`] and
/// [`type_line`] both detach from and attach to a console.
#[cfg(windows)]
fn one_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    ONE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Writes `text` as key presses (down and up per character; `\r` is Enter,
/// `\u{8}` Backspace, `\u{1b}` Esc) into the input of the console this
/// process is attached to.
#[cfg(windows)]
pub fn write_text(text: &str) -> bool {
    write_console(text, false)
}

#[cfg(windows)]
fn write_console(text: &str, shift_tab: bool) -> bool {
    use windows_sys::Win32::Foundation::{
        CloseHandle, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::{INPUT_RECORD, KEY_EVENT, WriteConsoleInputW};

    let mut records = Vec::new();
    for unit in text.encode_utf16() {
        let vk = match unit {
            0x0D => 0x0D,
            0x08 => 0x08,
            0x1B => 0x1B,
            _ => 0,
        };
        for down in [1, 0] {
            let mut record = INPUT_RECORD {
                EventType: KEY_EVENT as u16,
                ..Default::default()
            };
            // SAFETY: `KeyEvent` is the member `EventType = KEY_EVENT` selects.
            let event = unsafe { &mut record.Event.KeyEvent };
            event.bKeyDown = down;
            event.wRepeatCount = 1;
            event.wVirtualKeyCode = vk;
            event.uChar.UnicodeChar = unit;
            if shift_tab {
                event.wVirtualKeyCode = 0x09;
                event.wVirtualScanCode = 0x0f;
                event.dwControlKeyState = windows_sys::Win32::System::Console::SHIFT_PRESSED;
            }
            records.push(record);
        }
    }
    let conin: Vec<u16> = "CONIN$\0".encode_utf16().collect();
    // SAFETY: a NUL-terminated wide string, a live record array and its
    // length, a handle closed once.
    unsafe {
        let input = CreateFileW(
            conin.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        );
        if input == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut written = 0u32;
        let ok = WriteConsoleInputW(input, records.as_ptr(), records.len() as u32, &mut written)
            != 0
            && written as usize == records.len();
        CloseHandle(input);
        ok
    }
}

#[cfg(not(windows))]
pub fn write_text(_text: &str) -> bool {
    false
}

/// The visible rows of the console this process is attached to, right
/// trimmed. `None` when there is none.
#[cfg(windows)]
pub fn visible_lines() -> Option<Vec<String>> {
    use windows_sys::Win32::Foundation::{
        CloseHandle, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::{
        CONSOLE_SCREEN_BUFFER_INFO, COORD, GetConsoleScreenBufferInfo, ReadConsoleOutputCharacterW,
    };

    let conout: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
    // SAFETY: a NUL-terminated wide string; every buffer passed is live and
    // as long as the length given with it; the handle is closed once.
    unsafe {
        let output = CreateFileW(
            conout.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        );
        if output == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        if GetConsoleScreenBufferInfo(output, &mut info) == 0 {
            CloseHandle(output);
            return None;
        }
        let width = info.dwSize.X.max(0) as usize;
        let mut lines = Vec::new();
        let mut row = vec![0u16; width];
        for y in info.srWindow.Top..=info.srWindow.Bottom {
            let mut read = 0u32;
            let origin = COORD { X: 0, Y: y };
            if ReadConsoleOutputCharacterW(
                output,
                row.as_mut_ptr(),
                width as u32,
                origin,
                &mut read,
            ) == 0
            {
                break;
            }
            let text = String::from_utf16_lossy(&row[..(read as usize).min(width)]);
            lines.push(text.trim_end().to_owned());
        }
        CloseHandle(output);
        Some(lines)
    }
}

#[cfg(not(windows))]
pub fn visible_lines() -> Option<Vec<String>> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_is_esc() {
        assert_eq!(key_event(ConsoleKey::Interrupt), (0x1B, 0x01, 0x1B, 0));
    }
    fn screen(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|line| (*line).to_owned()).collect()
    }

    const RULE: &str = "────────────────────────────────────────";

    #[test]
    fn the_input_box_is_between_the_last_two_rules() {
        // Probe TASK-040 P2 (safe_idle): the glyph is followed by U+00A0.
        let idle = screen(&[
            " ▐▛███▛█   Claude Code v2.1.281",
            RULE,
            "old box",
            RULE,
            "❯ earlier prompt",
            "",
            RULE,
            "❯\u{a0}/exit",
            RULE,
            "  ⏵⏵ auto mode on (shift+tab to cycle)",
        ]);
        let found = input_box(&idle).unwrap();
        assert_eq!(found, ["❯\u{a0}/exit"]);
        assert!(box_shows(&found, "/exit"));
        assert!(box_shows(&screen(&["❯ /exit  "]), "/exit"));
        assert!(box_shows(&screen(&["> /cost"]), "/cost"));
        assert!(box_shows(&screen(&[">\u{a0}/exit"]), "/exit"));
        // A draft before or after the cursor (P2 safe_draft), a second
        // line, an empty box, no prompt glyph: no exit.
        for lines in [
            &["❯\u{a0}draft text/exit"][..],
            &["❯\u{a0}/exitdraft"],
            &["❯\u{a0}/exit", "  second line"],
            &["❯"],
            &[],
            &["/exit"],
        ] {
            assert!(!box_shows(&screen(lines), "/exit"), "{lines:?}");
        }
        assert_eq!(input_box(&screen(&[RULE, "❯ x"])), None);
        assert_eq!(
            input_box(&screen(&["───", "❯ x", "───"])),
            None,
            "short rules are not rules"
        );
    }

    #[test]
    fn any_typed_line_is_checked_and_a_bang_may_become_the_prompt() {
        let shows = |lines: &[&str], text: &str| box_shows(&screen(lines), text);
        assert!(shows(
            &["❯\u{a0}/compact keep the plan"],
            "/compact keep the plan"
        ));
        assert!(shows(&["❯\u{a0}!echo hi"], "!echo hi"));
        // Bash mode: the `!` stands where the glyph was.
        assert!(shows(&["!\u{a0}echo hi"], "!echo hi"));
        assert!(shows(&["! echo hi"], "! echo hi"));
        for (lines, text) in [
            (&["❯\u{a0}draft!echo hi"][..], "!echo hi"),
            (&["! draft!echo hi"], "!echo hi"),
            // A box already in bash mode takes the typed `!` as text.
            (&["! !echo hi"], "!echo hi"),
            (&["! echo hi"], "/echo hi"),
            (&["❯\u{a0}/compact", "  more"], "/compact"),
            (&["❯"], "/compact"),
        ] {
            assert!(!shows(lines, text), "{lines:?} {text}");
        }
    }

    #[test]
    fn a_panel_is_read_only_without_an_input_box() {
        // Probe 2026-09-24 (2.1.282): `/cost` open, then after Esc.
        let top = format!(
            "{} \u{25d0} medium \u{b7} /effort \u{2594}",
            "\u{2594}".repeat(40)
        );
        let open = screen(&[
            " \u{2590}\u{259b}\u{2588}\u{2588}\u{2588}\u{259b}\u{2588}   Claude Code v2.1.282",
            "",
            &top,
            "   Settings  Status   Config   Usage   Stats",
            "",
            "   Session",
            "   Total cost:            $0.0000",
            "",
            "",
            "   Current session",
            "   \u{2588}\u{2588}\u{2588}\u{258c}          7% used",
            "",
            "                                    \u{2193}",
        ]);
        assert_eq!(
            panel(&open).as_deref(),
            Some(
                "Settings  Status   Config   Usage   Stats\n\nSession\nTotal cost:            \
                 $0.0000\n\nCurrent session\n\u{2588}\u{2588}\u{2588}\u{258c}          7% used"
            )
        );
        // Closed: the box is back. `/context` prints above the box: no panel.
        let closed = screen(&[&top, "   Session", RULE, "\u{276f}", RULE]);
        assert_eq!(panel(&closed), None);
        assert_eq!(panel(&screen(&["   Session", "   Total cost: $0"])), None);
    }

    /// The live case of TASK-047 (2026-09-25), without the user's text: the
    /// view of subagent `maw-qa-medium` open, two background agents working.
    fn agent_view() -> Vec<String> {
        screen(&[
            " \u{2590}\u{259b}\u{2588}\u{2588}\u{2588}\u{259c}\u{258c}   Claude Code v2.1.282",
            "",
            "\u{25cf} Agent(QA pass)",
            "  \u{23bf}  Backgrounded agent",
            "",
            RULE,
            ">\u{a0}Message @maw-qa-medium\u{2026}",
            RULE,
            "  \u{23f5}\u{23f5} auto mode on (shift+tab to cycle) \u{b7} \u{2190} 2 agents",
            "",
            "  ( ) main",
            "  \u{25cf}   maw-qa-medium               Checking git stat\u{2026} 35m 15s \u{b7} \u{2193} 337.7k tokens",
            "  ( ) maw-plan-reviewer-2-medium  Reading hold_fire\u{2026}  6m 10s \u{b7} \u{2193} 189.0k tokens",
        ])
    }

    #[test]
    fn only_the_agent_view_blocks_typing() {
        let live = agent_view();
        assert!(agents_block(&live));
        for line in ["❯\u{a0}Message @general-purpose\u{2026}", "  > Message @x"] {
            assert!(agents_block(&screen(&[RULE, line, RULE])), "{line}");
        }
        // The agent list alone (the view closed) does not block: /exit is
        // guarded by Claude Code's own dialog and the hub.
        let mut list: Vec<String> = live.clone();
        list[6] = ">\u{a0}".into();
        assert!(!agents_block(&list));
        // An earlier prompt in the history does not block, the box does.
        let history = screen(&[
            "\u{276f} Message @bob about the build",
            RULE,
            "\u{276f}\u{a0}",
            RULE,
        ]);
        assert!(!agents_block(&history));
    }

    #[test]
    fn a_plain_screen_does_not_block_typing() {
        let idle = screen(&[
            "\u{25cf} Agent(QA pass)",
            "  \u{23bf}  Done (12 tool uses \u{b7} 40.1k tokens \u{b7} 3m 2s)",
            "",
            RULE,
            "\u{276f}\u{a0}",
            RULE,
            "  \u{23f5}\u{23f5} auto mode on (shift+tab to cycle) \u{b7} \u{2190} 1 agent",
            "  \u{25cf} main",
            "  \u{25ef} general-purpose  Append steps with sleeps          4s \u{b7} \u{2193} 39.6k tokens",
        ]);
        assert!(!agents_block(&idle));
        for lines in [
            &["\u{276f}\u{a0}/exit"][..],
            &["\u{276f}\u{a0}Message me when done"],
            &["\u{276f}\u{a0}Message @"],
            &["Message @x"],
            &[],
        ] {
            assert!(!agents_block(&screen(lines)), "{lines:?}");
        }
    }

    /// The dialog `/exit` opened in the TASK-047 probe (2.1.282) while a
    /// background subagent worked.
    fn probe_exit_dialog() -> Vec<String> {
        screen(&[
            "\u{25cf} Agent(Append steps with sleeps)",
            "  \u{23bf}  Backgrounded agent (\u{2193} to manage \u{b7} ctrl+o to expand)",
            "\u{25cf} launched",
            "\u{273b} Waiting for 1 background agent to finish",
            &"\u{2594}".repeat(120),
            "   Background work is running",
            "   The following will stop when you exit:",
            "   subagent \u{b7} Append steps with sleeps",
            "   \u{276f} 1. Exit and stop tasks",
            "     2. Move to background and exit",
            "     3. Stay",
            "   Enter to confirm \u{b7} Esc to cancel",
        ])
    }

    #[test]
    fn the_exit_dialog_is_seen_only_as_a_panel() {
        assert!(exit_dialog(&probe_exit_dialog()));
        // Rules of an earlier box above the dialog do not hide it.
        let mut earlier = screen(&[RULE, "\u{276f} earlier", RULE]);
        earlier.extend(probe_exit_dialog());
        assert!(exit_dialog(&earlier));
        // Closed with Esc: the input box is back.
        assert!(!exit_dialog(&screen(&[
            "\u{25cf} launched",
            RULE,
            "\u{276f}",
            RULE,
            "  \u{25cf} main",
            "  \u{25ef} general-purpose  x  4s",
        ])));
        // The words in the conversation, above an input box.
        let quoted = screen(&[
            &"\u{2594}".repeat(40),
            "   Background work is running",
            RULE,
            "\u{276f}",
            RULE,
        ]);
        assert!(!exit_dialog(&quoted));
        assert!(!exit_dialog(&screen(&["   Background work is running"])));
        // Another panel (`/cost`).
        let cost = screen(&[&"\u{2594}".repeat(40), "   Session", "   Total cost: $0"]);
        assert!(!exit_dialog(&cost));
    }

    #[test]
    fn only_one_short_plain_line_is_typable() {
        assert!(typable("!echo hi"));
        assert!(typable("/model sonnet"));
        assert!(typable("!echo привет"));
        assert!(typable(&"x".repeat(MAX_LINE_CHARS)));
        assert!(typable(&"я".repeat(MAX_LINE_CHARS)));
        for (text, why) in [
            ("", Untypable::Blank),
            ("   ", Untypable::Blank),
            ("!echo a\nb", Untypable::NotOneLine),
            ("!echo a\rb", Untypable::NotOneLine),
            ("/x\u{1b}[A", Untypable::NotOneLine),
            ("/x\u{8}", Untypable::NotOneLine),
            ("/x\ty", Untypable::NotOneLine),
            ("/x\u{2028}y", Untypable::NotOneLine),
            ("!echo \u{1F600}", Untypable::OutsideBmp),
        ] {
            assert!(!typable(text), "{text:?}");
            assert_eq!(untypable(text), Some(why), "{text:?}");
        }
        let long = "x".repeat(MAX_LINE_CHARS + 1);
        assert!(!typable(&long));
        assert_eq!(
            untypable(&long),
            Some(Untypable::TooLong {
                chars: MAX_LINE_CHARS + 1
            })
        );
        // A line that breaks several rules is refused for the first one.
        assert_eq!(
            untypable(&format!("{long}\n\u{1F600}")),
            Some(Untypable::NotOneLine)
        );
        assert_eq!(
            untypable(&format!("{long}\u{1F600}")),
            Some(Untypable::OutsideBmp)
        );
    }

    /// Claude Code takes a piece of input longer than this, in UTF-16
    /// units, for a paste (2.1.284: `A.key.length>B8`, `B8=800`; probe
    /// TASK-084).
    const PASTE_THRESHOLD: usize = 800;

    #[test]
    fn the_longest_line_stays_under_the_paste_threshold() {
        // A typable text is BMP only: characters are UTF-16 units. Both
        // writes of it together stay under the threshold.
        const { assert!(MAX_LINE_CHARS < PASTE_THRESHOLD) };
        let text = "я".repeat(MAX_LINE_CHARS);
        assert!(typable(&text));
        assert!(text.encode_utf16().count() < PASTE_THRESHOLD);
    }

    #[test]
    fn a_line_of_the_longest_length_is_read_back_over_wrapped_rows() {
        // Probe TASK-084 (2.1.284, 120 columns): 800 characters of
        // `!echo w0001 … END84` in one write, shown in bash mode over seven
        // rows, broken after a word, the rows after the first indented.
        let mut command = "!echo".to_owned();
        let mut i = 1;
        while command.len() + " w0000 END".len() <= MAX_LINE_CHARS {
            command.push_str(&format!(" w{i:04}"));
            i += 1;
        }
        command.push_str(" END");
        command.push_str(&"x".repeat(MAX_LINE_CHARS - command.len()));
        assert_eq!(command.chars().count(), MAX_LINE_CHARS);
        let mut rows = Vec::new();
        let mut row = "!\u{a0}echo".to_owned();
        for word in command["!echo ".len()..].split(' ') {
            if row.chars().count() + 1 + word.len() > 118 {
                rows.push(std::mem::replace(&mut row, format!("  {word}")));
            } else {
                row.push(' ');
                row.push_str(word);
            }
        }
        rows.push(row);
        assert!(rows.len() >= 6, "{}", rows.len());
        assert!(box_shows(&rows, &command));
        // One character less, or more, in any row is not the command.
        let mut short = rows.clone();
        short[3].pop();
        assert!(!box_shows(&short, &command));
        let mut draft = rows.clone();
        draft.last_mut().unwrap().push('z');
        assert!(!box_shows(&draft, &command));
        // The placeholder Claude Code shows for a longer piece is never
        // taken for the text.
        let pasted = screen(&["\u{276f}\u{a0}[Pasted text #1]"]);
        assert!(!box_shows(&pasted, &command));
    }

    #[test]
    fn a_line_of_the_longest_length_goes_through_a_narrow_screen() {
        // The typing both platforms share, on a vt100 copy 100 columns wide
        // and 30 rows high (the box of 750 characters takes 8 rows).
        let text = format!("!echo {}", "abcdefghi ".repeat(80));
        let text = text[..MAX_LINE_CHARS].trim_end().to_owned();
        let mut claude = Wide::default();
        assert_eq!(
            watch(&mut claude, &text, After::Nothing, QUICK),
            (Typed::Sent, None)
        );
        assert_eq!(claude.sent, std::slice::from_ref(&text));
        // With a draft of the user's in the box: every typed character is
        // erased again, the draft stays.
        let mut claude = Wide {
            draft: "fix the".into(),
            ..Wide::default()
        };
        assert_eq!(
            watch(&mut claude, &text, After::Nothing, QUICK),
            (Typed::Draft, None)
        );
        assert_eq!(
            (claude.draft.as_str(), claude.input.as_str()),
            ("fix the", "")
        );
        assert!(claude.sent.is_empty());
    }

    /// A claude stand-in whose box wraps a long input the way Claude Code
    /// does (probe TASK-057/084): 100 columns, broken after a word, the
    /// rows after the first indented by two spaces.
    #[derive(Default)]
    struct Wide {
        draft: String,
        input: String,
        sent: Vec<String>,
    }

    impl Terminal for Wide {
        fn rows(&mut self) -> Option<crate::term::Rows> {
            const COLS: usize = 100;
            let value = format!("{}{}", self.draft, self.input);
            let mut rows = vec!["\u{25cf} earlier answer".to_owned(), RULE.to_owned()];
            let mut row = "\u{276f}\u{a0}".to_owned();
            for (index, word) in value.split(' ').enumerate() {
                if index > 0 && row.chars().count() + 1 + word.chars().count() > COLS {
                    rows.push(std::mem::replace(&mut row, format!("  {word}")));
                } else {
                    if index > 0 {
                        row.push(' ');
                    }
                    row.push_str(word);
                }
            }
            rows.push(row);
            rows.push(RULE.to_owned());
            rows.push("  \u{23f5}\u{23f5} auto mode on".to_owned());
            assert!(rows.len() <= 30, "the box fits the screen");
            let mut screen = crate::term::Screen::new(30, COLS as u16 + 20);
            screen.feed(rows.join("\r\n").as_bytes());
            screen.rows()
        }

        fn write(&mut self, text: &str) -> bool {
            for c in text.chars() {
                match c {
                    '\r' => {
                        self.sent.push(format!("{}{}", self.draft, self.input));
                        self.draft.clear();
                        self.input.clear();
                    }
                    '\u{8}' => {
                        if self.input.pop().is_none() {
                            self.draft.pop();
                        }
                    }
                    c => self.input.push(c),
                }
            }
            true
        }
    }

    /// A claude stand-in for [`watch`], the typing both platforms share: an
    /// input box that echoes what is typed after the user's `draft`
    /// (Backspace erases, the typed text first), Enter submits; `/cost`
    /// opens a panel, `/exit` opens the background-work dialog while `busy`,
    /// Esc closes either (unless `stuck`). `view`: the agent view is open.
    /// `ghost`: text Claude Code shows after the input, drawn the way its
    /// renderer does (probe TASK-057): in an empty box a faint prompt
    /// suggestion; after typed text an inline completion, its first
    /// character under the cursor (plain, or inverse when `inverse`), the
    /// rest faint. `interim`: the draft is drawn faint (interim dictation).
    /// The screen goes through the vt100 copy of `cctg run`; faint text is
    /// told apart only when `faint` (a Unix screen, not a Windows console).
    #[derive(Default)]
    struct Fake {
        draft: String,
        input: String,
        ghost: String,
        inverse: bool,
        interim: bool,
        faint: bool,
        panel: bool,
        dialog: bool,
        busy: bool,
        stuck: bool,
        view: bool,
        sent: Vec<String>,
        escapes: usize,
    }

    impl Fake {
        /// The bytes Claude Code would draw for the screen.
        fn drawn(&self) -> String {
            let mut lines = vec!["\u{25cf} earlier answer".to_owned()];
            if self.panel {
                lines.push("\u{2594}".repeat(40));
                lines.push("   Session".to_owned());
                lines.push("   Total cost: $0".to_owned());
            } else if self.dialog {
                lines.extend(probe_exit_dialog());
            } else {
                let draft = if self.interim && !self.draft.is_empty() {
                    format!("\x1b[2m{}\x1b[22m", self.draft)
                } else {
                    self.draft.clone()
                };
                let shown = format!("{draft}{}", self.input);
                let (shown, ghost) = if self.draft.is_empty() && self.input.is_empty() {
                    let placeholder = if self.view {
                        "Message @qa\u{2026}"
                    } else {
                        self.ghost.as_str()
                    };
                    (String::new(), format!("\x1b[2m{placeholder}\x1b[22m"))
                } else {
                    let mut chars = self.ghost.chars();
                    let first = chars.next().map(String::from).unwrap_or_default();
                    let under = if self.inverse && !first.is_empty() {
                        format!("\x1b[7m{first}\x1b[27m")
                    } else {
                        first
                    };
                    let rest = chars.as_str();
                    let rest = if rest.is_empty() {
                        String::new()
                    } else {
                        format!("\x1b[2m{rest}\x1b[22m")
                    };
                    (shown, format!("{under}{rest}"))
                };
                lines.push(RULE.to_owned());
                lines.push(format!("\u{276f}\u{a0}{shown}{ghost}"));
                lines.push(RULE.to_owned());
            }
            lines.join("\r\n")
        }
    }

    impl Terminal for Fake {
        fn rows(&mut self) -> Option<crate::term::Rows> {
            let mut screen = crate::term::Screen::new(16, 140);
            screen.feed(self.drawn().as_bytes());
            let rows = screen.rows()?;
            Some(crate::term::Rows {
                solid: rows.solid.filter(|_| self.faint),
                lines: rows.lines,
            })
        }

        fn write(&mut self, text: &str) -> bool {
            for c in text.chars() {
                match c {
                    '\r' => {
                        let line = format!("{}{}", self.draft, self.input);
                        self.draft.clear();
                        self.input.clear();
                        self.panel = line == "/cost";
                        self.dialog = line == "/exit" && self.busy;
                        self.sent.push(line);
                    }
                    '\u{8}' => {
                        if self.input.pop().is_none() {
                            self.draft.pop();
                        }
                    }
                    '\u{1b}' => {
                        self.escapes += 1;
                        if !self.stuck {
                            self.panel = false;
                            self.dialog = false;
                        }
                    }
                    c => self.input.push(c),
                }
            }
            true
        }
    }

    const QUICK: Waits = Waits {
        echo: Duration::from_millis(1),
        panel: Duration::from_millis(50),
        poll: Duration::from_millis(1),
        settle: Duration::from_millis(1),
        exit_dialog: Duration::from_millis(50),
        exit_escapes: 3,
    };

    #[test]
    fn a_line_goes_in_only_into_an_empty_box() {
        let mut claude = Fake::default();
        let typed = watch(&mut claude, "/model sonnet", After::Nothing, QUICK);
        assert_eq!(typed, (Typed::Sent, None));
        assert_eq!(claude.sent, ["/model sonnet"]);
        // A draft of the user's: the typed text is erased, the draft stays.
        let mut claude = Fake {
            draft: "fix the".into(),
            ..Fake::default()
        };
        assert_eq!(
            watch(&mut claude, "/exit", After::ExitDialog, QUICK),
            (Typed::Draft, None)
        );
        assert!(claude.sent.is_empty());
        assert_eq!(
            (claude.draft.as_str(), claude.input.as_str()),
            ("fix the", "")
        );
        // The agent view: nothing is typed at all.
        let mut claude = Fake {
            view: true,
            ..Fake::default()
        };
        assert_eq!(
            watch(&mut claude, "!ls", After::Nothing, QUICK),
            (Typed::Agents, None)
        );
        assert!(claude.sent.is_empty() && claude.input.is_empty());
    }

    /// Types `text` into a [`Fake`] and says what [`watch`] did and what
    /// was sent.
    fn typed_into(mut claude: Fake, text: &str) -> (Typed, Vec<String>) {
        let (typed, _) = watch(&mut claude, text, After::Nothing, QUICK);
        if typed != Typed::Sent {
            assert!(claude.input.is_empty(), "typed text left: {typed:?}");
        }
        (typed, claude.sent)
    }

    #[test]
    fn an_inline_completion_is_not_a_draft() {
        // An inline completion after the typed text, drawn as Claude Code
        // 2.1.283 draws it: the first character under the cursor, plain
        // (hardware cursor) or inverse (painted cursor), the rest faint.
        // Enter submits only the typed value.
        let text = "!curl -s localhost/api";
        for inverse in [false, true] {
            let claude = Fake {
                ghost: "/v1/items".into(),
                inverse,
                faint: true,
                ..Fake::default()
            };
            assert_eq!(
                typed_into(claude, text),
                (Typed::Sent, vec![text.to_owned()]),
                "inverse {inverse}"
            );
        }
        // A completion that starts with a space: the space is under the
        // cursor.
        let claude = Fake {
            ghost: " -la".into(),
            faint: true,
            ..Fake::default()
        };
        assert_eq!(typed_into(claude, "!ls"), (Typed::Sent, vec!["!ls".into()]));
        // A completion of one character has no faint rest to tell it by:
        // refused, the safe way.
        let claude = Fake {
            ghost: "x".into(),
            faint: true,
            ..Fake::default()
        };
        assert_eq!(typed_into(claude, "!ls"), (Typed::Draft, vec![]));
        // A screen read that cannot tell faint text (a Windows console, a
        // `cctg run` older than the `rows` ask) keeps refusing, as before.
        let claude = Fake {
            ghost: "/v1/items".into(),
            ..Fake::default()
        };
        assert_eq!(typed_into(claude, text), (Typed::Draft, vec![]));
    }

    #[test]
    fn a_draft_still_blocks_with_faint_text_around() {
        // A draft of the user's before the typed text, a completion after.
        let claude = Fake {
            draft: "fix the".into(),
            ghost: " tests".into(),
            faint: true,
            ..Fake::default()
        };
        assert_eq!(typed_into(claude, "/exit"), (Typed::Draft, vec![]));
        // Faint text with solid text after it (Claude Code dims interim
        // dictation, which is the user's) is a draft, completion or not.
        for ghost in ["", "/v1/items"] {
            let claude = Fake {
                draft: "hello ".into(),
                interim: true,
                ghost: ghost.into(),
                faint: true,
                ..Fake::default()
            };
            assert_eq!(
                typed_into(claude, "!curl -s localhost/api"),
                (Typed::Draft, vec![]),
                "{ghost:?}"
            );
        }
    }

    /// The input box of `drawn` (rules around it) on a vt100 screen of
    /// `cols` columns, as `cctg run` reads it.
    fn box_of(drawn: &str, cols: u16) -> TypedBox {
        let rule = "\u{2500}".repeat(20);
        let mut screen = crate::term::Screen::new(8, cols);
        screen.feed(format!("{rule}\r\n{drawn}\r\n{rule}").as_bytes());
        typed_box(&screen.rows().unwrap()).unwrap()
    }

    #[test]
    fn only_the_trailing_faint_run_is_left_out() {
        const GLYPH: &str = "\u{276f}\u{a0}";
        let text = "!curl -s localhost/api";
        let shows = |drawn: &str| typed_shows(&box_of(&format!("{GLYPH}{drawn}"), 60), text);
        // Our text, then the completion's first character and faint rest.
        assert!(shows("!curl -s localhost/api/\x1b[2mv1\x1b[22m"));
        assert!(shows(
            "!curl -s localhost/api\x1b[7m/\x1b[27m\x1b[2mv1\x1b[22m"
        ));
        assert!(shows("!curl -s localhost/api\x1b[2m/v1\x1b[22m"));
        for drawn in [
            // Two characters before the faint run: one is the user's.
            "!curl -s localhost/apiZ/\x1b[2mv1\x1b[22m",
            // A space before that character: the user's too.
            "!curl -s localhost/api /\x1b[2mv1\x1b[22m",
            // One more character and no faint run after it.
            "!curl -s localhost/apiZ",
            // Faint text in the middle, solid text after it.
            "\x1b[2mhello \x1b[22m!curl -s localhost/api",
            "!curl -s \x1b[2mhello \x1b[22mlocalhost/api",
        ] {
            assert!(!shows(drawn), "{drawn:?}");
        }
        // With faint cells in the middle, nothing is left out.
        let kept = box_of(
            &format!("{GLYPH}ab\x1b[2mcd\x1b[22mef\x1b[2mgh\x1b[22m"),
            60,
        );
        assert_eq!(kept.lines, [format!("{GLYPH}abcdefgh")]);
        assert!(!kept.ghost_follows);
        // An empty box with a faint prompt suggestion: nothing typed.
        let empty = box_of(&format!("{GLYPH}\x1b[2mTry it\x1b[22m"), 60);
        assert_eq!(empty.lines, ["\u{276f}"]);
        assert!(!empty.ghost_follows);
    }

    #[test]
    fn a_wrapped_line_with_a_completion_is_joined_back() {
        // 30 columns: the command wraps once (indented, the space at the
        // break dropped), its last row ends with the completion, whose
        // faint rest goes on in a row of its own.
        let text = "!echo alpha beta gamma delta epsilon";
        let drawn = "!\u{a0}echo alpha beta gamma delta\r\n  epsilon\x1b[7m-\x1b[27m\x1b[2m-flag\x1b[22m\r\n\x1b[2m  other\x1b[22m";
        let typed = box_of(drawn, 30);
        assert_eq!(
            typed.lines,
            ["!\u{a0}echo alpha beta gamma delta", "  epsilon-"]
        );
        assert!(typed.ghost_follows);
        assert!(typed_shows(&typed, text));
        // A faint row between two rows of solid text is not left out.
        let drawn = "!\u{a0}echo alpha beta gamma delta\r\n\x1b[2m  zeta\x1b[22m\r\n  epsilon";
        assert!(!typed_shows(&box_of(drawn, 30), text));
    }

    #[test]
    fn the_typed_box_leaves_out_faint_text_only_where_known() {
        let lines = screen(&[RULE, "\u{276f}\u{a0}!ls -la", "  more", RULE]);
        let rows = |solid: Option<&[&str]>| crate::term::Rows {
            lines: lines.clone(),
            solid: solid.map(screen),
        };
        let whole = Some(TypedBox {
            lines: screen(&["\u{276f}\u{a0}!ls -la", "  more"]),
            ghost_follows: false,
        });
        assert_eq!(typed_box(&rows(None)), whole);
        // Solid rows that do not match the screen are not used.
        assert_eq!(typed_box(&rows(Some(&["\u{276f}\u{a0}!ls"]))), whole);
        assert_eq!(
            typed_box(&crate::term::Rows {
                lines: screen(&["\u{276f} x"]),
                solid: None
            }),
            None
        );
    }

    #[test]
    fn a_line_wrapped_in_the_box_is_joined_back() {
        // Probe TASK-057 (2.1.283, 120 columns): a bash command broken after
        // a word, a line without spaces broken inside it.
        let words = (0..25)
            .map(|i| format!("word{i:02}"))
            .collect::<Vec<_>>()
            .join(" ");
        let (head, tail) = words.split_at(words.find(" word16").unwrap());
        let command = format!("!echo {words}");
        let shown = [format!("!\u{a0}echo {head}"), format!(" {tail}")];
        assert!(box_shows(&shown, &command));
        let glyph = [format!("\u{276f}\u{a0}echo {head}"), format!(" {tail}")];
        assert!(box_shows(&glyph, &format!("echo {words}")));
        let xs = "x".repeat(150);
        let hard = [
            format!("\u{276f}\u{a0}{}", &xs[..118]),
            format!("  {}", &xs[118..]),
        ];
        assert!(box_shows(&hard, &xs));
        // Anything more or less than the typed text still counts as a draft:
        // a draft line after or before it, a missing piece, a glyph alone.
        for (lines, text) in [
            (&["\u{276f}\u{a0}/exit", "  draft"][..], "/exit"),
            (&["\u{276f}\u{a0}draft", "  /exit"], "/exit"),
            (&["\u{276f}", "  /exit"], "/exit"),
            (&["\u{276f}\u{a0}!echo a", "  b"], "!echo a b c"),
            (&["\u{276f}\u{a0}!echo a", "  bc"], "!echo a b"),
        ] {
            assert!(!box_shows(&screen(lines), text), "{lines:?} {text}");
        }
    }

    #[test]
    fn a_panel_is_read_and_closed_and_esc_goes_only_to_a_panel() {
        let mut claude = Fake::default();
        assert_eq!(
            watch(&mut claude, "/cost", After::Panel, QUICK),
            (Typed::Sent, Some("Session\nTotal cost: $0".to_owned()))
        );
        assert_eq!((claude.panel, claude.escapes), (false, 1));
        let mut claude = Fake::default();
        assert_eq!(
            watch(&mut claude, "/compact", After::Panel, QUICK),
            (Typed::Sent, None)
        );
        assert_eq!(
            claude.escapes, 0,
            "no Esc without a panel: it would interrupt"
        );
    }

    #[test]
    fn the_background_work_dialog_of_exit_is_cancelled() {
        let mut claude = Fake::default();
        assert_eq!(
            watch(&mut claude, "/exit", After::ExitDialog, QUICK),
            (Typed::Sent, None)
        );
        assert_eq!(claude.escapes, 0);
        let mut claude = Fake {
            busy: true,
            ..Fake::default()
        };
        assert_eq!(
            watch(&mut claude, "/exit", After::ExitDialog, QUICK),
            (Typed::Agents, None)
        );
        assert_eq!((claude.dialog, claude.escapes), (false, 1));
        let mut claude = Fake {
            busy: true,
            stuck: true,
            ..Fake::default()
        };
        assert_eq!(
            watch(&mut claude, "/exit", After::ExitDialog, QUICK),
            (Typed::Failed, None)
        );
        assert_eq!(claude.escapes, 3);
    }

    #[test]
    fn a_run_terminal_that_does_not_answer_gets_nothing() {
        let target = Target::Run(std::env::temp_dir().join("cctg-no-such-run.sock"));
        assert_eq!(type_line(&target, "/cost"), Typed::Failed);
        assert!(!agents_on_screen(&target));
        assert!(!press(&target, ConsoleKey::Interrupt));
    }

    // A console `press` is not called here: it detaches the calling process
    // from its console, which would take the test runner's terminal output
    // with it. The live probe (TASK-029 `scratch/planner/probe`) covers it.
}
