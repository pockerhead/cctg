//! The read-only cctg frontend, shared by the desktop and browser.

mod app;
mod driver;
mod keys;
mod stage;
pub mod state;
pub mod timefmt;
mod view;
mod view_prefs;

pub use app::{spec, ui_app};

#[cfg_attr(target_arch = "wasm32", wasm_bindgen::prelude::wasm_bindgen(start))]
pub fn start() {
    app::app().run();
}
