//! The full-window background under the glass panels: the uniform block, the motion rules (Q4
//! option a: fog, floor and particles are static; only the pointer light and the click ring move,
//! and nothing moves under reduced motion) and the compositor that draws `stage.wgsl` into the
//! `STAGE` effect slot, under everything else rune draws.

use std::collections::HashMap;

use rune::compose::{Compositor, DeviceKey, Frame};

use crate::state::State;

/// `El::effect` mark of the background slot.
pub const STAGE: u32 = 1;

/// How long the click ring travels, seconds.
pub const RING_SECONDS: f32 = 0.9;

/// Fixed time the static layers are drawn at (one value, never advancing).
pub const T_STATIC: f32 = 12.0;

pub const FLAG_LIGHT: u32 = 1;
pub const FLAG_RING: u32 = 2;
/// The frame blends sRGB-encoded values (`Frame::srgb_blend`): the shader writes them as is.
pub const FLAG_SRGB: u32 = 4;
/// An OS backdrop is live behind the window: no base, only premultiplied light.
pub const FLAG_TRANSLUCENT: u32 = 8;

/// `El::effect_data` of the stage slot: `[1, 0, 0, 0]` when the OS backdrop shows through.
pub fn slot_data(translucent: bool) -> [f32; 4] {
    [if translucent { 1.0 } else { 0.0 }, 0.0, 0.0, 0.0]
}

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

/// GPU objects made on one device.
struct StageGpu {
    key: DeviceKey,
    module: wgpu::ShaderModule,
    layout: wgpu::PipelineLayout,
    buffer: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
}

impl StageGpu {
    fn new(device: &wgpu::Device, key: DeviceKey) -> StageGpu {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("stage"),
            source: wgpu::ShaderSource::Wgsl(include_str!("stage.wgsl").into()),
        });
        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("stage"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("stage"),
            bind_group_layouts: &[Some(&bgl)],
            immediate_size: 0,
        });
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("stage uniforms"),
            size: std::mem::size_of::<Uniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("stage"),
            layout: &bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: buffer.as_entire_binding(),
            }],
        });
        StageGpu {
            key,
            module,
            layout,
            buffer,
            bind_group,
            pipelines: HashMap::new(),
        }
    }

    fn pipeline(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
    ) -> &wgpu::RenderPipeline {
        let (module, layout) = (&self.module, &self.layout);
        self.pipelines.entry(format).or_insert_with(|| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("stage"),
                layout: Some(layout),
                vertex: wgpu::VertexState {
                    module,
                    entry_point: Some("vs"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                fragment: Some(wgpu::FragmentState {
                    module,
                    entry_point: Some("fs"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
        })
    }
}

/// Draws the hologram in the `STAGE` slot, then rune's frame over it, in one pass.
#[derive(Default)]
pub struct Stage {
    gpu: Option<StageGpu>,
    ring_seq: u32,
    ring_age: Option<f32>,
    animating: bool,
}

impl Stage {
    fn ring_age(&mut self, seq: u32, dt: f32) -> Option<f32> {
        if seq != self.ring_seq {
            self.ring_seq = seq;
            self.ring_age = Some(0.0);
        } else if let Some(age) = &mut self.ring_age {
            *age += dt;
            if *age >= RING_SECONDS {
                self.ring_age = None;
            }
        }
        self.ring_age
    }
}

/// The GPU backend's name, as the console and the frame counter show it (`Dx12`, `Vulkan`,
/// `Metal`, `BrowserWebGpu`, `Gl`).
fn backend_name(f: &Frame<'_, State>) -> String {
    f.adapter()
        .map(|a| format!("{:?}", a.get_info().backend))
        .unwrap_or_else(|| "none".into())
}

impl Compositor<State> for Stage {
    fn render(&mut self, f: &mut Frame<'_, State>) {
        let key = f.device_key();
        if self.gpu.as_ref().is_none_or(|g| g.key != key) {
            self.gpu = Some(StageGpu::new(f.device, key));
            let backend = backend_name(f);
            #[cfg(target_arch = "wasm32")]
            web_sys::console::log_1(&format!("rune-client backend={backend}").into());
            #[cfg(not(target_arch = "wasm32"))]
            eprintln!("rune-client backend={backend}");
            f.rt.state.backend = backend;
        }
        let ring = f.rt.state.ring;
        let ring_age = self.ring_age(ring.seq, f.dt as f32);
        let reduced = f.rt.system_reduced_motion();
        let slot = f.rt.effect_slot(STAGE).map(|s| (s.scale, s.data[0] != 0.0));
        let (scale, translucent) = slot.unwrap_or((1.0, false));
        let pointer = f.rt.state.pointer.get().map(|v| v * scale);
        let (mut u, animating) = frame_params(reduced, ring_age, pointer);
        self.animating = animating;
        u.res = [f.size.0 as f32, f.size.1 as f32];
        u.ring_at = ring.at.map(|v| v * scale);
        if f.srgb_blend() {
            u.flags |= FLAG_SRGB;
        }
        if translucent {
            u.flags |= FLAG_TRANSLUCENT;
        }

        let Some(mut gpu) = self.gpu.take() else {
            return;
        };
        let device = f.device;
        gpu.pipeline(device, f.format);
        f.write_buffer(&gpu.buffer, 0, bytemuck::bytes_of(&u));
        let clear = f.rt.clear_color();
        f.ui.set_fade_stops(f.rt.fade_stops());
        f.ui.prepare(
            f.device,
            f.queue,
            &mut f.rt.text.atlas,
            &f.rt.instances,
            f.size,
        );
        f.ui.draw_with(f.encoder, f.target, clear, &mut |pass, site| {
            if site.mark != STAGE {
                return;
            }
            pass.set_pipeline(gpu.pipeline(device, site.format));
            pass.set_bind_group(0, &gpu.bind_group, &[]);
            pass.draw(0..3, 0..1);
        });
        self.gpu = Some(gpu);
    }

    fn release_gpu(&mut self) {
        self.gpu = None;
    }

    fn animating(&self) -> bool {
        self.animating
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uniforms_are_16_byte_aligned() {
        assert_eq!(std::mem::size_of::<Uniforms>() % 16, 0);
    }
}
