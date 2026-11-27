//! Criterion 1 (Q1 restart mode): the conversation's scroll offset survives a restart through
//! `SPIKE_PERSIST_DIR`, the top of the list (offset 0.0) included. Its own test binary, so the
//! env var never reaches `tests/headless.rs`.

use rune::{App, Env, Runtime};
use rune_client::spec;
use rune_client::state::State;

const DT: f64 = 1.0 / 60.0;

fn fresh() -> Runtime<State> {
    let mut rt = App::new(spec()).headless_runtime((1280.0, 800.0), Env::new(true, 1.0));
    for _ in 0..6 {
        rt.frame(DT);
    }
    rt
}

/// Scrolls the conversation to `y`, holds still 1.5 s (poll saves after 0.5 s), restarts and
/// returns where the list came to rest (virtual rows get measured, so a middle target moves)
/// and the offset the new runtime would restore.
fn restart_at(y: f32) -> (f32, Option<f32>) {
    let mut rt = fresh();
    rt.update(move |_, tx| tx.scroll_to("conversation", 0.0, y));
    for _ in 0..90 {
        rt.frame(DT);
    }
    let rest = rt.state.scroll_y.get();
    drop(rt);
    (rest, fresh().state.persist.saved_scroll())
}

#[test]
fn scroll_offset_survives_restart_including_top() {
    let dir = std::env::temp_dir().join(format!("rune-client-persist-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // SAFETY: the only test in this binary, set before any runtime reads it.
    unsafe { std::env::set_var("SPIKE_PERSIST_DIR", &dir) };

    let middle = restart_at(1000.0);
    let top = restart_at(0.0);
    let _ = std::fs::remove_dir_all(&dir);

    assert!(middle.0 > 0.0, "middle target ended at the top");
    assert_eq!(middle.1, Some(middle.0));
    assert_eq!(top, (0.0, Some(0.0)));
}
