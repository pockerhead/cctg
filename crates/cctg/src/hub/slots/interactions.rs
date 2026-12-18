//! One decision in the book, one delivery cursor per frozen publication.
//! Mirror links are for ordinary reply correlation only: they are neither
//! authority to press a button nor a prerequisite for clearing one.
use super::*;
use permissions::DisplayCopy;

pub(super) struct Early {
    seq: u64,
    until: Instant,
    input: CallbackInput,
    other_text: Option<String>,
}

const PRESS_WAIT: Duration = Duration::from_secs(10);

impl Slots {
    fn copies(&self, asked: Asked) -> &[DisplayCopy] {
        match asked {
            Asked::Prompt(k) => self.prompts.get(k).map(|p| p.copies.as_slice()),
            Asked::Question(k) => self.questions.get(k).map(|q| q.copies.as_slice()),
        }
        .unwrap_or_default()
    }

    fn copies_mut(&mut self, asked: Asked) -> Option<&mut Vec<DisplayCopy>> {
        match asked {
            Asked::Prompt(k) => Some(&mut self.prompts.get_mut(k)?.copies),
            Asked::Question(k) => Some(&mut self.questions.get_mut(k)?.copies),
        }
    }

    fn session_of(&self, asked: Asked) -> Option<&str> {
        match asked {
            Asked::Prompt(k) => Some(&self.prompts.get(k)?.session),
            Asked::Question(k) => Some(&self.questions.get(k)?.session),
        }
    }

    fn current_copy(&self, asked: Asked, place: Place) -> bool {
        let Some(slot) = self.registry.slot_by_topic(place) else {
            return false;
        };
        self.registry.usable(place.chat)
            && self
                .session_of(asked)
                .and_then(|s| self.registry.sessions.get(s))
                .and_then(|entry| entry.slot)
                == Some(slot)
    }

    fn display_step(&self, asked: Asked) -> usize {
        match asked {
            Asked::Prompt(_) => 0,
            Asked::Question(k) => self.questions.get(k).map_or(0, |q| q.step),
        }
    }

    fn render_copy(&self, asked: Asked) -> Option<(u64, String, Option<serde_json::Value>)> {
        match asked {
            Asked::Prompt(k) => {
                let prompt = self.prompts.get(k)?;
                if let Some(text) = prompt.final_text() {
                    Some((2, text, Some(permissions::no_keyboard())))
                } else {
                    Some((
                        1,
                        prompt.text.clone(),
                        (prompt.state == State::Open)
                            .then(|| permissions::keyboard(&prompt.request_id)),
                    ))
                }
            }
            Asked::Question(k) => {
                let ask = self.questions.get(k)?;
                Some((ask.version, ask.text(), Some(ask.keyboard())))
            }
        }
    }

    pub(super) fn send_prompts(&mut self) {
        for key in self.prompts.active() {
            let Some(prompt) = self.prompts.get(key) else {
                continue;
            };
            if prompt.sent && !prompt.copies.iter().any(|c| c.version == 0) {
                continue;
            }
            let Some(entry) = self.registry.sessions.get(&prompt.session) else {
                continue;
            };
            if entry.ended {
                self.finish(key, State::Closed);
                continue;
            }
            if let Some(slot) = entry.slot {
                self.send_displays(Asked::Prompt(key), slot);
            }
        }
    }

    pub(super) fn send_questions(&mut self) {
        for key in self.questions.keys() {
            let Some(ask) = self.questions.get(key) else {
                continue;
            };
            if !ask.is_open() || (ask.place.is_some() && !ask.copies.iter().any(|c| c.version == 0))
            {
                continue;
            }
            let Some(slot) = self
                .registry
                .sessions
                .get(&ask.session)
                .and_then(|entry| entry.slot)
            else {
                continue;
            };
            self.send_displays(Asked::Question(key), slot);
        }
    }

    fn send_displays(&mut self, asked: Asked, slot: SlotId) {
        let lost = self
            .again
            .iter()
            .find(|(_, l)| l.asked == asked)
            .map(|(&seq, &l)| (seq, l));
        let primary = self.registry.place(slot);
        let waiting = lost.is_some_and(|(_, l)| {
            self.registry.usable(l.chat)
                && self.registry.slots[slot.0]
                    .views
                    .iter()
                    .any(|v| v.chat == l.chat)
                && primary.is_none_or(|p| p.chat != l.chat)
        });
        if waiting || primary.is_none() {
            if lost.is_none()
                && self
                    .session_of(asked)
                    .and_then(crate::wire::codex_thread)
                    .is_some()
            {
                return;
            }
            if let Asked::Question(k) = asked
                && !self.copies(asked).iter().any(|c| c.message.is_some())
                && lost.is_none_or(|(_, l)| l.since.elapsed() >= self.options.lost_question_wait)
            {
                self.end_question(k, questions::State::Expired);
                return;
            }
        } else if let Some(at) = primary {
            if let Some((seq, _)) = lost {
                // A 403 can promote an already published copy. Never post a
                // second keyboard in that topic, even if its send is pending.
                self.again.remove(&seq);
                if !self.copies(asked).iter().any(|c| c.place == at)
                    && let Some(copies) = self.copies_mut(asked)
                {
                    copies.push(DisplayCopy::new(at, true));
                }
            } else if self.copies(asked).is_empty() {
                let mut copies = vec![DisplayCopy::new(at, true)];
                copies.extend(
                    self.primary_mirrors(at)
                        .into_iter()
                        .map(|p| DisplayCopy::new(p, false)),
                );
                if let Some(target) = self.copies_mut(asked) {
                    *target = copies;
                }
            }
        }
        let now = Instant::now();
        let ready: Vec<_> = self
            .copies(asked)
            .iter()
            .filter(|c| c.version == 0)
            .map(|c| (c.place, c.primary))
            .collect();
        for (place, primary) in ready {
            if !self.current_copy(asked, place) {
                continue;
            }
            // The drain can expire after topic_work_except skipped the separator.
            // A busy view may still be editing the topic, not sending the separator.
            if self.pending_at(slot, place) {
                self.mark_waiting(slot, place, now);
                continue;
            }
            let Some((version, text, reply_markup)) = self.render_copy(asked) else {
                continue;
            };
            // Only the originating view gets a reply. The ordinary answer
            // fallback retries once without it if Telegram lost the parent.
            let origin = match asked {
                Asked::Prompt(k) => self.prompts.get(k).and_then(|p| p.origin),
                Asked::Question(k) => self.questions.get(k).and_then(|q| q.origin),
            }
            .filter(|o| o.place == place);
            let op = Op::Send {
                origin,
                chat: place.chat,
                thread_id: place.thread,
                text,
                html: None,
                rich: None,
                reply_markup,
                permission: true,
                reply_to: None,
                notify: true,
            };
            let Ok(ticket) = self.reserve_dispatch(Some(place.chat), &op, true, false, false)
            else {
                continue;
            };
            self.handed += 1;
            let seq = self.handed;
            let twin = (!primary).then(|| self.mirror.next_id());
            let step = self.display_step(asked);
            let Some(copy) = self
                .copies_mut(asked)
                .and_then(|v| v.iter_mut().find(|c| c.place == place))
            else {
                continue;
            };
            copy.twin = twin;
            copy.sending = Some(seq);
            copy.step = step;
            copy.version = version;
            let work = if twin.is_some() {
                *self.twin_posts.entry(place.chat).or_default() += 1;
                Work::Twin {
                    priority: Priority::Prompt,
                    id: twin,
                    place: Some(place),
                    status: None,
                    turn: None,
                }
            } else {
                match asked {
                    Asked::Prompt(k) => {
                        if let Some(p) = self.prompts.get_mut(k) {
                            p.place = Some(place);
                            p.sent = true;
                        }
                        Work::Permission(k)
                    }
                    Asked::Question(key) => {
                        if let Some(q) = self.questions.get_mut(key) {
                            q.place = Some(place);
                            q.sending = true;
                        }
                        Work::Question { key, version }
                    }
                }
            };
            self.bottoms.entry(place).or_default().posting += 1;
            self.close_turn_message(place);
            let op = self.voiced(&work, op);
            self.dispatch.push(seq, work, op, Some(place), ticket);
        }
    }

    pub(super) fn cancel_keyboards(&mut self, asked: Asked) {
        let pending: Vec<_> = self
            .copies(asked)
            .iter()
            .flat_map(|c| [c.sending, c.editing])
            .flatten()
            .collect();
        for seq in pending {
            self.dispatch.cancel_keyboard(seq);
        }
    }

    pub(super) fn send_prompt_edits(&mut self) {
        let due: Vec<_> = self
            .prompts
            .iter()
            .filter(|(_, p)| !p.state.is_active() && p.copies.iter().any(|c| !c.settled(2)))
            .map(|(k, _)| k)
            .collect();
        for k in due {
            self.edit_displays(Asked::Prompt(k), 2);
        }
    }

    pub(super) fn send_question_edits(&mut self) {
        for k in self.questions.keys() {
            let Some(ask) = self.questions.get(k) else {
                continue;
            };
            let (version, open) = (ask.version, ask.is_open());
            if !open
                && self
                    .copies(Asked::Question(k))
                    .iter()
                    .any(|c| c.version < version && (c.sending.is_some() || c.editing.is_some()))
            {
                self.cancel_old_question(k, version);
            }
            self.edit_displays(Asked::Question(k), version);
        }
    }

    fn cancel_old_question(&mut self, k: u64, version: u64) {
        let pending: Vec<_> = self
            .copies(Asked::Question(k))
            .iter()
            .filter(|c| c.version < version)
            .flat_map(|c| [c.sending, c.editing])
            .flatten()
            .collect();
        for seq in pending {
            self.dispatch.cancel_keyboard(seq);
        }
    }

    fn edit_displays(&mut self, asked: Asked, version: u64) {
        let due: Vec<_> = self
            .copies(asked)
            .iter()
            .filter(|c| {
                c.shown < version && c.editing.is_none() && (!c.retry || c.version < version)
            })
            .filter_map(|c| Some((c.place, c.message?, c.primary)))
            .collect();
        for (place, message_id, primary) in due {
            let Some((_, text, reply_markup)) = self.render_copy(asked) else {
                continue;
            };
            let op = Op::Edit {
                chat: place.chat,
                message_id,
                text,
                reply_markup,
                background: false,
            };
            let Ok(ticket) = self.reserve_dispatch(Some(place.chat), &op, true, false, false)
            else {
                continue;
            };
            self.handed += 1;
            let seq = self.handed;
            let step = self.display_step(asked);
            let Some(copy) = self
                .copies_mut(asked)
                .and_then(|v| v.iter_mut().find(|c| c.place == place))
            else {
                continue;
            };
            copy.editing = Some(seq);
            if copy.version != version {
                copy.failures = 0;
            }
            copy.step = step;
            copy.version = version;
            copy.retry = false;
            let work = match asked {
                Asked::Prompt(k) => {
                    if primary && let Some(p) = self.prompts.get_mut(k) {
                        p.edit = Edit::InFlight;
                    }
                    Work::PromptEdit(k)
                }
                Asked::Question(key) => {
                    if primary && let Some(q) = self.questions.get_mut(key) {
                        q.editing = true;
                    }
                    Work::QuestionEdit { key, version }
                }
            };
            self.dispatch.push(seq, work, op, Some(place), ticket);
        }
    }

    pub(super) fn display_edit_done(&mut self, asked: Asked, seq: u64, delivery: Option<Delivery>) {
        let Some(copy) = self
            .copies_mut(asked)
            .and_then(|v| v.iter_mut().find(|c| c.editing == Some(seq)))
        else {
            return;
        };
        copy.editing = None;
        let applied = matches!(&delivery, Some(Ok(_)))
            || delivery.as_ref().is_some_and(|d| {
                telegram_error(
                    d,
                    &[
                        "message is not modified",
                        "message to edit not found",
                        "message can't be edited",
                    ],
                )
            });
        if !applied {
            copy.failures += 1;
        }
        let limit = match asked {
            Asked::Prompt(_) => permissions::MAX_EDIT_ATTEMPTS,
            Asked::Question(_) => questions::MAX_EDIT_ATTEMPTS,
        };
        if applied {
            copy.shown_step = copy.step;
        }
        if applied || copy.failures >= limit {
            copy.shown = copy.version;
        } else {
            copy.retry = true;
        }
        if copy.primary {
            let (shown, retry, failures) = (copy.shown, copy.retry, copy.failures);
            match asked {
                Asked::Prompt(k) => self.on_prompt_edit_done(k, delivery),
                Asked::Question(k) => {
                    if let Some(q) = self.questions.get_mut(k) {
                        q.editing = false;
                        q.shown = shown;
                        q.retry = retry;
                        q.edit_failures = failures;
                    }
                }
            }
        }
    }

    pub(super) fn twin_display(&self, id: u64) -> Option<(Asked, u64)> {
        let find = |copies: &[DisplayCopy]| copies.iter().find(|c| c.twin == Some(id))?.sending;
        self.prompts
            .iter()
            .find_map(|(k, p)| Some((Asked::Prompt(k), find(&p.copies)?)))
            .or_else(|| {
                self.questions
                    .iter()
                    .find_map(|(k, q)| Some((Asked::Question(k), find(&q.copies)?)))
            })
    }

    pub(super) fn display_done(&mut self, asked: Asked, seq: u64, delivery: Option<&Delivery>) {
        let Some(copy) = self
            .copies_mut(asked)
            .and_then(|v| v.iter_mut().find(|c| c.sending == Some(seq)))
        else {
            return;
        };
        copy.sending = None;
        let (place, primary, version) = (copy.place, copy.primary, copy.version);
        let made = match delivery {
            Some(Ok(Outcome::Sent(m))) if m.message_id != 0 => Some(m.message_id),
            _ => None,
        };
        copy.message = made;
        if made.is_some() {
            copy.shown_step = copy.step;
            copy.shown = version;
        }
        let lost = primary && lost_in_private(place.chat, delivery);
        if made.is_none()
            && let Some(copies) = self.copies_mut(asked)
        {
            copies.retain(|c| c.place != place);
        }
        if primary {
            match asked {
                Asked::Prompt(k) => {
                    if let Some(id) = made {
                        self.prompts.delivered(k, id);
                    } else if let Some(p) = self.prompts.get_mut(k) {
                        p.sent = !lost;
                        p.place = None;
                        p.edit = Edit::Done;
                    }
                }
                Asked::Question(k) => {
                    if let Some(q) = self.questions.get_mut(k) {
                        q.sending = false;
                        q.message_id = made;
                        if made.is_some() {
                            q.shown = version;
                        } else if lost {
                            q.place = None;
                        }
                    }
                }
            }
        }
        if lost && self.waits_again(asked) {
            self.again.insert(
                seq,
                Lost {
                    asked,
                    chat: place.chat,
                    since: Instant::now(),
                },
            );
        } else if made.is_none()
            && self.copies(asked).is_empty()
            && !self.again.values().any(|l| l.asked == asked)
        {
            match asked {
                Asked::Prompt(k) => {
                    if self.prompts.get(k).is_some_and(|p| p.state == State::Open) {
                        warn!(
                            "permission prompt not delivered; it can be answered in the terminal"
                        );
                        self.finish(k, State::Expired);
                    }
                }
                Asked::Question(k) => self.end_question(k, questions::State::Expired),
            }
        }
        if made.is_some() {
            if self.moves_home(Some(place)) {
                self.move_asks_home(place);
            } else if let Some(primary) = self
                .copies(asked)
                .iter()
                .find(|c| c.primary)
                .and_then(DisplayCopy::key)
            {
                let links: Vec<_> = self
                    .copies(asked)
                    .iter()
                    .filter(|c| !c.primary)
                    .filter_map(|c| Some((c.key()?, c.place.thread)))
                    .collect();
                for (other, thread) in links {
                    self.mirror.link(primary, other, thread);
                }
            }
        }
        self.release_presses(seq, asked, place, made);
        if matches!(asked, Asked::Question(_)) {
            self.release_held();
        }
    }
}

impl Slots {
    // Standalone actors can consume controls pre-authorized by their caller.
    // The configured hub always has an owner; recheck the mutable allowlist.
    pub(super) fn interaction_sender(&self, sender: PrivateChat, chat: Chat) -> bool {
        !self.removed.contains(&sender)
            && (self.options.allowlist.first().is_none() || self.options.allowlist.allows(sender))
            && !matches!(chat, Chat::Private(user) if user!=sender)
    }

    fn accepts_press(&self, asked: Asked, input: &CallbackInput) -> bool {
        let Some(message) = input.message() else {
            return false;
        };
        if !self.interaction_sender(input.sender, message.chat) {
            return false;
        }
        // An inaccessible callback may lack the topic header. Only a known
        // physical message can supply it. A conflicting header never wins.
        self.copies(asked).iter().any(|c| {
            c.key() == Some(message)
                && input.topic().is_none_or(|p| p == c.place)
                && self.current_copy(asked, c.place)
        }) || self.moved.iter().any(|&(m, a, at, until, _)| {
            m == message
                && a == asked
                && input.topic() == Some(at)
                && Instant::now() < until
                && self.registry.slot_by_topic(at).is_none()
                && self.fallback_ended.contains(&at)
                && self
                    .session_of(a)
                    .and_then(|s| self.session_topic(s))
                    .is_some_and(|p| p.chat == Chat::Private(input.sender))
        })
    }

    pub(super) fn authorized_press(&self, input: &CallbackInput, question: bool) -> Option<Asked> {
        let message = input.message()?;
        let asked = if question {
            self.questions.by_message(message).map(Asked::Question)
        } else {
            self.prompts.by_message(message).map(Asked::Prompt)
        }
        .or_else(|| {
            self.moved
                .iter()
                .find(|(m, ..)| *m == message)
                .map(|(_, a, ..)| *a)
        })?;
        self.accepts_press(asked, input).then_some(asked)
    }

    pub(super) fn interaction_callback(&mut self, input: CallbackInput, question: bool) {
        if self.authorized_press(&input, question).is_some() {
            let answer = self.press(&input);
            self.press_answer(input, answer);
            return;
        }
        if let (Some(message), Some(data)) = (input.message(), input.data.as_deref())
            && self.interaction_sender(input.sender, message.chat)
            && self.early.len() < MAX_HELD
            && input.query_id.len() <= 256
        {
            let mut candidates = Vec::new();
            if let Some((id, _, _)) = questions::parse_callback(data) {
                for (k, q) in self.questions.iter() {
                    if q.is_open() && q.id == id {
                        candidates.push(Asked::Question(k));
                    }
                }
            } else if let Some((_, id)) = permissions::parse_callback(data) {
                for (k, p) in self.prompts.iter() {
                    if p.state == State::Open && p.request_id == id {
                        candidates.push(Asked::Prompt(k));
                    }
                }
            }
            let mut seqs = candidates
                .into_iter()
                .flat_map(|a| self.copies(a))
                .filter(|c| {
                    c.place.chat == message.chat && input.topic().is_none_or(|p| p == c.place)
                })
                .filter_map(|c| c.sending);
            if let (Some(seq), None) = (seqs.next(), seqs.next()) {
                self.early.push_back(Early {
                    seq,
                    other_text: None,
                    until: Instant::now() + PRESS_WAIT,
                    input,
                });
                return;
            }
        }
        self.press_answer(
            input,
            Some(if question {
                questions::ANSWER_STALE
            } else {
                permissions::ANSWER_EXPIRED
            }),
        );
    }

    fn press_answer(&mut self, input: CallbackInput, text: Option<&str>) {
        self.hand_off(
            Work::Query(input.chat.into()),
            Op::AnswerCallback {
                query_id: input.query_id,
                text: text.map(str::to_owned),
            },
        );
    }

    // Preserve Other → free text → next button in arrival order while
    // Telegram has not returned the id. Never replay that text as input.
    pub(super) fn hold_other_text(&mut self, input: &Inbound) -> bool {
        if input.forwarded || input.reply_to.is_some() {
            return false;
        }
        let Some(text) = input.control_text() else {
            return false;
        };
        let Some(early) = self
            .early
            .iter_mut()
            .rev()
            .find(|e| e.input.topic() == Some(input.place()) && e.input.sender == input.sender)
        else {
            return false;
        };
        if early.other_text.is_some()
            || !matches!(
                early
                    .input
                    .data
                    .as_deref()
                    .and_then(questions::parse_callback),
                Some((_, _, questions::Press::Other))
            )
        {
            return false;
        }
        early.other_text = Some(cut(text, transcript::TELEGRAM_TEXT_LIMIT));
        true
    }

    fn release_presses(&mut self, seq: u64, asked: Asked, place: Place, made: Option<i64>) {
        for early in std::mem::take(&mut self.early) {
            if early.seq != seq {
                self.early.push_back(early);
                continue;
            }
            let input = early.input;
            let answer = if Instant::now() < early.until
                && input.message() == made.map(|id| MessageKey::new(place.chat, id))
                && self.accepts_press(asked, &input)
            {
                let answer = self.press(&input);
                if answer == Some(questions::ANSWER_TYPE)
                    && let Some(text) = early.other_text
                {
                    self.answer_question(place, made, &text);
                }
                answer
            } else {
                Some(permissions::ANSWER_EXPIRED)
            };
            self.press_answer(input, answer);
        }
    }

    pub(super) fn expire_presses(&mut self, now: Instant) {
        while self.early.front().is_some_and(|e| e.until <= now) {
            if let Some(early) = self.early.pop_front() {
                self.press_answer(early.input, Some(permissions::ANSWER_EXPIRED));
            }
        }
        self.moved.retain(|(_, _, _, until, _)| *until > now);
    }

    pub(super) fn remember_question(&mut self, key: u64) {
        if let Some(q) = self.questions.get(key) {
            for m in q.copies.iter().filter_map(DisplayCopy::key) {
                if self.old_questions.len() >= permissions::MAX_PROMPTS {
                    self.old_questions.pop_front();
                }
                self.old_questions.push_back(m);
            }
        }
    }

    pub(super) fn forget_displays(&mut self, chat: Chat, topic: Option<Place>) {
        let remove = |place: Place| place.chat == chat && topic.is_none_or(|at| at == place);
        self.held.retain(|input| !remove(input.place()));
        let asks: Vec<_> = self
            .prompts
            .iter()
            .map(|(k, _)| Asked::Prompt(k))
            .chain(self.questions.iter().map(|(k, _)| Asked::Question(k)))
            .collect();
        for asked in asks {
            let mut forget = Vec::new();
            if let Some(copies) = self.copies_mut(asked) {
                copies.retain(|c| {
                    if !remove(c.place) {
                        return true;
                    }
                    if let Some(m) = c.key() {
                        forget.push(m);
                    }
                    false
                });
            }
            match asked {
                Asked::Prompt(k) => {
                    if let Some(p) = self.prompts.get_mut(k)
                        && p.place.is_some_and(remove)
                    {
                        p.place = None;
                        p.message_id = None;
                        p.edit = Edit::Done;
                    }
                }
                Asked::Question(k) => {
                    if let Some(q) = self.questions.get_mut(k) {
                        if q.typing_at.is_some_and(remove) {
                            q.typing_at = None;
                            q.typing = false;
                        }
                        if q.place.is_some_and(remove) {
                            q.sending = false;
                            q.editing = false;
                            q.message_id = None;
                        }
                    }
                }
            }
            if let Asked::Question(_) = asked {
                for m in forget {
                    if self.old_questions.len() >= permissions::MAX_PROMPTS {
                        self.old_questions.pop_front();
                    }
                    self.old_questions.push_back(m);
                }
            }
        }
    }
}
