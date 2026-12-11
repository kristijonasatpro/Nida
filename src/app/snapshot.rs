//! Snapshot builder — constructs the framework-free `EngineState` from live
//! `VardaApp` state. Presentation mapping (`UIData`, which names `egui::TextureId`)
//! lives in `usecases::ui::snapshot` — see `/spec/app-presentation-boundary.md`.
//!
//! PERF: Every frame clones the full `EngineState` (params, effects, FFT data,
//! modulation assignments). At 8+ decks with effects, this is dozens of heap
//! allocations per frame. Not a bottleneck at 60fps with current deck counts,
//! but worth profiling if deck/effect counts grow significantly (16+ decks).
//! Mitigation options: dirty-flag retained snapshots, arena allocation, or
//! COW wrappers on heavy fields.

use super::VardaApp;
use crate::channel::{DeckTransitionPhase, DurationSpec, TransitionTrigger};
use crate::engine::types::{
    AutoTransitionSnapshot, CameraSnapshot, ChannelSnapshot, ClockSnapshot, DeckSnapshot,
    DepthPreproParamsSnapshot, EffectSnapshot, EngineState, MidiDeviceSnapshot,
    MidiMappingSnapshot, MidiSnapshot, MixerSnapshot, ParamSnapshot, PointCloudParamsSnapshot,
    RegistrySnapshot, RunningAnalyzerSnapshot, ScreenCaptureDeckSnapshot, SequenceSnapshot,
    SequenceStepKindSnapshot, SequenceStepSnapshot, ShaderParamsSnapshot, TapDeckSnapshot,
    VideoPlaybackSnapshot,
};

/// Build a `MixerSnapshot` from the current `VardaApp` state.
/// Where a channel is on air (see `ChannelSnapshot::on_air`): on Main, else
/// the first bus, in order — showing any of its decks, or taken there
/// itself: then it is on air whatever its layers show, its own effects
/// drawing on it (a strobe over layers all muted).
fn channel_on_air(
    app: &VardaApp,
    on_air: &super::state::on_air::OnAir,
    ch: &crate::channel::Channel,
) -> Option<String> {
    use crate::bus::BusInputRef;
    use crate::mixer::{MainSource, MixMode};
    let uuid = ch.uuid();
    let shows = |at: Option<&str>| {
        ch.decks
            .iter()
            .any(|slot| on_air.at(at, slot.deck.uuid()) > 0.0)
    };
    let main = app.mixer.main();
    let itself = MainSource::Channel(uuid.to_string());
    let on_main = app.mixer.mix_mode() == MixMode::Program
        && (main.program == itself
            || main.fade.as_ref().is_some_and(|f| f.from == itself)
            || (ch.overlay && main.overlay_level(uuid) > 0.0));
    if on_main || shows(Some(crate::audio_mix::FOLLOW_MAIN)) {
        return Some("main".to_string());
    }
    let taken = |input: &BusInputRef| input.addresses(uuid);
    app.production_buses
        .iter()
        .find(|bus| {
            taken(bus.effective_program())
                || bus
                    .transition()
                    .is_some_and(|t| taken(&t.from) || taken(&t.to))
                || shows(Some(bus.uuid()))
        })
        .map(|bus| bus.uuid().to_string())
}

/// How often the channel at `index` is drawn, and what every frame for
/// (see `ChannelSnapshot::drawn`, `drawn_for`): as the last frame drew it.
fn channel_drawn(
    app: &VardaApp,
    watched: &[(usize, String)],
    index: usize,
) -> (String, Vec<String>) {
    use crate::mixer::Drawn;
    let name = |at: usize| {
        app.mixer
            .channels()
            .get(at)
            .map_or_else(String::new, |ch| ch.name.clone())
    };
    let drawn = app.mixer.drawn_as(index);
    let rate = match drawn {
        Drawn::OnAir | Drawn::Watched | Drawn::Loop | Drawn::ShownIn(_) => "every_frame",
        Drawn::Ready => "ready",
        Drawn::Tile => "tile",
        Drawn::Resting => "resting",
        Drawn::No => "no",
    };
    let mut why = Vec::new();
    if matches!(rate, "every_frame" | "ready") {
        if drawn == Drawn::OnAir {
            why.push("on air".to_string());
        }
        why.extend(
            watched
                .iter()
                .filter(|(channel, _)| *channel == index)
                .map(|(_, reason)| reason.clone()),
        );
        match drawn {
            Drawn::ShownIn(at) => why.push(format!("shown in {}", name(at))),
            Drawn::Loop => why.push("its own picture of the frame before".to_string()),
            _ => {}
        }
    }
    (rate.to_string(), why)
}

pub(crate) fn build_mixer_snapshot(app: &VardaApp) -> MixerSnapshot {
    let mixer = &app.mixer;
    let channel_labels = app.channel_labels();
    let bus_labels = app.bus_labels();
    let on_air = app.on_air();
    let watched = app.watched_reasons();

    let channels = mixer
        .channels()
        .iter()
        .enumerate()
        .map(|(ch_idx, ch)| {
            let decks = ch
                .decks
                .iter()
                .enumerate()
                .map(|(deck_idx, slot)| {
                    let gen_params =
                        build_shader_params(slot.deck.source_name(), &slot.deck.generator_params);
                    let effects = slot
                        .deck
                        .effects
                        .iter()
                        .enumerate()
                        .map(|(at, e)| EffectSnapshot {
                            uuid: e.uuid().to_owned(),
                            name: e.name(),
                            enabled: e.enabled,
                            params: build_shader_params(&e.shader.name(), &e.params),
                            mask: e.mask.clone(),
                            mask_in_frame: slot
                                .deck
                                .mask_in_frame(at)
                                .map(|frame| [frame.a, frame.b, frame.tx, frame.c, frame.d, frame.ty]),
                    offline: e.offline().map(str::to_owned),
                        })
                        .collect();

                    let video_playback =
                        slot.deck
                            .playback_snapshot()
                            .map(|ps| VideoPlaybackSnapshot {
                                playing: ps.playing,
                                position: ps.position,
                                duration: ps.duration,
                                speed: ps.speed,
                                effective_speed: ps.effective_speed,
                                position_offset: ps.position_offset,
                                loop_mode: ps.loop_mode,
                                in_point: ps.in_point,
                                out_point: ps.out_point,
                                frame_rate: ps.frame_rate,
                                transport_sync: slot
                                    .deck
                                    .video_transport_sync()
                                    .unwrap_or_default(),
                                hardware_decode: ps.hardware_decode,
                                auto: slot.deck.auto_playback,
                                sound_only: slot.deck.is_sound_only(),
                            });

                    let auto_transition =
                        slot.auto_transition
                            .as_ref()
                            .map(|at| AutoTransitionSnapshot {
                                enabled: at.enabled,
                                trigger_is_clip_end: at.trigger == TransitionTrigger::ClipEnd,
                                play_duration_value: at.play_duration.value(),
                                play_duration_is_beats: matches!(
                                    at.play_duration,
                                    DurationSpec::Beats(_)
                                ),
                                transition_duration_value: at.transition_duration.value(),
                                transition_duration_is_beats: matches!(
                                    at.transition_duration,
                                    DurationSpec::Beats(_)
                                ),
                                transition_shader_name: at.transition_shader_name.clone(),
                                phase: at.phase,
                            });

                    let point_cloud_params = matches!(
                        slot.deck.external_source_kind(),
                        Some(crate::deck::ExternalSourceKind::DepthSensor(_))
                    )
                    .then(|| {
                        let p = |name: &str| slot.deck.depth_param(name).unwrap_or_default();
                        PointCloudParamsSnapshot {
                            orbit_yaw: p("orbit_yaw"),
                            orbit_pitch: p("orbit_pitch"),
                            zoom: p("zoom"),
                            point_size: p("point_size"),
                            depth_min: p("depth_min"),
                            depth_max: p("depth_max"),
                            seed: p("seed"),
                            drift: p("drift"),
                            disruption: p("disruption"),
                            color_mode: slot.deck.point_cloud_params.color_mode.as_u8(),
                        }
                    });

                    let depth_prepro_params =
                        slot.deck
                            .depth_prepro
                            .as_ref()
                            .map(|s| DepthPreproParamsSnapshot {
                                sensor_name: s.sensor_name.clone(),
                                near: normalized_prepro_param(&s.params, "near"),
                                far: normalized_prepro_param(&s.params, "far"),
                                smoothing: normalized_prepro_param(&s.params, "smoothing"),
                                hole_fill: normalized_prepro_param(&s.params, "hole_fill"),
                                mask_feather: normalized_prepro_param(&s.params, "mask_feather"),
                                motion_gain: normalized_prepro_param(&s.params, "motion_gain"),
                                mirror: s.params.mirror,
                            });

                    let screen_capture = slot.deck.screen_capture.as_ref().map(|s| {
                        use crate::screen_capture::backend::{MAX_CAPTURE_RATE, MIN_CAPTURE_RATE};
                        ScreenCaptureDeckSnapshot {
                            target_label: crate::scene::CaptureTargetConfig::from(&s.identity)
                                .label(),
                            is_display: matches!(
                                s.identity,
                                crate::screen_capture::backend::TargetIdentity::Display { .. }
                            ),
                            target_uuid: match &s.identity {
                                crate::screen_capture::backend::TargetIdentity::Display {
                                    uuid,
                                    ..
                                } => uuid.clone(),
                                crate::screen_capture::backend::TargetIdentity::Window {
                                    ..
                                } => None,
                            },
                            kept_by_name: app.screen_capture_manager().goes_by_name(&s.identity),
                            // Normalized so the UI slider and the MIDI router
                            // speak the same units on the same path.
                            rate_norm: ((s.config.rate - MIN_CAPTURE_RATE)
                                / (MAX_CAPTURE_RATE - MIN_CAPTURE_RATE))
                                .clamp(0.0, 1.0),
                            rate_fps: s.config.rate,
                            crop: [
                                s.config.crop.x,
                                s.config.crop.y,
                                s.config.crop.w,
                                s.config.crop.h,
                            ],
                            show_cursor: s.config.show_cursor,
                            exclude_varda: s.config.exclude_varda,
                            bound: s.capture_id != crate::screen_capture::UNBOUND_CAPTURE_ID,
                            connected: app.screen_capture_manager().is_connected(s.capture_id),
                        }
                    });

                    let tap = slot.deck.tap.as_ref().map(|t| {
                        use crate::deck::TapSource;
                        TapDeckSnapshot {
                            kind: match t.source {
                                TapSource::MasterProgram => "master_program".into(),
                                TapSource::Channel(_) => "channel".into(),
                                TapSource::Bus(_) => "bus".into(),
                            },
                            channel_uuid: match &t.source {
                                TapSource::Channel(uuid) => Some(uuid.clone()),
                                TapSource::MasterProgram | TapSource::Bus(_) => None,
                            },
                            bus_uuid: match &t.source {
                                TapSource::Bus(uuid) => Some(uuid.clone()),
                                TapSource::MasterProgram | TapSource::Channel(_) => None,
                            },
                            label: t.source.label(&channel_labels, &bus_labels),
                            bound: match &t.source {
                                TapSource::MasterProgram => true,
                                TapSource::Channel(uuid) => {
                                    channel_labels.iter().any(|(u, _)| u == uuid)
                                }
                                TapSource::Bus(uuid) => bus_labels.iter().any(|(u, _)| u == uuid),
                            },
                        }
                    });

                    let effective_opacity = match slot.transition_phase() {
                        DeckTransitionPhase::Transitioning { progress } => {
                            slot.opacity * (1.0 - progress as f32)
                        }
                        _ => slot.opacity,
                    };

                    DeckSnapshot {
                        idx: deck_idx,
                        uuid: slot.deck.uuid().to_string(),
                        name: slot.deck.source_name().to_string(),
                        placed: slot.deck.placed(),
                        is_html: matches!(
                            slot.deck.external_source_kind(),
                            Some(crate::deck::ExternalSourceKind::Html(_))
                        ),
                        is_depth_sensor: matches!(
                            slot.deck.external_source_kind(),
                            Some(crate::deck::ExternalSourceKind::DepthSensor(_))
                        ),
                        point_cloud_params,
                        has_depth_prepro: slot.deck.depth_prepro.is_some(),
                        depth_prepro_params,
                        screen_capture,
                        tap,
                        playlist: slot
                            .deck
                            .playlist()
                            .map(crate::deck::playlist::Playlist::snapshot),
                        slides: app.slides_snapshot(&slot.deck),
                        text: slot.deck.text().map(crate::deck::text::Text::snapshot),
                        lower_third: slot
                            .deck
                            .lower_third()
                            .map(crate::deck::lower_third::LowerThird::snapshot),
                        timer: slot.deck.timer().map(|timer| {
                            timer.snapshot(crate::engine::value::timer::panel_of(slot.deck.uuid()))
                        }),
                        presentation: app.presentation_snapshot(&slot.deck),
                        presenter_of: slot.deck.presenter().map(|p| p.follows().to_string()),
                        presenter_layout: slot
                            .deck
                            .presenter()
                            .map(crate::deck::presenter::Presenter::layout),
                        offline: slot.deck.offline().map(|o| o.reason.clone()),
                        camera_colour: (slot.deck.source_type() == "camera")
                            .then_some(slot.deck.camera_colour),
                        camera_profile: (slot.deck.source_type() == "camera")
                            .then(|| slot.deck.camera_profile.clone()),
                        camera_lowest_latency: (slot.deck.source_type() == "camera")
                            .then_some(slot.deck.camera_lowest_latency),
                        camera_signal: (slot.deck.source_type() == "camera")
                            .then(|| slot.deck.camera_id())
                            .flatten()
                            .and_then(|id| app.camera_manager.signal(id)),
                        stream: slot.deck.stream_receiver().and_then(|i| stream_of(app, i)),
                        camera_id: (slot.deck.source_type() == "camera")
                            .then(|| slot.deck.camera_id())
                            .flatten()
                            .filter(|id| *id != crate::camera::UNBOUND_CAMERA),
                        camera_mode: slot.deck.camera_mode,
                        is_html_interactive: {
                            #[cfg(feature = "html")]
                            {
                                app.interactive_active_deck() == Some(slot.deck.uuid())
                            }
                            #[cfg(not(feature = "html"))]
                            {
                                false
                            }
                        },
                        opacity: slot.opacity,
                        effective_opacity,
                        blend_mode: slot.blend_mode,
                        solo: slot.solo,
                        mute: slot.mute,
                        transparent: slot.deck.transparent(),
                        scaling_mode: slot.deck.scaling_mode(),
                        source_size: slot.deck.source_size(),
                        solid_color: slot.deck.solid_color(),
                        generator: gen_params,
                        effects,
                        video_playback,
                        auto_transition,
                        render_fps: slot.render_fps,
                        render_scale: slot.deck.render_scale(),
                        effective_render_fps: if slot.render_cost_us > 0.0 {
                            1_000_000.0 / slot.render_cost_us
                        } else {
                            0.0
                        },
                        render_cost_us: slot.render_cost_us,
                        gpu_render_cost_us: slot.gpu_render_cost_us,
                        fps: slot.deck.fps(),
                        still: slot.deck.is_still(mixer.modulation()),
                        source_asleep: !slot.source_demand.wants_frames(),
                        running_analyzers: slot
                            .deck
                            .analyzers
                            .running_types()
                            .into_iter()
                            .map(|t| RunningAnalyzerSnapshot { analyzer_type: t })
                            .collect(),
                    }
                })
                .collect();

            let ch_effects = ch
                .effects
                .iter()
                .map(|e| EffectSnapshot {
                    uuid: e.uuid().to_owned(),
                    name: e.name(),
                    enabled: e.enabled,
                    params: build_shader_params(&e.shader.name(), &e.params),
                    mask: e.mask.clone(),
                    mask_in_frame: None,
                    offline: e.offline().map(str::to_owned),
                })
                .collect();

            let (drawn, drawn_for) = channel_drawn(app, &watched, ch_idx);
            ChannelSnapshot {
                idx: ch_idx,
                uuid: ch.uuid().to_string(),
                name: ch.name.clone(),
                opacity: ch.opacity,
                blend_mode: ch.blend_mode,
                decks,
                effects: ch_effects,
                render_time_ms: ch.render_time_ms,
                active_deck_count: ch.active_deck_count,
                overlay: ch.overlay,
                on_air: channel_on_air(app, &on_air, ch),
                drawn,
                drawn_for,
                color: ch.color,
            }
        })
        .collect();

    let master_effects = mixer
        .master_effects()
        .iter()
        .map(|e| EffectSnapshot {
            uuid: e.uuid().to_owned(),
            name: e.name(),
            enabled: e.enabled,
            params: build_shader_params(&e.shader.name(), &e.params),
            mask: e.mask.clone(),
            mask_in_frame: None,
            offline: e.offline().map(str::to_owned),
        })
        .collect();

    let auto_crossfade_active = mixer.is_crossfading();
    let auto_crossfade_progress = mixer
        .auto_crossfade()
        .as_ref()
        .map_or(0.0, |a| a.progress());

    let transition_names = app
        .registry
        .transitions()
        .iter()
        .map(|s| s.name())
        .collect();
    let active_transition_name = mixer.active_transition().as_ref().map(|t| t.name.clone());

    let sequences = build_sequence_snapshots(mixer);

    MixerSnapshot {
        channels,
        crossfader: mixer.crossfader(),
        auto_crossfade_active,
        auto_crossfade_progress,
        master_effects,
        active_transition_name,
        transition_names,
        sequences,
        tonemap_mode: mixer.tonemap_mode(),
        active_lut: mixer
            .active_lut_filename()
            .map(std::string::ToString::to_string),
        main: {
            let mut main = crate::mixer::MainSnapshot::of(mixer.mix_mode(), mixer.main());
            // Showing only if its channel is drawn: its opacity as resolved,
            // with any automation or modulation, above 0.
            main.overlays_showing.retain(|uuid| {
                mixer
                    .find_channel_by_uuid(uuid)
                    .is_some_and(|i| mixer.channel_opacity(i) > 0.0)
            });
            main
        },
    }
}

fn build_shader_params(
    shader_name: &str,
    params: &crate::params::ShaderParams,
) -> ShaderParamsSnapshot {
    let params_vec = params
        .param_order
        .iter()
        .filter_map(|name| {
            let value = params.values.get(name)?;
            let def = params.definitions.get(name);
            Some(ParamSnapshot {
                name: name.clone(),
                label: def.and_then(|d| d.label.clone()),
                value: *value,
                min: def.and_then(|d| d.min),
                max: def.and_then(|d| d.max),
                choices: def.and_then(crate::isf::ISFInput::choices),
            })
        })
        .collect();

    ShaderParamsSnapshot {
        shader_name: shader_name.to_string(),
        params: params_vec,
    }
}

/// Normalized (`0..1`) value of a depth-preprocessor param. `name` is one of the
/// router names in `src/internal/depth/preprocess.rs`; unknown names read as `0`.
fn normalized_prepro_param(
    params: &crate::depth::preprocess::DepthPreprocessParams,
    name: &str,
) -> f32 {
    params.normalized_param(name).unwrap_or_default()
}

fn build_sequence_snapshots(mixer: &crate::mixer::Mixer) -> Vec<SequenceSnapshot> {
    let channel_names: std::collections::HashMap<&str, &str> = mixer
        .channels()
        .iter()
        .map(|c| (c.uuid(), c.name.as_str()))
        .collect();
    mixer
        .transition_sequences()
        .iter()
        .map(|seq| {
            let steps = seq
                .steps
                .iter()
                .map(|step| {
                    let (label, kind) = match &step.kind {
                        crate::mixer::StepKind::Fade {
                            from_ch,
                            to_ch,
                            duration,
                            easing,
                            transition_shader,
                            target_amount,
                        } => {
                            let unit_label = duration.unit().label();
                            let easing_name = format!("{easing:?}");
                            let label = format!(
                                "Fade {} -> {} ({:.1}{})",
                                channel_names.get(from_ch.as_str()).copied().unwrap_or("?"),
                                channel_names.get(to_ch.as_str()).copied().unwrap_or("?"),
                                duration.value(),
                                unit_label
                            );
                            (
                                label,
                                SequenceStepKindSnapshot::Fade {
                                    from_ch: from_ch.clone(),
                                    to_ch: to_ch.clone(),
                                    duration_val: duration.value(),
                                    duration_unit: duration.unit(),
                                    easing: easing_name,
                                    transition_shader: transition_shader.clone(),
                                    target_amount: *target_amount,
                                },
                            )
                        }
                        crate::mixer::StepKind::Wait { duration } => {
                            let unit_label = duration.unit().label();
                            let label = format!("Wait {:.1}{}", duration.value(), unit_label);
                            (
                                label,
                                SequenceStepKindSnapshot::Wait {
                                    duration_val: duration.value(),
                                    duration_unit: duration.unit(),
                                },
                            )
                        }
                        crate::mixer::StepKind::GoTo { step_index } => {
                            let label = format!("GoTo step {step_index}");
                            (
                                label,
                                SequenceStepKindSnapshot::GoTo {
                                    step_index: *step_index,
                                },
                            )
                        }
                    };
                    SequenceStepSnapshot { label, kind }
                })
                .collect();
            SequenceSnapshot {
                uuid: seq.uuid.clone(),
                name: seq.name.clone(),
                enabled: seq.enabled,
                playing: seq.state.playing,
                current_step: seq.state.current_step,
                step_elapsed: seq.state.step_elapsed,
                steps,
            }
        })
        .collect()
}

/// Build a `RegistrySnapshot` from the current `VardaApp` state.
pub(crate) fn build_registry_snapshot(app: &VardaApp) -> RegistrySnapshot {
    let mut generators: Vec<(String, usize)> = app
        .registry
        .generators()
        .iter()
        .enumerate()
        .map(|(i, s)| (s.name(), i))
        .collect();
    generators.sort_by_key(|a| a.0.to_lowercase());
    let broadcast = broadcast_looks(&app.registry.generators());
    let frames = frame_looks(&app.registry.filters());
    // A layer's own mask is made from Input Settings, not dropped from the
    // Library: alone, it would just make the layer vanish. Its frame is set
    // there too: added as any effect it would run after Transform, a frame
    // round the whole picture's place rather than the layer.
    let mut filters: Vec<(String, usize)> = app
        .registry
        .filters()
        .iter()
        .enumerate()
        .map(|(i, s)| (s.name(), i))
        .filter(|(name, _)| {
            name != crate::engine::value::mask::LAYER_MASK_EFFECT
                && !crate::engine::value::frame::is_frame(name)
        })
        .collect();
    filters.sort_by_key(|a| a.0.to_lowercase());
    RegistrySnapshot {
        generators,
        broadcast,
        filters,
        frames,
        shader_count: app.registry.count(),
    }
}

/// The Broadcast backgrounds among `generators` (by their index there): the
/// shaders in the "Broadcast" category, each with its mood and a title from
/// its description ("Hex field — a slow wave…" → "Hex field"), by mood then
/// title.
pub(crate) fn broadcast_looks(
    generators: &[&crate::isf::ISFShader],
) -> Vec<crate::engine::BroadcastLook> {
    let mut looks: Vec<crate::engine::BroadcastLook> = generators
        .iter()
        .enumerate()
        .filter_map(|(index, shader)| {
            let categories = shader.metadata.categories.as_ref()?;
            if !categories.iter().any(|c| c == "Broadcast") {
                return None;
            }
            let mood = categories
                .iter()
                .find(|c| crate::engine::BROADCAST_MOODS.contains(&c.as_str()))
                .cloned()
                .unwrap_or_else(|| "Colours".to_string());
            let name = shader.name();
            let title = shader
                .metadata
                .description
                .as_deref()
                .and_then(|d| d.split(" — ").next())
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map_or_else(|| name.clone(), str::to_string);
            Some(crate::engine::BroadcastLook {
                name,
                title,
                mood,
                index,
            })
        })
        .collect();
    let rank = |mood: &str| {
        crate::engine::BROADCAST_MOODS
            .iter()
            .position(|m| *m == mood)
            .unwrap_or(99)
    };
    looks.sort_by(|a, b| {
        rank(&a.mood)
            .cmp(&rank(&b.mood))
            .then_with(|| a.title.cmp(&b.title))
    });
    looks
}

/// The frames among `filters`: the `frame_*` shaders, each with a title
/// from its description ("HUD frame — machined gunmetal…" → "HUD frame"),
/// by title.
pub(crate) fn frame_looks(filters: &[&crate::isf::ISFShader]) -> Vec<crate::engine::FrameLook> {
    let mut frames: Vec<crate::engine::FrameLook> = filters
        .iter()
        .filter(|shader| crate::engine::value::frame::is_frame(&shader.name()))
        .map(|shader| {
            let name = shader.name();
            let title = shader
                .metadata
                .description
                .as_deref()
                .and_then(|d| d.split(" — ").next())
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map_or_else(|| name.clone(), str::to_string);
            crate::engine::FrameLook { name, title }
        })
        .collect();
    frames.sort_by(|a, b| a.title.cmp(&b.title));
    frames
}

/// Build a `MidiSnapshot` from the current `VardaApp` state.
pub(crate) fn build_midi_snapshot(app: &VardaApp) -> MidiSnapshot {
    let devices = app
        .input
        .midi_devices
        .as_ref()
        .map(|mgr| {
            mgr.device_list()
                .iter()
                .map(|d| MidiDeviceSnapshot {
                    id: d.id,
                    name: d.name.clone(),
                    enabled: d.enabled,
                    has_output: d.has_output,
                    profile: d.profile_name().to_string(),
                })
                .collect()
        })
        .unwrap_or_default();

    let mappings = {
        let sorted = app.input.midi_mappings.sorted_mappings();
        sorted
            .iter()
            .map(|(key, path)| {
                let dev_name = app
                    .input
                    .midi_devices
                    .as_ref()
                    .and_then(|mgr| mgr.device(key.device_id()))
                    .map_or_else(|| format!("Device {}", key.device_id()), |d| d.name.clone());
                MidiMappingSnapshot {
                    key: *key,
                    key_display: format!("{key}"),
                    device_name: dev_name,
                    param_path: path.clone(),
                }
            })
            .collect()
    };

    MidiSnapshot {
        devices,
        mappings,
        waiting: app.input.midi_mappings.waiting_for(),
        learn_active: app.input.midi_mappings.learn_mode,
        learn_target: app.input.midi_mappings.learn_target.clone(),
    }
}

/// Build a `CameraSnapshot` from the current `VardaApp` state.
pub(crate) fn build_camera_snapshot(app: &VardaApp) -> CameraSnapshot {
    CameraSnapshot {
        devices: app
            .camera_manager
            .devices()
            .iter()
            .map(|d| (d.name.clone(), d.id))
            .collect(),
        modes: app
            .camera_manager
            .devices()
            .iter()
            .map(|d| (d.id, d.modes()))
            .collect(),
        access_denied: app.camera_manager.access_denied(),
        with_own_sound: app.camera_manager.with_own_sound(),
        following_signal: app.camera_manager.following_signal(),
        video_effects: app
            .camera_manager
            .video_effects()
            .iter()
            .map(|e| (*e).to_string())
            .collect(),
    }
}

/// Build a `DepthSensorSnapshot` from the current `VardaApp` state.
pub(crate) fn build_depth_sensor_snapshot(app: &VardaApp) -> crate::engine::DepthSensorSnapshot {
    crate::engine::DepthSensorSnapshot {
        devices: app
            .depth_manager()
            .devices()
            .iter()
            .map(|d| (d.name.clone(), d.id))
            .collect(),
    }
}

/// Build a `ScreenCaptureSnapshot` from the current `VardaApp` state.
pub(crate) fn build_screen_capture_snapshot(
    app: &VardaApp,
) -> crate::engine::ScreenCaptureSnapshot {
    let mgr = app.screen_capture_manager();
    crate::engine::ScreenCaptureSnapshot {
        targets: mgr
            .targets()
            .iter()
            .map(|t| crate::engine::CaptureTargetSnapshot {
                kind: t.kind.as_str().to_string(),
                label: t.label.clone(),
                app: t.app.clone(),
                title: t.title.clone(),
                width: t.width,
                height: t.height,
                is_varda: t.is_varda,
                uuid: t.uuid.clone(),
            })
            .collect(),
        permission: mgr.permission_state().as_str().to_string(),
        available: mgr.is_available(),
        backend: mgr.backend_name().to_string(),
        active_captures: mgr.active_ids().len(),
    }
}

/// Build a `ClockSnapshot` from the current clock manager state.
pub(crate) fn build_clock_snapshot(app: &VardaApp) -> ClockSnapshot {
    use crate::engine::types::DetectedClockSourceSnapshot;

    let clock = app.input.clock_manager.state();
    let (source_label, device_name) = match &clock.source {
        crate::clock::ClockSource::Audio => ("Audio".to_string(), None),
        crate::clock::ClockSource::MidiClock { device_name, .. } => {
            ("MIDI".to_string(), Some(device_name.clone()))
        }
        crate::clock::ClockSource::OscClock => ("OSC".to_string(), None),
        crate::clock::ClockSource::Manual => ("Manual".to_string(), None),
    };

    let detected_midi_sources = app
        .input
        .clock_manager
        .detected_midi_sources()
        .into_iter()
        .map(|s| DetectedClockSourceSnapshot {
            device_id: s.device_id,
            device_name: s.device_name,
            bpm: s.bpm,
        })
        .collect();

    let preference = app.input.clock_manager.preference();
    let (preference_label, preference_force_device_id) = match preference {
        crate::clock::ClockPreference::Auto => ("Auto".to_string(), None),
        crate::clock::ClockPreference::ForceMidi { device_id } => {
            (format!("ForceMidi({device_id})"), Some(*device_id))
        }
        crate::clock::ClockPreference::ForceOsc => ("ForceOsc".to_string(), None),
        crate::clock::ClockPreference::ForceAudio => ("ForceAudio".to_string(), None),
        crate::clock::ClockPreference::ForceManual { .. } => ("ForceManual".to_string(), None),
    };

    ClockSnapshot {
        bpm: if clock.active { Some(clock.bpm) } else { None },
        beat_phase: clock.beat_phase,
        source_label,
        device_name,
        active: clock.active,
        detected_midi_sources,
        osc_active: app.input.clock_manager.osc_active(),
        osc_bpm: app.input.clock_manager.osc_bpm(),
        audio_bpm: if clock.active && matches!(clock.source, crate::clock::ClockSource::Audio) {
            Some(clock.bpm)
        } else {
            None
        },
        preference_label,
        preference_force_device_id,
        manual_bpm: app.input.clock_manager.manual_bpm(),
        beat_followers: app
            .mixer
            .modulation()
            .followers_of(crate::timebase::Timebase::Beat),
    }
}

/// Build the transport snapshot, adding what the `From` impl cannot see: the
/// follower count, which lives in the modulation engine, and the record state,
/// which is the session's.
pub(crate) fn build_transport_snapshot(app: &VardaApp) -> crate::engine::types::TransportSnapshot {
    let mut snapshot: crate::engine::types::TransportSnapshot = (&app.transport).into();
    snapshot.followers = app
        .mixer
        .modulation()
        .followers_of(crate::timebase::Timebase::Transport);
    snapshot.record_armed = app.record_armed();
    snapshot.recording_params = app.recording_params();
    snapshot
}

/// Build the timecode diagnostics: every input heard, and which one drives.
pub(crate) fn build_timecode_snapshot(app: &VardaApp) -> crate::engine::types::TimecodeSnapshot {
    let manager = &app.input.timecode;
    crate::engine::types::TimecodeSnapshot {
        inputs: manager
            .inputs()
            .iter()
            .map(|input| crate::engine::types::TimecodeInputSnapshot {
                key: input.source.key(),
                label: input.source.label(),
                position: input.position,
                timecode: input.label(),
                rate: input.rate,
                running: input.running,
                freewheeling: input.freewheeling,
                speed: input.speed,
            })
            .collect(),
        resolved: manager.resolved_key(),
        preference: manager.preference(),
        ltc_input: manager.ltc_input(),
    }
}

/// Build the arrangement snapshot, or `None` for a Performance-only scene.
pub(crate) fn build_arrangement_snapshot(
    app: &VardaApp,
) -> Option<crate::engine::types::ArrangementSnapshot> {
    let config = app.mixer.arrangement()?;
    Some(crate::engine::types::ArrangementSnapshot {
        engaged: app.arrangement_authority().is_engaged(),
        overridden_params: app
            .mixer
            .modulation()
            .overridden_params()
            .map(String::from)
            .collect(),
        duration: config.duration(),
        config: config.clone(),
    })
}

/// Build a full `EngineState` from all subsystem snapshots.
/// Snapshot every production bus, in configured order.
fn build_bus_snapshots(app: &VardaApp) -> Vec<crate::engine::types::BusSnapshot> {
    use crate::engine::types::{BusSnapshot, BusTransitionSnapshot};
    app.production_buses()
        .iter()
        .map(|bus| BusSnapshot {
            uuid: bus.uuid().to_string(),
            name: bus.name.clone(),
            preview: bus.preview().clone(),
            program: bus.program().clone(),
            preview_resolved: bus.preview_resolved(),
            program_resolved: bus.program_resolved(),
            canvas: bus.canvas(),
            audio_mix: bus.audio_mix().clone(),
            auto_duration: bus.auto_duration,
            hidden_layers: bus.hidden_layers().to_vec(),
            hidden_sources: bus.hidden_sources().to_vec(),
            transition: bus.transition().map(|t| BusTransitionSnapshot {
                from: t.from.clone(),
                to: t.to.clone(),
                duration: t.duration as f32,
                progress: t.progress(),
                mix: t.mix(),
                from_resolved: t.from_resolved,
                to_resolved: t.to_resolved,
            }),
            screen: app.bus_screen(bus.uuid()),
        })
        .collect()
}

/// How evenly frames have been started, and each output window's presents.
fn build_pacing_snapshot(app: &VardaApp) -> crate::engine::PacingSnapshot {
    let stats = &app.frame_stats;
    // The first interval after a pause (a launch, a dialog) is not a frame.
    let intervals: Vec<f32> = stats
        .intervals
        .iter()
        .copied()
        .filter(|ms| *ms > 0.0 && *ms < 1000.0)
        .collect();
    let count = intervals.len().max(1) as f32;
    let mean = intervals.iter().sum::<f32>() / count;
    let variance = intervals.iter().map(|ms| (ms - mean).powi(2)).sum::<f32>() / count;
    let outputs = app
        .output
        .outputs
        .iter()
        .filter_map(|output| match output {
            crate::renderer::context::UnifiedOutput::Window(w) => {
                Some(crate::engine::OutputPacing {
                    name: w.name.clone(),
                    presents: w.presents,
                    pace_skipped: w.pace_skipped,
                    unavailable: w.unavailable,
                    follows_clock: w.clock_display.is_some() && w.follows_clock(),
                    on_screen: w.on_screen.stats(),
                })
            }
            crate::renderer::context::UnifiedOutput::Headless(_) => None,
        })
        .collect::<Vec<_>>();
    #[allow(clippy::cast_possible_truncation)]
    let inputs = app
        .camera_manager
        .picture_delays()
        .into_iter()
        .chain(app.screen_capture_manager.picture_delays())
        .map(|(name, behind)| crate::engine::InputPacing {
            name,
            behind_ms: (behind * 1000.0) as f32,
        })
        .collect();
    crate::engine::PacingSnapshot {
        clock: stats.clock.clone(),
        tiles_seen: app.tile_channels().to_vec(),
        tiles_resting: app.mixer.tiles_resting(),
        frames_in_flight: app.frames_in_flight(),
        frame_pacing: app.frame_pacing(),
        interval_mean_ms: mean,
        interval_stdev_ms: variance.sqrt(),
        interval_min_ms: intervals
            .iter()
            .copied()
            .fold(f32::INFINITY, f32::min)
            .min(mean),
        interval_max_ms: intervals.iter().copied().fold(0.0, f32::max),
        intervals: u32::try_from(intervals.len()).unwrap_or(u32::MAX),
        late_frames: super::late_frames(&stats.intervals, app.target_fps),
        held_frames: crate::engine::most_held(&outputs).map_or(0, |(_, held)| held),
        outputs,
        inputs,
        parts: stats.parts.stats(),
        slow_frames: stats.parts.slow_frames(),
        clock_timestamps: app.clock_timestamps(),
        frame_hold: app.frame_hold(),
        control_vsync: app.control_vsync(),
        control_queue: stats.control_queue.clone(),
        display_link: stats.display_link.clone(),
        control_on_screen: stats.control_on_screen.clone(),
        control_parts: stats.control_parts.clone(),
        control_slow_frames: stats.control_slow_frames.clone(),
        control_rate: stats.control_rate.clone(),
        gpu_busy_pct: stats.system_monitor.gpu_busy(),
        gpu_app_pct: stats.system_monitor.nida_gpu(),
        footprint_bytes: stats.system_monitor.nida_ram(),
        control_monitors: stats.control_monitors,
        gpu_time: stats.gpu_time.snapshot(),
    }
}

pub(crate) fn build_engine_state(app: &VardaApp) -> EngineState {
    use crate::engine::traits::{
        AnalyzerQueries, AudioQueries, MacroQueries, MixerQueries, ModulationQueries, OutputQueries,
    };
    EngineState {
        mixer: app.mixer_snapshot(),
        buses: build_bus_snapshots(app),
        rundown: app.rundown_snapshot(),
        audio: app.audio_snapshot(),
        audio_mix: {
            let mut mix = app.audio_mix().snapshot();
            mix.stopping = app.sounds_stopping();
            mix
        },
        stream: crate::streaming::StreamSnapshot::of(app.stream_settings(), app.stream_status()),
        record: crate::record::RecordSnapshot {
            options: app.record_settings().options.clone(),
            status: app.record_status(),
        },
        modulation: app.modulation_snapshot(),
        outputs: app.output_snapshot(),
        registry: build_registry_snapshot(app),
        midi: build_midi_snapshot(app),
        cameras: build_camera_snapshot(app),
        depth_sensors: build_depth_sensor_snapshot(app),
        screen_capture: build_screen_capture_snapshot(app),
        clock: build_clock_snapshot(app),
        transport: build_transport_snapshot(app),
        timecode: build_timecode_snapshot(app),
        arrangement: build_arrangement_snapshot(app),
        fps: app.frame_stats.fps_smoothed,
        frame_count: app.frame_stats.frame_count,
        target_fps: app.target_fps,
        render: crate::engine::types::RenderSnapshot {
            width: app.render_width,
            height: app.render_height,
            auto: app.render_auto(),
            hint: app.render_hint(),
        },
        pacing: build_pacing_snapshot(app),
        ndi_sources: app.external_io.ndi_manager.discovered_sources(),
        decklink_devices: crate::decklink::known_devices(),
        ndi_available: app.external_io.ndi_manager.is_available(),
        #[cfg(target_os = "macos")]
        syphon_sources: app.external_io.syphon_manager.discovered_sources(),
        #[cfg(target_os = "macos")]
        syphon_available: app.external_io.syphon_manager.is_available(),
        #[cfg(not(target_os = "macos"))]
        syphon_sources: vec![],
        #[cfg(not(target_os = "macos"))]
        syphon_available: false,
        stream_receivers: build_stream_receiver_snapshots(app),
        analyzers: app.available_analyzers(),
        macros: app.macro_snapshot(),
        can_undo: app.history_can_undo(),
        can_redo: app.history_can_redo(),
    }
}

/// What receiver `i` adds to its stream's delay, ms (see `StreamManager::delay`).
fn delay_ms(app: &VardaApp, i: usize) -> Option<u32> {
    app.external_io
        .stream_manager
        .delay(i)
        .map(|d| u32::try_from(d.as_millis()).unwrap_or(u32::MAX))
}

/// Whole seconds receiver `i` has shown no new picture since its sender
/// stopped (see `StreamManager::quiet`).
fn quiet_s(app: &VardaApp, i: usize) -> Option<u32> {
    app.external_io
        .stream_manager
        .quiet(i)
        .map(|d| u32::try_from(d.as_secs()).unwrap_or(u32::MAX))
}

/// Receiver `i` as it is now (see `StreamReceiverSnapshot`), for the layer
/// that shows it.
fn stream_of(app: &VardaApp, i: usize) -> Option<crate::engine::types::StreamReceiverSnapshot> {
    use crate::stream::StreamProtocol;
    let manager = &app.external_io.stream_manager;
    let url = manager.receiver_url(i)?;
    let mode = match manager.receiver_protocol(i)? {
        StreamProtocol::Srt { mode } => format!("{mode}").to_lowercase(),
        StreamProtocol::Rtmp { mode } => format!("{mode}").to_lowercase(),
        StreamProtocol::Hls if crate::stream::is_rtsp(url) => "rtsp".to_string(),
        StreamProtocol::Hls => "hls".to_string(),
        StreamProtocol::Dash => "dash".to_string(),
    };
    Some(crate::engine::types::StreamReceiverSnapshot {
        url: url.to_string(),
        mode,
        connected: manager.is_connected(i),
        delay_ms: delay_ms(app, i),
        problem: manager.problem(i),
        quiet_s: quiet_s(app, i),
        bits: manager.bits(i),
    })
}

/// Build stream library snapshots: library entries merged with active receiver status.
fn build_stream_receiver_snapshots(
    app: &VardaApp,
) -> Vec<crate::engine::types::StreamReceiverSnapshot> {
    let mut result: Vec<crate::engine::types::StreamReceiverSnapshot> = Vec::new();

    // Add library entries (configured but possibly not connected)
    for (url, mode) in &app.external_io.stream_library {
        // Its receiver: the one showing, if one is; else the one in use
        // for the address (not one taken off: that is nothing of the
        // show's any more).
        let of_this = (0..app.external_io.stream_manager.receiver_count()).rev().find(|i| {
            app.external_io.stream_manager.receiver_url(*i) == Some(url.as_str())
                && !app.external_io.stream_manager.taken_off(*i)
        });
        let showing = (0..app.external_io.stream_manager.receiver_count()).find(|i| {
            app.external_io.stream_manager.receiver_url(*i) == Some(url.as_str())
                && app.external_io.stream_manager.is_connected(*i)
        });
        result.push(crate::engine::types::StreamReceiverSnapshot {
            url: url.clone(),
            mode: format!("{mode}").to_lowercase(),
            connected: showing.is_some(),
            delay_ms: showing.and_then(|i| delay_ms(app, i)),
            // (All of one receiver: the one showing, when one is.)
            problem: showing
                .or(of_this)
                .and_then(|i| app.external_io.stream_manager.problem(i)),
            quiet_s: showing.or(of_this).and_then(|i| quiet_s(app, i)),
            bits: showing
                .or(of_this)
                .and_then(|i| app.external_io.stream_manager.bits(i)),
        });
    }

    // Add active receivers not already in the library (e.g. restored from scene)
    // (Of several for one address — one taken off and added again — the
    // one showing, else the latest: the first here is the one listed.)
    let mut receivers: Vec<usize> = (0..app.external_io.stream_manager.receiver_count()).collect();
    receivers.sort_by_key(|i| {
        (
            !app.external_io.stream_manager.is_connected(*i),
            std::cmp::Reverse(*i),
        )
    });
    for i in receivers {
        // (Every kind: asked only for an SRT input's mode, an RTMP, HLS or
        // DASH input not in the library was left out of the list.)
        use crate::stream::StreamProtocol;
        // (Not one taken off: an input deleted was listed on, not
        // connected, for as long as Nida ran — Max5, 9 Dec 2026.)
        if app.external_io.stream_manager.taken_off(i) {
            continue;
        }
        let mode = match app.external_io.stream_manager.receiver_protocol(i) {
            Some(StreamProtocol::Srt { mode }) => Some(format!("{mode}")),
            Some(StreamProtocol::Rtmp { mode }) => Some(format!("{mode}")),
            // (The address kind: an RTSP camera's too.)
            Some(StreamProtocol::Hls) => Some(
                if app
                    .external_io
                    .stream_manager
                    .receiver_url(i)
                    .is_some_and(crate::stream::is_rtsp)
                {
                    "rtsp"
                } else {
                    "hls"
                }
                .to_string(),
            ),
            Some(StreamProtocol::Dash) => Some("dash".to_string()),
            None => None,
        };
        if let (Some(url), Some(mode)) = (app.external_io.stream_manager.receiver_url(i), mode) {
            if !result.iter().any(|r| r.url == url) {
                result.push(crate::engine::types::StreamReceiverSnapshot {
                    url: url.to_string(),
                    mode: mode.to_lowercase(),
                    connected: app.external_io.stream_manager.is_connected(i),
                    delay_ms: delay_ms(app, i),
                    problem: app.external_io.stream_manager.problem(i),
                    quiet_s: quiet_s(app, i),
                    bits: app.external_io.stream_manager.bits(i),
                });
            }
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::traits::*;

    fn headless_app() -> Option<super::super::VardaApp> {
        let gpu = crate::renderer::context::GpuContext::new_headless().ok()?;
        let config = crate::testing::headless_config();
        super::super::VardaApp::new(gpu, &config).ok()
    }

    /// The Broadcast backgrounds are the generators in the Broadcast
    /// category, each by its mood, titled from its description, in mood
    /// order; the rest are not among them.
    #[test]
    fn the_broadcast_looks_are_its_category_by_mood() {
        let shader = |categories: &str, description: &str, file: &str| {
            let mut s = crate::isf::ISFShader::from_string(&format!(
                "/*{{\"DESCRIPTION\": \"{description}\", \"CATEGORIES\": [{categories}], \"INPUTS\": []}}*/\nvoid main() {{}}"
            ))
            .expect("a shader");
            s.file_path = Some(format!("/x/{file}.fs"));
            s
        };
        let calm = shader(
            "\"Generator\", \"Broadcast\", \"Calm\"",
            "Aurora — slow curtains",
            "broadcast_aurora",
        );
        let plain = shader("\"Generator\"", "Plasma", "plasma");
        let tech = shader(
            "\"Generator\", \"Broadcast\", \"Tech\"",
            "Hex field — a wave",
            "broadcast_hex_glow",
        );
        let looks = broadcast_looks(&[&calm, &plain, &tech]);
        let seen: Vec<(&str, &str, &str, usize)> = looks
            .iter()
            .map(|l| (l.title.as_str(), l.mood.as_str(), l.name.as_str(), l.index))
            .collect();
        assert_eq!(
            seen,
            vec![
                ("Hex field", "Tech", "broadcast_hex_glow", 2),
                ("Aurora", "Calm", "broadcast_aurora", 0)
            ]
        );
    }

    /// The shipped library holds the frames, each under a title of its own,
    /// and keeps them out of the effects the Library offers: a frame is set
    /// on a layer from Input Settings.
    #[test]
    fn the_library_holds_the_frames_apart_from_the_effects() {
        let Some(app) = headless_app() else {
            return;
        };
        let registry = build_registry_snapshot(&app);
        assert!(registry.frames.len() >= 12, "{:?}", registry.frames);
        for frame in &registry.frames {
            assert!(crate::engine::value::frame::is_frame(&frame.name), "{frame:?}");
            assert!(
                !frame.title.is_empty() && !frame.title.starts_with("frame_"),
                "a title to read: {frame:?}"
            );
            assert!(
                !registry.filters.iter().any(|(name, _)| *name == frame.name),
                "{}: among the effects",
                frame.name
            );
        }
        for title in [
            "Electric",
            "Flare",
            "HUD frame",
            "HUD lines",
            "Neon arrows",
            "Neon double",
            "Neon ring",
            "Silver deco",
            "Stepped neon",
            "Stream overlay",
            "Two-tone neon",
            "White neon",
        ] {
            assert!(
                registry.frames.iter().any(|f| f.title == title),
                "{title} among {:?}",
                registry.frames
            );
        }
    }

    /// The shipped library holds the Broadcast backgrounds, every mood among
    /// them, each found by its index among the generators.
    #[test]
    fn the_library_holds_the_broadcast_looks() {
        let Some(app) = headless_app() else {
            return;
        };
        let registry = build_registry_snapshot(&app);
        assert!(registry.broadcast.len() >= 27, "{:?}", registry.broadcast);
        for mood in crate::engine::BROADCAST_MOODS {
            assert!(
                registry.broadcast.iter().any(|l| l.mood == mood),
                "no {mood} look"
            );
        }
        let generators = app.registry.generators();
        for look in &registry.broadcast {
            assert_eq!(generators[look.index].name(), look.name);
        }
    }

    /// An overlay counts as showing only while its channel is drawn: on (or
    /// fading out), and its opacity, as resolved, above 0.
    #[test]
    fn an_overlay_shows_only_while_its_channel_is_drawn() {
        use crate::engine::EngineCommand as C;
        let Some(mut app) = headless_app() else {
            return;
        };
        let ch = app.mixer_ref().channels()[1].uuid().to_string();
        app.execute_command(C::SetMixMode {
            mode: crate::mixer::MixMode::Program,
        });
        app.execute_command(C::SetChannelOverlay {
            channel_uuid: ch.clone(),
            overlay: true,
        });
        app.execute_command(C::SetOverlayOn {
            channel_uuid: ch.clone(),
            on: true,
            fade: false,
        });
        app.render_mixer_frame();
        let showing =
            |app: &super::super::VardaApp| build_mixer_snapshot(app).main.overlays_showing;
        assert_eq!(showing(&app), vec![ch.clone()]);
        app.execute_command(C::SetChannelOpacity {
            channel_uuid: ch,
            opacity: 0.0,
        });
        assert!(showing(&app).is_empty(), "its channel not drawn");
    }

    /// KJ's show of 1 Dec 2026 drew 33 inputs of 59, three of them shown
    /// nowhere he could see, while its LED wall lost frames. Each input now
    /// says how often it is drawn and what every frame for: on air, shown
    /// inside an input on air, on a bus's Preview, cued — or not at all.
    /// And the reasons name exactly the channels the frame is asked to keep
    /// drawn.
    #[test]
    fn a_channel_says_what_it_is_drawn_for() {
        use crate::engine::{CommandResult, EngineCommand as C};
        let Some(mut app) = headless_app() else {
            return;
        };
        app.execute_command(C::SetMixMode {
            mode: crate::mixer::MixMode::Program,
        });
        let channel = |app: &mut super::super::VardaApp| {
            let CommandResult::OkWithId { uuid } = app.execute_command(C::AddChannel) else {
                panic!("no channel");
            };
            app.add_solid_color_deck(&uuid, [1.0, 0.0, 0.0, 1.0])
                .unwrap();
            uuid
        };
        let (main, inside, staged, cued, off) = (
            channel(&mut app),
            channel(&mut app),
            channel(&mut app),
            channel(&mut app),
            channel(&mut app),
        );
        let shown = app.execute_command(C::AddTapDeck {
            channel_uuid: main.clone(),
            source: crate::scene::TapSourceConfig::Channel {
                uuid: inside.clone(),
            },
        });
        assert!(matches!(shown, CommandResult::OkWithId { .. }), "{shown:?}");
        app.execute_command(C::TakeToMain {
            source: crate::mixer::MainSource::Channel(main.clone()),
            fade: false,
        });
        let CommandResult::OkWithId { uuid: bus } = app.execute_command(C::AddBus {
            name: "LED".into(),
            width: 1920,
            height: 1080,
        }) else {
            panic!("no bus");
        };
        app.execute_command(C::SetBusPreview {
            uuid: bus,
            input: crate::bus::BusInputRef::Channel(staged.clone()),
        });
        let index = |app: &super::super::VardaApp, uuid: &str| {
            app.mixer
                .channels()
                .iter()
                .position(|ch| ch.uuid() == uuid)
                .unwrap()
        };
        app.set_preview_channels(vec![index(&app, &cued)]);
        for _ in 0..3 {
            app.advance_frame_state();
            app.render_mixer_frame();
        }
        let said = |app: &super::super::VardaApp, uuid: &str| {
            let ch = build_mixer_snapshot(app)
                .channels
                .into_iter()
                .find(|c| c.uuid == uuid)
                .unwrap();
            (ch.drawn, ch.drawn_for)
        };
        let every = |why: &[&str]| {
            (
                "every_frame".to_string(),
                why.iter().map(ToString::to_string).collect::<Vec<_>>(),
            )
        };
        let main_name = build_mixer_snapshot(&app)
            .channels
            .into_iter()
            .find(|c| c.uuid == main)
            .unwrap()
            .name;
        assert_eq!(said(&app, &main), every(&["on air"]));
        assert_eq!(said(&app, &inside), every(&[&format!("shown in {main_name}")]));
        // Staged on a bus's Preview and seen nowhere else: kept ready, a few
        // times a second — not every frame for nobody.
        assert_eq!(
            said(&app, &staged),
            ("ready".to_string(), vec!["Preview of LED".to_string()])
        );
        assert_eq!(app.staged_channels(), vec![index(&app, &staged)]);
        // Made an overlay and switched on over Main: on air there, however
        // faint its fade has it yet — not kept ready.
        app.execute_command(C::SetChannelOverlay {
            channel_uuid: staged.clone(),
            overlay: true,
        });
        assert_eq!(app.staged_channels(), vec![index(&app, &staged)], "an overlay that is off");
        app.execute_command(C::SetOverlayOn {
            channel_uuid: staged.clone(),
            on: true,
            fade: false,
        });
        assert!(app.staged_channels().is_empty(), "an overlay showing on Main");
        app.execute_command(C::SetOverlayOn {
            channel_uuid: staged.clone(),
            on: false,
            fade: false,
        });
        app.execute_command(C::SetChannelOverlay {
            channel_uuid: staged.clone(),
            overlay: false,
        });
        assert_eq!(app.staged_channels(), vec![index(&app, &staged)]);
        assert_eq!(said(&app, &cued), every(&["cued"]));
        assert_eq!(said(&app, &off), ("no".to_string(), vec![]), "off air, seen nowhere");
        // The reasons are of the channels the frame is asked to keep drawn,
        // and of no other.
        let mut asked = app.watched_channels();
        let mut named: Vec<usize> = app.watched_reasons().into_iter().map(|(ch, _)| ch).collect();
        asked.sort_unstable();
        asked.dedup();
        named.sort_unstable();
        named.dedup();
        assert_eq!(named, asked);
        assert!(asked.contains(&index(&app, &staged)) && asked.contains(&index(&app, &cued)));
    }

    /// Where each channel is on air, as the engine reckons it: on Main; on
    /// a bus showing it; shown inside another input that is on Main; or not.
    #[test]
    fn a_channel_says_where_it_is_on_air() {
        use crate::engine::{CommandResult, EngineCommand as C};
        let Some(mut app) = headless_app() else {
            return;
        };
        app.execute_command(C::SetMixMode {
            mode: crate::mixer::MixMode::Program,
        });
        let channel = |app: &mut super::super::VardaApp| {
            let CommandResult::OkWithId { uuid } = app.execute_command(C::AddChannel) else {
                panic!("no channel");
            };
            app.add_solid_color_deck(&uuid, [1.0, 0.0, 0.0, 1.0])
                .unwrap();
            uuid
        };
        let (main, inside, on_bus, off) = (
            channel(&mut app),
            channel(&mut app),
            channel(&mut app),
            channel(&mut app),
        );
        let shown = app.execute_command(C::AddTapDeck {
            channel_uuid: main.clone(),
            source: crate::scene::TapSourceConfig::Channel {
                uuid: inside.clone(),
            },
        });
        assert!(matches!(shown, CommandResult::OkWithId { .. }), "{shown:?}");
        app.execute_command(C::TakeToMain {
            source: crate::mixer::MainSource::Channel(main.clone()),
            fade: false,
        });
        let CommandResult::OkWithId { uuid: bus } = app.execute_command(C::AddBus {
            name: "TV".into(),
            width: 1920,
            height: 1080,
        }) else {
            panic!("no bus");
        };
        app.execute_command(C::SetBusPreview {
            uuid: bus.clone(),
            input: crate::bus::BusInputRef::Channel(on_bus.clone()),
        });
        app.execute_command(C::BusCut { uuid: bus.clone() });
        let at = |app: &super::super::VardaApp, uuid: &str| {
            build_mixer_snapshot(app)
                .channels
                .into_iter()
                .find(|c| c.uuid == uuid)
                .and_then(|c| c.on_air)
        };
        assert_eq!(at(&app, &main).as_deref(), Some("main"));
        assert_eq!(
            at(&app, &inside).as_deref(),
            Some("main"),
            "inside an input on Main"
        );
        assert_eq!(at(&app, &on_bus), Some(bus));
        assert_eq!(at(&app, &off), None);

        // Taken to Main itself with its one layer muted: on air still, its
        // own effects drawing on it.
        let index = app.mixer_ref().find_channel_by_uuid(&off).unwrap();
        let layer = app.mixer_ref().channels()[index].decks[0]
            .deck
            .uuid()
            .to_string();
        app.execute_command(C::SetDeckMute {
            deck_uuid: layer,
            mute: true,
        });
        app.execute_command(C::TakeToMain {
            source: crate::mixer::MainSource::Channel(off.clone()),
            fade: false,
        });
        assert_eq!(at(&app, &off).as_deref(), Some("main"), "muted, on Main");
    }

    #[test]
    fn snapshot_default_mixer_two_channels() {
        let Some(app) = headless_app() else {
            return;
        };
        let snap = build_mixer_snapshot(&app);
        assert_eq!(snap.channels.len(), 2);
        assert_eq!(snap.crossfader, 0.0);
        for ch in &snap.channels {
            assert!(ch.decks.is_empty());
        }
    }

    #[test]
    fn snapshot_deck_opacity_and_effective() {
        let Some(mut app) = headless_app() else {
            return;
        };
        let ch = build_mixer_snapshot(&app).channels[0].uuid.clone();
        let deck_uuid = app.add_solid_color_deck(&ch, [1.0, 0.0, 0.0, 1.0]).unwrap();
        app.set_deck_opacity(&deck_uuid, 0.5).unwrap();
        let snap = build_mixer_snapshot(&app);
        let deck = &snap.channels[0].decks[0];
        assert!((deck.opacity - 0.5).abs() < 1e-5);
        // No transition → effective == opacity
        assert!((deck.effective_opacity - 0.5).abs() < 1e-5);
    }

    #[test]
    fn snapshot_deck_with_effects() {
        let Some(mut app) = headless_app() else {
            return;
        };
        let ch = build_mixer_snapshot(&app).channels[0].uuid.clone();
        let deck_uuid = app.add_solid_color_deck(&ch, [1.0, 0.0, 0.0, 1.0]).unwrap();
        let target = crate::engine::types::EffectTarget::Deck(deck_uuid);
        let effect_uuid = app.add_effect(target, "invert").unwrap();

        let snap = build_mixer_snapshot(&app);
        let effects = &snap.channels[0].decks[0].effects;
        let names: Vec<&str> = effects.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["crop", "transform", "invert"], "after the defaults");
        assert_eq!(effects[2].uuid, effect_uuid);
    }

    #[test]
    fn snapshot_empty_channel_has_no_decks() {
        let Some(app) = headless_app() else {
            return;
        };
        let snap = build_mixer_snapshot(&app);
        assert!(snap.channels[0].decks.is_empty());
    }

    #[test]
    fn build_shader_params_filters_missing() {
        // param_order has "brightness" but values doesn't → filtered out
        let mut params = crate::params::ShaderParams::from_inputs(&[]);
        params.param_order.push("brightness".into());
        // values map is empty, so "brightness" has no value → should be filtered
        let snap = build_shader_params("test_shader", &params);
        assert!(snap.params.is_empty());
    }

    #[test]
    fn build_shader_params_missing_definition() {
        // Value exists but no definition → label/min/max are None
        let mut params = crate::params::ShaderParams::from_inputs(&[]);
        params.param_order.push("mystery".into());
        params
            .values
            .insert("mystery".into(), crate::params::ParamValue::Float(0.5));
        let snap = build_shader_params("test_shader", &params);
        assert_eq!(snap.params.len(), 1);
        let p = &snap.params[0];
        assert!(p.label.is_none());
        assert!(p.min.is_none());
        assert!(p.max.is_none());
    }

    /// A layer's own mask is made in Input Settings: the Library does not
    /// offer the effect that carries it, which alone would hide the layer.
    #[test]
    fn the_library_leaves_out_the_layer_mask_effect() {
        let Some(app) = headless_app() else {
            return;
        };
        let name = crate::engine::value::mask::LAYER_MASK_EFFECT;
        assert!(app.registry.filters().iter().any(|s| s.name() == name));
        let snap = build_registry_snapshot(&app);
        assert!(!snap.filters.iter().any(|(n, _)| n == name));
        assert!(snap.filters.iter().any(|(n, _)| n == "invert"));
    }

    #[test]
    fn build_registry_snapshot_sorted() {
        let Some(app) = headless_app() else {
            return;
        };
        let snap = build_registry_snapshot(&app);
        // Verify generators are sorted case-insensitively
        for pair in snap.generators.windows(2) {
            assert!(
                pair[0].0.to_lowercase() <= pair[1].0.to_lowercase(),
                "generators not sorted: {} > {}",
                pair[0].0,
                pair[1].0,
            );
        }
        for pair in snap.filters.windows(2) {
            assert!(
                pair[0].0.to_lowercase() <= pair[1].0.to_lowercase(),
                "filters not sorted: {} > {}",
                pair[0].0,
                pair[1].0,
            );
        }
    }

    #[test]
    fn build_clock_snapshot_inactive() {
        let Some(app) = headless_app() else {
            return;
        };
        let snap = build_clock_snapshot(&app);
        // Default clock is inactive → bpm is None
        assert!(snap.bpm.is_none() || !snap.active);
    }

    #[test]
    fn build_clock_snapshot_source_labels() {
        let Some(app) = headless_app() else {
            return;
        };
        let snap = build_clock_snapshot(&app);
        // Source label should be one of the known values
        let valid = ["Audio", "MIDI", "OSC", "Manual"];
        assert!(
            valid.contains(&snap.source_label.as_str()),
            "unexpected source label: {}",
            snap.source_label
        );
    }

    /// The diagnostics panel and the API both read this snapshot and nothing
    /// else, so every input the reader is listening to has to appear in it with
    /// its own position and run state. A performer chasing a bad cable is
    /// looking for the input that is *not* resolving.
    #[test]
    fn build_timecode_snapshot_lists_every_input_it_heard() {
        let Some(mut app) = headless_app() else {
            return;
        };
        let now = std::time::Instant::now();
        let at = |seconds| {
            crate::timecode::TimecodeFrame::at(seconds, crate::transport::TimecodeRate::Fps25)
        };
        app.input.timecode.ingest(
            crate::timecode::TimecodeSource::Ltc {
                source_id: 3,
                channel: 1,
            },
            at(90.0),
            now,
        );
        app.input.timecode.ingest(
            crate::timecode::TimecodeSource::Mtc {
                device_id: 7,
                device_name: "Tascam DA-6400".to_string(),
            },
            at(5.0),
            now,
        );
        app.input.timecode.update(now);

        let snap = build_timecode_snapshot(&app);

        assert_eq!(
            snap.inputs
                .iter()
                .map(|i| i.key.as_str())
                .collect::<Vec<_>>(),
            vec!["ltc", "mtc:7"]
        );
        assert_eq!(
            snap.inputs
                .iter()
                .map(|i| i.label.as_str())
                .collect::<Vec<_>>(),
            vec!["LTC (channel 2)", "MTC (Tascam DA-6400)"],
            "the labels are what a performer reads off the panel"
        );
        let ltc = &snap.inputs[0];
        assert!((ltc.position - 90.0).abs() < 0.05);
        assert_eq!(ltc.timecode, "00:01:30:00");
        assert_eq!(ltc.rate, crate::transport::TimecodeRate::Fps25);
        assert!(ltc.running);
        assert!(!ltc.freewheeling, "a frame just arrived");
        assert!((ltc.speed - 1.0).abs() < 1e-9);
        assert_eq!(
            snap.resolved.as_deref(),
            Some("ltc"),
            "LTC outranks MTC, and the snapshot has to say which one is driving"
        );

        // A master that stops is still listed, holding where it stopped.
        app.input
            .timecode
            .update(now + std::time::Duration::from_secs(2));
        let stopped = build_timecode_snapshot(&app);
        assert_eq!(stopped.inputs.len(), 2, "a silent input is still an input");
        assert!(stopped.inputs.iter().all(|i| !i.running));
        assert!(stopped.inputs.iter().all(|i| !i.freewheeling));
    }

    /// The patch is read back out of the same snapshot the positions come from,
    /// so the popover cannot show one interface while the reader listens to
    /// another.
    #[test]
    fn build_timecode_snapshot_reports_the_patch_it_is_reading() {
        let Some(mut app) = headless_app() else {
            return;
        };
        let patch = crate::timecode::LtcInput {
            source_id: 2,
            channel: 1,
            rate: Some(crate::transport::TimecodeRate::Fps2997),
        };
        app.input.timecode.set_ltc_input(Some(patch));
        app.input
            .timecode
            .set_preference(crate::timecode::TimecodePreference::ForceLtc);

        let snap = build_timecode_snapshot(&app);

        assert_eq!(snap.ltc_input, Some(patch));
        assert_eq!(
            snap.preference,
            crate::timecode::TimecodePreference::ForceLtc
        );
        assert!(snap.inputs.is_empty(), "nothing has arrived on it yet");
        assert_eq!(snap.resolved, None);
    }

    #[test]
    fn build_stream_receiver_dedup() {
        let Some(app) = headless_app() else {
            return;
        };
        let receivers = build_stream_receiver_snapshots(&app);
        // All URLs should be unique
        let urls: Vec<&str> = receivers.iter().map(|r| r.url.as_str()).collect();
        let mut deduped = urls.clone();
        deduped.sort_unstable();
        deduped.dedup();
        assert_eq!(
            urls.len(),
            deduped.len(),
            "duplicate stream receivers found"
        );
    }

    /// KJ, 9 Dec 2026, added his camera's `rtsp://` address from the RTMP
    /// tab (set to Listen): an input listening for a push, never connected;
    /// and the same address added after as the camera it is was given that
    /// receiver (Max5). Through the commands: the camera's address is its
    /// own stream whatever it is asked as, and an address in the show read
    /// one way is not added another way beside it — it is refused, in
    /// words, where it was silently the first one's before.
    #[test]
    fn a_stream_address_is_added_as_what_it_is_and_one_way_only() {
        use crate::engine::{CommandResult, EngineCommand as C};
        use crate::stream::{RtmpMode, SrtMode, StreamProtocol};
        let Some(mut app) = headless_app() else {
            return;
        };
        let channel = app.mixer.channels()[0].uuid().to_string();
        // (Nobody answers at either.)
        let camera = "rtsp://127.0.0.1:9/live_stream";
        let first = app.execute_command(C::AddRtmpDeck {
            channel_uuid: channel.clone(),
            url: camera.into(),
            mode: RtmpMode::Listen,
        });
        let CommandResult::OkWithId { uuid: first } = first else {
            panic!("{first:?}");
        };
        assert_eq!(
            app.external_io.stream_manager.in_use_as(camera),
            Some(&StreamProtocol::Hls)
        );
        let deck = |app: &super::super::VardaApp, uuid: &str| {
            app.mixer
                .channels()
                .iter()
                .flat_map(|ch| &ch.decks)
                .find(|slot| slot.deck.uuid() == uuid)
                .and_then(|slot| slot.deck.external_source_kind())
        };
        assert!(
            matches!(deck(&app, &first), Some(crate::deck::ExternalSourceKind::Hls(_))),
            "a layer of its address, not an RTMP one: {:?}",
            deck(&app, &first)
        );
        let listed = build_stream_receiver_snapshots(&app);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].mode, "rtsp");
        // The same address as the camera it is: another layer of the same.
        let again = app.execute_command(C::AddHlsDeck {
            channel_uuid: channel.clone(),
            url: camera.into(),
        });
        assert!(matches!(again, CommandResult::OkWithId { .. }), "{again:?}");
        assert_eq!(build_stream_receiver_snapshots(&app).len(), 1);

        // An SRT address calling; then asked to listen on it: refused.
        let address = "srt://127.0.0.1:9";
        let srt = |mode| C::AddSrtDeck {
            channel_uuid: channel.clone(),
            url: address.into(),
            mode,
        };
        let calling = app.execute_command(srt(SrtMode::Caller));
        let CommandResult::OkWithId { uuid: calling } = calling else {
            panic!("{calling:?}");
        };
        let refused = app.execute_command(srt(SrtMode::Listener));
        let CommandResult::Err { message, .. } = &refused else {
            panic!("added: {refused:?}");
        };
        assert!(
            message.contains("in the show already, called")
                && message.contains("cannot be listened on"),
            "{message}"
        );
        // Read by its address beside that: the same end calling — shared,
        // as it always was.
        let by_address = app.execute_command(C::AddHlsDeck {
            channel_uuid: channel.clone(),
            url: address.into(),
        });
        let CommandResult::OkWithId { uuid: by_address } = by_address else {
            panic!("{by_address:?}");
        };
        // The same way: another layer of it.
        let same = app.execute_command(srt(SrtMode::Caller));
        let CommandResult::OkWithId { uuid: same } = same else {
            panic!("{same:?}");
        };
        // Its layers taken off, it can be added the other way.
        for uuid in [calling, same, by_address] {
            assert!(matches!(
                app.execute_command(C::RemoveDeck { deck_uuid: uuid }),
                CommandResult::Ok
            ));
        }
        assert_eq!(app.external_io.stream_manager.in_use_as(address), None);
        let listening = app.execute_command(srt(SrtMode::Listener));
        assert!(matches!(listening, CommandResult::OkWithId { .. }), "{listening:?}");
        assert_eq!(
            app.external_io.stream_manager.in_use_as(address),
            Some(&StreamProtocol::Srt {
                mode: SrtMode::Listener
            })
        );
    }

    /// Max5, 9 Dec 2026: KJ's SRT layer deleted (his camera moved to RTSP),
    /// and `srt://10.98.32.1:9091` was listed on in /api/state, not
    /// connected, minutes later. A stream input taken off is not one of the
    /// show's streams; an address kept in the library stays listed, with
    /// nothing said of the receiver it once had.
    #[test]
    fn a_stream_input_taken_off_is_not_listed() {
        let Some(mut app) = headless_app() else {
            return;
        };
        // (Nobody answers there.)
        let address = "srt://127.0.0.1:9";
        let device = app.context.device.clone();
        let receiver = app
            .external_io
            .stream_manager
            .start_srt_receive(address, crate::stream::SrtMode::Caller, &device)
            .expect("a receiver");
        let listed = build_stream_receiver_snapshots(&app);
        assert_eq!(listed.len(), 1, "an input of the show: listed");
        assert_eq!((listed[0].url.as_str(), listed[0].mode.as_str()), (address, "caller"));

        app.external_io.stream_manager.stop_receive(receiver);
        assert!(
            build_stream_receiver_snapshots(&app).is_empty(),
            "taken off: no stream of the show's"
        );

        // Kept in the library: listed, as an address to add — not as a
        // stream that stopped.
        app.external_io
            .stream_library
            .push((address.to_string(), crate::stream::SrtMode::Caller));
        let listed = build_stream_receiver_snapshots(&app);
        assert_eq!(listed.len(), 1);
        assert!(!listed[0].connected);
        assert_eq!(listed[0].problem, None);
        assert_eq!(listed[0].quiet_s, None);
        assert_eq!(listed[0].bits, None);

        // Added again: the new receiver is the one listed, once.
        let again = app
            .external_io
            .stream_manager
            .start_srt_receive(address, crate::stream::SrtMode::Caller, &device)
            .expect("a receiver");
        assert_ne!(again, receiver);
        assert_eq!(build_stream_receiver_snapshots(&app).len(), 1);
        app.external_io.stream_manager.stop_receive(again);
    }
}
