//! Clips going on and off air, as vMix inputs do: a new clip waits on its
//! first frame, plays as it goes on air, pauses and goes back to its start as
//! it leaves — each switchable (Auto Play, Auto Pause, Auto Restart). A sound
//! file plays the same way, with nothing to see.
//!
//! Test clips are made with the `ffmpeg` command-line tool; without it these
//! tests skip.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use varda::app::VardaApp;
use varda::bus::BusInputRef;
use varda::engine::value::video::AutoPlayback;
use varda::engine::{CommandResult, EngineCommand};
use varda::mixer::MainSource;

mod common;

fn send_cmd(app: &mut VardaApp, cmd: EngineCommand) -> CommandResult {
    let tx = app.command_sender();
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    tx.send((cmd, Some(reply_tx))).unwrap();
    varda::testing::reply_of(app, reply_rx)
}

#[allow(clippy::needless_pass_by_value)] // Takes the reply straight from `send_cmd`.
fn ok(result: CommandResult) {
    assert!(matches!(result, CommandResult::Ok), "{result:?}");
}

fn ffmpeg(args: &[&str]) -> bool {
    std::process::Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error"])
        .args(args)
        .status()
        .is_ok_and(|s| s.success())
}

/// A six-second red clip with a tone, or `None` without the ffmpeg tool.
fn red_clip(dir: &Path) -> Option<PathBuf> {
    let path = dir.join("red.mp4");
    let made = ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=red:s=64x36:r=25:d=6",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=1000:duration=6",
        "-c:v",
        "mpeg4",
        "-c:a",
        "aac",
        "-shortest",
        path.to_str().unwrap(),
    ]);
    if made {
        Some(path)
    } else {
        eprintln!("ffmpeg not available — skipping");
        None
    }
}

/// An app in the vMix way with nothing on Main, and a clip on the first
/// channel: (app, first channel, clip deck, first video bus).
fn rig(path: &Path) -> Option<(VardaApp, String, String, String)> {
    let gpu = common::headless_gpu()?;
    let mut app = VardaApp::new(gpu, &varda::testing::headless_config()).expect("VardaApp::new");
    ok(send_cmd(
        &mut app,
        EngineCommand::SetMixMode {
            mode: varda::mixer::MixMode::Program,
        },
    ));
    let state = app.build_engine_state();
    let ch = state.mixer.channels[0].uuid.clone();
    let bus = state.buses[0].uuid.clone();
    let deck = match send_cmd(
        &mut app,
        EngineCommand::AddVideoDeck {
            channel_uuid: ch.clone(),
            path: path.to_path_buf(),
        },
    ) {
        CommandResult::OkWithId { uuid } => uuid,
        other => panic!("the clip did not load: {other:?}"),
    };
    Some((app, ch, deck, bus))
}

/// Render frames for `secs`.
fn run(app: &mut VardaApp, secs: f64) {
    let end = Instant::now() + Duration::from_secs_f64(secs);
    while Instant::now() < end {
        app.render_mixer_frame();
        std::thread::sleep(Duration::from_millis(8));
    }
}

fn playback(app: &VardaApp, deck: &str) -> varda::video::PlaybackSnapshot {
    let (ch, d) = app.mixer_ref().find_deck_by_uuid(deck).expect("the deck");
    app.mixer_ref().channels()[ch].decks[d]
        .deck
        .playback_snapshot()
        .expect("a clip")
}

fn take(app: &mut VardaApp, source: MainSource) {
    ok(send_cmd(
        app,
        EngineCommand::TakeToMain {
            source,
            fade: false,
        },
    ));
}

fn set_auto(app: &mut VardaApp, deck: &str, auto: AutoPlayback) {
    ok(send_cmd(
        app,
        EngineCommand::VideoSetAutoPlayback {
            deck_uuid: deck.to_string(),
            auto,
        },
    ));
}

/// The middle pixel of the master, linear RGBA.
fn middle_of_main(app: &VardaApp) -> [f32; 4] {
    middle_of(app, app.mixer_ref().composite_texture())
}

/// The pixel in the middle of `tex`.
fn middle_of(app: &VardaApp, tex: &wgpu::Texture) -> [f32; 4] {
    let ctx = app.gpu_context();
    let (w, h) = (tex.width(), tex.height());
    let padded =
        (w * 8).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let buffer = ctx.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("on-air readback"),
        size: u64::from(padded * h),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = ctx
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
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
    ctx.submit(Some(encoder.finish()));
    let slice = buffer.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    ctx.device
        .poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: None,
        })
        .ok();
    rx.recv().expect("map channel").expect("map ok");
    let data = slice.get_mapped_range().expect("mapped");
    let at = (h / 2 * padded + w / 2 * 8) as usize;
    let half = |i: usize| {
        half::f16::from_bits(u16::from_le_bytes([data[at + i * 2], data[at + i * 2 + 1]])).to_f32()
    };
    [half(0), half(1), half(2), half(3)]
}

#[test]
fn a_new_clip_waits_on_its_first_frame_until_it_goes_on_air() {
    let dir = tempfile::tempdir().unwrap();
    let Some(path) = red_clip(dir.path()) else {
        return;
    };
    let Some((mut app, ch, deck, _)) = rig(&path) else {
        return;
    };
    run(&mut app, 0.5);
    let parked = playback(&app, &deck);
    assert!(!parked.playing, "a new clip does not start by itself");
    assert!(parked.position < 0.05, "at its start: {}", parked.position);

    // On air without Auto Play it stays paused — and shows its first frame.
    set_auto(
        &mut app,
        &deck,
        AutoPlayback {
            play: false,
            ..AutoPlayback::default()
        },
    );
    take(&mut app, MainSource::Channel(ch.clone()));
    run(&mut app, 0.4);
    assert!(!playback(&app, &deck).playing, "Auto Play off: paused");
    let px = middle_of_main(&app);
    assert!(
        px[0] > 0.5 && px[1] < 0.1 && px[2] < 0.1,
        "the paused clip's first frame is on Main: {px:?}"
    );

    // With Auto Play it plays as it goes on air…
    take(&mut app, MainSource::Black);
    run(&mut app, 0.1);
    set_auto(&mut app, &deck, AutoPlayback::default());
    take(&mut app, MainSource::Channel(ch.clone()));
    run(&mut app, 0.8);
    let playing = playback(&app, &deck);
    assert!(playing.playing, "Auto Play: playing on air");
    assert!(playing.position > 0.3, "moving: {}", playing.position);

    // …and pauses and goes back to its start as it leaves.
    take(&mut app, MainSource::Black);
    run(&mut app, 0.4);
    let left = playback(&app, &deck);
    assert!(!left.playing, "Auto Pause: paused off air");
    assert!(
        left.position < 0.1,
        "Auto Restart: at its start: {}",
        left.position
    );
}

#[test]
fn auto_pause_and_auto_restart_can_each_be_switched_off() {
    let dir = tempfile::tempdir().unwrap();
    let Some(path) = red_clip(dir.path()) else {
        return;
    };
    let Some((mut app, ch, deck, _)) = rig(&path) else {
        return;
    };
    set_auto(
        &mut app,
        &deck,
        AutoPlayback {
            restart: false,
            ..AutoPlayback::default()
        },
    );
    take(&mut app, MainSource::Channel(ch.clone()));
    run(&mut app, 0.8);
    take(&mut app, MainSource::Black);
    run(&mut app, 0.4);
    let held = playback(&app, &deck);
    assert!(!held.playing, "paused");
    assert!(held.position > 0.3, "left where it was: {}", held.position);

    set_auto(
        &mut app,
        &deck,
        AutoPlayback {
            pause: false,
            restart: false,
            play: true,
            main_only: false,
        },
    );
    take(&mut app, MainSource::Channel(ch));
    run(&mut app, 0.3);
    take(&mut app, MainSource::Black);
    run(&mut app, 0.5);
    let still = playback(&app, &deck);
    assert!(still.playing, "Auto Pause off: it plays on off air");
}

#[test]
fn a_clip_plays_as_a_layer_of_a_channel_on_a_bus() {
    let dir = tempfile::tempdir().unwrap();
    let Some(path) = red_clip(dir.path()) else {
        return;
    };
    let Some((mut app, ch, deck, bus)) = rig(&path) else {
        return;
    };
    run(&mut app, 0.2);
    assert!(!playback(&app, &deck).playing);
    ok(send_cmd(
        &mut app,
        EngineCommand::SetBusPreview {
            uuid: bus.clone(),
            input: BusInputRef::Channel(ch),
        },
    ));
    run(&mut app, 0.2);
    assert!(
        !playback(&app, &deck).playing,
        "on the bus's Preview it is not on air"
    );
    ok(send_cmd(&mut app, EngineCommand::BusCut { uuid: bus }));
    run(&mut app, 0.3);
    assert!(
        playback(&app, &deck).playing,
        "on the bus's Program: playing"
    );
}

/// A clip's input shown as a layer of another input (another input as a
/// layer): that input going to Main plays the clip, leaving it pauses and
/// rewinds it — as if the clip's own input had gone.
#[test]
fn a_clip_plays_when_the_input_showing_its_input_goes_on_air() {
    let dir = tempfile::tempdir().unwrap();
    let Some(path) = red_clip(dir.path()) else {
        return;
    };
    let Some((mut app, ch, deck, _)) = rig(&path) else {
        return;
    };
    let second = app.build_engine_state().mixer.channels[1].uuid.clone();
    let show = |app: &mut VardaApp, into: &str, shown: &str| match send_cmd(
        app,
        EngineCommand::AddTapDeck {
            channel_uuid: into.to_string(),
            source: varda::scene::TapSourceConfig::Channel {
                uuid: shown.to_string(),
            },
        },
    ) {
        CommandResult::OkWithId { .. } => {}
        other => panic!("the layer was not added: {other:?}"),
    };
    show(&mut app, &second, &ch);
    run(&mut app, 0.2);
    assert!(!playback(&app, &deck).playing);

    take(&mut app, MainSource::Channel(second.clone()));
    run(&mut app, 0.6);
    let on = playback(&app, &deck);
    assert!(on.playing, "on Main through the other input: playing");
    assert!(on.position > 0.1, "and moving: {}", on.position);

    take(&mut app, MainSource::Black);
    run(&mut app, 0.2);
    let off = playback(&app, &deck);
    assert!(!off.playing, "off air: paused");
    assert!(
        off.position < 0.05,
        "and back at its start: {}",
        off.position
    );

    // The two showing each other, round a loop: still worked out, at once.
    show(&mut app, &ch, &second);
    take(&mut app, MainSource::Channel(second));
    run(&mut app, 0.3);
    assert!(playback(&app, &deck).playing, "round a loop too");
}

#[test]
fn a_clip_set_to_main_only_ignores_the_buses() {
    let dir = tempfile::tempdir().unwrap();
    let Some(path) = red_clip(dir.path()) else {
        return;
    };
    let Some((mut app, ch, deck, bus)) = rig(&path) else {
        return;
    };
    set_auto(
        &mut app,
        &deck,
        AutoPlayback {
            main_only: true,
            ..AutoPlayback::default()
        },
    );
    ok(send_cmd(
        &mut app,
        EngineCommand::SetBusPreview {
            uuid: bus.clone(),
            input: BusInputRef::Channel(ch.clone()),
        },
    ));
    ok(send_cmd(&mut app, EngineCommand::BusCut { uuid: bus }));
    run(&mut app, 0.3);
    assert!(
        !playback(&app, &deck).playing,
        "on a bus's Program only: not started"
    );
    take(&mut app, MainSource::Channel(ch));
    run(&mut app, 0.3);
    assert!(playback(&app, &deck).playing, "on Main: playing");
    // Still on the bus, but off Main: paused.
    take(&mut app, MainSource::Black);
    run(&mut app, 0.3);
    assert!(
        !playback(&app, &deck).playing,
        "off Main, though still on the bus: paused"
    );
}

#[test]
fn a_sound_file_plays_like_a_clip_with_nothing_to_see() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("jingle.wav");
    if !ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=1000:duration=4",
        wav.to_str().unwrap(),
    ]) {
        eprintln!("ffmpeg not available — skipping");
        return;
    }
    let Some((mut app, ch, deck, _)) = rig(&wav) else {
        return;
    };
    let master = app.build_engine_state().audio_mix.buses[0]
        .config
        .uuid
        .clone();
    run(&mut app, 0.2);
    let state = app.build_engine_state();
    let snapshot = state
        .mixer
        .channels
        .iter()
        .flat_map(|c| &c.decks)
        .find(|d| d.uuid == deck)
        .and_then(|d| d.video_playback.clone())
        .expect("a sound file plays like a clip");
    assert!(snapshot.sound_only);
    assert!(!snapshot.playing, "waiting at its start");
    assert!(
        state.audio_mix.sources.iter().any(|s| s.uuid == deck),
        "it has a strip in the mixer"
    );

    let tap = app.audio_mix().tap(&master).expect("Master");
    take(&mut app, MainSource::Channel(ch));
    let end = Instant::now() + Duration::from_secs(1);
    let mut loud = 0.0f32;
    while Instant::now() < end {
        app.render_mixer_frame();
        while let Ok(chunk) = tap.receiver.try_recv() {
            loud = chunk.samples.iter().fold(loud, |m, s| m.max(s.abs()));
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    assert!(playback(&app, &deck).playing, "on air: playing");
    assert!(loud > 0.08, "and heard on Master: {loud}");
    let px = middle_of_main(&app);
    assert!(
        px[0] < 0.01 && px[1] < 0.01 && px[2] < 0.01,
        "nothing to see: {px:?}"
    );
}

/// An input staged on a bus's Preview was drawn every frame, for nobody: a
/// bus's Preview is shown nowhere but as the input's own tile. Two generator
/// layers at 2160 lines left there took 46 points of a Mac mini's GPU (9 Dec
/// 2026) — as much as on Program. It is kept ready instead: drawn a few
/// times a second, and every frame from the frame it is cut to Program —
/// whose picture is that frame's own, not the one it was last kept ready
/// with. Staged again, it is kept ready again.
#[test]
fn an_input_staged_on_a_bus_preview_is_kept_ready_and_fresh_at_the_cut() {
    let Some(gpu) = common::headless_gpu() else {
        return;
    };
    let mut app = VardaApp::new(gpu, &varda::testing::headless_config()).expect("VardaApp::new");
    ok(send_cmd(
        &mut app,
        EngineCommand::SetMixMode {
            mode: varda::mixer::MixMode::Program,
        },
    ));
    let id = |made: CommandResult| match made {
        CommandResult::OkWithId { uuid } => uuid,
        other => panic!("{other:?}"),
    };
    let staged = id(send_cmd(&mut app, EngineCommand::AddChannel));
    let layer = id(send_cmd(
        &mut app,
        EngineCommand::AddSolidColorDeck {
            channel_uuid: staged.clone(),
            color: [0.0, 0.0, 0.0, 1.0],
        },
    ));
    let bus = id(send_cmd(
        &mut app,
        EngineCommand::AddBus {
            name: "LED".into(),
            width: 1920,
            height: 1080,
        },
    ));
    let index = app
        .mixer_ref()
        .channels()
        .iter()
        .position(|c| c.uuid() == staged)
        .expect("the input");
    // A frame, the layer given a shade of its own before it: whether the
    // input's picture is of that frame — drawn in it — or an older one.
    let mut shade = 0_u32;
    let mut last = [0.0_f32; 4];
    let mut drawn_in_a_frame = |app: &mut VardaApp| {
        shade = shade % 200 + 1;
        ok(send_cmd(
            app,
            EngineCommand::SetDeckColor {
                deck_uuid: layer.clone(),
                #[allow(clippy::cast_precision_loss)]
                color: [0.1 + shade as f32 / 250.0, 0.5, 0.25, 1.0],
            },
        ));
        app.render_mixer_frame();
        let now = middle_of(app, &app.mixer_ref().channels()[index].composite_texture);
        let drawn = (now[0] - last[0]).abs() > 1e-4;
        last = now;
        drawn
    };
    let said = |app: &VardaApp| {
        let state = app.build_engine_state();
        let ch = state
            .mixer
            .channels
            .iter()
            .find(|c| c.uuid == staged)
            .expect("the input");
        (ch.drawn.clone(), ch.drawn_for.clone())
    };
    let count = |app: &mut VardaApp, frames: u32, drawn: &mut dyn FnMut(&mut VardaApp) -> bool| {
        (0..frames).filter(|_| drawn(app)).count()
    };

    // Off everywhere: not drawn (no control window here, so no tile).
    assert_eq!(count(&mut app, 12, &mut drawn_in_a_frame), 0, "off everywhere");
    assert_eq!(said(&app).0, "no");

    // Staged: kept ready — a few times a second, not every frame.
    ok(send_cmd(
        &mut app,
        EngineCommand::SetBusPreview {
            uuid: bus.clone(),
            input: BusInputRef::Channel(staged.clone()),
        },
    ));
    let ready = count(&mut app, 36, &mut drawn_in_a_frame);
    assert!(
        (3..=12).contains(&ready),
        "drawn in {ready} frames of 36 while staged"
    );
    assert_eq!(said(&app), ("ready".to_string(), vec!["Preview of LED".to_string()]));

    // Cut — on a frame it would not have been drawn in: the picture is that
    // frame's own, and every frame's after.
    let mut waited = 0;
    while drawn_in_a_frame(&mut app) || !drawn_in_a_frame(&mut app) {
        waited += 1;
        assert!(waited < 40, "never one frame drawn and the next not");
    }
    // (The last frame was not its turn; nor is the next, a turn being every
    // few frames.)
    ok(send_cmd(&mut app, EngineCommand::BusCut { uuid: bus.clone() }));
    assert!(drawn_in_a_frame(&mut app), "the frame of the cut shows that frame's picture");
    assert_eq!(count(&mut app, 12, &mut drawn_in_a_frame), 12, "on Program: every frame");
    assert_eq!(
        said(&app),
        ("every_frame".to_string(), vec!["Program of LED".to_string()])
    );

    // Cut back (the two swap: it is on Preview again): kept ready again.
    ok(send_cmd(&mut app, EngineCommand::BusCut { uuid: bus.clone() }));
    let ready = count(&mut app, 36, &mut drawn_in_a_frame);
    assert!(
        (3..=12).contains(&ready),
        "drawn in {ready} frames of 36, staged again"
    );
    // In the layered mixer — Main a crossfade, not what it is given — an
    // input at no weight can still show through the one over it: there a
    // staged input is drawn every frame, as it always was.
    ok(send_cmd(
        &mut app,
        EngineCommand::SetMixMode {
            mode: varda::mixer::MixMode::Layered,
        },
    ));
    assert_eq!(count(&mut app, 12, &mut drawn_in_a_frame), 12, "layered: every frame");
    ok(send_cmd(
        &mut app,
        EngineCommand::SetMixMode {
            mode: varda::mixer::MixMode::Program,
        },
    ));
    // (Main, which may have taken what the layered mixer showed, given
    // nothing: the input is off air again.)
    take(&mut app, MainSource::Black);
    let ready = count(&mut app, 36, &mut drawn_in_a_frame);
    assert!((3..=12).contains(&ready), "{ready} of 36, in Program mode again");
    // Cued in the control window as well: every frame, for the operator.
    app.set_preview_channels(vec![index]);
    assert_eq!(count(&mut app, 12, &mut drawn_in_a_frame), 12, "cued too: every frame");
    assert_eq!(
        said(&app),
        (
            "every_frame".to_string(),
            vec!["cued".to_string(), "Preview of LED".to_string()]
        )
    );
}


/// A layer drawn at a rate of its own — ten a second in a show of sixty —
/// is drawn on every sixth visit. Kept ready, its input is visited a few
/// times a second, so the layer's picture may be half a second old; cut to
/// Program, the input's first frame there draws every layer whatever its
/// rate, and the picture on air is that frame's (Codex 73: it showed the
/// old one for up to five frames more).
#[test]
fn a_staged_input_with_a_slow_layer_is_fresh_in_the_frame_it_is_cut() {
    use varda::channel::DeckRenderFps;
    for round in 0..4_u32 {
        let Some(gpu) = common::headless_gpu() else {
            return;
        };
        let mut app =
            VardaApp::new(gpu, &varda::testing::headless_config()).expect("VardaApp::new");
        ok(send_cmd(
            &mut app,
            EngineCommand::SetMixMode {
                mode: varda::mixer::MixMode::Program,
            },
        ));
        let id = |made: CommandResult| match made {
            CommandResult::OkWithId { uuid } => uuid,
            other => panic!("{other:?}"),
        };
        let staged = id(send_cmd(&mut app, EngineCommand::AddChannel));
        let layer = id(send_cmd(
            &mut app,
            EngineCommand::AddSolidColorDeck {
                channel_uuid: staged.clone(),
                color: [0.0, 0.0, 0.0, 1.0],
            },
        ));
        ok(send_cmd(
            &mut app,
            EngineCommand::SetDeckRenderFps {
                deck_uuid: layer.clone(),
                render_fps: DeckRenderFps::Fixed(10),
            },
        ));
        let bus = id(send_cmd(
            &mut app,
            EngineCommand::AddBus {
                name: "LED".into(),
                width: 1920,
                height: 1080,
            },
        ));
        ok(send_cmd(
            &mut app,
            EngineCommand::SetBusPreview {
                uuid: bus.clone(),
                input: BusInputRef::Channel(staged.clone()),
            },
        ));
        let index = app
            .mixer_ref()
            .channels()
            .iter()
            .position(|c| c.uuid() == staged)
            .expect("the input");
        let mut shade = 0_u32;
        let mut frame_of = |app: &mut VardaApp| {
            shade += 1;
            ok(send_cmd(
                app,
                EngineCommand::SetDeckColor {
                    deck_uuid: layer.clone(),
                    #[allow(clippy::cast_precision_loss)]
                    color: [0.1 + shade as f32 / 250.0, 0.5, 0.25, 1.0],
                },
            ));
            app.render_mixer_frame();
            middle_of(app, &app.mixer_ref().channels()[index].composite_texture)
        };
        // Kept ready for a while — a different while each round, so that
        // the cut meets the layer's own count at each of its places.
        let mut before = [0.0_f32; 4];
        for _ in 0..(30 + round * 7) {
            before = frame_of(&mut app);
        }
        ok(send_cmd(&mut app, EngineCommand::BusCut { uuid: bus.clone() }));
        let cut = frame_of(&mut app);
        assert!(
            (cut[0] - before[0]).abs() > 1e-4,
            "round {round}: the frame of the cut shows an older picture"
        );
    }
}
