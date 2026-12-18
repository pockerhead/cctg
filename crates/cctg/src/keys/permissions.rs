//! Claude Code has no channel RPC for switching the live permission mode.
//! Shift+Tab also answers some plan dialogs. Only send it to a stable, empty
//! prompt with the current mode explicitly visible below the input box.
//! A single request advances one step; the available cycle is user-specific.

use super::{PROMPTS, Terminal, Typed, box_rows, typed_box};
use crate::term::Rows;
use std::time::Duration;

fn mode(rows: &Rows) -> Option<&'static str> {
    let range = box_rows(&rows.lines)?;
    let input = typed_box(rows)?;
    let [line] = input.lines.as_slice() else {
        return None;
    };
    if !line.trim_start().strip_prefix(PROMPTS)?.trim().is_empty() {
        return None;
    }
    let footer = rows.lines.get(range.end + 1..)?;
    let label = footer
        .iter()
        .rev()
        .find(|line| !line.trim().is_empty())?
        .trim();
    let label = label.trim_start_matches(['\u{23f8}', '\u{23f5}', '\u{25b6}', ' ']);
    let label = label.split(" · ").next()?.split(" (").next()?.trim();
    match label {
        "manual mode on" | "default mode on" => Some("default"),
        "accept edits on" => Some("acceptEdits"),
        "plan mode on" => Some("plan"),
        "auto mode on" => Some("auto"),
        "don't ask on" | "don't ask mode on" => Some("dontAsk"),
        _ => None,
    }
}

pub(super) fn command(
    terminal: &mut dyn Terminal,
    args: &[&str],
    wait: Duration,
) -> (Typed, Option<String>) {
    let panel = |text| (Typed::Sent, Some(text));
    let current = |t: &mut dyn Terminal| t.rows().as_ref().and_then(mode);
    let Some(before) = current(terminal) else {
        return panel("Не вижу пустого поля ввода и режима Claude. Режим не менял.".into());
    };
    let show =
        |value| format!("Claude Code · {value}\nСледующий режим — /permissions next {value}");
    match args {
        [] => return panel(show(before)),
        ["next", expected] if *expected != before => return panel(show(before)),
        ["next", _] => {}
        _ => return panel(show(before)),
    }
    std::thread::sleep(wait);
    if current(terminal) != Some(before) || !terminal.cycle_permission() {
        return panel(
            "Не удалось безопасно переключить режим Claude. Проверьте /permissions.".into(),
        );
    }
    for _ in 0..8 {
        std::thread::sleep(wait);
        if let Some(after) = current(terminal).filter(|mode| *mode != before) {
            return panel(show(after));
        }
    }
    panel("Shift+Tab отправлен один раз. Новый режим не подтверждён, проверьте терминал.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[derive(Default)]
    struct Fake {
        rows: VecDeque<Rows>,
        sent: Vec<String>,
    }
    impl Terminal for Fake {
        fn rows(&mut self) -> Option<Rows> {
            self.rows.pop_front()
        }
        fn write(&mut self, text: &str) -> bool {
            self.sent.push(text.into());
            true
        }
    }
    fn sample(input: &str, footer: &str) -> Rows {
        let bar = "\u{2500}".repeat(70);
        Rows {
            lines: vec![
                bar.clone(),
                input.into(),
                bar,
                "  status".into(),
                footer.into(),
            ],
            solid: None,
        }
    }
    #[test]
    fn one_native_step_and_no_enter_or_guessing_the_cycle() {
        let initial = sample(
            "\u{276f}",
            "  \u{23f8} manual mode on · \u{2190} for agents",
        );
        let next = sample(
            "\u{276f}",
            "  \u{23f5}\u{23f5} accept edits on (shift+tab to cycle) · other",
        );
        let mut fake = Fake {
            rows: [initial.clone(), initial, next.clone()].into(),
            ..Default::default()
        };
        let (_, reply) = command(&mut fake, &["next", "default"], Duration::ZERO);
        assert!(reply.unwrap().contains("acceptEdits"));
        assert_eq!(fake.sent, ["\x1b[Z"]);
        fake.rows.push_back(next);
        command(&mut fake, &["next", "default"], Duration::ZERO);
        assert_eq!(fake.sent.len(), 1, "late repeated command");
    }
    #[test]
    fn a_cycle_without_a_precondition_cannot_repeat_an_old_switch() {
        let initial = sample(">", "manual mode on");
        let mut fake = Fake {
            rows: [initial.clone(), initial].into(),
            ..Default::default()
        };
        command(&mut fake, &["next"], Duration::ZERO);
        assert!(fake.sent.is_empty());
    }
    #[test]
    fn a_draft_a_panel_and_a_prompt_that_changes_at_the_last_moment_get_no_keys() {
        let initial = sample(">", "manual mode on");
        for blocked in [
            sample("> draft", "manual mode on"),
            sample(">", "tab to amend · esc to cancel"),
            sample("> 1. Yes", "plan mode on"),
            sample(">", "unknown mode on"),
            Rows::default(),
        ] {
            let mut fake = Fake {
                rows: [initial.clone(), blocked].into(),
                ..Default::default()
            };
            command(&mut fake, &["next", "default"], Duration::ZERO);
            assert!(fake.sent.is_empty());
        }
    }
}
