use super::edge_blend::SurfaceOverlapZones;
/// Simple blit pipeline for copying textures to the screen
use crate::surface::mask::{bake_hole_mask, DEFAULT_MASK_RES};
use anyhow::Result;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::num::NonZeroU64;
use wgpu::util::DeviceExt;

/// Maximum number of per-draw parameter slots in the ring buffer.
/// Supports batching up to 16 composites in a single `queue.submit()`.
const MAX_DRAW_SLOTS: u64 = 16;

/// Uniform buffer for blit and final presentation parameters.
#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct BlitParams {
    opacity: f32,
    rotation: u32,
    /// UV scale factor (default 1.0, 1.0 = no scaling)
    uv_scale: [f32; 2],
    /// UV offset (default 0.0, 0.0 = no offset)
    uv_offset: [f32; 2],
    /// 1 = source is premultiplied-alpha (scale rgb+a by opacity); 0 = straight
    /// (scale alpha only). See composite.wgsl / spec/linear-light-compositing.md.
    premultiplied: u32,
    /// 1 = apply the sRGB transfer function on output (linear → gamma). Used when
    /// blitting linear content into a non-sRGB target whose consumer expects
    /// gamma-encoded samples. See `BlitPipeline::set_srgb_encode`.
    srgb_encode: u32,
    /// Number of integer code intervals at the destination (255 or 1023).
    quantization_levels: f32,
    /// 1 enables deterministic destination-aware RGB dithering.
    dither_enabled: u32,
    /// 1 puts the picture in video levels: black at code 16, white at 235
    /// (64 and 940 at ten bits) — a screen's `PresentationRequest::video_levels`.
    video_levels: u32,
    /// 1 = the source is read as it was coded — sRGB code values, not
    /// light — and made light after it is filtered: a screen or window
    /// captured (see `BlitPipeline::set_uv_transform_of`). 2–4 make a
    /// picture's copy as code values, 5 reads the one made as an output
    /// shows it (`BlitPipeline::set_presentation_of_region`). The twelfth
    /// word: the struct a 16-byte multiple, as WGSL lays it out.
    coded: u32,
}

pub struct BlitPipeline {
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    params_buffer: wgpu::Buffer,
    /// Pre-allocated ring buffer for per-draw params (avoids per-frame allocation).
    /// Grows on demand via [`Self::ensure_ring_slots`].
    ring_buffer: RefCell<wgpu::Buffer>,
    /// Slots currently allocated in `ring_buffer`.
    ring_slots: Cell<usize>,
    /// Byte stride between slots (aligned to device minimum).
    ring_stride: u64,
}

fn presentation_encoding(
    presentation: &crate::engine::value::render::ResolvedPresentation,
) -> (f32, bool, bool) {
    use crate::engine::value::render::{PresentationDepth, PresentationPixelFormat};

    let adapter_encodes_after_the_blit =
        matches!(presentation.pixel_format, PresentationPixelFormat::P216);
    let quantization_levels = match presentation.resolved {
        PresentationDepth::Sdr8 => 255.0,
        PresentationDepth::Sdr10 => 1023.0,
    };
    let explicit_srgb_encode =
        presentation.resolved == PresentationDepth::Sdr10 && !adapter_encodes_after_the_blit;
    let dither = presentation.dither && !adapter_encodes_after_the_blit;
    (quantization_levels, explicit_srgb_encode, dither)
}

/// Add over premultiplied colour: `dst + src`. With a straight source drawn
/// premultiplied, that is `dst + s·α` — the composite shader's Add exactly.
pub const ADD_BLENDING: wgpu::BlendState = wgpu::BlendState {
    color: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::One,
        dst_factor: wgpu::BlendFactor::One,
        operation: wgpu::BlendOperation::Add,
    },
    alpha: wgpu::BlendComponent::OVER,
};

/// One weighted picture added to another, colour and coverage alike — two
/// opaque pictures weighted ½ each make an opaque one, not three quarters
/// with what is under them showing (as [`ADD_BLENDING`]'s coverage would).
/// A crossfade as a weighted sum: Main's dissolve, and a merge's last step.
pub const SUM_BLENDING: wgpu::BlendState = wgpu::BlendState {
    color: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::One,
        dst_factor: wgpu::BlendFactor::One,
        operation: wgpu::BlendOperation::Add,
    },
    alpha: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::One,
        dst_factor: wgpu::BlendFactor::One,
        operation: wgpu::BlendOperation::Add,
    },
};

/// Screen over premultiplied colour: `src + dst·(1 − src)`, which is
/// `dst + s·α·(1 − dst)` — the composite shader's `mix(d, 1−(1−s)(1−d), α)`.
pub const SCREEN_BLENDING: wgpu::BlendState = wgpu::BlendState {
    color: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::One,
        dst_factor: wgpu::BlendFactor::OneMinusSrc,
        operation: wgpu::BlendOperation::Add,
    },
    alpha: wgpu::BlendComponent::OVER,
};

impl BlitPipeline {
    /// Draw `source` over `target` through this pipeline's blend state, using
    /// the params already written to `slot` — the target is loaded, not
    /// cleared, so the blend unit combines the two. The cheap way to composite
    /// a layer whose blend mode the fixed-function unit can express: no
    /// snapshot copy of the target, no second read of it.
    pub fn blend_onto(
        &self,
        device: &wgpu::Device,
        source: &wgpu::TextureView,
        target: &wgpu::TextureView,
        slot: usize,
        label: &str,
    ) -> wgpu::CommandBuffer {
        self.blend_onto_within(device, source, target, slot, label, None)
    }

    /// [`Self::blend_onto`] drawing only through the scissor rectangles
    /// `within` (which must not overlap: a pixel blended twice comes out
    /// wrong), or everywhere for `None`.
    pub fn blend_onto_within(
        &self,
        device: &wgpu::Device,
        source: &wgpu::TextureView,
        target: &wgpu::TextureView,
        slot: usize,
        label: &str,
        within: Option<&[super::region::Pixels]>,
    ) -> wgpu::CommandBuffer {
        let bind_group = self.create_ring_bind_group(device, source, slot);
        let mut encoder =
            device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some(label) });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some(label),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            self.render_at_slot_within(&mut pass, &bind_group, within);
        }
        encoder.finish()
    }

    /// Create a new blit pipeline with REPLACE blend (for final screen output)
    ///
    /// # Errors
    ///
    /// Propagates any error from [`Self::with_blend`].
    pub fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Result<Self> {
        Self::with_blend(device, target_format, wgpu::BlendState::REPLACE)
    }

    /// Create a blit pipeline with a specific blend state
    ///
    /// # Errors
    ///
    /// Never returns `Err` today: every wgpu resource here is created
    /// infallibly (device validation failures surface on the device's error
    /// scope instead). The `Result` keeps the constructor signature uniform
    /// with the other pipelines so callers can `?` it.
    pub fn with_blend(
        device: &wgpu::Device,
        target_format: wgpu::TextureFormat,
        blend_state: wgpu::BlendState,
    ) -> Result<Self> {
        // Create bind group layout
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Blit Bind Group Layout"),
            entries: &[
                // Sampler
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                // Texture
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                // Params uniform buffer (opacity)
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: NonZeroU64::new(std::mem::size_of::<BlitParams>() as u64),
                    },
                    count: None,
                },
            ],
        });

        // Create params buffer with default opacity of 1.0
        let params_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Blit Params Buffer"),
            contents: bytemuck::cast_slice(&[BlitParams {
                opacity: 1.0,
                rotation: 0,
                uv_scale: [1.0, 1.0],
                uv_offset: [0.0, 0.0],
                premultiplied: 0,
                srgb_encode: 0,
                quantization_levels: 0.0,
                dither_enabled: 0,
                video_levels: 0,
                coded: 0,
            }]),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        // Create pipeline layout
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Blit Pipeline Layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });

        // Load shaders
        let vertex_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Blit Vertex Shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shaders/fullscreen.wgsl").into()),
        });

        let fragment_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Blit Fragment Shader"),
            source: wgpu::ShaderSource::Wgsl(
                concat!(
                    include_str!("shaders/scaled_sample.wgsl"),
                    include_str!("shaders/blit.wgsl")
                )
                .into(),
            ),
        });

        // Create render pipeline
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Blit Pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &vertex_shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &fragment_shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: Some(blend_state),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                unclipped_depth: false,
                polygon_mode: wgpu::PolygonMode::Fill,
                conservative: false,
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState {
                count: 1,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            multiview_mask: None,
            cache: None,
        });

        // Create sampler
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("Blit Sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        // Pre-allocate ring buffer for batched per-draw params.
        let align = u64::from(device.limits().min_uniform_buffer_offset_alignment);
        let param_size = std::mem::size_of::<BlitParams>() as u64;
        let ring_stride = param_size.div_ceil(align) * align;
        let ring_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Blit Params Ring Buffer"),
            size: MAX_DRAW_SLOTS * ring_stride,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Ok(Self {
            pipeline,
            bind_group_layout,
            sampler,
            params_buffer,
            ring_buffer: RefCell::new(ring_buffer),
            ring_slots: Cell::new(MAX_DRAW_SLOTS as usize),
            ring_stride,
        })
    }

    /// Create a bind group for a texture view using the static `params_buffer`.
    ///
    /// # Panics
    ///
    /// Panics if `size_of::<BlitParams>()` is zero, which cannot happen for a
    /// non-empty `#[repr(C)]` struct.
    pub fn create_bind_group(
        &self,
        device: &wgpu::Device,
        texture_view: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        let param_size = std::mem::size_of::<BlitParams>() as u64;
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Blit Bind Group"),
            layout: &self.bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(texture_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &self.params_buffer,
                        offset: 0,
                        size: Some(NonZeroU64::new(param_size).unwrap()),
                    }),
                },
            ],
        })
    }

    /// Update the opacity value (call before render)
    pub fn set_opacity(&self, queue: &wgpu::Queue, opacity: f32) {
        queue.write_buffer(
            &self.params_buffer,
            0,
            bytemuck::cast_slice(&[BlitParams {
                opacity,
                rotation: 0,
                uv_scale: [1.0, 1.0],
                uv_offset: [0.0, 0.0],
                premultiplied: 0,
                srgb_encode: 0,
                quantization_levels: 0.0,
                dither_enabled: 0,
                video_levels: 0,
                coded: 0,
            }]),
        );
    }

    /// Set UV transform parameters for scaling modes
    pub fn set_uv_transform(
        &self,
        queue: &wgpu::Queue,
        opacity: f32,
        uv_scale: [f32; 2],
        uv_offset: [f32; 2],
    ) {
        self.set_uv_transform_of(queue, opacity, uv_scale, uv_offset, false, false);
    }

    /// [`Self::set_uv_transform`] for a source that holds premultiplied
    /// colour when `premultiplied` — a channel's composite or the master —
    /// drawn out as straight colour, the way a deck holds it; and for one
    /// read as it was `coded` — a capture's sRGB code values, through a
    /// view that does not make them light (see
    /// `ScreenCaptureManager::coded_view`) — filtered so and made light
    /// after: text drawn smaller keeps its weight, as it does shrunk by
    /// anything else.
    pub fn set_uv_transform_of(
        &self,
        queue: &wgpu::Queue,
        opacity: f32,
        uv_scale: [f32; 2],
        uv_offset: [f32; 2],
        premultiplied: bool,
        coded: bool,
    ) {
        queue.write_buffer(
            &self.params_buffer,
            0,
            bytemuck::cast_slice(&[BlitParams {
                opacity,
                rotation: 0,
                uv_scale,
                uv_offset,
                premultiplied: if premultiplied { 3 } else { 0 },
                srgb_encode: 0,
                quantization_levels: 0.0,
                dither_enabled: 0,
                video_levels: 0,
                coded: u32::from(coded),
            }]),
        );
    }

    /// A copy of one of Nida's own pictures as its code values (see
    /// `coded_weighted`, `scaled_sample.wgsl`): the source — light, its
    /// colour weighted by how solid it is — drawn whole at its own size,
    /// each pixel its colour's code values weighted alike. A layer that
    /// shows the picture scaled reads the copy as it reads a camera's
    /// picture as coded, with `set_uv_transform_of(…, true, true)`.
    pub fn set_coded_copy(&self, queue: &wgpu::Queue) {
        queue.write_buffer(
            &self.params_buffer,
            0,
            bytemuck::cast_slice(&[BlitParams {
                opacity: 1.0,
                rotation: 0,
                uv_scale: [1.0, 1.0],
                uv_offset: [0.0, 0.0],
                premultiplied: 1,
                srgb_encode: 0,
                quantization_levels: 0.0,
                dither_enabled: 0,
                video_levels: 0,
                coded: 2,
            }]),
        );
    }

    /// The same of a layer's own picture among its effects, whose colour is
    /// NOT weighted by how solid it is (see `coded_weighted_of_straight`):
    /// what a frame filters where it fits the picture inside it.
    pub fn set_coded_copy_of_straight(&self, queue: &wgpu::Queue) {
        queue.write_buffer(
            &self.params_buffer,
            0,
            bytemuck::cast_slice(&[BlitParams {
                opacity: 1.0,
                rotation: 0,
                uv_scale: [1.0, 1.0],
                uv_offset: [0.0, 0.0],
                premultiplied: 1,
                srgb_encode: 0,
                quantization_levels: 0.0,
                dither_enabled: 0,
                video_levels: 0,
                coded: 3,
            }]),
        );
    }

    /// A copy of a picture as a screen shows it — its colours as they are
    /// held, whatever it says of how solid it is — as code values (see
    /// `coded_as_shown`): what a screen that draws the picture scaled
    /// filters (see `app/screen_copies.rs`).
    pub fn set_coded_copy_as_shown(&self, queue: &wgpu::Queue) {
        queue.write_buffer(
            &self.params_buffer,
            0,
            bytemuck::cast_slice(&[BlitParams {
                opacity: 1.0,
                rotation: 0,
                uv_scale: [1.0, 1.0],
                uv_offset: [0.0, 0.0],
                premultiplied: 1,
                srgb_encode: 0,
                quantization_levels: 0.0,
                dither_enabled: 0,
                video_levels: 0,
                coded: 4,
            }]),
        );
    }

    /// Blit with an explicit linear → sRGB encode on output.
    ///
    /// For previews: egui assumes any texture handed to it is already
    /// gamma-encoded ("We expect 'normal' textures that are NOT sRGB-aware" —
    /// egui-wgpu's `egui.wgsl`). Handing it a linear texture makes it apply the
    /// inverse transfer function, which the sRGB framebuffer then undoes, so the
    /// raw linear values reach the screen and everything looks too dark. Encoding
    /// here, into a plain `Rgba8Unorm` target, gives egui what it expects.
    ///
    /// Note the target must NOT be `*UnormSrgb`, or the hardware would decode on
    /// sample and cancel this out.
    pub fn set_srgb_encode(&self, queue: &wgpu::Queue, encode: bool) {
        queue.write_buffer(
            &self.params_buffer,
            0,
            bytemuck::cast_slice(&[BlitParams {
                opacity: 1.0,
                rotation: 0,
                uv_scale: [1.0, 1.0],
                uv_offset: [0.0, 0.0],
                premultiplied: 0,
                srgb_encode: u32::from(encode),
                quantization_levels: 0.0,
                dither_enabled: 0,
                video_levels: 0,
                coded: 0,
            }]),
        );
    }

    /// Set rotation for the final blit pass (0=0°, 1=90°, 2=180°, 3=270°).
    pub fn set_rotation(&self, queue: &wgpu::Queue, rotation: u32) {
        queue.write_buffer(
            &self.params_buffer,
            0,
            bytemuck::cast_slice(&[BlitParams {
                opacity: 1.0,
                rotation,
                uv_scale: [1.0, 1.0],
                uv_offset: [0.0, 0.0],
                premultiplied: 0,
                srgb_encode: 0,
                quantization_levels: 0.0,
                dither_enabled: 0,
                video_levels: 0,
                coded: 0,
            }]),
        );
    }

    /// The pipeline itself, for a draw recorded elsewhere with a bind group
    /// from [`Self::create_bind_group`] (see `context::PresentJob`).
    pub fn render_pipeline(&self) -> &wgpu::RenderPipeline {
        &self.pipeline
    }

    /// Configure the final SDR transfer, quantization depth, dither, and rotation.
    pub fn set_presentation(
        &self,
        queue: &wgpu::Queue,
        rotation: u32,
        presentation: &crate::engine::value::render::ResolvedPresentation,
    ) {
        self.set_presentation_of_region(
            queue,
            rotation,
            presentation,
            ([1.0, 1.0], [0.0, 0.0]),
            false,
        );
    }

    /// [`Self::set_presentation`] for a screen, in video levels when
    /// `video_levels` (see `PresentationRequest::video_levels`).
    pub fn set_screen_presentation(
        &self,
        queue: &wgpu::Queue,
        rotation: u32,
        presentation: &crate::engine::value::render::ResolvedPresentation,
        video_levels: bool,
    ) {
        self.write_presentation(
            queue,
            rotation,
            presentation,
            ([1.0, 1.0], [0.0, 0.0]),
            video_levels,
            false,
        );
    }

    /// [`Self::set_presentation`] for one region of the source, given as a UV
    /// scale and offset — how an output following a bus sends only that bus's
    /// part of the master.
    ///
    /// `as_shown`: the source is the picture's copy as an output shows it,
    /// in code values ([`Self::set_coded_copy_as_shown`]) — what an output of
    /// another size than its picture filters, and makes light again after:
    /// a recording at half the show's size averages what the eye sees of a
    /// fine dark line, not its light, which left it pale.
    pub fn set_presentation_of_region(
        &self,
        queue: &wgpu::Queue,
        rotation: u32,
        presentation: &crate::engine::value::render::ResolvedPresentation,
        region: ([f32; 2], [f32; 2]),
        as_shown: bool,
    ) {
        self.write_presentation(queue, rotation, presentation, region, false, as_shown);
    }

    fn write_presentation(
        &self,
        queue: &wgpu::Queue,
        rotation: u32,
        presentation: &crate::engine::value::render::ResolvedPresentation,
        (uv_scale, uv_offset): ([f32; 2], [f32; 2]),
        video_levels: bool,
        as_shown: bool,
    ) {
        let (quantization_levels, explicit_srgb_encode, dither_enabled) =
            presentation_encoding(presentation);
        queue.write_buffer(
            &self.params_buffer,
            0,
            bytemuck::cast_slice(&[BlitParams {
                opacity: 1.0,
                rotation,
                uv_scale,
                uv_offset,
                premultiplied: 0,
                srgb_encode: u32::from(explicit_srgb_encode),
                quantization_levels,
                // NDI P216 dithers Y, U and V immediately before ten-bit
                // quantization in its dedicated GPU conversion pass.
                dither_enabled: u32::from(dither_enabled),
                video_levels: u32::from(video_levels),
                coded: if as_shown { 5 } else { 0 },
            }]),
        );
    }

    /// Render a texture to a render pass.
    pub fn render<'a>(
        &'a self,
        render_pass: &mut wgpu::RenderPass<'a>,
        bind_group: &'a wgpu::BindGroup,
    ) {
        self.render_within(render_pass, bind_group, None);
    }

    /// Render a texture to a render pass, only through the scissor
    /// rectangles `within`, or everywhere for `None`.
    pub fn render_within<'a>(
        &'a self,
        render_pass: &mut wgpu::RenderPass<'a>,
        bind_group: &'a wgpu::BindGroup,
        within: Option<&[super::region::Pixels]>,
    ) {
        render_pass.set_pipeline(&self.pipeline);
        render_pass.set_bind_group(0, bind_group, &[]);
        super::region::draw_within(render_pass, within);
    }

    /// Render with specific opacity (updates buffer and renders)
    pub fn render_with_opacity<'a>(
        &'a self,
        queue: &wgpu::Queue,
        render_pass: &mut wgpu::RenderPass<'a>,
        bind_group: &'a wgpu::BindGroup,
        opacity: f32,
    ) {
        self.set_opacity(queue, opacity);
        self.render(render_pass, bind_group);
    }

    /// Grow the params ring buffer so it holds at least `needed` slots.
    ///
    /// Call once before a batch, not per draw: growing mid-batch would leave
    /// already-created bind groups pointing at the old buffer.
    pub fn ensure_ring_slots(&self, device: &wgpu::Device, needed: usize) {
        if needed <= self.ring_slots.get() {
            return;
        }
        let new_slots = needed.next_power_of_two().max(MAX_DRAW_SLOTS as usize);
        *self.ring_buffer.borrow_mut() = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Blit Params Ring Buffer"),
            size: new_slots as u64 * self.ring_stride,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.ring_slots.set(new_slots);
    }

    /// Write blit params into a slot of the pre-allocated ring buffer.
    /// Call once per draw before `create_bind_group_for_slot`.
    pub fn write_params_slot(
        &self,
        queue: &wgpu::Queue,
        slot: usize,
        opacity: f32,
        uv_scale: [f32; 2],
        uv_offset: [f32; 2],
        premultiplied: bool,
    ) {
        self.write_slot(
            queue,
            slot,
            opacity,
            uv_scale,
            uv_offset,
            u32::from(premultiplied),
        );
    }

    /// As [`Self::write_params_slot`] with the source's alpha handling
    /// named: 0 straight, 1 premultiplied, 2 straight drawn premultiplied,
    /// 3 premultiplied drawn straight (see `blit.wgsl`).
    pub fn write_params_slot_mode(
        &self,
        queue: &wgpu::Queue,
        slot: usize,
        opacity: f32,
        uv_scale: [f32; 2],
        uv_offset: [f32; 2],
        mode: u32,
    ) {
        self.write_slot(queue, slot, opacity, uv_scale, uv_offset, mode);
    }

    /// As [`Self::write_params_slot`] for a straight-alpha source that must
    /// reach the blend unit premultiplied — what [`ADD_BLENDING`] and
    /// [`SCREEN_BLENDING`] need.
    pub fn write_params_slot_premultiplying(&self, queue: &wgpu::Queue, slot: usize, opacity: f32) {
        self.write_slot(queue, slot, opacity, [1.0, 1.0], [0.0, 0.0], 2);
    }

    fn write_slot(
        &self,
        queue: &wgpu::Queue,
        slot: usize,
        opacity: f32,
        uv_scale: [f32; 2],
        uv_offset: [f32; 2],
        premultiplied: u32,
    ) {
        queue.write_buffer(
            &self.ring_buffer.borrow(),
            slot as u64 * self.ring_stride,
            bytemuck::cast_slice(&[BlitParams {
                opacity,
                rotation: 0,
                uv_scale,
                uv_offset,
                premultiplied,
                srgb_encode: 0,
                quantization_levels: 0.0,
                dither_enabled: 0,
                video_levels: 0,
                coded: 0,
            }]),
        );
    }

    /// Create a bind group for a specific ring buffer slot.
    /// The slot offset is baked into the bind group — no dynamic offset overhead.
    ///
    /// # Panics
    ///
    /// Panics if `size_of::<BlitParams>()` is zero, which cannot happen for a
    /// non-empty `#[repr(C)]` struct.
    pub fn create_ring_bind_group(
        &self,
        device: &wgpu::Device,
        texture_view: &wgpu::TextureView,
        slot: usize,
    ) -> wgpu::BindGroup {
        let param_size = std::mem::size_of::<BlitParams>() as u64;
        let offset = slot as u64 * self.ring_stride;
        let ring = self.ring_buffer.borrow();
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Blit Bind Group (ring)"),
            layout: &self.bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(texture_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &ring,
                        offset,
                        size: Some(NonZeroU64::new(param_size).unwrap()),
                    }),
                },
            ],
        })
    }

    /// Render using a ring buffer slot's bind group.
    /// The bind group must have been created with `create_ring_bind_group`.
    pub fn render_at_slot<'a>(
        &'a self,
        render_pass: &mut wgpu::RenderPass<'a>,
        bind_group: &'a wgpu::BindGroup,
    ) {
        self.render_at_slot_within(render_pass, bind_group, None);
    }

    /// [`Self::render_at_slot`] only through the scissor rectangles
    /// `within`, or everywhere for `None`.
    pub fn render_at_slot_within<'a>(
        &'a self,
        render_pass: &mut wgpu::RenderPass<'a>,
        bind_group: &'a wgpu::BindGroup,
        within: Option<&[super::region::Pixels]>,
    ) {
        render_pass.set_pipeline(&self.pipeline);
        render_pass.set_bind_group(0, bind_group, &[]);
        super::region::draw_within(render_pass, within);
    }

    /// [`Self::render_at_slot_within`] in a pass other draws share, on a
    /// target of `size`: a draw everywhere resets the scissor first.
    pub fn render_at_slot_within_shared<'a>(
        &'a self,
        render_pass: &mut wgpu::RenderPass<'a>,
        bind_group: &'a wgpu::BindGroup,
        within: Option<&[super::region::Pixels]>,
        size: (u32, u32),
    ) {
        render_pass.set_pipeline(&self.pipeline);
        render_pass.set_bind_group(0, bind_group, &[]);
        super::region::draw_within_shared(render_pass, within, size.0, size.1);
    }
}

// === Composite blend pipeline ===

/// Uniform buffer for composite blend parameters - 32 bytes (8 x f32).
/// Must match `CompositeParams` in composite.wgsl.
#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct CompositeParams {
    opacity: f32,
    blend_mode: u32,
    uv_scale: [f32; 2],
    uv_offset: [f32; 2],
    /// 1 = source texture is premultiplied-alpha (un-premultiply before the
    /// blend-mode math so the straight-over result stays correct); 0 = straight.
    premultiplied: u32,
    _pad: f32,
}

/// Shader-based composite pipeline that reads both source and destination textures
/// and computes the blend per-pixel. Supports all blend modes via a uniform integer.
/// Replaces the fixed-function `BlitPipeline` `HashMap` for compositing.
pub struct CompositeBlitPipeline {
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    params_buffer: wgpu::Buffer,
    /// Pre-allocated ring buffer for per-draw params (avoids per-frame allocation).
    /// Grows on demand via [`Self::ensure_ring_slots`].
    ring_buffer: RefCell<wgpu::Buffer>,
    /// Slots currently allocated in `ring_buffer`.
    ring_slots: Cell<usize>,
    /// Byte stride between slots (aligned to device minimum).
    ring_stride: u64,
}

impl CompositeBlitPipeline {
    /// Create a new composite blend pipeline.
    ///
    /// # Errors
    ///
    /// Never returns `Err` today: every wgpu resource here is created
    /// infallibly (device validation failures surface on the device's error
    /// scope instead). The `Result` keeps the constructor signature uniform
    /// with the other pipelines so callers can `?` it.
    pub fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Result<Self> {
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Composite Bind Group Layout"),
            entries: &[
                // Sampler
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                // Source texture (layer being composited)
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                // Destination texture (composite-so-far snapshot)
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                // Params uniform buffer
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: NonZeroU64::new(
                            std::mem::size_of::<CompositeParams>() as u64
                        ),
                    },
                    count: None,
                },
            ],
        });

        let params_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Composite Params Buffer"),
            contents: bytemuck::cast_slice(&[CompositeParams {
                opacity: 1.0,
                blend_mode: 0,
                uv_scale: [1.0, 1.0],
                uv_offset: [0.0, 0.0],
                premultiplied: 0,
                _pad: 0.0,
            }]),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Composite Pipeline Layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });

        let vertex_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Composite Vertex Shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shaders/fullscreen.wgsl").into()),
        });

        let fragment_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Composite Fragment Shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shaders/composite.wgsl").into()),
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Composite Blend Pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &vertex_shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &fragment_shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                unclipped_depth: false,
                polygon_mode: wgpu::PolygonMode::Fill,
                conservative: false,
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState {
                count: 1,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            multiview_mask: None,
            cache: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("Composite Sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        // Pre-allocate ring buffer for batched per-draw params.
        let align = u64::from(device.limits().min_uniform_buffer_offset_alignment);
        let param_size = std::mem::size_of::<CompositeParams>() as u64;
        let ring_stride = param_size.div_ceil(align) * align;
        let ring_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Composite Params Ring Buffer"),
            size: MAX_DRAW_SLOTS * ring_stride,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Ok(Self {
            pipeline,
            bind_group_layout,
            sampler,
            params_buffer,
            ring_buffer: RefCell::new(ring_buffer),
            ring_slots: Cell::new(MAX_DRAW_SLOTS as usize),
            ring_stride,
        })
    }

    /// Update blend parameters.
    pub fn set_params(
        &self,
        queue: &wgpu::Queue,
        opacity: f32,
        blend_mode: u32,
        uv_scale: [f32; 2],
        uv_offset: [f32; 2],
    ) {
        queue.write_buffer(
            &self.params_buffer,
            0,
            bytemuck::cast_slice(&[CompositeParams {
                opacity,
                blend_mode,
                uv_scale,
                uv_offset,
                premultiplied: 0,
                _pad: 0.0,
            }]),
        );
    }

    /// Create a bind group for compositing source onto destination.
    ///
    /// # Panics
    ///
    /// Panics if `size_of::<CompositeParams>()` is zero, which cannot happen
    /// for a non-empty `#[repr(C)]` struct.
    pub fn create_bind_group(
        &self,
        device: &wgpu::Device,
        source_view: &wgpu::TextureView,
        dest_view: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        let param_size = std::mem::size_of::<CompositeParams>() as u64;
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Composite Bind Group"),
            layout: &self.bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(source_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(dest_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &self.params_buffer,
                        offset: 0,
                        size: Some(NonZeroU64::new(param_size).unwrap()),
                    }),
                },
            ],
        })
    }

    /// Render: draw fullscreen quad with composite shader.
    pub fn render<'a>(
        &'a self,
        render_pass: &mut wgpu::RenderPass<'a>,
        bind_group: &'a wgpu::BindGroup,
    ) {
        render_pass.set_pipeline(&self.pipeline);
        render_pass.set_bind_group(0, bind_group, &[]);
        render_pass.draw(0..3, 0..1);
    }

    /// Grow the params ring buffer so it holds at least `needed` slots.
    ///
    /// Call once before a batch, not per draw: growing mid-batch would leave
    /// already-created bind groups pointing at the old buffer.
    pub fn ensure_ring_slots(&self, device: &wgpu::Device, needed: usize) {
        if needed <= self.ring_slots.get() {
            return;
        }
        let new_slots = needed.next_power_of_two().max(MAX_DRAW_SLOTS as usize);
        *self.ring_buffer.borrow_mut() = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Composite Params Ring Buffer"),
            size: new_slots as u64 * self.ring_stride,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.ring_slots.set(new_slots);
    }

    /// Write composite params into a slot of the pre-allocated ring buffer.
    /// Call once per draw before `create_bind_group_for_slot`.
    #[allow(clippy::too_many_arguments)]
    pub fn write_params_slot(
        &self,
        queue: &wgpu::Queue,
        slot: usize,
        opacity: f32,
        blend_mode: u32,
        uv_scale: [f32; 2],
        uv_offset: [f32; 2],
        premultiplied: bool,
    ) {
        queue.write_buffer(
            &self.ring_buffer.borrow(),
            slot as u64 * self.ring_stride,
            bytemuck::cast_slice(&[CompositeParams {
                opacity,
                blend_mode,
                uv_scale,
                uv_offset,
                premultiplied: u32::from(premultiplied),
                _pad: 0.0,
            }]),
        );
    }

    /// Create a bind group for a specific ring buffer slot.
    /// The slot offset is baked into the bind group — no dynamic offset overhead.
    ///
    /// # Panics
    ///
    /// Panics if `size_of::<CompositeParams>()` is zero, which cannot happen
    /// for a non-empty `#[repr(C)]` struct.
    pub fn create_ring_bind_group(
        &self,
        device: &wgpu::Device,
        source_view: &wgpu::TextureView,
        dest_view: &wgpu::TextureView,
        slot: usize,
    ) -> wgpu::BindGroup {
        let param_size = std::mem::size_of::<CompositeParams>() as u64;
        let offset = slot as u64 * self.ring_stride;
        let ring = self.ring_buffer.borrow();
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Composite Bind Group (ring)"),
            layout: &self.bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(source_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(dest_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &ring,
                        offset,
                        size: Some(NonZeroU64::new(param_size).unwrap()),
                    }),
                },
            ],
        })
    }

    /// Render using a ring buffer slot's bind group.
    /// The bind group must have been created with `create_ring_bind_group`.
    pub fn render_at_slot<'a>(
        &'a self,
        render_pass: &mut wgpu::RenderPass<'a>,
        bind_group: &'a wgpu::BindGroup,
    ) {
        self.render_at_slot_within(render_pass, bind_group, None);
    }

    /// [`Self::render_at_slot`] only through the scissor rectangles
    /// `within`, or everywhere for `None`.
    pub fn render_at_slot_within<'a>(
        &'a self,
        render_pass: &mut wgpu::RenderPass<'a>,
        bind_group: &'a wgpu::BindGroup,
        within: Option<&[super::region::Pixels]>,
    ) {
        render_pass.set_pipeline(&self.pipeline);
        render_pass.set_bind_group(0, bind_group, &[]);
        super::region::draw_within(render_pass, within);
    }
}

// === Polygon rendering pipeline ===

/// Extended params for polygon pipeline — includes homography matrix for warp
/// and per-surface overlap zone blending parameters.
/// Must match the `PolygonParams` struct in polygon.wgsl.
#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct PolygonParams {
    opacity: f32,
    /// 1: the source holds code values (see polygon.wgsl).
    coded: f32,
    uv_scale: [f32; 2],
    uv_offset: [f32; 2],
    _pad2: [f32; 2],
    // 3x3 homography matrix stored as 3 × vec4 (xyz used, w = 0 padding)
    h_row0: [f32; 4],
    h_row1: [f32; 4],
    h_row2: [f32; 4],
    // Overlap zone count (as f32 for alignment) + padding
    zone_count: f32,
    _zone_pad: [f32; 3],
    // Up to 4 overlap zones, each: [u_min, v_min, u_max, v_max] + [gamma, _pad, _pad, _pad]
    zone0_rect: [f32; 4],
    zone0_cfg: [f32; 4],
    zone1_rect: [f32; 4],
    zone1_cfg: [f32; 4],
    zone2_rect: [f32; 4],
    zone2_cfg: [f32; 4],
    zone3_rect: [f32; 4],
    zone3_cfg: [f32; 4],
}

impl PolygonParams {
    /// Identity homography (no warp)
    fn identity_homography() -> [[f32; 4]; 3] {
        [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
        ]
    }

    /// Build params from a surface's UV transform, optional homography warp,
    /// and overlap zones. `homography` is a 3×3 matrix packed as 12 floats
    /// (3 rows × 4, w padding); `None` uses identity.
    fn build(
        uv_scale: [f32; 2],
        uv_offset: [f32; 2],
        homography: Option<&[f32; 12]>,
        overlap_zones: &SurfaceOverlapZones,
        coded: bool,
    ) -> Self {
        let h = homography.copied().unwrap_or_else(|| {
            let id = Self::identity_homography();
            [
                id[0][0], id[0][1], id[0][2], id[0][3], id[1][0], id[1][1], id[1][2], id[1][3],
                id[2][0], id[2][1], id[2][2], id[2][3],
            ]
        });

        let z = |i: usize| -> ([f32; 4], [f32; 4]) {
            if let Some(zone) = overlap_zones.zones.get(i) {
                (zone.uv_rect, [zone.gamma, zone.ramp_x, zone.ramp_y, 0.0])
            } else {
                ([0.0; 4], [0.0; 4])
            }
        };
        let (z0r, z0c) = z(0);
        let (z1r, z1c) = z(1);
        let (z2r, z2c) = z(2);
        let (z3r, z3c) = z(3);

        Self {
            opacity: 1.0,
            coded: f32::from(u8::from(coded)),
            uv_scale,
            uv_offset,
            _pad2: [0.0, 0.0],
            h_row0: [h[0], h[1], h[2], h[3]],
            h_row1: [h[4], h[5], h[6], h[7]],
            h_row2: [h[8], h[9], h[10], h[11]],
            zone_count: overlap_zones.zones.len().min(4) as f32,
            _zone_pad: [0.0; 3],
            zone0_rect: z0r,
            zone0_cfg: z0c,
            zone1_rect: z1r,
            zone1_cfg: z1c,
            zone2_rect: z2r,
            zone2_cfg: z2c,
            zone3_rect: z3r,
            zone3_cfg: z3c,
        }
    }
}

/// Vertex for polygon rendering — position + UV
#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct PolygonVertex {
    pub position: [f32; 2],
    pub uv: [f32; 2],
}

impl PolygonVertex {
    const LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
        array_stride: std::mem::size_of::<PolygonVertex>() as u64,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: &[
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x2,
                offset: 0,
                shader_location: 0,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x2,
                offset: 8,
                shader_location: 1,
            },
        ],
    };
}

/// Initial vertex-pool capacity in bytes (≈1024 polygon vertices).
const POLYGON_INITIAL_VERTEX_BYTES: u64 = 1024 * std::mem::size_of::<PolygonVertex>() as u64;

/// Number of frames the persistent pools rotate through. The renderer runs the
/// CPU ahead of the GPU, so rewriting one pool at offset 0 every frame creates a
/// write-after-read stall (frame N+1's upload waits on frame N's draw still
/// reading the same bytes). Rotating through N independent pools lets the next
/// frame write while the GPU reads the previous one — restoring CPU/GPU overlap
/// while keeping the per-frame allocation elimination from issue #42.
const POLYGON_FRAMES_IN_FLIGHT: usize = 3;

/// A surface ready to be drawn from the pipeline's shared pools.
/// Produced by [`PolygonBlitPipeline::prepare`], consumed by
/// [`PolygonBlitPipeline::draw`].
pub struct PreparedPolygon {
    bind_group: wgpu::BindGroup,
    /// Byte offset of this surface's vertices within the shared vertex pool.
    vertex_offset: u64,
    /// Byte length of this surface's vertices.
    vertex_bytes: u64,
    num_triangles: u32,
}

/// Per-surface draw description fed to [`PolygonBlitPipeline::prepare`].
/// `vertices` are CPU-side triangulated vertices from [`PolygonBlitPipeline::triangulate_verts`]
/// or [`PolygonBlitPipeline::mesh_verts`] — no GPU buffer is allocated per surface.
pub struct PolygonDrawDesc<'a> {
    pub content_view: &'a wgpu::TextureView,
    pub uv_scale: [f32; 2],
    pub uv_offset: [f32; 2],
    pub homography: Option<[f32; 12]>,
    pub overlap_zones: &'a SurfaceOverlapZones,
    /// Whether `content_view` holds code values (see
    /// `SurfaceRenderInfo::coded`).
    pub coded: bool,
    pub vertices: Vec<PolygonVertex>,
    /// Surface uuid — cache key for its baked hole mask.
    pub mask_uuid: &'a str,
    /// Flattened hole contours in surface uv space (`[0..1]²`). Empty = no
    /// holes (the 1×1 white default mask is bound).
    pub mask_uv_contours: Vec<Vec<[f32; 2]>>,
}

/// Pipeline for rendering textured polygon surfaces using vertex buffers.
///
/// Per-surface uniform params and triangulated vertices are written into
/// persistent, growable pools rather than freshly allocated each frame. This
/// eliminates the unbounded per-frame GPU buffer churn that caused resource
/// exhaustion on low-VRAM Metal devices (issue #42).
///
/// The pools are triple-buffered ([`POLYGON_FRAMES_IN_FLIGHT`]): each `prepare`
/// rotates to the next set so the CPU writes the upcoming frame while the GPU
/// still reads the previous one, avoiding the cross-frame write-after-read stall
/// that a single rewritten-at-offset-0 pool would impose on pipelined frames.
/// A baked hole coverage mask cached on the polygon pipeline. `hash` fingerprints
/// the surface's uv-space hole contours; the texture rebakes only when it
/// changes. `_texture` is retained so `view` stays valid.
struct CachedMask {
    hash: u64,
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
}

/// Fingerprint uv-space hole contours so a mask rebakes only when they change.
fn hash_uv_contours(contours: &[Vec<[f32; 2]>]) -> u64 {
    use std::hash::Hasher;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for c in contours {
        h.write_usize(c.len());
        for p in c {
            h.write_u32(p[0].to_bits());
            h.write_u32(p[1].to_bits());
        }
    }
    h.finish()
}

/// Upload an `R8Unorm` coverage mask, returning the texture and its view.
fn upload_mask_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    res: u32,
    bytes: &[u8],
) -> (wgpu::Texture, wgpu::TextureView) {
    let size = wgpu::Extent3d {
        width: res,
        height: res,
        depth_or_array_layers: 1,
    };
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("Surface Hole Mask"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        bytes,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(res),
            rows_per_image: Some(res),
        },
        size,
    );
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    (texture, view)
}

pub struct PolygonBlitPipeline {
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    /// Persistent uniform params ring buffers (one per frame in flight); each
    /// grows independently to fit the surface count.
    ring_buffers: [RefCell<wgpu::Buffer>; POLYGON_FRAMES_IN_FLIGHT],
    /// Byte stride between ring slots (aligned to device minimum).
    ring_stride: u64,
    /// Slots currently allocated in each `ring_buffers` entry.
    ring_slots: [Cell<usize>; POLYGON_FRAMES_IN_FLIGHT],
    /// Persistent vertex pools (one per frame in flight); each grows to fit a
    /// frame's total vertices.
    vertex_buffers: [RefCell<wgpu::Buffer>; POLYGON_FRAMES_IN_FLIGHT],
    /// Capacity in bytes of each `vertex_buffers` entry.
    vertex_capacity: [Cell<u64>; POLYGON_FRAMES_IN_FLIGHT],
    /// Index of the pool set the next `prepare` will write, advanced each frame.
    frame_cursor: Cell<usize>,
    /// Reusable CPU staging for a frame's packed params — coalesces all slot
    /// writes into a single `queue.write_buffer` (avoids per-frame allocation).
    scratch_params: RefCell<Vec<u8>>,
    /// Reusable CPU staging for a frame's concatenated vertices — coalesces all
    /// surface uploads into a single `queue.write_buffer`.
    scratch_verts: RefCell<Vec<PolygonVertex>>,
    /// Per-surface baked hole coverage masks, keyed by surface uuid. Rebaked
    /// only when the uv-contour hash changes (8i.7).
    mask_cache: RefCell<HashMap<String, CachedMask>>,
    /// Lazily-built 1×1 white mask bound for hole-less surfaces (coverage 1.0).
    default_mask: RefCell<Option<(wgpu::Texture, wgpu::TextureView)>>,
}

impl PolygonBlitPipeline {
    /// Create the polygon warp/blit pipeline.
    ///
    /// # Errors
    ///
    /// Never returns `Err` today: every wgpu resource here is created
    /// infallibly (device validation failures surface on the device's error
    /// scope instead). The `Result` keeps the constructor signature uniform
    /// with the other pipelines so callers can `?` it.
    pub fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Result<Self> {
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Polygon Blit Bind Group Layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                // Hole coverage mask (8i.7).
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Polygon Blit Pipeline Layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });

        // Combined vertex + fragment shader with homography support
        let shader_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Polygon Warp Shader"),
            source: wgpu::ShaderSource::Wgsl(
                concat!(
                    include_str!("shaders/scaled_sample.wgsl"),
                    include_str!("shaders/polygon.wgsl")
                )
                .into(),
            ),
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Polygon Blit Pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader_module,
                entry_point: Some("vs_main"),
                buffers: &[Some(PolygonVertex::LAYOUT)],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader_module,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                unclipped_depth: false,
                polygon_mode: wgpu::PolygonMode::Fill,
                conservative: false,
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("Polygon Blit Sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        // Pre-allocate triple-buffered persistent pools (grow on demand). Each
        // frame in flight gets its own ring + vertex pool so consecutive frames
        // never write the buffer the GPU is still reading.
        let align = u64::from(device.limits().min_uniform_buffer_offset_alignment);
        let param_size = std::mem::size_of::<PolygonParams>() as u64;
        let ring_stride = param_size.div_ceil(align) * align;
        let initial_slots = MAX_DRAW_SLOTS as usize;
        let ring_buffers = std::array::from_fn(|i| {
            RefCell::new(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(&format!("Polygon Params Ring Buffer {i}")),
                size: initial_slots as u64 * ring_stride,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }))
        });
        let vertex_buffers = std::array::from_fn(|i| {
            RefCell::new(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(&format!("Polygon Vertex Pool {i}")),
                size: POLYGON_INITIAL_VERTEX_BYTES,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }))
        });

        Ok(Self {
            pipeline,
            bind_group_layout,
            sampler,
            ring_buffers,
            ring_stride,
            ring_slots: std::array::from_fn(|_| Cell::new(initial_slots)),
            vertex_buffers,
            vertex_capacity: std::array::from_fn(|_| Cell::new(POLYGON_INITIAL_VERTEX_BYTES)),
            frame_cursor: Cell::new(0),
            scratch_params: RefCell::new(Vec::new()),
            scratch_verts: RefCell::new(Vec::new()),
            mask_cache: RefCell::new(HashMap::new()),
            default_mask: RefCell::new(None),
        })
    }

    /// Bake or refresh the hole coverage mask for each drawn surface that has
    /// holes. Cached by uuid; rebakes only when the uv-contour hash changes.
    fn ensure_masks(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        draws: &[PolygonDrawDesc<'_>],
    ) {
        let mut cache = self.mask_cache.borrow_mut();
        for d in draws {
            if d.mask_uv_contours.is_empty() {
                continue;
            }
            let hash = hash_uv_contours(&d.mask_uv_contours);
            let fresh = cache.get(d.mask_uuid).is_some_and(|m| m.hash == hash);
            if fresh {
                continue;
            }
            let res = DEFAULT_MASK_RES;
            let bytes = bake_hole_mask(&d.mask_uv_contours, res);
            let (texture, view) = upload_mask_texture(device, queue, res, &bytes);
            cache.insert(
                d.mask_uuid.to_string(),
                CachedMask {
                    hash,
                    _texture: texture,
                    view,
                },
            );
        }
    }

    /// Lazily build the 1×1 white default mask (coverage 1.0) bound to hole-less
    /// surfaces.
    fn ensure_default_mask(&self, device: &wgpu::Device, queue: &wgpu::Queue) {
        let mut slot = self.default_mask.borrow_mut();
        if slot.is_none() {
            *slot = Some(upload_mask_texture(device, queue, 1, &[255u8]));
        }
    }

    /// Grow frame `idx`'s params ring buffer so it holds at least `needed` slots.
    fn ensure_ring_slots(&self, device: &wgpu::Device, idx: usize, needed: usize) {
        if needed <= self.ring_slots[idx].get() {
            return;
        }
        let new_slots = needed.next_power_of_two().max(MAX_DRAW_SLOTS as usize);
        *self.ring_buffers[idx].borrow_mut() = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(&format!("Polygon Params Ring Buffer {idx}")),
            size: new_slots as u64 * self.ring_stride,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.ring_slots[idx].set(new_slots);
    }

    /// Grow frame `idx`'s vertex pool so it holds at least `needed_bytes`.
    fn ensure_vertex_capacity(&self, device: &wgpu::Device, idx: usize, needed_bytes: u64) {
        if needed_bytes <= self.vertex_capacity[idx].get() {
            return;
        }
        let new_cap = needed_bytes
            .next_power_of_two()
            .max(POLYGON_INITIAL_VERTEX_BYTES);
        *self.vertex_buffers[idx].borrow_mut() = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(&format!("Polygon Vertex Pool {idx}")),
            size: new_cap,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.vertex_capacity[idx].set(new_cap);
    }

    /// Prepare a batch of surfaces for drawing this frame.
    ///
    /// Writes each surface's params into the persistent ring buffer and its
    /// vertices into the persistent vertex pool (growing both once up front if
    /// needed), then builds per-surface bind groups bound to their ring slot.
    /// No per-surface GPU buffer is allocated in steady state.
    ///
    /// Returns the prepared surfaces plus a handle to the vertex pool to bind;
    /// the caller holds the handle across the render pass and passes it to
    /// [`Self::draw`].
    ///
    /// # Panics
    ///
    /// Panics if the 1×1 default coverage mask is missing after
    /// `ensure_default_mask`, or if `size_of::<PolygonParams>()` is zero —
    /// neither is reachable.
    pub fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        draws: &[PolygonDrawDesc<'_>],
    ) -> (Vec<PreparedPolygon>, wgpu::Buffer) {
        let n = draws.len();
        // Rotate to the next pool set so this frame writes buffers the GPU is no
        // longer reading from a previous in-flight frame.
        let idx = self.frame_cursor.get();
        self.frame_cursor.set((idx + 1) % POLYGON_FRAMES_IN_FLIGHT);
        self.ensure_ring_slots(device, idx, n);
        let vertex_size = std::mem::size_of::<PolygonVertex>();
        let total_verts: usize = draws.iter().map(|d| d.vertices.len()).sum();
        self.ensure_vertex_capacity(device, idx, (total_verts * vertex_size) as u64);

        let param_size = std::mem::size_of::<PolygonParams>();
        let stride = self.ring_stride as usize;

        // Pack all slot params into one reusable staging blob, and concatenate
        // all surface vertices into another, so the whole frame uploads with a
        // single write_buffer each instead of two per surface. write_buffer
        // staging overhead dominated the per-surface path at high surface counts.
        let mut params_blob = self.scratch_params.borrow_mut();
        let mut verts_blob = self.scratch_verts.borrow_mut();
        params_blob.clear();
        params_blob.resize(n * stride, 0);
        verts_blob.clear();
        verts_blob.reserve(total_verts);

        let mut meta: Vec<(u64, u64, u32)> = Vec::with_capacity(n);
        let mut vertex_offset = 0u64;
        for (slot, d) in draws.iter().enumerate() {
            let params = PolygonParams::build(
                d.uv_scale,
                d.uv_offset,
                d.homography.as_ref(),
                d.overlap_zones,
                d.coded,
            );
            let off = slot * stride;
            params_blob[off..off + param_size].copy_from_slice(bytemuck::bytes_of(&params));

            let vertex_bytes = (d.vertices.len() * vertex_size) as u64;
            verts_blob.extend_from_slice(&d.vertices);
            meta.push((vertex_offset, vertex_bytes, (d.vertices.len() / 3) as u32));
            vertex_offset += vertex_bytes;
        }

        let ring = self.ring_buffers[idx].borrow();
        let vpool = self.vertex_buffers[idx].borrow();
        if n > 0 {
            queue.write_buffer(&ring, 0, &params_blob);
        }
        if !verts_blob.is_empty() {
            queue.write_buffer(&vpool, 0, bytemuck::cast_slice(&verts_blob));
        }

        // Bake/refresh per-surface hole masks (rebakes only on contour change).
        self.ensure_masks(device, queue, draws);
        self.ensure_default_mask(device, queue);
        let mask_cache = self.mask_cache.borrow();
        let default_mask = self.default_mask.borrow();
        let default_view = &default_mask.as_ref().expect("default mask initialized").1;

        let param_size = param_size as u64;
        let mut prepared = Vec::with_capacity(n);
        for (slot, (d, &(v_off, v_bytes, num_tris))) in draws.iter().zip(meta.iter()).enumerate() {
            let mask_view = if d.mask_uv_contours.is_empty() {
                default_view
            } else {
                mask_cache
                    .get(d.mask_uuid)
                    .map_or(default_view, |m| &m.view)
            };
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("Polygon Blit Bind Group (ring)"),
                layout: &self.bind_group_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(d.content_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &ring,
                            offset: slot as u64 * self.ring_stride,
                            size: Some(NonZeroU64::new(param_size).unwrap()),
                        }),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::TextureView(mask_view),
                    },
                ],
            });

            prepared.push(PreparedPolygon {
                bind_group,
                vertex_offset: v_off,
                vertex_bytes: v_bytes,
                num_triangles: num_tris,
            });
        }

        let vbuf = vpool.clone();
        (prepared, vbuf)
    }

    /// Draw a prepared surface batch into `render_pass`.
    ///
    /// `vertex_buffer` must be the pool handle returned by [`Self::prepare`];
    /// hold it across the render pass so its slices stay valid.
    pub fn draw<'a>(
        &'a self,
        render_pass: &mut wgpu::RenderPass<'a>,
        prepared: &'a [PreparedPolygon],
        vertex_buffer: &'a wgpu::Buffer,
    ) {
        render_pass.set_pipeline(&self.pipeline);
        for p in prepared {
            if p.num_triangles == 0 {
                continue;
            }
            render_pass.set_bind_group(0, &p.bind_group, &[]);
            render_pass.set_vertex_buffer(
                0,
                vertex_buffer.slice(p.vertex_offset..p.vertex_offset + p.vertex_bytes),
            );
            render_pass.draw(0..p.num_triangles * 3, 0..1);
        }
    }

    /// Ear-clip triangulate polygon vertices into CPU-side vertices.
    ///
    /// Handles concave polygons correctly (fan triangulation only works for
    /// convex). UVs map the bounding box to [0..1] (for Fill mode, the shader's
    /// `uv_scale/uv_offset` handle the rest). Returns an empty vec for degenerate
    /// input (< 3 vertices). The vertices are written into the pipeline's shared
    /// pool by [`Self::prepare`] — no GPU buffer is allocated here.
    pub fn triangulate_verts(
        canvas_verts: &[[f32; 2]],
        bb_x: f32,
        bb_y: f32,
        bb_w: f32,
        bb_h: f32,
    ) -> Vec<PolygonVertex> {
        if canvas_verts.len() < 3 {
            return Vec::new();
        }

        let indices = ear_clip_triangulate(canvas_verts);

        let to_vert = |v: &[f32; 2]| -> PolygonVertex {
            let u = if bb_w > 0.0 {
                (v[0] - bb_x) / bb_w
            } else {
                0.0
            };
            let t = if bb_h > 0.0 {
                (v[1] - bb_y) / bb_h
            } else {
                0.0
            };
            PolygonVertex {
                position: *v,
                uv: [u, t],
            }
        };

        let mut verts: Vec<PolygonVertex> = Vec::with_capacity(indices.len());
        for &idx in &indices {
            verts.push(to_vert(&canvas_verts[idx as usize]));
        }
        verts
    }

    /// Triangulate a combined (multi-contour) surface: ear-clip the primary
    /// contour plus every extra contour against the *shared* bounding box, then
    /// concatenate into a single triangle-list vertex buffer. This lets one draw
    /// render all disjoint pieces of a combined surface (each contour showing the
    /// content that falls over its area), matching the stage editor. A single
    /// warp mesh cannot represent disjoint contours, so callers use this for
    /// multi-contour surfaces instead of the warp path.
    pub fn triangulate_multi(
        primary: &[[f32; 2]],
        extras: &[Vec<[f32; 2]>],
        bb_x: f32,
        bb_y: f32,
        bb_w: f32,
        bb_h: f32,
    ) -> Vec<PolygonVertex> {
        let mut verts = Self::triangulate_verts(primary, bb_x, bb_y, bb_w, bb_h);
        for contour in extras {
            verts.extend(Self::triangulate_verts(contour, bb_x, bb_y, bb_w, bb_h));
        }
        verts
    }

    /// Build CPU-side vertices from a UV warp mesh grid.
    ///
    /// Each cell in the mesh grid (cols-1 × rows-1) becomes 2 triangles.
    /// Vertex positions come from `mesh.points[].position` (output space),
    /// UVs come from `mesh.points[].uv` (source texture space).
    /// The homography should be set to identity when using mesh warp.
    /// Returns an empty vec for an invalid mesh.
    pub fn mesh_verts(mesh: &super::warp::WarpMesh) -> Vec<PolygonVertex> {
        let cols = mesh.cols as usize;
        let rows = mesh.rows as usize;
        if cols < 2 || rows < 2 || mesh.points.len() != cols * rows {
            log::warn!(
                "Invalid mesh: cols={cols}, rows={rows}, points={} (expected {}). Returning empty mesh.",
                mesh.points.len(), cols * rows
            );
            return Vec::new();
        }

        let num_cells = (cols - 1) * (rows - 1);
        let mut verts: Vec<PolygonVertex> = Vec::with_capacity(num_cells * 6);

        for r in 0..(rows - 1) {
            for c in 0..(cols - 1) {
                let tl = &mesh.points[r * cols + c];
                let tr = &mesh.points[r * cols + c + 1];
                let bl = &mesh.points[(r + 1) * cols + c];
                let br = &mesh.points[(r + 1) * cols + c + 1];

                // Positions stay in output space [0..1]; the vertex shader
                // (with identity homography for mesh warp) converts to NDC,
                // matching the corner-pin path in `triangulate_verts`.
                let to_vert = |p: &super::warp::MeshPoint| -> PolygonVertex {
                    PolygonVertex {
                        position: p.position,
                        uv: p.uv,
                    }
                };

                // Triangle 1: TL, TR, BL
                verts.push(to_vert(tl));
                verts.push(to_vert(tr));
                verts.push(to_vert(bl));

                // Triangle 2: TR, BR, BL
                verts.push(to_vert(tr));
                verts.push(to_vert(br));
                verts.push(to_vert(bl));
            }
        }
        verts
    }
}

// === Ear-clipping triangulation for concave polygons ===

/// Ear-clipping triangulation for a simple (non-self-intersecting) polygon.
/// Returns triangle indices into the vertex array.
fn ear_clip_triangulate(verts: &[[f32; 2]]) -> Vec<u32> {
    let n = verts.len();
    if n < 3 {
        return Vec::new();
    }

    let mut idx: Vec<usize> = (0..n).collect();
    let mut result = Vec::with_capacity((n - 2) * 3);

    // Determine winding via signed area (y-down coords: negative = CCW)
    let signed_area: f32 = (0..n)
        .map(|i| {
            let a = verts[i];
            let b = verts[(i + 1) % n];
            (b[0] - a[0]) * (b[1] + a[1])
        })
        .sum();
    let ccw = signed_area < 0.0;

    let mut remaining = n;
    let mut fail_count = 0;
    let mut i = 0;

    while remaining > 2 && fail_count < remaining {
        let pi = idx[(i + remaining - 1) % remaining];
        let ci = idx[i % remaining];
        let ni = idx[(i + 1) % remaining];

        if ear_clip_is_ear(verts, &idx, pi, ci, ni, ccw) {
            result.push(pi as u32);
            result.push(ci as u32);
            result.push(ni as u32);
            idx.remove(i % remaining);
            remaining -= 1;
            fail_count = 0;
            if i >= remaining && remaining > 0 {
                i = 0;
            }
        } else {
            i = (i + 1) % remaining;
            fail_count += 1;
        }
    }

    result
}

fn ear_clip_cross(o: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0])
}

fn ear_clip_is_ear(
    verts: &[[f32; 2]],
    idx: &[usize],
    prev: usize,
    curr: usize,
    next: usize,
    ccw: bool,
) -> bool {
    let cross = ear_clip_cross(verts[prev], verts[curr], verts[next]);
    if ccw {
        if cross <= 0.0 {
            return false;
        }
    } else if cross >= 0.0 {
        return false;
    }

    for &vi in idx {
        if vi == prev || vi == curr || vi == next {
            continue;
        }
        if ear_clip_point_in_tri(verts[vi], verts[prev], verts[curr], verts[next]) {
            return false;
        }
    }
    true
}

fn ear_clip_point_in_tri(p: [f32; 2], a: [f32; 2], b: [f32; 2], c: [f32; 2]) -> bool {
    let d0 = ear_clip_cross(a, b, p);
    let d1 = ear_clip_cross(b, c, p);
    let d2 = ear_clip_cross(c, a, p);
    let has_neg = (d0 < 0.0) || (d1 < 0.0) || (d2 < 0.0);
    let has_pos = (d0 > 0.0) || (d1 > 0.0) || (d2 > 0.0);
    !(has_neg && has_pos)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture one grey a column, `greys`, four lines high, blitted onto
    /// a `to` × 4 target: each target column's grey.
    fn blit_greys(ctx: &GpuContext, greys: &[f32], to: u32) -> Vec<f32> {
        let columns: Vec<[f32; 4]> = greys.iter().map(|&g| [g, g, g, 1.0]).collect();
        blit_columns(ctx, &columns, to, None)
            .iter()
            .map(|c| c[0])
            .collect()
    }

    /// A picture one colour a column, four lines high, blitted onto a `to`
    /// × 4 target — only the part `part` (UV scale, offset) says, if any:
    /// each target column's colour.
    fn blit_columns(
        ctx: &GpuContext,
        columns: &[[f32; 4]],
        to: u32,
        part: Option<([f32; 2], [f32; 2])>,
    ) -> Vec<[f32; 4]> {
        blit_columns_read(ctx, columns, to, part, false)
    }

    /// [`blit_columns`], the picture read as it was `coded` — its colours
    /// code values, made light once filtered — or as light.
    fn blit_columns_read(
        ctx: &GpuContext,
        columns: &[[f32; 4]],
        to: u32,
        part: Option<([f32; 2], [f32; 2])>,
        coded: bool,
    ) -> Vec<[f32; 4]> {
        blit_columns_set(ctx, columns, to, |pipeline| {
            if part.is_some() || coded {
                let (scale, offset) = part.unwrap_or(([1.0, 1.0], [0.0, 0.0]));
                pipeline.set_uv_transform_of(&ctx.queue, 1.0, scale, offset, false, coded);
            }
        })
    }

    /// `columns` copied as their code values, as an input's picture is for
    /// the layers that show it scaled (`BlitPipeline::set_coded_copy`).
    fn copied_as_coded(ctx: &GpuContext, columns: &[[f32; 4]]) -> Vec<[f32; 4]> {
        blit_columns_set(ctx, columns, columns.len() as u32, |pipeline| {
            pipeline.set_coded_copy(&ctx.queue);
        })
    }

    /// Such a copy drawn `to` columns wide as a layer of the input draws it:
    /// filtered as the code values it holds and made light — its colour
    /// not weighted by how solid it is, as a deck holds it.
    fn copy_drawn(ctx: &GpuContext, copy: &[[f32; 4]], to: u32) -> Vec<[f32; 4]> {
        blit_columns_set(ctx, copy, to, |pipeline| {
            pipeline.set_uv_transform_of(&ctx.queue, 1.0, [1.0, 1.0], [0.0, 0.0], true, true);
        })
    }

    /// The same picture drawn so from its light, as it was before.
    fn light_drawn(ctx: &GpuContext, columns: &[[f32; 4]], to: u32) -> Vec<[f32; 4]> {
        blit_columns_set(ctx, columns, to, |pipeline| {
            pipeline.set_uv_transform_of(&ctx.queue, 1.0, [1.0, 1.0], [0.0, 0.0], true, false);
        })
    }

    /// [`blit_columns`] with the draw set up by `set`.
    fn blit_columns_set(
        ctx: &GpuContext,
        columns: &[[f32; 4]],
        to: u32,
        set: impl FnOnce(&BlitPipeline),
    ) -> Vec<[f32; 4]> {
        blit_columns_onto(ctx, columns, (to, 4), set)
    }

    /// The picture of [`blit_columns`], four lines high, blitted onto a
    /// target `to` wide and high — bigger or smaller down as well as across
    /// — with the draw set up by `set`: each target column's colour.
    fn blit_columns_onto(
        ctx: &GpuContext,
        columns: &[[f32; 4]],
        to: (u32, u32),
        set: impl FnOnce(&BlitPipeline),
    ) -> Vec<[f32; 4]> {
        let from = columns.len() as u32;
        let (to, lines) = to;
        let texture = |label, width, height, usage| {
            ctx.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba16Float,
                usage,
                view_formats: &[],
            })
        };
        let source = texture(
            "Greys",
            from,
            4,
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        );
        let target = texture(
            "Greys Blitted",
            to,
            lines,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        );
        let row: Vec<u16> = columns
            .iter()
            .flat_map(|c| c.map(|v| half::f16::from_f32(v).to_bits()))
            .collect();
        let words: Vec<u16> = (0..4).flat_map(|_| row.iter().copied()).collect();
        ctx.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &source,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            bytemuck::cast_slice(&words),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(from * 8),
                rows_per_image: Some(4),
            },
            wgpu::Extent3d {
                width: from,
                height: 4,
                depth_or_array_layers: 1,
            },
        );
        let pipeline = BlitPipeline::new(&ctx.device, wgpu::TextureFormat::Rgba16Float).unwrap();
        let source_view = source.create_view(&wgpu::TextureViewDescriptor::default());
        let target_view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = pipeline.create_bind_group(&ctx.device, &source_view);
        set(&pipeline);
        let row_bytes = (to * 8).div_ceil(256) * 256;
        let readback = ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Greys Readback"),
            size: u64::from(row_bytes) * u64::from(lines),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Greys Pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pipeline.render(&mut pass, &bind_group);
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row_bytes),
                    rows_per_image: Some(lines),
                },
            },
            wgpu::Extent3d {
                width: to,
                height: lines,
                depth_or_array_layers: 1,
            },
        );
        ctx.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = tx.send(result);
            });
        let _ = ctx.device.poll(wgpu::PollType::wait_indefinitely());
        rx.recv().unwrap().unwrap();
        let mapped = readback.slice(..).get_mapped_range().unwrap();
        // The second line, clear of the edge above (and, of four, below).
        let line = &mapped[row_bytes as usize..row_bytes as usize + to as usize * 8];
        bytemuck::cast_slice::<u8, u16>(line)
            .chunks(4)
            .map(|pixel| std::array::from_fn(|i| half::f16::from_bits(pixel[i]).to_f32()))
            .collect()
    }

    /// Columns black and white by turns, `n` of them.
    fn stripes(n: usize) -> Vec<f32> {
        (0..n).map(|x| if x % 2 == 0 { 1.0 } else { 0.0 }).collect()
    }

    /// Greys in no order, `n` of them, as eight bits hold them: fine detail,
    /// steps and slopes of every size.
    fn scattered(n: usize, seed: u32) -> Vec<f32> {
        let mut seed = seed;
        (0..n)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 24) as f32 / 255.0
            })
            .collect()
    }

    /// `columns` (see [`blit_columns`]) drawn at twice their size, across
    /// and down.
    fn twice_as_big(ctx: &GpuContext, columns: &[[f32; 4]]) -> Vec<[f32; 4]> {
        blit_columns_onto(ctx, columns, (columns.len() as u32 * 2, 8), |_| {})
    }

    /// `columns` drawn at half their size, across and down.
    fn half_as_big(ctx: &GpuContext, columns: &[[f32; 4]]) -> Vec<[f32; 4]> {
        blit_columns_onto(ctx, columns, (columns.len() as u32 / 2, 2), |_| {})
    }

    /// Greys as solid columns.
    fn solid(greys: &[f32]) -> Vec<[f32; 4]> {
        greys.iter().map(|&g| [g, g, g, 1.0]).collect()
    }

    /// An HD picture in a 4K show, back out on an HD screen, is the picture
    /// that came, pixel for pixel: drawn at twice its size each texel's
    /// pixels average to it (`sample_twice`), and the screen takes each
    /// pixel as the average of the two it covers. The bicubic it was drawn
    /// bigger with before gave one-pixel stripes back at 0.69 of their
    /// strength, and a one-pixel black line on white as a grey of 53 in 255
    /// between two of 228 (KJ's laptop on his 1080 screens, 3 Dec 2026).
    #[test]
    fn an_hd_picture_in_a_4k_show_comes_back_on_an_hd_screen_as_it_was() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        let line: Vec<f32> = (0..64).map(|x| if x % 8 == 4 { 0.0 } else { 1.0 }).collect();
        let slope: Vec<f32> = (0..64).map(|x| (x as f32 / 63.0).powi(2)).collect();
        for (what, greys) in [
            ("stripes", stripes(64)),
            ("a line", line),
            ("a slope", slope),
            ("scattered", scattered(64, 7)),
            ("scattered again", scattered(64, 0x9e37_79b9)),
        ] {
            let back = half_as_big(&ctx, &twice_as_big(&ctx, &solid(&greys)));
            for (x, (got, want)) in back.iter().zip(&greys).enumerate() {
                assert!(
                    (got[0] - want).abs() < 2e-3,
                    "{what}, column {x}: {:.4} back, {want:.4} sent",
                    got[0]
                );
            }
        }
        // Half solid all over, its colour weighted by that: the same.
        let half_solid: Vec<[f32; 4]> = scattered(64, 3)
            .iter()
            .map(|g| [g * 0.5, g * 0.25, 0.0, 0.5])
            .collect();
        let back = half_as_big(&ctx, &twice_as_big(&ctx, &half_solid));
        for (x, (got, want)) in back.iter().zip(&half_solid).enumerate() {
            for c in 0..4 {
                assert!(
                    (got[c] - want[c]).abs() < 2e-3,
                    "half solid, column {x}, channel {c}: {} back, {} sent",
                    got[c],
                    want[c]
                );
            }
        }
    }

    /// At twice its size, across and down: each texel's four pixels average
    /// to the texel, and none is brighter or darker than the texels around
    /// it — no halo, nothing for a screen to cut off at white or black.
    #[test]
    fn a_picture_drawn_at_twice_its_size_is_each_texel_shared_among_its_four_pixels() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        let across = scattered(40, 11);
        let down = scattered(24, 23);
        let drawn = blit_grid(&ctx, &across, &down, (80, 48), ([1.0, 1.0], [0.0, 0.0]));
        let texel = |x: usize, y: usize| across[x] * down[y];
        for y in 1..23 {
            for x in 1..39 {
                let four = [
                    drawn[2 * y][2 * x],
                    drawn[2 * y][2 * x + 1],
                    drawn[2 * y + 1][2 * x],
                    drawn[2 * y + 1][2 * x + 1],
                ];
                let mean = four.iter().sum::<f32>() / 4.0;
                assert!(
                    (mean - texel(x, y)).abs() < 1.5e-3,
                    "texel {x},{y}: its pixels {four:?} average {mean:.4}, it is {:.4}",
                    texel(x, y)
                );
                let around = [
                    texel(x, y),
                    texel(x - 1, y),
                    texel(x + 1, y),
                    texel(x, y - 1),
                    texel(x, y + 1),
                ];
                let low = around.iter().copied().fold(f32::MAX, f32::min) - 1.5e-3;
                let high = around.iter().copied().fold(f32::MIN, f32::max) + 1.5e-3;
                assert!(
                    four.iter().all(|v| (low..=high).contains(v)),
                    "texel {x},{y}: its pixels {four:?} leave {low:.4}..{high:.4}"
                );
            }
        }
    }

    /// A soft slope drawn at twice its size keeps sloping — each texel's
    /// pixels a quarter of the way to its neighbours — where a hard edge
    /// comes out as the picture's own pixels, twice as big.
    #[test]
    fn at_twice_its_size_a_slope_still_slopes_and_an_edge_stays_hard() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        let slope: Vec<f32> = (0..64).map(|x| x as f32 / 64.0).collect();
        let bigger = twice_as_big(&ctx, &solid(&slope));
        for (x, got) in bigger.iter().enumerate().take(124).skip(4) {
            let want = (x as f32 + 0.5) / 128.0 - 0.5 / 64.0;
            assert!(
                (got[0] - want).abs() < 1.5e-3,
                "the slope's column {x}: {:.4}, on the slope {want:.4}",
                got[0]
            );
        }
        let edge: Vec<f32> = (0..64).map(|x| if x < 32 { 0.0 } else { 1.0 }).collect();
        let bigger = twice_as_big(&ctx, &solid(&edge));
        for (x, got) in bigger.iter().enumerate() {
            let want = if x < 64 { 0.0 } else { 1.0 };
            assert!((got[0] - want).abs() < 1e-3, "the edge's column {x}: {}", got[0]);
        }
    }

    /// Whether a hard edge — black, then white from the picture's middle —
    /// drawn so shows a pixel that is neither: the mark of the bicubic,
    /// which mixes the texels either side of where a pixel lies.
    fn mixes_an_edge(drawn: &[f32]) -> bool {
        drawn[4..drawn.len() - 4].iter().any(|g| (0.02..=0.98).contains(g))
    }

    /// Only at twice its size exactly, each texel's pixels its own: a hair
    /// bigger or smaller, half a pixel aside, or twice across and not down,
    /// a pixel lies somewhere else in its texel than a quarter from its
    /// middle and the picture is drawn as it was, by the bicubic. Taken for
    /// twice its size there, it would be drawn half a pixel from where it is.
    #[test]
    fn a_picture_not_at_twice_its_size_exactly_is_drawn_by_the_bicubic() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        let edge: Vec<f32> = (0..64).map(|x| if x < 32 { 0.0 } else { 1.0 }).collect();
        let columns = solid(&edge);
        // Twice as high each time; across, as said.
        let drawn = |wide: u32, aside: f32| -> Vec<f32> {
            blit_columns_onto(&ctx, &columns, (wide, 8), |pipeline| {
                let offset = [aside / 64.0, 0.0];
                pipeline.set_uv_transform_of(&ctx.queue, 1.0, [1.0, 1.0], offset, false, false);
            })
            .iter()
            .map(|c| c[0])
            .collect()
        };
        assert!(!mixes_an_edge(&drawn(128, 0.0)), "at twice its size");
        assert!(mixes_an_edge(&drawn(120, 0.0)), "a little under twice");
        assert!(mixes_an_edge(&drawn(136, 0.0)), "a little over twice");
        // The picture a quarter of a texel aside: half a pixel.
        assert!(mixes_an_edge(&drawn(128, 0.25)), "half a pixel aside");
        // Twice across, its own size down.
        assert!(mixes_an_edge(&blit_greys(&ctx, &edge, 128)), "twice across only");
        let flat = vec![1.0; 24];
        // Twice down, its own size across: the edge lying down.
        let drawn = blit_grid(&ctx, &flat, &edge, (24, 128), ([1.0, 1.0], [0.0, 0.0]));
        let down: Vec<f32> = drawn.iter().map(|line| line[12]).collect();
        assert!(mixes_an_edge(&down), "twice down only");
    }

    /// A picture drawn smaller by more than half — a 4K show on a screen
    /// not exactly half its size — is each pixel's texels averaged: its
    /// finest stripes come out grey, not beating light and dark (moiré).
    #[test]
    fn a_picture_drawn_smaller_averages_what_each_pixel_covers() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        let smaller = blit_greys(&ctx, &stripes(160), 64);
        let inner = &smaller[4..60];
        let (lowest, highest) = inner
            .iter()
            .fold((f32::MAX, f32::MIN), |(lo, hi), &g| (lo.min(g), hi.max(g)));
        assert!(
            highest - lowest < 0.3,
            "between {lowest:.3} and {highest:.3}"
        );
    }

    /// The average of `greys` from texel `from` to texel `to`, a texel in
    /// part counted in part: what a pixel covering them shows.
    fn covered(greys: &[f32], from: f32, to: f32) -> f32 {
        let within = |x: usize| ((x as f32 + 1.0).min(to) - (x as f32).max(from)).max(0.0);
        let sum: f32 = greys.iter().enumerate().map(|(x, g)| g * within(x)).sum();
        sum / (to - from)
    }

    /// A picture drawn smaller by no whole number — a window fitted into a
    /// show — is each pixel the average of the texels it covers exactly, a
    /// texel covered in part counted in part: each tap in the middle of its
    /// share took in the texels beside it too, and stripes a pixel and a
    /// half apiece came with an eighth of their contrast gone (0.625 and
    /// 0.375 where what they cover is 0.667 and 0.333).
    #[test]
    fn a_picture_drawn_smaller_is_each_pixel_what_it_covers_exactly() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        // One and a half texels a pixel, a little more, two and a half,
        // three and a half: two, three and four taps across.
        for from in [96usize, 100, 160, 224] {
            let greys = stripes(from);
            let smaller = blit_greys(&ctx, &greys, 64);
            let each = from as f32 / 64.0;
            for (x, g) in smaller.iter().enumerate().take(60).skip(4) {
                let want = covered(&greys, x as f32 * each, (x + 1) as f32 * each);
                assert!(
                    (g - want).abs() < 0.012,
                    "{from} wide, column {x}: {g:.3}, covers {want:.3}"
                );
            }
        }
    }

    /// A picture grey `across[x] * down[y]` at each texel, only its `part`
    /// (UV scale, offset) blitted onto a target `to` wide and high: each
    /// target pixel's grey, line by line.
    fn blit_grid(
        ctx: &GpuContext,
        across: &[f32],
        down: &[f32],
        to: (u32, u32),
        part: ([f32; 2], [f32; 2]),
    ) -> Vec<Vec<f32>> {
        let from = (across.len() as u32, down.len() as u32);
        let texture = |label, (width, height): (u32, u32), usage| {
            ctx.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba16Float,
                usage,
                view_formats: &[],
            })
        };
        let source = texture(
            "Grid",
            from,
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        );
        let target = texture(
            "Grid Blitted",
            to,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        );
        let opaque = half::f16::from_f32(1.0).to_bits();
        let words: Vec<u16> = down
            .iter()
            .flat_map(|line| {
                across.iter().flat_map(move |column| {
                    let grey = half::f16::from_f32(column * line).to_bits();
                    [grey, grey, grey, opaque]
                })
            })
            .collect();
        ctx.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &source,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            bytemuck::cast_slice(&words),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(from.0 * 8),
                rows_per_image: Some(from.1),
            },
            wgpu::Extent3d {
                width: from.0,
                height: from.1,
                depth_or_array_layers: 1,
            },
        );
        let pipeline = BlitPipeline::new(&ctx.device, wgpu::TextureFormat::Rgba16Float).unwrap();
        let source_view = source.create_view(&wgpu::TextureViewDescriptor::default());
        let target_view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = pipeline.create_bind_group(&ctx.device, &source_view);
        pipeline.set_uv_transform_of(&ctx.queue, 1.0, part.0, part.1, false, false);
        let row_bytes = (to.0 * 8).div_ceil(256) * 256;
        let readback = ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Grid Readback"),
            size: u64::from(row_bytes) * u64::from(to.1),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Grid Pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pipeline.render(&mut pass, &bind_group);
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row_bytes),
                    rows_per_image: Some(to.1),
                },
            },
            wgpu::Extent3d {
                width: to.0,
                height: to.1,
                depth_or_array_layers: 1,
            },
        );
        ctx.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = tx.send(result);
            });
        let _ = ctx.device.poll(wgpu::PollType::wait_indefinitely());
        rx.recv().unwrap().unwrap();
        let mapped = readback.slice(..).get_mapped_range().unwrap();
        mapped
            .chunks(row_bytes as usize)
            .map(|line| {
                bytemuck::cast_slice::<u8, u16>(&line[..to.0 as usize * 8])
                    .chunks(4)
                    .map(|pixel| half::f16::from_bits(pixel[0]).to_f32())
                    .collect()
            })
            .collect()
    }

    /// The grey a tap at `at` (in texels) shows of `greys`: of the two
    /// texels whose middles it lies between, by how near each is.
    fn between(greys: &[f32], at: f32) -> f32 {
        let first = (at - 0.5).floor();
        let far = at - 0.5 - first;
        greys[first as usize] * (1.0 - far) + greys[first as usize + 1] * far
    }

    /// ...across and down alike, each by its own measure, of a part that
    /// begins and ends within a texel — a window cropped, then fitted or
    /// stretched: smaller both ways, each pixel is what it covers of both;
    /// smaller across and bigger down, what it covers across of the two
    /// lines it lies between.
    #[test]
    fn a_picture_drawn_smaller_across_and_down_is_what_each_pixel_covers() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        let across: Vec<f32> = (0..40).map(|x| ((x * 37) % 64) as f32 / 63.0).collect();
        let down: Vec<f32> = (0..40).map(|y| ((y * 23) % 32) as f32 / 31.0).collect();
        // Across: a texel and a half a pixel, from a quarter into the
        // third texel. Down: two and a half, then four fifths of one.
        let (left, wide) = (2.25_f32, 1.5_f32);
        for (top, high, lines) in [(3.4_f32, 2.5_f32, 12_u32), (2.3, 0.8, 24)] {
            let part = (
                [24.0 * wide / 40.0, lines as f32 * high / 40.0],
                [left / 40.0, top / 40.0],
            );
            let drawn = blit_grid(&ctx, &across, &down, (24, lines), part);
            assert_eq!(drawn.len(), lines as usize);
            for (y, line) in drawn.iter().enumerate().take(lines as usize - 2).skip(2) {
                let begins = top + y as f32 * high;
                let of_lines = if high > 1.0 {
                    covered(&down, begins, begins + high)
                } else {
                    between(&down, begins + high * 0.5)
                };
                for (x, got) in line.iter().enumerate().take(22).skip(2) {
                    let begins = left + x as f32 * wide;
                    let want = covered(&across, begins, begins + wide) * of_lines;
                    assert!(
                        (got - want).abs() < 0.012,
                        "{high} down, pixel {x} of line {y}: {got:.3}, covers {want:.3}"
                    );
                }
            }
        }
    }

    /// A code value (sRGB) as light, as the GPU makes it reading an sRGB
    /// texture.
    fn light(coded: f32) -> f32 {
        if coded < 0.04045 {
            coded / 12.92
        } else {
            ((coded + 0.055) / 1.055).powf(2.4)
        }
    }

    /// A picture read as it was coded is filtered so and made light after:
    /// at its own size each pixel is its texel's light, as the GPU would
    /// have made it, and drawn half its size, stripes
    /// black and white come out the grey half-way between them as coded, as
    /// dark as anything else that shrinks a picture makes them, not the
    /// lighter grey half-way between them as light.
    #[test]
    fn a_picture_read_as_coded_is_filtered_so_then_made_light() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        let columns =
            |greys: &[f32]| -> Vec<[f32; 4]> { greys.iter().map(|&g| [g, g, g, 1.0]).collect() };
        let greys: Vec<f32> = (0..64).map(|x| ((x * 37) % 64) as f32 / 63.0).collect();
        let same = blit_columns_read(&ctx, &columns(&greys), 64, None, true);
        for (x, (g, c)) in greys.iter().zip(&same).enumerate() {
            let want = light(*g);
            assert!(
                (c[0] - want).abs() < 2e-3,
                "column {x}: {g} became {}, its light {want}",
                c[0]
            );
            assert!((c[3] - 1.0).abs() < 2e-3, "column {x}: alpha {}", c[3]);
        }
        let striped = columns(&stripes(128));
        let coded = blit_columns_read(&ctx, &striped, 64, None, true);
        let as_light = blit_columns_read(&ctx, &striped, 64, None, false);
        for (x, (c, l)) in coded.iter().zip(&as_light).enumerate().take(60).skip(4) {
            assert!(
                (c[0] - light(0.5)).abs() < 0.01,
                "column {x}: {} as coded, not {}",
                c[0],
                light(0.5)
            );
            assert!((l[0] - 0.5).abs() < 0.01, "column {x}: {} as light", l[0]);
        }
    }

    /// Light as its code value (sRGB), past white too: `light` back.
    fn coded(light: f32) -> f32 {
        if light < 0.003_130_8 {
            light * 12.92
        } else {
            1.055 * light.powf(1.0 / 2.4) - 0.055
        }
    }

    /// One of Nida's own pictures — light, its colour weighted by how solid
    /// it is, brighter than white here and there — copied as its code
    /// values holds each colour's code values weighted alike; and the copy
    /// drawn at its own size is the picture it was copied from.
    /// A picture copied as a screen shows it holds its colours' code values
    /// as they are held — whatever it says of how solid it is: light where
    /// nothing is solid (a glow) stays, colour is not divided by solidity —
    /// on past white and mirrored below black, nothing cut off, and its
    /// alpha as it was.
    #[test]
    fn a_picture_copied_as_a_screen_shows_it_keeps_its_colours_whatever_its_alpha() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        // Up to one and a half times white; the third colour below black.
        let picture: Vec<[f32; 4]> = (0..96)
            .map(|x| {
                let g = ((x * 37) % 64) as f32 / 42.0;
                [g, g * 0.5, -g * 0.5, [1.0, 0.5, 0.0][x % 3]]
            })
            .collect();
        let copy = blit_columns_set(&ctx, &picture, picture.len() as u32, |pipeline| {
            pipeline.set_coded_copy_as_shown(&ctx.queue);
        });
        for (x, (c, p)) in copy.iter().zip(&picture).enumerate() {
            let want = [coded(p[0]), coded(p[1]), -coded(-p[2]), p[3]];
            for channel in 0..4 {
                assert!(
                    (c[channel] - want[channel]).abs() < 2e-3,
                    "column {x}, channel {channel}: {} for {}",
                    c[channel],
                    want[channel]
                );
            }
        }
    }

    #[test]
    fn a_picture_copied_as_its_code_values_comes_back_the_picture_it_was() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        // Greys of every kind, up to three times white; solid, half solid
        // and clear by turns.
        let straight: Vec<(f32, f32)> = (0..96)
            .map(|x| (((x * 37) % 64) as f32 / 21.0, [1.0, 0.5, 0.0][x % 3]))
            .collect();
        let picture: Vec<[f32; 4]> = straight.iter().map(|&(g, a)| [g * a, g * a * 0.5, 0.0, a]).collect();
        let copy = copied_as_coded(&ctx, &picture);
        for (x, (c, &(g, a))) in copy.iter().zip(&straight).enumerate() {
            let want = [coded(g) * a, coded(g * 0.5) * a, 0.0, a];
            for channel in 0..4 {
                assert!(
                    (c[channel] - want[channel]).abs() < 2e-3 * (1.0 + want[channel]),
                    "column {x}, channel {channel}: {} for {}",
                    c[channel],
                    want[channel]
                );
            }
        }
        let back = copy_drawn(&ctx, &copy, 96);
        for (x, (b, &(g, a))) in back.iter().zip(&straight).enumerate() {
            // (A clear pixel has no colour to come back.)
            let want = if a > 0.0 { [g, g * 0.5, 0.0, a] } else { [0.0; 4] };
            for channel in 0..4 {
                assert!(
                    (b[channel] - want[channel]).abs() < 4e-3 * (1.0 + want[channel]),
                    "column {x}, channel {channel}: {} for {}",
                    b[channel],
                    want[channel]
                );
            }
        }
    }

    /// The copy drawn smaller is filtered as the code values it holds: the
    /// finest stripes at half and a quarter size come out the grey half-way
    /// between black and white as coded (0.214 of light), as a camera's or
    /// a capture's do — where the picture itself, drawn so from its light,
    /// comes out the lighter grey half-way as light. A little smaller and
    /// at 0.41 of its size the copy's stripes weigh more than the light's
    /// all along. Half solid all over, the same greys, half solid; and four
    /// times white stays four times white.
    #[test]
    fn a_picture_copied_as_its_code_values_and_drawn_smaller_keeps_its_weight() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        let columns = |greys: &[f32], a: f32| -> Vec<[f32; 4]> {
            greys.iter().map(|&g| [g * a, g * a, g * a, a]).collect()
        };
        for solid in [1.0_f32, 0.5] {
            for from in [128, 256] {
                let picture = columns(&stripes(from), solid);
                let copy = copied_as_coded(&ctx, &picture);
                let as_coded = copy_drawn(&ctx, &copy, 64);
                let as_light = light_drawn(&ctx, &picture, 64);
                for (x, (c, l)) in as_coded.iter().zip(&as_light).enumerate().take(60).skip(4) {
                    assert!((c[0] - light(0.5)).abs() < 0.01, "{from} wide, {solid} solid, column {x}: {}", c[0]);
                    assert!((c[3] - solid).abs() < 2e-3, "{from} wide, column {x}: {} solid", c[3]);
                    assert!((l[0] - 0.5).abs() < 0.01, "{from} wide, {solid} solid, column {x}: {} as light", l[0]);
                }
            }
        }
        // Lines a texel wide, one in four: a page of text.
        let page: Vec<f32> = (0..256).map(|x| if x % 4 == 1 { 0.0 } else { 1.0 }).collect();
        let picture = columns(&page, 1.0);
        let copy = copied_as_coded(&ctx, &picture);
        for to in [224, 205, 106] {
            let mean = |drawn: &[[f32; 4]]| {
                let inner = &drawn[8..drawn.len() - 8];
                inner.iter().map(|c| coded(c[0])).sum::<f32>() / inner.len() as f32
            };
            let (as_coded, as_light) = (mean(&copy_drawn(&ctx, &copy, to)), mean(&light_drawn(&ctx, &picture, to)));
            // The page itself: three quarters white.
            assert!((as_coded - 0.75).abs() < 0.03, "{to} wide: the page weighs {as_coded}");
            assert!(as_light > as_coded + 0.04, "{to} wide: as light {as_light}, paler than {as_coded}");
        }
        let bright = columns(&[4.0; 128], 1.0);
        let copy = copied_as_coded(&ctx, &bright);
        for to in [128, 64, 112] {
            for (x, c) in copy_drawn(&ctx, &copy, to).iter().enumerate() {
                assert!((c[0] - 4.0).abs() < 0.02, "{to} wide, column {x}: {}", c[0]);
            }
        }
    }

    /// Drawn at a half and a quarter size — a 4K show on an HD screen, a
    /// preview of it — the finest stripes come out grey: every texel a pixel
    /// covers taken in, two at a time by a tap between them, none skipped to
    /// beat as moiré.
    #[test]
    fn a_picture_drawn_far_smaller_still_averages() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        for to in [128, 64] {
            let smaller = blit_greys(&ctx, &stripes(256), to);
            let inner = &smaller[4..to as usize - 4];
            for (x, g) in inner.iter().enumerate() {
                assert!((g - 0.5).abs() < 0.08, "{to} wide, column {x}: {g:.3}");
            }
        }
    }

    /// Drawn at half size but offset by half a texel (a slice starting
    /// between texels), the stripes still come out grey: the fewer taps are
    /// only for a pixel grid on the texel edges.
    #[test]
    fn a_picture_half_a_texel_off_still_averages() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        let columns: Vec<[f32; 4]> = stripes(130)
            .iter()
            .map(|&g| [g, g, g, 1.0])
            .collect();
        // 128 texels from 0.5 in: two a pixel, the grid half a texel off.
        let drawn = blit_columns(&ctx, &columns, 64, Some(([128.0 / 130.0, 1.0], [0.5 / 130.0, 0.0])));
        for (x, c) in drawn[2..62].iter().enumerate() {
            assert!((c[0] - 0.5).abs() < 0.08, "column {x}: {:.3}", c[0]);
        }
    }

    /// What drawing a 4K picture at a quarter size costs, a thousand times
    /// waited for — a measurement, run by hand (`-- --ignored --nocapture`).
    #[test]
    #[ignore = "a measurement"]
    fn cost_of_drawing_4k_at_a_quarter() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        let texture = |label, width, height, usage| {
            ctx.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba16Float,
                usage,
                view_formats: &[],
            })
        };
        let source = texture("4K", 3840, 2160, wgpu::TextureUsages::TEXTURE_BINDING);
        let target = texture("Quarter", 960, 540, wgpu::TextureUsages::RENDER_ATTACHMENT);
        let source_view = source.create_view(&wgpu::TextureViewDescriptor::default());
        let target_view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let blit = BlitPipeline::new(&ctx.device, wgpu::TextureFormat::Rgba16Float).expect("blit");
        let bind = blit.create_bind_group(&ctx.device, &source_view);
        let run = |times: u32| {
            let started = std::time::Instant::now();
            for _ in 0..times {
                let mut encoder = ctx
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
                {
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: None,
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &target_view,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                store: wgpu::StoreOp::Store,
                            },
                            depth_slice: None,
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    blit.render(&mut pass, &bind);
                }
                ctx.submit(std::iter::once(encoder.finish()));
            }
            ctx.device
                .poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: None,
                })
                .ok();
            started.elapsed()
        };
        run(50);
        let took = run(1000);
        println!("4K at a quarter: {:.3} ms a draw", took.as_secs_f64() * 1000.0 / 1000.0);
    }

    /// What showing an input scaled in another costs, a thousand draws of
    /// each waited for: the input's picture drawn from its light, as it
    /// was; its copy as code values made (once a frame, however many
    /// layers show it); and the copy drawn. A show of 2160 lines and one of
    /// 1080; a layer at 0.88, 0.80, a half and 0.41 of the picture's size.
    /// The cost does not go by what the picture is. A measurement, run by
    /// hand (`-- --ignored --nocapture`).
    #[test]
    #[ignore = "a measurement"]
    fn cost_of_an_input_shown_scaled() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        let texture = |label, width, height, usage| {
            ctx.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba16Float,
                usage,
                view_formats: &[],
            })
        };
        let blit = BlitPipeline::new(&ctx.device, wgpu::TextureFormat::Rgba16Float).expect("blit");
        let draw = |from: &wgpu::TextureView, to: &wgpu::TextureView, times: u32| {
            let bind = blit.create_bind_group(&ctx.device, from);
            let started = std::time::Instant::now();
            for _ in 0..times {
                let mut encoder = ctx
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
                {
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: None,
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: to,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                store: wgpu::StoreOp::Store,
                            },
                            depth_slice: None,
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    blit.render(&mut pass, &bind);
                }
                ctx.submit(std::iter::once(encoder.finish()));
            }
            ctx.device
                .poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: None,
                })
                .ok();
            started.elapsed().as_secs_f64() * 1000.0 / f64::from(times)
        };
        for (wide, high) in [(3840_u32, 2160_u32), (1920, 1080)] {
            let both = wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_DST;
            let source = texture("An input", wide, high, both);
            let copy = texture("Its copy", wide, high, both);
            // Detail in every pixel: the worst a picture can be.
            let mut seed = 0x9e37_79b9_u32;
            let words: Vec<u16> = (0..wide * high)
                .flat_map(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let grey = half::f16::from_f32((seed >> 8) as f32 / 16_777_216.0).to_bits();
                    [grey, grey, grey, half::f16::from_f32(1.0).to_bits()]
                })
                .collect();
            ctx.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &source,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                bytemuck::cast_slice(&words),
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(wide * 8),
                    rows_per_image: Some(high),
                },
                wgpu::Extent3d {
                    width: wide,
                    height: high,
                    depth_or_array_layers: 1,
                },
            );
            let source_view = source.create_view(&wgpu::TextureViewDescriptor::default());
            let copy_view = copy.create_view(&wgpu::TextureViewDescriptor::default());
            blit.set_coded_copy(&ctx.queue);
            draw(&source_view, &copy_view, 50);
            println!(
                "{high} lines: the copy as code values, once a frame: {:.3} ms",
                draw(&source_view, &copy_view, 1000)
            );
            for size in [0.8795_f32, 0.80, 0.5, 0.4148] {
                let to = ((wide as f32 * size) as u32, (high as f32 * size) as u32);
                let target = texture("A layer", to.0, to.1, wgpu::TextureUsages::RENDER_ATTACHMENT);
                let target_view = target.create_view(&wgpu::TextureViewDescriptor::default());
                let mut took = [0.0; 2];
                for (coded, took) in [false, true].into_iter().zip(&mut took) {
                    blit.set_uv_transform_of(&ctx.queue, 1.0, [1.0; 2], [0.0; 2], true, coded);
                    let from = if coded { &copy_view } else { &source_view };
                    draw(from, &target_view, 50);
                    *took = draw(from, &target_view, 1000);
                }
                println!(
                    "{high} lines, a layer at {size} of it: from its light {:.3} ms, from the copy {:.3} ms",
                    took[0], took[1]
                );
            }
        }
    }

    /// What drawing a picture at twice its size costs, a thousand draws of
    /// each waited for: each texel's pixels its own (`sample_twice`) beside
    /// the bicubic it was drawn with before — the same picture a quarter of
    /// a texel aside, which the bicubic still draws. Into a show of 2160
    /// lines and one of 1080; detail in every pixel. A measurement, run by
    /// hand (`-- --ignored --nocapture`).
    #[test]
    #[ignore = "a measurement"]
    fn cost_of_a_picture_drawn_at_twice_its_size() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        let texture = |label, width, height, usage| {
            ctx.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba16Float,
                usage,
                view_formats: &[],
            })
        };
        let blit = BlitPipeline::new(&ctx.device, wgpu::TextureFormat::Rgba16Float).expect("blit");
        let draw = |from: &wgpu::TextureView, to: &wgpu::TextureView, times: u32| {
            let bind = blit.create_bind_group(&ctx.device, from);
            let started = std::time::Instant::now();
            for _ in 0..times {
                let mut encoder = ctx
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
                {
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: None,
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: to,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                store: wgpu::StoreOp::Store,
                            },
                            depth_slice: None,
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    blit.render(&mut pass, &bind);
                }
                ctx.submit(std::iter::once(encoder.finish()));
            }
            ctx.device
                .poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: None,
                })
                .ok();
            started.elapsed().as_secs_f64() * 1000.0 / f64::from(times)
        };
        for (wide, high) in [(1920_u32, 1080_u32), (960, 540)] {
            let source = texture(
                "A picture",
                wide,
                high,
                wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            );
            let mut seed = 0x9e37_79b9_u32;
            let words: Vec<u16> = (0..wide * high)
                .flat_map(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let grey = half::f16::from_f32((seed >> 8) as f32 / 16_777_216.0).to_bits();
                    [grey, grey, grey, half::f16::from_f32(1.0).to_bits()]
                })
                .collect();
            ctx.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &source,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                bytemuck::cast_slice(&words),
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(wide * 8),
                    rows_per_image: Some(high),
                },
                wgpu::Extent3d {
                    width: wide,
                    height: high,
                    depth_or_array_layers: 1,
                },
            );
            let source_view = source.create_view(&wgpu::TextureViewDescriptor::default());
            let target = texture(
                "The show",
                wide * 2,
                high * 2,
                wgpu::TextureUsages::RENDER_ATTACHMENT,
            );
            let target_view = target.create_view(&wgpu::TextureViewDescriptor::default());
            let mut took = [0.0; 2];
            for (round, took) in took.iter_mut().enumerate() {
                let aside = [0.25 / wide as f32 * round as f32, 0.0];
                for coded in [false, true] {
                    blit.set_uv_transform_of(&ctx.queue, 1.0, [1.0; 2], aside, false, coded);
                    draw(&source_view, &target_view, 50);
                    *took += draw(&source_view, &target_view, 1000) / 2.0;
                }
            }
            println!(
                "into {} lines: each texel's pixels its own {:.3} ms a draw, the bicubic {:.3} ms",
                high * 2,
                took[0],
                took[1]
            );
        }
    }

    /// A hard edge drawn bigger gets no halo: bicubic's overshoot either
    /// side of it is held within what it samples.
    #[test]
    fn an_edge_drawn_bigger_gets_no_halo() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        let edge: Vec<f32> = (0..64).map(|x| if x < 32 { 0.0 } else { 1.0 }).collect();
        let bigger = blit_greys(&ctx, &edge, 128);
        for (x, g) in bigger.iter().enumerate() {
            assert!((-1e-3..=1.001).contains(g), "column {x}: {g}");
        }
        assert!(bigger[60] < 0.01 && bigger[67] > 0.99, "still an edge");
    }

    /// The shaders that draw a picture scaled — a deck into the show, the
    /// show onto a screen or a surface — build and pass wgpu's checks.
    #[test]
    fn the_scaling_shaders_build() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        let scope = ctx.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let _surface = PolygonBlitPipeline::new(&ctx.device, wgpu::TextureFormat::Bgra8UnormSrgb);
        let _blit = BlitPipeline::new(&ctx.device, wgpu::TextureFormat::Bgra8UnormSrgb);
        let error = pollster::block_on(scope.pop());
        assert!(error.is_none(), "{error:?}");
    }

    /// A 4K show on an HD screen, exactly half its size, is each pixel the
    /// two texels it covers, across the whole width: two-pixel stripes come
    /// out one pixel each, full strength — none taken three texels at a
    /// time by a derivative rounded a little over two.
    #[test]
    fn a_4k_show_on_an_hd_screen_keeps_two_pixel_detail() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        let stripes: Vec<f32> = (0..3840)
            .map(|x| if x % 4 < 2 { 1.0 } else { 0.0 })
            .collect();
        let hd = blit_greys(&ctx, &stripes, 1920);
        for (x, g) in hd.iter().enumerate() {
            let want = if x % 2 == 0 { 1.0 } else { 0.0 };
            assert!((g - want).abs() < 0.01, "column {x}: {g}");
        }
    }

    /// A bus — a part of the master — drawn smaller takes nothing of the
    /// bus beside it: its taps stay inside its part.
    #[test]
    fn a_part_drawn_smaller_takes_nothing_from_beside_it() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        // Columns 16–47 black, white either side; the black part drawn.
        let columns: Vec<[f32; 4]> = (0..64)
            .map(|x| {
                if (16..48).contains(&x) {
                    [0.0, 0.0, 0.0, 1.0]
                } else {
                    [1.0; 4]
                }
            })
            .collect();
        let drawn = blit_columns(&ctx, &columns, 20, Some(([0.5, 1.0], [0.25, 0.0])));
        for (x, c) in drawn.iter().enumerate() {
            assert!(c[0] < 0.001, "column {x}: {}", c[0]);
        }
    }

    /// A part cut at a fraction of a texel takes no texel whose centre lies
    /// outside it; one narrower than a texel, the texel its middle is in.
    #[test]
    fn a_part_cut_between_texels_takes_nothing_from_beside_it() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        // Columns 17–48 black, white either side; texels 16.75 to 48.75 drawn.
        let columns: Vec<[f32; 4]> = (0..64)
            .map(|x| {
                if (17..=48).contains(&x) {
                    [0.0, 0.0, 0.0, 1.0]
                } else {
                    [1.0; 4]
                }
            })
            .collect();
        for to in [20, 32] {
            let drawn = blit_columns(&ctx, &columns, to, Some(([0.5, 1.0], [16.75 / 64.0, 0.0])));
            for (x, c) in drawn.iter().enumerate() {
                assert!(c[0] < 0.001, "{to} wide, column {x}: {}", c[0]);
            }
        }
        // Texels 2.25 to 2.75 — inside texel 2, black — drawn bigger.
        let mut columns = vec![[1.0; 4]; 64];
        columns[2] = [0.0, 0.0, 0.0, 1.0];
        let drawn = blit_columns(
            &ctx,
            &columns,
            8,
            Some(([0.5 / 64.0, 1.0], [2.25 / 64.0, 0.0])),
        );
        for (x, c) in drawn.iter().enumerate() {
            assert!(c[0] < 0.001, "column {x}: {}", c[0]);
        }
    }

    /// A picture with transparency drawn bigger keeps its premultiplied
    /// colour within its alpha: no bright fringe at an edge.
    #[test]
    fn transparent_edges_drawn_bigger_get_no_fringe() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        let columns: Vec<[f32; 4]> = (0..64)
            .map(|x| match x % 4 {
                0 => [0.0, 0.0, 0.0, 1.0],
                2 => [1.0, 0.0, 0.0, 1.0],
                _ => [0.0; 4],
            })
            .collect();
        let bigger = blit_columns(&ctx, &columns, 256, None);
        for (x, c) in bigger.iter().enumerate() {
            assert!(
                c[0] <= c[3] + 1e-3,
                "column {x}: red {} over alpha {}",
                c[0],
                c[3]
            );
        }
    }

    /// A picture drawn at its own size stays exactly as it is.
    #[test]
    fn a_picture_drawn_at_its_own_size_is_unchanged() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        let greys: Vec<f32> = (0..64).map(|x| ((x * 37) % 64) as f32 / 63.0).collect();
        let same = blit_greys(&ctx, &greys, 64);
        for (x, (a, b)) in greys.iter().zip(&same).enumerate() {
            assert!((a - b).abs() < 2e-3, "column {x}: {a} became {b}");
        }
    }
    use crate::renderer::context::GpuContext;

    const QUAD: [[f32; 2]; 4] = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];

    /// Every emitted index must reference a real vertex, in whole triangles.
    fn assert_valid_indices(indices: &[u32], n: usize) {
        assert_eq!(indices.len() % 3, 0, "indices must form whole triangles");
        for &i in indices {
            assert!((i as usize) < n, "index {i} out of range for {n} verts");
        }
    }

    #[test]
    fn presentation_blit_shader_builds_for_eight_and_ten_bit_targets() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        for format in [
            wgpu::TextureFormat::Rgba8UnormSrgb,
            wgpu::TextureFormat::Rgb10a2Unorm,
        ] {
            BlitPipeline::new(&ctx.device, format).expect("presentation blit pipeline");
        }
    }

    #[test]
    fn encoder_native_rgb10_gets_srgb_encoding_and_dither() {
        use crate::engine::value::render::{
            AlphaMode, PresentationColorProfile, PresentationDepth, PresentationPixelFormat,
            ResolvedPresentation,
        };
        let presentation = ResolvedPresentation {
            requested: PresentationDepth::Sdr10,
            resolved: PresentationDepth::Sdr10,
            pixel_format: PresentationPixelFormat::EncoderNative("yuv420p10le".into()),
            color_profile: PresentationColorProfile::Rec709Limited,
            alpha_mode: AlphaMode::Opaque,
            dither: true,
            fallback_reason: None,
        };

        assert_eq!(presentation_encoding(&presentation), (1023.0, true, true));
    }

    #[test]
    fn eight_bit_presentation_quantizes_to_255_and_can_dither() {
        use crate::engine::value::render::{
            AlphaMode, PresentationColorProfile, PresentationDepth, PresentationPixelFormat,
            ResolvedPresentation,
        };
        let presentation = ResolvedPresentation {
            requested: PresentationDepth::Sdr8,
            resolved: PresentationDepth::Sdr8,
            pixel_format: PresentationPixelFormat::Bgra8,
            color_profile: PresentationColorProfile::SrgbFull,
            alpha_mode: AlphaMode::Premultiplied,
            dither: true,
            fallback_reason: None,
        };
        assert_eq!(presentation_encoding(&presentation), (255.0, false, true));
    }

    #[test]
    fn rgb10_presentation_encodes_and_dithers_in_the_blit() {
        use crate::engine::value::render::{
            AlphaMode, PresentationColorProfile, PresentationDepth, PresentationPixelFormat,
            ResolvedPresentation,
        };
        let presentation = ResolvedPresentation {
            requested: PresentationDepth::Sdr10,
            resolved: PresentationDepth::Sdr10,
            pixel_format: PresentationPixelFormat::Rgb10A2,
            color_profile: PresentationColorProfile::SrgbFull,
            alpha_mode: AlphaMode::Opaque,
            dither: true,
            fallback_reason: None,
        };
        assert_eq!(presentation_encoding(&presentation), (1023.0, true, true));
    }

    #[test]
    fn p216_defers_transfer_and_dither_to_its_conversion_pass() {
        use crate::engine::value::render::{
            AlphaMode, PresentationColorProfile, PresentationDepth, PresentationPixelFormat,
            ResolvedPresentation,
        };
        let presentation = ResolvedPresentation {
            requested: PresentationDepth::Sdr10,
            resolved: PresentationDepth::Sdr10,
            pixel_format: PresentationPixelFormat::P216,
            color_profile: PresentationColorProfile::Rec709Limited,
            alpha_mode: AlphaMode::Opaque,
            dither: true,
            fallback_reason: None,
        };

        assert_eq!(presentation_encoding(&presentation), (1023.0, false, false));
    }

    #[test]
    fn rgba16_recording_encodes_rgb_but_never_dithers_alpha() {
        use crate::engine::value::render::{
            AlphaMode, PresentationColorProfile, PresentationDepth, PresentationPixelFormat,
            ResolvedPresentation,
        };
        let presentation = ResolvedPresentation {
            requested: PresentationDepth::Sdr10,
            resolved: PresentationDepth::Sdr10,
            pixel_format: PresentationPixelFormat::Rgba16,
            color_profile: PresentationColorProfile::Rec709Limited,
            alpha_mode: AlphaMode::Straight,
            dither: true,
            fallback_reason: None,
        };

        assert_eq!(presentation_encoding(&presentation), (1023.0, true, true));
    }

    #[test]
    fn rgba16_recording_target_preserves_known_rgb_codes_and_alpha_ramp() {
        use crate::engine::value::render::{
            AlphaMode, PresentationColorProfile, PresentationDepth, PresentationPixelFormat,
            ResolvedPresentation,
        };

        const WIDTH: u32 = 4;
        const ROW_BYTES: u32 = 256;
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        let required_features = wgpu::Features::TEXTURE_FORMAT_16BIT_NORM
            | wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES;
        if !ctx.device.features().contains(required_features) {
            return;
        }
        let pipeline = BlitPipeline::new(&ctx.device, wgpu::TextureFormat::Rgba16Unorm).unwrap();
        let source = ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("RGBA16 Code Source"),
            size: wgpu::Extent3d {
                width: WIDTH,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let mut source_words = Vec::with_capacity(WIDTH as usize * 4);
        for x in 0..WIDTH {
            source_words.extend_from_slice(&[
                half::f16::ZERO.to_bits(),
                half::f16::from_f32(0.214_041_14).to_bits(),
                half::f16::ONE.to_bits(),
                half::f16::from_f32(x as f32 / (WIDTH - 1) as f32).to_bits(),
            ]);
        }
        ctx.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &source,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            bytemuck::cast_slice(&source_words),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(WIDTH * 8),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: WIDTH,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        let target = ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("RGBA16 Code Target"),
            size: wgpu::Extent3d {
                width: WIDTH,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let source_view = source.create_view(&wgpu::TextureViewDescriptor::default());
        let target_view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = pipeline.create_bind_group(&ctx.device, &source_view);
        pipeline.set_presentation(
            &ctx.queue,
            0,
            &ResolvedPresentation {
                requested: PresentationDepth::Sdr10,
                resolved: PresentationDepth::Sdr10,
                pixel_format: PresentationPixelFormat::Rgba16,
                color_profile: PresentationColorProfile::Rec709Limited,
                alpha_mode: AlphaMode::Straight,
                dither: false,
                fallback_reason: None,
            },
        );
        let readback = ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("RGBA16 Code Readback"),
            size: u64::from(ROW_BYTES),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("RGBA16 Code Encoder"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("RGBA16 Code Pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pipeline.render(&mut pass, &bind_group);
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(ROW_BYTES),
                    rows_per_image: Some(1),
                },
            },
            wgpu::Extent3d {
                width: WIDTH,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        ctx.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = tx.send(result);
            });
        let _ = ctx.device.poll(wgpu::PollType::wait_indefinitely());
        rx.recv().unwrap().unwrap();
        let mapped = readback.slice(..).get_mapped_range().unwrap();
        let words = bytemuck::cast_slice::<u8, u16>(&mapped[..(WIDTH * 8) as usize]);

        for (x, pixel) in words.as_chunks::<4>().0.iter().enumerate() {
            assert_eq!(pixel[0], 0);
            assert!(pixel[1].abs_diff(32_768) < 64, "green code {}", pixel[1]);
            assert_eq!(pixel[2], u16::MAX);
            let expected_alpha =
                ((x as f32 / (WIDTH - 1) as f32) * f32::from(u16::MAX)).round() as u16;
            assert!(pixel[3].abs_diff(expected_alpha) < 64);
        }
    }

    #[test]
    fn rgb10_presentation_preserves_more_than_eight_bits_of_a_gradient() {
        use crate::engine::value::render::{
            AlphaMode, PresentationColorProfile, PresentationDepth, PresentationPixelFormat,
            ResolvedPresentation,
        };

        const WIDTH: u32 = 1024;
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        let Ok(pipeline) = BlitPipeline::new(&ctx.device, wgpu::TextureFormat::Rgb10a2Unorm) else {
            return;
        };
        let source = ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("RGB10 Gradient Source"),
            size: wgpu::Extent3d {
                width: WIDTH,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let mut source_words = Vec::with_capacity(WIDTH as usize * 4);
        for x in 0..WIDTH {
            let value = half::f16::from_f32(x as f32 / (WIDTH - 1) as f32).to_bits();
            source_words.extend_from_slice(&[value, value, value, half::f16::ONE.to_bits()]);
        }
        ctx.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &source,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            bytemuck::cast_slice(&source_words),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(WIDTH * 8),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: WIDTH,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        let target = ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("RGB10 Gradient Target"),
            size: wgpu::Extent3d {
                width: WIDTH,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgb10a2Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let target_view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let source_view = source.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = pipeline.create_bind_group(&ctx.device, &source_view);
        pipeline.set_presentation(
            &ctx.queue,
            0,
            &ResolvedPresentation {
                requested: PresentationDepth::Sdr10,
                resolved: PresentationDepth::Sdr10,
                pixel_format: PresentationPixelFormat::Rgb10A2,
                color_profile: PresentationColorProfile::SrgbFull,
                alpha_mode: AlphaMode::Opaque,
                dither: false,
                fallback_reason: None,
            },
        );
        let readback = ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("RGB10 Gradient Readback"),
            size: u64::from(WIDTH * 4),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("RGB10 Gradient Encoder"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("RGB10 Gradient Pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pipeline.render(&mut pass, &bind_group);
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(WIDTH * 4),
                    rows_per_image: Some(1),
                },
            },
            wgpu::Extent3d {
                width: WIDTH,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        ctx.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = tx.send(result);
            });
        let _ = ctx.device.poll(wgpu::PollType::wait_indefinitely());
        rx.recv().unwrap().unwrap();
        let mapped = readback.slice(..).get_mapped_range().unwrap();
        let unique_red_codes = bytemuck::cast_slice::<u8, u32>(&mapped)
            .iter()
            .map(|packed| packed & 0x3ff)
            .collect::<std::collections::HashSet<_>>();

        assert!(
            unique_red_codes.len() > 256,
            "RGB10 output retained only {} distinct red codes",
            unique_red_codes.len()
        );
    }

    fn blit_rgb10_constant(
        ctx: &GpuContext,
        pipeline: &BlitPipeline,
        width: u32,
        linear: f32,
        dither: bool,
    ) -> Vec<u32> {
        blit_constant_to(
            ctx,
            pipeline,
            width,
            linear,
            dither,
            wgpu::TextureFormat::Rgb10a2Unorm,
            false,
        )
    }

    /// Blit a constant grey, `linear` light, into a row `width` wide of
    /// `format` — RGB10A2 at ten bits, else an 8-bit sRGB target as a screen
    /// has — as a screen's final pass does, in video levels when
    /// `video_levels`; the row's pixels as read back, packed.
    fn blit_constant_to(
        ctx: &GpuContext,
        pipeline: &BlitPipeline,
        width: u32,
        linear: f32,
        dither: bool,
        format: wgpu::TextureFormat,
        video_levels: bool,
    ) -> Vec<u32> {
        use crate::engine::value::render::{
            AlphaMode, PresentationColorProfile, PresentationDepth, PresentationPixelFormat,
            ResolvedPresentation,
        };
        let ten_bit = format == wgpu::TextureFormat::Rgb10a2Unorm;
        let row_bytes = width
            .saturating_mul(4)
            .div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            .saturating_mul(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let source = ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("RGB10 Dither Source"),
            size: wgpu::Extent3d {
                width,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let mut source_words = Vec::with_capacity(width as usize * 4);
        let value = half::f16::from_f32(linear).to_bits();
        for _ in 0..width {
            source_words.extend_from_slice(&[value, value, value, half::f16::ONE.to_bits()]);
        }
        ctx.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &source,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            bytemuck::cast_slice(&source_words),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 8),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        let target = ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("RGB10 Dither Target"),
            size: wgpu::Extent3d {
                width,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let source_view = source.create_view(&wgpu::TextureViewDescriptor::default());
        let target_view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = pipeline.create_bind_group(&ctx.device, &source_view);
        let (depth, pixel_format) = if ten_bit {
            (PresentationDepth::Sdr10, PresentationPixelFormat::Rgb10A2)
        } else {
            (PresentationDepth::Sdr8, PresentationPixelFormat::Rgba8)
        };
        pipeline.set_screen_presentation(
            &ctx.queue,
            0,
            &ResolvedPresentation {
                requested: depth,
                resolved: depth,
                pixel_format,
                color_profile: PresentationColorProfile::SrgbFull,
                alpha_mode: AlphaMode::Opaque,
                dither,
                fallback_reason: None,
            },
            video_levels,
        );
        let readback = ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("RGB10 Dither Readback"),
            size: u64::from(row_bytes),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("RGB10 Dither Encoder"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("RGB10 Dither Pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pipeline.render(&mut pass, &bind_group);
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row_bytes),
                    rows_per_image: Some(1),
                },
            },
            wgpu::Extent3d {
                width,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        ctx.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = tx.send(result);
            });
        let _ = ctx.device.poll(wgpu::PollType::wait_indefinitely());
        rx.recv().unwrap().unwrap();
        let mapped = readback.slice(..).get_mapped_range().unwrap();
        bytemuck::cast_slice::<u8, u32>(&mapped[..(width * 4) as usize]).to_vec()
    }

    /// A screen in video levels gets black at code 16 and white at 235 —
    /// 64 and 940 at ten bits — and grey in proportion; at full levels, 0 and
    /// 255 (1023), as before.
    #[test]
    fn video_levels_put_black_at_16_and_white_at_235() {
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        let eight = BlitPipeline::new(&ctx.device, wgpu::TextureFormat::Rgba8UnormSrgb);
        let ten = BlitPipeline::new(&ctx.device, wgpu::TextureFormat::Rgb10a2Unorm);
        let (Ok(eight), Ok(ten)) = (eight, ten) else {
            return;
        };
        let red8 = |linear: f32, video: bool| {
            blit_constant_to(&ctx, &eight, 4, linear, false, wgpu::TextureFormat::Rgba8UnormSrgb, video)
                [0]
                & 0xff
        };
        let red10 = |linear: f32, video: bool| {
            blit_constant_to(&ctx, &ten, 4, linear, false, wgpu::TextureFormat::Rgb10a2Unorm, video)[0]
                & 0x3ff
        };
        assert_eq!((red8(0.0, false), red8(1.0, false)), (0, 255), "full levels");
        assert_eq!((red8(0.0, true), red8(1.0, true)), (16, 235), "video levels");
        // sRGB mid grey, code 128 at full levels: 16 + 128 · 219/255 ≈ 126.
        let grey = red8(0.215_861, true);
        assert!((125..=127).contains(&grey), "grey at {grey}");
        assert_eq!((red10(0.0, false), red10(1.0, false)), (0, 1023), "full, ten bits");
        assert_eq!((red10(0.0, true), red10(1.0, true)), (64, 940), "video, ten bits");
    }

    #[test]
    fn rgb10_dither_is_stable_and_changes_codes_versus_off() {
        const WIDTH: u32 = 32;
        let Ok(ctx) = GpuContext::new_headless() else {
            return;
        };
        let Ok(pipeline) = BlitPipeline::new(&ctx.device, wgpu::TextureFormat::Rgb10a2Unorm) else {
            return;
        };
        let undithered = blit_rgb10_constant(&ctx, &pipeline, WIDTH, 0.42, false);
        let first = blit_rgb10_constant(&ctx, &pipeline, WIDTH, 0.42, true);
        let second = blit_rgb10_constant(&ctx, &pipeline, WIDTH, 0.42, true);
        assert_eq!(first, second, "destination-aware dither must be stable");
        assert_ne!(
            undithered, first,
            "dither must change at least one destination code"
        );
        let undithered_red = undithered[0] & 0x3ff;
        for packed in &first {
            let red = packed & 0x3ff;
            assert!(
                red.abs_diff(undithered_red) <= 1,
                "dither amplitude exceeded one 10-bit LSB: {red} vs {undithered_red}"
            );
        }
    }

    #[test]
    fn ear_clip_triangulate_degenerate_is_empty() {
        assert!(ear_clip_triangulate(&[]).is_empty());
        assert!(ear_clip_triangulate(&[[0.0, 0.0]]).is_empty());
        assert!(ear_clip_triangulate(&[[0.0, 0.0], [1.0, 0.0]]).is_empty());
    }

    #[test]
    fn ear_clip_triangulate_convex_quad_is_two_triangles() {
        let indices = ear_clip_triangulate(&QUAD);
        assert_eq!(indices.len(), 6, "a quad is two triangles");
        assert_valid_indices(&indices, QUAD.len());
    }

    #[test]
    fn ear_clip_triangulate_concave_polygon_is_fully_triangulated() {
        // Concave L-shape (one reflex vertex): ear-clipping must still emit
        // n-2 triangles with valid indices, not degenerate on the concavity.
        let l_shape = [
            [0.0, 0.0],
            [2.0, 0.0],
            [2.0, 1.0],
            [1.0, 1.0],
            [1.0, 2.0],
            [0.0, 2.0],
        ];
        let indices = ear_clip_triangulate(&l_shape);
        assert_eq!(indices.len(), (l_shape.len() - 2) * 3);
        assert_valid_indices(&indices, l_shape.len());
    }

    #[test]
    fn ear_clip_cross_sign_tracks_turn_direction() {
        let o = [0.0, 0.0];
        let a = [1.0, 0.0];
        assert!(ear_clip_cross(o, a, [1.0, 1.0]) > 0.0);
        assert!(ear_clip_cross(o, a, [1.0, -1.0]) < 0.0);
        assert_eq!(ear_clip_cross(o, a, [2.0, 0.0]), 0.0);
    }

    #[test]
    fn ear_clip_point_in_tri_detects_inside_outside_edge() {
        let a = [0.0, 0.0];
        let b = [4.0, 0.0];
        let c = [0.0, 4.0];
        assert!(ear_clip_point_in_tri([1.0, 1.0], a, b, c), "interior");
        assert!(!ear_clip_point_in_tri([3.0, 3.0], a, b, c), "exterior");
        assert!(ear_clip_point_in_tri([2.0, 0.0], a, b, c), "on edge");
    }

    #[test]
    fn ear_clip_is_ear_accepts_convex_and_rejects_enclosing_corner() {
        // QUAD winds CCW under the signed-area convention (y-down) -> ccw = true.
        let idx = [0usize, 1, 2, 3];
        assert!(ear_clip_is_ear(&QUAD, &idx, 0, 1, 2, true));

        // Concave quad: the corner's triangle swallows the reflex vertex 2, so
        // it is not a valid ear.
        let concave = [[0.0, 0.0], [2.0, 1.0], [1.0, 1.0], [0.0, 2.0]];
        let cidx = [0usize, 1, 2, 3];
        assert!(!ear_clip_is_ear(&concave, &cidx, 3, 0, 1, true));
    }

    /// UVs must be the vertex position normalized within the bounding box, so a
    /// quad offset into the lower-right BB quadrant maps into [0..1] UV space.
    #[test]
    fn triangulate_verts_maps_uv_within_bounding_box() {
        let verts = PolygonBlitPipeline::triangulate_verts(&QUAD, 0.0, 0.0, 2.0, 2.0);
        assert_eq!(verts.len(), 6);
        for v in &verts {
            assert!(
                (0.0..=1.0).contains(&v.uv[0]) && (0.0..=1.0).contains(&v.uv[1]),
                "uv must fall within the bounding box, got {:?}",
                v.uv
            );
        }
        // The far corner [1,1] under a 2x2 BB rooted at origin maps to [0.5,0.5].
        assert!(verts.iter().any(|v| v.position == [1.0, 1.0]
            && (v.uv[0] - 0.5).abs() < 1e-6
            && (v.uv[1] - 0.5).abs() < 1e-6));
    }

    #[test]
    fn triangulate_verts_quad_yields_two_triangles() {
        let verts = PolygonBlitPipeline::triangulate_verts(&QUAD, 0.0, 0.0, 1.0, 1.0);
        // A quad triangulates to 2 triangles = 6 vertices.
        assert_eq!(verts.len(), 6);
    }

    #[test]
    fn triangulate_verts_degenerate_is_empty() {
        let verts =
            PolygonBlitPipeline::triangulate_verts(&[[0.0, 0.0], [1.0, 0.0]], 0.0, 0.0, 1.0, 1.0);
        assert!(verts.is_empty());
    }

    #[test]
    fn triangulate_multi_covers_all_contours() {
        // A combined surface: primary quad + two extra quads. All three contours
        // must be triangulated (2 triangles = 6 verts each = 18 total), so a
        // combined surface renders every disjoint piece, not just the primary.
        let primary = QUAD;
        let extras = vec![QUAD.to_vec(), QUAD.to_vec()];
        let verts = PolygonBlitPipeline::triangulate_multi(&primary, &extras, 0.0, 0.0, 1.0, 1.0);
        assert_eq!(verts.len(), 18);
        // With only the primary and no extras, it matches triangulate_verts.
        let just_primary =
            PolygonBlitPipeline::triangulate_multi(&primary, &[], 0.0, 0.0, 1.0, 1.0);
        assert_eq!(just_primary.len(), 6);
    }

    #[test]
    fn mesh_verts_invalid_is_empty() {
        let mesh = super::super::warp::WarpMesh {
            cols: 1,
            rows: 1,
            points: vec![],
        };
        assert!(PolygonBlitPipeline::mesh_verts(&mesh).is_empty());
    }

    /// Mesh positions must be emitted in output space [0..1] (NOT pre-converted
    /// to NDC): the shader does the single [0..1]→NDC conversion, so an identity
    /// mesh must produce positions within [0..1], matching the corner-pin path.
    /// Regression guard against the double-NDC bug that clipped surfaces.
    #[test]
    fn mesh_verts_positions_stay_in_output_space() {
        let mesh = super::super::warp::WarpMesh::identity(2, 2);
        let verts = PolygonBlitPipeline::mesh_verts(&mesh);
        assert_eq!(verts.len(), 6);
        for v in &verts {
            assert!(
                (0.0..=1.0).contains(&v.position[0]) && (0.0..=1.0).contains(&v.position[1]),
                "identity mesh vertex must be in [0..1] output space, got {:?}",
                v.position
            );
        }
        // The grid must span the full unit square (TL=[0,0], BR=[1,1]).
        assert!(verts.iter().any(|v| v.position == [0.0, 0.0]));
        assert!(verts.iter().any(|v| v.position == [1.0, 1.0]));
    }

    /// prepare must reuse persistent pools and grow them when the surface count
    /// exceeds the initial ring capacity, without allocating per surface. The
    /// returned offsets must be contiguous and non-overlapping.
    #[test]
    fn prepare_grows_pools_and_packs_vertices() {
        let Some(ctx) = GpuContext::new_headless().ok() else {
            eprintln!("no GPU adapter — skipping");
            return;
        };
        let content = ctx.create_render_texture(64, 64);
        let view = content.create_view(&wgpu::TextureViewDescriptor::default());
        let pipeline = PolygonBlitPipeline::new(&ctx.device, ctx.texture_format).expect("pipeline");
        let zones = SurfaceOverlapZones::default();

        let make_draws = |n: usize| -> Vec<PolygonDrawDesc<'_>> {
            (0..n)
                .map(|_| PolygonDrawDesc {
                    content_view: &view,
                    coded: false,
                    uv_scale: [1.0, 1.0],
                    uv_offset: [0.0, 0.0],
                    homography: None,
                    overlap_zones: &zones,
                    vertices: PolygonBlitPipeline::triangulate_verts(&QUAD, 0.0, 0.0, 1.0, 1.0),
                    mask_uuid: "",
                    mask_uv_contours: Vec::new(),
                })
                .collect()
        };

        // Small batch fits the initial ring.
        let (prepared, _pool) = pipeline.prepare(&ctx.device, &ctx.queue, &make_draws(2));
        assert_eq!(prepared.len(), 2);
        let stride = std::mem::size_of::<PolygonVertex>() as u64 * 6;
        assert_eq!(prepared[0].vertex_offset, 0);
        assert_eq!(prepared[1].vertex_offset, stride);
        assert_eq!(prepared[0].num_triangles, 2);

        // Large batch (> MAX_DRAW_SLOTS) must grow both pools and stay packed.
        let big = MAX_DRAW_SLOTS as usize * 4;
        let (prepared, _pool) = pipeline.prepare(&ctx.device, &ctx.queue, &make_draws(big));
        assert_eq!(prepared.len(), big);
        for (i, p) in prepared.iter().enumerate() {
            assert_eq!(p.vertex_offset, i as u64 * stride);
            assert_eq!(p.num_triangles, 2);
        }
        assert!(pipeline.ring_slots.iter().any(|s| s.get() >= big));
    }

    /// Each prepare must advance to the next pool set and wrap after
    /// `POLYGON_FRAMES_IN_FLIGHT` frames, so consecutive frames never reuse the
    /// buffer the GPU may still be reading (the cross-frame WAR hazard).
    #[test]
    fn prepare_rotates_frame_pools() {
        let Some(ctx) = GpuContext::new_headless().ok() else {
            eprintln!("no GPU adapter — skipping");
            return;
        };
        let content = ctx.create_render_texture(64, 64);
        let view = content.create_view(&wgpu::TextureViewDescriptor::default());
        let pipeline = PolygonBlitPipeline::new(&ctx.device, ctx.texture_format).expect("pipeline");
        let zones = SurfaceOverlapZones::default();
        let draw = || PolygonDrawDesc {
            content_view: &view,
            coded: false,
            uv_scale: [1.0, 1.0],
            uv_offset: [0.0, 0.0],
            homography: None,
            overlap_zones: &zones,
            vertices: PolygonBlitPipeline::triangulate_verts(&QUAD, 0.0, 0.0, 1.0, 1.0),
            mask_uuid: "",
            mask_uv_contours: Vec::new(),
        };

        assert_eq!(pipeline.frame_cursor.get(), 0);
        for expected in 1..=POLYGON_FRAMES_IN_FLIGHT {
            let _ = pipeline.prepare(&ctx.device, &ctx.queue, &[draw()]);
            assert_eq!(
                pipeline.frame_cursor.get(),
                expected % POLYGON_FRAMES_IN_FLIGHT
            );
        }
        // Cursor wrapped back to the first pool set after a full rotation.
        assert_eq!(pipeline.frame_cursor.get(), 0);
    }
}
