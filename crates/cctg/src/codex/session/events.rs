//! Project the app-server's ordered events. A command in flight is a tool;
//! only the background terminal RPC can promote it to a background process.

use super::*;

/// Only accept deltas belonging to the currently visible item. A completed
/// item can be hidden even though its initial notification was visible.
#[derive(Default)]
pub(super) struct Preview {
    item: Option<String>,
    pub text: String,
}

impl Preview {
    pub fn clear(&mut self) {
        self.item = None;
        self.text.clear();
    }

    fn observe(&mut self, id: &str, item: &Value, completed: bool) {
        if completed && self.item.as_deref() != Some(id) {
            return;
        }
        self.clear();
        if !completed && items::visible(item) {
            self.item = Some(id.to_owned());
        }
    }

    fn delta(&mut self, params: &Value) {
        if let Some(id) = &self.item
            && params["itemId"] == *id
            && let Some(text) = params["delta"].as_str()
        {
            preview(&mut self.text, text);
        }
    }
}

/// Check before slicing the rolling window, including markers split
/// between deltas. Once redacted, suppress the rest of this item.
fn preview(text: &mut String, delta: &str) {
    if text == "[redacted]" {
        return;
    }
    text.push_str(delta);
    if items::tool_text(text) != text {
        *text = "[redacted]".into();
    } else if text.len() > 4096 {
        let start = text.ceil_char_boundary(text.len() - 3072);
        text.drain(..start);
    }
}

/// A path-only or truncated change is insufficient for a remote decision.
fn patch(changes: &Value) -> Option<String> {
    let changes = changes.as_array()?;
    if changes.is_empty() || changes.len() > 64 {
        return None;
    }
    let mut out = String::new();
    for change in changes {
        let diff = change["diff"].as_str().filter(|s| !s.is_empty())?;
        let path = change["path"].as_str()?;
        let kind = change["kind"]["type"].as_str()?;
        if path.chars().any(char::is_control) || diff.len() + path.len() > 8192 {
            return None;
        }
        out.push_str(&format!("{kind} {path}"));
        if let Some(to) = change["kind"]["move_path"].as_str() {
            if to.chars().any(char::is_control) {
                return None;
            }
            out.push_str(&format!(" → {to}"));
        }
        out.push_str(&format!("\n{diff}\n"));
        if transcript::telegram_len(&out) > 3500 {
            return None;
        }
    }
    Some(out)
}

impl Runtime {
    pub(super) async fn event(&mut self, frame: Value) {
        let p = &frame["params"];
        let method = frame["method"].as_str().unwrap_or_default();
        if !frame["id"].is_null() {
            let item = p["itemId"].as_str().unwrap_or_default();
            let child = p["threadId"].as_str().filter(|id| !self.rpc.is_root(id));
            // Child turns are not parent turns. The app-server must confirm
            // both parent fields before forwarding a decision, and a child's
            // dynamic tool cannot use the parent workspace's file sender.
            let ask = if let Some(agent) = child {
                if method != "item/tool/call"
                    && self.agents.contains_key(agent)
                    && self.rpc.active_child(agent).await
                {
                    let diff = if method == "item/fileChange/requestApproval" {
                        self.child_patch(agent, p).await
                    } else {
                        None
                    };
                    self.pending.register(&frame, diff.as_deref())
                } else {
                    None
                }
            } else {
                self.pending
                    .register(&frame, self.patches.get(item).map(String::as_str))
            };
            if let Some(ask) = ask {
                self.send(ask).await;
            } else if method == "item/tool/call" && file_tools::ours(p) {
                self.rpc
                    .answer(
                        frame["id"].clone(),
                        file_tools::result("Invalid or unsafe file request", false),
                    )
                    .await;
            } else if self.rpc.headless {
                self.rpc
                    .respond(
                        frame["id"].clone(),
                        super::super::interactions::unavailable(&frame),
                    )
                    .await;
                self.journal.notice(
                    "Запрос отклонён. Для безопасного ответа нужен локальный Codex.",
                    NoticeKind::Service,
                );
            } else {
                self.journal.notice(
                    "Этот запрос Codex нужно проверить в терминале.",
                    NoticeKind::Service,
                );
            }
            return;
        }
        // A cancelled child may have no further activity on the parent
        // stream. Its terminal notification can retire only its own block.
        if matches!(method, "thread/closed" | "turn/completed")
            && let Some(source) = p["threadId"].as_str().filter(|id| !self.rpc.is_root(id))
        {
            self.agent_end(source, None).await;
            return;
        }
        let turn = p["turn"]["id"]
            .as_str()
            .or_else(|| p["turnId"].as_str())
            .unwrap_or_default();
        match method {
            "serverRequest/resolved" => {
                if let Some(event) = self.pending.resolve(&p["requestId"]) {
                    self.send(event).await;
                }
            }
            "turn/started" if self.reviewing.is_none() => self.begin(turn).await,
            "turn/completed" if !turn.is_empty() => self.complete(turn, &p["turn"]).await,
            "item/started" | "item/completed" => {
                if p["item"]["type"] == "enteredReviewMode"
                    && !turn.is_empty()
                    && self.reviewing.is_none()
                    && self.active.as_deref().is_none_or(|id| id == turn)
                {
                    self.begin(turn).await;
                    if self.active.as_deref() == Some(turn) {
                        self.reviewing = Some(Review {
                            turn: turn.to_owned(),
                            meta: None,
                        });
                    }
                }
                self.item(turn, &p["item"], method == "item/completed")
                    .await
            }
            "item/agentMessage/delta" | "item/plan/delta"
                if self.active.as_deref() == Some(turn) =>
            {
                self.preview.delta(p);
            }
            "item/fileChange/patchUpdated" => {
                if let Some(id) = p["itemId"].as_str() {
                    self.patches.remove(id);
                    if self.patches.len() < 32
                        && let Some(diff) = patch(&p["changes"])
                    {
                        self.patches.insert(id.into(), diff);
                    }
                }
            }
            "thread/status/changed" if self.awaiting_rollout => self.join_first_turn().await,
            "thread/name/updated" => {
                if let Some(title) = p["threadName"]
                    .as_str()
                    .map(items::tool_text)
                    .and_then(crate::background::clean_label)
                {
                    self.journal.title = Some(title.clone());
                    self.send(CodexEvent::Title { title }).await;
                }
            }
            "thread/settings/updated" => {
                self.settings.update(&p["threadSettings"]);
                self.metrics().await;
            }
            "thread/tokenUsage/updated" => {
                self.settings.tokens(&p["tokenUsage"]);
                self.metrics().await;
            }
            "account/rateLimits/updated" => {
                self.settings.rate_limits(&p["rateLimits"]);
                self.metrics().await;
            }
            "thread/compacted" => self.compacted().await,
            "error" if p["willRetry"] == true && self.active.as_deref() == Some(turn) => {
                self.preview.clear();
                self.preview.text = "Codex повторяет запрос после ошибки соединения.".into();
            }
            _ => {}
        }
    }

    async fn child_patch(&self, agent: &str, params: &Value) -> Option<String> {
        let history = self.rpc.history(agent, &self.path, true).await?;
        let turn = history["data"]
            .as_array()?
            .iter()
            .find(|t| t["id"] == params["turnId"] && t["status"] == "inProgress")?;
        let item = turn["items"]
            .as_array()?
            .iter()
            .find(|item| item["type"] == "fileChange" && item["id"] == params["itemId"])?;
        patch(&item["changes"])
    }

    async fn compacted(&self) {
        self.activity(HookEvent::SessionStart {
            source: Some("compact".into()),
            claude_pid: None,
            parent_claude_pid: None,
        })
        .await;
    }

    pub(super) async fn item(&mut self, turn: &str, item: &Value, completed: bool) {
        let Some(id) = item["id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= transcript::ID_LIMIT)
        else {
            return;
        };
        let kind = item["type"].as_str().unwrap_or_default();
        if (self.recent_turns.iter().any(|t| t == turn)
            || self.active.as_deref().is_some_and(|active| active != turn))
            && !matches!(
                kind,
                "commandExecution" | "subAgentActivity" | "collabAgentToolCall"
            )
        {
            return;
        }
        let seen = |done| {
            self.recent_items
                .iter()
                .any(|(t, key, end)| t == turn && key == id && *end == done)
        };
        if seen(true) || (!completed && seen(false)) {
            return;
        }
        let started = seen(false);
        if self.recent_items.len() == 2048 {
            self.recent_items.pop_front();
        }
        self.recent_items
            .push_back((turn.to_owned(), id.to_owned(), completed));
        if kind == "commandExecution" && (item["processId"].is_string() || completed) {
            self.poll_shells = true;
        }
        if kind == "fileChange" {
            if completed {
                self.patches.remove(id);
            } else if self.patches.len() < 32
                && let Some(diff) = patch(&item["changes"])
            {
                self.patches.insert(id.into(), diff);
            }
        }
        if kind == "contextCompaction" {
            if completed {
                self.compacted().await;
            } else {
                self.activity(HookEvent::PreCompact { trigger: None }).await;
            }
        }
        if kind == "subAgentActivity" || (kind == "collabAgentToolCall" && completed) {
            self.collaboration(id, item).await;
        }
        if matches!(kind, "agentMessage" | "plan") {
            self.preview.observe(id, item, completed);
            if !items::visible(item) {
                self.send_preview().await;
            }
        }
        for mut body in items::project(item, completed) {
            let event = match &body {
                ItemBody::ToolCall { id, title, .. } if !started => {
                    let line = limit(title, 512);
                    if !completed {
                        self.tools.insert(id.clone(), line.clone());
                        self.activity(HookEvent::ToolStart {
                            tool_use_id: id.clone(),
                            line: line.clone(),
                        })
                        .await;
                    }
                    Some(StreamItem::Call {
                        id: id.clone(),
                        line,
                    })
                }
                ItemBody::ToolUpdate {
                    id, failed, output, ..
                } if completed => {
                    self.tools.remove(id);
                    self.activity(HookEvent::ToolEnd {
                        tool_use_id: id.clone(),
                        background: None,
                    })
                    .await;
                    Some(StreamItem::Result {
                        id: id.clone(),
                        error: failed.then(|| limit(output, 512)),
                    })
                }
                ItemBody::UserMessage { .. } if completed => {
                    // Inline reviews do not echo a clientUserMessageId.
                    // Bind the first untagged input of this review only.
                    if let Some(meta) = self.reviewing.as_mut().and_then(|r| r.receipt(turn, item))
                    {
                        journal::user_event(&mut body, Some(&meta), turn)
                    } else {
                        let meta = item["clientId"].as_str().and_then(|client| {
                            let pos = self.inputs.iter().position(|(id, _)| id == client)?;
                            self.inputs.remove(pos).map(|(_, m)| m)
                        });
                        self.input_source(&mut body, meta.as_ref(), turn).await
                    }
                }
                ItemBody::AgentText { text, answer } if completed => {
                    if *answer == Some(false) {
                        Some(StreamItem::Note {
                            text: limit(text, crate::tail::MAX_ITEM_TEXT),
                        })
                    } else {
                        // Only the confirmed final text is published as the
                        // turn answer. The preview never becomes a second post.
                        self.last = Some((turn.into(), text.clone()));
                        None
                    }
                }
                ItemBody::Thought { text } if completed => Some(StreamItem::Thinking {
                    text: limit(text, transcript::THINKING_LIMIT),
                }),
                ItemBody::Notice {
                    kind: NoticeKind::Output,
                    text,
                } if completed => Some(StreamItem::Note {
                    text: limit(text, crate::tail::MAX_ITEM_TEXT),
                }),
                ItemBody::Notice { .. } if completed => None,
                _ => continue,
            };
            self.journal.record(body, event);
        }
    }

    async fn collaboration(&mut self, id: &str, item: &Value) {
        if let Some(agent) = item["agentThreadId"]
            .as_str()
            .filter(|s| wire::is_thread_id(s))
        {
            let name = item["agentPath"].as_str().unwrap_or("Codex");
            match item["kind"].as_str() {
                Some("started") => self.agent_start(id, agent, name).await,
                Some("completed" | "interrupted") => self.agent_end(agent, None).await,
                _ => {}
            }
        }
        for agent in item["receiverThreadIds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|s| wire::is_thread_id(s))
        {
            let state = &item["agentsStates"][agent];
            if item["tool"] == "spawnAgent" && item["status"] != "failed" {
                self.agent_start(id, agent, item["model"].as_str().unwrap_or("Codex"))
                    .await;
            }
            if items::agent_finished(state) {
                self.agent_end(agent, state["message"].as_str()).await;
            }
        }
    }

    pub(super) async fn agent_start(&mut self, call: &str, agent: &str, name: &str) {
        if self.agents.len() >= 64 || self.agents.contains_key(agent) {
            return;
        }
        let name = limit(name, 128);
        self.journal.remember_spawn(call, agent, &name);
        self.agents.insert(agent.into(), name.clone());
        self.activity(HookEvent::SubagentStart {
            agent_id: agent.into(),
            agent_type: name,
        })
        .await;
    }

    async fn agent_end(&mut self, agent: &str, message: Option<&str>) {
        if let Some(name) = self.agents.remove(agent) {
            for event in self.pending.close_child(agent) {
                self.send(event).await;
            }
            self.activity(HookEvent::SubagentStop {
                agent_id: agent.into(),
                agent_type: name,
                agent_transcript_path: Some(format!("codex://{agent}")),
                last_assistant_message: message.map(|m| limit(items::tool_text(m), 64 << 10)),
                background: None,
            })
            .await;
        }
    }

    pub(super) async fn complete(&mut self, id: &str, turn: &Value) {
        if self.recent_turns.iter().any(|t| t == id)
            || self.active.as_deref().is_some_and(|active| active != id)
        {
            return;
        }
        for item in turn["items"].as_array().into_iter().flatten() {
            if item["status"] != "inProgress" {
                self.item(id, item, true).await;
            }
        }
        if self.recent_turns.len() == 64 {
            self.recent_turns.pop_front();
        }
        self.recent_turns.push_back(id.to_owned());
        self.active = None;
        self.reviewing = None;
        self.uncertain = false;
        self.preview.clear();
        self.patches.clear();
        self.tools.clear();
        self.poll_shells = true;
        let answer = match turn["status"].as_str() {
            Some("completed") => self
                .last
                .take()
                .filter(|(owner, _)| owner == id)
                .map(|(_, text)| text),
            Some("interrupted") => {
                self.journal
                    .notice("[Request interrupted by user]", NoticeKind::Interrupted);
                None
            }
            _ => Some("Codex завершил ход с ошибкой. Подробности в терминале.".into()),
        };
        self.last = None;
        self.journal.turn_end();
        let event = HookEvent::Stop {
            prompt_id: Some(id.to_owned()),
            last_assistant_message: answer,
            background: None,
        };
        if let HookEvent::Stop {
            last_assistant_message: Some(_),
            ..
        } = &event
        {
            let post = HookPost::new(
                self.device.host.clone(),
                self.session.clone(),
                String::new(),
                format!("codex://{}", self.instance),
                event,
            );
            let _ = self.stops.send(post).await;
        } else {
            self.activity(event).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preview_recognizes_credentials_across_delta_boundaries() {
        let mut text = String::new();
        preview(&mut text, "Output\nAuthoriza");
        preview(&mut text, "tion: Bear");
        preview(&mut text, "er opaque-value");
        assert_eq!(text, "[redacted]");
        preview(&mut text, &"x".repeat(8192));
        assert_eq!(text, "[redacted]");
    }
    #[test]
    fn a_review_receipt_belongs_to_one_untagged_input_in_the_outer_turn() {
        let mut review = Review {
            turn: "outer".into(),
            meta: Some(Meta::new()),
        };
        let input = json!({"clientId":null});
        assert!(review.receipt("inner", &input).is_none());
        assert!(
            review
                .receipt("outer", &json!({"clientId":"steer"}))
                .is_none()
        );
        assert!(review.receipt("outer", &input).is_some());
        assert!(review.receipt("outer", &input).is_none());
    }

    #[test]
    fn hidden_completed_and_unrelated_deltas_never_remain_in_preview() {
        let mut live = Preview::default();
        let hidden = json!({"moderation":{"display":{"mode":"hide"}}});
        let delta = json!({"itemId":"x","delta":"provisional"});
        live.observe("x", &json!({}), false);
        live.delta(&delta);
        assert_eq!(live.text, "provisional");
        live.observe("x", &hidden, true);
        live.delta(&delta);
        assert!(live.text.is_empty());
        live.observe("x", &hidden, false);
        live.delta(&delta);
        assert!(live.text.is_empty());
        live.observe("y", &json!({}), false);
        live.delta(&delta);
        assert!(live.text.is_empty());
    }
    #[test]
    fn only_a_complete_diff_can_be_approved() {
        let entry = json!({"path":"hello.txt","kind":{"type":"add"},"diff":"+hello"});
        assert!(patch(&json!([entry])).unwrap().contains("+hello"));
        assert!(patch(&json!([entry,{"path":"x"}])).is_none());
        assert!(patch(&json!(vec![entry; 65])).is_none());
    }
}
