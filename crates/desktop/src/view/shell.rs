use super::{Layout, Tokens, button, dashboard, detail, dock, fleet, list, panel, tree};
use crate::{
    keys,
    state::{Region, Route, State},
};
use cctg_client_core::{
    Command, Detail, Phase,
    proto::{DeliveryState, TelegramDestination},
};
use rune::edit::TextEdit;
use rune::{El, ScrollSpec, col, el, row, text, text_input, tok::type_};
use rune_kit::{Combobox, Placement, ScrollBar};

pub(super) fn shell(s: &State, t: &Tokens, layout: Layout, layer: &mut Vec<El>) -> El {
    let narrow = layout == Layout::Narrow;
    let wide = layout == Layout::Wide;
    let mobile = narrow && s.client.unread().supported();
    let base = col().key("shell").w_full().h_full();
    if s.join_screen() || s.confirm_forget {
        return base
            .padding(12.0)
            .gap(8.0)
            .child(text("cctg").font(type_::TITLE).color(t.accent))
            .child(connection(s, t))
            .child(if s.join_screen() {
                join(s, t)
            } else {
                confirm(s, t)
            });
    }
    let mut menu = Some(palette(s, t, narrow, layer));
    let mut columns = row().key("columns").w_full().grow(1.0).shrink().min_h(0.0);
    if !narrow {
        columns = columns.child(rail(s, t, menu.take().expect("commands")));
    }
    if s.route == Route::Fleet {
        let mut content = col().grow(1.0).shrink().min_h(0.0).min_w(0.0);
        let mut bar = row()
            .key("fleet-header")
            .w_full()
            .wrap()
            .gap(8.0)
            .center_y()
            .px(if narrow { 14.0 } else { 20.0 })
            .py(if narrow { 12.0 } else { 14.0 })
            .child(
                text("Fleet")
                    .font(if narrow {
                        rune::TextStyle::new(22.0, 600.0)
                    } else {
                        type_::TITLE
                    })
                    .color(t.text)
                    .grow(1.0),
            );
        if !narrow {
            let hosts = fleet::cards(s)
                .iter()
                .map(|card| card.host)
                .collect::<std::collections::HashSet<_>>()
                .len();
            bar = bar.child(
                text(format!("Хосты с сессиями: {hosts}"))
                    .font(type_::LABEL)
                    .color(t.muted)
                    .px(8.0)
                    .py(3.0)
                    .radius(10.0)
                    .fill(t.raised),
            );
        }
        bar = bar.child(connection(s, t).max_lines(2));
        if narrow {
            if keys::session_available(s) {
                bar = bar.child(session_button(t));
            }
            bar = bar.child(menu.take().expect("commands"));
        }
        if mobile {
            bar = bar.child(tree::mobile_toggle(s, t));
        }
        content = with_delivery(content.child(bar), s, t);
        if mobile && s.hubs_open {
            content = content.child(tree::mobile_domains(s, t));
        }
        content = content.child(dashboard::dashboard(s, t, layout));
        return base.child(columns.child(content));
    }
    if !narrow {
        columns = columns.child(
            col()
                .key("tree-column")
                .w(if wide { 330.0 } else { 248.0 })
                .h_full()
                .child(tree::tree(s, t, 1, None)),
        );
    }
    let mut header = row()
        .key("session-header")
        .w_full()
        .center_y()
        .gap(6.0)
        .px(10.0)
        .py(8.0)
        .fill(t.panel)
        .border(1.0, t.line);
    if narrow {
        header = header.child(action("back-fleet", "Назад", t, keys::back));
    }
    header = header.child(detail::title(s, t).w(0.0).grow(1.0).shrink().min_w(0.0));
    if narrow {
        header = header.child(menu.take().expect("commands"));
    }
    let mut modes = row().center_y().gap(4.0);
    for (mode, id, label) in [
        (Detail::Brief, "detail-brief", "Brief"),
        (Detail::Full, "detail-full", "Full"),
    ] {
        modes = modes.child(
            action(id, label, t, move |s, tx| {
                if s.detail != mode {
                    s.toggle_detail(tx);
                }
            })
            .border(
                1.0,
                if s.detail == mode {
                    t.accent.alpha(0.5)
                } else {
                    t.line
                },
            ),
        );
    }
    if !wide {
        modes = modes.child(action("details-trigger", "Детали", t, keys::open_details));
    }
    if mobile {
        modes = modes.child(tree::mobile_toggle(s, t));
    }
    let heading = if narrow {
        col().w_full().child(header).child(
            modes
                .w_full()
                .wrap()
                .px(10.0)
                .py(4.0)
                .fill(t.panel)
                .child(connection(s, t).grow(1.0).shrink().max_lines(2)),
        )
    } else {
        col()
            .w_full()
            .child(header.child(modes))
            .child(connection(s, t).px(12.0).py(4.0))
    };
    let mut center = col()
        .key("center")
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .min_w(0.0)
        .fill(t.canvas.alpha(0.35))
        .child(heading);
    center = with_delivery(center, s, t);
    if mobile && s.hubs_open {
        center = center.child(tree::mobile_domains(s, t));
    }
    center = center.child(list::conversation(s, t));
    if let Some(activity) = detail::activity(s, t, narrow) {
        center = center.child(activity);
    }
    let center = center.child(dock::footer(s, t, narrow));
    let mut content = row()
        .key("session-content")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .h_full()
        .child(center);
    if wide {
        content = content.child(detail::panel(s, t, false).w(300.0));
    } else if s.details_open {
        content = content.child(
            detail::panel(s, t, true)
                .pin(Some(0.0), Some(0.0), Some(0.0), None)
                .w_full()
                .max_w(300.0),
        );
    }
    base.child(columns.child(content))
}

fn delivery_status(row: &TelegramDestination) -> String {
    match row.state {
        DeliveryState::Telegram => {
            let seconds = row.remaining_ms.div_ceil(1000);
            format!(
                "пауза {}:{:02}:{:02}",
                seconds / 3600,
                seconds / 60 % 60,
                seconds % 60
            )
        }
        DeliveryState::Queued => "в очереди".into(),
        DeliveryState::Local => "локальный лимит".into(),
        DeliveryState::Expired => "пауза истекла, ждём отправки".into(),
        DeliveryState::Recovered => "доставка восстановлена".into(),
        DeliveryState::Verifying => "проверка доступа".into(),
        DeliveryState::Untrusted => "состояние недостоверно".into(),
    }
}

fn with_delivery(content: El, s: &State, t: &Tokens) -> El {
    let rows = s.client.telegram_delivery();
    let Some(urgent) = rows.iter().min_by_key(|row| match row.state {
        DeliveryState::Untrusted => 0,
        DeliveryState::Telegram => 1,
        DeliveryState::Verifying => 2,
        DeliveryState::Local => 3,
        DeliveryState::Expired => 4,
        DeliveryState::Queued => 5,
        DeliveryState::Recovered => 6,
    }) else {
        return content;
    };
    let arrow = if s.delivery_open { "▴" } else { "▾" };
    let title = format!(
        "Telegram · {} · {} {arrow}",
        delivery_status(urgent),
        rows.len()
    );
    let content = content.child(
        action("telegram-delivery", &title, t, |s, tx| {
            tx.instant();
            s.delivery_open = !s.delivery_open;
        })
        .label("Доставка Telegram")
        .w_full(),
    );
    if !s.delivery_open {
        return content;
    }
    let mut list = col()
        .key("telegram-list")
        .w_full()
        .px(10.)
        .py(4.)
        .gap(4.)
        .max_h((s.height * 0.16).clamp(44., 132.))
        .scroll(ScrollSpec::default());
    for row in rows {
        let mut line = format!("{} · {}", row.label, delivery_status(row));
        if row.backlog > 0 {
            line.push_str(&format!(" · в очереди: {}", row.backlog));
        }
        list = list.child(text(line).font(type_::LABEL).color(t.text).wrap_anywhere());
    }
    content.child(list.scroll_bar(&s.kit))
}

fn connection(s: &State, t: &Tokens) -> El {
    let mut connection = detail::connection(s);
    if matches!(s.client.phase(), Phase::Attached { .. }) && !s.client.unread().supported() {
        connection.push_str(" · Непрочитанные не поддерживаются");
    }
    text(connection)
        .key("connection")
        .font(type_::LABEL)
        .color(t.muted)
        .wrap_anywhere()
        .min_w(0.0)
}

fn session_button(t: &Tokens) -> El {
    action("selected-session", "Лента", t, |s, tx| {
        keys::focus(s, Region::Feed, tx)
    })
}

fn rail(s: &State, t: &Tokens, menu: El) -> El {
    let mut rail = col()
        .key("rail")
        .w(68.0)
        .h_full()
        .gap(10.0)
        .items_center()
        .py(14.0)
        .fill(super::rgb("#0a101c").alpha(0.75))
        .border(1.0, t.line)
        .child(text("cctg").font(type_::BODY).color(t.accent))
        .child(
            action("back-fleet", "Fleet", t, keys::back)
                .size(52.0, 44.0)
                .border(
                    1.0,
                    if s.route == Route::Fleet {
                        t.accent.alpha(0.5)
                    } else {
                        t.line
                    },
                ),
        );
    if keys::session_available(s) {
        rail = rail.child(session_button(t).size(52.0, 44.0).border(
            1.0,
            if s.route == Route::Session {
                t.accent.alpha(0.5)
            } else {
                t.line
            },
        ));
    }
    // TASK-116: the hub switcher squares (design `desk-fleet`) sit below the
    // navigation buttons, separated by a divider — the design rail has no
    // Fleet/Лента, so this is an adaptation of its top-aligned stack.
    if let Some(squares) = tree::hub_squares(s, t) {
        return rail
            .child(el().size(36.0, 1.0).fill(t.line))
            .child(
                col()
                    .key("hub-scroll")
                    .w_full()
                    .grow(1.0)
                    .shrink()
                    .min_h(0.0)
                    .items_center()
                    .scroll(ScrollSpec::default())
                    .scroll_margin(6.0)
                    // Leave room for badges and focus rings at the clip edges.
                    .child(squares.py(6.0)),
            )
            .child(menu);
    }
    rail.child(col().grow(1.0)).child(menu)
}

fn palette(s: &State, t: &Tokens, narrow: bool, layer: &mut Vec<El>) -> El {
    let trigger = button("palette-trigger", "···", t).label("Команды");
    Combobox::new(
        "palette",
        &s.palette,
        &keys::commands(s),
        |s: &mut State| &mut s.palette,
    )
    .label("Команды")
    .search_placeholder("Найти команду")
    .width(if narrow { 260.0 } else { 320.0 })
    .max_height(310.0)
    .placement(Placement::BottomEnd)
    .trigger(trigger)
    .on_choose(keys::choose)
    .build(&s.kit, layer)
}

pub(super) fn action(
    key: &str,
    label: &str,
    t: &Tokens,
    handler: impl Fn(&mut State, &mut rune::Tx) + Copy + 'static,
) -> El {
    button(key, label, t)
        .on_press_tx(handler)
        .on_key(move |s: &mut State, ev, tx| {
            if !keys::activate(ev, tx) {
                return false;
            }
            handler(s, tx);
            true
        })
}

fn field(
    t: &Tokens,
    key: &str,
    label: &str,
    draft: &TextEdit,
    edit: fn(&mut State) -> &mut TextEdit,
) -> El {
    let editor = text_input(draft, type_::BODY)
        .single_line()
        .key(key)
        .label(label)
        .w_full()
        .padding(10.0)
        .radius(8.0)
        .color(t.text)
        .fill(t.raised)
        .focus_ring(2.0, 1.0, t.accent)
        .on_edit(edit)
        .on_input_key(keys::join)
        .on_submit(State::use_link);
    #[cfg(target_arch = "wasm32")]
    let editor = match key {
        keys::JOIN => editor.on_input_change(State::link_edited),
        "join-ws" => editor.on_input_change(|s: &mut State, _| s.ws_edited = true),
        _ => editor,
    };
    col()
        .w_full()
        .gap(4.0)
        .child(text(label).color(t.muted).font(type_::LABEL))
        .child(editor)
}

fn form_scroll(s: &State, t: &Tokens, form: El) -> El {
    panel(t).w_full().grow(1.0).shrink().min_h(0.0).child(
        col()
            .key("settings-scroll")
            .w_full()
            .grow(1.0)
            .shrink()
            .min_h(0.0)
            .items_center()
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .child(form)
            .scroll_bar(&s.kit),
    )
}

fn join(s: &State, t: &Tokens) -> El {
    let mut form = col()
        .key("join-form")
        .w_full()
        .max_w(480.0)
        .padding(18.0)
        .gap(10.0)
        .child(text("Подключить клиент").font(type_::TITLE).color(t.text))
        .child(
            text("В личке с ботом запросите /join client и вставьте ссылку ниже.")
                .font(type_::BODY)
                .color(t.muted),
        );
    if matches!(s.client.phase(), Phase::Redeeming) {
        return form_scroll(
            s,
            t,
            form.child(
                text("Обмениваем код подключения…")
                    .font(type_::BODY)
                    .color(t.muted),
            ),
        );
    }
    form = form
        .child(field(
            t,
            keys::JOIN,
            "Ссылка подключения",
            &s.join_draft,
            |s| &mut s.join_draft,
        ))
        .child(field(
            t,
            "join-name",
            "Имя устройства",
            &s.name_draft,
            |s| &mut s.name_draft,
        ));
    if cfg!(target_arch = "wasm32") {
        form = form.child(field(
            t,
            "join-ws",
            "WebSocket (если адреса нет в ссылке)",
            &s.ws_draft,
            |s| &mut s.ws_draft,
        ));
    }
    let error = s
        .form_error
        .map(str::to_owned)
        .or_else(|| match s.client.phase() {
            Phase::NoCredentials { why: Some(error) } => Some(detail::join_error(*error)),
            _ => None,
        });
    if let Some(error) = error {
        form = form.child(
            text(error)
                .key("join-error")
                .font(type_::BODY)
                .color(t.warning),
        );
    }
    form = form.child(button("join-submit", "Подключить", t).on_press_tx(State::use_link));
    if s.editing_join {
        form = form.child(button("cancel-join", "Назад", t).on_press_tx(keys::cancel_join));
    } else if matches!(s.client.phase(), Phase::NeedsLink { .. }) {
        form = form.child(
            button("forget-revoked", "Забыть этот hub", t)
                .on_press_tx(|s: &mut State, tx| s.command(Command::Forget, tx)),
        );
    }
    form_scroll(s, t, form)
}

fn confirm(s: &State, t: &Tokens) -> El {
    form_scroll(
        s,
        t,
        col()
            .key("forget-form")
            .w_full()
            .max_w(480.0)
            .padding(18.0)
            .gap(8.0)
            .child(text("Забыть этот hub?").font(type_::TITLE).color(t.text))
            .child(
                text("Клиент удалит локальный секрет. Для нового входа понадобится ссылка.")
                    .font(type_::BODY)
                    .color(t.muted),
            )
            .child(
                button("cancel-forget", "Отмена", t).on_press_tx(|s: &mut State, tx| {
                    s.confirm_forget = false;
                    keys::focus(s, s.region, tx);
                }),
            )
            .child(
                button("forget", "Забыть", t).on_press_tx(|s: &mut State, tx| {
                    s.confirm_forget = false;
                    s.command(Command::Forget, tx);
                    tx.focus(keys::JOIN, true);
                }),
            ),
    )
}
