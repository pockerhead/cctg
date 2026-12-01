use std::{fs, path::Path};

use serde_json::{Value, json};
use transcript::{
    ChildBody, Detail, ItemBody, Row, RowId, Subagent, SubagentInput, child_body, claude::items,
    item_rows, item_rows_with_ids, parse, render_brief, render_full, rows_text,
};

fn user_and_assistant(jsonl: &str, without_console: bool) -> String {
    jsonl
        .lines()
        .filter(|line| {
            let Ok(record) = serde_json::from_str::<Value>(line.trim()) else {
                return false;
            };
            match record["type"].as_str() {
                Some("assistant") => true,
                Some("user") if without_console => {
                    let content = &record["message"]["content"];
                    let text = content
                        .as_str()
                        .or_else(|| {
                            content
                                .as_array()?
                                .iter()
                                .find(|block| block["type"] == "text")?["text"]
                                .as_str()
                        })
                        .unwrap_or_default()
                        .trim();
                    !["<bash-input>", "<bash-stdout>", "<local-command-stdout>"]
                        .iter()
                        .any(|prefix| text.starts_with(prefix))
                }
                Some("user") => true,
                _ => false,
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn every_shared_fixture_matches_brief_and_full() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|ext| ext != "jsonl") {
            continue;
        }
        let jsonl = fs::read_to_string(&path).unwrap();
        let brief = user_and_assistant(&jsonl, false);
        // TASK-112: the client's views show service records (a local
        // command's output, a compaction note) and thinking, which the
        // legacy `/brief` and `/full` renderers never had; parity holds
        // for the rest.
        // Brief: no service rows or thinking in the legacy renderer.
        let brief_rows: Vec<_> = item_rows(&items(&brief), Detail::Brief)
            .into_iter()
            .filter(|row| !matches!(row, Row::Service { .. } | Row::Thought { .. }))
            .collect();
        assert_eq!(
            rows_text(&brief_rows),
            render_brief(&parse(&brief)),
            "{path:?}"
        );
        // Full: the legacy renderer shows service records (as `>` lines),
        // only the thinking is new on the client.
        let full = user_and_assistant(&jsonl, true);
        let full_rows: Vec<_> = item_rows(&items(&full), Detail::Full)
            .into_iter()
            .filter(|row| !matches!(row, Row::Thought { .. }))
            .collect();
        assert_eq!(
            rows_text(&full_rows),
            render_full(&parse(&full)),
            "{path:?}"
        );
    }
}

#[test]
fn source_id_survives_a_window_boundary_changing_answer_to_text() {
    let mut window = items(include_str!("fixtures/final_answer.jsonl"));
    let at = window
        .iter()
        .position(|item| matches!(item.body, ItemBody::AgentText { .. }))
        .unwrap();
    let item = &mut window[at];
    let id = RowId::Item {
        offset: item.offset,
        index: item.index,
    };
    let ItemBody::AgentText { answer, .. } = &mut item.body else {
        unreachable!()
    };
    *answer = None;

    let short = item_rows_with_ids(&window[..=at], Detail::Full);
    assert!(matches!(short.last(), Some((Row::Answer { .. }, source)) if *source == id));
    let full = item_rows_with_ids(&window, Detail::Full);
    assert!(
        full.iter()
            .any(|(row, source)| *source == id && matches!(row, Row::Text { .. }))
    );
    let brief = item_rows_with_ids(&window, Detail::Brief);
    assert!(brief.iter().all(|(_, source)| *source != id));
    for (row, source) in full {
        assert_eq!(matches!(row, Row::InProgress), source == RowId::InProgress);
    }
}

#[test]
fn console_records_become_clean_service_rows() {
    for (jsonl, expected) in [
        (
            include_str!("fixtures/slash_command.jsonl"),
            vec!["Set model to opus".to_owned()],
        ),
        (
            include_str!("fixtures/console_commands.jsonl"),
            vec![
                "! echo hi".to_owned(),
                "hi".to_owned(),
                "! git status".to_owned(),
                "fatal: not a git repository".to_owned(),
                "! true".to_owned(),
                "Total cost: $0.12\nTotal duration: 3m".to_owned(),
                "! cat notes.md".to_owned(),
                format!(
                    "```rust\n{}",
                    (1..=29)
                        .map(|n| format!("line {n}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                ),
            ],
        ),
    ] {
        let items = items(jsonl);
        let services = |detail| {
            item_rows(&items, detail)
                .into_iter()
                .filter_map(|row| match row {
                    Row::Service { text, .. } => Some(text),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(services(Detail::Full), expected);
        // TASK-112: a command's output shows in the brief view too (that
        // is what Telegram shows); the `! command` echo itself stays a
        // full-view row.
        let brief: Vec<_> = expected
            .iter()
            .filter(|text| !text.starts_with("! "))
            .cloned()
            .collect();
        assert_eq!(services(Detail::Brief), brief);
    }
}

#[test]
fn queued_prompts_are_visible_in_the_item_projection() {
    let jsonl = include_str!("fixtures/stream.jsonl");
    let prompts = |text| {
        item_rows(&items(text), Detail::Brief)
            .iter()
            .filter(|row| matches!(row, Row::Prompt { .. }))
            .count()
    };
    assert_eq!(
        prompts(jsonl),
        prompts(&user_and_assistant(jsonl, false)) + 2
    );
}

fn jsonl(records: &[Value]) -> String {
    records
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

fn call(id: &str, name: &str, input: Value) -> Value {
    json!({"type": "assistant", "message": {"stop_reason": "tool_use", "content": [
        {"type": "tool_use", "id": id, "name": name, "input": input}
    ]}})
}

fn normalize_cut_counts(text: &str) -> String {
    text.lines()
        .map(|line| {
            if let Some((prefix, count)) = line
                .strip_suffix(" chars]")
                .and_then(|s| s.rsplit_once(" [+"))
                && !count.is_empty()
                && count.bytes().all(|b| b.is_ascii_digit())
            {
                return format!("{prefix} [+N chars]");
            }
            line.to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn long_io_keeps_the_agent_title_and_the_rendered_prefixes() {
    let long = "🚀".repeat(5 * 1024); // 20 KiB; use Unicode to exercise both byte and char limits.
    let jsonl = jsonl(&[
        call(
            "shell",
            "Bash",
            json!({"command": long, "description": "Run check"}),
        ),
        json!({"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": "shell", "content": long}
        ]}}),
        call(
            "agent",
            "Agent",
            json!({"subagent_type": "Explore", "description": "Find tests", "prompt": long}),
        ),
        json!({"type": "user", "toolUseResult": {"agentId": "a-test"}, "message": {"content": [
            {"type": "tool_result", "tool_use_id": "agent", "content": "Started"}
        ]}}),
    ]);
    let items = items(&jsonl);
    let brief = item_rows(&items, Detail::Brief);
    assert!(brief.iter().any(|row| matches!(row,
        Row::Call { id, line, child: Some(child), cut: true, input: None, .. }
            if id == "agent" && child == "a-test" && line == "↳ Explore a-test: Find tests"
    )));
    let full = item_rows(&items, Detail::Full);
    assert!(
        full.iter()
            .any(|row| matches!(row, Row::Call { id, cut: true, .. } if id == "shell"))
    );
    assert!(
        full.iter()
            .any(|row| matches!(row, Row::Result { id, cut: true, .. } if id == "shell"))
    );
    let turns = parse(&jsonl);
    assert_eq!(rows_text(&brief), render_brief(&turns));
    assert_eq!(
        normalize_cut_counts(&rows_text(&full)),
        normalize_cut_counts(&render_full(&turns))
    );
}

#[test]
fn child_uses_the_report_or_the_entire_brief_after_spawn() {
    let handback = include_str!("fixtures/subagent_handback.jsonl");
    let handback_items = items(handback);
    let report = handback_items
        .iter()
        .find_map(|item| match &item.body {
            ItemBody::ToolCall { name, input, .. } if name == "SubagentHandback" => {
                input["message"].as_str()
            }
            _ => None,
        })
        .unwrap()
        .trim();
    let expected = Subagent::new(SubagentInput {
        agent_id: "a",
        report: Some(report),
        transcript: Some(handback),
        ..Default::default()
    });
    assert_eq!(
        child_body(&handback_items),
        ChildBody::Report(expected.body().text().to_owned())
    );

    let sidechain = include_str!("fixtures/sidechain.jsonl");
    let expected = Subagent::new(SubagentInput {
        agent_id: "a",
        transcript: Some(sidechain),
        ..Default::default()
    });
    assert_eq!(
        child_body(&items(sidechain)),
        ChildBody::Brief {
            text: expected.body().text().to_owned(),
            finished: true,
        }
    );
}

#[test]
fn a_cut_handback_falls_back_to_brief() {
    let jsonl = jsonl(&[
        json!({"type": "user", "message": {"content": "Spawn prompt"}}),
        call(
            "handback",
            "SubagentHandback",
            json!({"message": "a".repeat(20 * 1024)}),
        ),
    ]);
    let items = items(&jsonl);
    assert!(
        items
            .iter()
            .any(|item| matches!(item.body, ItemBody::ToolCall { cut: true, .. }))
    );
    assert_eq!(
        child_body(&items),
        ChildBody::Brief {
            text: "• SubagentHandback\nв работе…".to_owned(),
            finished: false,
        }
    );
    assert_eq!(
        child_body(&items[..1]),
        ChildBody::Brief {
            text: "в работе…".to_owned(),
            finished: false
        }
    );
}
