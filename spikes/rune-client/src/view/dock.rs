//! The answer dock above the composer: the session's pending permission (Allow / Deny) or
//! question (numbered options). One Tab stop (a focus group, arrows rove its buttons); `a`, `d`
//! and `1`-`9` answer from the keyboard (`keys::dock`).

use rune::tok::type_;
use rune::{El, el, row, text};

use super::Tokens;
use crate::keys;
use crate::state::State;

fn button(s: &State, t: &Tokens, i: usize, hint: &str, label: String, answer: String) -> El {
    el().key(keys::dock_key(i))
        .role("button")
        .focusable(true)
        .focus_selected(i == s.dock.selected)
        .focus_ring(2.0, 1.0, t.accent)
        .h(28.0)
        .px(10.0)
        .center()
        .radius(8.0)
        .fill(t.raised)
        .border(1.0, t.line)
        .child(
            text(format!("{hint}  {label}"))
                .font(type_::LABEL)
                .color(t.text),
        )
        .on_press(move |s: &mut State| s.dock.answer(answer.clone()))
}

pub(super) fn dock(s: &State, t: &Tokens) -> El {
    let r = s.dock.current();
    let mut buttons = row().key("dock-buttons").gap(6.0).center_y().focus_group();
    if r.options.is_empty() {
        buttons = buttons
            .child(button(s, t, 0, "A", "Allow".into(), "allow".into()))
            .child(button(s, t, 1, "D", "Deny".into(), "deny".into()));
    } else {
        for (i, option) in r.options.iter().enumerate() {
            buttons = buttons.child(button(
                s,
                t,
                i,
                &(i + 1).to_string(),
                (*option).to_string(),
                (*option).to_string(),
            ));
        }
    }
    let last = s.dock.answers.last().cloned().unwrap_or_default();
    row()
        .key(keys::DOCK)
        .w_full()
        .px(10.0)
        .py(6.0)
        .gap(10.0)
        .center_y()
        .on_key(keys::dock)
        .child(
            text(format!("{} · {}", r.tool, r.what))
                .key("dock-request")
                .font(type_::MONO_CAPTION.mono())
                .color(t.accent)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
        .child(
            text(last)
                .key("dock-last")
                .font(type_::LABEL)
                .color(t.muted),
        )
        .child(buttons)
}
