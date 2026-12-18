//! The cctg release is known on registration, so the common update button
//! never depends on a CLI query. Only an explicit CLI check may consult npm.
use super::*;
use crate::codex::stable;
use crate::wire::{CodexUpdate, CodexVersions, InstallState};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    Adapter,
    CheckCli,
    Cli,
}

impl Action {
    fn label(self) -> &'static str {
        match self {
            Self::Adapter => "Устанавливаю cctg",
            Self::CheckCli => "Проверяю Codex CLI",
            Self::Cli => "Устанавливаю Codex CLI",
        }
    }
}

pub(super) struct Link {
    token: u64,
    running: CodexVersions,
    target: Option<String>,
    adapter: Option<InstallState>,
    cli: Option<InstallState>,
    offer: Option<(u64, Instant)>,
    pending: Option<(Action, Instant)>,
}

fn release(tag: &str) -> Option<[u32; 3]> {
    stable(tag.strip_prefix('v')?)
}

impl Link {
    pub(super) fn new(mut running: CodexVersions, options: &Options) -> Self {
        running.adapter = running.adapter.filter(|v| release(v).is_some());
        running.cli = running.cli.filter(|v| stable(v).is_some());
        let target =
            options
                .release
                .as_ref()
                .filter(|target| {
                    options.build.as_ref().is_some_and(|id| {
                        id.len() == 40 && id.bytes().all(|b| b.is_ascii_hexdigit())
                    }) && running
                        .adapter
                        .as_deref()
                        .is_some_and(|v| release(target) > release(v))
                })
                .cloned();
        let adapter = match (running.adapter.as_deref(), options.release.as_deref()) {
            (Some(current), Some(tag)) if current == tag => Some(InstallState::Current),
            _ => None,
        };
        Self {
            token: crate::wire::random_u64(),
            running,
            target,
            adapter,
            cli: None,
            offer: None,
            pending: None,
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.pending
            .map(|(_, until)| until)
            .or_else(|| self.offer.map(|(_, until)| until))
    }

    fn available(&self, action: Action, now: Instant) -> bool {
        if self.pending.is_some_and(|(_, until)| now < until) {
            return false;
        }
        match action {
            Action::Adapter => {
                self.target.is_some()
                    && !matches!(
                        self.adapter,
                        Some(
                            InstallState::Installed(_)
                                | InstallState::Current
                                | InstallState::Unmanaged
                                | InstallState::RollbackFailed
                        )
                    )
            }
            Action::CheckCli => self.running.cli.is_some(),
            Action::Cli => self.offer.is_some_and(|(_, until)| now < until),
        }
    }

    pub(super) fn controls(&self, slot: SlotId, now: Instant) -> menu::VersionControls {
        let mut buttons = Vec::new();
        if self.available(Action::Cli, now) {
            buttons.push((
                "Обновить Codex CLI",
                format!("cu:{}:{:016x}:cli", slot.0, self.token),
            ));
        } else if self.available(Action::CheckCli, now) {
            buttons.push((
                "Проверить Codex CLI",
                format!("cu:{}:{:016x}:check", slot.0, self.token),
            ));
        }
        let mut parts = Vec::new();
        if let Some(v) = &self.running.adapter {
            let state = match (&self.adapter, &self.target) {
                (Some(state @ InstallState::Installed(_)), _) => describe(state),
                (_, Some(target)) => format!(
                    " → {target}{}",
                    self.adapter.as_ref().map(describe).unwrap_or_default()
                ),
                (state, _) => state.as_ref().map(describe).unwrap_or_default(),
            };
            parts.push(format!("cctg {v}{state}"));
        }
        if let Some(v) = &self.running.cli {
            let state = if self.offer.is_some_and(|(_, until)| now >= until) {
                String::new()
            } else {
                self.cli.as_ref().map(describe).unwrap_or_default()
            };
            parts.push(format!("Codex CLI {v}{state}"));
        }
        if let Some((action, until)) = self.pending {
            parts.push(
                if now < until {
                    action.label()
                } else {
                    "Нет подтверждения от устройства"
                }
                .into(),
            );
        }
        menu::VersionControls {
            note: parts.join(" · "),
            buttons,
        }
    }
}

fn describe(state: &InstallState) -> String {
    match state {
        InstallState::Current => " (актуально)".into(),
        InstallState::Available(next) => format!(" → {next}"),
        InstallState::Installed(next) => format!(" (установлено {next}, со следующего запуска)"),
        InstallState::Unmanaged => " (вручную)".into(),
        InstallState::Busy => " (устройство занято)".into(),
        InstallState::Changed => " (файлы изменились)".into(),
        InstallState::Checksum => " (ошибка контрольной суммы)".into(),
        InstallState::RollbackFailed => " (не удалось вернуть файлы, проверьте устройство)".into(),
        InstallState::Failed => " (ошибка проверки или установки)".into(),
    }
}

pub(super) fn parse(data: &str) -> Option<(SlotId, u64, Action)> {
    let mut parts = data.strip_prefix("cu:")?.split(':');
    let slot = SlotId(parts.next()?.parse().ok()?);
    let token = u64::from_str_radix(parts.next()?, 16).ok()?;
    let action = match parts.next()? {
        "check" => Action::CheckCli,
        "cli" => Action::Cli,
        _ => return None,
    };
    parts.next().is_none().then_some((slot, token, action))
}

impl Slots {
    pub(super) fn adapter_update(&self, conn: u64) -> bool {
        self.outdated(conn)
            && self.conns.get(&conn).is_some_and(|link| {
                if crate::wire::codex_thread(&link.session).is_some() {
                    return link
                        .versions
                        .as_ref()
                        .is_some_and(|v| v.available(Action::Adapter, Instant::now()));
                }
                link.client.as_ref().is_some_and(|c| c.self_update)
                    && self
                        .updates
                        .get(&link.session)
                        .is_none_or(UpdateAsk::quiet_waiting)
            })
    }

    pub(super) fn can_update_client(&self, slot: SlotId, conn: u64, who: PrivateChat) -> bool {
        self.may_manage_device(who, slot, conn) && self.adapter_update(conn)
    }

    /// Validate physical addresses before mirror normalization. Even an old
    /// update:<session> or status:update must not update a different device.
    pub(super) fn update_press(&mut self, input: &CallbackInput) -> Option<&'static str> {
        let data = input.data.as_deref()?;
        if let Some((slot, token, action)) = parse(data) {
            return Some(self.version_press(input, slot, token, action));
        }
        let warning = status::parse_update(data);
        if warning.is_none() && status::parse_callback(data) != Some(Press::Update) {
            return None;
        }
        let stale = Some(status::ANSWER_STALE);
        let Some(place) = input.topic() else {
            return stale;
        };
        let Some(slot) = self.registry.slot_by_topic(place) else {
            return stale;
        };
        let Some((session, conn)) = self.live_agent(slot) else {
            return stale;
        };
        if !self.interaction_sender(input.sender, place.chat)
            || !self.registry.usable(place.chat)
            || !self.may_manage_device(input.sender, slot, conn)
            || input.message().is_none()
            || match warning {
                Some(id) => session != id,
                None => input.message().and_then(|msg| self.status_slot(msg)) != Some(slot),
            }
        {
            return stale;
        }
        if self.registry.groups_only() {
            return Some("Откройте /menu у бота управления");
        }
        Some(self.press_update(&session))
    }

    pub(super) fn version_press(
        &mut self,
        input: &CallbackInput,
        slot: SlotId,
        token: u64,
        action: Action,
    ) -> &'static str {
        let Some(message) = input.message() else {
            return status::ANSWER_STALE;
        };
        let Some((_, conn)) = self.live_agent(slot) else {
            return status::ANSWER_STALE;
        };
        let who = input.sender;
        let addressed = match input.topic() {
            Some(place) => {
                self.registry.usable(place.chat)
                    && self.registry.slot_by_topic(place) == Some(slot)
                    && self.status_slot(message) == Some(slot)
            }
            None => {
                message.chat == Chat::Private(who)
                    && self.registry.person(who).and_then(|p| p.menu) == Some(message.id)
                    && self.panel_owner(slot, who)
            }
        };
        if !addressed
            || !self.interaction_sender(who, message.chat)
            || !self.may_manage_device(who, slot, conn)
            || self.conns[&conn]
                .versions
                .as_ref()
                .is_none_or(|link| link.token != token)
        {
            return status::ANSWER_STALE;
        }
        self.request_versions(slot, conn, action)
    }

    pub(super) fn request_versions(
        &mut self,
        slot: SlotId,
        conn: u64,
        action: Action,
    ) -> &'static str {
        let now = Instant::now();
        let bound = self.conns.get_mut(&conn).expect("live connection");
        let Some(link) = bound.versions.as_mut() else {
            return status::ANSWER_OLD_CLIENT;
        };
        if !link.available(action, now) {
            return status::ANSWER_STALE;
        }
        let command = match action {
            Action::Adapter => CodexUpdate::Adapter {
                release: link.target.clone().expect("offered release"),
                build: self.options.build.clone().expect("offered hub build"),
            },
            Action::CheckCli => CodexUpdate::CheckCli,
            Action::Cli => CodexUpdate::Cli {
                offer: link.offer.expect("checked CLI").0,
            },
        };
        let request_id = crate::wire::random_u64();
        if bound
            .to_agent
            .try_send(HubMsg::CodexUpdate {
                request_id,
                action: command,
            })
            .is_err()
        {
            return status::ANSWER_OFFLINE;
        }
        link.token = request_id;
        if action == Action::Adapter {
            link.adapter = None;
        } else {
            link.cli = None;
            link.offer = None;
        }
        let seconds = match action {
            Action::Adapter => 240,
            Action::CheckCli => 40,
            Action::Cli => 720,
        };
        link.pending = Some((action, now + Duration::from_secs(seconds)));
        self.refresh_versions(slot, conn);
        if action == Action::Adapter {
            status::ANSWER_UPDATING
        } else {
            action.label()
        }
    }

    pub(super) fn version_answer(&mut self, conn: u64, request_id: u64, state: InstallState) {
        let Some(bound) = self.conns.get_mut(&conn) else {
            return;
        };
        let Some(link) = bound.versions.as_mut() else {
            return;
        };
        if link.token != request_id {
            return;
        }
        let Some((action, _)) = link.pending.take() else {
            return;
        };
        match action {
            Action::Adapter => {
                let state = match &state {
                    InstallState::Available(_) => InstallState::Failed,
                    InstallState::Installed(v) if Some(v) != link.target.as_ref() => {
                        InstallState::Failed
                    }
                    _ => state,
                };
                link.adapter = Some(state);
            }
            Action::CheckCli | Action::Cli => {
                let state = match &state {
                    InstallState::Available(v)
                        if action == Action::CheckCli
                            && stable(v) > link.running.cli.as_deref().and_then(stable) =>
                    {
                        link.offer =
                            Some((request_id, Instant::now() + Duration::from_secs(14 * 60)));
                        state
                    }
                    InstallState::Available(_) => InstallState::Failed,
                    InstallState::Installed(v) if stable(v).is_none() => InstallState::Failed,
                    _ => state,
                };
                link.cli = Some(state);
            }
        }
        let session = bound.session.clone();
        if let Some(slot) = self.current_slot(&session) {
            self.refresh_versions(slot, conn);
        }
    }

    fn refresh_versions(&mut self, slot: SlotId, conn: u64) {
        if let Some(shown) = self.shown.get_mut(&slot) {
            shown.next_at = Some(Instant::now());
            shown.urgent = true;
        }
        if let Some(owner) = self.permission_owner(conn)
            && let Some(message) = self.registry.person(owner).and_then(|p| p.menu)
            && let Some(page @ Page::Sessions(_)) = self.menu_pages.get(&owner).copied()
            && self.panel_owner(slot, owner)
        {
            self.edit_menu(owner, message, page);
        }
    }
}
