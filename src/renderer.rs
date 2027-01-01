use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::Arc;

use wlcast_core::decoder::{blit_slot_to_xrgb8888, DecodedFrame};
use wlcast_proto::AtlasSlot;
use winit::window::Window;

/// Abstract renderer supporting both GPU (`WgpuRenderer`) and zero-GPU CPU (`SoftbufferRenderer`).
pub trait Renderer {
    fn backend_name(&self) -> &'static str;
    fn register_window(&mut self, win_id: u32, window: Arc<Window>) -> Result<(), String>;
    fn resize_window(&mut self, win_id: u32, width: u32, height: u32);
    fn remove_window(&mut self, win_id: u32);
    fn upload_frame(&mut self, frame: &DecodedFrame);
    fn render_window(
        &mut self,
        win_id: u32,
        slot: &AtlasSlot,
        atlas_w: u16,
        atlas_h: u16,
        remote_scale: f32,
        local_scale: f32,
    );
}

/// Compute normalized atlas UV rect (with half-texel inset to prevent linear-filter bleed
/// across packed atlas slots on fractional HiDPI scales) and NDC quad scale taking both
/// `remote_scale` (buffer scale on the server) and `local_scale` (winit DPI factor) into account.
pub(crate) fn compute_slot_uniforms(
    slot: &AtlasSlot,
    atlas_w: u16,
    atlas_h: u16,
    remote_scale: f32,
    local_scale: f32,
    surf_w: u32,
    surf_h: u32,
) -> ([f32; 4], [f32; 4]) {
    let aw = atlas_w.max(1) as f32;
    let ah = atlas_h.max(1) as f32;
    let r_scale = if remote_scale.is_finite() {
        remote_scale.max(0.25)
    } else {
        1.0
    };
    let l_scale = if local_scale.is_finite() {
        local_scale.max(0.25)
    } else {
        1.0
    };
    let sw = surf_w.max(1) as f32;
    let sh = surf_h.max(1) as f32;

    let (u0, uw) = if slot.w > 1 {
        ((slot.x as f32 + 0.5) / aw, (slot.w as f32 - 1.0) / aw)
    } else {
        (slot.x as f32 / aw, slot.w as f32 / aw)
    };
    let (v0, vh) = if slot.h > 1 {
        ((slot.y as f32 + 0.5) / ah, (slot.h as f32 - 1.0) / ah)
    } else {
        (slot.y as f32 / ah, slot.h as f32 / ah)
    };

    // slot.w / r_scale = logical width; * l_scale = target physical pixels on client surface.
    let sx = ((slot.w as f32 / r_scale) * l_scale) / sw;
    let sy = ((slot.h as f32 / r_scale) * l_scale) / sh;

    ([u0, v0, uw, vh], [sx, sy, 0.0, 0.0])
}

/// Create the optimal renderer: prefers GPU (`WgpuRenderer`) when feature `gpu` is enabled
/// and a GPU adapter is present, automatically falling back to `SoftbufferRenderer`.
pub fn create_renderer(force_software: bool) -> Box<dyn Renderer> {
    #[cfg(feature = "gpu")]
    if !force_software {
        match WgpuRenderer::try_new() {
            Ok(r) => {
                tracing::info!("renderer backend: {}", r.backend_name());
                return Box::new(r);
            }
            Err(e) => {
                tracing::warn!("wgpu unavailable ({e}), falling back to softbuffer CPU renderer");
            }
        }
    }
    let _ = force_software;
    let r = SoftbufferRenderer::new();
    tracing::info!("renderer backend: {}", r.backend_name());
    Box::new(r)
}

/// Zero-GPU CPU renderer using `softbuffer` (GDI / MIT-SHM / wl_shm / CoreGraphics).
pub struct SoftbufferRenderer {
    surfaces: HashMap<u32, softbuffer::Surface<Arc<Window>, Arc<Window>>>,
    sizes: HashMap<u32, (u32, u32)>,
    latest_frame: Option<DecodedFrame>,
}

impl SoftbufferRenderer {
    pub fn new() -> Self {
        Self {
            surfaces: HashMap::new(),
            sizes: HashMap::new(),
            latest_frame: None,
        }
    }
}

impl Renderer for SoftbufferRenderer {
    fn backend_name(&self) -> &'static str {
        "softbuffer (CPU)"
    }

    fn register_window(&mut self, win_id: u32, window: Arc<Window>) -> Result<(), String> {
        let size = window.inner_size();
        let context = softbuffer::Context::new(window.clone()).map_err(|e| e.to_string())?;
        let mut surface =
            softbuffer::Surface::new(&context, window).map_err(|e| e.to_string())?;
        if let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) {
            let _ = surface.resize(w, h);
        }
        self.sizes.insert(win_id, (size.width, size.height));
        self.surfaces.insert(win_id, surface);
        Ok(())
    }

    fn resize_window(&mut self, win_id: u32, width: u32, height: u32) {
        self.sizes.insert(win_id, (width, height));
        if let Some(surface) = self.surfaces.get_mut(&win_id) {
            if let (Some(w), Some(h)) = (NonZeroU32::new(width), NonZeroU32::new(height)) {
                let _ = surface.resize(w, h);
            }
        }
    }

    fn remove_window(&mut self, win_id: u32) {
        self.surfaces.remove(&win_id);
        self.sizes.remove(&win_id);
    }

    fn upload_frame(&mut self, frame: &DecodedFrame) {
        self.latest_frame = Some(frame.clone());
    }

    fn render_window(
        &mut self,
        win_id: u32,
        slot: &AtlasSlot,
        _atlas_w: u16,
        _atlas_h: u16,
        _remote_scale: f32,
        _local_scale: f32,
    ) {
        let (Some(frame), Some(surface), Some(&(w, h))) = (
            self.latest_frame.as_ref(),
            self.surfaces.get_mut(&win_id),
            self.sizes.get(&win_id),
        ) else {
            return;
        };
        if w == 0 || h == 0 {
            return;
        }
        if let Ok(mut buf) = surface.buffer_mut() {
            blit_slot_to_xrgb8888(frame, slot, &mut buf, w as usize, h as usize);
            let _ = buf.present();
        }
    }
}

#[cfg(feature = "gpu")]
mod gpu_backend {
    use super::*;

    const SHADER_WGSL: &str = r#"
struct Uniforms {
    uv_rect: vec4<f32>,   // x, y, w, h in normalized atlas UV
    ndc_scale: vec4<f32>, // sx, sy (slot_px / surface_px), pad, pad
};

@group(0) @binding(0) var y_tex: texture_2d<f32>;
@group(0) @binding(1) var u_tex: texture_2d<f32>;
@group(0) @binding(2) var v_tex: texture_2d<f32>;
@group(0) @binding(3) var tex_sampler: sampler;
@group(1) @binding(0) var<uniform> u: Uniforms;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 1.0),
    );
    let c = corners[idx];
    let x = -1.0 + 2.0 * c.x * u.ndc_scale.x;
    let y =  1.0 - 2.0 * c.y * u.ndc_scale.y;
    var out: VsOut;
    out.pos = vec4<f32>(x, y, 0.0, 1.0);
    out.uv = u.uv_rect.xy + c * u.uv_rect.zw;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let y = textureSample(y_tex, tex_sampler, in.uv).r - (16.0 / 255.0);
    let u_val = textureSample(u_tex, tex_sampler, in.uv).r - 0.5;
    let v_val = textureSample(v_tex, tex_sampler, in.uv).r - 0.5;

    let y_scaled = max(y, 0.0) * 1.164383;
    let r = clamp(y_scaled + 1.596027 * v_val, 0.0, 1.0);
    let g = clamp(y_scaled - 0.391762 * u_val - 0.812968 * v_val, 0.0, 1.0);
    let b = clamp(y_scaled + 2.017232 * u_val, 0.0, 1.0);
    return vec4<f32>(r, g, b, 1.0);
}
"#;

    #[repr(C)]
    #[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
    struct Uniforms {
        uv_rect: [f32; 4],
        ndc_scale: [f32; 4],
    }

    struct GpuWindow {
        surface: wgpu::Surface<'static>,
        config: wgpu::SurfaceConfiguration,
        minimized: bool,
        uniform_buf: wgpu::Buffer,
        uniform_bg: wgpu::BindGroup,
    }

    struct AtlasTextures {
        w: u32,
        h: u32,
        y_tex: wgpu::Texture,
        u_tex: wgpu::Texture,
        v_tex: wgpu::Texture,
        bind_group: wgpu::BindGroup,
    }

    pub struct WgpuRenderer {
        instance: wgpu::Instance,
        adapter: wgpu::Adapter,
        device: wgpu::Device,
        queue: wgpu::Queue,
        tex_bgl: wgpu::BindGroupLayout,
        uni_bgl: wgpu::BindGroupLayout,
        sampler: wgpu::Sampler,
        pipeline: Option<(wgpu::TextureFormat, wgpu::RenderPipeline)>,
        atlas: Option<AtlasTextures>,
        windows: HashMap<u32, GpuWindow>,
    }

    impl WgpuRenderer {
        pub fn try_new() -> Result<Self, String> {
            let instance = wgpu::Instance::default();
            let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                force_fallback_adapter: false,
                compatible_surface: None,
                apply_limit_buckets: false,
            }))
            .map_err(|e| format!("no GPU adapter: {e:?}"))?;

            let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                label: Some("seam-device"),
                ..Default::default()
            }))
            .map_err(|e| format!("request_device failed: {e}"))?;

            let tex_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("seam-tex-bgl"),
                entries: &[
                    tex_entry(0),
                    tex_entry(1),
                    tex_entry(2),
                    wgpu::BindGroupLayoutEntry {
                        binding: 3,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });

            let uni_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("seam-uni-bgl"),
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                }],
            });

            let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            });

            Ok(Self {
                instance,
                adapter,
                device,
                queue,
                tex_bgl,
                uni_bgl,
                sampler,
                pipeline: None,
                atlas: None,
                windows: HashMap::new(),
            })
        }

        fn ensure_pipeline(&mut self, format: wgpu::TextureFormat) {
            if self.pipeline.as_ref().is_some_and(|(f, _)| *f == format) {
                return;
            }
            let shader = self.device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("seam-yuv-shader"),
                source: wgpu::ShaderSource::Wgsl(SHADER_WGSL.into()),
            });
            let layout = self.device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("seam-pipeline-layout"),
                bind_group_layouts: &[Some(&self.tex_bgl), Some(&self.uni_bgl)],
                immediate_size: 0,
            });
            let pipeline = self.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("seam-pipeline"),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs_main"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(wgpu::BlendState::REPLACE),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            });
            self.pipeline = Some((format, pipeline));
        }

        fn ensure_atlas(&mut self, w: u32, h: u32) {
            if self.atlas.as_ref().is_some_and(|a| a.w == w && a.h == h) {
                return;
            }
            let mk_tex = |label, tw, th| {
                self.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size: wgpu::Extent3d {
                        width: tw,
                        height: th,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::R8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                    texture_binding_view_dimension: None,
                })
            };
            let y_tex = mk_tex("atlas-y", w, h);
            let u_tex = mk_tex("atlas-u", w / 2, h / 2);
            let v_tex = mk_tex("atlas-v", w / 2, h / 2);
            let y_view = y_tex.create_view(&Default::default());
            let u_view = u_tex.create_view(&Default::default());
            let v_view = v_tex.create_view(&Default::default());

            let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("seam-atlas-bg"),
                layout: &self.tex_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&y_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&u_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(&v_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                ],
            });
            self.atlas = Some(AtlasTextures {
                w,
                h,
                y_tex,
                u_tex,
                v_tex,
                bind_group,
            });
        }
    }

    impl Renderer for WgpuRenderer {
        fn backend_name(&self) -> &'static str {
            "wgpu (GPU zero-copy atlas)"
        }

        fn register_window(&mut self, win_id: u32, window: Arc<Window>) -> Result<(), String> {
            let size = window.inner_size();
            let surface = self
                .instance
                .create_surface(window)
                .map_err(|e| format!("create_surface failed: {e}"))?;
            let caps = surface.get_capabilities(&self.adapter);
            let format = caps
                .formats
                .iter()
                .copied()
                .find(|f| {
                    matches!(
                        f,
                        wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
                    )
                })
                .or_else(|| caps.formats.first().copied())
                .ok_or_else(|| "surface has no supported formats".to_string())?;
            self.ensure_pipeline(format);

            let mut config = surface
                .get_default_config(&self.adapter, size.width.max(1), size.height.max(1))
                .ok_or_else(|| "surface has no default config".to_string())?;
            config.format = format;
            config.present_mode = wgpu::PresentMode::Fifo;
            surface.configure(&self.device, &config);

            let uniform_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("seam-uv-rect"),
                size: std::mem::size_of::<Uniforms>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let uniform_bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("seam-uni-bg"),
                layout: &self.uni_bgl,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform_buf.as_entire_binding(),
                }],
            });

            self.windows.insert(
                win_id,
                GpuWindow {
                    surface,
                    config,
                    minimized: size.width == 0 || size.height == 0,
                    uniform_buf,
                    uniform_bg,
                },
            );
            Ok(())
        }

        fn resize_window(&mut self, win_id: u32, width: u32, height: u32) {
            if let Some(w) = self.windows.get_mut(&win_id) {
                if width == 0 || height == 0 {
                    w.minimized = true;
                    return;
                }
                w.minimized = false;
                w.config.width = width;
                w.config.height = height;
                w.surface.configure(&self.device, &w.config);
            }
        }

        fn remove_window(&mut self, win_id: u32) {
            self.windows.remove(&win_id);
        }

        fn upload_frame(&mut self, frame: &DecodedFrame) {
            let w = frame.width as u32;
            let h = frame.height as u32;
            self.ensure_atlas(w, h);
            let Some(atlas) = self.atlas.as_ref() else {
                return;
            };
            let write_plane = |tex: &wgpu::Texture, data: &[u8], pw: u32, ph: u32| {
                self.queue.write_texture(
                    tex.as_image_copy(),
                    data,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(pw),
                        rows_per_image: Some(ph),
                    },
                    wgpu::Extent3d {
                        width: pw,
                        height: ph,
                        depth_or_array_layers: 1,
                    },
                );
            };
            write_plane(&atlas.y_tex, &frame.y, w, h);
            write_plane(&atlas.u_tex, &frame.u, w / 2, h / 2);
            write_plane(&atlas.v_tex, &frame.v, w / 2, h / 2);
        }

        fn render_window(
            &mut self,
            win_id: u32,
            slot: &AtlasSlot,
            atlas_w: u16,
            atlas_h: u16,
            remote_scale: f32,
            local_scale: f32,
        ) {
            let (Some(win), Some(atlas), Some((_, pipeline))) = (
                self.windows.get(&win_id),
                self.atlas.as_ref(),
                self.pipeline.as_ref(),
            ) else {
                return;
            };
            if win.minimized || win.config.width == 0 || win.config.height == 0 {
                return;
            }
            let (uv_rect, ndc_scale) = compute_slot_uniforms(
                slot,
                atlas_w,
                atlas_h,
                remote_scale,
                local_scale,
                win.config.width,
                win.config.height,
            );
            let uni = Uniforms { uv_rect, ndc_scale };
            self.queue
                .write_buffer(&win.uniform_buf, 0, bytemuck::bytes_of(&uni));

            let output = match win.surface.get_current_texture() {
                wgpu::CurrentSurfaceTexture::Success(tex)
                | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => tex,
                _ => return,
            };
            let view = output.texture.create_view(&Default::default());
            let mut enc = self
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("seam-render"),
                });
            {
                let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("seam-pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        resolve_target: None,
                        depth_slice: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, &atlas.bind_group, &[]);
                pass.set_bind_group(1, &win.uniform_bg, &[]);
                pass.draw(0..6, 0..1);
            }
            self.queue.submit(std::iter::once(enc.finish()));
            self.queue.present(output);
        }
    }

    fn tex_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
        wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_slot(x: u16, y: u16, w: u16, h: u16) -> AtlasSlot {
        AtlasSlot {
            win_id: 1,
            x,
            y,
            w,
            h,
        }
    }

    #[test]
    fn compute_slot_uniforms_scales_1x_remote_to_150_pct_hidpi_without_bleed() {
        let slot = mk_slot(10, 20, 800, 600);
        let (uv, ndc) = compute_slot_uniforms(&slot, 1920, 1080, 1.0, 1.5, 1200, 900);
        // Half-texel inset keeps linear sampling strictly inside [10.5, 809.5] x [20.5, 619.5]
        assert!((uv[0] - 10.5 / 1920.0).abs() < 1e-6);
        assert!((uv[1] - 20.5 / 1080.0).abs() < 1e-6);
        assert!((uv[2] - 799.0 / 1920.0).abs() < 1e-6);
        assert!((uv[3] - 599.0 / 1080.0).abs() < 1e-6);
        // 800x600 logical @ 1.5x local -> 1200x900 physical surface == exact 1.0 NDC fill
        assert!((ndc[0] - 1.0).abs() < 1e-6);
        assert!((ndc[1] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn compute_slot_uniforms_avoids_double_scaling_when_remote_buffer_is_2x() {
        // Wayland 2x buffer: 1600x1200 buffer pixels = 800x600 logical -> 1600x1200 on 2x Retina
        let slot = mk_slot(0, 0, 1600, 1200);
        let (_uv, ndc) = compute_slot_uniforms(&slot, 1920, 1280, 2.0, 2.0, 1600, 1200);
        assert!((ndc[0] - 1.0).abs() < 1e-6);
        assert!((ndc[1] - 1.0).abs() < 1e-6);

        // Mid-drag resize: local surface temporarily wider (2000px) before server commits new frame
        let (_uv2, ndc2) = compute_slot_uniforms(&slot, 1920, 1280, 2.0, 2.0, 2000, 1200);
        assert!((ndc2[0] - 0.8).abs() < 1e-6);
        assert!((ndc2[1] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn compute_slot_uniforms_handles_1px_slot_without_negative_uv() {
        let slot = mk_slot(4, 8, 1, 1);
        let (uv, ndc) = compute_slot_uniforms(&slot, 64, 64, 1.0, 1.0, 1, 1);
        assert!((uv[0] - 4.0 / 64.0).abs() < 1e-6);
        assert!((uv[2] - 1.0 / 64.0).abs() < 1e-6);
        assert!((ndc[0] - 1.0).abs() < 1e-6);
    }
}

#[cfg(feature = "gpu")]
pub use gpu_backend::WgpuRenderer;
