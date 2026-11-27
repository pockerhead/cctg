//! The conversation: one virtualized scroll of messages. Rows have no hover handlers (hover
//! would commit on every scrolled frame); only mounted rows are built.

use rune::tok::type_;
use rune::{El, GrowthSpec, ScrollSpec, col, memo, text};
use rune_kit::Markdown;

use super::Tokens;
use super::detail::tools;
use crate::fixture::{Msg, Role};
use crate::state::{Detail, State};

/// Row background (the hot-reload check edits this colour).
const ROW_FILL: &str = "#96beff";

fn message(m: &Msg, detail: Detail, kit: &rune_kit::Kit, t: &Tokens) -> El {
    let (who, color) = match m.role {
        Role::User => ("you", t.accent),
        Role::Assistant => ("claude", t.muted),
    };
    let fill = super::rgb(ROW_FILL).alpha(if m.role == Role::User { 0.07 } else { 0.0 });
    let mut row = col()
        .w_full()
        .px(16.0)
        .py(8.0)
        .gap(4.0)
        .fill(fill)
        .child(text(who).font(type_::LABEL).color(color))
        .child(
            Markdown::new(m.text.clone())
                .selectable(true)
                .wrap_anywhere(true)
                .build(kit),
        );
    for call in &m.tools {
        row = row.child(tools(call, detail, t));
    }
    row
}

pub(super) fn conversation(s: &State) -> El {
    let scroll_y = s.scroll_y.clone();
    let rows = col()
        .key("rows")
        .w_full()
        .growth(GrowthSpec::default())
        .virtual_rows(
            s.msgs.len(),
            120.0,
            |s: &State, i| format!("msg-{}", s.msgs[i].id).into(),
            |s: &State, i| {
                let m = &s.msgs[i];
                let t = super::tokens();
                memo(format!("m{}", m.id), (s.detail, m.text.len()), || {
                    message(m, s.detail, &s.kit, &t)
                })
            },
        );
    col()
        .key("conversation")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .scroll(ScrollSpec { stick_bottom: true })
        .scroll_anchor()
        .on_scroll_offset(move |p| {
            scroll_y.set(p.offset[1]);
        })
        .child(rows)
}
