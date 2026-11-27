// The bin compiles the app itself instead of linking the lib, so hot patches reach the view (see
// app.rs). Helpers only tests use are dead code here.
#![allow(dead_code)]

include!("app.rs");

fn main() {
    app().run();
}
