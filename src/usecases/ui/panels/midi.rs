//! MIDI devices and mappings panel.

use super::super::{UIActions, UIData};
use crate::engine::EngineCommand;

pub(super) fn render_midi_section(ui: &mut egui::Ui, data: &UIData, actions: &mut UIActions) {
    ui.horizontal(|ui| {
        ui.label(format!("{} device(s)", data.midi_devices.len()));
        if ui.button("🔄 Rescan").clicked() {
            actions.commands.push(EngineCommand::RescanMidi);
        }
    });

    // Device list
    if !data.midi_devices.is_empty() {
        ui.collapsing(format!("Devices ({})", data.midi_devices.len()), |ui| {
            for dev in &data.midi_devices {
                ui.horizontal(|ui| {
                    let mut enabled = dev.enabled;
                    if ui.checkbox(&mut enabled, "").changed() {
                        actions.commands.push(EngineCommand::SetMidiDeviceEnabled {
                            device_id: dev.id,
                            enabled,
                        });
                    }
                    let status = if dev.enabled { "●" } else { "○" };
                    let color = if dev.enabled {
                        egui::Color32::from_rgb(100, 255, 100)
                    } else {
                        egui::Color32::GRAY
                    };
                    ui.label(egui::RichText::new(status).color(color));
                    ui.label(&dev.name);
                    if dev.has_output {
                        ui.label(
                            egui::RichText::new("⇄")
                                .small()
                                .color(egui::Color32::from_rgb(100, 200, 255)),
                        )
                        .on_hover_text("Has output (LED feedback)");
                    }
                    ui.label(egui::RichText::new(&dev.profile).small().weak());
                });
            }
        });
    }

    // The show's mappings of controllers that are not connected: there
    // still, though none of them is listed below.
    for (device, count) in &data.midi_waiting {
        ui.label(
            egui::RichText::new(waiting_line(device, *count))
                .small()
                .color(egui::Color32::from_rgb(255, 200, 100)),
        )
        .on_hover_text(
            "These mappings are kept with the show. Plug the controller in, then Rescan: \
             they work again",
        );
    }

    // Mappings list
    if data.midi_mappings.is_empty() && !data.midi_waiting.is_empty() {
        // The lines above say where the mappings are; they can be cleared.
        if ui
            .button("🗑 Clear All")
            .on_hover_text("Take the mappings that wait out of the show too")
            .clicked()
        {
            actions.commands.push(EngineCommand::ClearMidiMappings);
        }
    } else if data.midi_mappings.is_empty() {
        ui.label(
            egui::RichText::new("No mappings. Right-click anywhere → Enter MIDI Learn.")
                .small()
                .weak(),
        );
    } else {
        ui.collapsing(format!("Mappings ({})", data.midi_mappings.len()), |ui| {
            ui.horizontal(|ui| {
                if ui.button("🗑 Clear All").clicked() {
                    actions.commands.push(EngineCommand::ClearMidiMappings);
                }
            });
            egui::ScrollArea::vertical()
                .max_height(150.0)
                .id_salt("midi_mappings_scroll")
                .show(ui, |ui| {
                    for mapping in &data.midi_mappings {
                        ui.horizontal(|ui| {
                            if ui.small_button("x").clicked() {
                                actions
                                    .commands
                                    .push(EngineCommand::RemoveMidiMapping { key: mapping.key });
                            }
                            ui.label(
                                egui::RichText::new(&mapping.device_name)
                                    .small()
                                    .color(egui::Color32::from_rgb(180, 180, 255)),
                            );
                            ui.label(egui::RichText::new(&mapping.key_display).small().strong());
                            ui.label(egui::RichText::new("→").small());
                            ui.label(
                                egui::RichText::new(&mapping.param_path)
                                    .small()
                                    .color(egui::Color32::from_rgb(255, 200, 100)),
                            );
                        });
                    }
                });
        });
    }
}

/// What the panel says of the mappings that wait for `device`.
fn waiting_line(device: &str, count: usize) -> String {
    if count == 1 {
        format!("⏳ 1 mapping waits for “{device}” — not connected")
    } else {
        format!("⏳ {count} mappings wait for “{device}” — not connected")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::kittest::Queryable;

    /// Mappings of a controller that is not connected are said to wait for
    /// it — not "No mappings", which they are not.
    #[test]
    fn mappings_of_a_controller_not_connected_are_said_to_wait() {
        let mut data = UIData::test_fixture();
        data.midi_waiting = vec![("APC mini".into(), 3), ("nanoKONTROL".into(), 1)];
        let mut harness = egui_kittest::Harness::new_ui(move |ui| {
            let mut actions = UIActions::new();
            render_midi_section(ui, &data, &mut actions);
        });
        harness.run();
        harness.get_by_label("⏳ 3 mappings wait for “APC mini” — not connected");
        harness.get_by_label("⏳ 1 mapping waits for “nanoKONTROL” — not connected");
        assert!(harness.query_by_label_contains("No mappings").is_none());

        let mut none = egui_kittest::Harness::new_ui(|ui| {
            let mut actions = UIActions::new();
            render_midi_section(ui, &UIData::test_fixture(), &mut actions);
        });
        none.run();
        none.get_by_label_contains("No mappings");
    }

    /// Mappings that all wait can still be cleared from the panel.
    #[test]
    fn mappings_that_wait_can_be_cleared() {
        let mut data = UIData::test_fixture();
        data.midi_waiting = vec![("APC mini".into(), 3)];
        let mut harness = egui_kittest::Harness::builder().build_ui_state(
            move |ui, cleared: &mut bool| {
                let mut actions = UIActions::new();
                render_midi_section(ui, &data, &mut actions);
                *cleared |= actions
                    .commands
                    .iter()
                    .any(|c| matches!(c, EngineCommand::ClearMidiMappings));
            },
            false,
        );
        harness.run();
        harness.get_by_label("🗑 Clear All").click();
        harness.run();
        assert!(*harness.state());
    }

    #[test]
    fn render_midi_section_smoke() {
        let data = UIData::test_fixture();
        let mut actions = UIActions::new();
        let _harness = egui_kittest::Harness::new_ui(|ui| {
            render_midi_section(ui, &data, &mut actions);
        });
    }

    #[test]
    fn render_midi_section_smoke_with_devices() {
        let mut data = UIData::test_fixture();
        data.midi_devices.push(crate::usecases::ui::MidiDeviceUI {
            id: 0,
            name: "Test MIDI Controller".to_string(),
            enabled: true,
            has_output: false,
            profile: "Generic".to_string(),
        });
        let mut actions = UIActions::new();
        let _harness = egui_kittest::Harness::new_ui(|ui| {
            render_midi_section(ui, &data, &mut actions);
        });
    }
}
