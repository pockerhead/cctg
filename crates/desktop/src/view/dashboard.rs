use super::{Layout, Tokens, fleet, tree};
use crate::{keys, state::State};
use cctg_client_core::protocol_fleet::{Body, InteractionView};
use rune::{El, col, row, text, tok::type_};

pub(super) fn grid(cards: Vec<El>, columns: usize) -> El {
    let mut grid = col().w_full().gap(12.0);
    let mut cards = cards.into_iter().peekable();
    while cards.peek().is_some() {
        let mut stripe = row().w_full().gap(12.0);
        for _ in 0..columns {
            stripe = stripe.child(cards.next().unwrap_or_else(col).w(0.0).grow(1.0).min_w(0.0));
        }
        grid = grid.child(stripe);
    }
    grid
}

pub(crate) fn priority(s: &State) -> Vec<&InteractionView> {
    if s.layout == Layout::Narrow {
        return Vec::new();
    }
    fleet::cards(s)
        .into_iter()
        .flat_map(|card| fleet::requests(s, card.slot))
        .collect()
}

pub(super) fn dashboard(s: &State, t: &Tokens, layout: Layout) -> El {
    let columns = match layout {
        Layout::Narrow => 1,
        Layout::Medium => 2,
        Layout::Wide => 3,
    };
    let mut cards = Vec::new();
    for request in priority(s) {
        let Some(slot_view) = s.slot(request.slot) else {
            continue;
        };
        let (label, title, preview, accent) = match &request.body {
            Body::Permission {
                tool,
                description,
                input_preview,
                ..
            } => (
                "Разрешение",
                format!("{tool} · {description}"),
                input_preview.clone(),
                t.warning,
            ),
            Body::Question {
                questions, step, ..
            } => {
                let Some(q) = questions.get(*step) else {
                    continue;
                };
                let options = q
                    .options
                    .iter()
                    .map(|o| o.label.as_str())
                    .collect::<Vec<_>>()
                    .join(" · ");
                ("Вопрос", q.question.clone(), options, t.accent)
            }
        };
        let slot = request.slot;
        let dock = keys::dock_key(request);
        let mut card = col()
            .key(keys::priority_key(request))
            .role("button")
            .label(format!("Открыть запрос: {title}"))
            .focusable(true)
            .focus_ring(2.0, -1.0, t.accent)
            .padding(14.0)
            .gap(6.0)
            .radius(10.0)
            .fill(t.panel)
            .border(1.0, accent.alpha(0.40))
            .child(
                text(format!("{label} · {}", slot_view.title))
                    .font(type_::LABEL)
                    .color(accent)
                    .max_lines(1),
            )
            .child(
                text(title)
                    .font(type_::TITLE)
                    .color(t.text)
                    .wrap_anywhere()
                    .max_lines(3),
            );
        if !preview.is_empty() {
            card = card.child(
                text(preview)
                    .font(type_::MONO_CAPTION.mono())
                    .color(t.muted)
                    .wrap_anywhere()
                    .max_lines(2)
                    .padding(6.0)
                    .fill(t.bg.alpha(0.65))
                    .radius(5.0),
            );
        }
        cards.push(
            card.on_press_tx(move |s: &mut State, tx| keys::open_priority(s, slot, &dock, tx)),
        );
    }
    let priority = (!cards.is_empty()).then(|| {
        col()
            .key("priority")
            .w_full()
            .gap(8.0)
            .focus_group()
            .on_key(keys::priority)
            .child(text("Ждут ответа").font(type_::BODY).color(t.muted))
            .child(grid(cards, columns.min(2)))
    });
    tree::tree(s, t, columns, priority)
}
