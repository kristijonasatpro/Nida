//! The audio mixer, laid out as vMix's: **OUTPUTS** — Master and the other
//! buses — then **INPUTS**, one upright strip each, of a size of its own:
//! as many across as the panel fits, row after row.
//!
//! An input strip, top to bottom: its name (red while it is on air), the
//! balance, then beside its fader ⚙ settings, **S** solo (heard on the
//! headphones only, before the fader), Audio Auto (the arrows: the sound
//! comes on with the picture and goes off when it leaves) and On (the
//! speaker); under it a button per bus — **M** for Master, then **A**, **B**…
//! A bus strip has ⚙, On and its fader; Master has the headphones level too.
//!
//! Faders send a command every frame they move, so the sound follows the
//! hand; everything else is one command per click.

use super::super::{UIActions, UIData};
use crate::audio_mix::{
    AudioBusSnapshot, AudioSourceKind, AudioSourceSnapshot, SendMode, FOLLOW_MAIN,
};
use crate::engine::EngineCommand;

const STRIP_WIDTH: f32 = 128.0;
const STRIP_GAP: f32 = 4.0;
const SECTION_WIDTH: f32 = 22.0;
const HEADER: f32 = 22.0;
const BALANCE: f32 = 18.0;
const BUTTON: f32 = 28.0;
const BUTTON_GAP: f32 = 5.0;
const METER_WIDTH: f32 = 38.0;
/// One row of bus buttons under an input strip.
const SEND_ROW: f32 = 24.0;
const SENDS_PER_ROW: usize = 3;
/// Master's headphones level under its fader.
const KNOB_ROW: f32 = 40.0;
const MIN_HEIGHT: f32 = 240.0;
/// A strip's own height, as vMix keeps one whatever the panel's: a taller
/// panel fits more rows of strips rather than longer faders.
const STRIP_HEIGHT: f32 = 260.0;
/// The column of + Input and + Bus after the strips.
const ADD_WIDTH: f32 = 96.0;

/// Fader travel: the level at each point of the track, bottom to top — as a
/// desk's fader, with most of the travel round 0 dB. The bottom stop is off.
const TAPER: [(f32, f32); 10] = [
    (-96.0, 0.0),
    (-60.0, 0.05),
    (-40.0, 0.18),
    (-30.0, 0.28),
    (-20.0, 0.40),
    (-10.0, 0.56),
    (-5.0, 0.66),
    (0.0, 0.76),
    (6.0, 0.88),
    (12.0, 1.0),
];
/// Marks beside a fader, in dB; the labelled ones are named.
const TICKS: [f32; 8] = [12.0, 6.0, 0.0, -10.0, -20.0, -30.0, -40.0, -60.0];
const LABELLED_TICKS: [f32; 4] = [6.0, 0.0, -20.0, -40.0];
/// Delays offered for a bus, in milliseconds.
const DELAYS_MS: [f32; 9] = [0.0, 20.0, 40.0, 60.0, 80.0, 100.0, 150.0, 200.0, 300.0];

const STRIP_BG: egui::Color32 = egui::Color32::from_rgb(16, 18, 24);
const HEADER_BG: egui::Color32 = egui::Color32::from_rgb(6, 6, 8);
const MASTER_HEADER: egui::Color32 = egui::Color32::from_rgb(40, 110, 40);
const ON_AIR_HEADER: egui::Color32 = egui::Color32::from_rgb(160, 28, 28);
const SECTION_BLUE: egui::Color32 = egui::Color32::from_rgb(40, 100, 190);
const BUTTON_BG: egui::Color32 = egui::Color32::from_rgb(42, 46, 56);
const BUTTON_ON: egui::Color32 = egui::Color32::from_rgb(40, 125, 50);
const SOLO_ON: egui::Color32 = egui::Color32::from_rgb(225, 185, 40);
const ARROW_GREEN: egui::Color32 = egui::Color32::from_rgb(90, 220, 90);
const ARROW_ORANGE: egui::Color32 = egui::Color32::from_rgb(240, 150, 40);
const TICK: egui::Color32 = egui::Color32::from_rgb(120, 124, 134);
/// The inputs' spine and faders while they show a bus's sends.
const SENDS_ORANGE: egui::Color32 = egui::Color32::from_rgb(210, 120, 30);

/// The bus whose sends the input faders show and move, by UUID — this
/// screen's view, not saved: the main mix when none.
fn sends_on_faders(ctx: &egui::Context) -> Option<String> {
    ctx.data(|d| d.get_temp::<String>(egui::Id::new("audio_sends_on_faders")))
}

fn set_sends_on_faders(ctx: &egui::Context, bus: Option<&str>) {
    let id = egui::Id::new("audio_sends_on_faders");
    ctx.data_mut(|d| match bus {
        Some(bus) => {
            d.insert_temp(id, bus.to_string());
        }
        None => d.remove::<String>(id),
    });
}

pub(super) fn render_audio_mixer_section(
    ui: &mut egui::Ui,
    data: &UIData,
    actions: &mut UIActions,
) {
    let mix = &data.audio_mix;
    // The bus the input faders show the sends to, if it is still there
    // (removed, the faders go back to the main mix).
    let flip = sends_on_faders(ui.ctx()).and_then(|uuid| {
        let bus = mix.buses.iter().find(|b| b.config.uuid == uuid);
        if bus.is_none() {
            set_sends_on_faders(ui.ctx(), None);
        }
        bus
    });
    // Their own size — less only to fit a short panel, never less than an
    // input strip's buttons and rows of sends need — and as many across as
    // fit, row after row, scrolled up and down.
    let rows = mix.buses.len().div_ceil(SENDS_PER_ROW).max(1);
    let height = STRIP_HEIGHT
        .min((ui.available_height() - 4.0).max(MIN_HEIGHT))
        .max(input_strip_needs(rows));
    egui::ScrollArea::vertical()
        .id_salt("audio_mixer_strips")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(STRIP_GAP, STRIP_GAP);
                // A section's spine goes with its first strip, never left at
                // the end of the row before.
                let mut buses = mix.buses.iter().enumerate();
                together(ui, STRIP_WIDTH, height, |ui| {
                    section_label(ui, "OUTPUTS", height);
                    if let Some((i, bus)) = buses.next() {
                        bus_strip(ui, bus, i == 0, height, data, actions);
                    }
                });
                for (i, bus) in buses {
                    bus_strip(ui, bus, i == 0, height, data, actions);
                }
                let mut sources = mix.sources.iter();
                let first = if mix.sources.is_empty() {
                    ADD_WIDTH
                } else {
                    STRIP_WIDTH
                };
                together(ui, first, height, |ui| {
                    match flip {
                        Some(bus) => sends_label(ui, &bus.config.name, height),
                        None => section_label(ui, "INPUTS", height),
                    }
                    match sources.next() {
                        Some(source) => input_strip(ui, source, height, flip, data, actions),
                        None => add_column(ui, height, data, actions),
                    }
                });
                for source in sources {
                    input_strip(ui, source, height, flip, data, actions);
                }
                if !mix.sources.is_empty() {
                    add_column(ui, height, data, actions);
                }
            });
        });
    render_settings_window(ui.ctx(), data, actions);
}

/// The height an input strip needs: its four buttons beside the fader, and
/// `rows` of sends under it.
fn input_strip_needs(rows: usize) -> f32 {
    let buttons_top = HEADER + 4.0 + BALANCE + 4.0;
    let buttons = 3.0 * (BUTTON + BUTTON_GAP) + (BUTTON - 2.0);
    #[allow(clippy::cast_precision_loss)]
    let sends = SEND_ROW * rows as f32;
    buttons_top + buttons + 6.0 + sends + 4.0
}

/// A section's spine and the `first` wide item after it, wrapped onto a row
/// together.
fn together(ui: &mut egui::Ui, first: f32, height: f32, add: impl FnOnce(&mut egui::Ui)) {
    ui.allocate_ui_with_layout(
        egui::vec2(SECTION_WIDTH + STRIP_GAP + first, height),
        egui::Layout::left_to_right(egui::Align::Min),
        |ui| {
            ui.spacing_mut().item_spacing.x = STRIP_GAP;
            add(ui);
        },
    );
}

/// Whose settings are open, from a strip's ⚙ (or the headphones).
#[derive(Clone, PartialEq)]
enum Settings {
    Bus(String),
    Source(String),
    Headphones,
}

fn settings_id() -> egui::Id {
    egui::Id::new("audio_strip_settings")
}

/// Open a strip's settings beside its button, or close them if they are
/// open.
fn toggle_settings(ctx: &egui::Context, which: Settings, at: egui::Pos2) {
    let open = ctx.memory(|m| m.data.get_temp::<(Settings, egui::Pos2)>(settings_id()));
    ctx.memory_mut(|m| {
        if open.is_some_and(|(w, _)| w == which) {
            m.data.remove::<(Settings, egui::Pos2)>(settings_id());
        } else {
            m.data.insert_temp(settings_id(), (which, at));
        }
    });
}

/// The settings window of one strip, as vMix opens an input's audio
/// settings: small, beside the strip, closed with its ×.
fn render_settings_window(ctx: &egui::Context, data: &UIData, actions: &mut UIActions) {
    let Some((which, at)) =
        ctx.memory(|m| m.data.get_temp::<(Settings, egui::Pos2)>(settings_id()))
    else {
        return;
    };
    let mix = &data.audio_mix;
    let title = match &which {
        Settings::Bus(uuid) => mix
            .buses
            .iter()
            .find(|b| &b.config.uuid == uuid)
            .map(|b| b.config.name.clone()),
        Settings::Source(uuid) => mix
            .sources
            .iter()
            .find(|s| &s.uuid == uuid)
            .map(|s| s.name.clone()),
        Settings::Headphones => Some("Headphones".to_string()),
    };
    // Its strip is gone: nothing to set.
    let Some(title) = title else {
        ctx.memory_mut(|m| m.data.remove::<(Settings, egui::Pos2)>(settings_id()));
        return;
    };
    let key = match &which {
        Settings::Bus(uuid) => format!("bus_{uuid}"),
        Settings::Source(uuid) => format!("source_{uuid}"),
        Settings::Headphones => "headphones".to_string(),
    };
    let view_id = egui::Id::new(("audio_settings_expanded", &key));
    let expanded = ctx.data(|data| data.get_temp::<bool>(view_id).unwrap_or(false));
    let category_id = egui::Id::new(("audio_settings_dynamics", &key));
    let mut dynamics = ctx.data(|data| data.get_temp::<bool>(category_id).unwrap_or(false));
    let bounds = ctx.content_rect();
    let width =
        (if expanded { 640.0_f32 } else { 280.0_f32 }).min((bounds.width() - 24.0).max(100.0));
    let position_id = egui::Id::new(("audio_settings_drag_position", &key, expanded));
    let pending_position = ctx.data_mut(|data| data.remove_temp::<egui::Pos2>(position_id));
    let mut open = true;
    let mut window = egui::Window::new(format!("{title} — Audio"))
        .id(egui::Id::new((
            "audio_strip_settings_window",
            &key,
            expanded,
        )))
        .default_pos(if expanded {
            bounds.center() - egui::vec2(width / 2.0, 180.0)
        } else {
            at + egui::vec2(6.0, 0.0)
        })
        .constrain_to(bounds)
        .default_width(width)
        .min_height(if expanded {
            300.0_f32.min(bounds.height() - 40.0).max(0.0)
        } else {
            0.0
        })
        .collapsible(false)
        .title_bar(false)
        .movable(false)
        .resizable(expanded);
    if let Some(position) = pending_position {
        window = window.current_pos(position);
    }
    let shown = window.show(ctx, |ui| {
        ui.set_min_width(width);
        let header = ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let close = ui.add_sized([28.0, 24.0], egui::Button::new("×"));
                close.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Button,
                        true,
                        "Close audio settings",
                    )
                });
                if close.on_hover_text("Close audio settings").clicked() {
                    open = false;
                }
                if settings_view_button(ui, expanded).clicked() {
                    ctx.data_mut(|data| data.insert_temp(view_id, !expanded));
                    ctx.request_repaint();
                }
                ui.add_sized(
                    [ui.available_width(), 24.0],
                    egui::Label::new(egui::RichText::new(format!("{title} — Audio")).strong())
                        .truncate()
                        .sense(egui::Sense::drag()),
                )
                .on_hover_text(&title)
                .on_hover_cursor(egui::CursorIcon::Grab)
                .drag_delta()
            })
            .inner
        });
        ui.separator();
        egui::ScrollArea::vertical()
            .id_salt(("audio_settings_content", &key, expanded))
            .max_height(
                ui.available_height()
                    .min((bounds.height() - 96.0).max(40.0))
                    .max(40.0),
            )
            .show(ui, |ui| {
                if expanded {
                    ui.horizontal_top(|ui| {
                        ui.vertical(|ui| {
                            ui.set_width(112.0);
                            ui.set_min_height(230.0_f32.min((bounds.height() - 100.0).max(0.0)));
                            if ui.selectable_label(!dynamics, "General").clicked() {
                                dynamics = false;
                            }
                            if which != Settings::Headphones
                                && ui.selectable_label(dynamics, "Processing").clicked()
                            {
                                dynamics = true;
                            }
                        });
                        ui.separator();
                        ui.vertical(|ui| {
                            ui.set_width(ui.available_width());
                            if dynamics && which != Settings::Headphones {
                                render_processing_settings(ui, &which, data, actions);
                            } else {
                                ui.heading("General settings");
                                ui.add_space(8.0);
                                render_strip_settings(ui, &which, data, actions);
                            }
                        });
                    });
                } else {
                    render_strip_settings(ui, &which, data, actions);
                }
            });
        header.inner
    });
    if let Some(shown) = shown {
        if let Some(delta) = shown.inner.filter(|delta| *delta != egui::Vec2::ZERO) {
            ctx.data_mut(|data| data.insert_temp(position_id, shown.response.rect.min + delta));
            ctx.request_repaint();
        }
    }
    ctx.data_mut(|data| data.insert_temp(category_id, dynamics));
    if !open {
        ctx.memory_mut(|m| m.data.remove::<(Settings, egui::Pos2)>(settings_id()));
    }
}

fn render_processing_settings(
    ui: &mut egui::Ui,
    which: &Settings,
    data: &UIData,
    actions: &mut UIActions,
) {
    match which {
        Settings::Source(uuid) => {
            if let Some(source) = data.audio_mix.sources.iter().find(|s| s.uuid == *uuid) {
                source_processing(ui, uuid, &source.dynamics, actions);
            }
        }
        Settings::Bus(uuid) => {
            if let Some(bus) = data.audio_mix.buses.iter().find(|b| b.config.uuid == *uuid) {
                // The buses removing its echo, by name.
                let cleaned: Vec<&str> = data
                    .audio_mix
                    .buses
                    .iter()
                    .filter(|b| b.config.echo_room.as_deref() == Some(uuid.as_str()) && !b.config.live)
                    .map(|b| b.config.name.as_str())
                    .collect();
                bus_processing(ui, uuid, bus, &cleaned, actions);
            }
        }
        Settings::Headphones => {}
    }
}

/// A source's processing: low cut → gate → EQ → leveler → compressor →
/// de-esser, before its fader.
fn source_processing(
    ui: &mut egui::Ui,
    uuid: &str,
    snapshot: &crate::audio_mix::DynamicsSnapshot,
    actions: &mut UIActions,
) {
    use crate::audio_mix::{CompressorConfig, LevelerConfig, LowCutConfig};
    ui.heading("Processing settings");
    ui.label(
        egui::RichText::new(
            "Low cut → gate → EQ → leveler → compressor → de-esser, before the fader. Pre-fader listen hears it.",
        )
        .small()
        .weak(),
    );
    let speech = ui.button("Speech preset").on_hover_text(
        "Low cut at 100 Hz, the leveler to −20 dB, gentle compression: a talk's microphone",
    );
    if speech.clicked() {
        actions.commands.push(EngineCommand::SetAudioSourceLowCut {
            uuid: uuid.to_string(),
            config: LowCutConfig::speech(),
        });
        actions.commands.push(EngineCommand::SetAudioSourceLeveler {
            uuid: uuid.to_string(),
            config: LevelerConfig::speech(),
        });
        actions
            .commands
            .push(EngineCommand::SetAudioSourceCompressor {
                uuid: uuid.to_string(),
                config: CompressorConfig::speech(),
            });
    }
    ui.separator();

    let mut low_cut = snapshot.low_cut.unwrap_or_default();
    let before = low_cut;
    ui.horizontal(|ui| {
        ui.checkbox(&mut low_cut.enabled, "Low cut");
        ui.add(
            egui::Slider::new(&mut low_cut.hz, 20.0..=400.0)
                .logarithmic(true)
                .suffix(" Hz"),
        );
        egui::ComboBox::from_id_salt(("low_cut_slope", uuid))
            .selected_text(format!("{} dB/oct", low_cut.slope_db))
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut low_cut.slope_db, 12, "12 dB/oct");
                ui.selectable_value(&mut low_cut.slope_db, 24, "24 dB/oct");
            });
    });
    if low_cut != before {
        actions.commands.push(EngineCommand::SetAudioSourceLowCut {
            uuid: uuid.to_string(),
            config: low_cut,
        });
    }
    ui.separator();

    let mut gate = snapshot.gate.unwrap_or_default();
    let before = gate;
    ui.horizontal(|ui| {
        ui.checkbox(&mut gate.enabled, "Gate")
            .on_hover_text("In a pause, the room turned down by its range (not cut off); it opens as the voice comes back");
        ui.label(
            egui::RichText::new(if snapshot.gate_reduction_db < 0.05 {
                "now 0.0 dB".to_string()
            } else {
                format!("now −{:.1} dB", snapshot.gate_reduction_db)
            })
                .small()
                .weak(),
        );
    });
    ui.add(
        egui::Slider::new(&mut gate.threshold_db, -80.0..=-10.0)
            .text("Opens above")
            .suffix(" dB"),
    )
    .on_hover_text("It closes once the sound stays 3 dB under this for its hold");
    ui.add(
        egui::Slider::new(&mut gate.range_db, 0.0..=30.0)
            .text("Down by")
            .suffix(" dB"),
    );
    ui.add(
        egui::Slider::new(&mut gate.hold_ms, 0.0..=500.0)
            .text("Hold")
            .suffix(" ms"),
    );
    ui.add(
        egui::Slider::new(&mut gate.release_ms, 10.0..=2000.0)
            .logarithmic(true)
            .text("Release")
            .suffix(" ms"),
    );
    if gate != before {
        actions.commands.push(EngineCommand::SetAudioSourceGate {
            uuid: uuid.to_string(),
            config: gate,
        });
    }
    ui.separator();

    let mut eq = snapshot.eq.unwrap_or_default();
    let before = eq;
    ui.checkbox(&mut eq.enabled, "EQ").on_hover_text(
        "A low shelf, two bells and a high shelf: the voice's tone, before its level is set",
    );
    for (i, band) in eq.bands.iter_mut().enumerate() {
        // Every band over the whole range its settings take: a narrower
        // slider would clamp a saved value as the panel opened, changing it
        // unasked.
        let (name, lowest, highest) = match i {
            0 => ("Low", 20.0, 20_000.0),
            3 => ("High", 20.0, 20_000.0),
            _ => (if i == 1 { "Bell 1" } else { "Bell 2" }, 20.0, 20_000.0),
        };
        ui.horizontal(|ui| {
            ui.checkbox(&mut band.enabled, name);
            ui.add(
                egui::Slider::new(&mut band.hz, lowest..=highest)
                    .logarithmic(true)
                    .suffix(" Hz"),
            );
            ui.add(egui::Slider::new(&mut band.gain_db, -18.0..=18.0).suffix(" dB"));
            if i == 1 || i == 2 {
                ui.add(
                    egui::Slider::new(&mut band.q, 0.3..=10.0)
                        .logarithmic(true)
                        .text("Q"),
                );
            }
        });
    }
    if eq != before {
        actions.commands.push(EngineCommand::SetAudioSourceEq {
            uuid: uuid.to_string(),
            config: eq,
        });
    }
    ui.separator();

    let mut leveler = snapshot.leveler.unwrap_or_default();
    let before = leveler;
    ui.horizontal(|ui| {
        ui.checkbox(&mut leveler.enabled, "Leveler");
        ui.label(
            egui::RichText::new(format!("now {:+.1} dB", snapshot.leveler_gain_db))
                .small()
                .weak(),
        );
    });
    ui.add(
        egui::Slider::new(&mut leveler.target_db, -40.0..=-6.0)
            .text("Target")
            .suffix(" dB"),
    );
    ui.add(
        egui::Slider::new(&mut leveler.max_boost_db, 0.0..=24.0)
            .text("Most boost")
            .suffix(" dB"),
    );
    ui.add(
        egui::Slider::new(&mut leveler.max_cut_db, 0.0..=24.0)
            .text("Most cut")
            .suffix(" dB"),
    );
    ui.add(
        egui::Slider::new(&mut leveler.speed_secs, 0.5..=20.0)
            .logarithmic(true)
            .text("Speed")
            .suffix(" s"),
    );
    ui.add(
        egui::Slider::new(&mut leveler.hold_below_db, -80.0..=-20.0)
            .text("Hold below")
            .suffix(" dB"),
    )
    .on_hover_text("Quieter than this is a pause or the room: the leveler holds still");
    if leveler != before {
        actions.commands.push(EngineCommand::SetAudioSourceLeveler {
            uuid: uuid.to_string(),
            config: leveler,
        });
    }
    ui.separator();

    let mut compressor = snapshot.config;
    if compressor_controls(ui, &mut compressor) {
        actions
            .commands
            .push(EngineCommand::SetAudioSourceCompressor {
                uuid: uuid.to_string(),
                config: compressor,
            });
    }
    ui.separator();

    let mut de_esser = snapshot.de_esser.unwrap_or_default();
    let before = de_esser;
    ui.horizontal(|ui| {
        ui.checkbox(&mut de_esser.enabled, "De-esser")
            .on_hover_text(
                "An \"s\" over its threshold turns the top down, the voice under it untouched",
            );
        ui.label(
            egui::RichText::new(format!(
                "band {:.0} dBFS, now −{:.1} dB",
                snapshot.de_esser_band_db.max(-99.0),
                snapshot.de_esser_reduction_db
            ))
            .small()
            .weak(),
        );
    });
    ui.add(
        egui::Slider::new(&mut de_esser.hz, 3_000.0..=10_000.0)
            .logarithmic(true)
            .text("Listens at")
            .suffix(" Hz"),
    );
    ui.add(
        egui::Slider::new(&mut de_esser.threshold_db, -60.0..=0.0)
            .text("Acts above")
            .suffix(" dB"),
    )
    .on_hover_text("Set it just under the band's level on an \"s\": \"band\" above shows it");
    ui.add(
        egui::Slider::new(&mut de_esser.range_db, 0.0..=20.0)
            .text("At most")
            .suffix(" dB"),
    );
    if de_esser != before {
        actions.commands.push(EngineCommand::SetAudioSourceDeEsser {
            uuid: uuid.to_string(),
            config: de_esser,
        });
    }
    ui.separator();
    processing_meters(ui, snapshot, None);
}

/// A bus's processing: compressor before its fader; limiter and loudness
/// meter after it.
fn bus_processing(
    ui: &mut egui::Ui,
    uuid: &str,
    bus: &crate::audio_mix::AudioBusSnapshot,
    echo_for: &[&str],
    actions: &mut UIActions,
) {
    let snapshot = &bus.dynamics;
    ui.heading("Processing settings");
    ui.label(
        egui::RichText::new("Compressor before the fader; the limiter and loudness after it.")
            .small()
            .weak(),
    );
    ui.separator();
    if bus.config.live && !echo_for.is_empty() {
        ui.label(
            egui::RichText::new(format!(
                "⚠ Live, and {} removes its echo: with this compressor on, or the limiter \
                 working often, the echo comes out less well",
                echo_for.join(", ")
            ))
            .small()
            .color(egui::Color32::from_rgb(230, 170, 60)),
        );
    }
    let mut compressor = bus.config.compressor;
    if compressor_controls(ui, &mut compressor) {
        actions.commands.push(EngineCommand::SetAudioBusCompressor {
            uuid: uuid.to_string(),
            config: compressor,
        });
    }
    ui.separator();

    let mut limiter = bus.config.limiter;
    let before = limiter;
    ui.horizontal(|ui| {
        ui.checkbox(&mut limiter.enabled, "Limiter");
        ui.label(
            egui::RichText::new(format!("{:.1} dB", snapshot.limiter_reduction_db))
                .small()
                .weak(),
        )
        .on_hover_text("How far it is turning down now");
    });
    ui.add(
        egui::Slider::new(&mut limiter.ceiling_db, -12.0..=0.0)
            .text("Ceiling")
            .suffix(" dBFS"),
    );
    ui.add(
        egui::Slider::new(&mut limiter.release_ms, 10.0..=1000.0)
            .logarithmic(true)
            .text("Release")
            .suffix(" ms"),
    );
    if limiter != before {
        actions.commands.push(EngineCommand::SetAudioBusLimiter {
            uuid: uuid.to_string(),
            config: limiter,
        });
    }
    ui.separator();

    if let Some(loudness) = snapshot.loudness {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Loudness").strong());
            if ui
                .button("Reset loudness")
                .on_hover_text("Start the integrated reading again, as a show starts")
                .clicked()
            {
                actions.commands.push(EngineCommand::ResetAudioLoudness {
                    uuid: uuid.to_string(),
                });
            }
        });
        let lufs = |v: f32| {
            if v <= -70.0 {
                "−∞".to_string()
            } else {
                format!("{v:.1}")
            }
        };
        egui::Grid::new(("loudness", uuid)).num_columns(2).show(ui, |ui| {
            ui.label("Momentary");
            ui.label(format!("{} LUFS", lufs(loudness.momentary_lufs)));
            ui.end_row();
            ui.label("Short-term");
            ui.label(format!("{} LUFS", lufs(loudness.short_term_lufs)));
            ui.end_row();
            ui.label("Integrated");
            ui.label(
                loudness
                    .integrated_lufs
                    .map_or_else(|| "—".to_string(), |v| format!("{} LUFS", lufs(v))),
            );
            ui.end_row();
        })
        .response
        .on_hover_text("ITU-R BS.1770 / EBU R 128. Streams usually aim at about −16 LUFS, broadcast at −23");
        ui.separator();
    }
    processing_meters(ui, snapshot, Some(snapshot.limiter_reduction_db));
}

/// A compressor's controls; whether anything changed.
fn compressor_controls(ui: &mut egui::Ui, config: &mut crate::audio_mix::CompressorConfig) -> bool {
    let before = *config;
    ui.horizontal(|ui| {
        ui.checkbox(&mut config.enabled, "Enable compressor");
        if ui.button("Reset compressor").clicked() {
            *config = crate::audio_mix::CompressorConfig::default();
        }
    });
    ui.add(
        egui::Slider::new(&mut config.threshold_db, -60.0..=0.0)
            .text("Threshold")
            .suffix(" dB"),
    );
    ui.add(
        egui::Slider::new(&mut config.ratio, 1.0..=20.0)
            .text("Ratio")
            .suffix(":1"),
    );
    ui.add(
        egui::Slider::new(&mut config.attack_ms, 0.1..=2000.0)
            .logarithmic(true)
            .text("Attack")
            .suffix(" ms"),
    );
    ui.add(
        egui::Slider::new(&mut config.release_ms, 1.0..=9000.0)
            .logarithmic(true)
            .text("Release")
            .suffix(" ms"),
    );
    ui.add(
        egui::Slider::new(&mut config.knee_db, 0.0..=18.0)
            .text("Knee")
            .suffix(" dB"),
    );
    ui.add(
        egui::Slider::new(&mut config.makeup_db, -12.0..=24.0)
            .text("Makeup")
            .suffix(" dB"),
    );
    *config != before
}

/// Pre and post FX peaks, the compressor's reduction and — on a bus — the
/// limiter's.
fn processing_meters(
    ui: &mut egui::Ui,
    snapshot: &crate::audio_mix::DynamicsSnapshot,
    limiter_db: Option<f32>,
) {
    ui.horizontal_top(|ui| {
        for (label, levels) in [("Pre FX", snapshot.pre_db), ("Post FX", snapshot.post_db)] {
            ui.vertical(|ui| {
                ui.set_width(100.0);
                ui.label(label);
                let (rect, _) = ui.allocate_exact_size(egui::vec2(54.0, 160.0), egui::Sense::hover());
                let _ = meter(ui, rect, levels, None, None);
                ui.label(
                    egui::RichText::new(format!("L {:+.1}  R {:+.1}", levels[0], levels[1])).small(),
                );
            });
        }
        ui.vertical(|ui| {
            ui.label("Compressor");
            ui.add(
                egui::ProgressBar::new((snapshot.reduction_db / 24.0).clamp(0.0, 1.0))
                    .desired_width(135.0)
                    .text(format!("{:.1} dB", snapshot.reduction_db)),
            );
            if let Some(limiter_db) = limiter_db {
                ui.label("Limiter");
                ui.add(
                    egui::ProgressBar::new((limiter_db / 12.0).clamp(0.0, 1.0))
                        .desired_width(135.0)
                        .text(format!("{limiter_db:.1} dB")),
                );
            }
        });
    })
    .response
    .on_hover_text("Pre/Post FX: stereo sample peaks, dBFS, before and after the processing. Reductions: how far each is turning down now.");
}

fn settings_view_button(ui: &mut egui::Ui, expanded: bool) -> egui::Response {
    let label = if expanded {
        "Compact audio settings"
    } else {
        "Expand audio settings"
    };
    let (rect, response) = ui.allocate_exact_size(egui::vec2(28.0, 24.0), egui::Sense::click());
    let visuals = ui.style().interact(&response);
    let painter = ui.painter();
    painter.rect_filled(rect, 3.0, visuals.bg_fill);
    let icon = egui::Rect::from_center_size(rect.center(), egui::vec2(12.0, 10.0));
    if expanded {
        painter.rect_stroke(
            icon.translate(egui::vec2(2.0, -2.0)),
            0.0,
            visuals.fg_stroke,
            egui::StrokeKind::Inside,
        );
        painter.rect_filled(icon.translate(egui::vec2(-2.0, 2.0)), 0.0, visuals.bg_fill);
        painter.rect_stroke(
            icon.translate(egui::vec2(-2.0, 2.0)),
            0.0,
            visuals.fg_stroke,
            egui::StrokeKind::Inside,
        );
    } else {
        painter.rect_stroke(icon, 0.0, visuals.fg_stroke, egui::StrokeKind::Inside);
        painter.line_segment(
            [
                icon.left_top() + egui::vec2(1.0, 2.0),
                icon.right_top() + egui::vec2(-1.0, 2.0),
            ],
            visuals.fg_stroke,
        );
    }
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
    response.on_hover_text(label)
}

fn render_strip_settings(
    ui: &mut egui::Ui,
    which: &Settings,
    data: &UIData,
    actions: &mut UIActions,
) {
    let mix = &data.audio_mix;
    match which {
        Settings::Bus(uuid) => {
            if let Some((i, bus)) = mix
                .buses
                .iter()
                .enumerate()
                .find(|(_, b)| &b.config.uuid == uuid)
            {
                bus_settings(ui, bus, i == 0, data, actions);
            }
        }
        Settings::Source(uuid) => {
            if let Some(source) = mix.sources.iter().find(|s| &s.uuid == uuid) {
                source_settings(ui, source, data, actions);
            }
        }
        Settings::Headphones => monitor_settings(ui, data, actions),
    }
}

fn next_bus_name(existing: usize) -> String {
    // After Master come A, B, C… as in vMix.
    let letter = char::from(b'A' + u8::try_from(existing.saturating_sub(1) % 26).unwrap_or(0));
    format!("Bus {letter}")
}

/// What a bus's send button says: M for the first bus (Master), else its
/// name without "Bus ", cut short.
fn bus_letter(name: &str, index: usize) -> String {
    if index == 0 {
        return "M".into();
    }
    let short = name.strip_prefix("Bus ").unwrap_or(name);
    short.chars().take(3).collect()
}

/// The blue spine naming a section, read from the bottom up.
/// The inputs' spine while their faders show `bus`'s sends: orange, saying
/// so; a click goes back to the main mix.
fn sends_label(ui: &mut egui::Ui, bus: &str, height: f32) {
    let text = format!("SENDS → {}", bus.to_uppercase());
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(SECTION_WIDTH, height), egui::Sense::click());
    let painter = ui.painter();
    painter.rect_filled(rect, 2.0, SENDS_ORANGE);
    let galley = painter.layout_no_wrap(
        text.clone(),
        egui::FontId::proportional(13.0),
        egui::Color32::WHITE,
    );
    let at = egui::pos2(
        rect.center().x - galley.size().y / 2.0,
        rect.center().y + galley.size().x / 2.0,
    );
    painter.add(
        egui::epaint::TextShape::new(at, galley, egui::Color32::WHITE)
            .with_angle(-std::f32::consts::FRAC_PI_2),
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &text));
    if response
        .on_hover_text(format!(
            "The faders move each input's level to {bus}, not its own — click to go back to the main mix"
        ))
        .clicked()
    {
        set_sends_on_faders(ui.ctx(), None);
    }
}

fn section_label(ui: &mut egui::Ui, text: &str, height: f32) {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(SECTION_WIDTH, height), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 2.0, SECTION_BLUE);
    let galley = painter.layout_no_wrap(
        text.to_string(),
        egui::FontId::proportional(13.0),
        egui::Color32::WHITE,
    );
    let at = egui::pos2(
        rect.center().x - galley.size().y / 2.0,
        rect.center().y + galley.size().x / 2.0,
    );
    painter.add(
        egui::epaint::TextShape::new(at, galley, egui::Color32::WHITE)
            .with_angle(-std::f32::consts::FRAC_PI_2),
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, text));
}

/// The parts of a strip, top to bottom and left to right.
struct StripLayout {
    header: egui::Rect,
    balance: Option<egui::Rect>,
    buttons: egui::Rect,
    fader: egui::Rect,
    meter: egui::Rect,
    footer: egui::Rect,
}

impl StripLayout {
    fn new(rect: egui::Rect, balance: bool, footer: f32) -> Self {
        let header = egui::Rect::from_min_size(rect.min, egui::vec2(rect.width(), HEADER));
        let mut top = header.bottom() + 4.0;
        let balance = balance.then(|| {
            let r = egui::Rect::from_min_size(
                egui::pos2(rect.left() + 8.0, top),
                egui::vec2(rect.width() - 16.0, BALANCE - 4.0),
            );
            top += BALANCE;
            r
        });
        let footer = egui::Rect::from_min_max(
            egui::pos2(rect.left() + 4.0, rect.bottom() - footer - 4.0),
            egui::pos2(rect.right() - 4.0, rect.bottom() - 4.0),
        );
        let body_bottom = footer.top() - 6.0;
        let buttons = egui::Rect::from_min_max(
            egui::pos2(rect.left() + 5.0, top + 4.0),
            egui::pos2(rect.left() + 5.0 + BUTTON, body_bottom),
        );
        let meter = egui::Rect::from_min_max(
            egui::pos2(rect.right() - 5.0 - METER_WIDTH, top + 4.0),
            egui::pos2(rect.right() - 5.0, body_bottom),
        );
        let fader = egui::Rect::from_min_max(
            egui::pos2(buttons.right() + 4.0, top + 4.0),
            egui::pos2(meter.left() - 3.0, body_bottom),
        );
        Self {
            header,
            balance,
            buttons,
            fader,
            meter,
            footer,
        }
    }

    /// The `i`th button of the column beside the fader.
    fn button(&self, i: usize) -> egui::Rect {
        let top = self.buttons.top() + i as f32 * (BUTTON + BUTTON_GAP);
        egui::Rect::from_min_size(
            egui::pos2(self.buttons.left(), top),
            egui::vec2(BUTTON, BUTTON - 2.0),
        )
    }
}

fn strip_rect(ui: &mut egui::Ui, height: f32) -> egui::Rect {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(STRIP_WIDTH, height), egui::Sense::hover());
    ui.painter().rect_filled(rect, 3.0, STRIP_BG);
    rect
}

/// The name bar across the top of a strip.
fn header(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    name: &str,
    fill: egui::Color32,
    id: egui::Id,
) -> egui::Response {
    let response = ui.interact(rect, id, egui::Sense::click());
    let painter = ui.painter();
    painter.rect_filled(rect, 2.0, fill);
    // Its beginning, cut short with "…": a long name centred and clipped
    // showed only its middle.
    let mut job = egui::text::LayoutJob::simple_singleline(
        name.to_string(),
        egui::FontId::proportional(13.0),
        egui::Color32::WHITE,
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width((rect.width() - 6.0).max(0.0));
    let galley = painter.layout_job(job);
    painter.with_clip_rect(rect.shrink(2.0)).galley(
        rect.center() - galley.size() / 2.0,
        galley,
        egui::Color32::WHITE,
    );
    let label = name.to_string();
    response.widget_info(move || egui::WidgetInfo::labeled(egui::WidgetType::Label, true, &label));
    response
}

// ── Output strips ───────────────────────────────────────────────────

fn bus_strip(
    ui: &mut egui::Ui,
    bus: &AudioBusSnapshot,
    master: bool,
    height: f32,
    data: &UIData,
    actions: &mut UIActions,
) {
    let cfg = &bus.config;
    let rect = strip_rect(ui, height);
    let footer = if master { KNOB_ROW } else { SEND_ROW };
    let layout = StripLayout::new(rect, false, footer);
    let id = egui::Id::new(("audio_bus_strip", &cfg.uuid));
    let fill = if master { MASTER_HEADER } else { HEADER_BG };
    let name = header(ui, layout.header, &cfg.name, fill, id.with("header"))
        .on_hover_text("Double-click to rename; right-click for more");
    if name.double_clicked() {
        super::rename::open_audio_bus(ui.ctx(), &cfg.uuid, &cfg.name);
    }
    name.context_menu(|ui| {
        if ui.button("Rename bus…").clicked() {
            super::rename::open_audio_bus(ui.ctx(), &cfg.uuid, &cfg.name);
            ui.close();
        }
        let flipped = sends_on_faders(ui.ctx()).as_deref() == Some(cfg.uuid.as_str());
        if ui
            .button(if flipped {
                "Faders back to the main mix"
            } else {
                "Sends on the faders"
            })
            .on_hover_text(format!(
                "The input faders move each input's level to {}",
                cfg.name
            ))
            .clicked()
        {
            set_sends_on_faders(ui.ctx(), (!flipped).then_some(cfg.uuid.as_str()));
            ui.close();
        }
        if !master && ui.button("Remove bus").clicked() {
            actions.commands.push(EngineCommand::RemoveAudioBus {
                uuid: cfg.uuid.clone(),
            });
            ui.close();
        }
    });

    let gear = icon_button(
        ui,
        layout.button(0),
        id.with("gear"),
        Icon::Gear,
        false,
        BUTTON_ON,
        &format!("Settings {}", cfg.name),
    )
    .on_hover_text(format!("{}: sound device and delay", cfg.name));
    if gear.clicked() {
        toggle_settings(
            ui.ctx(),
            Settings::Bus(cfg.uuid.clone()),
            gear.rect.right_top(),
        );
    }

    let on = !cfg.muted;
    if icon_button(
        ui,
        layout.button(1),
        id.with("on"),
        Icon::Speaker,
        on,
        BUTTON_ON,
        &format!("On {}", cfg.name),
    )
    .on_hover_text(if on {
        format!("{} is on — click to turn it off", cfg.name)
    } else {
        format!("{} is off — click to turn it on", cfg.name)
    })
    .clicked()
    {
        actions.commands.push(EngineCommand::SetAudioBusMute {
            uuid: cfg.uuid.clone(),
            muted: on,
        });
    }

    if let Some(db) = fader(ui, layout.fader, id.with("fader"), cfg.gain_db, &cfg.name) {
        actions.commands.push(EngineCommand::SetAudioBusGain {
            uuid: cfg.uuid.clone(),
            gain_db: db,
        });
    }
    if strip_meter(ui, layout.meter, bus.meter_db, bus.peak_db, &cfg.name) {
        actions.commands.push(EngineCommand::ResetAudioMeter {
            uuid: cfg.uuid.clone(),
            bus: true,
        });
    }

    if master {
        headphones(ui, layout.footer, data, actions);
    } else {
        let device = match (&cfg.device, bus.device_ok, &bus.device_note) {
            (None, _, _) => "no device".to_string(),
            (Some(d), Some(false), _) | (Some(d), _, Some(_)) => format!("⚠ {d}"),
            (Some(d), _, None) => d.clone(),
        };
        ui.painter().with_clip_rect(layout.footer).text(
            layout.footer.center(),
            egui::Align2::CENTER_CENTER,
            device,
            egui::FontId::proportional(10.0),
            egui::Color32::GRAY,
        );
        if let Some(note) = &bus.device_note {
            ui.interact(layout.footer, id.with("device_note"), egui::Sense::hover())
                .on_hover_text(note);
        }
    }
}

fn bus_settings(
    ui: &mut egui::Ui,
    bus: &AudioBusSnapshot,
    master: bool,
    data: &UIData,
    actions: &mut UIActions,
) {
    let cfg = &bus.config;
    ui.label(egui::RichText::new(&cfg.name).strong());
    if master {
        ui.label(
            egui::RichText::new("Recordings and streams take this bus unless set otherwise")
                .small()
                .weak(),
        );
    }
    ui.horizontal(|ui| {
        ui.label("Plays on:");
        if let Some((device, first_channel)) = device_picker(
            ui,
            &format!("bus_device_{}", cfg.uuid),
            cfg.device.as_deref(),
            cfg.first_channel,
            bus.device_ok,
            bus.device_note.as_deref(),
            data,
        ) {
            actions.commands.push(EngineCommand::SetAudioBusDevice {
                uuid: cfg.uuid.clone(),
                device,
                first_channel,
            });
        }
    });
    nida_audio_note(ui, cfg.device.as_deref(), data, actions);
    live_setting(ui, bus, actions);
    let mut pre_fader = cfg.pre_fader;
    if ui
        .checkbox(&mut pre_fader, "Monitor mix (before the faders)")
        .on_hover_text(
            "Sources reach this bus before their faders, each at its send's level: \
             riding a fader for the room leaves this mix as it is. Their On, Audio Auto \
             and fades still count — turn Audio Auto off for a stage microphone.",
        )
        .changed()
    {
        actions.commands.push(EngineCommand::SetAudioBusPreFader {
            uuid: cfg.uuid.clone(),
            pre_fader,
        });
    }
    echo_setting(ui, bus, data, actions);
    insert_setting(ui, bus, data, actions);
    ui.horizontal(|ui| {
        ui.label("Delay:");
        egui::ComboBox::from_id_salt(format!("bus_delay_{}", cfg.uuid))
            .selected_text(format!("{} ms", cfg.delay_ms))
            .width(80.0)
            .show_ui(ui, |ui| {
                for ms in DELAYS_MS {
                    let current = (cfg.delay_ms - ms).abs() < 0.5;
                    if ui.selectable_label(current, format!("{ms} ms")).clicked() && !current {
                        actions.commands.push(EngineCommand::SetAudioBusDelay {
                            uuid: cfg.uuid.clone(),
                            delay_ms: ms,
                        });
                    }
                }
            })
            .response
            .on_hover_text("Hold the sound back to match a picture that arrives late");
    });
    ui.horizontal(|ui| {
        ui.label("Level:");
        if let Some(db) = level_field(ui, cfg.gain_db) {
            actions.commands.push(EngineCommand::SetAudioBusGain {
                uuid: cfg.uuid.clone(),
                gain_db: db,
            });
        }
    });
    if !master {
        ui.separator();
        if ui.button("Remove bus").clicked() {
            actions.commands.push(EngineCommand::RemoveAudioBus {
                uuid: cfg.uuid.clone(),
            });
        }
    }
}

/// A bus's echo removal, for a call's: its microphones without what the
/// room's speakers play. Then how each microphone sent to it is doing.
fn echo_setting(ui: &mut egui::Ui, bus: &AudioBusSnapshot, data: &UIData, actions: &mut UIActions) {
    let cfg = &bus.config;
    let mix = &data.audio_mix;
    let room = cfg
        .echo_room
        .as_deref()
        .and_then(|r| mix.buses.iter().find(|b| b.config.uuid == r));
    ui.horizontal(|ui| {
        ui.label("Remove the echo of:");
        ui.add_enabled_ui(!cfg.live, |ui| {
            egui::ComboBox::from_id_salt(format!("bus_echo_{}", cfg.uuid))
                .selected_text(room.map_or("Off", |b| b.config.name.as_str()))
                .width(110.0)
                .show_ui(ui, |ui| {
                    if ui.selectable_label(room.is_none(), "Off").clicked() && cfg.echo_room.is_some() {
                        actions.commands.push(EngineCommand::SetAudioBusEchoRoom {
                            uuid: cfg.uuid.clone(),
                            room: None,
                        });
                    }
                    for other in mix.buses.iter().filter(|b| b.config.uuid != cfg.uuid) {
                        let current = cfg.echo_room.as_deref() == Some(other.config.uuid.as_str());
                        if ui.selectable_label(current, &other.config.name).clicked() && !current {
                            actions.commands.push(EngineCommand::SetAudioBusEchoRoom {
                                uuid: cfg.uuid.clone(),
                                room: Some(other.config.uuid.clone()),
                            });
                        }
                    }
                })
                .response
                .on_hover_text(
                    "For a call's bus, with the room on speakers: the microphones sent here \
                     arrive with what the chosen bus plays taken out (the call, clips, other \
                     apps; not the microphones), so the guest does not hear themselves come \
                     back. Choose the bus the room's speakers play. Every other bus gets the \
                     microphones as they are.\n\nA voice is taken out best (40-55 dB). Steady \
                     sound (music, hum, a video's background) much less, about 20 dB, and \
                     stereo music less than mono.",
                );
        })
        .response
        .on_disabled_hover_text("Not on a live bus: its device mixes its microphones itself");
    });
    let Some(room) = room.filter(|_| !cfg.live) else {
        return;
    };
    if room.config.live && room.config.compressor.enabled {
        ui.label(
            egui::RichText::new(format!(
                "⚠ {} plays live with its compressor on: the echo comes out less well",
                room.config.name
            ))
            .small()
            .color(egui::Color32::from_rgb(230, 170, 60)),
        )
        .on_hover_text(
            "A live bus compresses and limits inside its device, its microphones there sooner \
             than the mix hears them: the echo removal follows the mix's compressor and limiter, \
             not the device's. A limiter that only now and then catches a peak does little harm.",
        );
    }
    let mics: Vec<_> = mix
        .sources
        .iter()
        .filter(|s| s.sends.contains(&cfg.uuid))
        .filter_map(|s| Some((s, s.echo.iter().find(|e| e.room == room.config.uuid)?)))
        .collect();
    if mics.is_empty() {
        ui.label(
            egui::RichText::new("No microphone sent here yet")
                .small()
                .weak(),
        );
    }
    for (source, echo) in mics {
        let how = match (echo.removed_db, echo.delay_ms) {
            (Some(db), Some(ms)) if db >= 1.0 => {
                format!("{}: {db:.0} dB of the echo out, {ms} ms behind", source.name)
            }
            _ => format!("{}: listening for {}", source.name, room.config.name),
        };
        ui.label(egui::RichText::new(how).small().weak());
    }
}

/// A bus's Audio Unit insert: which effect, bypassed or not, and how it
/// runs.
fn insert_setting(
    ui: &mut egui::Ui,
    bus: &AudioBusSnapshot,
    data: &UIData,
    actions: &mut UIActions,
) {
    let cfg = &bus.config;
    ui.horizontal(|ui| {
        ui.label("Effect:");
        let set = |component: Option<String>| EngineCommand::SetAudioBusInsert {
            uuid: cfg.uuid.clone(),
            component,
        };
        egui::ComboBox::from_id_salt(format!("bus_insert_{}", cfg.uuid))
            .selected_text(cfg.insert.as_ref().map_or("None", |i| i.name.as_str()))
            .width(170.0)
            .show_ui(ui, |ui| {
                if ui.selectable_label(cfg.insert.is_none(), "None").clicked() && cfg.insert.is_some() {
                    actions.commands.push(set(None));
                }
                for effect in data.audio_mix.effects.iter() {
                    let on = cfg.insert.as_ref().is_some_and(|i| i.component == effect.component);
                    let label = format!("{} — {}", effect.manufacturer, effect.name);
                    if ui.selectable_label(on, label).clicked() && !on {
                        actions.commands.push(set(Some(effect.component.clone())));
                    }
                }
            })
            .response
            .on_hover_text(
                "An Audio Unit effect first in the bus's processing, before its compressor and \
                 limiter. The bus plays 20 ms later with one.",
            );
        let Some(insert) = &cfg.insert else {
            return;
        };
        let mut bypass = insert.bypass;
        if ui
            .checkbox(&mut bypass, "Bypass")
            .on_hover_text("It still runs; the bus is heard without it")
            .changed()
        {
            actions.commands.push(EngineCommand::SetAudioBusInsertBypass {
                uuid: cfg.uuid.clone(),
                bypass,
            });
        }
        let Some(status) = &bus.insert_status else {
            return;
        };
        if matches!(status.state.as_str(), "playing" | "bypassed")
            && ui
                .button("Open")
                .on_hover_text("Its own window, to set it: saved with the show")
                .clicked()
        {
            actions.commands.push(EngineCommand::OpenAudioBusInsert {
                uuid: cfg.uuid.clone(),
            });
        }
        match status.state.as_str() {
            "playing" => {
                ui.label(egui::RichText::new("● on").small().color(egui::Color32::from_rgb(80, 200, 120)));
            }
            "loading" => {
                ui.label(egui::RichText::new("loading…").small().weak());
            }
            "failed" => {
                ui.label("⚠").on_hover_text(format!(
                    "Heard without it: {}",
                    status.why.as_deref().unwrap_or("it failed")
                ));
            }
            _ => {}
        }
        ui.label(egui::RichText::new(format!("+{:.0} ms", status.latency_ms)).small().weak())
            .on_hover_text(
                "The bus plays this much later with it: 20 ms of handoff to its own thread and the \
                 plug-in's own delay. Count it in the bus's Delay to line sound up with the picture.",
            );
        if status.late_blocks > 0 {
            ui.label(egui::RichText::new(format!("late ×{}", status.late_blocks)).small().weak())
                .on_hover_text("Blocks heard without it because it was not done in time");
        }
    });
}

/// A bus's Live switch and buffer: for the room's speakers and monitors,
/// its mics within about 7 ms.
fn live_setting(ui: &mut egui::Ui, bus: &AudioBusSnapshot, actions: &mut UIActions) {
    let cfg = &bus.config;
    ui.horizontal(|ui| {
        let mut live = cfg.live;
        let switch = ui
            .add_enabled(
                cfg.device.is_some() || cfg.live,
                egui::Checkbox::new(&mut live, "Live"),
            )
            .on_hover_text(
                "For the room's speakers and monitors: the mics on this bus's own sound \
                 device are mixed inside that device, about 7 ms from mic to speakers. The \
                 rest of the bus comes at the usual delay (about 50 ms).",
            )
            .on_disabled_hover_text("Choose the sound device it plays on first");
        if switch.changed() {
            actions.commands.push(EngineCommand::SetAudioBusLive {
                uuid: cfg.uuid.clone(),
                live,
                frames: None,
            });
        }
        if !cfg.live {
            return;
        }
        let frames = cfg.live_frames.unwrap_or(64);
        let label = |f: u32| format!("{f} ({:.1} ms)", f64::from(f) * 1000.0 / 48_000.0);
        egui::ComboBox::from_id_salt(format!("bus_live_frames_{}", cfg.uuid))
            .selected_text(label(frames))
            .width(96.0)
            .show_ui(ui, |ui| {
                for f in crate::audio_mix::LIVE_FRAMES {
                    if ui.selectable_label(f == frames, label(f)).clicked() && f != frames {
                        actions.commands.push(EngineCommand::SetAudioBusLive {
                            uuid: cfg.uuid.clone(),
                            live: true,
                            frames: Some(f),
                        });
                    }
                }
            })
            .response
            .on_hover_text(
                "The device's buffer, frames a call: smaller is sooner, and asks more of the Mac",
            );
        match bus.live {
            Some(true) => {
                ui.label(
                    egui::RichText::new("● live")
                        .small()
                        .color(egui::Color32::from_rgb(80, 200, 120)),
                );
            }
            _ => {
                ui.label(egui::RichText::new("not live").small().weak())
                    .on_hover_text(bus.device_note.as_deref().unwrap_or("Not playing live yet"));
            }
        }
    });
}

/// The operator's headphones under Master: the icon opens where they play
/// and what they hear; the knob is their level.
fn headphones(ui: &mut egui::Ui, rect: egui::Rect, data: &UIData, actions: &mut UIActions) {
    let monitor = &data.audio_mix.monitor;
    let icon_rect = egui::Rect::from_min_size(
        egui::pos2(rect.left() + 4.0, rect.center().y - 13.0),
        egui::vec2(BUTTON, 26.0),
    );
    let soloing = monitor.soloing;
    let icon = icon_button(
        ui,
        icon_rect,
        egui::Id::new("audio_headphones"),
        Icon::Headphones,
        soloing,
        SOLO_ON,
        "Headphones",
    )
    .on_hover_text(if soloing {
        "Headphones: hearing the soloed inputs (S)"
    } else {
        "Headphones: where they play and what they hear"
    });
    if icon.clicked() {
        toggle_settings(ui.ctx(), Settings::Headphones, icon.rect.right_top());
    }

    let knob_rect = egui::Rect::from_center_size(
        egui::pos2(rect.right() - 24.0, rect.center().y),
        egui::vec2(34.0, 34.0),
    );
    if let Some(db) = knob(
        ui,
        knob_rect,
        egui::Id::new("audio_headphones_level"),
        monitor.config.gain_db,
        "Headphones level",
    ) {
        actions
            .commands
            .push(EngineCommand::SetAudioMonitorGain { gain_db: db });
    }
}

fn monitor_settings(ui: &mut egui::Ui, data: &UIData, actions: &mut UIActions) {
    let monitor = &data.audio_mix.monitor;
    let cfg = &monitor.config;
    ui.label(egui::RichText::new("Headphones").strong());
    ui.label(
        egui::RichText::new("For the operator only: nothing here reaches a bus")
            .small()
            .weak(),
    );
    ui.horizontal(|ui| {
        ui.label("Plays on:");
        if let Some((device, first_channel)) = device_picker(
            ui,
            "monitor_device",
            cfg.device.as_deref(),
            cfg.first_channel,
            monitor.device_ok,
            monitor.device_note.as_deref(),
            data,
        ) {
            actions.commands.push(EngineCommand::SetAudioMonitorDevice {
                device,
                first_channel,
            });
        }
    });
    if monitor.soloing {
        ui.label(
            egui::RichText::new(" hearing the soloed inputs ")
                .strong()
                .color(egui::Color32::BLACK)
                .background_color(SOLO_ON),
        );
        return;
    }
    ui.horizontal(|ui| {
        ui.label("Listen to:");
        let listening = cfg
            .listen
            .as_ref()
            .and_then(|u| data.audio_mix.buses.iter().find(|b| &b.config.uuid == u))
            .or_else(|| data.audio_mix.buses.first())
            .map_or("—".to_string(), |b| b.config.name.clone());
        egui::ComboBox::from_id_salt("monitor_listen")
            .selected_text(listening)
            .width(110.0)
            .show_ui(ui, |ui| {
                for (i, bus) in data.audio_mix.buses.iter().enumerate() {
                    let on = cfg.listen.as_deref() == Some(bus.config.uuid.as_str())
                        || (cfg.listen.is_none() && i == 0);
                    if ui.selectable_label(on, &bus.config.name).clicked() && !on {
                        actions.commands.push(EngineCommand::SetAudioMonitorListen {
                            bus_uuid: Some(bus.config.uuid.clone()),
                        });
                    }
                }
            })
            .response
            .on_hover_text("The bus heard when nothing is soloed");
    });
}

// ── Input strips ────────────────────────────────────────────────────

fn input_strip(
    ui: &mut egui::Ui,
    source: &AudioSourceSnapshot,
    height: f32,
    flip: Option<&AudioBusSnapshot>,
    data: &UIData,
    actions: &mut UIActions,
) {
    let buses = &data.audio_mix.buses;
    let rows = buses.len().div_ceil(SENDS_PER_ROW).max(1);
    let rect = strip_rect(ui, height);
    let layout = StripLayout::new(rect, true, SEND_ROW * rows as f32);
    let id = egui::Id::new(("audio_source_strip", &source.uuid));
    let name = &source.name;
    let fill = if source.on_air > 0.0 {
        ON_AIR_HEADER
    } else {
        HEADER_BG
    };
    let clip_deck = match &source.kind {
        AudioSourceKind::Clip { deck_uuid } => Some(deck_uuid.as_str()),
        AudioSourceKind::Live { .. } | AudioSourceKind::Input { .. } => None,
    };
    // A clip or a playlist plays and stops from the left of its name: what
    // plays is seen, and stopped, in the mixer. Stopped, its sound fades out
    // first, as the Stop's right-click sets.
    let playing = clip_deck.and_then(|deck| {
        let deck = data
            .channels
            .iter()
            .flat_map(|c| &c.decks)
            .find(|d| d.uuid == deck)?;
        match (&deck.playlist, &deck.video_playback) {
            (Some(list), _) => Some((list.playing, true)),
            (None, Some(vp)) => Some((vp.playing, false)),
            (None, None) => None,
        }
    });
    let mut name_rect = layout.header;
    if let (Some((playing, playlist)), Some(deck)) = (playing, clip_deck) {
        let play = egui::Rect::from_min_size(layout.header.min, egui::vec2(HEADER, HEADER));
        name_rect.set_left(play.right());
        let (glyph, hover, name) = match (playing, playlist) {
            (true, false) => (
                "⏸",
                super::transport::stop_hover(data, deck, "Pause"),
                "Pause the clip",
            ),
            (true, true) => (
                "■",
                super::transport::stop_hover(data, deck, "Stop"),
                "Stop the playlist",
            ),
            (false, false) => ("▶", "Play the clip".to_string(), "Play the clip"),
            (false, true) => ("▶", "Play the playlist".to_string(), "Play the playlist"),
        };
        let response = ui.interact(play, id.with("play"), egui::Sense::click());
        let back = if playing && super::transport::stopping(data, deck) {
            super::transport::FADING_AMBER
        } else if playing {
            super::transport::PLAYING_GREEN
        } else if response.hovered() {
            egui::Color32::from_gray(60)
        } else {
            egui::Color32::from_gray(40)
        };
        ui.painter().rect_filled(play.shrink(1.0), 2.0, back);
        ui.painter().text(
            play.center(),
            egui::Align2::CENTER_CENTER,
            glyph,
            egui::FontId::proportional(12.0),
            egui::Color32::WHITE,
        );
        response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, name));
        let response = response.on_hover_text(hover);
        if playing {
            if response.clicked() {
                super::transport::stop(actions, deck);
            }
            super::transport::stop_menu(&response, data, actions);
        } else if response.clicked() {
            actions.commands.push(if playlist {
                EngineCommand::SetPlaylistPlaying {
                    deck_uuid: deck.to_string(),
                    playing: true,
                }
            } else {
                EngineCommand::VideoTogglePlay {
                    deck_uuid: deck.to_string(),
                }
            });
        }
    }
    // A clip's, an NDI source's or a camera's: its input's number first, as
    // the input's tile has it.
    let number = source_deck(source).and_then(|deck| {
        data.channels
            .iter()
            .find(|c| c.decks.iter().any(|d| d.uuid == deck))
            .map(super::super::ChannelUIInfo::number)
    });
    let title_text = number.map_or_else(|| name.clone(), |n| format!("{n}  {name}"));
    let title = header(ui, name_rect, &title_text, fill, id.with("header"))
        .on_hover_text(describe(source, data));
    // A clip, an NDI source's sound or a camera's: switched with its picture.
    let follows_a_picture = clip_deck.is_some()
        || matches!(
            &source.kind,
            AudioSourceKind::Live { .. } | AudioSourceKind::Input { deck: Some(_), .. }
        );
    if title.double_clicked() {
        if let Some(deck) = clip_deck {
            super::channel_settings::open_layer_playback(ui.ctx(), deck);
        }
    }
    if matches!(&source.kind, AudioSourceKind::Input { .. }) {
        title.context_menu(|ui| {
            if ui.button("Remove input").clicked() {
                actions.commands.push(EngineCommand::RemoveAudioInput {
                    uuid: source.uuid.clone(),
                });
                ui.close();
            }
        });
    }
    if !source.live {
        ui.painter().text(
            layout.header.center_bottom() + egui::vec2(0.0, 2.0),
            egui::Align2::CENTER_TOP,
            missing(source),
            egui::FontId::proportional(10.0),
            egui::Color32::from_rgb(230, 150, 60),
        );
    }

    if let Some(r) = layout.balance {
        if let Some(b) = balance(ui, r, id.with("balance"), source.balance, name) {
            actions.commands.push(EngineCommand::SetAudioBalance {
                uuid: source.uuid.clone(),
                balance: b,
            });
        }
    }

    let gear = icon_button(
        ui,
        layout.button(0),
        id.with("gear"),
        Icon::Gear,
        false,
        BUTTON_ON,
        &format!("Settings {name}"),
    )
    .on_hover_text(format!("{name}: level, balance, Audio Auto, buses"));
    if gear.clicked() {
        toggle_settings(
            ui.ctx(),
            Settings::Source(source.uuid.clone()),
            gear.rect.right_top(),
        );
    }

    if icon_button(
        ui,
        layout.button(1),
        id.with("solo"),
        Icon::Text("S"),
        source.solo,
        SOLO_ON,
        &format!("Solo {name}"),
    )
    .on_hover_text(if source.solo {
        format!("Hearing {name} on the headphones — click to stop")
    } else {
        format!("Hear {name} on the headphones only, before its fader — even off")
    })
    .clicked()
    {
        actions.commands.push(EngineCommand::SetAudioSolo {
            uuid: source.uuid.clone(),
            solo: !source.solo,
        });
    }

    let auto_rect = layout.button(2);
    if follows_a_picture {
        if icon_button(
            ui,
            auto_rect,
            id.with("auto"),
            Icon::Arrows,
            source.auto,
            BUTTON_ON,
            &format!("Audio Auto {name}"),
        )
        .on_hover_text(if source.auto {
            format!(
                "Audio Auto: {name} comes on as it goes on air and goes off as it leaves — \
                 click to switch it by hand only"
            )
        } else {
            format!("Audio Auto is off: click to switch {name} on and off with its picture")
        })
        .clicked()
        {
            actions.commands.push(EngineCommand::SetAudioAuto {
                uuid: source.uuid.clone(),
                auto: !source.auto,
            });
        }
    } else {
        let painter = ui.painter();
        painter.rect_filled(auto_rect, 3.0, BUTTON_BG.gamma_multiply(0.5));
        paint_icon(painter, auto_rect, Icon::Arrows, false, true);
    }

    let on = !source.muted;
    if icon_button(
        ui,
        layout.button(3),
        id.with("on"),
        Icon::Speaker,
        on,
        BUTTON_ON,
        &format!("On {name}"),
    )
    .on_hover_text(match (on, flip) {
        (true, None) => format!("{name} is on — click to turn it off"),
        (false, None) => format!("{name} is off — click to turn it on"),
        (true, Some(_)) => format!("{name} is on — click to turn it off, on every bus"),
        (false, Some(_)) => format!("{name} is off on every bus — click to turn it on"),
    })
    .clicked()
    {
        actions.commands.push(EngineCommand::SetAudioSourceMute {
            uuid: source.uuid.clone(),
            muted: on,
        });
    }

    if let Some(bus) = flip {
        send_fader(
            ui,
            layout.fader,
            id.with("send_fader"),
            source,
            bus,
            actions,
        );
    } else if let Some(db) = fader(ui, layout.fader, id.with("fader"), source.gain_db, name) {
        actions.commands.push(EngineCommand::SetAudioSourceGain {
            uuid: source.uuid.clone(),
            gain_db: db,
        });
    }
    let quiet = unheard(source, &data.audio_mix.buses).map(|why| Quiet {
        levels: source.signal_db,
        colour: why.colour(),
        why: why.said(),
    });
    let response = meter(
        ui,
        layout.meter,
        source.meter_db,
        Some(source.peak_db),
        quiet.as_ref(),
    );
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, true, format!("Reset peak {name}"))
    });
    let response = if let Some(bus) = flip {
        // Sends on the faders: this meter is still the input's own level,
        // after its fader — not its send to the bus.
        ui.painter().text(
            egui::pos2(layout.meter.center().x, layout.meter.top() + 2.0),
            egui::Align2::CENTER_TOP,
            "in",
            egui::FontId::proportional(8.0),
            SENDS_ORANGE,
        );
        response.on_hover_text(match &quiet {
            Some(q) => format!(
                "{name}'s own level before its fader ({}) — not its send to {}",
                q.why, bus.config.name
            ),
            None => format!(
                "{name}'s own level, after its fader — not its send to {}",
                bus.config.name
            ),
        })
    } else {
        response
    };
    if response.clicked() {
        actions.commands.push(EngineCommand::ResetAudioMeter {
            uuid: source.uuid.clone(),
            bus: false,
        });
    }
    sends(ui, layout.footer, source, data, actions);
}

/// The layer a source's sound comes with, if any.
fn source_deck(source: &AudioSourceSnapshot) -> Option<&str> {
    match &source.kind {
        AudioSourceKind::Clip { deck_uuid } | AudioSourceKind::Live { deck_uuid, .. } => {
            Some(deck_uuid)
        }
        AudioSourceKind::Input { deck, .. } => deck.as_deref(),
    }
}

/// What a strip says while its source is not there: an app's sound is there
/// while the app runs and its sound can be taken, a device while it is
/// plugged in.
fn missing(source: &AudioSourceSnapshot) -> &'static str {
    match (&source.kind, &source.refused) {
        (AudioSourceKind::Input { app: Some(_), .. }, Some(_)) => "not taken",
        (AudioSourceKind::Input { app: Some(_), .. }, None) => "not running",
        _ => "not connected",
    }
}

/// What a source is, for its name's tooltip.
fn describe(source: &AudioSourceSnapshot, data: &UIData) -> String {
    match &source.kind {
        AudioSourceKind::Clip { deck_uuid } => {
            let channel = data
                .channels
                .iter()
                .find(|c| c.decks.iter().any(|d| &d.uuid == deck_uuid))
                .map_or_else(String::new, |c| format!(" on {}", c.name));
            format!("{}{channel} — double-click for its settings", source.name)
        }
        AudioSourceKind::Live { deck_uuid, also } => {
            let of = |deck: &String| {
                data.channels
                    .iter()
                    .find(|c| c.decks.iter().any(|d| &d.uuid == deck))
            };
            let own = of(deck_uuid);
            let channel = own.map_or_else(String::new, |c| format!(" on {}", c.name));
            // The other inputs showing the source, each said once — told
            // apart by what they are, not by what they are called.
            let mut others: Vec<(&str, &str)> = Vec::new();
            for input in also.iter().filter_map(of) {
                let another = own.is_none_or(|own| own.uuid != input.uuid);
                if another && !others.iter().any(|(uuid, _)| *uuid == input.uuid) {
                    others.push((&input.uuid, &input.name));
                }
            }
            let shared = if also.is_empty() {
                String::new()
            } else if others.is_empty() {
                " — one strip for every layer showing it".to_string()
            } else {
                let names: Vec<&str> = others.iter().map(|(_, name)| *name).collect();
                format!(
                    " — one strip for it, also shown on {}: with Audio Auto it is on \
                     while any of them is on air where its Audio Auto looks",
                    names.join(", ")
                )
            };
            format!(
                "{}{channel}: the sound that comes with its picture{shared}",
                source.name
            )
        }
        AudioSourceKind::Input { app: Some(app), .. } => {
            let why = source
                .refused
                .as_ref()
                .map_or_else(String::new, |why| format!(" — not taken: {why}"));
            format!(
                "{}: the sound of the app {app}, taken straight from it while it runs{why}",
                source.name
            )
        }
        AudioSourceKind::Input {
            device,
            left,
            right,
            ..
        } if left == right => format!("{device}, input {} (mono)", left + 1),
        AudioSourceKind::Input {
            device,
            left,
            right,
            ..
        } => format!("{device}, inputs {}-{}", left + 1, right + 1),
    }
}

/// A button per bus, lettered, lit where the source is sent.
fn sends(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    source: &AudioSourceSnapshot,
    data: &UIData,
    actions: &mut UIActions,
) {
    let buses = &data.audio_mix.buses;
    let width = (rect.width() - 4.0 * (SENDS_PER_ROW as f32 - 1.0)) / SENDS_PER_ROW as f32;
    for (i, bus) in buses.iter().enumerate() {
        let (row, col) = (i / SENDS_PER_ROW, i % SENDS_PER_ROW);
        let r = egui::Rect::from_min_size(
            egui::pos2(
                rect.left() + col as f32 * (width + 4.0),
                rect.top() + row as f32 * SEND_ROW,
            ),
            egui::vec2(width, SEND_ROW - 3.0),
        );
        let on = source.sends.contains(&bus.config.uuid);
        let letter = bus_letter(&bus.config.name, i);
        let response = icon_button(
            ui,
            r,
            egui::Id::new(("audio_send", &source.uuid, &bus.config.uuid)),
            Icon::Text(&letter),
            on,
            BUTTON_ON,
            &format!("Send {} to {}", source.name, bus.config.name),
        )
        .on_hover_text(if on {
            format!("Sent to {} — click to stop", bus.config.name)
        } else {
            format!("Send to {}", bus.config.name)
        });
        if response.clicked() {
            actions.commands.push(EngineCommand::SetAudioSend {
                uuid: source.uuid.clone(),
                bus_uuid: bus.config.uuid.clone(),
                on: !on,
            });
        }
    }
}

/// A source's sends: each bus, on or off, its level and where it takes the
/// source — a monitor mix's before the fader, so the room's fader leaves the
/// stage alone.
fn send_settings(
    ui: &mut egui::Ui,
    source: &AudioSourceSnapshot,
    data: &UIData,
    actions: &mut UIActions,
) {
    let buses = &data.audio_mix.buses;
    if buses.is_empty() {
        return;
    }
    ui.separator();
    ui.label("Sends:");
    egui::Grid::new(format!("sends_{}", source.uuid))
        .num_columns(3)
        .show(ui, |ui| {
            for bus in buses {
                let cfg = &bus.config;
                let send = source
                    .send_settings
                    .get(&cfg.uuid)
                    .copied()
                    .unwrap_or_default();
                let mut on = source.sends.contains(&cfg.uuid);
                let was_on = on;
                ui.checkbox(&mut on, &cfg.name);
                let mut db = send.gain_db;
                let level = ui
                    .add(
                        egui::Slider::new(&mut db, -96.0..=10.0)
                            .custom_formatter(|v, _| {
                                if v <= -96.0 {
                                    "off".to_string()
                                } else {
                                    format!("{v:.1} dB")
                                }
                            })
                            .clamping(egui::SliderClamping::Edits),
                    )
                    .on_hover_text(format!("{}'s level in {}", source.name, cfg.name));
                let mut mode = send.mode;
                let point = |pre| if pre { "before fader" } else { "after fader" };
                egui::ComboBox::from_id_salt(format!("send_mode_{}_{}", source.uuid, cfg.uuid))
                    .selected_text(match mode {
                        SendMode::Inherit => format!("as bus ({})", point(cfg.pre_fader)),
                        SendMode::Pre => point(true).to_string(),
                        SendMode::Post => point(false).to_string(),
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut mode,
                            SendMode::Inherit,
                            format!("as bus ({})", point(cfg.pre_fader)),
                        );
                        ui.selectable_value(&mut mode, SendMode::Pre, point(true));
                        ui.selectable_value(&mut mode, SendMode::Post, point(false));
                    });
                ui.end_row();
                if on != was_on || level.changed() || mode != send.mode {
                    actions.commands.push(EngineCommand::SetAudioSendSettings {
                        uuid: source.uuid.clone(),
                        bus_uuid: cfg.uuid.clone(),
                        on: (on != was_on).then_some(on),
                        // To a tenth of a dB, as the level reads.
                        gain_db: level.changed().then_some((db * 10.0).round() / 10.0),
                        mode: (mode != send.mode).then_some(mode),
                    });
                }
            }
        });
}

fn source_settings(
    ui: &mut egui::Ui,
    source: &AudioSourceSnapshot,
    data: &UIData,
    actions: &mut UIActions,
) {
    ui.label(egui::RichText::new(&source.name).strong());
    ui.label(egui::RichText::new(describe(source, data)).small().weak());
    ui.horizontal(|ui| {
        ui.label("Level:");
        if let Some(db) = level_field(ui, source.gain_db) {
            actions.commands.push(EngineCommand::SetAudioSourceGain {
                uuid: source.uuid.clone(),
                gain_db: db,
            });
        }
    });
    ui.horizontal(|ui| {
        ui.label("Balance:");
        let mut b = source.balance;
        let changed = ui
            .add(egui::Slider::new(&mut b, -1.0..=1.0).show_value(false))
            .changed();
        if changed {
            actions.commands.push(EngineCommand::SetAudioBalance {
                uuid: source.uuid.clone(),
                balance: b,
            });
        }
        if ui.small_button("Centre").clicked() {
            actions.commands.push(EngineCommand::SetAudioBalance {
                uuid: source.uuid.clone(),
                balance: 0.0,
            });
        }
    });
    ui.horizontal(|ui| {
        ui.label("Delay:");
        let mut ms = source.delay_ms;
        let changed = ui
            .add(
                egui::DragValue::new(&mut ms)
                    .range(0.0..=crate::audio_mix::MAX_DELAY_MS)
                    .speed(1.0)
                    .max_decimals(0)
                    .suffix(" ms"),
            )
            .on_hover_text(
                "Hold this input's sound back to meet a picture that arrives later — \
                 a microphone with a camera over USB. Pre-fader listen hears it at once.",
            )
            .changed();
        if changed {
            actions.commands.push(EngineCommand::SetAudioSourceDelay {
                uuid: source.uuid.clone(),
                delay_ms: ms.round(),
            });
        }
    });
    send_settings(ui, source, data, actions);
    if matches!(
        &source.kind,
        AudioSourceKind::Live { .. } | AudioSourceKind::Input { deck: Some(_), .. }
    ) {
        ui.separator();
        audio_auto_settings(ui, source, data, actions);
    }
    if let AudioSourceKind::Clip { deck_uuid } = &source.kind {
        ui.separator();
        audio_auto_settings(ui, source, data, actions);
        ui.separator();
        if ui
            .button("Input settings…")
            .on_hover_text("Play, pause and restart as it goes on and off air")
            .clicked()
        {
            super::channel_settings::open_layer_playback(ui.ctx(), deck_uuid);
            ui.ctx()
                .memory_mut(|m| m.data.remove::<(Settings, egui::Pos2)>(settings_id()));
        }
    } else if matches!(&source.kind, AudioSourceKind::Live { .. }) {
        // Not removed here: it is its input's sound, and goes with it.
        ui.separator();
        new_live_sound_setting(ui, data, actions);
    } else {
        ui.separator();
        if ui.button("Remove input").clicked() {
            actions.commands.push(EngineCommand::RemoveAudioInput {
                uuid: source.uuid.clone(),
            });
        }
    }
}

/// What the show's choice for new live sound is called.
const NEW_LIVE_SOUND: &str = "Audio Auto for new NDI, stream and capture sound";

/// The show's choice for sound that arrives with a live input: with Audio
/// Auto, or off and the operator's to switch on — in the **+ Input** menu
/// and in a live strip's settings.
fn new_live_sound_setting(ui: &mut egui::Ui, data: &UIData, actions: &mut UIActions) {
    let mut auto = !data.audio_mix.live_starts_off;
    if ui
        .checkbox(&mut auto, NEW_LIVE_SOUND)
        .on_hover_text(
            "Sound that arrives with a live input — an NDI source's, a stream's, a capture \
             card's own — starts with Audio Auto: on while its picture is on air. Turn this \
             off when the show has that sound another way already, as a call's taken from \
             its app: each one's sound over NDI then starts off, yours to switch on, and adds \
             no echo. Saved with the show; strips already here keep their setting",
        )
        .changed()
    {
        actions
            .commands
            .push(EngineCommand::SetLiveSoundStartsOff { off: !auto });
    }
}

/// Audio Auto and where it looks, for a clip: in the strip's settings and in
/// the clip's Input Settings.
pub(super) fn audio_auto_settings(
    ui: &mut egui::Ui,
    source: &AudioSourceSnapshot,
    data: &UIData,
    actions: &mut UIActions,
) {
    let mut auto = source.auto;
    if ui
        .checkbox(&mut auto, "Sound on while on air (Audio Auto)")
        .on_hover_text(
            "The sound comes on as it goes on air and goes off as it leaves, fading with a \
             fade. Its On button can still be pressed in between",
        )
        .changed()
    {
        actions.commands.push(EngineCommand::SetAudioAuto {
            uuid: source.uuid.clone(),
            auto,
        });
    }
    ui.add_enabled_ui(source.auto, |ui| {
        ui.horizontal(|ui| {
            ui.label("On air on:");
            let current = match source.follow.as_deref() {
                None => "Main or any bus".to_string(),
                Some(FOLLOW_MAIN) => "Main".to_string(),
                Some(uuid) => data
                    .buses
                    .iter()
                    .find(|b| b.bus.uuid == uuid)
                    .map_or_else(|| "⚠ removed bus".to_string(), |b| b.bus.name.clone()),
            };
            let mut pick = |follow: Option<String>| {
                actions.commands.push(EngineCommand::SetAudioFollow {
                    uuid: source.uuid.clone(),
                    bus_uuid: follow,
                });
            };
            egui::ComboBox::from_id_salt(("audio_follow", &source.uuid))
                .selected_text(current)
                .width(130.0)
                .show_ui(ui, |ui| {
                    let options = std::iter::once((None, "Main or any bus".to_string()))
                        .chain(std::iter::once((
                            Some(FOLLOW_MAIN.to_string()),
                            "Main".to_string(),
                        )))
                        .chain(
                            data.buses
                                .iter()
                                .map(|b| (Some(b.bus.uuid.clone()), b.bus.name.clone())),
                        );
                    for (follow, label) in options {
                        let on = source.follow == follow;
                        if ui.selectable_label(on, label).clicked() && !on {
                            pick(follow);
                        }
                    }
                });
        });
    });
}

// ── The last column: adding things ──────────────────────────────────

fn add_column(ui: &mut egui::Ui, height: f32, data: &UIData, actions: &mut UIActions) {
    // Its room asked for whole, so it wraps onto the next row like a strip.
    ui.allocate_ui_with_layout(
        egui::vec2(ADD_WIDTH, height),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.set_width(ADD_WIDTH);
            render_add_input(ui, data, actions);
            if ui
                .button("+ Bus")
                .on_hover_text(
                    "Add an audio bus: a mix of its own for a device, a stream or a recording",
                )
                .clicked()
            {
                actions.commands.push(EngineCommand::AddAudioBus {
                    name: next_bus_name(data.audio_mix.buses.len()),
                });
            }
            if ui
                .button("Rescan")
                .on_hover_text("Look for sound devices again, after plugging one in")
                .clicked()
            {
                actions.commands.push(EngineCommand::RescanAudioDevices);
            }
            let buses = &data.audio_mix.buses;
            if !data.audio_mix.sources.is_empty() && buses.len() > 1 {
                let flip = sends_on_faders(ui.ctx());
                let shown = buses
                    .iter()
                    .find(|b| flip.as_deref() == Some(b.config.uuid.as_str()))
                    .map_or("Main mix".to_string(), |b| format!("→ {}", b.config.name));
                let label = ui.label(egui::RichText::new("Faders:").small());
                let combo = egui::ComboBox::from_id_salt("audio_faders_show")
                    .width(ADD_WIDTH - 12.0)
                    .selected_text(shown)
                    .show_ui(ui, |ui| {
                        if ui.selectable_label(flip.is_none(), "Main mix").clicked() {
                            set_sends_on_faders(ui.ctx(), None);
                        }
                        for bus in buses {
                            let chosen = flip.as_deref() == Some(bus.config.uuid.as_str());
                            if ui
                                .selectable_label(chosen, format!("→ {}", bus.config.name))
                                .on_hover_text(format!(
                                    "The faders move each input's level to {}",
                                    bus.config.name
                                ))
                                .clicked()
                            {
                                set_sends_on_faders(ui.ctx(), Some(&bus.config.uuid));
                            }
                        }
                    });
                combo.response.labelled_by(label.id);
            }
            if data.audio_mix.sources.is_empty() {
                ui.label(
                    egui::RichText::new(
                        "Clips with sound appear here; add a microphone with + Input.",
                    )
                    .small()
                    .weak(),
                );
            }
        },
    );
}

fn render_add_input(ui: &mut egui::Ui, data: &UIData, actions: &mut UIActions) {
    ui.menu_button("+ Input", |ui| {
        if data.audio_mix.input_devices.is_empty() {
            ui.label(egui::RichText::new("No input devices listed — try Rescan").small());
        }
        for dev in &data.audio_mix.input_devices {
            ui.menu_button(&dev.name, |ui| {
                let mut add = |ui: &mut egui::Ui, label: String, left: u16, right: u16| {
                    if ui.button(&label).clicked() {
                        actions.commands.push(EngineCommand::AddAudioInput {
                            name: if dev.channels > 2 {
                                format!("{} {label}", dev.name)
                            } else {
                                dev.name.clone()
                            },
                            device: dev.name.clone(),
                            left,
                            right,
                        });
                        ui.close();
                    }
                };
                for pair in (0..dev.channels.saturating_sub(1)).step_by(2) {
                    add(
                        ui,
                        format!("Stereo {}-{}", pair + 1, pair + 2),
                        pair,
                        pair + 1,
                    );
                }
                for ch in 0..dev.channels {
                    add(ui, format!("Mono {}", ch + 1), ch, ch);
                }
            });
        }
        ui.separator();
        ui.menu_button("App sound", |ui| {
            if data.audio_mix.apps.is_empty() {
                ui.label(
                    egui::RichText::new("No app has made sound yet — start the call first").small(),
                );
            }
            for app in &data.audio_mix.apps {
                let label = if app.playing {
                    format!("{}  ● sound", app.name)
                } else {
                    app.name.clone()
                };
                if ui.button(label).on_hover_text(&app.bundle_id).clicked() {
                    actions.commands.push(EngineCommand::AddAppSound {
                        app: app.bundle_id.clone(),
                        name: app.name.clone(),
                        deck_uuid: None,
                    });
                    ui.close();
                }
            }
        })
        .response
        .on_hover_text(
            "An app's sound — a Zoom or Teams call's — straight from the app, no cable or \
             driver. macOS asks once whether Nida may record other apps' sound.",
        );
        ui.separator();
        new_live_sound_setting(ui, data, actions);
    })
    .response
    .on_hover_text("Add a microphone, line input, a USB mixer's return, or an app's sound");
}

/// Most output pairs a device's menu offers (64 outputs).
const MOST_PAIRS: u16 = 32;

/// The output pairs a device's menu offers, by its first output: as many as
/// it has (one for a one-output device); four while its outputs are not
/// known (not listed, or it would not say).
fn output_pairs(channels: Option<u16>) -> u16 {
    match channels {
        Some(0) | None => 4,
        Some(c) => (c / 2).clamp(1, MOST_PAIRS),
    }
}

/// A sound-device menu, with the output pair for multi-channel interfaces:
/// only the pairs each device has. A device playing other than as set
/// (`note`: another pair, live refused) is marked, the note on hover; a
/// pair set that the device does not have stays listed, marked. Returns the
/// new choice when one is picked.
fn device_picker(
    ui: &mut egui::Ui,
    id: &str,
    device: Option<&str>,
    first_channel: u16,
    device_ok: Option<bool>,
    note: Option<&str>,
    data: &UIData,
) -> Option<(Option<String>, u16)> {
    let pair = |first: u16| format!("{}-{}", u32::from(first) + 1, u32::from(first) + 2);
    let label = match (device, device_ok) {
        (None, _) => "Out: none".to_string(),
        (Some(d), Some(false)) => format!("⚠ {d}"),
        (Some(d), _) if first_channel > 0 && note.is_some() => {
            format!("⚠ {d} {}", pair(first_channel))
        }
        (Some(d), _) if note.is_some() => format!("⚠ {d}"),
        (Some(d), _) if first_channel > 0 => format!("{d} {}", pair(first_channel)),
        (Some(d), _) => d.to_string(),
    };
    let mut picked = None;
    egui::ComboBox::from_id_salt(id)
        .selected_text(label)
        .width(140.0)
        .show_ui(ui, |ui| {
            if ui.selectable_label(device.is_none(), "None").clicked() && device.is_some() {
                picked = Some((None, 0));
            }
            for name in &data.audio_mix.output_devices {
                let channels = data.audio_mix.output_channels.get(name).copied();
                let pairs = output_pairs(channels);
                for n in 0..pairs {
                    let first = n * 2;
                    let text = if n == 0 {
                        name.clone()
                    } else {
                        format!("{name} — outputs {}", pair(first))
                    };
                    let on = device == Some(name.as_str()) && first_channel == first;
                    if ui.selectable_label(on, text).clicked() && !on {
                        picked = Some((Some(name.clone()), first));
                    }
                }
                // The pair set, past what the device has: listed, marked,
                // so it is seen and can be moved off.
                if device == Some(name.as_str()) && first_channel >= pairs * 2 {
                    let has = channels.map_or_else(String::new, |c| format!(" (it has {c})"));
                    let _ = ui.selectable_label(
                        true,
                        format!("⚠ {name} — outputs {}{has}", pair(first_channel)),
                    );
                }
            }
            if data.audio_mix.output_devices.is_empty() {
                ui.label(
                    egui::RichText::new("No sound devices listed yet")
                        .small()
                        .weak(),
                );
            }
        })
        .response
        .on_hover_text(note.unwrap_or("The sound device this plays on"));
    picked
}

/// Under a bus's **Plays on**: Nida Audio, Nida's own sound device that
/// other apps take as a microphone (see [`crate::nida_audio`]) — offered
/// while it is not on the Mac, said to be on its way while the Mac has not
/// been restarted since, and how it is used when the bus plays on it.
fn nida_audio_note(
    ui: &mut egui::Ui,
    device: Option<&str>,
    data: &UIData,
    actions: &mut UIActions,
) {
    use crate::nida_audio::State;
    let small = |text: &str| egui::RichText::new(text).small().weak();
    let nida = data.audio_mix.nida_audio;
    let listed = data
        .audio_mix
        .output_devices
        .iter()
        .any(|d| crate::nida_audio::is_ours(d));
    // The bus plays on it and it is there: how the other app takes it. (Set
    // to it on a Mac that has no Nida Audio — a show brought from another
    // Mac — the install is offered below, as on any bus.)
    if listed && device.is_some_and(crate::nida_audio::is_ours) {
        ui.label(small(
            "Other apps hear this bus as the microphone of that name: choose it in the app. \
             A browser without a choice takes the Mac's input (System Settings → Sound).",
        ));
        if nida.state != State::Differs {
            return;
        }
    }
    if nida.installing {
        ui.label(small("Installing Nida Audio: macOS is asking for the Mac's password…"));
        return;
    }
    let (button, about) = match nida.state {
        State::NotInThisBuild => return,
        State::Installed if listed => return,
        State::Installed => {
            ui.label(small(
                "Nida Audio is installed: it is listed here once the Mac has been restarted.",
            ));
            return;
        }
        State::NotInstalled => (
            "Install Nida Audio…",
            "A sound device of Nida's own: a bus that plays on it is a microphone for a \
             browser, Zoom or Teams. macOS asks for the Mac's password; the device is here \
             after the Mac is next restarted — not something for the middle of a show.",
        ),
        State::Differs => (
            "Update Nida Audio…",
            "The Nida Audio on this Mac was put there by another Nida. This puts this one's \
             in its place: macOS asks for the Mac's password, and the Mac uses it after it is \
             next restarted.",
        ),
    };
    if ui.small_button(button).on_hover_text(about).clicked() {
        actions.commands.push(EngineCommand::InstallNidaAudio);
    }
}

// ── Controls ────────────────────────────────────────────────────────

/// A level in dB typed or dragged; -96 is off.
fn level_field(ui: &mut egui::Ui, gain_db: f32) -> Option<f32> {
    let mut db = gain_db;
    let changed = ui
        .add(
            egui::DragValue::new(&mut db)
                .range(-96.0..=12.0)
                .speed(0.2)
                .fixed_decimals(1)
                .suffix(" dB"),
        )
        .changed();
    changed.then_some(db)
}

/// Where on the track a level sits, 0 (bottom, off) to 1.
fn db_to_travel(db: f32) -> f32 {
    let db = db.clamp(TAPER[0].0, TAPER[TAPER.len() - 1].0);
    for pair in TAPER.windows(2) {
        let ((d0, t0), (d1, t1)) = (pair[0], pair[1]);
        if db <= d1 {
            return t0 + (t1 - t0) * (db - d0) / (d1 - d0);
        }
    }
    1.0
}

/// The level at a point of the track.
fn travel_to_db(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t <= TAPER[1].1 * 0.5 {
        // The bottom of the travel is the off stop.
        return -96.0;
    }
    for pair in TAPER.windows(2) {
        let ((d0, t0), (d1, t1)) = (pair[0], pair[1]);
        if t <= t1 {
            let db = d0 + (d1 - d0) * (t - t0) / (t1 - t0);
            return db.max(-60.0);
        }
    }
    12.0
}

fn db_text(db: f32) -> String {
    // Off only at the off stop: −70 set through the API is still heard.
    if db <= -96.0 {
        "off".into()
    } else {
        format!("{db:+.1}")
    }
}

/// An upright fader: drag the cap (Shift for fine), double-click for 0 dB.
/// Returns the new level while it moves.
/// An input's fader showing its send to `bus` instead: its level there,
/// moved here; dimmed, with its point said, while the send is off — moved,
/// it stays off until its tick.
fn send_fader(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    id: egui::Id,
    source: &AudioSourceSnapshot,
    bus: &AudioBusSnapshot,
    actions: &mut UIActions,
) {
    let cfg = &bus.config;
    let send = source
        .send_settings
        .get(&cfg.uuid)
        .copied()
        .unwrap_or_default();
    let on = source.sends.contains(&cfg.uuid);
    let what = format!("{} to {}", source.name, cfg.name);
    let moved = fader(ui, rect, id, send.gain_db, &what);
    let point = if send.pre(cfg.pre_fader) {
        "before its fader"
    } else {
        "after its fader"
    };
    let tint = if on {
        SENDS_ORANGE
    } else {
        SENDS_ORANGE.gamma_multiply(0.35)
    };
    ui.painter().rect_stroke(
        rect,
        3.0,
        egui::Stroke::new(1.5, tint),
        egui::StrokeKind::Inside,
    );
    ui.interact(rect, id.with("hover"), egui::Sense::hover())
        .on_hover_text(if on {
            format!(
                "{}'s level in {} ({point}) — double-click for 0 dB",
                source.name, cfg.name
            )
        } else {
            format!(
                "{} is not sent to {}: its level there is kept for when it is",
                source.name, cfg.name
            )
        });
    if let Some(db) = moved {
        actions.commands.push(EngineCommand::SetAudioSendSettings {
            uuid: source.uuid.clone(),
            bus_uuid: cfg.uuid.clone(),
            on: None,
            gain_db: Some(db.clamp(-96.0, 10.0)),
            mode: None,
        });
    }
}

fn fader(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    id: egui::Id,
    gain_db: f32,
    what: &str,
) -> Option<f32> {
    let value_h = 13.0;
    let track = egui::Rect::from_min_max(
        rect.min + egui::vec2(0.0, 8.0),
        egui::pos2(rect.right(), rect.bottom() - value_h - 6.0),
    );
    let response = ui.interact(rect, id, egui::Sense::click_and_drag());
    let travel = db_to_travel(gain_db);
    let mut new_db = None;
    if response.double_clicked() {
        new_db = Some(0.0);
    } else if response.drag_started() {
        ui.memory_mut(|m| m.data.insert_temp(id, travel));
    } else if response.dragged() {
        let start = ui.memory(|m| m.data.get_temp::<f32>(id)).unwrap_or(travel);
        let (origin, now, fine) = ui.input(|i| {
            (
                i.pointer.press_origin(),
                i.pointer.interact_pos(),
                i.modifiers.shift,
            )
        });
        if let (Some(origin), Some(now)) = (origin, now) {
            let scale = if fine { 0.2 } else { 1.0 };
            let t = start - (now.y - origin.y) / track.height().max(1.0) * scale;
            let db = travel_to_db(t);
            if (db - gain_db).abs() > 0.01 {
                new_db = Some(db);
            }
        }
    }

    let painter = ui.painter();
    let x = track.center().x;
    for db in TICKS {
        let y = track.bottom() - db_to_travel(db) * track.height();
        let long = db == 0.0;
        let half = if long { 13.0 } else { 9.0 };
        painter.line_segment(
            [egui::pos2(x - half, y), egui::pos2(x - 5.0, y)],
            egui::Stroke::new(1.0, TICK),
        );
        painter.line_segment(
            [egui::pos2(x + 5.0, y), egui::pos2(x + half, y)],
            egui::Stroke::new(1.0, TICK),
        );
        if LABELLED_TICKS.contains(&db) && track.height() > 150.0 {
            painter.text(
                egui::pos2(track.left(), y),
                egui::Align2::LEFT_CENTER,
                format!("{}", db.abs()),
                egui::FontId::proportional(8.5),
                TICK,
            );
        }
    }
    painter.rect_filled(
        egui::Rect::from_center_size(
            egui::pos2(x, track.center().y),
            egui::vec2(3.0, track.height()),
        ),
        1.0,
        egui::Color32::from_rgb(4, 4, 6),
    );
    let cap_y = track.bottom() - travel * track.height();
    let cap = egui::Rect::from_center_size(egui::pos2(x, cap_y), egui::vec2(30.0, 14.0));
    let lit = response.hovered() || response.dragged();
    painter.rect_filled(
        cap,
        2.0,
        if lit {
            egui::Color32::from_rgb(235, 238, 242)
        } else {
            egui::Color32::from_rgb(200, 204, 210)
        },
    );
    painter.line_segment(
        [
            egui::pos2(cap.left() + 3.0, cap_y),
            egui::pos2(cap.right() - 3.0, cap_y),
        ],
        egui::Stroke::new(1.5, egui::Color32::from_rgb(40, 40, 46)),
    );
    painter.text(
        egui::pos2(x, rect.bottom() - value_h / 2.0),
        egui::Align2::CENTER_CENTER,
        db_text(gain_db),
        egui::FontId::proportional(10.0),
        egui::Color32::LIGHT_GRAY,
    );
    let label = format!("Level {what}");
    response.widget_info(move || egui::WidgetInfo::slider(true, f64::from(gain_db), &label));
    let _ = response.on_hover_text(format!(
        "{what}: {} dB — drag (Shift: fine), double-click for 0 dB",
        db_text(gain_db)
    ));
    new_db
}

/// Left–right balance: drag sideways, double-click to centre.
fn balance(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    id: egui::Id,
    value: f32,
    what: &str,
) -> Option<f32> {
    let response = ui.interact(rect, id, egui::Sense::click_and_drag());
    let mut new = None;
    if response.double_clicked() {
        new = Some(0.0);
    } else if response.drag_started() {
        ui.memory_mut(|m| m.data.insert_temp(id, value));
    } else if response.dragged() {
        let start = ui.memory(|m| m.data.get_temp::<f32>(id)).unwrap_or(value);
        let (origin, now) = ui.input(|i| (i.pointer.press_origin(), i.pointer.interact_pos()));
        if let (Some(origin), Some(now)) = (origin, now) {
            let b = (start + (now.x - origin.x) / (rect.width() / 2.0).max(1.0)).clamp(-1.0, 1.0);
            // A little catch at the centre, where it is wanted most.
            let b = if b.abs() < 0.04 { 0.0 } else { b };
            if (b - value).abs() > 0.001 {
                new = Some(b);
            }
        }
    }
    let painter = ui.painter();
    let y = rect.center().y;
    painter.rect_filled(
        egui::Rect::from_center_size(rect.center(), egui::vec2(rect.width(), 4.0)),
        2.0,
        egui::Color32::from_rgb(50, 54, 64),
    );
    painter.line_segment(
        [
            egui::pos2(rect.center().x, rect.top()),
            egui::pos2(rect.center().x, rect.bottom()),
        ],
        egui::Stroke::new(1.0, TICK),
    );
    let x = rect.center().x + value.clamp(-1.0, 1.0) * (rect.width() / 2.0 - 5.0);
    painter.rect_filled(
        egui::Rect::from_center_size(egui::pos2(x, y), egui::vec2(9.0, rect.height())),
        2.0,
        egui::Color32::from_rgb(200, 204, 210),
    );
    let label = format!("Balance {what}");
    response.widget_info(move || egui::WidgetInfo::slider(true, f64::from(value), &label));
    let text = if value.abs() < 0.005 {
        "centre".to_string()
    } else if value < 0.0 {
        format!("left {:.0}%", -value * 100.0)
    } else {
        format!("right {:.0}%", value * 100.0)
    };
    let _ = response.on_hover_text(format!("Balance: {text} — drag, double-click to centre"));
    new
}

/// A round level knob: drag up or down, double-click for 0 dB.
fn knob(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    id: egui::Id,
    gain_db: f32,
    what: &str,
) -> Option<f32> {
    let response = ui.interact(rect, id, egui::Sense::click_and_drag());
    let travel = db_to_travel(gain_db);
    let mut new = None;
    if response.double_clicked() {
        new = Some(0.0);
    } else if response.drag_started() {
        ui.memory_mut(|m| m.data.insert_temp(id, travel));
    } else if response.dragged() {
        let start = ui.memory(|m| m.data.get_temp::<f32>(id)).unwrap_or(travel);
        let (origin, now) = ui.input(|i| (i.pointer.press_origin(), i.pointer.interact_pos()));
        if let (Some(origin), Some(now)) = (origin, now) {
            let db = travel_to_db(start - (now.y - origin.y) / 120.0);
            if (db - gain_db).abs() > 0.01 {
                new = Some(db);
            }
        }
    }
    let painter = ui.painter();
    let c = rect.center();
    let r = rect.width().min(rect.height()) / 2.0 - 1.0;
    painter.circle_filled(c, r, egui::Color32::from_rgb(52, 56, 66));
    painter.circle_stroke(
        c,
        r,
        egui::Stroke::new(1.0, egui::Color32::from_rgb(90, 94, 104)),
    );
    // -135° (off) to +135° (+12 dB), from straight up.
    let angle = (-135.0 + 270.0 * travel).to_radians();
    let tip = c + egui::vec2(angle.sin(), -angle.cos()) * (r - 4.0);
    painter.line_segment([c, tip], egui::Stroke::new(2.5, egui::Color32::WHITE));
    let label = what.to_string();
    response.widget_info(move || egui::WidgetInfo::slider(true, f64::from(gain_db), &label));
    let _ = response.on_hover_text(format!(
        "{what}: {} dB — drag up or down, double-click for 0 dB",
        db_text(gain_db)
    ));
    new
}

/// Stereo sample peaks use a dBFS scale independent of fader gain.
pub(super) fn meter_travel(db: f32) -> f32 {
    ((db + 60.0) / 60.0).clamp(0.0, 1.0)
}

pub(super) fn meter_color(db: f32) -> egui::Color32 {
    if db >= 0.0 {
        egui::Color32::from_rgb(230, 60, 50)
    } else if db >= -12.0 {
        egui::Color32::from_rgb(225, 200, 60)
    } else {
        egui::Color32::from_rgb(70, 215, 90)
    }
}

fn peak_text(db: f32) -> String {
    if db <= -96.0 {
        "−∞".into()
    } else {
        format!("{db:.1}")
    }
}

/// Why a source that plays is not heard: sent to no bus, or silenced
/// where it is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unheard {
    /// None of M, A, B… lit.
    Nowhere,
    /// Its own speaker off.
    Muted,
    /// Audio Auto keeps it down while its input is off air.
    Held,
    /// Every bus it is sent to is off.
    BusesOff,
}

impl Unheard {
    /// Blue for sent nowhere; pink — not the red of a peak — for silenced.
    fn colour(self) -> egui::Color32 {
        match self {
            Self::Nowhere => egui::Color32::from_rgb(80, 150, 240),
            Self::Muted | Self::Held | Self::BusesOff => egui::Color32::from_rgb(235, 120, 200),
        }
    }

    fn said(self) -> &'static str {
        match self {
            Self::Nowhere => "Playing, but sent to no bus: nobody hears it",
            Self::Muted => "Playing, but its sound is off",
            Self::Held => "Playing, but Audio Auto keeps it down while its input is off air",
            Self::BusesOff => "Playing, but every bus it is sent to is off",
        }
    }
}

/// Why `source` is not heard, if it is not. A send to a bus that is not
/// there goes nowhere.
fn unheard(source: &AudioSourceSnapshot, buses: &[AudioBusSnapshot]) -> Option<Unheard> {
    let reached: Vec<&AudioBusSnapshot> = source
        .sends
        .iter()
        .filter_map(|send| buses.iter().find(|b| &b.config.uuid == send))
        .collect();
    if reached.is_empty() {
        Some(Unheard::Nowhere)
    } else if source.muted {
        Some(Unheard::Muted)
    } else if source.gate <= 0.001 {
        Some(Unheard::Held)
    } else if reached.iter().all(|b| b.config.muted) {
        Some(Unheard::BusesOff)
    } else {
        None
    }
}

/// A source's level while it is not heard: in its own colour, with why.
struct Quiet {
    levels: [f32; 2],
    colour: egui::Color32,
    why: &'static str,
}

fn strip_meter(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    levels: [f32; 2],
    peaks: [f32; 2],
    name: &str,
) -> bool {
    let response = meter(ui, rect, levels, Some(peaks), None);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, true, format!("Reset peak {name}"))
    });
    response.clicked()
}

fn meter(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    meter_db: [f32; 2],
    held: Option<[f32; 2]>,
    quiet: Option<&Quiet>,
) -> egui::Response {
    let response = ui.interact(
        rect,
        ui.id()
            .with(("audio_meter", rect.left().to_bits(), rect.top().to_bits())),
        if held.is_some() {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        },
    );
    let peaks = held.unwrap_or(meter_db);
    let maximum = peaks[0].max(peaks[1]);
    let track = egui::Rect::from_min_max(
        rect.min + egui::vec2(24.0, 20.0),
        egui::pos2(rect.right(), rect.bottom() - 30.0),
    );
    let painter = ui.painter();
    painter.text(
        egui::pos2(rect.left(), rect.top() + 6.0),
        egui::Align2::LEFT_CENTER,
        "dBFS",
        egui::FontId::proportional(8.0),
        TICK,
    );
    let clip = egui::Rect::from_min_max(
        egui::pos2(track.left(), rect.top() + 2.0),
        egui::pos2(track.right(), rect.top() + 11.0),
    );
    painter.rect_filled(
        clip,
        1.0,
        if maximum >= 0.0 {
            meter_color(0.0)
        } else {
            egui::Color32::from_rgb(45, 30, 30)
        },
    );
    for db in [0_i16, -3, -6, -12, -18, -24, -36, -48] {
        let y = track.bottom() - meter_travel(f32::from(db)) * track.height();
        if db != -3 || track.height() >= 200.0 {
            painter.text(
                egui::pos2(track.left() - 3.0, y),
                egui::Align2::RIGHT_CENTER,
                format!("{db}"),
                egui::FontId::proportional(8.5),
                if db == -6 { egui::Color32::WHITE } else { TICK },
            );
        }
        painter.line_segment(
            [
                egui::pos2(track.left() - 2.0, y),
                egui::pos2(track.right(), y),
            ],
            egui::Stroke::new(0.5, TICK.gamma_multiply(0.35)),
        );
    }
    let half = track.width() / 2.0;
    // Unheard: what it plays, in the colour that says why, instead of what
    // is heard of it (nothing).
    let (shown, bands) = match quiet {
        Some(q) => (q.levels, vec![(-60.0, 0.0, q.colour)]),
        None => (
            meter_db,
            vec![
                (-60.0, -12.0, meter_color(-24.0)),
                (-12.0, 0.0, meter_color(-6.0)),
            ],
        ),
    };
    for (i, db) in shown.iter().enumerate() {
        let bar = egui::Rect::from_min_size(
            egui::pos2(track.left() + half * i as f32 + 0.5, track.top()),
            egui::vec2(half - 1.5, track.height()),
        );
        painter.rect_filled(bar, 1.0, egui::Color32::from_rgb(8, 30, 12));
        for &(low, high, color) in &bands {
            let top = (*db).min(high);
            if top > low {
                painter.rect_filled(
                    egui::Rect::from_min_max(
                        egui::pos2(bar.left(), bar.bottom() - meter_travel(top) * bar.height()),
                        egui::pos2(bar.right(), bar.bottom() - meter_travel(low) * bar.height()),
                    ),
                    1.0,
                    color,
                );
            }
        }
        if held.is_some() && quiet.is_none() && peaks[i] > -60.0 {
            let y = bar.bottom() - meter_travel(peaks[i]) * bar.height();
            painter.line_segment(
                [egui::pos2(bar.left(), y), egui::pos2(bar.right(), y)],
                egui::Stroke::new(1.5, egui::Color32::WHITE),
            );
        }
    }
    // Unheard, what it plays now — the bars' measure — not the peak of what
    // was heard of it.
    let (label, readout) = match quiet {
        Some(q) => ("Plays", q.levels[0].max(q.levels[1])),
        None if held.is_some() => ("Peak", maximum),
        None => ("Now", maximum),
    };
    painter.text(
        egui::pos2(rect.center().x, rect.bottom() - 19.0),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(8.0),
        TICK,
    );
    painter.text(
        egui::pos2(rect.center().x, rect.bottom() - 6.0),
        egui::Align2::CENTER_CENTER,
        peak_text(readout),
        egui::FontId::proportional(9.0),
        if readout >= 0.0 {
            meter_color(0.0)
        } else {
            egui::Color32::WHITE
        },
    );
    let why = quiet.map_or_else(String::new, |q| {
        format!("{} — what it plays shown:\n", q.why)
    });
    response.on_hover_text(format!("{why}Stereo sample peaks, dBFS (not fader gain or true peak).\nNow L {} / R {}\nPeak L {} / R {}{}",
        peak_text(shown[0]),peak_text(shown[1]),peak_text(peaks[0]),peak_text(peaks[1]),
        if held.is_some(){"\nPeaks and 0 dBFS warning latch on the audio thread. Click to reset; sound is unchanged."}else{""}))
}

#[derive(Clone, Copy)]
enum Icon<'a> {
    Gear,
    Speaker,
    Arrows,
    Headphones,
    Text(&'a str),
}

/// A square button with a drawn icon, lit when `on`.
fn icon_button(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    id: egui::Id,
    icon: Icon<'_>,
    on: bool,
    on_color: egui::Color32,
    label: &str,
) -> egui::Response {
    let response = ui.interact(rect, id, egui::Sense::click());
    let fill = match (on, response.hovered()) {
        (true, _) => on_color,
        (false, true) => BUTTON_BG.gamma_multiply(1.4),
        (false, false) => BUTTON_BG,
    };
    let painter = ui.painter();
    painter.rect_filled(rect, 3.0, fill);
    paint_icon(painter, rect, icon, on && on_color == SOLO_ON, false);
    let label = label.to_string();
    response.widget_info(move || {
        egui::WidgetInfo::selected(egui::WidgetType::Button, true, on, &label)
    });
    response
}

fn paint_icon(painter: &egui::Painter, rect: egui::Rect, icon: Icon<'_>, dark: bool, dim: bool) {
    let ink = if dark {
        egui::Color32::BLACK
    } else if dim {
        egui::Color32::from_gray(80)
    } else {
        egui::Color32::WHITE
    };
    let stroke = egui::Stroke::new(1.6, ink);
    let c = rect.center();
    match icon {
        Icon::Text(text) => {
            painter.text(
                c,
                egui::Align2::CENTER_CENTER,
                text,
                egui::FontId::proportional(13.0),
                ink,
            );
        }
        Icon::Gear => {
            for i in 0..8 {
                let a = i as f32 * std::f32::consts::FRAC_PI_4;
                let dir = egui::vec2(a.cos(), a.sin());
                painter.line_segment([c + dir * 5.0, c + dir * 8.5], egui::Stroke::new(2.6, ink));
            }
            painter.circle_filled(c, 6.0, ink);
            painter.circle_filled(c, 2.6, BUTTON_BG);
        }
        Icon::Speaker => {
            let body = [
                c + egui::vec2(-8.0, -3.0),
                c + egui::vec2(-4.5, -3.0),
                c + egui::vec2(0.5, -7.5),
                c + egui::vec2(0.5, 7.5),
                c + egui::vec2(-4.5, 3.0),
                c + egui::vec2(-8.0, 3.0),
            ];
            painter.add(egui::Shape::convex_polygon(
                body.to_vec(),
                ink,
                egui::Stroke::NONE,
            ));
            for r in [4.5_f32, 8.0] {
                let arc: Vec<egui::Pos2> = (-4..=4)
                    .map(|k| {
                        let a = k as f32 * 0.17;
                        c + egui::vec2(1.5 + r * a.cos(), r * a.sin())
                    })
                    .collect();
                painter.add(egui::Shape::line(arc, stroke));
            }
        }
        Icon::Arrows => {
            let (green, orange) = if dim {
                (ink, ink)
            } else {
                (ARROW_GREEN, ARROW_ORANGE)
            };
            let arrow = |y: f32, right: bool, color: egui::Color32| {
                let s = egui::Stroke::new(2.4, color);
                let (from, to) = if right { (-8.0, 8.0) } else { (8.0, -8.0) };
                let head = if right { -1.0 } else { 1.0 };
                painter.line_segment([c + egui::vec2(from, y), c + egui::vec2(to, y)], s);
                painter.line_segment(
                    [
                        c + egui::vec2(to, y),
                        c + egui::vec2(to + head * 4.5, y - 3.5),
                    ],
                    s,
                );
                painter.line_segment(
                    [
                        c + egui::vec2(to, y),
                        c + egui::vec2(to + head * 4.5, y + 3.5),
                    ],
                    s,
                );
            };
            arrow(-4.0, true, green);
            arrow(4.0, false, orange);
        }
        Icon::Headphones => {
            let arc: Vec<egui::Pos2> = (0..=12)
                .map(|k| {
                    let a = std::f32::consts::PI * (1.0 + k as f32 / 12.0);
                    c + egui::vec2(7.5 * a.cos(), 7.5 * a.sin() + 2.0)
                })
                .collect();
            painter.add(egui::Shape::line(arc, egui::Stroke::new(2.0, ink)));
            for side in [-1.0_f32, 1.0] {
                painter.rect_filled(
                    egui::Rect::from_center_size(
                        c + egui::vec2(side * 7.0, 5.0),
                        egui::vec2(4.0, 7.0),
                    ),
                    1.0,
                    ink,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::kittest::{NodeT, Queryable};

    /// A device's menu offers the pairs it has: one on a two-output
    /// interface (not outputs 3-4 to 7-8), all of an eight-output one; four
    /// while its outputs are not known.
    #[test]
    fn a_devices_menu_offers_the_pairs_it_has() {
        assert_eq!(output_pairs(Some(2)), 1);
        assert_eq!(output_pairs(Some(1)), 1, "a one-output device: itself");
        assert_eq!(output_pairs(Some(8)), 4);
        assert_eq!(output_pairs(Some(18)), 9);
        assert_eq!(output_pairs(Some(0)), 4, "would not say");
        assert_eq!(output_pairs(None), 4, "not listed");
        assert_eq!(output_pairs(Some(256)), MOST_PAIRS);
    }

    fn bus(uuid: &str, name: &str) -> AudioBusSnapshot {
        AudioBusSnapshot {
            peak_db: [-20.0; 2],
            dynamics: crate::audio_mix::DynamicsSnapshot::default(),
            config: crate::audio_mix::AudioBusConfig {
                compressor: crate::audio_mix::CompressorConfig::default(),
                limiter: crate::audio_mix::LimiterConfig::default(),
                uuid: uuid.into(),
                name: name.into(),
                gain_db: 0.0,
                muted: false,
                delay_ms: 0.0,
                device: None,
                first_channel: 0,
                live: false,
                live_frames: None,
                insert: None,
                pre_fader: false,
                echo_room: None,
            },
            device_ok: None,
            device_note: None,
            live: None,
            insert_status: None,
            meter_db: [-20.0, -20.0],
        }
    }

    fn clip(uuid: &str, name: &str) -> AudioSourceSnapshot {
        AudioSourceSnapshot {
            peak_db: [-96.0; 2],
            dynamics: crate::audio_mix::DynamicsSnapshot::default(),
            uuid: uuid.into(),
            name: name.into(),
            kind: AudioSourceKind::Clip {
                deck_uuid: uuid.into(),
            },
            gain_db: 0.0,
            muted: true,
            sends: vec!["amaster1".into()],
            auto: true,
            follow: None,
            balance: 0.0,
            delay_ms: 0.0,
            on_air: 0.0,
            gate: 1.0,
            solo: false,
            live: true,
            meter_db: [-96.0, -96.0],
            signal_db: [-96.0, -96.0],
            refused: None,
            echo: Vec::new(),
            send_settings: std::collections::BTreeMap::default(),
            sent_before: Vec::new(),
        }
    }

    fn mixer_data() -> UIData {
        let mut data = UIData::test_fixture();
        let mut mic = clip("mic00001", "Lectern mic");
        mic.kind = AudioSourceKind::Input {
            device: "USB Mixer".into(),
            left: 0,
            right: 0,
            deck: None,
            app: None,
        };
        mic.auto = false;
        mic.muted = false;
        data.audio_mix = crate::audio_mix::AudioMixSnapshot {
            buses: vec![bus("amaster1", "Master"), bus("astream1", "Bus A")],
            sources: vec![clip("a0000001", "intro.mp4"), mic],
            monitor: crate::audio_mix::AudioMonitorSnapshot::default(),
            output_devices: vec!["Mac mini Speakers".into(), "BMD HDMI".into()],
            output_channels: std::collections::BTreeMap::new(),
            effects: std::sync::Arc::default(),
            input_devices: vec![crate::audio_mix::AudioInputDevice {
                name: "USB Mixer".into(),
                channels: 2,
            }],
            apps: vec![
                crate::audio::app_sound::RunningApp {
                    bundle_id: "us.zoom.xos".into(),
                    name: "zoom.us".into(),
                    playing: true,
                },
                crate::audio::app_sound::RunningApp {
                    bundle_id: "com.microsoft.teams2".into(),
                    name: "Microsoft Teams".into(),
                    playing: false,
                },
            ],
            ..Default::default()
        };
        data
    }

    fn harness<'a>(data: &'a UIData, actions: &'a mut UIActions) -> egui_kittest::Harness<'a> {
        egui_kittest::Harness::builder()
            .with_size(egui::vec2(760.0, 420.0))
            // Short frames, so two clicks fall within egui's double-click time.
            .with_step_dt(1.0 / 60.0)
            .build_ui(move |ui| render_audio_mixer_section(ui, data, actions))
    }

    /// Under a bus's Plays on, Nida Audio is offered while it is not on the
    /// Mac — one click asks for the install — said to be coming while the
    /// Mac has not been restarted, and explained on the bus that plays on
    /// it. A build without the driver, and a Mac that has it, say nothing.
    #[test]
    fn nida_audio_is_offered_under_plays_on_till_it_is_there() {
        use crate::nida_audio::State;
        let shown = |state: State, installing: bool, listed: bool, device: Option<&str>| {
            let mut data = mixer_data();
            data.audio_mix.nida_audio = crate::audio_mix::NidaAudioSnapshot { state, installing };
            if listed {
                data.audio_mix.output_devices.push("Nida Audio".into());
            }
            let mut actions = UIActions::new();
            let mut texts = Vec::new();
            {
                let mut harness = egui_kittest::Harness::builder()
                    .with_size(egui::vec2(760.0, 200.0))
                    .build_ui(|ui| nida_audio_note(ui, device, &data, &mut actions));
                harness.run();
                for node in harness.query_all_by_label_contains("") {
                    // A button's words are its label; a line of text's, its value.
                    let node = node.accesskit_node();
                    if let Some(text) = node.label().or_else(|| node.value()) {
                        texts.push(text);
                    }
                }
                if let Some(button) = harness.query_by_label_contains("Nida Audio…") {
                    button.click();
                    harness.run();
                }
            }
            (texts.join(" | "), actions.commands)
        };
        let (text, commands) = shown(State::NotInstalled, false, false, Some("BMD HDMI"));
        assert!(text.contains("Install Nida Audio…"), "{text}");
        assert!(matches!(commands[..], [EngineCommand::InstallNidaAudio]), "{commands:?}");
        let (text, commands) = shown(State::Differs, false, true, None);
        assert!(text.contains("Update Nida Audio…"), "{text}");
        assert!(matches!(commands[..], [EngineCommand::InstallNidaAudio]), "{commands:?}");
        let (text, commands) = shown(State::NotInstalled, true, false, None);
        assert!(text.contains("asking for the Mac's password"), "{text}");
        assert!(commands.is_empty(), "nothing to click while it is asked: {commands:?}");
        let (text, commands) = shown(State::Installed, false, false, None);
        assert!(text.contains("once the Mac has been restarted"), "{text}");
        assert!(commands.is_empty());
        let (text, commands) = shown(State::Installed, false, true, Some("BMD HDMI"));
        assert!(text.is_empty() && commands.is_empty(), "there: nothing to say ({text})");
        let (text, commands) = shown(State::NotInThisBuild, false, false, None);
        assert!(text.is_empty() && commands.is_empty(), "no driver in this build ({text})");
        let (text, commands) = shown(State::Installed, false, true, Some("Nida Audio 2"));
        assert!(text.contains("the microphone of that name"), "{text}");
        assert!(commands.is_empty());
        // A show brought from another Mac, its bus set to Nida Audio, on a
        // Mac that has none: the install is offered on that bus too.
        let (text, commands) = shown(State::NotInstalled, false, false, Some("Nida Audio"));
        assert!(text.contains("Install Nida Audio…"), "{text}");
        assert!(!text.contains("the microphone of that name"), "{text}");
        assert!(matches!(commands[..], [EngineCommand::InstallNidaAudio]), "{commands:?}");
    }

    /// A source that plays but is not heard says why: sent to no bus,
    /// its sound off, held down by Audio Auto, or every bus it goes to off.
    #[test]
    fn a_source_not_heard_says_why() {
        let buses = vec![bus("amaster1", "Master"), bus("astream1", "Bus A")];
        let mut source = clip("a0000001", "music.mp3");
        source.muted = false;
        source.auto = false;
        assert_eq!(unheard(&source, &buses), None, "heard");
        source.sends.clear();
        assert_eq!(unheard(&source, &buses), Some(Unheard::Nowhere));
        source.sends = vec!["amaster1".into()];
        source.muted = true;
        assert_eq!(unheard(&source, &buses), Some(Unheard::Muted));
        source.muted = false;
        source.auto = true;
        source.gate = 0.0;
        assert_eq!(unheard(&source, &buses), Some(Unheard::Held));
        source.gate = 1.0;
        let mut off = buses.clone();
        off[0].config.muted = true;
        assert_eq!(unheard(&source, &off), Some(Unheard::BusesOff));
        source.sends.push("astream1".into());
        assert_eq!(unheard(&source, &off), None, "Bus A is on");
        // A send to a bus that is not there goes nowhere.
        source.sends = vec!["gone".into()];
        assert_eq!(unheard(&source, &buses), Some(Unheard::Nowhere));
        source.sends = vec!["amaster1".into(), "gone".into()];
        assert_eq!(unheard(&source, &off), Some(Unheard::BusesOff));
    }

    /// Its meter shows what it plays in the colour that says why — blue for
    /// sent nowhere, pink for silenced — and the usual colours when heard.
    #[test]
    fn a_source_not_heard_shows_what_it_plays_in_its_colour() {
        let painted = |source: AudioSourceSnapshot| {
            let mut data = mixer_data();
            data.audio_mix.sources[0] = source;
            let mut actions = UIActions::new();
            let mut harness = harness(&data, &mut actions);
            harness.run();
            let colours: Vec<egui::Color32> = harness
                .output()
                .shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::Shape::Rect(r) => Some(r.fill),
                    _ => None,
                })
                .collect();
            let blue = colours.contains(&Unheard::Nowhere.colour());
            let pink = colours.contains(&Unheard::Muted.colour());
            // Unheard, its readout is what it plays — "Plays" — not the peak
            // of what was heard of it.
            let says_plays =
                harness.output().shapes.iter().any(
                    |c| matches!(&c.shape, egui::Shape::Text(t) if t.galley.job.text == "Plays"),
                );
            assert_eq!(says_plays, blue || pink, "its readout");
            (blue, pink)
        };
        let mut source = clip("a0000001", "music.mp3");
        source.muted = false;
        source.auto = false;
        source.signal_db = [-18.0, -20.0];
        source.meter_db = [-18.0, -20.0];
        assert_eq!(painted(source.clone()), (false, false), "heard");
        source.sends.clear();
        assert_eq!(painted(source.clone()), (true, false), "sent nowhere");
        source.sends = vec!["amaster1".into()];
        source.muted = true;
        source.meter_db = [-96.0, -96.0];
        assert_eq!(painted(source), (false, true), "its sound off");
    }

    /// A clip's strip is named by its input's number and its name's
    /// beginning, cut short with "…" — not centred, its middle showing.
    #[test]
    fn a_long_name_shows_its_number_and_beginning() {
        let mut data = mixer_data();
        let long = "1_Forward_Momentum_pertrauka_su_muzika.mp4";
        data.audio_mix.sources[0].name = long.into();
        let mut actions = UIActions::new();
        let mut harness = harness(&data, &mut actions);
        harness.run();
        let title = format!("1  {long}");
        let header = harness.get_by_label(&title).rect();
        let drawn: Vec<(String, egui::Rect)> = harness
            .output()
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) if text.galley.job.text == title => Some((
                    text.galley
                        .rows
                        .iter()
                        .flat_map(|r| r.glyphs.iter().map(|g| g.chr))
                        .collect(),
                    text.visual_bounding_rect(),
                )),
                _ => None,
            })
            .collect();
        let [(shown, at)] = drawn.as_slice() else {
            panic!("the strip's name drawn once: {drawn:?}");
        };
        assert!(shown.starts_with("1  1_Forw"), "its beginning: {shown:?}");
        assert!(
            shown.ends_with('…') && shown.len() < title.len(),
            "cut short: {shown:?}"
        );
        assert!(
            header.expand(1.0).contains_rect(*at),
            "within {header:?}: {at:?}"
        );
    }

    /// A clip plays and pauses from its strip, green while it plays: what
    /// plays is seen, and stopped, in the mixer — its pause a Stop, which
    /// fades its sound out first.
    #[test]
    fn a_clip_plays_and_pauses_from_its_strip() {
        let mut data = mixer_data();
        let deck = data.channels[0].decks[0].uuid.clone();
        data.audio_mix.sources[0].kind = AudioSourceKind::Clip {
            deck_uuid: deck.clone(),
        };
        data.channels[0].decks[0].video_playback = Some(crate::usecases::ui::VideoPlaybackUI {
            playing: true,
            position: 20.0,
            duration: 60.0,
            speed: 1.0,
            effective_speed: 1.0,
            position_offset: 0.0,
            loop_mode: crate::video::LoopMode::Loop,
            in_point: 0.0,
            out_point: 0.0,
            frame_rate: 25.0,
            transport_sync: crate::video::DeckTransportSync::default(),
            hardware_decode: false,
            auto: crate::engine::value::video::AutoPlayback::default(),
            sound_only: true,
        });
        let actions = run(&data, &["Pause the clip"]);
        assert!(
            matches!(
                actions.commands.as_slice(),
                [EngineCommand::StopWithFade { deck_uuid, secs: None }] if *deck_uuid == deck
            ),
            "{:?}",
            actions.commands
        );
        // A microphone has none.
        let mut actions = UIActions::new();
        let mut harness = harness(&data, &mut actions);
        harness.run();
        assert_eq!(harness.query_all_by_label("Pause the clip").count(), 1);
        assert_eq!(harness.query_all_by_label("Play the clip").count(), 0);
    }

    /// A playlist's strip plays it, and stops it with a Stop; a Stop's
    /// right-click chooses how long it fades — or a cut.
    #[test]
    fn a_playlist_plays_and_stops_from_its_strip() {
        let mut data = mixer_data();
        let deck = data.channels[0].decks[0].uuid.clone();
        data.audio_mix.sources[0].kind = AudioSourceKind::Clip {
            deck_uuid: deck.clone(),
        };
        let list = |playing| crate::engine::value::playlist::PlaylistSnapshot {
            items: vec![crate::engine::value::playlist::PlaylistItem::new("/a.mp3")],
            settings: crate::engine::value::playlist::PlaylistSettings::default(),
            playing,
            shown: Some(0),
            coming: None,
            next_ready: None,
            failed: Vec::new(),
            remaining: None,
        };
        data.channels[0].decks[0].playlist = Some(list(false));
        let actions = run(&data, &["Play the playlist"]);
        assert!(
            matches!(
                actions.commands.as_slice(),
                [EngineCommand::SetPlaylistPlaying { deck_uuid, playing: true }] if *deck_uuid == deck
            ),
            "{:?}",
            actions.commands
        );
        data.channels[0].decks[0].playlist = Some(list(true));
        let actions = run(&data, &["Stop the playlist"]);
        assert!(
            matches!(
                actions.commands.as_slice(),
                [EngineCommand::StopWithFade { deck_uuid, secs: None }] if *deck_uuid == deck
            ),
            "{:?}",
            actions.commands
        );
        let mut actions = UIActions::new();
        {
            let mut harness = harness(&data, &mut actions);
            harness.run();
            harness.get_by_label("Stop the playlist").click_secondary();
            harness.run();
            harness.get_by_label("Fade 1 s").click();
            harness.run();
        }
        assert!(
            matches!(
                actions.commands.as_slice(),
                [EngineCommand::SetStopFade { secs }] if (*secs - 1.0).abs() < 1e-6
            ),
            "{:?}",
            actions.commands
        );
    }

    /// The mixer in a panel `size`, drawn.
    fn rect_of(data: &UIData, size: egui::Vec2, label: &str) -> Vec<egui::Rect> {
        let mut actions = UIActions::new();
        let (data_ref, actions_ref) = (data, &mut actions);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(size)
            .build_ui(move |ui| render_audio_mixer_section(ui, data_ref, actions_ref));
        harness.run();
        harness.get_all_by_label(label).map(|n| n.rect()).collect()
    }

    /// However many buses, a strip is tall enough for its buttons and its
    /// rows of sends: the first send never lies on its On button.
    #[test]
    fn many_buses_leave_the_on_button_clear_of_the_sends() {
        let mut data = mixer_data();
        for i in 0..8 {
            data.audio_mix
                .buses
                .push(bus(&format!("abus000{i}"), &format!("Bus {i}")));
        }
        let size = egui::vec2(1400.0, 600.0);
        let on = rect_of(&data, size, "On Lectern mic")[0];
        let send = rect_of(&data, size, "Send Lectern mic to Master")[0];
        assert!(on.bottom() <= send.top(), "{on:?} over {send:?}");
    }

    /// The column of **+ Input** and **+ Bus** wraps onto the next row like a
    /// strip, and a section's name goes with its first strip.
    #[test]
    fn the_add_column_and_section_names_wrap_with_the_strips() {
        let data = mixer_data();
        // Two strips a row, and room after the outputs for INPUTS but not
        // its first strip; none after the last input for + Bus.
        let size = egui::vec2(340.0, 900.0);
        let bus = rect_of(&data, size, "+ Bus")[0];
        let last = rect_of(&data, size, "On Lectern mic")[0];
        assert!(bus.right() <= 340.0, "+ Bus inside the panel: {bus:?}");
        assert!(
            bus.top() > last.bottom(),
            "+ Bus under the last strip: {bus:?}"
        );
        let inputs = rect_of(&data, size, "INPUTS")[0];
        let first = rect_of(&data, size, "1  intro.mp4")[0];
        assert!(
            (inputs.top() - first.top()).abs() < 1.0,
            "INPUTS on its first strip's row: {inputs:?}, {first:?}"
        );
        assert!(
            first.right() <= 340.0,
            "the first input inside the panel: {first:?}"
        );
    }

    /// Strips keep their own size however tall the panel is, and as many go
    /// across as fit, row after row — scrolled up and down, not sideways.
    #[test]
    fn strips_keep_their_size_and_wrap_into_rows() {
        let data = mixer_data();
        let mut actions = UIActions::new();
        let (data_ref, actions_ref) = (&data, &mut actions);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(420.0, 900.0))
            .build_ui(move |ui| render_audio_mixer_section(ui, data_ref, actions_ref));
        harness.run();
        let strip = harness.get_by_label("OUTPUTS").rect();
        assert!(
            (strip.height() - STRIP_HEIGHT).abs() < 1.0,
            "{} tall in a 900 panel",
            strip.height()
        );
        let master = harness.get_by_label("Master").rect();
        let mic = harness.get_by_label("Lectern mic").rect();
        assert!(
            mic.top() > master.bottom() + STRIP_HEIGHT / 2.0,
            "the inputs a row below: {mic:?} against {master:?}"
        );
        assert!(mic.right() <= 420.0, "none off to the side");
    }

    fn run(data: &UIData, clicks: &[&str]) -> UIActions {
        let mut actions = UIActions::new();
        {
            let mut harness = harness(data, &mut actions);
            harness.run();
            for click in clicks {
                harness.get_by_label(click).click();
                harness.run_steps(3);
            }
        }
        actions
    }

    fn pushed(actions: &UIActions, what: impl Fn(&EngineCommand) -> bool) -> bool {
        actions.commands.iter().any(what)
    }

    /// An audio bus's name offers Rename… on a right-click — Master's too —
    /// and asks for the new name; a double-click does the same.
    #[test]
    fn settings_views_share_controls_and_remember_the_last_view_without_commands() {
        let data = mixer_data();
        let mut actions = UIActions::new();
        {
            let mut harness = harness(&data, &mut actions);
            harness.run();
            harness.get_by_label("Settings Master").click();
            harness.run();
            let expand = harness.get_by_label("Expand audio settings").rect();
            let close = harness.get_by_label("Close audio settings").rect();
            assert!(expand.right() <= close.left());
            assert!((expand.center().y - close.center().y).abs() < 1.0);
            harness.get_by_label("Expand audio settings").click();
            harness.run();
            let restore = harness.get_by_label("Compact audio settings").rect();
            let close = harness.get_by_label("Close audio settings").rect();
            assert!(restore.right() <= close.left());
            let category = harness.get_by_label("General").rect();
            let content = harness.get_by_label("General settings").rect();
            assert!(category.right() < content.left());
            harness.get_by_label("General").click();
            harness.run();
            harness.get_by_value("Out: none");
            harness.get_by_value("0 ms");
            harness.get_by_label("Close audio settings").click();
            harness.run();
            harness.get_by_label("Settings Master").click();
            harness.run();
            harness.get_by_label("Compact audio settings").click();
            harness.run();
            harness.get_by_label("Expand audio settings");
            assert!(harness.query_by_label("General settings").is_none());
            harness.get_by_value("Out: none");
        }
        assert!(actions.commands.is_empty());
    }

    #[test]
    fn dynamics_navigation_is_local_and_enable_targets_only_the_selected_bus() {
        let data = mixer_data();
        let mut actions = UIActions::new();
        {
            let mut harness = harness(&data, &mut actions);
            harness.run();
            for label in ["Settings Master", "Expand audio settings", "Processing"] {
                harness.get_by_label(label).click();
                harness.run();
            }
            assert!(
                harness.get_by_label("General").rect().top()
                    < harness.get_by_label("Processing").rect().top()
            );
            harness.get_by_label("Pre FX");
            harness.get_by_label("Post FX");
            harness.get_by_label("Enable compressor").click();
            harness.run();
        }
        assert_eq!(actions.commands.len(), 1, "{:?}", actions.commands);
        assert!(pushed(
            &actions,
            |command| matches!(command,EngineCommand::SetAudioBusCompressor{uuid,config}
            if uuid=="amaster1" && config.enabled)
        ));
    }

    #[test]
    fn dynamics_reset_targets_the_source_and_disables_compression() {
        let mut data = mixer_data();
        data.audio_mix.sources[0].dynamics.config.enabled = true;
        data.audio_mix.sources[0].dynamics.config.ratio = 9.0;
        let uuid = data.audio_mix.sources[0].uuid.clone();
        let name = data.audio_mix.sources[0].name.clone();
        let mut actions = UIActions::new();
        {
            let mut harness = harness(&data, &mut actions);
            harness.run();
            for label in [
                format!("Settings {name}"),
                "Expand audio settings".into(),
                "Processing".into(),
            ] {
                harness.get_by_label(&label).click();
                harness.run();
            }
            // Below the gate and the leveler: scrolled to, as an operator would.
            harness.get_by_label("Reset compressor").scroll_to_me();
            harness.run();
            harness.get_by_label("Reset compressor").click();
            harness.run();
        }
        assert_eq!(actions.commands.len(), 1, "{:?}", actions.commands);
        assert!(pushed(
            &actions,
            |command| matches!(command,EngineCommand::SetAudioSourceCompressor{uuid:target,config}
            if target==&uuid && *config==crate::audio_mix::CompressorConfig::default())
        ));
    }

    #[test]
    fn meter_scale_and_colours_distinguish_headroom_from_full_scale() {
        assert_eq!(meter_travel(0.0), 1.0);
        assert!((meter_travel(-6.0) - 0.9).abs() < 1e-6);
        assert_eq!(meter_travel(-96.0), 0.0);
        assert_eq!(meter_travel(12.0), 1.0);
        assert_ne!(meter_color(-6.0), meter_color(0.0));
        assert_eq!(peak_text(-6.0), "-6.0");
        assert_eq!(peak_text(-96.0), "−∞");
        let layout = StripLayout::new(
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(STRIP_WIDTH, 400.0)),
            true,
            SEND_ROW,
        );
        assert!(layout.fader.right() < layout.meter.left());
        assert!(layout.fader.width() >= 40.0);
    }

    #[test]
    fn clicking_a_strip_meter_only_resets_that_targets_peak() {
        let data = mixer_data();
        let actions = run(&data, &["Reset peak Master", "Reset peak Lectern mic"]);
        assert_eq!(actions.commands.len(), 2);
        assert!(pushed(
            &actions,
            |command| matches!(command,EngineCommand::ResetAudioMeter{uuid,bus:true} if uuid=="amaster1")
        ));
        assert!(pushed(
            &actions,
            |command| matches!(command,EngineCommand::ResetAudioMeter{uuid,bus:false} if uuid=="mic00001")
        ));
    }

    #[test]
    fn settings_can_be_moved_by_the_shared_header_and_closed_without_audio_commands() {
        let data = mixer_data();
        let mut actions = UIActions::new();
        {
            let mut harness = harness(&data, &mut actions);
            harness.run();
            harness.get_by_label("Settings Master").click();
            harness.run();
            let before = harness.get_by_label("Close audio settings").rect();
            let start = before.center() - egui::vec2(130.0, 0.0);
            let offset = egui::vec2(35.0, 25.0);
            harness.event(egui::Event::PointerMoved(start));
            harness.event(egui::Event::PointerButton {
                pos: start,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            });
            harness.run_steps(3);
            harness.event(egui::Event::PointerMoved(start + offset));
            harness.run_steps(3);
            harness.event(egui::Event::PointerButton {
                pos: start + offset,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            });
            harness.run_steps(3);
            let after = harness.get_by_label("Close audio settings").rect();
            assert!((after.center() - before.center() - offset).length() < 2.0);
            harness.get_by_label("Close audio settings").click();
            harness.run();
            assert!(harness.query_by_label("Expand audio settings").is_none());
        }
        assert!(actions.commands.is_empty());
    }

    #[test]
    fn an_audio_bus_can_be_renamed_from_its_name() {
        let data = mixer_data();
        let mut actions = UIActions::new();
        let mut harness = harness(&data, &mut actions);
        harness.run();
        harness.get_by_label("Bus A").click_secondary();
        harness.run_steps(3);
        harness.get_by_label("Rename bus…").click();
        harness.run_steps(3);
        assert_eq!(
            super::super::rename::renaming(&harness.ctx).as_deref(),
            Some("astream1")
        );
        harness.get_by_label("Master").click_secondary();
        harness.run_steps(3);
        harness.get_by_label("Rename bus…").click();
        harness.run_steps(3);
        assert_eq!(
            super::super::rename::renaming(&harness.ctx).as_deref(),
            Some("amaster1")
        );
    }

    #[test]
    fn the_strips_are_laid_out_as_vmix_outputs_then_inputs() {
        let data = mixer_data();
        let mut actions = UIActions::new();
        let harness = harness(&data, &mut actions);
        let x = |label: &str| harness.get_by_label(label).rect().center().x;
        assert!(x("OUTPUTS") < x("Master"));
        assert!(x("Master") < x("Bus A"));
        assert!(x("Bus A") < x("INPUTS"));
        assert!(x("INPUTS") < x("1  intro.mp4"));
        assert!(x("1  intro.mp4") < x("Lectern mic"));
        // Buttons stacked beside the fader, bus buttons below.
        let y = |label: &str| harness.get_by_label(label).rect().center().y;
        assert!(y("Settings intro.mp4") < y("Solo intro.mp4"));
        assert!(y("Solo intro.mp4") < y("Audio Auto intro.mp4"));
        assert!(y("Audio Auto intro.mp4") < y("On intro.mp4"));
        assert!(y("On intro.mp4") < y("Send intro.mp4 to Master"));
    }

    #[test]
    fn the_bus_buttons_are_lettered_m_a_b() {
        assert_eq!(bus_letter("Master", 0), "M");
        assert_eq!(bus_letter("Bus A", 1), "A");
        assert_eq!(bus_letter("STREAM", 2), "STR");
        assert_eq!(next_bus_name(1), "Bus A");
        assert_eq!(next_bus_name(3), "Bus C");
    }

    #[test]
    fn a_bus_button_sends_the_source_to_that_bus() {
        let data = mixer_data();
        let actions = run(&data, &["Send intro.mp4 to Bus A"]);
        assert!(
            pushed(&actions, |c| matches!(
                c,
                EngineCommand::SetAudioSend { uuid, bus_uuid, on: true }
                    if uuid == "a0000001" && bus_uuid == "astream1"
            )),
            "{:?}",
            actions.commands
        );
    }

    #[test]
    fn the_arrows_switch_audio_auto() {
        let data = mixer_data();
        let actions = run(&data, &["Audio Auto intro.mp4"]);
        assert!(
            pushed(&actions, |c| matches!(
                c,
                EngineCommand::SetAudioAuto { uuid, auto: false } if uuid == "a0000001"
            )),
            "{:?}",
            actions.commands
        );
    }

    #[test]
    fn a_microphone_has_no_audio_auto_since_it_never_goes_on_air() {
        let data = mixer_data();
        let mut actions = UIActions::new();
        let harness = harness(&data, &mut actions);
        assert!(harness.query_by_label("Audio Auto Lectern mic").is_none());
        harness.get_by_label("On Lectern mic");
    }

    #[test]
    fn the_speaker_turns_the_source_on_and_off() {
        let data = mixer_data();
        let actions = run(&data, &["On intro.mp4", "On Lectern mic"]);
        assert!(pushed(&actions, |c| matches!(
            c,
            EngineCommand::SetAudioSourceMute { uuid, muted: false } if uuid == "a0000001"
        )));
        assert!(pushed(&actions, |c| matches!(
            c,
            EngineCommand::SetAudioSourceMute { uuid, muted: true } if uuid == "mic00001"
        )));
    }

    #[test]
    fn s_solos_a_source_to_the_headphones() {
        let data = mixer_data();
        let actions = run(&data, &["Solo intro.mp4"]);
        assert!(pushed(&actions, |c| matches!(
            c,
            EngineCommand::SetAudioSolo { uuid, solo: true } if uuid == "a0000001"
        )));
    }

    /// Drag the fader labelled `label` up by 40 points.
    fn drag_up(harness: &mut egui_kittest::Harness<'_>, label: &str) {
        let rect = harness.get_by_label(label).rect();
        let from = egui::pos2(rect.center().x, rect.center().y);
        harness.hover_at(from);
        harness.run_steps(2);
        harness.drag_at(from);
        harness.run_steps(2);
        for step in 1..=4 {
            harness.hover_at(from - egui::vec2(0.0, 10.0 * step as f32));
            harness.run_steps(2);
        }
        harness.drop_at(from - egui::vec2(0.0, 40.0));
        harness.run_steps(2);
    }

    /// A fader reads "off" only at its off stop: a level of −70 (set through
    /// the API) is still heard, and says so.
    #[test]
    fn a_fader_reads_off_only_when_off() {
        assert_eq!(db_text(-96.0), "off");
        assert_eq!(db_text(-70.0), "-70.0");
        assert_eq!(db_text(0.0), "+0.0");
    }

    /// Sends on the faders for a bus since removed: the faders go back to
    /// the main mix, and the choice is forgotten.
    #[test]
    fn sends_on_faders_for_a_removed_bus_are_forgotten() {
        let data = mixer_data();
        let mut actions = UIActions::new();
        let mut harness = harness(&data, &mut actions);
        set_sends_on_faders(&harness.ctx, Some("gone0001"));
        harness.run();
        assert!(harness.query_by_label("SENDS → GONE").is_none());
        harness.get_by_label("Level intro.mp4");
        assert_eq!(sends_on_faders(&harness.ctx), None);
    }

    /// A bus's sends on the faders (from its right-click menu): the inputs'
    /// spine says so, and a fader moves the input's level to that bus — not
    /// its own, and not turning the send on; a click on the spine goes back.
    #[test]
    fn a_buses_sends_go_on_the_faders_and_back() {
        let data = mixer_data();
        let mut actions = UIActions::new();
        {
            let mut harness = harness(&data, &mut actions);
            harness.run();
            harness.get_by_label("Bus A").click_secondary();
            harness.run_steps(3);
            harness.get_by_label("Sends on the faders").click();
            harness.run_steps(3);
            harness.get_by_label("SENDS → BUS A");
            drag_up(&mut harness, "Level intro.mp4 to Bus A");
            harness.get_by_label("SENDS → BUS A").click();
            harness.run_steps(3);
            assert!(
                harness.query_by_label("SENDS → BUS A").is_none(),
                "back to the main mix"
            );
            harness.get_by_label("Level intro.mp4");
        }
        assert!(
            pushed(&actions, |c| matches!(
                c,
                EngineCommand::SetAudioSendSettings { uuid, bus_uuid, on: None, gain_db: Some(db), mode: None }
                    if uuid == "a0000001" && bus_uuid == "astream1" && *db > 0.5
            )),
            "{:?}",
            actions.commands
        );
        assert!(
            !pushed(&actions, |c| matches!(
                c,
                EngineCommand::SetAudioSourceGain { .. }
            )),
            "the input's own level left alone: {:?}",
            actions.commands
        );
    }

    #[test]
    fn dragging_a_fader_up_raises_the_level() {
        let data = mixer_data();
        let mut actions = UIActions::new();
        {
            let mut harness = harness(&data, &mut actions);
            harness.run_steps(2);
            let rect = harness.get_by_label("Level intro.mp4").rect();
            let from = egui::pos2(rect.center().x, rect.center().y);
            harness.hover_at(from);
            harness.run_steps(2);
            harness.drag_at(from);
            harness.run_steps(2);
            for step in 1..=4 {
                harness.hover_at(from - egui::vec2(0.0, 10.0 * step as f32));
                harness.run_steps(2);
            }
            harness.drop_at(from - egui::vec2(0.0, 40.0));
            harness.run_steps(2);
        }
        let last = actions
            .commands
            .iter()
            .rev()
            .find_map(|c| match c {
                EngineCommand::SetAudioSourceGain { uuid, gain_db } if uuid == "a0000001" => {
                    Some(*gain_db)
                }
                _ => None,
            })
            .expect("the fader moved");
        assert!(last > 0.5, "up from 0 dB: {last}");
    }

    #[test]
    fn double_clicking_the_balance_centres_it() {
        let mut data = mixer_data();
        data.audio_mix.sources[0].balance = -0.5;
        let mut actions = UIActions::new();
        {
            let mut harness = harness(&data, &mut actions);
            harness.run();
            let at = harness.get_by_label("Balance intro.mp4").rect().center();
            harness.hover_at(at);
            harness.run();
            for _ in 0..2 {
                harness.drag_at(at);
                harness.step();
                harness.event(egui::Event::PointerButton {
                    pos: at,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                });
                harness.step();
            }
        }
        assert!(
            pushed(&actions, |c| matches!(
                c,
                EngineCommand::SetAudioBalance { uuid, balance } if uuid == "a0000001" && balance.abs() < 1e-6
            )),
            "{:?}",
            actions.commands
        );
    }

    #[test]
    fn the_travel_of_a_fader_puts_0_db_three_quarters_up() {
        assert!((db_to_travel(0.0) - 0.76).abs() < 1e-6);
        assert!(db_to_travel(-96.0).abs() < 1e-6);
        assert!((db_to_travel(12.0) - 1.0).abs() < 1e-6);
        for db in [-50.0, -25.0, -7.5, 0.0, 3.0, 12.0] {
            assert!((travel_to_db(db_to_travel(db)) - db).abs() < 1e-3, "{db}");
        }
        assert!((travel_to_db(0.0) + 96.0).abs() < 1e-6, "the bottom is off");
    }

    #[test]
    fn a_source_on_air_shows_red() {
        let mut data = mixer_data();
        data.audio_mix.sources[0].on_air = 1.0;
        data.audio_mix.sources[0].muted = false;
        let mut actions = UIActions::new();
        let mut harness = harness(&data, &mut actions);
        harness.run();
        let image = harness.render().expect("rendered");
        let rect = harness.get_by_label("1  intro.mp4").rect();
        let ppp = harness.ctx.pixels_per_point();
        let px = image.get_pixel(
            ((rect.left() + 4.0) * ppp) as u32,
            ((rect.top() + 4.0) * ppp) as u32,
        );
        assert!(px[0] > 120 && px[1] < 60, "red header: {px:?}");
    }

    #[test]
    fn the_settings_pick_where_audio_auto_looks() {
        // The fixture's video bus is TV.
        let data = mixer_data();
        let mut actions = UIActions::new();
        {
            let mut harness = harness(&data, &mut actions);
            harness.run();
            harness.get_by_label("Settings intro.mp4").click();
            harness.run();
            harness.get_by_value("Main or any bus").click();
            harness.run();
            harness.get_by_label("TV").click();
            harness.run();
        }
        assert!(
            pushed(&actions, |c| matches!(
                c,
                EngineCommand::SetAudioFollow { uuid, bus_uuid: Some(b) }
                    if uuid == "a0000001" && b == "bus00001"
            )),
            "{:?}",
            actions.commands
        );
    }

    /// The fixture's mixer with an NDI source's strip, held by the first
    /// layer of Ch A and shown by `also` too.
    fn with_live(also: &[&str]) -> UIData {
        let mut data = mixer_data();
        let mut live = clip("a0000001", "MEETING (Active Speaker)");
        live.kind = AudioSourceKind::Live {
            deck_uuid: "a0000001".into(),
            also: also.iter().map(|d| (*d).to_string()).collect(),
        };
        data.audio_mix.sources = vec![live];
        data
    }

    /// The show says whether sound that arrives with a live input starts
    /// with Audio Auto: in the + Input menu, ticked unless the show has it
    /// start off.
    #[test]
    fn the_show_says_whether_new_live_sound_starts_with_audio_auto() {
        let choice = NEW_LIVE_SOUND;
        let mut data = mixer_data();
        let actions = run(&data, &["+ Input", choice]);
        assert!(
            matches!(
                actions.commands.as_slice(),
                [EngineCommand::SetLiveSoundStartsOff { off: true }]
            ),
            "{:?}",
            actions.commands
        );
        data.audio_mix.live_starts_off = true;
        let actions = run(&data, &["+ Input", choice]);
        assert!(
            matches!(
                actions.commands.as_slice(),
                [EngineCommand::SetLiveSoundStartsOff { off: false }]
            ),
            "{:?}",
            actions.commands
        );
    }

    /// A live source's strip has the show's choice in its settings, where
    /// its own Audio Auto is — and no Remove: it goes with its input.
    #[test]
    fn a_live_strips_settings_hold_the_shows_choice_and_no_remove() {
        let data = with_live(&[]);
        let mut actions = UIActions::new();
        {
            let mut harness = harness(&data, &mut actions);
            harness.run();
            harness.get_by_label("Settings MEETING (Active Speaker)").click();
            harness.run();
            harness.get_by_label("Sound on while on air (Audio Auto)");
            assert!(harness.query_by_label("Remove input").is_none());
            harness.get_by_label(NEW_LIVE_SOUND).click();
            harness.run();
        }
        assert!(
            matches!(
                actions.commands.as_slice(),
                [EngineCommand::SetLiveSoundStartsOff { off: true }]
            ),
            "{:?}",
            actions.commands
        );
    }

    /// One strip for a source several inputs show says so, naming the
    /// others once each — two inputs called the same are two; a source of
    /// one input says nothing of it.
    #[test]
    fn a_live_strip_names_the_other_inputs_showing_its_source() {
        let alone = with_live(&[]);
        let said = describe(&alone.audio_mix.sources[0], &alone);
        assert_eq!(
            said,
            "MEETING (Active Speaker) on Ch A: the sound that comes with its picture"
        );
        // A second layer of Ch A itself, and two of Ch B.
        let shared = with_live(&["a0000002", "b0000001", "b0000002"]);
        let said = describe(&shared.audio_mix.sources[0], &shared);
        assert!(said.starts_with("MEETING (Active Speaker) on Ch A: the sound that comes"), "{said}");
        assert!(said.contains("— one strip for it, also shown on Ch B:"), "{said}");
        assert_eq!(said.matches("Ch B").count(), 1, "{said}");
        assert!(said.ends_with("while any of them is on air where its Audio Auto looks"), "{said}");
        // Only layers of its own input beside it: nothing to name.
        let within = with_live(&["a0000002"]);
        let said = describe(&within.audio_mix.sources[0], &within);
        assert!(said.ends_with("one strip for every layer showing it"), "{said}");
        // Another input called as its own is another input still.
        let mut twins = with_live(&["b0000001"]);
        twins.channels[1].name = "Ch A".into();
        let said = describe(&twins.audio_mix.sources[0], &twins);
        assert!(said.contains("also shown on Ch A:"), "{said}");
    }

    /// A bus is made a monitor mix in its ⚙.
    #[test]
    fn a_bus_is_made_a_monitor_mix_in_its_settings() {
        let data = mixer_data();
        let mut actions = UIActions::new();
        {
            let mut harness = harness(&data, &mut actions);
            harness.run();
            harness.get_by_label("Settings Bus A").click();
            harness.run();
            harness
                .get_by_label("Monitor mix (before the faders)")
                .click();
            harness.run();
        }
        assert!(
            pushed(&actions, |c| matches!(
                c,
                EngineCommand::SetAudioBusPreFader { uuid, pre_fader: true } if uuid == "astream1"
            )),
            "{:?}",
            actions.commands
        );
    }

    /// A source's send to a bus is turned on in its ⚙, its level and point
    /// kept as they were.
    #[test]
    fn a_sources_send_is_turned_on_in_its_settings() {
        let data = mixer_data();
        let mic = data
            .audio_mix
            .sources
            .iter()
            .find(|s| s.uuid == "mic00001")
            .expect("mic");
        assert!(
            !mic.sends.contains(&"astream1".to_string()),
            "not sent to Bus A yet"
        );
        let mut actions = UIActions::new();
        {
            let mut harness = harness(&data, &mut actions);
            harness.run();
            for label in ["Settings Lectern mic", "Expand audio settings"] {
                harness.get_by_label(label).click();
                harness.run();
            }
            // The send's tick, not the bus's strip.
            harness
                .get_by(|n| {
                    n.role() == egui::accesskit::Role::CheckBox
                        && n.label().as_deref() == Some("Bus A")
                })
                .scroll_to_me();
            harness.run();
            harness
                .get_by(|n| {
                    n.role() == egui::accesskit::Role::CheckBox
                        && n.label().as_deref() == Some("Bus A")
                })
                .click();
            harness.run();
        }
        assert!(
            pushed(&actions, |c| matches!(
                c,
                EngineCommand::SetAudioSendSettings { uuid, bus_uuid, on: Some(true), gain_db: None, mode: None }
                    if uuid == "mic00001" && bus_uuid == "astream1"
            )),
            "{:?}",
            actions.commands
        );
    }

    /// A bus playing on a device is switched Live in its ⚙, and its buffer
    /// chosen there; one playing nowhere cannot be.
    #[test]
    fn a_bus_is_switched_live_in_its_settings() {
        let mut data = mixer_data();
        data.audio_mix.buses[1].config.device = Some("USB Mixer".into());
        let mut actions = UIActions::new();
        {
            let mut harness = harness(&data, &mut actions);
            harness.run();
            harness.get_by_label("Settings Bus A").click();
            harness.run();
            harness.get_by_label("Live").click();
            harness.run();
        }
        assert!(
            pushed(&actions, |c| matches!(
                c,
                EngineCommand::SetAudioBusLive { uuid, live: true, frames: None } if uuid == "astream1"
            )),
            "{:?}",
            actions.commands
        );
        data.audio_mix.buses[1].config.live = true;
        let mut actions = UIActions::new();
        {
            let mut harness = harness(&data, &mut actions);
            harness.run();
            harness.get_by_label("Settings Bus A").click();
            harness.run();
            harness.get_by_value("64 (1.3 ms)").click();
            harness.run();
            harness.get_by_label("128 (2.7 ms)").click();
            harness.run();
        }
        assert!(
            pushed(&actions, |c| matches!(
                c,
                EngineCommand::SetAudioBusLive { uuid, live: true, frames: Some(128) } if uuid == "astream1"
            )),
            "{:?}",
            actions.commands
        );
    }

    /// A bus's effect is chosen from the installed ones in its settings,
    /// and bypassed there.
    #[test]
    fn a_bus_effect_is_chosen_in_its_settings() {
        let mut data = mixer_data();
        data.audio_mix.effects = std::sync::Arc::new(vec![crate::audio_mix::AudioEffect {
            name: "AULowpass".into(),
            manufacturer: "Apple".into(),
            version: "1.6.0".into(),
            component: "aufx:lpas:appl".into(),
            has_view: false,
        }]);
        let mut actions = UIActions::new();
        {
            let mut harness = harness(&data, &mut actions);
            harness.run();
            harness.get_by_label("Settings Bus A").click();
            harness.run();
            harness.get_by_value("None").click();
            harness.run();
            harness.get_by_label("Apple — AULowpass").click();
            harness.run();
        }
        assert!(
            pushed(&actions, |c| matches!(
                c,
                EngineCommand::SetAudioBusInsert { uuid, component: Some(c) }
                    if uuid == "astream1" && c == "aufx:lpas:appl"
            )),
            "{:?}",
            actions.commands
        );
        data.audio_mix.buses[1].config.insert = Some(crate::audio_mix::AudioInsertConfig {
            component: "aufx:lpas:appl".into(),
            name: "AULowpass".into(),
            bypass: false,
            settings: None,
        });
        data.audio_mix.buses[1].insert_status = Some(crate::audio_mix::AudioInsertStatus {
            state: "playing".into(),
            why: None,
            late_blocks: 0,
            latency_ms: 20.0,
        });
        let mut actions = UIActions::new();
        {
            let mut harness = harness(&data, &mut actions);
            harness.run();
            harness.get_by_label("Settings Bus A").click();
            harness.run();
            harness.get_by_label("Bypass").click();
            harness.run();
            harness.get_by_label("Open").click();
            harness.run();
        }
        assert!(
            pushed(&actions, |c| matches!(
                c,
                EngineCommand::OpenAudioBusInsert { uuid } if uuid == "astream1"
            )),
            "{:?}",
            actions.commands
        );
        assert!(
            pushed(&actions, |c| matches!(
                c,
                EngineCommand::SetAudioBusInsertBypass { uuid, bypass: true } if uuid == "astream1"
            )),
            "{:?}",
            actions.commands
        );
    }

    /// A source's gate is switched on in its processing settings.
    #[test]
    fn a_sources_gate_is_switched_on_in_its_processing() {
        let data = mixer_data();
        let mut actions = UIActions::new();
        {
            let mut harness = harness(&data, &mut actions);
            harness.run();
            for label in [
                "Settings Lectern mic",
                "Expand audio settings",
                "Processing",
            ] {
                harness.get_by_label(label).click();
                harness.run();
            }
            harness.get_by_label("Gate").click();
            harness.run();
        }
        assert!(
            pushed(&actions, |c| matches!(
                c,
                EngineCommand::SetAudioSourceGate { uuid, config } if uuid == "mic00001" && config.enabled
            )),
            "{:?}",
            actions.commands
        );
    }

    /// A source's EQ is switched on in its processing settings.
    #[test]
    fn a_sources_eq_is_switched_on_in_its_processing() {
        let data = mixer_data();
        let mut actions = UIActions::new();
        {
            let mut harness = harness(&data, &mut actions);
            harness.run();
            for label in [
                "Settings Lectern mic",
                "Expand audio settings",
                "Processing",
            ] {
                harness.get_by_label(label).click();
                harness.run();
            }
            harness.get_by_label("EQ").scroll_to_me();
            harness.run();
            harness.get_by_label("EQ").click();
            harness.run();
        }
        assert!(
            pushed(&actions, |c| matches!(
                c,
                EngineCommand::SetAudioSourceEq { uuid, config } if uuid == "mic00001" && config.enabled
            )),
            "{:?}",
            actions.commands
        );
    }

    /// A source's de-esser is switched on in its processing settings.
    #[test]
    fn a_sources_de_esser_is_switched_on_in_its_processing() {
        let data = mixer_data();
        let mut actions = UIActions::new();
        {
            let mut harness = harness(&data, &mut actions);
            harness.run();
            for label in [
                "Settings Lectern mic",
                "Expand audio settings",
                "Processing",
            ] {
                harness.get_by_label(label).click();
                harness.run();
            }
            harness.get_by_label("De-esser").scroll_to_me();
            harness.run();
            harness.get_by_label("De-esser").click();
            harness.run();
        }
        assert!(
            pushed(&actions, |c| matches!(
                c,
                EngineCommand::SetAudioSourceDeEsser { uuid, config } if uuid == "mic00001" && config.enabled
            )),
            "{:?}",
            actions.commands
        );
    }

    /// Opening the processing settings changes nothing: a saved band at a
    /// frequency any band takes (a low shelf at 2 kHz) is not clamped.
    #[test]
    fn opening_processing_leaves_a_saved_eq_as_it_is() {
        let mut data = mixer_data();
        let mut eq = crate::audio_mix::EqConfig {
            enabled: true,
            ..crate::audio_mix::EqConfig::default()
        };
        eq.bands[0].hz = 2_000.0;
        eq.bands[3].hz = 500.0;
        let mic = data
            .audio_mix
            .sources
            .iter_mut()
            .find(|s| s.uuid == "mic00001")
            .expect("mic");
        mic.dynamics.eq = Some(eq);
        let mut actions = UIActions::new();
        {
            let mut harness = harness(&data, &mut actions);
            harness.run();
            for label in [
                "Settings Lectern mic",
                "Expand audio settings",
                "Processing",
            ] {
                harness.get_by_label(label).click();
                harness.run();
            }
            harness.get_by_label("EQ").scroll_to_me();
            harness.run();
        }
        assert!(
            !pushed(&actions, |c| matches!(
                c,
                EngineCommand::SetAudioSourceEq { .. }
            )),
            "{:?}",
            actions.commands
        );
    }

    #[test]
    fn a_microphone_is_held_back_to_meet_a_late_picture() {
        let data = mixer_data();
        let mut actions = UIActions::new();
        {
            let mut harness = harness(&data, &mut actions);
            harness.run();
            harness.get_by_label("Settings Lectern mic").click();
            harness.run();
            harness.get_by_value("0 ms").click();
            harness.run();
            harness.event(egui::Event::Key {
                key: egui::Key::A,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            });
            harness.event(egui::Event::Text("170".into()));
            harness.run();
            harness.key_press(egui::Key::Enter);
            harness.run();
        }
        assert!(
            pushed(&actions, |c| matches!(
                c,
                EngineCommand::SetAudioSourceDelay { uuid, delay_ms }
                    if uuid == "mic00001" && (*delay_ms - 170.0).abs() < 0.5
            )),
            "{:?}",
            actions.commands
        );
    }

    #[test]
    fn a_bus_plays_on_the_device_picked_for_it() {
        let data = mixer_data();
        let mut actions = UIActions::new();
        {
            let mut harness = harness(&data, &mut actions);
            harness.run();
            harness.get_by_label("Settings Master").click();
            harness.run();
            harness.get_by_value("Out: none").click();
            harness.run();
            harness.get_by_label("BMD HDMI").click();
            harness.run();
        }
        assert!(
            pushed(&actions, |c| matches!(
                c,
                EngineCommand::SetAudioBusDevice { uuid, device: Some(d), first_channel: 0 }
                    if uuid == "amaster1" && d == "BMD HDMI"
            )),
            "{:?}",
            actions.commands
        );
    }

    #[test]
    fn a_microphone_is_added_from_an_input_device() {
        let data = mixer_data();
        // A submenu's label carries its arrow.
        let actions = run(&data, &["+ Input", "USB Mixer ⏵", "Mono 2"]);
        assert!(
            pushed(&actions, |c| matches!(
                c,
                EngineCommand::AddAudioInput { device, left: 1, right: 1, .. } if device == "USB Mixer"
            )),
            "{:?}",
            actions.commands
        );
    }

    /// An app's sound — a call's — is added from the apps listed, those
    /// making sound marked; its strip says "not running" while it is not,
    /// and "not taken", with why, when it runs but its sound was refused.
    #[test]
    fn an_apps_sound_is_added_from_the_apps_listed() {
        let data = mixer_data();
        let actions = run(&data, &["+ Input", "App sound ⏵", "zoom.us  ● sound"]);
        assert!(
            pushed(&actions, |c| matches!(
                c,
                EngineCommand::AddAppSound { app, name, .. } if app == "us.zoom.xos" && name == "zoom.us"
            )),
            "{:?}",
            actions.commands
        );

        let mut call = clip("app00001", "zoom.us");
        call.kind = AudioSourceKind::Input {
            device: crate::audio::app_sound::device_name("us.zoom.xos"),
            left: 0,
            right: 1,
            deck: None,
            app: Some("us.zoom.xos".into()),
        };
        assert_eq!(missing(&call), "not running");
        assert_eq!(missing(&data.audio_mix.sources[0]), "not connected");
        assert!(describe(&call, &data).contains("the sound of the app us.zoom.xos"));
        call.refused = Some("the tap was refused (status 1)".into());
        assert_eq!(missing(&call), "not taken", "running, but refused");
        assert!(describe(&call, &data).contains("not taken: the tap was refused"));
    }

    #[test]
    fn the_headphones_can_listen_to_another_bus() {
        let data = mixer_data();
        let mut actions = UIActions::new();
        {
            let mut harness = harness(&data, &mut actions);
            harness.run();
            harness.get_by_label("Headphones").click();
            harness.run();
            harness
                .get_all_by_value("Master")
                .find(|n| n.accesskit_node().role() == egui::accesskit::Role::ComboBox)
                .expect("the Listen menu")
                .click();
            harness.run();
            harness
                .get_all_by_role_and_label(egui::accesskit::Role::Button, "Bus A")
                .last()
                .expect("the menu entry")
                .click();
            harness.run();
        }
        assert!(
            pushed(&actions, |c| matches!(
                c,
                EngineCommand::SetAudioMonitorListen { bus_uuid: Some(b) } if b == "astream1"
            )),
            "{:?}",
            actions.commands
        );
    }

    #[test]
    fn a_soloed_source_lights_the_headphones() {
        let mut data = mixer_data();
        data.audio_mix.sources[0].solo = true;
        data.audio_mix.monitor.soloing = true;
        let mut actions = UIActions::new();
        let mut harness = harness(&data, &mut actions);
        harness.run();
        harness.get_by_label("Headphones").click();
        harness.run();
        harness.get_by_label(" hearing the soloed inputs ");
    }
}
