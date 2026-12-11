//! `UIData` builder — derives the UI consumer's view-model from `EngineState`.
//!
//! Lives here (not `app/snapshot.rs`) because it is presentation mapping:
//! it names egui's `TextureId` and constructs `usecases::ui::UIData` itself.
//! See `/spec/app-presentation-boundary.md`. `app::VardaApp::build_engine_state()`
//! remains the one legitimate cross-layer read — it returns a plain,
//! framework-free `EngineState` that this function then maps from.

use super::{EffectInfo, ParamUIInfo, ShaderParamsUI};
use crate::app::VardaApp;
use crate::engine::types::{
    EffectSnapshot, ModulationSourceSnapshot, SequenceStepKindSnapshot, ShaderParamsSnapshot,
};

/// How often a channel is drawn and what for, as the GPU pop-up says it
/// in its row (see `ChannelSnapshot::drawn`).
pub(crate) fn drawn_said(drawn: &str, drawn_for: &[String]) -> String {
    match drawn {
        "every_frame" if drawn_for.is_empty() => "every frame".to_string(),
        "every_frame" => drawn_for.join(", "),
        "ready" => format!("ready: {}", drawn_for.join(", ")),
        "tile" => "tile".to_string(),
        "resting" => "tile, resting".to_string(),
        _ => "–".to_string(),
    }
}

/// Build a `UIData` snapshot from `VardaApp` state + UI layout state + egui texture IDs.
/// Constructs `EngineState` first, then derives `UIData` from it.
pub(crate) fn build_ui_data(
    app: &VardaApp,
    layout: &crate::usecases::ui::UILayoutState,
    deck_preview_textures: &std::collections::HashMap<String, egui::TextureId>,
    channel_preview_textures: &std::collections::HashMap<usize, egui::TextureId>,
    output_preview_textures: &std::collections::HashMap<usize, egui::TextureId>,
    main_output_texture: Option<egui::TextureId>,
) -> crate::usecases::ui::UIData {
    use crate::usecases::ui::{
        AudioDeviceUI, AudioPassthroughUI, AudioUIData, AutoTransitionUI, ChannelUIInfo,
        DeckUIInfo, DepthPreproUI, MidiDeviceUI, MidiMappingUI, ModAssignmentUI, ModSourceUI,
        ModSourceUIEntry, MonitorInfo, NotificationUI, OutputUI, PointCloudUI, ScreenCaptureUI,
        SequenceStepKindUI, SequenceStepUI, SequenceUIData, SrtLibraryEntry, SurfaceAssignmentUI,
        SurfaceUI, TapUI, UIData, VideoPlaybackUI,
    };

    // Build the domain-neutral engine state first
    let engine = app.build_engine_state();

    // ── Map EngineState → UIData ──────────────────────────────────────

    // Channels: map ChannelSnapshot → ChannelUIInfo
    let channels = engine
        .mixer
        .channels
        .iter()
        .map(|ch| {
            let decks = ch
                .decks
                .iter()
                .map(|d| {
                    let generator = params_snapshot_to_ui(&d.generator);
                    let effects = d.effects.iter().map(effect_snapshot_to_ui).collect();
                    let video_playback = d.video_playback.as_ref().map(|vp| VideoPlaybackUI {
                        playing: vp.playing,
                        position: vp.position,
                        duration: vp.duration,
                        speed: vp.speed,
                        effective_speed: vp.effective_speed,
                        position_offset: vp.position_offset,
                        loop_mode: vp.loop_mode,
                        in_point: vp.in_point,
                        out_point: vp.out_point,
                        frame_rate: vp.frame_rate,
                        transport_sync: vp.transport_sync,
                        hardware_decode: vp.hardware_decode,
                        auto: vp.auto,
                        sound_only: vp.sound_only,
                    });
                    let auto_transition = d.auto_transition.as_ref().map(|at| AutoTransitionUI {
                        enabled: at.enabled,
                        trigger_is_clip_end: at.trigger_is_clip_end,
                        play_duration_value: at.play_duration_value,
                        play_duration_is_beats: at.play_duration_is_beats,
                        transition_duration_value: at.transition_duration_value,
                        transition_duration_is_beats: at.transition_duration_is_beats,
                        transition_shader_name: at.transition_shader_name.clone(),
                        phase: at.phase,
                    });
                    let point_cloud = d.point_cloud_params.as_ref().map(|p| PointCloudUI {
                        orbit_yaw: p.orbit_yaw,
                        orbit_pitch: p.orbit_pitch,
                        zoom: p.zoom,
                        point_size: p.point_size,
                        depth_min: p.depth_min,
                        depth_max: p.depth_max,
                        seed: p.seed,
                        drift: p.drift,
                        disruption: p.disruption,
                        color_mode: p.color_mode,
                    });
                    let depth_prepro = d.depth_prepro_params.as_ref().map(|p| DepthPreproUI {
                        sensor_name: p.sensor_name.clone(),
                        near: p.near,
                        far: p.far,
                        smoothing: p.smoothing,
                        hole_fill: p.hole_fill,
                        mask_feather: p.mask_feather,
                        motion_gain: p.motion_gain,
                        mirror: p.mirror,
                    });
                    let screen_capture = d.screen_capture.as_ref().map(|s| ScreenCaptureUI {
                        target_label: s.target_label.clone(),
                        is_display: s.is_display,
                        target_uuid: s.target_uuid.clone(),
                        kept_by_name: s.kept_by_name,
                        rate: s.rate_norm,
                        rate_fps: s.rate_fps,
                        crop: s.crop,
                        show_cursor: s.show_cursor,
                        exclude_varda: s.exclude_varda,
                        bound: s.bound,
                        connected: s.connected,
                    });
                    let tap = d.tap.as_ref().map(|t| TapUI {
                        kind: t.kind.clone(),
                        channel_uuid: t.channel_uuid.clone(),
                        bus_uuid: t.bus_uuid.clone(),
                        label: t.label.clone(),
                        bound: t.bound,
                    });
                    DeckUIInfo {
                        deck_idx: d.idx,
                        uuid: d.uuid.clone(),
                        name: d.name.clone(),
                        is_html: d.is_html,
                        is_depth_sensor: d.is_depth_sensor,
                        point_cloud,
                        depth_prepro,
                        screen_capture,
                        tap,
                        playlist: d.playlist.clone(),
                        slides: d.slides.clone(),
                        timer: d.timer.clone(),
                        lower_third: d.lower_third.clone(),
                        text: d.text.clone(),
                        presentation: d.presentation.clone(),
                        presenter_of: d.presenter_of.clone(),
                        presenter_layout: d.presenter_layout,
                        offline: d.offline.clone(),
                        camera_colour: d.camera_colour,
                        camera_profile: d.camera_profile.clone(),
                        camera_lowest_latency: d.camera_lowest_latency,
                        camera_signal: d.camera_signal.clone(),
                        stream: d.stream.clone(),
                        camera_id: d.camera_id,
                        camera_mode: d.camera_mode,
                        is_html_interactive: d.is_html_interactive,
                        opacity: d.opacity,
                        effective_opacity: d.effective_opacity,
                        blend_mode: d.blend_mode,
                        solo: d.solo,
                        mute: d.mute,
                        transparent: d.transparent,
                        scaling_mode: d.scaling_mode,
                        source_size: d.source_size,
                        solid_color: d.solid_color,
                        generator,
                        effects,
                        video_playback,
                        auto_transition,
                        render_fps: d.render_fps,
                        render_scale: d.render_scale,
                        effective_render_fps: d.effective_render_fps,
                        render_cost_us: d.render_cost_us,
                        gpu_render_cost_us: d.gpu_render_cost_us,
                    }
                })
                .collect();
            let effects = ch.effects.iter().map(effect_snapshot_to_ui).collect();
            ChannelUIInfo {
                ch_idx: ch.idx,
                uuid: ch.uuid.clone(),
                name: shown_channel_name(&ch.name, ch.idx),
                unnamed: crate::mixer::is_default_channel_name(&ch.name),
                opacity: ch.opacity,
                blend_mode: ch.blend_mode,
                decks,
                effects,
                overlay: ch.overlay,
                color: ch.color.map(|[r, g, b]| egui::Color32::from_rgb(r, g, b)),
                on_air: ch.on_air.as_deref().map(|at| {
                    if at == "main" {
                        "Main".to_string()
                    } else {
                        engine
                            .buses
                            .iter()
                            .find(|bus| bus.uuid == at)
                            .map_or_else(|| at.to_string(), |bus| bus.name.clone())
                    }
                }),
            }
        })
        .collect();

    let master_effect_info = engine
        .mixer
        .master_effects
        .iter()
        .map(effect_snapshot_to_ui)
        .collect();

    // Modulation: map snapshots → UI types
    let modulation_sources = engine
        .modulation
        .sources
        .iter()
        .map(|entry| {
            let source = match &entry.source {
                ModulationSourceSnapshot::LFO {
                    waveform,
                    frequency,
                    phase,
                    amplitude,
                    bipolar,
                } => ModSourceUI::LFO {
                    waveform: *waveform,
                    frequency: *frequency,
                    phase: *phase,
                    amplitude: *amplitude,
                    bipolar: *bipolar,
                },
                ModulationSourceSnapshot::Audio {
                    source_id,
                    freq_low,
                    freq_high,
                    gain,
                    smoothing,
                    mode,
                    noise_gate,
                } => ModSourceUI::Audio {
                    source_id: *source_id,
                    freq_low: *freq_low,
                    freq_high: *freq_high,
                    gain: *gain,
                    smoothing: *smoothing,
                    mode: *mode,
                    noise_gate: *noise_gate,
                },
                ModulationSourceSnapshot::ADSR {
                    attack,
                    decay,
                    sustain,
                    release,
                    stage,
                } => ModSourceUI::ADSR {
                    attack: *attack,
                    decay: *decay,
                    sustain: *sustain,
                    release: *release,
                    stage: *stage,
                },
                ModulationSourceSnapshot::StepSequencer {
                    steps,
                    rate,
                    interpolation,
                    bipolar,
                } => ModSourceUI::StepSequencer {
                    steps: steps.clone(),
                    rate: *rate,
                    interpolation: *interpolation,
                    bipolar: *bipolar,
                },
                ModulationSourceSnapshot::Analyzer {
                    deck_id,
                    analyzer_type,
                    output_name,
                    smoothing,
                } => ModSourceUI::Analyzer {
                    deck_id: deck_id.clone(),
                    analyzer_type: analyzer_type.clone(),
                    output_name: output_name.clone(),
                    smoothing: *smoothing,
                },
                ModulationSourceSnapshot::Envelope { breakpoints } => ModSourceUI::Envelope {
                    breakpoints: breakpoints.clone(),
                },
            };
            ModSourceUIEntry {
                uuid: entry.uuid.clone(),
                source,
                timebase: entry.timebase,
            }
        })
        .collect();
    let modulation_current_values = engine.modulation.current_values.clone();
    let modulation_assignments = engine
        .modulation
        .assignments
        .iter()
        .map(|(k, v)| {
            (
                k.clone(),
                v.iter()
                    .map(|a| ModAssignmentUI {
                        source_id: a.source_id.clone(),
                        amount: a.amount,
                    })
                    .collect(),
            )
        })
        .collect();

    // Audio: map AudioSnapshot → AudioUIData
    let audio = AudioUIData {
        level: engine.audio.level,
        bass: engine.audio.bass,
        mid: engine.audio.mid,
        treble: engine.audio.treble,
        bpm: engine.audio.bpm,
        beat_phase: engine.audio.beat_phase,
        enabled: engine.audio.enabled,
        devices: engine
            .audio
            .devices
            .iter()
            .map(|d| AudioDeviceUI {
                id: d.id,
                name: d.name.clone(),
                active: d.active,
            })
            .collect(),
        fft: engine.audio.fft.clone(),
        sample_rate: engine.audio.sample_rate,
    };

    // Outputs: build unified OutputUI list from VardaApp's outputs
    let now = std::time::Instant::now();
    let outputs: Vec<OutputUI> = app
        .output
        .outputs
        .iter()
        .map(|o| {
            let (
                target,
                target_label,
                is_windowed,
                is_active,
                active_duration,
                surface_assignments,
                calibration_mode,
                (preview_width, preview_height),
            ) = match o {
                crate::renderer::context::UnifiedOutput::Window(w) => {
                    let sa = w
                        .surface_assignments
                        .iter()
                        .map(|a| {
                            let surface_name = app
                                .output
                                .surface_manager
                                .find_by_uuid(&a.surface_uuid).map_or_else(|| format!("Surface {}", a.surface_uuid), |(_, s)| s.name.clone());
                            SurfaceAssignmentUI {
                                surface_uuid: a.surface_uuid.clone(),
                                surface_name,
                                enabled: a.enabled,
                                overlap_zones: a.overlap_zones.clone(),
                            }
                        })
                        .collect();
                    (
                        w.configured_target(),
                        w.target_label(),
                        true,
                        true,
                        std::time::Duration::ZERO,
                        sa,
                        w.calibration_mode,
                        (w.preview_texture.width(), w.preview_texture.height()),
                    )
                }
                crate::renderer::context::UnifiedOutput::Headless(h) => {
                    let sa = h
                        .surface_assignments
                        .iter()
                        .map(|a| SurfaceAssignmentUI {
                            surface_uuid: a.surface_uuid.clone(),
                            surface_name: app
                                .output
                                .surface_manager
                                .find_by_uuid(&a.surface_uuid).map_or_else(|| format!("Surface {}", a.surface_uuid), |(_, s)| s.name.clone()),
                            enabled: a.enabled,
                            overlap_zones: a.overlap_zones.clone(),
                        })
                        .collect();
                    (
                        h.target.clone(),
                        format!("{}", h.target),
                        false,
                        h.active,
                        o.active_duration(),
                        sa,
                        h.calibration_mode,
                        (h.width, h.height),
                    )
                }
            };
            let edge_blend_mode = o.edge_blend_mode();
            let edge_blend = o.edge_blend();
            let audio_passthrough = match o {
                crate::renderer::context::UnifiedOutput::Headless(h) => {
                    h.audio_pcm.as_ref().map(|p| AudioPassthroughUI {
                        device: p.label.clone(),
                        frames_written: h
                            .subprocess
                            .as_deref()
                            .and_then(crate::internal::renderer::subprocess::FfmpegSubprocess::audio_frames_written)
                            .unwrap_or(0),
                        frames_dropped: p.dropped.load(std::sync::atomic::Ordering::Relaxed),
                        silence_spliced: h
                            .subprocess
                            .as_deref()
                            .and_then(crate::internal::renderer::subprocess::FfmpegSubprocess::audio_silence_spliced)
                            .unwrap_or(0),
                    })
                }
                crate::renderer::context::UnifiedOutput::Window(_) => None,
            };
            let delivery = match o {
                crate::renderer::context::UnifiedOutput::Headless(h) => {
                    h.subprocess.as_deref().map(|sub| {
                        crate::usecases::ui::DeliveryHealthUI {
                            frames_written: sub.frames_written(),
                            frames_dropped: sub.frames_dropped(),
                            frames_padded: sub.frames_padded(),
                        }
                    })
                }
                crate::renderer::context::UnifiedOutput::Window(_) => None,
            };
            OutputUI {
                uuid: o.uuid().to_string(),
                name: o.name().to_string(),
                target,
                target_label,
                is_windowed,
                is_active,
                active_duration,
                surface_assignments,
                calibration_mode,
                edge_blend_mode,
                edge_blend,
                rotation: o.rotation(),
                presentation_request: o.presentation_request(),
                resolved_presentation: o.resolved_presentation().clone(),
                audio_passthrough,
                delivery,
                preview_width,
                preview_height,
                source: o.source().cloned(),
                audio_bus: match o {
                    crate::renderer::context::UnifiedOutput::Headless(h) => h.audio_bus.clone(),
                    crate::renderer::context::UnifiedOutput::Window(_) => None,
                },
                led: o.led().cloned(),
                held_frames: match o {
                    crate::renderer::context::UnifiedOutput::Window(w) => {
                        w.on_screen.held_frames(now)
                    }
                    crate::renderer::context::UnifiedOutput::Headless(_) => 0,
                },
            }
        })
        .collect::<Vec<_>>();
    let held_output = outputs
        .iter()
        .filter(|output| output.held_frames > 0)
        // The first of equals.
        .rev()
        .max_by_key(|output| output.held_frames)
        .map(|output| (output.name.clone(), output.held_frames));

    let surfaces = engine
        .outputs
        .surfaces
        .iter()
        .map(|s| SurfaceUI {
            uuid: s.uuid.clone(),
            name: s.name.clone(),
            vertices: s.vertices.clone(),
            extra_contours: s.extra_contours.clone(),
            source: s.source.clone(),
            content_mapping: s.content_mapping,
            output_type: s.output_type,
            circle_hint: s.circle_hint,
            warp: s.warp.clone(),
            warp_bound: s.warp_bound,
            path: s.path.clone(),
            holes: s.holes.clone(),
            hole_contours: s.hole_contours.clone(),
        })
        .collect();

    let available_monitors = engine
        .outputs
        .monitors
        .iter()
        .map(|m| MonitorInfo {
            name: m.name.clone(),
            index: m.index,
            width: m.width,
            height: m.height,
            is_control: app.control_screen() == Some(m.name.as_str()),
            label: m.label.clone(),
            model: m.model.clone(),
            given_name: m.given_name.clone(),
            identity: m.identity.clone(),
            main: m.main,
        })
        .collect();

    // MIDI: map snapshots → UI types
    let midi_devices = engine
        .midi
        .devices
        .iter()
        .map(|d| MidiDeviceUI {
            id: d.id,
            name: d.name.clone(),
            enabled: d.enabled,
            has_output: d.has_output,
            profile: d.profile.clone(),
        })
        .collect();
    let midi_mappings = engine
        .midi
        .mappings
        .iter()
        .map(|m| MidiMappingUI {
            key: m.key,
            key_display: m.key_display.clone(),
            device_name: m.device_name.clone(),
            param_path: m.param_path.clone(),
        })
        .collect();

    // Sequences: map snapshots → UI types
    let sequences = engine
        .mixer
        .sequences
        .iter()
        .map(|seq| {
            let steps = seq
                .steps
                .iter()
                .map(|s| {
                    let kind = match &s.kind {
                        SequenceStepKindSnapshot::Fade {
                            from_ch,
                            to_ch,
                            duration_val,
                            duration_unit,
                            easing,
                            transition_shader,
                            target_amount,
                        } => SequenceStepKindUI::Fade {
                            from_ch: from_ch.clone(),
                            to_ch: to_ch.clone(),
                            duration_val: *duration_val,
                            duration_unit: *duration_unit,
                            easing: easing.clone(),
                            transition_shader: transition_shader.clone(),
                            target_amount: *target_amount,
                        },
                        SequenceStepKindSnapshot::Wait {
                            duration_val,
                            duration_unit,
                        } => SequenceStepKindUI::Wait {
                            duration_val: *duration_val,
                            duration_unit: *duration_unit,
                        },
                        SequenceStepKindSnapshot::GoTo { step_index } => SequenceStepKindUI::GoTo {
                            step_index: *step_index,
                        },
                    };
                    SequenceStepUI {
                        label: s.label.clone(),
                        kind,
                    }
                })
                .collect();
            SequenceUIData {
                uuid: seq.uuid.clone(),
                name: seq.name.clone(),
                enabled: seq.enabled,
                playing: seq.playing,
                current_step: seq.current_step,
                step_elapsed: seq.step_elapsed,
                steps,
            }
        })
        .collect();

    // Notifications — UI-only, not in EngineState
    let notifications = app
        .session
        .notifications
        .visible()
        .iter()
        .map(|n| NotificationUI {
            id: n.id,
            level: n.level,
            message: n.message.clone(),
            progress: n.progress(),
        })
        .collect();

    let effect_masks = engine
        .mixer
        .channels
        .iter()
        .flat_map(|ch| ch.decks.iter().flat_map(|d| &d.effects).chain(&ch.effects))
        .chain(&engine.mixer.master_effects)
        .filter_map(|e| Some((e.uuid.clone(), e.mask.clone()?)))
        .collect();
    let mask_frames = engine
        .mixer
        .channels
        .iter()
        .flat_map(|ch| ch.decks.iter().flat_map(|d| &d.effects))
        .filter_map(|e| {
            let [a, b, tx, c, d, ty] = e.mask_in_frame?;
            Some((e.uuid.clone(), crate::engine::value::mask::Affine { a, b, tx, c, d, ty }))
        })
        .collect();
    let layer_placed = engine
        .mixer
        .channels
        .iter()
        .flat_map(|ch| &ch.decks)
        .filter(|deck| !deck.placed.is_empty())
        .map(|deck| (deck.uuid.clone(), deck.placed.clone()))
        .collect();
    UIData {
        generators: engine.registry.generators,
        broadcast: engine.registry.broadcast,
        filters: engine.registry.filters,
        frames: engine.registry.frames,
        effect_masks,
        mask_frames,
        layer_placed,
        shader_count: engine.registry.shader_count,
        channels,
        master_effect_info,
        modulation_sources,
        modulation_current_values,
        modulation_assignments,
        macros: engine.macros.clone(),
        audio,
        deck_preview_textures: deck_preview_textures.clone(),
        channel_preview_textures: channel_preview_textures.clone(),
        output_preview_textures: output_preview_textures.clone(),
        main_output_texture,
        preview_monitor_texture: None,
        notifications,
        crossfader: engine.mixer.crossfader,
        auto_crossfade_active: engine.mixer.auto_crossfade_active,
        auto_crossfade_progress: engine.mixer.auto_crossfade_progress,
        tonemap_mode: engine.mixer.tonemap_mode,
        active_lut_filename: engine.mixer.active_lut.clone(),
        available_luts: list_available_luts(&app.session.workspace),
        midi_learn_active: engine.midi.learn_active,
        midi_learn_target: engine.midi.learn_target,
        keyboard_learn_active: app.input.keymap.learn_mode,
        keyboard_learn_target: app
            .input
            .keymap
            .learn_target
            .as_ref()
            .map(|t| format!("{t}")),
        keymap_bindings: app.input.keymap.bindings.clone(),
        // The control window's own (see the runner): the Mac's clicker.
        clicker: crate::clicker::ClickerStatus::default(),
        transition_names: engine.mixer.transition_names,
        active_transition_name: engine.mixer.active_transition_name,
        // UI layout/selection state — owned by the UI consumer, not the engine
        selected_deck: layout.selected_deck,
        selected_channel: layout.selected_channel,
        selected_master: layout.selected_master,
        selected_sequence: layout.selected_sequence,
        selected_sequence_step: layout.selected_sequence_step,
        selected_macro: layout.selected_macro.clone(),
        outputs,
        surfaces,
        stage_editor_open: layout.stage_editor_open,
        arrangement_mode_open: layout.arrangement_mode_open,
        arrangement: engine.arrangement.clone(),
        arrangement_pixels_per_second: layout.arrangement_pixels_per_second,
        arrangement_scroll: layout.arrangement_scroll,
        arrangement_scroll_y: layout.arrangement_scroll_y,
        arrangement_snap: layout.arrangement_snap,
        // A loop that came back with the scene is a focus area nobody has drawn
        // yet this session, so the strip shows it rather than opening blank over
        // a loop that is already wrapping playback.
        arrangement_focus: layout.arrangement_focus.or_else(|| {
            engine
                .transport
                .loop_region
                .map(|r| crate::usecases::ui::state::FocusRange::new(r.start, r.end))
        }),
        clipboard: app.clipboard_summary(),
        dome_preview_open: layout.dome_preview_open,
        dome_preview_texture: None, // populated by UIRunner after build
        dome_mode_active: layout.dome_mode_active,
        dome_preset: layout.dome_preset,
        dome_geometry: layout.dome_geometry,
        domemaster_resolution: app.domemaster_resolution(),
        camera_detect_texture: None, // populated by UIRunner
        camera_detect_mode: crate::usecases::ui::CameraDetectMode::Off, // populated by UIRunner
        camera_detect_contours: vec![], // populated by UIRunner
        library_panel_open: layout.library_panel_open,
        right_panel_open: layout.right_panel_open,
        screen: layout.screen.clone(),
        saved_layouts: std::sync::Arc::default(), // populated by UIRunner
        show_name: app.show_name(),
        show_folder: app.show_folder().to_path_buf(),
        recent_shows: std::sync::Arc::default(), // populated by UIRunner
        show_copies: app.show_copies(),
        window_choices: crate::usecases::ui::window_choices::WindowChoices::default(), // populated by UIRunner
        show_switch_refused: app.show_switch_refused().map(str::to_string),
        collapsed_channels: layout.collapsed_channels.clone(),
        stage_editor_grid_size: layout.stage_editor_grid_size,
        stage_editor_snap: layout.stage_editor_snap,
        available_monitors,
        audio_mix: engine.audio_mix.clone(),
        stream_settings: app.stream_settings().clone(),
        stream_status: engine.stream.status.clone(),
        record: engine.record.clone(),
        main: engine.mixer.main.clone(),
        buses: engine
            .buses
            .iter()
            .map(|bus| crate::usecases::ui::BusUI {
                screen: app.bus_screen(&bus.uuid),
                bus: bus.clone(),
            })
            .collect(),
        rundown: engine.rundown.clone(),
        midi_devices,
        midi_mappings,
        midi_waiting: engine.midi.waiting.clone(),
        cameras: engine.cameras.devices,
        camera_modes: engine.cameras.modes,
        camera_access_denied: engine.cameras.access_denied,
        cameras_with_own_sound: engine.cameras.with_own_sound.clone(),
        cameras_following_signal: engine.cameras.following_signal.clone(),
        camera_video_effects: engine.cameras.video_effects.clone(),
        depth_sensors: engine.depth_sensors.devices,
        capture_targets: engine.screen_capture.targets,
        screen_capture_permission: engine.screen_capture.permission,
        screen_capture_available: engine.screen_capture.available,
        ndi_sources: engine.ndi_sources.clone(),
        decklink_devices: engine.decklink_devices.clone(),
        ndi_available: engine.ndi_available,
        syphon_sources: engine.syphon_sources.clone(),
        syphon_available: engine.syphon_available,
        // (SRT's own: an RTMP, HLS or RTSP input, listed among the
        // receivers too, dragged in from here would be called as SRT.)
        srt_library_configs: engine
            .stream_receivers
            .iter()
            .filter(|r| matches!(r.mode.as_str(), "listener" | "caller"))
            .map(|r| {
                let mode = match r.mode.as_str() {
                    "listener" => crate::stream::SrtMode::Listener,
                    _ => crate::stream::SrtMode::Caller,
                };
                SrtLibraryEntry {
                    url: r.url.clone(),
                    mode,
                    connected: r.connected,
                }
            })
            .collect(),
        hls_library_configs: app
            .external_io
            .hls_library
            .iter()
            .map(|url| crate::usecases::ui::HlsLibraryEntry {
                url: url.clone(),
                connected: (0..app.external_io.stream_manager.receiver_count()).any(|i| {
                    app.external_io.stream_manager.receiver_url(i) == Some(url.as_str())
                        && app.external_io.stream_manager.is_connected(i)
                }),
            })
            .collect(),
        dash_library_configs: app
            .external_io
            .dash_library
            .iter()
            .map(|url| crate::usecases::ui::DashLibraryEntry {
                url: url.clone(),
                connected: (0..app.external_io.stream_manager.receiver_count()).any(|i| {
                    app.external_io.stream_manager.receiver_url(i) == Some(url.as_str())
                        && app.external_io.stream_manager.is_connected(i)
                }),
            })
            .collect(),
        rtmp_library_configs: app
            .external_io
            .rtmp_library
            .iter()
            .map(|(url, mode)| crate::usecases::ui::RtmpLibraryEntry {
                url: url.clone(),
                mode: *mode,
                connected: (0..app.external_io.stream_manager.receiver_count()).any(|i| {
                    app.external_io.stream_manager.receiver_url(i) == Some(url.as_str())
                        && app.external_io.stream_manager.is_connected(i)
                }),
            })
            .collect(),
        html_library_configs: app
            .external_io
            .html_library
            .iter()
            .map(|url| crate::usecases::ui::HtmlLibraryEntry {
                url: url.clone(),
                active: (0..app.external_io.html_manager.instance_count())
                    .any(|i| app.external_io.html_manager.instance_url(i) == Some(url.as_str())),
            })
            .collect(),

        sequences,
        channel_count: engine.mixer.channels.len(),
        channel_render_stats: {
            let resting = &engine.pacing.tiles_resting;
            let stats: Vec<crate::usecases::ui::ChannelRenderStats> = engine
                .mixer
                .channels
                .iter()
                .enumerate()
                .map(|(index, ch)| {
                    let fps = channel_fps(
                        ch.decks
                            .iter()
                            .filter(|s| !s.mute && s.opacity > 0.0)
                            .map(|s| (s.fps, s.still)),
                    );
                    crate::usecases::ui::ChannelRenderStats {
                        name: ch.name.clone(),
                        fps,
                        active_deck_count: ch.active_deck_count,
                        render_time_ms: ch.render_time_ms,
                        tile_rests: resting.contains(&index),
                        drawn: drawn_said(&ch.drawn, &ch.drawn_for),
                    }
                })
                .collect();
            stats
        },
        // Wall-clock frame rate (smoothed over 60 frames)
        fps: app.frame_stats.fps_smoothed,
        gpu_device_name: {
            let info = app.gpu_context().adapter.get_info();
            info.name
        },
        gpu_backend: format!("{:?}", app.gpu_context().adapter.get_info().backend),
        gpu_driver: app.gpu_context().adapter.get_info().driver,
        gpu_driver_info: app.gpu_context().adapter.get_info().driver_info,
        gpu_device_type: format!("{:?}", app.gpu_context().adapter.get_info().device_type),
        gpu_utilization: app
            .frame_stats
            .system_monitor
            .gpu_busy()
            .unwrap_or_else(|| app.mixer_ref().gpu_utilization()),
        gpu_utilization_measured: app.frame_stats.system_monitor.gpu_busy().is_some(),
        late_frames: crate::app::late_frames(&app.frame_stats.intervals, app.target_fps()),
        held_output,
        nida_gpu: app.frame_stats.system_monitor.nida_gpu(),
        nida_ram: app.frame_stats.system_monitor.nida_ram(),
        cpu_usage: app.frame_stats.system_monitor.cpu_usage(),
        ram_used: app.frame_stats.system_monitor.ram_used(),
        ram_total: app.frame_stats.system_monitor.ram_total(),
        clock_source: engine.clock.source_label,
        clock_bpm: engine.clock.bpm,
        clock_active: engine.clock.active,
        clock_device_name: engine.clock.device_name,
        clock_detected_midi: engine.clock.detected_midi_sources,
        clock_osc_active: engine.clock.osc_active,
        clock_osc_bpm: engine.clock.osc_bpm,
        clock_audio_bpm: engine.clock.audio_bpm,
        clock_preference: engine.clock.preference_label,
        clock_preference_force_device_id: engine.clock.preference_force_device_id,
        clock_manual_bpm: engine.clock.manual_bpm,
        clock_beat_followers: engine.clock.beat_followers,
        transport: engine.transport,
        timecode: engine.timecode,
        render_width: app.render_width(),
        render_height: app.render_height(),
        render_auto: app.render_auto(),
        render_hint: engine.render.hint.clone(),
        max_render_dimension: app.max_render_dimension(),
        target_fps: app.target_fps(),
        frames_in_flight: app.frames_in_flight(),
        control_screen_rate: app.control_screen_rate(),
        smooth_monitors: app.smooth_monitors(),
        night_shift_off: app.night_shift_off(),
        // Populated by UIRunner after build (history/pending loads live on runner, not app)
        can_undo: false,
        can_redo: false,
        pending_deck_loads: 0,
        deck_presets: app
            .session
            .preset_library
            .deck_presets
            .iter()
            .map(|p| p.name.clone())
            .collect(),
        channel_presets: app
            .session
            .preset_library
            .channel_presets
            .iter()
            .map(|p| p.name.clone())
            .collect(),
    }
}

// ── Snapshot → UI type helpers ──────────────────────────────────────

/// A channel's frame rate as its motion shows it: the slowest of its visible
/// layers that moves, from each layer's `(fps, still)`. A still image is drawn
/// again only when its settings change, so its rate (0.16 for an idle PNG)
/// says nothing about motion and is left out — averaged in, it turned four
/// layers at 61 into a yellow "48". 0 when nothing moves.
fn channel_fps(layers: impl IntoIterator<Item = (f32, bool)>) -> f32 {
    layers
        .into_iter()
        .filter(|&(fps, still)| !still && fps > 0.0)
        .map(|(fps, _)| fps)
        .reduce(f32::min)
        .unwrap_or(0.0)
}

fn params_snapshot_to_ui(snap: &ShaderParamsSnapshot) -> ShaderParamsUI {
    ShaderParamsUI {
        shader_name: snap.shader_name.clone(),
        params: snap
            .params
            .iter()
            .map(|p| ParamUIInfo {
                name: p.name.clone(),
                label: p.label.clone(),
                value: p.value,
                min: p.min,
                max: p.max,
                choices: p.choices.clone(),
            })
            .collect(),
    }
}

fn effect_snapshot_to_ui(snap: &EffectSnapshot) -> EffectInfo {
    (
        snap.uuid.clone(),
        match snap.offline {
            Some(_) => format!("⚠ {} — offline", snap.name),
            None => snap.name.clone(),
        },
        snap.enabled,
        params_snapshot_to_ui(&snap.params),
    )
}

/// Scan `.varda/luts/` for available LUT files (.cube, .3dl).
fn list_available_luts(workspace: &crate::persistence::Workspace) -> Vec<String> {
    let dir = workspace.luts_dir();
    // As last found: asked in every control-window frame, never of the disk
    // here (see `file_facts`).
    let Some(Some(names)) = crate::file_facts::folder(&dir) else {
        return vec![];
    };
    let mut files: Vec<String> = names
        .iter()
        .cloned()
        .filter_map(|name| {
            let is_lut = std::path::Path::new(&name).extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("cube") || ext.eq_ignore_ascii_case("3dl")
            });
            if is_lut {
                Some(name)
            } else {
                None
            }
        })
        .collect();
    files.sort();
    files
}

/// What a channel is called in the UI: its name, or — never named, still
/// "Ch 25" as it was made — "Input 8", by where it is in the Inputs row.
fn shown_channel_name(name: &str, idx: usize) -> String {
    if crate::mixer::is_default_channel_name(name) {
        format!("Input {}", idx + 1)
    } else {
        name.to_string()
    }
}

#[cfg(test)]
mod tests {
    /// What the GPU pop-up says an input is drawn for, in its row.
    #[test]
    fn an_input_drawn_is_said_in_a_few_words() {
        use super::drawn_said;
        let why = |reasons: &[&str]| reasons.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(drawn_said("every_frame", &why(&["on air"])), "on air");
        assert_eq!(
            drawn_said("every_frame", &why(&["Preview of LED", "cued"])),
            "Preview of LED, cued"
        );
        assert_eq!(drawn_said("every_frame", &[]), "every frame");
        assert_eq!(drawn_said("ready", &why(&["Preview of LED"])), "ready: Preview of LED");
        assert_eq!(drawn_said("tile", &[]), "tile");
        assert_eq!(drawn_said("resting", &[]), "tile, resting");
        assert_eq!(drawn_said("no", &[]), "–");
        // (A state from a build that did not say.)
        assert_eq!(drawn_said("", &[]), "–");
    }

    /// The control window's late frames and the API's are the one figure
    /// (`app::late_frames`), of the show's own frame times: a steady 41 a
    /// second for a show of 60 is about 95 short in five seconds, in both.
    #[test]
    fn the_windows_late_frames_and_the_apis_are_the_one_figure() {
        let Ok(gpu) = crate::renderer::context::GpuContext::new_headless() else {
            eprintln!("Skipping: no headless GPU available");
            return;
        };
        let Ok(mut app) = crate::app::VardaApp::new(gpu, &crate::testing::headless_config()) else {
            eprintln!("Skipping: VardaApp creation failed");
            return;
        };
        assert_eq!(app.target_fps(), 60, "a show as it comes");
        app.frame_stats.intervals = vec![1000.0 / 41.0; 300].into();
        let none = std::collections::HashMap::new();
        let data = super::build_ui_data(
            &app,
            &crate::usecases::ui::UILayoutState::default(),
            &std::collections::HashMap::new(),
            &none,
            &std::collections::HashMap::new(),
            None,
        );
        assert!((94..=97).contains(&data.late_frames), "the window: {}", data.late_frames);
        let api = app.build_engine_state().pacing.late_frames;
        assert_eq!(api, data.late_frames, "the API");
        app.frame_stats.intervals = vec![1000.0 / 60.0; 300].into();
        assert_eq!(app.build_engine_state().pacing.late_frames, 0, "at its rate");
    }

    use super::{channel_fps, shown_channel_name};

    /// A channel never named is called by where it is in the Inputs row,
    /// not by the count of channels ever made; one named keeps its name.
    #[test]
    fn a_channel_never_named_is_called_by_its_number() {
        assert_eq!(shown_channel_name("Ch 25", 7), "Input 8");
        assert_eq!(shown_channel_name("Ch 0", 0), "Input 1");
        assert_eq!(shown_channel_name("1_Forward_Momentum", 8), "1_Forward_Momentum");
        assert_eq!(shown_channel_name("Ch A", 0), "Ch A");
    }

    /// The UI's inputs, made from the app: one never named is called by its
    /// number there, one named by its name.
    #[test]
    fn the_panels_are_told_which_bus_a_layer_shows() {
        use crate::engine::{CommandResult, EngineCommand};
        let Some(gpu) = crate::renderer::context::GpuContext::new_headless().ok() else {
            return;
        };
        let Ok(mut app) = crate::app::VardaApp::new(gpu, &crate::testing::headless_config())
        else {
            return;
        };
        let channel = app.mixer_ref().channels()[0].uuid().to_string();
        let CommandResult::OkWithId { uuid: bus } = app.execute_command(EngineCommand::AddBus {
            name: "LED".into(),
            width: 640,
            height: 160,
        }) else {
            panic!("a bus");
        };
        let CommandResult::OkWithId { uuid: layer } = app.execute_command(EngineCommand::AddTapDeck {
            channel_uuid: channel,
            source: crate::scene::TapSourceConfig::Bus { uuid: bus.clone() },
        }) else {
            panic!("a layer of the bus");
        };
        let none = std::collections::HashMap::new();
        let data = super::build_ui_data(
            &app,
            &crate::usecases::ui::UILayoutState::default(),
            &std::collections::HashMap::new(),
            &none,
            &std::collections::HashMap::new(),
            None,
        );
        let tap = data
            .channels
            .iter()
            .flat_map(|ch| &ch.decks)
            .find(|deck| deck.uuid == layer)
            .and_then(|deck| deck.tap.clone())
            .expect("the layer, a tap");
        // (What marks the bus in the layer's Source menu.)
        assert_eq!(
            (tap.kind.as_str(), tap.bus_uuid.as_deref(), tap.channel_uuid.as_deref()),
            ("bus", Some(bus.as_str()), None)
        );
        assert_eq!(tap.label, "Bus LED");
    }

    #[test]
    fn the_uis_inputs_are_called_by_their_numbers_when_never_named() {
        use crate::engine::traits::*;
        let Some(gpu) = crate::renderer::context::GpuContext::new_headless().ok() else {
            return;
        };
        let Ok(mut app) = crate::app::VardaApp::new(gpu, &crate::testing::headless_config())
        else {
            return;
        };
        app.add_channel().unwrap();
        let made: Vec<(usize, String)> = app
            .mixer_ref()
            .channels()
            .iter()
            .enumerate()
            .map(|(i, ch)| (i, ch.name.clone()))
            .collect();
        assert!(made.iter().any(|(_, n)| crate::mixer::is_default_channel_name(n)), "{made:?}");
        let none = std::collections::HashMap::new();
        let data = super::build_ui_data(
            &app,
            &crate::usecases::ui::UILayoutState::default(),
            &std::collections::HashMap::new(),
            &none,
            &std::collections::HashMap::new(),
            None,
        );
        for ((i, name), ch) in made.iter().zip(&data.channels) {
            let want = if crate::mixer::is_default_channel_name(name) {
                format!("Input {}", i + 1)
            } else {
                name.clone()
            };
            assert_eq!(ch.name, want, "{name} at {i}");
            assert_eq!(ch.unnamed, crate::mixer::is_default_channel_name(name), "{name}");
        }
    }

    /// Number and name, as a tile shows them; one never named, its number.
    #[test]
    fn an_input_is_numbered_as_its_tile() {
        let mut ch = crate::usecases::ui::UIData::test_fixture().channels.remove(0);
        ch.ch_idx = 8;
        ch.name = "1_Forward_Momentum_pertrauka".into();
        assert_eq!(ch.number(), 9);
        assert_eq!(ch.numbered(), "9  1_Forward_Momentum_pertrauka");
        ch.ch_idx = 7;
        ch.name = shown_channel_name("Ch 25", 7);
        ch.unnamed = true;
        assert_eq!(ch.numbered(), "8  Input");
        // One named "Input 8" by hand keeps it.
        ch.unnamed = false;
        assert_eq!(ch.numbered(), "8  Input 8");
    }

    #[test]
    fn a_channel_runs_at_its_slowest_moving_layer_and_a_still_does_not_count() {
        // The PiP scene: a still background and four moving taps.
        let pip = [(0.16, true), (61.0, false), (61.1, false), (61.0, false), (61.2, false)];
        assert!((channel_fps(pip) - 61.0).abs() < 1e-4, "not dragged to 48 by the still");
        assert!((channel_fps([(61.0, false), (30.0, false)]) - 30.0).abs() < 1e-4, "the slowest");
        assert!(channel_fps([(0.16, true)]).abs() < f32::EPSILON, "nothing moving");
        assert!(channel_fps([]).abs() < f32::EPSILON, "no layers");
    }
}
