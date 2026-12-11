//! Renaming a channel, a bus or an audio bus: a small window with its name
//! ready to type over, opened by double-clicking a channel tile's name bar
//! or a bus's name, or from Rename… in their right-click menus. Enter keeps
//! the new name, Esc leaves it.
//!
//! The same window asks for a bus's size and place — which part of the
//! show's picture it is — as one line to type over ("3840 × 1024 at 0, 568"),
//! from Size and place… in the bus's menu: one text field, so the keys are
//! its own while it is typed into and the show's again the moment it closes.

use super::super::{ChannelUIInfo, UIActions, UIData};
use crate::engine::EngineCommand;

/// What is being renamed, by UUID.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Named {
    Channel(String),
    Bus(String),
    AudioBus(String),
    /// A bus's part of the show's picture: its text is the part, not a name.
    BusPart(String),
}

#[derive(Clone)]
struct Renaming {
    named: Named,
    text: String,
    /// A channel never named, shown "Input 8" by where it is: left so,
    /// nothing is renamed — it is not given that as its name, even moved
    /// meanwhile and another number now.
    unnamed: Option<String>,
    /// The window it was asked in — the main window, or a panel's own (the
    /// Audio Mixer on another screen): it opens there, by the pointer.
    viewport: egui::ViewportId,
    at: egui::Pos2,
    /// Not yet drawn: the name is selected, to be typed over. (Also when a
    /// bus's part is shown afresh — see `part`.)
    fresh: bool,
    /// Asked for and not yet drawn once: the box takes no keys in the frame
    /// it opens (see `super::a_name_is_asked`). Unlike `fresh`, never set
    /// again: a line shown afresh is not a box opened.
    opened: bool,
    /// A bus's part being asked for (`Named::BusPart`): the part the line
    /// was shown for. The bus another part meanwhile — the show given
    /// another size, an undo — the line is shown afresh for that one.
    part: Option<crate::bus::BusCanvas>,
}

fn state_id() -> egui::Id {
    egui::Id::new("rename_channel")
}

fn field_id() -> egui::Id {
    egui::Id::new("rename_channel_field")
}

/// The field bus `uuid`'s part is typed in: its own, so what was typed of
/// it is no step back for a name typed after it, nor for another bus's part
/// (a text field keeps its own undo).
fn part_field_id(uuid: &str) -> egui::Id {
    egui::Id::new(("bus_part_field", uuid))
}

/// Ask for a new name for `ch`, next to the pointer.
pub(super) fn open(ctx: &egui::Context, ch: &ChannelUIInfo) {
    ask(ctx, Named::Channel(ch.uuid.clone()), &ch.name);
    if ch.unnamed {
        if let Some(mut r) = ctx.data(|d| d.get_temp::<Renaming>(state_id())) {
            r.unnamed = Some(ch.name.clone());
            ctx.data_mut(|d| d.insert_temp(state_id(), r));
        }
    }
}

/// Ask for a new name for the bus `uuid`, now `name`, next to the pointer.
pub(super) fn open_bus(ctx: &egui::Context, uuid: &str, name: &str) {
    ask(ctx, Named::Bus(uuid.to_string()), name);
}

/// Ask for the bus `uuid`'s size and place — the part of the show's picture
/// it is — next to the pointer. (Its line is the part the bus is when the
/// window draws: see `render_bus_part`.)
pub(super) fn open_bus_part(ctx: &egui::Context, uuid: &str) {
    ask(ctx, Named::BusPart(uuid.to_string()), "");
}

/// A bus's part as it is typed: "3840 × 1024 at 0, 568".
fn part_as_typed(part: crate::bus::BusCanvas) -> String {
    format!(
        "{} × {} at {}, {}",
        part.width, part.height, part.origin_x, part.origin_y
    )
}

/// The part typed as `text`: its numbers in order — width, height, left,
/// top; or width and height alone, at `place` (where the bus is). Between
/// the numbers may stand what the line is shown with and what is commonly
/// typed for it: spaces, `×` `x` `*`, `,` `;` `+` `@` `:` and the word
/// "at". None for anything else — a minus, a decimal point, other words or
/// digits (taken for numbers they would set a part nobody typed: "10.5" a
/// part 10 by 5); for a line that does not end in a number ("640 × 360 at",
/// "640x360+": a place begun and not finished); for any other count of
/// numbers; and for a number too large to be one of pixels.
fn part_typed(text: &str, place: [u32; 2]) -> Option<[u32; 4]> {
    let text = text.to_lowercase();
    if !text.trim_end().ends_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let text = text.replace("at", " ");
    if !text
        .chars()
        .all(|c| c.is_ascii_digit() || " \t×x*,;+@:".contains(c))
    {
        return None;
    }
    let numbers: Option<Vec<u32>> = text
        .split(|c: char| !c.is_ascii_digit())
        .filter(|digits| !digits.is_empty())
        .map(|digits| digits.parse().ok())
        .collect();
    match numbers?.as_slice() {
        [width, height] => Some([*width, *height, place[0], place[1]]),
        [width, height, left, top] => Some([*width, *height, *left, *top]),
        _ => None,
    }
}

/// `typed` (width, height, left, top) held within a show of `show` pixels:
/// at least a pixel each way and no larger than the show, and placed so
/// that all of it lies in the picture.
pub(super) fn part_within(typed: [u32; 4], show: [u32; 2]) -> [u32; 4] {
    let show = [show[0].max(1), show[1].max(1)];
    let width = typed[0].clamp(1, show[0]);
    let height = typed[1].clamp(1, show[1]);
    [
        width,
        height,
        typed[2].min(show[0] - width),
        typed[3].min(show[1] - height),
    ]
}

/// Ask for a new name for the audio bus `uuid`, now `name`, next to the
/// pointer.
pub(super) fn open_audio_bus(ctx: &egui::Context, uuid: &str, name: &str) {
    ask(ctx, Named::AudioBus(uuid.to_string()), name);
}

fn ask(ctx: &egui::Context, named: Named, name: &str) {
    let at = ctx
        .pointer_latest_pos()
        .unwrap_or_else(|| ctx.content_rect().center());
    let viewport = ctx.viewport_id();
    // One box that asks for a name at a time (see `super::a_name_is_asked`).
    super::rundown::close_new_step(ctx);
    ctx.data_mut(|d| {
        d.insert_temp(
            state_id(),
            Renaming {
                named,
                text: name.to_string(),
                unnamed: None,
                viewport,
                at,
                fresh: true,
                opened: true,
                part: None,
            },
        );
    });
}

/// Put the rename box away, nothing renamed: another box asks for a name.
pub(super) fn close(ctx: &egui::Context) {
    ctx.data_mut(|d| d.remove::<Renaming>(state_id()));
}

/// The channel or bus being renamed, by UUID, for tests.
#[cfg(test)]
pub(super) fn renaming(ctx: &egui::Context) -> Option<String> {
    ctx.data(|d| d.get_temp::<Renaming>(state_id()))
        .map(|r| match r.named {
            Named::Channel(uuid)
            | Named::Bus(uuid)
            | Named::AudioBus(uuid)
            | Named::BusPart(uuid) => uuid,
        })
}

/// The rename window, in the window it was asked in: called in each
/// window's pass, it draws only in that one's. `open` are the panels'
/// windows of their own still open (the main window's pass says): one asked
/// in a window closed since is let go.
pub(super) fn render_rename_in(
    ctx: &egui::Context,
    data: &UIData,
    actions: &mut UIActions,
    open: &[egui::ViewportId],
) {
    let Some(state) = ctx.data(|d| d.get_temp::<Renaming>(state_id())) else {
        return;
    };
    if ctx.viewport_id() == egui::ViewportId::ROOT
        && state.viewport != egui::ViewportId::ROOT
        && !open.contains(&state.viewport)
    {
        ctx.data_mut(|d| d.remove::<Renaming>(state_id()));
        return;
    }
    render_rename(ctx, data, actions);
}

pub(super) fn render_rename(ctx: &egui::Context, data: &UIData, actions: &mut UIActions) {
    let Some(mut state) = ctx.data(|d| d.get_temp::<Renaming>(state_id())) else {
        return;
    };
    if state.viewport != ctx.viewport_id() {
        return;
    }
    let current = match &state.named {
        Named::Channel(uuid) => data
            .channels
            .iter()
            .find(|c| c.uuid == *uuid)
            .map(|c| c.name.clone()),
        Named::Bus(uuid) => data
            .buses
            .iter()
            .find(|b| b.bus.uuid == *uuid)
            .map(|b| b.bus.name.clone()),
        Named::AudioBus(uuid) => data
            .audio_mix
            .buses
            .iter()
            .find(|b| b.config.uuid == *uuid)
            .map(|b| b.config.name.clone()),
        Named::BusPart(uuid) => data
            .buses
            .iter()
            .find(|b| b.bus.uuid == *uuid)
            .map(|b| b.bus.name.clone()),
    };
    // Gone meanwhile: nothing to rename.
    let Some(current) = current else {
        ctx.data_mut(|d| d.remove::<Renaming>(state_id()));
        return;
    };
    if let Named::BusPart(uuid) = &state.named {
        let uuid = uuid.clone();
        render_bus_part(ctx, data, actions, &mut state, &uuid, &current);
        return;
    }
    let mut done = false;
    egui::Window::new(format!("Rename {current}"))
        .id(egui::Id::new("rename_channel_window"))
        .fixed_pos(state.at)
        .collapsible(false)
        .resizable(false)
        .show(ctx, |ui| {
            let edit = ui.add(
                egui::TextEdit::singleline(&mut state.text)
                    .id(field_id())
                    .desired_width(220.0),
            );
            let opened_now = std::mem::take(&mut state.opened);
            if state.fresh {
                edit.request_focus();
                select_all(ui.ctx(), &state.text);
                state.fresh = false;
            }
            // The box's keys, wherever the keyboard is (see
            // `a_name_is_asked`): Enter gives the name, Escape puts the box
            // away. Escape and Cancel win, should an Enter come in the
            // same frame.
            let mine = super::a_name_is_asked(ui.ctx(), opened_now);
            let escaped = mine && ui.input(|i| i.key_pressed(egui::Key::Escape));
            let entered = mine
                && (edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))
                    || super::enter_beside_the_field(ui.ctx()));
            ui.horizontal(|ui| {
                let name = state.text.trim();
                let ok = ui
                    .add_enabled(!name.is_empty(), egui::Button::new("Rename"))
                    .clicked();
                let cancel = ui.button("Cancel").clicked() || escaped;
                if cancel {
                    done = true;
                } else if (ok || entered) && !name.is_empty() {
                    if name != current && state.unnamed.as_deref() != Some(name) {
                        actions.commands.push(match &state.named {
                            Named::Channel(uuid) => EngineCommand::RenameChannel {
                                channel_uuid: uuid.clone(),
                                name: name.to_string(),
                            },
                            Named::Bus(uuid) => EngineCommand::RenameBus {
                                uuid: uuid.clone(),
                                name: name.to_string(),
                            },
                            Named::AudioBus(uuid) => EngineCommand::RenameAudioBus {
                                uuid: uuid.clone(),
                                name: name.to_string(),
                            },
                            // (Asked in `render_bus_part`, never here.)
                            Named::BusPart(_) => return,
                        });
                    }
                    done = true;
                }
            });
        });
    if done {
        super::a_name_box_closed(ctx);
    }
    ctx.data_mut(|d| {
        if done {
            d.remove::<Renaming>(state_id());
        } else {
            d.insert_temp(state_id(), state);
        }
    });
}

/// The same small window asking for a bus's size and place: one line to
/// type over, "3840 × 1024 at 0, 568" — width, height, left, top in the
/// show's pixels, whatever stands between the numbers; width and height
/// alone keep the place. **Set** or Enter makes the bus that part, held
/// within the picture (nothing is sent where it is that already); Esc or
/// Cancel leaves it. One text field: while it is typed into the keys are
/// its own, as a name's are.
fn render_bus_part(
    ctx: &egui::Context,
    data: &UIData,
    actions: &mut UIActions,
    state: &mut Renaming,
    uuid: &str,
    name: &str,
) {
    let show = [data.render_width, data.render_height];
    let Some(bus) = data.buses.iter().find(|b| b.bus.uuid == uuid) else {
        return;
    };
    let canvas = bus.bus.canvas;
    let now = [canvas.width, canvas.height, canvas.origin_x, canvas.origin_y];
    // The bus another part than the line was shown for (the show given
    // another size, an undo): a line not typed over is shown afresh for the
    // part it is — left, Enter on it would set the bus back to the part it
    // had. One typed over is the operator's and stays.
    if state.part != Some(canvas) {
        if state.part.is_none_or(|shown| state.text == part_as_typed(shown)) {
            state.text = part_as_typed(canvas);
            state.fresh = true;
        }
        state.part = Some(canvas);
    }
    let mut done = false;
    egui::Window::new(format!("Size and place of {name}"))
        .id(egui::Id::new("rename_channel_window"))
        .fixed_pos(state.at)
        .collapsible(false)
        .resizable(false)
        .show(ctx, |ui| {
            ui.label(
                egui::RichText::new(format!(
                    "Width × height at left, top — a part of the show's picture ({} × {})",
                    show[0], show[1]
                ))
                .small(),
            );
            let edit = ui.add(
                egui::TextEdit::singleline(&mut state.text)
                    .id(part_field_id(uuid))
                    .desired_width(220.0),
            );
            // (A line shown afresh — the bus made another part meanwhile —
            // is not a box opened: Escape in that frame still closes it.)
            let opened_now = std::mem::take(&mut state.opened);
            if state.fresh {
                edit.request_focus();
                select_all_in(ui.ctx(), part_field_id(uuid), &state.text);
                state.fresh = false;
            }
            let mine = super::a_name_is_asked(ui.ctx(), opened_now);
            let escaped = mine && ui.input(|i| i.key_pressed(egui::Key::Escape));
            let entered = mine
                && (edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))
                    || super::enter_beside_the_field(ui.ctx()));
            let typed = part_typed(&state.text, [now[2], now[3]]).map(|part| part_within(part, show));
            // Not typed over (as the field has it now, this frame's typing
            // taken): nothing to set, whatever the bus's part is — one
            // larger than the show is not cut to it by an Enter on its own
            // line.
            let untouched = state.text == part_as_typed(canvas);
            ui.horizontal(|ui| {
                let ok = ui
                    .add_enabled(typed.is_some(), egui::Button::new("Set"))
                    .on_hover_text("Make the bus this part of the picture — at once, on air too")
                    .clicked();
                // Cancel and Esc first: a click on Cancel takes the field's
                // focus too, which with an Enter in the same frame read as
                // "set".
                if ui.button("Cancel").clicked() || escaped {
                    done = true;
                } else if let Some(part) = typed.filter(|_| ok || entered) {
                    if part != now && !untouched {
                        actions.commands.push(EngineCommand::SetBusCanvasRegion {
                            uuid: uuid.to_string(),
                            width: part[0],
                            height: part[1],
                            origin_x: part[2],
                            origin_y: part[3],
                        });
                    }
                    done = true;
                }
            });
            ui.label(
                egui::RichText::new("At once, on air too: every screen, output and layer of the bus")
                    .small()
                    .weak(),
            );
            // While the window is open the keyboard stays in its field —
            // after Tab, a click elsewhere, an Enter on what is no part: a
            // key is the line's, never a take (Enter fades the input in
            // Preview to Main). Closed, the keys are the show's again.
            if !done && !edit.has_focus() {
                edit.request_focus();
            }
        });
    let state = state.clone();
    if done {
        super::a_name_box_closed(ctx);
    }
    ctx.data_mut(|d| {
        if done {
            d.remove::<Renaming>(state_id());
        } else {
            d.insert_temp(state_id(), state);
        }
    });
}

/// Select the whole name in the field, so typing replaces it.
fn select_all(ctx: &egui::Context, text: &str) {
    select_all_in(ctx, field_id(), text);
}

/// Select the whole of `text` in the text field `field`.
pub(super) fn select_all_in(ctx: &egui::Context, field: egui::Id, text: &str) {
    use egui::text::{CCursor, CCursorRange};
    let mut edit = egui::text_edit::TextEditState::load(ctx, field).unwrap_or_default();
    edit.cursor.set_char_range(Some(CCursorRange::two(
        CCursor::new(0),
        CCursor::new(text.chars().count()),
    )));
    edit.store(ctx, field);
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::kittest::Queryable;

    fn harness(data: UIData) -> egui_kittest::Harness<'static, Vec<EngineCommand>> {
        let ch = data.channels[0].clone();
        let data = std::rc::Rc::new(data);
        let mut opened = false;
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(800.0, 600.0))
            .build_ui_state(
                move |ui, commands: &mut Vec<EngineCommand>| {
                    if !opened {
                        open(ui.ctx(), &ch);
                        opened = true;
                    }
                    let mut actions = UIActions::new();
                    render_rename(ui.ctx(), &data, &mut actions);
                    commands.extend(actions.commands);
                },
                Vec::new(),
            );
        harness.run();
        harness
    }

    /// A channel never named, shown by its number, is not given that name
    /// when the window is left as it was — even moved meanwhile, its number
    /// another now.
    #[test]
    fn a_name_left_as_it_was_renames_nothing_even_moved_meanwhile() {
        let data = std::rc::Rc::new(std::cell::RefCell::new(UIData::test_fixture()));
        data.borrow_mut().channels[0].name = "Input 8".into();
        data.borrow_mut().channels[0].ch_idx = 7;
        data.borrow_mut().channels[0].unnamed = true;
        let ch = data.borrow().channels[0].clone();
        let shown = data.clone();
        let mut opened = false;
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(800.0, 600.0))
            .build_ui_state(
                move |ui, commands: &mut Vec<EngineCommand>| {
                    if !opened {
                        open(ui.ctx(), &ch);
                        opened = true;
                    }
                    let mut actions = UIActions::new();
                    render_rename(ui.ctx(), &shown.borrow(), &mut actions);
                    commands.extend(actions.commands);
                },
                Vec::new(),
            );
        harness.run();
        data.borrow_mut().channels[0].name = "Input 7".into();
        data.borrow_mut().channels[0].ch_idx = 6;
        harness.run();
        harness.get_by_label("Rename").click();
        harness.run();
        assert!(harness.state().is_empty(), "{:?}", harness.state());
        assert_eq!(renaming(&harness.ctx), None, "closed");
    }

    /// A channel named "Input 8" by hand, renamed meanwhile from outside,
    /// is given that name back when Rename is pressed.
    #[test]
    fn a_channel_named_like_its_number_is_given_its_name_back() {
        let data = std::rc::Rc::new(std::cell::RefCell::new(UIData::test_fixture()));
        data.borrow_mut().channels[0].name = "Input 8".into();
        data.borrow_mut().channels[0].ch_idx = 7;
        let ch = data.borrow().channels[0].clone();
        let shown = data.clone();
        let mut opened = false;
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(800.0, 600.0))
            .build_ui_state(
                move |ui, commands: &mut Vec<EngineCommand>| {
                    if !opened {
                        open(ui.ctx(), &ch);
                        opened = true;
                    }
                    let mut actions = UIActions::new();
                    render_rename(ui.ctx(), &shown.borrow(), &mut actions);
                    commands.extend(actions.commands);
                },
                Vec::new(),
            );
        harness.run();
        data.borrow_mut().channels[0].name = "Slides".into();
        harness.run();
        harness.get_by_label("Rename").click();
        harness.run();
        assert!(
            format!("{:?}", harness.state()).contains(r#"name: "Input 8""#),
            "{:?}",
            harness.state()
        );
    }

    /// A bus renamed meanwhile from outside is given back the name the
    /// window opened with when Rename is pressed.
    #[test]
    fn a_bus_renamed_meanwhile_is_given_its_name_back() {
        let data = UIData::test_fixture();
        let uuid = data.buses[0].bus.uuid.clone();
        let now = data.buses[0].bus.name.clone();
        let mut opened = false;
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(800.0, 600.0))
            .build_ui_state(
                move |ui, commands: &mut Vec<EngineCommand>| {
                    if !opened {
                        open_bus(ui.ctx(), &uuid, "LED");
                        opened = true;
                    }
                    let mut actions = UIActions::new();
                    render_rename(ui.ctx(), &data, &mut actions);
                    commands.extend(actions.commands);
                },
                Vec::new(),
            );
        harness.run();
        assert_ne!(now, "LED");
        harness.get_by_label("Rename").click();
        harness.run();
        assert!(
            format!("{:?}", harness.state()).contains(r#"name: "LED""#),
            "{:?}",
            harness.state()
        );
    }

    /// Asked in a panel's own window — the Audio Mixer on another screen —
    /// it opens there, not in the main window; that window closed, it is
    /// let go.
    #[test]
    fn a_rename_opens_in_the_window_it_was_asked_in() {
        let data = std::rc::Rc::new(UIData::test_fixture());
        let audio = egui::ViewportId::from_hash_of("audio mixer window");
        let open = std::rc::Rc::new(std::cell::Cell::new(true));
        let (shown, still) = (data.clone(), open.clone());
        let mut asked = false;
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(800.0, 600.0))
            .build_ui_state(
                move |ui, commands: &mut Vec<EngineCommand>| {
                    if !asked {
                        ui.ctx().data_mut(|d| {
                            d.insert_temp(
                                state_id(),
                                Renaming {
                                    named: Named::AudioBus("amaster1".into()),
                                    text: "Master".into(),
                                    unnamed: None,
                                    viewport: audio,
                                    at: egui::pos2(100.0, 100.0),
                                    fresh: true,
                                    opened: true,
                                    part: None,
                                },
                            );
                        });
                        asked = true;
                    }
                    let mut actions = UIActions::new();
                    let windows: Vec<egui::ViewportId> =
                        if still.get() { vec![audio] } else { vec![] };
                    render_rename_in(ui.ctx(), &shown, &mut actions, &windows);
                    commands.extend(actions.commands);
                },
                Vec::new(),
            );
        harness.run();
        assert!(harness.query_by_label("Rename").is_none(), "not in the main window");
        assert!(harness.ctx.data(|d| d.get_temp::<Renaming>(state_id())).is_some(), "kept");
        open.set(false);
        harness.run();
        assert!(harness.ctx.data(|d| d.get_temp::<Renaming>(state_id())).is_none(), "let go");
    }

    #[test]
    fn typing_over_the_name_and_pressing_enter_renames_the_channel() {
        let data = UIData::test_fixture();
        let uuid = data.channels[0].uuid.clone();
        let mut harness = harness(data);
        // The old name is selected: typing replaces it.
        harness
            .get_by_role(egui::accesskit::Role::TextInput)
            .type_text("Slides");
        harness.run();
        harness.key_press(egui::Key::Enter);
        harness.run();
        assert!(harness.state().iter().any(|c| matches!(
            c,
            EngineCommand::RenameChannel { channel_uuid, name } if *channel_uuid == uuid && name == "Slides"
        )), "{:?}", harness.state());
        assert!(renaming(&harness.ctx).is_none(), "closed");
    }

    /// A bus is renamed the same way: its name selected, typed over, kept
    /// with Enter.
    #[test]
    fn typing_over_a_bus_name_and_pressing_enter_renames_the_bus() {
        let data = std::rc::Rc::new(UIData::test_fixture());
        let bus = data.buses[0].bus.clone();
        let mut opened = false;
        let shown = std::rc::Rc::clone(&data);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(800.0, 600.0))
            .build_ui_state(
                move |ui, commands: &mut Vec<EngineCommand>| {
                    if !opened {
                        open_bus(ui.ctx(), &bus.uuid, &bus.name);
                        opened = true;
                    }
                    let mut actions = UIActions::new();
                    render_rename(ui.ctx(), &shown, &mut actions);
                    commands.extend(actions.commands);
                },
                Vec::new(),
            );
        harness.run();
        harness
            .get_by_role(egui::accesskit::Role::TextInput)
            .type_text("Stage TV");
        harness.run();
        harness.key_press(egui::Key::Enter);
        harness.run();
        let uuid = data.buses[0].bus.uuid.clone();
        assert!(harness.state().iter().any(|c| matches!(
            c,
            EngineCommand::RenameBus { uuid: u, name } if *u == uuid && name == "Stage TV"
        )), "{:?}", harness.state());
        assert!(renaming(&harness.ctx).is_none(), "closed");
    }

    /// An audio bus is renamed the same way, by its own command.
    /// A bus's part asked for in the small window: `text` typed over what
    /// it shows, then `key` — the commands sent, whether the window is open
    /// still, and whether its field has the keyboard.
    fn part_asked(text: &str, key: egui::Key) -> (Vec<serde_json::Value>, bool, bool) {
        let mut data = UIData::test_fixture();
        (data.render_width, data.render_height) = (1920, 1080);
        data.buses.truncate(1);
        data.buses[0].bus.canvas = crate::bus::BusCanvas::new(1920, 512).at(0, 284);
        let data = std::rc::Rc::new(data);
        let bus = data.buses[0].bus.clone();
        let mut opened = false;
        let shown = std::rc::Rc::clone(&data);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(800.0, 600.0))
            .build_ui_state(
                move |ui, commands: &mut Vec<EngineCommand>| {
                    if !opened {
                        open_bus_part(ui.ctx(), &bus.uuid);
                        opened = true;
                    }
                    let mut actions = UIActions::new();
                    render_rename(ui.ctx(), &shown, &mut actions);
                    commands.extend(actions.commands);
                },
                Vec::new(),
            );
        harness.run();
        let field = harness.get_by_role(egui::accesskit::Role::TextInput);
        assert_eq!(field.value().as_deref(), Some("1920 × 512 at 0, 284"), "the part it is");
        field.type_text(text);
        harness.run();
        harness.key_press(key);
        harness.run();
        harness.run();
        let sent = harness
            .state()
            .iter()
            .map(|command| serde_json::to_value(command).unwrap())
            .collect();
        let open = renaming(&harness.ctx).is_some();
        let typing = harness
            .ctx
            .memory(egui::Memory::focused)
            .is_some_and(|id| id == part_field_id(&data.buses[0].bus.uuid));
        (sent, open, typing)
    }

    fn part_sent(part: [u32; 4]) -> serde_json::Value {
        let uuid = UIData::test_fixture().buses[0].bus.uuid.clone();
        serde_json::to_value(EngineCommand::SetBusCanvasRegion {
            uuid,
            width: part[0],
            height: part[1],
            origin_x: part[2],
            origin_y: part[3],
        })
        .unwrap()
    }

    /// A bus's size and place typed over the part it is, and Enter: the bus
    /// is made that part — held within the picture — and the window closes.
    /// Width and height alone keep the place. The part it is already sends
    /// nothing. Esc leaves it.
    #[test]
    fn typing_a_buss_size_and_place_and_pressing_enter_sets_it() {
        let enter = egui::Key::Enter;
        assert_eq!(
            part_asked("640 x 360 at 100, 200", enter),
            (vec![part_sent([640, 360, 100, 200])], false, false)
        );
        // However it is written: its numbers in order.
        assert_eq!(part_asked("640x360+100+200", enter).0, [part_sent([640, 360, 100, 200])]);
        // Two numbers: the size, where the bus is (0, 284).
        assert_eq!(part_asked("1920 × 400", enter).0, [part_sent([1920, 400, 0, 284])]);
        // Held within the 1920 × 1080 picture.
        assert_eq!(
            part_asked("2000 512 40 700", enter).0,
            [part_sent([1920, 512, 0, 568])]
        );
        // The part it is: nothing to send, and done.
        assert_eq!(part_asked("1920 512 0 284", enter), (Vec::new(), false, false));
        // Esc: left as it was.
        assert_eq!(part_asked("640 360 0 0", egui::Key::Escape), (Vec::new(), false, false));
    }

    /// Enter on what is no part — no numbers, three of them — sends nothing
    /// and leaves the window open with the keyboard still in its field: the
    /// next key is its own, not a take.
    #[test]
    fn what_is_no_part_is_not_set_and_the_field_keeps_the_keyboard() {
        for text in [
            "wide",
            "1 2 3",
            "1 2 3 4 5",
            "99999999999 1 0 0",
            // What is not a whole number of pixels is no part: read as
            // numbers, these would set parts nobody typed.
            "10.5",
            "640 360 -5 0",
            "640 × 360 at １００, ２００",
            // A place begun and not finished.
            "640 × 360 at",
            "640x360+",
        ] {
            assert_eq!(
                part_asked(text, egui::Key::Enter),
                (Vec::new(), true, true),
                "{text:?}"
            );
        }
    }

    /// The bus made another part while its window is open — the show given
    /// another size, an undo — has the line shown afresh for the part it
    /// is: Enter on the line left untouched sets nothing (it set the bus
    /// back to the part it had).
    #[test]
    fn a_bus_made_another_part_meanwhile_is_asked_afresh() {
        let show = |canvas: crate::bus::BusCanvas| {
            let mut data = UIData::test_fixture();
            (data.render_width, data.render_height) = (3840, 2160);
            data.buses.truncate(1);
            data.buses[0].bus.canvas = canvas;
            data
        };
        // 1920 × 1080 when asked; the whole of a larger show once `grown`.
        let first = std::rc::Rc::new(show(crate::bus::BusCanvas::new(1920, 1080)));
        let later = std::rc::Rc::new(show(crate::bus::BusCanvas::new(3840, 2160)));
        let uuid = first.buses[0].bus.uuid.clone();
        let grown = std::rc::Rc::new(std::cell::Cell::new(false));
        let is_grown = std::rc::Rc::clone(&grown);
        let mut asked = false;
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(800.0, 600.0))
            .build_ui_state(
                move |ui, commands: &mut Vec<EngineCommand>| {
                    if !asked {
                        open_bus_part(ui.ctx(), &uuid);
                        asked = true;
                    }
                    let shown = if is_grown.get() { &later } else { &first };
                    let mut actions = UIActions::new();
                    render_rename(ui.ctx(), shown, &mut actions);
                    commands.extend(actions.commands);
                },
                Vec::new(),
            );
        harness.run();
        let field = harness.get_by_role(egui::accesskit::Role::TextInput);
        assert_eq!(field.value().as_deref(), Some("1920 × 1080 at 0, 0"), "the part it is");
        grown.set(true);
        harness.run();
        let field = harness.get_by_role(egui::accesskit::Role::TextInput);
        assert_eq!(field.value().as_deref(), Some("3840 × 2160 at 0, 0"), "the part it is now");
        harness.key_press(egui::Key::Enter);
        harness.run();
        harness.run();
        assert!(harness.state().is_empty(), "{:?}", harness.state());
        assert!(renaming(&harness.ctx).is_none(), "nothing to set: done");
    }

    /// A line shown afresh is not a box opened: Escape in the very frame the
    /// bus is made another part still puts the box away (a box takes no
    /// keys in the frame it OPENS — and the line shown afresh had passed for
    /// that).
    #[test]
    fn escape_in_the_frame_a_line_is_shown_afresh_closes_the_box() {
        let show = |canvas: crate::bus::BusCanvas| {
            let mut data = UIData::test_fixture();
            (data.render_width, data.render_height) = (3840, 2160);
            data.buses.truncate(1);
            data.buses[0].bus.canvas = canvas;
            data
        };
        let first = std::rc::Rc::new(show(crate::bus::BusCanvas::new(1920, 1080)));
        let later = std::rc::Rc::new(show(crate::bus::BusCanvas::new(3840, 2160)));
        let uuid = first.buses[0].bus.uuid.clone();
        let grown = std::rc::Rc::new(std::cell::Cell::new(false));
        let is_grown = std::rc::Rc::clone(&grown);
        let mut asked = false;
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(800.0, 600.0))
            .build_ui_state(
                move |ui, commands: &mut Vec<EngineCommand>| {
                    if !asked {
                        open_bus_part(ui.ctx(), &uuid);
                        asked = true;
                    }
                    let shown = if is_grown.get() { &later } else { &first };
                    let mut actions = UIActions::new();
                    render_rename(ui.ctx(), shown, &mut actions);
                    commands.extend(actions.commands);
                },
                Vec::new(),
            );
        harness.run_steps(4);
        assert!(renaming(&harness.ctx).is_some(), "open");
        grown.set(true);
        harness.input_mut().events.push(egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::default(),
        });
        harness.run_steps(1);
        assert!(renaming(&harness.ctx).is_none(), "Escape was not taken");
        assert!(harness.state().is_empty(), "{:?}", harness.state());
    }

    /// A line typed over stays the operator's when the bus is made another
    /// part under it, and Enter sets what he typed. A line left as it was
    /// sets nothing, even where the bus's part is larger than the show.
    #[test]
    fn a_line_typed_over_stays_and_one_left_alone_sets_nothing() {
        let show = |size: (u32, u32), canvas: crate::bus::BusCanvas| {
            let mut data = UIData::test_fixture();
            (data.render_width, data.render_height) = size;
            data.buses.truncate(1);
            data.buses[0].bus.canvas = canvas;
            std::rc::Rc::new(data)
        };
        let window = |first: std::rc::Rc<UIData>, later: std::rc::Rc<UIData>, typed: Option<&str>| {
            let uuid = first.buses[0].bus.uuid.clone();
            let changed = std::rc::Rc::new(std::cell::Cell::new(false));
            let is_changed = std::rc::Rc::clone(&changed);
            let mut asked = false;
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(800.0, 600.0))
                .build_ui_state(
                    move |ui, commands: &mut Vec<EngineCommand>| {
                        if !asked {
                            open_bus_part(ui.ctx(), &uuid);
                            asked = true;
                        }
                        let shown = if is_changed.get() { &later } else { &first };
                        let mut actions = UIActions::new();
                        render_rename(ui.ctx(), shown, &mut actions);
                        commands.extend(actions.commands);
                    },
                    Vec::new(),
                );
            harness.run();
            if let Some(text) = typed {
                harness
                    .get_by_role(egui::accesskit::Role::TextInput)
                    .type_text(text);
                harness.run();
            }
            changed.set(true);
            harness.run();
            let line = harness
                .get_by_role(egui::accesskit::Role::TextInput)
                .value()
                .unwrap_or_default();
            harness.key_press(egui::Key::Enter);
            harness.run();
            harness.run();
            let sent: Vec<serde_json::Value> = harness
                .state()
                .iter()
                .map(|command| serde_json::to_value(command).unwrap())
                .collect();
            (line, sent, renaming(&harness.ctx).is_some())
        };
        // Typed over, then the show grows under it: his line, and set.
        let small = show((1920, 1080), crate::bus::BusCanvas::new(1920, 1080));
        let grown = show((3840, 2160), crate::bus::BusCanvas::new(3840, 2160));
        let (line, sent, open) = window(small, grown, Some("640 360 10 20"));
        assert_eq!(line, "640 360 10 20", "what he typed stays");
        assert_eq!(sent, [part_sent([640, 360, 10, 20])]);
        assert!(!open);
        // Left alone on a bus whose part is larger than the show (a show
        // saved larger): nothing set — not cut to the show by an Enter.
        let over = || show((1920, 1080), crate::bus::BusCanvas::new(3840, 2160));
        let (line, sent, open) = window(over(), over(), None);
        assert_eq!(line, "3840 × 2160 at 0, 0");
        assert!(sent.is_empty(), "{sent:?}");
        assert!(!open);
    }

    /// While the window is open the keyboard stays in its field: Tab, or a
    /// click elsewhere, does not hand the keys to the show (Enter there
    /// fades the input in Preview to Main). Closed, the field has it no more.
    #[test]
    fn the_keyboard_stays_in_the_field_while_the_window_is_open() {
        let mut data = UIData::test_fixture();
        (data.render_width, data.render_height) = (1920, 1080);
        data.buses.truncate(1);
        data.buses[0].bus.canvas = crate::bus::BusCanvas::new(1920, 512).at(0, 284);
        let data = std::rc::Rc::new(data);
        let uuid = data.buses[0].bus.uuid.clone();
        let field = part_field_id(&uuid);
        let shown = std::rc::Rc::clone(&data);
        let mut asked = false;
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(800.0, 600.0))
            .build_ui_state(
                move |ui, commands: &mut Vec<EngineCommand>| {
                    if !asked {
                        open_bus_part(ui.ctx(), &uuid);
                        asked = true;
                    }
                    let mut actions = UIActions::new();
                    render_rename(ui.ctx(), &shown, &mut actions);
                    commands.extend(actions.commands);
                },
                Vec::new(),
            );
        harness.run();
        let has_it = |harness: &egui_kittest::Harness<'static, Vec<EngineCommand>>| {
            harness.ctx.memory(egui::Memory::focused) == Some(field)
        };
        assert!(has_it(&harness), "opened: in its field");
        harness.key_press(egui::Key::Tab);
        harness.run();
        assert!(has_it(&harness), "after Tab");
        // A click far from the window.
        let away = egui::pos2(780.0, 580.0);
        harness.hover_at(away);
        for pressed in [true, false] {
            harness.event(egui::Event::PointerButton {
                pos: away,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            });
            harness.run();
        }
        assert!(has_it(&harness), "after a click elsewhere");
        assert!(renaming(&harness.ctx).is_some(), "open still");
        harness.key_press(egui::Key::Escape);
        harness.run();
        harness.run();
        assert!(renaming(&harness.ctx).is_none(), "closed");
        assert!(!has_it(&harness), "closed: the keys are the show's");
    }

    /// Cancel leaves the bus as it was even with an Enter in the same frame
    /// (its click takes the field's focus, which with that Enter read as
    /// "set").
    #[test]
    fn cancel_wins_over_an_enter_in_the_same_frame() {
        let mut data = UIData::test_fixture();
        (data.render_width, data.render_height) = (1920, 1080);
        data.buses.truncate(1);
        data.buses[0].bus.canvas = crate::bus::BusCanvas::new(1920, 512).at(0, 284);
        let data = std::rc::Rc::new(data);
        let bus = data.buses[0].bus.clone();
        let mut opened = false;
        let shown = std::rc::Rc::clone(&data);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(800.0, 600.0))
            .build_ui_state(
                move |ui, commands: &mut Vec<EngineCommand>| {
                    if !opened {
                        open_bus_part(ui.ctx(), &bus.uuid);
                        opened = true;
                    }
                    let mut actions = UIActions::new();
                    render_rename(ui.ctx(), &shown, &mut actions);
                    commands.extend(actions.commands);
                },
                Vec::new(),
            );
        harness.run();
        harness
            .get_by_role(egui::accesskit::Role::TextInput)
            .type_text("640 360 0 0");
        harness.run();
        harness.get_by_label("Cancel").click();
        harness.key_press(egui::Key::Enter);
        harness.run();
        harness.run();
        assert!(harness.state().is_empty(), "{:?}", harness.state());
        assert!(renaming(&harness.ctx).is_none(), "closed");
    }

    /// A part as typed, read back; and held within the show's picture: a
    /// pixel at least and the show's size at most, all of it in the picture.
    #[test]
    fn a_buss_part_is_read_as_typed_and_held_within_the_picture() {
        let strip = crate::bus::BusCanvas::new(3840, 1024).at(0, 568);
        assert_eq!(part_as_typed(strip), "3840 × 1024 at 0, 568");
        assert_eq!(part_typed(&part_as_typed(strip), [7, 7]), Some([3840, 1024, 0, 568]));
        assert_eq!(part_typed("1920x1080", [5, 6]), Some([1920, 1080, 5, 6]));
        assert_eq!(part_typed("", [0, 0]), None);
        assert_eq!(part_typed("1920", [0, 0]), None);
        assert_ne!(part_field_id("a"), part_field_id("b"), "each bus's own field");
        for written in [
            "640x360+10+20",
            "640 * 360 @ 10; 20",
            "640X360 AT 10:20",
            "640\t360\t10\t20",
        ] {
            assert_eq!(
                part_typed(written, [0, 0]),
                Some([640, 360, 10, 20]),
                "{written:?}"
            );
        }
        for not_a_part in [
            "10.5",
            "-640 360",
            "640 by 360",
            "640 360 px",
            "６４０ ３６０",
            "640 x 360 at",
            "640 x 360 @",
            "640x360+",
            "640 × 360,",
            // (A number no count of pixels holds: none of the line is a
            // part, not the numbers after it.)
            "99999999999 640 360",
            "640 360 10 99999999999",
        ] {
            assert_eq!(part_typed(not_a_part, [0, 0]), None, "{not_a_part:?}");
        }
        let show = [3840, 2160];
        assert_eq!(part_within([3840, 1024, 0, 568], show), [3840, 1024, 0, 568]);
        assert_eq!(part_within([0, 0, 0, 0], show), [1, 1, 0, 0]);
        assert_eq!(part_within([9999, 9999, 5, 5], show), [3840, 2160, 0, 0]);
        assert_eq!(part_within([1920, 1080, 3000, 2000], show), [1920, 1080, 1920, 1080]);
        assert_eq!(part_within([10, 10, 0, 0], [0, 0]), [1, 1, 0, 0], "a show of no size");
    }

    #[test]
    fn renaming_an_audio_bus_sends_its_own_command() {
        let mut data = UIData::test_fixture();
        let mut bus = crate::audio_mix::AudioBusConfig::new("Bus A");
        bus.uuid = "astream1".into();
        data.audio_mix.buses = vec![crate::audio_mix::AudioBusSnapshot {
            dynamics: crate::audio_mix::DynamicsSnapshot::default(),
            config: bus,
            device_ok: None,
            device_note: None,
            live: None,
            insert_status: None,
            meter_db: [f32::NEG_INFINITY; 2],
            peak_db: [-96.0;2],
        }];
        let data = std::rc::Rc::new(data);
        let mut opened = false;
        let shown = std::rc::Rc::clone(&data);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(800.0, 600.0))
            .build_ui_state(
                move |ui, commands: &mut Vec<EngineCommand>| {
                    if !opened {
                        open_audio_bus(ui.ctx(), "astream1", "Bus A");
                        opened = true;
                    }
                    let mut actions = UIActions::new();
                    render_rename(ui.ctx(), &shown, &mut actions);
                    commands.extend(actions.commands);
                },
                Vec::new(),
            );
        harness.run();
        harness
            .get_by_role(egui::accesskit::Role::TextInput)
            .type_text("Stream");
        harness.run();
        harness.key_press(egui::Key::Enter);
        harness.run();
        assert!(harness.state().iter().any(|c| matches!(
            c,
            EngineCommand::RenameAudioBus { uuid, name } if uuid == "astream1" && name == "Stream"
        )), "{:?}", harness.state());
    }

    #[test]
    fn escape_leaves_the_name_as_it_was() {
        let mut harness = harness(UIData::test_fixture());
        harness
            .get_by_role(egui::accesskit::Role::TextInput)
            .type_text("Nope");
        harness.run();
        harness.key_press(egui::Key::Escape);
        harness.run();
        assert!(harness.state().is_empty());
        assert!(renaming(&harness.ctx).is_none());
    }
}
