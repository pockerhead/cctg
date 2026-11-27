//! The full-window background under the glass panels. This slice holds the parts the headless
//! tests check without a GPU: the uniform block and the motion rules (Q4 option a: fog, floor
//! and particles are static; only the pointer light and the click ring move, and nothing moves
//! under reduced motion). The compositor that draws it comes with step 6.

/// `El::effect` mark of the background slot.
pub const STAGE: u32 = 1;

/// How long the click ring travels, seconds.
pub const RING_SECONDS: f32 = 0.9;

/// Fixed time the static layers are drawn at (one value, never advancing).
pub const T_STATIC: f32 = 12.0;

pub const FLAG_LIGHT: u32 = 1;
pub const FLAG_RING: u32 = 2;

/// The shader's uniform block, 16-byte aligned (48 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Uniforms {
    pub res: [f32; 2],
    pub t_static: f32,
    pub ring_age: f32,
    pub m: [f32; 2],
    pub ring_at: [f32; 2],
    pub flags: u32,
    pub _pad: [u32; 3],
}

/// Uniforms for one frame, and whether the background still moves on its own (the ring is in
/// flight). `ring_age` is seconds since the last click, `None` before any. `res`, `m` and
/// `ring_at` are filled by the caller in device pixels; this decides only what is on.
pub fn frame_params(
    reduced_motion: bool,
    ring_age: Option<f32>,
    pointer: [f32; 2],
) -> (Uniforms, bool) {
    let mut u = Uniforms {
        t_static: T_STATIC,
        m: pointer,
        ..Uniforms::default()
    };
    if reduced_motion {
        return (u, false);
    }
    u.flags |= FLAG_LIGHT;
    let flying = matches!(ring_age, Some(age) if (0.0..RING_SECONDS).contains(&age));
    if let (true, Some(age)) = (flying, ring_age) {
        u.flags |= FLAG_RING;
        u.ring_age = age;
    }
    (u, flying)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uniforms_are_16_byte_aligned() {
        assert_eq!(std::mem::size_of::<Uniforms>() % 16, 0);
    }
}
