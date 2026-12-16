use serde_json::{Value, json};
use transcript::claude::{items, line_items};
use transcript::{
    Diff, EDIT_INPUT_LIMIT, ID_LIMIT, IO_LIMIT, Item, ItemBody, ItemPage, NoticeKind, Origin,
    TEXT_LIMIT, THINKING_LIMIT, ToolKind, parse, render_brief,
};

const STREAM: &str = include_str!("fixtures/stream.jsonl");
const FINAL_ANSWER: &str = include_str!("fixtures/final_answer.jsonl");
const TOOL_USE_RESULT: &str = include_str!("fixtures/tool_use_result.jsonl");
const SLASH_COMMAND: &str = include_str!("fixtures/slash_command.jsonl");
const COMPACT_SUMMARY: &str = include_str!("fixtures/compact_summary.jsonl");
const ARTIFACT_COMPACT_SUMMARY: &str = include_str!("fixtures/artifact_compact_summary.jsonl");
const CONSOLE_COMMANDS: &str = include_str!("fixtures/console_commands.jsonl");
const LOCAL_COMMAND: &str = include_str!("fixtures/local_command.jsonl");
const STREAM_THINKING: &str = include_str!("fixtures/stream_thinking.jsonl");
const SIDECHAIN: &str = include_str!("fixtures/sidechain.jsonl");
const SUBAGENT_HANDBACK: &str = include_str!("fixtures/subagent_handback.jsonl");
const NULL_FIELDS: &str = include_str!("fixtures/null_fields.jsonl");
const FRONTEND_ECHO: &str = include_str!("fixtures/frontend_echo.jsonl");

/// Every `.jsonl` fixture, by name.
fn fixtures() -> Vec<(String, String)> {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");
    let mut found: Vec<(String, String)> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .map(|path| {
            (
                path.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read_to_string(&path).unwrap(),
            )
        })
        .collect();
    found.sort();
    assert!(found.len() >= 14, "fixtures: {}", found.len());
    found
}

/// Lines with the byte offset of each.
fn lines(jsonl: &str) -> Vec<(&str, u64)> {
    let mut offset = 0;
    jsonl
        .split_inclusive('\n')
        .map(|line| {
            let at = offset;
            offset += line.len() as u64;
            (line, at)
        })
        .collect()
}

fn bodies(jsonl: &str) -> Vec<ItemBody> {
    items(jsonl).into_iter().map(|item| item.body).collect()
}

fn record(line: &str) -> Value {
    serde_json::from_str(line.trim()).unwrap_or(Value::Null)
}

/// Each needle found in `haystack` after the previous one.
fn assert_in_order(haystack: &str, needles: &[String], what: &str) {
    let mut rest = haystack;
    for needle in needles {
        match rest.find(needle.as_str()) {
            Some(at) => rest = &rest[at + needle.len()..],
            None => panic!("{what}: {needle:?} not found in order in:\n{haystack}"),
        }
    }
}

fn roundtrip<T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug>(
    value: &T,
) {
    let json = serde_json::to_string(value).unwrap();
    let back: T = serde_json::from_str(&json).unwrap();
    assert_eq!(&back, value, "{json}");
}

fn line(value: Value) -> String {
    value.to_string()
}

fn assistant_line(content: Value, stop_reason: &str) -> String {
    line(json!({
        "type": "assistant",
        "timestamp": "2026-01-01T00:00:00.000Z",
        "message": {"role": "assistant", "content": content, "stop_reason": stop_reason}
    }))
}

fn tool_use_line(id: &str, name: &str, input: Value) -> String {
    assistant_line(
        json!([{"type": "tool_use", "id": id, "name": name, "input": input}]),
        "tool_use",
    )
}

fn only(line: &str) -> ItemBody {
    let mut found = line_items(line, 0);
    assert_eq!(found.len(), 1, "{found:?}");
    found.remove(0).body
}

// 3.1.1 Types.

#[test]
fn every_body_and_the_page_survive_json() {
    let all = [
        ItemBody::UserMessage {
            text: "hi".into(),
            origin: Origin::Channel,
            echo: None,
        },
        ItemBody::AgentText {
            text: "done".into(),
            answer: Some(true),
        },
        ItemBody::AgentText {
            text: "next".into(),
            answer: None,
        },
        ItemBody::Thought { text: "hmm".into() },
        ItemBody::ToolCall {
            id: "t1".into(),
            name: "Edit".into(),
            kind: ToolKind::Edit,
            title: "Edit: a.rs".into(),
            input: json!({"file_path": "a.rs"}),
            diffs: vec![Diff {
                path: "a.rs".into(),
                old: Some("a".into()),
                new: "b".into(),
            }],
            cut: false,
        },
        ItemBody::ToolUpdate {
            id: "t1".into(),
            failed: true,
            output: "no".into(),
            child: Some("a1".into()),
            cut: true,
        },
        ItemBody::Notice {
            kind: NoticeKind::Compaction,
            text: "summary".into(),
        },
        ItemBody::Other,
    ];
    for body in &all {
        roundtrip(body);
    }
    let page = ItemPage {
        from: 3,
        to: 90,
        items: all
            .iter()
            .enumerate()
            .map(|(index, body)| Item {
                offset: 3,
                index: index as u32,
                at: (index % 2 == 0).then(|| "2026-01-01T00:00:00Z".to_owned()),
                body: body.clone(),
            })
            .collect(),
        more: true,
        reset: false,
        missing: false,
    };
    roundtrip(&page);
    roundtrip(&ItemPage {
        missing: true,
        ..ItemPage::default()
    });
}

#[test]
fn unknown_shapes_decode_as_other() {
    let body: ItemBody = serde_json::from_str(r#"{"type":"future_x","a":1}"#).unwrap();
    assert_eq!(body, ItemBody::Other);
    let call: ItemBody = serde_json::from_str(
        r#"{"type":"tool_call","id":"t","name":"N","kind":"future","title":"N"}"#,
    )
    .unwrap();
    assert!(matches!(
        call,
        ItemBody::ToolCall {
            kind: ToolKind::Other,
            ..
        }
    ));
    let message: ItemBody =
        serde_json::from_str(r#"{"type":"user_message","text":"x","origin":"pager"}"#).unwrap();
    assert_eq!(
        message,
        ItemBody::UserMessage {
            text: "x".into(),
            origin: Origin::Other,
            echo: None,
        }
    );
    let notice: ItemBody =
        serde_json::from_str(r#"{"type":"notice","kind":"future","text":"x"}"#).unwrap();
    assert_eq!(
        notice,
        ItemBody::Notice {
            kind: NoticeKind::Other,
            text: "x".into()
        }
    );
}

#[test]
fn a_notice_carries_both_its_type_and_its_kind() {
    let json = serde_json::to_value(ItemBody::Notice {
        kind: NoticeKind::Service,
        text: "x".into(),
    })
    .unwrap();
    assert_eq!(json["type"], "notice");
    assert_eq!(json["kind"], "service");
    let call = serde_json::to_value(ItemBody::ToolCall {
        id: "t".into(),
        name: "ExitPlanMode".into(),
        kind: ToolKind::SwitchMode,
        title: "ExitPlanMode".into(),
        input: Value::Null,
        diffs: Vec::new(),
        cut: false,
    })
    .unwrap();
    assert_eq!(call["type"], "tool_call");
    assert_eq!(call["kind"], "switch_mode");
}

// 3.1.2 Every fixture.

#[test]
fn every_fixture_maps_with_unique_rising_ids_and_survives_json() {
    for (name, jsonl) in fixtures() {
        let found = items(&jsonl);
        let ids: Vec<(u64, u32)> = found.iter().map(|item| (item.offset, item.index)).collect();
        assert!(
            ids.windows(2).all(|pair| pair[0] < pair[1]),
            "{name}: {ids:?}"
        );
        roundtrip(&found);
    }
}

#[test]
fn bookkeeping_records_give_no_items() {
    const SKIPPED: [&str; 7] = [
        "ai-title",
        "queue-operation",
        "mode",
        "permission-mode",
        "file-history-snapshot",
        "last-prompt",
        "atis-latch",
    ];
    let mut checked = 0;
    for (name, jsonl) in fixtures() {
        for (text, offset) in lines(&jsonl) {
            let record = record(text);
            let kind = record["type"].as_str().unwrap_or_default();
            let skipped = SKIPPED.contains(&kind)
                || (kind == "system" && record["subtype"] != "local_command")
                || (kind == "attachment" && record["attachment"]["type"] != "queued_command");
            if skipped {
                checked += 1;
                assert_eq!(line_items(text, offset), Vec::new(), "{name}: {text}");
            }
        }
    }
    assert!(checked > 0);
}

// 3.1.3 and 3.1.4 Against brief.

#[test]
fn prompts_are_the_prompts_of_brief() {
    let mut total = 0;
    for (name, jsonl) in fixtures() {
        let prompts: Vec<String> = lines(&jsonl)
            .into_iter()
            .filter(|(text, _)| record(text)["type"] == "user")
            .flat_map(|(text, offset)| line_items(text, offset))
            .filter_map(|item| match item.body {
                ItemBody::UserMessage {
                    text,
                    origin: Origin::Terminal | Origin::Channel | Origin::Command,
                    echo: None,
                } => Some(format!("> {text}")),
                _ => None,
            })
            .collect();
        total += prompts.len();
        assert_in_order(&render_brief(&parse(&jsonl)), &prompts, &name);
    }
    assert!(total >= 10, "{total}");
}

#[test]
fn calls_are_the_call_lines_of_brief() {
    let mut agents = 0;
    let mut total = 0;
    for (name, jsonl) in fixtures() {
        let mut calls = Vec::new();
        for body in bodies(&jsonl) {
            let ItemBody::ToolCall {
                name: tool,
                title,
                input,
                ..
            } = body
            else {
                continue;
            };
            if tool == "Agent" {
                agents += 1;
                let kind = input["subagent_type"].as_str().unwrap_or("agent");
                assert_eq!(
                    title,
                    format!("{kind}: {}", input["description"].as_str().unwrap()),
                    "{name}"
                );
            } else {
                calls.push(format!("\u{2022} {title}"));
            }
        }
        total += calls.len();
        assert_in_order(&render_brief(&parse(&jsonl)), &calls, &name);
    }
    assert!(agents > 0 && total >= 5, "{agents} {total}");
}

// 3.1.5 and 3.1.6 Answers, children, failures.

#[test]
fn the_last_answer_is_the_final_text_of_brief() {
    let found = bodies(FINAL_ANSWER);
    let answer = found
        .iter()
        .rev()
        .find_map(|body| match body {
            ItemBody::AgentText {
                text,
                answer: Some(true),
            } => Some(text.clone()),
            _ => None,
        })
        .unwrap();
    let brief = render_brief(&parse(FINAL_ANSWER));
    assert!(brief.trim_end().ends_with(&answer), "{brief}");
    assert!(found.iter().any(|body| matches!(
        body,
        ItemBody::ToolUpdate { child: Some(child), .. } if child == "a0000000000000002"
    )));
}

#[test]
fn only_error_results_fail() {
    for jsonl in [TOOL_USE_RESULT, STREAM] {
        let mut failed = 0;
        for (text, offset) in lines(jsonl) {
            let error = text.contains("\"is_error\":true");
            for item in line_items(text, offset) {
                if let ItemBody::ToolUpdate { failed: f, .. } = item.body {
                    assert_eq!(f, error, "{text}");
                    failed += usize::from(f);
                }
            }
        }
        assert_eq!(failed, 1);
    }
}

// 3.1.7 Queued prompts.

/// TASK-112: the client's correlation token rides the channel tag into
/// the item; a Telegram record, a token-less one and a malformed token give
/// none. The queued shape (P0 probe: a channel message consumed mid-turn)
/// carries it too.
#[test]
fn a_frontend_channel_record_carries_its_echo_token() {
    let got = bodies(FRONTEND_ECHO);
    let echo_of = |body: &ItemBody| match body {
        ItemBody::UserMessage { echo, .. } => echo.clone(),
        other => panic!("a user message, not {other:?}"),
    };
    assert_eq!(got.len(), 5, "{got:?}");
    assert_eq!(echo_of(&got[0]).as_deref(), Some("a1b2c3d4e5f60718"));
    assert!(
        matches!(&got[0], ItemBody::UserMessage { text, .. } if text == "привет из клиента"),
        "the tag is stripped: {:?}",
        got[0]
    );
    assert_eq!(echo_of(&got[1]), None, "a Telegram record");
    assert_eq!(echo_of(&got[2]), None, "no token sent");
    assert_eq!(echo_of(&got[3]), None, "a malformed token");
    assert_eq!(echo_of(&got[4]).as_deref(), Some("0badf00d0badf00d"));
}

#[test]
fn queued_prompts_are_user_messages() {
    let queued: Vec<ItemBody> = lines(STREAM)
        .into_iter()
        .filter(|(text, _)| record(text)["type"] == "attachment")
        .flat_map(|(text, offset)| line_items(text, offset))
        .map(|item| item.body)
        .collect();
    assert_eq!(
        queued,
        [
            ItemBody::UserMessage {
                text: "second message message_id=\"99\"".into(),
                origin: Origin::Channel,
                echo: None,
            },
            ItemBody::UserMessage {
                text: "typed while busy".into(),
                origin: Origin::Terminal,
                echo: None,
            },
        ]
    );
    let attachment = |extra: Value| {
        let mut attachment = json!({"type": "queued_command", "prompt": "<task-notification>done</task-notification>"});
        attachment
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        line(json!({"type": "attachment", "attachment": attachment}))
    };
    assert_eq!(
        only(&attachment(json!({"commandMode": "task-notification"}))),
        ItemBody::Notice {
            kind: NoticeKind::Service,
            text: "<task-notification>done</task-notification>".into()
        }
    );
    let peer = attachment(json!({"commandMode": "prompt", "origin": {"kind": "peer"}}));
    assert_eq!(line_items(&peer, 0), Vec::new());
    let other = attachment(json!({"commandMode": "bash"}));
    assert_eq!(line_items(&other, 0), Vec::new());
}

// 3.1.8 By fixture.

#[test]
fn slash_commands_compaction_and_console_records() {
    assert!(bodies(SLASH_COMMAND).iter().any(|body| matches!(
        body,
        ItemBody::UserMessage { text, origin: Origin::Command, .. } if text.starts_with('/')
    )));
    assert!(
        bodies(COMPACT_SUMMARY)
            .iter()
            .any(|body| matches!(body, ItemBody::Notice { kind: NoticeKind::Compaction, text } if text.starts_with("This session is being continued")))
    );
    let console = bodies(CONSOLE_COMMANDS);
    assert!(console.contains(&ItemBody::UserMessage {
        text: "echo hi".into(),
        origin: Origin::Shell,
        echo: None,
    }));
    assert!(console.contains(&ItemBody::Notice {
        kind: NoticeKind::Output,
        text: "hi".into()
    }));
    assert!(console.contains(&ItemBody::UserMessage {
        text: "/cost".into(),
        origin: Origin::Command,
        echo: None,
    }));
    assert!(console.iter().any(|body| matches!(
        body,
        ItemBody::Notice { kind: NoticeKind::Output, text } if text.starts_with("Total cost: $0.12")
    )));
    assert!(!console.iter().any(|body| matches!(
        body,
        ItemBody::Notice { kind: NoticeKind::Output, text } if text.contains("```\n") && text.starts_with("```")
    )));
}

#[test]
fn a_compact_summary_with_an_artifact_preamble_is_a_compaction_notice() {
    assert!(bodies(ARTIFACT_COMPACT_SUMMARY).iter().any(|body| matches!(
        body,
        ItemBody::Notice { kind: NoticeKind::Compaction, text }
            if text.starts_with("<artifact-content-authored-by-others/>")
    )));
}

#[test]
fn local_commands_are_a_command_and_its_output() {
    assert_eq!(
        bodies(LOCAL_COMMAND),
        [
            ItemBody::UserMessage {
                text: "/model".into(),
                origin: Origin::Command,
                echo: None,
            },
            ItemBody::Notice {
                kind: NoticeKind::Output,
                text: "Kept model as `Opus 5.5`".into()
            },
            ItemBody::UserMessage {
                text: "which model is on now?".into(),
                origin: Origin::Terminal,
                echo: None,
            },
        ]
    );
}

#[test]
fn thinking_comes_first_and_redacted_thinking_gives_nothing() {
    let thoughts: Vec<_> = lines(STREAM_THINKING)
        .into_iter()
        .map(|(text, offset)| (record(text), line_items(text, offset)))
        .collect();
    for (record, found) in &thoughts {
        let blocks = record["message"]["content"].as_array();
        let redacted = blocks.is_some_and(|blocks| {
            blocks
                .iter()
                .all(|block| block["type"] == "redacted_thinking")
        });
        if redacted {
            assert!(found.is_empty(), "{found:?}");
        }
    }
    let count = thoughts
        .iter()
        .flat_map(|(_, found)| found)
        .filter(|item| matches!(item.body, ItemBody::Thought { .. }))
        .count();
    // Two main-transcript thoughts and the sidechain one; the blank one gives none.
    assert_eq!(count, 3);
    let mixed = assistant_line(
        json!([
            {"type": "text", "text": "after"},
            {"type": "thinking", "thinking": " first "}
        ]),
        "end_turn",
    );
    let found: Vec<ItemBody> = line_items(&mixed, 0)
        .into_iter()
        .map(|item| item.body)
        .collect();
    assert_eq!(
        found,
        [
            ItemBody::Thought {
                text: "first".into()
            },
            ItemBody::AgentText {
                text: "after".into(),
                answer: Some(true)
            },
        ]
    );
}

#[test]
fn sidechain_records_are_kept_and_bad_lines_give_nothing() {
    assert!(!items(SIDECHAIN).is_empty());
    assert!(!items(SUBAGENT_HANDBACK).is_empty());
    let _ = items(NULL_FIELDS);
    assert_eq!(line_items("not json", 0), Vec::new());
    assert_eq!(line_items("", 0), Vec::new());
    assert_eq!(line_items("\u{feff}  \n", 0), Vec::new());
    let untimed = line(json!({"type": "user", "message": {"role": "user", "content": "hi"}}));
    let found = line_items(&untimed, 9);
    assert_eq!(found.len(), 1);
    assert_eq!(
        (found[0].offset, found[0].index, &found[0].at),
        (9, 0, &None)
    );
}

#[test]
fn an_edit_carries_its_diff() {
    let edit = bodies(STREAM)
        .into_iter()
        .find(|body| matches!(body, ItemBody::ToolCall { name, .. } if name == "Edit"))
        .unwrap();
    let ItemBody::ToolCall {
        kind, diffs, cut, ..
    } = edit
    else {
        unreachable!()
    };
    assert_eq!(kind, ToolKind::Edit);
    assert!(!cut);
    assert_eq!(
        diffs,
        [Diff {
            path: "src/lib.rs".into(),
            old: Some("a".into()),
            new: "b".into()
        }]
    );
}

// 3.1.9 Limits.

fn call(line: &str) -> (ToolKind, Value, Vec<Diff>, bool) {
    match only(line) {
        ItemBody::ToolCall {
            kind,
            input,
            diffs,
            cut,
            ..
        } => (kind, input, diffs, cut),
        other => panic!("{other:?}"),
    }
}

/// An `Edit` input whose compact JSON is exactly `len` bytes.
fn edit_input(len: usize) -> Value {
    let empty = json!({"file_path": "a.rs", "old_string": "", "new_string": "x"});
    let pad = len - empty.to_string().len();
    json!({"file_path": "a.rs", "old_string": "o".repeat(pad), "new_string": "x"})
}

#[test]
fn thinking_is_whole_up_to_the_text_limit() {
    let long = "мысль ".repeat(400);
    assert!(long.chars().count() > THINKING_LIMIT);
    let found = only(&assistant_line(
        json!([{"type": "thinking", "thinking": long}]),
        "end_turn",
    ));
    assert_eq!(
        found,
        ItemBody::Thought {
            text: long.trim().into()
        }
    );
}

#[test]
fn thinking_over_the_text_limit_is_cut_on_a_char_boundary() {
    let long = "мысль ".repeat(TEXT_LIMIT / 11 + 100);
    assert!(long.trim().len() > TEXT_LIMIT);
    let ItemBody::Thought { text } = only(&assistant_line(
        json!([{"type": "thinking", "thinking": long}]),
        "end_turn",
    )) else {
        panic!("not a thought");
    };
    assert!(text.len() <= TEXT_LIMIT && text.ends_with('\u{2026}'));
    assert!(long.starts_with(text.trim_end_matches('\u{2026}')));
}

#[test]
fn an_edit_input_is_whole_up_to_its_limit() {
    let input = edit_input(EDIT_INPUT_LIMIT);
    assert_eq!(input.to_string().len(), EDIT_INPUT_LIMIT);
    let (kind, whole, diffs, cut) = call(&tool_use_line("t1", "Edit", input.clone()));
    assert_eq!((kind, cut), (ToolKind::Edit, false));
    assert_eq!(whole, input);
    assert_eq!(diffs.len(), 1);
    assert_eq!(diffs[0].old.as_deref(), input["old_string"].as_str());

    let (_, cut_input, diffs, cut) = call(&tool_use_line(
        "t1",
        "Edit",
        edit_input(EDIT_INPUT_LIMIT + 1),
    ));
    assert!(cut);
    assert!(diffs.is_empty());
    assert!(cut_input.as_str().unwrap().len() <= EDIT_INPUT_LIMIT);
}

#[test]
fn write_and_multi_edit_diffs() {
    let (_, _, diffs, _) = call(&tool_use_line(
        "t1",
        "Write",
        json!({"file_path": "n.rs", "content": "fn main() {}"}),
    ));
    assert_eq!(
        diffs,
        [Diff {
            path: "n.rs".into(),
            old: None,
            new: "fn main() {}".into()
        }]
    );
    let (kind, _, diffs, _) = call(&tool_use_line(
        "t1",
        "MultiEdit",
        json!({"file_path": "m.rs", "edits": [
            {"old_string": "a", "new_string": "b"},
            {"old_string": 1, "new_string": "skipped"},
            {"old_string": "c", "new_string": "d"}
        ]}),
    ));
    assert_eq!(kind, ToolKind::Edit);
    assert_eq!(diffs.len(), 2);
    assert_eq!(diffs[1].old.as_deref(), Some("c"));
    let (_, _, diffs, _) = call(&tool_use_line(
        "t1",
        "Edit",
        json!({"file_path": "a.rs", "old_string": null, "new_string": "b"}),
    ));
    assert!(diffs.is_empty());
}

#[test]
fn other_inputs_and_outputs_are_cut_at_the_io_limit() {
    let (kind, input, diffs, cut) = call(&tool_use_line(
        "t1",
        "Bash",
        json!({"command": "x".repeat(20 << 10)}),
    ));
    assert_eq!(kind, ToolKind::Execute);
    assert!(cut && diffs.is_empty());
    assert!(input.as_str().unwrap().len() <= IO_LIMIT);

    let result = line(
        json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t1", "content": "y".repeat(20 << 10)}
        ]}}),
    );
    match only(&result) {
        ItemBody::ToolUpdate {
            output,
            cut,
            failed,
            ..
        } => {
            assert!(cut && !failed);
            assert!(output.len() <= IO_LIMIT);
            assert!(output.ends_with('\u{2026}'));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_long_text_is_cut_on_a_char_boundary() {
    let mut long = "текст ".repeat((70 << 10) / 11);
    long.push_str(&"🚀".repeat(4096));
    assert!(long.len() > 70 << 10);
    let found = only(&line(
        json!({"type": "user", "message": {"role": "user", "content": long}}),
    ));
    let ItemBody::UserMessage { text, .. } = found else {
        panic!("{found:?}")
    };
    assert!(text.len() <= TEXT_LIMIT);
    assert!(text.ends_with('\u{2026}'));
    // Near the limit with a 4-byte char at every boundary choice.
    let emoji = "🚀".repeat(TEXT_LIMIT / 4 + 10);
    let found = only(&assistant_line(
        json!([{"type": "text", "text": emoji}]),
        "end_turn",
    ));
    let ItemBody::AgentText { text, .. } = found else {
        panic!("{found:?}")
    };
    assert!(text.len() <= TEXT_LIMIT && text.ends_with('\u{2026}'));
    assert!(text.trim_end_matches('\u{2026}').chars().all(|c| c == '🚀'));
}

#[test]
fn ids_too_long_give_no_item_and_kinds_follow_the_table() {
    let long = "i".repeat(ID_LIMIT + 1);
    assert_eq!(
        line_items(&tool_use_line(&long, "Bash", json!({})), 0),
        Vec::new()
    );
    let result = line(
        json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": long, "content": "x"}
        ]}}),
    );
    assert_eq!(line_items(&result, 0), Vec::new());
    for (name, expected) in [
        ("ExitPlanMode", ToolKind::SwitchMode),
        ("mcp__x__y", ToolKind::Other),
        ("Read", ToolKind::Read),
        ("Grep", ToolKind::Search),
        ("WebFetch", ToolKind::Fetch),
        ("TodoWrite", ToolKind::Think),
        ("Agent", ToolKind::Other),
    ] {
        assert_eq!(call(&tool_use_line("t", name, json!({}))).0, expected);
    }
}

// 3.1.10 Offsets.

#[test]
fn items_equal_line_items_at_computed_offsets() {
    for (name, jsonl) in fixtures() {
        let by_line: Vec<Item> = lines(&jsonl)
            .into_iter()
            .flat_map(|(text, offset)| line_items(text, offset))
            .collect();
        assert_eq!(items(&jsonl), by_line, "{name}");
        for item in &by_line {
            let start = usize::try_from(item.offset).unwrap();
            assert!(start == 0 || jsonl.as_bytes()[start - 1] == b'\n', "{name}");
        }
    }
}

#[test]
fn an_interrupt_is_an_interrupted_notice() {
    let interrupt = STREAM
        .lines()
        .find(|line| line.contains("[Request interrupted by user]"))
        .unwrap();
    assert_eq!(
        only(interrupt),
        ItemBody::Notice {
            kind: NoticeKind::Interrupted,
            text: "[Request interrupted by user]".to_owned(),
        }
    );
}
