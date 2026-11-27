//! TASK-098 spike: one rune view for desktop, headless runs and the web.

pub mod fixture;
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
    ("list-500", |s| s.msgs = fixture(500, SEED)),
    ("list-5000", |s| s.msgs = fixture(5000, SEED)),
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
        ..AppSpec::new("cctg rune spike", (1280.0, 800.0), State::init, view::view)
    }
}

/// The app as every target runs it. With a saved scroll offset (restart mode, Q1) the
/// conversation goes back there once the window is up.
pub fn app() -> App<State> {
    let app = App::new(spec());
    #[cfg(target_arch = "wasm32")]
    let app = app.font_url("NotoSansJP-subset.ttf");
    let handle = app.handle();
    app.on_ready(move |_| {
        handle.update(|s, tx| {
            if let Some(y) = s.persist.saved_scroll() {
                tx.scroll_to("conversation", 0.0, y);
            }
        });
    })
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen::prelude::wasm_bindgen(start))]
pub fn start() {
    app().run();
}
