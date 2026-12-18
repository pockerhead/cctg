//! Native Codex sessions use the same slots, authorization, delivery and
//! prompt books as Claude. Their lifetime is tied to an authenticated link,
//! not to a PID in a Claude process snapshot.

use super::*;
use crate::wire::{CodexAction, CodexEvent, Register, codex_thread};

const RECONNECT_GRACE: Duration = Duration::from_secs(60);

/// Preserve input metadata on slash commands. A queued input does not
/// become current until the app-server consumes it.
pub(super) fn command(
    session: &str,
    command_id: u64,
    text: String,
    origin: Option<AnswerOrigin>,
) -> HubMsg {
    let (verb, content) = text.split_once(char::is_whitespace).unwrap_or((&text, ""));
    let action = match (verb, content.trim().is_empty()) {
        ("/queue", false) => Some(CodexAction::Queue),
        ("/steer", false) => Some(CodexAction::Steer),
        ("/review", _) => Some(CodexAction::Review),
        _ => None,
    };
    if codex_thread(session).is_some()
        && let Some(action) = action
    {
        let mut meta = BTreeMap::new();
        if let Some(AnswerOrigin { place, id }) = origin {
            meta.insert("place".into(), place.chat.label().into());
            meta.insert("message_id".into(), id.to_string());
            if let Some(thread) = place.thread {
                meta.insert("thread_id".into(), thread.to_string());
            }
        }
        return HubMsg::CodexInput {
            command_id,
            action,
            content: content.trim().to_owned(),
            meta,
        };
    }
    HubMsg::ConsoleCommand { command_id, text }
}

#[derive(Default)]
pub(super) struct Sessions {
    offline: HashMap<String, Instant>,
    preview: HashMap<String, String>,
    turns: HashMap<String, String>,
    asks: HashMap<(u64, u64), tokio::task::JoinHandle<()>>,
}

impl Sessions {
    pub(super) fn restoring(registry: &Registry, now: Instant) -> Self {
        let offline = registry
            .sessions
            .iter()
            .filter(|(_, s)| !s.ended && s.codex.is_some())
            .map(|(id, _)| (id.clone(), now + RECONNECT_GRACE))
            .collect();
        Self {
            offline,
            ..Default::default()
        }
    }

    pub(super) fn deadline(&self, deadline: Instant) -> Instant {
        self.offline.values().copied().fold(deadline, Instant::min)
    }

    pub(super) fn cancel_connection(&mut self, conn: u64) {
        self.asks.retain(|(owner, _), task| {
            if *owner == conn {
                task.abort();
                return false;
            }
            !task.is_finished()
        });
    }

    pub(super) fn disconnected(&mut self, session: &str) {
        self.preview.remove(session);
        self.offline
            .insert(session.to_owned(), Instant::now() + RECONNECT_GRACE);
    }

    pub(super) fn late_stop(&self, post: &HookPost) -> bool {
        matches!(&post.event, HookEvent::Stop { prompt_id: Some(id), .. }
            if self.turns.get(&post.session_id).is_some_and(|active| active != id))
    }

    pub(super) fn clear(&mut self, session: &str) {
        self.turns.remove(session);
        self.preview.remove(session);
        self.offline.remove(session);
    }

    pub(super) fn add_preview(&self, session: &str, text: &mut String) {
        if let Some(preview) = self.preview.get(session) {
            let room =
                transcript::TELEGRAM_TEXT_LIMIT.saturating_sub(transcript::telegram_len(text) + 2);
            if room > 20 {
                text.push_str("\n\n");
                text.push_str(&cut(preview, room));
            }
        }
    }
}

impl Slots {
    pub(super) fn register_codex(
        &mut self,
        conn: u64,
        register: Register,
        instance: u64,
        replay: Vec<crate::wire::EventId>,
        to_agent: mpsc::Sender<HubMsg>,
        cancelled_files: CancelledFiles,
    ) {
        let id = &register.session_id;
        if codex_thread(id).is_none() || register.claude_pid.is_some() {
            return;
        }
        let previous = self.registry.sessions.get(id);
        if let Some(other) = previous {
            let Some((enrolled, _)) = &other.codex else {
                return;
            };
            if other.host != register.host || enrolled != &register.enrolled {
                warn!(conn, "Codex thread belongs to another device");
                return;
            }
        }
        let same_instance =
            previous.is_some_and(|s| s.codex.as_ref().is_some_and(|(_, run)| *run == instance));
        let same = same_instance && previous.is_some_and(|s| !s.ended);
        if !same {
            // A new connection cannot offer arbitrary old results. Require
            // the previous generation, an exact pending event id and a slot
            // which has not been taken over by another session.
            let recovery = previous.and_then(|entry| {
                let (_, old) = entry.codex.as_ref()?;
                let slot = entry.slot?;
                if *old == instance
                    || replay.is_empty()
                    || self.registry.slot(slot)?.current_session.as_deref() != Some(id)
                {
                    return None;
                }
                Some(crate::hub::registry::CodexRecovery {
                    instance: *old,
                    slot,
                    audience: entry.codex_audience.clone()?,
                    events: replay,
                    until_ms: crate::wire::wall_ms()
                        .saturating_add(crate::wire::TURN_REPLAY_WINDOW.as_millis() as u64),
                })
            });
            let source = if previous.is_some() {
                "resume"
            } else {
                "startup"
            };
            let mut start = HookPost::new(
                register.host.clone(),
                id.clone(),
                register.cwd.clone(),
                format!("codex://{instance}"),
                HookEvent::SessionStart {
                    source: Some(source.into()),
                    claude_pid: None,
                    parent_claude_pid: None,
                },
            );
            start.enrolled.clone_from(&register.enrolled);
            start.attended = true;
            self.on_hook(&start);
            let Some(entry) = self.registry.sessions.get_mut(id) else {
                return;
            };
            entry.codex = Some((register.enrolled.clone(), instance));
            entry.codex_recovery = recovery.filter(|old| entry.slot == Some(old.slot));
            if !same_instance {
                entry.codex_audience = None;
                entry.local_requests.clear();
            }
            entry.codex_children.clear();
            entry.alert_reply = None;
            // A new adapter has a new live feed. History is still available
            // via thread/turns/list, but must never be broadcast on resume.
            entry.stream = Some(crate::hub::registry::Stream {
                offset: Some(0),
                ..Default::default()
            });
            if let Some(live) = self.streams.get_mut(id) {
                live.reset();
            }
            self.stream_views.remove(id);
            self.activity.remove(id);
            self.background.remove(id);
            self.remember_codex_destinations(id, None);
            self.registry.dirty = true;
        }
        let versions = register
            .client
            .as_ref()
            .and_then(|c| c.codex_updates.clone());
        self.codex.clear(id);
        self.on_agent(AgentEvent::Registered {
            conn,
            register,
            to_agent,
            cancelled_files,
        });
        if let Some(versions) = versions
            && let Some(bound) = self.conns.get_mut(&conn)
        {
            bound.versions = Some(Box::new(codex_updates::Link::new(*versions, &self.options)));
        }
    }

    pub(super) fn first_codex_destination(&mut self, slot: SlotId) {
        let Some(id) = self
            .registry
            .slot(slot)
            .and_then(|s| s.current_session.as_ref())
        else {
            return;
        };
        if self.registry.sessions.get(id).is_some_and(|s| {
            s.codex.is_some() && !s.ended && s.agent.is_some() && s.codex_audience.is_none()
        }) {
            self.remember_codex_destinations(&id.clone(), None);
        }
    }

    fn remember_codex_destinations(&mut self, session: &str, turn: Option<&str>) {
        let Some(slot) = self.current_slot(session) else {
            return;
        };
        let primary = self.registry.place(slot);
        if primary.is_none() && !self.registry.groups_only() {
            return;
        }
        let places: Vec<_> = primary
            .into_iter()
            .chain(self.registry.mirrors(slot))
            .collect();
        if let Some(entry) = self.registry.sessions.get_mut(session) {
            let audience =
                entry
                    .codex_audience
                    .get_or_insert_with(|| crate::hub::registry::CodexAudience {
                        offline: places.clone(),
                        turns: Vec::new(),
                    });
            if let Some(turn) =
                turn.filter(|s| !s.is_empty() && s.len() <= crate::wire::MAX_PROMPT_ID)
            {
                audience.remember(turn, places);
            }
            self.registry.dirty = true;
        }
    }

    /// Every answer is restricted to the audience of its turn, including
    /// same-link retries. Only an announced id may cross an adapter restart.
    pub(super) fn codex_stop_destinations(&self, post: &HookPost) -> Option<Vec<Place>> {
        let entry = self.registry.sessions.get(&post.session_id)?;
        let (enrolled, _) = entry.codex.as_ref()?;
        let HookEvent::Stop {
            prompt_id: Some(turn),
            last_assistant_message: Some(_),
            ..
        } = &post.event
        else {
            return None;
        };
        if turn.is_empty() || turn.len() > crate::wire::MAX_PROMPT_ID {
            return None;
        }
        if self.current_codex_stop(post) {
            // Same-instance replays are subject to exactly the same fence.
            self.current_slot(&post.session_id)?;
            return Some(
                entry
                    .codex_audience
                    .as_ref()
                    .map(|a| a.for_turn(turn))
                    .unwrap_or_default(),
            );
        }
        let old = entry.codex_recovery.as_ref()?;
        if entry.host != post.host
            || enrolled != &post.enrolled
            || self.current_slot(&post.session_id)? != old.slot
            || post.transcript_path != format!("codex://{}", old.instance)
            || crate::wire::wall_ms() >= old.until_ms
            || !old.events.contains(&post.event_id)
        {
            return None;
        }
        Some(old.audience.for_turn(turn))
    }

    pub(super) fn current_codex_stop(&self, post: &HookPost) -> bool {
        if codex_thread(&post.session_id).is_none() {
            return true;
        }
        matches!(post.event, HookEvent::Stop { .. })
            && self
                .registry
                .sessions
                .get(&post.session_id)
                .is_some_and(|entry| {
                    entry.host == post.host
                        && !entry.ended
                        && entry.transcript_path == post.transcript_path
                        && entry
                            .codex
                            .as_ref()
                            .is_some_and(|(enrolled, _)| enrolled == &post.enrolled)
                })
    }

    fn codex_request_source(
        &self,
        session: &str,
        source: Option<&str>,
    ) -> Option<(Option<AnswerOrigin>, Option<String>)> {
        let Some(child) = source.filter(|s| Some(*s) != codex_thread(session)) else {
            return Some((self.alert_origin(session), None));
        };
        let origin = *self
            .registry
            .sessions
            .get(session)?
            .codex_children
            .get(child)?;
        Some((
            origin.map(|(place, id)| AnswerOrigin { place, id }),
            Some(format!("Субагент {}", short(child))),
        ))
    }

    // Only the native root adapter constructs this request. A permission
    // hook, a child label or an MCP preview cannot use the owner's grant.
    fn codex_file_consent(&self, conn: u64, session: &str, request: &CodexEvent) -> bool {
        let CodexEvent::Permission {
            source_thread: Some(source),
            tool,
            description,
            preview,
            ..
        } = request
        else {
            return false;
        };
        if tool != crate::wire::CODEX_FILE_TOOL
            || !description.is_empty()
            || codex_thread(session) != Some(source.as_str())
            || !self.registry.groups_only()
            || !self.conns.get(&conn).is_some_and(|link| link.files)
        {
            return false;
        }
        let Some(slot) = self.current_slot(session) else {
            return false;
        };
        let Some(owner) = self.permission_owner(conn) else {
            return false;
        };
        if !self.options.allowlist.is_owner(owner.expose())
            || !self.panel_owner(slot, owner)
            || !self
                .registry
                .person(owner)
                .is_some_and(|p| p.settings.codex_files)
            || self.registry.place(slot).is_none()
        {
            return false;
        }
        // v1 carries the arguments as a JSON preview. The adapter still
        // checks the actual file against its workspace before reading it.
        let Ok(args) = serde_json::from_str::<serde_json::Value>(preview) else {
            return false;
        };
        args.as_object().is_some_and(|fields| {
            fields
                .keys()
                .all(|k| matches!(k.as_str(), "path" | "paths" | "caption"))
        }) && crate::channel::FileCall::parse(&serde_json::Value::Null, Some(&args)).is_ok()
    }

    pub(super) fn codex_event(&mut self, conn: u64, session: &str, event: CodexEvent) {
        let Some(entry) = self.registry.sessions.get(session) else {
            return;
        };
        if entry.ended || entry.codex.is_none() || entry.agent != Some(conn) {
            return;
        }
        if self.registry.groups_only()
            && let CodexEvent::Permission { id, .. } | CodexEvent::Questions { id, .. } = &event
        {
            if entry.local_requests.contains(id) {
                return;
            }
            if self.local_only(session) {
                let entry = self
                    .registry
                    .sessions
                    .get_mut(session)
                    .expect("checked above");
                if entry.local_requests.len() < 64 {
                    entry.local_requests.push(*id);
                    self.registry.dirty = true;
                }
                return;
            }
        }
        let file_consent = self.codex_file_consent(conn, session, &event);
        match event {
            CodexEvent::UpdateResult { request_id, state } => {
                self.version_answer(conn, request_id, state)
            }
            CodexEvent::Input { turn, receipt } => {
                if self.codex.turns.get(session) != Some(&turn) {
                    return;
                }
                let target = match receipt {
                    Some(
                        ref item @ StreamItem::Channel {
                            prompt_id: Some(ref id),
                            ..
                        },
                    ) if id == &turn => self.origins.get_mut(session).and_then(|b| b.channel(item)),
                    None => None,
                    _ => return,
                };
                if let Some(entry) = self.registry.sessions.get_mut(session) {
                    entry.alert_reply = target.map(|o| (o.place, o.id));
                    self.registry.dirty = true;
                }
            }
            CodexEvent::Title { title } => self.registry.set_title(session, &cut(&title, 140)),
            CodexEvent::Preview { text } => {
                if text.is_empty() {
                    self.codex.preview.remove(session);
                } else {
                    self.codex.preview.insert(session.into(), cut(&text, 1024));
                }
            }
            CodexEvent::Permission {
                id,
                source_thread,
                tool,
                description,
                preview,
            } => {
                let Some((origin, child)) =
                    self.codex_request_source(session, source_thread.as_deref())
                else {
                    return;
                };
                if !self.codex_can_ask(conn, id) {
                    return;
                }
                let link = &self.conns[&conn];
                let post = PermissionPost {
                    v: crate::wire::VERSION,
                    host: link.host.clone(),
                    session_id: session.into(),
                    tool_name: if let Some(label) = child {
                        format!("{label} · {tool}")
                    } else {
                        tool
                    },
                    description,
                    input_preview: preview,
                };
                let tx = link.to_agent.clone();
                let (answer, rx) = tokio::sync::oneshot::channel();
                if file_consent {
                    let _ = answer.send(Some(Behavior::Allow));
                } else {
                    self.on_permission_ask_at(PermissionAsk { post, answer }, origin);
                }
                self.codex.asks.insert(
                    (conn, id),
                    tokio::spawn(async move {
                        let behavior = rx.await.ok().flatten();
                        let _ = tx
                            .send(HubMsg::CodexDecision {
                                id,
                                behavior,
                                answers: None,
                            })
                            .await;
                    }),
                );
            }
            CodexEvent::Questions {
                id,
                source_thread,
                mut questions,
            } => {
                let Some((origin, child)) =
                    self.codex_request_source(session, source_thread.as_deref())
                else {
                    return;
                };
                if !self.codex_can_ask(conn, id)
                    || !(1..=crate::wire::MAX_QUESTIONS).contains(&questions.len())
                    || questions.iter().any(|q| {
                        q.question.trim().is_empty() || q.options.len() > crate::wire::MAX_OPTIONS
                    })
                {
                    return;
                }
                let link = &self.conns[&conn];
                if let Some(label) = child {
                    for question in &mut questions {
                        question.header = format!("{label} · {}", question.header);
                    }
                }
                let post = crate::wire::QuestionPost {
                    v: crate::wire::VERSION,
                    host: link.host.clone(),
                    session_id: session.into(),
                    questions,
                };
                let tx = link.to_agent.clone();
                let (answer, rx) = tokio::sync::oneshot::channel();
                self.on_question_ask_at(QuestionAsk { post, answer }, origin);
                self.codex.asks.insert(
                    (conn, id),
                    tokio::spawn(async move {
                        let answers = rx.await.ok().flatten();
                        let _ = tx
                            .send(HubMsg::CodexDecision {
                                id,
                                behavior: None,
                                answers,
                            })
                            .await;
                    }),
                );
            }
            CodexEvent::Resolved { id } => {
                if let Some(entry) = self.registry.sessions.get_mut(session)
                    && entry.local_requests.contains(&id)
                {
                    entry.local_requests.retain(|key| *key != id);
                    self.registry.dirty = true;
                }
                if let Some(task) = self.codex.asks.remove(&(conn, id)) {
                    task.abort();
                }
            }
            CodexEvent::Agents { active } => {
                if active.len() > 64 || !active.iter().all(|id| crate::wire::is_thread_id(id)) {
                    return;
                }
                let gone: Vec<_> = entry
                    .codex_children
                    .keys()
                    .filter(|id| !active.contains(*id))
                    .cloned()
                    .collect();
                for agent in gone {
                    self.codex_event(
                        conn,
                        session,
                        CodexEvent::Activity {
                            event: HookEvent::SubagentStop {
                                agent_transcript_path: Some(format!("codex://{agent}")),
                                agent_id: agent,
                                agent_type: "Codex".into(),
                                last_assistant_message: None,
                                background: None,
                            },
                        },
                    );
                }
            }
            CodexEvent::Shells { tasks } => {
                self.background
                    .entry(session.into())
                    .or_default()
                    .shell_snapshot(&tasks, Instant::now());
            }
            CodexEvent::Activity { event } => {
                match &event {
                    // The authenticated registration owns the session. Text
                    // answers use the durable Stop HTTP admission path.
                    HookEvent::SessionStart { source, .. }
                        if source.as_deref() == Some("compact") =>
                    {
                        self.compact_ended(session);
                        return;
                    }
                    HookEvent::SessionStart { .. }
                    | HookEvent::SessionEnd { .. }
                    | HookEvent::Stop {
                        last_assistant_message: Some(_),
                        ..
                    } => return,
                    HookEvent::UserPromptSubmit {
                        prompt_id: Some(id),
                    } => {
                        self.remember_codex_destinations(session, Some(id));
                        self.codex.turns.insert(session.to_owned(), id.clone());
                        self.codex.preview.remove(session);
                    }
                    HookEvent::SubagentStart { agent_id, .. } => {
                        if !crate::wire::is_thread_id(agent_id) {
                            return;
                        }
                        if let Some(entry) = self.registry.sessions.get_mut(session)
                            && entry.codex_children.len() < 64
                            && !entry.codex_children.contains_key(agent_id)
                        {
                            entry
                                .codex_children
                                .insert(agent_id.clone(), entry.alert_reply);
                            self.registry.dirty = true;
                        }
                    }
                    HookEvent::SubagentStop { agent_id, .. } => {
                        if let Some(entry) = self.registry.sessions.get_mut(session)
                            && entry.codex_children.remove(agent_id).is_some()
                        {
                            self.registry.dirty = true;
                        }
                    }
                    HookEvent::Stop { .. } => {
                        self.codex.preview.remove(session);
                    }
                    _ => {}
                }
                let mut post = HookPost::new(
                    self.conns[&conn].host.clone(),
                    session.to_owned(),
                    String::new(),
                    String::new(),
                    event,
                );
                post.enrolled.clone_from(&self.conns[&conn].enrolled);
                self.on_hook(&post);
            }
            CodexEvent::Closed => self.end_codex(session),
        }
    }

    fn codex_can_ask(&mut self, conn: u64, id: u64) -> bool {
        self.codex.asks.retain(|_, task| !task.is_finished());
        !self.codex.asks.contains_key(&(conn, id)) && self.codex.asks.len() < MAX_PERMISSION_WAITS
    }

    fn end_codex(&mut self, session: &str) {
        self.codex.clear(session);
        let Some(entry) = self.registry.sessions.get(session) else {
            return;
        };
        if entry.codex.is_none() || entry.ended {
            return;
        }
        let post = HookPost::new(
            entry.host.clone(),
            session.to_owned(),
            String::new(),
            String::new(),
            HookEvent::SessionEnd {
                reason: Some("closed".into()),
                claude_pid: None,
            },
        );
        self.on_hook(&post);
    }

    pub(super) fn expire_codex(&mut self) {
        let now = Instant::now();
        let gone: Vec<_> = self
            .codex
            .offline
            .iter()
            .filter(|(_, until)| now >= **until)
            .map(|(session, _)| session.clone())
            .collect();
        for session in gone {
            self.end_codex(&session);
        }
    }
}
