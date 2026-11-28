use crate::{
    driver, keys, stage,
    state::{State, poll},
    view,
};
#[cfg(any(target_os = "windows", target_os = "linux"))]
use rune::WindowBackdrop;
use rune::{App, AppSpec};

#[cfg(not(target_arch = "wasm32"))]
const FONTS: &[&[u8]] = &[
    include_bytes!("../assets/Inter-Regular.ttf"),
    include_bytes!("../assets/Inter-Medium.ttf"),
    include_bytes!("../assets/Inter-SemiBold.ttf"),
    include_bytes!("../assets/NotoSansJP-subset.ttf"),
];
#[cfg(not(target_arch = "wasm32"))]
const FAMILIES: (&str, &str) = ("Inter, Noto Sans JP", "ui-monospace");
#[cfg(target_arch = "wasm32")]
const FONTS: &[&[u8]] = &[];
#[cfg(target_arch = "wasm32")]
const FAMILIES: (&str, &str) = ("Inter, Noto Sans JP", "IBM Plex Mono");

/// Override `init` with a synthetic transport for a headless runtime.
pub fn spec() -> AppSpec<State> {
    AppSpec {
        fonts: FONTS,
        families: FAMILIES,
        poll: Some(poll),
        on_key: Some(keys::global),
        ..AppSpec::new(
            "cctg",
            (1280.0, 800.0),
            || unreachable!("install the client driver first"),
            view::view,
        )
    }
}

pub fn app() -> App<State> {
    let app = App::new(spec()).compositor(stage::Stage::default());
    let handle = app.handle();
    let app = app.init(move || {
        State::new(
            driver::transport(handle.clone()),
            driver::store(),
            driver::prefs(),
        )
    });
    #[cfg(target_arch = "wasm32")]
    let app = app.font_url("NotoSansJP-subset.ttf");
    #[cfg(not(target_arch = "wasm32"))]
    let app = app.window_options(rune::WindowOptions {
        transparent: true,
        ..Default::default()
    });
    #[cfg(target_os = "windows")]
    let app = app.window_backdrop(WindowBackdrop::Acrylic);
    #[cfg(target_os = "linux")]
    let app = app.window_backdrop(WindowBackdrop::Blur);
    #[cfg(target_os = "macos")]
    let app = {
        let handle = app.handle();
        app.on_window(move |_| handle.update(|s, _| s.system_material = true))
    };
    app
}

#[cfg(test)]
mod tests {
    use super::*;
    use cctg_client_core::{
        LinkEvent, Phase, Saved, Target, TcpTarget,
        test_support::{FakeTransport, MemStore},
    };
    use rune::prefs::Prefs;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    #[test]
    fn app_handle_delivers_from_worker() {
        let app = App::new(spec()).init(|| {
            let saved = Saved::from_redeemed(
                Target::Tcp(TcpTarget {
                    agent: "127.0.0.1:1".into(),
                    hook: "127.0.0.1:2".into(),
                    pin: None,
                }),
                "decafbad".into(),
                format!("cctgf_decafbad_{}", "0".repeat(64)),
                "Test".into(),
            )
            .unwrap();
            State::new(
                Box::new(FakeTransport::default()),
                Box::new(MemStore::with_saved(saved)),
                Prefs::memory(),
            )
        });
        let handle = app.handle();
        let delivered = Arc::new(AtomicBool::new(false));
        let observed = delivered.clone();
        // A bare Runtime does not drain AppHandle updates; the offscreen app host does.
        std::thread::spawn(move || {
            driver::deliver(&handle, LinkEvent::Up);
            handle.update(move |s, _| {
                assert_eq!(s.client.phase(), &Phase::Attaching);
                assert!(s.client.next_wake().is_some());
                observed.store(true, Ordering::Release);
            });
        })
        .join()
        .unwrap();
        app.args(["--frames", "1", "--scale", "1"].map(str::to_owned))
            .try_run()
            .unwrap();
        assert!(delivered.load(Ordering::Acquire));
    }
}
