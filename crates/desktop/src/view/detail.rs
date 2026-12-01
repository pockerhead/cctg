use super::Tokens;
use crate::{keys, state::State};
use cctg_client_core::{Down, JoinError, LinkFailure, Phase, proto::Bye};
use rune::{El, ScrollSpec, col, row, text, tok::type_};
use rune_kit::ScrollBar;

pub(super) fn title(s: &State, t: &Tokens) -> El {
    let slot = s.selected.and_then(|id| s.slot(id));
    let title = slot.map_or_else(
        || {
            s.open
                .as_ref()
                .map_or("Выберите сессию", |key| key.session.as_str())
        },
        |slot| slot.title.as_str(),
    );
    let mut header = col().key("header").w_full().gap(4.0).child(
        text(title)
            .font(type_::TITLE)
            .max_lines(2)
            .wrap_anywhere()
            .color(t.text),
    );
    if let Some(slot) = slot {
        let child = s.open.as_ref().and_then(|key| {
            slot.children
                .iter()
                .find(|c| super::tree::child_key(slot, c).as_ref() == Some(key))
        });
        let rank = super::fleet::status(s, slot);
        let status = if let Some(child) = child {
            format!(
                "{} · {}",
                child.label,
                if child.running {
                    "активна"
                } else {
                    "завершена"
                }
            )
        } else {
            rank.label().into()
        };
        header = header.child(
            text(status)
                .key("session-status")
                .font(type_::LABEL)
                .wrap_anywhere()
                .max_lines(1)
                .color(t.status(rank)),
        );
    }
    header
}

pub(super) fn activity(s: &State, t: &Tokens, narrow: bool) -> Option<El> {
    let session = s.client.fleet().sessions.get(&s.open.as_ref()?.session)?;
    let status = if super::dock::spacious_questions(s, narrow)
        && super::fleet::dock_requests(s).any(super::dock::is_question)
    {
        s.selected
            .and_then(|id| s.slot(id))
            .map(|slot| super::fleet::status(s, slot).label())
    } else {
        None
    };
    let mut labels = Vec::new();
    // The compaction the hub tracks (TASK-112): the running state while it
    // runs, then the hub's own computed summary — the exact line the topic
    // got. It is never synthesized from a running state that expired.
    if let Some(compacting) = &session.compacting {
        labels.push(
            match compacting.auto {
                Some(true) => "Сжимаю контекст (автоматически)…",
                Some(false) => "Сжимаю контекст (вручную)…",
                None => "Сжимаю контекст…",
            }
            .to_owned(),
        );
    } else if let Some(compacted) = &session.compacted {
        labels.push(compacted.clone());
    }
    if let Some(metrics) = &session.metrics {
        labels.extend(metrics.model.iter().cloned());
        labels.extend(metrics.effort.iter().cloned());
        // The tag of the second window (TASK-112): a Kimi month reads «мес»;
        // an unknown tag shows no second window rather than a wrong label.
        let second = match metrics.seven_day_window {
            Some(cctg_client_core::protocol_fleet::SecondWindow::Month) => Some("мес"),
            Some(cctg_client_core::protocol_fleet::SecondWindow::Other) => None,
            None => Some("7д"),
        };
        for (label, percent) in [
            Some(("Контекст", metrics.context)),
            Some(("5ч", metrics.five_hour)),
            second.map(|label| (label, metrics.seven_day)),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(percent) = percent {
                labels.push(format!("{label} {percent}%"));
            }
        }
        if metrics.limits_stale == Some(true)
            && (metrics.five_hour.is_some() || metrics.seven_day.is_some())
        {
            labels.push("лимиты устарели".into());
        }
    }
    labels.extend(session.running.iter().map(|tool| tool.line.clone()));
    // TASK-112: ⏹ interrupts a running turn; only a hub that announced the
    // `interrupt` capability gets the control (an old hub stays without).
    let interrupt = (session.turn && session.channel && s.client.interrupt_capable()).then(|| {
        let id = session.id.clone();
        let pending = s.client.outbox().into_iter().rev().find(
            |op| matches!(&op.kind, cctg_client_core::OpKind::Interrupt { session } if session == &id),
        );
        let enabled = !session.interrupt_sent
            && !pending
                .as_ref()
                .is_some_and(|op| matches!(op.state, cctg_client_core::OpState::Sending));
        let note = if session.interrupt_sent {
            Some("Прерывание отправлено…".to_owned())
        } else {
            pending.map(|op| super::dock::feedback(&op.state))
        };
        (id, enabled, note)
    });
    (status.is_some() || !labels.is_empty() || interrupt.is_some()).then(|| {
        let mut surface = col()
            .w_full()
            .gap(6.0)
            .padding(if status.is_some() { 11.0 } else { 8.0 })
            .radius(8.0)
            .fill(t.panel)
            .border(1.0, t.line);
        if let Some(status) = status {
            surface = surface.child(text(status).font(type_::BODY).color(t.text));
        }
        if !labels.is_empty() {
            surface = surface.child(
                text(labels.join(" · "))
                    .font(type_::LABEL)
                    .color(t.muted)
                    .wrap_anywhere()
                    .max_lines(2),
            );
        }
        if let Some((id, enabled, note)) = interrupt {
            let mut line = row().w_full().gap(8.0).center_y().child(super::dock::press(
                "interrupt-stop",
                "⏹ Стоп",
                t,
                enabled,
                move |s: &mut State, tx| {
                    s.command(
                        cctg_client_core::Command::Interrupt {
                            session: id.clone(),
                        },
                        tx,
                    );
                },
            ));
            if let Some(note) = note {
                line = line.child(
                    text(note)
                        .font(type_::LABEL)
                        .color(t.muted)
                        .wrap_anywhere()
                        .max_lines(1),
                );
            }
            surface = surface.child(line);
        }
        col()
            .key("session-activity")
            .w_full()
            .px(if narrow { 12.0 } else { 20.0 })
            .pb(if status.is_some() { 12.0 } else { 6.0 })
            .child(surface)
    })
}

pub(super) fn panel(s: &State, t: &Tokens, compact: bool) -> El {
    let field = |name: &str, value: &str| {
        let label = text(name)
            .font(if compact {
                type_::MONO_CAPTION.mono()
            } else {
                type_::LABEL
            })
            .color(t.muted);
        let value = text(value)
            .font(if compact {
                type_::BODY
            } else {
                type_::MONO_CAPTION.mono()
            })
            .color(t.text)
            .wrap_anywhere();
        if compact {
            col().w_full().gap(4.0).child(label).child(value.w_full())
        } else {
            row()
                .w_full()
                .items_start()
                .gap(8.0)
                .child(label.w(66.0))
                .child(value.w(0.0).grow(1.0).min_w(0.0))
        }
    };
    let mut body = col().w_full().gap(if compact { 14.0 } else { 6.0 });
    if let Some(card) = super::fleet::cards(s)
        .into_iter()
        .find(|c| Some(c.slot.slot) == s.selected)
    {
        body = body
            .child(field("Папка", card.folder))
            .child(field("Хост", card.host));
        // D2 (TASK-112): the panel shows only running children and hides
        // the whole section when none run; the full history is the tree's
        // «Завершённые» expander.
        let running: Vec<_> = card.slot.children.iter().filter(|c| c.running).collect();
        if !running.is_empty() {
            body = body.child(
                text("Дочерние сессии")
                    .font(type_::MONO_CAPTION.mono())
                    .color(t.muted),
            );
            for child in running {
                body = body.child(
                    text(&child.label)
                        .font(type_::BODY)
                        .color(t.accent)
                        .wrap_anywhere()
                        .w_full(),
                );
            }
        }
    }
    if let Some(key) = &s.open {
        body = body.child(field("Сессия", &key.session));
        if let Some(agent) = &key.agent {
            body = body.child(field("Агент", agent));
        }
        if let Some(session) = s.client.fleet().sessions.get(&key.session) {
            if let Some(metrics) = &session.metrics {
                if let Some(model) = &metrics.model {
                    body = body.child(field("Модель", model));
                }
                if let Some(effort) = &metrics.effort {
                    body = body.child(field("Effort", effort));
                }
                if let Some(context) = metrics.context {
                    body = body.child(field("Контекст", &format!("{context}%")));
                }
            }
            if session.compacting.is_some() {
                body = body.child(text("Компакция").font(type_::BODY).color(t.accent));
            } else if let Some(compacted) = &session.compacted {
                body = body.child(field("Компакция", compacted));
            }
            for tool in &session.running {
                body = body.child(field("В работе", &tool.line));
            }
        }
    }
    let mut panel = col()
        .key("details-panel")
        .h_full()
        .padding(16.0)
        .gap(if compact { 12.0 } else { 8.0 })
        .fill(if compact {
            super::rgb("#0d1320")
        } else {
            t.panel
        })
        .border(1.0, t.line)
        .child(text("Детали сессии").font(type_::TITLE).color(t.text));
    if compact {
        panel = panel
            .label("Детали сессии")
            .modal_tx(false, keys::close_details)
            .child(super::shell::action(
                "details-close",
                "Закрыть детали",
                t,
                keys::close_details,
            ));
    } else {
        panel = panel.on_key(keys::global);
    }
    panel.child(
        col()
            .key("details-scroll")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .shrink()
            .pr(super::scroll_inset(s))
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .child(body)
            .scroll_bar(&s.kit),
    )
}

pub(super) fn connection(s: &State) -> String {
    let mut label = match s.client.phase() {
        Phase::NoCredentials { .. } => "Не подключено".into(),
        Phase::Redeeming => "Подключаем устройство…".into(),
        Phase::Connecting { attempt: 0 } => "Подключение…".into(),
        Phase::Connecting { .. } => "Переподключение…".into(),
        Phase::Attaching => "Проверка доступа…".into(),
        Phase::Attached { .. } => "На связи".into(),
        Phase::Waiting { why, .. } => format!("Переподключение · {}", failure(*why)),
        Phase::NeedsLink { why } => format!("Нужна новая ссылка · {}", failure(*why)),
    };
    let status = s.client.status();
    if !status.display_name.is_empty() {
        label.push_str(&format!(" · {}", status.display_name));
    }
    if s.client.fleet().awaiting_snapshot {
        label.push_str(" · синхронизация");
    }
    if status.unsaved {
        label.push_str(" · секрет не сохранён");
    }
    if status.last_error.is_some() {
        label.push_str(" · hub сообщил об ошибке");
    }
    label
}

pub(super) fn join_error(why: JoinError) -> String {
    match why {
        JoinError::Refused => "Код истёк или уже использован. Запросите /join client".into(),
        JoinError::OldHub => "Hub слишком старый".into(),
        JoinError::Unavailable => {
            "Hub занят или уже есть 8 клиентов. Отзовите лишний в разделе «Устройства»".into()
        }
        JoinError::NotFrontend => "Hub выдал не клиентский секрет. Обновите hub".into(),
        JoinError::Status(code) => format!("Hub отклонил запрос ({code})"),
        JoinError::Io => "Нет связи с hub".into(),
        JoinError::Timeout => "Hub не ответил вовремя".into(),
        JoinError::BadAnswer => "Hub вернул непонятный ответ".into(),
    }
}

fn failure(why: LinkFailure) -> &'static str {
    match why {
        LinkFailure::Auth | LinkFailure::Bye(Bye::Revoked | Bye::NotOwner) => "доступ отозван",
        LinkFailure::Version | LinkFailure::Bye(Bye::Version) => {
            "версии клиента и hub несовместимы"
        }
        LinkFailure::Malformed => "непонятный ответ hub",
        LinkFailure::Rejected => "hub отклонил соединение",
        LinkFailure::Bye(Bye::Stopping) => "hub остановлен",
        LinkFailure::Bye(Bye::Busy) => "hub занят",
        LinkFailure::Bye(Bye::TooLarge | Bye::TooLong) | LinkFailure::Transport(Down::TooLong) => {
            "слишком большой кадр"
        }
        LinkFailure::Transport(Down::Timeout) | LinkFailure::Bye(Bye::Silent) => {
            "hub не ответил вовремя"
        }
        LinkFailure::Transport(Down::PinMismatch) => "сертификат не совпадает с pin",
        LinkFailure::Transport(Down::PlainRefused) => "удалённому hub нужен pin",
        LinkFailure::Transport(Down::Refused) => "hub не принимает соединение",
        _ => "связь прервана",
    }
}
