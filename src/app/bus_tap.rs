//! A bus as an input: the picture a bus shows, kept a frame for the layers
//! that show it.
//!
//! A bus's picture is its region of whatever it has on air — an input, the
//! master, a dissolve mid-`AUTO`, the lower thirds drawn over it — and it is
//! put together after the mixer's frame. A layer that shows a bus
//! (`TapSource::Bus`) therefore shows the picture of the frame before: each
//! bus some layer shows has its region copied here, once it is whole, into a
//! target of its own at the region's size, and the mixer's next frame reads
//! that. So a bus showing an input that shows the bus is a loop that settles
//! a frame at a time, and nothing is read while it is written. A bus no
//! layer shows costs nothing: no target, no copy.

use std::collections::HashMap;

use super::{BusFeed, FeedPicture};
use crate::engine::value::render::OutputSource;
use crate::renderer::blit::BlitPipeline;
use crate::renderer::context::GpuContext;

/// How the copy reads the bus's picture (`blit.wgsl`): its colour as it
/// is, and solid. The bus's own screens show just that — they take a
/// picture's colour and pass over how clear it is — so a layer of a bus
/// covers what is under it all over the bus's picture, where the picture
/// is clear too (an input that does not fill its frame, one layer alone).
const AS_ITS_SCREENS_SHOW_IT: u32 = 4;

struct Target {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
}

#[derive(Default)]
pub(crate) struct BusTaps {
    /// Built on first use, so a show with no layer of a bus never compiles
    /// it.
    copy: Option<BlitPipeline>,
    targets: HashMap<String, Target>,
}

impl BusTaps {
    /// The pictures kept, for the mixer's next frame: by bus UUID, the view
    /// and its size in pixels — of the buses that are `there` still. (The
    /// picture of a bus removed since is released only when the outputs
    /// are next drawn; a layer of it shows nothing from the next frame.)
    pub(crate) fn views(
        &self,
        there: impl Fn(&str) -> bool,
    ) -> HashMap<String, (wgpu::TextureView, (u32, u32))> {
        self.targets
            .iter()
            .filter(|(bus, _)| there(bus))
            .map(|(bus, target)| {
                let size = (target.texture.width(), target.texture.height());
                (bus.clone(), (target.view.clone(), size))
            })
            .collect()
    }

    /// Keep none of the pictures: the scene they were made of is replaced.
    pub(crate) fn forget(&mut self) {
        self.targets.clear();
    }

    /// Whether no picture is kept: no layer shows a bus.
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    /// Keep the picture each bus in `tapped` shows this frame: its region
    /// (the feed's UV scale and offset) of its feed in `feeds` — as the
    /// dissolves and the lower thirds left it — at its size in `sizes`.
    /// `resolve` maps a concrete source to the view it reads from; `black`
    /// is a bus with nothing on air. The targets of buses not in `tapped`,
    /// or that are no longer there (none in `sizes`), are released.
    pub(crate) fn render<'a>(
        &mut self,
        context: &GpuContext,
        feeds: &HashMap<String, BusFeed>,
        sizes: &HashMap<String, (u32, u32)>,
        tapped: &[String],
        resolve: impl Fn(&OutputSource) -> Option<&'a wgpu::TextureView>,
        black: &'a wgpu::TextureView,
    ) {
        self.targets
            .retain(|bus, _| tapped.contains(bus) && sizes.contains_key(bus));
        let live: Vec<(&String, (u32, u32))> = tapped
            .iter()
            .filter_map(|bus| Some((bus, *sizes.get(bus)?)))
            .collect();
        if live.is_empty() {
            return;
        }
        let copy = match &mut self.copy {
            Some(copy) => copy,
            None => match BlitPipeline::new(&context.device, context.compositing_format) {
                Ok(copy) => self.copy.insert(copy),
                Err(e) => {
                    log::warn!("A bus shown as a layer is not drawn: {e}");
                    return;
                }
            },
        };
        copy.ensure_ring_slots(&context.device, live.len());
        let mut encoder = context
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Bus Tap Encoder"),
            });
        for (slot, (bus, (width, height))) in live.into_iter().enumerate() {
            let (width, height) = (width.max(1), height.max(1));
            let feed = feeds.get(bus);
            // What the bus shows now: its source, the picture rendered for
            // it (a dissolve, lower thirds over it), or black.
            let base: Option<wgpu::TextureView> = match feed.map(|f| &f.picture) {
                Some(FeedPicture::Source(source)) => resolve(source).cloned(),
                Some(FeedPicture::Rendered(view)) => Some(view.clone()),
                Some(FeedPicture::Dissolve { .. }) | None => None,
            };
            // (Its region of that picture; of black, all of it.)
            let (uv_scale, uv_offset) = match (&base, feed) {
                (Some(_), Some(feed)) => (feed.uv_scale, feed.uv_offset),
                _ => ([1.0, 1.0], [0.0, 0.0]),
            };
            let base = base.unwrap_or_else(|| black.clone());
            let stale = self
                .targets
                .get(bus)
                .is_none_or(|t| t.texture.width() != width || t.texture.height() != height);
            if stale {
                let texture = context.create_compositing_texture(width, height);
                let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                self.targets.insert(bus.clone(), Target { texture, view });
            }
            let target = &self.targets[bus];
            copy.write_params_slot_mode(
                &context.queue,
                slot,
                1.0,
                uv_scale,
                uv_offset,
                AS_ITS_SCREENS_SHOW_IT,
            );
            let bind = copy.create_ring_bind_group(&context.device, &base, slot);
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Bus Tap"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target.view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            copy.render(&mut pass, &bind);
        }
        context.submit(Some(encoder.finish()));
    }
}

#[cfg(test)]
mod tests {
    use crate::app::VardaApp;
    use crate::engine::{CommandResult, EngineCommand};
    use crate::renderer::context::GpuContext;
    use crate::scene::TapSourceConfig;

    fn id(result: CommandResult) -> String {
        match result {
            CommandResult::OkWithId { uuid } => uuid,
            other => panic!("expected an id, got {other:?}"),
        }
    }

    /// A layer that drew a bus's picture and has none to draw now — its bus
    /// removed — draws nothing for as long as it has none (it is known to
    /// have held a bus's picture till it draws another), and no longer once
    /// it is given a source that is there.
    #[test]
    fn a_layer_left_without_its_bus_draws_nothing_till_it_has_a_picture() {
        let Ok(gpu) = GpuContext::new_headless() else {
            return;
        };
        let mut app = VardaApp::new(gpu, &crate::testing::headless_config()).unwrap();
        let channel = app.mixer.channels()[0].uuid().to_string();
        let bus = id(app.execute_command(EngineCommand::AddBus {
            name: "LED".into(),
            width: 640,
            height: 360,
        }));
        let layer = id(app.execute_command(EngineCommand::AddTapDeck {
            channel_uuid: channel,
            source: TapSourceConfig::Bus { uuid: bus.clone() },
        }));
        let taken = app.execute_command(EngineCommand::TakeToMain {
            source: crate::mixer::MainSource::Deck(layer.clone()),
            fade: false,
        });
        assert!(matches!(taken, CommandResult::Ok), "{taken:?}");
        let holds = |app: &VardaApp| {
            app.mixer
                .channels()
                .iter()
                .flat_map(|ch| &ch.decks)
                .find(|slot| slot.deck.uuid() == layer)
                .is_some_and(|slot| slot.deck.holds_a_buss_picture)
        };
        assert!(!holds(&app), "nothing drawn yet");
        for _ in 0..2 {
            app.render_mixer_frame();
            app.render_outputs();
        }
        assert!(holds(&app), "it drew the bus's picture");
        let removed = app.execute_command(EngineCommand::RemoveBus { uuid: bus });
        assert!(matches!(removed, CommandResult::Ok));
        for _ in 0..2 {
            app.render_mixer_frame();
            app.render_outputs();
            assert!(holds(&app), "nothing drawn in its place, frame after frame");
        }
        let to_the_master = app.execute_command(EngineCommand::SetTapSource {
            deck_uuid: layer.clone(),
            source: TapSourceConfig::MasterProgram,
        });
        assert!(matches!(to_the_master, CommandResult::Ok));
        for _ in 0..2 {
            app.render_mixer_frame();
            app.render_outputs();
        }
        assert!(!holds(&app), "another picture drawn: no bus's held any more");
    }

    /// A channel that really has the UUID a bus is written under in a show's
    /// file (none Nida makes; a file put together by hand may): a layer
    /// asked for by that UUID is the CHANNEL's — no bus of that UUID is
    /// needed, and none is shown. With no such channel it names a bus, which
    /// has to be there.
    #[test]
    fn a_layer_asked_for_by_a_channels_bus_like_uuid_is_the_channels() {
        use crate::deck::TapSource;
        let Ok(gpu) = GpuContext::new_headless() else {
            return;
        };
        let mut app = VardaApp::new(gpu, &crate::testing::headless_config()).unwrap();
        let channel = app.mixer.channels()[0].uuid().to_string();
        app.mixer.channels_mut()[1].set_uuid("bus:feedbeef".to_string());
        let asked = TapSourceConfig::of_a_channel_as_written("bus:feedbeef".to_string());
        assert_eq!(
            asked,
            TapSourceConfig::Bus {
                uuid: "feedbeef".into()
            }
        );
        let layer = id(app.execute_command(EngineCommand::AddTapDeck {
            channel_uuid: channel.clone(),
            source: asked.clone(),
        }));
        let source = |app: &VardaApp| {
            app.mixer
                .channels()
                .iter()
                .flat_map(|ch| &ch.decks)
                .find(|slot| slot.deck.uuid() == layer)
                .and_then(|slot| slot.deck.tap.as_ref().map(|tap| tap.source.clone()))
        };
        let the_channels = Some(TapSource::Channel("bus:feedbeef".to_string()));
        assert_eq!(source(&app), the_channels);
        let to_the_master = app.execute_command(EngineCommand::SetTapSource {
            deck_uuid: layer.clone(),
            source: TapSourceConfig::MasterProgram,
        });
        assert!(matches!(to_the_master, CommandResult::Ok));
        let back = app.execute_command(EngineCommand::SetTapSource {
            deck_uuid: layer.clone(),
            source: asked,
        });
        assert!(matches!(back, CommandResult::Ok), "{back:?}");
        assert_eq!(source(&app), the_channels);

        let no_such = app.execute_command(EngineCommand::AddTapDeck {
            channel_uuid: channel,
            source: TapSourceConfig::of_a_channel_as_written("bus:0ddba11".to_string()),
        });
        assert!(matches!(no_such, CommandResult::Err { .. }), "{no_such:?}");
    }

    /// What the API says of a layer that shows the master or an input is as
    /// it was before a layer could show a bus: no word of a bus. Of a layer
    /// of a bus it names the bus.
    #[test]
    fn only_a_layer_of_a_bus_is_said_to_show_one() {
        let Ok(gpu) = GpuContext::new_headless() else {
            return;
        };
        let mut app = VardaApp::new(gpu, &crate::testing::headless_config()).unwrap();
        let channel = app.mixer.channels()[0].uuid().to_string();
        let other = app.mixer.channels()[1].uuid().to_string();
        let bus = id(app.execute_command(EngineCommand::AddBus {
            name: "LED".into(),
            width: 640,
            height: 360,
        }));
        let mut said = Vec::new();
        for source in [
            TapSourceConfig::MasterProgram,
            TapSourceConfig::Channel { uuid: other },
            TapSourceConfig::Bus { uuid: bus.clone() },
        ] {
            let layer = id(app.execute_command(EngineCommand::AddTapDeck {
                channel_uuid: channel.clone(),
                source,
            }));
            let state = app.build_engine_state();
            let tap = state
                .mixer
                .channels
                .iter()
                .flat_map(|ch| &ch.decks)
                .find(|deck| deck.uuid == layer)
                .and_then(|deck| deck.tap.clone())
                .expect("a tap");
            said.push(serde_json::to_value(&tap).expect("as the API says it"));
        }
        assert!(said[0].get("bus_uuid").is_none(), "{}", said[0]);
        assert!(said[1].get("bus_uuid").is_none(), "{}", said[1]);
        assert_eq!(said[2]["bus_uuid"], serde_json::json!(bus));
        assert_eq!(said[2]["kind"], "bus");
    }

    /// The pictures kept are the running scene's: a scene put in its place
    /// — a show opened — starts with none, so a layer of a bus in it never
    /// shows a frame of the show before.
    #[test]
    fn a_scene_put_in_place_starts_with_no_buss_picture() {
        let Ok(gpu) = GpuContext::new_headless() else {
            return;
        };
        let mut app = VardaApp::new(gpu, &crate::testing::headless_config()).unwrap();
        let channel = app.mixer.channels()[0].uuid().to_string();
        let bus = id(app.execute_command(EngineCommand::AddBus {
            name: "LED".into(),
            width: 640,
            height: 360,
        }));
        id(app.execute_command(EngineCommand::AddTapDeck {
            channel_uuid: channel,
            source: TapSourceConfig::Bus { uuid: bus },
        }));
        app.render_mixer_frame();
        app.render_outputs();
        assert!(!app.output.bus_taps.is_empty(), "the bus's picture, kept");
        let scene = crate::persistence::snapshot_scene(&app.mixer, None, app.render_width, app.render_height);
        app.replace_scene(&scene).expect("opened");
        assert!(app.output.bus_taps.is_empty(), "none of the scene before");
        assert_eq!(app.mixer.tapped_buses().len(), 1, "though a layer shows the bus");
    }

    /// A bus's picture is kept only while some layer shows the bus: none
    /// before, one while it does — at the bus's region size, and at its new
    /// size a frame after the region is changed — and none again once the
    /// layer is removed. A show with no such layer keeps and copies nothing.
    #[test]
    fn a_buss_picture_is_kept_only_while_a_layer_shows_it() {
        let Ok(gpu) = GpuContext::new_headless() else {
            return;
        };
        let mut app = VardaApp::new(gpu, &crate::testing::headless_config()).unwrap();
        let channel = app.mixer.channels()[0].uuid().to_string();
        let bus = id(app.execute_command(EngineCommand::AddBus {
            name: "LED".into(),
            width: 640,
            height: 360,
        }));
        let frame = |app: &mut VardaApp| {
            app.render_mixer_frame();
            app.render_outputs();
        };
        let size_of_the_bus = |app: &VardaApp| {
            app.production_buses
                .picture_sizes((app.render_width, app.render_height))[&bus]
        };
        frame(&mut app);
        assert!(app.output.bus_taps.is_empty(), "no layer of a bus: nothing kept");
        assert!(app.mixer.tapped_buses().is_empty());

        let layer = id(app.execute_command(EngineCommand::AddTapDeck {
            channel_uuid: channel,
            source: TapSourceConfig::Bus { uuid: bus.clone() },
        }));
        assert_eq!(app.mixer.tapped_buses(), vec![bus.clone()]);
        // (The layer's source is the bus's size from the start, before any
        // frame has given it the bus's picture.)
        let (width, height) = size_of_the_bus(&app);
        let source = app
            .mixer
            .channels()
            .iter()
            .flat_map(|ch| &ch.decks)
            .find(|slot| slot.deck.uuid() == layer)
            .and_then(|slot| slot.deck.source_size());
        assert_eq!(source, Some([width, height]));
        frame(&mut app);
        let kept = app.output.bus_taps.views(|_| true);
        assert_eq!(kept.len(), 1, "the one bus a layer shows");
        assert_eq!(kept[&bus].1, size_of_the_bus(&app), "at the bus's region size");

        let narrower = EngineCommand::SetBusCanvas {
            uuid: bus.clone(),
            width: 320,
            height: 90,
        };
        assert!(matches!(app.execute_command(narrower), CommandResult::Ok));
        frame(&mut app);
        assert_eq!(
            app.output.bus_taps.views(|_| true)[&bus].1,
            (320, 90),
            "the region's new size"
        );
        assert!(
            app.output.bus_taps.views(|_| false).is_empty(),
            "none of a bus that is not there"
        );

        let removed = app.execute_command(EngineCommand::RemoveDeck { deck_uuid: layer });
        assert!(matches!(removed, CommandResult::Ok));
        frame(&mut app);
        assert!(app.output.bus_taps.is_empty(), "the layer gone: let go");

        // And a bus that is removed: its picture is let go though a layer
        // shows the bus still.
        let channel = app.mixer.channels()[0].uuid().to_string();
        id(app.execute_command(EngineCommand::AddTapDeck {
            channel_uuid: channel,
            source: TapSourceConfig::Bus { uuid: bus.clone() },
        }));
        frame(&mut app);
        assert!(!app.output.bus_taps.is_empty());
        let removed = app.execute_command(EngineCommand::RemoveBus { uuid: bus.clone() });
        assert!(matches!(removed, CommandResult::Ok));
        frame(&mut app);
        assert_eq!(app.mixer.tapped_buses(), vec![bus], "the layer, of a bus that is gone");
        assert!(app.output.bus_taps.is_empty(), "the bus gone: let go");
    }

    /// Two buses, each shown by a layer: with the layer of one removed, that
    /// bus's picture is let go — though the bus is there still, and the
    /// other's is kept. (Kept on, it would be an old picture: the first
    /// thing a layer made of that bus later would show.)
    #[test]
    fn a_buss_picture_is_let_go_with_its_last_layer_though_another_bus_is_shown() {
        let Ok(gpu) = GpuContext::new_headless() else {
            return;
        };
        let mut app = VardaApp::new(gpu, &crate::testing::headless_config()).unwrap();
        let channel = app.mixer.channels()[0].uuid().to_string();
        let led = id(app.execute_command(EngineCommand::AddBus {
            name: "LED".into(),
            width: 640,
            height: 360,
        }));
        let side = id(app.execute_command(EngineCommand::AddBus {
            name: "Side".into(),
            width: 320,
            height: 180,
        }));
        id(app.execute_command(EngineCommand::AddTapDeck {
            channel_uuid: channel.clone(),
            source: TapSourceConfig::Bus { uuid: led.clone() },
        }));
        let of_the_side = id(app.execute_command(EngineCommand::AddTapDeck {
            channel_uuid: channel,
            source: TapSourceConfig::Bus { uuid: side.clone() },
        }));
        let kept = |app: &VardaApp| {
            let mut buses: Vec<String> = app.output.bus_taps.views(|_| true).into_keys().collect();
            buses.sort();
            buses
        };
        app.render_mixer_frame();
        app.render_outputs();
        let mut both = vec![led.clone(), side.clone()];
        both.sort();
        assert_eq!(kept(&app), both, "a picture of each bus a layer shows");

        let removed = app.execute_command(EngineCommand::RemoveDeck {
            deck_uuid: of_the_side,
        });
        assert!(matches!(removed, CommandResult::Ok));
        app.render_mixer_frame();
        app.render_outputs();
        assert!(app.production_buses.contains(&side), "the bus is there still");
        assert_eq!(kept(&app), vec![led], "only of the bus a layer shows still");
    }
}
