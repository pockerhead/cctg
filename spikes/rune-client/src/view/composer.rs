//! Multi-line composer: Enter sends, Shift+Enter breaks the line. Copy last puts the last
//! message on the clipboard.

use rune::tok::type_;
use rune::{El, Tx, el, row, text, text_input};

use super::Tokens;
use crate::state::State;

pub(super) fn composer(s: &State, t: &Tokens) -> El {
    let field = text_input(&s.draft, type_::BODY)
        .key("composer")
        .focus_ring(2.0, 1.0, t.accent)
        .label("Message")
        .placeholder("Message", t.muted)
        .color(t.text)
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .min_h(40.0)
        .padding(10.0)
        .radius(10.0)
        .fill(t.raised)
        .on_edit(|s: &mut State| &mut s.draft)
        .on_input_key(crate::keys::composer)
        .on_submit(|s: &mut State, tx: &mut Tx| s.send(tx));
    let copy = el()
        .key("copy-last")
        .tab_index(-1)
        .role("button")
        .h(40.0)
        .px(10.0)
        .center()
        .radius(10.0)
        .fill(t.raised)
        .child(text("Copy last").font(type_::LABEL).color(t.muted))
        .on_press_tx(|s: &mut State, tx: &mut Tx| {
            if let Some(m) = s.msgs.last() {
                tx.copy(m.text.clone());
            }
        });
    row()
        .key("composer-row")
        .w_full()
        .padding(10.0)
        .gap(8.0)
        .child(field)
        .child(copy)
}
