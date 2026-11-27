//! The conversation: one virtualized scroll of messages. Rows have no hover handlers (hover
//! would commit on every scrolled frame); only mounted rows are built. The scroll is the feed
//! region: one Tab stop that owns its keys (`keys::feed`), with a keyboard cursor on a message.

use rune::tok::type_;
use rune::{El, GrowthSpec, ScrollSpec, col, el, memo, text};
use rune_kit::Markdown;
use rune_kit::diff::{DiffMode, DiffState, DiffView};

use super::Tokens;
use super::detail::tools;
use crate::fixture::{Msg, Role};
use crate::keys;
use crate::state::State;

/// Row background (the hot-reload check edits this colour).
const ROW_FILL: &str = "#96beff";

/// A diff's line height and file header (rune-kit `DiffView`), to size it to its content so it
/// never scrolls inside the conversation.
const DIFF_LINE: f32 = 20.0;
const DIFF_HEADER: f32 = 44.0;

/// Columns a code line holds before it wraps, at the conversation's usual width: the whole
/// row unified, half of it split. An estimate: a narrower window gets more wrapped lines, and
/// the box then clips its last rows.
const WRAP_UNIFIED: usize = 80;
const WRAP_SPLIT: usize = 30;

fn diff_height(d: &DiffState) -> f32 {
    let file = &d.files()[0];
    let wrap = match d.mode() {
        DiffMode::Unified => WRAP_UNIFIED,
        DiffMode::Split => WRAP_SPLIT,
    };
    let rows_of = |l: &rune_kit::diff::Line| 1 + l.text.chars().count() / wrap;
    let lines = file.hunks.iter().flat_map(|h| &h.lines);
    let rows: usize = match d.mode() {
        DiffMode::Unified => lines.map(rows_of).sum(),
        // Split puts a removed line beside the added line it pairs with: count the added side
        // once for such pairs.
        DiffMode::Split => lines
            .filter(|l| !(l.kind == rune_kit::diff::LineKind::Added && l.pair.is_some()))
            .map(rows_of)
            .sum(),
    };
    DIFF_HEADER + (rows + file.hunks.len()) as f32 * DIFF_LINE + 8.0
}

/// The `Edit` call's diff: rune-kit `DiffView` (unified or split, word-level changes, syntax
/// colours) in a box its content fits.
fn diff(s: &State, m: &Msg) -> Option<El> {
    let d = s.diffs.get(&m.id)?;
    let (get, get_mut) = (m.id.clone(), m.id.clone());
    let view = DiffView::new(
        move |s: &State| &s.diffs[&get],
        move |s: &mut State| s.diffs.get_mut(&get_mut).expect("diff of an edit"),
    )
    .key(format!("diff-{}", m.id))
    .build(s, &s.kit);
    Some(
        col()
            .key(format!("diff-box-{}", m.id))
            .w_full()
            .h(diff_height(d))
            .radius(8.0)
            .clip_rounded(8.0)
            .child(view),
    )
}

fn message(s: &State, m: &Msg, cursor: bool, t: &Tokens) -> El {
    let (who, color) = match m.role {
        Role::User => ("you", t.accent),
        Role::Assistant => ("claude", t.muted),
    };
    let fill = super::rgb(ROW_FILL).alpha(if m.role == Role::User { 0.07 } else { 0.0 });
    let mut row = col()
        .w_full()
        .px(16.0)
        .py(8.0)
        .gap(4.0)
        .fill(fill)
        .child(text(who).font(type_::LABEL).color(color))
        .child(
            Markdown::new(m.text.clone())
                .selectable(true)
                .wrap_anywhere(true)
                .build(&s.kit),
        );
    if cursor {
        // The keyboard cursor: an accent bar at the row's leading edge.
        row = row.child(
            el().key("cursor")
                .absolute(2.0, 6.0)
                .w(3.0)
                .h_full()
                .radius(1.5)
                .fill(t.accent),
        );
    }
    for call in &m.tools {
        row = row.child(tools(call, s.detail, t));
    }
    if let Some(d) = diff(s, m) {
        row = row.child(d);
    }
    row
}

pub(super) fn conversation(s: &State, t: &Tokens) -> El {
    let scroll_y = s.scroll_y.clone();
    let rows = col()
        .key("rows")
        .w_full()
        .growth(GrowthSpec::default())
        .virtual_rows(
            s.msgs.len(),
            120.0,
            |s: &State, i| format!("msg-{}", s.msgs[i].id).into(),
            |s: &State, i| {
                let m = &s.msgs[i];
                let t = super::tokens();
                let cursor = s.cursor == Some(i);
                memo(
                    format!("m{}", m.id),
                    (s.detail, m.text.len(), cursor, s.diff_rev),
                    || message(s, m, cursor, &t),
                )
            },
        );
    col()
        .key(keys::FEED)
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .scroll(ScrollSpec { stick_bottom: true })
        .scroll_anchor()
        .focusable(true)
        .focus_ring(2.0, -2.0, t.accent)
        .on_key(keys::feed)
        .on_scroll_offset(move |p| {
            scroll_y.set(p.offset[1]);
        })
        .child(rows)
}
