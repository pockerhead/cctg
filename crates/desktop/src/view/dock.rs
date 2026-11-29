use super::{Tokens, panel};
use crate::{keys, state::State};
use cctg_client_core::protocol_fleet::Body;
use rune::{El, ScrollSpec, col, text, tok::type_};
use rune_kit::ScrollBar;

pub(super) fn dock(s: &State, t: &Tokens) -> El {
    let mut list = col()
        .key(keys::DOCK)
        .role("list")
        .w_full()
        .gap(8.0)
        .focus_group()
        .on_key(keys::dock);
    let mut entries = 0;
    for interaction in super::fleet::dock_requests(s) {
        let mut card = col()
            .key(keys::dock_key(interaction))
            .role("listitem")
            .focusable(true)
            .focus_ring(2.0, -1.0, t.accent)
            .w_full()
            .padding(10.0)
            .gap(5.0)
            .radius(8.0)
            .fill(t.raised);
        let label = |value: String| {
            text(value)
                .font(type_::BODY)
                .color(t.text)
                .wrap_anywhere()
                .w_full()
        };
        if s.open
            .as_ref()
            .is_some_and(|key| key.session != interaction.session)
        {
            let source = s.selected.and_then(|id| s.slot(id)).and_then(|slot| {
                slot.children.iter().find(|c| {
                    c.id == interaction.session
                        && c.kind == cctg_client_core::protocol_fleet::ChildKind::Nested
                })
            });
            if let Some(source) = source {
                card = card.child(
                    text(format!("⇣ {}", source.label))
                        .font(type_::LABEL)
                        .color(t.muted),
                );
            }
        }
        match &interaction.body {
            Body::Permission {
                tool, description, ..
            } => card = card.child(label(format!("{tool} · {description}"))),
            Body::Question {
                questions, step, ..
            } => {
                if let Some(q) = questions.get(*step) {
                    card = card.child(label(q.question.clone()));
                    for option in &q.options {
                        let title = if option.description.is_empty() {
                            option.label.clone()
                        } else {
                            format!("{} — {}", option.label, option.description)
                        };
                        card = card.child(label(title));
                    }
                }
            }
        }
        list = list.child(card);
        entries += 1;
    }
    if entries == 0 {
        list = list.child(
            text("Нет открытых запросов")
                .font(type_::BODY)
                .color(t.muted),
        );
    }
    let scroll = col()
        .key("dock-scroll")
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
        .key("requests")
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .padding(12.0)
        .gap(8.0)
        .child(text("Запросы").font(type_::TITLE).color(t.text))
        .child(
            text("Ответить можно в Telegram")
                .font(type_::LABEL)
                .color(t.muted),
        )
        .child(scroll)
}
