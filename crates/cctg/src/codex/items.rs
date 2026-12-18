//! Display-only projection of a Codex v2 ThreadItem. Never forward a whole
//! payload: it can include hook prompts, private reasoning or binary data.

use serde_json::{Value, json};
use transcript::{
    EDIT_INPUT_LIMIT, ID_LIMIT, IO_LIMIT, ItemBody, NoticeKind, Origin, TEXT_LIMIT, ToolKind,
};

/// Apply the same visibility rule to a live message and to its history.
pub(super) fn visible(item: &Value) -> bool {
    let moderation = &item["moderation"];
    let mode = string(&moderation["display"]["mode"]);
    !matches!(mode, "hide" | "block") && (moderation["moderated"] != true || mode == "show")
}

pub(super) fn project(item: &Value, completed: bool) -> Vec<ItemBody> {
    let body = match string(&item["type"]) {
        "userMessage" => {
            let text = parts(&item["content"]);
            if text.trim().is_empty() {
                return vec![];
            }
            ItemBody::UserMessage {
                text: limited(tool_text(&text), TEXT_LIMIT).0,
                origin: Origin::Terminal,
                echo: None,
            }
        }
        "agentMessage" => {
            let text = string(&item["text"]);
            if text.trim().is_empty() || !visible(item) {
                return vec![];
            }
            ItemBody::AgentText {
                text: limited(tool_text(text), TEXT_LIMIT).0,
                answer: match string(&item["phase"]) {
                    _ if item["delivery"] == "async" => Some(false),
                    "final_answer" => Some(true),
                    "commentary" | "partial_answer" => Some(false),
                    _ => None,
                },
            }
        }
        "reasoning" => {
            let text = array(&item["summary"])
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n");
            if text.trim().is_empty() {
                return vec![];
            }
            ItemBody::Thought {
                text: limited(tool_text(&text), TEXT_LIMIT).0,
            }
        }
        "plan" if !string(&item["text"]).trim().is_empty() => notice(
            NoticeKind::Output,
            &format!("Plan\n{}", string(&item["text"])),
        ),
        "enteredReviewMode" => notice(NoticeKind::Service, "Review started"),
        "exitedReviewMode" => notice(NoticeKind::Service, "Review finished"),
        "contextCompaction" => notice(NoticeKind::Compaction, "Context compaction"),
        "subAgentActivity" => {
            let activity = string(&item["kind"]);
            if !matches!(
                activity,
                "started" | "interacted" | "interrupted" | "completed"
            ) {
                return vec![];
            }
            let path = item["agentPath"]
                .as_str()
                .unwrap_or_else(|| string(&item["agentThreadId"]));
            notice(NoticeKind::Service, &format!("Agent {path} {activity}"))
        }
        _ => return tool(item, completed),
    };
    vec![body]
}

pub(super) fn agent_finished(state: &Value) -> bool {
    matches!(
        state["status"].as_str(),
        Some("completed" | "interrupted" | "errored" | "shutdown" | "notFound")
    )
}

fn notice(kind: NoticeKind, text: &str) -> ItemBody {
    ItemBody::Notice {
        kind,
        text: limited(tool_text(text), TEXT_LIMIT).0,
    }
}

fn string(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn parts(value: &Value) -> String {
    array(value)
        .iter()
        .filter_map(|part| match string(&part["type"]) {
            "text" | "inputText" => part["text"].as_str(),
            "localImage" | "image" | "inputImage" => Some("[image]"),
            "localAudio" | "audio" | "inputAudio" => Some("[audio]"),
            "skill" | "mention" => part["name"].as_str(),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn limited(text: &str, limit: usize) -> (String, bool) {
    if text.len() <= limit {
        return (text.to_owned(), false);
    }
    let end = text.floor_char_boundary(limit - '…'.len_utf8());
    (format!("{}…", &text[..end]), true)
}

// Drop the entire field, including wrapped keys and continuation lines.
// This only catches recognizable credentials in otherwise free-form text.
pub(super) fn tool_text(text: &str) -> &str {
    let lower = text.to_ascii_lowercase();
    if [
        "cctgd_",
        "cctgf_",
        "bearer ",
        "authorization:",
        "private key-----",
        "token=",
        "token\":",
        "secret=",
        "secret\":",
        "api_key=",
        "api_key\":",
        "password=",
        "password\":",
        "--password ",
        "sk-proj-",
        "sk-svcacct-",
        "cctg_hub_secret=",
        "cctg_bot_token=",
        "openai_api_key=",
        "anthropic_api_key=",
        "ghp_",
        "github_pat_",
        ";base64,",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
    {
        "[redacted]"
    } else {
        text
    }
}

fn tool(item: &Value, completed: bool) -> Vec<ItemBody> {
    let id = string(&item["id"]);
    if id.is_empty() || id.len() > ID_LIMIT {
        return vec![];
    }
    let ty = string(&item["type"]);
    let tool = string(&item["tool"]);
    let (name, kind, detail, input) = match ty {
        "commandExecution" => {
            let command = tool_text(string(&item["command"]));
            let kind = match array(&item["commandActions"]) {
                [action] => match string(&action["type"]) {
                    "read" => ToolKind::Read,
                    "search" | "listFiles" => ToolKind::Search,
                    _ => ToolKind::Execute,
                },
                _ => ToolKind::Execute,
            };
            ("Shell", kind, command, json!({"command": command}))
        }
        "fileChange" => {
            let changes = array(&item["changes"]);
            let kind = match changes {
                [one] if one["kind"]["type"] == "delete" => ToolKind::Delete,
                [one] if one["kind"]["move_path"].is_string() => ToolKind::Move,
                _ => ToolKind::Edit,
            };
            let files = changes
                .iter()
                .map(|change| {
                    json!({
                        "path": string(&change["path"]),
                        "action": string(&change["kind"]["type"]),
                        "to": change["kind"]["move_path"].as_str(),
                    })
                })
                .collect();
            (
                "Patch",
                kind,
                string(&item["changes"][0]["path"]),
                Value::Array(files),
            )
        }
        "mcpToolCall" => (
            tool,
            ToolKind::Other,
            string(&item["server"]),
            json!({"server": string(&item["server"])}),
        ),
        "dynamicToolCall" => (
            tool,
            ToolKind::Other,
            string(&item["namespace"]),
            json!({"namespace": string(&item["namespace"])}),
        ),
        "collabAgentToolCall" if tool == "spawnAgent" => (
            "Agent",
            ToolKind::Other,
            string(&item["model"]),
            json!({"tool": tool}),
        ),
        "collabAgentToolCall" => (
            tool,
            ToolKind::Other,
            string(&item["receiverThreadIds"][0]),
            json!({"tool": tool}),
        ),
        "webSearch" => {
            let query = tool_text(string(&item["query"]));
            let kind = if item["action"]["type"] == "open_page" {
                ToolKind::Fetch
            } else {
                ToolKind::Search
            };
            ("Web", kind, query, json!({"query": query}))
        }
        "imageView" => ("View image", ToolKind::Read, "", Value::Null),
        "imageGeneration" => ("Generate image", ToolKind::Other, "", Value::Null),
        "sleep" => (
            "Sleep",
            ToolKind::Other,
            "",
            json!({"durationMs": item["durationMs"].as_u64()}),
        ),
        _ => return vec![],
    };
    if name.trim().is_empty() {
        return vec![];
    }
    let name = limited(name.lines().next().unwrap_or_default(), ID_LIMIT).0;
    let title = match detail.trim().lines().next() {
        Some(line) => limited(&format!("{name}: {line}"), ID_LIMIT).0,
        None => name.clone(),
    };
    let limit = if ty == "fileChange" {
        EDIT_INPUT_LIMIT
    } else {
        IO_LIMIT
    };
    let preview = input.to_string();
    let cut = preview.len() > limit;
    let mut bodies = vec![ItemBody::ToolCall {
        id: id.into(),
        name,
        kind,
        title,
        input: if cut {
            Value::String(limited(&preview, limit).0)
        } else {
            input
        },
        diffs: vec![],
        cut,
    }];
    if completed {
        let status = string(&item["status"]);
        let failed = matches!(status, "failed" | "declined" | "interrupted")
            || item["exitCode"].as_i64().is_some_and(|code| code != 0)
            || item["success"] == false
            || !item["error"].is_null();
        let output = match ty {
            "commandExecution" => string(&item["aggregatedOutput"]).to_owned(),
            "mcpToolCall" if failed => string(&item["error"]["message"]).to_owned(),
            "mcpToolCall" => parts(&item["result"]["content"]),
            "dynamicToolCall" => parts(&item["contentItems"]),
            _ => String::new(),
        };
        let output = if !output.trim().is_empty() {
            output
        } else if let Some(code) = item["exitCode"].as_i64() {
            format!("Exit code {code}")
        } else if matches!(status, "declined" | "interrupted") {
            status.into()
        } else if failed {
            "failed".into()
        } else {
            "completed".into()
        };
        let (output, cut) = limited(tool_text(&output), IO_LIMIT);
        let child = if ty == "collabAgentToolCall" && tool == "spawnAgent" && !failed {
            item["receiverThreadIds"][0]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= ID_LIMIT)
                .map(str::to_owned)
        } else {
            None
        };
        bodies.push(ItemBody::ToolUpdate {
            id: id.into(),
            failed,
            output,
            child,
            cut,
        });
    }
    bodies
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_phases_and_attachments() {
        let user = json!({"type":"userMessage", "content":[
            {"type":"text","text":"check"},
            {"type":"image","url":"data:image/png;base64,hidden"},
            {"type":"localImage","path":"hidden"}
        ]});
        assert_eq!(
            project(&user, true),
            vec![ItemBody::UserMessage {
                text: "check\n[image]\n[image]".into(),
                origin: Origin::Terminal,
                echo: None
            }]
        );
        for (phase, expected) in [
            (Some("commentary"), Some(false)),
            (Some("partial_answer"), Some(false)),
            (Some("final_answer"), Some(true)),
            (None, None),
        ] {
            let item = json!({"type":"agentMessage","phase":phase,"text":"visible"});
            assert_eq!(
                project(&item, true),
                vec![ItemBody::AgentText {
                    text: "visible".into(),
                    answer: expected
                }]
            );
        }
    }

    #[test]
    fn private_and_unknown_payloads_stay_out() {
        let reasoning = json!({"type":"reasoning","summary":["visible"],"content":["hidden"]});
        assert_eq!(
            project(&reasoning, true),
            vec![ItemBody::Thought {
                text: "visible".into()
            }]
        );
        for item in [
            json!({"type":"reasoning","content":["hidden"]}),
            json!({"type":"agentMessage","text":"hidden","moderation":{"display":{"mode":"hide"}}}),
            json!({"type":"hookPrompt","fragments":[{"text":"hidden"}]}),
            json!({"type":"functionCallOutput","id":"f","output":"hidden"}),
            json!({"type":"future","id":"f","text":"hidden"}),
        ] {
            assert!(project(&item, true).is_empty());
        }
    }

    #[test]
    fn tool_lifecycle_and_utf8_limits() {
        let mut item = json!({"type":"commandExecution","id":"cmd",
            "command":"界".repeat(IO_LIMIT),"aggregatedOutput":"界".repeat(IO_LIMIT),
            "exitCode":1});
        let started = project(&item, false);
        assert!(matches!(started.as_slice(), [ItemBody::ToolCall {
            kind:ToolKind::Execute, input:Value::String(input), cut:true, ..
        }] if input.len() <= IO_LIMIT && input.ends_with('…')));
        let completed = project(&item, true);
        assert_eq!(completed[..1], started);
        assert!(matches!(&completed[1], ItemBody::ToolUpdate {
            id, failed:true, output, cut:true, ..
        } if id == "cmd" && output.len() <= IO_LIMIT && output.ends_with('…')));
        item["id"] = json!("a".repeat(ID_LIMIT + 1));
        assert!(project(&item, true).is_empty());
    }

    #[test]
    fn credential_markers_hide_the_command_title_input_and_result() {
        let item = json!({"type":"commandExecution","id":"cmd",
            "command":"TOKEN=hidden run","aggregatedOutput":"Authorization: Bearer hidden"});
        let bodies = project(&item, true);
        assert_eq!(bodies.len(), 2);
        assert!(!json!(bodies).to_string().contains("hidden"));
    }

    #[test]
    fn only_spawn_links_a_child() {
        let mut item = json!({"type":"collabAgentToolCall","id":"call","tool":"spawnAgent",
            "receiverThreadIds":["child"],"prompt":"hidden","agentsStates":{"child":{"message":"hidden"}}});
        let completed = project(&item, true);
        assert!(!json!(completed).to_string().contains("hidden"));
        assert!(
            matches!(completed.as_slice(), [ItemBody::ToolCall {name,..},
            ItemBody::ToolUpdate {child:Some(child), ..}] if name == "Agent" && child == "child")
        );
        item["tool"] = json!("wait");
        assert!(matches!(
            project(&item, true)[1],
            ItemBody::ToolUpdate { child: None, .. }
        ));
    }

    #[test]
    fn tool_results_exclude_arguments_and_binary_data() {
        for (item, failed) in [
            (
                json!({"type":"mcpToolCall","id":"m","tool":"read","server":"local",
                "arguments":{"key":"hidden"},"result":{"_meta":"hidden","content":[
                    {"type":"text","text":"ok"},{"type":"resource","data":"hidden"}]}}),
                false,
            ),
            (
                json!({"type":"mcpToolCall","id":"m","tool":"read","error":{"message":"oops"}}),
                true,
            ),
            (
                json!({"type":"dynamicToolCall","id":"d","tool":"check","success":false,
                "arguments":"hidden","contentItems":[{"type":"inputText","text":"oops"}]}),
                true,
            ),
        ] {
            let bodies = project(&item, true);
            assert!(!json!(bodies).to_string().contains("hidden"));
            assert!(
                matches!(&bodies[1], ItemBody::ToolUpdate {failed:flag,output,..}
                if *flag == failed && output == if failed {"oops"} else {"ok"})
            );
        }
    }
}
