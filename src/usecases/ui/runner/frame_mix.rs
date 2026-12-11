//! Even movement in the Main and Preview monitors on a screen that does
//! not fit the show's rate.
//!
//! A 50 fps show in a window on a 60 Hz screen: the screen refreshes six
//! times while the show makes five frames, so one frame in five stays up
//! twice as long — 17 ms, 17, 17, 17, 33 — and a camera move stutters in
//! Nida's own window, whatever Nida does with whole frames. It is the
//! screen's doing, the same in any program (a 50p recording played on that
//! screen stutters alike; the show machine, 2026-12-11), and what goes out
//! is not touched by it. A screen at the show's rate cures it; so does a
//! rate that fits better; but a screen may offer neither.
//!
//! What works on any screen: the window draws a picture for EVERY refresh
//! of its screen, and each is the show as it was at that refresh's moment —
//! a mix of the two show frames either side of it, by how near each is.
//! Movement is then even, at the price of a slight double image where
//! things move fast: the monitors are for the operator's eye, and what goes
//! out, the recording and the stream stay whole frames.
//!
//! [`Playhead`] is where the window is in the show's frames. It moves on by
//! the same part of a show frame at every refresh (five sixths, for 50 on
//! 60) — counted in refreshes, not read off a clock, so the mix does not
//! tremble with the moment the window happened to draw — and is drawn,
//! gently, towards a frame and a half behind the newest: far enough back
//! that the two frames either side of it are both there, whichever way the
//! show's frames and the screen's refreshes fall, and near enough that the
//! monitors are not noticeably late.

/// How far behind the show's newest frame the window aims to be, in show
/// frames: the frame after the one it stands in is then the newest or the
/// one before, and the one it stands in at most two back — the frames the
/// engine keeps clear (see `monitor_frames::available`).
const BEHIND: f64 = 1.0;

/// How much of its distance from where it aims to be the playhead makes up
/// at each refresh. Small: the newest frame's number jumps by one as each
/// show frame comes, and the playhead must not jump with it — a hundredth
/// of that jump is half a hundredth of a frame either way, a tenth of a
/// millisecond of movement. And enough: the show's clock and the screen's
/// are a few parts in ten thousand apart, which it makes up a fiftieth of
/// a frame behind.
const PULL: f64 = 0.01;

/// Further than this from where it aims to be, in show frames, the playhead
/// is put there at once: the show stood, the window stood, or it begins.
const FAR: f64 = 1.5;

/// Two show frames and how much of the newer to show.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Mix {
    pub older: u64,
    pub newer: u64,
    /// 0 for the older alone, towards 1 for the newer.
    pub newer_share: f32,
}

/// Where the window is in the show's frames.
#[derive(Debug, Default)]
pub(super) struct Playhead {
    at: Option<f64>,
}

impl Playhead {
    /// Begin anew: the frames are numbered afresh, or show something else.
    pub(super) fn forget(&mut self) {
        self.at = None;
    }

    /// Beginning anew, begin at `frame` — the one the window showed last,
    /// whole: on from it, not back to the frame before the newest, which
    /// may be that one again or the one before it.
    pub(super) fn begin_at(&mut self, frame: u64) {
        if self.at.is_none() {
            #[allow(clippy::cast_precision_loss)] // A frame number.
            let at = frame as f64;
            self.at = Some(at);
        }
    }

    /// The window draws again, `refreshes` refreshes of its screen after it
    /// last did (one, if nothing was missed; none, drawn twice within one
    /// refresh), with show frames
    /// `oldest..=newest` to be had and `a_refresh` show frames passing at
    /// each refresh (the show's rate over the screen's): the two frames to
    /// mix, and by how much.
    pub(super) fn advance(
        &mut self,
        oldest: u64,
        newest: u64,
        a_refresh: f64,
        refreshes: u32,
    ) -> Mix {
        if newest <= oldest {
            // One frame to be had: that one.
            self.at = None;
            return Mix {
                older: newest,
                newer: newest,
                newer_share: 0.0,
            };
        }
        #[allow(clippy::cast_precision_loss)] // Frame numbers.
        let (first, last) = (oldest as f64, newest as f64);
        let aim = (last - BEHIND).max(first);
        // Never before the oldest frame to be had, and short of the newest:
        // the frame after the one it stands in must be there.
        let newest_but = last - 1e-6;
        let moved = self.at.map(|at| at + a_refresh * f64::from(refreshes));
        let at = match moved {
            // Come up to the newest frame: the show's frames have stopped
            // coming, and it is waited for there. (Moved on past it and
            // found "far" from where it aims to be, the playhead went back
            // a frame and came forward again for as long as the show stood.)
            Some(at) if at >= newest_but => newest_but,
            // Fallen far behind — the window stood, or the frames are
            // numbered far on: caught up with at once.
            Some(at) if aim - at > FAR => aim,
            Some(at) => (at + PULL * (aim - at)).clamp(first, newest_but),
            None => aim,
        };
        self.at = Some(at);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let older = at.floor() as u64;
        #[allow(clippy::cast_possible_truncation)]
        let newer_share = (at - at.floor()) as f32;
        Mix {
            older,
            newer: older + 1,
            newer_share,
        }
    }
}

/// Two of a monitor's frames mixed into a third picture, on the GPU.
///
/// The frames are small, eight bits a colour and gamma-encoded, as egui
/// draws them (see `preview::PreviewEncoder`); mixed as they are, a bright
/// thing moving over a dark one would leave a trail darker than either. So
/// each is taken back to light, the two are mixed there, and the mix is
/// encoded again.
const MIX_SHADER: &str = r"
@group(0) @binding(0) var older: texture_2d<f32>;
@group(0) @binding(1) var newer: texture_2d<f32>;
@group(0) @binding(2) var mixed: texture_storage_2d<rgba8unorm, write>;
struct Share { newer: f32, pad0: f32, pad1: f32, pad2: f32 }
@group(0) @binding(3) var<uniform> share: Share;

// sRGB to linear and back (IEC 61966-2-1).
fn light(c: vec3<f32>) -> vec3<f32> {
    let lower = c / 12.92;
    let higher = pow((c + 0.055) / 1.055, vec3<f32>(2.4));
    return select(higher, lower, c < vec3<f32>(0.04045));
}
fn gamma(rgb: vec3<f32>) -> vec3<f32> {
    let c = clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    let lower = c * 12.92;
    let higher = 1.055 * pow(c, vec3<f32>(1.0 / 2.4)) - 0.055;
    return select(higher, lower, c < vec3<f32>(0.0031308));
}

@compute @workgroup_size(8, 8)
fn mix_frames(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(mixed);
    if (id.x >= size.x || id.y >= size.y) {
        return;
    }
    let at = vec2<i32>(id.xy);
    let a = textureLoad(older, at, 0);
    let b = textureLoad(newer, at, 0);
    let rgb = gamma(mix(light(a.rgb), light(b.rgb), share.newer));
    textureStore(mixed, at, vec4<f32>(rgb, mix(a.a, b.a, share.newer)));
}
";

/// The pass that mixes two frames (see [`MIX_SHADER`]).
pub(super) struct FrameMixer {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
}

impl FrameMixer {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Monitor Mix"),
            source: wgpu::ShaderSource::Wgsl(MIX_SHADER.into()),
        });
        let frame = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Monitor Mix"),
            entries: &[
                frame(0),
                frame(1),
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::StorageTexture {
                        access: wgpu::StorageTextureAccess::WriteOnly,
                        format: wgpu::TextureFormat::Rgba8Unorm,
                        view_dimension: wgpu::TextureViewDimension::D2,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::COMPUTE,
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
            label: Some("Monitor Mix"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("Monitor Mix"),
            layout: Some(&pipeline_layout),
            module: &module,
            entry_point: Some("mix_frames"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: None,
        });
        Self { pipeline, layout }
    }

    /// Mix `older` and `newer` — `newer_share` of the newer — into `into`,
    /// a picture of their size that can be written so (see
    /// [`Self::new_picture`]). Submitted now.
    pub(super) fn mix(
        &self,
        gpu: &crate::renderer::GpuContext,
        older: &wgpu::TextureView,
        newer: &wgpu::TextureView,
        into: (&wgpu::Texture, &wgpu::TextureView),
        newer_share: f32,
    ) {
        use wgpu::util::DeviceExt as _;
        let share = gpu
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Monitor Mix"),
                contents: bytemuck::cast_slice(&[newer_share.clamp(0.0, 1.0), 0.0, 0.0, 0.0]),
                usage: wgpu::BufferUsages::UNIFORM,
            });
        let bind_group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Monitor Mix"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(older),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(newer),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(into.1),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: share.as_entire_binding(),
                },
            ],
        });
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Monitor Mix"),
            });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("Monitor Mix Pass"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &bind_group, &[]);
            pass.dispatch_workgroups(into.0.width().div_ceil(8), into.0.height().div_ceil(8), 1);
        }
        gpu.submit(std::iter::once(encoder.finish()));
    }

    /// A picture a mix can be written into, `width` by `height` (as the
    /// picker makes a monitor's own: see `monitor_frames::Picker`).
    #[cfg(test)]
    pub(super) fn new_picture(device: &wgpu::Device, width: u32, height: u32) -> wgpu::Texture {
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Monitor Mixed"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            // (Read back by the tests.)
            usage: wgpu::TextureUsages::STORAGE_BINDING
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture of one colour, as a monitor's frames are made.
    fn frame_of(gpu: &crate::renderer::GpuContext, rgba: [u8; 4]) -> wgpu::TextureView {
        let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: 16,
                height: 16,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let pixels: Vec<u8> = rgba.iter().copied().cycle().take(16 * 16 * 4).collect();
        gpu.queue.write_texture(
            texture.as_image_copy(),
            &pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(64),
                rows_per_image: Some(16),
            },
            texture.size(),
        );
        texture.create_view(&wgpu::TextureViewDescriptor::default())
    }

    /// The first pixel of `texture`.
    fn first_pixel(gpu: &crate::renderer::GpuContext, texture: &wgpu::Texture) -> [u8; 4] {
        let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 256 * 16,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(256),
                    rows_per_image: Some(16),
                },
            },
            texture.size(),
        );
        gpu.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        buffer.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
        rx.recv().expect("mapped").expect("mapped");
        let data = buffer.slice(..).get_mapped_range().expect("mapped range");
        [data[0], data[1], data[2], data[3]]
    }

    /// Two frames mixed are mixed in LIGHT: half black and half white is
    /// the grey that is half as bright (188 of 255 as encoded), not the
    /// 128 halfway between their numbers; none of the newer is the older,
    /// and nearly all of it nearly the newer; colours each by itself.
    #[test]
    fn two_frames_are_mixed_in_light() {
        let gpu = crate::renderer::GpuContext::new_headless().expect("a GPU");
        let mixer = FrameMixer::new(&gpu.device);
        let black = frame_of(&gpu, [0, 0, 0, 255]);
        let white = frame_of(&gpu, [255, 255, 255, 255]);
        let red = frame_of(&gpu, [255, 0, 0, 255]);
        let into = FrameMixer::new_picture(&gpu.device, 16, 16);
        let view = into.create_view(&wgpu::TextureViewDescriptor::default());
        let shown = |older, newer, share| {
            mixer.mix(&gpu, older, newer, (&into, &view), share);
            first_pixel(&gpu, &into)
        };
        let half = shown(&black, &white, 0.5);
        assert!(
            half[0].abs_diff(188) <= 1 && half[0] == half[1] && half[1] == half[2],
            "{half:?}"
        );
        assert_eq!(half[3], 255);
        assert_eq!(
            shown(&black, &white, 0.0),
            [0, 0, 0, 255],
            "the older alone"
        );
        let nearly = shown(&black, &white, 0.99);
        assert!(nearly[0] >= 252, "{nearly:?}");
        let quarter = shown(&red, &white, 0.25);
        assert_eq!(quarter[0], 255, "red stays");
        assert!(
            quarter[1].abs_diff(137) <= 1 && quarter[1] == quarter[2],
            "{quarter:?}"
        );
    }

    /// A show at `fps` and a window on a screen at `refresh`, for `seconds`:
    /// at each refresh, the newest show frame there is by then (three kept,
    /// as the engine keeps them) and what the playhead makes of it. The
    /// show's first frame comes `phase` of a frame after the first refresh.
    fn run(fps: f64, refresh: f64, seconds: f64, phase: f64) -> Vec<(u64, Mix, f64)> {
        run_told(fps, refresh, fps / refresh, seconds, phase)
    }

    /// [`run`], the window told that `a_refresh` show frames pass at each
    /// refresh — which the clocks need not keep to exactly.
    fn run_told(
        fps: f64,
        refresh: f64,
        a_refresh: f64,
        seconds: f64,
        phase: f64,
    ) -> Vec<(u64, Mix, f64)> {
        let mut playhead = Playhead::default();
        let mut seen = Vec::new();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let refreshes = (seconds * refresh) as u32;
        for n in 0..refreshes {
            let now = f64::from(n) / refresh;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let newest = 100 + (now * fps + phase) as u64;
            let mix = playhead.advance(newest - 2, newest, a_refresh, 1);
            seen.push((
                newest,
                mix,
                f64::from(mix.older as u32) + f64::from(mix.newer_share),
            ));
        }
        seen
    }

    /// 50 on 60, whatever way the two fall against each other: once
    /// settled, the window moves on five sixths of a show frame at every
    /// refresh — evenly, to within a hundredth of a frame — and the two
    /// frames it mixes are always among the three the engine keeps.
    #[test]
    fn fifty_on_sixty_moves_evenly_and_stays_within_the_frames_kept() {
        for phase in [0.0, 0.13, 0.5, 0.77, 0.99] {
            let seen = run(50.0, 60.0, 10.0, phase);
            for (newest, mix, _) in &seen {
                assert!(
                    mix.older + 2 >= *newest && mix.newer <= *newest,
                    "{mix:?} of {newest}"
                );
                assert!((0.0..1.0).contains(&mix.newer_share));
            }
            let settled = &seen[120..];
            for pair in settled.windows(2) {
                let step = pair[1].2 - pair[0].2;
                assert!(
                    (step - 50.0 / 60.0).abs() < 0.01,
                    "a step of {step} (phase {phase})"
                );
            }
            // And it shows every show frame's turn: both frames change.
            let frames: std::collections::BTreeSet<u64> =
                settled.iter().map(|(_, mix, _)| mix.older).collect();
            assert!(frames.len() >= 400, "{} frames in over 8 s", frames.len());
        }
    }

    /// Other pairs alike: 25 on 60, 60 on 50 (a screen slower than the
    /// show), 50 on 59.94 — and rates that are a hair off what they say
    /// (the show's clock and the screen's are two clocks): the playhead
    /// keeps its place between them, evenly.
    #[test]
    fn other_rates_and_clocks_a_hair_apart_move_evenly_too() {
        for (fps, refresh, told) in [
            (25.0, 60.0, 25.0 / 60.0),
            (60.0, 50.0, 60.0 / 50.0),
            (50.0, 59.94, 50.0 / 59.94),
            // Told 50 on 60; the clocks run a hair off it.
            (50.003, 59.99, 50.0 / 60.0),
            (49.99, 60.02, 50.0 / 60.0),
        ] {
            let seen = run_told(fps, refresh, told, 20.0, 0.3);
            for (newest, mix, _) in &seen {
                assert!(
                    mix.older + 2 >= *newest && mix.newer <= *newest,
                    "{mix:?} of {newest}"
                );
            }
            for pair in seen[200..].windows(2) {
                let step = pair[1].2 - pair[0].2;
                assert!(
                    (step - fps / refresh).abs() < 0.02,
                    "a step of {step} at {fps} on {refresh}"
                );
            }
        }
    }

    /// A refresh the window missed is made up: two refreshes on, twice as
    /// far. A show that stands holds its last frames, and is caught up with
    /// at once when it moves again; frames numbered afresh begin anew.
    #[test]
    fn a_missed_refresh_a_show_that_stands_and_a_new_beginning() {
        let mut playhead = Playhead::default();
        let a_refresh = 50.0 / 60.0;
        let first = playhead.advance(98, 100, a_refresh, 1);
        assert_eq!(
            (first.older, first.newer),
            (99, 100),
            "begins a frame behind the newest"
        );
        let at = |mix: Mix| f64::from(mix.older as u32) + f64::from(mix.newer_share);
        let before = at(playhead.advance(99, 101, a_refresh, 1));
        let after = at(playhead.advance(100, 102, a_refresh, 2));
        assert!(
            (after - before - 2.0 * a_refresh).abs() < 0.1,
            "{before} → {after}"
        );
        // The show stands: the window comes up to its newest frame and
        // waits there — never back a frame and forward again.
        let mut last = after;
        for n in 0..60 {
            let mix = playhead.advance(100, 102, a_refresh, 1);
            assert!(mix.older >= 100 && mix.newer <= 102, "{mix:?}");
            assert!(
                at(mix) >= last - 0.02,
                "went back at {n}: {last} → {}",
                at(mix)
            );
            last = at(mix);
        }
        assert!(last > 101.9, "waiting at the newest frame: {last}");
        // Drawn twice within one refresh: it has not moved on.
        let again = at(playhead.advance(100, 102, a_refresh, 0));
        assert!((again - last).abs() < 0.02, "{last} → {again}");
        // It moves again, far on: caught up with at once.
        let mix = playhead.advance(198, 200, a_refresh, 1);
        assert_eq!((mix.older, mix.newer), (199, 200));
        // One frame alone to be had: that one, unmixed.
        let mix = playhead.advance(7, 7, a_refresh, 1);
        assert_eq!((mix.older, mix.newer, mix.newer_share), (7, 7, 0.0));
        playhead.forget();
        let mix = playhead.advance(0, 2, a_refresh, 1);
        assert_eq!((mix.older, mix.newer), (1, 2));
    }
}
