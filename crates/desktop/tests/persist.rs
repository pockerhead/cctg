use cctg_client_core::{
    Command, Detail,
    test_support::{FakeTransport, MemStore},
};
use cctg_desktop_ui::{spec, state::State};
use rune::{App, Env, prefs::Prefs};
use std::{fs, path::PathBuf};

#[test]
fn restores_view_preferences_without_a_saved_link() {
    let root =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("views-{}", std::process::id()));
    let path = root.join("prefs.json");
    let mut prefs = Prefs::at(&path);
    prefs.set("detail", "full").unwrap();
    prefs.set("slot", &9_u32).unwrap();
    prefs.set("scroll_y", &0.0_f32).unwrap();
    drop(prefs);

    let fixture_path = path.clone();
    let mut rt = App::new(spec())
        .init(move || {
            State::new(
                Box::new(FakeTransport::default()),
                Box::new(MemStore::default()),
                Prefs::at(&fixture_path),
            )
        })
        .headless_runtime((800.0, 500.0), Env::new(true, 1.0));
    assert_eq!(rt.state.detail, Detail::Full);
    assert_eq!(rt.state.selected, Some(9));
    assert!(rt.state.open.is_none());
    rt.update(|s, tx| s.command(Command::Forget, tx));
    rt.frame(0.0);
    let prefs = Prefs::at(path);
    assert!(prefs.get::<u32>("slot").is_none());
    assert!(prefs.get::<f32>("scroll_y").is_none());
    assert_eq!(prefs.get::<String>("detail").as_deref(), Some("full"));
    fs::remove_dir_all(root).unwrap();
}
