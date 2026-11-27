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
fn scroll_does_not_commit() {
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
