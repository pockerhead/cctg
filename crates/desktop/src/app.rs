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

/// Shared by the real host and synthetic headless runtimes.
pub fn ui_app() -> App<State> {
    App::new(spec())
        .on_focus(State::window_focus)
        .on_visibility(State::visibility)
}

pub fn app() -> App<State> {
    let app = ui_app().compositor(stage::Stage::default());
    let handle = app.handle();
    let app = app.init(move || {
        let state = State::new(
            driver::transport(handle.clone()),
            driver::store(),
            driver::prefs(),
        );
        // The attach worker posts the file read's result back through it
        // (TASK-112).
        #[cfg(not(target_arch = "wasm32"))]
        let state = {
            let mut state = state;
            state.app_handle = Some(handle.clone());
            state
        };
        state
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
    #[ignore = "local synthetic PNG capture; requires offscreen GPU and a scratch directory"]
    fn capture_design_scenes() {
        use cctg_client_core::{
            item::{Item, ItemBody, ItemPage, Origin},
            proto::{FrontMsg, HubFrontMsg, decode_up, encode},
            test_support::Sent,
        };
        use std::{path::PathBuf, time::Duration};

        thread_local! { static WIRE: FakeTransport = FakeTransport::default(); }
        let out =
            PathBuf::from(std::env::var_os("CCTG_TEST_SHOTS").expect("absolute scratch output"));
        assert!(out.is_absolute() && out.is_dir());
        let snapshot = include_bytes!("../ci/web-smoke-snapshot.json");
        let fixture: serde_json::Value = serde_json::from_slice(snapshot).unwrap();
        let copy: serde_json::Value =
            serde_json::from_str(include_str!("../ci/web-smoke-items.json")).unwrap();
        for (scene, size, width, height, slot) in [
            ("desk-fleet", "1440x900", 1440u32, 900u32, None),
            ("desk-session", "1440x900", 1440, 900, Some(2u32)),
            ("mob-fleet", "390x844", 390, 844, None),
            ("mob-session", "390x844", 390, 844, Some(1)),
            ("mob-perm", "390x844", 390, 844, Some(2)),
        ] {
            WIRE.with(FakeTransport::drain);
            let app = ui_app().compositor(stage::Stage::default()).init(|| {
                let saved = Saved::from_redeemed(
                    Target::Tcp(TcpTarget {
                        agent: "127.0.0.1:1".into(),
                        hook: "127.0.0.1:2".into(),
                        pin: None,
                    }),
                    "decafbad".into(),
                    format!("cctgf_decafbad_{}", "0".repeat(64)),
                    "Synthetic".into(),
                )
                .unwrap();
                let mut prefs = Prefs::memory();
                prefs.set("detail", "full").unwrap();
                State::new(
                    Box::new(WIRE.with(Clone::clone)),
                    Box::new(MemStore::with_saved(saved)),
                    prefs,
                )
            });
            let handle = app.handle();
            let observed = Arc::new(AtomicBool::new(false));
            let ready = observed.clone();
            let session = slot.map(|id| {
                fixture["snapshot"]["slots"][(id - 1) as usize]["current_session"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            });
            let copy = copy.clone();
            handle.update(move |s, tx| {
                s.on_link(LinkEvent::Up, tx);
                let mut frame = |s: &mut State, msg| s.on_link(LinkEvent::Frame(encode(&msg)), tx);
                frame(
                    s,
                    HubFrontMsg::Attached {
                        caps: vec!["fleet".into(), "items".into()],
                        frontend_id: "decafbad".into(),
                        display_name: "Fixture owner".into(),
                    },
                );
                s.on_link(LinkEvent::Frame(snapshot.to_vec()), tx);
                assert_eq!(s.client.fleet().slots.len(), 6);
                if let Some(slot) = slot {
                    s.open_slot(slot, tx);
                    let session = session.expect("fixture session");
                    let req = WIRE
                        .with(FakeTransport::drain)
                        .into_iter()
                        .find_map(|sent| match sent {
                            Sent::Frame(bytes) => match decode_up(&bytes).ok()? {
                                FrontMsg::ReadItems {
                                    req, session: id, ..
                                } if id == session => Some(req),
                                _ => None,
                            },
                            _ => None,
                        })
                        .expect("open fixture feed");
                    let answer = |offset, key: &str| Item {
                        offset,
                        index: 0,
                        at: None,
                        body: ItemBody::AgentText {
                            text: copy[key].as_str().unwrap().into(),
                            answer: Some(true),
                        },
                    };
                    let prompt = Item {
                        offset: 0,
                        index: 0,
                        at: None,
                        body: ItemBody::UserMessage {
                            text: copy["prompt"].as_str().unwrap().into(),
                            origin: Origin::Terminal,
                            echo: None,
                        },
                    };
                    let tools: Vec<Item> = serde_json::from_value(copy["tools"].clone()).unwrap();
                    let items = [prompt]
                        .into_iter()
                        .chain(tools)
                        .chain([answer(10, "initial")])
                        .collect();
                    s.on_link(
                        LinkEvent::Frame(encode(&HubFrontMsg::Items {
                            req,
                            page: ItemPage {
                                from: 0,
                                to: 20,
                                items,
                                ..ItemPage::default()
                            },
                        })),
                        tx,
                    );
                    s.on_link(
                        LinkEvent::Frame(encode(&HubFrontMsg::Live {
                            session,
                            page: ItemPage {
                                from: 20,
                                to: 40,
                                items: vec![answer(20, "live")],
                                ..ItemPage::default()
                            },
                        })),
                        tx,
                    );
                }
                tx.blur();
            });
            let png = out.join(format!("{scene}.png"));
            let tree = out.join(format!("{scene}.json"));
            app.settle_ready(Duration::from_secs(3), move |s| {
                let done = s.client.fleet().slots.len() == 6
                    && s.height == height as f32
                    && match slot {
                        None => s.route == crate::state::Route::Fleet,
                        Some(id) => {
                            s.selected == Some(id)
                                && s.rows.len() >= 3
                                && s.scroll
                                    .viewport
                                    .is_some_and(|r| r[2] > 100.0 && r[3] > 100.0)
                        }
                    };
                ready.store(done, Ordering::Release);
                done
            })
            .args(
                [
                    "--snap",
                    png.to_str().unwrap(),
                    "--tree",
                    tree.to_str().unwrap(),
                    "--size",
                    size,
                    "--scale",
                    "1",
                    "--theme",
                    "dark",
                    "--at",
                    "0",
                    "--settle",
                ]
                .map(str::to_owned),
            )
            .try_run()
            .unwrap();
            assert!(
                observed.load(Ordering::Acquire),
                "{scene} capture did not settle"
            );
            let bytes = std::fs::read(&png).unwrap();
            assert_eq!(&bytes[12..16], b"IHDR");
            assert_eq!(&bytes[16..20], &width.to_be_bytes());
            assert_eq!(&bytes[20..24], &height.to_be_bytes());
        }
    }

    #[test]
    fn app_handle_delivers_from_worker() {
        let app = ui_app().init(|| {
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
