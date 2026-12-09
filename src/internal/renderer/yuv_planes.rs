//! A decoded picture of more than eight bits, kept at its bits: its planes
//! as the decoder gives them — luma, and the two colour planes side by side
//! — turned to linear RGB on the GPU, into a 16-bit float texture.
//!
//! An input's picture is otherwise made RGBA on the CPU at eight bits a
//! channel, which is where a ten-bit camera's two extra bits ended (a
//! stream input: `swscale` to RGBA into an `Rgba8UnormSrgb` texture). A key
//! pulled from such a picture, or a grade, shows the steps. Here the planes
//! are uploaded as they are (16 bits a sample, the picture's bits at the
//! top) and one pass does what the CPU did: the picture's own matrix and
//! range, the colour planes read between their samples where the picture
//! has fewer of them, and the screen's curve taken off — so that what is
//! read from the texture is light, as from every other input's.

use bytemuck::Zeroable as _;
use wgpu::util::DeviceExt;

/// How a picture's Y′CbCr maps to R′G′B′: its matrix's two weights, its
/// range, and how many bits a sample has.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlanesEncoding {
    /// Red's and blue's part of luma (BT.709: 0.2126 and 0.0722).
    pub kr: f64,
    pub kb: f64,
    /// Full range (0 to the top code); else video levels (16–235 of 256).
    pub full_range: bool,
    /// Bits a sample (10, 12, 16), at the top of each 16-bit word.
    pub depth: u32,
}

impl PlanesEncoding {
    /// The rows of R′, G′ and B′ over (Y, Cb, Cr, 1) — each sample as the
    /// texture gives it: its 16-bit word over 65535.
    fn rows(self) -> [[f32; 4]; 3] {
        let depth = self.depth.clamp(8, 16);
        // A sample's code from what the texture gives.
        let code = 65535.0 / f64::from(1_u32 << (16 - depth));
        let top = f64::from((1_u32 << depth) - 1);
        let mid = f64::from(1_u32 << (depth - 1));
        let step = f64::from(1_u32 << (depth - 8));
        let (ys, yo, cs, co) = if self.full_range {
            (code / top, 0.0, code / top, -mid / top)
        } else {
            (
                code / (219.0 * step),
                -16.0 / 219.0,
                code / (224.0 * step),
                -128.0 / 224.0,
            )
        };
        let green = 1.0 - self.kr - self.kb;
        // What Cr adds to red and Cb to blue, and what each takes from green.
        let to_red = 2.0 * (1.0 - self.kr);
        let to_blue = 2.0 * (1.0 - self.kb);
        let blue_from_green = -self.kb * to_blue / green;
        let red_from_green = -self.kr * to_red / green;
        #[allow(clippy::cast_possible_truncation)]
        let row = |cb: f64, cr: f64| {
            [
                ys as f32,
                (cb * cs) as f32,
                (cr * cs) as f32,
                (yo + (cb + cr) * co) as f32,
            ]
        };
        [
            row(0.0, to_red),
            row(blue_from_green, red_from_green),
            row(to_blue, 0.0),
        ]
    }
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Params {
    r: [f32; 4],
    g: [f32; 4],
    b: [f32; 4],
    /// Added to a pixel's place (0–1 across and down) to read its colour.
    chroma_offset: [f32; 2],
    /// …after it is scaled by this: 1, but for a picture of an odd width or
    /// height, whose colour planes (rounded up) reach past it.
    chroma_scale: [f32; 2],
}

const SHADER: &str = r"
struct Params {
    r: vec4<f32>,
    g: vec4<f32>,
    b: vec4<f32>,
    chroma_offset: vec2<f32>,
    chroma_scale: vec2<f32>,
}

@group(0) @binding(0) var planes_sampler: sampler;
@group(0) @binding(1) var luma: texture_2d<f32>;
@group(0) @binding(2) var chroma: texture_2d<f32>;
@group(0) @binding(3) var<uniform> params: Params;

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    // One triangle over the whole target.
    let x = f32(i32(index & 1u) * 4 - 1);
    let y = f32(i32(index >> 1u) * 4 - 1);
    var out: VertexOutput;
    out.position = vec4<f32>(x, y, 0.0, 1.0);
    out.uv = vec2<f32>(x * 0.5 + 0.5, 0.5 - y * 0.5);
    return out;
}

// The screen's curve taken off: code values to light.
fn to_light(c: vec3<f32>) -> vec3<f32> {
    let lower = c / 12.92;
    let upper = pow((c + 0.055) / 1.055, vec3<f32>(2.4));
    return select(upper, lower, c <= vec3<f32>(0.04045));
}

// The picture's R′G′B′ at a pixel: its code values, 0 to 1.
fn coded_at(uv: vec2<f32>) -> vec3<f32> {
    let y = textureSampleLevel(luma, planes_sampler, uv, 0.0).r;
    let at = uv * params.chroma_scale + params.chroma_offset;
    let c = textureSampleLevel(chroma, planes_sampler, at, 0.0).rg;
    let v = vec4<f32>(y, c.r, c.g, 1.0);
    return clamp(
        vec3<f32>(dot(params.r, v), dot(params.g, v), dot(params.b, v)),
        vec3<f32>(0.0),
        vec3<f32>(1.0),
    );
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    return vec4<f32>(to_light(coded_at(in.uv)), 1.0);
}

struct Both {
    @location(0) light: vec4<f32>,
    @location(1) coded: vec4<f32>,
}

// The picture in light, and beside it as its code values (see
// `PlanesPicture::coded`).
@fragment
fn fs_both(in: VertexOutput) -> Both {
    let coded = coded_at(in.uv);
    var out: Both;
    out.light = vec4<f32>(to_light(coded), 1.0);
    out.coded = vec4<f32>(coded, 1.0);
    return out;
}
";

/// What turns planes to pictures: one for all the pictures there are.
pub struct YuvPlanes {
    pipeline: wgpu::RenderPipeline,
    /// The same, with the picture's code values made beside it.
    pipeline_both: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
}

/// One picture's textures: its two planes, and the picture made of them.
pub struct PlanesPicture {
    size: (u32, u32),
    chroma: (u32, u32),
    luma: wgpu::Texture,
    colour: wgpu::Texture,
    params: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    encoding: Option<PlanesEncoding>,
    /// The picture, in light: what the input shows.
    pub texture: wgpu::Texture,
    pub view: wgpu::TextureView,
    /// The same picture as its code values (R′G′B′, the screen's curve
    /// still on them), where it was asked for: what a layer that draws the
    /// picture bigger or smaller than it is filters, and makes light
    /// after (see `CameraManager::coded_view`).
    pub coded: Option<(wgpu::Texture, wgpu::TextureView)>,
}

impl PlanesPicture {
    /// Whether it is for a picture this size, with colour planes that size.
    pub fn fits(&self, size: (u32, u32), chroma: (u32, u32)) -> bool {
        self.size == size && self.chroma == chroma
    }
}

/// The format of the picture made.
pub const PICTURE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

impl YuvPlanes {
    /// Whether this GPU takes 16-bit planes (it was asked to at the start:
    /// see `GpuContext`, "normalized RGBA16").
    pub fn supported(device: &wgpu::Device) -> bool {
        device
            .features()
            .contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM)
    }

    pub fn new(device: &wgpu::Device) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("YUV Planes Shader"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let texture = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("YUV Planes Layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                texture(1),
                texture(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("YUV Planes Pipeline Layout"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let target = Some(wgpu::ColorTargetState {
            format: PICTURE_FORMAT,
            blend: None,
            write_mask: wgpu::ColorWrites::ALL,
        });
        let pipeline_of = |label: &str, entry: &str, targets: &[Option<wgpu::ColorTargetState>]| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    buffers: &[],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some(entry),
                    targets,
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            })
        };
        let pipeline = pipeline_of("YUV Planes Pipeline", "fs_main", std::slice::from_ref(&target));
        let pipeline_both = pipeline_of(
            "YUV Planes Pipeline (with code values)",
            "fs_both",
            &[target.clone(), target],
        );
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("YUV Planes Sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            pipeline,
            pipeline_both,
            layout,
            sampler,
        }
    }

    /// Textures for a picture `size`, its colour planes `chroma` each.
    pub fn picture(
        &self,
        device: &wgpu::Device,
        label: &str,
        size: (u32, u32),
        chroma: (u32, u32),
    ) -> PlanesPicture {
        self.picture_of(device, label, size, chroma, false)
    }

    /// As [`Self::picture`], with the picture's code values made beside it
    /// (see [`PlanesPicture::coded`]).
    pub fn picture_with_coded(
        &self,
        device: &wgpu::Device,
        label: &str,
        size: (u32, u32),
        chroma: (u32, u32),
    ) -> PlanesPicture {
        self.picture_of(device, label, size, chroma, true)
    }

    fn picture_of(
        &self,
        device: &wgpu::Device,
        label: &str,
        size: (u32, u32),
        chroma: (u32, u32),
        with_coded: bool,
    ) -> PlanesPicture {
        let plane = |name: &str, (width, height): (u32, u32), format| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(&format!("{label} ({name})")),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };
        let luma = plane("luma", size, wgpu::TextureFormat::R16Unorm);
        let colour = plane("colour", chroma, wgpu::TextureFormat::Rg16Unorm);
        let made = |label: &str| {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: size.0,
                    height: size.1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: PICTURE_FORMAT,
                usage: wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            (texture, view)
        };
        let (texture, view) = made(label);
        let coded = with_coded.then(|| made(&format!("{label} (code values)")));
        let params = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("YUV Planes Params"),
            contents: bytemuck::bytes_of(&Params::zeroed()),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("YUV Planes Bind Group"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(
                        &luma.create_view(&wgpu::TextureViewDescriptor::default()),
                    ),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(
                        &colour.create_view(&wgpu::TextureViewDescriptor::default()),
                    ),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: params.as_entire_binding(),
                },
            ],
        });
        PlanesPicture {
            size,
            chroma,
            luma,
            colour,
            params,
            bind_group,
            encoding: None,
            texture,
            view,
            coded,
        }
    }

    /// Put a frame's planes in `picture` and make the picture of them: the
    /// commands that do, for the caller to submit. `luma` is the picture's
    /// samples row by row, two bytes each (little-endian, the bits at the
    /// top); `colour` its colour planes' samples, Cb then Cr, four bytes a
    /// pair. `None` when the bytes are not that many.
    pub fn convert(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        picture: &mut PlanesPicture,
        luma: &[u8],
        colour: &[u8],
        encoding: PlanesEncoding,
    ) -> Option<wgpu::CommandBuffer> {
        let (width, height) = picture.size;
        let (chroma_width, chroma_height) = picture.chroma;
        if luma.len() != width as usize * height as usize * 2
            || colour.len() != chroma_width as usize * chroma_height as usize * 4
        {
            return None;
        }
        let write = |texture: &wgpu::Texture, bytes: &[u8], (w, h): (u32, u32), texel: u32| {
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                bytes,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(w * texel),
                    rows_per_image: Some(h),
                },
                wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
            );
        };
        write(&picture.luma, luma, picture.size, 2);
        write(&picture.colour, colour, picture.chroma, 4);
        if picture.encoding != Some(encoding) {
            let [r, g, b] = encoding.rows();
            // Fewer colour samples across: they stand at the left of their
            // pixels (as H.264 and HEVC have them), half a pixel left of
            // where a texture has its samples.
            // A plane of fewer samples covers the picture's pixels two to a
            // sample, the odd one over too: by its own size, not the
            // picture's.
            #[allow(clippy::cast_precision_loss)]
            let (across, scale_x) = if chroma_width < width {
                let covered = (chroma_width * 2) as f32;
                (0.5 / covered, width as f32 / covered)
            } else {
                (0.0, 1.0)
            };
            #[allow(clippy::cast_precision_loss)]
            let scale_y = if chroma_height < height {
                height as f32 / (chroma_height * 2) as f32
            } else {
                1.0
            };
            queue.write_buffer(
                &picture.params,
                0,
                bytemuck::bytes_of(&Params {
                    r,
                    g,
                    b,
                    chroma_offset: [across, 0.0],
                    chroma_scale: [scale_x, scale_y],
                }),
            );
            picture.encoding = Some(encoding);
        }
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("YUV Planes"),
        });
        {
            let onto = |view| {
                Some(wgpu::RenderPassColorAttachment {
                    view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })
            };
            let mut attachments = vec![onto(&picture.view)];
            if let Some((_, coded)) = picture.coded.as_ref() {
                attachments.push(onto(coded));
            }
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("YUV Planes"),
                color_attachments: &attachments,
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(if picture.coded.is_some() {
                &self.pipeline_both
            } else {
                &self.pipeline
            });
            pass.set_bind_group(0, &picture.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        Some(encoder.finish())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The picture read back: light, four floats a pixel.
    pub(crate) fn read(context: &crate::renderer::context::GpuContext, picture: &PlanesPicture) -> Vec<[f32; 4]> {
        let (width, height) = picture.size;
        let row = (width * 8).div_ceil(256) * 256;
        let buffer = context.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("read"),
            size: u64::from(row) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = context
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        encoder.copy_texture_to_buffer(
            picture.texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row),
                    rows_per_image: Some(height),
                },
            },
            picture.texture.size(),
        );
        context.submit([encoder.finish()]);
        let slice = buffer.slice(..);
        slice.map_async(wgpu::MapMode::Read, |_| {});
        let _ = context.device.poll(wgpu::PollType::wait_indefinitely());
        let bytes = slice.get_mapped_range().expect("mapped");
        let mut out = Vec::new();
        for y in 0..height as usize {
            for x in 0..width as usize {
                let at = y * row as usize + x * 8;
                let half = |i: usize| {
                    half::f16::from_le_bytes([bytes[at + i * 2], bytes[at + i * 2 + 1]]).to_f32()
                };
                out.push([half(0), half(1), half(2), half(3)]);
            }
        }
        out
    }

    fn to_light(c: f64) -> f64 {
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }

    const BT709: PlanesEncoding = PlanesEncoding {
        kr: 0.2126,
        kb: 0.0722,
        full_range: false,
        depth: 10,
    };

    /// Ten-bit codes as the planes hold them: at the top of 16 bits.
    fn word(code: u32) -> [u8; 2] {
        #[allow(clippy::cast_possible_truncation)]
        ((code << 6) as u16).to_le_bytes()
    }

    /// A picture of one colour each pixel across, from its ten-bit
    /// (Y, Cb, Cr): converted, and read back.
    fn converted(codes: &[(u32, u32, u32)], encoding: PlanesEncoding) -> Option<Vec<[f32; 4]>> {
        let context = crate::renderer::context::GpuContext::new_headless().ok()?;
        if !YuvPlanes::supported(&context.device) {
            return None;
        }
        let planes = YuvPlanes::new(&context.device);
        #[allow(clippy::cast_possible_truncation)]
        let size = (codes.len() as u32, 2);
        // Colour for every pixel (4:4:4): each pixel its own.
        let mut picture = planes.picture(&context.device, "test", size, size);
        let (mut luma, mut colour) = (Vec::new(), Vec::new());
        for _ in 0..2 {
            for (y, cb, cr) in codes {
                luma.extend_from_slice(&word(*y));
                colour.extend_from_slice(&word(*cb));
                colour.extend_from_slice(&word(*cr));
            }
        }
        let commands = planes
            .convert(&context.device, &context.queue, &mut picture, &luma, &colour, encoding)
            .expect("the bytes fit");
        context.submit([commands]);
        assert_eq!(context.errors.fault_count(), 0, "no GPU error");
        Some(read(&context, &picture))
    }

    /// The colours of a ten-bit BT.709 picture at video levels come out as
    /// the light they stand for: white 1, black 0, the mid grey, and the
    /// bars' red, green and blue — each within a ten-bit step.
    #[test]
    fn ten_bit_colours_come_out_as_their_light() {
        // (Y, Cb, Cr) and the R′G′B′ they code, by BT.709.
        let from_rgb = |r: f64, g: f64, b: f64| {
            let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            let cb = (b - y) / 1.8556;
            let cr = (r - y) / 1.5748;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let code = |v: f64| v.round() as u32;
            (
                code(64.0 + 876.0 * y),
                code(512.0 + 896.0 * cb),
                code(512.0 + 896.0 * cr),
            )
        };
        let colours = [
            (1.0, 1.0, 1.0),
            (0.0, 0.0, 0.0),
            (0.5, 0.5, 0.5),
            (0.75, 0.0, 0.0),
            (0.0, 0.75, 0.0),
            (0.0, 0.0, 0.75),
            (0.9, 0.6, 0.2),
            (0.1, 0.3, 0.8),
        ];
        let codes: Vec<_> = colours.iter().map(|(r, g, b)| from_rgb(*r, *g, *b)).collect();
        let Some(read) = converted(&codes, BT709) else {
            return;
        };
        for (i, (r, g, b)) in colours.iter().enumerate() {
            let got = read[i];
            for (channel, want) in [r, g, b].into_iter().enumerate() {
                // A code's rounding moves R′G′B′ by up to a step and a half
                // of the 876; taken in light at the steepest (the top).
                let want = to_light(*want);
                assert!(
                    (f64::from(got[channel]) - want).abs() < 0.006,
                    "colour {i} channel {channel}: {} for {want}",
                    got[channel]
                );
            }
            assert!((got[3] - 1.0).abs() < 1e-6, "solid");
        }
    }

    /// The point of it: a ten-bit ramp keeps its steps. Every luma code
    /// from black to white gives a picture of its own level — 877 of them,
    /// where eight bits have 220.
    #[test]
    fn a_ten_bit_ramp_keeps_every_step() {
        let codes: Vec<_> = (64..=940).map(|y| (y, 512, 512)).collect();
        let Some(read) = converted(&codes, BT709) else {
            return;
        };
        let mut levels: Vec<u32> = read[..codes.len()].iter().map(|p| p[1].to_bits()).collect();
        // Rising all the way…
        assert!(
            read[..codes.len()].windows(2).all(|w| w[1][1] >= w[0][1]),
            "the ramp rises"
        );
        levels.dedup();
        // …and (a 16-bit float has fewer steps than ten bits only in the
        // deepest black) nearly every code its own level.
        assert!(levels.len() > 800, "{} levels", levels.len());
        assert!(read[0][1].abs() < 1e-4 && (read[codes.len() - 1][1] - 1.0).abs() < 1e-3);
    }

    /// Full range, and BT.601's matrix, are the picture's own: the same
    /// colour coded either way comes out the same light.
    #[test]
    fn the_pictures_own_matrix_and_range_are_used() {
        let (r, g, b) = (0.8_f64, 0.3, 0.1);
        let coded = |kr: f64, kb: f64, full: bool| {
            let y = kr * r + (1.0 - kr - kb) * g + kb * b;
            let cb = (b - y) / (2.0 * (1.0 - kb));
            let cr = (r - y) / (2.0 * (1.0 - kr));
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let code = |v: f64| v.round() as u32;
            if full {
                (code(1023.0 * y), code(512.0 + 1023.0 * cb), code(512.0 + 1023.0 * cr))
            } else {
                (code(64.0 + 876.0 * y), code(512.0 + 896.0 * cb), code(512.0 + 896.0 * cr))
            }
        };
        for (kr, kb, full) in [(0.2126, 0.0722, true), (0.299, 0.114, false), (0.2627, 0.0593, true)] {
            let encoding = PlanesEncoding {
                kr,
                kb,
                full_range: full,
                depth: 10,
            };
            let Some(read) = converted(&[coded(kr, kb, full)], encoding) else {
                return;
            };
            for (channel, want) in [r, g, b].into_iter().enumerate() {
                assert!(
                    (f64::from(read[0][channel]) - to_light(want)).abs() < 0.006,
                    "{encoding:?} channel {channel}: {} for {}",
                    read[0][channel],
                    to_light(want)
                );
            }
        }
    }

    /// Asked for, the picture's code values are made beside it: the same
    /// colours with the screen's curve still on them — what a layer that
    /// scales the picture filters before it makes it light.
    #[test]
    fn the_code_values_are_made_beside_the_picture() {
        let Ok(context) = crate::renderer::context::GpuContext::new_headless() else {
            return;
        };
        if !YuvPlanes::supported(&context.device) {
            return;
        }
        let planes = YuvPlanes::new(&context.device);
        let mut picture = planes.picture_with_coded(&context.device, "test", (4, 2), (4, 2));
        // Mid grey, and 75 % white: (Y, Cb, Cr).
        let (mut luma, mut colour) = (Vec::new(), Vec::new());
        for _ in 0..2 {
            for y in [502, 502, 721, 721] {
                luma.extend_from_slice(&word(y));
                colour.extend_from_slice(&word(512));
                colour.extend_from_slice(&word(512));
            }
        }
        let commands = planes
            .convert(&context.device, &context.queue, &mut picture, &luma, &colour, BT709)
            .expect("the bytes fit");
        context.submit([commands]);
        assert_eq!(context.errors.fault_count(), 0, "no GPU error");
        let light = read(&context, &picture);
        let coded = {
            let (texture, view) = picture.coded.take().expect("asked for");
            let beside = PlanesPicture {
                texture,
                view,
                coded: None,
                ..picture
            };
            read(&context, &beside)
        };
        for (pixel, code) in [(0, 0.5_f64), (2, 0.75)] {
            assert!((f64::from(coded[pixel][0]) - code).abs() < 0.003, "{:?}", coded[pixel]);
            assert!(
                (f64::from(light[pixel][0]) - to_light(code)).abs() < 0.003,
                "{:?}",
                light[pixel]
            );
            assert!((coded[pixel][3] - 1.0).abs() < 1e-6);
        }
    }

    /// A picture of an odd width has colour planes that reach half a
    /// sample past it: read by the planes' own size, each colour sample
    /// still stands at its pixel pair's left — the edge on pixel 4, as in
    /// a picture one wider.
    #[test]
    fn an_odd_width_reads_its_colour_at_the_same_places() {
        let Ok(context) = crate::renderer::context::GpuContext::new_headless() else {
            return;
        };
        if !YuvPlanes::supported(&context.device) {
            return;
        }
        let planes = YuvPlanes::new(&context.device);
        let mut picture = planes.picture(&context.device, "test", (7, 3), (4, 2));
        let mut luma = Vec::new();
        for _ in 0..21 {
            luma.extend_from_slice(&word(502));
        }
        let mut colour = Vec::new();
        for _ in 0..2 {
            for sample in 0..4 {
                colour.extend_from_slice(&word(512));
                colour.extend_from_slice(&word(if sample >= 2 { 712 } else { 512 }));
            }
        }
        let commands = planes
            .convert(&context.device, &context.queue, &mut picture, &luma, &colour, BT709)
            .expect("the bytes fit");
        context.submit([commands]);
        let light = read(&context, &picture);
        for row in 0..3 {
            let red: Vec<f32> = light[row * 7..row * 7 + 7].iter().map(|p| p[0] - p[1]).collect();
            assert!(red[..3].iter().all(|r| r.abs() < 0.01), "row {row}: {red:?}");
            assert!(red[3] > 0.02 && red[3] < red[4] * 0.8, "row {row}: {red:?}");
            assert!((red[4] - red[6]).abs() < 0.01 && red[4] > 0.1, "row {row}: {red:?}");
        }
    }

    /// What it costs (a measurement, run by hand: `-- --ignored cost
    /// --nocapture`): a frame's planes uploaded and its picture made, the
    /// GPU waited for, at 1080 and at 4K.
    #[test]
    #[ignore = "a measurement"]
    fn cost_of_a_picture_from_its_planes() {
        let Ok(context) = crate::renderer::context::GpuContext::new_headless() else {
            return;
        };
        if !YuvPlanes::supported(&context.device) {
            return;
        }
        let planes = YuvPlanes::new(&context.device);
        for (w, h) in [(1920_u32, 1080_u32), (3840, 2160)] {
            let mut picture = planes.picture(&context.device, "cost", (w, h), (w / 2, h / 2));
            let luma = vec![0x80_u8; (w * h * 2) as usize];
            let colour = vec![0x80_u8; (w / 2 * (h / 2) * 4) as usize];
            let mut took = Vec::new();
            for _ in 0..80 {
                let began = std::time::Instant::now();
                let commands = planes
                    .convert(&context.device, &context.queue, &mut picture, &luma, &colour, BT709)
                    .expect("the bytes fit");
                context.submit([commands]);
                let _ = context.device.poll(wgpu::PollType::wait_indefinitely());
                took.push(began.elapsed().as_secs_f64() * 1000.0);
            }
            took.sort_by(f64::total_cmp);
            eprintln!(
                "{w}×{h}: planes up and the picture made, median {:.2} ms, worst of the better nine in ten {:.2} ms",
                took[took.len() / 2],
                took[took.len() * 9 / 10]
            );
        }
    }

    /// Colour planes of half the width are read between their samples, and
    /// each stands at the left of its two pixels: a colour edge on an even
    /// pixel comes out on that pixel, not half a pixel on.
    #[test]
    fn colour_of_half_the_width_stands_at_the_left_of_its_pixels() {
        let Ok(context) = crate::renderer::context::GpuContext::new_headless() else {
            return;
        };
        if !YuvPlanes::supported(&context.device) {
            return;
        }
        let planes = YuvPlanes::new(&context.device);
        let mut picture = planes.picture(&context.device, "test", (8, 2), (4, 1));
        // Grey luma throughout; colour: none in the left half, red-ward in
        // the right (colour samples 2 and 3: pixels 4–7).
        let mut luma = Vec::new();
        for _ in 0..16 {
            luma.extend_from_slice(&word(502));
        }
        let mut colour = Vec::new();
        for sample in 0..4 {
            colour.extend_from_slice(&word(512));
            colour.extend_from_slice(&word(if sample >= 2 { 712 } else { 512 }));
        }
        let commands = planes
            .convert(&context.device, &context.queue, &mut picture, &luma, &colour, BT709)
            .expect("the bytes fit");
        context.submit([commands]);
        let light = read(&context, &picture);
        let red: Vec<f32> = light[..8].iter().map(|p| p[0] - p[1]).collect();
        // Pixel 4 is where sample 2 stands: the full colour there; pixel 3
        // halfway between samples 1 and 2; pixels 0–2 none.
        assert!(red[..3].iter().all(|r| r.abs() < 0.01), "{red:?}");
        assert!(red[3] > 0.02 && red[3] < red[4] * 0.8, "{red:?}");
        assert!((red[4] - red[7]).abs() < 0.01 && red[4] > 0.1, "{red:?}");
    }
}
