use super::{Saved, Store};
use cctg_client_core::Target;
use rune::dirs::AppDirs;
use rune::prefs::Prefs;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

pub struct FileStore(Option<PathBuf>);

impl FileStore {
    pub fn new() -> Self {
        Self(AppDirs::new("cctg-desktop").map(|d| d.config().join("client.json")))
    }
}

impl Store for FileStore {
    fn load(&self) -> Option<Saved> {
        let bytes = fs::read(self.0.as_ref()?).ok()?;
        let saved: Saved = serde_json::from_slice(&bytes).ok()?;
        matches!(&saved.target, Target::Tcp(_)).then_some(saved)
    }

    fn save(&mut self, saved: &Saved) -> bool {
        self.0
            .as_deref()
            .is_some_and(|path| write_saved(path, saved).is_ok())
    }

    fn forget(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

fn write_saved(path: &Path, saved: &Saved) -> io::Result<()> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(parent)?;
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let temp = parent.join(format!("client.{}.{seq}.tmp", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    let written = serde_json::to_writer(&mut file, saved)
        .map_err(io::Error::other)
        .and_then(|()| file.flush());
    drop(file);
    let result = written.and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

pub fn store() -> Box<dyn Store> {
    Box::new(FileStore::new())
}

pub fn prefs() -> Prefs {
    AppDirs::new("cctg-desktop")
        .map_or_else(Prefs::memory, |d| Prefs::at(d.config().join("prefs.json")))
}

pub fn default_name() -> String {
    ["COMPUTERNAME", "HOSTNAME"]
        .into_iter()
        .find_map(|k| std::env::var(k).ok().filter(|s| !s.is_empty()))
        .or_else(|| {
            fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "Десктоп".into())
}

pub fn page_ws() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use cctg_client_core::TcpTarget;

    #[test]
    fn replaces_and_forgets_saved_credentials() {
        // Exercise the same AppDirs layout with an isolated root, without mutating process env.
        let target = option_env!("CARGO_TARGET_DIR").map_or_else(
            || Path::new(env!("CARGO_MANIFEST_DIR")).join("target"),
            PathBuf::from,
        );
        let root = target.join(format!("cctg-desktop-store-test-{}", std::process::id()));
        let dirs = AppDirs::rooted(&root, "cctg-desktop");
        let path = dirs.config().join("client.json");
        let mut store = FileStore(Some(path.clone()));
        assert!(store.load().is_none());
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
        assert!(store.save(&saved));
        assert!(store.save(&saved));
        assert_eq!(store.load().unwrap().display_name, "Test");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        store.forget();
        assert!(store.load().is_none());
        fs::remove_dir_all(root).unwrap();
    }
}
