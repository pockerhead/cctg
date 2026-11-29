mod detail;
mod dock;
pub(crate) mod fleet;
pub(crate) mod list;
mod shell;
pub(crate) mod tree;

use crate::{stage, state::State};
use rune::color::{Color, hex};
use rune::tok::type_;
use rune::{Cx, El, PointerButton, PointerEvent, Tx, WindowBackdrop, col, effect, el, text};

pub const NARROW: f32 = 600.0;

pub(super) struct Tokens {
    bg: Color,
    panel: Color,
    raised: Color,
    line: Color,
    text: Color,
    muted: Color,
    accent: Color,
    live: Color,
    warning: Color,
}

fn rgb(s: &str) -> Color {
    hex(s).unwrap_or(Color::WHITE)
}

fn tokens() -> Tokens {
    Tokens {
        bg: rgb("#05070c"),
        panel: rgb("#0d1320").alpha(0.84),
        raised: rgb("#96beff").alpha(0.10),
        line: rgb("#a0dcff").alpha(0.14),
        text: rgb("#e8f1ff"),
        muted: rgb("#a1b3ca"),
        accent: rgb("#78f5ff"),
        live: rgb("#5cf2b4"),
        warning: rgb("#ffd395"),
    }
}

fn panel(t: &Tokens) -> El {
    col()
        .backdrop_blur(22.0)
        .fill(t.panel)
        .border(1.0, t.line)
        .radius(14.0)
}

fn button(key: &str, label: impl Into<String>, t: &Tokens) -> El {
    el().key(key)
        .role("button")
        .focusable(true)
        .focus_ring(2.0, 1.0, t.accent)
        .min_h(32.0)
        .px(10.0)
        .center()
        .radius(8.0)
        .fill(t.raised)
        .child(text(label.into()).font(type_::LABEL).color(t.text))
}

pub fn view(s: &State, cx: &mut Cx<State>) -> El {
    let t = tokens();
    let narrow = cx.layout_with("root", |r| r[2] < NARROW).unwrap_or(false);
    let backdrop = cx.window_backdrop();
    let live = s.system_material || backdrop.is_active();
    let fill = match backdrop {
        WindowBackdrop::Blur => t.bg.alpha(0.55),
        _ if live => t.bg.alpha(0.0),
        _ => t.bg,
    };
    let stage = effect(stage::STAGE)
        .key("stage")
        .effect_data(stage::slot_data(live))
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
    let root =
        col()
            .key("root")
            .w_full()
            .h_full()
            .fill(fill)
            .on_layout_tx(|s: &mut State, rect, tx| {
                let narrow = rect[2] < NARROW;
                if narrow != s.narrow {
                    s.set_narrow(narrow);
                    if narrow
                        && s.route == crate::state::Route::Session
                        && s.region == crate::state::Region::Tree
                    {
                        s.region = crate::state::Region::Feed;
                        tx.focus(crate::keys::FEED, true);
                    } else if tx.focused() == Some(crate::keys::FEED) {
                        tx.focus(crate::keys::FEED, true);
                    }
                } else {
                    tx.live_only();
                }
            });
    #[cfg(target_os = "macos")]
    let root = root.system_material(rune::SystemMaterial::Sidebar);
    let mut layer = Vec::new();
    let shell = shell::shell(s, &t, narrow, &mut layer);
    rune_kit::root(root.child(stage).child(shell), layer)
}
