use super::Tokens;
use crate::{keys, state::State};
use cctg_client_core::protocol_fleet::{Body, ChildKind, InteractionView};
use rune::{El, ScrollSpec, col, text, tok::type_};
use rune_kit::ScrollBar;

pub(super) fn footer(s: &State, t: &Tokens, narrow: bool) -> El {
    let mut footer = col()
        .key("read-only-footer")
        .w_full()
        .px(if narrow { 10.0 } else { 20.0 })
        .pb(12.0);
    let cards: Vec<_> = super::fleet::dock_requests(s).collect();
    if !cards.is_empty() {
        let mut list = col()
            .key(keys::DOCK)
            .role("list")
            .w_full()
            .gap(4.0)
            .focus_group()
            .on_key(keys::dock);
        for request in cards {
            list = list.child(card(s, t, request));
        }
        footer = footer.child(
            col()
                .key("dock-scroll")
                .w_full()
                .shrink()
                .min_h(0.0)
                .max_h((s.height * 0.32).clamp(28.0, 270.0))
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .child(list)
                .scroll_bar(&s.kit),
        );
    }
    footer.child(
        col()
            .key("read-only-composer")
            .w_full()
            .padding(12.0)
            .radius(10.0)
            .fill(t.raised)
            .border(1.0, t.line)
            .child(
                text("Ответить можно в Telegram")
                    .font(type_::LABEL)
                    .color(t.muted),
            ),
    )
}

fn card(s: &State, t: &Tokens, request: &InteractionView) -> El {
    let (kind, accent) = match &request.body {
        Body::Permission { .. } => ("Запрос разрешения", t.warning),
        Body::Question { .. } => ("Вопрос", t.accent),
    };
    let label = |value: &str| {
        text(value)
            .font(type_::BODY)
            .color(t.text)
            .wrap_anywhere()
            .w_full()
    };
    let mut card = col()
        .key(keys::dock_key(request))
        .role("listitem")
        .focusable(true)
        .focus_ring(2.0, -1.0, t.accent)
        .w_full()
        .padding(10.0)
        .gap(5.0)
        .radius(10.0)
        .fill(accent.alpha(0.08))
        .border(1.0, accent.alpha(0.40))
        .child(text(kind).font(type_::LABEL).color(accent));
    if s.open
        .as_ref()
        .is_some_and(|key| key.session != request.session)
        && let Some(source) = s.selected.and_then(|id| s.slot(id)).and_then(|slot| {
            slot.children
                .iter()
                .find(|child| child.kind == ChildKind::Nested && child.id == request.session)
        })
    {
        card = card.child(
            text(&source.label)
                .font(type_::LABEL)
                .color(t.muted)
                .wrap_anywhere(),
        );
    }
    match &request.body {
        Body::Permission {
            tool,
            description,
            input_preview,
            ..
        } => {
            card = card.child(label(tool));
            if !description.is_empty() {
                card = card.child(label(description));
            }
            if !input_preview.is_empty() {
                card = card.child(
                    text(input_preview)
                        .font(type_::MONO_CAPTION.mono())
                        .color(t.text)
                        .wrap_anywhere()
                        .w_full()
                        .padding(8.0)
                        .radius(6.0)
                        .fill(t.bg.alpha(0.72)),
                );
            }
        }
        Body::Question {
            questions, step, ..
        } => {
            if let Some(q) = questions.get(*step) {
                if !q.header.is_empty() {
                    card = card.child(
                        text(&q.header)
                            .font(type_::LABEL)
                            .color(t.muted)
                            .wrap_anywhere(),
                    );
                }
                card = card.child(label(&q.question));
                for option in &q.options {
                    let mut choice = col()
                        .w_full()
                        .padding(6.0)
                        .gap(2.0)
                        .radius(6.0)
                        .fill(t.raised)
                        .child(label(&option.label));
                    if !option.description.is_empty() {
                        choice = choice.child(
                            text(&option.description)
                                .font(type_::LABEL)
                                .color(t.muted)
                                .wrap_anywhere(),
                        );
                    }
                    card = card.child(choice);
                }
            }
        }
    }
    card
}
