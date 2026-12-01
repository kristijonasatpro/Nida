//! A bus as an input: a layer that shows what a bus has on air — its region
//! of the picture, at the region's size — a frame after the bus shows it.

use std::sync::mpsc;

use varda::app::VardaApp;
use varda::bus::BusInputRef;
use varda::engine::{CommandResult, EffectTarget, EngineCommand};
use varda::mixer::MainSource;
use varda::scene::TapSourceConfig;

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

/// One pixel of an `Rgba16Float` texture, as RGBA.
fn pixel(
    gpu: &varda::renderer::context::GpuContext,
    texture: &wgpu::Texture,
    x: u32,
    y: u32,
) -> [f32; 4] {
    let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: 256,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d { x, y, z: 0 },
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(256),
                rows_per_image: Some(1),
            },
        },
        wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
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
    std::array::from_fn(|i| f16(u16::from_le_bytes([data[i * 2], data[i * 2 + 1]])))
}

const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];
const GREEN: [f32; 4] = [0.0, 1.0, 0.0, 1.0];
const BLUE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

fn is(pixel: [f32; 4], colour: [f32; 4]) -> bool {
    (0..3).all(|i| (pixel[i] - colour[i]).abs() < 0.1)
}

/// A show in the vMix way with its first two inputs emptied: their UUIDs.
fn two_empty_inputs(app: &mut VardaApp) -> (String, String) {
    send_cmd(
        app,
        EngineCommand::SetMixMode {
            mode: varda::mixer::MixMode::Program,
        },
    );
    let state = app.build_engine_state();
    for channel in &state.mixer.channels[..2] {
        for deck in &channel.decks {
            send_cmd(
                app,
                EngineCommand::RemoveDeck {
                    deck_uuid: deck.uuid.clone(),
                },
            );
        }
    }
    (
        state.mixer.channels[0].uuid.clone(),
        state.mixer.channels[1].uuid.clone(),
    )
}

fn solid(app: &mut VardaApp, channel: &str, color: [f32; 4]) -> String {
    id(send_cmd(
        app,
        EngineCommand::AddSolidColorDeck {
            channel_uuid: channel.to_string(),
            color,
        },
    ))
}

/// A layer's transform set to `scale`.
fn scaled(app: &mut VardaApp, layer: &str, scale: f32) {
    let state = app.build_engine_state();
    let transform = state
        .mixer
        .channels
        .iter()
        .flat_map(|ch| &ch.decks)
        .find(|d| d.uuid == layer)
        .and_then(|d| d.effects.iter().find(|e| e.name == "transform"))
        .expect("a new layer carries a transform")
        .uuid
        .clone();
    send_cmd(
        app,
        EngineCommand::SetEffectParam {
            effect_uuid: transform,
            name: "scale".into(),
            value: varda::params::ParamValue::Float(scale),
        },
    );
}

/// A bus showing `input`, cut to it.
fn bus_showing(app: &mut VardaApp, name: &str, input: &str) -> String {
    let (w, h) = {
        let composite = &app.mixer_ref().channels()[0].composite_texture;
        (composite.width(), composite.height())
    };
    let bus = id(send_cmd(
        app,
        EngineCommand::AddBus {
            name: name.into(),
            width: w,
            height: h,
        },
    ));
    for command in [
        EngineCommand::SetBusPreview {
            uuid: bus.clone(),
            input: BusInputRef::Channel(input.to_string()),
        },
        EngineCommand::BusCut { uuid: bus.clone() },
    ] {
        assert!(matches!(send_cmd(app, command), CommandResult::Ok));
    }
    bus
}

fn on_main(app: &mut VardaApp, input: &str) {
    let taken = send_cmd(
        app,
        EngineCommand::TakeToMain {
            source: MainSource::Channel(input.to_string()),
            fade: false,
        },
    );
    assert!(matches!(taken, CommandResult::Ok), "{taken:?}");
}

fn frame(app: &mut VardaApp) {
    app.render_mixer_frame();
    app.render_outputs();
}

/// Main's picture — the second input is on Main — its middle and its
/// corner. (Main's, not the input's own: an input one layer covers is shown
/// straight from that layer.)
fn middle_and_corner(app: &VardaApp) -> ([f32; 4], [f32; 4]) {
    let composite = app.mixer_ref().composite_texture();
    let (w, h) = (composite.width(), composite.height());
    (
        pixel(app.gpu_context(), composite, w / 2, h / 2),
        pixel(app.gpu_context(), composite, 4, 4),
    )
}

/// A bus shows the first input, red. The second input, blue, has a layer of
/// that BUS at half size: the bus's picture in its middle — a frame after
/// the bus shows it, since a bus is put together after every input. And the
/// layer follows the bus: cut to another input, it shows that one.
#[test]
fn a_layer_of_a_bus_shows_what_the_bus_shows_a_frame_later() {
    let Some(gpu) = common::headless_gpu() else {
        return;
    };
    let mut app = VardaApp::new(gpu, &varda::testing::headless_config()).unwrap();
    let (first, second) = two_empty_inputs(&mut app);
    solid(&mut app, &first, RED);
    solid(&mut app, &second, BLUE);
    let bus = bus_showing(&mut app, "LED", &first);
    let layer = id(send_cmd(
        &mut app,
        EngineCommand::AddTapDeck {
            channel_uuid: second.clone(),
            source: TapSourceConfig::Bus { uuid: bus.clone() },
        },
    ));
    scaled(&mut app, &layer, 0.5);
    on_main(&mut app, &second);

    // The first frame: the bus has not been put together yet.
    frame(&mut app);
    let (middle, corner) = middle_and_corner(&app);
    assert!(is(corner, BLUE), "its own background: {corner:?}");
    assert!(!is(middle, RED), "no picture of the bus before the bus has one: {middle:?}");
    // From the second on: the bus's picture.
    frame(&mut app);
    let (middle, corner) = middle_and_corner(&app);
    assert!(is(middle, RED), "the bus's picture in the middle: {middle:?}");
    assert!(is(corner, BLUE), "the background round it: {corner:?}");

    // The layer is clear round the bus's picture — what is under it shows
    // where the picture is not — and shows all of the picture.
    let made = app.mixer_ref().channels()[1]
        .decks
        .iter()
        .find(|slot| slot.deck.uuid() == layer)
        .map(|slot| (slot.deck.transparent(), slot.deck.scaling_mode()))
        .expect("the layer");
    assert_eq!(made, (true, Some(varda::deck::ScalingMode::Fit)));

    // It is named after the bus, and says so over the API.
    let state = app.build_engine_state();
    let deck = state.mixer.channels[1]
        .decks
        .iter()
        .find(|d| d.uuid == layer)
        .expect("the layer");
    assert_eq!(deck.name, "🔁 Bus LED");
    let tap = deck.tap.as_ref().expect("a tap");
    assert_eq!(
        (tap.kind.as_str(), tap.bus_uuid.as_deref(), tap.bound),
        ("bus", Some(bus.as_str()), true)
    );

    // The bus cut to a third input, green: the layer follows, a frame on.
    let third = id(send_cmd(&mut app, EngineCommand::AddChannel));
    solid(&mut app, &third, GREEN);
    for command in [
        EngineCommand::SetBusPreview {
            uuid: bus.clone(),
            input: BusInputRef::Channel(third),
        },
        EngineCommand::BusCut { uuid: bus.clone() },
    ] {
        assert!(matches!(send_cmd(&mut app, command), CommandResult::Ok));
    }
    frame(&mut app);
    frame(&mut app);
    let (middle, _) = middle_and_corner(&app);
    assert!(is(middle, GREEN), "what the bus shows now: {middle:?}");

    // The bus removed: the layer stays, shows nothing, and says it has no
    // source.
    assert!(matches!(
        send_cmd(&mut app, EngineCommand::RemoveBus { uuid: bus.clone() }),
        CommandResult::Ok
    ));
    frame(&mut app);
    frame(&mut app);
    let (middle, _) = middle_and_corner(&app);
    assert!(is(middle, BLUE), "nothing of a bus that is gone: {middle:?}");
    let state = app.build_engine_state();
    let tap = state.mixer.channels[1]
        .decks
        .iter()
        .find(|d| d.uuid == layer)
        .and_then(|d| d.tap.clone())
        .expect("still a tap");
    assert!(!tap.bound, "its bus is gone");
}

/// A bus's picture is its REGION of what it shows, and the layer's source
/// is that size. The first input: red, with a green layer over its middle
/// half. A bus whose region is that middle half shows green alone — and so
/// does the layer of it, all over (the region has the show's shape); with
/// the whole picture for its region, red round green.
#[test]
fn a_layer_of_a_bus_shows_the_buss_region() {
    let Some(gpu) = common::headless_gpu() else {
        return;
    };
    let mut app = VardaApp::new(gpu, &varda::testing::headless_config()).unwrap();
    let (first, second) = two_empty_inputs(&mut app);
    solid(&mut app, &first, RED);
    let green = solid(&mut app, &first, GREEN);
    scaled(&mut app, &green, 0.5);
    solid(&mut app, &second, BLUE);
    let bus = bus_showing(&mut app, "LED", &first);
    id(send_cmd(
        &mut app,
        EngineCommand::AddTapDeck {
            channel_uuid: second.clone(),
            source: TapSourceConfig::Bus { uuid: bus.clone() },
        },
    ));
    on_main(&mut app, &second);
    frame(&mut app);
    frame(&mut app);
    let (middle, corner) = middle_and_corner(&app);
    assert!(is(middle, GREEN) && is(corner, RED), "the whole picture: {middle:?} {corner:?}");

    let (w, h) = {
        let composite = &app.mixer_ref().channels()[0].composite_texture;
        (composite.width(), composite.height())
    };
    // (A little inside the green, so that no edge of it is in the region.)
    assert!(matches!(
        send_cmd(
            &mut app,
            EngineCommand::SetBusCanvasRegion {
                uuid: bus.clone(),
                width: w / 4,
                height: h / 4,
                origin_x: w * 3 / 8,
                origin_y: h * 3 / 8,
            },
        ),
        CommandResult::Ok
    ));
    frame(&mut app);
    frame(&mut app);
    let (middle, corner) = middle_and_corner(&app);
    assert!(
        is(middle, GREEN) && is(corner, GREEN),
        "the bus's region alone, over the whole layer: {middle:?} {corner:?}"
    );
    // The layer's source is as large as the region — what its crop and its
    // placing go by.
    let of_the_layer = app.mixer_ref().channels()[1]
        .decks
        .iter()
        .find(|slot| slot.deck.tap.is_some())
        .and_then(|slot| slot.deck.source_size())
        .expect("a source with a size");
    assert_eq!(of_the_layer, [w / 4, h / 4]);
}

/// A bus showing the very input that has a layer of the bus: a loop, which
/// settles a frame at a time — each frame the layer shows the bus's picture
/// of the frame before. No frame is refused by the GPU.
#[test]
fn a_bus_showing_an_input_that_shows_the_bus_settles() {
    let Some(gpu) = common::headless_gpu() else {
        return;
    };
    let mut app = VardaApp::new(gpu, &varda::testing::headless_config()).unwrap();
    let (_, second) = two_empty_inputs(&mut app);
    solid(&mut app, &second, BLUE);
    let bus = bus_showing(&mut app, "LOOP", &second);
    let layer = id(send_cmd(
        &mut app,
        EngineCommand::AddTapDeck {
            channel_uuid: second.clone(),
            source: TapSourceConfig::Bus { uuid: bus },
        },
    ));
    scaled(&mut app, &layer, 0.5);
    on_main(&mut app, &second);
    for _ in 0..6 {
        frame(&mut app);
    }
    let (middle, corner) = middle_and_corner(&app);
    assert!(is(corner, BLUE), "the input's own picture: {corner:?}");
    assert!(is(middle, BLUE), "and itself within itself, blue in blue: {middle:?}");
}

/// A bus's picture is solid, and its colour is what the bus's own screens
/// show — which take a picture's colour and pass over how clear it is. So
/// a layer of a bus covers what is under it all over the bus's picture.
/// The bus showing an INPUT that is half clear (red, half clear: half red
/// over black on its screens): half red, none of the blue under the layer.
/// The bus showing that one LAYER by itself (a layer holds its colour
/// apart from how clear it is: red on its screens): red.
#[test]
fn a_layer_of_a_bus_is_solid_and_coloured_as_the_buss_screens_show_it() {
    let Some(gpu) = common::headless_gpu() else {
        return;
    };
    let mut app = VardaApp::new(gpu, &varda::testing::headless_config()).unwrap();
    let (first, second) = two_empty_inputs(&mut app);
    let half_clear = solid(&mut app, &first, [1.0, 0.0, 0.0, 0.5]);
    solid(&mut app, &second, BLUE);
    let bus = bus_showing(&mut app, "LED", &first);
    id(send_cmd(
        &mut app,
        EngineCommand::AddTapDeck {
            channel_uuid: second.clone(),
            source: TapSourceConfig::Bus { uuid: bus.clone() },
        },
    ));
    on_main(&mut app, &second);
    frame(&mut app);
    frame(&mut app);
    let (middle, _) = middle_and_corner(&app);
    assert!(
        (middle[0] - 0.5).abs() < 0.1 && middle[1] < 0.1 && middle[2] < 0.1,
        "the input's half red over black, the blue under the layer covered: {middle:?}"
    );

    for command in [
        EngineCommand::SetBusPreview {
            uuid: bus.clone(),
            input: BusInputRef::Deck(half_clear),
        },
        EngineCommand::BusCut { uuid: bus },
    ] {
        assert!(matches!(send_cmd(&mut app, command), CommandResult::Ok));
    }
    frame(&mut app);
    frame(&mut app);
    let (middle, _) = middle_and_corner(&app);
    assert!(
        middle[0] > 0.9 && middle[1] < 0.1 && middle[2] < 0.1,
        "the layer's red as the bus's screens show it, the blue covered: {middle:?}"
    );
}

/// A layer of a bus taken to Main BY ITSELF (the layer, not its input),
/// and the bus removed: Main shows nothing from the mixer's very next frame
/// — not the bus's last picture, which the layer would otherwise hold, and
/// keep on air, for good.
#[test]
fn a_layer_of_a_removed_bus_shown_by_itself_shows_nothing() {
    let Some(gpu) = common::headless_gpu() else {
        return;
    };
    let mut app = VardaApp::new(gpu, &varda::testing::headless_config()).unwrap();
    let (first, second) = two_empty_inputs(&mut app);
    solid(&mut app, &first, RED);
    let bus = bus_showing(&mut app, "LED", &first);
    let layer = id(send_cmd(
        &mut app,
        EngineCommand::AddTapDeck {
            channel_uuid: second,
            source: TapSourceConfig::Bus { uuid: bus.clone() },
        },
    ));
    let taken = send_cmd(
        &mut app,
        EngineCommand::TakeToMain {
            source: MainSource::Deck(layer),
            fade: false,
        },
    );
    assert!(matches!(taken, CommandResult::Ok), "{taken:?}");
    frame(&mut app);
    frame(&mut app);
    let (middle, _) = middle_and_corner(&app);
    assert!(is(middle, RED), "the bus's picture, the layer alone on Main: {middle:?}");

    assert!(matches!(
        send_cmd(&mut app, EngineCommand::RemoveBus { uuid: bus }),
        CommandResult::Ok
    ));
    app.render_mixer_frame();
    let (middle, _) = middle_and_corner(&app);
    assert!(
        middle[0] < 0.1 && middle[1] < 0.1 && middle[2] < 0.1,
        "nothing of a bus that is gone, at once: {middle:?}"
    );
    frame(&mut app);
    frame(&mut app);
    let (middle, _) = middle_and_corner(&app);
    assert!(
        middle[0] < 0.1 && middle[1] < 0.1 && middle[2] < 0.1,
        "and nothing after: {middle:?}"
    );
}

/// A layer of a bus, on Main by itself, given a source that is not there
/// (a channel UUID that names nothing — taken, as it always was): nothing
/// from the next frame, not the bus's last picture.
#[test]
fn a_layer_taken_from_a_bus_to_nothing_shows_nothing() {
    let Some(gpu) = common::headless_gpu() else {
        return;
    };
    let mut app = VardaApp::new(gpu, &varda::testing::headless_config()).unwrap();
    let (first, second) = two_empty_inputs(&mut app);
    solid(&mut app, &first, RED);
    let bus = bus_showing(&mut app, "LED", &first);
    let layer = id(send_cmd(
        &mut app,
        EngineCommand::AddTapDeck {
            channel_uuid: second,
            source: TapSourceConfig::Bus { uuid: bus },
        },
    ));
    let taken = send_cmd(
        &mut app,
        EngineCommand::TakeToMain {
            source: MainSource::Deck(layer.clone()),
            fade: false,
        },
    );
    assert!(matches!(taken, CommandResult::Ok), "{taken:?}");
    frame(&mut app);
    frame(&mut app);
    let (middle, _) = middle_and_corner(&app);
    assert!(is(middle, RED), "the bus's picture: {middle:?}");

    let to_nothing = send_cmd(
        &mut app,
        EngineCommand::SetTapSource {
            deck_uuid: layer,
            source: TapSourceConfig::Channel {
                uuid: "0ddba11".into(),
            },
        },
    );
    assert!(matches!(to_nothing, CommandResult::Ok), "{to_nothing:?}");
    frame(&mut app);
    let (middle, _) = middle_and_corner(&app);
    assert!(
        middle[0] < 0.1 && middle[1] < 0.1 && middle[2] < 0.1,
        "nothing of the bus it showed: {middle:?}"
    );
}

/// A layer draws its source into one of two pictures while an effect of
/// its own is on, into the other while none is — and a removed bus's
/// picture must come back from neither. The layer of a bus alone on Main,
/// Invert on (the bus's red shown as its opposite), Invert off (red), the
/// bus removed (nothing), Invert on again: nothing of the bus still — not
/// its old picture, inverted.
#[test]
fn an_effect_switched_on_again_does_not_bring_a_removed_buss_picture_back() {
    let Some(gpu) = common::headless_gpu() else {
        return;
    };
    let mut app = VardaApp::new(gpu, &varda::testing::headless_config()).unwrap();
    let (first, second) = two_empty_inputs(&mut app);
    solid(&mut app, &first, RED);
    let bus = bus_showing(&mut app, "LED", &first);
    let layer = id(send_cmd(
        &mut app,
        EngineCommand::AddTapDeck {
            channel_uuid: second,
            source: TapSourceConfig::Bus { uuid: bus.clone() },
        },
    ));
    let invert = id(send_cmd(
        &mut app,
        EngineCommand::AddEffect {
            target: EffectTarget::Deck(layer.clone()),
            shader_name: "invert".into(),
        },
    ));
    let taken = send_cmd(
        &mut app,
        EngineCommand::TakeToMain {
            source: MainSource::Deck(layer),
            fade: false,
        },
    );
    assert!(matches!(taken, CommandResult::Ok), "{taken:?}");
    let toggle = |app: &mut VardaApp| {
        let toggled = send_cmd(
            app,
            EngineCommand::ToggleEffect {
                effect_uuid: invert.clone(),
            },
        );
        assert!(matches!(toggled, CommandResult::Ok), "{toggled:?}");
    };
    let opposite_of_red = |p: [f32; 4]| p[0] < 0.2 && p[1] > 0.8 && p[2] > 0.8;
    frame(&mut app);
    frame(&mut app);
    let (middle, _) = middle_and_corner(&app);
    assert!(opposite_of_red(middle), "the bus's red, inverted: {middle:?}");
    toggle(&mut app);
    frame(&mut app);
    let (middle, _) = middle_and_corner(&app);
    assert!(is(middle, RED), "the bus's red: {middle:?}");

    assert!(matches!(
        send_cmd(&mut app, EngineCommand::RemoveBus { uuid: bus }),
        CommandResult::Ok
    ));
    frame(&mut app);
    let (middle, _) = middle_and_corner(&app);
    assert!(
        middle[0] < 0.1 && middle[1] < 0.1 && middle[2] < 0.1,
        "nothing of a bus that is gone: {middle:?}"
    );
    toggle(&mut app);
    for _ in 0..3 {
        frame(&mut app);
        let (middle, _) = middle_and_corner(&app);
        assert!(
            !opposite_of_red(middle) && !is(middle, RED),
            "the bus's picture is not back, inverted or as it was: {middle:?}"
        );
    }
}

/// While the bus fades from one input to the next (AUTO), the layer shows
/// the fade's own picture — the one put together for the bus's screens,
/// not either input by itself, and not black. A fade ten minutes long,
/// just begun: all but the first input's red still.
#[test]
fn a_layer_of_a_bus_shows_the_buss_fade_while_it_runs() {
    let Some(gpu) = common::headless_gpu() else {
        return;
    };
    let mut app = VardaApp::new(gpu, &varda::testing::headless_config()).unwrap();
    let (first, second) = two_empty_inputs(&mut app);
    solid(&mut app, &first, RED);
    solid(&mut app, &second, BLUE);
    let third = id(send_cmd(&mut app, EngineCommand::AddChannel));
    solid(&mut app, &third, GREEN);
    let bus = bus_showing(&mut app, "LED", &first);
    id(send_cmd(
        &mut app,
        EngineCommand::AddTapDeck {
            channel_uuid: second.clone(),
            source: TapSourceConfig::Bus { uuid: bus.clone() },
        },
    ));
    on_main(&mut app, &second);
    frame(&mut app);
    frame(&mut app);
    for command in [
        EngineCommand::SetBusPreview {
            uuid: bus.clone(),
            input: BusInputRef::Channel(third),
        },
        EngineCommand::BusAuto {
            uuid: bus.clone(),
            duration_secs: Some(600.0),
        },
    ] {
        assert!(matches!(send_cmd(&mut app, command), CommandResult::Ok));
    }
    for _ in 0..3 {
        frame(&mut app);
    }
    let fading = app
        .build_engine_state()
        .buses
        .iter()
        .any(|b| b.uuid == bus && b.transition.is_some());
    assert!(fading, "the bus is fading");
    let (middle, _) = middle_and_corner(&app);
    assert!(
        middle[0] > 0.8 && middle[1] < 0.2 && middle[2] < 0.2,
        "the fade, just begun: the first input's red still: {middle:?}"
    );
}

/// A layer of a bus over a background in the same input, set to cover
/// what is under it (Transparent off), and the bus removed: the background
/// shows — a layer with no source covers nothing.
#[test]
fn a_covering_layer_of_a_removed_bus_lets_the_background_show() {
    let Some(gpu) = common::headless_gpu() else {
        return;
    };
    let mut app = VardaApp::new(gpu, &varda::testing::headless_config()).unwrap();
    let (first, second) = two_empty_inputs(&mut app);
    solid(&mut app, &first, RED);
    solid(&mut app, &second, BLUE);
    let bus = bus_showing(&mut app, "LED", &first);
    let layer = id(send_cmd(
        &mut app,
        EngineCommand::AddTapDeck {
            channel_uuid: second.clone(),
            source: TapSourceConfig::Bus { uuid: bus.clone() },
        },
    ));
    let covering = send_cmd(
        &mut app,
        EngineCommand::SetDeckTransparent {
            deck_uuid: layer,
            transparent: false,
        },
    );
    assert!(matches!(covering, CommandResult::Ok), "{covering:?}");
    on_main(&mut app, &second);
    frame(&mut app);
    frame(&mut app);
    let (middle, corner) = middle_and_corner(&app);
    assert!(is(middle, RED) && is(corner, RED), "the bus's picture all over: {middle:?} {corner:?}");
    assert!(matches!(
        send_cmd(&mut app, EngineCommand::RemoveBus { uuid: bus }),
        CommandResult::Ok
    ));
    for _ in 0..3 {
        frame(&mut app);
        let (middle, corner) = middle_and_corner(&app);
        assert!(
            is(middle, BLUE) && is(corner, BLUE),
            "the background, the layer over it with no source: {middle:?} {corner:?}"
        );
    }
}

/// A layer of a bus that is not there cannot be added: said, as for any
/// UUID that names nothing. And a layer is given another source as ever.
#[test]
fn a_layer_of_a_bus_needs_the_bus() {
    let Some(gpu) = common::headless_gpu() else {
        return;
    };
    let mut app = VardaApp::new(gpu, &varda::testing::headless_config()).unwrap();
    let (first, second) = two_empty_inputs(&mut app);
    let none = send_cmd(
        &mut app,
        EngineCommand::AddTapDeck {
            channel_uuid: second.clone(),
            source: TapSourceConfig::Bus {
                uuid: "no-such-bus".into(),
            },
        },
    );
    assert!(matches!(none, CommandResult::Err { .. }), "{none:?}");
    solid(&mut app, &first, RED);
    let bus = bus_showing(&mut app, "LED", &first);
    let layer = id(send_cmd(
        &mut app,
        EngineCommand::AddTapDeck {
            channel_uuid: second.clone(),
            source: TapSourceConfig::Channel { uuid: first.clone() },
        },
    ));
    let to_the_bus = send_cmd(
        &mut app,
        EngineCommand::SetTapSource {
            deck_uuid: layer.clone(),
            source: TapSourceConfig::Bus { uuid: bus.clone() },
        },
    );
    assert!(matches!(to_the_bus, CommandResult::Ok), "{to_the_bus:?}");
    let to_none = send_cmd(
        &mut app,
        EngineCommand::SetTapSource {
            deck_uuid: layer.clone(),
            source: TapSourceConfig::Bus {
                uuid: "no-such-bus".into(),
            },
        },
    );
    assert!(matches!(to_none, CommandResult::Err { .. }), "{to_none:?}");
    let state = app.build_engine_state();
    let tap = state.mixer.channels[1]
        .decks
        .iter()
        .find(|d| d.uuid == layer)
        .and_then(|d| d.tap.clone())
        .expect("a tap");
    assert_eq!(tap.bus_uuid.as_deref(), Some(bus.as_str()), "still the bus it was given");

    // Its source is as large as the bus's region while it shows the bus,
    // and as the show again when it is given the master.
    let (w, h) = {
        let composite = app.mixer_ref().composite_texture();
        (composite.width(), composite.height())
    };
    assert!(matches!(
        send_cmd(
            &mut app,
            EngineCommand::SetBusCanvas {
                uuid: bus.clone(),
                width: w / 2,
                height: h / 4,
            },
        ),
        CommandResult::Ok
    ));
    frame(&mut app);
    frame(&mut app);
    let size = |app: &VardaApp| {
        app.mixer_ref().channels()[1]
            .decks
            .iter()
            .find(|slot| slot.deck.uuid() == layer)
            .and_then(|slot| slot.deck.source_size())
            .expect("a source with a size")
    };
    assert_eq!(size(&app), [w / 2, h / 4], "the bus's region");
    let to_the_master = send_cmd(
        &mut app,
        EngineCommand::SetTapSource {
            deck_uuid: layer.clone(),
            source: TapSourceConfig::MasterProgram,
        },
    );
    assert!(matches!(to_the_master, CommandResult::Ok), "{to_the_master:?}");
    assert_eq!(size(&app), [w, h], "the show's size again");
}
