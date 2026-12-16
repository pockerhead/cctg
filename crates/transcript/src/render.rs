//! Plain-text brief and full views of a slice of turns.

use std::borrow::Cow;
use std::collections::HashMap;

use serde_json::Value;

use crate::{Block, Role, Subagent, Turn};

/// Last line of a rendering whose slice ends while the assistant is still working.
pub(crate) const IN_PROGRESS_MARKER: &str = "в работе…";

const SUMMARY_KEYS: [&str; 8] = [
    "description",
    "file_path",
    "notebook_path",
    "pattern",
    "url",
    "query",
    "command",
    "skill",
];
const SUMMARY_CHARS: usize = 120;
pub(crate) const INPUT_CHARS: usize = 500;
pub(crate) const RESULT_CHARS: usize = 1500;
pub(crate) const INTERRUPT_PREFIX: &str = "[Request interrupted by user";
/// Non-meta user records written by Claude Code itself: hidden in brief, shown in full.
const SERVICE_PREFIXES: [&str; 7] = [
    "<task-notification>",
    "<command-name>",
    "<command-message>",
    "<local-command-stdout>",
    "<bash-input>",
    "<bash-stdout>",
    "This session is being continued from a previous conversation",
];

/// A visible user text: a prompt (typed or from the channel) or a service record.
pub(crate) enum UserText<'a> {
    Prompt(Cow<'a, str>),
    Service(&'a str),
}

/// Prompts, final assistant answers and one line per tool call.
pub fn render_brief(turns: &[Turn]) -> String {
    render(turns, false, &[]).0
}

/// Brief plus intermediate assistant text, tool inputs and truncated tool results.
pub fn render_full(turns: &[Turn]) -> String {
    render(turns, true, &[]).0
}

/// `render_brief` of a parent transcript: sidechain turns are dropped, and each known subagent's
/// `Agent` line takes the subagent's header with its body indented below.
pub fn render_brief_with_subagents(turns: &[Turn], subagents: &[Subagent]) -> String {
    render(&top_level(turns), false, subagents).0
}

/// `render_full` of a parent transcript, with subagents as in `render_brief_with_subagents`. The
/// body stays brief.
pub fn render_full_with_subagents(turns: &[Turn], subagents: &[Subagent]) -> String {
    render(&top_level(turns), true, subagents).0
}

/// A subagent's turns belong to its block, never to the parent's top level.
fn top_level(turns: &[Turn]) -> Cow<'_, [Turn]> {
    if turns.iter().any(|turn| turn.is_sidechain) {
        Cow::Owned(
            turns
                .iter()
                .filter(|turn| !turn.is_sidechain)
                .cloned()
                .collect(),
        )
    } else {
        Cow::Borrowed(turns)
    }
}

/// The rendering and whether it ends with the in-progress marker.
pub(crate) fn render(turns: &[Turn], full: bool, subagents: &[Subagent]) -> (String, bool) {
    let calls = tool_calls(turns);
    let agents = agent_ids(turns);
    let known: HashMap<&str, &Subagent> = subagents
        .iter()
        .map(|subagent| (subagent.agent_id(), subagent))
        .collect();
    let tool_after = tool_after(turns);
    let mut out = String::new();
    let mut finished = true;
    let mut any = false;
    for (turn, &tool_after) in turns.iter().zip(&tool_after) {
        for block in &turn.blocks {
            match (turn.role, block) {
                (Role::User, Block::Text(text)) => {
                    let (shown, is_prompt) = match user_text(turn, text) {
                        Some(UserText::Prompt(prompt)) => (prompt, true),
                        Some(UserText::Service(service)) if full => (Cow::Borrowed(service), false),
                        _ => continue,
                    };
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    push_line(&mut out, &format!("> {shown}"));
                    if is_prompt {
                        finished = shown.starts_with(INTERRUPT_PREFIX);
                    }
                    any = true;
                }
                (Role::Assistant, Block::Text(text)) => {
                    let text = text.trim();
                    if text.is_empty() {
                        continue;
                    }
                    let is_final = is_final(turn, tool_after);
                    if full || is_final {
                        push_line(&mut out, text);
                    }
                    finished = is_final;
                    any = true;
                }
                (_, Block::ToolUse { id, name, input }) => {
                    let agent_id = agents.get(id.as_str()).copied();
                    let subagent = agent_id.and_then(|agent_id| known.get(agent_id)).copied();
                    push_line(&mut out, &tool_line(name, input, agent_id, subagent));
                    match subagent.map(|subagent| subagent.body().text()) {
                        Some(body) if !body.is_empty() => push_line(&mut out, &indent(body)),
                        _ => {}
                    }
                    if full {
                        push_line(
                            &mut out,
                            &indent(&truncate(&input.to_string(), INPUT_CHARS)),
                        );
                    }
                    finished = false;
                    any = true;
                }
                (
                    _,
                    Block::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                        ..
                    },
                ) => {
                    if full {
                        let name = calls.get(tool_use_id.as_str()).copied().unwrap_or("tool");
                        let label = if *is_error { "error" } else { name };
                        let body = truncate(content.trim(), RESULT_CHARS);
                        push_line(&mut out, &indent(&format!("← {label}: {body}")));
                    }
                    finished = false;
                    any = true;
                }
            }
        }
    }
    let in_progress = any && !finished;
    if in_progress {
        push_line(&mut out, IN_PROGRESS_MARKER);
    }
    (out, in_progress)
}

/// Classifies a user text; `None` for blank text and hidden meta records. A meta `<channel>` record is
/// a Telegram prompt and shows its body only. A service record never changes the in-progress state.
pub(crate) fn user_text<'a>(turn: &Turn, text: &'a str) -> Option<UserText<'a>> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if !turn.is_meta {
        if turn.is_compact_summary {
            return Some(UserText::Service(text));
        }
        if let Some(command) = slash_command(text) {
            return Some(UserText::Prompt(Cow::Owned(command)));
        }
        if SERVICE_PREFIXES
            .iter()
            .any(|prefix| text.starts_with(prefix))
        {
            return Some(UserText::Service(text));
        }
        return Some(UserText::Prompt(Cow::Borrowed(text)));
    }
    channel_body(text).map(|body| UserText::Prompt(Cow::Borrowed(body)))
}

pub(crate) fn slash_command(text: &str) -> Option<String> {
    if !text.starts_with("<command-name>") && !text.starts_with("<command-message>") {
        return None;
    }
    let (_, rest) = text.split_once("<command-name>")?;
    let (name, _) = rest.split_once("</command-name>")?;
    let args = match text.split_once("<command-args>") {
        Some((_, rest)) => rest.rsplit_once("</command-args>")?.0,
        None => "",
    };
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() {
        return None;
    }
    let args = args.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(if args.is_empty() {
        name
    } else {
        format!("{name} {args}")
    })
}

pub(crate) fn channel_body(text: &str) -> Option<&str> {
    let inner = text.strip_prefix("<channel")?.strip_suffix("</channel>")?;
    let first = inner.chars().next()?;
    if first != '>' && !first.is_whitespace() {
        return None;
    }
    let mut quote = None;
    for (index, c) in inner.char_indices() {
        match (quote, c) {
            (Some(open), close) if open == close => quote = None,
            (None, '"' | '\'') => quote = Some(c),
            (None, '>') => return Some(inner[index + 1..].trim()),
            _ => {}
        }
    }
    None
}

/// `end_turn` text is the answer, `tool_use` text is not; any other stop reason (null in
/// subagent transcripts, `stop_sequence`, `refusal`, ...) is the answer unless a tool call follows.
fn is_final(turn: &Turn, tool_after: bool) -> bool {
    match turn.stop_reason.as_deref() {
        Some("end_turn") => true,
        Some("tool_use") => false,
        _ => !tool_after,
    }
}

/// The tail of `turns` that starts at the `n`-th prompt from the end, so the renderers show the last
/// `n` exchanges. All of `turns` when there are fewer prompts; empty for `n == 0`. A prompt is what
/// the renderers show as `> ...` and count as a boundary: typed text, a slash command, a Telegram
/// message; service records and tool results are not prompts.
pub fn last_prompts(turns: &[Turn], n: usize) -> &[Turn] {
    if n == 0 {
        return &[];
    }
    let start = turns
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, turn)| is_prompt(turn))
        .nth(n - 1)
        .map_or(0, |(index, _)| index);
    &turns[start..]
}

/// A user turn with at least one prompt text.
fn is_prompt(turn: &Turn) -> bool {
    turn.role == Role::User
        && turn.blocks.iter().any(|block| match block {
            Block::Text(text) => matches!(user_text(turn, text), Some(UserText::Prompt(_))),
            _ => false,
        })
}

/// For each turn: does a tool call appear in it or later, before the next prompt? Service records
/// are not prompts.
fn tool_after(turns: &[Turn]) -> Vec<bool> {
    let mut flags = vec![false; turns.len()];
    let mut seen = false;
    for (i, turn) in turns.iter().enumerate().rev() {
        if is_prompt(turn) {
            seen = false;
        }
        seen |= turn
            .blocks
            .iter()
            .any(|block| matches!(block, Block::ToolUse { .. }));
        flags[i] = seen;
    }
    flags
}

fn tool_calls(turns: &[Turn]) -> HashMap<&str, &str> {
    turns
        .iter()
        .flat_map(|turn| &turn.blocks)
        .filter_map(|block| match block {
            Block::ToolUse { id, name, .. } => Some((id.as_str(), name.as_str())),
            _ => None,
        })
        .collect()
}

fn agent_ids(turns: &[Turn]) -> HashMap<&str, &str> {
    turns
        .iter()
        .flat_map(|turn| &turn.blocks)
        .filter_map(|block| match block {
            Block::ToolResult {
                tool_use_id,
                agent_id: Some(agent_id),
                ..
            } => Some((tool_use_id.as_str(), agent_id.as_str())),
            _ => None,
        })
        .collect()
}

/// The `/brief` line of a tool call from its name and input alone, as the
/// stream shows it (`• Bash: description`, `↳ Explore: description`).
pub fn call_line(name: &str, input: &Value) -> String {
    tool_line(name, input, None, None)
}

/// `subagent` is the known block of an `Agent` call; its type and description win over the call's.
pub(crate) fn tool_line(
    name: &str,
    input: &Value,
    agent_id: Option<&str>,
    subagent: Option<&Subagent>,
) -> String {
    let field = |key: &str| {
        input
            .get(key)
            .and_then(Value::as_str)
            .map(one_line)
            .filter(|value| !value.is_empty())
    };
    if name == "Agent" {
        let kind = subagent
            .and_then(Subagent::agent_type)
            .map(str::to_owned)
            .or_else(|| field("subagent_type"))
            .unwrap_or_else(|| "agent".to_owned());
        let description = subagent
            .and_then(Subagent::description)
            .map(str::to_owned)
            .or_else(|| field("description"));
        return agent_header(&kind, agent_id, description.as_deref());
    }
    match SUMMARY_KEYS.iter().find_map(|key| field(key)) {
        Some(summary) => format!("• {name}: {summary}"),
        None => format!("• {name}"),
    }
}

/// `↳ <kind>[ <agent_id>][: <description>]`, the first line of a subagent block.
pub(crate) fn agent_header(
    kind: &str,
    agent_id: Option<&str>,
    description: Option<&str>,
) -> String {
    let mut line = format!("↳ {kind}");
    if let Some(agent_id) = agent_id {
        let agent_id = one_line(agent_id);
        line.push(' ');
        line.push_str(&agent_id);
    }
    if let Some(description) = description {
        line.push_str(": ");
        line.push_str(description);
    }
    line
}

/// Collapses whitespace runs to one space and cuts to `SUMMARY_CHARS`.
pub(crate) fn one_line(text: &str) -> String {
    truncate(
        &text.split_whitespace().collect::<Vec<_>>().join(" "),
        SUMMARY_CHARS,
    )
}

/// Keeps the first `max` chars and says how many were dropped.
pub(crate) fn truncate(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        None => text.to_owned(),
        Some((cut, _)) => {
            let dropped = text[cut..].chars().count();
            format!("{}… [+{dropped} chars]", &text[..cut])
        }
    }
}

pub(crate) fn indent(text: &str) -> String {
    text.lines()
        .map(|line| format!("  {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn push_line(out: &mut String, line: &str) {
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(line);
}
