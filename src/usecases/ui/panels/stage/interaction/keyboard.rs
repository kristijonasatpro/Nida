//! Data-driven keyboard shortcuts for the stage editor, resolved through the
//! user's keymap rather than hard-coded bindings.

use super::super::super::super::{UIActions, UIData};
use super::super::state::{DrawingTool, StageEditorState};
use crate::engine::EngineCommand;

pub(super) fn handle(
    ui: &egui::Ui,
    data: &UIData,
    actions: &mut UIActions,
    state: &mut StageEditorState,
) {
    use crate::keymap::{ActionId, KeyTarget};
    // With the Space and Enter presses taken from the panels: a tool or an
    // action mapped to either is still reached here.
    let pressed = crate::usecases::ui::panels::pressed_keys(ui.ctx());
    // A letter typed into a name is a letter, Backspace takes a letter away
    // and Enter finishes it: no key without ⌘ acts here while a text field
    // is typed into (Backspace, bound to Delete surface from the start,
    // deleted the selected surface as a name was corrected).
    let typed_into = crate::usecases::ui::panels::typed_into(ui.ctx());
    for combo in &pressed {
        if !combo.command && typed_into {
            continue;
        }
        if let Some(target) = data.keymap_bindings.get(combo) {
            match target {
                KeyTarget::Action(ActionId::ToolSelect) => state.tool = DrawingTool::Select,
                KeyTarget::Action(ActionId::ToolRectangle) => {
                    state.tool = DrawingTool::Rectangle;
                }
                KeyTarget::Action(ActionId::ToolPolygon) => state.tool = DrawingTool::Polygon,
                KeyTarget::Action(ActionId::ToolCircle) => state.tool = DrawingTool::Circle,
                KeyTarget::Action(ActionId::ClearDrawing) => {
                    state.polygon_verts.clear();
                    state.rect_start = None;
                    state.circle_center = None;
                }
                KeyTarget::Action(ActionId::DeleteSurface) => {
                    if !state.selected_surfaces.is_empty() {
                        let uuids: Vec<String> = state.selected_surfaces.iter().cloned().collect();
                        for uuid in uuids {
                            actions.commands.push(EngineCommand::RemoveSurface { uuid });
                        }
                        state.selected_surfaces.clear();
                    }
                }
                KeyTarget::Action(ActionId::DuplicateSurface) => {
                    for uuid in &state.selected_surfaces {
                        actions
                            .commands
                            .push(EngineCommand::DuplicateSurface { uuid: uuid.clone() });
                    }
                }
                KeyTarget::Action(ActionId::FlipHorizontal) => {
                    for uuid in &state.selected_surfaces {
                        actions
                            .commands
                            .push(EngineCommand::FlipSurfaceHorizontal { uuid: uuid.clone() });
                    }
                }
                KeyTarget::Action(ActionId::FlipVertical) => {
                    for uuid in &state.selected_surfaces {
                        actions
                            .commands
                            .push(EngineCommand::FlipSurfaceVertical { uuid: uuid.clone() });
                    }
                }
                KeyTarget::Action(ActionId::CombineSurfaces)
                    if state.selected_surfaces.len() >= 2 =>
                {
                    let uuids: Vec<String> = state.selected_surfaces.iter().cloned().collect();
                    actions
                        .commands
                        .push(EngineCommand::CombineSurfaces { uuids });
                    state.selected_surfaces.clear();
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::{ActionId, KeyCombo, KeyTarget};

    /// While a text field is typed into, no key without ⌘ acts on the Stage:
    /// Backspace (bound to Delete surface from the start) takes a letter
    /// away and deletes no surface, and the Enter that finishes the name
    /// picks no tool. With no field typed into, Backspace deletes.
    #[test]
    fn keys_typed_into_a_text_field_do_not_act_on_the_stage() {
        struct Seen {
            stage: StageEditorState,
            text: String,
            commands: Vec<EngineCommand>,
        }
        let mut data = UIData::test_fixture();
        let plain = |key: &str| KeyCombo {
            key: key.into(),
            command: false,
            shift: false,
            alt: false,
        };
        data.keymap_bindings
            .insert(plain("Backspace"), KeyTarget::Action(ActionId::DeleteSurface));
        data.keymap_bindings
            .insert(plain("Enter"), KeyTarget::Action(ActionId::ToolRectangle));
        let mut stage = StageEditorState::default();
        stage.selected_surfaces.insert("surface-1".into());
        let mut h = egui_kittest::Harness::builder().build_ui_state(
            move |ui, seen: &mut Seen| {
                crate::usecases::ui::panels::no_key_presses_a_button(ui.ctx());
                ui.text_edit_singleline(&mut seen.text);
                let mut actions = UIActions::new();
                handle(ui, &data, &mut actions, &mut seen.stage);
                seen.commands.extend(actions.commands);
            },
            Seen {
                stage,
                text: String::new(),
                commands: Vec::new(),
            },
        );
        h.run_steps(2);
        {
            use egui_kittest::kittest::Queryable as _;
            h.get_by_role(egui::accesskit::Role::TextInput).click();
            h.run_steps(2);
            h.get_by_role(egui::accesskit::Role::TextInput).type_text("abc");
        }
        h.run_steps(2);
        h.key_press(egui::Key::Backspace);
        h.run_steps(3);
        assert_eq!(h.state().text, "ab", "Backspace takes a letter away");
        assert!(h.state().commands.is_empty(), "and deleted a surface: {:?}", h.state().commands);
        // A click beside the field and Backspace in one frame: the field was
        // typed into as the frame began — no surface is deleted.
        let beside = egui::pos2(400.0, 300.0);
        let button = |pressed| egui::Event::PointerButton {
            pos: beside,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        };
        let backspace = |pressed| egui::Event::Key {
            key: egui::Key::Backspace,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::default(),
        };
        h.input_mut().events.extend([
            egui::Event::PointerMoved(beside),
            button(true),
            button(false),
            backspace(true),
        ]);
        h.run_steps(1);
        h.input_mut().events.push(backspace(false));
        h.run_steps(2);
        assert!(h.state().commands.is_empty(), "deleted on a click beside the field: {:?}", h.state().commands);
        {
            use egui_kittest::kittest::Queryable as _;
            h.get_by_role(egui::accesskit::Role::TextInput).click();
        }
        h.run_steps(2);
        h.key_press(egui::Key::Enter);
        h.run_steps(3);
        assert_eq!(h.state().stage.tool, DrawingTool::Select, "the Enter that ends the typing");
        assert!(h.state().commands.is_empty());
        // No field typed into now: Backspace is Delete surface.
        h.key_press(egui::Key::Backspace);
        h.run_steps(3);
        assert!(
            matches!(h.state().commands.as_slice(), [EngineCommand::RemoveSurface { uuid }] if uuid == "surface-1"),
            "{:?}",
            h.state().commands
        );
    }

    /// A tool mapped to Shift+Space is still reached: the Space presses are
    /// taken from the panels as the frame begins (no key presses a button),
    /// and the Stage editor reads the keymap's keys with those among them.
    #[test]
    fn a_tool_mapped_to_space_is_still_reached() {
        let mut data = UIData::test_fixture();
        data.keymap_bindings.insert(
            KeyCombo {
                key: "Space".into(),
                command: false,
                shift: true,
                alt: false,
            },
            KeyTarget::Action(ActionId::ToolRectangle),
        );
        let mut h = egui_kittest::Harness::builder().build_ui_state(
            move |ui, state: &mut StageEditorState| {
                crate::usecases::ui::panels::no_key_presses_a_button(ui.ctx());
                let mut actions = UIActions::new();
                handle(ui, &data, &mut actions, state);
            },
            StageEditorState::default(),
        );
        h.run_steps(2);
        assert_eq!(h.state().tool, DrawingTool::Select);
        h.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::Space);
        h.run_steps(2);
        assert_eq!(h.state().tool, DrawingTool::Rectangle);
    }
}
