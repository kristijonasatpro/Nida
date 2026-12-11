//! A layer's own mask (Input Settings → Mask): a shape cut out of the
//! layer, so what is under it shows through — or, inverted, only the shape
//! kept — its edge feathered without darkening; carried by one effect, kept
//! last in the layer's chain.

use std::sync::mpsc;

use varda::app::VardaApp;
use varda::engine::value::mask::{EffectMask, MaskShape, Placement, LAYER_MASK_EFFECT};
use varda::engine::{CommandResult, EffectTarget, EngineCommand};
use varda::mixer::MainSource;

mod common;

fn send_cmd(app: &mut VardaApp, cmd: EngineCommand) -> CommandResult {
    let tx = app.command_sender();
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    tx.send((cmd, Some(reply_tx))).unwrap();
    varda::testing::reply_of(app, reply_rx)
}

fn id(result: CommandResult) -> String {
    match result {
        CommandResult::OkWithId { uuid } => uuid,
        other => panic!("expected an id, got {other:?}"),
    }
}

fn f16(bits: u16) -> f32 {
    let exp = i32::from((bits >> 10) & 0x1f);
    let frac = f32::from(bits & 0x3ff);
    let mag = if exp == 0 {
        frac * 2f32.powi(-24)
    } else {
        (1.0 + frac / 1024.0) * 2f32.powi(exp - 15)
    };
    if bits >> 15 == 1 {
        -mag
    } else {
        mag
    }
}

/// Every pixel of an `Rgba16Float` texture, row by row.
fn frame_pixels(gpu: &varda::renderer::context::GpuContext, texture: &wgpu::Texture) -> Vec<[f32; 4]> {
    let (w, h) = (texture.width(), texture.height());
    let row = (w * 8).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: u64::from(row * h),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row),
                rows_per_image: Some(h),
            },
        },
        texture.size(),
    );
    gpu.submit(std::iter::once(encoder.finish()));
    let (tx, rx) = mpsc::channel();
    buffer.slice(..).map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    gpu.device
        .poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: None,
        })
        .ok();
    rx.recv().unwrap().unwrap();
    let data = buffer.slice(..).get_mapped_range().unwrap();
    let mut out = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        for x in 0..w {
            let at = (y * row + x * 8) as usize;
            out.push(std::array::from_fn(|c| {
                f16(u16::from_le_bytes([data[at + c * 2], data[at + c * 2 + 1]]))
            }));
        }
    }
    out
}

/// A show on Main with one input: blue under red. Its channel and the red
/// layer.
fn blue_under_red(app: &mut VardaApp) -> (String, String) {
    send_cmd(
        app,
        EngineCommand::SetMixMode {
            mode: varda::mixer::MixMode::Program,
        },
    );
    let state = app.build_engine_state();
    for deck in state.mixer.channels.iter().flat_map(|c| &c.decks) {
        send_cmd(
            app,
            EngineCommand::RemoveDeck {
                deck_uuid: deck.uuid.clone(),
            },
        );
    }
    let channel = app.build_engine_state().mixer.channels[0].uuid.clone();
    for color in [[0.0, 0.0, 1.0, 1.0], [1.0, 0.0, 0.0, 1.0]] {
        id(send_cmd(
            app,
            EngineCommand::AddSolidColorDeck {
                channel_uuid: channel.clone(),
                color,
            },
        ));
    }
    let red = app.build_engine_state().mixer.channels[0].decks[1].uuid.clone();
    send_cmd(
        app,
        EngineCommand::TakeToMain {
            source: MainSource::Channel(channel.clone()),
            fade: false,
        },
    );
    (channel, red)
}

fn ellipse(feather: f32, invert: bool) -> EffectMask {
    EffectMask {
        shape: MaskShape::Ellipse {
            x: 0.3,
            y: 0.3,
            width: 0.4,
            height: 0.4,
        },
        feather,
        invert,
        placed: None,
    }
}

/// The channel's picture, drawn twice so every pass has run.
fn picture(app: &mut VardaApp) -> (Vec<[f32; 4]>, u32, u32) {
    app.render_mixer_frame();
    app.render_mixer_frame();
    let texture = &app.mixer_ref().channels()[0].composite_texture;
    let (w, h) = (texture.width(), texture.height());
    (frame_pixels(app.gpu_context(), texture), w, h)
}

/// The names of the layer's effects, in order.
fn chain(app: &VardaApp, deck: &str) -> Vec<String> {
    app.build_engine_state()
        .mixer
        .channels
        .iter()
        .flat_map(|c| &c.decks)
        .find(|d| d.uuid == deck)
        .unwrap()
        .effects
        .iter()
        .map(|e| e.name.clone())
        .collect()
}

#[test]
fn a_layers_mask_cuts_a_hole_that_shows_what_is_under_it() {
    let Some(gpu) = common::headless_gpu() else {
        return;
    };
    let mut app = VardaApp::new(gpu, &varda::testing::headless_config()).unwrap();
    let (_, red) = blue_under_red(&mut app);
    let at = |pixels: &[[f32; 4]], w: u32, h: u32, x: f32, y: f32| {
        pixels[((y * h as f32) as u32 * w + (x * w as f32) as u32) as usize]
    };
    let (pixels, w, h) = picture(&mut app);
    assert!(at(&pixels, w, h, 0.5, 0.5)[0] > 0.95, "red all over at first");

    id(send_cmd(
        &mut app,
        EngineCommand::SetLayerMask {
            deck_uuid: red.clone(),
            mask: Some(ellipse(0.0, false)),
        },
    ));
    let (pixels, w, h) = picture(&mut app);
    let middle = at(&pixels, w, h, 0.5, 0.5);
    assert!(middle[2] > 0.95 && middle[0] < 0.05, "blue through the hole: {middle:?}");
    let corner = at(&pixels, w, h, 0.1, 0.1);
    assert!(corner[0] > 0.95 && corner[2] < 0.05, "red round it: {corner:?}");

    id(send_cmd(
        &mut app,
        EngineCommand::SetLayerMask {
            deck_uuid: red,
            mask: Some(ellipse(0.0, true)),
        },
    ));
    let (pixels, w, h) = picture(&mut app);
    let middle = at(&pixels, w, h, 0.5, 0.5);
    assert!(middle[0] > 0.95, "inverted, only the shape kept: {middle:?}");
    let corner = at(&pixels, w, h, 0.1, 0.1);
    assert!(corner[2] > 0.95 && corner[0] < 0.05, "blue round it: {corner:?}");
}

/// Set the layer's Transform: where its centre goes, how big it is, how far
/// it is turned, and whether it is mirrored left for right.
fn place(app: &mut VardaApp, deck: &str, pos: [f32; 2], scale: f32, rotation: f32, flip_x: bool) {
    use varda::params::ParamValue;
    let transform = app
        .build_engine_state()
        .mixer
        .channels
        .iter()
        .flat_map(|c| &c.decks)
        .find(|d| d.uuid == deck)
        .unwrap()
        .effects
        .iter()
        .find(|e| e.name == "transform")
        .expect("a layer has a Transform")
        .uuid
        .clone();
    for (name, value) in [
        ("pos_x", ParamValue::Float(pos[0])),
        ("pos_y", ParamValue::Float(pos[1])),
        ("scale", ParamValue::Float(scale)),
        ("rotation", ParamValue::Float(rotation)),
        ("flip_x", ParamValue::Bool(flip_x)),
    ] {
        send_cmd(
            app,
            EngineCommand::SetEffectParam {
                effect_uuid: transform.clone(),
                name: name.to_string(),
                value,
            },
        );
    }
}

/// What is at a point of the frame: 'r' the red layer, 'b' the blue under
/// it (a hole in the red, or the red not there).
fn seen(pixels: &[[f32; 4]], w: u32, h: u32, x: f32, y: f32) -> char {
    let pixel = pixels[((y * h as f32) as u32 * w + (x * w as f32) as u32) as usize];
    match (pixel[0] > 0.9, pixel[2] > 0.9) {
        (true, false) => 'r',
        (false, true) => 'b',
        _ => panic!("neither red nor blue at ({x}, {y}): {pixel:?}"),
    }
}

/// A mask is on the layer's picture: made smaller and put in a corner, the
/// layer takes its mask with it — the hole is where the picture's middle
/// went, as small as the picture, and the place where it was drawn is the
/// layer's again. (KJ, 9 Dec 2026: a mask drawn round a person on a green
/// screen stayed where it was when the layer was made small and moved.)
#[test]
fn a_mask_goes_with_its_layer_when_the_layer_is_moved_and_scaled() {
    let Some(gpu) = common::headless_gpu() else {
        return;
    };
    let mut app = VardaApp::new(gpu, &varda::testing::headless_config()).unwrap();
    let (_, red) = blue_under_red(&mut app);
    id(send_cmd(
        &mut app,
        EngineCommand::SetLayerMask {
            deck_uuid: red.clone(),
            mask: Some(ellipse(0.0, false)),
        },
    ));
    let (pixels, w, h) = picture(&mut app);
    assert_eq!(seen(&pixels, w, h, 0.5, 0.5), 'b', "the hole, in the middle as drawn");

    // Half the size, in the bottom right quarter: the picture's middle is at
    // (0.75, 0.75) now, and the hole — 0.4 wide before — 0.2 wide round it.
    place(&mut app, &red, [0.25, 0.25], 0.5, 0.0, false);
    let (pixels, w, h) = picture(&mut app);
    assert_eq!(seen(&pixels, w, h, 0.75, 0.75), 'b', "the hole went with the picture");
    assert_eq!(seen(&pixels, w, h, 0.83, 0.75), 'b', "inside it: 0.1 across from its middle");
    assert_eq!(seen(&pixels, w, h, 0.88, 0.75), 'r', "as small as the picture: red beyond 0.1");
    assert_eq!(seen(&pixels, w, h, 0.6, 0.6), 'r', "where it was drawn is the layer's again");
    assert_eq!(seen(&pixels, w, h, 0.55, 0.9), 'r');
    assert_eq!(seen(&pixels, w, h, 0.3, 0.3), 'b', "the layer is not there at all");

    // Back where it was: the hole too.
    place(&mut app, &red, [0.0, 0.0], 1.0, 0.0, false);
    let (pixels, w, h) = picture(&mut app);
    assert_eq!(seen(&pixels, w, h, 0.5, 0.5), 'b');
    assert_eq!(seen(&pixels, w, h, 0.75, 0.75), 'r');
}

/// A mask drawn on a layer that is already small and in a corner is where
/// it was drawn — and goes with the layer from there. One off the picture's
/// middle goes the other way when the layer is mirrored, and round with it
/// when it is turned.
#[test]
fn a_mask_drawn_on_a_placed_layer_is_where_it_was_drawn_and_goes_with_it() {
    let Some(gpu) = common::headless_gpu() else {
        return;
    };
    let mut app = VardaApp::new(gpu, &varda::testing::headless_config()).unwrap();
    let (_, red) = blue_under_red(&mut app);
    place(&mut app, &red, [0.25, 0.25], 0.5, 0.0, false);
    // Drawn as it is seen: a rectangle in the frame, in the left half of the
    // small picture (which fills 0.5–1.0 both ways).
    let drawn = EffectMask {
        shape: MaskShape::Rectangle {
            x: 0.55,
            y: 0.65,
            width: 0.15,
            height: 0.2,
        },
        feather: 0.0,
        invert: false,
        placed: None,
    };
    id(send_cmd(
        &mut app,
        EngineCommand::SetLayerMask {
            deck_uuid: red.clone(),
            mask: Some(drawn.clone()),
        },
    ));
    let (pixels, w, h) = picture(&mut app);
    assert_eq!(seen(&pixels, w, h, 0.62, 0.75), 'b', "where it was drawn");
    assert_eq!(seen(&pixels, w, h, 0.88, 0.75), 'r');
    // It is kept as it was drawn — not a number of it changed — with how
    // the layer was placed then; and the state says where the mask is in
    // the frame now: where it was drawn, the layer not moved since.
    let carrier = |app: &VardaApp| {
        app.build_engine_state()
            .mixer
            .channels
            .iter()
            .flat_map(|c| &c.decks)
            .find(|d| d.uuid == red)
            .unwrap()
            .effects
            .iter()
            .find(|e| e.name == LAYER_MASK_EFFECT)
            .unwrap()
            .clone()
    };
    let small = Placement {
        pos: [0.25, 0.25],
        scale: [0.5, 0.5],
        rotation: 0.0,
        flip: [false, false],
    };
    let kept = carrier(&app).mask.expect("the mask");
    assert_eq!(
        kept,
        EffectMask {
            placed: Some(vec![small]),
            ..drawn.clone()
        }
    );
    let in_frame = carrier(&app).mask_in_frame.expect("where the mask is");
    for (got, want) in in_frame.iter().zip([1.0, 0.0, 0.0, 0.0, 1.0, 0.0]) {
        assert!((got - want).abs() < 1e-5, "{in_frame:?}");
    }

    // Moved to the top left quarter: the hole with it — half a frame left
    // and up of where it was drawn, the state says.
    place(&mut app, &red, [-0.25, -0.25], 0.5, 0.0, false);
    let in_frame = carrier(&app).mask_in_frame.expect("where the mask is");
    for (got, want) in in_frame.iter().zip([1.0, 0.0, -0.5, 0.0, 1.0, -0.5]) {
        assert!((got - want).abs() < 1e-5, "{in_frame:?}");
    }
    assert_eq!(carrier(&app).mask.expect("the mask"), kept, "the mask itself is as it was drawn");
    let (pixels, w, h) = picture(&mut app);
    assert_eq!(seen(&pixels, w, h, 0.12, 0.25), 'b');
    assert_eq!(seen(&pixels, w, h, 0.38, 0.25), 'r');
    assert_eq!(seen(&pixels, w, h, 0.62, 0.75), 'b', "nothing of the layer where it was");

    // Mirrored left for right: the hole in the right half of the picture.
    place(&mut app, &red, [-0.25, -0.25], 0.5, 0.0, true);
    let (pixels, w, h) = picture(&mut app);
    assert_eq!(seen(&pixels, w, h, 0.38, 0.25), 'b', "mirrored with the picture");
    assert_eq!(seen(&pixels, w, h, 0.12, 0.25), 'r');

    // Turned half way round about its middle (0.25, 0.25): the hole, left
    // of the middle on the picture, comes out right of it.
    place(&mut app, &red, [-0.25, -0.25], 0.5, std::f32::consts::PI, false);
    let (pixels, w, h) = picture(&mut app);
    assert_eq!(seen(&pixels, w, h, 0.38, 0.25), 'b', "turned with the picture");
    assert_eq!(seen(&pixels, w, h, 0.12, 0.25), 'r');
}

/// An effect's mask is on the layer's picture too: a part of the picture
/// the effect is kept to — a key round one person, a blur over one face —
/// stays that part when the layer is made small and moved.
#[test]
fn an_effects_mask_goes_with_its_layer() {
    let Some(gpu) = common::headless_gpu() else {
        return;
    };
    let mut app = VardaApp::new(gpu, &varda::testing::headless_config()).unwrap();
    let (_, red) = blue_under_red(&mut app);
    let invert = id(send_cmd(
        &mut app,
        EngineCommand::AddEffect {
            target: EffectTarget::Deck(red.clone()),
            shader_name: "invert".into(),
        },
    ));
    assert!(matches!(
        send_cmd(
            &mut app,
            EngineCommand::SetEffectMask {
                effect_uuid: invert,
                mask: Some(ellipse(0.0, false)),
            },
        ),
        CommandResult::Ok
    ));
    // Red turned to its opposite inside the shape: no red there, and green.
    let turned = |pixels: &[[f32; 4]], w: u32, h: u32, x: f32, y: f32| {
        let p = pixels[((y * h as f32) as u32 * w + (x * w as f32) as u32) as usize];
        p[0] < 0.1 && p[1] > 0.9
    };
    let (pixels, w, h) = picture(&mut app);
    assert!(turned(&pixels, w, h, 0.5, 0.5), "inside the shape");
    assert_eq!(seen(&pixels, w, h, 0.1, 0.1), 'r', "outside it");

    place(&mut app, &red, [0.25, 0.25], 0.5, 0.0, false);
    let (pixels, w, h) = picture(&mut app);
    assert!(turned(&pixels, w, h, 0.75, 0.75), "the shape went with the picture");
    assert!(turned(&pixels, w, h, 0.83, 0.75));
    assert_eq!(seen(&pixels, w, h, 0.88, 0.75), 'r', "as small as the picture");
    assert_eq!(seen(&pixels, w, h, 0.6, 0.6), 'r', "where it was drawn is plain picture again");
}

/// A mask is drawn where it is seen — on the finished layer — wherever its
/// effect stands in the layer's chain: on an effect BEFORE Transform too,
/// which draws on the picture before it is made small and moved. (There, a
/// stroke at one place of the picture shown landed at another.) And it goes
/// with the layer from there like any other.
#[test]
fn a_mask_on_an_effect_before_transform_is_where_it_was_drawn() {
    let Some(gpu) = common::headless_gpu() else {
        return;
    };
    let mut app = VardaApp::new(gpu, &varda::testing::headless_config()).unwrap();
    let (_, red) = blue_under_red(&mut app);
    let invert = id(send_cmd(
        &mut app,
        EngineCommand::AddEffect {
            target: EffectTarget::Deck(red.clone()),
            shader_name: "invert".into(),
        },
    ));
    // crop, transform, invert → crop, invert, transform.
    send_cmd(
        &mut app,
        EngineCommand::MoveEffect {
            target: EffectTarget::Deck(red.clone()),
            from_idx: 2,
            to_idx: 1,
        },
    );
    assert_eq!(chain(&app, &red), ["crop", "invert", "transform"]);
    place(&mut app, &red, [0.25, 0.25], 0.5, 0.0, false);
    // Drawn in the frame, over the left part of the small layer.
    assert!(matches!(
        send_cmd(
            &mut app,
            EngineCommand::SetEffectMask {
                effect_uuid: invert,
                mask: Some(EffectMask {
                    shape: MaskShape::Rectangle {
                        x: 0.55,
                        y: 0.65,
                        width: 0.15,
                        height: 0.2,
                    },
                    feather: 0.0,
                    invert: false,
                    placed: None,
                }),
            },
        ),
        CommandResult::Ok
    ));
    let turned = |pixels: &[[f32; 4]], w: u32, h: u32, x: f32, y: f32| {
        let pixel = pixels[((y * h as f32) as u32 * w + (x * w as f32) as u32) as usize];
        pixel[0] < 0.1 && pixel[1] > 0.9
    };
    let (pixels, w, h) = picture(&mut app);
    assert!(turned(&pixels, w, h, 0.62, 0.75), "where it was drawn");
    assert_eq!(seen(&pixels, w, h, 0.88, 0.75), 'r');
    assert_eq!(seen(&pixels, w, h, 0.62, 0.55), 'r');
    place(&mut app, &red, [-0.25, -0.25], 0.5, 0.0, false);
    let (pixels, w, h) = picture(&mut app);
    assert!(turned(&pixels, w, h, 0.12, 0.25), "and with the layer from there");
    assert_eq!(seen(&pixels, w, h, 0.38, 0.25), 'r');
}

/// A Transform that repeats the picture across the frame places the whole
/// pattern as it places the one picture, and a mask goes with the pattern —
/// and switching the repeating on or off moves no mask (left out of what a
/// mask follows, it made every mask of the layer jump at the switch).
#[test]
fn a_mask_goes_with_a_picture_that_is_repeated_and_does_not_jump_at_the_switch() {
    let Some(gpu) = common::headless_gpu() else {
        return;
    };
    let mut app = VardaApp::new(gpu, &varda::testing::headless_config()).unwrap();
    let (_, red) = blue_under_red(&mut app);
    let transform = app
        .build_engine_state()
        .mixer
        .channels
        .iter()
        .flat_map(|c| &c.decks)
        .find(|d| d.uuid == red)
        .unwrap()
        .effects
        .iter()
        .find(|e| e.name == "transform")
        .unwrap()
        .uuid
        .clone();
    let wrap = |app: &mut VardaApp, mode: f32| {
        send_cmd(
            app,
            EngineCommand::SetEffectParam {
                effect_uuid: transform.clone(),
                name: "wrap".into(),
                value: varda::params::ParamValue::Float(mode),
            },
        );
    };
    // Half the size in the bottom right quarter, a hole drawn in its middle.
    place(&mut app, &red, [0.25, 0.25], 0.5, 0.0, false);
    id(send_cmd(
        &mut app,
        EngineCommand::SetLayerMask {
            deck_uuid: red.clone(),
            mask: Some(EffectMask {
                shape: MaskShape::Ellipse {
                    x: 0.65,
                    y: 0.65,
                    width: 0.2,
                    height: 0.2,
                },
                feather: 0.0,
                invert: false,
                placed: None,
            }),
        },
    ));
    let (pixels, w, h) = picture(&mut app);
    assert_eq!(seen(&pixels, w, h, 0.75, 0.75), 'b');
    // Repeated across the frame: the hole where it was, red everywhere else.
    wrap(&mut app, 1.0);
    let (pixels, w, h) = picture(&mut app);
    assert_eq!(seen(&pixels, w, h, 0.75, 0.75), 'b', "no jump at the switch");
    assert_eq!(seen(&pixels, w, h, 0.25, 0.25), 'r', "the picture, repeated");
    assert_eq!(seen(&pixels, w, h, 0.5, 0.5), 'r');
    // The pattern moved a tenth right and down: the hole with it.
    place(&mut app, &red, [0.35, 0.35], 0.5, 0.0, false);
    let (pixels, w, h) = picture(&mut app);
    assert_eq!(seen(&pixels, w, h, 0.85, 0.85), 'b', "the hole went with the pattern");
    assert_eq!(seen(&pixels, w, h, 0.72, 0.72), 'r');
    wrap(&mut app, 0.0);
    let (pixels, w, h) = picture(&mut app);
    assert_eq!(seen(&pixels, w, h, 0.85, 0.85), 'b', "nor back");
}

/// A mask on Transform itself (over the API: Input Settings offers none)
/// keeps the moving to a part of the frame — and that part is where the
/// mask says, in the frame as it is seen: a mask is mixed in where its
/// effect has drawn. (Taken as one more effect before which the picture is
/// placed, its shape was looked for inside the small picture and found
/// nowhere.)
#[test]
fn a_mask_on_transform_itself_is_where_it_says_in_the_frame() {
    let Some(gpu) = common::headless_gpu() else {
        return;
    };
    let mut app = VardaApp::new(gpu, &varda::testing::headless_config()).unwrap();
    let (_, red) = blue_under_red(&mut app);
    place(&mut app, &red, [0.25, 0.25], 0.5, 0.0, false);
    let transform = |app: &VardaApp| {
        app.build_engine_state()
            .mixer
            .channels
            .iter()
            .flat_map(|c| &c.decks)
            .find(|d| d.uuid == red)
            .unwrap()
            .effects
            .iter()
            .find(|e| e.name == "transform")
            .unwrap()
            .clone()
    };
    // The top left corner of the frame, where the small picture is not:
    // there the layer is moved away (nothing of it left: blue); everywhere
    // else it is as it was before Transform (red all over).
    let itself = transform(&app).uuid;
    assert!(matches!(
        send_cmd(
            &mut app,
            EngineCommand::SetEffectMask {
                effect_uuid: itself,
                mask: Some(EffectMask {
                    shape: MaskShape::Rectangle {
                        x: 0.1,
                        y: 0.1,
                        width: 0.2,
                        height: 0.2,
                    },
                    feather: 0.0,
                    invert: false,
                    placed: None,
                }),
            },
        ),
        CommandResult::Ok
    ));
    let (pixels, w, h) = picture(&mut app);
    assert_eq!(seen(&pixels, w, h, 0.2, 0.2), 'b', "moved away, where the mask is");
    assert_eq!(seen(&pixels, w, h, 0.4, 0.4), 'r', "as it was, outside it");
    assert_eq!(seen(&pixels, w, h, 0.05, 0.2), 'r');
    let in_frame = transform(&app).mask_in_frame.expect("where the mask is");
    for (got, want) in in_frame.iter().zip([1.0, 0.0, 0.0, 0.0, 1.0, 0.0]) {
        assert!((got - want).abs() < 1e-5, "{in_frame:?}");
    }
}

/// A live input's layer is placed by the pass that draws it, not by a pass
/// of Transform's own — and its mask goes with it all the same. (Another
/// input shown as a layer stands in for a camera: both are live sources.)
#[test]
fn a_mask_goes_with_a_live_layer_placed_as_it_is_drawn() {
    let Some(gpu) = common::headless_gpu() else {
        return;
    };
    let mut app = VardaApp::new(gpu, &varda::testing::headless_config()).unwrap();
    let (shown, _) = blue_under_red(&mut app);
    // The red layer gone; in its place, another input — all red — as a layer.
    let state = app.build_engine_state();
    let red = state.mixer.channels[0].decks[1].uuid.clone();
    send_cmd(&mut app, EngineCommand::RemoveDeck { deck_uuid: red });
    let other = id(send_cmd(&mut app, EngineCommand::AddChannel));
    id(send_cmd(
        &mut app,
        EngineCommand::AddSolidColorDeck {
            channel_uuid: other.clone(),
            color: [1.0, 0.0, 0.0, 1.0],
        },
    ));
    let live = id(send_cmd(
        &mut app,
        EngineCommand::AddTapDeck {
            channel_uuid: shown,
            source: varda::scene::TapSourceConfig::Channel { uuid: other },
        },
    ));
    id(send_cmd(
        &mut app,
        EngineCommand::SetLayerMask {
            deck_uuid: live.clone(),
            mask: Some(ellipse(0.0, false)),
        },
    ));
    let (pixels, w, h) = picture(&mut app);
    assert_eq!(seen(&pixels, w, h, 0.5, 0.5), 'b', "the hole, in the middle as drawn");
    assert_eq!(seen(&pixels, w, h, 0.1, 0.1), 'r');

    place(&mut app, &live, [0.25, 0.25], 0.5, 0.0, true);
    let (pixels, w, h) = picture(&mut app);
    assert_eq!(seen(&pixels, w, h, 0.75, 0.75), 'b', "the hole went with the picture");
    assert_eq!(seen(&pixels, w, h, 0.88, 0.75), 'r', "as small as the picture");
    assert_eq!(seen(&pixels, w, h, 0.6, 0.6), 'r', "where it was drawn is the layer's again");
    assert_eq!(seen(&pixels, w, h, 0.3, 0.3), 'b', "the layer is not there at all");
    // Placed by the pass that draws it: only the quarter of the frame the
    // small picture fills was drawn.
    let share = app
        .mixer_ref()
        .channels()
        .iter()
        .flat_map(|c| &c.decks)
        .find(|slot| slot.deck.uuid() == live)
        .expect("the live layer")
        .deck
        .drawn_share();
    assert!(share < 0.5, "drawn straight into its place: {share}");
}

/// Across a feathered edge the layer fades out — red giving way to the blue
/// under it, never darker in between, as layers are straight alpha.
#[test]
fn a_feathered_hole_fades_the_layer_out_without_darkening() {
    let Some(gpu) = common::headless_gpu() else {
        return;
    };
    let mut app = VardaApp::new(gpu, &varda::testing::headless_config()).unwrap();
    let (_, red) = blue_under_red(&mut app);
    id(send_cmd(
        &mut app,
        EngineCommand::SetLayerMask {
            deck_uuid: red,
            mask: Some(ellipse(120.0, false)),
        },
    ));
    let (pixels, w, h) = picture(&mut app);
    let row = h / 2;
    let mut faded = 0;
    for x in 0..w / 2 {
        let p = pixels[(row * w + x) as usize];
        if p[0] > 0.2 && p[0] < 0.8 {
            faded += 1;
            assert!((p[0] + p[2] - 1.0).abs() < 0.03, "at {x}: {p:?}");
        }
    }
    assert!(faded > 10, "a soft edge: {faded} pixels between");
}

/// Undo puts back the mask as it was before a change, not just whether
/// there was one.
#[test]
fn undo_puts_a_changed_mask_back() {
    let Some(gpu) = common::headless_gpu() else {
        return;
    };
    let mut app = VardaApp::new(gpu, &varda::testing::headless_config()).unwrap();
    let (_, red) = blue_under_red(&mut app);
    let first = ellipse(0.0, false);
    for mask in [first.clone(), ellipse(80.0, true)] {
        id(send_cmd(
            &mut app,
            EngineCommand::SetLayerMask {
                deck_uuid: red.clone(),
                mask: Some(mask),
            },
        ));
    }
    send_cmd(&mut app, EngineCommand::Undo);
    let state = app.build_engine_state();
    let carrier = state
        .mixer
        .channels
        .iter()
        .flat_map(|c| &c.decks)
        .find(|d| d.uuid == red)
        .and_then(|d| d.effects.iter().find(|e| e.name == LAYER_MASK_EFFECT))
        .expect("still masked");
    assert_eq!(
        carrier.mask,
        Some(EffectMask {
            placed: Some(Vec::new()),
            ..first
        }),
        "as it was drawn, on a layer that filled the frame"
    );
}

/// However the chain is changed — an effect moved after it, one pasted in,
/// a copy of the mask itself pasted — the layer keeps one mask, last. One
/// with no shape does nothing; a second is refused.
#[test]
fn a_layers_mask_stays_one_and_last_however_the_chain_changes() {
    let Some(gpu) = common::headless_gpu() else {
        return;
    };
    let mut app = VardaApp::new(gpu, &varda::testing::headless_config()).unwrap();
    let (_, red) = blue_under_red(&mut app);
    // Added as an effect, before it has a shape: the layer still shows.
    let carrier = id(send_cmd(
        &mut app,
        EngineCommand::AddEffect {
            target: EffectTarget::Deck(red.clone()),
            shader_name: LAYER_MASK_EFFECT.into(),
        },
    ));
    let (pixels, w, h) = picture(&mut app);
    assert!(
        pixels[((h / 2) * w + w / 2) as usize][0] > 0.95,
        "a mask with no shape does nothing"
    );
    assert!(matches!(
        send_cmd(
            &mut app,
            EngineCommand::AddEffect {
                target: EffectTarget::Deck(red.clone()),
                shader_name: LAYER_MASK_EFFECT.into(),
            },
        ),
        CommandResult::Err { .. }
    ));
    assert_eq!(
        id(send_cmd(
            &mut app,
            EngineCommand::SetLayerMask {
                deck_uuid: red.clone(),
                mask: Some(ellipse(0.0, false)),
            },
        )),
        carrier,
        "the one already there"
    );
    let invert = id(send_cmd(
        &mut app,
        EngineCommand::AddEffect {
            target: EffectTarget::Deck(red.clone()),
            shader_name: "invert".into(),
        },
    ));
    let last = chain(&app, &red).len() - 1;
    let at = chain(&app, &red).iter().position(|n| n == "invert").unwrap();
    send_cmd(
        &mut app,
        EngineCommand::MoveEffect {
            target: EffectTarget::Deck(red.clone()),
            from_idx: at,
            to_idx: last,
        },
    );
    assert_eq!(
        chain(&app, &red).last().map(String::as_str),
        Some(LAYER_MASK_EFFECT),
        "an effect moved after it"
    );
    for source in [invert, carrier] {
        send_cmd(
            &mut app,
            EngineCommand::Copy {
                source: varda::engine::ClipboardSource::Effect(source),
                include_arrangement: false,
            },
        );
        send_cmd(
            &mut app,
            EngineCommand::Paste {
                target: varda::engine::PasteTarget::IntoChain(EffectTarget::Deck(red.clone())),
            },
        );
    }
    let names = chain(&app, &red);
    assert_eq!(names.iter().filter(|n| *n == LAYER_MASK_EFFECT).count(), 1, "{names:?}");
    assert_eq!(names.last().map(String::as_str), Some(LAYER_MASK_EFFECT), "{names:?}");
    send_cmd(
        &mut app,
        EngineCommand::SetLayerMask {
            deck_uuid: red.clone(),
            mask: None,
        },
    );
    assert!(!chain(&app, &red).iter().any(|n| n == LAYER_MASK_EFFECT));
}

/// The mask is one effect, kept last as other effects are added; set again
/// it is the same effect; taken away, it is gone. A mask with no area, or
/// for no such layer, is refused.
#[test]
fn a_layers_mask_is_one_effect_kept_last() {
    let Some(gpu) = common::headless_gpu() else {
        return;
    };
    let mut app = VardaApp::new(gpu, &varda::testing::headless_config()).unwrap();
    let (_, red) = blue_under_red(&mut app);
    let carrier = id(send_cmd(
        &mut app,
        EngineCommand::SetLayerMask {
            deck_uuid: red.clone(),
            mask: Some(ellipse(0.0, false)),
        },
    ));
    assert_eq!(chain(&app, &red).last().map(String::as_str), Some(LAYER_MASK_EFFECT));
    let again = id(send_cmd(
        &mut app,
        EngineCommand::SetLayerMask {
            deck_uuid: red.clone(),
            mask: Some(ellipse(40.0, true)),
        },
    ));
    assert_eq!(again, carrier, "the same effect");
    id(send_cmd(
        &mut app,
        EngineCommand::AddEffect {
            target: EffectTarget::Deck(red.clone()),
            shader_name: "invert".into(),
        },
    ));
    let names = chain(&app, &red);
    assert_eq!(names.iter().filter(|n| *n == LAYER_MASK_EFFECT).count(), 1);
    assert_eq!(names.last().map(String::as_str), Some(LAYER_MASK_EFFECT), "{names:?}");
    assert!(names.contains(&"invert".to_string()));

    let none = EffectMask {
        shape: MaskShape::Rectangle {
            x: 0.5,
            y: 0.5,
            width: 0.0,
            height: 0.2,
        },
        feather: 0.0,
        invert: false,
        placed: None,
    };
    assert!(matches!(
        send_cmd(
            &mut app,
            EngineCommand::SetLayerMask {
                deck_uuid: red.clone(),
                mask: Some(none),
            },
        ),
        CommandResult::Err { .. }
    ));
    assert!(matches!(
        send_cmd(
            &mut app,
            EngineCommand::SetLayerMask {
                deck_uuid: "nosuchdk".into(),
                mask: Some(ellipse(0.0, false)),
            },
        ),
        CommandResult::Err { .. }
    ));
    send_cmd(
        &mut app,
        EngineCommand::SetLayerMask {
            deck_uuid: red.clone(),
            mask: None,
        },
    );
    assert!(!chain(&app, &red).iter().any(|n| n == LAYER_MASK_EFFECT));
}

/// A layer's own mask is cut by the mask's pass alone when the shader is
/// the `cutout` Nida comes with — and that is, to the pixel, the picture
/// the shader itself gives run as it is written (as a show's own copy of it
/// is: the same lines and a remark). A show's `cutout` that does something
/// else does that.
#[test]
fn a_layers_mask_cut_by_its_pass_is_the_cutout_shaders_own_picture() {
    use clap::Parser;
    let ours = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("shaders/cutout.fs"),
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let with = |name: &str, text: String| {
        let folder = dir.path().join(name);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("cutout.fs"), text).unwrap();
        folder
    };
    let copy = ours.replace("void main() {", "void main() {\n    // A show's own copy.");
    let keeps = ours.replace("vec4(src.rgb, 0.0)", "src");
    assert!(copy != ours && keeps != ours);
    let drawn = |shaders: Option<std::path::PathBuf>| -> Option<Vec<[f32; 4]>> {
        let gpu = common::headless_gpu()?;
        let show = dir.path().join(format!("show {}", shaders.is_some()));
        let mut args = vec![
            "varda".to_string(),
            "--headless".into(),
            "--no-osc".into(),
            "--no-ndi".into(),
            "--no-syphon".into(),
            "--no-camera".into(),
            "--no-powerpoint".into(),
            "--workspace".into(),
            show.to_str().unwrap().into(),
        ];
        if let Some(folder) = shaders {
            args.extend(["--shader-dir".to_string(), folder.to_str().unwrap().into()]);
        }
        let mut app = VardaApp::new(gpu, &varda::app::AppConfig::parse_from(args)).unwrap();
        let (_, red) = blue_under_red(&mut app);
        // Smaller, turned, between pixels; a soft edge.
        place(&mut app, &red, [0.1013, -0.0507], 0.73, 0.4, false);
        id(send_cmd(
            &mut app,
            EngineCommand::SetLayerMask {
                deck_uuid: red,
                mask: Some(ellipse(120.0, false)),
            },
        ));
        Some(picture(&mut app).0)
    };
    let Some(by_the_pass) = drawn(None) else {
        return;
    };
    let by_the_shader = drawn(Some(with("copy", copy))).unwrap();
    let kept = drawn(Some(with("keeps", keeps))).unwrap();
    assert_eq!(by_the_pass.len(), by_the_shader.len());
    let apart = by_the_pass
        .iter()
        .zip(&by_the_shader)
        .map(|(a, b)| (0..4).map(|i| (a[i] - b[i]).abs()).fold(0.0_f32, f32::max))
        .fold(0.0_f32, f32::max);
    assert!(apart == 0.0, "the same picture to the pixel: {apart} apart at the most");
    // (And it is a picture with a hole in it, its edge soft.)
    let reds = |pixels: &[[f32; 4]]| pixels.iter().filter(|p| p[0] > 0.5).count();
    let soft = by_the_pass.iter().filter(|p| p[0] > 0.2 && p[0] < 0.8).count();
    assert!(soft > 100, "a soft edge: {soft}");
    assert!(
        reds(&kept) > reds(&by_the_pass) + 1000,
        "a show's own cutout that keeps the picture keeps it: {} against {}",
        reds(&kept),
        reds(&by_the_pass)
    );
}
