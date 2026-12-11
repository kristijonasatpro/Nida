//! UI panel rendering
//!
//! Each sub-module renders a specific panel or UI section.
//! The `render_ui` function orchestrates the top-level layout.

mod add_input;
mod arrangement;
mod audio_mixer;
mod bottom_bar;
mod channel_settings;
mod clipboard_menu;
mod colours;
mod cue_bank;
mod deck_adjust;
mod deck_detail;
mod dnd;
mod dock;
pub use dock::window_viewport;
mod effects;
mod file_drop;
mod inputs;
mod insertion;
mod layers;
mod led;
mod library;
mod lower_third;
mod macros;
mod main_desk;
mod key_stroke;
mod mask_edit;
mod midi;
mod mixer;
mod modulation;
mod monitoring;
mod monitors;
mod notifications_overlay;
mod out_meters;
mod outputs;
mod playlist;
mod presentation;
mod popovers;
mod record;
mod rename;
mod right_panel;
mod rundown;
mod screens;
mod sequence;
mod slides;
mod show_menu;
mod stage;
mod stream;
mod switcher;
mod timer;
mod text;
mod tonemap;
mod transport;
pub(crate) mod utils;

use super::{UIActions, UIData};
use crate::engine::EngineCommand;
use dnd::{
    begin_fx_surface_frame, handle_effect_dnd, handle_library_dnd, handle_sequence_step_dnd,
};
use monitoring::render_monitoring_section;
use notifications_overlay::render_notifications;
use popovers::{
    clock_is_live, followers_hint, handle_midi_learn_popup, record_button, render_clock_popover,
    render_resolution_popover, render_target_fps_popover, render_transport_popover, status_popover,
    transport_color,
};

/// Forget where each channel took drops last frame, before the panels say
/// where they are this frame. A channel view that is no longer drawn — the
/// layout changed, its tab went behind another — must not keep catching
/// drops in the place it used to be.
fn begin_drop_target_frame(ctx: &egui::Context, data: &UIData) {
    ctx.memory_mut(|m| {
        for ch_idx in 0..=data.channels.len() {
            m.data.remove::<Vec<DropArea>>(drop_rects_id(ch_idx));
            m.data
                .remove::<Vec<insertion::Stack>>(insertion::stacks_id(ch_idx));
        }
        for side in 0..2 {
            m.data
                .remove::<egui::Rect>(egui::Id::new("new_ch_drop_rect").with(side));
        }
        m.data
            .remove::<(usize, egui::Rect, egui::LayerId)>(channel_settings::drop_window_id());
    });
}

fn drop_rects_id(ch_idx: usize) -> egui::Id {
    egui::Id::new("ch_drop_rect").with(ch_idx)
}

/// Where one view of a channel takes drops this frame: the part of it in
/// sight, and the layer it is drawn in.
pub(super) type DropArea = (egui::Rect, egui::LayerId);

/// Record that channel `ch_idx` takes drops in `rect` this frame: one of its
/// views, drawn by `ui` — only what of it is in sight (a row scrolled half
/// out of its panel does not reach over the next one). Another view of it —
/// Channels and Inputs side by side — adds its own, and a drop on either
/// goes to it.
pub(super) fn publish_drop_rect(ui: &egui::Ui, ch_idx: usize, rect: egui::Rect) {
    publish_drop_area(ui.ctx(), ch_idx, (rect.intersect(ui.clip_rect()), ui.layer_id()));
}

fn publish_drop_area(ctx: &egui::Context, ch_idx: usize, area: DropArea) {
    if !area.0.is_positive() {
        return;
    }
    ctx.memory_mut(|m| {
        let areas = m
            .data
            .get_temp_mut_or_default::<Vec<DropArea>>(drop_rects_id(ch_idx));
        if !areas.contains(&area) {
            areas.push(area);
        }
    });
}

/// Where channel `ch_idx` takes drops this frame: each of its views'.
pub(super) fn drop_areas(ctx: &egui::Context, ch_idx: usize) -> Vec<DropArea> {
    ctx.memory(|m| m.data.get_temp::<Vec<DropArea>>(drop_rects_id(ch_idx)))
        .unwrap_or_default()
}

/// The rects of [`drop_areas`].
pub(super) fn drop_rects(ctx: &egui::Context, ch_idx: usize) -> Vec<egui::Rect> {
    drop_areas(ctx, ch_idx).into_iter().map(|(rect, _)| rect).collect()
}

/// What is in front at `pos` for a drop: the layer drawn on top there — a
/// floating window over the panels, the panels themselves — looked through
/// where a drag's own picture or a tooltip lies on top; `None` off them all.
/// Only that layer's targets take the drop: one with none there (the Stream
/// window, say) lets nothing beneath it have it.
pub(super) fn front_layer(ctx: &egui::Context, pos: egui::Pos2) -> Option<egui::LayerId> {
    ctx.layer_id_at(pos)
        .filter(|l| !matches!(l.order, egui::Order::Tooltip | egui::Order::Debug))
}

/// The input settings window, if `pos` is over it and nothing is in front of
/// it there: its channel and rect.
pub(super) fn drop_window_at(ctx: &egui::Context, pos: egui::Pos2) -> Option<(usize, egui::Rect)> {
    let (ch_idx, rect, layer) = ctx.memory(|m| {
        m.data
            .get_temp::<(usize, egui::Rect, egui::LayerId)>(channel_settings::drop_window_id())
    })?;
    (rect.contains(pos) && front_layer(ctx, pos).is_none_or(|front| front == layer))
        .then_some((ch_idx, rect))
}

/// The channel under `pos` for a drop: the input settings window when it is
/// in front there, else the channel whose view is — of the layer in front at
/// `pos`, none if that layer has none there.
pub(super) fn drop_channel_at(
    ctx: &egui::Context,
    pos: egui::Pos2,
    channels: usize,
) -> Option<usize> {
    if let Some((ch_idx, _)) = drop_window_at(ctx, pos).filter(|(i, _)| *i < channels) {
        return Some(ch_idx);
    }
    let front = front_layer(ctx, pos);
    (0..channels).find(|&ch_idx| {
        drop_areas(ctx, ch_idx)
            .iter()
            .any(|(r, l)| r.contains(pos) && front.is_none_or(|front| *l == front))
    })
}

/// Whether a text field is being typed into: the only thing that keeps a
/// take key to itself. `wants_keyboard_input` is true for any focused widget,
/// and a box or button left focused by Tab must not swallow the take — it
/// must not be pressed by it either, which [`consume`] sees to.
///
/// A text field is known by two things together. egui keeps a field's state
/// under its id after the field is gone, and a button drawn later where the
/// field was (a name asked for, then "Save preset" in its place) gets the
/// same automatic id: by the state alone that button, holding the keyboard,
/// passed for a field, and Space pressed it. So the widget of that id must
/// also be one the pointer can drag in, as a field is (to select text) and
/// a button, a checkbox or a menu is not.
///
/// It reads, and changes nothing: asked several times as a frame begins —
/// by the take keys, GO, the clicker, the rule for Space and Enter — it
/// answers the same each time. (`Context::read_response` does not: it lets
/// go of the keyboard when the pointer was pressed elsewhere in that frame,
/// so the first asker heard "typing" and the next "not", and an Enter in
/// the frame of a click beside the field faded a channel to Main.)
fn typing(ctx: &egui::Context) -> bool {
    let Some(id) = ctx.memory(egui::Memory::focused) else {
        return false;
    };
    if egui::text_edit::TextEditState::load(ctx, id).is_none() {
        return false;
    }
    ctx.viewport(|window| {
        window
            .this_pass
            .widgets
            .get(id)
            .or_else(|| window.prev_pass.widgets.get(id))
            .is_some_and(|widget| widget.sense.senses_drag())
    })
}

/// Take a key press for a take, so it does not also press a focused button.
fn consume(ctx: &egui::Context, combo: &crate::keymap::KeyCombo) {
    let Some(key) = egui::Key::from_name(&combo.key) else {
        return;
    };
    let modifiers = egui::Modifiers {
        alt: combo.alt,
        shift: combo.shift,
        command: combo.command,
        mac_cmd: combo.command && cfg!(target_os = "macos"),
        ctrl: combo.command && !cfg!(target_os = "macos"),
    };
    ctx.input_mut(|i| i.consume_key(modifiers, key));
}

/// The show's keys acted on before any panel draws in the window drawn —
/// `ui`'s viewport: the main window's, or a panel's window of its own, on
/// its own keys: Main mode's takes (Space / Enter), the Rundown's GO, the
/// clicker's. The keys are consumed — held, as they repeat, too — so a
/// button or checkbox that still has keyboard focus does not also act on
/// them. Returns whether a text field was being typed into as the frame
/// began: Enter finishing a name takes the field's focus away while the
/// panels draw, before the keymap is looked at ([`keymap_shortcuts`]).
pub(super) fn shortcuts_first(ui: &egui::Ui, data: &UIData, actions: &mut UIActions) -> bool {
    let was_typing = typing_as_the_frame_begins(ui.ctx());
    take_to_main_shortcuts(ui, data, actions);
    rundown::go_shortcut(ui, data, actions);
    presentation::clicker_shortcuts(ui, data, actions);
    no_key_presses_a_button(ui.ctx());
    was_typing
}

/// Whether this frame's keys are a text field's or a name box's, as the
/// frame begins — what the take keys, GO, the clicker's keys and the rule
/// for Space and Enter go by. It reads and changes nothing, and nothing it
/// reads changes while a frame begins: each asker is told the same.
///
/// A text field has the keyboard — or a box that asks for a name was open
/// as the last frame ended ([`a_name_is_asked`]).
pub(super) fn typing_as_the_frame_begins(ctx: &egui::Context) -> bool {
    typing(ctx) || a_name_was_asked(ctx)
}

/// A box that asks for a name is open in this window — Rename, a bus's size
/// and place, a new step: said by the box each frame it is drawn. While it
/// is open the keys are the box's, wherever the keyboard is: Enter gives
/// the name ([`enter_beside_the_field`]), Escape puts the box away, and the
/// show's keys do nothing — Space cuts nothing, Enter fades nothing.
///
/// Before, the keys were the box's only while its field had the keyboard.
/// A click beside the field (inside the box) took it away; the Enter that
/// was meant to give the name then faded the next channel to Main, on air,
/// and the box stood there with the name neither given nor dropped (the
/// show machine, 2026-12-11). And Escape with Enter in one frame did the
/// same from inside the field: egui takes the keyboard from a field on
/// Escape before anything of Nida's is asked.
///
/// ONE such box is open at a time: asking for a name puts away any other
/// box that asks for one (`rename::ask`, `rundown::open_new_step`). Two
/// open at once shared the keys — one Enter added a rundown step and set a
/// bus's part on air — and every way of saying whose turn it was left a
/// frame in which it was both's or neither's.
///
/// `opened_now`: this is the first frame the box is drawn. Says whether the
/// keys are the box's in this frame: not in the frame it opens — the Enter
/// that came with the click that opened it is not its name's.
pub(super) fn a_name_is_asked(ctx: &egui::Context, opened_now: bool) -> bool {
    // The id first: it reads the context, which `data_mut` holds locked.
    let id = name_asked_id(ctx);
    ctx.data_mut(|d| d.get_temp_mut_or_default::<NameAsked>(id).drawn = true);
    !opened_now
}

/// The name box has closed in this frame: with it gone the keys are the
/// show's from the next frame on — not a frame later.
pub(super) fn a_name_box_closed(ctx: &egui::Context) {
    let id = name_asked_id(ctx);
    ctx.data_mut(|d| d.get_temp_mut_or_default::<NameAsked>(id).drawn = false);
}

/// A window's name box: whether it is drawn (and still open) this frame,
/// and whether it was open as the last frame ended.
#[derive(Clone, Copy, Default)]
struct NameAsked {
    drawn: bool,
    as_the_last_frame_ended: bool,
}

/// Where a window's [`NameAsked`] is kept.
fn name_asked_id(ctx: &egui::Context) -> egui::Id {
    egui::Id::new("a_name_is_asked").with(ctx.viewport_id())
}

/// As a frame ends (the keymap is looked at last): whether a name box was
/// open in it — written every frame, a box or none, for the frame after.
fn note_the_frames_end(ctx: &egui::Context) {
    let id = name_asked_id(ctx);
    ctx.data_mut(|d| {
        let asked = d.get_temp_mut_or_default::<NameAsked>(id);
        asked.as_the_last_frame_ended = std::mem::take(&mut asked.drawn);
    });
}

/// Whether a name box was open in this window as the last frame ended.
fn a_name_was_asked(ctx: &egui::Context) -> bool {
    let id = name_asked_id(ctx);
    ctx.data(|d| d.get_temp::<NameAsked>(id))
        .is_some_and(|asked| asked.as_the_last_frame_ended)
}

/// For the name box, once the keys are its own ([`a_name_is_asked`]): Enter
/// was pressed this frame while its field did not have the keyboard — the
/// press was taken from the panels ([`no_key_presses_a_button`]) and is the
/// box's: it gives the name, as Enter in the field does.
pub(super) fn enter_beside_the_field(ctx: &egui::Context) -> bool {
    let id = keys_taken_id(ctx);
    ctx.data(|d| d.get_temp::<FrameKeys>(id)).is_some_and(|frame| {
        frame.keys.iter().any(|(combo, taken)| {
            *taken && combo.key == "Enter" && !combo.command && !combo.shift && !combo.alt
        })
    })
}

/// A frame's keys in one window, written as the frame begins — every frame,
/// with keys or none, so that nothing of one frame is there for another (a
/// panel's window closed and opened again has the same id and starts its
/// frames anew).
#[derive(Clone, Default)]
struct FrameKeys {
    /// The frame's keys were a text field's or a name box's (see
    /// [`typing_as_the_frame_begins`]).
    was_typing: bool,
    /// The keys first pressed, in the order pressed, each with whether it
    /// was taken from the panels.
    keys: Vec<(crate::keymap::KeyCombo, bool)>,
}

/// Where a window's [`FrameKeys`] are kept.
fn keys_taken_id(ctx: &egui::Context) -> egui::Id {
    egui::Id::new("keys_taken_from_the_panels").with(ctx.viewport_id())
}

/// Space and Enter press nothing that merely holds the keyboard.
///
/// egui "clicks" whatever has the keyboard focus when either is pressed — a
/// button, a checkbox, a menu — and Tab puts the focus on such a thing, also
/// out of a text field. In a show those two keys are worked with (a take, a
/// clicker, a key held down and repeating), and what they would press may be
/// on air: Cut, Fade, Start streaming, an output's Stop, a destination's
/// switch, a mute. Main mode already takes its own two keys away from the
/// panels ([`take_to_main_shortcuts`]); this is the same for every mode and
/// every mapping: unless a text field is being typed into, the presses of
/// Space and Enter are taken out of what the panels see this frame. The
/// keymap is still given them ([`keymap_shortcuts`]), so a key mapped to
/// either works as before. A click of the pointer presses a button; a key
/// presses what it is mapped to; nothing else.
fn no_key_presses_a_button(ctx: &egui::Context) {
    // A text field being typed into keeps its keys — unless Tab is pressed
    // in the same frame: the keyboard moves on to the next control as the
    // frame is drawn, and a Space or Enter of that frame would press IT (a
    // destination's switch, after its password field). The space typed
    // still reaches the field as text. Tab alone, as egui has it: with
    // Shift it moves the keyboard back only in the next frame, with any
    // other modifier not at all — the field has this frame's keys, the
    // Enter that finishes a name among them.
    let keyboard_moves = ctx.input(|i| {
        i.events.iter().any(|event| {
            matches!(
                event,
                egui::Event::Key {
                    key: egui::Key::Tab,
                    pressed: true,
                    modifiers,
                    ..
                } if !modifiers.any()
            )
        })
    });
    // A field that HAS the keyboard keeps the two keys. With a name box
    // open and its field without the keyboard (`was_typing` without
    // `field`) they are taken from the panels like any other time — no
    // button is pressed — and, the frame's keys being the box's, go to no
    // shortcut: the box reads its Enter from what was taken.
    let field = typing(ctx);
    let was_typing = typing_as_the_frame_begins(ctx);
    let mut keys = Vec::new();
    if !field || keyboard_moves {
        ctx.input_mut(|i| {
            i.events.retain(|event| match event {
                egui::Event::Key {
                    key,
                    pressed: true,
                    repeat,
                    modifiers,
                    ..
                } => {
                    let taken = matches!(key, egui::Key::Space | egui::Key::Enter);
                    if !repeat {
                        keys.push((crate::keymap::KeyCombo::from_egui(*key, modifiers), taken));
                    }
                    !taken
                }
                _ => true,
            });
        });
    }
    // The id first: it reads the context, which `data_mut` holds locked.
    let id = keys_taken_id(ctx);
    ctx.data_mut(|d| d.insert_temp(id, FrameKeys { was_typing, keys }));
}

/// The keys first pressed this frame in the window drawn, for the keymap, in
/// the order pressed: those the panels still see and the Space and Enter
/// presses taken from them ([`no_key_presses_a_button`]). Every reader of
/// the keymap asks here — the show's shortcuts and the Stage editor's — so a
/// key mapped to Space or Enter does what it is mapped to in each.
pub(super) fn pressed_keys(ctx: &egui::Context) -> Vec<crate::keymap::KeyCombo> {
    let mut seen = crate::usecases::ui::keyboard::collect_pressed_keys(ctx);
    let id = keys_taken_id(ctx);
    let frame = ctx.data(|d| d.get_temp::<FrameKeys>(id)).unwrap_or_default();
    if !frame.keys.iter().any(|(_, taken)| *taken) {
        return seen;
    }
    // In the order pressed. A key not taken counts only if it is still in
    // the input (something may have used it up since).
    let mut pressed: Vec<_> = frame
        .keys
        .into_iter()
        .filter_map(|(combo, taken)| {
            if taken {
                return Some(combo);
            }
            let at = seen.iter().position(|still| *still == combo)?;
            Some(seen.remove(at))
        })
        .collect();
    pressed.append(&mut seen);
    pressed
}

/// Whether a text field is, or as the frame began was, being typed into in
/// the window drawn: a key without ⌘ pressed then is a letter of a name, or
/// the Enter that finishes it — not a shortcut. For every reader of the
/// keymap, as [`pressed_keys`] is.
pub(super) fn typed_into(ctx: &egui::Context) -> bool {
    if typing(ctx) {
        return true;
    }
    let id = keys_taken_id(ctx);
    ctx.data(|d| d.get_temp::<FrameKeys>(id))
        .is_some_and(|frame| frame.was_typing)
}

/// Space cuts and Enter fades the selected channel to Main — or whatever keys
/// the keymap binds to those actions — in Main mode, when no text field is
/// being typed into.
fn take_to_main_shortcuts(ui: &egui::Ui, data: &UIData, actions: &mut UIActions) {
    use crate::keymap::{ActionId, KeyTarget};
    if !main_desk::in_main_mode(data)
        || data.keyboard_learn_active
        || data.stage_editor_open
        || typing_as_the_frame_begins(ui.ctx())
    {
        return;
    }
    for (combo, repeat) in crate::usecases::ui::keyboard::collect_key_downs(ui.ctx()) {
        let fade = match data.keymap_bindings.get(&combo) {
            Some(KeyTarget::Action(ActionId::CutToMain)) => false,
            Some(KeyTarget::Action(ActionId::FadeToMain)) => true,
            _ => continue,
        };
        consume(ui.ctx(), &combo);
        if !repeat {
            main_desk::take_next(data, actions, fade);
        }
    }
}

/// The keymap's shortcuts pressed this frame (see `crate::keymap`) in the
/// window drawn — `ui`'s viewport: the main window's, or a panel's window of
/// its own, on its own keys and its own text field (see
/// `dock::render_window`). `was_typing`: a text field was typed into as the
/// frame began there.
pub(super) fn keymap_shortcuts(ui: &egui::Ui, data: &UIData, actions: &mut UIActions, was_typing: bool) {
    use crate::keymap::{ActionId, KeyTarget};
    // With the Space and Enter presses taken from the panels as the frame
    // began (see `no_key_presses_a_button`): a key mapped to either still
    // does what it is mapped to.
    let pressed = pressed_keys(ui.ctx());
    note_the_frames_end(ui.ctx());

    if data.keyboard_learn_active {
        // In learn mode: intercept key presses for binding, don't dispatch normally
        if let Some(combo) = pressed.first() {
            actions.session.keyboard_learn_bind = Some(combo.clone());
        }
    } else {
        // Normal dispatch: look up each pressed key in the keymap
        for combo in &pressed {
            // A letter typed into a name is a letter: no key without ⌘
            // acts while a text field is typed into — one learned for a
            // layer's opacity or a mute changed the show as a name was
            // typed — nor the Enter that finishes it.
            if !combo.command && (was_typing || typing(ui.ctx())) {
                continue;
            }
            if let Some(target) = data.keymap_bindings.get(combo) {
                match target {
                    KeyTarget::Action(ActionId::Undo) => actions.session.undo_requested = true,
                    KeyTarget::Action(ActionId::Redo) => actions.session.redo_requested = true,
                    KeyTarget::Action(ActionId::Save) => actions.session.save_requested = true,
                    KeyTarget::Action(ActionId::ToggleLibrary) => {
                        if !ui.egui_wants_keyboard_input() {
                            actions.session.toggle_library_panel = true;
                        }
                    }
                    KeyTarget::Action(ActionId::ToggleStageEditor) => {
                        actions.session.toggle_stage_editor = true;
                    }
                    KeyTarget::Action(ActionId::ToggleMidiLearn) => {
                        actions.session.midi_learn_toggle = true;
                    }
                    KeyTarget::Action(ActionId::ToggleKeyboardLearn) => {
                        actions.session.keyboard_learn_toggle = true;
                    }
                    KeyTarget::Action(
                        id @ (ActionId::Copy | ActionId::Paste | ActionId::Duplicate),
                    ) => {
                        // Never into a text field, never over an automation
                        // lane (its own breakpoint clipboard), and never
                        // while an arrangement slice selection is armed (its
                        // slice clipboard wins). See
                        // /spec/arrangement-selection.md § Copy.
                        if !ui.egui_wants_keyboard_input()
                            && !arrangement::a_lane_is_selected(ui.ctx())
                            && !arrangement::selection_active(ui.ctx())
                        {
                            clipboard_menu::shortcut(*id, data, actions);
                        }
                    }
                    KeyTarget::ParamPath(path) => {
                        actions
                            .commands
                            .push(EngineCommand::ToggleParam { path: path.clone() });
                    }
                    // Stage-context actions are handled in stage.rs
                    KeyTarget::Action(_) => {}
                }
            }
        }
    }
}

/// Give text the glyphs egui's text font lacks — "→", which Nida's labels
/// and notices use ("System Settings → Displays", "ON MAIN A → B"), drew as
/// a box — from egui's own monospace font, Hack, which has them: the last
/// fallback. Once for each context; from the next frame on.
fn complete_the_fonts(ctx: &egui::Context) {
    let done = egui::Id::new("nida_fonts_completed");
    if ctx.data(|d| d.get_temp::<bool>(done)).unwrap_or(false) {
        return;
    }
    ctx.data_mut(|d| d.insert_temp(done, true));
    let mut fonts = egui::FontDefinitions::default();
    if let Some(text) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
        text.push("Hack".to_owned());
    }
    ctx.set_fonts(fonts);
}

/// What the top bar's other items took last frame: from the STREAM button
/// to the end of the left half, less the live stats and the STREAM and REC
/// buttons (counted as they are now); and the right half.
#[derive(Clone, Copy)]
struct TopBarRoom {
    others: f32,
    right: f32,
}

fn top_bar_room_id() -> egui::Id {
    egui::Id::new("top_bar_room")
}

/// Room kept free between the top bar's halves.
const TOP_BAR_MARGIN: f32 = 12.0;

/// The fullest form of the live stats beside STREAM and REC that fits the
/// top bar — 0 everything, 1 short, 2 the bars alone — and how much of the
/// row each form takes. A narrow window had the stats run under the target
/// frame rate and the resolution. Judged by the room from the STREAM button
/// to the bar's end now, less what the other items took last frame, against
/// how much each form takes now; the first frame has them whole.
fn live_stats_tier(ui: &egui::Ui, data: &UIData) -> (u8, [f32; 3], f32) {
    let widths = [0u8, 1, 2].map(|tier| {
        stream::stats_width(ui, data, tier) + record::stats_width(ui, data, tier)
    });
    // The buttons as they are now: they widen by their clocks as a stream
    // or a recording starts, the very frame the stats appear.
    let buttons = stream::button_width(ui, data) + record::button_width(ui, data);
    let Some(last) = ui.ctx().data(|d| d.get_temp::<TopBarRoom>(top_bar_room_id())) else {
        return (0, widths, buttons);
    };
    let room = ui.available_width() - last.others - last.right - buttons;
    let tier = (0..3u8)
        .find(|&tier| room - widths[usize::from(tier)] >= TOP_BAR_MARGIN)
        .unwrap_or(2);
    (tier, widths, buttons)
}

pub fn render_ui(ui: &mut egui::Ui, data: &UIData) -> UIActions {
    let mut actions = UIActions::new();

    complete_the_fonts(ui.ctx());

    // Disable all egui animations — instant panel/widget transitions
    ui.global_style_mut(|style| {
        style.animation_time = 0.0;
    });

    // Before any panel publishes: drop surfaces are rebuilt every frame.
    begin_fx_surface_frame(ui.ctx());
    begin_drop_target_frame(ui.ctx(), data);

    let was_typing = shortcuts_first(ui, data, &mut actions);

    // The panel arrangement this frame works on: the Layout menu and the
    // dock change it, and it goes back to the runner at the end.
    let mut screen = data.screen.clone();

    // === TOP BAR: Save button + FPS/BPM status ===
    egui::Panel::top("top_bar").exact_size(28.0).show(ui, |ui| {
        ui.horizontal_centered(|ui| {
            let any_learn = data.midi_learn_active || data.keyboard_learn_active;
            // Undo / Redo / Save — in learn mode: show glow + select target on click.
            // Outside learn mode: normal action on click.
            {
                let undo_enabled = if any_learn { true } else { data.can_undo };
                let undo_resp = ui
                    .add_enabled(undo_enabled, egui::Button::new("↩ Undo"))
                    .on_hover_text("Undo (⌘Z)");
                if any_learn {
                    if data.midi_learn_active {
                        let is_target = data.midi_learn_target.as_deref() == Some("action/undo");
                        if is_target {
                            super::widgets::draw_midi_learn_selected(ui, undo_resp.rect);
                        } else {
                            super::widgets::draw_midi_learn_glow(ui, undo_resp.rect);
                        }
                        if undo_resp.clicked() {
                            actions.session.midi_learn_select = Some("action/undo".to_string());
                        }
                    } else {
                        let is_target = data.keyboard_learn_target.as_deref() == Some("Undo");
                        if is_target {
                            super::widgets::draw_keyboard_learn_selected(ui, undo_resp.rect);
                        } else {
                            super::widgets::draw_keyboard_learn_glow(ui, undo_resp.rect);
                        }
                        if undo_resp.clicked() {
                            actions.session.keyboard_learn_select = Some(
                                crate::keymap::KeyTarget::Action(crate::keymap::ActionId::Undo),
                            );
                        }
                    }
                } else if undo_resp.clicked() {
                    actions.session.undo_requested = true;
                }
            }
            {
                let redo_enabled = if any_learn { true } else { data.can_redo };
                let redo_resp = ui
                    .add_enabled(redo_enabled, egui::Button::new("↪ Redo"))
                    .on_hover_text("Redo (⌘⇧Z)");
                if any_learn {
                    if data.midi_learn_active {
                        let is_target = data.midi_learn_target.as_deref() == Some("action/redo");
                        if is_target {
                            super::widgets::draw_midi_learn_selected(ui, redo_resp.rect);
                        } else {
                            super::widgets::draw_midi_learn_glow(ui, redo_resp.rect);
                        }
                        if redo_resp.clicked() {
                            actions.session.midi_learn_select = Some("action/redo".to_string());
                        }
                    } else {
                        let is_target = data.keyboard_learn_target.as_deref() == Some("Redo");
                        if is_target {
                            super::widgets::draw_keyboard_learn_selected(ui, redo_resp.rect);
                        } else {
                            super::widgets::draw_keyboard_learn_glow(ui, redo_resp.rect);
                        }
                        if redo_resp.clicked() {
                            actions.session.keyboard_learn_select = Some(
                                crate::keymap::KeyTarget::Action(crate::keymap::ActionId::Redo),
                            );
                        }
                    }
                } else if redo_resp.clicked() {
                    actions.session.redo_requested = true;
                }
            }
            {
                let save_resp = ui.button("💾 Save").on_hover_text("Save workspace (⌘S)");
                if any_learn {
                    if data.midi_learn_active {
                        let is_target = data.midi_learn_target.as_deref() == Some("action/save");
                        if is_target {
                            super::widgets::draw_midi_learn_selected(ui, save_resp.rect);
                        } else {
                            super::widgets::draw_midi_learn_glow(ui, save_resp.rect);
                        }
                        if save_resp.clicked() {
                            actions.session.midi_learn_select = Some("action/save".to_string());
                        }
                    } else {
                        let is_target = data.keyboard_learn_target.as_deref() == Some("Save");
                        if is_target {
                            super::widgets::draw_keyboard_learn_selected(ui, save_resp.rect);
                        } else {
                            super::widgets::draw_keyboard_learn_glow(ui, save_resp.rect);
                        }
                        if save_resp.clicked() {
                            actions.session.keyboard_learn_select = Some(
                                crate::keymap::KeyTarget::Action(crate::keymap::ActionId::Save),
                            );
                        }
                    }
                } else if save_resp.clicked() {
                    actions.session.save_requested = true;
                }
            }
            show_menu::render_show_menu(ui, data, &mut actions);

            ui.separator();

            // Performance and Arrangement are two views of one scene, so the
            // switch is a toggle rather than a mode people enter and leave.
            // See /spec/arrangement.md § UI.
            {
                let label = if data.arrangement_mode_open {
                    "▶ Perform"
                } else {
                    "▤ Arrange"
                };
                let hover = if data.arrangement_mode_open {
                    "Back to the mixer. The arrangement keeps driving decks either way."
                } else {
                    "Lay decks out against show time"
                };
                if ui.button(label).on_hover_text(hover).clicked() {
                    actions.session.toggle_arrangement_mode = true;
                }
            }

            dock::render_layout_menu(ui, &mut screen, data, &mut actions);

            ui.separator();
            let stats_start = ui.cursor().left();
            let (stats_tier, stats_widths, stats_buttons) = live_stats_tier(ui, data);
            stream::render_stream_button(ui, data);
            stream::render_stream_stats(ui, data, stats_tier);
            record::render_record_button(ui, data);
            record::render_record_stats(ui, data, stats_tier);

            ui.separator();
            render_monitoring_section(ui, data, &mut actions);
            if data.pending_deck_loads > 0 {
                ui.spinner();
                ui.label(
                    egui::RichText::new(if data.pending_deck_loads == 1 {
                        "Loading 1 deck…".to_string()
                    } else {
                        format!("Loading {} decks…", data.pending_deck_loads)
                    })
                    .small()
                    .color(egui::Color32::from_rgb(180, 180, 255)),
                );
                ui.ctx().request_repaint();
            }

            // Learn mode indicators
            if data.midi_learn_active {
                let text = egui::RichText::new("🎹 MIDI LEARN")
                    .color(egui::Color32::from_rgb(180, 100, 255))
                    .strong();
                if ui
                    .button(text)
                    .on_hover_text("Click to exit MIDI learn mode")
                    .clicked()
                {
                    actions.session.midi_learn_toggle = true;
                }
            }
            if data.keyboard_learn_active {
                let text = egui::RichText::new("⌨ KB LEARN")
                    .color(egui::Color32::from_rgb(255, 165, 0))
                    .strong();
                if ui
                    .button(text)
                    .on_hover_text("Click to exit keyboard learn mode")
                    .clicked()
                {
                    actions.session.keyboard_learn_toggle = true;
                }
            }

            let left_end = ui.cursor().left();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // BPM from unified clock (MIDI > OSC > Audio > --)
                let bpm_text = if let Some(bpm) = data.clock_bpm {
                    format!("{bpm:.0} BPM")
                } else {
                    "-- BPM".to_string()
                };
                if let Some(dev) = &data.clock_device_name {
                    ui.label(egui::RichText::new(format!("({dev})")).weak().small());
                }
                // Clickable BPM label → opens clock source popover
                let bpm_rich = if clock_is_live(data) {
                    egui::RichText::new(&bpm_text).monospace()
                } else {
                    egui::RichText::new(&bpm_text).monospace().weak()
                };
                let bpm_response = ui
                    .add(egui::Label::new(bpm_rich).sense(egui::Sense::click()))
                    .on_hover_text(format!(
                        "{} — {}. Click to select clock source",
                        if data.clock_active {
                            data.clock_source.as_str()
                        } else {
                            "No clock source"
                        },
                        followers_hint(data.clock_beat_followers, "the beat")
                    ));
                status_popover(&bpm_response, |ui| {
                    render_clock_popover(ui, data, &mut actions);
                });

                ui.separator();

                // Show position sits beside the tempo it will eventually be
                // able to drive: both answer "where are we?", one in bars
                // and one in absolute time.
                let transport_response = ui
                    .add(
                        egui::Label::new(
                            egui::RichText::new(&data.transport.timecode)
                                .monospace()
                                .color(transport_color(data)),
                        )
                        .sense(egui::Sense::click()),
                    )
                    .on_hover_text(format!(
                        "{} — {}. Click for transport controls",
                        data.transport.status_label,
                        followers_hint(data.transport.followers, "the transport")
                    ));
                status_popover(&transport_response, |ui| {
                    render_transport_popover(ui, data, &mut actions);
                });

                record_button(ui, data, &mut actions);

                ui.separator();

                // Resolution selector
                let res_label = if data.render_auto {
                    format!("📐 Auto {}×{}", data.render_width, data.render_height)
                } else {
                    format!("📐 {}×{}", data.render_width, data.render_height)
                };
                // A smaller size would do for every output: said here, so it
                // is seen without opening the menu.
                let (res_text, res_hover) = match &data.render_hint {
                    Some(hint) => (
                        egui::RichText::new(format!("{res_label} ⬇"))
                            .monospace()
                            .color(egui::Color32::from_rgb(230, 170, 60)),
                        format!(
                            "{}×{} is enough for every screen, feed and recording with a \
                             size of its own — click for more",
                            hint.size.0, hint.size.1
                        ),
                    ),
                    None => (
                        egui::RichText::new(&res_label).monospace(),
                        "Click to change render resolution".to_string(),
                    ),
                };
                let res_response = ui
                    .add(egui::Label::new(res_text).sense(egui::Sense::click()))
                    .on_hover_text(res_hover);
                status_popover(&res_response, |ui| {
                    render_resolution_popover(ui, data, &mut actions);
                });

                ui.separator();

                // FPS target selector
                let fps_target_label = if data.target_fps == 0 {
                    "🎯 Uncapped".to_string()
                } else {
                    format!("🎯 {}fps", data.target_fps)
                };
                let fps_target_response = ui
                    .add(
                        egui::Label::new(egui::RichText::new(&fps_target_label).monospace())
                            .sense(egui::Sense::click()),
                    )
                    .on_hover_text("Click to change target FPS");
                status_popover(&fps_target_response, |ui| {
                    render_target_fps_popover(ui, data, &mut actions);
                });
                // What the other items took, for the next frame's live stats
                // to fit (see `live_stats_tier`).
                let room = TopBarRoom {
                    others: left_end
                        - stats_start
                        - stats_widths[usize::from(stats_tier)]
                        - stats_buttons,
                    right: ui.max_rect().right() - ui.min_rect().left(),
                };
                ui.ctx()
                    .data_mut(|d| d.insert_temp(top_bar_room_id(), room));
            });
        });
    });

    // === PANELS: the dock, arranged by the screen layout ===
    let desk = egui::CentralPanel::default()
        .frame(egui::Frame::NONE.fill(ui.style().visuals.panel_fill))
        .show(ui, |ui| {
            dock::render_dock(ui, &mut screen, data, &mut actions)
        })
        .inner;

    // === INPUT SETTINGS: double-click a channel or a deck card ===
    channel_settings::render_channel_settings(ui.ctx(), desk, data, &mut actions);
    // After the settings window has looked at the selection, which a take
    // changes without moving that window.
    main_desk::swap_preview_after_take(ui.ctx(), data, &mut actions);
    let own_windows: Vec<egui::ViewportId> =
        screen.windows.iter().map(|w| dock::window_viewport(w.pane)).collect();
    rename::render_rename_in(ui.ctx(), data, &mut actions, &own_windows);
    // A Rundown in a window of its own opens its step windows there.
    if !screen.in_window(crate::usecases::ui::screen_layout::Pane::Rundown) {
        rundown::render_windows(ui.ctx(), data, &mut actions);
    }
    led::render_led_window(ui.ctx(), data, &mut actions);
    screens::render_screens_window(ui.ctx(), data, &mut actions);
    add_input::render_add_input(ui.ctx(), data, &mut actions);
    playlist::render_playlist_window(ui.ctx(), data, &mut actions);
    presentation::take_chosen(ui.ctx(), &mut actions);
    slides::take_chosen_files(ui.ctx(), &mut actions);
    timer::render_timer_window(ui.ctx(), data, &mut actions);

    // === STREAM: the top bar's STREAM button opens it ===
    stream::render_stream_window(ui.ctx(), data, &mut actions);
    record::render_record_window(ui.ctx(), data, &mut actions);

    // === LIBRARY DnD: deferred drop handler ===
    handle_library_dnd(ui, data, &mut actions);

    // === FILES FROM FINDER: highlight while hovering, add on drop ===
    file_drop::handle_file_drop(ui, data, &mut actions);

    // === EFFECT REORDER DnD: deferred drop handler ===
    handle_effect_dnd(ui, data, &mut actions);

    // === SEQUENCE STEP REORDER DnD: deferred drop handler ===
    handle_sequence_step_dnd(ui, data, &mut actions);

    // === NOTIFICATION OVERLAY ===
    render_notifications(ui, &data.notifications, &mut actions);

    // === GLOBAL RIGHT-CLICK: Toggle MIDI Learn Mode ===
    handle_midi_learn_popup(ui, data, &mut actions);

    // === KEYBOARD SHORTCUTS (data-driven via keymap) ===
    keymap_shortcuts(ui, data, &mut actions, was_typing);

    // L (or its binding) opens and closes the Library panel, wherever the
    // layout keeps it.
    if actions.session.toggle_library_panel {
        screen.toggle(crate::usecases::ui::screen_layout::Pane::Library);
    }
    for (pane, open) in std::mem::take(&mut actions.session.panel_requests) {
        if open {
            screen.open(pane);
        } else {
            screen.close(pane);
        }
    }
    actions.session.screen_layout = Some(screen);

    // ⌘+, ⌘− and ⌘0, last, where egui takes them: the windows' zoom (a
    // panel's own window has taken its own already).
    actions.session.zoom = super::zoom_asked(ui.ctx()).or(actions.session.zoom);

    actions
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::kittest::Queryable;

    /// Streaming to two destinations, one struggling, and recording.
    fn streaming_and_recording() -> UIData {
        use crate::streaming::{DestinationState, StreamDestination};
        let mut data = UIData::test_fixture();
        data.stream_settings.options.video_kbps = 2500;
        data.stream_settings.options.audio_kbps = 160;
        for (i, name) in ["YouTube", "Cloudflare"].into_iter().enumerate() {
            data.stream_settings.destinations[i] = StreamDestination {
                enabled: true,
                name: name.into(),
                url: "rtmps://live.example.com/live".into(),
                key: "key".into(),
                ..StreamDestination::default()
            };
        }
        let status = &mut data.stream_status;
        status.live = true;
        status.live_secs = 600.0;
        status.destinations[0].state = DestinationState::Live;
        status.destinations[0].kbps = 2900.0;
        status.destinations[1].state = DestinationState::Struggling;
        status.destinations[1].kbps = 1600.0;
        status.destinations[1].dropped_bytes = 2_660_000 / 8 * 30;
        status.destinations[1].dropped_secs = 30.0;
        let record = &mut data.record.status;
        record.recording = true;
        record.secs = 600.0;
        record.bytes = 1_200_000_000;
        record.free_bytes = Some(230_000_000_000);
        data
    }

    /// The whole UI `width` points wide, a few frames on.
    fn top_bar_at(width: f32) -> egui_kittest::Harness<'static, UIActions> {
        let data = std::rc::Rc::new(streaming_and_recording());
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(width, 900.0))
            .build_ui_state(
                move |ui, actions: &mut UIActions| *actions = render_ui(ui, &data),
                UIActions::new(),
            );
        // Live, it never settles; the stats take their form on the second.
        harness.run_steps(4);
        harness
    }

    /// The left half's last figure ends before the right half begins.
    fn clear_of_the_right(harness: &egui_kittest::Harness<'static, UIData>) -> bool {
        let last_left = harness.get_by_label_contains("decks ~").rect();
        let first_right = harness.get_by_label("🎯 60fps").rect();
        last_left.right() <= first_right.left()
    }

    /// The very frame a stream and a recording start — their buttons
    /// widening with their clocks, the stats appearing — nothing runs under
    /// the right half at any width: the buttons are counted as they are
    /// now. (Judged by last frame's narrower buttons, a form near its
    /// cut-off fitted on paper and overlapped on screen; laying the frame
    /// out again instead would have lost a key pressed in it.)
    #[test]
    fn the_frame_a_stream_starts_keeps_clear_of_the_right_hand_controls() {
        let live = streaming_and_recording();
        for width in (1380..=1900).step_by(6) {
            let mut idle = UIData::test_fixture();
            idle.stream_settings = live.stream_settings.clone();
            #[allow(clippy::cast_precision_loss)]
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(width as f32, 900.0))
                .build_ui_state(
                    |ui, data: &mut UIData| {
                        let _ = render_ui(ui, data);
                    },
                    idle,
                );
            harness.run_steps(3);
            harness.state_mut().stream_status = live.stream_status.clone();
            harness.state_mut().record = live.record.clone();
            harness.step();
            assert!(clear_of_the_right(&harness), "{width} wide: the first live frame");
        }
    }

    /// The form of the live stats shown: 0 whole, 1 short, 2 the bars.
    fn shown_form(harness: &egui_kittest::Harness<'static, UIActions>) -> u8 {
        if harness.query_by_label("Dropped ~1800 (5.0%)").is_some() {
            0
        } else if harness.query_by_label("5.0%").is_some() {
            1
        } else {
            2
        }
    }

    /// Across window widths, frame after frame, the live stats keep one form
    /// and never run under the right-hand controls: counted with the row's
    /// gaps, a form that fits is not given up the next frame and taken back
    /// the one after. From 1380 points: narrower, the top bar's other items
    /// alone no longer fit beside the right-hand ones, stats or none.
    #[test]
    fn the_live_stats_keep_their_form_and_their_room_frame_after_frame() {
        for width in (1380..=1900).step_by(20) {
            #[allow(clippy::cast_precision_loss)]
            let mut harness = top_bar_at(width as f32);
            let mut forms = Vec::new();
            for _ in 0..4 {
                harness.run_steps(1);
                let last_left = harness.get_by_label_contains("decks ~").rect();
                let first_right = harness.get_by_label("🎯 60fps").rect();
                assert!(
                    last_left.right() <= first_right.left(),
                    "{width} wide: the left ends at {}, the right begins at {}",
                    last_left.right(),
                    first_right.left()
                );
                forms.push(shown_form(&harness));
            }
            assert!(
                forms.windows(2).all(|pair| pair[0] == pair[1]),
                "{width} wide: {forms:?}"
            );
        }
    }

    /// The live stats never run under the right-hand controls: in a window
    /// 1440 points wide, streaming and recording, they shorten until the
    /// left half's last figure ends before the target frame rate begins;
    /// at 1920 there is room for them whole.
    #[test]
    fn the_live_stats_shorten_to_keep_clear_of_the_right_hand_controls() {
        let narrow = top_bar_at(1440.0);
        let last_left = narrow.get_by_label_contains("decks ~").rect();
        let first_right = narrow.get_by_label("🎯 60fps").rect();
        assert!(
            last_left.right() + TOP_BAR_MARGIN / 2.0 <= first_right.left(),
            "left ends at {}, right begins at {}",
            last_left.right(),
            first_right.left()
        );
        assert!(
            narrow.query_by_label("Dropped ~1800 (5.0%)").is_none(),
            "shortened at 1440"
        );

        let wide = top_bar_at(1920.0);
        wide.get_by_label("Dropped ~1800 (5.0%)");
        wide.get_by_label("1.2 GB · 230.0 GB free");
    }

    /// Every character the UI writes has a glyph in the fonts it draws
    /// with. One without drew as a box — the Arrange button's icon, "→" in
    /// "System Settings → Privacy & Security", "✓" — in labels nobody had
    /// looked at closely. Scans the string literals of `src/usecases/ui`.
    #[test]
    fn every_character_the_ui_writes_can_be_drawn() {
        let ctx = egui::Context::default();
        // The fonts set in one pass are used from the next.
        for _ in 0..2 {
            let mut pass =
                ctx.run_ui(egui::RawInput::default(), |ui| complete_the_fonts(ui.ctx()));
            pass.textures_delta.clear();
        }
        let font = egui::FontId::proportional(12.0);
        let literal = |line: &str| -> Vec<String> {
            line.split('"').skip(1).step_by(2).map(str::to_string).collect()
        };
        let mut boxes = std::collections::BTreeSet::new();
        let mut dirs = vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/usecases/ui")];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).expect("the UI sources") {
                let path = entry.expect("an entry").path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                if path.extension().is_none_or(|e| e != "rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).expect("a source file");
                for (n, line) in text.lines().enumerate() {
                    if line.trim_start().starts_with("//") {
                        continue;
                    }
                    for piece in literal(line) {
                        for c in piece.chars() {
                            // Emoji joiners, presentation selectors and
                            // combining marks have no width of their own.
                            let marks = matches!(c, '\u{0300}'..='\u{036f}' | '\u{20d0}'..='\u{20ff}');
                            if c.is_ascii() || marks || c == '\u{fe0f}' || c == '\u{200d}' {
                                continue;
                            }
                            // Not `has_glyph`: it calls a glyph missing when it
                            // shares a face with the replacement box (▶, ⚠ do).
                            // A glyph in no face has no width.
                            if ctx.fonts_mut(|f| f.glyph_width(&font, c)) <= 0.0 {
                                let file = path.file_name().unwrap_or_default().to_string_lossy();
                                boxes.insert(format!("{c:?} {file}:{}", n + 1));
                            }
                        }
                    }
                }
            }
        }
        assert!(boxes.is_empty(), "drawn as a box: {boxes:#?}");
    }

    /// Toasts stop part way down the window, each at most six lines (the
    /// rest on its hover), and a click on a toast's body puts it away
    /// instead of reaching the control under it.
    #[test]
    fn toasts_stop_part_way_down_and_a_click_puts_one_away() {
        let mut data = UIData::test_fixture();
        data.notifications = (1..=5)
            .map(|id| crate::usecases::ui::NotificationUI {
                id,
                level: crate::notifications::NotificationLevel::Warning,
                message: "a long notice ".repeat(60),
                progress: 0.1,
            })
            .collect();
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1280.0, 720.0))
            .build_ui_state(
                move |ui, dismissed: &mut Vec<u64>| {
                    let actions = render_ui(ui, &data);
                    dismissed.extend(actions.session.notifications_to_dismiss.iter().copied());
                },
                Vec::new(),
            );
        // Toasts repaint for their countdown: step, don't settle.
        harness.run_steps(3);
        let toast = |id: u64| {
            harness
                .ctx
                .memory(|m| m.area_rect(egui::Id::new(("notification", id))))
        };
        let first = toast(1).expect("the first toast");
        assert!(first.height() < 140.0, "six lines at most: {first:?}");
        assert!(toast(2).is_some(), "a second fits");
        assert!(toast(3).is_none(), "a third would run past 40 % of the window");

        let at = first.center();
        harness.event(egui::Event::PointerMoved(at));
        for pressed in [true, false] {
            harness.event(egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::default(),
            });
            harness.run_steps(1);
        }
        assert_eq!(harness.state().as_slice(), [1], "the toast clicked, put away");
    }

    /// A toast arriving between a press on another and its release — taking
    /// the place pressed — is not the one put away.
    #[test]
    fn a_toast_arriving_mid_click_is_not_put_away() {
        let notice = |id: u64| crate::usecases::ui::NotificationUI {
            id,
            level: crate::notifications::NotificationLevel::Info,
            message: format!("notice {id}"),
            progress: 0.1,
        };
        let data = std::rc::Rc::new(std::cell::RefCell::new(UIData::test_fixture()));
        data.borrow_mut().notifications = vec![notice(1)];
        let shown = std::rc::Rc::clone(&data);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1280.0, 720.0))
            .build_ui_state(
                move |ui, dismissed: &mut Vec<u64>| {
                    let actions = render_ui(ui, &shown.borrow());
                    dismissed.extend(actions.session.notifications_to_dismiss.iter().copied());
                },
                Vec::new(),
            );
        harness.run_steps(3);
        let at = harness
            .ctx
            .memory(|m| m.area_rect(egui::Id::new(("notification", 1_u64))))
            .expect("the toast")
            .center();
        harness.event(egui::Event::PointerMoved(at));
        harness.event(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::default(),
        });
        harness.run_steps(1);
        // A new notice comes in on top, where the press was.
        data.borrow_mut().notifications.insert(0, notice(2));
        harness.run_steps(1);
        harness.event(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::default(),
        });
        harness.run_steps(1);
        assert!(
            !harness.state().contains(&2),
            "the notice that arrived was put away: {:?}",
            harness.state()
        );
    }

    /// No key presses a button. In the whole UI, with the Record window's
    /// "Start recording" holding the keyboard: Space and Enter — pressed and
    /// held — start nothing, in the layered mode as in Main mode; a key
    /// MAPPED to Space still does what it is mapped to; and the pointer
    /// presses the button as ever. (egui clicks whatever is focused on those
    /// two keys: without the rule this test starts a recording.)
    #[test]
    fn no_key_presses_a_button_that_holds_the_keyboard() {
        use crate::keymap::{ActionId, KeyCombo, KeyTarget};
        struct Seen {
            commands: Vec<EngineCommand>,
            saves: u32,
        }
        for main_mode in [false, true] {
            let mut data = UIData::test_fixture();
            data.main.mode = if main_mode {
                crate::mixer::MixMode::Program
            } else {
                crate::mixer::MixMode::Layered
            };
            assert_eq!(main_desk::in_main_mode(&data), main_mode);
            // Shift+Space is mapped; plain Space and Enter are not (in Main
            // mode they are the takes, which is tested elsewhere).
            data.keymap_bindings.insert(
                KeyCombo {
                    key: "Space".into(),
                    command: false,
                    shift: true,
                    alt: false,
                },
                KeyTarget::Action(ActionId::Save),
            );
            let data = std::rc::Rc::new(data);
            let shown = std::rc::Rc::clone(&data);
            let mut h = egui_kittest::Harness::builder()
                .with_size(egui::vec2(1400.0, 900.0))
                .with_step_dt(0.05)
                .build_ui_state(
                    move |ui, seen: &mut Seen| {
                        let actions = render_ui(ui, &shown);
                        seen.commands.extend(actions.commands);
                        seen.saves += u32::from(actions.session.save_requested);
                    },
                    Seen {
                        commands: Vec::new(),
                        saves: 0,
                    },
                );
            h.run_steps(3);
            // The Record window, opened as its REC button opens it.
            h.ctx
                .memory_mut(|m| m.data.insert_temp(egui::Id::new("record_window_open"), true));
            h.run_steps(3);
            h.get_by_label("Start recording").focus();
            h.run_steps(2);
            for key in [egui::Key::Space, egui::Key::Enter] {
                h.key_press(key);
                h.run_steps(2);
                for _ in 0..20 {
                    h.key_press(key);
                    h.run_steps(1);
                }
            }
            let started = |h: &egui_kittest::Harness<'_, Seen>| {
                h.state()
                    .commands
                    .iter()
                    .filter(|c| matches!(c, EngineCommand::StartRecording))
                    .count()
            };
            assert_eq!(started(&h), 0, "a key started a recording (main mode: {main_mode})");
            // The key that is mapped does what it is mapped to — and still
            // does not press the button.
            assert_eq!(h.state().saves, 0);
            h.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::Space);
            h.run_steps(2);
            assert_eq!(h.state().saves, 1, "Shift+Space, mapped to Save");
            assert_eq!(started(&h), 0);
            // The pointer presses it.
            h.get_by_label("Start recording").click();
            h.run_steps(2);
            assert_eq!(started(&h), 1, "a click starts it");
        }
    }

    /// A text field keeps its keys: a space typed is a space in the text,
    /// and Enter ends the typing — the rule that takes Space and Enter from
    /// the panels does not take them from a field being typed into.
    #[test]
    fn a_text_field_being_typed_into_keeps_space_and_enter() {
        struct Typed {
            text: String,
            clicks: u32,
            lost: u32,
        }
        let mut h = egui_kittest::Harness::builder()
            .with_size(egui::vec2(400.0, 200.0))
            .with_step_dt(0.05)
            .build_ui_state(
                |ui, typed: &mut Typed| {
                    no_key_presses_a_button(ui.ctx());
                    let field = ui.add(egui::TextEdit::singleline(&mut typed.text).hint_text("name"));
                    typed.lost += u32::from(field.lost_focus());
                    typed.clicks += u32::from(ui.button("Press").clicked());
                },
                Typed {
                    text: String::new(),
                    clicks: 0,
                    lost: 0,
                },
            );
        h.run_steps(2);
        h.get_by_role(egui::accesskit::Role::TextInput).click();
        h.run_steps(2);
        h.get_by_role(egui::accesskit::Role::TextInput).type_text("a b");
        h.run_steps(2);
        assert_eq!(h.state().text, "a b", "a space typed is a space");
        assert_eq!(h.state().lost, 0, "the field is still being typed into");
        h.key_press(egui::Key::Enter);
        h.run_steps(2);
        assert!(h.state().lost >= 1, "Enter ends the typing");
        // The button, holding the keyboard, is pressed by no key…
        h.get_by_label("Press").focus();
        h.run_steps(2);
        h.key_press(egui::Key::Space);
        h.run_steps(2);
        h.key_press(egui::Key::Enter);
        h.run_steps(2);
        assert_eq!(h.state().clicks, 0, "a key pressed the button");
        assert_eq!(h.state().text, "a b");
        // …and by the pointer.
        h.get_by_label("Press").click();
        h.run_steps(2);
        assert_eq!(h.state().clicks, 1);
    }

    /// A key going down, and coming up, as events for a frame's input.
    fn key_down(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::default(),
        }
    }

    fn key_up(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::default(),
        }
    }

    /// Tab and Space (or Enter) in ONE frame, from a text field: the
    /// keyboard moves to the next control as the frame is drawn, and the
    /// key would press it — a stream destination's switch, after its
    /// password field. It presses nothing, in either order of the two keys;
    /// the keyboard has moved all the same.
    #[test]
    fn a_key_in_the_frame_the_keyboard_moves_presses_nothing() {
        struct Typed {
            text: String,
            clicks: u32,
            focused: bool,
        }
        for key in [egui::Key::Space, egui::Key::Enter] {
            for tab_first in [true, false] {
                let mut h = egui_kittest::Harness::builder()
                    .with_size(egui::vec2(400.0, 200.0))
                    .with_step_dt(0.05)
                    .build_ui_state(
                        |ui, typed: &mut Typed| {
                            no_key_presses_a_button(ui.ctx());
                            ui.add(egui::TextEdit::singleline(&mut typed.text).hint_text("key"));
                            let button = ui.button("Press");
                            typed.clicks += u32::from(button.clicked());
                            typed.focused = button.has_focus();
                        },
                        Typed {
                            text: String::new(),
                            clicks: 0,
                            focused: false,
                        },
                    );
                h.run_steps(2);
                h.get_by_role(egui::accesskit::Role::TextInput).click();
                h.run_steps(2);
                h.get_by_role(egui::accesskit::Role::TextInput).type_text("ab");
                h.run_steps(2);
                // Both keys in one frame (the harness gives a queued event
                // a frame of its own: these go into the next frame's input).
                let keys = if tab_first {
                    [egui::Key::Tab, key]
                } else {
                    [key, egui::Key::Tab]
                };
                h.input_mut().events.extend(keys.map(key_down));
                h.run_steps(1);
                h.input_mut().events.extend(keys.map(key_up));
                h.run_steps(3);
                assert_eq!(
                    h.state().clicks,
                    0,
                    "{key:?} pressed the button the keyboard moved to (Tab first: {tab_first})"
                );
                if key == egui::Key::Space {
                    assert!(h.state().focused, "Tab moved the keyboard (Tab first: {tab_first})");
                }
            }
        }
    }

    /// Tab with a modifier does not move the keyboard on in its frame
    /// (with Shift it goes back, in the next; with ⌃ or ⌥ nowhere): an Enter
    /// in the same frame still finishes the name being typed. The rule that
    /// takes a frame's keys when Tab moves the keyboard is for Tab alone.
    #[test]
    fn enter_with_a_modified_tab_in_one_frame_still_finishes_the_name() {
        struct Typed {
            text: String,
            entered: u32,
        }
        let modified = [
            egui::Modifiers::SHIFT,
            egui::Modifiers::CTRL,
            egui::Modifiers::ALT,
        ];
        for (modifiers, tab_first) in modified.into_iter().flat_map(|m| [(m, true), (m, false)]) {
            let mut h = egui_kittest::Harness::builder()
                .with_size(egui::vec2(400.0, 200.0))
                .with_step_dt(0.05)
                .build_ui_state(
                    |ui, typed: &mut Typed| {
                        no_key_presses_a_button(ui.ctx());
                        let _ = ui.button("Before");
                        let field = ui.text_edit_singleline(&mut typed.text);
                        let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                        typed.entered += u32::from(field.lost_focus() && enter);
                    },
                    Typed {
                        text: String::new(),
                        entered: 0,
                    },
                );
            h.run_steps(2);
            h.get_by_role(egui::accesskit::Role::TextInput).click();
            h.run_steps(2);
            h.get_by_role(egui::accesskit::Role::TextInput).type_text("ab");
            h.run_steps(2);
            let tab = egui::Event::Key {
                key: egui::Key::Tab,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            };
            let events = if tab_first {
                [tab, key_down(egui::Key::Enter)]
            } else {
                [key_down(egui::Key::Enter), tab]
            };
            h.input_mut().events.extend(events);
            h.run_steps(1);
            assert_eq!(
                h.state().entered,
                1,
                "the Enter was lost ({modifiers:?}+Tab, Tab first: {tab_first})"
            );
        }
    }

    /// A button drawn where a text field was — a name asked for, then the
    /// button in its place, under the same automatic id — is not a text
    /// field: holding the keyboard, it is pressed by no key. (egui keeps the
    /// field's state under that id; by the state alone the button passed for
    /// a field being typed into, and kept Space and Enter.)
    #[test]
    fn a_button_drawn_where_a_text_field_was_is_pressed_by_no_key() {
        struct Asked {
            naming: bool,
            name: String,
            clicks: u32,
            focused: bool,
        }
        let mut h = egui_kittest::Harness::builder()
            .with_size(egui::vec2(400.0, 200.0))
            .with_step_dt(0.05)
            .build_ui_state(
                |ui, asked: &mut Asked| {
                    no_key_presses_a_button(ui.ctx());
                    if asked.naming {
                        let field = ui.text_edit_singleline(&mut asked.name);
                        if field.lost_focus() {
                            asked.naming = false;
                        }
                    } else {
                        let save = ui.button("Save preset");
                        asked.clicks += u32::from(save.clicked());
                        asked.focused = save.has_focus();
                    }
                },
                Asked {
                    naming: true,
                    name: String::new(),
                    clicks: 0,
                    focused: false,
                },
            );
        h.run_steps(2);
        h.get_by_role(egui::accesskit::Role::TextInput).click();
        h.run_steps(2);
        h.get_by_role(egui::accesskit::Role::TextInput).type_text("x");
        h.run_steps(2);
        h.key_press(egui::Key::Enter);
        h.run_steps(3);
        assert!(!h.state().naming, "the name is given");
        h.key_press(egui::Key::Tab);
        h.run_steps(3);
        assert!(h.state().focused, "Tab gave the button the keyboard");
        for key in [egui::Key::Space, egui::Key::Enter] {
            h.key_press(key);
            h.run_steps(3);
        }
        assert_eq!(h.state().clicks, 0, "a key pressed the button");
        h.get_by_label("Save preset").click();
        h.run_steps(2);
        assert_eq!(h.state().clicks, 1);
    }

    /// What is kept of one frame's keys is not there for another: the record
    /// is written anew as every frame begins, keys or none. (A panel's window
    /// closed and opened again keeps its id and counts its frames anew: a
    /// record told apart by a frame number came round again.)
    #[test]
    fn keys_kept_for_one_frame_are_not_there_for_another() {
        let mut h = egui_kittest::Harness::builder().build_ui_state(
            |ui, seen: &mut Vec<Vec<String>>| {
                no_key_presses_a_button(ui.ctx());
                let keys = pressed_keys(ui.ctx());
                if !keys.is_empty() {
                    seen.push(keys.into_iter().map(|k| k.key).collect());
                }
            },
            Vec::new(),
        );
        h.run_steps(2);
        // A record left behind, as a window closed in mid-frame leaves it.
        let id = keys_taken_id(&h.ctx);
        let left = FrameKeys {
            was_typing: true,
            keys: vec![(
                crate::keymap::KeyCombo {
                    key: "Space".into(),
                    command: false,
                    shift: false,
                    alt: false,
                },
                true,
            )],
        };
        h.ctx.data_mut(|d| d.insert_temp(id, left));
        h.run_steps(3);
        assert!(h.state().is_empty(), "pressed again: {:?}", h.state());
        assert!(!typed_into(&h.ctx), "and no field is typed into");
    }

    /// The keymap is given the frame's keys in the order pressed, the ones
    /// taken from the panels among them — and only that frame's: nothing of
    /// one frame is pressed again in the next.
    #[test]
    fn the_keymap_gets_the_keys_in_the_order_pressed_and_once() {
        let mut h = egui_kittest::Harness::builder().build_ui_state(
            |ui, seen: &mut Vec<Vec<String>>| {
                no_key_presses_a_button(ui.ctx());
                let keys = pressed_keys(ui.ctx());
                if !keys.is_empty() {
                    seen.push(keys.into_iter().map(|k| k.key).collect());
                }
            },
            Vec::new(),
        );
        h.run_steps(2);
        // Four keys in one frame (see `key_down`).
        let keys = [egui::Key::A, egui::Key::Space, egui::Key::B, egui::Key::Enter];
        h.input_mut().events.extend(keys.map(key_down));
        h.run_steps(1);
        h.input_mut().events.extend(keys.map(key_up));
        h.run_steps(3);
        assert_eq!(*h.state(), [["A", "Space", "B", "Enter"]]);
        // A frame with a key of its own, none taken: that key, and nothing
        // left over from the frame before.
        h.input_mut().events.push(key_down(egui::Key::C));
        h.run_steps(3);
        assert_eq!(h.state().len(), 2);
        assert_eq!(h.state()[1], ["C"]);
    }

    /// Smoke test: `render_ui` doesn't panic with the test fixture.
    #[test]
    fn render_ui_smoke_default_fixture() {
        let data = UIData::test_fixture();
        let harness = egui_kittest::Harness::new_ui(|ui| {
            let _ = render_ui(ui, &data);
        });
        // Running the harness processes a frame — if render_ui panics, this test fails.
        let _ = harness;
    }

    /// Every preview and stage canvas now sizes itself from the render
    /// resolution, so a portrait or square project drives layout arithmetic
    /// that a 16:9 fixture never reaches.
    #[test]
    fn render_ui_smoke_non_landscape_resolutions() {
        for (w, h) in [(1080u32, 1920u32), (1080, 1080), (1080, 1350), (0, 0)] {
            let mut data = UIData::test_fixture();
            data.render_width = w;
            data.render_height = h;
            data.stage_editor_open = true;
            let harness = egui_kittest::Harness::new_ui(|ui| {
                let _ = render_ui(ui, &data);
            });
            let _ = harness;
        }
    }

    /// Smoke test: `render_ui` with empty channels doesn't panic.
    #[test]
    fn render_ui_smoke_empty_channels() {
        let mut data = UIData::test_fixture();
        data.channels.clear();
        data.channel_count = 0;
        data.selected_deck = None;
        data.selected_channel = None;
        let harness = egui_kittest::Harness::new_ui(|ui| {
            let _ = render_ui(ui, &data);
        });
        let _ = harness;
    }

    /// Smoke test: `render_ui` with library panel closed doesn't panic.
    #[test]
    fn render_ui_smoke_library_closed() {
        let mut data = UIData::test_fixture();
        data.library_panel_open = false;
        let harness = egui_kittest::Harness::new_ui(|ui| {
            let _ = render_ui(ui, &data);
        });
        let _ = harness;
    }

    /// Smoke test: `render_ui` with stage editor open doesn't panic.
    #[test]
    fn render_ui_smoke_stage_editor_open() {
        let mut data = UIData::test_fixture();
        data.stage_editor_open = true;
        let harness = egui_kittest::Harness::new_ui(|ui| {
            let _ = render_ui(ui, &data);
        });
        let _ = harness;
    }

    /// Smoke test: `render_ui` with master selected doesn't panic.
    #[test]
    fn render_ui_smoke_master_selected() {
        let mut data = UIData::test_fixture();
        data.selected_deck = None;
        data.selected_master = true;
        let harness = egui_kittest::Harness::new_ui(|ui| {
            let _ = render_ui(ui, &data);
        });
        let _ = harness;
    }

    /// Smoke test: `render_ui` with channel selected doesn't panic.
    #[test]
    fn render_ui_smoke_channel_selected() {
        let mut data = UIData::test_fixture();
        data.selected_deck = None;
        data.selected_channel = Some(0);
        let harness = egui_kittest::Harness::new_ui(|ui| {
            let _ = render_ui(ui, &data);
        });
        let _ = harness;
    }

    /// A channel view that is no longer on screen stops catching drops: after
    /// switching to a layout without one, no channel has a drop area left.
    #[test]
    fn a_channel_view_that_goes_away_stops_catching_drops() {
        use crate::usecases::ui::screen_layout::{Pane, ScreenLayout};
        let data = std::rc::Rc::new(std::cell::RefCell::new(UIData::test_fixture()));
        let shared = data.clone();
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1600.0, 900.0))
            .build_ui(move |ui| {
                let _ = render_ui(ui, &shared.borrow());
            });
        harness.run();
        let drop_area = |harness: &egui_kittest::Harness<'_>| -> Option<egui::Rect> {
            drop_rects(&harness.ctx, 0).first().copied()
        };
        assert!(
            drop_area(&harness).is_some(),
            "the Channels panel takes drops"
        );
        data.borrow_mut().screen = ScreenLayout {
            name: "Only the library".into(),
            dock: egui_dock::DockState::new(vec![Pane::Library]),
            locked: false,
            naming: crate::usecases::ui::screen_layout::NAMING,
            windows: Vec::new(),
        };
        harness.run();
        assert!(drop_area(&harness).is_none(), "{:?}", drop_area(&harness));
    }

    /// A channel shown in two views side by side — Channels and Inputs —
    /// takes drops in either, whichever was drawn last.
    #[test]
    fn a_channel_in_two_views_takes_drops_in_both() {
        let ctx = egui::Context::default();
        let column = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(300.0, 600.0));
        let tile = egui::Rect::from_min_size(egui::pos2(400.0, 0.0), egui::vec2(300.0, 200.0));
        let layer = egui::LayerId::background();
        publish_drop_area(&ctx, 0, (column, layer));
        publish_drop_area(&ctx, 0, (tile, layer));
        assert_eq!(drop_channel_at(&ctx, egui::pos2(100.0, 300.0), 1), Some(0), "its column");
        assert_eq!(drop_channel_at(&ctx, egui::pos2(500.0, 100.0), 1), Some(0), "its tile");
        assert_eq!(drop_channel_at(&ctx, egui::pos2(350.0, 100.0), 1), None, "between");
    }

    /// A view scrolled half out of its panel takes drops only where it is in
    /// sight: its hidden part does not reach over the next panel. Of views
    /// one over another — a floating window over the panels — a drop goes to
    /// the channel of the one in front, and between that view's cards only.
    #[test]
    fn a_drop_goes_to_the_view_in_sight_and_in_front() {
        let ctx = egui::Context::default();
        let column = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(600.0, 600.0));
        let window = egui::Rect::from_min_size(egui::pos2(100.0, 100.0), egui::vec2(200.0, 150.0));
        // Two frames: a window new on screen is seen from its second.
        for _ in 0..2 {
            let mut drawn = ctx.run_ui(egui::RawInput::default(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    ui.set_clip_rect(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 600.0)));
                    publish_drop_rect(ui, 0, column);
                    let cards: insertion::Cards = vec![
                        ("deck0".into(), egui::Rect::from_min_max(egui::pos2(10.0, 120.0), egui::pos2(390.0, 200.0))),
                        ("deck1".into(), egui::Rect::from_min_max(egui::pos2(10.0, 210.0), egui::pos2(390.0, 290.0))),
                    ];
                    insertion::publish_cards(ui, 0, cards, column);
                });
                egui::Area::new(egui::Id::new("floating"))
                    .fixed_pos(window.min)
                    .show(ui.ctx(), |ui| {
                        // Ch 0's view at its left, Ch 1's beside it.
                        let (rect, _) = ui.allocate_exact_size(window.size(), egui::Sense::hover());
                        let split = rect.left() + 50.0;
                        publish_drop_rect(ui, 0, egui::Rect::from_min_max(rect.min, egui::pos2(split, rect.bottom())));
                        publish_drop_rect(ui, 1, egui::Rect::from_min_max(egui::pos2(split, rect.top()), rect.max));
                    });
            });
            drawn.textures_delta.clear();
        }
        assert_eq!(drop_rects(&ctx, 0).first().map(egui::Rect::right), Some(400.0), "in sight only");
        assert_eq!(drop_channel_at(&ctx, egui::pos2(500.0, 300.0), 2), None, "the hidden part");
        assert_eq!(drop_channel_at(&ctx, egui::pos2(350.0, 400.0), 2), Some(0), "the column");
        assert_eq!(drop_channel_at(&ctx, egui::pos2(250.0, 200.0), 2), Some(1), "the window in front");
        // Ch 0's own view in the window, over its column's cards: no spot
        // between cards it does not show.
        let over = egui::pos2(120.0, 215.0);
        assert!(window.contains(over));
        assert_eq!(drop_channel_at(&ctx, over, 2), Some(0));
        assert_eq!(insertion::insertion_at(&ctx, 0, over).line, None);
        assert!(insertion::insertion_at(&ctx, 0, egui::pos2(350.0, 215.0)).line.is_some());
    }

    /// A window in front with no drop target there — the Stream window over
    /// a channel's column — lets nothing beneath it have the drop: no channel,
    /// and no spot between the cards it hides. The input settings window,
    /// with another window in front of it, takes none there either.
    #[test]
    fn a_window_in_front_without_a_target_lets_nothing_beneath_have_the_drop() {
        let ctx = egui::Context::default();
        let column = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 600.0));
        let stream = egui::Rect::from_min_size(egui::pos2(50.0, 50.0), egui::vec2(200.0, 200.0));
        let settings = egui::Rect::from_min_size(egui::pos2(500.0, 0.0), egui::vec2(300.0, 300.0));
        for _ in 0..2 {
            let mut drawn = ctx.run_ui(egui::RawInput::default(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    publish_drop_rect(ui, 0, column);
                    let cards: insertion::Cards = vec![(
                        "deck0".into(),
                        egui::Rect::from_min_max(egui::pos2(10.0, 60.0), egui::pos2(390.0, 140.0)),
                    )];
                    insertion::publish_cards(ui, 0, cards, column);
                });
                // The settings window of Ch 1, and a target-less window (the
                // Stream window) over both Ch 0's column and the settings.
                let on = egui::Area::new(egui::Id::new("settings"))
                    .fixed_pos(settings.min)
                    .show(ui.ctx(), |ui| {
                        let _ = ui.allocate_exact_size(settings.size(), egui::Sense::hover());
                    })
                    .response
                    .layer_id;
                ui.ctx().memory_mut(|m| {
                    m.data
                        .insert_temp(channel_settings::drop_window_id(), (1_usize, settings, on));
                });
                egui::Area::new(egui::Id::new("stream"))
                    .order(egui::Order::Foreground)
                    .fixed_pos(stream.min)
                    .show(ui.ctx(), |ui| {
                        let _ = ui.allocate_exact_size(stream.size(), egui::Sense::hover());
                    });
                egui::Area::new(egui::Id::new("over settings"))
                    .order(egui::Order::Foreground)
                    .fixed_pos(egui::pos2(700.0, 200.0))
                    .show(ui.ctx(), |ui| {
                        let _ = ui.allocate_exact_size(egui::vec2(80.0, 80.0), egui::Sense::hover());
                    });
            });
            drawn.textures_delta.clear();
        }
        let under_stream = egui::pos2(100.0, 62.0);
        assert_eq!(drop_channel_at(&ctx, under_stream, 2), None, "the Stream window's");
        assert_eq!(insertion::insertion_at(&ctx, 0, under_stream).line, None, "no hidden spot");
        assert_eq!(drop_channel_at(&ctx, egui::pos2(300.0, 400.0), 2), Some(0), "the column");
        assert_eq!(drop_channel_at(&ctx, egui::pos2(600.0, 100.0), 2), Some(1), "the settings");
        assert_eq!(drop_channel_at(&ctx, egui::pos2(720.0, 220.0), 2), None, "a window over it");
    }

    /// The input settings window is drawn over the channel views, so a drop
    /// on it goes to its channel even where another channel lies beneath.
    #[test]
    fn a_drop_on_the_input_settings_window_goes_to_its_channel() {
        let ctx = egui::Context::default();
        let whole = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 600.0));
        let window = egui::Rect::from_min_size(egui::pos2(100.0, 100.0), egui::vec2(300.0, 200.0));
        publish_drop_area(&ctx, 0, (whole, egui::LayerId::background()));
        ctx.memory_mut(|m| {
            m.data
                .insert_temp(
                    channel_settings::drop_window_id(),
                    (1_usize, window, egui::LayerId::background()),
                );
        });
        assert_eq!(drop_channel_at(&ctx, egui::pos2(200.0, 200.0), 2), Some(1));
        assert_eq!(drop_channel_at(&ctx, egui::pos2(600.0, 500.0), 2), Some(0));
        assert_eq!(
            drop_channel_at(&ctx, egui::pos2(200.0, 200.0), 1),
            Some(0),
            "a window for a channel since removed takes nothing"
        );
    }

    /// Smoke test: `render_ui` with MIDI learn active doesn't panic.
    #[test]
    fn render_ui_smoke_midi_learn() {
        let mut data = UIData::test_fixture();
        data.midi_learn_active = true;
        data.midi_learn_target = Some("crossfader".to_string());
        let harness = egui_kittest::Harness::new_ui(|ui| {
            let _ = render_ui(ui, &data);
        });
        let _ = harness;
    }
}
