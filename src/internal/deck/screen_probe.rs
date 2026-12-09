//! The screen read out of the picture a Green screen key is given
//! (`shaders/green_screen.fs`): its colour, and how much dimmer than that
//! colour it gets — the screen's darker corner, a shadow on it — so the key
//! is set from the screen itself and not from one pixel of it.
//!
//! The picture is the key's INPUT: what comes before it among the layer's
//! effects, not the layer as it ends up (keyed, there is no screen left to
//! read). A few hundred of its pixels are copied out when the key next runs
//! ([`ScreenProbe::copy_from`]), read a frame or two later
//! ([`ScreenProbe::take`]), and the screen found among them
//! ([`screen_of`]).

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

/// Places looked at when the whole picture is: a grid this many across and
/// down.
const GRID: (u32, u32) = (48, 27);
/// Pixels read at each place of the grid: the place and four about it (see
/// [`ABOUT`]). A place is the screen's only if all five are: one on the
/// person's edge — dark hair half over the screen is a dim, pure screen
/// colour, as a shadow on the screen is — has the person beside it.
pub const AT_A_PLACE: usize = 5;
/// How far about a place the four are, in pixels of a 1080-line picture.
const ABOUT: f32 = 8.0;
/// Pixels read at most along a stroke.
const STROKE_MOST: usize = 1024;
/// Rows of the picture copied out at most (each whole): a stroke's pixels
/// are thinned till theirs are no more.
const ROWS_MOST: usize = 160;

/// A reading of the picture a key is given, asked for and on its way.
pub struct ScreenProbe {
    /// Where to read, each 0–1 across and down the picture; none: all over.
    points: Vec<[f32; 2]>,
    state: State,
    asked: std::time::Instant,
}

/// How long a reading asked for waits — for its key to run (a layer nothing
/// shows is not drawn, and its key with it), then for the GPU to hand the
/// pixels over.
const WAITS: std::time::Duration = std::time::Duration::from_secs(4);

enum State {
    /// Asked for: copied out when the key next runs.
    Asked,
    /// Copied out: read once that frame is with the GPU.
    Copied(Copy),
    /// Being read: 0 not yet, 1 there, 2 not to be had.
    Reading(Copy, Arc<AtomicU8>),
    /// Not to be had, and why.
    Failed(&'static str),
}

/// Rows of a picture copied out whole, one after another, and the pixels
/// wanted of them.
///
/// Whole rows, each starting where rows of a picture do in a buffer: single
/// pixels copied side by side, eight bytes apart, came back wrong on Metal
/// — every other one nothing, the first some other pixel's (the test
/// `each_pixel_read_is_the_pictures_own_there`).
struct Copy {
    buffer: wgpu::Buffer,
    /// Bytes from one row's start to the next.
    stride: u64,
    /// The picture's rows copied, in the buffer's order.
    rows: Vec<u32>,
    /// The pixels wanted, in the order they are given back.
    texels: Vec<(u32, u32)>,
}

impl ScreenProbe {
    /// A reading at `points` (0–1 across and down the picture) — a stroke
    /// drawn over the screen — or, with none, of the whole picture.
    pub fn asked(points: Vec<[f32; 2]>) -> Self {
        Self {
            points,
            state: State::Asked,
            asked: std::time::Instant::now(),
        }
    }

    /// Whether the pixels are a stroke's, every one the screen's.
    pub fn of_a_stroke(&self) -> bool {
        !self.points.is_empty()
    }

    /// The pixels to read of a picture `width` by `height`, each once.
    fn texels(&self, width: u32, height: u32) -> Vec<(u32, u32)> {
        let (w, h) = (width.max(1), height.max(1));
        let at = |u: f32, v: f32| {
            let x = (u.clamp(0.0, 1.0) * w as f32) as u32;
            let y = (v.clamp(0.0, 1.0) * h as f32) as u32;
            (x.min(w - 1), y.min(h - 1))
        };
        if self.points.is_empty() {
            // Each place and the four about it, in that order (`screen_of`
            // takes them five by five).
            let (du, dv) = (ABOUT * h as f32 / 1080.0 / w as f32, ABOUT / 1080.0);
            return (0..GRID.1)
                .flat_map(|j| {
                    (0..GRID.0).map(move |i| {
                        (
                            (i as f32 + 0.5) / GRID.0 as f32,
                            (j as f32 + 0.5) / GRID.1 as f32,
                        )
                    })
                })
                .flat_map(|(u, v)| {
                    [(0.0, 0.0), (-du, 0.0), (du, 0.0), (0.0, -dv), (0.0, dv)]
                        .map(|(x, y)| at(u + x, v + y))
                })
                .collect();
        }
        let mut texels: Vec<(u32, u32)> = {
            // A stroke's points, evenly thinned to what is read at most.
            let every = self.points.len().div_ceil(STROKE_MOST).max(1);
            self.points
                .iter()
                .step_by(every)
                .filter(|p| p[0].is_finite() && p[1].is_finite())
                .map(|p| at(p[0], p[1]))
                .collect()
        };
        texels.sort_unstable();
        texels.dedup();
        texels
    }

    /// Copy the pixels out of `input`, the key's input this frame — once;
    /// the copy goes with the frame's other work, after what drew `input`.
    pub(crate) fn copy_from(
        &mut self,
        context: &crate::renderer::GpuContext,
        input: &wgpu::Texture,
        cmd_buffers: &mut Vec<wgpu::CommandBuffer>,
    ) {
        if !matches!(self.state, State::Asked) {
            return;
        }
        if input.format() != wgpu::TextureFormat::Rgba16Float {
            self.state = State::Failed("the picture is not one Nida can read here");
            return;
        }
        let mut texels = self.texels(input.width(), input.height());
        if texels.is_empty() {
            self.state = State::Failed("no place in the picture was given");
            return;
        }
        let rows_of = |texels: &[(u32, u32)]| {
            let mut rows: Vec<u32> = texels.iter().map(|(_, y)| *y).collect();
            rows.sort_unstable();
            rows.dedup();
            rows
        };
        let mut rows = rows_of(&texels);
        // (A stroke down the picture: every other pixel of it, till its
        // rows are few enough.)
        while rows.len() > ROWS_MOST {
            texels = texels.into_iter().step_by(2).collect();
            rows = rows_of(&texels);
        }
        let stride = u64::from(
            (input.width() * 8).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
                * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT,
        );
        let buffer = context.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Screen Probe"),
            size: stride * rows.len() as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = context
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Screen Probe Encoder"),
            });
        for (i, y) in rows.iter().enumerate() {
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: input,
                    mip_level: 0,
                    origin: wgpu::Origin3d { x: 0, y: *y, z: 0 },
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: stride * i as u64,
                        bytes_per_row: Some(stride as u32),
                        rows_per_image: Some(1),
                    },
                },
                wgpu::Extent3d {
                    width: input.width(),
                    height: 1,
                    depth_or_array_layers: 1,
                },
            );
        }
        cmd_buffers.push(encoder.finish());
        self.state = State::Copied(Copy {
            buffer,
            stride,
            rows,
            texels,
        });
    }

    /// The pixels read — red, green, blue as light and how solid — once
    /// they are there, or why there are none; `None` while they are still
    /// on their way. Called once a frame, after the frame's work has gone
    /// to the GPU.
    pub fn take(&mut self) -> Option<Result<Vec<[f32; 4]>, &'static str>> {
        let late = self.asked.elapsed() > WAITS;
        match std::mem::replace(&mut self.state, State::Asked) {
            State::Asked if late => Some(Err("its picture is not being drawn")),
            State::Copied(..) | State::Reading(..) if late => {
                self.state = State::Failed("the picture could not be read");
                Some(Err("the picture could not be read"))
            }
            State::Asked => None,
            State::Failed(why) => {
                self.state = State::Failed(why);
                Some(Err(why))
            }
            State::Copied(copy) => {
                let there = Arc::new(AtomicU8::new(0));
                let flag = Arc::clone(&there);
                copy.buffer
                    .slice(..)
                    .map_async(wgpu::MapMode::Read, move |read| {
                        flag.store(if read.is_ok() { 1 } else { 2 }, Ordering::Release);
                    });
                self.state = State::Reading(copy, there);
                None
            }
            State::Reading(copy, there) => match there.load(Ordering::Acquire) {
                0 => {
                    self.state = State::Reading(copy, there);
                    None
                }
                1 => {
                    let pixels = copy.buffer.slice(..).get_mapped_range().ok().map(|data| {
                        copy.texels
                            .iter()
                            .map(|(x, y)| {
                                let row = copy.rows.binary_search(y).unwrap_or(0) as u64;
                                let at = (row * copy.stride + u64::from(*x) * 8) as usize;
                                let c = |i: usize| {
                                    half::f16::from_le_bytes([data[at + i * 2], data[at + i * 2 + 1]])
                                        .to_f32()
                                };
                                [c(0), c(1), c(2), c(3)]
                            })
                            .collect::<Vec<_>>()
                    });
                    copy.buffer.unmap();
                    self.state = State::Failed("read already");
                    Some(pixels.ok_or("the picture could not be read"))
                }
                _ => {
                    self.state = State::Failed("the picture could not be read");
                    Some(Err("the picture could not be read"))
                }
            },
        }
    }
}

/// How strongly coloured a pixel must be to be looked at for a screen (see
/// `screen_of`): a lit green or blue screen is 0.8 and more; skin and fair
/// hair about 0.55.
const STRONG: f32 = 0.65;

/// A screen found in a picture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScreenFound {
    /// Its colour, as light: the middle one of the screen's pixels.
    pub colour: [f32; 3],
    /// "Dim or shaded screen" (0–1) that takes its dimmest part for screen.
    pub shade: f32,
}

/// A colour over grey, on the plane the key reckons on (`green_screen.fs`).
fn hue_plane(c: [f32; 3]) -> [f32; 2] {
    [c[0] - f32::midpoint(c[1], c[2]), 0.866_025_4 * (c[1] - c[2])]
}

fn middle(mut values: Vec<f32>) -> f32 {
    values.sort_by(f32::total_cmp);
    values[values.len() / 2]
}

/// The screen among `pixels` (red, green, blue as light, and how solid).
///
/// `all_screen`: every pixel is the screen's — a stroke drawn over it.
/// Else they are places of the whole picture, [`AT_A_PLACE`] pixels each,
/// and the screen is looked for: the hue most of the picture's strongly
/// coloured places have. A person's skin and fair hair are coloured too,
/// but less strongly than a lit screen, and a screen fills more of a
/// picture than anything worn in front of it. A place counts only if the
/// pixels about it are the screen's as well.
///
/// # Errors
///
/// Says why when no screen is found: too little of the picture is of one
/// strong colour.
pub fn screen_of(pixels: &[[f32; 4]], all_screen: bool) -> Result<ScreenFound, &'static str> {
    // How far from grey, against how bright: 0 grey, 1 one pure colour.
    let strength = |c: [f32; 3]| {
        let h = hue_plane(c);
        let top = c[0].max(c[1]).max(c[2]);
        if top <= 0.0 {
            0.0
        } else {
            (h[0].hypot(h[1]) / top).min(1.0)
        }
    };
    // A pixel there to be read, as light — or none.
    let read = |p: &[f32; 4]| {
        (p.iter().all(|v| v.is_finite()) && p[3] > 0.5)
            .then(|| [p[0].max(0.0), p[1].max(0.0), p[2].max(0.0)])
    };
    // Its hue, where it is strongly coloured and not near black (whose hue
    // is noise).
    let hue_of = |c: [f32; 3]| {
        (strength(c) > STRONG && c[0].max(c[1]).max(c[2]) > 0.02).then(|| {
            let h = hue_plane(c);
            h[1].atan2(h[0]).to_degrees().rem_euclid(360.0)
        })
    };
    let screen: Vec<[f32; 3]> = if all_screen {
        // (A stroke of a few points — the API's — is a stroke.)
        let solid: Vec<[f32; 3]> = pixels.iter().filter_map(read).collect();
        if solid.len() < 3 {
            return Err("too little of the picture to tell");
        }
        solid
    } else {
        let places: &[[[f32; 4]; AT_A_PLACE]] = pixels.as_chunks::<AT_A_PLACE>().0;
        // The places there to be read at all, by their middle pixel.
        let solid: Vec<[f32; 3]> = places.iter().filter_map(|place| read(&place[0])).collect();
        if solid.len() < 8 {
            return Err("too little of the picture to tell");
        }
        let coloured: Vec<([f32; 3], f32)> = solid
            .iter()
            .filter_map(|c| hue_of(*c).map(|hue| (*c, hue)))
            .collect();
        // The hue most of them are within 20 degrees of.
        let mut bins = [0_u32; 72];
        for (_, hue) in &coloured {
            bins[((hue / 5.0) as usize).min(71)] += 1;
        }
        let around = |bin: usize| -> u32 { (0..9).map(|k| bins[(bin + 72 + k - 4) % 72]).sum() };
        let Some(best) = (0..72).max_by_key(|bin| around(*bin)) else {
            return Err("no screen found in the picture");
        };
        let centre = best as f32 * 5.0 + 2.5;
        let near = |hue: f32| ((hue - centre + 540.0).rem_euclid(360.0) - 180.0).abs() <= 25.0;
        // The places of that hue, the pixels about each of it too.
        let found: Vec<[f32; 3]> = places
            .iter()
            .filter(|place| {
                place
                    .iter()
                    .all(|p| read(p).and_then(hue_of).is_some_and(near))
            })
            .filter_map(|place| read(&place[0]))
            .collect();
        // A screen is a good part of the picture.
        if found.len() < 12 || found.len() * 12 < solid.len() {
            return Err("no screen found in the picture: too little of it is one strong colour");
        }
        found
    };
    let colour = [0, 1, 2].map(|c| middle(screen.iter().map(|p| p[c]).collect()));
    let h = hue_plane(colour);
    let reach = h[0].hypot(h[1]);
    if reach < 0.01 {
        return Err("what was found has no colour to key by");
    }
    let dir = [h[0] / reach, h[1] / reach];
    // Each pixel's screen light as a part of the middle one's, as the key
    // reckons it (its hues 60 degrees either side: the tolerance it comes
    // with).
    let slope = 0.577_350_3;
    let mut parts: Vec<f32> = screen
        .iter()
        .map(|c| {
            let p = hue_plane(*c);
            let along = p[0] * dir[0] + p[1] * dir[1];
            let across = (p[0] * dir[1] - p[1] * dir[0]).abs();
            ((along - across * slope).max(0.0) / reach).min(1.0)
        })
        .collect();
    parts.sort_by(f32::total_cmp);
    // Its dimmest but for a pixel in fifty (a stray one, an edge), and a
    // little under that for the camera's noise.
    let dimmest = parts[parts.len() / 50];
    let full = (dimmest - 0.08).clamp(0.4, 1.0);
    Ok(ScreenFound {
        colour,
        // (`full` = mix(1, 0.4, shade) in the shader.)
        shade: ((1.0 - full) / 0.6).clamp(0.0, 1.0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn light(coded: f32) -> f32 {
        crate::params::srgb_to_linear(coded / 255.0)
    }

    fn lights(c: [f32; 3]) -> [f32; 4] {
        [light(c[0]), light(c[1]), light(c[2]), 1.0]
    }

    /// A picture as a camera sends it: a screen from `lit` to `dim` over
    /// two thirds of it, a person — skin, fair hair, a white shirt, a grey
    /// vest, black hair — over the rest.
    fn picture(lit: [f32; 3], dim: [f32; 3]) -> Vec<[f32; 4]> {
        let mut pixels = Vec::new();
        for i in 0..800 {
            let t = i as f32 / 799.0;
            pixels.extend(place(lights([0, 1, 2].map(|c| lit[c] + (dim[c] - lit[c]) * t))));
        }
        for cloth in [
            [205.0, 160.0, 135.0],
            [206.0, 184.0, 132.0],
            [236.0, 236.0, 236.0],
            [121.0, 121.0, 126.0],
            [22.0, 19.0, 17.0],
        ] {
            for _ in 0..80 {
                pixels.extend(place(lights(cloth)));
            }
        }
        pixels
    }

    /// A place all of one colour: it and the four about it.
    fn place(colour: [f32; 4]) -> [[f32; 4]; AT_A_PLACE] {
        [colour; AT_A_PLACE]
    }

    /// The screen is found in a picture of a person in front of it — not
    /// their skin, their fair hair or their clothes — and its colour is the
    /// middle of it; the shade is what takes its dimmest part for screen.
    #[test]
    fn the_screen_is_found_in_the_picture_with_how_dim_it_gets() {
        let found = screen_of(&picture([43.0, 167.0, 72.0], [34.0, 133.0, 57.0]), false)
            .expect("a screen");
        // The middle of it: about 38/150/64.
        assert!((found.colour[1] - light(150.0)).abs() < 0.02, "{found:?}");
        assert!(found.colour[1] > found.colour[0] * 5.0 && found.colour[1] > found.colour[2] * 3.0);
        // Its dim end has about 0.77 of the middle's light: all screen from
        // 0.69 on, a shade of about a half.
        assert!((0.4..=0.65).contains(&found.shade), "{found:?}");

        // An even screen needs next to none.
        let even = screen_of(&picture([38.0, 141.0, 90.0], [38.0, 141.0, 90.0]), false).unwrap();
        assert!(even.shade < 0.2, "{even:?}");

        // A blue one is found as a green one is.
        let blue = screen_of(&picture([28.0, 62.0, 178.0], [22.0, 49.0, 141.0]), false).unwrap();
        assert!(blue.colour[2] > blue.colour[1] * 3.0, "{blue:?}");
    }

    /// The person's edge is not the screen's dim part: black hair half over
    /// an even screen is a dim, pure screen colour, as a shadow is — with
    /// the person beside it. Counted in, a tenth of the places being such
    /// edges, the shade went to its end and the key took dark hair's edge
    /// for screen everywhere.
    #[test]
    fn the_persons_edge_is_not_taken_for_a_dim_screen() {
        let screen = lights([38.0, 141.0, 90.0]);
        let hair = lights([22.0, 19.0, 17.0]);
        let half = [0, 1, 2, 3].map(|c| f32::midpoint(screen[c], hair[c]));
        let mut pixels = Vec::new();
        for _ in 0..600 {
            pixels.extend(place(screen));
        }
        for _ in 0..60 {
            // The edge: the pixel half hair, hair to one side of it.
            pixels.extend([half, screen, hair, half, half]);
        }
        for _ in 0..200 {
            pixels.extend(place(hair));
        }
        let found = screen_of(&pixels, false).expect("a screen");
        assert!(found.shade < 0.2, "an even screen: {found:?}");
        assert!((found.colour[1] - screen[1]).abs() < 0.005, "{found:?}");
        // A shadow on the screen, the screen all about it, is its dim part.
        let shadow = [screen[0] * 0.6, screen[1] * 0.6, screen[2] * 0.6, 1.0];
        for _ in 0..60 {
            pixels.extend(place(shadow));
        }
        let found = screen_of(&pixels, false).expect("a screen");
        assert!((0.6..=0.9).contains(&found.shade), "the shadow taken in: {found:?}");
    }

    /// With no screen in the picture — a person in a room — none is found,
    /// and nothing is set.
    #[test]
    fn a_picture_with_no_screen_gives_none() {
        let mut room = Vec::new();
        for cloth in [
            [205.0, 160.0, 135.0],
            [120.0, 110.0, 100.0],
            [236.0, 236.0, 236.0],
            [60.0, 58.0, 70.0],
        ] {
            for _ in 0..200 {
                room.extend(place(lights(cloth)));
            }
        }
        // A green plant in a corner is not a screen.
        for _ in 0..30 {
            room.extend(place(lights([40.0, 150.0, 60.0])));
        }
        assert!(screen_of(&room, false).is_err());
        assert!(screen_of(&[], false).is_err());
        assert!(screen_of(&[[f32::NAN; 4]; 40], false).is_err());
    }

    /// A stroke's pixels are the screen's, every one: its middle colour,
    /// and the shade that takes the dimmest of them — the shadow the stroke
    /// was drawn through.
    #[test]
    fn a_strokes_pixels_are_all_the_screen() {
        let mut stroke = Vec::new();
        for i in 0..100 {
            // Through a shadow: down to half the light.
            let dim = 1.0 - 0.5 * (i as f32 / 99.0);
            let c = lights([38.0, 141.0, 90.0]);
            stroke.push([c[0] * dim, c[1] * dim, c[2] * dim, 1.0]);
        }
        let found = screen_of(&stroke, true).expect("a screen");
        // The middle: three quarters of the light; the dimmest two thirds
        // of that: all screen from about 0.58 on.
        assert!((found.colour[1] - light(141.0) * 0.75).abs() < 0.01, "{found:?}");
        assert!((0.55..=0.85).contains(&found.shade), "{found:?}");
        // Grey has no colour to key by.
        assert!(screen_of(&[[0.5, 0.5, 0.5, 1.0]; 40], true).is_err());
        // A stroke of a few points is a stroke (Max5's, of six, was refused).
        let few = screen_of(&stroke[..6], true).expect("a screen");
        assert!((few.colour[1] - light(141.0)).abs() < 0.02, "{few:?}");
        assert!(screen_of(&stroke[..2], true).is_err());
    }

    /// What is read is what the picture holds at each place asked for: a
    /// picture whose every pixel says where it is, read all over and along
    /// a stroke.
    #[test]
    fn each_pixel_read_is_the_pictures_own_there() {
        let Ok(gpu) = crate::renderer::context::GpuContext::new_headless() else {
            return;
        };
        let (w, h) = (640_u32, 360_u32);
        let texture = gpu.create_compositing_texture(w, h);
        let mut texels: Vec<u16> = Vec::with_capacity((w * h * 4) as usize);
        let f = |v: f32| half::f16::from_f32(v).to_bits();
        for y in 0..h {
            for x in 0..w {
                texels.extend([f(x as f32), f(y as f32), f(0.5), f(1.0)]);
            }
        }
        gpu.queue.write_texture(
            texture.as_image_copy(),
            bytemuck::cast_slice(&texels),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * 8),
                rows_per_image: Some(h),
            },
            texture.size(),
        );
        let stroke: Vec<[f32; 2]> = (0..300).map(|i| [i as f32 / 300.0, 0.25]).collect();
        for points in [Vec::new(), stroke] {
            let mut probe = ScreenProbe::asked(points);
            let mut cmd_buffers = Vec::new();
            probe.copy_from(&gpu, &texture, &mut cmd_buffers);
            let State::Copied(copy) = &probe.state else {
                panic!("copied out");
            };
            let want = copy.texels.clone();
            assert!(want.len() >= 200, "{} pixels wanted", want.len());
            gpu.submit(cmd_buffers);
            let read = loop {
                if let Some(read) = probe.take() {
                    break read.expect("pixels");
                }
                let _ = gpu.device.poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: None,
                });
            };
            assert_eq!(read.len(), want.len());
            let wrong: Vec<_> = read
                .iter()
                .zip(&want)
                .enumerate()
                .filter(|(_, (px, (x, y)))| px[0] != *x as f32 || px[1] != *y as f32 || px[3] != 1.0)
                .map(|(i, (px, at))| (i, *at, *px))
                .collect();
            assert!(
                wrong.is_empty(),
                "{} of {} read wrong, the first: {:?}",
                wrong.len(),
                read.len(),
                &wrong[..wrong.len().min(6)]
            );
        }
    }

    /// Where a picture is read: all over it, or along the stroke — each
    /// pixel once, none outside it.
    #[test]
    fn a_picture_is_read_all_over_or_along_a_stroke() {
        let all = ScreenProbe::asked(Vec::new()).texels(1920, 1080);
        assert_eq!(all.len(), (GRID.0 * GRID.1) as usize * AT_A_PLACE);
        assert!(all.iter().all(|(x, y)| *x < 1920 && *y < 1080));
        // Each place and the four eight pixels about it.
        assert_eq!(all[..5], [(20, 20), (12, 20), (28, 20), (20, 12), (20, 28)]);
        let stroke = ScreenProbe::asked(vec![[0.5, 0.5], [0.5, 0.5], [2.0, -1.0], [f32::NAN, 0.1]]);
        assert!(stroke.of_a_stroke());
        assert_eq!(stroke.texels(100, 50), vec![(50, 25), (99, 0)]);
        // A long stroke is thinned, not cut short.
        let long: Vec<[f32; 2]> = (0..5000).map(|i| [i as f32 / 5000.0, 0.5]).collect();
        let read = ScreenProbe::asked(long).texels(4000, 100);
        assert!(read.len() <= STROKE_MOST && read.len() > 900);
        assert!(read.last().is_some_and(|(x, _)| *x > 3900), "to its end");
    }
}
