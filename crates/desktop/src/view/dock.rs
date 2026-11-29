use super::Tokens;
use crate::{keys, state::State};
use cctg_client_core::protocol_fleet::{Body, ChildKind, InteractionView};
use rune::{El, ScrollSpec, col, row, text, tok::type_};
use rune_kit::ScrollBar;

// Leave room for the conversation when a narrow window is also short.
pub(super) fn spacious_questions(s: &State, narrow: bool) -> bool {
    narrow && s.height >= 600.0
}

pub(super) fn footer(s: &State, t: &Tokens, narrow: bool) -> El {
    let cards: Vec<_> = super::fleet::dock_requests(s).collect();
    let spacious = spacious_questions(s, narrow);
    let narrow_question = spacious && cards.iter().any(|request| is_question(request));
    let footer = col()
        .key("read-only-footer")
        .w_full()
        .px(if narrow_question {
            12.0
        } else if narrow {
            10.0
        } else {
            20.0
        })
        .pb(if narrow_question { 30.0 } else { 12.0 });
    let accent = cards
        .first()
        .map_or(t.line, |request| request_color(t, request).alpha(0.42));
    let has_cards = !cards.is_empty();
    let mut surface = col()
        .w_full()
        .radius(12.0)
        .fill(t.panel)
        .border(1.0, accent);
    if has_cards {
        let mut list = col()
            .key(keys::DOCK)
            .role("list")
            .w_full()
            .gap(4.0)
            .focus_group()
            .on_key(keys::dock);
        for request in cards {
            list = list.child(card(s, t, request, spacious && is_question(request)));
        }
        surface = surface.child(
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
    if has_cards {
        surface = surface.child(col().w_full().h(1.0).fill(accent));
    }
    footer.child(
        surface.child(
            col()
                .key("read-only-composer")
                .w_full()
                .px(12.0)
                .py(14.0)
                .child(
                    text("Ответить можно в Telegram")
                        .font(type_::LABEL)
                        .color(t.muted),
                ),
        ),
    )
}

fn request_color(t: &Tokens, request: &InteractionView) -> rune::color::Color {
    match &request.body {
        Body::Permission { .. } => t.warning,
        Body::Question { .. } => t.accent,
    }
}

pub(super) fn is_question(request: &InteractionView) -> bool {
    matches!(&request.body, Body::Question { .. })
}

fn card(s: &State, t: &Tokens, request: &InteractionView, spacious: bool) -> El {
    let (kind, context) = match &request.body {
        Body::Permission { tool, .. } => ("Запрос разрешения", tool.as_str()),
        Body::Question {
            questions, step, ..
        } => (
            "Вопрос",
            questions.get(*step).map_or("", |q| q.header.as_str()),
        ),
    };
    let accent = request_color(t, request);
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
        .padding(12.0)
        .gap(if spacious { 8.0 } else { 6.0 })
        .fill(accent.alpha(0.055))
        .child(
            row()
                .w_full()
                .wrap()
                .gap(6.0)
                .child(text(kind).font(type_::TITLE).color(accent).grow(1.0))
                .child(
                    text(context)
                        .font(type_::LABEL)
                        .color(t.muted)
                        .wrap_anywhere(),
                ),
        );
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
            description,
            input_preview,
            ..
        } => {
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
                card = card.child(label(&q.question));
                for option in &q.options {
                    let mut choice = col()
                        .w_full()
                        .padding(if spacious { 10.0 } else { 6.0 })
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
