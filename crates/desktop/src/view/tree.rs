use super::{
    Tokens, button,
    fleet::{self, Filter, Status},
    panel,
};
use crate::{
    keys,
    state::{Route, State},
};
use cctg_client_core::{
    FeedKey, SlotNode,
    protocol_fleet::{Child, ChildKind},
};
use rune::{El, ScrollSpec, col, el, row, text, text_input, tok::type_};
use rune_kit::ScrollBar;

pub(crate) enum Entry<'a> {
    Slot(&'a SlotNode, Status),
    Child(&'a SlotNode, &'a Child),
}

impl Entry<'_> {
    pub fn key(&self) -> String {
        match self {
            Self::Slot(slot, _) => keys::slot_key(slot.slot),
            Self::Child(slot, child) => {
                format!("child-{}-{:?}-{}", slot.slot, child.kind, child.id)
            }
        }
    }

    pub fn parent(&self) -> u32 {
        match self {
            Self::Slot(slot, _) | Self::Child(slot, _) => slot.slot,
        }
    }
}

pub fn child_key(slot: &SlotNode, child: &Child) -> Option<FeedKey> {
    Some(match child.kind {
        ChildKind::Subagent => FeedKey {
            session: slot.session.clone()?,
            agent: Some(child.id.clone()),
        },
        ChildKind::Nested => FeedKey {
            session: child.id.clone(),
            agent: None,
        },
    })
}

fn child_label(child: &Child) -> String {
    match child.kind {
        ChildKind::Subagent => format!("↳ {}", child.label),
        ChildKind::Nested => format!("⇣ nested {}", child.id.chars().take(8).collect::<String>()),
    }
}

pub fn entries(s: &State) -> impl Iterator<Item = Entry<'_>> {
    let query = fleet::normalized(&s.search.text);
    let mut entries = Vec::new();
    for card in fleet::cards(s)
        .into_iter()
        .filter(|card| s.filter.includes(card.status))
    {
        let slot = card.slot;
        let root_matches = query.is_empty()
            || [
                slot.title.as_str(),
                card.host,
                card.folder,
                &slot.ordinal.to_string(),
                &format!("#{}", slot.ordinal),
            ]
            .into_iter()
            .any(|label| fleet::normalized(label).contains(&query));
        let matches_child = |c: &Child| {
            !query.is_empty()
                && (fleet::normalized(&c.label).contains(&query)
                    || fleet::normalized(&child_label(c)).contains(&query))
        };
        if !root_matches && !slot.children.iter().any(matches_child) {
            continue;
        }
        entries.push(Entry::Slot(slot, card.status));
        entries.extend(
            slot.children
                .iter()
                .filter(|c| matches_child(c) || root_matches && s.expanded.contains(&slot.slot))
                .map(|child| Entry::Child(slot, child)),
        );
    }
    entries.into_iter()
}

pub(super) fn tree(s: &State, t: &Tokens) -> El {
    let mut list = col()
        .key(keys::TREE)
        .role("tree")
        .w_full()
        .gap(4.0)
        .focus_group()
        .on_key(keys::tree);
    let mut count = 0;
    for entry in entries(s) {
        count += 1;
        let key = entry.key();
        let focused = s.tree_cursor.as_ref() == Some(&key);
        match entry {
            Entry::Slot(slot, status) => {
                let state_color = match status {
                    Status::Waiting => t.warning,
                    Status::Working => t.accent,
                    Status::Idle => t.live,
                    Status::Ended | Status::Offline => t.muted,
                };
                let id = slot.slot;
                let active = s.selected == Some(id)
                    && s.open.as_ref().is_none_or(|k| {
                        k.agent.is_none() && slot.session.as_ref() == Some(&k.session)
                    });
                let item = row()
                    .key(key)
                    .role("treeitem")
                    .label(&slot.title)
                    .focusable(true)
                    .focus_selected(focused)
                    .focus_ring(2.0, -1.0, t.accent)
                    .w_full()
                    .min_h(34.0)
                    .px(8.0)
                    .gap(8.0)
                    .center_y()
                    .radius(8.0)
                    .fill(if active { t.raised } else { t.panel.alpha(0.0) })
                    .child(el().size(6.0, 6.0).radius(3.0).fill(state_color))
                    .child(
                        col()
                            .grow(1.0)
                            .min_w(0.0)
                            .child(
                                text(&slot.title)
                                    .font(type_::BODY)
                                    .wrap_anywhere()
                                    .color(t.text),
                            )
                            .child(text(status.label()).font(type_::LABEL).color(state_color)),
                    )
                    .on_press_tx(move |s: &mut State, tx| keys::open_slot(s, id, tx));
                let mut line = row()
                    .w_full()
                    .center_y()
                    .child(item.grow(1.0).shrink().min_w(0.0));
                if !slot.children.is_empty() {
                    line = line.child(
                        button(
                            &format!("expand-{id}"),
                            if s.expanded.contains(&id) {
                                "⌄"
                            } else {
                                "›"
                            },
                            t,
                        )
                        .tab_index(-1)
                        .on_press_tx(move |s: &mut State, tx| {
                            keys::change_entries(s, tx, |s| {
                                if !s.expanded.remove(&id) {
                                    s.expanded.insert(id);
                                }
                            });
                        }),
                    );
                }
                list = list.child(line);
            }
            Entry::Child(slot, child) => {
                let id = slot.slot;
                let feed = child_key(slot, child);
                let active = s.selected == Some(id) && feed.is_some() && s.open == feed;
                let capture = key.clone();
                list = list.child(
                    row()
                        .key(key)
                        .role("treeitem")
                        .min_h(30.0)
                        .w_full()
                        .px(18.0)
                        .center_y()
                        .focusable(true)
                        .focus_selected(focused)
                        .focus_ring(2.0, -1.0, t.accent)
                        .fill(if active { t.raised } else { t.panel.alpha(0.0) })
                        .child(
                            text(child_label(child))
                                .font(type_::LABEL)
                                .wrap_anywhere()
                                .color(if child.running { t.accent } else { t.muted }),
                        )
                        .on_press_tx(move |s: &mut State, tx| {
                            s.tree_cursor = Some(capture.clone());
                            s.open_feed(id, feed.clone(), tx);
                            keys::focus(s, crate::state::Region::Feed, tx);
                        }),
                );
            }
        }
    }
    if count == 0 {
        list = list.child(
            text(if s.tree.is_empty() {
                "Нет видимых сессий"
            } else {
                "Нет совпадений"
            })
            .font(type_::BODY)
            .color(t.muted),
        );
    }
    let scroll = col()
        .key("tree-scroll")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(list)
        .scroll_bar(&s.kit);
    let search = text_input(&s.search, type_::BODY)
        .single_line()
        .key(keys::SEARCH)
        .label("Поиск сессий")
        .w_full()
        .padding(8.0)
        .fill(t.raised)
        .color(t.text)
        .focus_ring(2.0, 1.0, t.accent)
        .on_edit(|s: &mut State| &mut s.search)
        .on_focus_change(|s: &mut State, focused, _| {
            if focused {
                s.g_pending = false;
            }
        })
        .on_input_change(|s: &mut State, tx| keys::reconcile_entries(s, tx, None));
    let cards = fleet::cards(s);
    let mut filters = row().w_full().wrap().gap(4.0);
    for (filter, id, label) in [
        (Filter::Waiting, "filter-waiting", "Ждут"),
        (Filter::Working, "filter-working", "Работают"),
        (Filter::All, "filter-all", "Все"),
    ] {
        let count = cards.iter().filter(|c| filter.includes(c.status)).count();
        filters = filters.child(
            button(id, format!("{label} {count}"), t)
                .border(1.0, if s.filter == filter { t.accent } else { t.line })
                .on_key(move |s: &mut State, ev, tx| {
                    if !keys::activate(ev, tx) {
                        return false;
                    }
                    keys::change_entries(s, tx, |s| s.filter = filter);
                    true
                })
                .on_press_tx(move |s: &mut State, tx| {
                    keys::change_entries(s, tx, |s| s.filter = filter)
                }),
        );
    }
    let hosts = cards
        .iter()
        .map(|c| c.host)
        .collect::<std::collections::HashSet<_>>()
        .len();
    panel(t)
        .key("sessions")
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .padding(12.0)
        .gap(6.0)
        .child(
            text(if s.route == Route::Fleet {
                "Fleet"
            } else {
                "Сессии"
            })
            .font(type_::TITLE)
            .color(t.text),
        )
        .child(
            text(format!("Хосты с сессиями: {hosts}"))
                .font(type_::LABEL)
                .color(t.muted),
        )
        .child(search)
        .child(filters)
        .child(scroll)
}
