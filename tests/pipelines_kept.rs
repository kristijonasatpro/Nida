//! A shader's pipeline is compiled once on a device and used again. Making
//! it is what adding an input or an effect costs — the show waiting, when
//! it is added while the show runs — and Crop and Transform are on every
//! layer: the second layer, and every one after, takes theirs as they are.
//! What two uses of a shader do not share is their settings.

use std::path::Path;
use std::sync::mpsc;

use varda::{
    audio::AudioData,
    deck::{Deck, Effect},
    isf::ISFShader,
    mixer::Mixer,
    modulation::{AnalyzerValues, AudioValues},
    renderer::context::GpuContext,
    renderer::pipeline::UnifiedPipeline,
    renderer::tonemap::TonemapMode,
};

mod common;
use common::headless_gpu;

const W: u32 = 160;
const H: u32 = 90;

fn shader(name: &str) -> ISFShader {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("shaders/{name}.fs"));
    ISFShader::from_file(file).unwrap_or_else(|e| panic!("{name}.fs: {e:#}"))
}

/// A Crop with `settings`.
fn crop(ctx: &GpuContext, settings: &[(&str, f32)]) -> Effect {
    let mut crop = Effect::new(ctx, shader("crop")).expect("crop");
    for (name, value) in settings {
        crop.params.set_float(name, *value);
    }
    crop
}

/// White through `effects`; the first channel's composite, one byte of red
/// per pixel (255 white: kept; 0: cropped away).
fn white_through(ctx: &GpuContext, effects: Vec<Effect>) -> Vec<u8> {
    let mut mixer = Mixer::new(ctx, W, H).expect("mixer");
    mixer.set_tonemap_mode(&ctx.queue, TonemapMode::Bypass);
    let mut deck = Deck::new_solid_color(ctx, [1.0, 1.0, 1.0, 1.0], W, H).expect("white");
    for effect in effects {
        deck.add_effect(effect);
    }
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
    red_channel(ctx, &mixer.channels()[0].composite_texture)
}

fn red_channel(ctx: &GpuContext, texture: &wgpu::Texture) -> Vec<u8> {
    let unpadded = W * 8;
    let padded =
        unpadded.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let buffer = ctx.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: u64::from(padded * H),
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
                rows_per_image: Some(H),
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
    let mut out = Vec::with_capacity((W * H) as usize);
    for row in 0..H {
        for col in 0..W {
            let at = (row * padded + col * 8) as usize;
            let red = half::f16::from_le_bytes([data[at], data[at + 1]]).to_f32();
            out.push((red.clamp(0.0, 1.0) * 255.0).round() as u8);
        }
    }
    out
}

/// Of the row across the middle, each quarter of the picture's width:
/// whether it is white all through (1), not at all (0), or neither (2).
fn quarters(pixels: &[u8]) -> [u8; 4] {
    let row = &pixels[(H / 2 * W) as usize..((H / 2 + 1) * W) as usize];
    let quarter = (W / 4) as usize;
    let mut white = [0; 4];
    for (n, all) in white.iter_mut().enumerate() {
        let part = &row[n * quarter..(n + 1) * quarter];
        *all = match part.iter().filter(|&&v| v > 127).count() {
            0 => 0,
            every if every == quarter => 1,
            _ => 2,
        };
    }
    white
}

/// A shader used again on a device is not compiled again — an effect's, a
/// generator's — while another shader is, once; and another device compiles
/// its own.
#[test]
fn a_shader_used_again_is_not_compiled_again() {
    let Some(ctx) = headless_gpu() else {
        return;
    };
    let compiled = || ctx.pipelines.compiled();
    let before = compiled();
    let _crop = Effect::new(&ctx, shader("crop")).expect("crop");
    assert_eq!(compiled(), before + 1, "the first use compiles it");
    let _again = Effect::new(&ctx, shader("crop")).expect("crop");
    let _third = Effect::new(&ctx, shader("crop")).expect("crop");
    assert_eq!(compiled(), before + 1, "used again: taken as it is");

    let _transform = Effect::new(&ctx, shader("transform")).expect("transform");
    assert_eq!(compiled(), before + 2, "another shader is its own");
    let _again = Effect::new(&ctx, shader("transform")).expect("transform");
    assert_eq!(compiled(), before + 2);

    // A frame: a filter with passes of its own.
    let _frame = Effect::new(&ctx, shader("frame_neon_two")).expect("a frame");
    let _again = Effect::new(&ctx, shader("frame_neon_two")).expect("a frame");
    assert_eq!(compiled(), before + 3);

    // A generator, as an input: by size too it is the same pipeline.
    let _look = Deck::new(&ctx, shader("broadcast_aurora"), W, H).expect("a background");
    let after_one = compiled();
    assert_eq!(after_one, before + 4);
    let _again = Deck::new(&ctx, shader("broadcast_aurora"), W * 2, H * 2).expect("again");
    assert_eq!(compiled(), after_one);

    // Each device compiles for itself.
    let Some(other) = headless_gpu() else {
        return;
    };
    let before_other = other.pipelines.compiled();
    let _crop = Effect::new(&other, shader("crop")).expect("crop");
    assert_eq!(other.pipelines.compiled(), before_other + 1);
    assert_eq!(compiled(), after_one, "and not for the other");
}

/// Two uses of one shader keep their own settings, though the pipeline is
/// one: in one layer's chain, and the second use on a device drawn as a
/// first use on a device of its own is.
#[test]
fn two_uses_of_a_shader_keep_their_own_settings() {
    let Some(ctx) = headless_gpu() else {
        return;
    };
    // Each alone, on this device: its left quarter off; its right half off.
    let left_off = white_through(&ctx, vec![crop(&ctx, &[("crop_left", 0.25)])]);
    assert_eq!(quarters(&left_off), [0, 1, 1, 1]);
    let right_off = white_through(&ctx, vec![crop(&ctx, &[("crop_right", 0.5)])]);
    assert_eq!(quarters(&right_off), [1, 1, 0, 0]);

    // Both in one chain: what both keep.
    let both = white_through(
        &ctx,
        vec![
            crop(&ctx, &[("crop_left", 0.25)]),
            crop(&ctx, &[("crop_right", 0.5)]),
        ],
    );
    assert_eq!(quarters(&both), [0, 1, 0, 0]);

    // And as on a device that has not compiled it before, to the pixel.
    let Some(fresh) = headless_gpu() else {
        return;
    };
    let first_use = white_through(&fresh, vec![crop(&fresh, &[("crop_right", 0.5)])]);
    assert_eq!(first_use, right_off);
}

/// Crop's pipeline for `ctx`, as an effect asks for it.
fn crop_pipeline(ctx: &GpuContext, has_input_image: bool) -> anyhow::Result<UnifiedPipeline> {
    let crop = shader("crop");
    let spirv = varda::isf::compile_glsl_to_spirv(&crop.fragment_source, &crop.name())?;
    UnifiedPipeline::kept(ctx, &spirv, ctx.compositing_format, has_input_image, 0, 0, 0)
}

/// What two uses of a shader have in common is what the GPU compiled — the
/// pipeline and its layout — and no more: each has uniforms, a sampler and
/// default settings of its own.
#[test]
fn two_uses_share_what_is_compiled_and_no_more() {
    let Some(ctx) = headless_gpu() else {
        return;
    };
    let (one, other) = (
        crop_pipeline(&ctx, true).expect("crop"),
        crop_pipeline(&ctx, true).expect("crop"),
    );
    assert!(one.pipeline == other.pipeline, "one pipeline");
    assert!(one.bind_group_layout == other.bind_group_layout, "one layout");
    assert!(one.uniform_buffer != other.uniform_buffer, "its own uniforms");
    assert!(one.sampler.is_some() && one.sampler != other.sampler, "its own sampler");
    assert!(
        one.default_user_params_buffer != other.default_user_params_buffer,
        "its own default settings"
    );
    // And made without being kept, all of it is its own.
    let crop = shader("crop");
    let spirv = varda::isf::compile_glsl_to_spirv(&crop.fragment_source, &crop.name()).unwrap();
    let alone = UnifiedPipeline::new(&ctx.device, &spirv, ctx.compositing_format, true, 0, 0, 0)
        .expect("crop");
    assert_ne!(alone.pipeline, one.pipeline);
}

/// A pipeline the GPU will not have is an error where it is asked for —
/// not one handed on to be drawn with — and is not kept: asked for again
/// it is compiled again. It is no fault of what the show is drawing, and
/// the shader asked for as it is made is not mistaken for it.
#[test]
fn a_pipeline_the_gpu_will_not_have_is_an_error_and_not_kept() {
    let Some(ctx) = headless_gpu() else {
        return;
    };
    let (faults, compiled) = (ctx.errors.fault_count(), ctx.pipelines.compiled());
    // Crop reads its input picture: with none in the layout it is refused.
    let refused = crop_pipeline(&ctx, false).err().expect("refused");
    assert!(
        format!("{refused:#}").contains("The GPU would not have"),
        "{refused:#}"
    );
    assert_eq!(ctx.pipelines.compiled(), compiled + 1);
    assert!(crop_pipeline(&ctx, false).is_err());
    assert_eq!(ctx.pipelines.compiled(), compiled + 2, "not kept: compiled again");
    assert_eq!(ctx.errors.fault_count(), faults, "said where it is asked for");

    crop_pipeline(&ctx, true).expect("as it is made");
    crop_pipeline(&ctx, true).expect("and again");
    assert_eq!(ctx.pipelines.compiled(), compiled + 3);
    // The device is as good as before: Crop draws.
    let left_off = white_through(&ctx, vec![crop(&ctx, &[("crop_left", 0.25)])]);
    assert_eq!(quarters(&left_off), [0, 1, 1, 1]);
    assert_eq!(ctx.errors.fault_count(), faults);
}

/// The library's shaders, as the registry has them: its filters, and its
/// generators.
fn library() -> (Vec<ISFShader>, Vec<ISFShader>) {
    let mut registry = varda::registry::ShaderRegistry::new();
    registry
        .add_library_path(Path::new(env!("CARGO_MANIFEST_DIR")).join("shaders"))
        .expect("shaders");
    registry.scan().expect("scan");
    let own = |shaders: Vec<&ISFShader>| shaders.into_iter().cloned().collect::<Vec<_>>();
    (own(registry.filters()), own(registry.generators()))
}

/// Compiled ahead, a shader is not compiled when the show asks for it:
/// every filter of the library as an effect, every generator as an input —
/// but a compute shader, which is made another way and left. Compiling
/// ahead puts nothing on the show, and compiles nothing twice.
#[test]
fn a_shader_compiled_ahead_is_not_compiled_when_asked_for() {
    use varda::deck::warm::warm_now;
    let Some(ctx) = headless_gpu() else {
        return;
    };
    let (filters, generators) = library();
    assert!(filters.len() > 50, "{} filters", filters.len());
    assert!(generators.len() > 30, "{} generators", generators.len());
    let compute = generators.iter().filter(|s| s.metadata.is_compute()).count();
    let asked_for = filters.len() + generators.len() - compute;
    let faults = ctx.errors.fault_count();
    let warmed = warm_now(&ctx, &filters, &generators, std::time::Duration::ZERO);
    println!(
        "{warmed:?} of {} filters and {} generators, {compute} of them compute shaders",
        filters.len(),
        generators.len()
    );
    assert!(warmed.failed.is_empty(), "{:?}", warmed.failed);
    assert_eq!(warmed.left, compute);
    assert_eq!(warmed.made + warmed.there, asked_for);
    assert_eq!(ctx.pipelines.compiled(), warmed.made);
    assert_eq!(ctx.errors.fault_count(), faults, "no GPU fault left for the show");

    for shader in &filters {
        Effect::new(&ctx, shader.clone()).expect("an effect");
    }
    for shader in generators.iter().filter(|s| !s.metadata.is_compute()) {
        Deck::new(&ctx, shader.clone(), W, H).expect("an input");
    }
    assert_eq!(ctx.pipelines.compiled(), warmed.made, "none compiled again");
    assert_eq!(ctx.errors.fault_count(), faults);

    let again = warm_now(&ctx, &filters, &generators, std::time::Duration::ZERO);
    assert_eq!((again.made, again.there, again.left), (0, asked_for, compute));
    assert_eq!(
        ctx.pipelines.compiled(),
        warmed.made,
        "compiled again to find it there already"
    );
}

/// Compiling ahead stops when told — Nida quitting: asked before each
/// shader, a compute shader too, and the shaders not reached are left as
/// they are, none of them compiled, none said to have failed.
#[test]
fn compiling_ahead_stops_when_told() {
    use varda::deck::warm::warm_until;
    let Some(ctx) = headless_gpu() else {
        return;
    };
    let filters = [shader("invert"), shader("vignette"), shader("polkadot")];
    let compute = Path::new(env!("CARGO_MANIFEST_DIR")).join("shaders/compute_gradient.comp");
    let compute = ISFShader::from_file(compute).expect("compute_gradient.comp");
    assert!(compute.metadata.is_compute());
    let generators = [compute, shader("rings"), shader("plasma")];
    // Told to stop as the sixth is come to: the compute shader was left
    // for what it is, Plasma for the stop.
    let asked = std::cell::Cell::new(0);
    let stop = || {
        asked.set(asked.get() + 1);
        asked.get() > 5
    };
    let before = ctx.pipelines.compiled();
    let warmed = warm_until(&ctx, &filters, &generators, std::time::Duration::ZERO, &stop);
    assert_eq!(asked.get(), 6, "asked before each shader");
    assert_eq!(warmed.made + warmed.there, 4, "{warmed:?}");
    assert_eq!(warmed.left, 2, "{warmed:?}");
    assert!(warmed.failed.is_empty(), "{:?}", warmed.failed);
    assert_eq!(ctx.pipelines.compiled(), before + warmed.made, "none compiled after");
    // Plasma was not: it is compiled when asked for.
    Deck::new(&ctx, shader("plasma"), W, H).expect("an input");
    assert_eq!(ctx.pipelines.compiled(), before + warmed.made + 1);
}

/// A shader that could not be compiled as compiling ahead was told to stop
/// — refused, Nida quitting — is left, not said to have failed.
#[test]
fn a_shader_cut_short_by_the_stop_is_left_not_failed() {
    use varda::deck::warm::{warm_until, Warmed};
    let Some(ctx) = headless_gpu() else {
        return;
    };
    // A shader that cannot be had (as in the test below).
    let dir = tempfile::tempdir().unwrap();
    let reads_what_it_has_not = SHOWS_ITS_PICTURE.replace(
        ",\n    \"IMPORTED\": { \"art\": { \"PATH\": \"art.png\" } }",
        "",
    );
    assert!(!reads_what_it_has_not.contains("IMPORTED"));
    std::fs::write(dir.path().join("frame_hud.fs"), reads_what_it_has_not).unwrap();
    let broken = ISFShader::from_file(dir.path().join("frame_hud.fs")).expect("frame_hud.fs");
    // Not stopped as it is come to; stopped by the time it could not be.
    let asked = std::cell::Cell::new(0);
    let stop = || {
        asked.set(asked.get() + 1);
        asked.get() > 1
    };
    let warmed = warm_until(
        &ctx,
        std::slice::from_ref(&broken),
        &[],
        std::time::Duration::ZERO,
        &stop,
    );
    let left = Warmed {
        left: 1,
        ..Warmed::default()
    };
    assert_eq!(warmed, left);
    assert_eq!(asked.get(), 2);
}

/// A shader the GPU will not have, compiled ahead, is nothing to the show:
/// no fault is put on what the show is drawing meanwhile, and its pipeline
/// is not kept — asked for, it is compiled again and refused there.
#[test]
fn a_shader_the_gpu_will_not_have_compiled_ahead_is_not_the_shows() {
    use varda::deck::warm::{warm_now, Warmed};
    let Some(ctx) = headless_gpu() else {
        return;
    };
    // A shader that reads a picture it does not import: it asks for a
    // texture the effect then has not got.
    let dir = tempfile::tempdir().unwrap();
    let reads_what_it_has_not = SHOWS_ITS_PICTURE.replace(
        ",\n    \"IMPORTED\": { \"art\": { \"PATH\": \"art.png\" } }",
        "",
    );
    assert!(!reads_what_it_has_not.contains("IMPORTED"));
    std::fs::write(dir.path().join("frame_hud.fs"), reads_what_it_has_not).unwrap();
    let broken = ISFShader::from_file(dir.path().join("frame_hud.fs")).expect("frame_hud.fs");

    let (faults, compiled) = (ctx.errors.fault_count(), ctx.pipelines.compiled());
    let warmed = warm_now(
        &ctx,
        std::slice::from_ref(&broken),
        &[],
        std::time::Duration::ZERO,
    );
    let none = Warmed {
        failed: vec!["frame_hud".into()],
        ..Warmed::default()
    };
    assert_eq!(warmed, none);
    assert_eq!(ctx.errors.fault_count(), faults, "not put on the show");
    assert_eq!(ctx.pipelines.compiled(), compiled + 1, "compiled, for nothing");

    // Asked for by the show: compiled again — not taken as it was refused —
    // and said there, an error of the effect's making.
    let asked = Effect::new(&ctx, broken).err().expect("refused");
    assert!(format!("{asked:#}").contains("The GPU would not have"), "{asked:#}");
    assert_eq!(ctx.pipelines.compiled(), compiled + 2);
    assert_eq!(ctx.errors.fault_count(), faults);
}

/// A filter that draws its imported picture — `art.png`, beside it — over
/// the whole of what it is put on.
const SHOWS_ITS_PICTURE: &str = r#"/*{
    "DESCRIPTION": "Its imported picture, whole",
    "ISFVSN": "2.0",
    "CATEGORIES": ["Filter"],
    "INPUTS": [
        { "NAME": "inputImage", "TYPE": "image" },
        { "NAME": "amount", "TYPE": "float", "DEFAULT": 1.0, "MIN": 0.0, "MAX": 1.0 }
    ],
    "IMPORTED": { "art": { "PATH": "art.png" } }
}*/

#version 450

layout(location = 0) out vec4 fragColor;
layout(location = 0) in vec2 uv;

layout(set = 0, binding = 0) uniform ISFUniforms {
    float TIME;
    float TIMEDELTA;
    uint FRAMEINDEX;
    int PASSINDEX;
    vec2 RENDERSIZE;
    float audio_level;
    float audio_bass;
    float audio_mid;
    float audio_treble;
    float audio_bpm;
    float audio_beat_phase;
    vec4 DATE;
    float PHASE_TIME_0;
    float PHASE_TIME_1;
    float PHASE_TIME_2;
    float PHASE_TIME_3;
};

layout(set = 0, binding = 1) uniform sampler texSampler;
layout(set = 0, binding = 2) uniform texture2D inputImage;
layout(set = 0, binding = 3) uniform texture2D art;

layout(set = 0, binding = 4) uniform UserParams {
    float amount;
};

void main() {
    vec4 under = texture(sampler2D(inputImage, texSampler), uv);
    vec4 picture = texture(sampler2D(art, texSampler), uv);
    fragColor = vec4(mix(under.rgb, picture.rgb, amount), 1.0);
}
"#;

/// `art.png` in `folder`, `width` by `height` of one colour, and changed
/// later than the one there before (a file written twice in a moment is
/// not left to the clock to tell apart).
fn paint(folder: &Path, width: u32, height: u32, colour: [u8; 4]) {
    paint_as(folder, "art.png", width, height, colour);
}

fn paint_as(folder: &Path, name: &str, width: u32, height: u32, colour: [u8; 4]) {
    static LATER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let path = folder.join(name);
    image::RgbaImage::from_pixel(width, height, image::Rgba(colour))
        .save(&path)
        .expect("the picture");
    let later = LATER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .expect("the picture")
        .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(10 * later))
        .expect("its time");
}

/// The filter that shows its picture, from `folder`.
fn shows_its_picture(folder: &Path) -> ISFShader {
    let file = folder.join("shows_its_picture.fs");
    std::fs::write(&file, SHOWS_ITS_PICTURE).expect("the shader");
    ISFShader::from_file(file).expect("the shader")
}

const WHITE: [u8; 4] = [255; 4];
const BLACK: [u8; 4] = [0, 0, 0, 255];

/// A shader's imported picture is read from its file once on a device: a
/// frame picked again takes its art as it is on the GPU — and so does
/// another shader that imports the same file — while another device reads
/// its own.
#[test]
fn a_picture_imported_again_is_not_read_again() {
    let Some(ctx) = headless_gpu() else {
        return;
    };
    assert_eq!(ctx.pictures.read(), 0);
    Effect::new(&ctx, shader("frame_hud")).expect("the frame");
    assert_eq!(ctx.pictures.read(), 1, "its art");
    Effect::new(&ctx, shader("frame_hud")).expect("the frame again");
    assert_eq!(ctx.pictures.read(), 1, "taken as it is on the GPU");
    assert_eq!(ctx.pictures.holding().0, 1);

    // The font atlases are fifteen files that two shaders import.
    Effect::new(&ctx, shader("ascii_art")).expect("ascii_art");
    assert_eq!(ctx.pictures.read(), 16);
    Deck::new(&ctx, shader("char_cycle"), W, H).expect("char_cycle");
    assert_eq!(ctx.pictures.read(), 16, "the same files");
    assert_eq!(ctx.pictures.holding().0, 16);

    let Some(other) = headless_gpu() else {
        return;
    };
    Effect::new(&other, shader("frame_hud")).expect("on another device");
    assert_eq!(other.pictures.read(), 1);
    assert_eq!(ctx.pictures.read(), 16);
}

/// Two uses of a picture draw the one picture; and the picture is the
/// file's as it stands — changed on disk it is read again for the next
/// use, while the uses made before go on drawing the one they took.
#[test]
fn a_picture_changed_on_disk_is_read_again() {
    let Some(ctx) = headless_gpu() else {
        return;
    };
    let folder = tempfile::tempdir().expect("a folder");
    let shader = shows_its_picture(folder.path());
    paint(folder.path(), 4, 4, BLACK);
    let black = Effect::new(&ctx, shader.clone()).expect("black");
    let black_again = Effect::new(&ctx, shader.clone()).expect("black again");
    assert_eq!(ctx.pictures.read(), 1);

    paint(folder.path(), 4, 4, WHITE);
    let white = Effect::new(&ctx, shader.clone()).expect("white");
    assert_eq!(ctx.pictures.read(), 2, "the file changed: read again");
    let white_again = Effect::new(&ctx, shader).expect("white again");
    assert_eq!(ctx.pictures.read(), 2);

    // Each draws the picture it took.
    for (effect, seen) in [(black, 0), (black_again, 0), (white, 1), (white_again, 1)] {
        assert_eq!(quarters(&white_through(&ctx, vec![effect])), [seen; 4]);
    }
    // And it is the picture that was seen, not what the filter is put on:
    // with none of the picture mixed in, a half-cropped white shows.
    let under = {
        let mut none_of_it = Effect::new(&ctx, shows_its_picture(folder.path())).expect("one more");
        none_of_it.params.set_float("amount", 0.0);
        white_through(&ctx, vec![crop(&ctx, &[("crop_left", 0.5)]), none_of_it])
    };
    assert_eq!(quarters(&under), [0, 0, 1, 1]);
    assert_eq!(ctx.pictures.read(), 2);
}

/// A picture the GPU will not take — taller than its textures go — is an
/// error where the shader is asked for, each time it is, with what the GPU
/// said; it is not kept, and no fault is left for whatever the show is
/// drawing. A picture it takes, put at the same path, is then taken.
#[test]
fn a_picture_the_gpu_will_not_take_is_an_error_and_not_kept() {
    let Some(ctx) = headless_gpu() else {
        return;
    };
    let folder = tempfile::tempdir().expect("a folder");
    let shader = shows_its_picture(folder.path());
    let too_tall = ctx.device.limits().max_texture_dimension_2d + 1;
    paint(folder.path(), 1, too_tall, WHITE);
    let faults = ctx.errors.fault_count();
    for attempt in 1..=2 {
        let refused = Effect::new(&ctx, shader.clone()).err().expect("refused");
        let said = format!("{refused:#}");
        assert!(said.contains("The GPU would not take"), "{said}");
        assert!(said.contains("art.png"), "{said}");
        assert_eq!(ctx.pictures.read(), attempt, "read again: it was not kept");
    }
    assert_eq!(ctx.pictures.holding(), (0, 0));
    assert_eq!(ctx.errors.fault_count(), faults, "said where it is asked for");

    paint(folder.path(), 4, 4, BLACK);
    let taken = Effect::new(&ctx, shader).expect("a picture it takes");
    assert_eq!(quarters(&white_through(&ctx, vec![taken])), [0; 4]);
    assert_eq!(ctx.pictures.holding(), (1, 64));
    assert_eq!(ctx.errors.fault_count(), faults);
}

/// The picture a shader draws is the one it names. Of two it imports, the
/// first refused by the GPU is not made up for by the second: left out,
/// the second would be bound in its place, and this shader — which reads
/// the first alone, and no setting — would draw the wrong one unasked.
#[test]
fn a_refused_picture_is_not_stood_in_for_by_the_next() {
    let Some(ctx) = headless_gpu() else {
        return;
    };
    let folder = tempfile::tempdir().expect("a folder");
    let draws_the_first = SHOWS_ITS_PICTURE
        .replace(
            r#""IMPORTED": { "art": { "PATH": "art.png" } }"#,
            r#""IMPORTED": { "art": { "PATH": "art.png" }, "more": { "PATH": "more.png" } }"#,
        )
        .replace(
            "layout(set = 0, binding = 4) uniform UserParams {",
            "layout(set = 0, binding = 4) uniform texture2D more;\n\n\
             layout(set = 0, binding = 5) uniform UserParams {",
        )
        .replace(
            "    vec4 under = texture(sampler2D(inputImage, texSampler), uv);\n",
            "",
        )
        .replace(
            "vec4(mix(under.rgb, picture.rgb, amount), 1.0)",
            "vec4(picture.rgb, 1.0)",
        );
    assert!(draws_the_first.contains("binding = 5) uniform UserParams"));
    assert!(!draws_the_first.contains("under") && !draws_the_first.contains("amount)"));
    let file = folder.path().join("draws_the_first.fs");
    std::fs::write(&file, draws_the_first).expect("the shader");
    let shader = ISFShader::from_file(file).expect("the shader");
    let imports = shader.metadata.imported.as_ref().map_or(0, std::collections::HashMap::len);
    assert_eq!(imports, 2, "two pictures imported");
    let faults = ctx.errors.fault_count();

    // Both taken: the first is drawn (white), not the second (black).
    paint(folder.path(), 4, 4, WHITE);
    paint_as(folder.path(), "more.png", 4, 4, BLACK);
    let both = Effect::new(&ctx, shader.clone()).expect("both pictures");
    assert_eq!(quarters(&white_through(&ctx, vec![both])), [1; 4]);

    // The first refused: an error, not the second drawn for it.
    let too_tall = ctx.device.limits().max_texture_dimension_2d + 1;
    paint(folder.path(), 1, too_tall, WHITE);
    let refused = Effect::new(&ctx, shader).err().expect("refused");
    let said = format!("{refused:#}");
    assert!(said.contains("The GPU would not take"), "{said}");
    assert!(said.contains("art.png"), "{said}");
    assert_eq!(ctx.errors.fault_count(), faults);
}

/// A picture that cannot be read — its file not there, or not a picture —
/// is an error where the shader is asked for, with the file's name; it is
/// not left out, the next picture drawn in its place. Nothing is compiled
/// ahead for such a shader, and none of it is a fault of the show's.
#[test]
fn a_picture_that_cannot_be_read_is_an_error_and_not_left_out() {
    let Some(ctx) = headless_gpu() else {
        return;
    };
    let folder = tempfile::tempdir().expect("a folder");
    // Two pictures; the shader draws the first alone.
    let draws_the_first = SHOWS_ITS_PICTURE
        .replace(
            r#""IMPORTED": { "art": { "PATH": "art.png" } }"#,
            r#""IMPORTED": { "art": { "PATH": "art.png" }, "more": { "PATH": "more.png" } }"#,
        )
        .replace(
            "layout(set = 0, binding = 4) uniform UserParams {",
            "layout(set = 0, binding = 4) uniform texture2D more;\n\n\
             layout(set = 0, binding = 5) uniform UserParams {",
        )
        .replace(
            "    vec4 under = texture(sampler2D(inputImage, texSampler), uv);\n",
            "",
        )
        .replace(
            "vec4(mix(under.rgb, picture.rgb, amount), 1.0)",
            "vec4(picture.rgb, 1.0)",
        );
    assert!(draws_the_first.contains("binding = 5) uniform UserParams"));
    let file = folder.path().join("draws_the_first.fs");
    std::fs::write(&file, draws_the_first).expect("the shader");
    let shader = ISFShader::from_file(file).expect("the shader");
    let (faults, compiled) = (ctx.errors.fault_count(), ctx.pipelines.compiled());

    // The second is there (black); the first is not there at all, then is
    // a file that is no picture.
    paint_as(folder.path(), "more.png", 4, 4, BLACK);
    for no_picture in [None, Some("not a picture")] {
        if let Some(text) = no_picture {
            std::fs::write(folder.path().join("art.png"), text).expect("a file");
        }
        let refused = Effect::new(&ctx, shader.clone()).err().expect("made without its picture");
        let said = format!("{refused:#}");
        assert!(said.contains("could not be read"), "{said}");
        assert!(said.contains("art.png"), "{said}");
    }
    // Not there: nothing is compiled ahead for a shader that cannot be made.
    std::fs::remove_file(folder.path().join("art.png")).expect("gone");
    let ahead = Effect::compile_ahead(&ctx, &shader).expect_err("compiled ahead");
    assert!(format!("{ahead:#}").contains("art.png"), "{ahead:#}");
    assert_eq!(ctx.pipelines.compiled(), compiled, "a pipeline compiled for it");
    assert_eq!(ctx.errors.fault_count(), faults);

    // Both there: made, and the first drawn (white).
    paint(folder.path(), 4, 4, WHITE);
    let both = Effect::new(&ctx, shader.clone()).expect("both pictures");
    assert_eq!(quarters(&white_through(&ctx, vec![both])), [1; 4]);
    assert!(Effect::compile_ahead(&ctx, &shader).is_ok());

    // A picture that names no file is none either.
    let names_no_file = folder.path().join("names_no_file.fs");
    let text = SHOWS_ITS_PICTURE.replace(r#"{ "PATH": "art.png" }"#, "{}");
    assert!(text.contains(r#""IMPORTED": { "art": {} }"#));
    std::fs::write(&names_no_file, text).expect("the shader");
    let shader = ISFShader::from_file(names_no_file).expect("the shader");
    let refused = Effect::new(&ctx, shader.clone()).err().expect("made without its picture");
    assert!(format!("{refused:#}").contains("names no file"), "{refused:#}");
    assert!(Effect::compile_ahead(&ctx, &shader).is_err());
    assert_eq!(ctx.errors.fault_count(), faults);
}

/// What compiling the whole library ahead takes — a measurement, run by
/// hand: `cargo test --release --test pipelines_kept -- --ignored --nocapture`
#[test]
#[ignore = "a measurement, run by hand"]
fn cost_of_compiling_the_library_ahead() {
    use varda::deck::warm::warm_now;
    let Some(ctx) = headless_gpu() else {
        return;
    };
    let (filters, generators) = library();
    let at = std::time::Instant::now();
    let warmed = warm_now(&ctx, &filters, &generators, std::time::Duration::ZERO);
    println!(
        "the library compiled ahead: {warmed:?} of {} filters and {} generators in {:.2} s",
        filters.len(),
        generators.len(),
        at.elapsed().as_secs_f64()
    );
}

/// What making an effect costs the first time on a device and again — a
/// measurement, run by hand:
/// `cargo test --release --test pipelines_kept -- --ignored --nocapture`
#[test]
#[ignore = "a measurement, run by hand"]
fn cost_of_making_an_effect_again() {
    let Some(ctx) = headless_gpu() else {
        return;
    };
    let ms = |since: std::time::Instant| since.elapsed().as_secs_f64() * 1000.0;
    let mut names = vec!["crop".to_string(), "transform".to_string()];
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("shaders");
    let mut frames: Vec<String> = std::fs::read_dir(dir)
        .expect("shaders")
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter_map(|file| file.strip_suffix(".fs").map(str::to_owned))
        .filter(|name| name.starts_with("frame_"))
        .collect();
    frames.sort();
    names.extend(frames);
    for name in names {
        let at = std::time::Instant::now();
        let first = Effect::new(&ctx, shader(&name)).expect("an effect");
        let first_ms = ms(at);
        let at = std::time::Instant::now();
        let again = Effect::new(&ctx, shader(&name)).expect("an effect");
        let again_ms = ms(at);
        println!("{name}: made in {first_ms:.1} ms, again in {again_ms:.1} ms");
        drop((first, again));
    }
    let at = std::time::Instant::now();
    let look = Deck::new(&ctx, shader("broadcast_fibres"), 3840, 2160).expect("a background");
    let first_ms = ms(at);
    let at = std::time::Instant::now();
    let again = Deck::new(&ctx, shader("broadcast_fibres"), 3840, 2160).expect("a background");
    println!(
        "broadcast_fibres as an input at 3840x2160: made in {first_ms:.1} ms, again in {:.1} ms",
        ms(at)
    );
    drop((look, again));
}
