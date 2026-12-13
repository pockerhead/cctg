use super::{Tokens, button};
use crate::{keys, state::State};
use cctg_client_core::{
    OpKind, OpState,
    proto::ActionOutcome,
    protocol_fleet::{Behavior, Body, ChildKind, InteractionState, InteractionView, Question, Via},
};
use rune::{El, ScrollSpec, Tx, col, row, text, text_input, tok::type_};
use rune_kit::ScrollBar;
use std::rc::Rc;

// Leave room for the conversation when a narrow window is also short.
pub(super) fn spacious_questions(s: &State, narrow: bool) -> bool {
    narrow && s.height >= 600.0
}

pub(super) fn footer(s: &State, t: &Tokens, narrow: bool) -> El {
    let cards: Vec<_> = super::fleet::dock_requests(s).collect();
    let settled: Vec<_> = super::fleet::settled_requests(s).collect();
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
    let has_cards = !cards.is_empty() || !settled.is_empty();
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
        for request in settled {
            list = list.child(settled_line(t, request));
        }
        surface = surface.child(
            col()
                .key("dock-scroll")
                .w_full()
                .shrink()
                .min_h(0.0)
                .max_h((s.height * 0.32).clamp(28.0, 270.0))
                .pr(super::scroll_inset(s))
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
    // The dock follows the centred reading column in a wide window
    // (TASK-112, D3): same cap, same centre; wrapped in every layout so
    // the paths stay stable across a resize (below the cap the centring
    // changes nothing).
    row().key("dock-centre").w_full().center().child(
        footer
            .child(surface.child(composer(s, t)))
            .max_w(850.0 + 40.0),
    )
}

/// The one line under an action that says where it went (TASK-107).
pub(crate) fn feedback(state: &OpState) -> String {
    match state {
        OpState::Sending => "Отправляется…".to_owned(),
        OpState::Unknown => "Исход неизвестен — проверьте тему".to_owned(),
        OpState::Acked(ActionOutcome::Accepted) => "Отправлено агенту…".to_owned(),
        OpState::Acked(ActionOutcome::Typed { .. }) => "Команда передана в терминал…".to_owned(),
        OpState::Acked(ActionOutcome::Refused { notice, .. }) => notice.clone(),
        OpState::Acked(ActionOutcome::Unknown) => "Исход неизвестен — проверьте тему".to_owned(),
    }
}

/// The prompt composer with the `actions` capability and a live session;
/// the read-only line otherwise (an old hub, an ended session).
fn composer(s: &State, t: &Tokens) -> El {
    let Some(session) = s.composer_session() else {
        let block = col()
            .key("read-only-composer")
            .w_full()
            .px(12.0)
            .py(14.0)
            .child(
                text("Ответить можно в Telegram")
                    .font(type_::LABEL)
                    .color(t.muted),
            );
        return match ended_root(s) {
            Some(root) => delivery_error(s, t, block, root, true),
            None => block,
        };
    };
    // Multiline (TASK-112): plain Enter submits (the input's `on_submit`),
    // Shift+Enter inserts a newline (rune's non-single-line field).
    let input = text_input(&s.composer, type_::BODY)
        .max_h(140.0)
        .key(keys::COMPOSER)
        .label("Сообщение в сессию")
        .placeholder(
            "Сообщение в сессию. / для команд, Shift+Enter — новая строка",
            t.muted,
        )
        .grow(1.0)
        .shrink()
        .padding(10.0)
        .radius(8.0)
        .color(t.text)
        .fill(t.raised)
        .focus_ring(2.0, 1.0, t.accent)
        .on_edit(|s: &mut State| &mut s.composer)
        .on_input_key(keys::composer)
        .on_input_paste(State::composer_paste)
        .on_submit(State::send_prompt);
    let mut row_el = row().w_full().gap(8.0).center_y().child(input);
    // The attach button is native only (TASK-112, accepted PWA divergence
    // D3): the web build mounts nothing. A staged image (TASK-113) closes
    // the picker: the two attachments never race.
    #[cfg(not(target_arch = "wasm32"))]
    if s.client.files_capable() {
        let session = session.clone();
        row_el = row_el.child(press(
            "composer-attach",
            "📎",
            t,
            !s.client.uploading() && s.staged.is_none(),
            move |_: &mut State, tx| {
                let options = rune::FileDialogOptions {
                    title: "Файл в сессию".into(),
                    ..Default::default()
                };
                let session = session.clone();
                tx.open_file(options, move |s: &mut State, result, tx| match result {
                    Ok(Some(path)) => s.attach_file(session.clone(), path, tx),
                    Ok(None) => {}
                    Err(error) => {
                        s.attach_notice = Some(format!("Не удалось открыть выбор файла: {error}"));
                        s.wake(tx);
                    }
                });
            },
        ));
    }
    row_el = row_el.child(press(
        "composer-send",
        "Отправить",
        t,
        true,
        State::send_prompt,
    ));
    // The outer block is "composer-block-<root>", not "composer" (TASK-113):
    // the input owns `keys::COMPOSER`, and a shared key made targeted focus
    // and the tests ambiguous. The ROOT in the block's key scopes the
    // field's focus path — rune's identity for a deferred clipboard read —
    // to the session the paste started in: a read that completes after a
    // switch to another root finds its captured paste target gone and rune
    // drops the paste instead of attaching it to the wrong session.
    let mut block = col()
        .key(format!("composer-block-{session}"))
        .w_full()
        .gap(6.0);
    // The staged image (TASK-113): the filename is the preview, the remove
    // action drops only the stage and hands focus back to the field.
    if let Some(staged) = &s.staged {
        block = block.child(
            row()
                .key("composer-staged")
                .w_full()
                .gap(8.0)
                .center_y()
                .child(
                    text(format!("📎 {}", staged.name))
                        .font(type_::LABEL)
                        .color(t.text)
                        .wrap_anywhere()
                        .grow(1.0)
                        .shrink(),
                )
                .child(press(
                    "composer-staged-remove",
                    "Убрать",
                    t,
                    true,
                    |s, tx| {
                        s.staged = None;
                        tx.focus(keys::COMPOSER, true);
                    },
                )),
        );
    }
    block = delivery_error(s, t, block, &session, false);
    block = block.child(row_el);
    if let Some(notice) = &s.attach_notice {
        block = block.child(
            text(notice)
                .font(type_::LABEL)
                .color(t.warning)
                .wrap_anywhere()
                .max_lines(2),
        );
    }
    if let Some(op) = s.latest_op(|kind| match kind {
        OpKind::Submit { session: of, .. } | OpKind::File { session: of, .. } => of == &session,
        _ => false,
    }) && !matches!(
        (&op.kind, &op.state),
        (
            OpKind::Submit { .. },
            OpState::Acked(ActionOutcome::Refused { .. })
        )
    ) {
        block = block.child(
            text(feedback(&op.state))
                .font(type_::LABEL)
                .color(t.muted)
                .wrap_anywhere(),
        );
    }
    block
}

fn ended_root(s: &State) -> Option<&str> {
    let root = super::fleet::root(s.client.fleet(), s.slot(s.selected?)?)?;
    root.ended.then_some(root.id.as_str())
}

fn delivery_error(s: &State, t: &Tokens, mut block: El, session: &str, ended: bool) -> El {
    let mut failures = s
        .client
        .echoes(session)
        .into_iter()
        .rev()
        .filter(|e| matches!(e.state, cctg_client_core::EchoState::Failed(_)));
    if let Some(echo) = failures.next()
        && let cctg_client_core::EchoState::Failed(notice) = echo.state
    {
        let count = 1 + failures.count();
        let edit_session = session.to_owned();
        let edit_token = echo.echo.clone();
        let dismiss_session = session.to_owned();
        let free = ended || (s.composer.text.is_empty() && s.staged.is_none());
        let hint = if free {
            ""
        } else {
            "Сначала освободите поле. "
        };
        let line = format!("Не отправлено ({count}). {hint}{notice}");
        let recovery_key = (edit_session.clone(), edit_token.clone());
        block = block.child(
            row()
                .key("delivery-error")
                .label(&line)
                .w_full()
                .gap(4.)
                .center_y()
                .child(
                    text(line)
                        .font(type_::LABEL)
                        .color(t.warning)
                        .wrap_anywhere()
                        .max_lines(3)
                        .grow(1.)
                        .shrink()
                        .min_w(0.),
                )
                .child(press(
                    "edit-failure",
                    "Изменить",
                    t,
                    free,
                    move |s, tx| {
                        if ended {
                            if ended_root(s) == Some(&edit_session) {
                                s.recovery
                                    .entry((edit_session.clone(), edit_token.clone()))
                                    .or_insert_with(|| {
                                        rune::edit::TextEdit::new(echo.text.clone())
                                    });
                                tx.focus("recovery-editor", true);
                            }
                        } else if s.composer_session().as_ref() == Some(&edit_session)
                            && s.composer.text.is_empty()
                            && s.staged.is_none()
                            && let Some(failed) =
                                s.client.take_failed_echo(&edit_session, &edit_token)
                        {
                            s.composer = rune::edit::TextEdit::new(failed.text);
                            tx.focus(keys::COMPOSER, true);
                        }
                    },
                ))
                .child(
                    press("dismiss-failure", "×", t, true, move |s, tx| {
                        if ended_root(s) == Some(&dismiss_session)
                            || s.composer_session().as_ref() == Some(&dismiss_session)
                        {
                            s.client.take_failed_echo(&dismiss_session, &echo.echo);
                            s.recovery
                                .remove(&(dismiss_session.clone(), echo.echo.clone()));
                            if !ended {
                                tx.focus(keys::COMPOSER, true);
                            }
                        }
                    })
                    .label("Скрыть ошибку доставки"),
                ),
        );
        if ended && let Some(draft) = s.recovery.get(&recovery_key) {
            block = block.child(
                text_input(draft, type_::BODY)
                    .key("recovery-editor")
                    .label("Отклонённое сообщение — только для правки и копирования")
                    .w_full()
                    .max_h(140.)
                    .padding(10.)
                    .color(t.text)
                    .fill(t.raised)
                    .on_edit(move |s: &mut State| {
                        s.recovery
                            .entry(recovery_key.clone())
                            .or_insert_with(|| rune::edit::TextEdit::new(""))
                    }),
            );
        }
    }
    block
}

/// A press handler shared by the pointer and the keyboard paths.
type Handler = Rc<dyn Fn(&mut State, &mut Tx)>;

/// A button that also answers enter/space while focused; a disabled one
/// only shows.
pub(crate) fn press(
    key: &str,
    label: &str,
    t: &Tokens,
    enabled: bool,
    handler: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    let button = button(key, label, t);
    if !enabled {
        return button.opacity(0.5);
    }
    let handler: Handler = Rc::new(handler);
    let on_key = handler.clone();
    button
        .on_press_tx(move |s, tx| handler(s, tx))
        .on_key(move |s: &mut State, ev, tx| {
            if !keys::activate(ev, tx) {
                return false;
            }
            on_key(s, tx);
            true
        })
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
            if s.actions_capable() {
                card = card.child(decide_buttons(s, t, request));
            }
        }
        Body::Question {
            questions, step, ..
        } => {
            if s.actions_capable() {
                card = card.child(question_form(s, t, request, questions, spacious));
            } else if let Some(q) = questions.get(*step) {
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

/// «Разрешить» / «Запретить» while the prompt is open; disabled from the
/// local send until the op resolves `Refused` (TASK-107).
fn decide_buttons(s: &State, t: &Tokens, request: &InteractionView) -> El {
    let op = s.latest_op(|kind| matches!(kind, OpKind::Decide { key } if key == &request.key));
    let enabled = op
        .as_ref()
        .is_none_or(|op| matches!(&op.state, OpState::Acked(ActionOutcome::Refused { .. })));
    let mut buttons = row().w_full().gap(8.0).pt(2.0);
    for (id, label, behavior) in [
        ("allow", "Разрешить", Behavior::Allow),
        ("deny", "Запретить", Behavior::Deny),
    ] {
        let key = request.key.clone();
        buttons = buttons.child(press(
            &format!("{}-{id}", keys::dock_key(request)),
            label,
            t,
            enabled,
            move |s, tx| s.decide(key.clone(), behavior, tx),
        ));
    }
    let mut block = col().w_full().gap(4.0).child(buttons);
    if let Some(op) = op {
        block = block.child(
            text(feedback(&op.state))
                .font(type_::LABEL)
                .color(t.muted)
                .wrap_anywhere(),
        );
    }
    block
}

/// The answer form of an open question: every question with its options,
/// an own-text field, «Ответить» and «В терминале» (TASK-107). The local
/// draft lives in `State::questions`; the authoritative state stays the
/// fleet event.
fn question_form(
    s: &State,
    t: &Tokens,
    request: &InteractionView,
    questions: &[Question],
    spacious: bool,
) -> El {
    let count = questions.len();
    let op = s.latest_op(|kind| matches!(kind, OpKind::Answer { key } if key == &request.key));
    let enabled = op
        .as_ref()
        .is_none_or(|op| matches!(&op.state, OpState::Acked(ActionOutcome::Refused { .. })));
    let draft = s.questions.get(&request.key.0);
    let mut form = col().w_full().gap(if spacious { 8.0 } else { 6.0 });
    for (qi, question) in questions.iter().enumerate() {
        let mut block = col().w_full().gap(4.0).child(
            text(&question.question)
                .font(type_::BODY)
                .color(t.text)
                .wrap_anywhere()
                .w_full(),
        );
        for (oi, option) in question.options.iter().enumerate() {
            let selected = draft
                .and_then(|draft| draft.answers.get(qi))
                .is_some_and(|answer| answer.picked.contains(&oi));
            let key = request.key.clone();
            let multi = question.multi_select;
            block = block.child(choice(
                t,
                format!("{}-q{qi}-o{oi}", keys::dock_key(request)),
                option,
                selected,
                multi,
                enabled,
                move |s, tx| {
                    let answer = &mut s.question_draft(&key, count).answers[qi];
                    if multi {
                        if let Some(at) = answer.picked.iter().position(|picked| *picked == oi) {
                            answer.picked.remove(at);
                        } else {
                            answer.picked.push(oi);
                        }
                    } else {
                        answer.picked = vec![oi];
                        answer.other.clear();
                    }
                    tx.wake_after(std::time::Duration::ZERO);
                },
            ));
        }
        if let Some(answer) = draft.and_then(|draft| draft.answers.get(qi)) {
            let key = request.key.clone();
            let multi = question.multi_select;
            block = block.child(
                text_input(&answer.other, type_::BODY)
                    .single_line()
                    .key(format!("{}-q{qi}-other", keys::dock_key(request)))
                    .label("Другое")
                    .placeholder("Другое", t.muted)
                    .w_full()
                    .padding(8.0)
                    .radius(6.0)
                    .color(t.text)
                    .fill(t.bg.alpha(0.72))
                    .focus_ring(2.0, 1.0, t.accent)
                    .on_edit(move |s: &mut State| {
                        let answer = &mut s.question_draft(&key, count).answers[qi];
                        if !multi {
                            answer.picked.clear();
                        }
                        &mut answer.other
                    })
                    .on_input_key(keys::composer),
            );
        }
        form = form.child(block);
    }
    let valid = draft.is_some_and(|draft| draft.valid(questions));
    let key = request.key.clone();
    let mut buttons = row().w_full().gap(8.0).pt(2.0).child(press(
        &format!("{}-answer", keys::dock_key(request)),
        "Ответить",
        t,
        enabled && valid,
        move |s, tx| s.answer_questions(key.clone(), tx),
    ));
    let key = request.key.clone();
    buttons = buttons.child(press(
        &format!("{}-terminal", keys::dock_key(request)),
        "В терминале",
        t,
        enabled,
        move |s, tx| s.answer_terminal(key.clone(), tx),
    ));
    form = form.child(buttons);
    if let Some(op) = op {
        form = form.child(
            text(feedback(&op.state))
                .font(type_::LABEL)
                .color(t.muted)
                .wrap_anywhere(),
        );
    }
    form
}

/// A selectable option row: a radio for single-select, a checkbox for
/// multi-select.
fn choice(
    t: &Tokens,
    key: String,
    option: &cctg_client_core::protocol_fleet::QuestionOption,
    selected: bool,
    multi: bool,
    enabled: bool,
    handler: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    let mut row_el = row()
        .key(key)
        .role(if multi { "checkbox" } else { "radio" })
        .checked(selected)
        .w_full()
        .padding(8.0)
        .gap(8.0)
        .radius(6.0)
        .fill(if selected {
            t.accent.alpha(0.12)
        } else {
            t.raised
        })
        .child(
            text(if selected { "✓" } else { "○" })
                .font(type_::BODY)
                .color(if selected { t.accent } else { t.muted }),
        )
        .child(
            col()
                .grow(1.0)
                .shrink()
                .gap(2.0)
                .child(
                    text(&option.label)
                        .font(type_::BODY)
                        .color(t.text)
                        .wrap_anywhere(),
                )
                .child(
                    text(&option.description)
                        .font(type_::LABEL)
                        .color(t.muted)
                        .wrap_anywhere(),
                ),
        );
    if enabled {
        let handler: Handler = Rc::new(handler);
        let on_key = handler.clone();
        row_el = row_el
            .focusable(true)
            .focus_ring(2.0, -1.0, t.accent)
            .on_press_tx(move |s, tx| handler(s, tx))
            .on_key(move |s: &mut State, ev, tx| {
                if !keys::activate(ev, tx) {
                    return false;
                }
                on_key(s, tx);
                true
            });
    }
    row_el
}

/// The compact line of a permission somebody already answered: who and
/// from where (TASK-107).
fn settled_line(t: &Tokens, request: &InteractionView) -> El {
    let Body::Permission { tool, .. } = &request.body else {
        return col().key(keys::dock_key(request));
    };
    let (behavior, by, via) = match &request.state {
        InteractionState::Selected { behavior, by, via } => {
            (Some(*behavior), by.as_ref(), Some(via))
        }
        InteractionState::Decided { behavior, by, via } => (*behavior, by.as_ref(), Some(via)),
        _ => (None, None, None),
    };
    let (mark, color) = match behavior {
        Some(Behavior::Allow) => ("✓ Разрешено", t.live),
        Some(Behavior::Deny) => ("✕ Запрещено", t.warning),
        None => ("Отвечено", t.muted),
    };
    let mut line = format!(": {tool}");
    if let Some(by) = by {
        line.push_str(&format!(" · {by}"));
    }
    if matches!(via, Some(Via::Frontend { .. })) {
        line.push_str(" · из клиента");
    }
    row()
        .key(keys::dock_key(request))
        .role("listitem")
        .w_full()
        .padding(8.0)
        .gap(4.0)
        .child(text(mark).font(type_::LABEL).color(color))
        .child(text(line).font(type_::LABEL).color(t.muted).wrap_anywhere())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cctg_client_core::proto::RefusalKind;
    use cctg_client_core::protocol_fleet::{Answer, QuestionOption};

    #[test]
    fn the_feedback_line_maps_every_outcome() {
        assert_eq!(feedback(&OpState::Sending), "Отправляется…");
        assert_eq!(
            feedback(&OpState::Unknown),
            "Исход неизвестен — проверьте тему"
        );
        assert_eq!(
            feedback(&OpState::Acked(ActionOutcome::Accepted)),
            "Отправлено агенту…"
        );
        assert_eq!(
            feedback(&OpState::Acked(ActionOutcome::Typed { panel: None })),
            "Команда передана в терминал…"
        );
        assert_eq!(
            feedback(&OpState::Acked(ActionOutcome::Refused {
                kind: RefusalKind::Decided,
                notice: "Уже ответили".into(),
            })),
            "Уже ответили"
        );
        assert_eq!(
            feedback(&OpState::Acked(ActionOutcome::Unknown)),
            "Исход неизвестен — проверьте тему"
        );
    }

    #[test]
    fn a_draft_follows_the_hubs_answer_rules() {
        let question = |multi_select| Question {
            question: "q".into(),
            header: String::new(),
            multi_select,
            options: vec![
                QuestionOption {
                    label: "a".into(),
                    description: String::new(),
                },
                QuestionOption {
                    label: "b".into(),
                    description: String::new(),
                },
            ],
        };
        let draft = |picked: Vec<usize>, text: &str| crate::state::DraftAnswer {
            picked,
            other: rune::edit::TextEdit::new(text),
        };
        // Single-select: one option XOR own text.
        assert!(draft(vec![0], "").valid(&question(false)));
        assert!(draft(vec![], "own").valid(&question(false)));
        assert!(!draft(vec![], "").valid(&question(false)));
        assert!(!draft(vec![0], "own").valid(&question(false)));
        // Multi-select: options and/or text, at least one.
        assert!(draft(vec![0, 1], "").valid(&question(true)));
        assert!(draft(vec![], "own").valid(&question(true)));
        assert!(!draft(vec![], "").valid(&question(true)));
        // The answer carries the picked options and the trimmed text.
        let answer = draft(vec![1], " own ").to_answer();
        assert_eq!(
            answer,
            Answer {
                options: vec![1],
                text: Some("own".into()),
            }
        );
    }
}
