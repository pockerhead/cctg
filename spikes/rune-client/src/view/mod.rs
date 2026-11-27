//! The one view desktop, headless and web share. `rune dev --mode hot` patches these files.

mod composer;
mod detail;
mod dock;
mod list;
mod shell;

use rune::color::{Color, hex};
use rune::{Cx, El, PointerButton, PointerEvent, Tx, WindowBackdrop, col, effect, text};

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

/// Whether the OS shows the real desktop blurred through the window (TASK_FINAL item 11): an
/// active `WindowBackdrop` (Windows 11 Acrylic, Wayland Blur), or on macOS a live window, where
/// the root's `system_material` is the backdrop and rune reports `WindowBackdrop::None`. Headless,
/// web and every fallback say false, and the stage then draws its own placeholder desktop under
/// a matte base (item 12).
fn os_backdrop_live(cx: &Cx<State>) -> bool {
    #[cfg(target_os = "macos")]
    if rune::tooling::headless_run().is_none() {
        return true;
    }
    cx.window_backdrop().is_active()
}

/// The root's own fill: the dark base without an OS backdrop, none over Acrylic (DWM tints it),
/// a translucent tint over Wayland's untinted blur.
fn root_fill(t: &Tokens, backdrop: WindowBackdrop, live: bool) -> Color {
    match backdrop {
        WindowBackdrop::Blur => t.bg.alpha(0.55),
        _ if live => t.bg.alpha(0.0),
        _ => t.bg,
    }
}

fn hud(s: &State, t: &Tokens) -> El {
    text("")
        .live_text(&s.hud)
        .key("hud")
        .font(rune::tok::type_::LABEL)
        .color(t.muted)
        .pin(None, Some(4.0), Some(8.0), None)
}

pub fn view(s: &State, cx: &mut Cx<State>) -> El {
    let t = tokens();
    let narrow = cx.layout_with("root", |r| r[2] < NARROW).unwrap_or(false);
    let backdrop = cx.window_backdrop();
    let live = os_backdrop_live(cx);
    let stage = effect(STAGE)
        .key("stage")
        .effect_data(crate::stage::slot_data(live))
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
    // Overlay contents (the command palette) mount above everything (`rune_kit::root`).
    let mut layer = Vec::new();
    let shell = if narrow {
        shell::narrow(s, &t, &mut layer)
    } else {
        shell::wide(s, &t, &mut layer)
    };
    let root = col()
        .key("root")
        .w_full()
        .h_full()
        .fill(root_fill(&t, backdrop, live));
    // macOS: the native material behind the root is the frosted desktop; opaque windows and
    // headless renders draw the root's fill instead.
    #[cfg(target_os = "macos")]
    let root = root.system_material(rune::SystemMaterial::Sidebar);
    rune_kit::root(root.child(stage).child(shell).child(hud(s, &t)), layer)
}
