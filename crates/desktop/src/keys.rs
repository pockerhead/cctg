use crate::{
    state::{Region, State},
    view::{
        list,
        tree::{self, Entry},
    },
};
use cctg_client_core::{Command, Row, protocol_fleet::InteractionState};
use rune::{Chord, KeyEvent, Tx};
use rune_kit::{ComboboxEvent, ComboboxOption};

pub const TREE: &str = "tree";
pub const FEED: &str = "conversation";
pub const ANSWER_START: &str = "answer-start";
pub const ANSWER_END: &str = "answer-end";
pub const DOCK: &str = "dock";
pub const JOIN: &str = "join-link";

pub fn slot_key(id: u32) -> String {
    format!("slot-{id}")
}

fn is(ev: &KeyEvent, tx: &Tx, spec: &str) -> bool {
    Chord::parse(spec).is_ok_and(|c| c.matches_tx(ev, tx))
}

pub fn commands(s: &State) -> Vec<ComboboxOption> {
    let mut options: Vec<_> = [
        ("sessions", "Перейти к дереву", "G S"),
        ("feed", "Перейти к ленте", "G F"),
        ("requests", "Перейти к запросам", ""),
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
    options.extend(
        s.tree
            .iter()
            .flat_map(|h| &h.folders)
            .flat_map(|f| &f.slots)
            .map(|slot| {
                ComboboxOption::new(
                    format!("open-{}", slot.slot),
                    format!("Открыть: {}", slot.title),
                )
            }),
    );
    options
}

pub fn choose(s: &mut State, id: &str, tx: &mut Tx) {
    let previous = s.palette_return.take();
    match id {
        "sessions" => return focus(s, Region::Tree, tx),
        "feed" => return focus(s, Region::Feed, tx),
        "requests" => return focus(s, Region::Dock, tx),
        "join" => {
            s.editing_join = true;
            s.form_error = None;
            return tx.focus(JOIN, true);
        }
        "forget" => {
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

pub fn focus(s: &mut State, region: Region, tx: &mut Tx) {
    s.region = region;
    match region {
        Region::Tree => {
            let key = tree::entries(s)
                .find(|e| s.tree_cursor.as_ref().is_some_and(|k| k == &e.key()))
                .or_else(|| tree::entries(s).next())
                .map_or_else(|| TREE.into(), |e| e.key());
            tx.focus(key, true);
        }
        Region::Feed => tx.focus(FEED, true),
        Region::Dock => tx.focus("dock-0", true),
    }
}

pub fn open_slot(s: &mut State, slot: u32, tx: &mut Tx) {
    s.open_slot(slot, tx);
    focus(s, Region::Feed, tx);
}

pub fn cancel_join(s: &mut State, tx: &mut Tx) {
    s.editing_join = false;
    s.join_draft.clear();
    s.form_error = None;
    focus(s, s.region, tx);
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
    let entries: Vec<_> = tree::entries(s).collect();
    let at = entries
        .iter()
        .position(|entry| tx.focused().is_some_and(|k| entry.key() == k))
        .unwrap_or(0);
    if !entries.is_empty() {
        if let Some(delta) = step(ev, tx)
            && !s.g_pending
        {
            let i = (at as isize + delta).rem_euclid(entries.len() as isize) as usize;
            let key = entries[i].key();
            s.tree_cursor = Some(key.clone());
            tx.focus(&key, true);
            tx.scroll_into_view(key);
            return true;
        }
        let current = &entries[at];
        if is(ev, tx, "enter") {
            let key = current.key();
            match current {
                Entry::Slot(slot) => open_slot(s, slot.slot, tx),
                Entry::Child(slot, child) => {
                    let id = slot.slot;
                    let feed = tree::child_key(slot, child);
                    s.tree_cursor = Some(key);
                    s.open_feed(id, feed, tx);
                    focus(s, Region::Feed, tx);
                }
            }
            return true;
        }
        let parent = match current {
            Entry::Slot(slot) | Entry::Child(slot, _) => slot.slot,
        };
        if is(ev, tx, "right") && matches!(current, Entry::Slot(slot) if !slot.children.is_empty())
        {
            s.expanded.insert(parent);
            return true;
        }
        if is(ev, tx, "left") && s.expanded.remove(&parent) {
            let key = slot_key(parent);
            s.tree_cursor = Some(key.clone());
            tx.focus(key, true);
            return true;
        }
    }
    global(s, ev, tx)
}

pub fn feed(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if is(ev, tx, "escape") {
        focus(s, Region::Tree, tx);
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
                Row::Prompt { text } | Row::Service { text } => list::is_long(text),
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

pub fn message(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if is(ev, tx, "escape") || is(ev, tx, "left") {
        tx.focus(FEED, true);
        return true;
    }
    if let Some(delta) = step(ev, tx)
        && !s.g_pending
        && let Some(key) = tx.focused()
    {
        let key = if key == "diff-focus" {
            "edit-diff/scroll-scroll-area/scroll"
        } else {
            key
        };
        tx.scroll_page(key.to_string(), delta as i32);
        return true;
    }
    global(s, ev, tx)
}

pub fn dock(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if is(ev, tx, "escape") {
        focus(s, Region::Feed, tx);
        return true;
    }
    if let Some(delta) = step(ev, tx)
        && !s.g_pending
    {
        let current: usize = tx
            .focused()
            .and_then(|k| k.strip_prefix("dock-"))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let n = s
            .client
            .fleet()
            .interactions
            .values()
            .filter(|i| i.state == InteractionState::Open && Some(i.slot) == s.selected)
            .count()
            .max(1);
        let to = format!("dock-{}", (current as isize + delta).rem_euclid(n as isize));
        tx.focus(&to, true);
        tx.scroll_into_view(to);
        return true;
    }
    global(s, ev, tx)
}
