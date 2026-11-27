//! The one view desktop, headless and web share. `rune dev --mode hot` patches these files.

mod composer;
mod detail;
mod list;
mod shell;

use rune::color::{Color, hex};
use rune::{Cx, El, PointerButton, PointerEvent, Tx, col, effect};

use crate::stage::STAGE;
use crate::state::State;

/// Below this window width the layout is one column (the prototype's `#mob-*`).
pub const NARROW: f32 = 600.0;

pub(crate) fn rgb(s: &str) -> Color {
    hex(s).unwrap_or(Color {
        r: 1.0,
        g: 0.0,
        b: 1.0,
        a: 1.0,
    })
}

/// Prototype v4 tokens (`maw/design/proto/index.html`).
pub(crate) struct Tokens {
    pub bg: Color,
    pub panel: Color,
    pub raised: Color,
    pub line: Color,
    pub text: Color,
    pub muted: Color,
    pub accent: Color,
    pub live: Color,
}

pub(crate) fn tokens() -> Tokens {
    Tokens {
        bg: rgb("#05070c"),
        panel: rgb("#0d1320").alpha(0.78),
        raised: rgb("#96beff").alpha(0.06),
        line: rgb("#a0dcff").alpha(0.12),
        text: rgb("#e8f1ff"),
        muted: rgb("#8fa3bd"),
        accent: rgb("#78f5ff"),
        live: rgb("#5cf2b4"),
    }
}

pub fn view(s: &State, cx: &mut Cx<State>) -> El {
    let t = tokens();
    let narrow = cx.layout_with("root", |r| r[2] < NARROW).unwrap_or(false);
    let stage = effect(STAGE)
        .key("stage")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .on_pointer_move_local(|s: &mut State, p: PointerEvent, tx: &mut Tx| {
            s.pointer.set([p.window_x, p.window_y]);
            tx.live_only();
        })
        .on_any_press(
            |s: &mut State, _: PointerButton, p: PointerEvent, tx: &mut Tx| {
                s.ring.seq = s.ring.seq.wrapping_add(1);
                s.ring.at = [p.window_x, p.window_y];
                tx.live_only();
            },
        );
    let shell = if narrow {
        shell::narrow(s, &t)
    } else {
        shell::wide(s, &t)
    };
    col()
        .key("root")
        .w_full()
        .h_full()
        .fill(t.bg)
        .child(stage)
        .child(shell)
}
