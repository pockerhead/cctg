//! Management messages have a separate Telegram identity and queue. A panel
//! press is valid only for the owner, the displayed keyboard and its slot run.
use super::*;
use crate::hub::{flood::Class, scheduler::Fence};

type Content = (String, serde_json::Value);

#[derive(Clone, Copy, PartialEq, Eq)]
struct Binding {
    slot: SlotId,
    epoch: u64,
}

#[derive(Default)]
struct Keyboard {
    keys: HashMap<String, (String, Option<Binding>)>,
}

pub(super) struct Panel {
    outbox: Outbox,
    pub(super) username: Option<String>,
    screens: HashMap<PrivateChat, Keyboard>,
    sending: HashMap<PrivateChat, (Keyboard, Fence)>,
    requested: HashSet<PrivateChat>,
    retry: HashSet<PrivateChat>,
    picker: HashMap<PrivateChat, (Binding, u32)>,
    pub(super) refresh: Option<Instant>,
}

impl Slots {
    pub(in crate::hub) fn control_panel(
        &mut self,
        outbox: Outbox,
        roster: crate::hub::handoff::Sender<roster::Input>,
    ) {
        self.options.roster = Some(roster);
        self.panel = Some(Panel {
            outbox,
            username: None,
            screens: HashMap::new(),
            sending: HashMap::new(),
            requested: HashSet::new(),
            retry: HashSet::new(),
            picker: HashMap::new(),
            refresh: None,
        });
    }

    pub(super) fn panel_ready(&mut self, name: Option<String>) {
        let Some(panel) = &mut self.panel else { return };
        panel.username = name;
        panel.refresh = Some(Instant::now());
        for person in &self.registry.people {
            if person.menu.is_some() && self.options.allowlist.allows(person.chat) {
                self.menu_pages.insert(person.chat, Page::Sessions(0));
            }
        }
    }

    pub(super) fn matches_slot_device(
        &self,
        session: &str,
        host: &str,
        enrolled: Option<&str>,
    ) -> bool {
        if !self.registry.groups_only() {
            return true;
        }
        let Some(entry) = self.registry.sessions.get(session) else {
            return true;
        };
        if entry.host != host
            || entry
                .panel_device
                .as_deref()
                .is_some_and(|id| Some(id) != enrolled)
        {
            return false;
        }
        if let Some(slot) = entry.slot
            && let Some(owner) = self.owner_of(slot)
            && let Some(devices) = &self.options.devices
        {
            let actual = enrolled
                .and_then(|id| devices.owner(id))
                .or_else(|| self.options.owners.as_ref().map(|o| o.first));
            if actual != Some(owner) {
                return false;
            }
        }
        true
    }

    pub(super) fn panel_owner(&self, slot: SlotId, who: PrivateChat) -> bool {
        if !self.registry.groups_only() {
            return self
                .registry
                .place(slot)
                .is_some_and(|p| p.chat == Chat::Private(who));
        }
        if !self.options.allowlist.allows(who) || self.removed.contains(&who) {
            return false;
        }
        let Some(entry) = self.registry.slot(slot).filter(|e| !e.archived) else {
            return false;
        };
        let Some(session) = entry.current_session.as_deref() else {
            return false;
        };
        // A stored view is not sufficient after ownership transfer, device
        // revocation or a reconnect through a different enrollment.
        if self.owner_of(slot) != Some(who)
            || entry
                .views
                .iter()
                .any(|v| v.chat.is_private() && v.chat != Chat::Private(who))
            || self.hook_owners.get(session).is_some_and(|o| *o != who)
        {
            return false;
        }
        let Some(record) = self.registry.sessions.get(session) else {
            return false;
        };
        let enrollment = record
            .panel_device
            .as_ref()
            .or_else(|| record.codex.as_ref().and_then(|(id, _)| id.as_ref()));
        if let Some(id) = enrollment {
            let Some(devices) = self.options.devices.as_ref() else {
                return false;
            };
            if !devices.is_active(&crate::hub::devices::Who::Device(id.clone()))
                || devices
                    .owner(id)
                    .or_else(|| self.options.owners.as_ref().map(|o| o.first))
                    != Some(who)
            {
                return false;
            }
        }
        if let Some((_, conn)) = self.live_agent(slot) {
            return self.permission_owner(conn) == Some(who)
                && self.conns.get(&conn).is_some_and(|c| {
                    c.host == entry.host
                        && enrollment.is_none_or(|id| c.enrolled.as_ref() == Some(id))
                });
        }
        true
    }

    fn panel_binding(&self, who: PrivateChat, slot: u32) -> Option<Binding> {
        let slot = SlotId(slot as usize);
        let epoch = self.registry.slot(slot)?.root_epoch;
        self.panel_owner(slot, who)
            .then_some(Binding { slot, epoch })
    }

    pub(super) fn panel_start(&mut self, who: PrivateChat, input: &Inbound) {
        if input.sender != who
            || !self.options.allowlist.allows(who)
            || !(is_start(input.control_text()) || is_menu(input.control_text()))
        {
            return;
        }
        if let Some(panel) = self.panel.as_mut() {
            panel.picker.remove(&who);
            panel.requested.insert(who);
        }
        if let Some(message) = self.registry.person(who).and_then(|p| p.menu) {
            // An explicit refresh must also detect a deleted menu.
            self.menus.remove(&who);
            self.edit_menu(who, message, Page::Sessions(0));
        } else if !self.pending_menus.contains_key(&who) {
            self.show_menu(who, Page::Sessions(0));
        }
        self.hand_off(
            Work::Menu(MenuJob::Clean),
            Op::Delete {
                chat: input.chat,
                message_id: input.message_id,
            },
        );
    }

    /// Check only a bounded-rate snapshot of the sessions page. An unchanged
    /// menu does no I/O and a blocked chat cannot stall another user's panel.
    pub(super) fn refresh_panels(&mut self) {
        let Some(panel) = self.panel.as_mut() else {
            return;
        };
        let now = Instant::now();
        if panel.refresh.is_none_or(|next| next > now) {
            return;
        }
        panel.refresh = Some(now + Duration::from_secs(12));
        let visible: Vec<_> = self
            .menu_pages
            .iter()
            .filter_map(|(&chat, &page)| {
                if (!matches!(page, Page::Sessions(_)) && !panel.retry.contains(&chat))
                    || panel.sending.contains_key(&chat)
                    || !self.options.allowlist.allows(chat)
                    || self.removed.contains(&chat)
                    || self.registry.closed.contains(&chat)
                {
                    return None;
                }
                Some((chat, self.registry.person(chat)?.menu, page))
            })
            .collect();
        let retries = std::mem::take(&mut panel.retry);
        for (chat, message, page) in visible {
            if let Some(id) = message {
                self.edit_menu(chat, id, page);
            } else if retries.contains(&chat) && !self.pending_menus.contains_key(&chat) {
                self.show_menu(chat, page);
            }
        }
    }

    fn keyboard(&self, who: PrivateChat, markup: &mut serde_json::Value) -> Keyboard {
        let mut keys = Keyboard::default();
        for row in markup["inline_keyboard"]
            .as_array_mut()
            .into_iter()
            .flatten()
        {
            for button in row.as_array_mut().into_iter().flatten() {
                let Some(data) = button["callback_data"].as_str() else {
                    continue;
                };
                let slot = match menu::parse_callback(data) {
                    Some(MenuPress::Slot { slot, .. }) => Some(slot),
                    _ => groups::parse_pick(data).map(|p| p.0).or_else(|| {
                        codex_updates::parse(data).and_then(|(slot, _, _)| slot.0.try_into().ok())
                    }),
                };
                let binding = slot.and_then(|n| self.panel_binding(who, n));
                let key = format!("ctl:{:016x}", crate::wire::random_u64());
                keys.keys.insert(key.clone(), (data.to_owned(), binding));
                button["callback_data"] = serde_json::Value::String(key);
            }
        }
        keys
    }

    /// Only control work reaches this outbox. No shared Telegram credits,
    /// stream barriers, media, reply targets or primary-bot message IDs.
    pub(super) fn hand_panel(&mut self, work: Work, mut op: Op) -> Option<u64> {
        let outbox = self.panel.as_ref()?.outbox.clone();
        let Some(permit) = outbox.try_reserve(op.chat()) else {
            if let Work::Menu(job) = work {
                let _ = self.done_tx.send(Done::Menu {
                    job,
                    delivery: None,
                });
            }
            return None;
        };
        let fence = Fence::default();
        if let Work::Menu(MenuJob::Show { chat } | MenuJob::Edit { chat, .. }) = &work
            && let Op::Send {
                reply_markup: Some(markup),
                ..
            }
            | Op::Edit {
                reply_markup: Some(markup),
                ..
            } = &mut op
        {
            let keys = self.keyboard(*chat, markup);
            self.panel
                .as_mut()?
                .sending
                .insert(*chat, (keys, fence.clone()));
        }
        let priority = work.priority(&op);
        let answer = outbox.offer(permit, op, priority, None, Class::Private, fence);
        if let Work::Menu(job) = work {
            let done = self.done_tx.clone();
            tokio::spawn(async move {
                let _ = done.send(Done::Menu {
                    job,
                    delivery: answer.await.ok(),
                });
            });
        }
        self.handed += 1;
        Some(self.handed)
    }

    pub(super) fn panel_pending(&self, chat: PrivateChat) -> bool {
        self.panel
            .as_ref()
            .is_some_and(|p| p.sending.contains_key(&chat))
    }

    pub(super) fn remove_panel(&mut self, chat: PrivateChat) {
        if let Some(panel) = self.panel.as_mut() {
            if let Some((_, fence)) = panel.sending.remove(&chat) {
                fence.cancel();
                panel.outbox.invalidate();
            }
            panel.picker.remove(&chat);
            panel.screens.remove(&chat);
            panel.retry.remove(&chat);
            panel.requested.remove(&chat);
            self.menu_pages.remove(&chat);
        }
    }

    pub(super) fn retire_menu(&mut self, chat: PrivateChat, message: i64, pinned: bool) {
        if self.panel.is_some() {
            self.hand_off(
                Work::Menu(MenuJob::Clean),
                Op::Delete {
                    chat: Chat::Private(chat),
                    message_id: message,
                },
            );
        } else {
            self.retire(MessageKey::new(Chat::Private(chat), message), pinned);
        }
    }

    /// Keep the previous keyboard active until Telegram commits the edit.
    /// Only a user request can recreate a message deleted by that user.
    pub(super) fn panel_delivery(&mut self, job: MenuJob, delivery: Option<&Delivery>) -> bool {
        let Some(panel) = self.panel.as_mut() else {
            return false;
        };
        let (MenuJob::Show { chat } | MenuJob::Edit { chat, .. }) = job else {
            return false;
        };
        let pending = panel.sending.remove(&chat);
        if self.removed.contains(&chat) || !self.options.allowlist.allows(chat) {
            return false;
        }
        if matches!(delivery, Some(Ok(Outcome::Sent(m))) if m.message_id != 0)
            || (matches!(job, MenuJob::Edit { .. })
                && delivery
                    .is_some_and(|d| d.is_ok() || telegram_error(d, &["message is not modified"])))
        {
            if let Some((keys, _)) = pending {
                panel.screens.insert(chat, keys);
            }
            panel.requested.remove(&chat);
            panel.retry.remove(&chat);
        } else if delivery.is_some_and(|d| telegram_error(d, &["message to edit not found"])) {
            panel.screens.remove(&chat);
            return panel.requested.contains(&chat);
        } else if delivery.is_some_and(forbidden) {
            panel.requested.remove(&chat);
            self.registry.closed.insert(chat);
        } else if !matches!(delivery, Some(Err(ApiError::Telegram {code, ..})) if (400..500).contains(code))
        {
            panel.retry.insert(chat);
        }
        false
    }

    pub(super) fn panel_picker(&self, chat: PrivateChat) -> Option<Content> {
        let (binding, page) = self.panel.as_ref()?.picker.get(&chat).copied()?;
        let slot = binding.slot;
        if self.panel_binding(chat, slot.0 as u32) != Some(binding) {
            return None;
        }
        let (_, mut markup) = self.picker_content(slot);
        let rows = markup["inline_keyboard"].as_array_mut()?;
        for row in rows.iter_mut() {
            let Some(buttons) = row.as_array_mut() else {
                continue;
            };
            let Some((_, group, action)) = buttons
                .first()
                .and_then(|b| b["callback_data"].as_str())
                .and_then(groups::parse_pick)
            else {
                continue;
            };
            let title = cut(
                &self.registry.group_title(group),
                groups::TITLE_BUTTON_LIMIT,
            );
            let topic = self.registry.slots[slot.0]
                .views
                .iter()
                .find(|v| v.chat == Chat::Group(group) && !v.fallback)
                .and_then(|v| v.topic_id);
            let label = match action {
                PickAction::Share => format!("Добавить в {title}"),
                PickAction::Confirm => format!("Удалить тему в {title}?"),
                PickAction::Unshare if topic.is_none() => format!("Ожидает · {title}"),
                PickAction::Unshare => format!("Убрать из {title}"),
            };
            buttons[0]["text"] = serde_json::Value::String(label);
            if let Some(thread) = topic.filter(|t| *t > 0)
                && let Some(channel) = group.expose().to_string().strip_prefix("-100")
                && !channel.is_empty()
            {
                buttons.push(serde_json::json!({
                    "text": "Открыть", "url": format!("https://t.me/c/{channel}/{thread}")
                }));
            }
        }
        rows.push(serde_json::json!([{
            "text":"К сессиям", "callback_data":menu::data(&MenuPress::Sessions{page})
        }]));
        let waiting = self.registry.slots[slot.0]
            .views
            .iter()
            .filter(|v| matches!(v.chat, Chat::Group(_)) && !v.fallback && v.topic_id.is_none())
            .count();
        let mut text = format!(
            "{}\n\nВыберите группу. Рабочий бот создаст тему и начнёт доставку с нового запроса.\nОтключение группы удаляет тему после подтверждения.",
            self.registry.desired_title(slot)
        );
        if waiting > 0 {
            text.push_str(&format!("\nОжидают создания темы: {waiting}"));
        }
        Some((text, markup))
    }

    pub(super) fn press_panel(&mut self, input: &CallbackInput) -> String {
        let stale = menu::ANSWER_STALE_MENU.to_owned();
        let Some(Chat::Private(chat)) = input.chat else {
            return stale;
        };
        if input.sender != chat || input.thread_id.is_some() || !self.options.allowlist.allows(chat)
        {
            return stale;
        }
        let Some(data) = input.data.as_deref() else {
            return stale;
        };
        // People proposals have their own message-id and one-shot token checks.
        if let Some(press @ (MenuPress::AddYes { .. } | MenuPress::AddNo { .. })) =
            menu::parse_callback(data)
        {
            return self.press_menu(input, press);
        }
        let Some(message) = input.message_id else {
            return stale;
        };
        if self.registry.person(chat).and_then(|p| p.menu) != Some(message) {
            return stale;
        }
        let Some((raw, binding)) = self
            .panel
            .as_ref()
            .and_then(|p| p.screens.get(&chat))
            .and_then(|s| s.keys.get(data))
            .cloned()
        else {
            return stale;
        };
        if self.panel_pending(chat) {
            return "Панель обновляется. Повторите после обновления.".to_owned();
        }
        if matches!(
            raw.as_str(),
            menu::ALLOW_CODEX_FILES | menu::ASK_CODEX_FILES
        ) {
            if !self.registry.groups_only()
                || !self.options.allowlist.is_owner(chat.expose())
                || self.removed.contains(&chat)
            {
                return stale;
            }
            self.registry.person_mut(chat).settings.codex_files = raw == menu::ALLOW_CODEX_FILES;
            self.edit_menu(chat, message, Page::Hub);
            return menu::ANSWER_SAVED.to_owned();
        }
        let valid = |id| binding.is_some() && binding == self.panel_binding(chat, id);
        if let Some((slot, token, action)) = codex_updates::parse(&raw) {
            if !valid(slot.0 as u32) {
                return stale;
            }
            return self.version_press(input, slot, token, action).to_owned();
        }
        if let Some((slot, group, action)) = groups::parse_pick(&raw) {
            let Some(&(selected, page)) = self.panel.as_ref().and_then(|p| p.picker.get(&chat))
            else {
                return stale;
            };
            if !valid(slot) || binding != Some(selected) {
                return stale;
            }
            let result = self.press_pick(input, slot, group, action);
            self.edit_menu(chat, message, Page::Sessions(page as usize));
            return if result == status::ANSWER_SHARED {
                "Группа выбрана. Когда тема появится, здесь будет кнопка открытия.".to_owned()
            } else {
                result.to_owned()
            };
        }
        let Some(press) = menu::parse_callback(&raw) else {
            return stale;
        };
        if let MenuPress::Slot { slot, .. } = press
            && !valid(slot)
        {
            return stale;
        }
        if let MenuPress::Slot {
            action: SlotAction::Groups,
            slot: _,
            page,
        } = press
        {
            let Some(binding) = binding else { return stale };
            if let Some(panel) = self.panel.as_mut() {
                panel.picker.insert(chat, (binding, page));
            }
            self.edit_menu(chat, message, Page::Sessions(page as usize));
            return String::new();
        }
        if let Some(panel) = self.panel.as_mut() {
            panel.picker.remove(&chat);
        }
        self.press_menu(input, press)
    }
}

// A missing destination in management mode is intentional. Holding a
// permission, question or transcript for a future group would disclose it.
impl Slots {
    pub(super) fn local_only(&self, session: &str) -> bool {
        if !self.registry.groups_only() {
            return false;
        }
        let Some(entry) = self.registry.sessions.get(session) else {
            return true;
        };
        let Some(slot) = entry.slot else { return true };
        entry.wait_for_public_turn || self.registry.local_slot(slot)
    }

    pub(super) fn local_stop(&self, post: &HookPost) -> bool {
        matches!(&post.event, HookEvent::Stop { prompt_id: Some(id), .. }
            if self.registry.sessions.get(&post.session_id).is_some_and(|s|s.local_turns.contains(id)))
    }

    pub(super) fn panel_turn(&mut self, session: &str, prompt: Option<&str>) {
        if !self.registry.groups_only() {
            return;
        }
        let Some(slot) = self.current_slot(session) else {
            return;
        };
        let published = self.registry.place(slot).is_some();
        let Some(entry) = self.registry.sessions.get_mut(session) else {
            return;
        };
        if let Some(id) = prompt
            && entry.local_turns.iter().any(|t| t == id)
        {
            return;
        }
        if !published
            && let Some(id) =
                prompt.filter(|id| !id.is_empty() && id.len() <= crate::wire::MAX_PROMPT_ID)
        {
            if entry.local_turns.len() > crate::wire::MAX_REPLAY_TURNS {
                entry.local_turns.remove(0);
            }
            entry.local_turns.push(id.to_owned());
            self.registry.dirty = true;
        }
        if entry.wait_for_public_turn == published {
            entry.wait_for_public_turn = !published;
            self.registry.dirty = true;
        }
    }

    pub(super) fn panel_boundary(&mut self, slot: SlotId) {
        if !self.registry.groups_only() || self.registry.place(slot).is_some() {
            return;
        }
        let Some(session) = self
            .registry
            .slot(slot)
            .and_then(|s| s.current_session.clone())
        else {
            return;
        };
        self.registry.detach_blocks(slot);
        if let Some(entry) = self.registry.sessions.get_mut(&session) {
            entry.wait_for_public_turn = true;
            entry.private_prefix = true;
            entry.stream = Some(crate::hub::registry::Stream::default());
            entry.alert_reply = None;
            entry.codex_children.clear();
            entry.shell_runs.clear();
            if let Some(audience) = entry.codex_audience.as_mut() {
                audience.offline.clear();
            }
        }
        self.streams.remove(&session);
        self.stream_views.remove(&session);
        self.background.remove(&session);
        self.origins.remove(&session);
        self.registry.dirty = true;
    }
}
