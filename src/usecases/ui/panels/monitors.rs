//! Preview / Program, as vMix's top half: what goes next on the left, what is
//! on Main on the right, and the take buttons between them.
//!
//! Preview is the channel selected (or holding the selected deck) — the one
//! Space cuts and Enter fades to Main — with its clip's transport under it.
//! Program is the Main output.

use super::super::{ChannelUIInfo, UIActions, UIData};
use super::main_desk::{self, NEXT_GREEN, ON_MAIN_RED};
use crate::engine::EngineCommand;
use crate::mixer::MixMode;

/// The room a clip's whole transport row takes — buttons, times, In, Out,
/// Loop and its name. A picture's column narrower than this keeps to the
/// bar, the buttons and the times.
const FULL_TRANSPORT: f32 = 540.0;
/// Width of the column of take buttons between the pictures.
const TAKE_WIDTH: f32 = 132.0;
const GAP: f32 = 10.0;
/// Room for the bar naming what each picture shows.
const LABEL_HEIGHT: f32 = 28.0;
const FADE_TIMES: [f32; 7] = [0.25, 0.5, 1.0, 1.5, 2.0, 3.0, 5.0];
/// How tall the take buttons stand, with the bar over them, before they
/// have been drawn once.
const TAKES_GUESS: f32 = 210.0;
/// Between the take buttons and the meters under them.
const UNDER_TAKES: f32 = 10.0;
/// The camera button under a picture, the size of a transport's buttons.
const STILL: egui::Vec2 = egui::vec2(30.0, 24.0);
/// Between a picture's transport and its camera button.
const STILL_GAP: f32 = 6.0;
/// The room the camera button takes of the strip under a picture.
const STILL_ROOM: f32 = STILL.x + STILL_GAP;

pub(super) fn render_monitors(ui: &mut egui::Ui, data: &UIData, actions: &mut UIActions) {
    let area = ui.available_rect_before_wrap();
    // Both pictures keep the same size, the transport under Preview's.
    let gaps = |beside: f32| if beside > 0.0 { 3.0 * GAP } else { 2.0 * GAP };
    let pictures = |beside: f32| {
        let monitor_width = ((area.width() - TAKE_WIDTH - gaps(beside) - beside) / 2.0).max(80.0);
        let picture = super::utils::preview_size(
            egui::vec2(
                monitor_width,
                (area.height() - LABEL_HEIGHT - super::transport::HEIGHT - 12.0).max(40.0),
            ),
            data.render_width,
            data.render_height,
        );
        (monitor_width, picture)
    };
    // What the recording, the stream and the speakers hear: slim, under
    // the take buttons, where the column is free down to the pictures'
    // foot — the pictures have the width then. Where it is not free
    // enough, beside Program. (How tall the take buttons stand is as
    // they were drawn last.)
    let takes_seen = ui.id().with("monitors_takes_height");
    let takes = ui
        .ctx()
        .memory(|m| m.data.get_temp::<f32>(takes_seen))
        .unwrap_or(TAKES_GUESS);
    let under = |picture: egui::Vec2| LABEL_HEIGHT + picture.y - takes - UNDER_TAKES;
    let (mut monitor_width, mut picture) = pictures(0.0);
    let slim = under(picture) >= super::out_meters::slim_least(data, TAKE_WIDTH);
    let meters = if slim { 0.0 } else { super::out_meters::width(data) };
    if !slim {
        (monitor_width, picture) = pictures(meters);
    }
    let next = main_desk::next_channel(data);
    // The pictures' columns as wide as what is in them — the picture, or a
    // clip's transport under it if that is wider, as measured last frame —
    // and the row centred: the meters stand against Program, inside the
    // panel, not at its edge.
    let seen = ui.id().with("monitors_column_need");
    let need = ui
        .ctx()
        .memory(|m| m.data.get_temp::<f32>(seen))
        .unwrap_or(0.0);
    // Room for a clip's whole transport row beside the camera button, or it
    // keeps to the essentials — in what room its column may come to have.
    let full = monitor_width >= FULL_TRANSPORT + STILL_ROOM;
    let compact = (!full).then_some(monitor_width - STILL_ROOM);
    let column = picture.x.max(need).min(monitor_width);
    let row = 2.0 * column + TAKE_WIDTH + meters + gaps(meters);
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = GAP;
        let pad = (area.width() - row) / 2.0 - GAP;
        if pad > 0.0 {
            ui.add_space(pad);
        }
        let preview = ui.allocate_ui_with_layout(
            egui::vec2(column, area.height()),
            egui::Layout::top_down(egui::Align::Center),
            |ui| render_preview(ui, next, picture, column, compact, data, actions),
        );
        let took = ui.allocate_ui_with_layout(
            egui::vec2(TAKE_WIDTH, area.height()),
            egui::Layout::top_down(egui::Align::Center),
            |ui| {
                let top = ui.cursor().top();
                render_take_column(ui, next, data, actions);
                let took = ui.cursor().top() - top;
                // Chosen for this frame, they are drawn this frame: in what
                // room there is, should the buttons stand taller than they
                // did (the next frame chooses again).
                if slim {
                    let room = (LABEL_HEIGHT + picture.y - took - UNDER_TAKES).max(24.0);
                    ui.add_space(UNDER_TAKES);
                    super::out_meters::render_slim(ui, egui::vec2(TAKE_WIDTH, room), data);
                }
                took
            },
        );
        ui.ctx().memory_mut(|m| m.data.insert_temp(takes_seen, took.inner));
        if (took.inner - takes).abs() > 0.5 {
            ui.ctx().request_repaint();
        }
        let program = ui.allocate_ui_with_layout(
            egui::vec2(column, area.height()),
            egui::Layout::top_down(egui::Align::Center),
            |ui| render_program(ui, picture, column, compact, data, actions),
        );
        // What the transports need, not the room they were given: it
        // shrinks again when a clip goes.
        let used = preview.inner.max(program.inner);
        if (used - need).abs() > 0.5 {
            ui.ctx().memory_mut(|m| m.data.insert_temp(seen, used));
            ui.ctx().request_repaint();
        }
        if !slim {
            ui.allocate_ui_with_layout(
                egui::vec2(meters, area.height()),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.add_space(LABEL_HEIGHT);
                    super::out_meters::render(ui, picture.y, data);
                },
            );
        }
    });
}

/// The bar over a picture: which it is, and what it shows.
fn monitor_label(ui: &mut egui::Ui, which: &str, what: &str, color: egui::Color32, width: f32) {
    let text = format!("{which}   {what}");
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(width, LABEL_HEIGHT - 4.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 3.0, color);
    let painter = ui.painter().with_clip_rect(rect.shrink(2.0));
    painter.text(
        rect.left_center() + egui::vec2(8.0, 0.0),
        egui::Align2::LEFT_CENTER,
        &text,
        egui::FontId::proportional(15.0),
        egui::Color32::WHITE,
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, &text));
}

/// A monitor picture with a coloured frame, or a dark box saying why there
/// is none.
fn picture(
    ui: &mut egui::Ui,
    texture: Option<egui::TextureId>,
    size: egui::Vec2,
    frame: egui::Color32,
    empty: &str,
    label: &str,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    if let Some(id) = texture {
        ui.painter().image(
            id,
            rect,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            egui::Color32::WHITE,
        );
    } else {
        ui.painter()
            .rect_filled(rect, 2.0, egui::Color32::from_rgb(18, 18, 26));
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            empty,
            egui::FontId::proportional(14.0),
            egui::Color32::GRAY,
        );
    }
    ui.painter().rect_stroke(
        rect,
        2.0,
        egui::Stroke::new(3.0, frame),
        egui::StrokeKind::Outside,
    );
    let label = label.to_string();
    response.widget_info(move || egui::WidgetInfo::labeled(egui::WidgetType::Other, true, &label));
    response
}

fn render_preview(
    ui: &mut egui::Ui,
    next: Option<&ChannelUIInfo>,
    size: egui::Vec2,
    column: f32,
    compact: Option<f32>,
    data: &UIData,
    actions: &mut UIActions,
) -> f32 {
    let what = next.map_or_else(
        || "select a channel".to_string(),
        |ch| {
            if ch.overlay {
                format!("{} (overlay)", ch.name)
            } else {
                ch.name.clone()
            }
        },
    );
    monitor_label(ui, "PREVIEW", &what, NEXT_GREEN, size.x);
    // Its own frames, stepped one a window frame, when there are some —
    // asked for by saying it is drawn.
    actions.session.preview_monitor_shown |= next.is_some();
    let texture = next.and_then(|ch| {
        data.preview_monitor_texture
            .filter(|(of, _)| *of == ch.ch_idx)
            .map(|(_, texture)| texture)
            .or_else(|| data.channel_preview_textures.get(&ch.ch_idx).copied())
    });
    let empty = if next.is_some() {
        "No picture yet"
    } else {
        "Click a channel to preview it"
    };
    let response = picture(ui, texture, size, NEXT_GREEN, empty, "Preview picture");
    if let Some(ch) = next {
        // What a click would show anyway: the channel's effects below.
        if response.clicked() {
            actions.session.select_channel = Some(ch.ch_idx);
        }
        if response.double_clicked() {
            super::channel_settings::open_channel(ui.ctx(), ch);
        }
        response.context_menu(|ui| super::mixer::channel_context_menu(ui, data, actions, ch));
    }
    let still = Still {
        name: "Save Preview's picture",
        hover: if next.is_some() {
            "Save what Preview shows now as a JPG in Downloads"
        } else {
            "Nothing in Preview to save: click a channel first"
        },
        // A channel's picture; with none in Preview there is none to save.
        of: next.map(|ch| Whose::Channel(ch.uuid.clone())),
    };
    under_picture(ui, column, &still, actions, |ui, width, actions| {
        next.map_or(0.0, |ch| {
            let clip = super::transport::clip_of(data, ch);
            super::transport::render_transport(ui, clip, ch.decks.len() > 1, width, compact, actions)
        })
    })
}

/// Whose picture a camera button saves.
enum Whose {
    /// Main's: what the outputs get.
    Main,
    /// A channel's, by its uuid: what Preview shows of it.
    Channel(String),
}

/// The camera button under a picture: what it is called, what its hover
/// says, and whose picture it saves — `None` when there is no picture to
/// save, and the button is off.
struct Still<'a> {
    name: &'a str,
    hover: &'a str,
    of: Option<Whose>,
}

/// The strip under a picture, `column` wide: what `transport` draws in the
/// width it is given — a clip's transport, or a word why there is none —
/// and the camera button at its right. Returns the room the strip needs.
fn under_picture(
    ui: &mut egui::Ui,
    column: f32,
    still: &Still<'_>,
    actions: &mut UIActions,
    transport: impl FnOnce(&mut egui::Ui, f32, &mut UIActions) -> f32,
) -> f32 {
    ui.add_space(6.0);
    let needs = ui
        .horizontal_top(|ui| {
            let width = (column - STILL_ROOM).max(0.0);
            let at = ui.cursor().min;
            let needs = transport(ui, width, actions);
            // The camera's place is the right end of the strip, half way
            // down it: the same whatever was drawn beside it.
            let down = (super::transport::HEIGHT - STILL.y) / 2.0;
            let place = egui::Rect::from_min_size(
                at + egui::vec2(width + STILL_GAP, down),
                STILL,
            );
            // In a column too narrow for the transport's buttons and time
            // left, those run into the camera's place: they are what the
            // strip is for, and the camera is left out.
            let free = ui.min_rect().right() <= place.left() + 0.5;
            if free && still_button(ui, place, still) {
                if let Some(whose) = &still.of {
                    actions.commands.push(EngineCommand::SaveStill {
                        channel_uuid: match whose {
                            Whose::Main => None,
                            Whose::Channel(uuid) => Some(uuid.clone()),
                        },
                        quiet: false,
                    });
                }
            }
            needs
        })
        .inner;
    needs + STILL_ROOM
}

/// The camera button at `rect`: a glyph, named for screen readers and tests.
/// Off — drawn faint, taking no click — when there is no picture to save.
fn still_button(ui: &mut egui::Ui, rect: egui::Rect, still: &Still<'_>) -> bool {
    let on = still.of.is_some();
    let sense = if on {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let response = ui.allocate_rect(rect, sense);
    let (fill, text) = if on {
        let visuals = ui.style().interact(&response);
        (visuals.bg_fill, visuals.text_color())
    } else {
        (
            ui.visuals().widgets.noninteractive.bg_fill,
            ui.visuals().weak_text_color(),
        )
    };
    ui.painter().rect_filled(rect, 3.0, fill);
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        "📷",
        egui::FontId::proportional(15.0),
        text,
    );
    let name = still.name.to_string();
    response.widget_info(move || egui::WidgetInfo::labeled(egui::WidgetType::Button, on, &name));
    response.on_hover_text(still.hover).clicked()
}

/// Program: Main's picture, framed red, and the transport of the clip on air
/// under it, `column` wide.
fn render_program(
    ui: &mut egui::Ui,
    size: egui::Vec2,
    column: f32,
    compact: Option<f32>,
    data: &UIData,
    actions: &mut UIActions,
) -> f32 {
    let mut what = main_desk::source_name(data, &data.main.program);
    if let Some(fade) = &data.main.fade {
        what = format!("{} → {what}", main_desk::source_name(data, &fade.from));
    }
    let overlays: Vec<&str> = data
        .channels
        .iter()
        .filter(|c| main_desk::overlay_on(data, c))
        .map(|c| c.name.as_str())
        .collect();
    if !overlays.is_empty() {
        what = format!("{what} + {}", overlays.join(", "));
    }
    if !main_desk::in_main_mode(data) {
        what = "layered mix".into();
    }
    monitor_label(ui, "PROGRAM", &what, ON_MAIN_RED, size.x);
    let response = picture(
        ui,
        data.main_output_texture,
        size,
        ON_MAIN_RED,
        "No Output",
        "Program picture",
    );
    super::dnd::publish_master_surface_fx(ui.ctx(), response.rect);
    if response.clicked() {
        actions.session.select_master = true;
    }
    response.context_menu(|ui| {
        super::switcher::take_menu_items(ui, &crate::bus::BusInputRef::Master, data, actions);
    });
    // The transport of the clip on air, as Preview has its own: paused
    // there, and how much of it is left seen.
    let (clip, several_layers) = on_air_clip(data);
    let still = Still {
        name: "Save Main's picture",
        hover: "Save what Main shows now as a JPG in Downloads",
        of: Some(Whose::Main),
    };
    under_picture(ui, column, &still, actions, |ui, width, actions| {
        super::transport::render_transport(ui, clip, several_layers, width, compact, actions)
    })
}

/// The clip Program's transport drives, and whether to name it: Main's
/// input's clip that shows (see [`super::transport::top_clip`]) or the layer
/// on Main on its own; else the top overlay's showing; else, while a fade
/// runs, the one fading out. None in a layered mix.
fn on_air_clip(
    data: &UIData,
) -> (
    Option<(&super::super::DeckUIInfo, &super::super::VideoPlaybackUI)>,
    bool,
) {
    if !main_desk::in_main_mode(data) {
        return (None, false);
    }
    let channel = |uuid: &str| data.channels.iter().find(|c| c.uuid == uuid);
    let clip_of = |source: &crate::mixer::MainSource| match source {
        crate::mixer::MainSource::Channel(uuid) => channel(uuid)
            .and_then(|ch| super::transport::top_clip(ch).map(|clip| (clip, ch.decks.len() > 1))),
        crate::mixer::MainSource::Deck(uuid) => data
            .channels
            .iter()
            .flat_map(|c| &c.decks)
            .find(|d| d.uuid == *uuid)
            .and_then(|d| d.video_playback.as_ref().map(|vp| ((d, vp), false))),
        crate::mixer::MainSource::Black => None,
    };
    // The top overlay showing — composited in channel order, the last
    // over the rest — still while it fades out.
    let overlay = || {
        data.channels
            .iter()
            .rev()
            .filter(|c| data.main.overlays_showing.contains(&c.uuid))
            .find_map(super::transport::top_clip)
            .map(|clip| (clip, true))
    };
    let fading = || {
        data.main
            .fade
            .as_ref()
            .and_then(|fade| clip_of(&fade.from))
            .map(|(clip, _)| (clip, true))
    };
    match clip_of(&data.main.program).or_else(overlay).or_else(fading) {
        Some((clip, named)) => (Some(clip), named),
        None => (None, false),
    }
}

/// The take buttons, NOT RECORDING blinking behind them when asked for
/// (REC ▸ Reminder) and not recording.
fn render_take_column(
    ui: &mut egui::Ui,
    next: Option<&ChannelUIInfo>,
    data: &UIData,
    actions: &mut UIActions,
) {
    if super::record::warns_not_recording(data) {
        super::record::with_record_warning(ui, data, Some(LABEL_HEIGHT), |ui| {
            render_takes(ui, next, data, actions);
        });
    } else {
        ui.add_space(LABEL_HEIGHT);
        render_takes(ui, next, data, actions);
    }
}

fn render_takes(
    ui: &mut egui::Ui,
    next: Option<&ChannelUIInfo>,
    data: &UIData,
    actions: &mut UIActions,
) {
    if !main_desk::in_main_mode(data) {
        ui.label(
            egui::RichText::new("The layered mixer is on: every channel mixes to the output.")
                .small()
                .weak(),
        );
        if ui
            .button("Main mode")
            .on_hover_text("One channel on Main at a time, taken with Cut or Fade")
            .clicked()
        {
            actions.commands.push(EngineCommand::SetMixMode {
                mode: MixMode::Program,
            });
        }
        return;
    }
    let big = |text: &str| egui::RichText::new(text).size(18.0).strong();
    let size = egui::vec2(TAKE_WIDTH, 48.0);
    let overlay = next.is_some_and(|ch| ch.overlay);
    let can_take = next.is_some_and(|ch| ch.overlay || !main_desk::channel_on_main(data, ch));
    let (cut, fade) = if overlay {
        let on = next.is_some_and(|ch| main_desk::overlay_on(data, ch));
        if on {
            ("OFF", "FADE OFF")
        } else {
            ("ON", "FADE ON")
        }
    } else {
        ("CUT", "")
    };
    let take_name = if overlay {
        fade.to_string()
    } else {
        data.main.transition.name().to_uppercase()
    };
    if ui
        .add_enabled(can_take, egui::Button::new(big(cut)).min_size(size))
        .on_hover_text("Put Preview on Main now (Space)")
        .clicked()
    {
        main_desk::take_next(data, actions, false);
    }
    ui.add_space(6.0);
    if ui
        .add_enabled(
            can_take && data.main.fade.is_none(),
            egui::Button::new(big(&take_name)).min_size(size),
        )
        .on_hover_text(format!(
            "Take Preview to Main — {} — over {} (Enter)",
            data.main.transition.name().to_lowercase(),
            seconds(data.main.fade_secs)
        ))
        .clicked()
    {
        main_desk::take_next(data, actions, true);
    }
    ui.add_space(6.0);
    main_desk::transition_picker(ui, "monitors_transition", data, actions);
    ui.add_space(6.0);
    egui::ComboBox::from_id_salt("monitors_fade_time")
        .selected_text(seconds(data.main.fade_secs))
        .width(TAKE_WIDTH - 8.0)
        .show_ui(ui, |ui| {
            for secs in FADE_TIMES {
                let chosen = (data.main.fade_secs - secs).abs() < 1e-3;
                if ui.selectable_label(chosen, seconds(secs)).clicked() && !chosen {
                    actions
                        .commands
                        .push(EngineCommand::SetMainFadeTime { secs });
                }
            }
        })
        .response
        .on_hover_text("How long a fade takes");
    // (As tall with a fade running as without: what is under the buttons
    // keeps its place.)
    ui.add_space(6.0);
    if let Some(fade) = &data.main.fade {
        ui.add(egui::ProgressBar::new(fade.progress.clamp(0.0, 1.0)).desired_width(TAKE_WIDTH));
        ui.ctx().request_repaint();
    } else {
        let bar = egui::vec2(TAKE_WIDTH, ui.spacing().interact_size.y);
        ui.allocate_exact_size(bar, egui::Sense::hover());
    }
}

fn seconds(secs: f32) -> String {
    if (secs - secs.round()).abs() < 1e-3 {
        format!("{secs:.0} s")
    } else {
        format!("{secs} s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mixer::MainSource;
    use egui_kittest::kittest::Queryable;

    fn main_mode_fixture() -> UIData {
        let mut data = UIData::test_fixture();
        data.main.mode = MixMode::Program;
        data.main.program = MainSource::Channel(data.channels[0].uuid.clone());
        data.selected_deck = None;
        data.selected_channel = Some(1);
        data
    }

    fn harness(data: UIData) -> egui_kittest::Harness<'static, Vec<EngineCommand>> {
        let mut harness = unrun(data);
        harness.run();
        harness
    }

    /// The monitors, not yet drawn: a fade running repaints every frame.
    fn unrun(data: UIData) -> egui_kittest::Harness<'static, Vec<EngineCommand>> {
        let data = std::rc::Rc::new(data);
        egui_kittest::Harness::builder()
            .with_size(egui::vec2(1400.0, 420.0))
            .build_ui_state(
                move |ui, commands: &mut Vec<EngineCommand>| {
                    let mut actions = UIActions::new();
                    render_monitors(ui, &data, &mut actions);
                    commands.extend(actions.commands);
                },
                Vec::new(),
            )
    }

    /// Preview's channel with a 60-second clip on top, 20 s in, paused.
    fn with_clip() -> (UIData, String) {
        let mut data = main_mode_fixture();
        let deck = data.channels[1].decks.last_mut().unwrap();
        deck.video_playback = Some(crate::usecases::ui::VideoPlaybackUI {
            playing: false,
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
            sound_only: false,
        });
        let uuid = deck.uuid.clone();
        (data, uuid)
    }

    fn seeks(harness: &egui_kittest::Harness<'static, Vec<EngineCommand>>) -> Vec<f64> {
        harness
            .state()
            .iter()
            .filter_map(|c| match c {
                EngineCommand::VideoSeek { position_secs, .. } => Some(*position_secs),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn previews_clip_plays_and_jumps_from_under_the_picture() {
        let (data, deck) = with_clip();
        let mut harness = harness(data);
        harness.get_by_label("Play").click();
        harness.run();
        assert!(
            harness.state().iter().any(
                |c| matches!(c, EngineCommand::VideoTogglePlay { deck_uuid } if *deck_uuid == deck)
            ),
            "{:?}",
            harness.state()
        );
        harness.get_by_label("Forward 5 seconds").click();
        harness.run();
        harness.get_by_label("Back 5 seconds").click();
        harness.run();
        harness.get_by_label("To the in-point").click();
        harness.run();
        assert_eq!(seeks(&harness), vec![25.0, 15.0, 0.0]);
    }

    /// Program has the transport of the clip on air, as Preview has its own:
    /// paused there, and how much of it is left seen.
    #[test]
    fn programs_clip_is_paused_from_under_its_picture() {
        let (mut data, _) = with_clip();
        // The clip on Main instead, playing; Preview's input has none.
        let mut vp = data.channels[1]
            .decks
            .last_mut()
            .unwrap()
            .video_playback
            .take();
        if let Some(vp) = vp.as_mut() {
            vp.playing = true;
        }
        let deck = data.channels[0].decks.last_mut().unwrap();
        deck.video_playback = vp;
        let uuid = deck.uuid.clone();
        let mut harness = harness(data);
        harness.get_by_label("-00:40.0");
        harness.get_by_label("Pause").click();
        harness.run();
        assert!(
            harness.state().iter().any(
                |c| matches!(c, EngineCommand::VideoTogglePlay { deck_uuid } if *deck_uuid == uuid)
            ),
            "{:?}",
            harness.state()
        );
    }

    /// Program's transport is the clip that shows on Main, whatever layer
    /// is selected; with none on Main, an overlay's switched on, named; and
    /// while a fade runs, the one fading out.
    #[test]
    fn programs_transport_follows_what_shows_on_main() {
        // Two clips in Main's input, the lower one selected.
        let make = || {
            let (mut data, _) = with_clip();
            let vp = data.channels[1]
                .decks
                .last_mut()
                .unwrap()
                .video_playback
                .take();
            data.channels[0].decks[0].video_playback.clone_from(&vp);
            data.channels[0].decks[1].video_playback.clone_from(&vp);
            data.selected_deck = Some((0, 0));
            data.selected_channel = Some(1);
            data
        };
        let data = make();
        let upper = data.channels[0].decks[1].uuid.clone();
        let name = data.channels[0].decks[1].name.clone();
        let mut on_main = harness(data);
        on_main.get_by_label("Play").click();
        on_main.run();
        assert!(on_main.state().iter().any(
            |c| matches!(c, EngineCommand::VideoTogglePlay { deck_uuid } if *deck_uuid == upper)
        ));

        // Main black; Main's input showing as an overlay instead — still
        // while it fades out.
        let mut data = make();
        data.main.program = MainSource::Black;
        data.main.overlays_showing = vec![data.channels[0].uuid.clone()];
        let overlay = harness(data);
        assert!(overlay.query_by_label(&name).is_some(), "named");
        assert!(overlay.query_by_label("Play").is_some());

        // Two overlays with clips: the later channel's is over the other.
        let mut data = make();
        data.main.program = MainSource::Black;
        let later = data.channels[1].decks[0].uuid.clone();
        let vp = data.channels[0].decks[0].video_playback.clone();
        data.channels[1].decks[0].video_playback = vp;
        // Nothing in Preview, whose transport would be another Play.
        data.selected_deck = None;
        data.selected_channel = None;
        data.main.overlays_showing =
            vec![data.channels[0].uuid.clone(), data.channels[1].uuid.clone()];
        let mut two = harness(data);
        two.get_by_label("Play").click();
        two.run();
        assert!(two.state().iter().any(
            |c| matches!(c, EngineCommand::VideoTogglePlay { deck_uuid } if *deck_uuid == later)
        ));

        // Fading from Main's input to black.
        let mut data = make();
        let from = data.main.program.clone();
        data.main.program = MainSource::Black;
        data.main.fade = Some(crate::mixer::MainFade {
            from,
            progress: 0.5,
            duration: 1.0,
            transition: crate::mixer::MainTransition::default(),
        });
        let mut fade = unrun(data);
        fade.run_steps(2);
        assert!(fade.query_by_label("Play").is_some());
    }

    #[test]
    fn clicking_the_bar_moves_the_playhead_there() {
        let (data, _) = with_clip();
        let mut harness = harness(data);
        let at = harness.get_by_label("Playhead").rect().center();
        harness.hover_at(at);
        harness.run();
        harness.drag_at(at);
        harness.run();
        harness.event(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        harness.run();
        let seeks = seeks(&harness);
        assert_eq!(seeks.len(), 1, "{seeks:?}");
        assert!((seeks[0] - 30.0).abs() < 0.5, "half way along: {seeks:?}");
    }

    #[test]
    fn in_and_out_are_set_at_the_playhead() {
        let (data, deck) = with_clip();
        let mut harness = harness(data);
        harness.get_by_label("[ In").click();
        harness.run();
        harness.get_by_label("Out ]").click();
        harness.run();
        let marks: Vec<_> = harness
            .state()
            .iter()
            .filter_map(|c| match c {
                EngineCommand::VideoSetInPoint { deck_uuid, secs } if *deck_uuid == deck => {
                    Some(("in", *secs))
                }
                EngineCommand::VideoSetOutPoint { deck_uuid, secs } if *deck_uuid == deck => {
                    Some(("out", *secs))
                }
                _ => None,
            })
            .collect();
        assert_eq!(marks, vec![("in", 20.0), ("out", 20.0)]);
    }

    #[test]
    fn an_input_with_nothing_to_play_says_so() {
        // Under Preview and under Program alike.
        let harness = harness(main_mode_fixture());
        assert_eq!(
            harness
                .query_all_by_label_contains("No video or sound in this input")
                .count(),
            2
        );
        assert!(harness.query_by_label("Play").is_none());
    }

    #[test]
    fn preview_names_the_next_channel_and_program_what_is_on_main() {
        let data = main_mode_fixture();
        let next = data.channels[1].name.clone();
        let on_main = data.channels[0].name.clone();
        let harness = harness(data);
        assert!(harness
            .query_by_label_contains(&format!("PREVIEW   {next}"))
            .is_some());
        assert!(harness
            .query_by_label_contains(&format!("PROGRAM   {on_main}"))
            .is_some());
    }

    #[test]
    fn cut_takes_preview_to_main() {
        let data = main_mode_fixture();
        let uuid = data.channels[1].uuid.clone();
        let mut harness = harness(data);
        harness.get_by_label("CUT").click();
        harness.run();
        assert!(
            harness.state().iter().any(|c| matches!(
                c,
                EngineCommand::TakeToMain { source: MainSource::Channel(u), fade: false } if *u == uuid
            )),
            "{:?}",
            harness.state()
        );
    }

    #[test]
    fn fade_fades_preview_to_main() {
        let data = main_mode_fixture();
        let mut harness = harness(data);
        harness.get_by_label("FADE").click();
        harness.run();
        assert!(harness
            .state()
            .iter()
            .any(|c| matches!(c, EngineCommand::TakeToMain { fade: true, .. })));
    }

    #[test]
    fn nothing_to_take_when_preview_is_already_on_main() {
        let mut data = main_mode_fixture();
        data.selected_channel = Some(0);
        let mut harness = harness(data);
        harness.get_by_label("CUT").click();
        harness.run();
        assert!(harness.state().is_empty(), "{:?}", harness.state());
    }

    #[test]
    fn the_layered_mixer_offers_main_mode_instead() {
        let data = UIData::test_fixture();
        let mut harness = harness(data);
        assert!(harness.query_by_label("CUT").is_none());
        harness.get_by_label("Main mode").click();
        harness.run();
        assert!(harness.state().iter().any(|c| matches!(
            c,
            EngineCommand::SetMixMode {
                mode: MixMode::Program
            }
        )));
    }

    /// A show with a bus on a sound device: a meter for the recording, the
    /// stream and that bus.
    fn with_speakers() -> UIData {
        let mut data = main_mode_fixture();
        let mut speakers = crate::audio_mix::AudioBusConfig::new("Bus B");
        speakers.device = Some("MacBook Pro Speakers".into());
        data.audio_mix.buses = vec![
            crate::audio_mix::AudioBusSnapshot {
                peak_db: [-96.0; 2],
                dynamics: crate::audio_mix::DynamicsSnapshot::default(),
                config: crate::audio_mix::AudioBusConfig::new("Master"),
                device_ok: None,
                device_note: None,
                live: None,
                insert_status: None,
                meter_db: [-12.0; 2],
            },
            crate::audio_mix::AudioBusSnapshot {
                peak_db: [-96.0; 2],
                dynamics: crate::audio_mix::DynamicsSnapshot::default(),
                config: speakers,
                device_ok: Some(true),
                device_note: None,
                live: None,
                insert_status: None,
                meter_db: [-6.0; 2],
            },
        ];
        data
    }

    fn monitors_sized(data: UIData, size: egui::Vec2) -> egui_kittest::Harness<'static> {
        let data = std::rc::Rc::new(data);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(size)
            .build_ui(move |ui| render_monitors(ui, &data, &mut UIActions::new()));
        harness.run_steps(3);
        harness
    }

    /// The meters stand under the take buttons, between the pictures, where
    /// the column is free down to the pictures' foot: slim, and the
    /// pictures have the width they took beside Program. (Four of them
    /// took a seventh of the row, with the column under the buttons
    /// empty.)
    #[test]
    fn meters_stand_under_the_take_buttons() {
        let harness = monitors_sized(with_speakers(), egui::vec2(2200.0, 520.0));
        let preview = harness.get_by_label("Preview picture").rect();
        let program = harness.get_by_label("Program picture").rect();
        let cut = harness.get_by_label("CUT").rect();
        for meter in ["REC meter", "STREAM meter", "Bus B meter"] {
            let rect = harness.get_by_label(meter).rect();
            assert!(
                rect.left() >= preview.right() && rect.right() <= program.left(),
                "{meter} between the pictures: {rect:?}, Preview {preview:?}, Program {program:?}"
            );
            assert!(rect.top() > cut.bottom(), "{meter} under the take buttons: {rect:?}, CUT {cut:?}");
            assert!(
                rect.bottom() <= program.bottom() + 1.0,
                "{meter} no lower than the pictures: {rect:?}, Program {program:?}"
            );
            assert!(rect.width() < 52.0, "{meter} slim: {rect:?}");
        }
        // Nothing but the take buttons' column between the pictures.
        assert!(
            program.left() - preview.right() <= TAKE_WIDTH + 2.0 * GAP + 1.0,
            "Preview {preview:?}, Program {program:?}"
        );
    }

    /// Many meters stand in rows, and each row needs its height: with
    /// room for one row and not for two they stand beside Program; with
    /// room for two, under the take buttons, every one of them whole.
    #[test]
    fn many_meters_need_a_row_each_of_room() {
        // REC, STREAM and six buses: two rows in the column.
        let many = || {
            let mut data = with_speakers();
            let speakers = data.audio_mix.buses[1].clone();
            for n in 0..5 {
                let mut more = speakers.clone();
                more.config.uuid = format!("more{n}");
                more.config.name = format!("Bus {n}");
                data.audio_mix.buses.push(more);
            }
            data
        };
        let low = monitors_sized(many(), egui::vec2(2600.0, 420.0));
        let program = low.get_by_label("Program picture").rect();
        let meter = low.get_by_label("Bus 4 meter").rect();
        assert!(meter.left() >= program.right(), "beside Program: {meter:?}, {program:?}");
        let high = monitors_sized(many(), egui::vec2(2600.0, 560.0));
        let program = high.get_by_label("Program picture").rect();
        let cut = high.get_by_label("CUT").rect();
        for name in ["REC meter", "Bus 4 meter"] {
            let meter = high.get_by_label(name).rect();
            assert!(meter.right() <= program.left(), "{name} between the pictures: {meter:?}");
            assert!(meter.top() > cut.bottom(), "{name} under the buttons: {meter:?}");
            assert!(meter.height() >= 72.0, "{name} a whole row tall: {meter:?}");
            assert!(meter.bottom() <= program.bottom() + 1.0, "{name}: {meter:?}, {program:?}");
        }
        let (rec, last) = (high.get_by_label("REC meter").rect(), high.get_by_label("Bus 4 meter").rect());
        assert!(last.top() >= rec.bottom() - 0.5, "in two rows: {rec:?}, {last:?}");
    }

    /// Where the take buttons leave no room under them — a low panel — the
    /// meters stand beside Program as they did: right of its picture.
    #[test]
    fn meters_stand_beside_program_in_a_low_panel() {
        let harness = monitors_sized(with_speakers(), egui::vec2(2200.0, 300.0));
        let program = harness.get_by_label("Program picture").rect();
        for meter in ["REC meter", "STREAM meter", "Bus B meter"] {
            let rect = harness.get_by_label(meter).rect();
            assert!(rect.left() >= program.right(), "{meter} at {rect:?}, Program {program:?}");
            assert!(
                rect.left() - program.right() < 3.0 * GAP + 52.0 * 3.0,
                "{meter} beside Program, not at the edge: {rect:?}, Program {program:?}"
            );
        }
    }

    /// The take buttons stand as tall with a fade running as without: the
    /// meters under them keep their place through a fade.
    #[test]
    fn a_fade_does_not_move_the_meters() {
        let still = monitors_sized(with_speakers(), egui::vec2(2200.0, 520.0));
        let mut fading = with_speakers();
        fading.main.fade = Some(crate::mixer::MainFade {
            from: fading.main.program.clone(),
            progress: 0.4,
            duration: 1.0,
            transition: crate::mixer::MainTransition::default(),
        });
        let fading = monitors_sized(fading, egui::vec2(2200.0, 520.0));
        for meter in ["REC meter", "STREAM meter", "Bus B meter"] {
            assert_eq!(
                still.get_by_label(meter).rect(),
                fading.get_by_label(meter).rect(),
                "{meter}"
            );
        }
    }

    /// With the reminder on and nothing recording, NOT RECORDING stands over
    /// the take buttons; recording, it goes.
    #[test]
    fn not_recording_blinks_over_the_takes() {
        let reminded = || {
            let mut data = main_mode_fixture();
            data.record.options.warn_when_off = true;
            data
        };
        let mut harness = unrun(reminded());
        harness.run_steps(2);
        let words = harness.get_by_label("NOT RECORDING").rect();
        let cut = harness.get_by_label("CUT").rect();
        assert!(words.bottom() <= cut.top(), "{words:?} over {cut:?}");
        let mut data = reminded();
        data.record.status.recording = true;
        let mut harness = unrun(data);
        harness.run_steps(2);
        assert!(harness.query_by_label("NOT RECORDING").is_none());
    }

    /// A short pane makes narrow pictures; with clips under both, their
    /// transports keep their room, and the meters still stand against
    /// Program, inside the pane.
    #[test]
    fn meters_stay_by_program_over_narrow_pictures() {
        let (mut data, _) = with_clip();
        let vp = data.channels[1].decks.last().unwrap().video_playback.clone();
        data.channels[0].decks.last_mut().unwrap().video_playback = vp;
        // Room for both transports, not much more: a row worked out from
        // the pictures alone would end past the pane.
        let width = 1300.0;
        let data = std::rc::Rc::new(data);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(width, 260.0))
            .build_ui(move |ui| render_monitors(ui, &data, &mut UIActions::new()));
        harness.run_steps(2);
        let program = harness.get_by_label("Program picture").rect();
        let rec = harness.get_by_label("REC meter").rect();
        let last = harness.get_by_label("STREAM meter").rect();
        assert!(last.right() <= width, "inside the pane: {last:?}");
        assert!(rec.left() >= program.right(), "right of Program: {rec:?} {program:?}");
        assert!(
            rec.left() - program.right() < 200.0,
            "against Program, not past its transport: {rec:?} {program:?}"
        );
    }

    /// Both pictures with a clip under them, in a panel as narrow as a
    /// detached window opens: the transports keep to the essentials and
    /// every meter stays inside, clear of the pictures. Wide, the whole
    /// row.
    #[test]
    fn narrow_transports_keep_to_the_essentials() {
        let clips = || {
            let (mut data, _) = with_clip();
            let vp = data.channels[1].decks.last().unwrap().video_playback.clone();
            data.channels[0].decks.last_mut().unwrap().video_playback = vp;
            std::rc::Rc::new(data)
        };
        for (width, full) in [(960.0, false), (1800.0, true)] {
            let data = clips();
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(width, 420.0))
                .build_ui(move |ui| render_monitors(ui, &data, &mut UIActions::new()));
            harness.run_steps(3);
            let program = harness.get_by_label("Program picture").rect();
            let last = harness.get_by_label("STREAM meter").rect();
            assert!(last.right() <= width, "inside {width}: {last:?}");
            assert!(
                last.right() <= program.left() || last.left() >= program.right(),
                "clear of Program: {last:?}, {program:?}"
            );
            assert_eq!(
                harness.query_all_by_label("[ In").count() > 0,
                full,
                "the whole row at {width}"
            );
        }
    }

    /// Clips gone, the columns shrink back to the pictures: the meters come
    /// back against Program.
    #[test]
    fn the_columns_shrink_when_the_clips_go() {
        let (mut data, _) = with_clip();
        let vp = data.channels[1].decks.last().unwrap().video_playback.clone();
        data.channels[0].decks.last_mut().unwrap().video_playback = vp;
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1800.0, 260.0))
            .build_ui_state(
                |ui, data: &mut UIData| render_monitors(ui, data, &mut UIActions::new()),
                data,
            );
        harness.run_steps(3);
        let gap = |h: &egui_kittest::Harness<'_, UIData>| {
            h.get_by_label("REC meter").rect().left() - h.get_by_label("Program picture").rect().right()
        };
        let with_clips = gap(&harness);
        for ch in &mut harness.state_mut().channels {
            for deck in &mut ch.decks {
                deck.video_playback = None;
            }
        }
        harness.run_steps(3);
        let without = gap(&harness);
        assert!(without < with_clips, "shrunk: {without} after {with_clips}");
        assert!(without <= 2.0 * GAP, "against Program: {without}");
    }

    /// Whose picture each still asked for is: a channel's, or with none
    /// named Main's.
    fn stills(harness: &egui_kittest::Harness<'_, Vec<EngineCommand>>) -> Vec<Option<String>> {
        harness
            .state()
            .iter()
            .filter_map(|c| match c {
                EngineCommand::SaveStill { channel_uuid, .. } => Some(channel_uuid.clone()),
                _ => None,
            })
            .collect()
    }

    /// The camera under each picture saves that picture: Preview's channel,
    /// Main with none named.
    #[test]
    fn the_camera_under_a_picture_saves_that_picture() {
        let data = main_mode_fixture();
        let next = data.channels[1].uuid.clone();
        let mut harness = harness(data);
        harness.get_by_label("Save Preview's picture").click();
        harness.run();
        assert_eq!(stills(&harness), vec![Some(next.clone())]);
        harness.get_by_label("Save Main's picture").click();
        harness.run();
        assert_eq!(stills(&harness), vec![Some(next), None]);
    }

    /// With no channel in Preview its camera is there and off: a click
    /// saves nothing. Main's saves as ever.
    #[test]
    fn previews_camera_is_off_with_nothing_in_preview() {
        let mut data = main_mode_fixture();
        data.selected_channel = None;
        data.selected_deck = None;
        let mut harness = harness(data);
        harness.get_by_label("Save Preview's picture").click();
        harness.run();
        assert_eq!(stills(&harness), vec![]);
        harness.get_by_label("Save Main's picture").click();
        harness.run();
        assert_eq!(stills(&harness), vec![None]);
    }

    /// Each camera stands under its own picture, at the right end of the
    /// strip there — in the same place with a clip's transport beside it,
    /// with a word that there is none, and with nothing in Preview at all —
    /// and a transport's controls end before it.
    #[test]
    fn each_camera_stands_under_its_picture_clear_of_the_transport() {
        let both_clips = || {
            let (mut data, _) = with_clip();
            let vp = data.channels[1].decks.last().unwrap().video_playback.clone();
            data.channels[0].decks.last_mut().unwrap().video_playback = vp;
            data
        };
        let nothing_next = || {
            let mut data = main_mode_fixture();
            data.selected_channel = None;
            data.selected_deck = None;
            data
        };
        let mut places = Vec::new();
        for (what, data, clips) in [
            ("no clips", main_mode_fixture(), 0),
            ("clips", both_clips(), 2),
            ("nothing in Preview", nothing_next(), 0),
        ] {
            let harness = harness(data);
            let mut place = Vec::new();
            for (camera, picture) in [
                ("Save Preview's picture", "Preview picture"),
                ("Save Main's picture", "Program picture"),
            ] {
                let camera = harness.get_by_label(camera).rect();
                let picture = harness.get_by_label(picture).rect();
                assert_eq!(camera.size(), STILL, "{what}");
                // The strip begins 6 under the picture and the layout's own
                // spacing more: half way down it, give or take that spacing.
                let middle = picture.bottom() + 6.0 + super::super::transport::HEIGHT / 2.0;
                assert!(
                    (0.0..=5.0).contains(&(camera.center().y - middle)),
                    "{what}: half way down the strip under its picture: {camera:?}, {picture:?}"
                );
                assert!(
                    (camera.right() - picture.right()).abs() < 1.0,
                    "{what}: at the picture's right end: {camera:?}, {picture:?}"
                );
                place.push((camera.left().round(), camera.top().round()));
            }
            let loops: Vec<_> = harness.query_all_by_label("Loop").map(|n| n.rect()).collect();
            assert_eq!(loops.len(), clips, "{what}: the whole transport row");
            for (looped, camera) in loops.iter().zip(["Save Preview's picture", "Save Main's picture"]) {
                let camera = harness.get_by_label(camera).rect();
                assert!(
                    looped.right() <= camera.left(),
                    "{what}: the transport ends before the camera: {looped:?}, {camera:?}"
                );
            }
            places.push(place);
        }
        assert_eq!(places[0], places[1], "the same place with clips and without");
        assert_eq!(places[0], places[2], "and with nothing in Preview");
    }

    /// Narrower and narrower, as a detached window can be made: at a width
    /// where a clip's whole row would fit only with no camera beside it, the
    /// transports keep to the essentials; narrower, where the two times do
    /// not both fit beside the camera, to the time left; and where even
    /// that and the buttons run into the camera's place, the camera is left
    /// out — nothing of a transport is ever under it. A camera that is
    /// there is inside its own column: Preview's clear of the take buttons,
    /// Program's inside the panel.
    #[test]
    fn narrow_panels_keep_the_transport_clear_of_the_camera() {
        let mut seen = std::collections::BTreeSet::new();
        for width in [620.0, 700.0, 760.0, 800.0, 840.0, 960.0, 1272.0] {
            let (mut data, _) = with_clip();
            let vp = data.channels[1].decks.last().unwrap().video_playback.clone();
            data.channels[0].decks.last_mut().unwrap().video_playback = vp;
            let data = std::rc::Rc::new(data);
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(width, 420.0))
                .build_ui(move |ui| render_monitors(ui, &data, &mut UIActions::new()));
            harness.run_steps(3);
            // Narrower than its height allows, a picture is as wide as its column.
            let column = harness.get_by_label("Preview picture").rect().width();
            // The clip is 20 s into its 60: the time gone, and the time left.
            let gone = harness.query_all_by_label("00:20.0").count();
            let lefts: Vec<_> = harness
                .query_all_by_label("-00:40.0")
                .map(|n| n.rect())
                .collect();
            assert_eq!(lefts.len(), 2, "{width}: the time left, under each picture");
            let cameras: Vec<_> = ["Save Preview's picture", "Save Main's picture"]
                .iter()
                .filter_map(|name| harness.query_by_label(name).map(|n| n.rect()))
                .collect();
            let whole_row = harness.query_all_by_label("[ In").count() > 0;
            let what = format!("{width} (a column of {column})");
            // What is expected of a column so wide; between these, where a
            // letter's width decides, only that nothing is covered.
            let regime = if (FULL_TRANSPORT..FULL_TRANSPORT + STILL_ROOM).contains(&column) {
                assert!(!whole_row && gone == 2 && cameras.len() == 2, "{what}: the essentials and the cameras");
                "the row fits only without the camera"
            } else if (300.0..FULL_TRANSPORT).contains(&column) {
                assert!(!whole_row && gone == 2 && cameras.len() == 2, "{what}: both times and the cameras");
                "both times"
            } else if (245.0..280.0).contains(&column) {
                assert!(gone == 0 && cameras.len() == 2, "{what}: the time left alone, and the cameras");
                "the time left alone"
            } else if column < 225.0 {
                assert!(gone == 0 && cameras.is_empty(), "{what}: no room for the cameras");
                "no camera"
            } else {
                "between"
            };
            seen.insert(regime);
            assert!(cameras.len() == 2 || cameras.is_empty(), "{what}: both or neither: {cameras:?}");
            let cut = harness.get_by_label("CUT").rect();
            for (n, (left, camera)) in lefts.iter().zip(&cameras).enumerate() {
                assert!(
                    left.right() <= camera.left(),
                    "{what}: the time left ends before the camera: {left:?}, {camera:?}"
                );
                if n == 0 {
                    assert!(camera.left() >= 0.0 && camera.right() <= cut.left(), "{what}: clear of CUT: {camera:?}, {cut:?}");
                } else {
                    assert!(camera.right() <= width, "{what}: inside the panel: {camera:?}");
                }
            }
        }
        for regime in [
            "the row fits only without the camera",
            "both times",
            "the time left alone",
            "no camera",
        ] {
            assert!(seen.contains(regime), "no width tried is one of “{regime}”: {seen:?}");
        }
    }

    /// With nothing to play, the word that says so gives way to the camera:
    /// in a column narrower than the word it is cut short — on its one
    /// line, not folded onto a second — and both cameras stand where they
    /// stand in a wide panel: at the right end of the strip under their
    /// pictures, the word ending before them.
    #[test]
    fn the_word_that_nothing_plays_is_cut_short_for_the_camera() {
        let mut whole = 0.0_f32;
        let mut one_line = 0.0_f32;
        let mut cut_short = 0;
        for width in [1272.0, 700.0, 620.0, 520.0] {
            let data = std::rc::Rc::new(main_mode_fixture());
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(width, 420.0))
                .build_ui(move |ui| render_monitors(ui, &data, &mut UIActions::new()));
            harness.run_steps(3);
            let words: Vec<_> = harness
                .query_all_by_label_contains("No video or sound in this input")
                .map(|n| n.rect())
                .collect();
            assert_eq!(words.len(), 2, "{width}: the word under each picture");
            let cameras: Vec<_> = ["Save Preview's picture", "Save Main's picture"]
                .iter()
                .filter_map(|name| harness.query_by_label(name).map(|n| n.rect()))
                .collect();
            assert_eq!(cameras.len(), 2, "{width}: both cameras: {words:?}");
            for (word, (camera, picture)) in words
                .iter()
                .zip(cameras.iter().zip(["Preview picture", "Program picture"]))
            {
                let picture = harness.get_by_label(picture).rect();
                assert!(
                    (camera.right() - picture.right()).abs() < 1.0,
                    "{width}: the camera at its picture's right end: {camera:?}, {picture:?}"
                );
                assert!(
                    word.right() <= camera.left() + 0.5,
                    "{width}: the word ends before the camera: {word:?}, {camera:?}"
                );
                if width > 1000.0 {
                    whole = whole.max(word.width());
                    one_line = one_line.max(word.height());
                } else {
                    assert!(
                        (word.height() - one_line).abs() < 0.5,
                        "{width}: the word on its one line: {word:?}, a line is {one_line}"
                    );
                    if word.width() < whole - 1.0 {
                        cut_short += 1;
                    }
                }
            }
        }
        assert!(whole > 100.0, "the word in full, in a wide panel: {whole}");
        assert!(cut_short >= 2, "no width tried cuts the word short ({whole} in full)");
    }

    /// A low panel — its pictures narrower than any row — made wider: both
    /// times come back once there is room for them beside the camera. (The
    /// row shown by the width it had, a column once narrow asked for no
    /// more, and the time gone stayed away.)
    #[test]
    fn a_low_panel_made_wider_shows_both_times_again() {
        let (mut data, _) = with_clip();
        let vp = data.channels[1].decks.last().unwrap().video_playback.clone();
        data.channels[0].decks.last_mut().unwrap().video_playback = vp;
        let data = std::rc::Rc::new(data);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(600.0, 200.0))
            .build_ui(move |ui| render_monitors(ui, &data, &mut UIActions::new()));
        harness.run_steps(4);
        assert_eq!(harness.query_all_by_label("-00:40.0").count(), 2, "narrow: the time left");
        assert_eq!(harness.query_all_by_label("00:20.0").count(), 0, "narrow: no room for both");
        harness.set_size(egui::vec2(1000.0, 200.0));
        harness.run_steps(4);
        let picture = harness.get_by_label("Preview picture").rect();
        let gone: Vec<_> = harness.query_all_by_label("00:20.0").map(|n| n.rect()).collect();
        assert_eq!(gone.len(), 2, "wider: both times again");
        assert!(
            picture.width() < 250.0,
            "the case meant: pictures narrower than the row: {picture:?}"
        );
        let lefts: Vec<_> = harness
            .query_all_by_label("-00:40.0")
            .map(|n| n.rect())
            .collect();
        for (left, camera) in lefts.iter().zip(["Save Preview's picture", "Save Main's picture"]) {
            let camera = harness.get_by_label(camera).rect();
            assert!(left.right() <= camera.left(), "the row ends before the camera: {left:?}, {camera:?}");
        }
    }

    /// A low, wide panel: the pictures are narrower than a clip's whole
    /// row, and their columns as wide as the row and the camera together —
    /// the row ends before its camera, and Preview's camera before the take
    /// buttons.
    #[test]
    fn low_pictures_columns_have_room_for_the_row_and_the_camera() {
        let (mut data, _) = with_clip();
        let vp = data.channels[1].decks.last().unwrap().video_playback.clone();
        data.channels[0].decks.last_mut().unwrap().video_playback = vp;
        let data = std::rc::Rc::new(data);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1800.0, 260.0))
            .build_ui(move |ui| render_monitors(ui, &data, &mut UIActions::new()));
        harness.run_steps(4);
        let picture = harness.get_by_label("Preview picture").rect();
        let loops: Vec<_> = harness.query_all_by_label("Loop").map(|n| n.rect()).collect();
        assert_eq!(loops.len(), 2, "the whole row under each picture");
        assert!(
            loops[0].right() > picture.right(),
            "the case meant: a row wider than its picture: {:?}, {picture:?}",
            loops[0]
        );
        let cut = harness.get_by_label("CUT").rect();
        for (looped, camera) in loops.iter().zip(["Save Preview's picture", "Save Main's picture"]) {
            let preview = camera.contains("Preview");
            let camera = harness.get_by_label(camera).rect();
            assert!(looped.right() <= camera.left(), "the row ends before the camera: {looped:?}, {camera:?}");
            if preview {
                assert!(camera.right() <= cut.left(), "clear of CUT: {camera:?}, {cut:?}");
            }
        }
    }
}
