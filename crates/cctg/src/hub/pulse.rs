//! The frontend pulse (TASK-101): while a frontend is attached, the slots
//! actor reads the items of every working session (`SessionAsk::Items`,
//! TASK-100) with a cursor of its own, so the end of a call without
//! `PostToolUse` and an interrupt reach the fleet without waiting for
//! Telegram to take the topic's stream lines. Pure: the actor asks and
//! applies; this module only turns a page into activity signals.
//!
//! Catching up (the first reads of a session, after a pause with no
//! frontend, or when an idle session works again) applies call ends but
//! drops interrupt notes, up to and
//! including the first page that reaches the end of the file: a note read
//! late may belong to a turn that is long over. A note followed by a user
//! message in the same page is from an earlier turn too. A note that is the
//! last line of a page with more to read is held until the next page tells
//! whether a user message follows.

use tokio::time::Instant;
use transcript::{ItemBody, ItemPage, NoticeKind};

/// The pulse of one session.
#[derive(Debug, Clone)]
pub struct Pulse {
    /// The agent it reads through; another one starts the reads again.
    pub conn: u64,
    /// Next transcript byte to read.
    pub from: u64,
    /// Notes are dropped until a page reaches the end of the file.
    pub catching_up: bool,
    /// `(start, end_bound)` of a note at the end of the last page.
    pub held: Option<(u64, u64)>,
    /// The read in flight, by read id.
    pub reading: Option<u64>,
    /// When to read next.
    pub next: Instant,
    /// The agent cannot serve items (an old build, a refusal): no reads
    /// until the session gets another agent.
    pub off: bool,
    /// The session did not work at the last pump: the next turn starts with
    /// a catch-up, what was not read of the last one is old.
    pub idle: bool,
}

impl Pulse {
    pub fn new(conn: u64, from: u64, now: Instant) -> Self {
        Self {
            conn,
            from,
            catching_up: true,
            held: None,
            reading: None,
            next: now,
            off: false,
            idle: false,
        }
    }
}

/// What a page tells about a session's activity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signal {
    /// Call `id` got its result.
    ToolEnded(String),
    /// An interrupt note in the line from byte `start`, which ends at or
    /// before `end_bound` ([`super::status::Activity::interrupted_in`]).
    Interrupted { start: u64, end_bound: u64 },
}

/// The activity signals of one items page, in order. Updates `held` and
/// `catching_up`.
pub fn signals(pulse: &mut Pulse, page: &ItemPage) -> Vec<Signal> {
    let drop_notes = pulse.catching_up;
    let user_at = |from: usize| {
        page.items[from..]
            .iter()
            .any(|item| matches!(item.body, ItemBody::UserMessage { .. }))
    };
    let mut out = Vec::new();
    if let Some((start, end_bound)) = pulse.held.take()
        && !user_at(0)
    {
        out.push(Signal::Interrupted { start, end_bound });
    }
    for (at, item) in page.items.iter().enumerate() {
        match &item.body {
            ItemBody::ToolUpdate { id, .. } => out.push(Signal::ToolEnded(id.clone())),
            ItemBody::Notice {
                kind: NoticeKind::Interrupted,
                ..
            } => {
                let start = item.offset;
                let next_line = page.items[at + 1..]
                    .iter()
                    .find(|later| later.offset != start);
                let end_bound = next_line.map_or(page.to, |later| later.offset);
                if drop_notes || user_at(at + 1) {
                    continue;
                }
                if next_line.is_none() && page.more {
                    pulse.held = Some((start, end_bound));
                } else {
                    out.push(Signal::Interrupted { start, end_bound });
                }
            }
            _ => {}
        }
    }
    if !page.more {
        pulse.catching_up = false;
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use transcript::{Item, ItemBody, NoticeKind, Origin, StreamEvent};

    use super::*;
    use crate::hub::status::{Activity, INTERRUPT_NOTE};

    fn item(offset: u64, body: ItemBody) -> Item {
        Item {
            offset,
            index: 0,
            at: None,
            body,
        }
    }

    fn note(offset: u64) -> Item {
        item(
            offset,
            ItemBody::Notice {
                kind: NoticeKind::Interrupted,
                text: "[Request interrupted by user]".into(),
            },
        )
    }

    fn update(offset: u64, id: &str) -> Item {
        item(
            offset,
            ItemBody::ToolUpdate {
                id: id.into(),
                failed: false,
                output: String::new(),
                child: None,
                cut: false,
            },
        )
    }

    fn user(offset: u64) -> Item {
        item(
            offset,
            ItemBody::UserMessage {
                text: "next".into(),
                origin: Origin::Terminal,
                echo: None,
            },
        )
    }

    fn text(offset: u64) -> Item {
        item(
            offset,
            ItemBody::AgentText {
                text: "hi".into(),
                answer: None,
            },
        )
    }

    fn page(from: u64, to: u64, items: Vec<Item>, more: bool) -> ItemPage {
        ItemPage {
            from,
            to,
            items,
            more,
            reset: false,
            missing: false,
        }
    }

    fn caught_up() -> Pulse {
        let mut pulse = Pulse::new(1, 0, Instant::now());
        pulse.catching_up = false;
        pulse
    }

    #[test]
    fn the_end_bound_is_the_next_line_with_an_item_or_the_page_end() {
        let mut pulse = caught_up();
        let signals = signals(
            &mut pulse,
            &page(
                0,
                300,
                vec![note(10), text(10), text(120), note(200)],
                false,
            ),
        );
        assert_eq!(
            signals,
            [
                Signal::Interrupted {
                    start: 10,
                    end_bound: 120
                },
                Signal::Interrupted {
                    start: 200,
                    end_bound: 300
                },
            ]
        );
    }

    #[test]
    fn catching_up_drops_notes_but_ends_calls_until_a_page_reaches_the_end() {
        let mut pulse = Pulse::new(1, 0, Instant::now());
        let first = signals(
            &mut pulse,
            &page(0, 100, vec![update(0, "t1"), note(50)], true),
        );
        assert_eq!(first, [Signal::ToolEnded("t1".into())]);
        assert!(pulse.catching_up);
        assert_eq!(pulse.held, None, "a dropped note is not held");
        // The first page that reaches the end still drops its notes.
        let last = signals(&mut pulse, &page(100, 200, vec![note(150)], false));
        assert!(last.is_empty());
        assert!(!pulse.catching_up);
        let live = signals(&mut pulse, &page(200, 300, vec![note(250)], false));
        assert_eq!(
            live,
            [Signal::Interrupted {
                start: 250,
                end_bound: 300
            }]
        );
    }

    #[test]
    fn a_note_followed_by_a_user_message_is_from_an_earlier_turn() {
        let mut pulse = caught_up();
        let signals = signals(
            &mut pulse,
            &page(0, 300, vec![note(10), user(100), update(200, "t2")], false),
        );
        assert_eq!(signals, [Signal::ToolEnded("t2".into())]);
    }

    #[test]
    fn a_note_at_the_end_of_a_page_with_more_waits_for_the_next_page() {
        let mut pulse = caught_up();
        let held = signals(&mut pulse, &page(0, 100, vec![text(0), note(60)], true));
        assert!(held.is_empty());
        assert_eq!(pulse.held, Some((60, 100)));
        // A user message on the next page: the note was of a past turn.
        let dropped = signals(&mut pulse, &page(100, 200, vec![user(100)], false));
        assert!(dropped.is_empty());
        assert_eq!(pulse.held, None);

        let mut pulse = caught_up();
        signals(&mut pulse, &page(0, 100, vec![note(60)], true));
        let applied = signals(&mut pulse, &page(100, 200, vec![update(120, "t3")], false));
        assert_eq!(
            applied,
            [
                Signal::Interrupted {
                    start: 60,
                    end_bound: 100
                },
                Signal::ToolEnded("t3".into()),
            ]
        );
    }

    /// The line from 100 to 180 holds a note; the next line with an item
    /// starts at 200, so the pulse knows only `end_bound` 200.
    #[test]
    fn the_pulse_and_the_telegram_stream_take_one_note_once_in_any_order() {
        // Telegram first, then the pulse.
        let mut activity = Activity::default();
        activity.prompt();
        assert!(activity.interrupted_at(180));
        activity.prompt();
        assert!(!activity.interrupted_in(100, 200), "the same line");
        assert!(activity.in_turn());
        // The pulse first, then Telegram.
        let mut activity = Activity::default();
        activity.prompt();
        assert!(activity.interrupted_in(100, 200));
        activity.prompt();
        assert!(!activity.interrupted_at(180), "the same line");
        assert!(activity.in_turn());
        // The next note passes either way.
        assert!(activity.interrupted_at(260));
        activity.prompt();
        assert!(activity.interrupted_in(300, 350));
        activity.prompt();
        assert!(!activity.interrupted_in(300, 350), "read again");
        assert!(activity.interrupted_at(420));
    }

    /// The Telegram stream (`StreamEvent::Note` with [`INTERRUPT_NOTE`]) and
    /// the items (`NoticeKind::Interrupted`) call the same lines notes.
    #[test]
    fn both_readers_find_the_same_interrupt_lines_in_every_fixture() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../transcript/tests/fixtures");
        let mut notes = 0;
        for entry in std::fs::read_dir(&dir).expect("fixtures") {
            let path = entry.expect("entry").path();
            if path.extension().is_none_or(|ext| ext != "jsonl") {
                continue;
            }
            let text = std::fs::read_to_string(&path).expect("fixture");
            let mut offset = 0u64;
            for line in text.split_inclusive('\n') {
                let by_stream = transcript::stream_events(line).iter().any(|event| {
                    matches!(event, StreamEvent::Note(note) if note.starts_with(INTERRUPT_NOTE))
                });
                let by_items = transcript::claude::line_items(line, offset)
                    .iter()
                    .any(|item| {
                        matches!(
                            item.body,
                            ItemBody::Notice {
                                kind: NoticeKind::Interrupted,
                                ..
                            }
                        )
                    });
                assert_eq!(by_stream, by_items, "{} at byte {offset}", path.display());
                notes += usize::from(by_items);
                offset += line.len() as u64;
            }
        }
        assert!(notes > 0, "the fixtures hold interrupt notes");
    }
}
