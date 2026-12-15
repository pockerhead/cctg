use super::{Layout, Tokens, button, tokens};
use crate::{keys, state::State};
use cctg_client_core::{
    AttachmentFailureKind, AttachmentOutcome, AttachmentView, ChildBody, FeedKey, Phase, Preview,
    Row, child_body,
    item::{ItemBody, ToolKind},
    proto::{AttachmentKind, CAP_ITEMS, ReadError, TelegramFileState},
};
use rune::{El, GrowthSpec, ScrollSpec, col, el, row, text, tok::type_};
use rune_kit::{Markdown, ScrollBar, diff::DiffView};

const LONG_HEIGHT: f32 = 260.0;
// Reveal a strip of content, not a point that could just touch the viewport edge.
const ANSWER_EDGE: f32 = 40.0;

pub(crate) fn is_long(text: &str) -> bool {
    text.len() > 1800 || text.lines().take(20).count() >= 20
}

fn markdown(s: &State, value: &str) -> El {
    Markdown::new(value)
        .selectable(true)
        .wrap_anywhere(true)
        .build(&s.kit)
}

fn text_block(s: &State, key: String, content: El, long: bool, t: &Tokens) -> El {
    if !long {
        return content;
    }
    col()
        .key(key.clone())
        .w_full()
        .h(LONG_HEIGHT)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .focusable(true)
        .tab_index(-1)
        .focus_ring(2.0, -1.0, t.accent)
        .on_key(move |s: &mut State, ev, tx| keys::message(s, ev, tx, &key))
        .child(content)
        .scroll_bar(&s.kit)
}

fn mono(value: &str, color: rune::color::Color) -> El {
    text(value)
        .font(type_::MONO_CAPTION.mono())
        .selectable(true)
        .wrap_anywhere()
        .w_full()
        .color(color)
}

fn tool_icon(kind: ToolKind) -> &'static str {
    match kind {
        ToolKind::Read => "≡",
        ToolKind::Edit => "±",
        ToolKind::Delete => "−",
        ToolKind::Move => "⇢",
        ToolKind::Search => "⌕",
        ToolKind::Execute => "›_",
        ToolKind::Think => "…",
        ToolKind::Fetch => "↓",
        ToolKind::SwitchMode => "⇄",
        ToolKind::Other => "·",
    }
}

fn child_panel(s: &State, key: &FeedKey, t: &Tokens) -> El {
    let mut block = col()
        .key("child-report")
        .w_full()
        .padding(10.0)
        .gap(6.0)
        .radius(8.0)
        .fill(t.raised);
    if let Some(feed) = s.client.feeds().get(key) {
        if let Some(why) = feed.failed {
            return block.child(text(read_error(why)).font(type_::LABEL).color(t.warning));
        }
        if feed.missing {
            return block.child(
                text("Транскрипт недоступен")
                    .font(type_::LABEL)
                    .color(t.muted),
            );
        }
        let items: Vec<_> = feed.items.values().cloned().collect();
        let (body, finished) = match child_body(&items) {
            ChildBody::Report(report) => (report, true),
            ChildBody::Brief { text, finished } => (text, finished),
        };
        let content = markdown(s, &body);
        block = block.child(text_block(
            s,
            "child-report-scroll".into(),
            content,
            is_long(&body),
            t,
        ));
        let running = s
            .client
            .fleet()
            .sessions
            .get(&key.session)
            .and_then(|p| {
                p.children
                    .iter()
                    .find(|c| Some(&c.id) == key.agent.as_ref())
            })
            .map(|c| c.running);
        if !finished && running == Some(false) {
            block = block.child(text("Итог не получен").font(type_::LABEL).color(t.muted));
        }
        if items.iter().any(|i| matches!(&i.body, ItemBody::ToolCall { name, cut: true, .. } if name == "SubagentHandback")) {
            block = block.child(text("Отчёт длиннее 16 KiB, целиком в Telegram").font(type_::LABEL).color(t.muted));
        }
    } else {
        block = block.child(text("Читаем транскрипт…").font(type_::LABEL).color(t.muted));
    }
    block
}

fn tool_row(row: &Row) -> bool {
    matches!(row, Row::Call { .. } | Row::Result { .. })
}

fn message(s: &State, i: usize) -> El {
    let t = tokens();
    let row = &s.rows[i];
    let key = &s.row_keys[i];
    let mount = s.scroll.mount;
    let measured = key.clone();
    let mut card =
        col()
            .w_full()
            .padding(10.0)
            .gap(5.0)
            .on_layout_tx(move |s: &mut State, rect, tx| {
                if s.scroll.mount == mount {
                    s.scroll.rects.insert(measured.clone(), rect);
                    tx.wake_after(std::time::Duration::ZERO);
                }
                tx.live_only();
            });
    if tool_row(row) {
        card = card.py(4.0).fill(t.panel).child(
            el().absolute(0.0, 0.0)
                .w(1.0)
                .h_full()
                .fill(t.accent.alpha(0.35)),
        );
        if i == 0 || !tool_row(&s.rows[i - 1]) {
            card = card.child(text("Инструменты").font(type_::LABEL).color(t.muted));
        }
    }
    if s.cursor.as_ref() == Some(key) {
        card = card.border(1.0, t.line).radius(8.0).child(
            el().key("cursor")
                .absolute(0.0, 6.0)
                .w(3.0)
                .h(20.0)
                .radius(1.5)
                .fill(t.accent),
        );
    }
    let message_key = format!("body-{key}");
    // Every message and tool call carries its human-readable time
    // (TASK-112); a row without one shows none.
    let at = match row {
        Row::Prompt { at, .. }
        | Row::Service { at, .. }
        | Row::Answer { at, .. }
        | Row::Text { at, .. }
        | Row::Thought { at, .. }
        | Row::Call { at, .. }
        | Row::Result { at, .. } => at.as_deref(),
        Row::InProgress => None,
    };
    let stamp = at
        .and_then(crate::timefmt::human)
        .map(|label| text(label).font(type_::LABEL).color(t.muted));
    // A delivered echo's mark rides its own mirrored prompt row
    // (TASK-112): the status sits at the message it confirms, so two
    // delivered prompts never pool two anonymous «Доставлено» lines at the
    // tail. The token comes from the row's source item, matched exactly.
    let delivered = matches!(row, Row::Prompt { .. })
        && s.open
            .as_ref()
            .filter(|key| key.agent.is_none())
            .is_some_and(|key| delivered_prompt(s, key, i));
    let card = match row {
        Row::Thought { text: value, .. } => card.child(
            col()
                .w_full()
                .gap(3.0)
                .child(text("размышление").font(type_::LABEL).color(t.muted))
                .child(
                    text(value.clone())
                        .font(type_::LABEL)
                        .color(t.muted)
                        .wrap_anywhere()
                        .max_lines(6),
                ),
        ),
        Row::Answer { text: value, .. } | Row::Text { text: value, .. } => {
            if s.separator(i) {
                card = card.child(
                    text("Новые сообщения")
                        .key("new-messages")
                        .w_full()
                        .font(type_::LABEL)
                        .color(t.accent),
                );
            }
            let body = col()
                .w_full()
                .child(
                    el().key(keys::ANSWER_START)
                        .w(0.0)
                        .h_full()
                        .max_h(ANSWER_EDGE)
                        .absolute(0.0, 0.0),
                )
                .child(markdown(s, value))
                .child(
                    el().key(keys::ANSWER_END)
                        .w(0.0)
                        .h_full()
                        .max_h(ANSWER_EDGE)
                        .pin(Some(0.0), None, None, Some(0.0)),
                );
            card.child(s.measure_answer(i, body))
        }
        Row::Prompt { text: value, .. } => card.padding(0.0).py(8.0).items_end().child(
            col()
                .w_frac(0.88)
                .max_w(540.0)
                .padding(10.0)
                .gap(5.0)
                .fill(t.accent.alpha(0.10))
                .border(1.0, t.accent.alpha(0.24))
                .radius(10.0)
                .child(text("Вы").font(type_::LABEL).color(t.accent))
                .child(text_block(
                    s,
                    message_key,
                    markdown(s, value),
                    is_long(value),
                    &t,
                )),
        ),
        Row::Service { text: value, .. } => card.child(text_block(
            s,
            message_key,
            mono(value, t.muted),
            is_long(value),
            &t,
        )),
        Row::InProgress => card.child(text("в работе…").font(type_::LABEL).color(t.muted)),
        Row::Call {
            id,
            line,
            kind,
            input,
            diffs,
            child,
            cut,
            ..
        } => {
            let child_open = s.child.as_ref().filter(|(open, _)| open == id);
            let diff_open = s.diff.as_ref().is_some_and(|(open, _)| open == id);
            let glyph = if child_open.is_some() || diff_open {
                "⌄"
            } else {
                tool_icon(*kind)
            };
            let title = format!("{glyph}  {}", line.trim_start_matches("• "));
            card = if s.preview().is_none() && (child.is_some() || !diffs.is_empty()) {
                let selected = key.clone();
                card.child(button("tool-toggle", title, &t).tab_index(-1).on_press_tx(
                    move |s: &mut State, tx| {
                        if let Some(i) = s.row_keys.iter().position(|k| k == &selected) {
                            s.cursor = Some(selected.clone());
                            s.activate_row(i, tx);
                        }
                    },
                ))
            } else {
                card.child(
                    text(title)
                        .font(type_::MONO_CAPTION.mono())
                        .wrap_anywhere()
                        .color(t.muted),
                )
            };
            if let Some(value) = input {
                card = card.child(text_block(
                    s,
                    message_key,
                    mono(value, t.muted).key("tool-in"),
                    is_long(value),
                    &t,
                ));
            }
            if *cut {
                card = card.child(text("обрезано").font(type_::LABEL).color(t.warning));
            }
            if let Some((_, key)) = child_open {
                card = card.child(child_panel(s, key, &t));
            }
            if diff_open {
                let diff = DiffView::new(
                    |s: &State| &s.diff.as_ref().expect("mounted diff").1,
                    |s: &mut State| &mut s.diff.as_mut().expect("mounted diff").1,
                )
                .key("edit-diff")
                .scroll_bar(true)
                .build(s, &s.kit);
                card = card.child(
                    col()
                        .key("diff-focus")
                        .w_full()
                        .h(240.0)
                        .focusable(true)
                        .tab_index(-1)
                        .focus_ring(2.0, -1.0, t.accent)
                        .on_key(|s: &mut State, ev, tx| {
                            keys::message(s, ev, tx, "edit-diff/scroll-scroll-area/scroll")
                        })
                        .child(diff),
                );
            }
            card
        }
        Row::Result {
            line, failed, cut, ..
        } => {
            card = card.child(text_block(
                s,
                message_key,
                mono(line, if *failed { t.warning } else { t.muted }).key("tool-out"),
                is_long(line),
                &t,
            ));
            if *cut {
                card = card.child(text("обрезано").font(type_::LABEL).color(t.warning));
            }
            card
        }
    };
    // The row's time, right-aligned under its content (TASK-112), with
    // the delivery mark of its echo when the transcript confirmed one.
    if stamp.is_some() || delivered {
        let mut footer = rune::row()
            .w_full()
            .items_center()
            .gap(8.0)
            .child(el().grow(1.0));
        if let Some(stamp) = stamp {
            footer = footer.child(stamp);
        }
        if delivered {
            footer = footer.child(
                text("Доставлено")
                    .font(type_::LABEL)
                    .color(t.muted)
                    .max_lines(1),
            );
        }
        card.child(footer)
    } else {
        card
    }
}

/// Whether row `i` is the mirrored prompt of a delivered echo of `key`'s
/// session (TASK-112): the source item's exact token, never the text.
fn delivered_prompt(s: &State, key: &cctg_client_core::FeedKey, i: usize) -> bool {
    let Some(cctg_client_core::RowId::Item { offset, index }) = s.row_ids.get(i) else {
        return false;
    };
    let Some(feed) = s.client.feeds().window(key) else {
        return false;
    };
    let Some(item) = feed.items.get(&(*offset, *index)) else {
        return false;
    };
    let cctg_client_core::item::ItemBody::UserMessage {
        echo: Some(token), ..
    } = &item.body
    else {
        return false;
    };
    s.client
        .echoes(&key.session)
        .iter()
        .any(|echo| &echo.echo == token && echo.state == cctg_client_core::EchoState::Delivered)
}

fn read_error(why: ReadError) -> &'static str {
    match why {
        ReadError::Unavailable => "Нет живой сессии в этой папке, история недоступна",
        ReadError::Unsupported => "Агент не поддерживает чтение истории",
        ReadError::Busy | ReadError::TooMany => "Чтение истории занято",
        ReadError::NoAnswer => "Агент не ответил вовремя",
        ReadError::Unknown => "Сессия недоступна",
        ReadError::NotLive => "Лента больше не обновляется",
        _ => "Не удалось прочитать историю",
    }
}

/// One echo bubble (TASK-112): the prompt text with its delivery state.
/// A DELIVERED echo has no bubble: its mark rides the mirrored prompt row
/// ([`delivered_prompt`]); until the row is in the feed the bubble shows
/// «Передано агенту…».
fn echo_row(t: &Tokens, echo: &cctg_client_core::Echo) -> El {
    use cctg_client_core::EchoState;
    let key = format!("echo-{}", echo.echo);
    let (line, warn) = match &echo.state {
        EchoState::Pending => ("Отправляется…".to_owned(), false),
        EchoState::Sent | EchoState::Delivered => ("Передано агенту…".to_owned(), false),
        EchoState::Failed(notice) => (notice.clone(), true),
        EchoState::Unknown => ("Нет подтверждения доставки".to_owned(), false),
    };
    col().key(key).w_full().py(4.0).items_end().child(
        col()
            .w_frac(0.88)
            .max_w(540.0)
            .padding(10.0)
            .gap(5.0)
            .fill(t.accent.alpha(0.10))
            .border(1.0, t.accent.alpha(0.24))
            .radius(10.0)
            .child(text("Вы").font(type_::LABEL).color(t.accent))
            .child(
                text(echo.text.clone())
                    .font(type_::BODY)
                    .color(t.text)
                    .wrap_anywhere()
                    .max_lines(6),
            )
            .child(
                text(line)
                    .font(type_::LABEL)
                    .color(if warn { t.warning } else { t.muted })
                    .wrap_anywhere()
                    .max_lines(2),
            ),
    )
}

fn size_label(size: u64) -> String {
    if size < 1024 {
        format!("{size} Б")
    } else if size < 1024 * 1024 {
        format!("{:.1} КБ", size as f64 / 1024.0)
    } else {
        format!("{:.1} МиБ", size as f64 / (1024.0 * 1024.0))
    }
}

fn telegram_label(state: TelegramFileState) -> &'static str {
    match state {
        TelegramFileState::Confirmed => "подтверждено",
        TelegramFileState::Partial => "частично",
        TelegramFileState::Pending => "ожидает",
        TelegramFileState::Unknown | TelegramFileState::Other => "неизвестно",
        TelegramFileState::Rejected => "отклонено",
    }
}

fn failure_label(why: AttachmentFailureKind) -> &'static str {
    match why {
        AttachmentFailureKind::Unavailable => "файл недоступен",
        AttachmentFailureKind::Busy => "сервер занят",
        AttachmentFailureKind::Invalid => "неверный ответ",
        AttachmentFailureKind::HashMismatch => "контрольная сумма не совпала",
        AttachmentFailureKind::Timeout => "истекло время",
        AttachmentFailureKind::Cancelled => "отменено",
        AttachmentFailureKind::CapabilityLost => "нет поддержки",
    }
}

fn attachment_card(s: &State, session: &str, entry: &AttachmentView, t: &Tokens) -> El {
    let mut card = col()
        .key(format!("attachment-{}", entry.id))
        .w_full()
        .padding(10.0)
        .gap(4.0)
        .radius(10.0)
        .fill(t.raised)
        .border(1.0, t.line);
    card = card.child(
        text(entry.name.clone())
            .font(type_::BODY)
            .color(t.text)
            .wrap_anywhere()
            .w_full(),
    );
    let kind = match entry.kind {
        AttachmentKind::Photo => "фото",
        AttachmentKind::Document => "документ",
        AttachmentKind::Other => "файл",
    };
    card = card.child(
        text(format!("{} · {}", kind, size_label(entry.size)))
            .font(type_::LABEL)
            .color(t.muted),
    );
    if let Some(caption) = &entry.caption {
        card = card.child(
            text(caption.clone())
                .font(type_::LABEL)
                .color(t.text)
                .wrap_anywhere()
                .w_full()
                .max_lines(4),
        );
    }
    card = card.child(
        text(format!("Telegram: {}", telegram_label(entry.telegram)))
            .font(type_::LABEL)
            .color(t.muted),
    );
    let progress = s
        .client
        .attachment_progress()
        .filter(|progress| progress.id == entry.id);
    if let Some(progress) = progress {
        card = card.child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .child(
                    text(format!(
                        "Скачивание: {} из {}",
                        size_label(progress.received),
                        size_label(progress.size)
                    ))
                    .font(type_::LABEL)
                    .color(t.muted)
                    .grow(1.0),
                )
                .child(super::dock::press(
                    &format!("attachment-cancel-{}", entry.id),
                    "Отменить",
                    t,
                    true,
                    State::cancel_download,
                )),
        );
    } else {
        match s.client.attachment_result(&entry.id) {
            Some(AttachmentOutcome::Ready { .. }) => {
                let id = entry.id.clone();
                let session = session.to_owned();
                card = card.child(super::dock::press(
                    &format!("attachment-save-{}", entry.id),
                    "Сохранить",
                    t,
                    true,
                    move |s: &mut State, tx| s.save_attachment(session.clone(), id.clone(), tx),
                ));
            }
            Some(AttachmentOutcome::Failed { why, .. }) => {
                let id = entry.id.clone();
                let session = session.to_owned();
                card = card.child(
                    text(format!("Скачать не удалось: {}", failure_label(*why)))
                        .font(type_::LABEL)
                        .color(t.warning),
                );
                card = card.child(super::dock::press(
                    &format!("attachment-download-{}", entry.id),
                    "Скачать ещё раз",
                    t,
                    true,
                    move |s: &mut State, tx| s.download_attachment(session.clone(), id.clone(), tx),
                ));
            }
            _ => {
                let id = entry.id.clone();
                let session = session.to_owned();
                card = card.child(super::dock::press(
                    &format!("attachment-download-{}", entry.id),
                    "Скачать",
                    t,
                    true,
                    move |s: &mut State, tx| s.download_attachment(session.clone(), id.clone(), tx),
                ));
            }
        }
    }
    card
}

fn attachments_tail(s: &State, session: &str, t: &Tokens) -> Option<El> {
    let entries = s.client.attachment_views();
    let missing = s.client.missing_attachments();
    if entries.is_empty() && missing.is_empty() && s.attachment_notice.is_none() {
        return None;
    }
    let mut column = col()
        .key("attachments")
        .w_full()
        .max_w(850.0)
        .pl(if s.layout == Layout::Narrow {
            10.0
        } else {
            20.0
        })
        .pr(if s.layout == Layout::Narrow {
            10.0_f32.max(super::scroll_inset(s))
        } else {
            20.0_f32.max(super::scroll_inset(s))
        })
        .gap(6.0);
    if let Some(notice) = &s.attachment_notice {
        column = column.child(
            text(notice.clone())
                .key("attachment-notice")
                .font(type_::LABEL)
                .color(t.muted)
                .wrap_anywhere(),
        );
    }
    for entry in entries {
        column = column.child(attachment_card(s, session, entry, t));
    }
    for id in missing {
        column = column.child(
            text("Файл недоступен")
                .key(format!("attachment-missing-{id}"))
                .font(type_::LABEL)
                .color(t.muted)
                .wrap_anywhere(),
        );
    }
    Some(column)
}

pub(super) fn conversation(s: &State, t: &Tokens) -> El {
    let mount = s.scroll.mount;
    let scroll = s.scroll.pos.clone();
    let mut viewport = col()
        .key(keys::FEED)
        .w_full()
        .h_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .scroll(ScrollSpec { stick_bottom: true })
        .scroll_anchor()
        .child(el().key("feed-tail-space").grow(1.0).min_h(0.0))
        .focusable(true)
        .focus_ring(2.0, -2.0, t.accent)
        .on_key(keys::feed)
        .on_any_press(|s: &mut State, _, p, tx| {
            if p.x >= 0.
                && p.y >= 0.
                && p.x < p.w
                && p.y < p.h
                && !s.palette.is_open()
                && !s.hubs_open
                && !s.details_open
                && !tx.focus_within(keys::FEED)
            {
                tx.focus(keys::FEED, false);
            } else {
                tx.live_only();
            }
        })
        .on_focus_within_change(|_: &mut State, _, tx| tx.wake_after(std::time::Duration::ZERO))
        .on_scroll_offset(move |p| scroll.set(Some(p)))
        .drawn_rect_into(s.drawn_viewport())
        .on_drawn_layout_tx(|_: &mut State, _, tx| {
            tx.wake_after(std::time::Duration::ZERO);
            tx.live_only();
        })
        .on_layout_tx(move |s: &mut State, rect, tx| {
            if s.scroll.mount == mount {
                s.viewport_measured(rect);
                tx.wake_after(std::time::Duration::ZERO);
            }
            tx.live_only();
        });
    let old_hub = matches!(s.client.phase(), Phase::Attached { caps } if !caps.iter().any(|cap| cap == CAP_ITEMS));
    let feed = s.open.as_ref().and_then(|key| s.client.feeds().window(key));
    let caption = if let Some(Preview::Failed(why)) = s.preview() {
        Some(read_error(*why))
    } else if s.jump_failed() {
        Some("Не удалось показать ответ. Перейдите ещё раз.")
    } else if old_hub {
        Some("Hub без транскриптов, обновите его")
    } else if let Some(feed) = feed {
        if feed.removed {
            Some("Сессия больше не в hub")
        } else if let Some(why) = feed.failed {
            Some(read_error(why))
        } else if feed.missing {
            Some("Транскрипт отсутствует")
        } else if s.rows.is_empty() {
            Some("Пока нет записей")
        } else {
            None
        }
    } else if s.open.is_some() {
        Some("Читаем транскрипт…")
    } else {
        Some("Откройте сессию в дереве")
    };
    if s.preview().is_none() && feed.is_some_and(|f| f.can_load_older()) {
        viewport = viewport.child(
            button("older", "Показать более ранние записи (Home)", t)
                .tab_index(-1)
                .on_press_tx(State::older),
        );
    }
    // The reading column keeps its capped width and is centred in a wide
    // window (TASK-112): the empty canvas splits evenly on both sides. The
    // wrapper is there in every layout (below the cap it changes nothing)
    // so element paths — and with them the scroll anchor — survive a
    // resize across the Wide breakpoint.
    let centre = |column: El| -> El { row().key("reading-centre").w_full().center().child(column) };
    if !s.rows.is_empty() {
        viewport = viewport.child(centre(
            col()
                .key("rows")
                .w_full()
                .max_w(850.0)
                .pl(if s.layout == Layout::Narrow {
                    10.0
                } else {
                    20.0
                })
                // Never under the overlay scrollbar (TASK-112).
                .pr(if s.layout == Layout::Narrow {
                    10.0_f32.max(super::scroll_inset(s))
                } else {
                    20.0_f32.max(super::scroll_inset(s))
                })
                .growth(GrowthSpec::default())
                .virtual_rows(
                    s.rows.len(),
                    80.0,
                    |s: &State, i| s.row_keys[i].as_str().into(),
                    message,
                )
                .on_visible_rows(move |s: &mut State, range| {
                    if s.scroll.mount == mount {
                        s.scroll.visible = range;
                    }
                    false
                }),
        ));
    }
    // The local echoes of the open root session (TASK-112): prompt-styled
    // bubbles at the tail of the same stick-bottom viewport, so a fresh
    // submit is visible at once and a reader of the history keeps their
    // place. A delivered echo leaves the tail: its mark rides the mirrored
    // prompt row ([`delivered_prompt`]), the message is that row.
    if s.preview().is_none()
        && let Some(key) = s.open.as_ref().filter(|key| key.agent.is_none())
    {
        let echoes: Vec<_> = s
            .client
            .echoes(&key.session)
            .into_iter()
            .filter(|echo| {
                !matches!(
                    echo.state,
                    cctg_client_core::EchoState::Delivered | cctg_client_core::EchoState::Failed(_)
                )
            })
            .collect();
        if !echoes.is_empty() {
            let mut column = col()
                .key("echoes")
                .w_full()
                .max_w(850.0)
                .pl(if s.layout == Layout::Narrow {
                    10.0
                } else {
                    20.0
                })
                .pr(if s.layout == Layout::Narrow {
                    10.0_f32.max(super::scroll_inset(s))
                } else {
                    20.0_f32.max(super::scroll_inset(s))
                })
                .gap(4.0);
            for echo in echoes {
                column = column.child(echo_row(t, &echo));
            }
            viewport = viewport.child(centre(column).key("echo-centre"));
        }
    }
    // TASK-128: downloadable agent files of the selected root, outside the
    // virtual rows so they stay visible even when the transcript is empty
    // or unavailable.
    if let Some(session) = s.attachment_root()
        && let Some(block) = attachments_tail(s, &session, t)
    {
        viewport = viewport.child(centre(block).key("attachment-centre"));
    }
    let viewport = viewport.scroll_bar(&s.kit);
    let mut feed_panel = col()
        .key("main")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .min_w(0.0);
    if let Some(topic) = s.open_topic().filter(|t| t.first.is_some() && t.count > 0) {
        feed_panel = feed_panel.child(
            super::shell::action(
                "jump-unread",
                &format!("К первому непрочитанному · {}", topic.count),
                t,
                State::jump_unread,
            )
            .w_full(),
        );
    }
    if s.preview().is_some() || s.jump_failed() {
        feed_panel = feed_panel.child(super::shell::action(
            "return-feed",
            "К текущей ленте",
            t,
            State::return_to_feed,
        ));
    }
    if let Some(caption) = caption {
        feed_panel = feed_panel.child(
            text(caption)
                .key("feed-status")
                .font(type_::LABEL)
                .color(t.muted)
                .wrap_anywhere()
                .px(12.0)
                .py(4.0),
        );
    }
    if feed.is_some_and(|f| f.more_before && !f.removed && f.history_limited()) {
        feed_panel = feed_panel.child(
            text("Достигнут лимит ленты. Показаны последние загруженные записи.")
                .key("history-limit")
                .font(type_::LABEL)
                .color(t.muted)
                .wrap_anywhere()
                .px(12.0)
                .py(4.0),
        );
    }
    feed_panel.child(
        col()
            .key(format!("feed-mount-{mount}"))
            .grow(1.0)
            .min_h(0.0)
            .shrink()
            .w_full()
            .child(viewport),
    )
}
