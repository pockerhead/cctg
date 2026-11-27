//! A tool call in brief (one line) or full (input and output, cut) form.

use rune::tok::type_;
use rune::{El, col, text};

use super::Tokens;
use crate::fixture::ToolCall;
use crate::state::Detail;

/// Lines of a tool's output the full view keeps.
const OUTPUT_LINES: usize = 12;

fn summary(call: &ToolCall) -> String {
    let what = call
        .input
        .split("\"description\": \"")
        .nth(1)
        .and_then(|r| r.split('"').next())
        .unwrap_or("");
    format!("{}: {what}", call.name)
}

fn cut(output: &str) -> String {
    let total = output.lines().count();
    let mut kept = output
        .lines()
        .take(OUTPUT_LINES)
        .collect::<Vec<_>>()
        .join("\n");
    if total > OUTPUT_LINES {
        kept.push_str(&format!("\n… {} more lines", total - OUTPUT_LINES));
    }
    kept
}

pub(super) fn tools(call: &ToolCall, detail: Detail, t: &Tokens) -> El {
    let line = text(summary(call))
        .key(format!("tool-{}", call.id))
        .font(type_::MONO_CAPTION.mono())
        .color(t.accent);
    match detail {
        Detail::Brief => line,
        Detail::Full => col().w_full().gap(4.0).child(line).child(
            col()
                .key(format!("tool-out-{}", call.id))
                .w_full()
                .padding(8.0)
                .gap(4.0)
                .radius(8.0)
                .fill(t.raised)
                .child(
                    text(call.input.clone())
                        .font(type_::MONO_CAPTION.mono())
                        .color(t.muted)
                        .wrap_anywhere()
                        .selectable(true),
                )
                .child(
                    text(cut(&call.output))
                        .font(type_::MONO_CAPTION.mono())
                        .color(t.text)
                        .wrap_anywhere()
                        .selectable(true),
                ),
        ),
    }
}
