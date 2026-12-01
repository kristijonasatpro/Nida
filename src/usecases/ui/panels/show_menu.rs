//! The Show menu, beside Save in the top bar: the show open, by name, and
//! moving between shows — a new empty one, opening another, Save As — as
//! vMix's preset menu. What each does is the runner's and the engine's (see
//! [`crate::app::shows`]); this asks, and for a new show asks to be sure.

use super::super::{ShowAction, UIActions, UIData};

fn confirm_id() -> egui::Id {
    egui::Id::new("show_menu_confirm_new")
}

/// Where the copy asked to be brought back waits to be confirmed.
fn bring_back_id() -> egui::Id {
    egui::Id::new("show_menu_confirm_bring_back")
}

/// A copy as the Backups menu lists it: when it was made, and how many
/// outputs the show had — what tells a show with its LED wall from one
/// that has lost it.
fn copy_label(copy: &crate::persistence::backups::ShowCopy) -> String {
    match copy.outputs {
        Some(1) => format!("{} — 1 output", copy.when()),
        Some(n) => format!("{} — {n} outputs", copy.when()),
        None => copy.when(),
    }
}

/// The menu button, named after the show open.
pub(super) fn render_show_menu(ui: &mut egui::Ui, data: &UIData, actions: &mut UIActions) {
    let refused = data.show_switch_refused.as_deref();
    let response = ui
        .menu_button(format!("🎬 {} ⏷", data.show_name), |ui| {
            let new = ui
                .add_enabled(refused.is_none(), egui::Button::new("New show"))
                .on_hover_text(
                    "A fresh show in a folder of its own, as one never set up. This one \
                     is saved first; MIDI and keys come along",
                )
                .on_disabled_hover_text(refused.unwrap_or_default());
            if new.clicked() {
                ui.ctx().data_mut(|d| d.insert_temp(confirm_id(), true));
                ui.close();
            }
            let open = ui
                .add_enabled(refused.is_none(), egui::Button::new("Open…"))
                .on_hover_text("Open another show. This one is saved first")
                .on_disabled_hover_text(refused.unwrap_or_default());
            if open.clicked() {
                actions.session.show_action = Some(ShowAction::Open);
                ui.close();
            }
            let recent: Vec<&std::path::PathBuf> = data
                .recent_shows
                .iter()
                .filter(|p| **p != data.show_folder)
                .collect();
            ui.add_enabled_ui(refused.is_none() && !recent.is_empty(), |ui| {
                ui.menu_button("Open recent", |ui| {
                    for show in recent {
                        let name = show.file_name().map_or_else(
                            || show.display().to_string(),
                            |n| n.to_string_lossy().into_owned(),
                        );
                        if ui
                            .button(name)
                            .on_hover_text(show.display().to_string())
                            .clicked()
                        {
                            actions.session.show_action =
                                Some(ShowAction::OpenRecent(show.clone()));
                            ui.close();
                        }
                    }
                });
            });
            ui.separator();
            if ui.button("Save  (⌘S)").clicked() {
                actions.session.save_requested = true;
                ui.close();
            }
            if ui
                .button("Save As…")
                .on_hover_text("Save this show under a new name, and carry on in it")
                .clicked()
            {
                actions.session.show_action = Some(ShowAction::SaveAs);
                ui.close();
            }
            ui.add_enabled_ui(refused.is_none() && !data.show_copies.is_empty(), |ui| {
                ui.menu_button("Backups", |ui| {
                    ui.label(egui::RichText::new("The show as it was opened:").weak());
                    egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                        for copy in data.show_copies.iter() {
                            if ui
                                .button(copy_label(copy))
                                .on_hover_text(
                                    "Bring the show back as it was then. As it is now, it \
                                     is saved and kept here first",
                                )
                                .clicked()
                            {
                                // With the show it is a copy of: asked for
                                // and another show opened, it is not this
                                // show's to bring back.
                                let asked = (data.show_folder.clone(), copy.name.clone());
                                ui.ctx()
                                    .data_mut(|d| d.insert_temp(bring_back_id(), asked));
                                ui.close();
                            }
                        }
                    });
                });
            });
            ui.separator();
            if ui.button("Show in Finder").clicked() {
                actions.session.show_action = Some(ShowAction::Reveal);
                ui.close();
            }
        })
        .response;
    response.on_hover_text(format!(
        "The show open — saved in {}",
        data.show_folder.display()
    ));
    render_confirm_new(ui.ctx(), data, actions);
    render_confirm_bring_back(ui.ctx(), data, actions);
}

/// "Bring the show back as it was opened then?" — what goes to the screens
/// changes.
fn render_confirm_bring_back(ctx: &egui::Context, data: &UIData, actions: &mut UIActions) {
    let asked = ctx.data(|d| d.get_temp::<(std::path::PathBuf, String)>(bring_back_id()));
    let Some((show, name)) = asked else {
        return;
    };
    if show != data.show_folder {
        ctx.data_mut(|d| d.remove::<(std::path::PathBuf, String)>(bring_back_id()));
        return;
    }
    let when = data
        .show_copies
        .iter()
        .find(|copy| copy.name == name)
        .map_or_else(|| name.clone(), crate::persistence::backups::ShowCopy::when);
    let mut open = true;
    let mut close = false;
    egui::Window::new("Bring the show back")
        .id(egui::Id::new("show_menu_bring_back_window"))
        .collapsible(false)
        .resizable(false)
        .pivot(egui::Align2::CENTER_CENTER)
        .default_pos(ctx.content_rect().center())
        .open(&mut open)
        .show(ctx, |ui| {
            ui.label(
                egui::RichText::new(format!(
                    "Bring “{}” back as it was opened {when}?",
                    data.show_name
                ))
                .strong(),
            );
            ui.label(
                "The show as it is now is saved and kept in Backups first, so it can be \
                 brought back the same way. Then the show is as it was: its inputs, its \
                 outputs and their maps, the sound mixer. The output windows close and \
                 open again, and what goes to the screens changes.",
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui
                    .add(egui::Button::new(egui::RichText::new("Bring back").strong()))
                    .clicked()
                {
                    actions.session.show_action = Some(ShowAction::BringBack {
                        show: show.clone(),
                        copy: name.clone(),
                    });
                    close = true;
                }
                if ui.button("Cancel").clicked() {
                    close = true;
                }
            });
        });
    if close || !open {
        ctx.data_mut(|d| d.remove::<(std::path::PathBuf, String)>(bring_back_id()));
    }
}

/// "Start a new, fresh show?" — what goes to the screens changes.
fn render_confirm_new(ctx: &egui::Context, data: &UIData, actions: &mut UIActions) {
    if !ctx.data(|d| d.get_temp::<bool>(confirm_id()).unwrap_or(false)) {
        return;
    }
    let mut open = true;
    let mut close = false;
    egui::Window::new("New show")
        .id(egui::Id::new("show_menu_confirm_window"))
        .collapsible(false)
        .resizable(false)
        .pivot(egui::Align2::CENTER_CENTER)
        .default_pos(ctx.content_rect().center())
        .open(&mut open)
        .show(ctx, |ui| {
            ui.label(egui::RichText::new("Start a new, fresh show?").strong());
            ui.label(format!(
                "“{}” is saved first. The new show starts as one never set up: no inputs or \
                 outputs — the output windows close — the sound mixer with Master alone, the \
                 stream and recording settings as new. MIDI and keys come along.",
                data.show_name
            ));
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui
                    .add(egui::Button::new(egui::RichText::new("New show").strong()))
                    .clicked()
                {
                    actions.session.show_action = Some(ShowAction::New);
                    close = true;
                }
                if ui.button("Cancel").clicked() {
                    close = true;
                }
            });
        });
    if close || !open {
        ctx.data_mut(|d| d.remove::<bool>(confirm_id()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::kittest::{NodeT, Queryable};

    fn harness(data: UIData) -> egui_kittest::Harness<'static, Option<ShowAction>> {
        let data = std::rc::Rc::new(data);
        egui_kittest::Harness::builder()
            .with_size(egui::vec2(700.0, 500.0))
            .build_ui_state(
                move |ui, seen: &mut Option<ShowAction>| {
                    let mut actions = UIActions::new();
                    render_show_menu(ui, &data, &mut actions);
                    if actions.session.show_action.is_some() {
                        *seen = actions.session.show_action;
                    }
                },
                None,
            )
    }

    fn open_menu(harness: &mut egui_kittest::Harness<'static, Option<ShowAction>>) {
        harness.run();
        harness.get_by_label_contains("Conference").click();
        harness.run();
    }

    #[test]
    fn the_menu_is_named_after_the_show() {
        let mut harness = harness(UIData::test_fixture());
        harness.run();
        harness.get_by_label("🎬 Conference ⏷");
    }

    #[test]
    fn a_new_show_is_asked_for_twice() {
        let mut harness = harness(UIData::test_fixture());
        open_menu(&mut harness);
        harness.get_by_label("New show").click();
        harness.run();
        assert_eq!(*harness.state(), None, "not yet: it asks first");
        harness
            .get_by_role_and_label(egui::accesskit::Role::Button, "New show")
            .click();
        harness.run();
        assert_eq!(*harness.state(), Some(ShowAction::New));
    }

    fn with_copies() -> UIData {
        let copy = |name: &str, outputs| crate::persistence::backups::ShowCopy {
            name: name.into(),
            outputs,
        };
        let mut data = UIData::test_fixture();
        data.show_copies = std::sync::Arc::new(vec![
            copy("2026-11-18 08-00-00", Some(1)),
            copy("2026-11-17 23-10-05", Some(2)),
            copy("2026-11-16 10-00-00", None),
        ]);
        data
    }

    /// The copies as the menu names them, by this computer's clock.
    fn labels() -> Vec<String> {
        with_copies().show_copies.iter().map(copy_label).collect()
    }

    /// The copies kept of the show are listed by when they were made, with
    /// how many outputs the show had; one picked is asked for twice.
    #[test]
    fn a_backup_is_brought_back_once_asked_twice() {
        let labels = labels();
        assert!(labels[0].ends_with(" — 1 output"), "{labels:?}");
        assert!(labels[1].ends_with(" — 2 outputs"), "{labels:?}");
        assert!(!labels[2].contains('—'), "{labels:?}");
        let when = with_copies().show_copies[1].when();
        let mut harness = harness(with_copies());
        open_menu(&mut harness);
        harness.get_by_label("Backups ⏵").click();
        harness.run();
        harness.get_by_label(&labels[0]);
        harness.get_by_label(&labels[2]);
        harness.get_by_label(&labels[1]).click();
        harness.run();
        assert_eq!(*harness.state(), None, "not yet: it asks first");
        harness.get_by_label(&format!("Bring “Conference” back as it was opened {when}?"));
        harness.get_by_label("Bring back").click();
        harness.run();
        assert_eq!(
            *harness.state(),
            Some(ShowAction::BringBack {
                show: std::path::PathBuf::from("/Shows/Conference"),
                copy: "2026-11-17 23-10-05".into(),
            })
        );
        harness.run();
        assert!(harness.query_by_label("Bring back").is_none(), "asked once");
    }

    #[test]
    fn a_backup_not_wanted_after_all_is_left() {
        let labels = labels();
        let mut harness = harness(with_copies());
        open_menu(&mut harness);
        harness.get_by_label("Backups ⏵").click();
        harness.run();
        harness.get_by_label(&labels[1]).click();
        harness.run();
        harness.get_by_label("Cancel").click();
        harness.run();
        harness.run();
        assert_eq!(*harness.state(), None);
        assert!(harness.query_by_label("Bring back").is_none());
    }

    /// A copy asked for, and another show opened before it is answered: it
    /// is not that show's to bring back, though it has one of the name.
    #[test]
    fn a_backup_asked_for_is_not_another_shows() {
        let labels = labels();
        let here = std::rc::Rc::new(with_copies());
        let mut elsewhere = with_copies();
        elsewhere.show_folder = std::path::PathBuf::from("/Shows/Another");
        let elsewhere = std::rc::Rc::new(elsewhere);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(700.0, 500.0))
            .build_ui_state(
                move |ui, (seen, moved): &mut (Option<ShowAction>, bool)| {
                    let mut actions = UIActions::new();
                    let data = if *moved { &elsewhere } else { &here };
                    render_show_menu(ui, data, &mut actions);
                    if actions.session.show_action.is_some() {
                        *seen = actions.session.show_action;
                    }
                },
                (None, false),
            );
        harness.run();
        harness.get_by_label_contains("Conference").click();
        harness.run();
        harness.get_by_label("Backups ⏵").click();
        harness.run();
        harness.get_by_label(&labels[1]).click();
        harness.run();
        harness.get_by_label("Bring back");
        harness.state_mut().1 = true;
        harness.run();
        harness.run();
        assert!(harness.query_by_label("Bring back").is_none(), "not asked of this show");
        assert_eq!(harness.state().0, None);
    }

    /// No copy kept yet — a show never opened since copies are kept — or
    /// the stream running: nothing to bring back, or not now.
    #[test]
    fn backups_wait_for_a_copy_and_for_the_stream_to_stop() {
        let mut harness_none = harness(UIData::test_fixture());
        open_menu(&mut harness_none);
        assert!(harness_none.get_by_label("Backups ⏵").accesskit_node().is_disabled());

        let mut data = with_copies();
        data.show_switch_refused = Some("Stop the stream before opening another show".into());
        let mut harness_live = harness(data);
        open_menu(&mut harness_live);
        assert!(harness_live.get_by_label("Backups ⏵").accesskit_node().is_disabled());

        let mut harness_kept = harness(with_copies());
        open_menu(&mut harness_kept);
        assert!(!harness_kept.get_by_label("Backups ⏵").accesskit_node().is_disabled());
    }

    #[test]
    fn save_as_is_asked_of_the_runner() {
        let mut harness = harness(UIData::test_fixture());
        open_menu(&mut harness);
        harness.get_by_label("Save As…").click();
        harness.run();
        assert_eq!(*harness.state(), Some(ShowAction::SaveAs));
    }

    #[test]
    fn while_streaming_another_show_cannot_be_opened() {
        let mut data = UIData::test_fixture();
        data.show_switch_refused = Some("Stop the stream before opening another show".into());
        let mut harness = harness(data);
        open_menu(&mut harness);
        assert!(harness.get_by_label("Open…").accesskit_node().is_disabled());
        assert!(harness
            .get_by_label("New show")
            .accesskit_node()
            .is_disabled());
        assert!(!harness
            .get_by_label("Save As…")
            .accesskit_node()
            .is_disabled());
    }
}
