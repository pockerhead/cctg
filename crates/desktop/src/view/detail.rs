use super::Tokens;
use crate::state::State;
use cctg_client_core::{
    Down, JoinError, LinkFailure, Phase, proto::Bye, protocol_fleet::SlotPhase,
};
use rune::{El, col, text, tok::type_};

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
    let mut header = col()
        .key("header")
        .w_full()
        .padding(12.0)
        .gap(4.0)
        .child(text(title).font(type_::TITLE).wrap_anywhere().color(t.text));
    if let Some(slot) = slot {
        let child = s.open.as_ref().and_then(|key| {
            slot.children
                .iter()
                .find(|c| super::tree::child_key(slot, c).as_ref() == Some(key))
        });
        let session = s
            .open
            .as_ref()
            .and_then(|key| s.client.fleet().sessions.get(&key.session));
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
        } else if slot.waiting || slot.state == SlotPhase::Waiting {
            "Ждёт ответа".into()
        } else if slot.busy {
            "Работает".into()
        } else {
            match slot.state {
                SlotPhase::Alive => "На связи",
                SlotPhase::Dead => "Завершена",
                SlotPhase::NoChannel => "Нет канала",
                SlotPhase::Waiting => "Ждёт ответа",
            }
            .into()
        };
        header = header.child(
            text(status)
                .key("session-status")
                .font(type_::LABEL)
                .wrap_anywhere()
                .color(t.muted),
        );
        if let Some(session) = session {
            let mut labels = Vec::new();
            if session.compacting.is_some() {
                labels.push("Компакция".into());
            }
            if let Some(m) = &session.metrics {
                labels.extend(m.model.iter().cloned());
                labels.extend(m.effort.iter().cloned());
                for (name, percent) in [
                    ("контекст", m.context),
                    ("5ч", m.five_hour),
                    ("7д", m.seven_day),
                ] {
                    if let Some(percent) = percent {
                        labels.push(format!("{name} {percent}%"));
                    }
                }
            }
            if !labels.is_empty() {
                header = header.child(
                    text(labels.join(" · "))
                        .font(type_::LABEL)
                        .wrap_anywhere()
                        .color(t.muted),
                );
            }
            if !session.running.is_empty() {
                let running = session
                    .running
                    .iter()
                    .map(|tool| tool.line.as_str())
                    .collect::<Vec<_>>()
                    .join(" · ");
                header = header.child(
                    text(running)
                        .font(type_::LABEL)
                        .max_lines(2)
                        .wrap_anywhere()
                        .color(t.accent),
                );
            }
        }
    }
    header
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
