//! The Claude Code adapter: the lines of a Claude Code session log (a main
//! transcript or a subagent's) as neutral [`Item`]s.
//!
//! Everything Claude Code writes that a person saw happen becomes items:
//! `user` and `assistant` records (prompts typed or from a channel, slash
//! commands, `!` commands and their output, service records, assistant text,
//! visible thinking, tool calls and their results), `system` records of local
//! commands (`subtype: local_command`, `/model` and its output) and prompts
//! queued during a busy turn (`attachment` of type `queued_command`). The rest
//! is skipped on purpose: `system` records of other subtypes
//! (`stop_hook_summary`, `turn_duration`, `away_summary`, `compact_boundary`,
//! `informational`), other `attachment` types, `redacted_thinking` and `image`
//! blocks, and the bookkeeping records (`ai-title`, `queue-operation`, `mode`,
//! `permission-mode`, `file-history-snapshot`, `last-prompt` and the like).
//! Prompts are told apart exactly as `/brief` tells them apart.

use serde::Deserialize;
use serde_json::Value;

use crate::render::{self, UserText};
use crate::stream::{self, Console};
use crate::{
    Block, Diff, EDIT_INPUT_LIMIT, ID_LIMIT, IO_LIMIT, Item, ItemBody, NoticeKind, Origin, Role,
    TEXT_LIMIT, ToolKind, Turn,
};

/// How Claude Code starts the summary that opens a compacted session.
const COMPACTION_PREFIX: &str = "This session is being continued from a previous conversation";
/// Longest timestamp taken as one.
const AT_LIMIT: usize = 64;

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawLine {
    #[serde(rename = "type")]
    kind: Value,
    subtype: Value,
    timestamp: Value,
    content: Value,
    attachment: Value,
    message: Value,
}

/// The items of every line of `jsonl`, each with the byte offset of its line.
pub fn items(jsonl: &str) -> Vec<Item> {
    let mut offset = 0u64;
    let mut out = Vec::new();
    for line in jsonl.split_inclusive('\n') {
        out.extend(line_items(line, offset));
        offset += line.len() as u64;
    }
    out
}

/// The items of one log line that starts at byte `offset`; none for a line
/// that is not JSON or holds nothing a person saw.
pub fn line_items(line: &str, offset: u64) -> Vec<Item> {
    // A UTF-8 BOM is not JSON whitespace; a file written with one keeps it.
    let text = line.trim().trim_start_matches('\u{feff}');
    if text.is_empty() {
        return Vec::new();
    }
    let Ok(raw) = serde_json::from_str::<RawLine>(text) else {
        return Vec::new();
    };
    let at = raw
        .timestamp
        .as_str()
        .filter(|at| at.len() <= AT_LIMIT)
        .map(str::to_owned);
    let bodies = match raw.kind.as_str() {
        Some("assistant") => {
            let mut bodies = thoughts(&raw.message);
            bodies.extend(turn_bodies(text));
            bodies
        }
        Some("user") => turn_bodies(text),
        Some("system") if raw.subtype.as_str() == Some("local_command") => {
            local_command(&raw.content)
        }
        Some("attachment") => queued_command(&raw.attachment),
        _ => Vec::new(),
    };
    bodies
        .into_iter()
        .enumerate()
        .map(|(index, body)| Item {
            offset,
            index: u32::try_from(index).unwrap_or(u32::MAX),
            at: at.clone(),
            body,
        })
        .collect()
}

/// The non-empty `thinking` blocks of an assistant message, in order.
fn thoughts(message: &Value) -> Vec<ItemBody> {
    let Some(blocks) = message.get("content").and_then(Value::as_array) else {
        return Vec::new();
    };
    blocks
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("thinking"))
        .filter_map(|block| block.get("thinking").and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| ItemBody::Thought {
            text: cut_text(text, TEXT_LIMIT).0,
        })
        .collect()
}

/// The blocks of a `user` or `assistant` record. Sidechain records are kept:
/// a subagent's own log is read by this adapter too.
fn turn_bodies(text: &str) -> Vec<ItemBody> {
    let Some(turn) = crate::parse(text).into_iter().next() else {
        return Vec::new();
    };
    turn_blocks(&turn)
}

fn turn_blocks(turn: &Turn) -> Vec<ItemBody> {
    let mut bodies = Vec::new();
    for block in &turn.blocks {
        match (turn.role, block) {
            (Role::User, Block::Text(text)) => bodies.extend(user_item(turn, text)),
            (Role::Assistant, Block::Text(text)) => {
                let text = text.trim();
                if text.is_empty() {
                    continue;
                }
                let answer = match turn.stop_reason.as_deref() {
                    Some("end_turn") => Some(true),
                    Some("tool_use") => Some(false),
                    _ => None,
                };
                bodies.push(ItemBody::AgentText {
                    text: cut_text(text, TEXT_LIMIT).0,
                    answer,
                });
            }
            (_, Block::ToolUse { id, name, input }) => bodies.extend(tool_call(id, name, input)),
            (
                _,
                Block::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    agent_id,
                },
            ) => {
                if tool_use_id.len() > ID_LIMIT {
                    continue;
                }
                let (output, cut) = cut_text(content, IO_LIMIT);
                bodies.push(ItemBody::ToolUpdate {
                    id: tool_use_id.clone(),
                    failed: *is_error,
                    output,
                    child: agent_id.clone().filter(|child| child.len() <= ID_LIMIT),
                    cut,
                });
            }
        }
    }
    bodies
}

/// A user text as `/brief` classifies it, plus the console records it hides.
fn user_item(turn: &Turn, text: &str) -> Option<ItemBody> {
    if !turn.is_meta {
        if let Some(found) = stream::console(text) {
            return found.map(console_item);
        }
        if let Some(command) = render::slash_command(text.trim()) {
            return Some(message(&command, Origin::Command));
        }
    }
    match render::user_text(turn, text)? {
        UserText::Prompt(prompt) if prompt.starts_with(render::INTERRUPT_PREFIX) => {
            Some(notice(NoticeKind::Interrupted, &prompt))
        }
        // The raw text still carries the channel tag: lift the client's
        // correlation token (TASK-112) before the tag is stripped. One
        // extraction point for both record shapes — a meta `user` record
        // and a `queued_command` attachment both come through here.
        UserText::Prompt(prompt) if turn.is_meta => {
            let mut item = message(&prompt, Origin::Channel);
            if let (ItemBody::UserMessage { echo, .. }, Some(token)) =
                (&mut item, stream::frontend_echo(text))
            {
                *echo = Some(token.to_owned());
            }
            Some(item)
        }
        UserText::Prompt(prompt) => Some(message(&prompt, Origin::Terminal)),
        UserText::Service(service)
            if turn.is_compact_summary || service.starts_with(COMPACTION_PREFIX) =>
        {
            Some(notice(NoticeKind::Compaction, service))
        }
        UserText::Service(service) => Some(notice(NoticeKind::Service, service)),
    }
}

fn console_item(record: Console) -> ItemBody {
    match record {
        Console::Shell(command) => message(&command, Origin::Shell),
        Console::Output(output) => notice(NoticeKind::Output, &output),
    }
}

fn message(text: &str, origin: Origin) -> ItemBody {
    ItemBody::UserMessage {
        text: cut_text(text, TEXT_LIMIT).0,
        origin,
        echo: None,
    }
}

fn notice(kind: NoticeKind, text: &str) -> ItemBody {
    ItemBody::Notice {
        kind,
        text: cut_text(text, TEXT_LIMIT).0,
    }
}

/// A `system` record of a local slash command: the command or its output.
fn local_command(content: &Value) -> Vec<ItemBody> {
    let Some(content) = content.as_str().map(str::trim) else {
        return Vec::new();
    };
    if let Some(command) = render::slash_command(content) {
        return vec![message(&command, Origin::Command)];
    }
    match stream::console(content) {
        Some(Some(record)) => vec![console_item(record)],
        _ => Vec::new(),
    }
}

/// A prompt queued during a busy turn, or a task notification queued so.
fn queued_command(attachment: &Value) -> Vec<ItemBody> {
    let field = |key: &str| attachment.get(key).and_then(Value::as_str);
    if field("type") != Some("queued_command") {
        return Vec::new();
    }
    let Some(prompt) = field("prompt") else {
        return Vec::new();
    };
    match field("commandMode") {
        Some("task-notification") => {
            let prompt = prompt.trim();
            if prompt.is_empty() {
                Vec::new()
            } else {
                vec![notice(NoticeKind::Service, prompt)]
            }
        }
        Some("prompt") => {
            let is_meta = match attachment
                .get("origin")
                .and_then(|origin| origin.get("kind"))
                .and_then(Value::as_str)
            {
                Some("human") => false,
                Some(_) => true,
                None => attachment
                    .get("isMeta")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            };
            let turn = Turn {
                role: Role::User,
                blocks: vec![Block::Text(prompt.to_owned())],
                is_meta,
                is_sidechain: false,
                is_compact_summary: false,
                stop_reason: None,
            };
            user_item(&turn, prompt).into_iter().collect()
        }
        _ => Vec::new(),
    }
}

/// A tool call; none for an id too long to be a real one.
fn tool_call(id: &str, name: &str, input: &Value) -> Option<ItemBody> {
    if id.len() > ID_LIMIT {
        return None;
    }
    let name = cut_text(name, ID_LIMIT).0;
    let line = render::call_line(&name, input);
    let title = line
        .strip_prefix("\u{2022} ")
        .or_else(|| line.strip_prefix("\u{21b3} "))
        .unwrap_or(&line)
        .to_owned();
    let limit = if is_edit(&name) {
        EDIT_INPUT_LIMIT
    } else {
        IO_LIMIT
    };
    let json = input.to_string();
    let (input, diffs, cut) = if json.len() <= limit {
        (input.clone(), diffs(&name, input), false)
    } else {
        (Value::String(cut_text(&json, limit).0), Vec::new(), true)
    };
    Some(ItemBody::ToolCall {
        id: id.to_owned(),
        kind: kind(&name),
        name,
        title,
        input,
        diffs,
        cut,
    })
}

fn is_edit(name: &str) -> bool {
    matches!(name, "Edit" | "MultiEdit" | "Write" | "NotebookEdit")
}

/// The ACP kind of a Claude Code tool.
fn kind(name: &str) -> ToolKind {
    match name {
        "Read" => ToolKind::Read,
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => ToolKind::Edit,
        "Glob" | "Grep" | "ToolSearch" | "LSP" => ToolKind::Search,
        "Bash" | "PowerShell" | "BashOutput" | "KillShell" | "KillBash" | "Monitor" => {
            ToolKind::Execute
        }
        "WebFetch" | "WebSearch" => ToolKind::Fetch,
        "TodoWrite" => ToolKind::Think,
        "EnterPlanMode" | "ExitPlanMode" => ToolKind::SwitchMode,
        _ => ToolKind::Other,
    }
}

/// The diffs of a file-editing call; none when a field is missing or not a
/// string.
fn diffs(name: &str, input: &Value) -> Vec<Diff> {
    let text = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    let Some(path) = text(input, "file_path") else {
        return Vec::new();
    };
    match name {
        "Edit" => match (text(input, "old_string"), text(input, "new_string")) {
            (Some(old), Some(new)) => vec![Diff {
                path,
                old: Some(old),
                new,
            }],
            _ => Vec::new(),
        },
        "MultiEdit" => input
            .get("edits")
            .and_then(Value::as_array)
            .map(|edits| {
                edits
                    .iter()
                    .filter_map(|edit| {
                        Some(Diff {
                            path: path.clone(),
                            old: Some(text(edit, "old_string")?),
                            new: text(edit, "new_string")?,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default(),
        "Write" => text(input, "content")
            .map(|new| {
                vec![Diff {
                    path,
                    old: None,
                    new,
                }]
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// `text` cut to at most `limit` bytes on a char boundary, a cut ending with
/// `…`; and whether it was cut.
fn cut_text(text: &str, limit: usize) -> (String, bool) {
    if text.len() <= limit {
        return (text.to_owned(), false);
    }
    let end = text.floor_char_boundary(limit.saturating_sub('\u{2026}'.len_utf8()));
    (format!("{}\u{2026}", &text[..end]), true)
}
