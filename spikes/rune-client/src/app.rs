// The app itself. Both crate roots include this file: the lib (tests, the web build) and the
// bin, so that `rune dev --mode hot` patches the view. dx/subsecond patches only the tip crate,
// the binary; view code reached through the lib crate never patches.

pub mod fixture;
pub mod keys;
pub mod stage;
pub mod state;
pub mod view;

use rune::{App, AppSpec};

use crate::fixture::{Kind, fixture};
use crate::state::{Detail, SEED, State};

#[cfg(not(target_arch = "wasm32"))]
const FONTS: &[&[u8]] = &[
    include_bytes!("../assets/Inter-Regular.ttf"),
    include_bytes!("../assets/Inter-Medium.ttf"),
    include_bytes!("../assets/Inter-SemiBold.ttf"),
    include_bytes!("../assets/NotoSansJP-subset.ttf"),
];
#[cfg(not(target_arch = "wasm32"))]
const FAMILIES: (&str, &str) = ("Inter, Noto Sans JP", "ui-monospace");

// On the web the built-in Inter and IBM Plex Mono stay, and Noto comes by URL (`App::font_url`)
// so it is not in the wasm.
#[cfg(target_arch = "wasm32")]
const FONTS: &[&[u8]] = &[];
#[cfg(target_arch = "wasm32")]
const FAMILIES: (&str, &str) = ("Inter, Noto Sans JP", "IBM Plex Mono");

/// A named change to the initial state (`AppSpec::scenes`).
pub type Scene = (&'static str, fn(&mut State));

pub const SCENES: &[Scene] = &[
    ("brief", |s| {
        s.detail = Detail::Brief;
        // Bring a Japanese message to the bottom, where the snapshot looks.
        if let Some(i) = s.msgs.iter().rposition(|m| m.kind == Kind::Japanese) {
            let m = s.msgs.remove(i);
            s.msgs.push(m);
        }
    }),
    ("full", |s| s.detail = Detail::Full),
    ("narrow-360", |_| {}),
    ("glass", |s| s.detail = Detail::Full),
    ("list-500", |s| s.set_msgs(fixture(500, SEED))),
    ("list-5000", |s| s.set_msgs(fixture(5000, SEED))),
    // Criterion 10b: a rich message, an edit's diff and fenced code at the bottom of the feed.
    ("rich", |s| {
        s.detail = Detail::Full;
        // The last two edits (one unified, one split: modes alternate) and the last rich
        // message, in that order at the end.
        let mut picked: Vec<usize> = s.msgs.iter().enumerate().rev().filter(|(_, m)| m.kind == Kind::Edit).map(|(i, _)| i).take(2).collect();
        picked.extend(s.msgs.iter().rposition(|m| m.kind == Kind::Rich));
        picked.sort_unstable();
        let moved: Vec<_> = picked.iter().rev().map(|&i| s.msgs.remove(i)).collect();
        s.msgs.extend(moved.into_iter().rev());
    }),
];

/// A scene's function by name (tests apply scenes to a headless runtime's state).
pub fn scene(name: &str) -> fn(&mut State) {
    SCENES
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, f)| *f)
        .unwrap_or_else(|| panic!("no scene {name}"))
}

pub fn spec() -> AppSpec<State> {
    AppSpec {
        scenes: SCENES,
        fonts: FONTS,
        families: FAMILIES,
        poll: Some(state::poll),
        on_key: Some(keys::on_key),
        ..AppSpec::new("cctg rune spike", (1280.0, 800.0), State::init, view::view)
    }
}

/// The app as every target runs it. With a saved scroll offset (restart mode, Q1) the
/// conversation goes back there once the window is up.
pub fn app() -> App<State> {
    let app = App::new(spec()).compositor(stage::Stage::default());
    #[cfg(target_arch = "wasm32")]
    let app = app.font_url("NotoSansJP-subset.ttf");
    // The window is matte glass over the real desktop (TASK_FINAL item 11): a transparent window
    // with the OS backdrop each platform has. Where it cannot activate, rune reports
    // `WindowBackdrop::None` and the view keeps its dark base.
    #[cfg(not(target_arch = "wasm32"))]
    let app = app.window_options(rune::WindowOptions {
        transparent: true,
        ..Default::default()
    });
    #[cfg(target_os = "windows")]
    let app = app.window_backdrop(rune::WindowBackdrop::Acrylic);
    #[cfg(target_os = "linux")]
    let app = app.window_backdrop(rune::WindowBackdrop::Blur);
    // macOS: rune reports no `WindowBackdrop` there; the root's material is the backdrop only in
    // a native window (never in a headless run, which creates none).
    #[cfg(target_os = "macos")]
    let app = {
        let handle = app.handle();
        app.on_window(move |_| handle.update(|s, _| s.system_material = true))
    };
    let handle = app.handle();
    app.on_ready(move |_| {
        handle.update(|s, tx| {
            if let Some(y) = s.persist.saved_scroll() {
                tx.scroll_to("conversation", 0.0, y);
            }
        });
    })
    .on_frame_drawn(frame_counter())
}

/// `App::on_frame_drawn`: frames per second over windows of at least one second, written to the
/// corner HUD with the stage's backend. At rest no frames arrive and the number stands still; the
/// one frame each update causes starts the next window, so it never feeds itself.
fn frame_counter() -> impl FnMut(&rune::Runtime<State>) {
    let mut start: Option<f64> = None;
    let mut frames = 0u32;
    move |rt| {
        let now = rt.clock;
        let t0 = *start.get_or_insert(now);
        frames += 1;
        if now - t0 >= 1.0 {
            let fps = f64::from(frames) / (now - t0);
            rt.state
                .hud
                .set(format!("{fps:.0} fps · {}", rt.state.backend));
            start = Some(now);
            frames = 0;
        }
    }
}
