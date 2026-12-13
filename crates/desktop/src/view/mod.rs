pub(crate) mod dashboard;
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

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Layout {
    #[default]
    Narrow,
    Medium,
    Wide,
}

impl Layout {
    fn at(width: f32) -> Self {
        if width < 760.0 {
            Self::Narrow
        } else if width < 1200.0 {
            Self::Medium
        } else {
            Self::Wide
        }
    }
}

pub(super) struct Tokens {
    /// The big empty canvas behind the content (TASK-112): one step darker
    /// than `bg` so body text reads easier; panels and cards keep `bg`.
    canvas: Color,
    bg: Color,
    panel: Color,
    raised: Color,
    line: Color,
    text: Color,
    muted: Color,
    accent: Color,
    live: Color,
    warning: Color,
    offline: Color,
    ended: Color,
}

impl Tokens {
    fn status(&self, status: fleet::Status) -> Color {
        match status {
            fleet::Status::Waiting => self.warning,
            fleet::Status::Working => self.accent,
            fleet::Status::Idle => self.live,
            fleet::Status::Offline => self.offline,
            fleet::Status::Ended => self.ended,
        }
    }
}

fn rgb(s: &str) -> Color {
    hex(s).unwrap_or(Color::WHITE)
}

fn tokens() -> Tokens {
    Tokens {
        canvas: rgb("#030509"),
        bg: rgb("#05070c"),
        panel: rgb("#0d1320").alpha(0.84),
        raised: rgb("#96beff").alpha(0.10),
        line: rgb("#a0dcff").alpha(0.14),
        text: rgb("#e8f1ff"),
        muted: rgb("#a1b3ca"),
        accent: rgb("#78f5ff"),
        live: rgb("#5cf2b4"),
        warning: rgb("#ffcb5c"),
        offline: rgb("#b49cff"),
        ended: rgb("#8794a8"),
    }
}

fn panel(t: &Tokens) -> El {
    col()
        .backdrop_blur(22.0)
        .fill(t.panel)
        .border(1.0, t.line)
        .radius(14.0)
}

/// The right padding a scrolled column needs so its content never slides
/// under the overlay scrollbar (TASK-112): the kit's own strip width, not
/// a constant on a guess.
pub(super) fn scroll_inset(s: &crate::state::State) -> f32 {
    rune_kit::ScrollBarStyle::from_kit(&s.kit).strip()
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
    let layout = s.layout;
    let backdrop = cx.window_backdrop();
    let live = s.system_material || backdrop.is_active();
    let fill = match backdrop {
        WindowBackdrop::Blur => t.canvas.alpha(0.55),
        _ if live => t.canvas.alpha(0.0),
        _ => t.canvas,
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
                let layout = Layout::at(rect[2]);
                let height_changed = rect[3] != s.height;
                s.height = rect[3];
                if layout != s.layout {
                    s.layout = layout;
                    if layout != Layout::Narrow && s.hubs_open {
                        s.hubs_open = false;
                        tx.focus(
                            if s.route == crate::state::Route::Session {
                                crate::keys::FEED
                            } else {
                                crate::keys::SEARCH
                            },
                            true,
                        );
                    }
                    if layout == Layout::Narrow
                        && tx.focused().is_some_and(|key| key.starts_with("priority-"))
                    {
                        crate::keys::focus(s, crate::state::Region::Tree, tx);
                    } else if layout == Layout::Narrow
                        && s.route == crate::state::Route::Session
                        && s.region == crate::state::Region::Tree
                    {
                        crate::keys::focus(s, crate::state::Region::Feed, tx);
                    } else if layout == Layout::Wide {
                        s.details_open = false;
                        if matches!(tx.focused(), Some("details-close" | "details-trigger")) {
                            crate::keys::focus(s, crate::state::Region::Feed, tx);
                        }
                    }
                } else if !height_changed {
                    tx.live_only();
                }
            });
    #[cfg(target_os = "macos")]
    let root = root.system_material(rune::SystemMaterial::Sidebar);
    let mut layer = Vec::new();
    let shell = shell::shell(s, &t, layout, &mut layer);
    rune_kit::root(root.child(stage).child(shell), layer)
}
