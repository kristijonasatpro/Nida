//! Status-bar popovers and the global MIDI-learn popup.
//!
//! Transient overlays rendered above the main layout: FPS, GPU, clock,
//! transport, resolution and target FPS readouts, plus the right-click
//! MIDI-learn toggle.

use super::super::{UIActions, UIData};
use crate::engine::EngineCommand;

/// Global right-click popup for toggling MIDI learn mode.
pub(super) fn handle_midi_learn_popup(ctx: &egui::Context, data: &UIData, actions: &mut UIActions) {
    let popup_id = egui::Id::new("global_midi_learn_popup");
    let popup_fresh_id = egui::Id::new("global_midi_learn_popup_fresh");

    let popup_pos: Option<egui::Pos2> = ctx.memory(|mem| mem.data.get_temp(popup_id));
    let popup_fresh: bool = ctx.memory(|mem| mem.data.get_temp(popup_fresh_id).unwrap_or(false));

    if ctx.input(|i| i.pointer.secondary_clicked()) {
        if let Some(pos) = ctx.input(|i| i.pointer.interact_pos()) {
            if popup_pos.is_some() {
                ctx.memory_mut(|mem| {
                    mem.data.remove::<egui::Pos2>(popup_id);
                    mem.data.remove::<bool>(popup_fresh_id);
                });
            } else if !egui::Popup::is_any_open(ctx)
                && ctx
                    .layer_id_at(pos)
                    .is_none_or(|layer| layer.order == egui::Order::Background)
            {
                // A widget with its own context menu keeps the click, and so does
                // anything already floating above the layout. This popup is drawn
                // last, so opening it on the same right-click would cover that
                // menu and eat every press aimed at its items.
                ctx.memory_mut(|mem| {
                    mem.data.insert_temp(popup_id, pos);
                    mem.data.insert_temp(popup_fresh_id, true);
                });
            }
        }
    }

    let popup_pos: Option<egui::Pos2> = ctx.memory(|mem| mem.data.get_temp(popup_id));
    if let Some(pos) = popup_pos {
        let label = if data.midi_learn_active {
            "🎹 Exit MIDI Learn"
        } else {
            "🎹 Enter MIDI Learn"
        };

        let area_resp = egui::Area::new(popup_id)
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_min_width(200.0);
                    if ui.button(label).clicked() {
                        actions.session.midi_learn_toggle = true;
                        ctx.memory_mut(|mem| {
                            mem.data.remove::<egui::Pos2>(popup_id);
                            mem.data.remove::<bool>(popup_fresh_id);
                        });
                    }
                    let kb_label = if data.keyboard_learn_active {
                        "⌨ Exit Keyboard Learn"
                    } else {
                        "⌨ Enter Keyboard Learn"
                    };
                    if ui.button(kb_label).clicked() {
                        actions.session.keyboard_learn_toggle = true;
                        ctx.memory_mut(|mem| {
                            mem.data.remove::<egui::Pos2>(popup_id);
                            mem.data.remove::<bool>(popup_fresh_id);
                        });
                    }
                });
            });

        if popup_fresh {
            ctx.memory_mut(|mem| {
                mem.data.insert_temp(popup_fresh_id, false);
            });
        } else if ctx.input(|i| i.pointer.primary_clicked()) {
            let popup_rect = area_resp.response.rect;
            let click_pos = ctx.input(|i| i.pointer.interact_pos());
            if let Some(click) = click_pos {
                if !popup_rect.contains(click) {
                    ctx.memory_mut(|mem| {
                        mem.data.remove::<egui::Pos2>(popup_id);
                        mem.data.remove::<bool>(popup_fresh_id);
                    });
                }
            }
        }
    }
}

/// A status-bar popover that survives the dropdowns inside it.
///
/// egui remembers one open popup per window, so a `ComboBox` opening its list
/// evicts the popover the list was opened from: the transport panel vanished the
/// moment a performer reached for the LTC input, and patching it needs two
/// choices in a row (a device, then a channel). So this owns its open state
/// rather than renting egui's, and decides dismissal itself: a click that lands
/// in a floating layer belongs to this popover or to a list it opened, and only
/// a click that reaches the main UI behind it puts it away. That rule also keeps
/// the status bar's popovers mutually exclusive, since their triggers sit in
/// that main UI.
pub(super) fn status_popover(button: &egui::Response, content: impl FnOnce(&mut egui::Ui)) {
    let ctx = button.ctx.clone();
    let id = button.id.with("status_popover");
    let mut open: bool = ctx.data(|d| d.get_temp(id).unwrap_or(false));
    let toggled = button.clicked();
    if toggled {
        open = !open;
    }

    if open {
        egui::Popup::from_response(button)
            .open_bool(&mut open)
            .close_behavior(egui::PopupCloseBehavior::IgnoreClicks)
            .show(content);
    }

    // Escape is already handled: egui closes on it and writes that back through
    // the bool above. The press that opened it is not the press that closes it.
    if open && !toggled {
        let clicked_away = ctx.input(|i| i.pointer.any_click())
            && ctx.input(|i| i.pointer.interact_pos()).is_some_and(|pos| {
                ctx.layer_id_at(pos)
                    .is_some_and(|layer| layer.order == egui::Order::Background)
            });
        if clicked_away {
            open = false;
        }
    }

    ctx.data_mut(|d| d.insert_temp(id, open));
}

/// Render the FPS details popover (shown when clicking FPS in the top bar).
pub(super) fn render_fps_popover(ui: &mut egui::Ui, data: &UIData) {
    ui.set_min_width(220.0);
    ui.label(egui::RichText::new("⏱ Render Pipeline").strong());
    ui.separator();

    // Against the target, as the top bar's figure is.
    let fps_color = |fps: f32| super::monitoring::fps_color(fps, data.target_fps);

    ui.horizontal(|ui| {
        ui.label("Avg pipeline FPS:");
        ui.label(
            egui::RichText::new(format!("{:.0}", data.fps))
                .color(fps_color(data.fps))
                .monospace()
                .strong(),
        );
    });
    // The outputs whose screens are not showing every frame, first: the
    // figure above is the show's own, and says nothing of them.
    let stuttering = || {
        data.outputs
            .iter()
            .filter(|o| super::monitoring::held_said(o.held_frames))
    };
    for output in stuttering().take(HELD_LISTED) {
        ui.label(
            egui::RichText::new(format!(
                "'{}': {}",
                output.name,
                super::monitoring::held_text(output.held_frames)
            ))
            .color(super::monitoring::late_color(output.held_frames)),
        )
        .on_hover_text(super::monitoring::HELD_FRAMES);
    }
    let more = stuttering().count().saturating_sub(HELD_LISTED);
    if more > 0 {
        ui.label(egui::RichText::new(format!("… and {more} more outputs")).weak());
    }
    ui.add_space(4.0);

    if data.channel_render_stats.is_empty() {
        ui.label(egui::RichText::new("No channels").weak());
    } else {
        egui::Grid::new("fps_channel_grid")
            .striped(true)
            .show(ui, |ui| {
                ui.label(egui::RichText::new("Channel").strong().small());
                ui.label(egui::RichText::new("FPS").strong().small())
                    .on_hover_text("The slowest moving layer. Still images are left out: they are drawn again only when they change.");
                ui.label(egui::RichText::new("Decks").strong().small());
                ui.label(egui::RichText::new("CPU").strong().small())
                    .on_hover_text("Time the CPU spent preparing the channel's drawing each frame — not the GPU's own time, nor the delay to the screen.");
                ui.label(egui::RichText::new("Drawn for").strong().small())
                    .on_hover_text("What the input is drawn every frame for: on air, Program or Preview of a bus, cued (selected or shown big here), an output, shown in another input. \"ready\": staged on a bus's Preview and seen nowhere else — drawn a few times a second, and every frame from the cut on. \"tile\": a few times a second, for its picture here. \"–\": not drawn.");
                ui.end_row();

                for stat in &data.channel_render_stats {
                    if stat.tile_rests {
                        ui.label(format!("{} ⏸", stat.name)).on_hover_text(TILE_RESTS);
                    } else {
                        ui.label(&stat.name);
                    }
                    if stat.fps > 0.0 {
                        ui.label(
                            egui::RichText::new(format!("{:.0}", stat.fps))
                                .color(fps_color(stat.fps))
                                .monospace(),
                        );
                    } else {
                        ui.label(egui::RichText::new("--").weak());
                    }
                    ui.label(format!("{}", stat.active_deck_count));
                    ui.label(
                        egui::RichText::new(format!("{:.1}ms", stat.render_time_ms)).monospace(),
                    );
                    ui.label(egui::RichText::new(&stat.drawn).small());
                    ui.end_row();
                }
            });

        let total_active: u32 = data
            .channel_render_stats
            .iter()
            .map(|s| s.active_deck_count)
            .sum();
        let total_ms: f32 = data
            .channel_render_stats
            .iter()
            .map(|s| s.render_time_ms)
            .sum();
        ui.add_space(4.0);
        ui.separator();
        ui.label(format!(
            "{total_active} active decks · {total_ms:.1} ms CPU a frame"
        ));
    }
}

/// Outputs named in the frame-rate details for the frames their screens
/// held, at most: the rest are counted (the details have no scroll).
const HELD_LISTED: usize = 4;

/// Beside an input in the frame-rate details whose tile is left undrawn,
/// and on that tile.
pub(super) const TILE_RESTS: &str = "Off air and heavy to draw: drawing it for its tile made frames start late, \
     so its tile is drawn again only every few seconds — the picture on air comes before a thumbnail. \
     On Preview or on air it is drawn every frame.";

/// Render the GPU details popover (shown when clicking GPU device in the top bar).
pub(super) fn render_gpu_popover(ui: &mut egui::Ui, data: &UIData) {
    ui.set_min_width(220.0);
    ui.label(egui::RichText::new("🖥 GPU Details").strong());
    ui.separator();

    egui::Grid::new("gpu_details_grid").show(ui, |ui| {
        ui.label(egui::RichText::new("Device").strong().small());
        ui.label(&data.gpu_device_name);
        ui.end_row();

        ui.label(egui::RichText::new("Type").strong().small());
        ui.label(&data.gpu_device_type);
        ui.end_row();

        ui.label(egui::RichText::new("Backend").strong().small());
        ui.label(&data.gpu_backend);
        ui.end_row();

        if !data.gpu_driver.is_empty() {
            ui.label(egui::RichText::new("Driver").strong().small());
            ui.label(&data.gpu_driver);
            ui.end_row();
        }

        if !data.gpu_driver_info.is_empty() {
            ui.label(egui::RichText::new("Driver info").strong().small());
            ui.label(&data.gpu_driver_info);
            ui.end_row();
        }

        let util = data.gpu_utilization;
        // Coloured as the figure in the top bar is: by whether the show
        // keeps up, not by how busy the GPU is.
        let util_color = super::monitoring::gpu_color(
            util,
            data.gpu_utilization_measured,
            data.fps,
            super::monitoring::late_or_held(data),
            data.target_fps,
        );
        // Whose each figure is: Nida's own share is the one Activity
        // Monitor shows for it — and the top bar; the whole GPU's is every
        // app's and the screens', and reads high on a Mac with time to
        // spare. (One bare "Utilization" of 91% beside Activity Monitor's
        // few per cent for Nida looked like a fault.)
        if let Some(nida) = data.nida_gpu {
            ui.label(egui::RichText::new("Nida").strong().small());
            ui.label(
                egui::RichText::new(format!("{nida:.0}%"))
                    .color(util_color)
                    .monospace(),
            )
            .on_hover_text("Nida's own share of the GPU, as Activity Monitor shows it");
            ui.end_row();
        }
        let whole = if data.gpu_utilization_measured {
            "Whole GPU"
        } else {
            "Layers' cost"
        };
        ui.label(egui::RichText::new(whole).strong().small());
        ui.label(
            egui::RichText::new(format!("{util:.0}%"))
                .color(util_color)
                .monospace(),
        )
        .on_hover_text(if data.gpu_utilization_measured {
            super::monitoring::GPU_NOT_A_LIMIT
        } else {
            super::monitoring::GPU_ESTIMATED
        });
        ui.end_row();
    });
    if data.gpu_utilization_measured {
        ui.label(
            egui::RichText::new(WHOLE_GPU)
                .small()
                .weak(),
        );
    }
}

/// Under the GPU details: what the whole GPU's figure is, and is not.
const WHOLE_GPU: &str = "Whole GPU: every app and the screens, as macOS reports it. \n\
     macOS runs the GPU slower while there is time to spare, \n\
     so it reads high well before the Mac is near its limit.";

/// Colour for the top bar position readout.
///
/// Chasing timecode is deliberately loud: it is the state where the position is
/// out of the operator's hands, and finding that out by scrubbing and having
/// nothing move is a bad way to learn it.
pub(super) fn transport_color(data: &UIData) -> egui::Color32 {
    if data.transport.source == crate::transport::TransportSource::Timecode {
        egui::Color32::from_rgb(120, 180, 255)
    } else if data.transport.running {
        egui::Color32::from_rgb(100, 220, 100)
    } else if data.transport.has_run {
        egui::Color32::from_rgb(220, 200, 60)
    } else {
        egui::Color32::GRAY
    }
}

/// Whether the tempo readout is currently driving anything.
///
/// Tempo and position are both always shown, in both modes; the weaker of the
/// two is the one nothing is reading. That is a statement about engine state,
/// not about which UI mode is open, so it stays honest when a show is running
/// on both clocks at once. See /spec/transport.md § Tempo and position are both
/// shown.
pub(super) fn clock_is_live(data: &UIData) -> bool {
    data.clock_active && data.clock_beat_followers > 0
}

/// Hover text naming what follows each clock.
///
/// This is the actual answer to "why is something moving when I have not
/// pressed play": there are three motion sources (free-running, beat-locked,
/// transport-locked) and only two have readouts, so the readouts have to say
/// what depends on them.
pub(super) fn followers_hint(count: usize, what: &str) -> String {
    match count {
        0 => format!("nothing is locked to {what}"),
        1 => format!("1 modulator locked to {what}"),
        n => format!("{n} modulators locked to {what}"),
    }
}

/// Idle, armed, and writing are three states, and a performer mid-show reads
/// them by colour rather than by hovering for the tooltip.
fn record_colour(ui: &egui::Ui, data: &UIData) -> egui::Color32 {
    if !data.transport.recording_params.is_empty() {
        egui::Color32::from_rgb(255, 80, 80)
    } else if data.transport.record_armed {
        egui::Color32::from_rgb(190, 60, 60)
    } else {
        ui.visuals().weak_text_color()
    }
}

/// The automation record arm. Drawn in both modes, beside the position.
///
/// Out in the open rather than inside the transport popover: the gesture it
/// catches is the one about to be played, and a control you have to go and find
/// first is one you reach for after the moment has gone. See
/// /spec/automation-recording.md § Arming.
pub(super) fn record_button(ui: &mut egui::Ui, data: &UIData, actions: &mut UIActions) {
    let t = &data.transport;
    let writing = t.recording_params.len();
    let color = record_colour(ui, data);

    let hover = if writing > 0 {
        format!(
            "Recording {}. Press to end the pass.",
            match writing {
                1 => "1 parameter".to_string(),
                n => format!("{n} parameters"),
            }
        )
    } else if t.record_armed {
        "Armed. Move any control to write it into the arrangement.".to_string()
    } else {
        "Record automation. Arms and rolls the show; whatever you touch is kept as a curve."
            .to_string()
    };

    if ui
        .add(egui::Button::new(egui::RichText::new("⏺").color(color)).frame(t.record_armed))
        .on_hover_text(hover)
        .clicked()
    {
        actions.commands.push(EngineCommand::SetRecordArmed {
            armed: !t.record_armed,
        });
    }
}

/// Render the transport popover (shown when clicking the position in the top bar).
pub(super) fn render_transport_popover(ui: &mut egui::Ui, data: &UIData, actions: &mut UIActions) {
    use crate::transport::{TimecodeRate, TransportSource};

    let t = &data.transport;
    ui.set_min_width(240.0);

    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("⏱ Transport").strong());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(egui::RichText::new(&t.status_label).small().weak());
        });
    });
    ui.separator();

    ui.label(
        egui::RichText::new(&t.timecode)
            .monospace()
            .size(20.0)
            .color(transport_color(data)),
    );

    // Position is read-only while chasing, so offering the controls would be
    // offering a lie.
    let scrubbable = t.source == TransportSource::Internal;

    ui.horizontal(|ui| {
        ui.add_enabled_ui(scrubbable, |ui| {
            let play_label = if t.running { "⏸ Pause" } else { "▶ Play" };
            if ui.button(play_label).clicked() {
                actions.commands.push(if t.running {
                    EngineCommand::TransportStop
                } else {
                    EngineCommand::TransportPlay
                });
            }
            if ui
                .button("⏮ Zero")
                .on_hover_text("Return to 00:00:00:00")
                .clicked()
            {
                actions
                    .commands
                    .push(EngineCommand::TransportLocate { position: 0.0 });
            }
        });
    });

    ui.separator();

    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Source").small());
        for (source, label) in [
            (TransportSource::Internal, "Internal"),
            (TransportSource::Timecode, "Timecode"),
        ] {
            if ui.radio(t.source == source, label).clicked() && t.source != source {
                actions
                    .commands
                    .push(EngineCommand::SetTransportSource { source });
            }
        }
    });

    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Rate").small());
        egui::ComboBox::from_id_salt("transport_rate")
            .selected_text(t.timecode_rate.label())
            .show_ui(ui, |ui| {
                for rate in TimecodeRate::ALL {
                    if ui
                        .selectable_label(t.timecode_rate == rate, rate.label())
                        .clicked()
                        && t.timecode_rate != rate
                    {
                        actions
                            .commands
                            .push(EngineCommand::SetTimecodeRate { rate });
                    }
                }
            });
    });

    if t.source == TransportSource::Timecode {
        ui.separator();
        render_timecode_inputs(ui, data, actions);
    }
}

/// The signals a performer may tell the transport to follow.
///
/// Only devices actually sending timecode are offered: a list of every MIDI
/// port in the building is a search, not a choice. LTC is always offered,
/// because its input is patched in settings rather than discovered here.
fn follow_choices(
    tc: &crate::engine::types::TimecodeSnapshot,
) -> Vec<(crate::timecode::TimecodePreference, String)> {
    use crate::timecode::TimecodePreference;

    let mut choices = vec![
        (TimecodePreference::Auto, "Auto".to_string()),
        (TimecodePreference::ForceLtc, "LTC".to_string()),
    ];
    for input in &tc.inputs {
        if let Some(device_id) = input.key.strip_prefix("mtc:").and_then(|d| d.parse().ok()) {
            choices.push((
                TimecodePreference::ForceMtc { device_id },
                input.label.clone(),
            ));
        }
    }
    choices.push((TimecodePreference::Off, "Off".to_string()));
    choices
}

/// Which audio input, and which channel of it, carries LTC.
///
/// A channel and not just a device, because the standard field rig sends music
/// to the PA on one channel and timecode to us on the other. Nothing is opened
/// until an input is chosen: sniffing every device for timecode would take
/// hardware nobody offered. See /spec/timecode.md § LTC.
fn render_ltc_patch(ui: &mut egui::Ui, data: &UIData, actions: &mut UIActions) {
    use crate::timecode::LtcInput;

    let current = data.timecode.ltc_input;
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("LTC in").small());

        let selected = current
            .and_then(|input| {
                data.audio
                    .devices
                    .iter()
                    .find(|device| device.id == input.source_id)
            })
            .map_or("None", |device| device.name.as_str());

        egui::ComboBox::from_id_salt("ltc_device")
            .selected_text(selected)
            .show_ui(ui, |ui| {
                if ui.selectable_label(current.is_none(), "None").clicked() && current.is_some() {
                    actions
                        .commands
                        .push(EngineCommand::SetLtcInput { input: None });
                }
                for device in &data.audio.devices {
                    let chosen = current.is_some_and(|i| i.source_id == device.id);
                    if ui.selectable_label(chosen, &device.name).clicked() && !chosen {
                        actions.commands.push(EngineCommand::SetLtcInput {
                            input: Some(LtcInput {
                                source_id: device.id,
                                channel: current.map_or(0, |i| i.channel),
                                rate: current.and_then(|i| i.rate),
                            }),
                        });
                    }
                }
            });

        if let Some(input) = current {
            egui::ComboBox::from_id_salt("ltc_channel")
                .selected_text(format!("Ch {}", input.channel + 1))
                .show_ui(ui, |ui| {
                    // Two is what a stereo pair offers and what the rig uses;
                    // the channel count of a device is not in this snapshot.
                    for channel in 0..2_u16 {
                        if ui
                            .selectable_label(
                                input.channel == channel,
                                format!("Ch {}", channel + 1),
                            )
                            .clicked()
                            && input.channel != channel
                        {
                            actions.commands.push(EngineCommand::SetLtcInput {
                                input: Some(LtcInput { channel, ..input }),
                            });
                        }
                    }
                });
        }
    });
}

/// The incoming timecode, as the signal rather than as the transport's summary
/// of it.
///
/// Separate from the position above because they answer different questions:
/// "where is the show" is one line, and "is the cable working" is this. A
/// performer with a dead output needs to tell a master that stopped from a
/// master nobody is listening to. See /spec/timecode.md § Control Surfaces.
pub(super) fn render_timecode_inputs(ui: &mut egui::Ui, data: &UIData, actions: &mut UIActions) {
    let tc = &data.timecode;

    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Follow").small());
        let choices = follow_choices(tc);

        egui::ComboBox::from_id_salt("timecode_preference")
            .selected_text(
                choices
                    .iter()
                    .find(|(p, _)| *p == tc.preference)
                    .map_or("Auto", |(_, label)| label.as_str()),
            )
            .show_ui(ui, |ui| {
                for (preference, label) in &choices {
                    if ui
                        .selectable_label(tc.preference == *preference, label)
                        .clicked()
                        && tc.preference != *preference
                    {
                        actions.commands.push(EngineCommand::SetTimecodePreference {
                            preference: *preference,
                        });
                    }
                }
            });
    });

    render_ltc_patch(ui, data, actions);

    if tc.inputs.is_empty() {
        ui.label(
            egui::RichText::new(match tc.ltc_input {
                Some(_) => "No timecode arriving.",
                None => {
                    "No timecode arriving. MTC is listened for on every MIDI port; \
                         for LTC, choose the audio input it is patched to."
                }
            })
            .small()
            .weak(),
        );
        return;
    }

    for input in &tc.inputs {
        let resolved = tc.resolved.as_deref() == Some(input.key.as_str());
        ui.horizontal(|ui| {
            let (mark, colour) = if !input.running {
                ("○", ui.visuals().weak_text_color())
            } else if input.freewheeling {
                ("◐", egui::Color32::from_rgb(220, 170, 60))
            } else {
                ("●", egui::Color32::from_rgb(90, 200, 120))
            };
            ui.label(egui::RichText::new(mark).color(colour));
            let name = egui::RichText::new(&input.label).small();
            ui.label(if resolved { name.strong() } else { name.weak() });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(egui::RichText::new(&input.timecode).monospace().small())
                    .on_hover_text(format!(
                        "{} at {}{}",
                        input.label,
                        input.rate.label(),
                        if (input.speed - 1.0).abs() > 0.05 && input.running {
                            format!(", running at {:.2}×", input.speed)
                        } else {
                            String::new()
                        }
                    ));
            });
        });
    }
}

/// Render the clock source popover (shown when clicking BPM in the top bar).
pub(super) fn render_clock_popover(ui: &mut egui::Ui, data: &UIData, actions: &mut UIActions) {
    ui.set_min_width(220.0);
    ui.label(egui::RichText::new("🕐 Clock Source").strong());
    ui.separator();

    let is_auto = data.clock_preference == "Auto";

    // Auto option
    if ui.radio(is_auto, "Auto (recommended)").clicked() && !is_auto {
        actions.commands.push(EngineCommand::SetClockPreference {
            preference: crate::clock::ClockPreference::Auto,
        });
    }

    // Detected MIDI devices
    for src in &data.clock_detected_midi {
        let is_selected = data.clock_preference_force_device_id == Some(src.device_id);
        let bpm_str = src.bpm.map_or("--".to_string(), |b| format!("{b:.0}"));
        let label = format!("{}  {} BPM", src.device_name, bpm_str);
        if ui.radio(is_selected, label).clicked() && !is_selected {
            actions.commands.push(EngineCommand::SetClockPreference {
                preference: crate::clock::ClockPreference::ForceMidi {
                    device_id: src.device_id,
                },
            });
        }
    }

    // OSC option (only shown if OSC is active)
    if data.clock_osc_active {
        let is_osc = data.clock_preference == "ForceOsc";
        let bpm_str = data
            .clock_osc_bpm
            .map_or("--".to_string(), |b| format!("{b:.0}"));
        let label = format!("🔵 OSC  {bpm_str} BPM");
        if ui.radio(is_osc, label).clicked() && !is_osc {
            actions.commands.push(EngineCommand::SetClockPreference {
                preference: crate::clock::ClockPreference::ForceOsc,
            });
        }
    }

    // Audio only option
    let is_audio = data.clock_preference == "ForceAudio";
    let audio_bpm_str = data
        .clock_audio_bpm
        .map_or("--".to_string(), |b| format!("{b:.0}"));
    let label = format!("Audio only  {audio_bpm_str} BPM");
    if ui.radio(is_audio, label).clicked() && !is_audio {
        actions.commands.push(EngineCommand::SetClockPreference {
            preference: crate::clock::ClockPreference::ForceAudio,
        });
    }

    // Manual BPM option
    let is_manual = data.clock_preference == "ForceManual";
    let mut manual_bpm = data.clock_manual_bpm.unwrap_or(120.0);
    ui.horizontal(|ui| {
        if ui.radio(is_manual, "Manual").clicked() && !is_manual {
            actions.commands.push(EngineCommand::SetClockPreference {
                preference: crate::clock::ClockPreference::ForceManual { bpm: manual_bpm },
            });
        }
        if is_manual {
            let drag = ui.add(
                egui::DragValue::new(&mut manual_bpm)
                    .range(20.0..=300.0)
                    .speed(0.5)
                    .suffix(" BPM"),
            );
            if drag.changed() {
                actions
                    .commands
                    .push(EngineCommand::SetManualBpm { bpm: manual_bpm });
            }
        }
    });

    // Current status line
    ui.separator();
    let status = match data.clock_source.as_str() {
        "MIDI" => {
            let dev = data.clock_device_name.as_deref().unwrap_or("Unknown");
            format!(
                "Currently: {} ({})",
                dev,
                if is_auto { "auto" } else { "forced" }
            )
        }
        "OSC" => format!(
            "Currently: OSC ({})",
            if is_auto { "auto" } else { "forced" }
        ),
        "Audio" => format!(
            "Currently: Audio ({})",
            if is_auto { "auto" } else { "forced" }
        ),
        "Manual" => format!("Currently: Manual ({manual_bpm:.0} BPM)"),
        _ => "Currently: No clock".to_string(),
    };
    ui.label(egui::RichText::new(status).weak().small());
}

/// A named render resolution offered in the popover: label, width, height.
type ResolutionPreset = (&'static str, u32, u32);

/// Render the resolution popover (shown when clicking resolution in the top bar).
pub(super) fn render_resolution_popover(ui: &mut egui::Ui, data: &UIData, actions: &mut UIActions) {
    ui.set_min_width(200.0);
    ui.label(egui::RichText::new("📐 Render Resolution").strong());
    ui.separator();

    let current_w = data.render_width;
    let current_h = data.render_height;

    if let Some(hint) = &data.render_hint {
        render_hint(ui, hint, actions);
        ui.separator();
    }

    if ui
        .radio(data.render_auto, "Auto — match the output screens")
        .on_hover_text(
            "Follow the largest screen an output is on: a 4K TV gets a 4K picture, \
             Full HD screens a Full HD one. The screen's own mode is set in the \
             system display settings.",
        )
        .clicked()
        && !data.render_auto
    {
        actions
            .commands
            .push(EngineCommand::SetRenderResolutionAuto { enabled: true });
    }
    ui.separator();

    // Landscape presets, then the shapes short-form video actually ships in.
    // 1080×1920 is the single 9:16 master every vertical platform takes —
    // Reels, TikTok, Shorts, Stories and Facebook Reels all specify exactly
    // that. 1080×1350 is the 4:5 Instagram feed post, which claims more of the
    // scroll than square does, and 1080×1080 is the 1:1 fallback.
    let landscape: &[ResolutionPreset] = &[
        ("720p", 1280, 720),
        ("1080p", 1920, 1080),
        ("1440p", 2560, 1440),
        ("4K", 3840, 2160),
    ];
    let vertical: &[ResolutionPreset] = &[
        ("9:16 Reels / TikTok / Shorts", 1080, 1920),
        ("9:16 4K vertical", 2160, 3840),
        ("4:5 Instagram feed", 1080, 1350),
        ("1:1 Square", 1080, 1080),
    ];

    for (heading, presets) in [("Landscape", landscape), ("Vertical & square", vertical)] {
        ui.label(egui::RichText::new(heading).strong().small());
        for &(label, w, h) in presets {
            let is_current = current_w == w && current_h == h;
            let text = format!("{label} ({w}×{h})");
            let picked = !data.render_auto && is_current;
            if ui.radio(picked, text).clicked() && !picked {
                actions.commands.push(EngineCommand::SetRenderResolution {
                    width: w,
                    height: h,
                });
            }
        }
    }

    ui.separator();
    ui.label(egui::RichText::new("Custom").strong().small());

    // Custom W×H input — use persistent state via egui memory
    let custom_width_id = ui.id().with("custom_res_w");
    let custom_height_id = ui.id().with("custom_res_h");
    let mut custom_w: u32 = ui
        .data(|d| d.get_temp(custom_width_id))
        .unwrap_or(current_w);
    let mut custom_h: u32 = ui
        .data(|d| d.get_temp(custom_height_id))
        .unwrap_or(current_h);

    // No artificial cap: the upper bound is the GPU's max texture dimension,
    // matching what the engine/API accept (spec/resolution-and-scaling.md).
    let max_dim = data.max_render_dimension;
    ui.horizontal(|ui| {
        ui.label("W:");
        ui.add(
            egui::DragValue::new(&mut custom_w)
                .range(64..=max_dim)
                .speed(16),
        );
        ui.label("H:");
        ui.add(
            egui::DragValue::new(&mut custom_h)
                .range(64..=max_dim)
                .speed(16),
        );
    });

    ui.data_mut(|d| {
        d.insert_temp(custom_width_id, custom_w);
        d.insert_temp(custom_height_id, custom_h);
    });

    let is_custom_different = custom_w != current_w || custom_h != current_h;
    if ui
        .add_enabled(
            is_custom_different && custom_w > 0 && custom_h > 0,
            egui::Button::new("Apply"),
        )
        .clicked()
    {
        actions.commands.push(EngineCommand::SetRenderResolution {
            width: custom_w,
            height: custom_h,
        });
    }

    ui.separator();
    ui.label(
        egui::RichText::new(format!("Current: {current_w}×{current_h}"))
            .weak()
            .small(),
    );
}

/// A smaller size that is enough for every output, said and offered.
fn render_hint(ui: &mut egui::Ui, hint: &crate::app::RenderHint, actions: &mut UIActions) {
    let (w, h) = hint.size;
    ui.label(
        egui::RichText::new(format!("⬇ {w}×{h} is enough"))
            .strong()
            .color(egui::Color32::from_rgb(230, 170, 60)),
    );
    ui.label(
        egui::RichText::new(format!(
            "No screen, feed or recording with a size of its own shows more than \
             {w}×{h} of the picture: at that size it is as sharp on them, with \
             {}% of the pixels to draw.",
            hint.pixels_pct
        ))
        .small(),
    );
    ui.label(
        egui::RichText::new(
            "A layer zoomed in shows less of its picture, and effects set in \
             pixels — blur, pixelate — keep their pixels: check those after.",
        )
        .small()
        .weak(),
    );
    if !hint.following.is_empty() {
        ui.label(
            egui::RichText::new(format!(
                "{} follow the show's size: they would be {w}×{h} too, with less detail.",
                hint.following.join(", ")
            ))
            .small()
            .weak(),
        );
    }
    if ui.button(format!("Use {w}×{h}")).clicked() {
        actions.commands.push(EngineCommand::SetRenderResolution {
            width: w,
            height: h,
        });
    }
}

/// Render the target FPS popover (shown when clicking FPS target in the top bar).
pub(super) fn render_target_fps_popover(ui: &mut egui::Ui, data: &UIData, actions: &mut UIActions) {
    ui.set_min_width(180.0);
    ui.label(egui::RichText::new("🎯 Target FPS").strong());
    ui.separator();

    let current = data.target_fps;

    // The rates are `TARGET_FPS_CHOICES` (see there), then Uncapped.
    let presets = crate::engine::value::render::TARGET_FPS_CHOICES
        .iter()
        .map(|&fps| (format!("{fps} FPS"), fps))
        .chain(std::iter::once(("Uncapped".to_string(), 0)));

    for (label, fps) in presets {
        let is_current = current == fps;
        if ui.radio(is_current, label).clicked() && !is_current {
            actions.commands.push(EngineCommand::SetTargetFps { fps });
        }
    }

    ui.separator();
    ui.label(
        egui::RichText::new(if current == 0 {
            "Current: Uncapped".to_string()
        } else {
            format!("Current: {current} FPS")
        })
        .weak()
        .small(),
    );

    render_latency(ui, data, actions);
    #[cfg(target_os = "macos")]
    render_control_screen_rate(ui, data, actions);
    #[cfg(target_os = "macos")]
    render_night_shift_off(ui, data, actions);
}

/// Whether Nida keeps Night Shift off while an output is on a screen (see
/// `crate::night_shift`).
#[cfg(target_os = "macos")]
fn render_night_shift_off(ui: &mut egui::Ui, data: &UIData, actions: &mut UIActions) {
    let mut on = data.night_shift_off;
    let changed = ui
        .checkbox(&mut on, "Keep Night Shift off for the outputs")
        .on_hover_text(
            "macOS warms every screen with Night Shift, the outputs too, and lets no app \
             leave one out. While an output is on a screen Nida turns it off (this screen too) \
             and turns it back on afterwards, if it is due on then.",
        )
        .changed();
    if changed {
        actions
            .commands
            .push(EngineCommand::SetNightShiftOff { on });
    }
}

/// Whether Nida sets the control window's screen to the show's rate while it
/// runs (see `crate::screen_rate`).
#[cfg(target_os = "macos")]
fn render_control_screen_rate(ui: &mut egui::Ui, data: &UIData, actions: &mut UIActions) {
    ui.separator();
    let mut on = data.control_screen_rate;
    let changed = ui
        .checkbox(&mut on, "Keep this screen at the show's rate")
        .on_hover_text(
            "Sets the screen this window is on to the show's rate (60 Hz for a 60 fps show) \
             while Nida runs; macOS puts it back when Nida quits. At 120 Hz macOS missed \
             frames on every screen while a screen was captured. Output screens are never \
             changed.",
        )
        .changed();
    if changed {
        actions
            .commands
            .push(EngineCommand::SetControlScreenRate { on });
    }
    let mut smooth = data.smooth_monitors;
    let changed = ui
        .checkbox(&mut smooth, "Smooth monitors on a screen of another rate")
        .on_hover_text(
            "Where this screen cannot show the show's rate evenly — a 50 fps show on a screen \
             that only does 60 Hz — a camera move stutters in Main and Preview here, as any \
             50p picture does on such a screen. On: this window draws at every refresh of its \
             screen and the two monitors show a mix of the two nearest frames — even, with a \
             slight double image on fast movement. Only these monitors: the outputs, the \
             recording and the stream are not touched. Switch it before the show: changing \
             it makes this window be presented another way, which holds the show for a \
             moment (a tenth of a second or so), as changing a screen's rate does.",
        )
        .changed();
    if changed {
        actions
            .commands
            .push(EngineCommand::SetSmoothMonitors { on: smooth });
    }
}

/// Latency, as vMix offers it: how many frames the GPU may still be drawing
/// when the next starts. Low waits for each; Normal and High let the next be
/// prepared meanwhile — a frame or two later on screen, but a busy GPU (4K
/// on a laptop) no longer holds each frame up.
fn render_latency(ui: &mut egui::Ui, data: &UIData, actions: &mut UIActions) {
    ui.separator();
    ui.label(egui::RichText::new("⏱ Latency").strong());
    #[allow(clippy::cast_precision_loss)]
    let frame_ms = 1000.0 / data.target_fps.max(1) as f32;
    let choices: &[(&str, u32, &str)] = &[
        ("Low", 1, "Each frame finished before the next starts"),
        ("Normal", 2, "The next frame prepared while the GPU draws this one"),
        ("High", 3, "Two frames prepared ahead"),
    ];
    for &(name, frames, what) in choices {
        let label = if frames == 1 {
            name.to_string()
        } else {
            #[allow(clippy::cast_precision_loss)]
            let later = (frames - 1) as f32 * frame_ms;
            format!("{name} (+{later:.0} ms)")
        };
        let is_current = data.frames_in_flight == frames;
        if ui.radio(is_current, label).on_hover_text(what).clicked() && !is_current {
            actions
                .commands
                .push(EngineCommand::SetFramesInFlight { frames });
        }
    }
    ui.label(
        egui::RichText::new(
            "Pictures stutter with the GPU busy (4K on a laptop)? \
             Normal, or a lower resolution.",
        )
        .weak()
        .small(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The frame-rate details name each output whose screen is holding
    /// frames, above the channels: the figure there is the show's own.
    #[test]
    fn the_frame_rate_details_name_an_output_holding_frames() {
        use egui_kittest::kittest::Queryable;
        let mut data = UIData::test_fixture();
        let harness = egui_kittest::Harness::new_ui(|ui| render_fps_popover(ui, &data));
        assert!(harness.query_by_label_contains("late on its screen").is_none());
        drop(harness);
        let window = crate::usecases::ui::OutputUI::test_window;
        let held = |name: &str, held: u32| {
            let mut output = window(name);
            output.held_frames = held;
            output
        };
        // One or two in five seconds are not said.
        data.outputs = vec![held("tribuna", 2), held("LED", 9)];
        let harness = egui_kittest::Harness::new_ui(|ui| render_fps_popover(ui, &data));
        harness.get_by_label("'LED': 9 frames late on its screen in the last 5 s");
        assert_eq!(harness.query_all_by_label_contains("late on its screen").count(), 1);
        drop(harness);
        // Many: four named, the rest counted.
        data.outputs = (0..6).map(|i| held(&format!("wall {i}"), 20)).collect();
        let harness = egui_kittest::Harness::new_ui(|ui| render_fps_popover(ui, &data));
        assert_eq!(harness.query_all_by_label_contains("late on its screen").count(), 4);
        harness.get_by_label("… and 2 more outputs");
    }

    /// The European broadcast rates must be offered: a show mixed into a
    /// 50 Hz ATEM at 60 judders.
    #[test]
    fn the_frame_rate_menu_offers_broadcast_rates() {
        use egui_kittest::kittest::Queryable;
        for (label, fps) in [("25 FPS", 25), ("50 FPS", 50)] {
            let data = UIData::test_fixture();
            let mut actions = UIActions::new();
            {
                let mut harness = egui_kittest::Harness::new_ui(|ui| {
                    render_target_fps_popover(ui, &data, &mut actions);
                });
                harness.get_by_label(label).click();
                harness.run();
            }
            assert!(
                actions
                    .commands
                    .iter()
                    .any(|c| matches!(c, EngineCommand::SetTargetFps { fps: f } if *f == fps)),
                "{label} must set {fps}"
            );
        }
    }
    /// Latency as vMix offers it: Normal lets the next frame be prepared
    /// while the GPU draws, saying what it costs.
    #[test]
    fn the_latency_menu_sets_frames_in_flight() {
        use egui_kittest::kittest::Queryable;
        let data = UIData::test_fixture();
        let mut actions = UIActions::new();
        {
            let mut harness = egui_kittest::Harness::new_ui(|ui| {
                render_target_fps_popover(ui, &data, &mut actions);
            });
            harness.get_by_label("Normal (+17 ms)").click();
            harness.run();
        }
        assert!(
            actions
                .commands
                .iter()
                .any(|c| matches!(c, EngineCommand::SetFramesInFlight { frames: 2 })),
            "Normal sets two frames in flight"
        );
    }
    use crate::transport::TransportSource;

    /// Emphasis follows engine state, not UI mode: the tempo readout is only
    /// live when a clock exists *and* something reads it.
    #[test]
    fn tempo_is_live_only_when_a_clock_has_followers() {
        let mut data = UIData::test_fixture();

        data.clock_active = true;
        data.clock_beat_followers = 2;
        assert!(clock_is_live(&data));

        data.clock_beat_followers = 0;
        assert!(
            !clock_is_live(&data),
            "a clock nothing reads is not driving"
        );

        data.clock_active = false;
        data.clock_beat_followers = 2;
        assert!(
            !clock_is_live(&data),
            "beat-locked sources are frozen with no clock source"
        );
    }

    /// Chasing timecode must not dim the tempo readout. Beat-locked modulators
    /// keep running through a timecode-chased section, and timecode carries no
    /// tempo to replace them with. See /spec/transport.md.
    #[test]
    fn chasing_timecode_does_not_dim_the_tempo() {
        let mut data = UIData::test_fixture();
        data.clock_active = true;
        data.clock_beat_followers = 1;
        data.transport.source = TransportSource::Timecode;

        assert!(clock_is_live(&data));
    }

    #[test]
    fn follower_hints_read_as_sentences() {
        assert_eq!(
            followers_hint(0, "the beat"),
            "nothing is locked to the beat"
        );
        assert_eq!(
            followers_hint(1, "the beat"),
            "1 modulator locked to the beat"
        );
        assert_eq!(
            followers_hint(4, "the transport"),
            "4 modulators locked to the transport"
        );
    }

    /// The press is a toggle, so a performer ending a pass presses the same
    /// thing they started it with.
    #[test]
    fn the_record_button_arms_and_disarms() {
        use egui_kittest::kittest::Queryable;

        for armed in [false, true] {
            let mut data = UIData::test_fixture();
            data.transport.record_armed = armed;
            let mut actions = UIActions::new();
            {
                let mut harness =
                    egui_kittest::Harness::new_ui(|ui| record_button(ui, &data, &mut actions));
                harness.get_by_label("⏺").click();
                harness.run();
            }
            match actions.commands.as_slice() {
                [EngineCommand::SetRecordArmed { armed: asked }] => {
                    assert_eq!(*asked, !armed, "the press asks for the other state");
                }
                other => panic!("expected one record arm, got {other:?}"),
            }
        }
    }

    /// A pass that is actually writing has to be visible from across a room:
    /// the difference between armed and recording is the difference between a
    /// take you can still set up and one you are already in.
    #[test]
    fn a_pass_being_written_looks_different_from_being_armed() {
        let mut harness = egui_kittest::Harness::new_ui(|ui| {
            let idle = UIData::test_fixture();
            let mut armed = UIData::test_fixture();
            armed.transport.record_armed = true;
            let mut writing = UIData::test_fixture();
            writing.transport.record_armed = true;
            writing.transport.recording_params = vec!["deck_a:opacity".to_string()];

            let colours: Vec<egui::Color32> = [&idle, &armed, &writing]
                .iter()
                .map(|data| record_colour(ui, data))
                .collect();
            assert_ne!(colours[0], colours[1]);
            assert_ne!(colours[1], colours[2]);
        });
        harness.run();
    }

    /// One input to build the diagnostics from.
    fn an_input(
        key: &str,
        label: &str,
        running: bool,
    ) -> crate::engine::types::TimecodeInputSnapshot {
        crate::engine::types::TimecodeInputSnapshot {
            key: key.to_string(),
            label: label.to_string(),
            position: 3600.0,
            timecode: "01:00:00:00".to_string(),
            rate: crate::transport::TimecodeRate::Fps25,
            running,
            freewheeling: false,
            speed: 1.0,
        }
    }

    /// The reason the readout is a list: the input that is *not* resolving is
    /// the one a performer is trying to diagnose.
    #[test]
    fn every_input_is_shown_not_only_the_one_driving() {
        use egui_kittest::kittest::Queryable;

        let mut data = UIData::test_fixture();
        data.transport.source = TransportSource::Timecode;
        data.timecode.inputs = vec![
            an_input("ltc", "LTC (channel 2)", false),
            an_input("mtc:1", "MTC (Tascam Model 12)", true),
        ];
        data.timecode.resolved = Some("mtc:1".to_string());

        let mut actions = UIActions::new();
        let mut harness = egui_kittest::Harness::new_ui(|ui| {
            render_timecode_inputs(ui, &data, &mut actions);
        });
        harness.run();

        harness.get_by_label_contains("LTC (channel 2)");
        harness.get_by_label_contains("MTC (Tascam Model 12)");
    }

    /// Nothing arriving must say so, and say what to do about it, rather than
    /// leaving an empty panel that looks like a broken UI.
    #[test]
    fn silence_says_what_to_do_about_it() {
        use egui_kittest::kittest::Queryable;

        let mut data = UIData::test_fixture();
        data.transport.source = TransportSource::Timecode;

        let mut actions = UIActions::new();
        let mut harness = egui_kittest::Harness::new_ui(|ui| {
            render_timecode_inputs(ui, &data, &mut actions);
        });
        harness.run();

        harness.get_by_label_contains("No timecode arriving");
    }

    /// Only devices actually sending timecode are offered to follow: listing
    /// every MIDI port in the building is a search, not a choice.
    #[test]
    fn only_devices_sending_timecode_are_offered() {
        use crate::timecode::TimecodePreference;

        let mut tc = crate::engine::types::TimecodeSnapshot::default();
        assert_eq!(
            follow_choices(&tc)
                .iter()
                .map(|(p, _)| *p)
                .collect::<Vec<_>>(),
            vec![
                TimecodePreference::Auto,
                TimecodePreference::ForceLtc,
                TimecodePreference::Off
            ],
            "with nothing arriving there is no device to name"
        );

        tc.inputs = vec![
            an_input("mtc:4", "MTC (Model 12)", true),
            an_input("ltc", "LTC (channel 2)", true),
        ];
        let choices = follow_choices(&tc);
        assert!(choices.iter().any(|(p, label)| *p
            == TimecodePreference::ForceMtc { device_id: 4 }
            && label == "MTC (Model 12)"));
        assert_eq!(
            choices.len(),
            4,
            "the LTC input is already covered by the LTC entry, got {choices:?}"
        );
    }

    /// LTC is only listened for on an input someone named, so naming one is the
    /// gesture that starts it. The channel comes with it because a field rig
    /// sends programme audio down the other one.
    #[test]
    fn patching_ltc_names_a_device_and_a_channel() {
        use egui_kittest::kittest::Queryable;

        let mut data = UIData::test_fixture();
        data.audio.devices = vec![crate::usecases::ui::data::AudioDeviceUI {
            id: 4,
            name: "Scarlett 2i2".to_string(),
            active: false,
        }];

        let mut actions = UIActions::new();
        let mut harness = egui_kittest::Harness::new_ui(|ui| {
            render_ltc_patch(ui, &data, &mut actions);
        });
        harness.run();
        // A ComboBox exposes its selected text as AccessKit `value`, not `label`.
        harness.get_by_value("None").click();
        harness.run();
        harness.get_by_label("Scarlett 2i2").click();
        harness.run();
        drop(harness);

        assert!(
            matches!(
                actions.commands.first(),
                Some(EngineCommand::SetLtcInput {
                    input: Some(crate::timecode::LtcInput {
                        source_id: 4,
                        channel: 0,
                        ..
                    })
                })
            ),
            "got {:?}",
            actions.commands.first()
        );
    }

    /// Moving to the other channel is a different patch on the same box, not a
    /// reason to forget which box it is.
    #[test]
    fn changing_the_ltc_channel_keeps_the_device() {
        use egui_kittest::kittest::Queryable;

        let mut data = UIData::test_fixture();
        data.audio.devices = vec![crate::usecases::ui::data::AudioDeviceUI {
            id: 4,
            name: "Scarlett 2i2".to_string(),
            active: true,
        }];
        data.timecode.ltc_input = Some(crate::timecode::LtcInput {
            source_id: 4,
            channel: 0,
            rate: None,
        });

        let mut actions = UIActions::new();
        let mut harness = egui_kittest::Harness::new_ui(|ui| {
            render_ltc_patch(ui, &data, &mut actions);
        });
        harness.run();
        harness.get_by_value("Ch 1").click();
        harness.run();
        harness.get_by_label("Ch 2").click();
        harness.run();
        drop(harness);

        assert!(
            matches!(
                actions.commands.first(),
                Some(EngineCommand::SetLtcInput {
                    input: Some(crate::timecode::LtcInput {
                        source_id: 4,
                        channel: 1,
                        ..
                    })
                })
            ),
            "got {:?}",
            actions.commands.first()
        );
    }

    /// Patching LTC takes two choices (a box, then a channel), so the panel has
    /// to survive the first one. A chooser that lives in its own layer counts as
    /// "outside" the popover it was opened from, and dismissed the whole thing.
    #[test]
    fn choosing_an_input_leaves_the_transport_popover_open() {
        use egui_kittest::kittest::Queryable;

        let mut data = UIData::test_fixture();
        data.transport.source = TransportSource::Timecode;
        data.audio.devices = vec![crate::usecases::ui::data::AudioDeviceUI {
            id: 4,
            name: "Scarlett 2i2".to_string(),
            active: false,
        }];

        let mut actions = UIActions::new();
        let mut harness = egui_kittest::Harness::new_ui(|ui| {
            let opener = ui.button("Transport");
            status_popover(&opener, |ui| {
                render_transport_popover(ui, &data, &mut actions);
            });
        });
        harness.run();
        harness.get_by_label("Transport").click();
        harness.run();
        assert!(
            harness.query_by_label_contains("LTC in").is_some(),
            "the popover should be open before we touch anything"
        );

        harness.get_by_value("None").click();
        harness.run();
        assert!(
            harness.query_by_label_contains("LTC in").is_some(),
            "opening the picker dismissed the popover"
        );
        harness.get_by_label("Scarlett 2i2").click();
        harness.run();

        assert!(
            harness.query_by_label_contains("LTC in").is_some(),
            "picking a device dismissed the popover the picker was opened from"
        );
        drop(harness);

        assert!(
            matches!(
                actions.commands.as_slice(),
                [EngineCommand::SetLtcInput {
                    input: Some(crate::timecode::LtcInput { source_id: 4, .. })
                }]
            ),
            "surviving the picker is worth nothing if the choice is lost, got {:?}",
            actions.commands
        );
    }

    /// Surviving its own dropdowns must not make a popover sticky: the reading
    /// it covers is the one a performer wants back, and the status bar's other
    /// readouts sit in the UI behind it.
    #[test]
    fn a_click_in_the_ui_behind_puts_a_popover_away() {
        use egui_kittest::kittest::Queryable;

        let mut harness = egui_kittest::Harness::new_ui(|ui| {
            let _ = ui.button("Elsewhere");
            let opener = ui.button("Open");
            status_popover(&opener, |ui| {
                let _ = ui.button("Inside");
            });
        });
        harness.run();
        harness.get_by_label("Open").click();
        harness.run();
        assert!(harness.query_by_label("Inside").is_some(), "it opened");

        harness.get_by_label("Inside").click();
        harness.run();
        assert!(
            harness.query_by_label("Inside").is_some(),
            "using the popover closed it"
        );

        harness.get_by_label("Elsewhere").click();
        harness.run();
        assert!(
            harness.query_by_label("Inside").is_none(),
            "a click in the UI behind it should put it away"
        );
    }

    /// Escape is the reflex for "put that away" and it has to work while the
    /// hand is nowhere near the mouse, because the reading the popover covers
    /// is the one being watched.
    #[test]
    fn escape_puts_a_status_popover_away() {
        use egui_kittest::kittest::Queryable;

        let mut harness = egui_kittest::Harness::new_ui(|ui| {
            let opener = ui.button("Open");
            status_popover(&opener, |ui| {
                let _ = ui.button("Inside");
            });
        });
        harness.run();
        harness.get_by_label("Open").click();
        harness.run();
        assert!(harness.query_by_label("Inside").is_some(), "it opened");

        harness.key_press(egui::Key::Escape);
        harness.run();

        assert!(
            harness.query_by_label("Inside").is_none(),
            "escape should dismiss a popover without hunting for its trigger"
        );
    }

    /// The status bar is a row of readouts, and reaching for the next one is a
    /// single press. Owning the open state rather than renting egui's memory
    /// gave up the one-popup-per-window rule, so the mutual exclusion it used
    /// to provide has to be pinned here.
    #[test]
    fn opening_one_status_popover_closes_the_other() {
        use egui_kittest::kittest::Queryable;

        let mut harness = egui_kittest::Harness::new_ui(|ui| {
            let (alpha, beta) = ui
                .horizontal(|ui| (ui.button("Alpha"), ui.button("Beta")))
                .inner;
            status_popover(&alpha, |ui| {
                let _ = ui.button("In Alpha");
            });
            status_popover(&beta, |ui| {
                let _ = ui.button("In Beta");
            });
        });
        harness.run();
        harness.get_by_label("Alpha").click();
        harness.run();
        assert!(harness.query_by_label("In Alpha").is_some(), "Alpha opened");

        harness.get_by_label("Beta").click();
        harness.run();

        assert!(
            harness.query_by_label("In Beta").is_some(),
            "the second press should open the one it was aimed at"
        );
        assert!(
            harness.query_by_label("In Alpha").is_none(),
            "two status popovers open at once cover the readouts they belong to"
        );
    }

    /// Unpatching is as ordinary as patching: the rig changes between load-ins
    /// and a stale input is worse than none, because it keeps a dead channel
    /// open and reports silence as if it were the master's.
    #[test]
    fn clearing_the_ltc_patch_asks_for_no_input() {
        use egui_kittest::kittest::Queryable;

        let mut data = UIData::test_fixture();
        data.audio.devices = vec![crate::usecases::ui::data::AudioDeviceUI {
            id: 4,
            name: "Scarlett 2i2".to_string(),
            active: true,
        }];
        data.timecode.ltc_input = Some(crate::timecode::LtcInput {
            source_id: 4,
            channel: 1,
            rate: None,
        });

        let mut actions = UIActions::new();
        let mut harness = egui_kittest::Harness::new_ui(|ui| {
            render_ltc_patch(ui, &data, &mut actions);
        });
        harness.run();
        harness.get_by_value("Scarlett 2i2").click();
        harness.run();
        harness.get_by_label("None").click();
        harness.run();
        drop(harness);

        assert!(
            matches!(
                actions.commands.as_slice(),
                [EngineCommand::SetLtcInput { input: None }]
            ),
            "got {:?}",
            actions.commands
        );
    }

    /// Auto picks a master by priority, which is the wrong answer when two are
    /// arriving and only one is the show. Naming the box is how a performer
    /// overrules that, so the choice has to carry the box.
    #[test]
    fn choosing_a_named_master_from_the_ui_forces_that_device() {
        use egui_kittest::kittest::Queryable;

        let mut data = UIData::test_fixture();
        data.transport.source = TransportSource::Timecode;
        data.timecode.inputs = vec![an_input("mtc:7", "MTC (Model 12)", true)];

        let mut actions = UIActions::new();
        let mut harness = egui_kittest::Harness::new_ui(|ui| {
            render_timecode_inputs(ui, &data, &mut actions);
        });
        harness.run();
        harness.get_by_value("Auto").click();
        harness.run();
        // The same text appears in the list of arriving inputs below, as a
        // label rather than a choice.
        harness
            .get_by_role_and_label(egui::accesskit::Role::Button, "MTC (Model 12)")
            .click();
        harness.run();
        drop(harness);

        assert!(
            matches!(
                actions.commands.as_slice(),
                [EngineCommand::SetTimecodePreference {
                    preference: crate::timecode::TimecodePreference::ForceMtc { device_id: 7 }
                }]
            ),
            "got {:?}",
            actions.commands
        );
    }

    /// Freewheeling is the state that lies: the position keeps moving, so a
    /// performer reading only the numbers cannot tell a master still sending
    /// from a cable that went out a second ago. The mark is what tells them.
    #[test]
    fn a_freewheeling_input_is_marked_differently_from_a_healthy_one() {
        use egui_kittest::kittest::Queryable;

        let mut coasting = an_input("mtc:2", "MTC (coasting)", true);
        coasting.freewheeling = true;

        let mut data = UIData::test_fixture();
        data.transport.source = TransportSource::Timecode;
        data.timecode.inputs = vec![
            an_input("mtc:1", "MTC (healthy)", true),
            coasting,
            an_input("ltc", "LTC (silent)", false),
        ];

        let mut actions = UIActions::new();
        let mut harness = egui_kittest::Harness::new_ui(|ui| {
            render_timecode_inputs(ui, &data, &mut actions);
        });
        harness.run();

        for (mark, state) in [("●", "running"), ("◐", "freewheeling"), ("○", "stopped")] {
            assert_eq!(
                harness.query_all_by_label(mark).count(),
                1,
                "{state} should draw exactly one {mark}"
            );
        }
    }

    /// MIDI learn is reached by right-clicking the layout itself, because the
    /// control being mapped is whatever the performer is already looking at.
    #[test]
    fn right_clicking_the_main_ui_offers_midi_learn() {
        use egui_kittest::kittest::Queryable;

        let data = UIData::test_fixture();
        let mut actions = UIActions::new();
        let mut harness = egui_kittest::Harness::new_ui(|ui| {
            let _ = ui.button("Somewhere");
            handle_midi_learn_popup(ui.ctx(), &data, &mut actions);
        });
        harness.run();
        assert!(
            harness.query_by_label("🎹 Enter MIDI Learn").is_none(),
            "nothing was pressed yet"
        );

        harness.get_by_label("Somewhere").click_secondary();
        harness.run();

        assert!(
            harness.query_by_label("🎹 Enter MIDI Learn").is_some(),
            "a right click on the layout should offer the toggle"
        );
    }

    /// The gesture that opened it is the gesture that takes it back, so a
    /// performer who opened it by accident mid-show does not have to find a
    /// safe patch of screen to click on.
    #[test]
    fn a_second_right_click_puts_the_midi_learn_popup_away() {
        use egui_kittest::kittest::Queryable;

        let data = UIData::test_fixture();
        let mut actions = UIActions::new();
        let mut harness = egui_kittest::Harness::new_ui(|ui| {
            let _ = ui.button("Somewhere");
            handle_midi_learn_popup(ui.ctx(), &data, &mut actions);
        });
        harness.run();
        harness.get_by_label("Somewhere").click_secondary();
        harness.run();
        assert!(harness.query_by_label("🎹 Enter MIDI Learn").is_some());

        harness.get_by_label("Somewhere").click_secondary();
        harness.run();

        assert!(
            harness.query_by_label("🎹 Enter MIDI Learn").is_none(),
            "the same right click should take it back"
        );
    }

    /// This popup is drawn last, so opening it over something already floating
    /// would cover that thing and eat every press aimed at its items. A right
    /// click that lands on a floating layer belongs to whatever is floating.
    #[test]
    fn right_clicking_something_floating_does_not_open_the_midi_learn_popup() {
        use egui_kittest::kittest::Queryable;

        let data = UIData::test_fixture();
        let mut actions = UIActions::new();
        let mut harness = egui_kittest::Harness::new_ui(|ui| {
            egui::Area::new(egui::Id::new("floating_for_test"))
                .order(egui::Order::Middle)
                .fixed_pos(egui::pos2(40.0, 40.0))
                .show(ui.ctx(), |ui| {
                    let _ = ui.button("Floating");
                });
            handle_midi_learn_popup(ui.ctx(), &data, &mut actions);
        });
        harness.run();

        harness.get_by_label("Floating").click_secondary();
        harness.run();

        assert!(
            harness.query_by_label("🎹 Enter MIDI Learn").is_none(),
            "the floating thing owns that click, and this popup would cover it"
        );
    }

    /// Learn mode is entered and left through this one popup, and both learn
    /// modes are offered from it because a mapping is a mapping whichever
    /// surface it comes from.
    #[test]
    fn the_midi_learn_popup_asks_for_the_mode_it_names() {
        use egui_kittest::kittest::Queryable;

        for (label, midi, keyboard) in [
            ("🎹 Enter MIDI Learn", true, false),
            ("⌨ Enter Keyboard Learn", false, true),
        ] {
            let data = UIData::test_fixture();
            let mut actions = UIActions::new();
            {
                let mut harness = egui_kittest::Harness::new_ui(|ui| {
                    let _ = ui.button("Somewhere");
                    handle_midi_learn_popup(ui.ctx(), &data, &mut actions);
                });
                harness.run();
                harness.get_by_label("Somewhere").click_secondary();
                harness.run();
                harness.get_by_label(label).click();
                harness.run();
            }
            assert_eq!(actions.session.midi_learn_toggle, midi, "{label}");
            assert_eq!(actions.session.keyboard_learn_toggle, keyboard, "{label}");
        }
    }

    #[test]
    fn transport_colour_distinguishes_never_run_from_stopped() {
        let mut data = UIData::test_fixture();

        let never_run = transport_color(&data);
        data.transport.has_run = true;
        let stopped = transport_color(&data);
        data.transport.running = true;
        let running = transport_color(&data);
        data.transport.source = TransportSource::Timecode;
        let chasing = transport_color(&data);

        assert_ne!(never_run, stopped, "idle and stopped must not look alike");
        assert_ne!(stopped, running);
        assert_ne!(running, chasing);
    }
}
