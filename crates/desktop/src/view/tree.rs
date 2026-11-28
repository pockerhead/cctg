use super::{Tokens, panel};
use crate::{keys, state::State};
use cctg_client_core::{
    FeedKey, SlotNode,
    protocol_fleet::{Child, ChildKind, SlotPhase},
};
use rune::{El, ScrollSpec, col, el, row, text, tok::type_};
use rune_kit::ScrollBar;

pub(crate) enum Entry<'a> {
    Slot(&'a SlotNode),
    Child(&'a SlotNode, &'a Child),
}
impl Entry<'_> {
    pub fn key(&self) -> String {
        match self {
            Self::Slot(slot) => keys::slot_key(slot.slot),
            Self::Child(slot, child) => {
                format!("child-{}-{:?}-{}", slot.slot, child.kind, child.id)
            }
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

pub fn entries(s: &State) -> impl Iterator<Item = Entry<'_>> {
    s.tree
        .iter()
        .flat_map(|h| &h.folders)
        .flat_map(|f| &f.slots)
        .flat_map(|slot| {
            std::iter::once(Entry::Slot(slot)).chain(
                slot.children
                    .iter()
                    .filter(|_| s.expanded.contains(&slot.slot))
                    .map(move |child| Entry::Child(slot, child)),
            )
        })
}

pub(super) fn tree(s: &State, t: &Tokens) -> El {
    let selected = s
        .tree_cursor
        .clone()
        .or_else(|| s.selected.map(keys::slot_key));
    let mut list = col()
        .key(keys::TREE)
        .role("tree")
        .w_full()
        .gap(4.0)
        .focus_group()
        .on_key(keys::tree);
    for host in &s.tree {
        list = list.child(text(&host.name).font(type_::TITLE).color(t.text).pt(8.0));
        for folder in &host.folders {
            list = list.child(text(&folder.name).font(type_::LABEL).color(t.muted).pt(4.0));
            for slot in &folder.slots {
                let key = keys::slot_key(slot.slot);
                let selected = selected.as_ref() == Some(&key);
                let (glyph, state_color) = if slot.waiting || slot.state == SlotPhase::Waiting {
                    ("!", t.warning)
                } else if slot.busy {
                    ("›", t.accent)
                } else if slot.state == SlotPhase::Alive {
                    ("•", t.live)
                } else if slot.state == SlotPhase::NoChannel {
                    ("○", t.warning)
                } else {
                    ("·", t.muted)
                };
                let id = slot.slot;
                let item = row()
                    .key(key)
                    .role("treeitem")
                    .label(&slot.title)
                    .focusable(true)
                    .focus_selected(selected)
                    .focus_ring(2.0, -1.0, t.accent)
                    .w_full()
                    .min_h(34.0)
                    .px(8.0)
                    .gap(8.0)
                    .center_y()
                    .radius(8.0)
                    .fill(if s.selected == Some(id) {
                        t.raised
                    } else {
                        t.panel.alpha(0.0)
                    })
                    .child(el().size(6.0, 6.0).radius(3.0).fill(state_color))
                    .child(text(glyph).font(type_::LABEL).color(state_color))
                    .child(
                        text(&slot.title)
                            .font(type_::BODY)
                            .wrap_anywhere()
                            .color(t.text)
                            .grow(1.0)
                            .min_w(0.0),
                    )
                    .on_press_tx(move |s: &mut State, tx| keys::open_slot(s, id, tx));
                let mut line = row()
                    .w_full()
                    .center_y()
                    .child(item.grow(1.0).shrink().min_w(0.0));
                if !slot.children.is_empty() {
                    line = line.child(
                        super::button(
                            &format!("expand-{id}"),
                            if s.expanded.contains(&id) {
                                "⌄"
                            } else {
                                "›"
                            },
                            t,
                        )
                        .tab_index(-1)
                        .on_press(move |s: &mut State| {
                            if !s.expanded.remove(&id) {
                                s.expanded.insert(id);
                            }
                        }),
                    );
                }
                list = list.child(line);
                if s.expanded.contains(&id) {
                    for child in &slot.children {
                        let key = Entry::Child(slot, child).key();
                        let active = s.tree_cursor.as_ref() == Some(&key);
                        let feed = child_key(slot, child);
                        let label = match child.kind {
                            ChildKind::Subagent => format!("↳ {}", child.label),
                            ChildKind::Nested => {
                                format!("⇣ nested {}", child.id.chars().take(8).collect::<String>())
                            }
                        };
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
                                .focus_selected(active)
                                .focus_ring(2.0, -1.0, t.accent)
                                .child(
                                    text(label)
                                        .font(type_::LABEL)
                                        .wrap_anywhere()
                                        .color(if child.running { t.accent } else { t.muted }),
                                )
                                .on_press_tx(move |s: &mut State, tx| {
                                    s.tree_cursor = Some(capture.clone());
                                    s.open_feed(id, feed.clone(), tx);
                                    tx.focus(keys::FEED, true);
                                }),
                        );
                    }
                }
            }
        }
    }
    if s.tree.is_empty() {
        list = list
            .child(text("Нет видимых сессий").font(type_::BODY).color(t.muted))
            .focusable(true);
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
    panel(t)
        .key("sessions")
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .padding(12.0)
        .gap(6.0)
        .child(text("Сессии").font(type_::TITLE).color(t.text))
        .child(scroll)
}
