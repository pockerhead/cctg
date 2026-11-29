use crate::{driver, keys};
use cctg_client_core::{
    Client, ClientConfig, Command, Detail, FeedKey, Host, LinkError, LinkEvent, Phase, Row, RowId,
    SlotNode, Store, Transport, parse_link,
};
use rune::{Live, Tx, edit::TextEdit, prefs::Prefs, time};
use rune_kit::{
    ComboboxState, Kit,
    diff::{DiffMode, DiffState, FileDiff},
};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Ring {
    pub seq: u32,
    pub at: [f32; 2],
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Region {
    #[default]
    Tree,
    Feed,
    Dock,
}

pub struct State {
    pub client: Client<Box<dyn Transport>, Box<dyn Store>>,
    pub detail: Detail,
    pub selected: Option<u32>,
    pub open: Option<FeedKey>,
    pub(crate) tree: Vec<Host>,
    pub(crate) expanded: HashSet<u32>,
    pub(crate) tree_cursor: Option<String>,
    pub(crate) region: Region,
    pub(crate) cursor: Option<String>,
    pub(crate) rows: Arc<[Row]>,
    pub(crate) row_keys: Vec<String>,
    pub(crate) child: Option<(String, FeedKey)>,
    pub(crate) diff: Option<(String, DiffState)>,
    pub(crate) diff_mode: DiffMode,
    pub(crate) kit: Kit,
    pub(crate) palette: ComboboxState,
    pub(crate) palette_return: Option<String>,
    pub(crate) g_pending: bool,
    pub(crate) editing_join: bool,
    pub(crate) confirm_forget: bool,
    pub(crate) join_draft: TextEdit,
    pub(crate) name_draft: TextEdit,
    pub(crate) ws_draft: TextEdit,
    #[cfg(target_arch = "wasm32")]
    pub(crate) ws_edited: bool,
    pub(crate) form_error: Option<&'static str>,
    pub(crate) scroll_y: Live<f32>,
    pub(crate) pointer: Live<[f32; 2]>,
    pub(crate) ring: Ring,
    pub(crate) backend: String,
    pub(crate) system_material: bool,
    persist: Persist,
    restore_offset: Option<f32>,
    rng: u64,
    started: time::Instant,
}

struct Persist {
    prefs: Prefs,
    seen_scroll: Option<(f32, f64)>,
    saved_scroll: Option<f32>,
}

impl State {
    pub fn new(transport: Box<dyn Transport>, store: Box<dyn Store>, prefs: Prefs) -> Self {
        let detail = if prefs.get::<String>("detail").as_deref() == Some("full") {
            Detail::Full
        } else {
            Detail::Brief
        };
        let selected = prefs.get("slot");
        let saved_scroll = prefs
            .get::<f32>("scroll_y")
            .filter(|y| y.is_finite() && *y >= 0.0);
        let rng = time::system_now()
            .duration_since(time::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos() as u64)
            .max(1);
        Self {
            client: Client::new(
                transport,
                store,
                ClientConfig::default(),
                if cfg!(target_arch = "wasm32") {
                    "cctg-web"
                } else {
                    "cctg-desktop"
                },
                option_env!("CCTG_BUILD_ID")
                    .unwrap_or(env!("CARGO_PKG_VERSION"))
                    .into(),
                0,
            ),
            detail,
            selected,
            open: None,
            tree: Vec::new(),
            expanded: HashSet::new(),
            tree_cursor: None,
            region: Region::Tree,
            cursor: None,
            rows: Arc::from([]),
            row_keys: Vec::new(),
            child: None,
            diff: None,
            diff_mode: DiffMode::Unified,
            kit: Kit::neutral(true),
            palette: ComboboxState::default(),
            palette_return: None,
            g_pending: false,
            editing_join: false,
            confirm_forget: false,
            join_draft: {
                let mut edit = TextEdit::new("");
                edit.set_secure(true);
                edit
            },
            name_draft: TextEdit::new(driver::default_name()),
            ws_draft: TextEdit::new(driver::page_ws().unwrap_or_default()),
            #[cfg(target_arch = "wasm32")]
            ws_edited: false,
            form_error: None,
            scroll_y: Live::new(0.0),
            pointer: Live::new([-10_000.0, -10_000.0]),
            ring: Ring::default(),
            backend: String::new(),
            system_material: false,
            persist: Persist {
                prefs,
                seen_scroll: None,
                saved_scroll,
            },
            restore_offset: saved_scroll,
            rng,
            started: time::now(),
        }
    }

    pub(crate) fn join_screen(&self) -> bool {
        self.editing_join
            || matches!(
                self.client.phase(),
                Phase::NoCredentials { .. } | Phase::NeedsLink { .. } | Phase::Redeeming
            )
    }

    fn now(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn jitter(&mut self) -> u32 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        self.rng as u32
    }

    fn wake(&self, tx: &mut Tx) {
        if let Some(at) = self.client.next_wake() {
            tx.wake_after(Duration::from_millis(at.saturating_sub(self.now())));
        }
    }

    pub fn on_link(&mut self, event: LinkEvent, tx: &mut Tx) {
        let before = self.client.fleet().cursor();
        let was_resyncing = self.client.fleet().awaiting_snapshot;
        self.client.on_link(event, self.now());
        let fleet = self.client.fleet();
        if before != fleet.cursor() || (was_resyncing && !fleet.awaiting_snapshot) {
            self.tree = self.client.tree();
            if let Some(id) = self.selected
                && let Some(slot) = self.slot(id)
            {
                let root = slot.session.as_ref().map(|session| FeedKey {
                    session: session.clone(),
                    agent: None,
                });
                if self.open != root
                    && !self.open.as_ref().is_some_and(|key| {
                        slot.children.iter().any(|child| {
                            crate::view::tree::child_key(slot, child).as_ref() == Some(key)
                        })
                    })
                {
                    let initial = self.open.is_none();
                    let (restore, region) = (self.restore_offset, self.region);
                    self.open_slot(id, tx);
                    if initial {
                        self.restore_offset = restore;
                    } else {
                        self.region = region;
                    }
                }
            }
        }
        self.refresh_rows(tx);
        self.wake(tx);
    }

    pub fn command(&mut self, command: Command, tx: &mut Tx) {
        if matches!(command, Command::Forget | Command::Join { .. }) {
            self.open = None;
            self.tree.clear();
            self.expanded.clear();
            self.tree_cursor = None;
            self.selected = None;
            self.child = None;
            self.diff = None;
            self.cursor = None;
            self.persist.saved_scroll = None;
            self.restore_offset = None;
            let _ = self.persist.prefs.remove("slot");
            let _ = self.persist.prefs.remove("scroll_y");
        }
        let jitter = self.jitter();
        self.client.command(command, self.now(), jitter);
        self.refresh_rows(tx);
        self.wake(tx);
    }

    #[cfg(target_arch = "wasm32")]
    pub(crate) fn link_edited(&mut self, _: &mut Tx) {
        if !self.ws_edited {
            let page = driver::page_ws();
            let url = parse_link(&self.join_draft.text)
                .ok()
                .and_then(|link| link.ws_default(page.as_deref()))
                .filter(|url| cctg_client_core::check_ws(url).is_ok())
                .or(page);
            self.ws_draft = TextEdit::new(url.unwrap_or_default());
        }
    }

    pub(crate) fn use_link(&mut self, tx: &mut Tx) {
        if matches!(self.client.phase(), Phase::Redeeming) {
            return;
        }
        let parsed = parse_link(&self.join_draft.text);
        let link = match parsed {
            Ok(link) => link,
            Err(e) => {
                self.form_error = Some(link_error(e));
                return;
            }
        };
        #[cfg(not(target_arch = "wasm32"))]
        let ws = {
            match link.for_desktop() {
                Err(e) => {
                    self.form_error = Some(link_error(e));
                    return;
                }
                Ok(target)
                    if target
                        .pin
                        .as_deref()
                        .is_some_and(|p| cctg_pin::CertPin::parse(p).is_none()) =>
                {
                    self.form_error = Some("В ссылке неверный pin");
                    return;
                }
                Ok(_) => None,
            }
        };
        #[cfg(target_arch = "wasm32")]
        let ws = {
            let draft = self.ws_draft.text.trim();
            let page = driver::page_ws();
            let url = if self.ws_edited && !draft.is_empty() {
                Some(draft.to_owned())
            } else {
                link.ws_default(page.as_deref())
            };
            let Some(url) = url else {
                self.form_error = Some("Укажите адрес WebSocket");
                return;
            };
            if let Err(e) = cctg_client_core::check_ws(&url) {
                self.form_error = Some(link_error(e));
                return;
            }
            self.ws_draft = TextEdit::new(url.clone());
            Some(url)
        };
        let name = self.name_draft.text.trim();
        let name = if name.is_empty() {
            driver::default_name()
        } else {
            name.to_owned()
        };
        self.join_draft.clear();
        self.form_error = None;
        self.editing_join = false;
        self.command(Command::Join { link, name, ws }, tx);
    }

    pub(crate) fn slot(&self, id: u32) -> Option<&SlotNode> {
        self.tree
            .iter()
            .flat_map(|h| &h.folders)
            .flat_map(|f| &f.slots)
            .find(|slot| slot.slot == id)
    }

    pub fn open_slot(&mut self, slot: u32, tx: &mut Tx) {
        let Some(node) = self.slot(slot) else {
            return;
        };
        let key = node.session.clone().map(|session| FeedKey {
            session,
            agent: None,
        });
        self.tree_cursor = Some(keys::slot_key(slot));
        self.open_feed(slot, key, tx);
    }

    pub(crate) fn open_feed(&mut self, slot: u32, key: Option<FeedKey>, tx: &mut Tx) {
        self.selected = Some(slot);
        self.region = Region::Feed;
        let _ = self.persist.prefs.set("slot", &slot);
        if self.open != key {
            self.child = None;
            self.diff = None;
            self.cursor = None;
            self.restore_offset = None;
            self.open = key;
            self.scroll_y.set(0.0);
            tx.scroll_to_bottom_instant(keys::FEED);
        }
        if let Some(key) = self.open.clone() {
            self.command(Command::Open(key), tx);
        } else {
            self.refresh_rows(tx);
        }
    }

    pub(crate) fn older(&mut self, tx: &mut Tx) {
        if let Some(key) = self.open.clone() {
            self.command(Command::Older(key), tx);
        }
    }

    pub(crate) fn toggle_detail(&mut self, tx: &mut Tx) {
        self.detail = if self.detail == Detail::Brief {
            Detail::Full
        } else {
            Detail::Brief
        };
        let _ = self.persist.prefs.set(
            "detail",
            if self.detail == Detail::Full {
                "full"
            } else {
                "brief"
            },
        );
        self.refresh_rows(tx);
    }

    pub(crate) fn toggle_diff_mode(&mut self) {
        self.diff_mode = if self.diff_mode == DiffMode::Unified {
            DiffMode::Split
        } else {
            DiffMode::Unified
        };
        if let Some((_, diff)) = &mut self.diff {
            diff.set_mode(self.diff_mode);
        }
    }

    pub(crate) fn activate_row(&mut self, index: usize, tx: &mut Tx) {
        let Some(row) = self.rows.get(index) else {
            return;
        };
        let Row::Call {
            id, child, diffs, ..
        } = row
        else {
            return;
        };
        if let Some(agent) = child {
            if self.child.as_ref().is_some_and(|(open, _)| open == id) {
                self.child = None;
            } else if let Some(top) = &self.open {
                let key = FeedKey {
                    session: top.session.clone(),
                    agent: Some(agent.clone()),
                };
                self.child = Some((id.clone(), key.clone()));
                self.command(Command::Open(key), tx);
            }
        } else if !diffs.is_empty() {
            if self.diff.as_ref().is_some_and(|(open, _)| open == id) {
                self.diff = None;
            } else {
                let mut diff = DiffState::new(
                    diffs
                        .iter()
                        .map(|d| {
                            FileDiff::from_texts(&d.path, d.old.as_deref().unwrap_or(""), &d.new)
                        })
                        .collect(),
                );
                diff.set_wrap(true);
                diff.set_mode(self.diff_mode);
                self.diff = Some((id.clone(), diff));
            }
        }
    }

    fn refresh_rows(&mut self, tx: &mut Tx) {
        let feed = self
            .open
            .as_ref()
            .and_then(|key| self.client.feeds().get(key).map(|feed| (key, feed)));
        if let Some((key, feed)) = feed {
            let projection = feed.projected_rows(self.detail);
            if !Arc::ptr_eq(&projection.rows, &self.rows) {
                let session = row_key_segment(&key.session);
                let agent = key.agent.as_deref().map(row_key_segment);
                let generation = feed.generation();
                let scope = if let Some(agent) = agent {
                    format!("msg-{generation}:{session}:agent:{agent}")
                } else {
                    format!("msg-{generation}:{session}:root")
                };
                self.row_keys = projection
                    .ids
                    .iter()
                    .map(|id| match id {
                        RowId::Item { offset, index } => format!("{scope}:{offset}:{index}"),
                        RowId::InProgress => format!("{scope}:pending"),
                    })
                    .collect();
                self.rows = projection.rows;
                if self
                    .cursor
                    .as_ref()
                    .is_some_and(|key| !self.row_keys.contains(key))
                {
                    self.cursor = None;
                }
            }
        } else if !self.rows.is_empty() {
            self.rows = Arc::from([]);
            self.row_keys.clear();
            self.cursor = None;
        }
        if !self.rows.is_empty()
            && let Some(y) = self.restore_offset.take()
        {
            tx.scroll_to(keys::FEED, 0.0, y);
        }
    }
}

// Row keys also serve as path selectors for Rune, so escape separators.
fn row_key_segment(value: &str) -> String {
    value
        .replace('%', "%25")
        .replace('/', "%2F")
        .replace(':', "%3A")
}

pub(crate) fn poll(s: &mut State, t: f64, tx: &mut Tx) -> bool {
    let rev = s.client.rev();
    let now = s.now();
    if s.client.next_wake().is_some_and(|at| now >= at) {
        let jitter = s.jitter();
        s.client.on_tick(now, jitter);
        s.refresh_rows(tx);
    }
    s.wake(tx);
    let y = s.scroll_y.get();
    if !s.rows.is_empty() && s.persist.prefs.is_persistent() && s.persist.saved_scroll != Some(y) {
        match s.persist.seen_scroll {
            Some((v, since)) if v == y => {
                if t >= since + 0.5 {
                    let _ = s.persist.prefs.set("scroll_y", &y);
                    s.persist.saved_scroll = Some(y);
                } else {
                    tx.wake_at(since + 0.5);
                }
            }
            _ => {
                s.persist.seen_scroll = Some((y, t));
                tx.wake_at(t + 0.5);
            }
        }
    }
    s.client.rev() != rev
}

fn link_error(error: LinkError) -> &'static str {
    match error {
        LinkError::BadLink => "Вставьте ссылку из /join client",
        LinkError::Version => "Эта версия ссылки не поддерживается",
        LinkError::NoPin => "Ссылка без pin годится только для этой машины",
        LinkError::InsecureWs => "Нужен адрес wss://",
    }
}
