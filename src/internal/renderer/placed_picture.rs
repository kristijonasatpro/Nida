//! The pass that draws a layer's picture straight into its place — cropped,
//! bordered, rounded, moved and scaled at once (see
//! `shaders/placed_picture.wgsl` and `Deck::fold`). A picture-in-picture a
//! third across draws a ninth of the frame, from the source, rather than all
//! of it three times over: the source copied, the copy cropped, the crop
//! shrunk.

use super::region::{draw_within, Pixels};

/// The crop effect's settings, as the pass takes them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Crop {
    pub left: f32,
    pub right: f32,
    /// Measured up from the bottom, as the crop's settings are.
    pub bottom: f32,
    pub top: f32,
    pub feather: f32,
    /// Its border, when it has one.
    pub border: Option<Border>,
    /// 1: drawn as set. Less, a Merge on its way from the picture uncropped
    /// — its edge, there hard, only so far soft (see `between_framing` in
    /// `mixer::main_transition`).
    pub strength: f32,
}

/// A crop's border: its colour, thickness and roundness (in pixels of a
/// 1080-line picture), or the largest circle inside the crop.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Border {
    pub color: [f32; 4],
    pub width: f32,
    pub radius: f32,
    /// How far the shape is the largest circle inside the crop: 0 the
    /// rounded rectangle, 1 the circle; between, on the way from one to the
    /// other, as a Merge draws it.
    pub circle: f32,
    /// 1: drawn as set. Less, a Merge on its way from the crop without a
    /// border: the shape kept clear of the crop's soft edge, its colours as
    /// the crop alone draws them, so far as the border is not there yet.
    pub strength: f32,
}

/// Where and how a picture is drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placed {
    /// A picture point to the source's UV (the scaling mode).
    pub uv_scale: [f32; 2],
    pub uv_offset: [f32; 2],
    /// The transform: the picture's centre moved by this, and its scale
    /// (none: 0 and 1).
    pub pos: [f32; 2],
    pub scale: [f32; 2],
    /// The transform's flip: the picture mirrored left for right, top for
    /// bottom, about its own centre — the crop with it.
    pub flip: [bool; 2],
    pub crop: Option<Crop>,
    /// The source is premultiplied (another input), drawn out straight.
    pub premultiplied: bool,
    /// The source is a layer's own frame, as the effects before a Transform
    /// left it: its colour is not weighted by how solid it is, and it need
    /// not be solid. Where the pixels a pixel reads are not all solid it is
    /// drawn by ONE sample, as the Transform's own shader draws it: the
    /// average takes colour and solidity apart, and the colour under a
    /// clear pixel — a cut-out's, a feathered crop's — came into it.
    pub frame: bool,
    /// 1: drawn over black, as a deck not keeping its source's transparency
    /// draws it — black where the source is clear or does not reach; 0: as
    /// it comes. Between, a Merge on its way from one to the other.
    pub over_black: f32,
    /// The source is read as it was coded — a capture's sRGB code values,
    /// through a view that does not make them light (see
    /// `ScreenCaptureManager::coded_view`) — filtered so and made light
    /// after: text drawn smaller keeps its weight.
    pub coded: bool,
}

impl Placed {
    /// The part of the frame the picture can show in, in UV: its moved and
    /// scaled frame, cut down to the crop and a little room round it for a
    /// feathered or anti-aliased edge. `pixel` is one of the frame's pixels
    /// in UV.
    pub fn bounds(&self, pixel: [f32; 2]) -> [f32; 4] {
        let (mut lo, mut hi) = ([0.0_f32; 2], [1.0_f32; 2]);
        if let Some(crop) = &self.crop {
            // Picture UV runs down from the top; the crop's bottom and top
            // up from the bottom.
            let room = [
                crop.feather + 2.0 * pixel[0] / self.scale[0].max(1e-4),
                crop.feather + 2.0 * pixel[1] / self.scale[1].max(1e-4),
            ];
            lo = [crop.left - room[0], 1.0 - crop.top - room[1]];
            hi = [crop.right + room[0], 1.0 - crop.bottom + room[1]];
        }
        // Flipped, the kept part shows mirrored.
        for axis in 0..2 {
            if self.flip[axis] {
                (lo[axis], hi[axis]) = (1.0 - hi[axis], 1.0 - lo[axis]);
            }
        }
        let to_frame = |p: f32, axis: usize| {
            ((p.clamp(0.0, 1.0) - 0.5) * self.scale[axis] + 0.5 + self.pos[axis]).clamp(0.0, 1.0)
        };
        [
            to_frame(lo[0], 0),
            to_frame(lo[1], 1),
            to_frame(hi[0], 0),
            to_frame(hi[1], 1),
        ]
    }
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Params {
    uv_scale: [f32; 2],
    uv_offset: [f32; 2],
    pos: [f32; 2],
    scale: [f32; 2],
    frame: [f32; 2],
    premultiplied: u32,
    crop_mode: u32,
    crop: [f32; 4],
    border_color: [f32; 4],
    feather: f32,
    border_width: f32,
    border_radius: f32,
    circle: f32,
    flip: [f32; 2],
    cropped: f32,
    bordered: f32,
    over_black: f32,
    /// Drawn onto a composite (see [`PlacedOnto`]): the layer's opacity, and
    /// 0 for its colour straight, 1 premultiplied.
    opacity: f32,
    onto: u32,
    /// 1: the source read as it was coded (see [`Placed::coded`]). The
    /// last word of the 16 bytes a uniform block is a multiple of.
    coded: f32,
}

pub struct PlacedPicturePipeline {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    params: wgpu::Buffer,
}

impl PlacedPicturePipeline {
    pub fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let layout = bind_layout(device);
        let pipeline = pipeline(device, &layout, format, "fs_main", wgpu::BlendState::REPLACE);
        Self {
            pipeline,
            layout,
            sampler: sampler(device),
            params: params_buffer(device),
        }
    }

    /// The same pass with settings of its own: for another draw in the
    /// same frame, whose settings this one's would overwrite before either
    /// is drawn. Nothing is compiled.
    #[must_use]
    pub fn another(&self, device: &wgpu::Device) -> Self {
        Self {
            pipeline: self.pipeline.clone(),
            layout: self.layout.clone(),
            sampler: self.sampler.clone(),
            params: params_buffer(device),
        }
    }

    /// Clear `output` (`frame` pixels) and draw `placed` from `source` into
    /// it, only within `within` — the parts of the frame that show, which
    /// the pass cuts down to the picture's bounds. Returns the pixels drawn.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        cmd_buffers: &mut Vec<wgpu::CommandBuffer>,
        placed: &Placed,
        source: &wgpu::TextureView,
        output: &wgpu::TextureView,
        frame: (u32, u32),
        within: Option<&[Pixels]>,
    ) -> u64 {
        queue.write_buffer(&self.params, 0, bytemuck::bytes_of(&params_of(placed, frame)));
        let parts = parts_of(placed, frame, within);

        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Placed Picture Bind Group"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(source),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: self.params.as_entire_binding(),
                },
            ],
        });
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("Placed Picture Encoder"),
        });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Placed Picture Pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: output,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        // Outside the picture the layer is clear.
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &bind_group, &[]);
            draw_within(&mut pass, Some(&parts));
        }
        cmd_buffers.push(encoder.finish());
        parts.iter().map(Pixels::count).sum()
    }
}

/// The bind group layout every placed draw takes: a sampler, the source and
/// its params.
fn bind_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("Placed Picture Bind Group Layout"),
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
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
        ],
    })
}

/// The placed picture's pipeline into `format`: the fragment shader's
/// `entry` through `blend`.
fn pipeline(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    format: wgpu::TextureFormat,
    entry: &str,
    blend: wgpu::BlendState,
) -> wgpu::RenderPipeline {
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("Placed Picture Pipeline Layout"),
        bind_group_layouts: &[Some(layout)],
        immediate_size: 0,
    });
    let vertex = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("Placed Picture Vertex Shader"),
        source: wgpu::ShaderSource::Wgsl(include_str!("shaders/fullscreen.wgsl").into()),
    });
    let fragment = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("Placed Picture Fragment Shader"),
        source: wgpu::ShaderSource::Wgsl(
            concat!(
                include_str!("shaders/scaled_sample.wgsl"),
                include_str!("shaders/placed_picture.wgsl")
            )
            .into(),
        ),
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("Placed Picture Pipeline"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &vertex,
            entry_point: Some("vs_main"),
            buffers: &[],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: &fragment,
            entry_point: Some(entry),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(blend),
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    })
}

fn sampler(device: &wgpu::Device) -> wgpu::Sampler {
    device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("Placed Picture Sampler"),
        address_mode_u: wgpu::AddressMode::ClampToEdge,
        address_mode_v: wgpu::AddressMode::ClampToEdge,
        address_mode_w: wgpu::AddressMode::ClampToEdge,
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    })
}

fn params_buffer(device: &wgpu::Device) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("Placed Picture Params"),
        size: std::mem::size_of::<Params>() as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

/// The shader's params for `placed` drawn in a frame of `frame` pixels,
/// drawn into it (opacity 1, straight).
fn params_of(placed: &Placed, frame: (u32, u32)) -> Params {
    let none = Border {
        color: [0.0; 4],
        width: 0.0,
        radius: 0.0,
        circle: 0.0,
        strength: 1.0,
    };
    let (crop_mode, crop, border, feather, cropped) = match &placed.crop {
        None => (0, [0.0, 1.0, 0.0, 1.0], none, 0.0, 1.0),
        Some(c) => (
            if c.border.is_some() { 2 } else { 1 },
            [c.left, c.right, c.bottom, c.top],
            c.border.unwrap_or(none),
            c.feather,
            c.strength,
        ),
    };
    #[allow(clippy::cast_precision_loss)]
    let size = [frame.0.max(1) as f32, frame.1.max(1) as f32];
    Params {
        uv_scale: placed.uv_scale,
        uv_offset: placed.uv_offset,
        pos: placed.pos,
        scale: placed.scale.map(|s| s.max(1e-4)),
        frame: size,
        premultiplied: if placed.premultiplied {
            1
        } else if placed.frame {
            2
        } else {
            0
        },
        crop_mode,
        crop,
        // Linear, as the crop effect's own colour reaches its shader
        // (see `ParamValue::write_bytes`).
        border_color: {
            let [r, g, b, a] = border.color;
            let linear = crate::params::srgb_to_linear;
            [linear(r), linear(g), linear(b), a]
        },
        feather,
        border_width: border.width,
        border_radius: border.radius,
        circle: border.circle,
        flip: placed.flip.map(|on| if on { 1.0 } else { 0.0 }),
        cropped,
        bordered: border.strength,
        over_black: placed.over_black,
        opacity: 1.0,
        onto: 0,
        coded: if placed.coded { 1.0 } else { 0.0 },
    }
}

/// The pixels of a `frame` the picture can reach, within `within` (the
/// parts of the frame that show) when given.
fn parts_of(placed: &Placed, frame: (u32, u32), within: Option<&[Pixels]>) -> Vec<Pixels> {
    #[allow(clippy::cast_precision_loss)]
    let pixel = [1.0 / frame.0.max(1) as f32, 1.0 / frame.1.max(1) as f32];
    let [x0, y0, x1, y1] = placed.bounds(pixel);
    let picture = super::region::Area { x0, y0, x1, y1 }.outer_pixels(frame.0, frame.1, 0);
    match (picture, within) {
        (None, _) => Vec::new(),
        (Some(picture), None) => vec![picture],
        (Some(picture), Some(parts)) => parts
            .iter()
            .map(|part| part.intersect(&picture))
            .filter(|part| !part.is_empty())
            .collect(),
    }
}

/// How a layer drawn straight onto a composite blends there, as the
/// composite's own pipelines blend a layer's picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Onto {
    Normal,
    Add,
    Screen,
}

/// Layers drawn straight onto their channel's composite from their live
/// source — a camera, a screen, another channel's picture — instead of into
/// a frame of their own that the composite then reads: at 4K that frame is
/// ~130 MB written and ~130 MB read again each frame (Max5's wall show:
/// three taps of a background and two cameras placed on it, a third of the
/// GPU). The picture comes out as the frame would have held it, but for that
/// frame's half-float rounding.
pub struct PlacedOnto {
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    /// Normal, Add, Screen — the blend states of the composite's own
    /// pipelines (see `Channel::new`).
    pipelines: [wgpu::RenderPipeline; 3],
    /// A params buffer for each layer drawn in a frame.
    params: Vec<wgpu::Buffer>,
}

/// One layer to draw onto a composite (see [`PlacedOnto::prepare`]).
pub struct OntoDraw {
    pipeline: usize,
    bind_group: wgpu::BindGroup,
    /// The composite's pixels it can reach.
    pub parts: Vec<Pixels>,
}

impl PlacedOnto {
    pub fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let layout = bind_layout(device);
        let pipelines = [
            wgpu::BlendState::ALPHA_BLENDING,
            super::blit::ADD_BLENDING,
            super::blit::SCREEN_BLENDING,
        ]
        .map(|blend| pipeline(device, &layout, format, "fs_onto", blend));
        Self {
            layout,
            sampler: sampler(device),
            pipelines,
            params: Vec::new(),
        }
    }

    /// Room for `count` layers drawn in one frame.
    pub fn ensure_slots(&mut self, device: &wgpu::Device, count: usize) {
        while self.params.len() < count {
            self.params.push(params_buffer(device));
        }
    }

    /// `placed` from `source`, at `opacity`, blended `onto` a composite of
    /// `frame` pixels — only where `within` (the parts of it the layer
    /// shows in) meets the picture. Its params go in `slot`, one a layer
    /// (see [`Self::ensure_slots`]).
    #[allow(clippy::too_many_arguments)]
    pub fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        slot: usize,
        placed: &Placed,
        source: &wgpu::TextureView,
        frame: (u32, u32),
        within: Option<&[Pixels]>,
        opacity: f32,
        onto: Onto,
    ) -> OntoDraw {
        let params = Params {
            opacity,
            onto: u32::from(onto != Onto::Normal),
            ..params_of(placed, frame)
        };
        queue.write_buffer(&self.params[slot], 0, bytemuck::bytes_of(&params));
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Placed Onto Bind Group"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(source),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: self.params[slot].as_entire_binding(),
                },
            ],
        });
        OntoDraw {
            pipeline: match onto {
                Onto::Normal => 0,
                Onto::Add => 1,
                Onto::Screen => 2,
            },
            bind_group,
            parts: parts_of(placed, frame, within),
        }
    }

    /// Draw `draw` in `pass`, onto the composite it was prepared for.
    pub fn draw(&self, pass: &mut wgpu::RenderPass<'_>, draw: &OntoDraw) {
        if draw.parts.is_empty() {
            return;
        }
        pass.set_pipeline(&self.pipelines[draw.pipeline]);
        pass.set_bind_group(0, &draw.bind_group, &[]);
        draw_within(pass, Some(&draw.parts));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placed(pos: [f32; 2], scale: [f32; 2], crop: Option<Crop>) -> Placed {
        Placed {
            uv_scale: [1.0; 2],
            uv_offset: [0.0; 2],
            pos,
            scale,
            flip: [false; 2],
            crop,
            premultiplied: false,
            frame: false,
            over_black: 0.0,
            coded: false,
        }
    }

    /// A layer's own frame tells its shader so — another word than a
    /// picture weighted by how solid it is, which it is not.
    #[test]
    fn a_layers_frame_tells_its_shader_so() {
        let plain = placed([0.0; 2], [1.0; 2], None);
        let frame = Placed { frame: true, ..plain };
        let weighted = Placed {
            premultiplied: true,
            ..frame
        };
        assert_eq!(params_of(&plain, (64, 36)).premultiplied, 0);
        assert_eq!(params_of(&frame, (64, 36)).premultiplied, 2);
        assert_eq!(params_of(&weighted, (64, 36)).premultiplied, 1);
    }

    /// A picture read as it was coded tells its shader so, and one read as
    /// light that it is not.
    #[test]
    fn a_picture_read_as_coded_tells_its_shader_so() {
        let light = placed([0.0; 2], [1.0; 2], None);
        let coded = Placed { coded: true, ..light };
        assert_eq!(params_of(&light, (64, 36)).coded, 0.0);
        assert_eq!(params_of(&coded, (64, 36)).coded, 1.0);
    }

    /// Flipped, the part a crop keeps shows mirrored, and the bounds with it.
    #[test]
    fn a_flipped_crop_is_bounded_on_the_mirrored_side() {
        let crop = Crop {
            left: 0.1,
            right: 0.4,
            bottom: 0.0,
            top: 1.0,
            feather: 0.0,
            border: None,
            strength: 1.0,
        };
        let mut flipped = placed([0.0; 2], [1.0; 2], Some(crop));
        flipped.flip = [true, false];
        let b = flipped.bounds([0.0; 2]);
        let want = [0.6, 0.0, 0.9, 1.0];
        assert!(b.iter().zip(want).all(|(a, w)| (a - w).abs() < 1e-5), "{b:?}");
    }

    #[test]
    fn a_picture_is_bounded_by_its_moved_and_scaled_frame() {
        let b = placed([0.2, -0.1], [0.5, 0.5], None).bounds([0.001; 2]);
        let want = [0.45, 0.15, 0.95, 0.65];
        assert!(b.iter().zip(want).all(|(a, w)| (a - w).abs() < 1e-5), "{b:?}");
    }

    #[test]
    fn a_crop_cuts_the_bounds_down_with_room_for_its_edge() {
        let crop = Crop {
            left: 0.25,
            right: 0.75,
            bottom: 0.0,
            top: 0.5,
            feather: 0.0,
            border: None,
            strength: 1.0,
        };
        let b = placed([0.0; 2], [1.0; 2], Some(crop)).bounds([0.001; 2]);
        // Kept from the bottom up to half way: UV 0.5 to 1, running down.
        assert!((b[0] - 0.248).abs() < 1e-4 && (b[2] - 0.752).abs() < 1e-4, "{b:?}");
        assert!((b[1] - 0.498).abs() < 1e-4 && (b[3] - 1.0).abs() < 1e-4, "{b:?}");
    }
}
