//! Live system telemetry: frame rate, GPU load, CPU, and memory.
//!
//! Grouped as one health cluster, because these are things you glance at when
//! something feels wrong, not settings you change. They sit in the top bar,
//! which every screen layout keeps, so no arrangement of panels loses the
//! frame rate.

use super::super::{UIActions, UIData};
use super::popovers::{render_fps_popover, render_gpu_popover, status_popover};

pub(super) const GOOD: egui::Color32 = egui::Color32::from_rgb(100, 220, 100);
pub(super) const WARN: egui::Color32 = egui::Color32::from_rgb(220, 200, 60);
pub(super) const BAD: egui::Color32 = egui::Color32::from_rgb(220, 60, 60);

/// Frame rate is the one metric where high is good, so it reads inverted.
/// Judged against the target, as OBS shows "30.00 / 30.00 FPS": a show at
/// 50 fps for an LED wall read yellow against a fixed 55. Uncapped, against
/// 55 and 30.
pub(super) fn fps_color(fps: f32, target: u32) -> egui::Color32 {
    if target == 0 {
        return if fps > 55.0 {
            GOOD
        } else if fps > 30.0 {
            WARN
        } else {
            BAD
        };
    }
    #[allow(clippy::cast_precision_loss)]
    let share = fps / target as f32;
    if share >= 0.97 {
        GOOD
    } else if share >= 0.85 {
        WARN
    } else {
        BAD
    }
}

/// "50/50 FPS" — the frame rate and its target — or, uncapped, "143 FPS".
fn fps_text(fps: f32, target: u32) -> String {
    if target == 0 {
        format!("{fps:.0} FPS")
    } else {
        format!("{fps:.0}/{target} FPS")
    }
}

/// The worse of two of the health colours.
pub(super) fn worse(a: egui::Color32, b: egui::Color32) -> egui::Color32 {
    let rank = |c: egui::Color32| match c {
        BAD => 2,
        WARN => 1,
        _ => 0,
    };
    if rank(b) > rank(a) {
        b
    } else {
        a
    }
}

/// Held frames in five seconds from which an output is said to stutter:
/// more than one every two seconds. Fewer are not said — two screens a
/// hair apart in rate hold one every quarter of a minute, for good.
pub(super) const HELD_SAID: u32 = 3;

/// Whether `held` frames in the last five seconds are said of an output.
pub(super) fn held_said(held: u32) -> bool {
    held >= HELD_SAID
}

/// The frames the screen of some output held in the last five seconds
/// (`UIData::held_output`) — the output's name with them — when they are
/// enough to say ([`HELD_SAID`]).
pub(super) fn held_output(data: &UIData) -> Option<(&str, u32)> {
    data.held_output
        .as_ref()
        .filter(|(_, held)| held_said(*held))
        .map(|(name, held)| (name.as_str(), *held))
}

/// What the top bar's figures are coloured by beside the frame rate: the
/// show's late frames, or the frames an output's screen held, whichever
/// are more.
pub(super) fn late_or_held(data: &UIData) -> u32 {
    data.late_frames
        .max(held_output(data).map_or(0, |(_, held)| held))
}

/// "9 frames late on its screen in the last 5 s" — an output that stutters.
pub(super) fn held_text(held: u32) -> String {
    format!("{held} frames late on its screen in the last 5 s")
}

/// What an output's held frames are, for hover texts.
pub(super) const HELD_FRAMES: &str = "Frames this screen showed later than the show's rate \
     and its own refresh explain, the frame before each staying up meanwhile — the stutter an \
     eye sees there. The frame rate in the top bar is what Nida drew, not what a screen showed";

/// The frame rate's colour in the top bar: its own against the target, or
/// an output's held frames' when that is worse — a show at 60/60 whose LED
/// wall showed 52 of them read green (KJ's wall, 1 Dec 2026).
pub(super) fn show_color(data: &UIData) -> egui::Color32 {
    worse(
        fps_color(data.fps, data.target_fps),
        late_color(held_output(data).map_or(0, |(_, held)| held)),
    )
}

/// Shared by GPU, CPU, and RAM, which are all "percent of a budget consumed".
fn load_color(percent: f32) -> egui::Color32 {
    if percent < 50.0 {
        GOOD
    } else if percent < 80.0 {
        WARN
    } else {
        BAD
    }
}

/// The GPU figure's colour: whether the show keeps up, not how busy the
/// GPU is. macOS runs the GPU at a slower clock while there is time to
/// spare, so a show well within the Mac's reach reads 70–80 % busy at a low
/// clock: red there said "at the limit" of a Mac that was far from it. So:
/// green while the frames come on time; with the GPU 80 % busy or more —
/// busy enough that it may be what holds them — the worse of the frame
/// rate's own colour ([`fps_color`]: a show running slow) and the late
/// frames' ([`late_color`]: one that hitches now and then, which the frame
/// rate, a mean, hides) — `late` being the show's late frames or the frames
/// an output's screen held, whichever are more: a full GPU shows first as a
/// screen not given its frames in time, the show's own still started on
/// time. Uncapped, the GPU is meant to be flat out: green.
/// Not `measured` — no figure from the OS, the load estimated as a share of
/// the frame's time — it is a share of a budget, coloured as one
/// ([`load_color`]).
pub(super) fn gpu_color(
    busy: f32,
    measured: bool,
    fps: f32,
    late: u32,
    target: u32,
) -> egui::Color32 {
    if !measured {
        return load_color(busy);
    }
    if target == 0 || busy < 80.0 {
        return GOOD;
    }
    let (rate, hitches) = (fps_color(fps, target), late_color(late));
    if rate == BAD || hitches == BAD {
        BAD
    } else if rate == WARN || hitches == WARN {
        WARN
    } else {
        GOOD
    }
}

/// The colour of `late` frames among the last five seconds' (the refreshes
/// that showed no new frame: `UIData::late_frames`): none green, some
/// yellow, more than fifteen — three a second — red. The same for the
/// frames an output's screen held (`OutputUI::held_frames`).
pub(super) fn late_color(late: u32) -> egui::Color32 {
    match late {
        0 => GOOD,
        1..=15 => WARN,
        _ => BAD,
    }
}

/// What the GPU figure does not say, for its hover text and its popover.
pub(super) const GPU_NOT_A_LIMIT: &str = "Not how close the Mac is to its limit: macOS runs the \
     GPU slower while there is time to spare, so a busy GPU can still have plenty left. Green \
     while the frames come on time; yellow or red when the frame rate is under its target, \
     frames start late or an output's screen holds frames while the GPU is 80% busy or more — \
     it may then be what holds them";

/// The same for a load that is estimated (no figure from the OS).
pub(super) const GPU_ESTIMATED: &str = "The layers' costs as a share of a frame's time, \
     estimated: yellow from 50%, red from 80%";

fn ram_gb(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0 * 1024.0)
}

fn deck_count(data: &UIData) -> usize {
    data.channels.iter().map(|c| c.decks.len()).sum()
}

/// Colour targets the scene holds resident, in bytes.
///
/// Decks and channels each own a *pair* of full-resolution targets, since both
/// ping-pong through their effect chain (`Deck Texture` / `Deck Texture B`,
/// `composite_texture` / `effect_ping_texture`), and the mixer owns one more
/// pair. Deliberately an under-estimate of total VRAM: effect pass buffers,
/// video source textures, decoder pools, and camera buffers all sit on top of
/// it. The number exists to answer "is this scene getting heavy" rather than to
/// account for the card. Until residency windows land, an arrangement holds
/// every deck for the whole show, so this is the ceiling a long show runs
/// into. See /spec/arrangement.md § Deferred: Residency Windows.
fn estimated_vram(data: &UIData) -> u64 {
    let bytes_per_pixel = u64::from(
        crate::renderer::context::COLOR_PATH_FORMAT
            .block_copy_size(None)
            .unwrap_or(8),
    );
    let pairs = deck_count(data) as u64 + data.channels.len() as u64 + 1;
    pairs * 2 * u64::from(data.render_width) * u64::from(data.render_height) * bytes_per_pixel
}

fn ram_percent(data: &UIData) -> f32 {
    if data.ram_total == 0 {
        return 0.0;
    }
    data.ram_used as f32 / data.ram_total as f32 * 100.0
}

/// The full cluster, in the row it is drawn in — the top bar.
///
/// `actions` is unused today but kept in the signature: the popovers this opens
/// are shared with paths that emit commands, and threading it later would touch
/// every call site.
pub(super) fn render_monitoring_section(
    ui: &mut egui::Ui,
    data: &UIData,
    _actions: &mut UIActions,
) {
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;

        let fps_response = ui
            .add(
                egui::Label::new(
                    egui::RichText::new(fps_text(data.fps, data.target_fps))
                        .color(show_color(data))
                        .monospace()
                        .small(),
                )
                .sense(egui::Sense::click()),
            )
            .on_hover_text(match held_output(data) {
                Some((name, held)) => format!(
                    "'{name}': {}. {HELD_FRAMES}. Click for details",
                    held_text(held)
                ),
                None => "Click for render timing details".into(),
            });
        status_popover(&fps_response, |ui| {
            render_fps_popover(ui, data);
        });

        let gpu = data.gpu_utilization;
        let gpu_response = ui
            .add(
                egui::Label::new(
                    // Nida's own share, as Activity Monitor shows it; coloured
                    // by whether the show keeps up (`gpu_color`).
                    egui::RichText::new(format!("🖥 {:.0}%", data.nida_gpu.unwrap_or(gpu)))
                        .color(gpu_color(
                            gpu,
                            data.gpu_utilization_measured,
                            data.fps,
                            late_or_held(data),
                            data.target_fps,
                        ))
                        .monospace()
                        .small(),
                )
                .sense(egui::Sense::click()),
            )
            .on_hover_text(match (data.gpu_utilization_measured, data.nida_gpu) {
                (true, Some(nida)) => format!(
                    "Nida uses {nida:.0}% of the GPU, as Activity Monitor shows it; the whole GPU \
                     is {gpu:.0}% busy — every app and the screens. {GPU_NOT_A_LIMIT}. Click for \
                     details"
                ),
                (true, None) => format!(
                    "How busy the GPU is, as macOS reports it. {GPU_NOT_A_LIMIT}. Click for details"
                ),
                _ => "GPU load, estimated from the layers' costs — click for details".into(),
            });
        status_popover(&gpu_response, |ui| {
            render_gpu_popover(ui, data);
        });

        ui.label(
            egui::RichText::new(format!("CPU {:.0}%", data.cpu_usage))
                .color(load_color(data.cpu_usage))
                .monospace()
                .small(),
        );

        // Nida's own memory, as Activity Monitor shows it; coloured by how
        // full the whole Mac is.
        let mac = format!(
            "the Mac uses {:.1} of {:.0} GB",
            ram_gb(data.ram_used),
            ram_gb(data.ram_total)
        );
        ui.label(
            egui::RichText::new(match data.nida_ram {
                Some(nida) => format!("RAM {:.1}G", ram_gb(nida)),
                None => format!(
                    "RAM {:.1}/{:.0}G",
                    ram_gb(data.ram_used),
                    ram_gb(data.ram_total)
                ),
            })
            .color(load_color(ram_percent(data)))
            .monospace()
            .small(),
        )
        .on_hover_text(match data.nida_ram {
            Some(nida) => format!(
                "Nida uses {:.1} GB, as Activity Monitor's Memory column shows it; {mac}",
                ram_gb(nida)
            ),
            None => format!("Memory: {mac}"),
        });

        let decks = deck_count(data);
        ui.label(
            egui::RichText::new(format!(
                "{decks} decks ~{:.1}G",
                ram_gb(estimated_vram(data))
            ))
            .monospace()
            .small()
            .weak(),
        )
        .on_hover_text(format!(
            "{decks} decks across {} channels, holding at least {:.2} GB of {}x{} colour targets. \
             Effect buffers and video decoders sit on top of that. Decks stay resident for the \
             whole show, so a long arrangement pays this the entire time.",
            data.channels.len(),
            ram_gb(estimated_vram(data)),
            data.render_width,
            data.render_height,
        ));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fps_colour_is_inverted_relative_to_load() {
        assert_eq!(fps_color(60.0, 0), GOOD);
        assert_eq!(fps_color(45.0, 0), WARN);
        assert_eq!(fps_color(12.0, 0), BAD);

        assert_eq!(load_color(10.0), GOOD);
        assert_eq!(load_color(60.0), WARN);
        assert_eq!(load_color(95.0), BAD);
    }

    /// Against its target, the frame rate reads "50/50 FPS" and green: a
    /// fixed 55 called a perfect 50 a warning and a perfect 30 bad.
    /// The frame rate in the top bar is the show's own: at 60 of 60 it read
    /// green while the LED wall showed 52 of them (KJ's wall, 1 Dec 2026 —
    /// the GPU full, no frame of the show's late). An output's screen
    /// holding frames colours it, as late frames colour the GPU figure —
    /// and the GPU figure with it, when the GPU is busy enough to be why.
    #[test]
    fn the_frame_rate_is_coloured_by_an_output_holding_frames_too() {
        let mut data = UIData::test_fixture();
        (data.fps, data.target_fps, data.late_frames) = (60.0, 60, 0);
        assert_eq!(show_color(&data), GOOD);
        data.held_output = Some(("LED".into(), 9));
        assert_eq!(show_color(&data), WARN, "two a second");
        data.held_output = Some(("LED".into(), 40));
        assert_eq!(show_color(&data), BAD, "eight a second");
        assert_eq!(late_or_held(&data), 40, "what the GPU figure is coloured by");
        data.late_frames = 55;
        assert_eq!(late_or_held(&data), 55, "the more of the two");
        // One or two in five seconds are not said: two screens a hair apart
        // in rate hold one now and then, for good.
        data.late_frames = 0;
        data.held_output = Some(("LED".into(), 2));
        assert_eq!((show_color(&data), late_or_held(&data)), (GOOD, 0));
        assert_eq!(held_output(&data), None);
        // Never better than the show's own rate says.
        data.fps = 41.0;
        assert_eq!(show_color(&data), BAD);
        assert_eq!((worse(GOOD, WARN), worse(BAD, WARN), worse(WARN, WARN)), (WARN, BAD, WARN));
        // No run of spaces in what is said (a line of the text broken wrong).
        assert!(!HELD_FRAMES.contains("  "), "{HELD_FRAMES}");
    }

    /// A busy GPU is not a Mac at its limit: the GPU figure is green while
    /// the frames come on time, however busy; behind, it takes the frame
    /// rate's colour — but only with the GPU busy enough to be the cause.
    #[test]
    fn the_gpu_figure_is_coloured_by_whether_the_show_keeps_up() {
        assert_eq!(gpu_color(82.0, true, 60.0, 0, 60), GOOD, "busy, on time");
        assert_eq!(gpu_color(100.0, true, 59.0, 0, 60), GOOD, "flat out, on time");
        assert_eq!(gpu_color(82.0, true, 54.0, 0, 60), WARN, "busy, a little behind");
        assert_eq!(gpu_color(95.0, true, 41.0, 0, 60), BAD, "busy, well behind");
        assert_eq!(gpu_color(79.0, true, 41.0, 40, 60), GOOD, "behind, the GPU not busy");
        assert_eq!(gpu_color(100.0, true, 143.0, 0, 0), GOOD, "uncapped: meant to be flat out");
        assert_eq!(gpu_color(100.0, true, 20.0, 40, 0), GOOD, "uncapped");
        // A hitch now and then: the frame rate, a mean, still reads 59.
        assert_eq!(gpu_color(82.0, true, 59.2, 5, 60), WARN, "busy, a hitch a second");
        assert_eq!(gpu_color(82.0, true, 59.2, 15, 60), WARN, "busy, three a second");
        assert_eq!(gpu_color(82.0, true, 58.5, 16, 60), BAD, "busy, more than three a second");
        assert_eq!(gpu_color(82.0, true, 41.0, 3, 60), BAD, "the worse of the two");
        // Estimated from the layers' costs: a share of the frame's time.
        assert_eq!(gpu_color(60.0, false, 60.0, 0, 60), WARN, "estimated");
        assert_eq!(gpu_color(95.0, false, 60.0, 0, 60), BAD, "estimated");
    }

    #[test]
    fn the_frame_rate_is_judged_against_its_target() {
        assert_eq!(fps_text(50.0, 50), "50/50 FPS");
        assert_eq!(fps_text(143.4, 0), "143 FPS", "uncapped: no target");
        assert_eq!(fps_color(50.0, 50), GOOD);
        assert_eq!(fps_color(29.9, 30), GOOD);
        assert_eq!(fps_color(45.0, 50), WARN);
        assert_eq!(fps_color(30.0, 60), BAD);
    }

    /// A machine reporting no total memory must not divide by zero.
    #[test]
    fn ram_percent_survives_an_unknown_total() {
        let mut data = UIData::test_fixture();
        data.ram_total = 0;
        data.ram_used = 1024;
        assert_eq!(ram_percent(&data), 0.0);
    }

    /// The estimate has to move with the scene, or it is decoration.
    #[test]
    fn the_vram_estimate_grows_with_the_scene() {
        let mut data = UIData::test_fixture();
        data.render_width = 1920;
        data.render_height = 1080;
        let before = estimated_vram(&data);
        assert!(before > 0, "a scene with decks must estimate something");

        // A deck is a pair of 1080p Rgba16Float targets, about 33 MB. Anything
        // that costs less than that is counting the wrong thing.
        let per_deck = estimated_vram(&data) / (deck_count(&data) + data.channels.len() + 1) as u64;
        assert!(
            (30..40).contains(&(per_deck / (1024 * 1024))),
            "expected roughly 33 MB per deck at 1080p, got {} MB",
            per_deck / (1024 * 1024)
        );

        let decks_before = deck_count(&data);
        let deck = data.channels[0].decks[0].clone();
        data.channels[0].decks.push(deck);
        assert!(
            estimated_vram(&data) > before,
            "another deck must cost another pair of targets"
        );
        assert_eq!(deck_count(&data), decks_before + 1);
    }

    #[test]
    fn the_cluster_renders_in_a_row() {
        let data = UIData::test_fixture();
        let mut actions = UIActions::new();
        {
            let _harness = egui_kittest::Harness::new_ui(|ui| {
                ui.horizontal(|ui| render_monitoring_section(ui, &data, &mut actions));
            });
        }
        assert!(actions.commands.is_empty());
    }
}
