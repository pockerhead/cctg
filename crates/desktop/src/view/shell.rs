use super::{Tokens, button, detail, dock, list, panel, tree};
use crate::{
    keys,
    state::{Region, Route, State},
};
use cctg_client_core::{Command, Detail, Phase};
use rune::edit::TextEdit;
use rune::{El, ScrollSpec, col, row, text, text_input, tok::type_};
use rune_kit::{Combobox, Placement, ScrollBar};

pub(super) fn shell(s: &State, t: &Tokens, narrow: bool, layer: &mut Vec<El>) -> El {
    let mut shell = col()
        .key("shell")
        .w_full()
        .h_full()
        .padding(if narrow { 6.0 } else { 12.0 })
        .gap(8.0)
        .child(top(s, t, narrow, layer));
    if s.join_screen() {
        return shell.child(join(s, t));
    }
    if s.confirm_forget {
        return shell.child(confirm(s, t));
    }
    if s.route == Route::Fleet {
        return shell.child(tree::tree(s, t));
    }
    // Keep the conversation's Rune path across breakpoints so its virtual window and
    // scroll anchor survive a layout change.
    let mut columns = row()
        .key("columns")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .gap(8.0);
    if narrow {
        columns = columns.child(if s.region == Region::Dock {
            dock::dock(s, t)
        } else {
            list::conversation(s, t).h_full()
        });
    } else {
        columns = columns
            .child(
                col()
                    .key("tree-column")
                    .w(230.0)
                    .h_full()
                    .child(tree::tree(s, t)),
            )
            .child(list::conversation(s, t).h_full())
            .child(
                col()
                    .key("dock-column")
                    .w(208.0)
                    .h_full()
                    .child(dock::dock(s, t)),
            );
    }
    shell = shell.child(columns);
    if narrow {
        let mut tabs = row().key("tabs").w_full().gap(6.0);
        for (region, key, label) in [
            (Region::Tree, "tab-tree", "Сессии"),
            (Region::Feed, "tab-feed", "Лента"),
            (Region::Dock, "tab-dock", "Запросы"),
        ] {
            if region == Region::Dock && super::fleet::dock_requests(s).next().is_none() {
                continue;
            }
            let active = region == s.region;
            tabs = tabs.child(
                button(key, label, t)
                    .grow(1.0)
                    .min_h(44.0)
                    .border(1.0, if active { t.accent } else { t.line })
                    .on_press_tx(move |s: &mut State, tx| keys::focus(s, region, tx)),
            );
        }
        shell = shell.child(tabs);
    }
    shell
}

fn top(s: &State, t: &Tokens, narrow: bool, layer: &mut Vec<El>) -> El {
    let brand = text("cctg").font(type_::TITLE).color(t.accent);
    let connection = || {
        text(detail::connection(s))
            .key("connection")
            .font(type_::LABEL)
            .color(t.muted)
            .wrap_anywhere()
            .min_w(0.0)
    };
    let mut controls = row().w_full().center_y().gap(8.0).child(brand);
    if !narrow {
        controls = controls.child(connection().grow(1.0));
    } else {
        controls = controls.child(col().grow(1.0));
    }
    if !s.join_screen() && !s.confirm_forget {
        let go = if s.route == Route::Session {
            Some(button("back-fleet", "Назад", t).on_press_tx(keys::back))
        } else if s.selected.is_some()
            && (s.open.is_some() || s.selected.and_then(|id| s.slot(id)).is_some())
        {
            Some(
                button("selected-session", "Лента", t)
                    .on_press_tx(|s: &mut State, tx| keys::focus(s, Region::Feed, tx)),
            )
        } else {
            None
        };
        if let Some(go) = go {
            controls = controls.child(go);
        }
        let detail = if s.detail == Detail::Brief {
            "Brief"
        } else {
            "Full"
        };
        let trigger = button("palette-trigger", "Команды", t).tab_index(-1);
        let palette = Combobox::new(
            "palette",
            &s.palette,
            &keys::commands(s),
            |s: &mut State| &mut s.palette,
        )
        .label("Команды")
        .search_placeholder("Найти команду")
        .width(if narrow { 260.0 } else { 360.0 })
        .max_height(310.0)
        .placement(Placement::BottomEnd)
        .trigger(trigger)
        .on_choose(keys::choose)
        .build(&s.kit, layer);
        controls = controls
            .child(
                button("detail-toggle", detail, t)
                    .tab_index(-1)
                    .on_press_tx(State::toggle_detail),
            )
            .child(palette);
    }
    let mut top = panel(t)
        .key("top")
        .w_full()
        .px(12.0)
        .py(8.0)
        .gap(4.0)
        .child(controls);
    if narrow {
        top = top.child(connection());
    }
    top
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
