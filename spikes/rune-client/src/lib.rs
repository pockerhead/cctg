//! TASK-098 spike: one rune view for desktop, headless runs and the web.

include!("app.rs");

#[cfg_attr(target_arch = "wasm32", wasm_bindgen::prelude::wasm_bindgen(start))]
pub fn start() {
    #[cfg(target_arch = "wasm32")]
    if let Some(f) = web_scene() {
        // The web has no `--scene`: `?scene=<name>` applies a scene to the first state.
        return app()
            .init(move || {
                let mut s = State::init();
                f(&mut s);
                s
            })
            .run();
    }
    app().run();
}

/// The scene named by the page's `?scene=` query, if it names one.
#[cfg(target_arch = "wasm32")]
fn web_scene() -> Option<fn(&mut State)> {
    let search = web_sys::window()?.location().search().ok()?;
    let name = search
        .trim_start_matches('?')
        .split('&')
        .find_map(|pair| pair.strip_prefix("scene="))?;
    let found = SCENES.iter().find(|(n, _)| *n == name).map(|(_, f)| *f);
    match found {
        // The web smoke waits for this line.
        Some(_) => web_sys::console::log_1(&format!("rune-client scene={name}").into()),
        None => web_sys::console::warn_1(&format!("rune-client: no scene {name:?}").into()),
    }
    found
}
