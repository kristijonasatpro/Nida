//! LED feeds end to end: screens placed at exact pixels of one output, each
//! showing its part of Main or its bus — what an LED processor reads back.

use varda::app::VardaApp;
use varda::engine::value::led::{LedFit, LedLayout, LedScreen};
use varda::engine::{BusInputRef, CommandResult, EngineCommand};
use varda::renderer::context::{OutputSource, OutputTarget, UnifiedOutput};

mod common;

const W: u32 = 320;
const H: u32 = 180;

fn headless_app() -> Option<VardaApp> {
    let gpu = common::headless_gpu()?;
    Some(VardaApp::new(gpu, &varda::testing::headless_config()).expect("VardaApp::new"))
}

fn send(app: &mut VardaApp, cmd: EngineCommand) -> CommandResult {
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    app.command_sender().send((cmd, Some(reply_tx))).unwrap();
    varda::testing::reply_of(app, reply_rx)
}

fn id(result: CommandResult) -> String {
    match result {
        CommandResult::OkWithId { uuid } => uuid,
        other => panic!("expected an id, got {other:?}"),
    }
}

/// A started NDI output: headless, at the render resolution.
fn feed_output(app: &mut VardaApp) -> String {
    let r = send(
        app,
        EngineCommand::CreateHeadlessOutput {
            target: OutputTarget::NdiSend {
                sender_name: "LED".into(),
            },
        },
    );
    assert!(matches!(r, CommandResult::Ok), "{r:?}");
    let uuid = app
        .build_engine_state()
        .outputs
        .windows
        .last()
        .unwrap()
        .uuid
        .clone();
    let r = send(
        app,
        EngineCommand::StartOutput {
            output_uuid: uuid.clone(),
        },
    );
    assert!(matches!(r, CommandResult::Ok), "{r:?}");
    uuid
}

fn output_pixels(app: &VardaApp, uuid: &str) -> Vec<[u8; 4]> {
    let tex = app
        .outputs_ref()
        .iter()
        .find_map(|o| match o {
            UnifiedOutput::Headless(h) if h.uuid == uuid => Some(&h.texture),
            _ => None,
        })
        .expect("the output");
    assert_eq!(tex.format(), wgpu::TextureFormat::Rgba8UnormSrgb);
    let ctx = app.gpu_context();
    let (w, h) = (tex.width(), tex.height());
    let padded =
        (w * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let buffer = ctx.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("led readback"),
        size: u64::from(padded * h),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = ctx
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded),
                rows_per_image: Some(h),
            },
        },
        wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
    );
    ctx.submit([encoder.finish()]);
    buffer.slice(..).map_async(wgpu::MapMode::Read, |_| {});
    let _ = ctx.device.poll(wgpu::PollType::wait_indefinitely());
    let data = buffer.slice(..).get_mapped_range().unwrap();
    (0..h)
        .flat_map(|y| {
            let row = &data[(y * padded) as usize..];
            (0..w as usize)
                .map(move |x| [row[x * 4], row[x * 4 + 1], row[x * 4 + 2], row[x * 4 + 3]])
        })
        .collect()
}

/// Every channel of `got` within the output's dither of `want`.
fn near(got: [u8; 4], want: [u8; 3]) -> bool {
    (0..3).all(|c| got[c].abs_diff(want[c]) <= 2)
}

/// Main shows a picture whose every pixel differs from its neighbours; a
/// second channel is solid green on a CUBE bus.
fn show(app: &mut VardaApp) -> (image::RgbaImage, String, tempfile::TempDir) {
    send(
        app,
        EngineCommand::SetRenderResolution {
            width: W,
            height: H,
        },
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wall.png");
    let picture = image::RgbaImage::from_fn(W, H, |x, y| {
        image::Rgba([
            ((x * 37 + y * 11) % 256) as u8,
            ((x * 5 + y * 29) % 256) as u8,
            ((x ^ y) % 256) as u8,
            255,
        ])
    });
    picture.save(&path).unwrap();
    let state = app.build_engine_state();
    let (a, b) = (
        state.mixer.channels[0].uuid.clone(),
        state.mixer.channels[1].uuid.clone(),
    );
    id(send(
        app,
        EngineCommand::AddImageDeck {
            channel_uuid: a,
            path,
        },
    ));
    id(send(
        app,
        EngineCommand::AddSolidColorDeck {
            channel_uuid: b.clone(),
            color: [0.0, 1.0, 0.0, 1.0],
        },
    ));
    send(app, EngineCommand::SetCrossfader(0.0));
    let cube = id(send(
        app,
        EngineCommand::AddBus {
            name: "CUBE".into(),
            width: W,
            height: H,
        },
    ));
    send(
        app,
        EngineCommand::SetBusPreview {
            uuid: cube.clone(),
            input: BusInputRef::Channel(b),
        },
    );
    send(app, EngineCommand::BusCut { uuid: cube.clone() });
    (picture, cube, dir)
}

fn render(app: &mut VardaApp) {
    for _ in 0..3 {
        app.render_mixer_frame();
        app.render_outputs();
    }
}

#[test]
fn screens_land_on_their_own_pixels_of_the_feed_showing_their_part() {
    let Some(mut app) = headless_app() else {
        return;
    };
    let (picture, cube, _dir) = show(&mut app);
    let out = feed_output(&mut app);
    // The wall shows the 100×60 of Main from (150, 90), put at (10, 20); the
    // cube fills its 40×40 at (200, 100) with the CUBE bus.
    let wall = LedScreen {
        fit: LedFit::Part {
            x: 150,
            y: 90,
            width: 100,
            height: 60,
        },
        ..LedScreen::new("Wall", [100, 60], [10, 20], OutputSource::Master)
    };
    let cube_screen = LedScreen {
        fit: LedFit::Fill,
        ..LedScreen::new("Cube", [40, 40], [200, 100], OutputSource::BusProgram(cube))
    };
    let layout = LedLayout {
        feed: [W, H],
        screens: vec![wall, cube_screen],
        test_card: false,
    };
    let r = send(
        &mut app,
        EngineCommand::SetOutputLed {
            output_uuid: out.clone(),
            layout: Some(layout),
        },
    );
    assert!(matches!(r, CommandResult::Ok), "{r:?}");
    render(&mut app);

    let px = output_pixels(&app, &out);
    let at = |x: u32, y: u32| px[(y * W + x) as usize];
    let mut wrong = Vec::new();
    for y in 0..60 {
        for x in 0..100 {
            let want = picture.get_pixel(150 + x, 90 + y);
            if !near(at(10 + x, 20 + y), [want[0], want[1], want[2]]) {
                wrong.push((10 + x, 20 + y));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wall pixels are not Main's pixel for them; first {:?}: got {:?}",
        wrong.len(),
        wrong.first(),
        wrong.first().map(|&(x, y)| at(x, y))
    );
    for (x, y) in [(200, 100), (239, 100), (200, 139), (239, 139), (220, 120)] {
        assert!(
            near(at(x, y), [0, 255, 0]),
            "cube at {x},{y}: {:?}",
            at(x, y)
        );
    }
    // Just outside each screen, and elsewhere, the feed is black.
    for (x, y) in [
        (9, 20),
        (110, 20),
        (10, 19),
        (10, 80),
        (199, 100),
        (240, 100),
        (300, 10),
    ] {
        assert!(
            near(at(x, y), [0, 0, 0]),
            "outside at {x},{y}: {:?}",
            at(x, y)
        );
    }
}

#[test]
fn a_test_card_shows_each_screen_its_white_edge_and_nothing_of_the_show() {
    let Some(mut app) = headless_app() else {
        return;
    };
    let (_picture, _cube, _dir) = show(&mut app);
    let out = feed_output(&mut app);
    let mut layout = LedLayout {
        feed: [W, H],
        screens: vec![LedScreen::new(
            "Cube L",
            [120, 90],
            [30, 40],
            OutputSource::Master,
        )],
        test_card: true,
    };
    layout.screens[0].fit = LedFit::Fill;
    send(
        &mut app,
        EngineCommand::SetOutputLed {
            output_uuid: out.clone(),
            layout: Some(layout),
        },
    );
    render(&mut app);
    let px = output_pixels(&app, &out);
    let at = |x: u32, y: u32| px[(y * W + x) as usize];
    for (x, y) in [(30, 40), (149, 40), (30, 129), (149, 129), (90, 40)] {
        assert!(
            near(at(x, y), [255, 255, 255]),
            "edge at {x},{y}: {:?}",
            at(x, y)
        );
    }
    assert!(
        near(at(29, 40), [0, 0, 0]) && near(at(150, 129), [0, 0, 0]),
        "outside"
    );
}

#[test]
fn an_output_with_no_layout_shows_its_source_again() {
    let Some(mut app) = headless_app() else {
        return;
    };
    let (picture, _cube, _dir) = show(&mut app);
    let out = feed_output(&mut app);
    let mut layout = LedLayout::single([W, H]);
    layout.screens[0].size = [10, 10];
    send(
        &mut app,
        EngineCommand::SetOutputLed {
            output_uuid: out.clone(),
            layout: Some(layout),
        },
    );
    render(&mut app);
    assert!(near(
        output_pixels(&app, &out)[(H / 2 * W + W / 2) as usize],
        [0, 0, 0]
    ));
    send(
        &mut app,
        EngineCommand::SetOutputLed {
            output_uuid: out.clone(),
            layout: None,
        },
    );
    render(&mut app);
    let want = picture.get_pixel(W / 2, H / 2);
    let got = output_pixels(&app, &out)[(H / 2 * W + W / 2) as usize];
    assert!(
        near(got, [want[0], want[1], want[2]]),
        "Main again: {got:?}"
    );
}

#[test]
fn a_screen_gets_a_bus_of_its_own_named_after_it() {
    let Some(mut app) = headless_app() else {
        return;
    };
    let out = feed_output(&mut app);
    let cube = |at| LedScreen::new("Cube", [300, 300], at, OutputSource::Master);
    let layout = LedLayout {
        feed: [1920, 1080],
        screens: vec![cube([0, 0]), cube([300, 0])],
        test_card: false,
    };
    send(
        &mut app,
        EngineCommand::SetOutputLed {
            output_uuid: out.clone(),
            layout: Some(layout),
        },
    );
    let screens = |app: &mut VardaApp| {
        app.build_engine_state()
            .outputs
            .windows
            .iter()
            .find(|w| w.uuid == out)
            .and_then(|w| w.led.clone())
            .unwrap()
            .screens
    };
    let ids: Vec<String> = screens(&mut app).iter().map(|s| s.uuid.clone()).collect();
    let mut buses = Vec::new();
    for screen in &ids {
        buses.push(id(send(
            &mut app,
            EngineCommand::CreateLedScreenBus {
                output_uuid: out.clone(),
                screen_uuid: screen.clone(),
            },
        )));
    }
    let names: Vec<String> = buses
        .iter()
        .map(|b| app.production_buses().get(b).unwrap().name.clone())
        .collect();
    assert_eq!(names, ["Cube", "Cube 2"]);
    let now = screens(&mut app);
    assert_eq!(now[0].source, OutputSource::BusProgram(buses[0].clone()));
    assert_eq!(now[1].source, OutputSource::BusProgram(buses[1].clone()));
    let r = send(
        &mut app,
        EngineCommand::CreateLedScreenBus {
            output_uuid: out,
            screen_uuid: "nope".into(),
        },
    );
    assert!(matches!(r, CommandResult::Err { .. }), "{r:?}");
}

/// A lower third sent to a bus comes on over what the bus shows, inside the
/// part of it its LED screen shows — laid out for that band, not the 16:9
/// picture's foot — and goes off with Hide.
#[test]
fn a_lower_third_sent_to_a_bus_comes_on_in_its_screens_part() {
    use varda::engine::value::lower_third::{
        LowerThirdBar, LowerThirdMotion, LowerThirdRow, LowerThirdSettings,
    };
    use varda::engine::InputSource;
    let Some(mut app) = headless_app() else {
        return;
    };
    let (_picture, cube, _dir) = show(&mut app);
    let out = feed_output(&mut app);
    // The CUBE bus's middle band, rows 40–139 of its 320×180, fills a
    // 320×100 screen at the top of the feed.
    let band = LedScreen {
        fit: LedFit::Part {
            x: 0,
            y: 40,
            width: W,
            height: 100,
        },
        ..LedScreen::new(
            "Band",
            [W, 100],
            [0, 0],
            OutputSource::BusProgram(cube.clone()),
        )
    };
    let r = send(
        &mut app,
        EngineCommand::SetOutputLed {
            output_uuid: out.clone(),
            layout: Some(LedLayout {
                feed: [W, H],
                screens: vec![band],
                test_card: false,
            }),
        },
    );
    assert!(matches!(r, CommandResult::Ok), "{r:?}");
    let mut settings = LowerThirdSettings {
        rows: vec![LowerThirdRow {
            name: "Jonas Jonaitis".into(),
            title: "Moderatorius".into(),
            ..LowerThirdRow::default()
        }],
        targets: vec![cube.clone()],
        ..LowerThirdSettings::default()
    };
    settings.look.palette = 0;
    settings.look.plate = [1.0, 0.0, 0.0];
    settings.look.plate_opacity = 1.0;
    settings.look.bar = LowerThirdBar::None;
    settings.look.motion = LowerThirdMotion::Cut;
    settings.look.size = 0.18;
    let r = send(
        &mut app,
        EngineCommand::AddInput {
            source: InputSource::LowerThird {
                settings: Some(settings),
            },
            name: None,
            audio: None,
        },
    );
    let CommandResult::OkWithId {
        uuid: lower_channel,
    } = r
    else {
        panic!("{r:?}");
    };
    // Its input in no picture of its own: names on the wall only.
    send(
        &mut app,
        EngineCommand::SetChannelOpacity {
            channel_uuid: lower_channel,
            opacity: 0.0,
        },
    );
    let lower = app
        .build_engine_state()
        .mixer
        .channels
        .iter()
        .flat_map(|c| c.decks.clone())
        .find(|d| d.lower_third.is_some())
        .expect("the lower third")
        .uuid;
    let red_in_band = |app: &VardaApp| {
        let px = output_pixels(app, &out);
        let mut red = Vec::new();
        for y in 0..100 {
            for x in 0..W {
                let p = px[(y * W + x) as usize];
                if p[0] > 200 && p[1] < 60 && p[2] < 60 {
                    red.push((x, y));
                }
            }
        }
        red
    };
    render(&mut app);
    assert!(red_in_band(&app).is_empty(), "nothing before Show");
    send(
        &mut app,
        EngineCommand::LowerThirdShow {
            deck_uuid: lower.clone(),
            row: None,
        },
    );
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut red = Vec::new();
    while red.len() < 200 && std::time::Instant::now() < until {
        render(&mut app);
        std::thread::sleep(std::time::Duration::from_millis(20));
        red = red_in_band(&app);
    }
    assert!(
        red.len() >= 200,
        "its plate on the band: {} red pixels",
        red.len()
    );
    // In the band's lower left, inside it.
    let (xs, ys): (Vec<u32>, Vec<u32>) = red.iter().copied().unzip();
    let left = *xs.iter().max().unwrap() < W * 3 / 4;
    let low = ys.iter().sum::<u32>() / ys.len() as u32 > 50;
    assert!(left && low, "in the band's lower left");
    // Whole inside it — laid out for the band, not cut off at its foot as a
    // 16:9 picture's lower third would be.
    assert!(
        ys.iter().all(|y| *y < 97),
        "inside the band, not cut at its foot: lowest {}",
        ys.iter().max().unwrap()
    );
    // The rest of the band still the bus's own green.
    let px = output_pixels(&app, &out);
    assert!(
        near(px[(10 * W + W - 10) as usize], [0, 255, 0]),
        "the bus's picture under it"
    );
    send(&mut app, EngineCommand::LowerThirdHide { deck_uuid: lower });
    let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !red_in_band(&app).is_empty() && std::time::Instant::now() < until {
        render(&mut app);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(red_in_band(&app).is_empty(), "off with Hide");
}

/// A lower third on a bus, its own input off air with the window's tiles on
/// (its channel drawn only a few times a second): its wipe still moves on
/// every frame there, not in steps of three.
#[test]
fn a_lower_third_on_a_bus_moves_every_frame_with_its_input_off_air() {
    use varda::engine::value::lower_third::{
        LowerThirdBar, LowerThirdMotion, LowerThirdRow, LowerThirdSettings,
    };
    use varda::engine::InputSource;
    let Some(mut app) = headless_app() else {
        return;
    };
    app.set_ui_tiles(true);
    let (_picture, cube, _dir) = show(&mut app);
    let out = feed_output(&mut app);
    let band = LedScreen {
        fit: LedFit::Part {
            x: 0,
            y: 40,
            width: W,
            height: 100,
        },
        ..LedScreen::new(
            "Band",
            [W, 100],
            [0, 0],
            OutputSource::BusProgram(cube.clone()),
        )
    };
    let r = send(
        &mut app,
        EngineCommand::SetOutputLed {
            output_uuid: out.clone(),
            layout: Some(LedLayout {
                feed: [W, H],
                screens: vec![band],
                test_card: false,
            }),
        },
    );
    assert!(matches!(r, CommandResult::Ok), "{r:?}");
    let mut settings = LowerThirdSettings {
        rows: vec![LowerThirdRow {
            name: "Jonas Jonaitis".into(),
            title: "Moderatorius".into(),
            ..LowerThirdRow::default()
        }],
        targets: vec![cube.clone()],
        ..LowerThirdSettings::default()
    };
    settings.look.palette = 0;
    settings.look.plate = [1.0, 0.0, 0.0];
    settings.look.plate_opacity = 1.0;
    settings.look.bar = LowerThirdBar::None;
    settings.look.motion = LowerThirdMotion::Wipe;
    settings.look.motion_secs = 1.5;
    settings.look.size = 0.18;
    let lower_channel = id(send(
        &mut app,
        EngineCommand::AddInput {
            source: InputSource::LowerThird {
                settings: Some(settings),
            },
            name: None,
            audio: None,
        },
    ));
    send(
        &mut app,
        EngineCommand::SetChannelOpacity {
            channel_uuid: lower_channel,
            opacity: 0.0,
        },
    );
    let lower = app
        .build_engine_state()
        .mixer
        .channels
        .iter()
        .flat_map(|c| c.decks.clone())
        .find(|d| d.lower_third.is_some())
        .expect("the lower third")
        .uuid;
    let red_in_band = |app: &VardaApp| {
        let px = output_pixels(app, &out);
        (0..100 * W)
            .filter(|i| {
                let p = px[*i as usize];
                p[0] > 200 && p[1] < 60 && p[2] < 60
            })
            .count()
    };
    render(&mut app);
    send(
        &mut app,
        EngineCommand::LowerThirdShow {
            deck_uuid: lower,
            row: None,
        },
    );
    // One frame at a time, about 60 a second, through the wipe.
    let mut counts = Vec::new();
    let until = std::time::Instant::now() + std::time::Duration::from_millis(2500);
    while std::time::Instant::now() < until {
        app.render_mixer_frame();
        app.render_outputs();
        counts.push(red_in_band(&app));
        std::thread::sleep(std::time::Duration::from_millis(16));
    }
    let full = *counts.iter().max().unwrap();
    assert!(full > 200, "its plate on the band: {full}");
    // The frames part way through the plate's wipe, up to its being whole
    // (the text, coming after, covers some of it), and how many repeat the
    // one before.
    let whole = counts.iter().position(|c| *c == full).unwrap();
    let moving: Vec<usize> = counts[..whole]
        .iter()
        .copied()
        .filter(|c| *c > full / 10)
        .collect();
    let repeats = moving.windows(2).filter(|w| w[0] == w[1]).count();
    println!("wipe frames {}, repeats {repeats}: {moving:?}", moving.len());
    assert!(moving.len() >= 8, "a wipe over many frames: {}", moving.len());
    assert!(
        repeats * 5 < moving.len(),
        "the wipe stood still on {repeats} of {} frames",
        moving.len()
    );
}

/// A text input sent to a bus — its input in no picture of its own — comes
/// on over what the bus shows, inside the part its screen shows, laid out
/// for that part; hidden, it fades away; the bus's picture stays under it.
#[test]
fn a_text_sent_to_a_bus_comes_on_over_it_in_its_screens_part() {
    use varda::engine::value::text::TextSettings;
    use varda::engine::value::timer::Anchor;
    use varda::engine::InputSource;
    let Some(mut app) = headless_app() else {
        return;
    };
    let (_picture, cube, _dir) = show(&mut app);
    let out = feed_output(&mut app);
    let band = LedScreen {
        fit: LedFit::Part {
            x: 0,
            y: 40,
            width: W,
            height: 100,
        },
        ..LedScreen::new(
            "Band",
            [W, 100],
            [0, 0],
            OutputSource::BusProgram(cube.clone()),
        )
    };
    let r = send(
        &mut app,
        EngineCommand::SetOutputLed {
            output_uuid: out.clone(),
            layout: Some(LedLayout {
                feed: [W, H],
                screens: vec![band],
                test_card: false,
            }),
        },
    );
    assert!(matches!(r, CommandResult::Ok), "{r:?}");
    let mut settings = TextSettings {
        text: "PERTRAUKA".into(),
        targets: vec![cube.clone()],
        fade_secs: 0.2,
        ..TextSettings::default()
    };
    settings.look.colour = [255, 0, 0];
    settings.look.box_opacity = 1.0;
    settings.look.box_colour = [255, 0, 0];
    settings.look.shadow_opacity = 0.0;
    settings.look.size = 0.2;
    settings.look.anchor = Anchor::BottomLeft;
    let channel = id(send(
        &mut app,
        EngineCommand::AddInput {
            source: InputSource::Text {
                settings: Some(settings.clone()),
            },
            name: None,
            audio: None,
        },
    ));
    send(
        &mut app,
        EngineCommand::SetChannelOpacity {
            channel_uuid: channel,
            opacity: 0.0,
        },
    );
    let deck = app
        .build_engine_state()
        .mixer
        .channels
        .iter()
        .flat_map(|c| c.decks.clone())
        .find(|d| d.text.is_some())
        .expect("the text")
        .uuid;
    let red_in_band = |app: &VardaApp| {
        let px = output_pixels(app, &out);
        let mut red = Vec::new();
        for y in 0..100 {
            for x in 0..W {
                let p = px[(y * W + x) as usize];
                if p[0] > 200 && p[1] < 60 && p[2] < 60 {
                    red.push((x, y));
                }
            }
        }
        red
    };
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut red = Vec::new();
    while red.len() < 200 && std::time::Instant::now() < until {
        render(&mut app);
        std::thread::sleep(std::time::Duration::from_millis(20));
        red = red_in_band(&app);
    }
    assert!(red.len() >= 200, "its box on the band: {} red pixels", red.len());
    // In the band's lower left, whole inside it.
    let (xs, ys): (Vec<u32>, Vec<u32>) = red.iter().copied().unzip();
    assert!(*xs.iter().max().unwrap() < W * 3 / 4, "in the band's left");
    assert!(ys.iter().sum::<u32>() / ys.len() as u32 > 50, "in the band's lower half");
    assert!(ys.iter().all(|y| *y < 99), "inside the band, not cut at its foot");
    let px = output_pixels(&app, &out);
    assert!(
        near(px[(10 * W + W - 10) as usize], [0, 255, 0]),
        "the bus's picture under it"
    );
    // Hidden: gone, faded.
    settings.visible = false;
    let r = send(
        &mut app,
        EngineCommand::SetTextSettings {
            deck_uuid: deck,
            settings,
        },
    );
    assert!(matches!(r, CommandResult::Ok), "{r:?}");
    let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !red_in_band(&app).is_empty() && std::time::Instant::now() < until {
        render(&mut app);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(red_in_band(&app).is_empty(), "off when hidden");
}

/// A channel off air that a surface shows by itself is drawn every frame
/// — the surface is not a tile.
#[test]
fn a_channel_a_surface_shows_is_drawn_every_frame_off_air() {
    let Some(mut app) = headless_app() else {
        return;
    };
    app.set_ui_tiles(true);
    let (_picture, _cube, _dir) = show(&mut app);
    // A new input, on no bus.
    let uuid = id(send(
        &mut app,
        EngineCommand::AddInput {
            source: varda::engine::InputSource::Colour {
                color: [0.2, 0.4, 0.8, 1.0],
            },
            name: None,
            audio: None,
        },
    ));
    let channel = app
        .mixer_ref()
        .channels()
        .iter()
        .position(|c| c.uuid() == uuid)
        .expect("the new input");
    send(
        &mut app,
        EngineCommand::SetChannelOpacity {
            channel_uuid: uuid,
            opacity: 0.0,
        },
    );
    let r = send(
        &mut app,
        EngineCommand::AddSurface {
            name: "Side".into(),
            source: OutputSource::Channel(channel),
        },
    );
    assert!(!matches!(r, CommandResult::Err { .. }), "{r:?}");
    let before = app.mixer_ref().channels()[channel].frames_drawn();
    for _ in 0..12 {
        app.render_mixer_frame();
        app.render_outputs();
    }
    assert_eq!(
        app.mixer_ref().channels()[channel].frames_drawn() - before,
        12,
        "drawn every frame"
    );
}

/// A bus made with the master larger, the master then made smaller: a lower
/// third sent to it is laid out on the bus's picture as it is now, not below
/// it.
#[test]
fn a_lower_third_on_a_bus_after_the_master_shrinks_stays_on_it() {
    use varda::engine::value::lower_third::{
        LowerThirdBar, LowerThirdMotion, LowerThirdRow, LowerThirdSettings,
    };
    use varda::engine::InputSource;
    let Some(mut app) = headless_app() else {
        return;
    };
    let _ = show(&mut app);
    // Made with the master twice the size, which then goes back down.
    send(
        &mut app,
        EngineCommand::SetRenderResolution {
            width: W * 2,
            height: H * 2,
        },
    );
    let big = id(send(
        &mut app,
        EngineCommand::AddBus {
            name: "BIG".into(),
            width: W * 2,
            height: H * 2,
        },
    ));
    send(
        &mut app,
        EngineCommand::SetRenderResolution {
            width: W,
            height: H,
        },
    );
    let out = feed_output(&mut app);
    let screen = LedScreen {
        fit: LedFit::Stretch,
        ..LedScreen::new("All", [W, H], [0, 0], OutputSource::BusProgram(big.clone()))
    };
    let r = send(
        &mut app,
        EngineCommand::SetOutputLed {
            output_uuid: out.clone(),
            layout: Some(LedLayout {
                feed: [W, H],
                screens: vec![screen],
                test_card: false,
            }),
        },
    );
    assert!(matches!(r, CommandResult::Ok), "{r:?}");
    let mut settings = LowerThirdSettings {
        rows: vec![LowerThirdRow {
            name: "Ona Onaitė".into(),
            ..LowerThirdRow::default()
        }],
        targets: vec![big],
        ..LowerThirdSettings::default()
    };
    settings.look.palette = 0;
    settings.look.plate = [1.0, 0.0, 0.0];
    settings.look.plate_opacity = 1.0;
    settings.look.bar = LowerThirdBar::None;
    settings.look.motion = LowerThirdMotion::Cut;
    settings.look.size = 0.12;
    let r = send(
        &mut app,
        EngineCommand::AddInput {
            source: InputSource::LowerThird {
                settings: Some(settings),
            },
            name: None,
            audio: None,
        },
    );
    assert!(matches!(r, CommandResult::OkWithId { .. }), "{r:?}");
    let lower = app
        .build_engine_state()
        .mixer
        .channels
        .iter()
        .flat_map(|c| c.decks.clone())
        .find(|d| d.lower_third.is_some())
        .expect("the lower third")
        .uuid;
    send(
        &mut app,
        EngineCommand::LowerThirdShow {
            deck_uuid: lower,
            row: None,
        },
    );
    let red = |app: &VardaApp| {
        output_pixels(app, &out)
            .iter()
            .filter(|p| p[0] > 200 && p[1] < 60 && p[2] < 60)
            .count()
    };
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while red(&app) < 200 && std::time::Instant::now() < until {
        render(&mut app);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        red(&app) >= 200,
        "its plate on the bus's picture: {}",
        red(&app)
    );
}

// ── A screen that draws its picture at another size than it is ───────

/// Main shows a page of fine lines — one black column in four, the rest
/// white — and a second input, off Main, the page turned about: one white
/// column in four, the rest black. Returns the two inputs' ids.
fn page_show(app: &mut VardaApp) -> ([String; 2], tempfile::TempDir) {
    send(
        app,
        EngineCommand::SetRenderResolution {
            width: W,
            height: H,
        },
    );
    let dir = tempfile::tempdir().unwrap();
    let state = app.build_engine_state();
    let (a, b) = (
        state.mixer.channels[0].uuid.clone(),
        state.mixer.channels[1].uuid.clone(),
    );
    for (channel, name, (line, ground)) in [(&a, "page.png", (0, 255)), (&b, "turned.png", (255, 0))] {
        let path = dir.path().join(name);
        image::RgbaImage::from_fn(W, H, |x, _| {
            let v = if x.is_multiple_of(4) { line } else { ground };
            image::Rgba([v, v, v, 255])
        })
        .save(&path)
        .unwrap();
        id(send(
            app,
            EngineCommand::AddImageDeck {
                channel_uuid: channel.clone(),
                path,
            },
        ));
    }
    send(app, EngineCommand::SetCrossfader(0.0));
    ([a, b], dir)
}

/// An LED feed the size of Main with one screen, 160×90 at (80, 45), that
/// fits `source` into it: at half its size, each of the screen's pixels
/// over two of the picture's across and two down.
fn fitted_at_half(app: &mut VardaApp, out: &str, source: OutputSource) {
    let layout = LedLayout {
        feed: [W, H],
        screens: vec![LedScreen {
            fit: LedFit::Fit,
            ..LedScreen::new("Wall", [160, 90], [80, 45], source)
        }],
        test_card: false,
    };
    let r = send(
        app,
        EngineCommand::SetOutputLed {
            output_uuid: out.into(),
            layout: Some(layout),
        },
    );
    assert!(matches!(r, CommandResult::Ok), "{r:?}");
}

/// The page as the half-size screen of `fitted_at_half` shows it, along the
/// screen's middle line: each pixel `k` of the screen what it shows (red),
/// and whether every one is what `want` gives for it — within the output's
/// dither. The first that is not, else.
fn page_at_half(app: &VardaApp, out: &str, want: impl Fn(u32) -> u8) -> Result<(), String> {
    let px = output_pixels(app, out);
    for k in 4..156 {
        let got = px[(90 * W + 80 + k) as usize];
        let want = want(k);
        if !(0..3).all(|c| got[c].abs_diff(want) <= 3) {
            return Err(format!("the screen's pixel {k}: {got:?}, not {want}"));
        }
    }
    Ok(())
}

/// The average of the page's code values under each pixel of the half-size
/// screen: a black column and a white one — mid-grey, 128 — or two white.
fn coded(k: u32) -> u8 {
    if k.is_multiple_of(2) {
        128
    } else {
        255
    }
}

/// The same averaged as light: half the light of white is 188 as a code
/// value — the pale grey a fitted screen showed for a fine dark line.
fn as_light(k: u32) -> u8 {
    if k.is_multiple_of(2) {
        188
    } else {
        255
    }
}

/// The page turned about (the second input's) under each pixel of the
/// half-size screen, its code values averaged: a white column and a black
/// one — 128 — or two black.
fn turned(k: u32) -> u8 {
    if k.is_multiple_of(2) {
        128
    } else {
        0
    }
}

/// A screen that fits Main into half its size shows, in each of its pixels,
/// the average of the CODE values of the four it covers: a page of fine
/// black lines comes out mid-grey and white by turns, as a resize of the
/// page would have it. Averaged as light — as it was, and is still when told
/// so — the lines came out pale (188 for 128). The copy the screen filters
/// is made from the frame after it first asks.
#[test]
fn a_screen_fitted_at_half_size_averages_the_code_values_it_covers() {
    let Some(mut app) = headless_app() else {
        return;
    };
    let (_inputs, _dir) = page_show(&mut app);
    let out = feed_output(&mut app);
    fitted_at_half(&mut app, &out, OutputSource::Master);
    // The first frame it is drawn there is no copy yet: light.
    app.render_mixer_frame();
    app.render_outputs();
    page_at_half(&app, &out, as_light).expect("the first frame, before a copy is made");
    app.render_mixer_frame();
    app.render_outputs();
    page_at_half(&app, &out, coded).expect("from the second frame on");
    assert_eq!(app.screen_copies_kept(), (1, 1), "one copy: Main's");

    app.filter_screens_as_coded(false);
    render(&mut app);
    page_at_half(&app, &out, as_light).expect("told not to");
    assert_eq!(app.screen_copies_kept(), (0, 0), "and no copy kept");
    app.filter_screens_as_coded(true);
    render(&mut app);
    page_at_half(&app, &out, coded).expect("told to again");
}

/// A screen at its own pixels — Part of the picture, one pixel for one —
/// asks for no copy, and none is made; and the copy of a screen that asked
/// is let go two seconds after it last did.
#[test]
fn a_screen_at_its_own_pixels_keeps_no_copy() {
    let Some(mut app) = headless_app() else {
        return;
    };
    let (_inputs, _dir) = page_show(&mut app);
    let out = feed_output(&mut app);
    let own_pixels = |app: &mut VardaApp| {
        let layout = LedLayout {
            feed: [W, H],
            screens: vec![LedScreen {
                fit: LedFit::Part {
                    x: 40,
                    y: 30,
                    width: 160,
                    height: 90,
                },
                ..LedScreen::new("Wall", [160, 90], [80, 45], OutputSource::Master)
            }],
            test_card: false,
        };
        let r = send(
            app,
            EngineCommand::SetOutputLed {
                output_uuid: out.clone(),
                layout: Some(layout),
            },
        );
        assert!(matches!(r, CommandResult::Ok), "{r:?}");
    };
    own_pixels(&mut app);
    render(&mut app);
    assert_eq!(app.screen_copies_kept(), (0, 0), "at its own pixels: none");
    // Its pixels are the page's own: a black column every fourth.
    let px = output_pixels(&app, &out);
    for k in 0..160 {
        let got = px[(90 * W + 80 + k) as usize];
        let want = if (40 + k).is_multiple_of(4) { 0 } else { 255 };
        assert!(near(got, [want; 3]), "the screen's pixel {k}: {got:?}, not {want}");
    }

    fitted_at_half(&mut app, &out, OutputSource::Master);
    render(&mut app);
    assert_eq!(app.screen_copies_kept(), (1, 1), "fitted: one");
    own_pixels(&mut app);
    for _ in 0..100 {
        app.render_mixer_frame();
        app.render_outputs();
    }
    assert_eq!(app.screen_copies_kept(), (1, 1), "kept a while after the last asking");
    for _ in 0..40 {
        app.render_mixer_frame();
        app.render_outputs();
    }
    assert_eq!(app.screen_copies_kept(), (0, 0), "and let go two seconds on");
}

/// Two fitted screens that show two pictures each filter their own's copy:
/// Main's page on the one, a bus's — the page turned about — on the other.
#[test]
fn two_fitted_screens_each_filter_their_own_pictures_copy() {
    let Some(mut app) = headless_app() else {
        return;
    };
    let ([_, turned_page], _dir) = page_show(&mut app);
    let bus = id(send(
        &mut app,
        EngineCommand::AddBus {
            name: "SIDE".into(),
            width: W,
            height: H,
        },
    ));
    send(
        &mut app,
        EngineCommand::SetBusPreview {
            uuid: bus.clone(),
            input: BusInputRef::Channel(turned_page),
        },
    );
    send(&mut app, EngineCommand::BusCut { uuid: bus.clone() });
    let out = feed_output(&mut app);
    let layout = LedLayout {
        feed: [W, H],
        screens: vec![
            LedScreen {
                fit: LedFit::Fit,
                ..LedScreen::new("Wall", [160, 90], [80, 45], OutputSource::Master)
            },
            LedScreen {
                fit: LedFit::Fit,
                ..LedScreen::new("Side", [64, 36], [250, 140], OutputSource::BusProgram(bus))
            },
        ],
        test_card: false,
    };
    let r = send(
        &mut app,
        EngineCommand::SetOutputLed {
            output_uuid: out.clone(),
            layout: Some(layout),
        },
    );
    assert!(matches!(r, CommandResult::Ok), "{r:?}");
    render(&mut app);
    assert_eq!(app.screen_copies_kept(), (2, 2), "one copy for each picture");
    page_at_half(&app, &out, coded).expect("Main's page on the wall");
    // The side screen is the turned page at a fifth: five columns to a
    // pixel, one or two of them white — dark grey. (Main's page there would
    // be light grey.)
    let px = output_pixels(&app, &out);
    for (x, y) in [(255, 145), (280, 158), (308, 170)] {
        let got = px[(y * W + x) as usize];
        assert!(
            got[0] > 30 && got[0] < 125 && got[0] == got[1],
            "the bus's turned page on the side screen at {x},{y}: {got:?}"
        );
    }
}

/// The copy is of what the screen names, not of the texture that held it:
/// Main is one input's own picture while that input alone shows, and
/// another's the moment the crossfader is thrown over. The very frame that
/// happens the fitted screen shows the NEW picture, filtered as code values
/// — not one frame of the pale light average, nor the copy of the picture
/// before. (The second input shows the page turned about.)
#[test]
fn a_fitted_screen_keeps_its_weight_the_frame_main_is_made_another_way() {
    let Some(mut app) = headless_app() else {
        return;
    };
    let (_inputs, _dir) = page_show(&mut app);
    let out = feed_output(&mut app);
    fitted_at_half(&mut app, &out, OutputSource::Master);
    render(&mut app);
    page_at_half(&app, &out, coded).expect("the first input alone on Main");
    for (step, crossfader) in [1.0_f32, 0.0, 1.0, 0.0].into_iter().enumerate() {
        send(&mut app, EngineCommand::SetCrossfader(crossfader));
        app.render_mixer_frame();
        app.render_outputs();
        let want: fn(u32) -> u8 = if crossfader > 0.5 { turned } else { coded };
        page_at_half(&app, &out, want)
            .unwrap_or_else(|e| panic!("step {step}, the crossfader at {crossfader}, its first frame: {e}"));
    }
}

/// A screen that fits a BUS into half its size filters code values too —
/// the bus showing an input by itself; and the frame the bus is cut to
/// another input the screen shows that one's picture, filtered so: not the
/// copy of the one before, nor a frame of light.
#[test]
fn a_screen_fitted_to_a_bus_averages_code_values_through_a_cut() {
    let Some(mut app) = headless_app() else {
        return;
    };
    let ([a, b], _dir) = page_show(&mut app);
    let bus = id(send(
        &mut app,
        EngineCommand::AddBus {
            name: "WALL".into(),
            width: W,
            height: H,
        },
    ));
    let put_on = |app: &mut VardaApp, input: &String| {
        send(
            app,
            EngineCommand::SetBusPreview {
                uuid: bus.clone(),
                input: BusInputRef::Channel(input.clone()),
            },
        );
        send(app, EngineCommand::BusCut { uuid: bus.clone() });
    };
    put_on(&mut app, &b);
    let out = feed_output(&mut app);
    fitted_at_half(&mut app, &out, OutputSource::BusProgram(bus.clone()));
    render(&mut app);
    page_at_half(&app, &out, turned).expect("the bus showing the second input");
    put_on(&mut app, &a);
    app.render_mixer_frame();
    app.render_outputs();
    page_at_half(&app, &out, coded).expect("the frame it is cut to the first");
    put_on(&mut app, &b);
    app.render_mixer_frame();
    app.render_outputs();
    page_at_half(&app, &out, turned).expect("and the frame it is cut back");
}

/// A surface — a plain rectangle over the middle of an output — that shows
/// all of Main in half its size filters code values as an LED screen does.
#[test]
fn a_surface_that_draws_main_at_half_size_averages_code_values() {
    let Some(mut app) = headless_app() else {
        return;
    };
    let (_inputs, _dir) = page_show(&mut app);
    let out = feed_output(&mut app);
    let r = send(
        &mut app,
        EngineCommand::AddPolygonSurface {
            name: "Middle".into(),
            vertices: vec![[0.25, 0.25], [0.75, 0.25], [0.75, 0.75], [0.25, 0.75]],
            source: OutputSource::Master,
        },
    );
    assert!(!matches!(r, CommandResult::Err { .. }), "{r:?}");
    let surface = app
        .build_engine_state()
        .outputs
        .surfaces
        .iter()
        .find(|s| s.name == "Middle")
        .expect("the surface")
        .uuid
        .clone();
    let r = send(
        &mut app,
        EngineCommand::AssignSurfaceToOutput {
            output_uuid: out.clone(),
            surface_uuid: surface.clone(),
        },
    );
    assert!(!matches!(r, CommandResult::Err { .. }), "{r:?}");
    render(&mut app);
    // The rectangle is 160×90 at (80, 45): the page across it at half size.
    page_at_half(&app, &out, coded).expect("a surface at half size");
    app.filter_screens_as_coded(false);
    render(&mut app);
    page_at_half(&app, &out, as_light).expect("told not to");
    app.filter_screens_as_coded(true);
    render(&mut app);
    assert_eq!(app.screen_copies_kept(), (1, 1), "Main's copy again");

    // A surface that shows a LAYER's own picture filters its copy too: a
    // copy is of a picture as a screen shows it, whatever it is.
    let r = send(
        &mut app,
        EngineCommand::SetSurfaceSource {
            uuid: surface,
            source: OutputSource::Deck(0, 0),
        },
    );
    assert!(!matches!(r, CommandResult::Err { .. }), "{r:?}");
    for _ in 0..130 {
        app.render_mixer_frame();
        app.render_outputs();
    }
    assert_eq!(app.screen_copies_kept(), (1, 1), "the layer's picture's copy, Main's let go");
    page_at_half(&app, &out, coded).expect("a layer's own picture at half size");
}

/// Names that stand for one picture share one copy: a screen that shows
/// Main and one that shows a bus which shows Main — as a new bus does —
/// make one copy between them, and each shows the page.
#[test]
fn screens_that_name_one_picture_share_its_copy() {
    let Some(mut app) = headless_app() else {
        return;
    };
    let (_inputs, _dir) = page_show(&mut app);
    let bus = id(send(
        &mut app,
        EngineCommand::AddBus {
            name: "PGM".into(),
            width: W,
            height: H,
        },
    ));
    let out = feed_output(&mut app);
    let layout = LedLayout {
        feed: [W, H],
        // (The side screen is drawn first, and has the copy; the wall,
        // which names the bus, shares it.)
        screens: vec![
            LedScreen {
                fit: LedFit::Fit,
                ..LedScreen::new("Side", [64, 36], [250, 140], OutputSource::Master)
            },
            LedScreen {
                fit: LedFit::Fit,
                ..LedScreen::new("Wall", [160, 90], [80, 45], OutputSource::BusProgram(bus))
            },
        ],
        test_card: false,
    };
    let r = send(
        &mut app,
        EngineCommand::SetOutputLed {
            output_uuid: out.clone(),
            layout: Some(layout),
        },
    );
    assert!(matches!(r, CommandResult::Ok), "{r:?}");
    render(&mut app);
    assert_eq!(app.screen_copies_kept(), (2, 1), "two names, one copy");
    page_at_half(&app, &out, coded).expect("the bus's screen: Main's page");
    // The side screen is Main at a fifth: five columns to a pixel, a black
    // one or two among them — grey, neither black nor white.
    let px = output_pixels(&app, &out);
    for (x, y) in [(255, 145), (280, 158), (308, 170)] {
        let got = px[(y * W + x) as usize];
        assert!(got[0] > 150 && got[0] < 250 && got[0] == got[1], "the side screen at {x},{y}: {got:?}");
    }
}

/// A picture half solid over nothing is as bright on a fitted screen as it
/// is anywhere: a screen shows a picture's colours as they are held — white
/// half solid over nothing is mid-light, 188 as a code value — and so does
/// the copy it filters. (A copy that took the colour for one weighted by
/// its solidity, as a layer's copy of an input is, showed it at 127; and
/// light that lies where nothing is solid, a glow's, it lost.)
#[test]
fn a_fitted_screen_shows_a_half_solid_picture_as_bright_as_it_is() {
    let Some(mut app) = headless_app() else {
        return;
    };
    send(
        &mut app,
        EngineCommand::SetRenderResolution {
            width: W,
            height: H,
        },
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("half-solid.png");
    image::RgbaImage::from_pixel(W, H, image::Rgba([255, 255, 255, 128]))
        .save(&path)
        .unwrap();
    let input = app.build_engine_state().mixer.channels[0].uuid.clone();
    id(send(
        &mut app,
        EngineCommand::AddImageDeck {
            channel_uuid: input,
            path,
        },
    ));
    send(&mut app, EngineCommand::SetCrossfader(0.0));
    let out = feed_output(&mut app);
    fitted_at_half(&mut app, &out, OutputSource::Master);
    app.render_mixer_frame();
    app.render_outputs();
    page_at_half(&app, &out, |_| 188).expect("the first frame, filtered as light");
    render(&mut app);
    assert_eq!(app.screen_copies_kept(), (1, 1), "a copy is being filtered");
    page_at_half(&app, &out, |_| 188).expect("and as its code values: as bright");
}

/// In a show that blends edges no surface is given a copy: where two
/// surfaces overlap, one a plain rectangle and one warped, both are to be
/// filtered the one way — light, as before.
#[test]
fn a_show_that_blends_edges_filters_every_surface_as_light() {
    let Some(mut app) = headless_app() else {
        return;
    };
    let (_inputs, _dir) = page_show(&mut app);
    let out = feed_output(&mut app);
    let r = send(
        &mut app,
        EngineCommand::AddPolygonSurface {
            name: "Middle".into(),
            vertices: vec![[0.25, 0.25], [0.75, 0.25], [0.75, 0.75], [0.25, 0.75]],
            source: OutputSource::Master,
        },
    );
    assert!(!matches!(r, CommandResult::Err { .. }), "{r:?}");
    let surface = app
        .build_engine_state()
        .outputs
        .surfaces
        .iter()
        .find(|s| s.name == "Middle")
        .expect("the surface")
        .uuid
        .clone();
    let r = send(
        &mut app,
        EngineCommand::AssignSurfaceToOutput {
            output_uuid: out.clone(),
            surface_uuid: surface,
        },
    );
    assert!(!matches!(r, CommandResult::Err { .. }), "{r:?}");
    render(&mut app);
    page_at_half(&app, &out, coded).expect("blending no edges");
    let r = send(
        &mut app,
        EngineCommand::SetEdgeBlendMode {
            output_uuid: out.clone(),
            mode: varda::engine::value::render::EdgeBlendMode::Auto,
        },
    );
    assert!(!matches!(r, CommandResult::Err { .. }), "{r:?}");
    render(&mut app);
    page_at_half(&app, &out, as_light).expect("blending edges");
}

/// What an output of a size of its own shows of the page (`page_show`)
/// along its middle — a row of it, or, turned a quarter, a column: every
/// pixel `k` but the four at each end against what `want` gives for it,
/// within the output's dither. The first that is not, else.
fn page_along(
    app: &VardaApp,
    out: &str,
    (wide, high): (u32, u32),
    down: bool,
    want: impl Fn(u32) -> u8,
) -> Result<(), String> {
    let px = output_pixels(app, out);
    assert_eq!(px.len(), (wide * high) as usize, "the output's own size");
    let long = if down { high } else { wide };
    for k in 4..long - 4 {
        let at = if down { k * wide + wide / 2 } else { high / 2 * wide + k };
        let (got, want) = (px[at as usize], want(k));
        if !(0..3).all(|c| got[c].abs_diff(want) <= 3) {
            return Err(format!("the output's pixel {k}: {got:?}, not {want}"));
        }
    }
    Ok(())
}

/// The page at its own size: a black column every fourth, white between.
fn page_itself(k: u32) -> u8 {
    if k.is_multiple_of(4) {
        0
    } else {
        255
    }
}

/// A recording or a stream at half the show's size — 1080 lines of a show
/// of 2160 — shows, in each of its pixels, the average of the CODE values
/// of the four it covers, as a screen fitted so does: a page of fine black
/// lines comes out mid-grey and white by turns. Averaged as light, as it
/// was — and is still when told so — the lines were pale in the file (188
/// for 128). It filters the same copy a screen would — made the very frame
/// it first sends, which is the file's first: it asks before the copies
/// are made, where a screen asks as it is drawn.
#[test]
fn a_recording_or_a_stream_at_half_the_shows_size_averages_code_values() {
    for target in [OutputTarget::Record, OutputTarget::Stream] {
        let Some(mut app) = headless_app() else {
            return;
        };
        let (_inputs, _dir) = page_show(&mut app);
        let half = (W / 2, H / 2);
        let out = app.add_sized_output_for_test(target.clone(), OutputSource::Master, half);
        // Its very first frame too: that one is in the file.
        app.render_mixer_frame();
        app.render_outputs();
        page_along(&app, &out, half, false, coded)
            .unwrap_or_else(|e| panic!("{target:?}, the first frame it sends: {e}"));
        app.render_mixer_frame();
        app.render_outputs();
        page_along(&app, &out, half, false, coded)
            .unwrap_or_else(|e| panic!("{target:?}, the second: {e}"));
        assert_eq!(app.screen_copies_kept(), (1, 1), "{target:?}: one copy, Main's");

        app.filter_screens_as_coded(false);
        render(&mut app);
        page_along(&app, &out, half, false, as_light)
            .unwrap_or_else(|e| panic!("{target:?}, told not to: {e}"));
        assert_eq!(app.screen_copies_kept(), (0, 0), "{target:?}: and no copy kept");
        app.filter_screens_as_coded(true);
        render(&mut app);
        page_along(&app, &out, half, false, coded)
            .unwrap_or_else(|e| panic!("{target:?}, told to again: {e}"));
    }
}

/// An output the size of its picture shows it pixel for pixel and asks for
/// no copy — nor does one turned a quarter, whose width is the picture's
/// height; turned AND half the size, it filters the copy like any other,
/// the page's columns running down it.
#[test]
fn an_output_the_size_of_its_picture_asks_for_no_copy_turned_or_not() {
    let Some(mut app) = headless_app() else {
        return;
    };
    let (_inputs, _dir) = page_show(&mut app);
    let own = app.add_sized_output_for_test(OutputTarget::Record, OutputSource::Master, (W, H));
    let turned_own =
        app.add_sized_output_for_test(OutputTarget::Record, OutputSource::Master, (H, W));
    let turn = |app: &mut VardaApp, out: &String| {
        let r = send(
            app,
            EngineCommand::SetOutputRotation {
                output_uuid: out.clone(),
                rotation: varda::engine::value::render::OutputRotation::Deg90,
            },
        );
        assert!(matches!(r, CommandResult::Ok), "{r:?}");
    };
    turn(&mut app, &turned_own);
    render(&mut app);
    render(&mut app);
    page_along(&app, &own, (W, H), false, page_itself).expect("its own size");
    page_along(&app, &turned_own, (H, W), true, page_itself).expect("turned, its own size");
    assert_eq!(app.screen_copies_kept(), (0, 0), "nobody asked for a copy");

    let turned_half =
        app.add_sized_output_for_test(OutputTarget::Record, OutputSource::Master, (H / 2, W / 2));
    turn(&mut app, &turned_half);
    render(&mut app);
    render(&mut app);
    page_along(&app, &turned_half, (H / 2, W / 2), true, coded).expect("turned, at half size");
    assert_eq!(app.screen_copies_kept(), (1, 1), "the one that draws it scaled asked");
    page_along(&app, &own, (W, H), false, page_itself).expect("its own size, still");
}

/// A recording of a bus at half size follows the bus: the frame the bus is
/// cut to another input, the copy it filters is that input's.
#[test]
fn a_recording_of_a_bus_at_half_size_averages_code_values_through_a_cut() {
    let Some(mut app) = headless_app() else {
        return;
    };
    let ([a, b], _dir) = page_show(&mut app);
    let bus = id(send(
        &mut app,
        EngineCommand::AddBus {
            name: "WALL".into(),
            width: W,
            height: H,
        },
    ));
    let put_on = |app: &mut VardaApp, input: &String| {
        send(
            app,
            EngineCommand::SetBusPreview {
                uuid: bus.clone(),
                input: BusInputRef::Channel(input.clone()),
            },
        );
        send(app, EngineCommand::BusCut { uuid: bus.clone() });
    };
    put_on(&mut app, &b);
    let half = (W / 2, H / 2);
    let out = app.add_sized_output_for_test(
        OutputTarget::Record,
        OutputSource::BusProgram(bus.clone()),
        half,
    );
    render(&mut app);
    render(&mut app);
    page_along(&app, &out, half, false, turned).expect("the bus showing the second input");
    put_on(&mut app, &a);
    app.render_mixer_frame();
    app.render_outputs();
    page_along(&app, &out, half, false, coded).expect("the frame it is cut to the first");
    put_on(&mut app, &b);
    app.render_mixer_frame();
    app.render_outputs();
    page_along(&app, &out, half, false, turned).expect("and the frame it is cut back");
}

/// A half-solid picture is as bright in a half-size recording filtered as
/// code values as it was filtered as light: the copy is of the picture as
/// an output shows it, its transparency not weighed in twice.
#[test]
fn a_half_size_recording_shows_a_half_solid_picture_as_bright_as_it_is() {
    let Some(mut app) = headless_app() else {
        return;
    };
    send(
        &mut app,
        EngineCommand::SetRenderResolution {
            width: W,
            height: H,
        },
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("half-solid.png");
    image::RgbaImage::from_pixel(W, H, image::Rgba([255, 255, 255, 128]))
        .save(&path)
        .unwrap();
    let input = app.build_engine_state().mixer.channels[0].uuid.clone();
    id(send(
        &mut app,
        EngineCommand::AddImageDeck {
            channel_uuid: input,
            path,
        },
    ));
    send(&mut app, EngineCommand::SetCrossfader(0.0));
    let half = (W / 2, H / 2);
    let out = app.add_sized_output_for_test(OutputTarget::Record, OutputSource::Master, half);
    app.filter_screens_as_coded(false);
    render(&mut app);
    page_along(&app, &out, half, false, |_| 188).expect("filtered as light");
    app.filter_screens_as_coded(true);
    render(&mut app);
    assert_eq!(app.screen_copies_kept(), (1, 1), "a copy is being filtered");
    page_along(&app, &out, half, false, |_| 188).expect("and as its code values: as bright");
}

/// A recording that hands transparency on — its file keeps an alpha
/// channel — is given the picture's light untouched, weighted as it is:
/// whoever reads the file un-weights it. It asks for no copy.
#[test]
fn a_half_size_recording_that_keeps_transparency_is_filtered_as_light() {
    let Some(mut app) = headless_app() else {
        return;
    };
    let (_inputs, _dir) = page_show(&mut app);
    let half = (W / 2, H / 2);
    let out = app.add_sized_output_for_test(
        OutputTarget::Recording {
            path: String::new(),
            codec: varda::engine::value::render::RecordingCodec::HapAlpha,
            audio_device: None,
        },
        OutputSource::Master,
        half,
    );
    render(&mut app);
    render(&mut app);
    page_along(&app, &out, half, false, as_light).expect("light, as it was");
    assert_eq!(app.screen_copies_kept(), (0, 0), "and no copy asked for");
}

/// In a show that blends edges an output of another size than its picture
/// is filtered as light too, as every surface is: one rule for all that
/// may lie over one another.
#[test]
fn in_a_show_that_blends_edges_a_half_size_recording_is_filtered_as_light() {
    let Some(mut app) = headless_app() else {
        return;
    };
    let (_inputs, _dir) = page_show(&mut app);
    let half = (W / 2, H / 2);
    let out = app.add_sized_output_for_test(OutputTarget::Record, OutputSource::Master, half);
    let other = feed_output(&mut app);
    render(&mut app);
    render(&mut app);
    page_along(&app, &out, half, false, coded).expect("blending no edges");
    let r = send(
        &mut app,
        EngineCommand::SetEdgeBlendMode {
            output_uuid: other,
            mode: varda::engine::value::render::EdgeBlendMode::Auto,
        },
    );
    assert!(!matches!(r, CommandResult::Err { .. }), "{r:?}");
    render(&mut app);
    page_along(&app, &out, half, false, as_light).expect("blending edges");
}

/// A recording of a bus that is a part of the picture — an LED wall's strip
/// of it — at the part's own size shows it pixel for pixel and asks for no
/// copy: it is the part's size that tells, not the whole picture's. At half
/// the part's size it asks.
#[test]
fn a_recording_of_a_part_of_the_picture_at_the_parts_size_asks_for_no_copy() {
    let Some(mut app) = headless_app() else {
        return;
    };
    let ([a, _b], _dir) = page_show(&mut app);
    let bus = id(send(
        &mut app,
        EngineCommand::AddBus {
            name: "WALL".into(),
            width: W,
            height: H,
        },
    ));
    let part = (W / 2, H / 2);
    let r = send(
        &mut app,
        EngineCommand::SetBusCanvasRegion {
            uuid: bus.clone(),
            width: part.0,
            height: part.1,
            origin_x: 80,
            origin_y: 44,
        },
    );
    assert!(matches!(r, CommandResult::Ok), "{r:?}");
    send(
        &mut app,
        EngineCommand::SetBusPreview {
            uuid: bus.clone(),
            input: BusInputRef::Channel(a),
        },
    );
    send(&mut app, EngineCommand::BusCut { uuid: bus.clone() });
    let own = app.add_sized_output_for_test(
        OutputTarget::Record,
        OutputSource::BusProgram(bus.clone()),
        part,
    );
    render(&mut app);
    render(&mut app);
    assert_eq!(app.screen_copies_kept(), (0, 0), "the part at its own size: no copy");
    let as_it_is = output_pixels(&app, &own);
    assert!(
        as_it_is.iter().any(|p| p[0] > 200) && as_it_is.iter().any(|p| p[0] < 100),
        "the bus's picture is there: lines and ground"
    );

    let half = app.add_sized_output_for_test(
        OutputTarget::Record,
        OutputSource::BusProgram(bus),
        (part.0 / 2, part.1 / 2),
    );
    render(&mut app);
    render(&mut app);
    assert_eq!(app.screen_copies_kept(), (1, 1), "at half the part's size: one");
    assert_eq!(output_pixels(&app, &own), as_it_is, "the one at its own size as it was");
    assert_eq!(
        output_pixels(&app, &half).len(),
        (part.0 / 2 * (part.1 / 2)) as usize
    );
}

/// Columns solid white and wholly clear by turns, recorded at half size: an
/// output that keeps no transparency shows the clear ones black, so each of
/// its pixels is the mid-grey of a white and a black one (128) — the copy
/// is of the colours as they are held, not weighed by how solid they are,
/// which made it 188 — and what it holds of how solid they were is their
/// plain average, a half.
#[test]
fn a_half_size_recording_of_solid_and_clear_columns_is_their_mid_grey() {
    let Some(mut app) = headless_app() else {
        return;
    };
    send(
        &mut app,
        EngineCommand::SetRenderResolution {
            width: W,
            height: H,
        },
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("columns.png");
    image::RgbaImage::from_fn(W, H, |x, _| {
        if x.is_multiple_of(2) {
            image::Rgba([255, 255, 255, 255])
        } else {
            image::Rgba([0, 0, 0, 0])
        }
    })
    .save(&path)
    .unwrap();
    let input = app.build_engine_state().mixer.channels[0].uuid.clone();
    id(send(
        &mut app,
        EngineCommand::AddImageDeck {
            channel_uuid: input,
            path,
        },
    ));
    send(&mut app, EngineCommand::SetCrossfader(0.0));
    let half = (W / 2, H / 2);
    let out = app.add_sized_output_for_test(OutputTarget::Record, OutputSource::Master, half);
    render(&mut app);
    render(&mut app);
    assert_eq!(app.screen_copies_kept(), (1, 1), "a copy is being filtered");
    page_along(&app, &out, half, false, |_| 128).expect("the mid-grey of white and black");
    let px = output_pixels(&app, &out);
    let middle = px[(half.1 / 2 * half.0 + half.0 / 2) as usize];
    assert!(middle[3].abs_diff(128) <= 2, "half solid: {middle:?}");
    app.filter_screens_as_coded(false);
    render(&mut app);
    page_along(&app, &out, half, false, |_| 188).expect("as light: half the light of white");
}

/// Only a running output that draws its picture plainly asks for a copy
/// before the copies are made: not one that is stopped, nor one that draws
/// an LED screen or a surface — those ask, or do not, as they are drawn.
/// Each here is half the show's size and would ask were it taken for a
/// plain one; none draws anything scaled, and no copy is made.
#[test]
fn only_a_running_output_that_draws_its_picture_plainly_asks_ahead() {
    let Some(mut app) = headless_app() else {
        return;
    };
    let (_inputs, _dir) = page_show(&mut app);
    let half = (W / 2, H / 2);
    let sized = |app: &mut VardaApp| {
        app.add_sized_output_for_test(OutputTarget::Record, OutputSource::Master, half)
    };

    let stopped = sized(&mut app);
    let r = send(
        &mut app,
        EngineCommand::StopOutput {
            output_uuid: stopped,
        },
    );
    assert!(matches!(r, CommandResult::Ok), "{r:?}");
    render(&mut app);
    render(&mut app);
    assert_eq!(app.screen_copies_kept(), (0, 0), "a stopped output");

    // An LED screen showing its part of the picture pixel for pixel.
    let screens = sized(&mut app);
    let r = send(
        &mut app,
        EngineCommand::SetOutputLed {
            output_uuid: screens.clone(),
            layout: Some(LedLayout {
                feed: [half.0, half.1],
                screens: vec![LedScreen {
                    fit: LedFit::Part {
                        x: 40,
                        y: 30,
                        width: half.0,
                        height: half.1,
                    },
                    ..LedScreen::new("Wall", [half.0, half.1], [0, 0], OutputSource::Master)
                }],
                test_card: false,
            }),
        },
    );
    assert!(matches!(r, CommandResult::Ok), "{r:?}");
    render(&mut app);
    render(&mut app);
    assert_eq!(app.screen_copies_kept(), (0, 0), "one that draws an LED screen at its own pixels");
    let px = output_pixels(&app, &screens);
    assert!(
        px.iter().any(|p| p[0] > 200) && px.iter().any(|p| p[0] < 100),
        "its screen shows the page"
    );

    // A surface that is no plain rectangle filters light, and asks for none.
    let surfaces = sized(&mut app);
    let r = send(
        &mut app,
        EngineCommand::AddPolygonSurface {
            name: "Wedge".into(),
            vertices: vec![[0.1, 0.1], [0.9, 0.2], [0.5, 0.9]],
            source: OutputSource::Master,
        },
    );
    assert!(!matches!(r, CommandResult::Err { .. }), "{r:?}");
    let surface = app
        .build_engine_state()
        .outputs
        .surfaces
        .iter()
        .find(|s| s.name == "Wedge")
        .expect("the surface")
        .uuid
        .clone();
    let r = send(
        &mut app,
        EngineCommand::AssignSurfaceToOutput {
            output_uuid: surfaces,
            surface_uuid: surface,
        },
    );
    assert!(!matches!(r, CommandResult::Err { .. }), "{r:?}");
    render(&mut app);
    render(&mut app);
    assert_eq!(app.screen_copies_kept(), (0, 0), "one that draws a surface of another shape");
}

/// What a recording at half the show's size costs a frame: a show of 2160
/// lines — a generator, drawn anew every frame — with no output, with a
/// 1920×1080 recording filtered as light (as it was), and filtered as code
/// values (the copy of Main, made once a frame, and the same filter); and
/// the last with a second such output beside it (a stream: it shares the
/// copy). Three hundred frames of each, waited for. A measurement, run by
/// hand (`-- --ignored --nocapture`).
#[test]
#[ignore = "a measurement"]
fn cost_of_a_half_size_recording() {
    let timed = |outputs: usize, coded: bool| -> Option<f64> {
        let mut app = headless_app()?;
        send(
            &mut app,
            EngineCommand::SetRenderResolution {
                width: 3840,
                height: 2160,
            },
        );
        let input = app.build_engine_state().mixer.channels[0].uuid.clone();
        id(send(
            &mut app,
            EngineCommand::AddDeck {
                channel_uuid: input,
                shader_name: "checkerboard".into(),
            },
        ));
        send(&mut app, EngineCommand::SetCrossfader(0.0));
        app.filter_screens_as_coded(coded);
        for _ in 0..outputs {
            app.add_sized_output_for_test(OutputTarget::Record, OutputSource::Master, (1920, 1080));
        }
        let frames = |app: &mut VardaApp, n: u32| {
            for _ in 0..n {
                app.render_mixer_frame();
                app.render_outputs();
            }
            let _ = app
                .gpu_context()
                .device
                .poll(wgpu::PollType::wait_indefinitely());
        };
        frames(&mut app, 30);
        let started = std::time::Instant::now();
        frames(&mut app, 300);
        Some(started.elapsed().as_secs_f64() * 1000.0 / 300.0)
    };
    for (what, outputs, coded) in [
        ("no output", 0, true),
        ("a 1080-line recording filtered as light", 1, false),
        ("a 1080-line recording filtered as code values", 1, true),
        ("a recording and a stream, as light", 2, false),
        ("a recording and a stream, as code values", 2, true),
    ] {
        let Some(ms) = timed(outputs, coded) else {
            return;
        };
        println!("2160 lines, {what}: a frame {ms:.3} ms");
    }
}
