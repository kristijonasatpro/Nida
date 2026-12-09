//! Green screen (`shaders/green_screen.fs`): a person in front of a lit screen,
//! keyed. The plates are made here with the matte they were made from, so
//! what the key gives is measured against what is true: the screen clear to
//! the last pixel — its darker corner, a shadow on it and the camera's noise
//! included — the person solid whatever they wear, the edge between the two
//! as it was, and the screen's light on the person taken out.

use std::path::Path;
use std::sync::mpsc;

use varda::{
    audio::AudioData,
    deck::{Deck, Effect},
    isf::ISFShader,
    mixer::Mixer,
    modulation::{AnalyzerValues, AudioValues},
    renderer::context::GpuContext,
    renderer::tonemap::TonemapMode,
    ShaderParams,
};

mod common;
use common::headless_gpu;

const W: u32 = 320;
const H: u32 = 180;

/// A colour as a camera codes it, 0–255.
type Coded = [f32; 3];

const GREEN_LIT: Coded = [43.0, 167.0, 72.0];
const GREEN_DIM: Coded = [34.0, 133.0, 57.0];
const BLUE_LIT: Coded = [28.0, 62.0, 178.0];
const BLUE_DIM: Coded = [22.0, 49.0, 141.0];

const BLACK_HAIR: Coded = [22.0, 19.0, 17.0];
const BLONDE: Coded = [206.0, 184.0, 132.0];
const SKIN: Coded = [205.0, 160.0, 135.0];
const WHITE_SHIRT: Coded = [236.0, 236.0, 236.0];
const GREY_VEST: Coded = [121.0, 121.0, 126.0];
/// A grey in the person's own shade: as near the screen's red, green and
/// blue as the screen's dim corner is.
const DIM_GREY: Coded = [92.0, 94.0, 98.0];

fn light(coded: f32) -> f32 {
    let c = (coded / 255.0).clamp(0.0, 1.0);
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn code(light: f32) -> f32 {
    let l = light.clamp(0.0, 1.0);
    255.0 * if l <= 0.003_130_8 { l * 12.92 } else { 1.055 * l.powf(1.0 / 2.4) - 0.055 }
}

fn lights(c: Coded) -> [f32; 3] {
    [light(c[0]), light(c[1]), light(c[2])]
}

/// What a pixel of a plate is.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Part {
    /// The screen, well away from the person.
    Screen,
    /// The screen under the person's shadow.
    Shadow,
    /// The person, well inside: which cloth.
    Person(usize),
    /// An edge of the person: part them, part screen.
    Edge,
    /// A strand of blonde hair a pixel wide.
    Strand,
    /// A strand of black hair a pixel wide.
    DarkStrand,
    /// A hand moving: its blur.
    Blur,
}

/// A plate and what it was made from.
struct Plate {
    picture: image::RgbaImage,
    /// How solid the person is at each pixel.
    matte: Vec<f32>,
    /// The person's own colour there, as light (no screen in it, no spill).
    person: Vec<[f32; 3]>,
    part: Vec<Part>,
    /// The screen's colour as Pick would take it: its middle, as coded 0–1.
    screen: [f32; 4],
    /// Which of red, green and blue the screen is.
    screen_is: usize,
}

/// Numbers that look like noise, the same every run.
struct Noise(u32);

impl Noise {
    /// About a bell, of standard deviation one.
    fn next(&mut self) -> f32 {
        let mut sum = 0.0;
        for _ in 0..12 {
            self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            sum += (self.0 >> 8) as f32 / 16_777_216.0;
        }
        sum - 6.0
    }
}

const CLOTHS: [Coded; 6] = [BLACK_HAIR, BLONDE, SKIN, WHITE_SHIRT, GREY_VEST, DIM_GREY];
const CLOTH_NAMES: [&str; 6] = ["black hair", "blonde hair", "skin", "white shirt", "grey vest", "dim grey"];

/// A person of six cloths in bands, in front of a screen lit from the top
/// left (`lit`) to the bottom right (`dim`), their shadow on it to the
/// right (`shadow` of its light gone at the middle of it); the screen's
/// light on their edges (`spill` of it, twelve pixels in) and a little of
/// it all over, as much as each cloth throws back; strands of blonde hair a
/// pixel wide to the left, of black hair below them, and a hand's blur below
/// those; the camera's noise over all.
fn plate(lit: Coded, dim: Coded, spill: f32, shadow: f32) -> Plate {
    let shadow_depth = shadow;
    let (w, h) = (W as f32, H as f32);
    let mut noise = Noise(0x9e37_79b9);
    let mut picture = image::RgbaImage::new(W, H);
    let n = (W * H) as usize;
    let (mut matte, mut person, mut part) = (vec![0.0; n], vec![[0.0; 3]; n], vec![Part::Screen; n]);
    for y in 0..H {
        for x in 0..W {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            // The screen: lit unevenly, and under a soft shadow.
            let across = f32::midpoint(fx / w, fy / h);
            let mut screen = [0.0; 3];
            for c in 0..3 {
                screen[c] = light(lit[c] + (dim[c] - lit[c]) * across);
            }
            let shadow_at = ((fx - 250.0) / 34.0).powi(2) + ((fy - 100.0) / 60.0).powi(2);
            let shadow = 1.0 - shadow_depth * (1.0 - shadow_at).clamp(0.0, 1.0);
            for c in &mut screen {
                *c *= shadow;
            }
            // The person: a rounded block, its edge a pixel and a half soft.
            let dx = ((fx - 170.0).abs() - 42.0).max(0.0);
            let dy = ((fy - 95.0).abs() - 62.0).max(0.0);
            let inside = 8.0 - (dx * dx + dy * dy).sqrt();
            let mut solid = (inside / 1.5 + 0.5).clamp(0.0, 1.0);
            let band = (((fy - 25.0) / 23.4).floor().clamp(0.0, 5.0)) as usize;
            let mut colour = lights(CLOTHS[band]);
            let mut what = if solid >= 1.0 && inside > 4.0 {
                Part::Person(band)
            } else if solid > 0.0 {
                Part::Edge
            } else if shadow < 0.98 {
                Part::Shadow
            } else {
                Part::Screen
            };
            // Strands of hair: a pixel wide, slanting, half there.
            if (30..90).contains(&x) && (20..70).contains(&y) && solid == 0.0 {
                let along = (fx - 30.0) * 0.5 + fy;
                if (along / 9.0).fract() < 1.0 / 9.0 {
                    solid = 0.5;
                    colour = lights(BLONDE);
                    what = Part::Strand;
                }
            }
            // Strands of black hair the same, below them.
            if (30..90).contains(&x) && (74..96).contains(&y) && solid == 0.0 {
                let along = (fx - 30.0) * 0.5 + fy;
                if (along / 9.0).fract() < 1.0 / 9.0 {
                    solid = 0.5;
                    colour = lights(BLACK_HAIR);
                    what = Part::DarkStrand;
                }
            }
            // A moving hand: skin, fading over twenty pixels each side.
            if (30..90).contains(&x) && (100..150).contains(&y) && solid == 0.0 {
                solid = (1.0 - (fx - 60.0).abs() / 20.0).clamp(0.0, 1.0);
                colour = lights(SKIN);
                what = if solid > 0.0 { Part::Blur } else { Part::Screen };
            }
            // The screen's light on the person: on their edges, and a
            // little all over.
            let mut lit_person = colour;
            let near = (1.0 - inside / 12.0).clamp(0.0, 1.0);
            let lit_by_screen = if matches!(what, Part::Person(_) | Part::Edge) {
                spill * near + 0.025
            } else {
                0.025
            };
            // (A dark cloth throws back little of it.)
            let screen_lit = lights(lit);
            let bright = |c: [f32; 3]| 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
            let thrown = lit_by_screen * (bright(colour) / bright(screen_lit)).min(1.0);
            for c in 0..3 {
                lit_person[c] = colour[c] * (1.0 - thrown) + screen_lit[c] * thrown;
            }
            let i = (y * W + x) as usize;
            let mut px = [0_u8; 4];
            for c in 0..3 {
                let mixed = lit_person[c] * solid + screen[c] * (1.0 - solid);
                px[c] = (code(mixed) + 2.5 * noise.next()).round().clamp(0.0, 255.0) as u8;
            }
            px[3] = 255;
            picture.put_pixel(x, y, image::Rgba(px));
            matte[i] = solid;
            person[i] = colour;
            part[i] = what;
        }
    }
    let mid = |c: usize| f32::midpoint(lit[c], dim[c]) / 255.0;
    Plate {
        picture,
        matte,
        person,
        part,
        screen: [mid(0), mid(1), mid(2), 1.0],
        screen_is: if lit[2] > lit[1] { 2 } else { 1 },
    }
}

/// The plate through `shader`, set by `set`: each pixel of the channel's
/// composite as light, its colour weighted by how solid it is.
fn keyed(
    ctx: &GpuContext,
    plate: &Plate,
    shader: &str,
    set: impl FnOnce(&mut ShaderParams),
) -> Vec<[f32; 4]> {
    keyed_picture(ctx, &plate.picture, shader, set)
}

/// Any picture through `shader`, set by `set`, at its own size: each pixel
/// of the channel's composite, row by row.
fn keyed_picture(
    ctx: &GpuContext,
    picture: &image::RgbaImage,
    shader: &str,
    set: impl FnOnce(&mut ShaderParams),
) -> Vec<[f32; 4]> {
    let (w, h) = picture.dimensions();
    let mut mixer = Mixer::new(ctx, w, h).expect("mixer");
    mixer.set_tonemap_mode(&ctx.queue, TonemapMode::Bypass);
    let mut deck = Deck::new_from_pixels(ctx, picture, "plate".into(), "", w, h).expect("the plate");
    let shader = ISFShader::from_file(
        Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("shaders/{shader}.fs")),
    )
    .expect("the shader");
    let mut effect = Effect::new(ctx, shader).expect("the effect");
    set(&mut effect.params);
    deck.add_effect(effect);
    mixer.channel_mut(0).unwrap().add_deck(deck);
    let audio = AudioData::default();
    let audio_values = AudioValues {
        sources: std::collections::HashMap::default(),
    };
    let analyzer_values = AnalyzerValues::default();
    let inputs = varda::mixer::FrameInputs {
        audio_data: &audio,
        audio_values: &audio_values,
        analyzer_values: &analyzer_values,
        beat_time: None,
        transport: None,
        free_run_time: Some(0.0),
    };
    mixer.render(ctx, &inputs, 60, &[]).expect("render");
    assert!(ctx.errors.fault_count() == 0, "{:?}", ctx.errors.take_faults());
    pixels(ctx, &mixer.channels()[0].composite_texture)
}

fn pixels(ctx: &GpuContext, texture: &wgpu::Texture) -> Vec<[f32; 4]> {
    let (w, h) = (texture.width(), texture.height());
    let unpadded = w * 8;
    let padded =
        unpadded.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let buffer = ctx.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: u64::from(padded * h),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = ctx
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded),
                rows_per_image: Some(h),
            },
        },
        texture.size(),
    );
    ctx.submit(std::iter::once(encoder.finish()));
    let (tx, rx) = mpsc::channel();
    buffer.slice(..).map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    ctx.device
        .poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: None,
        })
        .ok();
    rx.recv().unwrap().unwrap();
    let data = buffer.slice(..).get_mapped_range().unwrap();
    let mut out = Vec::with_capacity((w * h) as usize);
    for row in 0..h {
        for col in 0..w {
            let at = (row * padded + col * 8) as usize;
            let mut px = [0.0; 4];
            for (c, value) in px.iter_mut().enumerate() {
                *value = half::f16::from_le_bytes([data[at + c * 2], data[at + c * 2 + 1]]).to_f32();
            }
            out.push(px);
        }
    }
    out
}

/// What a key made of a plate, part by part.
#[derive(Debug, Default)]
struct Read {
    /// The most solid pixel of the screen, and of the screen in shadow.
    screen_most: f32,
    shadow_most: f32,
    /// Pixels of the screen (shadow included) not wholly clear, of how many.
    screen_left: usize,
    screen_all: usize,
    /// The least solid pixel of each cloth, well inside the person.
    cloth_least: [f32; 6],
    /// How far, on average, the edge's solidity is from the true one —
    /// where the person is truly part there, part not.
    edge_off: f32,
    /// The least solid pixel of the person's rim: wholly them, within four
    /// pixels of their edge, where the screen's light on them is most.
    rim_least: f32,
    /// The blonde strands' solidity on average (0.5 is true), and the
    /// black ones'.
    strands: f32,
    dark_strands: f32,
    /// The hand's blur: its solidity on average (0.5 is true), and how far
    /// from the true one.
    blur: f32,
    blur_off: f32,
    /// The screen's own channel over the greater of the other two in what
    /// is kept of the blonde strands and of the hand's blur, on average, as
    /// light: the screen left in them.
    strand_green: f32,
    blur_green: f32,
    /// On the grey vest and the white shirt (which have no colour of their
    /// own): green over the mean of red and blue, on average, as light.
    grey_tint: f32,
    /// How far the kept colour is from the person's own, on average (well
    /// inside), as light.
    colour_off: f32,
}

fn read(plate: &Plate, out: &[[f32; 4]]) -> Read {
    let mut r = Read {
        cloth_least: [1.0; 6],
        rim_least: 1.0,
        ..Read::default()
    };
    let (screen_is, a, b) = match plate.screen_is {
        2 => (2, 0, 1),
        _ => (1, 0, 2),
    };
    let (mut edge, mut edges, mut strand, mut strands, mut blur, mut blurs) = (0.0, 0, 0.0, 0, 0.0, 0);
    let (mut dark, mut darks, mut blur_solid) = (0.0, 0, 0.0);
    let (mut strand_green, mut strand_greens, mut blur_green, mut blur_greens) = (0.0, 0, 0.0, 0);
    let (mut tint, mut tints, mut off, mut offs) = (0.0, 0, 0.0, 0);
    for (i, px) in out.iter().enumerate() {
        let solid = px[3];
        let own = |c: usize| if solid > 0.0 { px[c] / solid } else { 0.0 };
        match plate.part[i] {
            Part::Screen | Part::Shadow => {
                // (Not right beside the person or the hand: the noise there
                // is part of the edge.)
                r.screen_all += 1;
                // (Anything but nothing: a number that is none counts.)
                if solid > 0.0 || solid.is_nan() {
                    r.screen_left += 1;
                }
                if plate.part[i] == Part::Shadow {
                    r.shadow_most = r.shadow_most.max(solid);
                } else {
                    r.screen_most = r.screen_most.max(solid);
                }
            }
            Part::Person(cloth) => {
                r.cloth_least[cloth] = r.cloth_least[cloth].min(solid);
                if cloth == 3 || cloth == 4 {
                    tint += own(1) - f32::midpoint(own(0), own(2));
                    tints += 1;
                }
                for c in 0..3 {
                    off += (own(c) - plate.person[i][c]).abs() / 3.0;
                }
                offs += 1;
            }
            Part::Edge => {
                if plate.matte[i] < 1.0 {
                    edge += (solid - plate.matte[i]).abs();
                    edges += 1;
                } else {
                    r.rim_least = r.rim_least.min(solid);
                }
            }
            Part::Strand => {
                strand += solid;
                strands += 1;
                if solid > 0.25 {
                    strand_green += own(screen_is) - own(a).max(own(b));
                    strand_greens += 1;
                }
            }
            Part::DarkStrand => {
                dark += solid;
                darks += 1;
            }
            Part::Blur => {
                blur += (solid - plate.matte[i]).abs();
                blur_solid += solid;
                blurs += 1;
                if solid > 0.25 {
                    blur_green += own(screen_is) - own(a).max(own(b));
                    blur_greens += 1;
                }
            }
        }
    }
    r.edge_off = edge / edges.max(1) as f32;
    r.strands = strand / strands.max(1) as f32;
    r.dark_strands = dark / darks.max(1) as f32;
    r.blur = blur_solid / blurs.max(1) as f32;
    r.blur_off = blur / blurs.max(1) as f32;
    r.strand_green = strand_green / strand_greens.max(1) as f32;
    r.blur_green = blur_green / blur_greens.max(1) as f32;
    r.grey_tint = tint / tints.max(1) as f32;
    r.colour_off = off / offs.max(1) as f32;
    r
}

fn say(name: &str, r: &Read) {
    println!(
        "{name}: screen most {:.3}, shadow most {:.3}, left {} of {}; cloths least {:?}; \
         edge off {:.3}, rim least {:.3}, strands {:.3} (screen in them {:.4}), dark strands \
         {:.3}, blur {:.3} off {:.3} (screen in it {:.4}); grey tint {:.4}, colour off {:.4}",
        r.screen_most,
        r.shadow_most,
        r.screen_left,
        r.screen_all,
        r.cloth_least.map(|v| (v * 1000.0).round() / 1000.0),
        r.edge_off,
        r.rim_least,
        r.strands,
        r.strand_green,
        r.dark_strands,
        r.blur,
        r.blur_off,
        r.blur_green,
        r.grey_tint,
        r.colour_off,
    );
}

/// With the screen's colour picked and nothing else touched: the screen
/// clear to the last pixel — its dim corner, the shadow, the noise — and
/// every cloth solid, grey, white and black among them, to the last pixel of
/// their rim, where the screen's light on them is most; nothing kept left
/// green. Where the person is truly part there and part not — a pixel and a
/// half of edge — what is kept is within a fifth of the truth on average,
/// fuller rather than thinner (nearly solid is made solid: Clip white).
///
/// And what no key can do from one pixel, as it comes out here: a strand of
/// blonde hair half in front of the screen is kept whole, a little fuller
/// than it is (its own yellow hides how much of the screen is in the pixel);
/// one of black hair is kept thinner than it is (it looks the same as the
/// screen in shadow, and "Dim or shaded screen" takes that for screen); a
/// moving hand's blur is kept more solid than it is, in the hand's colour.
#[test]
fn a_person_is_cut_from_a_green_screen_with_the_colour_picked_and_no_more() {
    let Some(ctx) = headless_gpu() else { return };
    let plate = plate(GREEN_LIT, GREEN_DIM, 0.35, 0.25);
    let screen = plate.screen;
    let out = keyed(&ctx, &plate, "green_screen", |p| p.set_color("screen_color", screen));
    let r = read(&plate, &out);
    say("green screen", &r);
    assert_eq!(r.screen_left, 0, "the screen clear to the last pixel: {r:?}");
    for (cloth, least) in r.cloth_least.iter().enumerate() {
        assert!(*least >= 0.999, "{} solid: {least}", CLOTH_NAMES[cloth]);
    }
    assert!(r.rim_least >= 0.999, "solid to the rim: {r:?}");
    assert!(r.edge_off < 0.2, "the edge near what it was: {r:?}");
    assert!(r.grey_tint.abs() < 0.01, "no green left on grey and white: {r:?}");
    assert!(r.strands >= 0.5 && r.strand_green < 0.01, "blonde strands kept, not green: {r:?}");
    assert!((0.08..=0.6).contains(&r.dark_strands), "black strands kept, thinner: {r:?}");
    assert!(r.blur >= 0.45 && r.blur_green < 0.01, "a hand's blur kept, not green: {r:?}");
}

/// A blue screen is keyed as a green one, by the colour picked: clear (but
/// for a pixel of noise where the shadow meets its dim corner), every cloth
/// solid.
#[test]
fn a_blue_screen_is_keyed_by_its_colour_picked() {
    let Some(ctx) = headless_gpu() else { return };
    let plate = plate(BLUE_LIT, BLUE_DIM, 0.35, 0.25);
    let screen = plate.screen;
    let out = keyed(&ctx, &plate, "green_screen", |p| p.set_color("screen_color", screen));
    let r = read(&plate, &out);
    say("blue screen", &r);
    assert!(r.screen_left <= 2 && r.screen_most == 0.0 && r.shadow_most < 0.2, "clear: {r:?}");
    for (cloth, least) in r.cloth_least.iter().enumerate() {
        assert!(*least >= 0.999, "{} solid: {least}", CLOTH_NAMES[cloth]);
    }
    assert!(r.rim_least >= 0.9 && r.edge_off < 0.22 && r.blur_green < 0.01, "{r:?}");
}

/// A deeper shadow than the key takes for screen as it comes is left as a
/// veil — View matte shows it grey — and "Dim or shaded screen" clears it.
#[test]
fn a_deep_shadow_is_cleared_by_pale_or_shaded_screen() {
    let Some(ctx) = headless_gpu() else { return };
    let plate = plate(GREEN_LIT, GREEN_DIM, 0.35, 0.5);
    let screen = plate.screen;
    let as_it_comes = read(
        &plate,
        &keyed(&ctx, &plate, "green_screen", |p| p.set_color("screen_color", screen)),
    );
    let raised = read(
        &plate,
        &keyed(&ctx, &plate, "green_screen", |p| {
            p.set_color("screen_color", screen);
            p.set_float("shade", 1.0);
        }),
    );
    say("a deep shadow", &as_it_comes);
    say("a deep shadow, shade 1", &raised);
    assert!(as_it_comes.shadow_most > 0.05, "a veil in the shadow: {as_it_comes:?}");
    assert_eq!(raised.screen_left, 0, "cleared: {raised:?}");
    for (cloth, least) in raised.cloth_least.iter().enumerate() {
        assert!(*least >= 0.999, "{} still solid: {least}", CLOTH_NAMES[cloth]);
    }
}

/// Why it is not Chroma key. On this plate Chroma key as it comes clears
/// the screen and keeps the cloths too — and leaves the screen's green on
/// the greys, loses the black strands altogether and is further from the
/// true edge. On a darker, evener screen (KJ's clip, 8 Dec 2026: 38/141/90)
/// it takes a grey in shade for screen — how far red, green and blue are
/// from the screen's does not tell a grey from a green — and the person
/// goes see-through; this key keeps it solid.
#[test]
fn what_it_does_that_chroma_key_does_not() {
    let Some(ctx) = headless_gpu() else { return };
    let uneven = plate(GREEN_LIT, GREEN_DIM, 0.35, 0.25);
    let screen = uneven.screen;
    let old = read(
        &uneven,
        &keyed(&ctx, &uneven, "chroma_key", |p| p.set_color("target_color", screen)),
    );
    let new = read(
        &uneven,
        &keyed(&ctx, &uneven, "green_screen", |p| p.set_color("screen_color", screen)),
    );
    say("chroma key", &old);
    say("green screen", &new);
    assert!(old.grey_tint > 0.02 && new.grey_tint.abs() < 0.01, "green on the greys");
    assert!(old.dark_strands < 0.03 && new.dark_strands > 0.08, "black strands");
    assert!(new.edge_off < old.edge_off, "the edge");

    let even = plate([40.0, 146.0, 93.0], [36.0, 136.0, 87.0], 0.1, 0.1);
    let screen = even.screen;
    let old = read(
        &even,
        &keyed(&ctx, &even, "chroma_key", |p| p.set_color("target_color", screen)),
    );
    let new = read(
        &even,
        &keyed(&ctx, &even, "green_screen", |p| p.set_color("screen_color", screen)),
    );
    say("chroma key, a darker even screen", &old);
    say("green screen, a darker even screen", &new);
    let least = |r: &Read| r.cloth_least.iter().copied().fold(1.0, f32::min);
    assert!(least(&old) < 0.9, "a cloth see-through: {old:?}");
    assert!(least(&new) >= 0.999 && new.screen_left == 0, "{new:?}");
}

/// The spill removal takes the screen's light off the person and leaves
/// their own colours: with none, grey and white keep a green cast.
#[test]
fn spill_removal_takes_the_screens_light_off_the_person() {
    let Some(ctx) = headless_gpu() else { return };
    let plate = plate(GREEN_LIT, GREEN_DIM, 0.35, 0.25);
    let screen = plate.screen;
    let with = read(
        &plate,
        &keyed(&ctx, &plate, "green_screen", |p| p.set_color("screen_color", screen)),
    );
    let without = read(
        &plate,
        &keyed(&ctx, &plate, "green_screen", |p| {
            p.set_color("screen_color", screen);
            p.set_float("spill", 0.0);
        }),
    );
    say("spill removed", &with);
    say("spill left", &without);
    assert!(without.grey_tint > 0.01, "a cast to take off: {without:?}");
    assert!(with.grey_tint.abs() < without.grey_tint * 0.2, "{with:?}");
    assert!(with.colour_off < without.colour_off, "nearer the person's own colours");
}

/// View matte shows what is solid, opaque: white the person, black the
/// screen.
#[test]
fn view_matte_shows_what_is_solid() {
    let Some(ctx) = headless_gpu() else { return };
    let plate = plate(GREEN_LIT, GREEN_DIM, 0.35, 0.25);
    let screen = plate.screen;
    let out = keyed(&ctx, &plate, "green_screen", |p| {
        p.set_color("screen_color", screen);
        p.set_bool("view_matte", true);
    });
    for (i, px) in out.iter().enumerate() {
        assert!((px[3] - 1.0).abs() < 0.002, "opaque everywhere");
        match plate.part[i] {
            Part::Screen | Part::Shadow => assert!(px[0] < 0.002 && px[1] < 0.002, "black: {px:?}"),
            Part::Person(_) => assert!(px[0] > 0.995 && px[2] > 0.995, "white: {px:?}"),
            _ => {}
        }
    }
}

/// Shrink takes the edge in, a negative one lets it out, and Soften spreads
/// it: counted as how much of the picture is solid at all, and wholly.
#[test]
fn the_edge_is_shrunk_grown_and_softened() {
    let Some(ctx) = headless_gpu() else { return };
    let plate = plate(GREEN_LIT, GREEN_DIM, 0.0, 0.25);
    let screen = plate.screen;
    let counts = |shrink: f32, soften: f32| {
        let out = keyed(&ctx, &plate, "green_screen", |p| {
            p.set_color("screen_color", screen);
            p.set_float("shrink", shrink);
            p.set_float("soften", soften);
        });
        let any = out.iter().filter(|px| px[3] > 0.01).count();
        let whole = out.iter().filter(|px| px[3] > 0.99).count();
        let sum: f32 = out.iter().map(|px| px[3]).sum();
        (any, whole, sum)
    };
    let plain = counts(0.0, 0.0);
    let shrunk = counts(3.0, 0.0);
    let grown = counts(-3.0, 0.0);
    let soft = counts(0.0, 4.0);
    println!("plain {plain:?}, shrunk {shrunk:?}, grown {grown:?}, soft {soft:?}");
    assert!(shrunk.2 < plain.2 * 0.98 && shrunk.1 < plain.1, "taken in");
    assert!(grown.2 > plain.2 * 1.03 && grown.0 > plain.0, "let out");
    assert!(soft.0 > plain.0 && soft.1 < plain.1, "spread both ways");
    assert!((soft.2 - plain.2).abs() < plain.2 * 0.03, "about as much solid in all");
}

/// A picture of hard halves, screen and white, 1080 lines tall: the row of
/// solidities across its middle.
fn across_a_hard_edge(ctx: &GpuContext, shrink: f32, soften: f32) -> Vec<f32> {
    let (w, h) = (64, 1080);
    let picture = image::RgbaImage::from_fn(w, h, |x, _| {
        if x < w / 2 {
            image::Rgba([38, 141, 90, 255])
        } else {
            image::Rgba([235, 235, 235, 255])
        }
    });
    let out = keyed_picture(ctx, &picture, "green_screen", |p| {
        p.set_color("screen_color", [38.0 / 255.0, 141.0 / 255.0, 90.0 / 255.0, 1.0]);
        p.set_float("shrink", shrink);
        p.set_float("soften", soften);
    });
    let row = (h / 2 * w) as usize;
    out[row..row + w as usize].iter().map(|px| px[3]).collect()
}

/// The edge's settings are in pixels of a 1080-line picture, and reach as
/// far as they say — the wide disc, of seventeen reads: Soften 6 spreads a
/// hard edge over about six pixels each side, evenly; Shrink 4 takes it
/// some three pixels in; a grow of 4 lets it as far out.
#[test]
fn the_edges_settings_reach_as_far_as_they_say() {
    let Some(ctx) = headless_gpu() else { return };
    // The edge lies between pixels 31 and 32.
    let plain = across_a_hard_edge(&ctx, 0.0, 0.0);
    assert!(plain[31] < 0.01 && plain[32] > 0.99, "hard: {plain:?}");

    let soft = across_a_hard_edge(&ctx, 0.0, 6.0);
    assert!(soft[24] < 0.02 && soft[39] > 0.98, "no further than it says: {soft:?}");
    assert!((0.3..=0.7).contains(&soft[31]) && (0.3..=0.7).contains(&soft[32]), "{soft:?}");
    assert!(soft.windows(2).all(|p| p[1] >= p[0] - 0.001), "evenly: {soft:?}");
    assert!(soft[28] > 0.02 && soft[35] < 0.98, "and as far: {soft:?}");

    let shrunk = across_a_hard_edge(&ctx, 4.0, 0.0);
    assert!(shrunk[33] < 0.05 && shrunk[36] > 0.95, "taken in: {shrunk:?}");
    let grown = across_a_hard_edge(&ctx, -4.0, 0.0);
    assert!(grown[30] > 0.95 && grown[27] < 0.05, "let out: {grown:?}");
}

/// A picture with transparency of its own: the colour under its clear parts
/// is nobody's. A screen-green patch in a clear picture is keyed away and
/// stays away with the edge softened (what is about it, clear, does not
/// count as kept and bring it back); a half-solid grey stays half solid.
#[test]
fn a_picture_with_transparency_of_its_own_keeps_it() {
    let Some(ctx) = headless_gpu() else { return };
    let (w, h) = (64, 1080);
    let picture = image::RgbaImage::from_fn(w, h, |x, y| {
        let patch = (28..36).contains(&x) && (500..580).contains(&y);
        if patch {
            image::Rgba([38, 141, 90, 255])
        } else if x < 16 {
            image::Rgba([128, 128, 128, 128])
        } else {
            // Clear, with white under it.
            image::Rgba([255, 255, 255, 0])
        }
    });
    for soften in [0.0, 1.0, 6.0] {
        let out = keyed_picture(&ctx, &picture, "green_screen", |p| {
            p.set_color("screen_color", [38.0 / 255.0, 141.0 / 255.0, 90.0 / 255.0, 1.0]);
            p.set_float("soften", soften);
        });
        let at = |x: u32, y: u32| out[(y * w + x) as usize];
        assert!(at(32, 540)[3] < 0.004, "the patch gone, soften {soften}: {:?}", at(32, 540));
        assert!(at(29, 502)[3] < 0.004, "to its corner, soften {soften}: {:?}", at(29, 502));
        assert!(at(48, 540)[3] < 0.004, "what was clear, clear: {:?}", at(48, 540));
        let grey = at(4, 300)[3];
        assert!((grey - 128.0 / 255.0).abs() < 0.01, "half solid still, soften {soften}: {grey}");
    }
}

/// Settings from outside their ranges — the API's, a mapped control's — are
/// held to them: a Soften below nothing with a Shrink turned the edge's
/// sums over, and the whole screen came back solid.
#[test]
fn settings_outside_their_ranges_are_held_to_them() {
    let Some(ctx) = headless_gpu() else { return };
    let plate = plate(GREEN_LIT, GREEN_DIM, 0.35, 0.25);
    let screen = plate.screen;
    let out = keyed(&ctx, &plate, "green_screen", |p| {
        p.set_color("screen_color", screen);
        p.set_float("shrink", 1.0);
        p.set_float("soften", -0.25);
        p.set_float("spill", 7.0);
        p.set_float("tolerance", 9.0);
    });
    assert!(out.iter().all(|px| px.iter().all(|v| v.is_finite())), "every number a number");
    assert!(out.iter().all(|px| (0.0..=1.0).contains(&px[3])), "solid between none and all");
    let r = read(&plate, &out);
    say("out of range", &r);
    assert_eq!(r.screen_left, 0, "the screen still goes: {r:?}");
    for (cloth, least) in r.cloth_least.iter().enumerate() {
        assert!(*least >= 0.999, "{} solid: {least}", CLOTH_NAMES[cloth]);
    }
    // And the clips and the shade, each way out, give numbers still.
    for way in [-3.0, 9.0] {
        let out = keyed(&ctx, &plate, "green_screen", |p| {
            p.set_color("screen_color", screen);
            p.set_float("clip_black", way);
            p.set_float("clip_white", -way);
            p.set_float("shade", way);
        });
        assert!(out.iter().all(|px| px.iter().all(|v| v.is_finite())));
        assert!(out.iter().all(|px| (0.0..=1.0).contains(&px[3])));
    }
}

/// A screen colour with no colour in it (grey) keys nothing; and what the
/// camera did not send as a screen stays: a grey card whole.
#[test]
fn a_grey_screen_colour_keys_nothing() {
    let Some(ctx) = headless_gpu() else { return };
    let plate = plate(GREEN_LIT, GREEN_DIM, 0.35, 0.25);
    let out = keyed(&ctx, &plate, "green_screen", |p| {
        p.set_color("screen_color", [0.5, 0.5, 0.5, 1.0]);
    });
    assert!(out.iter().all(|px| px[3] > 0.999), "nothing keyed");
}

/// How a case of the cost measurement sets its effect.
type Set = Box<dyn Fn(&mut ShaderParams)>;

/// What a frame takes with the key on a 3840 × 2160 layer and on a
/// 1920 × 1080 one, beside Chroma key and beside no effect: as it comes,
/// and with the edge softened and shrunk — two hundred frames drawn one
/// after another, the time each took all told (the mixer's own work and
/// the GPU's). A measurement, run by hand (`-- --ignored --nocapture`).
#[test]
#[ignore = "a measurement"]
fn cost_of_the_key_on_a_4k_layer() {
    let Some(ctx) = headless_gpu() else { return };
    for (w, h) in [(3840, 2160), (1920, 1080)] {
        cost_at(&ctx, w, h);
    }
}

fn cost_at(ctx: &GpuContext, w: u32, h: u32) {
    let small = plate(GREEN_LIT, GREEN_DIM, 0.35, 0.25);
    let picture = image::imageops::resize(&small.picture, w, h, image::imageops::FilterType::Nearest);
    let screen = small.screen;
    let cases: Vec<(&str, &str, Set)> = vec![
        ("no effect", "", Box::new(|_| {})),
        ("chroma key", "chroma_key", Box::new(move |p| p.set_color("target_color", screen))),
        ("green screen, as it comes", "green_screen", Box::new(move |p| p.set_color("screen_color", screen))),
        (
            "green screen, edge softened a pixel",
            "green_screen",
            Box::new(move |p| {
                p.set_color("screen_color", screen);
                p.set_float("soften", 0.5);
            }),
        ),
        (
            "green screen, edge shrunk and softened three pixels",
            "green_screen",
            Box::new(move |p| {
                p.set_color("screen_color", screen);
                p.set_float("shrink", 1.0);
                p.set_float("soften", 2.0);
            }),
        ),
    ];
    for (name, shader, set) in cases {
        let mut mixer = Mixer::new(ctx, w, h).expect("mixer");
        mixer.set_tonemap_mode(&ctx.queue, TonemapMode::Bypass);
        let mut deck = Deck::new_from_pixels(ctx, &picture, "plate".into(), "", w, h).expect("plate");
        if !shader.is_empty() {
            let shader = ISFShader::from_file(
                Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("shaders/{shader}.fs")),
            )
            .expect("the shader");
            let mut effect = Effect::new(ctx, shader).expect("the effect");
            set(&mut effect.params);
            // A camera's picture changes every frame: the effect runs each.
            deck.add_effect(effect);
        }
        mixer.channel_mut(0).unwrap().add_deck(deck);
        let audio = AudioData::default();
        let audio_values = AudioValues {
            sources: std::collections::HashMap::default(),
        };
        let analyzer_values = AnalyzerValues::default();
        let wait = || {
            ctx.device
                .poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: None,
                })
                .ok();
        };
        let mut frame = |n: u32| {
            let inputs = varda::mixer::FrameInputs {
                audio_data: &audio,
                audio_values: &audio_values,
                analyzer_values: &analyzer_values,
                beat_time: None,
                transport: None,
                free_run_time: Some(n as f32 / 60.0),
            };
            mixer.render(ctx, &inputs, 60, &[]).expect("render");
        };
        for n in 0..20 {
            frame(n);
        }
        wait();
        let frames = 200;
        let started = std::time::Instant::now();
        for n in 0..frames {
            frame(20 + n);
        }
        wait();
        let ms = started.elapsed().as_secs_f64() * 1000.0 / f64::from(frames);
        println!("{w} x {h}, {name}: {ms:.3} ms a frame");
    }
}
