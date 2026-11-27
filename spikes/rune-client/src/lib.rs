//! TASK-098 spike: one rune view for desktop, headless runs and the web.

include!("app.rs");

#[cfg_attr(target_arch = "wasm32", wasm_bindgen::prelude::wasm_bindgen(start))]
pub fn start() {
    app().run();
}
