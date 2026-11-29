use cctg_client_core::{Detail, FeedKey};
use rune::prefs::Prefs;
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Position {
    Tail,
    Row {
        offset: u64,
        index: u32,
        inset: f32,
        low: u64,
        high: u64,
    },
}

#[derive(Debug, PartialEq)]
pub(crate) struct View {
    pub slot: u32,
    pub feed: Option<FeedKey>,
    pub detail: Detail,
    pub position: Option<Position>,
}

pub(crate) enum Restore {
    Exact(View),
    Legacy(u32),
}

pub(crate) struct ViewPrefs(Prefs);

impl ViewPrefs {
    pub fn new(prefs: Prefs) -> Self {
        #[cfg(target_arch = "wasm32")]
        let prefs = {
            let mut prefs = prefs;
            if let Some(raw) = storage().and_then(|s| s.get_item(WEB_VIEW).ok().flatten())
                && let Ok(value) = serde_json::from_str::<Value>(&raw)
            {
                for key in ["detail", "view_v2"] {
                    if let Some(data) = value.get(key) {
                        let _ = prefs.set(key, data);
                    }
                }
            }
            prefs
        };
        Self(prefs)
    }

    pub fn detail(&self) -> Detail {
        detail(self.0.get::<String>("detail").as_deref())
    }

    pub fn set_detail(&mut self, mode: Detail) {
        let _ = self.0.set("detail", name(mode));
        self.flush_web();
    }

    pub fn restore(&self) -> Option<Restore> {
        if self.0.contains("view_v2") {
            decode(self.0.get("view_v2")?).map(Restore::Exact)
        } else {
            self.0.get("slot").map(Restore::Legacy)
        }
    }

    pub fn save(&mut self, view: Option<&View>) {
        let _ = self.0.set("view_v2", &view.map(encode));
        self.remove_legacy();
        self.flush_web();
    }

    pub fn clear(&mut self) {
        self.remove_legacy();
        let _ = self.0.remove("view_v2");
        self.flush_web();
    }

    fn remove_legacy(&mut self) {
        let _ = self.0.remove("slot");
        let _ = self.0.remove("scroll_y");
    }

    fn flush_web(&self) {
        #[cfg(target_arch = "wasm32")]
        if let Some(storage) = storage() {
            let value =
                json!({ "detail": name(self.detail()), "view_v2": self.0.get::<Value>("view_v2") });
            let _ = storage.set_item(WEB_VIEW, &value.to_string());
        }
    }
}

#[cfg(target_arch = "wasm32")]
const WEB_VIEW: &str = "cctg-ui-view-v2";

#[cfg(target_arch = "wasm32")]
fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}

fn name(mode: Detail) -> &'static str {
    if mode == Detail::Full {
        "full"
    } else {
        "brief"
    }
}

fn detail(mode: Option<&str>) -> Detail {
    if mode == Some("full") {
        Detail::Full
    } else {
        Detail::Brief
    }
}

fn encode(view: &View) -> Value {
    let feed = view.feed.as_ref().map(|f| (&f.session, &f.agent));
    let position = view.position.map(|p| match p {
        Position::Tail => json!("tail"),
        Position::Row {
            offset,
            index,
            inset,
            low,
            high,
        } => json!([offset, index, inset, low, high]),
    });
    json!({"slot": view.slot, "feed": feed, "detail": name(view.detail), "position": position})
}

fn decode(data: Value) -> Option<View> {
    let (session, agent) =
        serde_json::from_value::<Option<(String, Option<String>)>>(data.get("feed")?.clone())
            .ok()?
            .unzip();
    let position = data.get("position").and_then(|p| {
        if p.as_str() == Some("tail") {
            return Some(Position::Tail);
        }
        let (offset, index, inset, low, high): (u64, u32, f32, u64, u64) =
            serde_json::from_value(p.clone()).ok()?;
        (inset.is_finite() && inset >= 0.0 && low <= offset && offset <= high).then_some(
            Position::Row {
                offset,
                index,
                inset,
                low,
                high,
            },
        )
    });
    Some(View {
        slot: u32::try_from(data.get("slot")?.as_u64()?).ok()?,
        feed: session.map(|session| FeedKey {
            session,
            agent: agent.flatten(),
        }),
        detail: detail(data.get("detail").and_then(Value::as_str)),
        position,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_new_record_does_not_resurrect_legacy_or_clear_detail() {
        let mut prefs = Prefs::memory();
        prefs.set("slot", &9_u32).unwrap();
        prefs.set("view_v2", &json!({"slot": 8})).unwrap();
        let mut prefs = ViewPrefs::new(prefs);
        assert!(prefs.restore().is_none());
        prefs.set_detail(Detail::Full);
        prefs.clear();
        assert!(prefs.restore().is_none());
        assert_eq!(prefs.detail(), Detail::Full);
    }

    #[test]
    fn exact_identity_and_large_offsets_round_trip_without_float_conversion() {
        let view = View {
            slot: 7,
            feed: Some(FeedKey {
                session: "fixture".into(),
                agent: Some("child".into()),
            }),
            detail: Detail::Full,
            position: Some(Position::Row {
                offset: u64::MAX - 1,
                index: 12,
                inset: 234.5,
                low: 0,
                high: u64::MAX,
            }),
        };
        assert_eq!(decode(encode(&view)), Some(view));
    }
}
