//! Translate only server requests a Telegram user can review in full.
//! Never pick "for session", expand the requested grant or send secrets.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::{file_tools, items};
use crate::channel::FileCall;
use crate::wire::{self, Answered, AskedOption, AskedQuestion, Behavior, CodexEvent};

/// Only a standalone headless server has no other client to fall back to.
/// A hidden or incomplete request must never be treated as consent.
pub(super) fn unavailable(frame: &Value) -> Option<Value> {
    let result = match frame["method"].as_str()? {
        "item/commandExecution/requestApproval" => {
            let choices = frame["params"]["availableDecisions"].as_array();
            if choices.is_none_or(|a| a.iter().any(|d| d == "cancel")) {
                json!({"decision":"cancel"})
            } else if choices.is_some_and(|a| a.iter().any(|d| d == "decline")) {
                json!({"decision":"decline"})
            } else {
                return None;
            }
        }
        "item/fileChange/requestApproval" => json!({"decision":"cancel"}),
        "item/permissions/requestApproval" => json!({"permissions":{},"scope":"turn"}),
        "item/tool/requestUserInput" => json!({"answers":{}}),
        "item/tool/call" => file_tools::result("Unsupported tool request", false),
        "mcpServer/elicitation/request" => json!({"action":"cancel","content":null,"_meta":null}),
        "applyPatchApproval" | "execCommandApproval" => json!({"decision":"abort"}),
        _ => return None,
    };
    Some(result)
}

pub(super) enum Response {
    Rpc(Value, Value),
    Upload(FileCall),
}

#[derive(Default)]
pub(super) struct Pending(HashMap<u64, Ask>);

struct Ask {
    server_id: Value,
    event: CodexEvent,
    action: Action,
}

enum Action {
    Decide { yes: Value, no: Value },
    Input(Vec<(String, Vec<String>, bool)>),
    Send(FileCall),
}

impl Pending {
    pub fn register(&mut self, frame: &Value, patch: Option<&str>) -> Option<CodexEvent> {
        let server_id = &frame["id"];
        if self.0.len() >= 16
            || server_id.is_null()
            || self.0.values().any(|ask| ask.server_id == *server_id)
        {
            return None;
        }
        let id = wire::random_u64();
        let method = frame["method"].as_str()?;
        let p = &frame["params"];
        let approve = |tool: &str, preview: String, action: Action| {
            let description = p["reason"].as_str().unwrap_or_default();
            if preview.trim().is_empty()
                || transcript::telegram_len(&preview) + transcript::telegram_len(description) > 3500
                || items::tool_text(&preview) != preview
                || items::tool_text(description) != description
            {
                return None;
            }
            Some((
                CodexEvent::Permission {
                    id,
                    source_thread: p["threadId"].as_str().map(str::to_owned),
                    tool: tool.into(),
                    description: description.into(),
                    preview,
                },
                action,
            ))
        };
        let single = || Action::Decide {
            yes: json!({"decision":"accept"}),
            no: json!({"decision":"decline"}),
        };
        let (event, action) = match method {
            "item/commandExecution/requestApproval" => {
                let mut action = single();
                let mut cancels = false;
                if let Some(choices) = p["availableDecisions"].as_array() {
                    if !choices.iter().any(|d| d == "accept") {
                        return None;
                    }
                    if !choices.iter().any(|d| d == "decline") {
                        if !choices.iter().any(|d| d == "cancel") {
                            return None;
                        }
                        action = Action::Decide {
                            yes: json!({"decision":"accept"}),
                            no: json!({"decision":"cancel"}),
                        };
                        cancels = true;
                    }
                }
                let mut preview = p["command"].as_str()?.to_owned();
                for name in [
                    "cwd",
                    "networkApprovalContext",
                    "additionalPermissions",
                    "environmentId",
                ] {
                    if !p[name].is_null() {
                        preview.push_str(&format!("\n{name} = {}", p[name]));
                    }
                }
                let label = match p["kind"].as_str() {
                    Some("writeStdin") => "Codex · stdin",
                    Some("humanCommand") => "Codex · разовый запуск",
                    Some("command") | None => "Codex · команда",
                    _ => return None,
                };
                if cancels {
                    preview.push_str("\n\nКнопка \"Запретить\" отменит ход.");
                }
                approve(label, preview, action)?
            }
            "item/fileChange/requestApproval" => {
                let mut preview = patch?.to_owned();
                if let Some(root) = p["grantRoot"].as_str() {
                    preview.push_str(&format!("\nЗапись в каталог {root}"));
                }
                approve("Codex · изменение файлов", preview, single())?
            }
            "item/permissions/requestApproval" => {
                let permissions = p["permissions"].as_object()?;
                if permissions.is_empty()
                    || permissions
                        .keys()
                        .any(|k| !matches!(k.as_str(), "network" | "fileSystem"))
                {
                    return None;
                }
                let requested = Value::Object(
                    permissions
                        .iter()
                        .filter(|(_, v)| !v.is_null())
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect(),
                );
                let preview = format!("До конца хода\n{requested}");
                approve(
                    "Codex · дополнительные права",
                    preview,
                    Action::Decide {
                        yes: json!({"permissions":requested,"scope":"turn"}),
                        no: json!({"permissions":{},"scope":"turn"}),
                    },
                )?
            }
            "item/tool/requestUserInput" => {
                let (questions, action) = questions(p)?;
                (
                    CodexEvent::Questions {
                        id,
                        questions,
                        source_thread: p["threadId"].as_str().map(str::to_owned),
                    },
                    action,
                )
            }
            "mcpServer/elicitation/request"
                if p["mode"] == "form"
                    && p["requestedSchema"]["properties"]
                        .as_object()
                        .is_some_and(|obj| obj.is_empty()) =>
            {
                let preview = format!("{}\n{}", p["serverName"].as_str()?, p["message"].as_str()?);
                approve(
                    "Codex · MCP",
                    preview,
                    Action::Decide {
                        yes: json!({"action":"accept","content":{},"_meta":null}),
                        no: json!({"action":"decline","content":null,"_meta":null}),
                    },
                )?
            }
            "item/tool/call" if file_tools::ours(p) => {
                let call = FileCall::parse(server_id, Some(&p["arguments"])).ok()?;
                let preview = serde_json::to_string(&p["arguments"]).ok()?;
                approve(
                    "Codex · отправка файлов в тему",
                    preview,
                    Action::Send(call),
                )?
            }
            _ => return None,
        };
        self.0.insert(
            id,
            Ask {
                server_id: server_id.clone(),
                event: event.clone(),
                action,
            },
        );
        Some(event)
    }

    pub fn close_child(&mut self, agent: &str) -> Vec<CodexEvent> {
        let mut closed = Vec::new();
        self.0.retain(|id, ask| {
            let from_child = matches!(&ask.event,
                CodexEvent::Permission {source_thread: Some(source), ..}
                | CodexEvent::Questions {source_thread: Some(source), ..} if source == agent);
            if from_child {
                closed.push(CodexEvent::Resolved { id: *id });
            }
            !from_child
        });
        closed
    }

    pub fn replay(&self) -> Vec<CodexEvent> {
        self.0.values().map(|ask| ask.event.clone()).collect()
    }

    pub fn resolve(&mut self, server_id: &Value) -> Option<CodexEvent> {
        let id = *self.0.iter().find(|(_, a)| a.server_id == *server_id)?.0;
        self.0.remove(&id);
        Some(CodexEvent::Resolved { id })
    }

    pub fn decide(
        &mut self,
        id: u64,
        behavior: Option<Behavior>,
        answers: Option<Vec<Answered>>,
    ) -> Option<Response> {
        // A dropped waiter or malformed reply cannot consume the native
        // request. It can still be resolved locally or replayed after relink.
        let ask = self.0.get(&id)?;
        let result = match &ask.action {
            Action::Decide { yes, no } => match behavior? {
                Behavior::Allow => yes.clone(),
                Behavior::Deny => no.clone(),
            },
            Action::Send(call) => {
                if behavior? == Behavior::Allow {
                    let call = call.clone();
                    self.0.remove(&id);
                    return Some(Response::Upload(call));
                }
                file_tools::result("File transfer was not approved.", false)
            }
            Action::Input(fields) => {
                let answers = answers?;
                if answers.len() != fields.len() {
                    return None;
                }
                let mut out = serde_json::Map::new();
                for ((key, labels, own), answer) in fields.iter().zip(answers) {
                    let text = match (answer.options.as_slice(), answer.text) {
                        ([index], None) => labels.get(*index)?.clone(),
                        ([], Some(text)) if *own && !text.trim().is_empty() => text,
                        _ => return None,
                    };
                    out.insert(key.clone(), json!({"answers":[text]}));
                }
                json!({"answers":out})
            }
        };
        Some(Response::Rpc(self.0.remove(&id)?.server_id, result))
    }
}

fn questions(p: &Value) -> Option<(Vec<AskedQuestion>, Action)> {
    let source = p["questions"].as_array()?;
    if !(1..=wire::MAX_QUESTIONS).contains(&source.len()) {
        return None;
    }
    let mut list = Vec::new();
    let mut fields = Vec::new();
    for q in source {
        if q["isSecret"] == true {
            return None;
        }
        let key = q["id"].as_str()?.to_owned();
        if key.is_empty() || fields.iter().any(|(id, _, _)| id == &key) {
            return None;
        }
        let question = q["question"].as_str()?.to_owned();
        let header = q["header"].as_str().unwrap_or_default().to_owned();
        if header.len() > 256
            || question.len() > 2048
            || question.trim().is_empty()
            || items::tool_text(&header) != header
            || items::tool_text(&question) != question
        {
            return None;
        }
        let mut options = vec![];
        let mut labels = vec![];
        for option in q["options"].as_array().into_iter().flatten() {
            let label = option["label"].as_str()?.to_owned();
            let description = option["description"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            if label.trim().is_empty()
                || label.len() > 256
                || description.len() > 1024
                || items::tool_text(&label) != label
                || items::tool_text(&description) != description
                || labels.len() >= wire::MAX_OPTIONS
            {
                return None;
            }
            labels.push(label.clone());
            options.push(AskedOption { label, description });
        }
        let own = labels.is_empty() || q["isOther"] == true;
        fields.push((key, labels, own));
        list.push(AskedQuestion {
            question,
            header,
            options,
            multi_select: false,
        });
    }
    Some((list, Action::Input(fields)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn headless_fallback_does_not_invent_decisions_or_grant_permissions() {
        let decide = |choices: Value| {
            unavailable(&json!({
                "method":"item/commandExecution/requestApproval", "params":{"availableDecisions":choices}
            }))
        };
        assert_eq!(
            decide(json!(["accept", "cancel"])),
            Some(json!({"decision":"cancel"}))
        );
        assert_eq!(
            decide(json!(["accept", "decline"])),
            Some(json!({"decision":"decline"}))
        );
        assert!(decide(json!(["accept"])).is_none());
        assert_eq!(
            unavailable(&json!({"method":"item/permissions/requestApproval"})).unwrap()["permissions"],
            json!({})
        );
        assert!(unavailable(&json!({"method":"unknown"})).is_none());
    }

    #[test]
    fn file_change_approval_requires_all_changes_even_with_grant_root() {
        let mut asks = Pending::default();
        let frame =
            json!({"id":8,"method":"item/fileChange/requestApproval","params":{"grantRoot":"."}});
        assert!(asks.register(&frame, None).is_none());
        assert!(asks.register(&frame, Some(&"x".repeat(4200))).is_none());
        assert!(
            asks.register(&frame, Some("file.txt\n-old\n+new"))
                .is_some()
        );
    }

    #[test]
    fn one_time_only_and_local_decision_wins() {
        let mut asks = Pending::default();
        let frame = json!({"id":"req","method":"item/commandExecution/requestApproval","params":{
            "command":"echo 1","kind":"humanCommand","availableDecisions":["accept","decline","cancel"]}});
        let Some(CodexEvent::Permission { id, .. }) = asks.register(&frame, None) else {
            panic!()
        };
        assert!(asks.register(&frame, None).is_none());
        assert_eq!(asks.replay().len(), 1);
        assert!(asks.resolve(&json!("req")).is_some());
        assert!(asks.decide(id, Some(Behavior::Allow), None).is_none());
        let Some(CodexEvent::Permission { id, .. }) = asks.register(&frame, None) else {
            panic!()
        };
        let Some(Response::Rpc(_, result)) = asks.decide(id, Some(Behavior::Allow), None) else {
            panic!()
        };
        assert_eq!(result, json!({"decision":"accept"}));
    }

    #[test]
    fn native_command_offering_cancel_but_no_decline_cannot_grant_a_rule() {
        let mut asks = Pending::default();
        let frame = json!({"id":7,"method":"item/commandExecution/requestApproval","params":{
            "command":"echo 1","availableDecisions":["accept",{"acceptWithExecpolicyAmendment":{}},"cancel"]}});
        let Some(CodexEvent::Permission { id, preview, .. }) = asks.register(&frame, None) else {
            panic!()
        };
        assert!(preview.contains("отменит ход"));
        let Some(Response::Rpc(_, result)) = asks.decide(id, Some(Behavior::Deny), None) else {
            panic!()
        };
        assert_eq!(result, json!({"decision":"cancel"}));
    }

    #[test]
    fn every_displayed_question_field_is_checked_for_credentials() {
        for field in [
            "/header",
            "/question",
            "/options/0/label",
            "/options/0/description",
        ] {
            let mut question = json!({"id":"q", "header":"Check", "question":"Which?", "isSecret":false,
                "options":[{"label":"A","description":"one"},{"label":"B","description":"two"}]});
            *question.pointer_mut(field).unwrap() = json!("Authorization: Bearer synthetic-only");
            let mut asks = Pending::default();
            let frame = json!({"id":4,"method":"item/tool/requestUserInput","params":{"questions":[question]}});
            assert!(asks.register(&frame, None).is_none(), "{field}");
            assert!(asks.replay().is_empty());
        }
    }

    #[test]
    fn only_a_displayed_option_can_answer_and_secret_input_stays_local() {
        let mut asks = Pending::default();
        let mut frame = json!({"id":4,"method":"item/tool/requestUserInput","params":{"questions":[
            {"id":"choice","question":"Which?", "options":[{"label":"A"},{"label":"B"}]},
            {"id":"text","question":"Details?", "options":null}
        ]}});
        let Some(CodexEvent::Questions { id, .. }) = asks.register(&frame, None) else {
            panic!()
        };
        assert!(asks.decide(id, None, None).is_none());
        assert!(asks.decide(id, None, Some(vec![])).is_none());
        let bad = vec![
            Answered {
                options: vec![7],
                text: None,
            },
            Answered::default(),
        ];
        assert!(asks.decide(id, None, Some(bad)).is_none());
        assert_eq!(asks.replay().len(), 1);
        let answers = vec![
            Answered {
                options: vec![1],
                text: None,
            },
            Answered {
                options: vec![],
                text: Some("ok".into()),
            },
        ];
        let Some(Response::Rpc(key, result)) = asks.decide(id, None, Some(answers)) else {
            panic!()
        };
        assert_eq!(key, 4);
        assert_eq!(result["answers"]["choice"]["answers"][0], "B");
        assert_eq!(result["answers"]["text"]["answers"][0], "ok");
        frame["params"]["questions"][0]["isSecret"] = json!(true);
        assert!(asks.register(&frame, None).is_none());
    }
}
