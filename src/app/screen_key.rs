//! A Green screen key set from its own picture (`KeyScreenFromPicture`):
//! the asking, and — a frame or two on, when the picture has been read —
//! the setting of the key (see `deck::screen_probe`).

use super::VardaApp;
use crate::deck::screen_probe::{screen_of, ScreenProbe};
use crate::engine::{CommandResult, EngineCommand, ErrorCode};
use crate::params::ParamValue;

/// A key whose screen is being read, and what it held when that was asked:
/// set meanwhile by hand, it is left as set.
pub(super) struct ScreenAsked {
    effect: String,
    colour: [f32; 4],
    shade: f32,
}

impl VardaApp {
    /// `KeyScreenFromPicture`: ask for the picture the key `effect_uuid` is
    /// given to be read — at `points`, a stroke over the screen, or all
    /// over.
    pub(crate) fn key_screen_from_picture(
        &mut self,
        effect_uuid: &str,
        points: Vec<[f32; 2]>,
    ) -> CommandResult {
        let loc = match self.resolve_effect(effect_uuid) {
            Ok(loc) => loc,
            Err(e) => return e.into(),
        };
        let refused = |message: &str| CommandResult::Err {
            code: ErrorCode::InvalidInput,
            message: message.into(),
        };
        let Some(effect) = self.mixer.effect_at_mut(loc) else {
            return refused("The effect is not there");
        };
        let (Some(colour), Some(shade)) = (
            effect.params.get_color("screen_color"),
            effect.params.get_float("shade"),
        ) else {
            return refused("Only a Green screen key takes its screen from the picture");
        };
        if !effect.enabled {
            return refused("The key is off: it is given no picture to read");
        }
        effect.screen_probe = Some(ScreenProbe::asked(points));
        self.screens_asked.retain(|asked| asked.effect != effect_uuid);
        self.screens_asked.push(ScreenAsked {
            effect: effect_uuid.to_string(),
            colour,
            shade,
        });
        CommandResult::Ok
    }

    /// `ViewKeyAsGiven`: a copy of the picture the key `effect_uuid` is
    /// given is kept for `for_ms` more (none: no longer), for the settings
    /// window to show in the layer's place.
    pub(crate) fn view_key_as_given(&mut self, effect_uuid: &str, for_ms: u32) -> CommandResult {
        /// The longest one asking holds: the window asks again while it
        /// wants it.
        const MOST_MS: u32 = 3000;
        let loc = match self.resolve_effect(effect_uuid) {
            Ok(loc) => loc,
            Err(e) => return e.into(),
        };
        let Some(effect) = self.mixer.effect_at_mut(loc) else {
            return CommandResult::Ok;
        };
        if effect.params.get_color("screen_color").is_none() {
            return CommandResult::Err {
                code: ErrorCode::InvalidInput,
                message: "Only a Green screen key is shown unkeyed".into(),
            };
        }
        effect.show_given(for_ms.min(MOST_MS));
        CommandResult::Ok
    }

    /// Set the keys whose pictures have been read since — once a frame —
    /// as an edit of the operator's sets them (`SetEffectParam`: what an
    /// arrangement holds of the setting is taken note of). The step to undo
    /// is the asking's own.
    pub(super) fn take_screens_read(&mut self) {
        if self.screens_asked.is_empty() {
            return;
        }
        for asked in std::mem::take(&mut self.screens_asked) {
            // (A key taken off meanwhile: nothing to set.)
            let Ok(loc) = self.resolve_effect(&asked.effect) else {
                continue;
            };
            let Some(effect) = self.mixer.effect_at_mut(loc) else {
                continue;
            };
            let Some(probe) = effect.screen_probe.as_mut() else {
                continue;
            };
            let stroke = probe.of_a_stroke();
            let Some(read) = probe.take() else {
                self.screens_asked.push(asked);
                continue;
            };
            effect.screen_probe = None;
            // Turned off, or set by hand since the asking: left as it is.
            let now = (
                effect.params.get_color("screen_color"),
                effect.params.get_float("shade"),
            );
            if !effect.enabled || now != (Some(asked.colour), Some(asked.shade)) {
                self.notify_info("Green screen: left as it was set meanwhile");
                continue;
            }
            match read.and_then(|pixels| screen_of(&pixels, stroke)) {
                Ok(found) => {
                    // A colour setting holds code values; how solid it is
                    // stays as it was.
                    let code = crate::params::linear_to_srgb;
                    let [r, g, b] = found.colour;
                    for (name, value) in [
                        (
                            "screen_color",
                            ParamValue::Color([code(r), code(g), code(b), asked.colour[3]]),
                        ),
                        ("shade", ParamValue::Float(found.shade)),
                    ] {
                        let _ = self.execute_command(EngineCommand::SetEffectParam {
                            effect_uuid: asked.effect.clone(),
                            name: name.into(),
                            value,
                        });
                    }
                    self.notify_info("Green screen: the screen taken from the picture");
                }
                Err(why) => self.notify_error(format!("Green screen: {why}")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::engine::{CommandResult, EffectTarget, EngineCommand};
    use crate::mixer::{MainSource, MixMode};
    use std::time::{Duration, Instant};

    fn headless_app() -> Option<super::VardaApp> {
        let gpu = crate::renderer::context::GpuContext::new_headless().ok()?;
        super::VardaApp::new(gpu, &crate::testing::headless_config()).ok()
    }

    fn frame(app: &mut super::VardaApp) {
        app.advance_frame_state();
        app.render_mixer_frame();
        app.update_notifications();
    }

    /// The notices about a key's screen, oldest first.
    fn said(app: &super::VardaApp) -> Vec<String> {
        app.session
            .notifications
            .history()
            .iter()
            .map(|n| n.message.clone())
            .filter(|m| m.starts_with("Green screen:"))
            .collect()
    }

    /// Frames drawn, as a show draws them, till `many` notices about a
    /// key's screen have been given.
    fn said_once(app: &mut super::VardaApp, many: usize) -> Vec<String> {
        let asked = Instant::now();
        loop {
            frame(app);
            let said = said(app);
            if said.len() >= many {
                return said;
            }
            assert!(asked.elapsed() < Duration::from_secs(30), "{many} notices: {said:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A picture as a camera sends it, 320 × 180: a green screen lit from
    /// the top left (43/167/72) to the bottom right (34/133/57), a person
    /// in the middle — skin, a white shirt, a grey vest, black hair.
    fn person_before_a_screen() -> image::RgbaImage {
        image::RgbaImage::from_fn(320, 180, |x, y| {
            if (110..210).contains(&x) && y >= 30 {
                let cloth = [[22, 19, 17], [205, 160, 135], [236, 236, 236], [121, 121, 126]];
                let [r, g, b] = cloth[(((y - 30) / 38) as usize).min(3)];
                return image::Rgba([r, g, b, 255]);
            }
            let across = f32::midpoint(x as f32 / 320.0, y as f32 / 180.0);
            let between = |lit: f32, dim: f32| (lit + (dim - lit) * across).round() as u8;
            image::Rgba([between(43.0, 34.0), between(167.0, 133.0), between(72.0, 57.0), 255])
        })
    }

    /// A layer of `picture` on a channel on Main, a Green screen key on it:
    /// the key's UUID.
    fn keyed_layer(
        app: &mut super::VardaApp,
        dir: &std::path::Path,
        name: &str,
        picture: &image::RgbaImage,
    ) -> String {
        let path = dir.join(name);
        picture.save(&path).expect("the picture saved");
        let channel = app.mixer.channels()[0].uuid().to_string();
        let CommandResult::OkWithId { uuid: deck } =
            app.execute_command(EngineCommand::AddImageDeck {
                channel_uuid: channel.clone(),
                path,
            })
        else {
            panic!("a picture layer");
        };
        for cmd in [
            EngineCommand::SetMixMode {
                mode: MixMode::Program,
            },
            EngineCommand::TakeToMain {
                source: MainSource::Channel(channel),
                fade: false,
            },
        ] {
            assert!(matches!(app.execute_command(cmd), CommandResult::Ok));
        }
        let CommandResult::OkWithId { uuid: key } = app.execute_command(EngineCommand::AddEffect {
            target: EffectTarget::Deck(deck),
            shader_name: "green_screen".into(),
        }) else {
            panic!("a key");
        };
        for _ in 0..3 {
            frame(app);
        }
        key
    }

    fn settings(app: &mut super::VardaApp, key: &str) -> ([f32; 4], f32) {
        let loc = app.resolve_effect(key).expect("the key");
        let params = &app.mixer.effect_at_mut(loc).expect("the key").params;
        (
            params.get_color("screen_color").expect("a screen colour"),
            params.get_float("shade").expect("a shade"),
        )
    }

    fn take(key: &str, points: Vec<[f32; 2]>) -> EngineCommand {
        EngineCommand::KeyScreenFromPicture {
            effect_uuid: key.to_string(),
            points,
        }
    }

    /// KJ, 8 Dec 2026: "in davinci resolve u can draw on portion of green to
    /// make selection". Asked to, a Green screen key takes its screen from
    /// the picture it is given: the screen's middle colour — not the pure
    /// green it comes with, nor the person's skin — and the shade that
    /// takes its dim corner for screen; one step to undo. Along a stroke,
    /// what the stroke covers is the screen: its colour there.
    #[test]
    fn a_keys_screen_is_taken_from_its_picture() {
        let Some(mut app) = headless_app() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let key = keyed_layer(&mut app, dir.path(), "plate.png", &person_before_a_screen());
        let (came_with, _) = settings(&mut app, &key);
        assert_eq!(came_with, [0.0, 0.69, 0.25, 1.0]);
        assert!(matches!(app.execute_command(take(&key, Vec::new())), CommandResult::Ok));
        assert_eq!(
            said_once(&mut app, 1),
            ["Green screen: the screen taken from the picture"]
        );
        let (colour, shade) = settings(&mut app, &key);
        // The screen's middle, as code values: about 38/150/64.
        for (c, want) in [38.5_f32, 150.0, 64.5].iter().enumerate() {
            assert!((colour[c] * 255.0 - want).abs() < 6.0, "the screen's middle: {colour:?}");
        }
        assert_eq!(colour[3], 1.0);
        assert!((0.4..=0.7).contains(&shade), "its dim corner taken in: {shade}");
        assert!(
            crate::app::commands::command_is_undoable(&take(&key, Vec::new())),
            "the asking is the step to undo"
        );

        // Set by hand between the asking and the reading, it is left as set.
        assert!(matches!(app.execute_command(take(&key, Vec::new())), CommandResult::Ok));
        assert!(matches!(
            app.execute_command(EngineCommand::SetEffectParam {
                effect_uuid: key.clone(),
                name: "shade".into(),
                value: crate::params::ParamValue::Float(0.9),
            }),
            CommandResult::Ok
        ));
        let said = said_once(&mut app, 2);
        assert_eq!(said[1], "Green screen: left as it was set meanwhile");
        assert_eq!(settings(&mut app, &key), (colour, 0.9));

        // A stroke over its dim corner alone: that corner's colour.
        let corner: Vec<[f32; 2]> = (0..40).map(|i| [0.9 + f32::from(i as u8) * 0.002, 0.95]).collect();
        assert!(matches!(app.execute_command(take(&key, corner)), CommandResult::Ok));
        assert_eq!(said_once(&mut app, 3).len(), 3);
        let (colour, shade) = settings(&mut app, &key);
        assert!((colour[1] * 255.0 - 135.0).abs() < 5.0, "the corner's green: {colour:?}");
        assert!(shade < 0.25, "one colour all along it: {shade}");
    }

    /// Asked to, a key keeps a copy of the picture it is given — the
    /// screen still in it — for the moment asked and no longer; asked for
    /// none, at once. The layer itself stays keyed all the while: what an
    /// output reads is not touched (the first build of this drew the layer
    /// itself unkeyed, and an output showing the input showed it so).
    #[test]
    fn a_key_keeps_a_copy_of_what_it_is_given_and_the_layer_stays_keyed() {
        let Some(mut app) = headless_app() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let key = keyed_layer(&mut app, dir.path(), "plate.png", &person_before_a_screen());
        let view = |for_ms| EngineCommand::ViewKeyAsGiven {
            effect_uuid: key.clone(),
            for_ms,
        };
        // The texture of the layer the key is on.
        let layer_of = |app: &super::VardaApp, key: &str| -> wgpu::Texture {
            app.mixer
                .channels()
                .iter()
                .flat_map(|ch| &ch.decks)
                .find(|slot| slot.deck.effects.iter().any(|e| e.uuid() == key))
                .expect("the key's layer")
                .deck
                .texture
                .clone()
        };
        // The middle of the top-left corner — screen — in a texture: its
        // alpha (a layer's picture is straight colour beside its alpha).
        let corner = |app: &super::VardaApp, texture: &wgpu::Texture| -> [f32; 4] {
            let context = app.gpu_context();
            let buffer = context.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("corner"),
                size: 256,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            let mut encoder = context
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d { x: 8, y: 8, z: 0 },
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
            context.submit([encoder.finish()]);
            let slice = buffer.slice(..8);
            slice.map_async(wgpu::MapMode::Read, |_| {});
            let _ = context.device.poll(wgpu::PollType::wait_indefinitely());
            let bytes = slice.get_mapped_range().expect("mapped");
            let half = |i: usize| half::f16::from_le_bytes([bytes[i * 2], bytes[i * 2 + 1]]).to_f32();
            [half(0), half(1), half(2), half(3)]
        };
        let (given, layer) = {
            let loc = app.resolve_effect(&key).expect("the key");
            let given = app
                .mixer
                .effect_at_mut(loc)
                .expect("the key")
                .given_view()
                .map(|view| view.texture().clone());
            let layer = layer_of(&app, &key);
            (given, layer)
        };
        assert!(given.is_none(), "not asked: no copy");
        assert_eq!(layer.format(), wgpu::TextureFormat::Rgba16Float);
        let keyed = corner(&app, &layer);
        assert!(keyed[3] < 0.05, "the screen is keyed away: {keyed:?}");

        assert!(matches!(app.execute_command(view(60_000)), CommandResult::Ok));
        // (The layer's next drawing: frames asked for faster than the
        // show's rate draw nothing.)
        let copy_of = |app: &mut super::VardaApp| {
            let loc = app.resolve_effect(&key).expect("the key");
            let effect = app.mixer.effect_at_mut(loc).expect("the key");
            effect.given_view().map(|view| view.texture().clone())
        };
        let asked = Instant::now();
        while copy_of(&mut app).is_none() && asked.elapsed() < Duration::from_secs(5) {
            frame(&mut app);
            std::thread::sleep(Duration::from_millis(5));
        }
        let copy = copy_of(&mut app).expect("a copy of what the key is given");
        let unkeyed = corner(&app, &copy);
        assert!(
            unkeyed[3] > 0.95 && unkeyed[1] > unkeyed[0] * 1.5,
            "the screen, green and solid, in the copy: {unkeyed:?}"
        );
        let layer = layer_of(&app, &key);
        let still = corner(&app, &layer);
        assert!(still[3] < 0.05, "and the layer keyed all the while: {still:?}");

        // Three seconds at the most, however long was asked.
        std::thread::sleep(Duration::from_millis(10));
        assert!(matches!(app.execute_command(view(0)), CommandResult::Ok));
        assert!(copy_of(&mut app).is_none(), "ended at once");
        // It ends by itself, drawn again or not.
        assert!(matches!(app.execute_command(view(40)), CommandResult::Ok));
        let asked = Instant::now();
        while copy_of(&mut app).is_none() && asked.elapsed() < Duration::from_millis(30) {
            frame(&mut app);
        }
        std::thread::sleep(Duration::from_millis(60));
        assert!(copy_of(&mut app).is_none(), "over by itself, with no frame drawn");
        assert_eq!(app.gpu_context().errors.fault_count(), 0);
        assert!(!crate::app::commands::command_is_undoable(&view(500)));
    }

    /// With no screen in the picture the key is left as it is, and a notice
    /// says so; an effect that is no Green screen key is refused the
    /// asking, and so is a key that is off.
    #[test]
    fn a_picture_with_no_screen_leaves_the_key_as_it_is() {
        let Some(mut app) = headless_app() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let room = image::RgbaImage::from_fn(320, 180, |x, _| {
            let wall = [[120, 110, 100], [205, 160, 135], [236, 236, 236], [60, 58, 70]];
            let [r, g, b] = wall[(x / 80) as usize];
            image::Rgba([r, g, b, 255])
        });
        let key = keyed_layer(&mut app, dir.path(), "room.png", &room);
        let before = settings(&mut app, &key);
        assert!(matches!(app.execute_command(take(&key, Vec::new())), CommandResult::Ok));
        let said = said_once(&mut app, 1);
        assert!(said[0].starts_with("Green screen: no screen found"), "{said:?}");
        assert_eq!(settings(&mut app, &key), before);

        // Off, it is given no picture.
        assert!(matches!(
            app.execute_command(EngineCommand::ToggleEffect {
                effect_uuid: key.clone()
            }),
            CommandResult::Ok
        ));
        assert!(matches!(
            app.execute_command(take(&key, Vec::new())),
            CommandResult::Err { .. }
        ));
        // Another effect has no screen to take.
        let deck = app.mixer.channels()[0].decks[0].deck.uuid().to_string();
        let CommandResult::OkWithId { uuid: invert } =
            app.execute_command(EngineCommand::AddEffect {
                target: EffectTarget::Deck(deck),
                shader_name: "invert".into(),
            })
        else {
            panic!("an effect");
        };
        assert!(matches!(
            app.execute_command(take(&invert, Vec::new())),
            CommandResult::Err { .. }
        ));
        assert!(matches!(
            app.execute_command(take("no such effect", Vec::new())),
            CommandResult::Err { .. }
        ));
    }
}
