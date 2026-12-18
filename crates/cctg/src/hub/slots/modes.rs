//! Permission mode selectors are short-lived and scoped to the authorized
//! device, slot, physical topic and agent connection. They never carry a
//! command supplied by Telegram.
use super::*;

const PREFIX: &str = "mode:";
const LIFETIME: Duration = Duration::from_secs(10 * 60);

pub(super) struct Offer {
    token: String,
    session: String,
    conn: u64,
    place: Place,
    choices: Vec<String>,
    until: Instant,
}

impl Slots {
    pub(super) fn may_manage_device(&self, sender: PrivateChat, slot: SlotId, conn: u64) -> bool {
        self.permission_owner(conn) == Some(sender)
            && self.options.allowlist.allows(sender)
            && self.owner_of(slot).is_none_or(|owner| owner == sender)
    }

    pub(super) fn mode_keyboard(
        &mut self,
        session: &str,
        conn: u64,
        place: Place,
        panel: &str,
    ) -> Option<serde_json::Value> {
        let options = if crate::wire::codex_thread(session).is_some() {
            vec![
                ("Только чтение", "/permissions read-only".into()),
                ("Рабочая папка", "/permissions workspace".into()),
                ("Автопроверка", "/permissions review".into()),
            ]
        } else {
            // Only our local controller issues this precondition. Do not
            // infer a mode from arbitrary terminal or model prose.
            let (_, current) = panel.rsplit_once("/permissions next ")?;
            if !matches!(
                current,
                "default" | "plan" | "acceptEdits" | "auto" | "dontAsk"
            ) {
                return None;
            }
            vec![("Следующий режим", format!("/permissions next {current}"))]
        };
        let token = crate::wire::EventId::new().as_str().to_owned();
        let buttons: Vec<_> = options.iter().enumerate().map(|(index, (label, _))| {
            serde_json::json!({"text":label,"callback_data":format!("{PREFIX}{token}:{index}")})
        }).collect();
        let now = Instant::now();
        self.mode_offers
            .retain(|p| p.until > now && (p.place != place || p.session != session));
        if self.mode_offers.len() == 64 {
            self.mode_offers.pop_front();
        }
        self.mode_offers.push_back(Offer {
            token,
            session: session.into(),
            conn,
            place,
            choices: options.into_iter().map(|(_, line)| line).collect(),
            until: now + LIFETIME,
        });
        Some(serde_json::json!({"inline_keyboard":[buttons]}))
    }

    pub(super) fn mode_press(&mut self, input: &CallbackInput) -> Option<&'static str> {
        let data = input.data.as_deref()?.strip_prefix(PREFIX)?;
        Some(
            self.use_mode_offer(input, data)
                .unwrap_or(status::ANSWER_STALE),
        )
    }

    fn use_mode_offer(&mut self, input: &CallbackInput, data: &str) -> Option<&'static str> {
        let (token, index) = data.split_once(':')?;
        let ix = self.mode_offers.iter().position(|o| o.token == token)?;
        let offer = self.mode_offers.get(ix)?;
        let place = input.topic()?;
        let message = input.message()?;
        let slot = self.registry.slot_by_topic(place)?;
        if offer.until <= Instant::now()
            || offer.place != place
            || !self.registry.usable(place.chat)
            || !self.interaction_sender(input.sender, place.chat)
            || !self.may_manage_device(input.sender, slot, offer.conn)
            || self.live_agent(slot) != Some((offer.session.clone(), offer.conn))
        {
            return None;
        }
        let line = offer.choices.get(index.parse::<usize>().ok()?)?.clone();
        self.mode_offers.remove(ix);
        self.end_gather(slot);
        self.flush(slot);
        self.on_console_command(slot, place, message.id, Ok(line));
        Some("Проверяю режим разрешений")
    }
}
