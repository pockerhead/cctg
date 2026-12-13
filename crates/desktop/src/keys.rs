use crate::{
    state::{Region, Route, State},
    view::{
        Layout, dashboard, fleet, list,
        tree::{self, Entry},
    },
};
use cctg_client_core::{Command, Row, protocol_fleet::InteractionView};
use rune::{Chord, KeyEvent, Tx};
use rune_kit::{ComboboxEvent, ComboboxOption};

pub const TREE: &str = "tree";
pub const SEARCH: &str = "session-search";

pub(crate) fn dock_key(i: &InteractionView) -> String {
    format!("dock-{}", i.key.0.replace('%', "%25").replace('/', "%2F"))
}
pub(crate) fn priority_key(request: &InteractionView) -> String {
    format!("priority-{}", dock_key(request))
}

pub(crate) fn open_priority(s: &mut State, slot: u32, key: &str, tx: &mut Tx) {
    open_slot(s, slot, tx);
    if s.route == Route::Session && fleet::dock_requests(s).any(|request| dock_key(request) == key)
    {
        s.region = Region::Dock;
        tx.focus(key, true);
        tx.scroll_into_view(key.to_owned());
    }
}

pub(crate) fn priority(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let entries = dashboard::priority(s);
    if let Some(index) = entries
        .iter()
        .position(|request| tx.focused() == Some(&priority_key(request)))
    {
        if let Some(delta) = step(ev, tx)
            && !s.g_pending
        {
            let key = priority_key(
                entries[(index as isize + delta).rem_euclid(entries.len() as isize) as usize],
            );
            tx.focus(&key, true);
            tx.scroll_into_view(key);
            return true;
        }
        if activate(ev, tx) {
            let request = entries[index];
            let (slot, key) = (request.slot, dock_key(request));
            open_priority(s, slot, &key, tx);
            return true;
        }
    }
    global(s, ev, tx)
}

pub const FEED: &str = "conversation";
pub const ANSWER_START: &str = "answer-start";
pub const ANSWER_END: &str = "answer-end";
pub const DOCK: &str = "dock";
pub const JOIN: &str = "join-link";
pub const COMPOSER: &str = "composer";

pub fn slot_key(id: u32) -> String {
    format!("slot-{id}")
}

fn is(ev: &KeyEvent, tx: &Tx, spec: &str) -> bool {
    Chord::parse(spec).is_ok_and(|c| c.matches_tx(ev, tx))
}

pub(crate) fn activate(ev: &KeyEvent, tx: &Tx) -> bool {
    is(ev, tx, "enter") || is(ev, tx, "space")
}

pub fn commands(s: &State) -> Vec<ComboboxOption> {
    let mut options: Vec<_> = [
        ("sessions", "Перейти к списку", "G S"),
        ("detail", "Brief / Full", ""),
        ("diff-mode", "Diff: split / unified", ""),
        ("reconnect", "Переподключиться", ""),
        ("join", "Вставить ссылку подключения", ""),
        ("forget", "Забыть этот hub", ""),
    ]
    .into_iter()
    .map(|(id, label, detail)| ComboboxOption {
        detail: detail.into(),
        ..ComboboxOption::new(id, label)
    })
    .collect();
    if session_available(s) {
        options.push(ComboboxOption {
            detail: "G F".into(),
            ..ComboboxOption::new("feed", "Перейти к ленте")
        });
    }
    if s.composer_session().is_some() {
        options.push(ComboboxOption::new("write", "Написать в сессию"));
    }
    if fleet::dock_requests(s).next().is_some() {
        options.push(ComboboxOption::new("requests", "Перейти к запросам"));
    }
    options.extend(fleet::cards(s).into_iter().map(|card| {
        ComboboxOption::new(
            format!("open-{}", card.slot.slot),
            format!("Открыть: {}", card.slot.title),
        )
    }));
    options
}

pub fn choose(s: &mut State, id: &str, tx: &mut Tx) {
    let previous = s.palette_return.take();
    match id {
        "sessions" => return focus(s, Region::Tree, tx),
        "feed" => return focus(s, Region::Feed, tx),
        "requests" => return focus(s, Region::Dock, tx),
        "write" => {
            s.set_route(Route::Session, Region::Dock, tx);
            return tx.focus(COMPOSER, true);
        }
        "join" => {
            s.suspend_feed(tx);
            s.editing_join = true;
            s.form_error = None;
            return tx.focus(JOIN, true);
        }
        "forget" => {
            s.suspend_feed(tx);
            s.confirm_forget = true;
            return tx.focus("cancel-forget", true);
        }
        "detail" => s.toggle_detail(tx),
        "diff-mode" => s.toggle_diff_mode(),
        "reconnect" => s.command(Command::Reconnect, tx),
        other => {
            if let Some(slot) = other.strip_prefix("open-").and_then(|s| s.parse().ok()) {
                return open_slot(s, slot, tx);
            }
        }
    }
    if let Some(key) = previous {
        tx.focus(key, true);
    } else {
        tx.blur();
    }
}

pub(crate) fn session_available(s: &State) -> bool {
    s.selected.is_some() && (s.open.is_some() || s.selected.and_then(|id| s.slot(id)).is_some())
}

pub(crate) fn slot_focus_key(route: Route, slot: u32) -> String {
    let key = slot_key(slot);
    if route == Route::Fleet {
        key
    } else {
        format!("sidebar-{key}")
    }
}

pub(crate) fn open_details(s: &mut State, tx: &mut Tx) {
    s.details_open = true;
    tx.focus("details-close", true);
}

pub(crate) fn close_details(s: &mut State, tx: &mut Tx) {
    s.details_open = false;
    tx.focus("details-trigger", true);
}

fn request_keys(s: &State) -> Vec<String> {
    match s.route {
        Route::Fleet => dashboard::priority(s)
            .into_iter()
            .map(priority_key)
            .collect(),
        Route::Session => fleet::dock_requests(s).map(dock_key).collect(),
    }
}

pub(crate) fn request_location(s: &State, tx: &Tx) -> Option<(usize, Vec<String>)> {
    let focused = tx.focused()?;
    if !focused.starts_with("dock-") && !focused.starts_with("priority-") {
        return None;
    }
    let keys = request_keys(s);
    let index = keys.iter().position(|key| focused == key)?;
    Some((index, keys))
}

pub(crate) fn reconcile_requests(s: &mut State, tx: &mut Tx, prior: Option<(usize, Vec<String>)>) {
    let Some((index, previous)) = prior else {
        return;
    };
    let key = &previous[index];
    if tx.focused() != Some(key) {
        return;
    }
    let cards = request_keys(s);
    if cards.contains(key) {
        return;
    }
    let neighbor = previous[index + 1..]
        .iter()
        .chain(previous[..index].iter().rev())
        .find(|next| cards.contains(next));
    if let Some(next) = neighbor {
        tx.focus(next, true);
        tx.scroll_into_view(next.clone());
    } else {
        focus(
            s,
            if s.route == Route::Session {
                Region::Feed
            } else {
                Region::Tree
            },
            tx,
        );
    }
}

pub fn back(s: &mut State, tx: &mut Tx) {
    s.set_route(Route::Fleet, Region::Tree, tx);
    focus(s, Region::Tree, tx);
}

pub fn focus(s: &mut State, region: Region, tx: &mut Tx) {
    match region {
        Region::Tree => {
            let route = if s.layout == Layout::Narrow {
                Route::Fleet
            } else {
                s.route
            };
            s.set_route(route, region, tx);
            let key = tree::entries(s)
                .find(|e| s.tree_cursor.as_ref().is_some_and(|k| k == &e.key(s.route)))
                .or_else(|| tree::entries(s).next())
                .map_or_else(|| SEARCH.into(), |e| e.key(s.route));
            tx.focus(&key, true);
            tx.scroll_into_view(key);
        }
        Region::Feed if session_available(s) => {
            s.set_route(Route::Session, region, tx);
            tx.focus(FEED, true);
        }
        Region::Dock => {
            let first = fleet::dock_requests(s).next().map(dock_key);
            if let Some(key) = first {
                s.set_route(Route::Session, region, tx);
                tx.focus(&key, true);
                tx.scroll_into_view(key);
            }
        }
        _ => {}
    }
}

pub(crate) fn change_entries(s: &mut State, tx: &mut Tx, edit: impl FnOnce(&mut State)) {
    let prior = entry_location(s, tx);
    edit(s);
    reconcile_entries(s, tx, prior);
}

/// The finished-children expander (TASK-112): folds or unfolds the history,
/// keyed by the root session id. Enter and the pointer press share it.
pub(crate) fn toggle_finished(s: &mut State, tx: &mut Tx, session: Option<String>) {
    change_entries(s, tx, move |s| {
        if let Some(session) = session
            && !s.children_open.remove(&session)
        {
            s.children_open.insert(session);
        }
    });
}

pub(crate) fn entry_location(s: &State, tx: &Tx) -> Option<(usize, u32)> {
    let key = tx.focused()?;
    tree::entries(s)
        .enumerate()
        .find_map(|(i, e)| (e.key(s.route) == key).then(|| (i, e.parent())))
}

pub(crate) fn reconcile_entries(s: &mut State, tx: &mut Tx, prior: Option<(usize, u32)>) {
    let entries: Vec<_> = tree::entries(s).map(|e| e.key(s.route)).collect();
    if s.tree_cursor
        .as_ref()
        .is_some_and(|key| !entries.contains(key))
    {
        s.tree_cursor = None;
    }
    // TASK-113/116: a focused hub switcher control (a rail square, or a chip
    // on narrow) whose domain left the fleet moves to «Все хабы», or to the
    // search field when the switcher is gone. Only a focused switcher
    // control is touched, so the composer never loses focus here.
    if let Some(focused) = tx.focused().map(str::to_owned)
        && focused.starts_with("hub-")
    {
        let hubs = tree::hub_keys(s);
        if !hubs.contains(&focused) {
            let next = if hubs.iter().any(|key| key == "hub-all") {
                "hub-all".to_owned()
            } else {
                SEARCH.into()
            };
            tx.focus(next, true);
        }
    }
    if let Some(key) = tx.focused().and_then(|k| k.strip_prefix("mobile-domain-"))
        && !s
            .tree
            .iter()
            .flat_map(|h| &h.folders)
            .flat_map(|f| &f.slots)
            .any(|slot| slot.domain.as_ref().is_some_and(|d| d.key == key))
    {
        s.hubs_open = false;
        tx.focus("mobile-hubs", true);
    }
    if let Some((index, parent)) = prior
        && tx
            .focused()
            .is_some_and(|key| !entries.iter().any(|e| e == key))
    {
        let parent = slot_focus_key(s.route, parent);
        let key = if entries.contains(&parent) {
            Some(parent)
        } else {
            entries
                .get(index.min(entries.len().saturating_sub(1)))
                .cloned()
        };
        s.tree_cursor = key.clone();
        tx.focus(key.unwrap_or_else(|| SEARCH.into()), true);
    }
}

pub fn open_slot(s: &mut State, slot: u32, tx: &mut Tx) {
    s.open_slot(slot, tx);
    if s.selected == Some(slot) && s.route == Route::Session {
        focus(s, Region::Feed, tx);
    }
}

pub fn cancel_join(s: &mut State, tx: &mut Tx) {
    s.editing_join = false;
    s.join_draft.clear();
    s.form_error = None;
    focus(s, s.region, tx);
}

/// Keys of the prompt composer: escape leaves it, enter submits through
/// the input's own `on_submit`.
pub fn composer(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if is(ev, tx, "escape") {
        focus(s, Region::Feed, tx);
        return true;
    }
    false
}

pub fn join(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if s.editing_join && is(ev, tx, "escape") {
        cancel_join(s, tx);
        return true;
    }
    false
}

pub fn global(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if s.join_screen() {
        return false;
    }
    if s.confirm_forget {
        if is(ev, tx, "escape") {
            s.confirm_forget = false;
            focus(s, s.region, tx);
            return true;
        }
        return false;
    }
    if s.hubs_open && is(ev, tx, "escape") {
        s.hubs_open = false;
        tx.focus("mobile-hubs", true);
        return true;
    }
    if tx.focused() == Some(SEARCH) || tx.focused() == Some(COMPOSER) {
        s.g_pending = false;
        return false;
    }
    if s.details_open && s.layout != Layout::Wide && is(ev, tx, "escape") {
        close_details(s, tx);
        return true;
    }
    let pending = std::mem::take(&mut s.g_pending);
    if is(ev, tx, "mod+k") {
        if !s.palette.is_open() {
            s.palette_return = tx.focused().map(str::to_owned);
        }
        s.palette.step(ComboboxEvent::Toggle { current: None });
        return true;
    }
    if pending {
        if is(ev, tx, "f") {
            focus(s, Region::Feed, tx);
            return true;
        }
        if is(ev, tx, "s") {
            focus(s, Region::Tree, tx);
            return true;
        }
    }
    if is(ev, tx, "g") {
        s.g_pending = true;
        return true;
    }
    false
}

fn step(ev: &KeyEvent, tx: &Tx) -> Option<isize> {
    if is(ev, tx, "down") || is(ev, tx, "j") {
        Some(1)
    } else if is(ev, tx, "up") || is(ev, tx, "k") {
        Some(-1)
    } else {
        None
    }
}

pub fn tree(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    // A focused domain header (TASK-112) is not an entry: Enter folds or
    // unfolds its section instead of opening entries[0].
    if s.route == Route::Fleet
        && let Some(key) = tx.focused().and_then(|k| k.strip_prefix("domain-"))
    {
        if is(ev, tx, "enter") {
            let key = key.to_owned();
            change_entries(s, tx, move |s| {
                if !s.collapsed_domains.remove(&key) {
                    s.collapsed_domains.insert(key.clone());
                }
            });
            return true;
        }
        return global(s, ev, tx);
    }
    let entries: Vec<_> = tree::entries(s).collect();
    let at = entries
        .iter()
        .position(|entry| tx.focused().is_some_and(|k| entry.key(s.route) == k))
        .unwrap_or(0);
    if !entries.is_empty() {
        if let Some(delta) = step(ev, tx)
            && !s.g_pending
        {
            let i = (at as isize + delta).rem_euclid(entries.len() as isize) as usize;
            let key = entries[i].key(s.route);
            s.tree_cursor = Some(key.clone());
            tx.focus(&key, true);
            tx.scroll_into_view(key);
            return true;
        }
        let current = &entries[at];
        if is(ev, tx, "enter") {
            let key = current.key(s.route);
            match current {
                Entry::Slot(slot, _) => open_slot(s, slot.slot, tx),
                Entry::Child(slot, child) => {
                    let id = slot.slot;
                    let feed = tree::child_key(slot, child);
                    s.tree_cursor = Some(key);
                    s.open_feed(id, feed, tx);
                    focus(s, Region::Feed, tx);
                }
                // The finished-children expander (TASK-112): Enter folds or
                // unfolds, keyed by the root session id.
                Entry::Finished(slot, _) => toggle_finished(s, tx, slot.session.clone()),
            }
            return true;
        }
        let parent = current.parent();
        if is(ev, tx, "right")
            && matches!(current, Entry::Slot(slot, _) if !slot.children.is_empty())
        {
            s.expanded.insert(parent);
            return true;
        }
        if is(ev, tx, "left") && s.expanded.remove(&parent) {
            let key = slot_focus_key(s.route, parent);
            s.tree_cursor = Some(key.clone());
            tx.focus(key, true);
            return true;
        }
    }
    global(s, ev, tx)
}

pub fn feed(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if is(ev, tx, "escape") {
        if s.details_open && s.layout != Layout::Wide {
            close_details(s, tx);
            return true;
        }
        if s.preview().is_some() || s.jump_failed() {
            s.return_to_feed(tx);
        } else {
            focus(s, Region::Tree, tx);
        }
        return true;
    }
    if is(ev, tx, "home") {
        tx.scroll_to_instant(FEED, 0.0, 0.0);
        if s.open
            .as_ref()
            .and_then(|k| s.client.feeds().get(k))
            .is_some_and(|f| f.can_load_older())
        {
            s.older(tx);
        }
        return true;
    }
    if tx.focused() == Some(FEED) {
        if is(ev, tx, "pageup") {
            tx.scroll_page(FEED, -1);
            return true;
        }
        if is(ev, tx, "pagedown") {
            tx.scroll_page(FEED, 1);
            return true;
        }
    }
    if let Some(last) = s.rows.len().checked_sub(1) {
        let at = s
            .cursor
            .as_ref()
            .and_then(|key| s.row_keys.iter().position(|k| k == key));
        if let Some(delta) = step(ev, tx)
            && !s.g_pending
        {
            let index = at.map_or(last, |i| i.saturating_add_signed(delta).min(last));
            if at != Some(index) {
                let key = s.row_keys[index].clone();
                s.cursor = Some(key.clone());
                let target = match &s.rows[index] {
                    Row::Answer { .. } | Row::Text { .. } => {
                        let edge = if delta > 0 { ANSWER_START } else { ANSWER_END };
                        format!("{key}/{edge}")
                    }
                    _ => key,
                };
                tx.scroll_into_view_in(FEED, target);
            }
            return true;
        }
        if is(ev, tx, "enter") {
            let i = at.unwrap_or(last);
            let key = s.row_keys[i].clone();
            s.cursor = Some(key.clone());
            let long = match &s.rows[i] {
                Row::Prompt { text, .. } | Row::Service { text, .. } => list::is_long(text),
                Row::Result { line, .. } => list::is_long(line),
                Row::Call {
                    input,
                    child,
                    diffs,
                    ..
                } if child.is_none() && diffs.is_empty() => {
                    input.as_deref().is_some_and(list::is_long)
                }
                _ => false,
            };
            if long {
                tx.focus(format!("body-{key}"), true);
            } else {
                s.activate_row(i, tx);
            }
            return true;
        }
        if is(ev, tx, "right")
            && let Some(i) = at
            && let Row::Call { id, .. } = &s.rows[i]
        {
            if s.child.as_ref().is_some_and(|(open, _)| open == id) {
                tx.focus("child-report-scroll", true);
            } else if s.diff.as_ref().is_some_and(|(open, _)| open == id) {
                tx.focus("diff-focus", true);
            }
            return true;
        }
    }
    global(s, ev, tx)
}

pub fn message(s: &mut State, ev: &KeyEvent, tx: &mut Tx, scroll: &str) -> bool {
    if is(ev, tx, "escape") || is(ev, tx, "left") {
        tx.focus(FEED, true);
        return true;
    }
    if is(ev, tx, "home") {
        tx.scroll_to_instant(scroll, 0.0, 0.0);
        return true;
    }
    if is(ev, tx, "end") {
        tx.scroll_to_bottom_instant(scroll);
        return true;
    }
    if is(ev, tx, "pageup") || is(ev, tx, "pagedown") {
        tx.scroll_page(scroll, if is(ev, tx, "pageup") { -1 } else { 1 });
        return true;
    }
    if let Some(delta) = step(ev, tx)
        && !s.g_pending
    {
        tx.scroll_page(scroll, delta as i32);
        return true;
    }
    // These keys act on the conversation cursor only while reading the outer feed.
    is(ev, tx, "enter") || is(ev, tx, "right") || global(s, ev, tx)
}

pub fn dock(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if is(ev, tx, "escape") {
        if s.details_open && s.layout != Layout::Wide {
            close_details(s, tx);
        } else {
            focus(s, Region::Feed, tx);
        }
        return true;
    }
    if let Some(delta) = step(ev, tx)
        && !s.g_pending
    {
        let entries: Vec<_> = fleet::dock_requests(s).map(dock_key).collect();
        if !entries.is_empty() {
            let current = entries
                .iter()
                .position(|key| tx.focused() == Some(key.as_str()))
                .unwrap_or(0);
            let to =
                &entries[(current as isize + delta).rem_euclid(entries.len() as isize) as usize];
            tx.focus(to, true);
            tx.scroll_into_view(to);
            return true;
        }
    }
    global(s, ev, tx)
}
