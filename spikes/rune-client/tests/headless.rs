//! Criteria 2-4 (and the motion rules of 9) checked on a headless runtime: no window, no GPU.

use rune::{App, ElementInfo, Env, Ime, Key, KeyEvent, Mods, Runtime};
use rune_client::stage::{FLAG_LIGHT, FLAG_RING, RING_SECONDS, STAGE, frame_params, slot_data};
use rune_client::state::State;
use rune_client::{scene, spec};

const DT: f64 = 1.0 / 60.0;

fn runtime(size: (f32, f32), scenes: &[&str]) -> Runtime<State> {
    let mut rt = App::new(spec()).headless_runtime(size, Env::new(true, 1.0));
    for name in scenes {
        scene(name)(&mut rt.state);
    }
    rt.frame(0.0);
    settle(&mut rt, 5);
    rt
}

fn settle(rt: &mut Runtime<State>, frames: usize) {
    for _ in 0..frames {
        rt.frame(DT);
    }
}

fn find(rt: &Runtime<State>, key: &str) -> Option<ElementInfo> {
    rt.elements()
        .into_iter()
        .find(|e| !e.exiting && e.key.as_deref() == Some(key))
}

fn rect(rt: &Runtime<State>, key: &str) -> [f32; 4] {
    find(rt, key)
        .unwrap_or_else(|| panic!("no element {key}"))
        .rect
}

fn keyed(rt: &Runtime<State>, prefix: &str) -> Vec<ElementInfo> {
    rt.elements()
        .into_iter()
        .filter(|e| !e.exiting && e.key.as_deref().is_some_and(|k| k.starts_with(prefix)))
        .collect()
}

fn center(r: [f32; 4]) -> (f32, f32) {
    (r[0] + r[2] / 2.0, r[1] + r[3] / 2.0)
}

fn scroll_to(rt: &mut Runtime<State>, y: f32) {
    rt.update(move |_, tx| tx.scroll_to("conversation", 0.0, y));
    settle(rt, 20);
}

/// Message rows whose rect overlaps the conversation viewport, top to bottom.
fn visible_rows(rt: &Runtime<State>) -> Vec<ElementInfo> {
    let view = rect(rt, "conversation");
    let mut rows: Vec<_> = keyed(rt, "msg-")
        .into_iter()
        .filter(|e| e.rect[1] + e.rect[3] > view[1] + 0.5 && e.rect[1] < view[1] + view[3] - 0.5)
        .collect();
    rows.sort_by(|a, b| a.rect[1].total_cmp(&b.rect[1]));
    rows
}

fn click(rt: &mut Runtime<State>, (x, y): (f32, f32)) {
    rt.pointer_move(x, y);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(DT);
}

fn focus_composer(rt: &mut Runtime<State>) {
    let at = center(rect(rt, "composer"));
    click(rt, at);
}

fn key(key: Key, mods: Mods) -> KeyEvent {
    KeyEvent { key, mods }
}

#[test]
fn mounted_rows_bounded() {
    let mut counts = Vec::new();
    for n in ["list-500", "list-5000"] {
        let mut rt = runtime((1280.0, 800.0), &[n]);
        let bottom = keyed(&rt, "msg-").len();
        scroll_to(&mut rt, 0.0);
        let top = keyed(&rt, "msg-").len();
        // fixture(500) is a prefix of fixture(5000): at the same offset both show the same rows.
        scroll_to(&mut rt, 20_000.0);
        let middle = keyed(&rt, "msg-").len();
        assert!(
            bottom > 0 && top > 0 && middle > 0,
            "{n}: rows {bottom} {top} {middle}"
        );
        counts.push((bottom, top, middle));
    }
    let (small, big) = (counts[0], counts[1]);
    eprintln!("mounted msg-* rows (bottom, top, middle): 500 {small:?}, 5000 {big:?}");
    assert!(
        big.0 <= small.0 + 4 && big.1 <= small.1 + 4 && big.2 <= small.2 + 4,
        "500 {small:?} vs 5000 {big:?}"
    );
}

#[test]
fn scroll_commits_only_on_window_moves() {
    let mut rt = runtime((1280.0, 800.0), &["list-5000"]);
    rt.check_live_only(false);
    scroll_to(&mut rt, 20_000.0);
    let (x, y) = center(rect(&rt, "conversation"));
    rt.pointer_move(x, y);
    settle(&mut rt, 5);
    let before = rt.stats.commits;
    let offset = rt.state.scroll_y.get();
    for _ in 0..120 {
        rt.wheel_xy(x, y, 0.0, -40.0);
        rt.frame(DT);
    }
    let scrolled = (rt.state.scroll_y.get() - offset).abs();
    let commits = rt.stats.commits - before;
    let viewport = rect(&rt, "conversation")[3];
    eprintln!("scrolled {scrolled} pt over 120 frames, viewport {viewport} pt, commits +{commits}");
    assert!(scrolled > 1000.0, "the list did not scroll: {scrolled}");
    // Scrolled frames do not commit; only moving the mounted window does (rune virtual_rows
    // "window-move commits", one per ~viewport scrolled at the default overscan/edge).
    let window_moves = (scrolled / viewport).ceil() as u64 + 1;
    assert!(
        commits <= window_moves,
        "{commits} commits for {scrolled} pt: more than window moves ({window_moves})"
    );
}

#[test]
fn pointer_light_does_not_commit() {
    let mut rt = runtime((1280.0, 800.0), &["glass"]);
    rt.check_live_only(false);
    let before = rt.stats.commits;
    let mut last = [0.0, 0.0];
    for i in 0..60 {
        last = [100.0 + i as f32 * 10.0, 5.0];
        rt.pointer_move(last[0], last[1]);
        rt.frame(DT);
    }
    assert_eq!(
        rt.stats.commits - before,
        0,
        "pointer moves committed the view"
    );
    assert_eq!(rt.state.pointer.get(), last);
}

#[test]
fn ring_on_press() {
    let mut rt = runtime((1280.0, 800.0), &["glass"]);
    rt.check_live_only(false);
    let before = rt.stats.commits;
    let seq = rt.state.ring.seq;
    click(&mut rt, (5.0, 400.0));
    settle(&mut rt, 3);
    assert_eq!(rt.state.ring.seq, seq + 1);
    assert_eq!(rt.state.ring.at, [5.0, 400.0]);
    assert_eq!(
        rt.stats.commits - before,
        0,
        "a background click committed the view"
    );
}

#[test]
fn stage_motion_rules() {
    let p = [10.0, 20.0];
    let (u, animating) = frame_params(false, None, p);
    assert!(!animating);
    assert_eq!(u.flags, FLAG_LIGHT);
    assert_eq!(u.m, p);
    let (u, animating) = frame_params(false, Some(0.3), p);
    assert!(animating);
    assert_eq!(u.flags, FLAG_LIGHT | FLAG_RING);
    assert_eq!(u.ring_age, 0.3);
    for age in [RING_SECONDS, 2.0, -0.1] {
        let (u, animating) = frame_params(false, Some(age), p);
        assert!(!animating, "age {age}");
        assert_eq!(u.flags & FLAG_RING, 0);
    }
    let (u, animating) = frame_params(true, Some(0.3), p);
    assert!(!animating);
    assert_eq!(u.flags, 0, "reduced motion: light and ring off");
    let (a, _) = frame_params(false, None, p);
    let (b, _) = frame_params(false, Some(0.5), [500.0, 1.0]);
    assert_eq!(a.t_static, b.t_static, "static layers never advance");
}

#[test]
fn anchor_survives_growth() {
    let mut rt = runtime((1280.0, 800.0), &["list-500"]);
    scroll_to(&mut rt, 120.0 * 250.0);
    let rows = visible_rows(&rt);
    let first = rows.first().expect("visible rows").clone();
    let first_key = first.key.clone().unwrap();
    let idx = rt
        .state
        .msgs
        .iter()
        .position(|m| format!("msg-{}", m.id) == first_key)
        .unwrap();
    assert!(idx > 0);
    rt.update(move |s, _| {
        for _ in 0..20 {
            s.msgs[idx - 1]
                .text
                .push_str("\n\nДописанная строка, строка растёт выше видимой области.");
        }
    });
    settle(&mut rt, 20);
    let after = visible_rows(&rt);
    let now = after.first().expect("visible rows after growth");
    eprintln!(
        "first visible {first_key} at y {} -> {:?} at y {}",
        first.rect[1], now.key, now.rect[1]
    );
    assert_eq!(now.key.as_deref(), Some(first_key.as_str()));
    assert!(
        (now.rect[1] - first.rect[1]).abs() <= 1.0,
        "anchor moved {} -> {}",
        first.rect[1],
        now.rect[1]
    );
}

#[test]
fn ime_japanese() {
    let mut rt = runtime((1280.0, 800.0), &["brief"]);
    focus_composer(&mut rt);
    rt.ime(Ime::Preedit("にほんご".into(), Some((0, 12)), vec![]));
    rt.frame(DT);
    rt.key(key(Key::Enter, Mods::default()));
    rt.frame(DT);
    assert!(
        rt.state.sent.is_empty(),
        "Enter during composition sent {:?}",
        rt.state.sent
    );
    rt.ime(Ime::Commit("日本語".into()));
    rt.frame(DT);
    assert_eq!(rt.state.draft.text, "日本語");
    rt.key(key(Key::Enter, Mods::default()));
    rt.frame(DT);
    assert_eq!(
        rt.state.sent,
        vec!["日本語".to_string()],
        "Enter after commit sends"
    );
}

#[test]
fn cyrillic_and_paste() {
    let mut rt = runtime((1280.0, 800.0), &["brief"]);
    focus_composer(&mut rt);
    rt.key(key(Key::Text("привет".into()), Mods::default()));
    rt.frame(DT);
    rt.paste("строка1\r\nstroka2\n日本");
    rt.frame(DT);
    assert_eq!(rt.state.draft.text, "приветстрока1\nstroka2\n日本");
    let shift = Mods {
        shift: true,
        ..Mods::default()
    };
    rt.key(key(Key::Enter, shift));
    rt.frame(DT);
    assert!(rt.state.sent.is_empty(), "Shift+Enter must not send");
    assert_eq!(
        rt.state.draft.text.matches('\n').count(),
        3,
        "Shift+Enter breaks the line"
    );
}

#[test]
fn copy_inside_message() {
    let mut rt = runtime((1280.0, 800.0), &["brief"]);
    let view = rect(&rt, "conversation");
    let target = rt
        .elements()
        .into_iter()
        .filter(|e| !e.exiting && e.path.contains("msg-") && e.role == "text")
        .filter(|e| e.rect[1] > view[1] && e.rect[1] + e.rect[3] < view[1] + view[3])
        .find(|e| {
            e.text.as_deref().is_some_and(|t| {
                t.chars().count() > 12
                    && !t.starts_with(char::is_whitespace)
                    && t.split_whitespace()
                        .next()
                        .is_some_and(|w| w.chars().count() >= 4)
            })
        })
        .expect("a visible text run in a message");
    let text = target.text.clone().unwrap();
    let at = (target.rect[0] + 6.0, target.rect[1] + 8.0);
    rt.pointer_move(at.0, at.1);
    for _ in 0..2 {
        rt.pointer_down(at.0, at.1);
        rt.pointer_up(at.0, at.1);
        rt.frame(0.05);
    }
    let selected = rt.selected_text().expect("a double click selects a word");
    eprintln!("double click in {text:?} selected {selected:?}");
    // Windows word selection takes the word with its trailing space.
    let word = selected.trim_end();
    assert!(
        !word.is_empty() && !word.contains(char::is_whitespace),
        "{selected:?}"
    );
    assert!(text.contains(&selected));
    rt.key(key(
        Key::Command('c'),
        Mods {
            cmd: true,
            ..Mods::default()
        },
    ));
    rt.frame(DT);
    let copied = rt
        .copy_request
        .take()
        .expect("Ctrl+C asks the clipboard to write");
    assert_eq!(copied.content().text(), selected);
}

#[test]
fn narrow_one_column() {
    for (w, h) in [
        (320.0, 780.0),
        (360.0, 780.0),
        (390.0, 844.0),
        (430.0, 932.0),
    ] {
        let rt = runtime((w, h), &["narrow-360"]);
        assert!(
            find(&rt, "rail").is_none()
                && find(&rt, "sessions").is_none()
                && find(&rt, "inspector").is_none(),
            "{w}: side panels shown"
        );
        assert!(find(&rt, "tabs").is_some(), "{w}: no bottom tabs");
        let c = rect(&rt, "conversation");
        assert!(
            c[0] >= 0.0 && c[0] <= 24.0 && c[0] + c[2] <= w && c[2] >= w - 48.0,
            "{w}: conversation {c:?}"
        );
    }
}

#[test]
fn brief_vs_full() {
    let brief = runtime((1280.0, 800.0), &["brief"]);
    assert!(!keyed(&brief, "tool-").is_empty(), "brief shows tool lines");
    assert!(
        keyed(&brief, "tool-out-").is_empty(),
        "brief shows no tool output"
    );
    let full = runtime((1280.0, 800.0), &["full"]);
    assert!(
        !keyed(&full, "tool-out-").is_empty(),
        "full shows tool output"
    );
    for rt in [&brief, &full] {
        let c = rect(rt, "conversation");
        assert!(c[0] + c[2] <= 1280.0);
        for row in keyed(rt, "msg-") {
            assert!(
                row.rect[2] <= c[2] + 1.0,
                "{:?} is {} wide in a {} conversation",
                row.key,
                row.rect[2],
                c[2]
            );
        }
    }
}

/// TASK_FINAL items 11 and 12: with an active OS backdrop the root drops its base fill and the
/// stage slot asks the shader for translucent light only; without one (headless default, web,
/// fallbacks) the root keeps the dark base and the stage draws its placeholder desktop.
#[test]
fn window_backdrop_paths() {
    use rune::WindowBackdrop;
    let stage_data = |rt: &Runtime<State>| rt.effect_slot(STAGE).expect("stage slot").data;
    let root_alpha = |rt: &Runtime<State>| find(rt, "root").expect("root").fill.a;

    let mut rt = runtime((1280.0, 800.0), &["glass"]);
    assert_eq!(stage_data(&rt), slot_data(false));
    assert_eq!(root_alpha(&rt), 1.0, "no backdrop: opaque dark base");
    let panels = keyed(&rt, "")
        .into_iter()
        .filter(|e| ["rail", "sessions", "main", "inspector"].contains(&e.key.as_deref().unwrap()))
        .collect::<Vec<_>>();
    assert_eq!(panels.len(), 4);
    assert!(
        panels.iter().all(|p| p.backdrop_blur > 0.0),
        "glass panels blur"
    );

    for backdrop in [WindowBackdrop::Acrylic, WindowBackdrop::Blur] {
        rt.set_window_backdrop_supported(backdrop, true);
        rt.set_window_backdrop(backdrop);
        settle(&mut rt, 2);
        assert_eq!(
            stage_data(&rt),
            slot_data(true),
            "{backdrop:?}: translucent stage"
        );
        let a = root_alpha(&rt);
        match backdrop {
            WindowBackdrop::Blur => assert!(a > 0.0 && a < 1.0, "Blur keeps a tint: {a}"),
            _ => assert_eq!(a, 0.0, "Acrylic: DWM tints, no fill"),
        }
    }

    rt.set_window_backdrop(WindowBackdrop::None);
    settle(&mut rt, 2);
    assert_eq!(stage_data(&rt), slot_data(false), "back to the placeholder");
    assert_eq!(root_alpha(&rt), 1.0);

    // macOS native window: rune reports no backdrop, the root's system material is the live one.
    // Injected through the state so this branch runs on every OS.
    rt.update(|s, _| s.system_material = true);
    settle(&mut rt, 2);
    assert_eq!(
        stage_data(&rt),
        slot_data(true),
        "macOS material: translucent stage"
    );
    assert_eq!(root_alpha(&rt), 0.0, "macOS material: no fill");
    rt.update(|s, _| s.system_material = false);
    settle(&mut rt, 2);
    assert_eq!(stage_data(&rt), slot_data(false));
    assert_eq!(root_alpha(&rt), 1.0);
}

/// One-shot sheen: a hover entry keys a new strip; leaving and entering again replaces it.
#[test]
fn sheen_on_hover_entry() {
    let mut rt = runtime((1280.0, 800.0), &["glass"]);
    assert!(keyed(&rt, "sheen-").is_empty());
    let card = center(rect(&rt, "card-0"));
    rt.pointer_move(card.0, card.1);
    settle(&mut rt, 2);
    assert_eq!(rt.state.sheen[0], 1);
    assert!(find(&rt, "sheen-0-1").is_some());
    rt.pointer_move(card.0, card.1 + 200.0);
    settle(&mut rt, 2);
    rt.pointer_move(card.0, card.1);
    settle(&mut rt, 2);
    assert_eq!(rt.state.sheen[0], 2);
    assert!(find(&rt, "sheen-0-2").is_some());
}

// Criterion 10a: the client without a mouse.

/// The key of the focused element and whether it shows its keyboard ring (`:focus-visible`).
fn focused(rt: &Runtime<State>) -> Option<(String, bool)> {
    rt.elements()
        .into_iter()
        .find(|e| e.focused && !e.exiting)
        .map(|e| (e.key.unwrap_or(e.path), e.focus_visible))
}

fn focused_key(rt: &Runtime<State>) -> String {
    focused(rt).map(|(k, _)| k).unwrap_or_default()
}

fn press(rt: &mut Runtime<State>, k: Key, mods: Mods) {
    rt.key(key(k, mods));
    rt.frame(DT);
    rt.frame(DT);
}

fn typed(rt: &mut Runtime<State>, s: &str) {
    press(rt, Key::Text(s.into()), Mods::default());
}

/// The platform's primary modifier: a `Mods` with `cmd` alone is Cmd on macOS and Ctrl
/// elsewhere, as a `Chord`'s `mod` (`rune_edit::held`).
fn primary() -> Mods {
    Mods {
        cmd: true,
        ..Mods::default()
    }
}

fn shift() -> Mods {
    Mods {
        shift: true,
        ..Mods::default()
    }
}

#[test]
fn tab_cycles_regions() {
    let mut rt = runtime((1280.0, 800.0), &[]);
    assert_eq!(focused(&rt), None);
    let order = ["session-1", "conversation", "dock-0", "composer"];
    for round in 0..2 {
        for want in order {
            press(&mut rt, Key::Tab, Mods::default());
            assert_eq!(
                focused(&rt),
                Some((want.to_string(), true)),
                "Tab, round {round}"
            );
        }
    }
    for want in ["dock-0", "conversation", "session-1", "composer"] {
        press(&mut rt, Key::Tab, shift());
        assert_eq!(focused(&rt), Some((want.to_string(), true)), "Shift-Tab");
    }
}

#[test]
fn session_list_keys() {
    let mut rt = runtime((1280.0, 800.0), &[]);
    press(&mut rt, Key::Tab, Mods::default());
    assert_eq!(focused_key(&rt), "session-1");
    press(&mut rt, Key::Down, Mods::default());
    assert_eq!(
        (rt.state.selected_session, focused_key(&rt).as_str()),
        (2, "session-2")
    );
    typed(&mut rt, "j");
    typed(&mut rt, "j");
    assert_eq!(rt.state.selected_session, 4);
    typed(&mut rt, "j");
    assert_eq!(rt.state.selected_session, 0, "wraps");
    typed(&mut rt, "k");
    press(&mut rt, Key::Up, Mods::default());
    assert_eq!(
        (rt.state.selected_session, focused_key(&rt).as_str()),
        (3, "session-3")
    );
    // Enter opens the session: the feed takes focus with the cursor on the last message.
    press(&mut rt, Key::Enter, Mods::default());
    assert_eq!(focused_key(&rt), "conversation");
    assert_eq!(rt.state.cursor, Some(rt.state.msgs.len() - 1));
    let header = find(&rt, "header").expect("header");
    assert!(
        rt.elements()
            .iter()
            .any(|e| e.path.starts_with(&header.path) && e.text.as_deref() == Some("dotfiles")),
        "the header names the opened session"
    );
    // Shift-Tab goes back to the selected session's row.
    press(&mut rt, Key::Tab, shift());
    assert_eq!(focused_key(&rt), "session-3");
}

#[test]
fn feed_cursor_keys() {
    let mut rt = runtime((1280.0, 800.0), &[]);
    press(&mut rt, Key::Tab, Mods::default());
    press(&mut rt, Key::Enter, Mods::default());
    let n = rt.state.msgs.len();
    for _ in 0..30 {
        typed(&mut rt, "k");
    }
    press(&mut rt, Key::Up, Mods::default());
    let at = n - 1 - 31;
    assert_eq!(rt.state.cursor, Some(at));
    settle(&mut rt, 20);
    // The cursor's row is scrolled into view and draws the cursor bar.
    let id = format!("msg-{}", rt.state.msgs[at].id);
    let row = rect(&rt, &id);
    let view = rect(&rt, "conversation");
    assert!(
        row[1] < view[1] + view[3] && row[1] + row[3] > view[1],
        "{id} {row:?} outside {view:?}"
    );
    assert!(
        keyed(&rt, "cursor").iter().any(|e| e.path.contains(&id)),
        "cursor bar on {id}"
    );
    typed(&mut rt, "j");
    press(&mut rt, Key::Down, Mods::default());
    assert_eq!(rt.state.cursor, Some(at + 2));
    // Escape goes back to the session list.
    press(&mut rt, Key::Escape, Mods::default());
    assert_eq!(focused_key(&rt), "session-1");
}

#[test]
fn dock_keys() {
    let mut rt = runtime((1280.0, 800.0), &[]);
    for _ in 0..3 {
        press(&mut rt, Key::Tab, Mods::default());
    }
    assert_eq!(focused_key(&rt), "dock-0");
    // Arrows rove the dock's buttons (a focus group): one Tab stop, two buttons.
    press(&mut rt, Key::Right, Mods::default());
    assert_eq!(focused_key(&rt), "dock-1");
    typed(&mut rt, "a");
    assert_eq!(rt.state.dock.answers, ["Bash: allow"]);
    // The next request is a question: digits pick its options.
    assert_eq!(rt.state.dock.current().tool, "AskUserQuestion");
    assert!(find(&rt, "dock-2").is_some(), "three options");
    typed(&mut rt, "2");
    typed(&mut rt, "d");
    assert_eq!(
        rt.state.dock.answers,
        ["Bash: allow", "AskUserQuestion: #2 (new)", "Edit: deny"]
    );
    assert_eq!(focused_key(&rt), "dock-0", "focus stays in the dock");
    // Escape leaves the dock for the feed.
    press(&mut rt, Key::Escape, Mods::default());
    assert_eq!(focused_key(&rt), "conversation");
}

#[test]
fn global_shortcuts() {
    let mut rt = runtime((1280.0, 800.0), &[]);
    // Nothing focused: the window's on_key hears them.
    typed(&mut rt, "/");
    assert_eq!(focused(&rt), Some(("composer".into(), true)));
    // In the composer "/" and "g" are text, and Escape goes to the feed.
    typed(&mut rt, "/");
    typed(&mut rt, "g");
    assert_eq!(rt.state.draft.text, "/g");
    press(&mut rt, Key::Escape, Mods::default());
    assert_eq!(focused_key(&rt), "conversation");
    typed(&mut rt, "g");
    typed(&mut rt, "s");
    assert_eq!(focused_key(&rt), "session-1");
    typed(&mut rt, "g");
    typed(&mut rt, "f");
    assert_eq!(focused_key(&rt), "conversation");
    // Ctrl+. (Cmd+. on macOS) interrupts, also from inside the composer.
    press(&mut rt, Key::Command('.'), primary());
    typed(&mut rt, "/");
    press(&mut rt, Key::Command('.'), primary());
    assert_eq!(rt.state.interrupts, 2);
    assert_eq!(
        find(&rt, "status").and_then(|e| e.text).as_deref(),
        Some("interrupted ×2")
    );
}

/// Palette rows top to bottom.
fn palette_rows(rt: &Runtime<State>) -> Vec<String> {
    let mut rows = keyed(rt, "palette-option-");
    rows.sort_by(|a, b| a.rect[1].total_cmp(&b.rect[1]));
    rows.into_iter()
        .map(|e| e.key.unwrap()["palette-option-".len()..].to_string())
        .collect()
}

#[test]
fn palette_fuzzy() {
    let mut rt = runtime((1280.0, 800.0), &[]);
    press(&mut rt, Key::Command('k'), primary());
    assert!(rt.state.palette.is_open());
    settle(&mut rt, 10);
    let all = palette_rows(&rt);
    assert!(all.len() >= 8, "palette rows {all:?}");
    // rune-kit's fuzzy ranking: subsequence, contiguous runs and word starts first.
    for (query, first) in [
        ("dif", "diff-mode"),
        ("intr", "interrupt"),
        ("gts", "sessions"),
    ] {
        press(&mut rt, Key::Command('a'), primary());
        typed(&mut rt, query);
        settle(&mut rt, 5);
        let rows = palette_rows(&rt);
        eprintln!("palette {query:?}: {rows:?}");
        assert_eq!(
            rows.first().map(String::as_str),
            Some(first),
            "{query}: {rows:?}"
        );
        assert!(rows.len() < all.len(), "{query} filters");
    }
    // Down then Up comes back to the first row; Enter runs it and closes the palette.
    press(&mut rt, Key::Down, Mods::default());
    press(&mut rt, Key::Up, Mods::default());
    press(&mut rt, Key::Enter, Mods::default());
    settle(&mut rt, 10);
    assert!(!rt.state.palette.is_open());
    assert_eq!(focused_key(&rt), "session-1", "Go to sessions ran");
    // Escape closes it without running anything.
    press(&mut rt, Key::Command('k'), primary());
    typed(&mut rt, "diff");
    press(&mut rt, Key::Escape, Mods::default());
    assert!(!rt.state.palette.is_open());
    assert_eq!(rt.state.diff_rev, 0);
}

#[test]
fn chords_follow_platform() {
    use rune::{Chord, KeyPlatform};
    let k = Chord::parse("mod+k").unwrap();
    assert_eq!(k.label_on(KeyPlatform::Mac), "⌘K");
    assert_eq!(k.label_on(KeyPlatform::Windows), "Ctrl+K");
    assert_eq!(k.label_on(KeyPlatform::Linux), "Ctrl+K");
    let ev = |ctrl: bool, logo: bool| {
        key(
            Key::Command('k'),
            Mods {
                cmd: true,
                ctrl,
                logo,
                ..Mods::default()
            },
        )
    };
    // As each build reports them: Ctrl+K off macOS, Cmd+K on macOS.
    if cfg!(target_os = "macos") {
        assert!(k.matches_on(&ev(false, true), KeyPlatform::Mac));
        assert!(!k.matches_on(&ev(true, true), KeyPlatform::Mac));
    } else {
        assert!(k.matches_on(&ev(true, false), KeyPlatform::Windows));
        assert!(!k.matches_on(&ev(true, true), KeyPlatform::Windows));
    }
    assert_eq!(
        Chord::parse("mod+.").unwrap().label_on(KeyPlatform::Mac),
        "⌘."
    );
}

// Criterion 10b: rich rendering inside the 5000-message list.

#[test]
fn rich_rendering() {
    use rune_client::fixture::Kind;
    use rune_kit::diff::DiffMode;
    let rt = runtime((1280.0, 800.0), &["rich"]);
    let n = rt.state.msgs.len();
    let tail = &rt.state.msgs[n - 3..];
    let edits: Vec<_> = tail.iter().filter(|m| m.kind == Kind::Edit).collect();
    assert_eq!(edits.len(), 2);
    let modes: Vec<_> = edits.iter().map(|m| rt.state.diffs[&m.id].mode()).collect();
    assert!(
        modes.contains(&DiffMode::Unified) && modes.contains(&DiffMode::Split),
        "{modes:?}"
    );
    let elements = rt.elements();
    for m in &edits {
        // Word-level change: the changed `let free = ...` line pairs with its old one.
        let file = &rt.state.diffs[&m.id].files()[0];
        assert!(
            file.hunks
                .iter()
                .flat_map(|h| &h.lines)
                .any(|l| !l.changes.is_empty() && l.pair.is_some()),
            "{}: no word-level change",
            m.id
        );
        let key = format!("diff-{}", m.id);
        let view = rect(&rt, &key);
        assert!(view[3] > 100.0, "{key} drawn {view:?}");
        assert!(
            elements.iter().any(|e| e.path.contains(&key)
                && e.text.as_deref().is_some_and(|t| t.contains("or_else"))),
            "{key} shows the new line"
        );
    }
    // GFM: heading, task list, quote, nested list, table, by their drawn text.
    let rich = tail.iter().find(|m| m.kind == Kind::Rich).unwrap();
    let row = format!("msg-{}", rich.id);
    let texts: Vec<String> = elements
        .iter()
        .filter(|e| e.path.contains(&row))
        .filter_map(|e| e.text.clone())
        .collect();
    let has = |needle: &str| texts.iter().any(|t| t.contains(needle));
    for needle in [
        "Slot reuse, plan",
        "A topic is a slot",
        "buffer",
        "rename on",
        "lang",
        "status",
    ] {
        assert!(has(needle), "rich message lacks {needle:?}: {texts:?}");
    }
    // Every fence language the fixture uses is lexed by rune-highlights (via rune-kit syntax).
    for lang in [
        "rust",
        "json",
        "python",
        "typescript",
        "go",
        "swift",
        "bash",
        "sql",
        "yaml",
    ] {
        let spans = rune_kit::syntax::highlight(Some(lang), "let x = \"a\"; // c\nfn f() {}\n");
        assert!(!spans.is_empty(), "{lang}: no highlight spans");
    }
}

#[test]
fn diff_mode_toggles_from_the_palette() {
    let mut rt = runtime((1280.0, 800.0), &["rich"]);
    let before: Vec<_> = rt
        .state
        .diffs
        .iter()
        .map(|(k, d)| (k.clone(), d.mode()))
        .collect();
    press(&mut rt, Key::Command('k'), primary());
    typed(&mut rt, "split");
    press(&mut rt, Key::Enter, Mods::default());
    settle(&mut rt, 10);
    assert_eq!(rt.state.diff_rev, 1);
    for (id, mode) in before {
        assert_ne!(rt.state.diffs[&id].mode(), mode, "{id} flipped");
    }
    // Nothing had focus: nothing has it after the command, so "/" is the shortcut, not text.
    assert_eq!(focused(&rt), None);
    typed(&mut rt, "/");
    assert_eq!(
        (focused_key(&rt).as_str(), rt.state.draft.text.as_str()),
        ("composer", "")
    );
    // From the feed, a command that moves no focus hands it back to the feed.
    press(&mut rt, Key::Escape, Mods::default());
    assert_eq!(focused_key(&rt), "conversation");
    press(&mut rt, Key::Command('k'), primary());
    typed(&mut rt, "split");
    press(&mut rt, Key::Enter, Mods::default());
    settle(&mut rt, 5);
    assert_eq!(rt.state.diff_rev, 2);
    assert_eq!(focused_key(&rt), "conversation");
}
