//! Wide layout: rail, sessions, conversation, inspector. Narrow: conversation and bottom tabs.

use rune::tok::type_;
use rune::{El, Transition, Tx, col, el, row, text};
use rune_kit::{Combobox, ComboboxOption, Placement};

use super::Tokens;
use super::composer::composer;
use super::dock::dock;
use super::list::conversation;
use crate::keys;
use crate::state::{Detail, SESSIONS, State};

/// Matte glass: blurs what is drawn behind it (the stage), as the prototype's
/// `backdrop-filter: blur(22px)`, then its translucent fill and a hairline edge. No ancestor of a
/// panel has opacity below 1, so the backdrop is the whole frame behind it.
fn panel(t: &Tokens) -> El {
    col()
        .backdrop_blur(22.0)
        .fill(t.panel)
        .border(1.0, t.line)
        .radius(14.0)
}

/// A card outside any scroll viewport with a one-shot sheen: every hover entry bumps
/// `State::sheen[i]`, which keys a new strip that slides across once and rests clipped past the
/// right edge. Rows of the conversation never get this (it commits on hover).
fn sheen_card(s: &State, t: &Tokens, i: usize, label: String, color: rune::color::Color) -> El {
    let n = s.sheen[i];
    let mut card = el()
        .key(format!("card-{i}"))
        .w_full()
        .h(34.0)
        .px(10.0)
        .center_y()
        .radius(10.0)
        .clip_rounded(10.0)
        .fill(t.raised)
        .border(1.0, t.line)
        .child(text(label).font(type_::BODY).color(color))
        .on_hover_change(move |s: &mut State, hovered: bool, _: &mut rune::Tx| {
            if hovered {
                s.sheen[i] = s.sheen[i].wrapping_add(1);
            }
        });
    if n > 0 {
        card = card.child(
            el().key(format!("sheen-{i}-{n}"))
                .absolute(260.0, 0.0)
                .size(48.0, 34.0)
                .fill(rune::color::Color {
                    r: 1.0,
                    g: 1.0,
                    b: 1.0,
                    a: 0.10,
                })
                .transition(Transition::asymmetric(
                    Transition::offset(-330.0, 0.0),
                    Transition::none(),
                )),
        );
    }
    card
}

fn rail(t: &Tokens) -> El {
    let mut rail = panel(t)
        .key("rail")
        .w(56.0)
        .h_full()
        .py(12.0)
        .gap(10.0)
        .items_center();
    for (i, glyph) in ["◎", "≡", "⌘", "⚙"].iter().enumerate() {
        rail = rail.child(
            el().key(format!("rail-{i}"))
                .size(36.0, 36.0)
                .radius(10.0)
                .fill(t.raised)
                .center()
                .child(text(*glyph).font(type_::TITLE).color(t.muted)),
        );
    }
    rail
}

/// One Tab stop (a focus group entered at the selected session); `keys::sessions` moves the
/// selection with Up/Down or j/k and opens it with Enter.
fn sessions(s: &State, t: &Tokens) -> El {
    let mut list = col()
        .key(keys::SESSIONS_LIST)
        .role("listbox")
        .w_full()
        .gap(4.0)
        .focus_group()
        .on_key(keys::sessions);
    for (i, name) in SESSIONS.iter().enumerate() {
        let selected = i == s.selected_session;
        list = list.child(
            row()
                .key(keys::session_key(i))
                .role("option")
                .focusable(true)
                .focus_selected(selected)
                .focus_ring(2.0, 1.0, t.accent)
                .w_full()
                .h(34.0)
                .px(10.0)
                .gap(8.0)
                .center_y()
                .radius(8.0)
                .fill(if selected {
                    t.raised
                } else {
                    t.panel.alpha(0.0)
                })
                .child(
                    el().size(8.0, 8.0)
                        .radius(4.0)
                        .fill(if i < 2 { t.live } else { t.muted }),
                )
                .child(
                    text(*name)
                        .font(type_::BODY)
                        .color(if selected { t.text } else { t.muted }),
                )
                .on_press(move |s: &mut State| s.select_session(i)),
        );
    }
    panel(t)
        .key("sessions")
        .w(240.0)
        .h_full()
        .padding(10.0)
        .gap(4.0)
        .child(text("Sessions").font(type_::TITLE).color(t.text).pb(6.0))
        .child(list)
}

/// The Ctrl+K palette: a rune-kit `Combobox` (its search field, fuzzy ranking and `PopupList`)
/// whose trigger is the header's Commands button. Ctrl+K opens it through its state
/// (`keys::global`); typing filters, arrows move, Enter runs, Escape closes.
fn palette(s: &State, t: &Tokens, layer: &mut Vec<El>) -> El {
    let options: Vec<ComboboxOption> = keys::commands()
        .into_iter()
        .map(|(id, label, keys)| ComboboxOption {
            detail: keys,
            ..ComboboxOption::new(id, label)
        })
        .collect();
    let trigger = el()
        .key("palette-trigger")
        .role("button")
        .tab_index(-1)
        .h(28.0)
        .px(10.0)
        .center()
        .radius(8.0)
        .fill(t.raised)
        .child(
            text(format!("{} Commands", rune::Chord::parse("mod+k").map(|c| c.label()).unwrap_or_default()))
                .font(type_::LABEL)
                .color(t.muted),
        );
    Combobox::new("palette", &s.palette, &options, |s: &mut State| &mut s.palette)
        .label("Commands")
        .search_placeholder("Type a command")
        .width(360.0)
        .max_height(320.0)
        .placement(Placement::BottomEnd)
        .trigger(trigger)
        .on_choose(|s: &mut State, id: &str, tx: &mut Tx| keys::choose(s, id, tx))
        .build(&s.kit, layer)
}

fn header(s: &State, t: &Tokens, layer: &mut Vec<El>) -> El {
    let (label, next) = match s.detail {
        Detail::Brief => ("brief", Detail::Full),
        Detail::Full => ("full", Detail::Brief),
    };
    row()
        .key("header")
        .w_full()
        .h(44.0)
        .px(14.0)
        .gap(10.0)
        .center_y()
        .child(
            text(SESSIONS[s.selected_session])
                .font(type_::TITLE)
                .color(t.text)
                .grow(1.0),
        )
        .child(
            text(if s.interrupts > 0 {
                format!("interrupted ×{}", s.interrupts)
            } else {
                String::new()
            })
            .key("status")
            .font(type_::LABEL)
            .color(t.muted),
        )
        .child(palette(s, t, layer))
        .child(
            el().key("detail-toggle")
                .role("button")
                .tab_index(-1)
                .h(28.0)
                .px(10.0)
                .center()
                .radius(8.0)
                .fill(t.raised)
                .child(text(label).font(type_::LABEL).color(t.accent))
                .on_press(move |s: &mut State| s.set_detail(next)),
        )
}

fn main_panel(s: &State, t: &Tokens, layer: &mut Vec<El>) -> El {
    panel(t)
        .key("main")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .h_full()
        .child(header(s, t, layer))
        .child(conversation(s, t))
        .child(dock(s, t))
        .child(composer(s, t))
}

fn inspector(s: &State, t: &Tokens) -> El {
    let tools = s.msgs.iter().map(|m| m.tools.len()).sum::<usize>();
    panel(t)
        .key("inspector")
        .w(260.0)
        .h_full()
        .padding(12.0)
        .gap(8.0)
        .child(text("Session").font(type_::TITLE).color(t.text))
        .child(sheen_card(
            s,
            t,
            0,
            format!("{} messages", s.msgs.len()),
            t.muted,
        ))
        .child(sheen_card(s, t, 1, format!("{tools} tool calls"), t.muted))
        .child(sheen_card(s, t, 2, "slot #1 · live".into(), t.live))
}

pub(super) fn wide(s: &State, t: &Tokens, layer: &mut Vec<El>) -> El {
    row()
        .key("shell")
        .w_full()
        .h_full()
        .padding(12.0)
        .gap(12.0)
        .child(rail(t))
        .child(sessions(s, t))
        .child(main_panel(s, t, layer))
        .child(inspector(s, t))
}

fn tabs(t: &Tokens) -> El {
    let mut tabs = row()
        .key("tabs")
        .w_full()
        .h(52.0)
        .justify_between()
        .center_y()
        .px(24.0);
    for (i, name) in ["Fleet", "Session", "Settings"].iter().enumerate() {
        tabs = tabs.child(
            text(*name)
                .key(format!("tab-{i}"))
                .font(type_::LABEL)
                .color(if i == 1 { t.accent } else { t.muted }),
        );
    }
    tabs
}

pub(super) fn narrow(s: &State, t: &Tokens, layer: &mut Vec<El>) -> El {
    col()
        .key("shell")
        .w_full()
        .h_full()
        .padding(6.0)
        .gap(6.0)
        .child(main_panel(s, t, layer))
        .child(panel(t).w_full().child(tabs(t)))
}
