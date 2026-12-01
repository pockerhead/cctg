//! Brief and full views of neutral transcript items.

use std::borrow::Cow;
use std::collections::HashMap;

use crate::render::{
    IN_PROGRESS_MARKER, INPUT_CHARS, RESULT_CHARS, agent_header, indent, push_line, truncate,
};
use crate::{Diff, Item, ItemBody, NoticeKind, Origin, ToolKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Detail {
    Brief,
    Full,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Row {
    Prompt {
        text: String,
        at: Option<String>,
    },
    Service {
        text: String,
        at: Option<String>,
    },
    Answer {
        text: String,
        at: Option<String>,
    },
    Text {
        text: String,
        at: Option<String>,
    },
    /// The model's thinking (TASK-112), cut like a tool result: rendered
    /// dimmed, never a wall of text.
    Thought {
        text: String,
        at: Option<String>,
    },
    Call {
        id: String,
        line: String,
        kind: ToolKind,
        input: Option<String>,
        diffs: Vec<Diff>,
        child: Option<String>,
        cut: bool,
        at: Option<String>,
    },
    Result {
        id: String,
        line: String,
        failed: bool,
        cut: bool,
        at: Option<String>,
    },
    InProgress,
}

/// The source identity of a projected row, independent of its presentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RowId {
    Item { offset: u64, index: u32 },
    InProgress,
}

/// Projects the supplied transcript window, in `(offset, index)` order.
pub fn item_rows(items: &[Item], detail: Detail) -> Vec<Row> {
    project_rows(items, detail, |row, _| row)
}

/// The same projection with source identities for transcript clients.
pub fn item_rows_with_ids(items: &[Item], detail: Detail) -> Vec<(Row, RowId)> {
    project_rows(items, detail, |row, id| (row, id))
}

fn project_rows<T>(items: &[Item], detail: Detail, wrap: impl Fn(Row, RowId) -> T) -> Vec<T> {
    let full = detail == Detail::Full;
    let mut calls = HashMap::new();
    let mut children = HashMap::new();
    for item in items {
        match &item.body {
            ItemBody::ToolCall { id, name, .. } => {
                calls.insert(id.as_str(), name.as_str());
            }
            ItemBody::ToolUpdate { id, child, .. } => {
                children.entry(id.as_str()).or_insert(child.as_deref());
            }
            _ => {}
        }
    }

    let tool_after = tool_after(items);
    let mut rows = Vec::new();
    let mut finished = true;
    for (item, tool_after) in items.iter().zip(tool_after.into_iter().rev()) {
        let row = match &item.body {
            ItemBody::UserMessage {
                text,
                origin: Origin::Shell,
                ..
            } => full.then(|| Row::Service {
                text: format!("! {text}"),
                at: item.at.clone(),
            }),
            ItemBody::UserMessage { text, .. } => {
                finished = false;
                Some(Row::Prompt {
                    text: text.clone(),
                    at: item.at.clone(),
                })
            }
            ItemBody::Notice {
                kind: NoticeKind::Interrupted,
                text,
            } => {
                finished = true;
                Some(Row::Prompt {
                    text: text.clone(),
                    at: item.at.clone(),
                })
            }
            // TASK-112: a local command's output, a compaction note and
            // the other service records show in the brief view too, cut to
            // one line like a tool result; the full view keeps them whole.
            ItemBody::Notice { text, .. } => Some(Row::Service {
                text: if full {
                    text.clone()
                } else {
                    truncate(text.trim(), RESULT_CHARS)
                },
                at: item.at.clone(),
            }),
            ItemBody::AgentText { text, answer } => {
                finished = answer.unwrap_or(!tool_after);
                if finished {
                    Some(Row::Answer {
                        text: text.clone(),
                        at: item.at.clone(),
                    })
                } else {
                    full.then(|| Row::Text {
                        text: text.clone(),
                        at: item.at.clone(),
                    })
                }
            }
            ItemBody::ToolCall {
                id,
                name,
                kind,
                title,
                input,
                diffs,
                cut,
            } => {
                finished = false;
                let child = children.get(id.as_str()).copied().flatten();
                let line = if name == "Agent" {
                    let (kind, description) = title
                        .split_once(": ")
                        .map_or((title.as_str(), None), |(kind, desc)| (kind, Some(desc)));
                    agent_header(kind, child, description)
                } else {
                    format!("• {title}")
                };
                let input = full.then(|| {
                    let text = if *cut {
                        Cow::Borrowed(input.as_str().unwrap_or_default())
                    } else {
                        Cow::Owned(input.to_string())
                    };
                    indent(&truncate(&text, INPUT_CHARS))
                });
                Some(Row::Call {
                    id: id.clone(),
                    line,
                    kind: *kind,
                    input,
                    diffs: diffs.clone(),
                    child: child.map(str::to_owned),
                    cut: *cut,
                    at: item.at.clone(),
                })
            }
            ItemBody::ToolUpdate {
                id,
                failed,
                output,
                cut,
                ..
            } => {
                finished = false;
                full.then(|| {
                    let label = if *failed {
                        "error"
                    } else {
                        calls.get(id.as_str()).copied().unwrap_or("tool")
                    };
                    let output = truncate(output.trim(), RESULT_CHARS);
                    Row::Result {
                        id: id.clone(),
                        line: indent(&format!("← {label}: {output}")),
                        failed: *failed,
                        cut: *cut,
                        at: item.at.clone(),
                    }
                })
            }
            // TASK-112: thinking shows in both views, cut like a result.
            ItemBody::Thought { text, .. } => Some(Row::Thought {
                text: truncate(text.trim(), RESULT_CHARS),
                at: item.at.clone(),
            }),
            ItemBody::Other => None,
        };
        if let Some(row) = row {
            rows.push(wrap(
                row,
                RowId::Item {
                    offset: item.offset,
                    index: item.index,
                },
            ));
        }
    }
    if !rows.is_empty() && !finished {
        rows.push(wrap(Row::InProgress, RowId::InProgress));
    }
    rows
}

/// For each item in reverse order, whether its record or a later one before the
/// next prompt includes a tool call. Calls earlier in the same record count too.
fn tool_after(items: &[Item]) -> Vec<bool> {
    let mut seen = false;
    items
        .chunk_by(|a, b| a.offset == b.offset)
        .rev()
        .flat_map(|record| {
            if record.iter().any(|item| {
                matches!(
                    item.body,
                    ItemBody::UserMessage {
                        origin: Origin::Terminal
                            | Origin::Channel
                            | Origin::Command
                            | Origin::Other,
                        ..
                    } | ItemBody::Notice {
                        kind: NoticeKind::Interrupted,
                        ..
                    }
                )
            }) {
                seen = false;
            }
            seen |= record
                .iter()
                .any(|item| matches!(item.body, ItemBody::ToolCall { .. }));
            std::iter::repeat_n(seen, record.len())
        })
        .collect()
}

/// Plain text of the projected rows, using the brief/full transcript layout.
pub fn rows_text(rows: &[Row]) -> String {
    let mut out = String::new();
    for row in rows {
        match row {
            Row::Prompt { text, .. } | Row::Service { text, .. } => {
                if !out.is_empty() {
                    out.push('\n');
                }
                push_line(&mut out, &format!("> {text}"));
            }
            Row::Answer { text, .. } | Row::Text { text, .. } | Row::Thought { text, .. } => {
                push_line(&mut out, text)
            }
            Row::Call { line, input, .. } => {
                push_line(&mut out, line);
                if let Some(input) = input {
                    push_line(&mut out, input);
                }
            }
            Row::Result { line, .. } => push_line(&mut out, line),
            Row::InProgress => push_line(&mut out, IN_PROGRESS_MARKER),
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildBody {
    Report(String),
    Brief { text: String, finished: bool },
}

/// The last usable handback, otherwise the brief after the spawn prompt.
pub fn child_body(items: &[Item]) -> ChildBody {
    if let Some(report) = items.iter().rev().find_map(|item| match &item.body {
        ItemBody::ToolCall {
            name,
            input,
            cut: false,
            ..
        } if name == "SubagentHandback" => input
            .get("message")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty()),
        _ => None,
    }) {
        return ChildBody::Report(report.to_owned());
    }
    let rest = items
        .iter()
        .position(|item| matches!(item.body, ItemBody::UserMessage { .. }))
        .map_or(items, |index| &items[index + 1..]);
    let rows = item_rows(rest, Detail::Brief);
    let text = rows_text(&rows);
    if text.is_empty() {
        ChildBody::Brief {
            text: IN_PROGRESS_MARKER.to_owned(),
            finished: false,
        }
    } else {
        ChildBody::Brief {
            text,
            finished: !rows.contains(&Row::InProgress),
        }
    }
}
