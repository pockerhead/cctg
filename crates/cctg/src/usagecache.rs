//! Numbers for third-party backends (TASK-110): sessions on claude-kimi or
//! claudex get no `rate_limits` in the status line input, so
//! `cctg statusline` takes the percentages from `~/.claude/usage_cache.json`
//! instead. An outside poller (`usage_poll.py`, spawned by the terminal's
//! statusline.py) writes that file; cctg only reads it — no API keys, no
//! auth files. A cache older than [`STALE_AFTER`], or one whose last poll
//! failed (`ok: false` with old numbers and a fresh `fetched_at`), is
//! passed on marked stale, never refreshed from here.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::device;
use crate::wire::SecondWindow;

/// A cache older than this is stale (as the terminal's statusline.py).
pub const STALE_AFTER: Duration = Duration::from_secs(600);
/// The cache holds a few numbers; anything bigger is not one.
const MAX_CACHE: u64 = 16 << 10;

/// `<home>/.claude/usage_cache.json`, where the poller writes it. Not
/// `$CLAUDE_CONFIG_DIR`: that is Claude Code's settings contract, the
/// poller always uses the home folder.
pub fn cache_path(var: &impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    device::home_dir(var).map(|home| home.join(".claude").join("usage_cache.json"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Provider {
    Kimi,
    Codex,
}

impl Provider {
    fn key(self) -> &'static str {
        match self {
            Self::Kimi => "kimi",
            Self::Codex => "codex",
        }
    }
}

/// The provider of a raw `model.id`: an ASCII case-insensitive `kimi`/`gpt`
/// prefix (as the terminal's statusline.py). Only the id classifies: a
/// display name is a free label and a false match would show another
/// account's limits.
fn provider_of(model_id: &str) -> Option<Provider> {
    let id = model_id.to_ascii_lowercase();
    if id.starts_with("kimi") {
        Some(Provider::Kimi)
    } else if id.starts_with("gpt") {
        Some(Provider::Codex)
    } else {
        None
    }
}

/// The cache's numbers for one session, in the shape of a `status_line`
/// event's limits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Substituted {
    pub five_hour: Option<u32>,
    pub seven_day: Option<u32>,
    /// `Some(Month)` only when `seven_day` really holds Kimi's `mo`.
    pub seven_day_window: Option<SecondWindow>,
    pub stale: bool,
}

/// The cache's numbers for `model_id` at `now`, or `None` when the model is
/// no known provider, the cache is missing, corrupt or oversized, or it
/// holds no usable window of that provider. Each value is read on its own:
/// a wrong-typed or out-of-range one drops its window, never its neighbour.
/// Nothing is logged: neither the path nor a decode error's text.
pub fn substitute(model_id: &str, cache: &Path, now: SystemTime) -> Option<Substituted> {
    let provider = provider_of(model_id)?;
    let body = read_limited(cache)?;
    let root: Value = serde_json::from_slice(&body).ok()?;
    let entry = root.get(provider.key())?;
    let five_hour = percent(entry.get("5h"));
    let (seven_day, seven_day_window) = match provider {
        Provider::Kimi => {
            let mo = percent(entry.get("mo"));
            (mo, mo.map(|_| SecondWindow::Month))
        }
        Provider::Codex => (percent(entry.get("7d")), None),
    };
    if five_hour.is_none() && seven_day.is_none() {
        return None;
    }
    // A failed poll keeps the old numbers but renews `fetched_at`, so the
    // entry's own `ok` decides as much as the cache's age.
    let ok = entry.get("ok").and_then(Value::as_bool) == Some(true);
    let fresh = root
        .get("fetched_at")
        .and_then(Value::as_f64)
        .filter(|at| at.is_finite() && *at >= 0.0)
        .and_then(|at| now.duration_since(UNIX_EPOCH).ok().map(|now| (at, now)))
        .is_some_and(|(at, now)| {
            let age = now.as_secs_f64() - at;
            (0.0..=STALE_AFTER.as_secs_f64()).contains(&age)
        });
    Some(Substituted {
        five_hour,
        seven_day,
        seven_day_window,
        stale: !ok || !fresh,
    })
}

/// The file, at most [`MAX_CACHE`] bytes; `None` past that. Only a regular
/// file is read: opening a FIFO waits for a writer and reading one waits
/// for EOF, and either would hang the whole status line. std has no
/// portable non-blocking open (`O_NONBLOCK` would take libc), so the type
/// is checked before the open and again on the opened handle; a swap in
/// between can still block, but only for whoever can already write into
/// the user's `.claude`. `metadata` follows symlinks, so a symlink to a
/// regular file is read like the file itself.
fn read_limited(path: &Path) -> Option<Vec<u8>> {
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut body = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(file, MAX_CACHE + 1), &mut body).ok()?;
    (body.len() as u64 <= MAX_CACHE).then_some(body)
}

/// A percentage rounded to a whole number; anything that is not a number in
/// 0..=100 is dropped.
fn percent(value: Option<&Value>) -> Option<u32> {
    let number = value?.as_f64()?;
    (0.0..=100.0)
        .contains(&number)
        .then(|| number.round() as u32)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn cache(test: &str, body: &Value) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cctg-test-usagecache-{test}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("usage_cache.json");
        std::fs::write(&path, body.to_string()).unwrap();
        path
    }

    /// The shape of the live cache (values replaced): distinct numbers in
    /// every window, so a swapped `5h`/`mo`/`7d` shows.
    fn live() -> Value {
        json!({
            "codex": { "7d": 28, "7d_reset": 1796489005, "plan": "pro", "ok": true, "at": 1796052645 },
            "kimi": { "5h": 82, "5h_reset": "2026-11-30T20:25:42Z", "mo": 15,
                "mo_reset": "2026-12-30T00:00:00Z", "ok": true, "at": 1796052646 },
            "fetched_at": 1796052646,
        })
    }

    #[test]
    fn the_provider_comes_from_the_model_id_prefix() {
        for (id, want) in [
            ("kimi-for-coding", Some(Provider::Kimi)),
            ("Kimi-K2", Some(Provider::Kimi)),
            ("gpt-5.1-codex", Some(Provider::Codex)),
            ("GPT-5", Some(Provider::Codex)),
            ("claude-opus-5-5[1m]", None),
            ("", None),
        ] {
            assert_eq!(provider_of(id), want, "{id}");
        }
    }

    #[test]
    fn kimi_gets_5h_and_mo_codex_gets_7d() {
        let path = cache("live", &live());
        let kimi = substitute("kimi-for-coding", &path, at(1796052646 + 60)).unwrap();
        assert_eq!(
            kimi,
            Substituted {
                five_hour: Some(82),
                seven_day: Some(15),
                seven_day_window: Some(SecondWindow::Month),
                stale: false,
            }
        );
        // Codex has no 5h window in this cache: None, not Kimi's.
        let codex = substitute("gpt-5.1-codex", &path, at(1796052646 + 60)).unwrap();
        assert_eq!(
            codex,
            Substituted {
                five_hour: None,
                seven_day: Some(28),
                seven_day_window: None,
                stale: false,
            }
        );
        // No known provider: no substitution, and no file is even opened.
        assert_eq!(substitute("claude-opus-5-5[1m]", &path, at(0)), None);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn kimi_without_mo_borrows_no_7d() {
        let path = cache(
            "no-mo",
            &json!({ "kimi": { "5h": 10, "7d": 70, "ok": true }, "fetched_at": 100 }),
        );
        let got = substitute("kimi-for-coding", &path, at(100)).unwrap();
        assert_eq!(got.seven_day, None);
        assert_eq!(got.seven_day_window, None);
        assert_eq!(got.five_hour, Some(10));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_failed_poll_or_an_old_fetch_is_stale() {
        // The key case: the poller runs, the provider is down — `ok: false`
        // with a fresh `fetched_at` and old numbers.
        let failed = cache(
            "failed",
            &json!({ "kimi": { "5h": 82, "mo": 15, "ok": false, "err": "HTTPError", "at": 90 },
                "fetched_at": 100 }),
        );
        let got = substitute("kimi-for-coding", &failed, at(100)).unwrap();
        assert!(got.stale);
        assert_eq!((got.five_hour, got.seven_day), (Some(82), Some(15)));
        let _ = std::fs::remove_dir_all(failed.parent().unwrap());

        let fresh = cache(
            "age",
            &json!({ "kimi": { "5h": 1, "ok": true }, "fetched_at": 1000 }),
        );
        for (now, stale) in [(1000 + 599, false), (1000 + 600, false), (1000 + 601, true)] {
            assert_eq!(
                substitute("kimi-for-coding", &fresh, at(now))
                    .unwrap()
                    .stale,
                stale,
                "{now}"
            );
        }
        // A fetch time in the future, missing or not a number: stale.
        assert!(
            substitute("kimi-for-coding", &fresh, at(999))
                .unwrap()
                .stale
        );
        for bad in [json!(null), json!("1000"), json!(1e300), json!(-5)] {
            let path = cache(
                "bad-time",
                &json!({ "kimi": { "5h": 1, "ok": true }, "fetched_at": bad }),
            );
            assert!(
                substitute("kimi-for-coding", &path, at(1000))
                    .unwrap()
                    .stale,
                "{bad}"
            );
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
        let _ = std::fs::remove_dir_all(fresh.parent().unwrap());
    }

    #[test]
    fn one_bad_window_drops_only_itself() {
        let path = cache(
            "bad-window",
            &json!({ "kimi": { "5h": "82", "mo": 15.4, "ok": true }, "fetched_at": 100 }),
        );
        let got = substitute("kimi-for-coding", &path, at(100)).unwrap();
        assert_eq!((got.five_hour, got.seven_day), (None, Some(15)));
        // 0 and 100 are valid; a value past 100 is not.
        let path2 = cache(
            "edges",
            &json!({ "codex": { "7d": 100, "ok": true }, "fetched_at": 100 }),
        );
        let got = substitute("gpt-5", &path2, at(100)).unwrap();
        assert_eq!(got.seven_day, Some(100));
        let path3 = cache(
            "over",
            &json!({ "codex": { "7d": 101, "ok": true }, "fetched_at": 100 }),
        );
        assert_eq!(substitute("gpt-5", &path3, at(100)), None);
        // No usable window at all: no substitution, no stale mark.
        let path4 = cache(
            "empty",
            &json!({ "kimi": { "ok": true }, "fetched_at": 100 }),
        );
        assert_eq!(substitute("kimi-for-coding", &path4, at(100)), None);
        for path in [path, path2, path3, path4] {
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
    }

    #[test]
    fn codex_gets_5h_and_7d_with_the_default_weekly_window() {
        let path = cache(
            "codex-5h",
            &json!({ "codex": { "5h": 12, "7d": 34, "ok": true }, "fetched_at": 100 }),
        );
        let got = substitute("gpt-5.1-codex", &path, at(100)).unwrap();
        assert_eq!(
            got,
            Substituted {
                five_hour: Some(12),
                seven_day: Some(34),
                seven_day_window: None,
                stale: false,
            }
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_missing_corrupt_or_oversized_cache_is_no_substitution() {
        let dir = std::env::temp_dir().join(format!(
            "cctg-test-usagecache-missing-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("usage_cache.json");
        assert_eq!(substitute("kimi-for-coding", &missing, at(0)), None);
        std::fs::write(&missing, b"{ not json").unwrap();
        assert_eq!(substitute("kimi-for-coding", &missing, at(0)), None);
        // Valid JSON with padding past the cap.
        let mut body = live().to_string();
        body.push_str(&" ".repeat(MAX_CACHE as usize));
        std::fs::write(&missing, body).unwrap();
        assert_eq!(substitute("kimi-for-coding", &missing, at(0)), None);
        // A folder at the cache path: no regular file, no read (on Unix a
        // folder opens fine and only the read would fail).
        std::fs::remove_file(&missing).unwrap();
        std::fs::create_dir(&missing).unwrap();
        assert_eq!(substitute("kimi-for-coding", &missing, at(0)), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A FIFO at the cache path must not block `substitute`: with no writer
    /// its `open` would wait forever. `mkfifo` instead of libc, as in the
    /// CLI regression test.
    #[cfg(unix)]
    #[test]
    fn a_fifo_cache_is_no_substitution_and_never_blocks() {
        let dir =
            std::env::temp_dir().join(format!("cctg-test-usagecache-fifo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("usage_cache.json");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(substitute("kimi-for-coding", &fifo, at(0)), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_cache_lives_in_the_home_folder_only() {
        let vars = |config: Option<&str>| {
            let config = config.map(str::to_owned);
            move |name: &str| match name {
                "CLAUDE_CONFIG_DIR" => config.clone(),
                "USERPROFILE" | "HOME" => Some("/home/u".to_owned()),
                _ => None,
            }
        };
        // `CLAUDE_CONFIG_DIR` is Claude Code's settings contract, not the
        // poller's: the cache is always the home one.
        for config in [Some("/cfg"), None] {
            assert_eq!(
                cache_path(&vars(config)),
                Some(
                    Path::new("/home/u")
                        .join(".claude")
                        .join("usage_cache.json")
                )
            );
        }
        assert_eq!(cache_path(&|_: &str| None), None);
    }
}
