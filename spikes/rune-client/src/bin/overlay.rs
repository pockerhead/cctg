//! Criterion 6 mini-spike: one transparent, borderless, topmost, click-through window with a
//! "pet" in it. Clicks pass to the window below everywhere except over the pet. A
//! click-through window gets no pointer events, so hover comes from the OS cursor, read in
//! `poll` (Windows: `GetCursorPos`, as `claude-tyan` does), and toggles
//! `WindowHandle::set_click_through(!over_pet)`.

use std::sync::{Arc, Mutex};

use rune::{AppSpec, Color, Cx, El, Tx, WindowHandle, WindowOptions, WindowSpec, el, text};

/// Window size and the pet's rect inside it, in points.
const WINDOW: (f32, f32) = (360.0, 360.0);
const PET: [f32; 4] = [110.0, 110.0, 140.0, 140.0];
/// The window's top-left corner relative to the primary display's origin, in physical pixels.
const OFFSET: (i32, i32) = (120, 120);
/// How often `poll` reads the cursor (Hz).
const CURSOR_HZ: f64 = 30.0;

struct State {
    /// The window's physical origin and scale, to map the OS cursor into points.
    origin: (i32, i32),
    scale: f64,
    /// A real window, not a headless run (`--snap`, `--tree`, ...): only then `poll` keeps
    /// waking to read the cursor, so headless runs settle.
    windowed: bool,
    over: bool,
    clicks: u32,
    window: Arc<Mutex<Option<WindowHandle>>>,
}

/// Whether a cursor at physical desktop pixel `cursor` is over the pet.
fn over_pet(cursor: (i32, i32), origin: (i32, i32), scale: f64) -> bool {
    let x = (f64::from(cursor.0 - origin.0) / scale) as f32;
    let y = (f64::from(cursor.1 - origin.1) / scale) as f32;
    let [px, py, pw, ph] = PET;
    x >= px && x < px + pw && y >= py && y < py + ph
}

#[cfg(windows)]
fn cursor() -> Option<(i32, i32)> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut p = POINT { x: 0, y: 0 };
    // SAFETY: GetCursorPos writes one POINT through a valid pointer.
    (unsafe { GetCursorPos(&mut p) } != 0).then_some((p.x, p.y))
}

/// Not done off Windows in this spike: the window stays click-through there.
#[cfg(not(windows))]
fn cursor() -> Option<(i32, i32)> {
    None
}

fn poll(s: &mut State, t: f64, tx: &mut Tx) -> bool {
    if !s.windowed {
        return false;
    }
    tx.wake_at(t + 1.0 / CURSOR_HZ);
    // Until `on_created` has run there is no window to toggle yet.
    let Some(window) = s.window.lock().ok().and_then(|w| w.clone()) else {
        return false;
    };
    let over = cursor().is_some_and(|c| over_pet(c, s.origin, s.scale));
    if over == s.over {
        return false;
    }
    s.over = over;
    if let Err(e) = window.set_click_through(!over) {
        eprintln!("overlay: set_click_through: {e}");
    }
    true
}

fn view(s: &State, _: &mut Cx<State>) -> El {
    let [x, y, w, h] = PET;
    let fill = if s.over {
        Color {
            r: 0.35,
            g: 0.85,
            b: 0.75,
            a: 0.95,
        }
    } else {
        Color {
            r: 0.25,
            g: 0.55,
            b: 0.95,
            a: 0.85,
        }
    };
    // The root has no fill: everything outside the pet stays at alpha 0.
    el().w_full().h_full().child(
        el().key("pet")
            .size(w, h)
            .radius(28.0)
            .fill(fill)
            .pin(Some(x), Some(y), None, None)
            .padding(16.0)
            .child(text(format!("pet · {} clicks", s.clicks)))
            .on_press(|s: &mut State| s.clicks += 1),
    )
}

/// rune's headless flags, as its own overlay example tells them apart (`examples/overlay`).
fn headless_args() -> bool {
    std::env::args().any(|a| {
        matches!(
            a.as_str(),
            "--snap"
                | "--trace"
                | "--tree"
                | "--frames"
                | "--strip"
                | "--first-pixels"
                | "--list-scenes"
                | "--list-windows"
                | "--script"
        )
    })
}

fn main() {
    let windowed = !headless_args();
    rune::run_windows(move |displays| {
        let display = displays.iter().find(|d| d.primary).or(displays.first());
        let (origin, scale) = display.map_or(((0, 0), 1.0), |d| {
            ((d.position.0 + OFFSET.0, d.position.1 + OFFSET.1), d.scale)
        });
        let window = Arc::new(Mutex::new(None));
        let state = State {
            origin,
            scale,
            windowed,
            over: false,
            clicks: 0,
            window: window.clone(),
        };
        let spec = AppSpec {
            poll: Some(poll),
            min_size: Some((0.0, 0.0)),
            // The window's state is supplied below; this one only backs tools that ask the spec.
            ..AppSpec::new(
                "cctg overlay spike",
                WINDOW,
                || State {
                    origin: (0, 0),
                    scale: 1.0,
                    windowed: false,
                    over: false,
                    clicks: 0,
                    window: Arc::default(),
                },
                view,
            )
        };
        // Explicit fields, no preset: in claude-tyan the overlay preset's physical size left
        // the window opaque white on Windows.
        let options = WindowOptions {
            transparent: true,
            borderless: true,
            always_on_top: true,
            click_through: true,
            resizable: false,
            min_size: Some((0.0, 0.0)),
            position: Some(origin),
            ..Default::default()
        };
        vec![
            WindowSpec::new("overlay", spec)
                .state(state)
                .options(options)
                .on_created(move |handle| {
                    if let Ok(mut w) = window.lock() {
                        *w = Some(handle);
                    }
                }),
        ]
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pet_hit_maps_physical_pixels_to_points() {
        let origin = (100, 50);
        // Scale 1.5: the pet spans points 110..250, physical 265..475 from the origin.
        assert!(!over_pet((100 + 164, 50 + 200), origin, 1.5));
        assert!(over_pet((100 + 166, 50 + 200), origin, 1.5));
        assert!(over_pet((100 + 374, 50 + 374), origin, 1.5));
        assert!(!over_pet((100 + 376, 50 + 200), origin, 1.5));
        assert!(!over_pet((0, 0), origin, 1.0));
    }
}
