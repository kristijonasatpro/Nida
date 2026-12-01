//! Choices made in Nida's windows that outlast a run, for every show — kept
//! in `windows.json` in its settings folder. So far, where the Input
//! Settings window puts its controls, and the zoom the windows are at on
//! each kind of screen.
//!
//! The file is written whole, from what was read when Nida started and
//! what has been chosen since. What a newer Nida keeps in it that this one
//! knows nothing of is written back as it was read. Two Nidas running at
//! once each write what they hold: the last to write has the file.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// What has been chosen. A choice the file does not hold, or a damaged
/// file, gives the window's own default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowChoices {
    /// The Input Settings window's controls under its picture rather than
    /// beside it.
    pub settings_controls_below: bool,
}

/// The file: the choices, and beside them the zooms — the operator's, not a
/// window's to choose, so not among what the UI hands back.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Kept {
    #[serde(default)]
    settings_controls_below: bool,
    #[serde(
        default,
        deserialize_with = "zoom_if_any",
        skip_serializing_if = "Option::is_none"
    )]
    zoom: Option<f32>,
    #[serde(
        default,
        deserialize_with = "zooms_if_any",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    zooms: BTreeMap<String, f32>,
    /// What else the file holds — a newer Nida's choices: written back as
    /// read.
    #[serde(flatten)]
    other: serde_json::Map<String, serde_json::Value>,
}

/// The file's zoom when it is a number: anything else there is no zoom, and
/// does not take the choices beside it along as a damaged file would.
fn zoom_if_any<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Option<f32>, D::Error> {
    Ok(serde_json::Value::deserialize(from)?
        .as_f64()
        .map(|zoom| zoom as f32))
}

/// The file's zooms, one for each kind of screen: those that are zooms.
/// Anything else there is left out, as [`zoom_if_any`] leaves it.
fn zooms_if_any<'de, D: serde::Deserializer<'de>>(
    from: D,
) -> Result<BTreeMap<String, f32>, D::Error> {
    let kept = serde_json::Value::deserialize(from)?;
    let zooms = kept.as_object().into_iter().flatten();
    Ok(zooms
        .filter_map(|(screen, zoom)| Some((screen.clone(), usable_zoom(zoom.as_f64()? as f32)?)))
        .take(MAX_SCREENS)
        .collect())
}

/// The kind of screen a zoom is kept for: its size in pixels and how many
/// of them make a point — "3840x2160@1" a 4K screen as it is, "1920x1080@1"
/// a 1080p one, "3456x2234@2" a laptop's own. One zoom does not suit them
/// all: what makes the first readable is far too large on the second. By
/// kind, not by the screen itself: the next venue's 4K screen opens as the
/// last one was left. None for a screen that says nothing usable of itself.
pub fn screen_key(width: u32, height: u32, scale: f64) -> Option<String> {
    // To a hundredth: a scale is 1, 2, or a fraction like 1.5 elsewhere.
    let hundredths = (scale * 100.0).round();
    if width == 0 || height == 0 || !hundredths.is_finite() || hundredths < 1.0 {
        return None;
    }
    let scale = format!("{:.2}", hundredths / 100.0);
    let scale = scale.trim_end_matches('0').trim_end_matches('.');
    Some(format!("{width}x{height}@{scale}"))
}

/// The least and the most egui zooms to (its `gui_zoom`, which keeps them
/// to itself).
const ZOOM_RANGE: (f32, f32) = (0.2, 5.0);

/// The most kinds of screen a zoom is kept for, and the largest file read:
/// far more than anyone's screens. The file is written whole on the UI's
/// thread's time (the writing itself is the show's writer's), so it stays
/// small whatever was put into it by hand.
const MAX_SCREENS: usize = 64;
const MAX_FILE: u64 = 64 * 1024;

/// `zoom` as one the windows can be at: within egui's own range. None for
/// what is no zoom at all — zero, less, not a finite number.
fn usable_zoom(zoom: f32) -> Option<f32> {
    (zoom.is_finite() && zoom > 0.0).then(|| zoom.clamp(ZOOM_RANGE.0, ZOOM_RANGE.1))
}

/// `zoom` a step on — `by` a tenth up or down — as egui's own ⌘+ and ⌘−
/// step it: within its range, to a tenth.
pub fn zoom_stepped(zoom: f32, by: f32) -> f32 {
    let zoom = (zoom + by).clamp(ZOOM_RANGE.0, ZOOM_RANGE.1);
    (zoom * 10.0).round() / 10.0
}

/// The choices and the file they are kept in.
#[derive(Debug, Clone, Default)]
pub struct WindowChoiceStore {
    /// None: kept for this run only.
    path: Option<PathBuf>,
    /// What the file holds, with what has been chosen since. Its `zoom` is
    /// the one kept with no screen told, or before each kind of screen had
    /// its own: where a kind with none of its own starts. Its `zooms`, the
    /// one each kind of screen was left at (see [`screen_key`]).
    kept: Kept,
    /// The kind of screen the control window is on, once told: where a
    /// change of zoom is kept.
    screen: Option<String>,
    /// The zoom last taken from here or kept here — a frame at another is
    /// the operator's change; None: the one started at ([`Self::zoom`]).
    settled: Option<f32>,
    /// A zoom held here and not yet handed over to be written.
    unwritten: bool,
}

impl WindowChoiceStore {
    /// The choices in the user's file: `windows.json` in Nida's settings
    /// folder.
    pub fn open_default() -> Self {
        match dirs::config_dir() {
            Some(dir) => Self::open(dir.join("Nida").join("windows.json")),
            None => Self::default(),
        }
    }

    /// The choices kept at `path`, which changes are written to.
    pub fn open(path: PathBuf) -> Self {
        let mut kept = load(&path);
        kept.zoom = kept.zoom.and_then(usable_zoom);
        Self {
            path: Some(path),
            kept,
            ..Self::default()
        }
    }

    pub fn choices(&self) -> WindowChoices {
        WindowChoices {
            settings_controls_below: self.kept.settings_controls_below,
        }
    }

    /// The zoom to start at, the control window's screen not yet told: the
    /// one kept before each kind of screen had its own, else 1.
    pub fn zoom(&self) -> f32 {
        self.kept.zoom.unwrap_or(1.0)
    }

    /// The control window is on a screen of kind `screen` (see
    /// [`screen_key`]) — at start, or come onto it since: the zoom to take.
    /// That is the one that kind was left at; with none of its own, the
    /// one kept before each kind had its own; with neither, none — the
    /// zoom stays as it is. A zoom taken this way is written for the kind
    /// once it is changed there, not before. A screen that cannot be told
    /// leaves it on the one before. `at` is the zoom the windows are at as
    /// it comes: a change made on the screen before and not yet kept is
    /// that screen's, held as its own before this one's is taken.
    pub fn on_screen(&mut self, screen: Option<String>, at: f32) -> Option<f32> {
        let screen = screen?;
        if self.screen.as_ref() == Some(&screen) {
            return None;
        }
        self.hold(at);
        let start = self.kept.zooms.get(&screen).copied().or(self.kept.zoom);
        self.screen = Some(screen);
        if start.is_some() {
            self.settled = start;
        }
        start
    }

    /// Keep `choices`, writing the file when they change.
    ///
    /// # Errors
    ///
    /// When the file cannot be written: the choices hold for this run all
    /// the same.
    pub fn set(&mut self, choices: WindowChoices) -> Result<(), String> {
        self.set_with(choices, write_now)
    }

    /// As [`Self::set`], the file handed to `write` — the show's writer, so
    /// the outputs do not wait for the disk (see `persistence::writer`).
    ///
    /// # Errors
    ///
    /// When `write` says the file cannot be written: the choices hold for
    /// this run all the same, and are written with the next change.
    pub fn set_with(
        &mut self,
        choices: WindowChoices,
        write: impl FnOnce(&Path, String) -> Result<(), String>,
    ) -> Result<(), String> {
        if choices == self.choices() {
            return Ok(());
        }
        self.kept.settings_controls_below = choices.settings_controls_below;
        self.hand_over(write)
    }

    /// Keep the zoom the windows are at — for the kind of screen the
    /// control window is on, and no other — handing the file to `write` (as
    /// [`Self::set_with`]) when it is not the one last taken or kept: asked
    /// every frame, written when ⌘+ or ⌘− changed it. What is no zoom is
    /// not kept.
    ///
    /// # Errors
    ///
    /// When `write` says the file cannot be written: the zoom holds for
    /// this run all the same, and is not handed over again until one
    /// changes — with which it is written.
    pub fn set_zoom_with(
        &mut self,
        zoom: f32,
        write: impl FnOnce(&Path, String) -> Result<(), String>,
    ) -> Result<(), String> {
        self.hold(zoom);
        self.write_held_with(write)
    }

    /// The first half of [`Self::set_zoom_with`]: `zoom`, the one the
    /// windows are at, held as the screen's they are on — no screen told:
    /// as the one zoom — when it is not the one last taken or kept. Says
    /// whether it was such a change, to be written: ⌘+ held down is one
    /// each frame, and the file need not be written for each.
    pub fn hold(&mut self, zoom: f32) -> bool {
        let Some(zoom) = usable_zoom(zoom) else {
            return false;
        };
        if zoom.to_bits() == self.settled.unwrap_or_else(|| self.zoom()).to_bits() {
            return false;
        }
        self.settled = Some(zoom);
        match &self.screen {
            Some(screen) => {
                // One kind of screen more than is ever met: held for this
                // run, not kept.
                if self.kept.zooms.len() >= MAX_SCREENS && !self.kept.zooms.contains_key(screen) {
                    return false;
                }
                self.kept.zooms.insert(screen.clone(), zoom);
            }
            None => self.kept.zoom = Some(zoom),
        }
        self.unwritten = true;
        true
    }

    /// Whether a zoom is held that has not been handed over to be written.
    pub fn unwritten(&self) -> bool {
        self.unwritten
    }

    /// The second half of [`Self::set_zoom_with`]: the file handed to
    /// `write` when a zoom is held unwritten.
    ///
    /// # Errors
    ///
    /// As [`Self::set_zoom_with`].
    pub fn write_held_with(
        &mut self,
        write: impl FnOnce(&Path, String) -> Result<(), String>,
    ) -> Result<(), String> {
        if !self.unwritten {
            return Ok(());
        }
        self.hand_over(write)
    }

    /// The file as it is to be, handed to `write`; nothing, kept for this
    /// run only. The whole file: a zoom held unwritten goes with it, and is
    /// not handed over again for itself — nor when this could not be.
    fn hand_over(
        &mut self,
        write: impl FnOnce(&Path, String) -> Result<(), String>,
    ) -> Result<(), String> {
        self.unwritten = false;
        let Some(path) = &self.path else {
            return Ok(());
        };
        let failed = |e: serde_json::Error| format!("{}: {e}", not_kept(path));
        let too_large = |text: &str| u64::try_from(text.len()).unwrap_or(u64::MAX) > MAX_FILE;
        let mut text = serde_json::to_string_pretty(&self.kept).map_err(failed)?;
        if too_large(&text) {
            // What a newer Nida keeps here is large: written close, not
            // laid out for reading.
            text = serde_json::to_string(&self.kept).map_err(failed)?;
        }
        if too_large(&text) {
            // Never a file this Nida would not read back.
            return Err(format!(
                "{}: it would be {} bytes, more than Nida reads",
                not_kept(path),
                text.len()
            ));
        }
        write(path, text)
    }
}

/// Write the file now, on this thread: with no show to hold up for it — a
/// test, Nida with no engine.
///
/// # Errors
///
/// When the file cannot be made or written.
// By value: the shape `set_with` and `set_zoom_with` hand the file over in.
#[allow(clippy::needless_pass_by_value)]
pub fn write_now(path: &Path, text: String) -> Result<(), String> {
    store(path, &text).map_err(|e| format!("{}: {e:#}", not_kept(path)))
}

/// How a choice that could not be written to `path` is put to the
/// operator, before why.
pub fn not_kept(path: &Path) -> String {
    format!("Could not keep the window's choice in {}", path.display())
}

fn load(path: &Path) -> Kept {
    match std::fs::metadata(path) {
        Ok(file) if file.len() > MAX_FILE => {
            log::warn!(
                "The windows' choices {} are not read: {} bytes is no file of Nida's",
                path.display(),
                file.len()
            );
            return Kept::default();
        }
        _ => {}
    }
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Kept::default(),
        Err(e) => {
            log::warn!(
                "Could not read the windows' choices {}: {e}",
                path.display()
            );
            return Kept::default();
        }
    };
    serde_json::from_str(&text).unwrap_or_else(|e| {
        log::warn!("The windows' choices {} are damaged: {e}", path.display());
        Kept::default()
    })
}

fn store(path: &Path, text: &str) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    crate::persistence::atomic_write(path, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Handed to the show's writer, the file is what a save to it would
    /// write; the choice holds at once, and an unchanged choice writes
    /// nothing.
    #[test]
    fn a_choice_hands_its_file_to_be_written_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("windows.json");
        let mut store = WindowChoiceStore::open(path.clone());
        let below = WindowChoices {
            settings_controls_below: true,
        };
        let mut handed = Vec::new();
        store
            .set_with(below, |to, text| {
                handed.push((to.to_path_buf(), text));
                Ok(())
            })
            .unwrap();
        store
            .set_with(below, |_, _| panic!("unchanged, nothing to write"))
            .unwrap();
        assert_eq!(store.choices(), below);
        assert_eq!(handed.len(), 1);
        assert_eq!(handed[0].0, path);
        std::fs::write(&path, &handed[0].1).unwrap();
        assert_eq!(WindowChoiceStore::open(path).choices(), below);
    }

    /// Chosen in one run, there in the next; nothing chosen yet, or the file
    /// damaged, the window's own default.
    #[test]
    fn a_choice_is_there_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Nida").join("windows.json");
        assert_eq!(
            WindowChoiceStore::open(path.clone()).choices(),
            WindowChoices::default()
        );
        let mut store = WindowChoiceStore::open(path.clone());
        let below = WindowChoices {
            settings_controls_below: true,
        };
        store.set(below).unwrap();
        assert_eq!(WindowChoiceStore::open(path.clone()).choices(), below);
        std::fs::write(&path, "{ not json").unwrap();
        assert_eq!(
            WindowChoiceStore::open(path).choices(),
            WindowChoices::default()
        );
    }

    /// The zoom the windows are left at is there in the next run, beside
    /// the choice kept in the same file — whichever was kept last; a file
    /// from before there was a zoom gives 1, and keeps its choice.
    #[test]
    fn the_zoom_is_there_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Nida").join("windows.json");
        let below = WindowChoices {
            settings_controls_below: true,
        };
        let mut store = WindowChoiceStore::open(path.clone());
        assert_eq!(store.zoom(), 1.0, "none kept");
        store.set(below).unwrap();
        let before = std::fs::read_to_string(&path).unwrap();
        assert!(!before.contains("zoom"), "the file as it was: {before}");
        assert_eq!(WindowChoiceStore::open(path.clone()).zoom(), 1.0);

        store.set_zoom_with(1.2, write_now).unwrap();
        let mut next = WindowChoiceStore::open(path.clone());
        assert_eq!(next.zoom(), 1.2);
        assert_eq!(next.choices(), below, "the choice beside it kept");

        // And the other way about: a choice made keeps the zoom.
        next.set(WindowChoices::default()).unwrap();
        let mut last = WindowChoiceStore::open(path);
        assert_eq!(last.zoom(), 1.2, "the zoom beside it kept");
        assert_eq!(last.choices(), WindowChoices::default());

        // A zoom held, and a choice made before it is written: the file
        // goes once, with both — not again for the zoom.
        assert!(last.hold(1.4));
        assert!(last.unwritten());
        last.set(below).unwrap();
        assert!(!last.unwritten(), "gone with the choice");
        last.write_held_with(|_, _| panic!("written already"))
            .unwrap();
        let both = WindowChoiceStore::open(dir.path().join("Nida").join("windows.json"));
        assert_eq!((both.zoom(), both.choices()), (1.4, below));
    }

    /// Asked every frame, the file is handed over when the zoom is not the
    /// one kept, and then only: not for 1 when none is kept, not twice for
    /// the same, not for what is no zoom — which leaves the one kept.
    #[test]
    fn the_zoom_is_written_when_it_changes_and_then_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("windows.json");
        let mut store = WindowChoiceStore::open(path.clone());
        let unchanged = |_: &Path, _: String| -> Result<(), String> { panic!("nothing to write") };
        store.set_zoom_with(1.0, unchanged).unwrap();
        let mut handed = Vec::new();
        store
            .set_zoom_with(1.5, |to, _| {
                handed.push(to.to_path_buf());
                Ok(())
            })
            .unwrap();
        assert_eq!(handed, vec![path.clone()]);
        assert_eq!(store.zoom(), 1.5, "held at once");
        for same_or_none in [1.5, 0.0, -1.5, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            store.set_zoom_with(same_or_none, unchanged).unwrap();
            assert_eq!(store.zoom(), 1.5, "after {same_or_none}");
        }
        // Back to 1 (⌘0) is a change like any other.
        store.set_zoom_with(1.0, write_now).unwrap();
        assert_eq!(WindowChoiceStore::open(path.clone()).zoom(), 1.0);

        // A write that fails: said, and not tried again every frame.
        assert_eq!(
            store.set_zoom_with(2.0, |_, _| Err("disk full".into())),
            Err("disk full".to_string())
        );
        store.set_zoom_with(2.0, unchanged).unwrap();
        assert_eq!(store.zoom(), 2.0, "holds for this run all the same");
        assert_eq!(WindowChoiceStore::open(path).zoom(), 1.0, "precondition");

        // Kept for this run only (a test's runner): nothing written.
        let mut unkept = WindowChoiceStore::default();
        unkept.set_zoom_with(1.5, unchanged).unwrap();
        assert_eq!(unkept.zoom(), 1.5);
    }

    /// A zoom in the file is held to what egui zooms to; what is no zoom
    /// there — zero, less, too large to be a number, not a number — is 1,
    /// and the choice beside it is still read.
    #[test]
    fn a_zoom_in_the_file_is_held_to_what_egui_takes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("windows.json");
        for (zoom, opens_at) in [
            ("1.3", 1.3),
            ("0.05", 0.2),
            ("9", 5.0),
            ("0", 1.0),
            ("-2", 1.0),
            ("1e60", 1.0),
            ("null", 1.0),
            ("\"big\"", 1.0),
            ("\"NaN\"", 1.0),
            ("[2]", 1.0),
        ] {
            let text = format!("{{\"zoom\": {zoom}, \"settings_controls_below\": true}}");
            std::fs::write(&path, text).unwrap();
            let store = WindowChoiceStore::open(path.clone());
            assert_eq!(store.zoom(), opens_at, "zoom {zoom}");
            assert!(store.choices().settings_controls_below, "zoom {zoom}");
        }
        // Not JSON at all (a bare NaN): the damaged file's defaults.
        std::fs::write(&path, "{\"zoom\": NaN, \"settings_controls_below\": true}").unwrap();
        let store = WindowChoiceStore::open(path);
        assert_eq!(store.zoom(), 1.0);
        assert_eq!(store.choices(), WindowChoices::default());
    }

    /// Each zoom egui's keys step to comes back from the file as it went
    /// in — a screen's own, or the one kept with no screen told: a run
    /// that changes nothing writes nothing.
    #[test]
    fn every_step_of_the_zoom_comes_back_the_same() {
        let dir = tempfile::tempdir().unwrap();
        for screen in [None, Some(BIG)] {
            let path = dir.path().join(screen.unwrap_or("none")).join("windows.json");
            let mut store = WindowChoiceStore::open(path.clone());
            store.on_screen(screen.map(str::to_owned), 1.0);
            for tenths in 2_u8..=50 {
                let zoom = f32::from(tenths) / 10.0;
                store.set_zoom_with(zoom, write_now).unwrap();
                let mut next = WindowChoiceStore::open(path.clone());
                let back = match screen {
                    Some(screen) => on(&mut next, screen, 1.0).expect("its own"),
                    None => next.zoom(),
                };
                assert_eq!(back.to_bits(), zoom.to_bits(), "{zoom} on {screen:?}");
                next.set_zoom_with(zoom, |_, _| panic!("unchanged: {zoom}"))
                    .unwrap();
            }
        }
    }

    /// The range kept here, and the steps ⌘+ and ⌘− take in it, are egui's
    /// own, which it does not share: its keys held down end at its ends,
    /// by its steps.
    #[test]
    fn the_zooms_range_and_steps_are_eguis() {
        let ctx = egui::Context::default();
        let ends_at = |step: fn(&egui::Context), by: f32| {
            for _ in 0..60 {
                let ours = zoom_stepped(ctx.zoom_factor(), by);
                step(&ctx);
                // Taken up as the next frame starts.
                ctx.run_ui(egui::RawInput::default(), |_| {})
                    .textures_delta
                    .clear();
                assert_eq!(ctx.zoom_factor().to_bits(), ours.to_bits(), "a step {by}");
            }
            ctx.zoom_factor()
        };
        assert_eq!(ends_at(egui::gui_zoom::zoom_out, -0.1), ZOOM_RANGE.0);
        assert_eq!(ends_at(egui::gui_zoom::zoom_in, 0.1), ZOOM_RANGE.1);
    }

    const BIG: &str = "3840x2160@1";
    const SMALL: &str = "1920x1080@1";

    /// The control window come onto a screen of kind `screen`, the windows
    /// at the zoom `at`.
    fn on(store: &mut WindowChoiceStore, screen: &str, at: f32) -> Option<f32> {
        store.on_screen(Some(screen.to_owned()), at)
    }

    /// The file, as JSON.
    fn file(path: &Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// A kind of screen is its size in pixels and its scale: a 4K screen is
    /// not a 1080p one, nor the same screen made to look like one; a
    /// screen that says nothing usable of itself is no kind.
    #[test]
    fn a_kind_of_screen_is_its_pixels_and_its_scale() {
        for (width, height, scale, kind) in [
            (3840, 2160, 1.0, BIG),
            (1920, 1080, 1.0, SMALL),
            (3456, 2234, 2.0, "3456x2234@2"),
            (3840, 2160, 2.0, "3840x2160@2"),
            (2560, 1440, 1.5, "2560x1440@1.5"),
            (2560, 1440, 1.25, "2560x1440@1.25"),
            (1920, 1200, 4.0 / 3.0, "1920x1200@1.33"),
            (1920, 1080, 10.0, "1920x1080@10"),
        ] {
            assert_eq!(screen_key(width, height, scale).as_deref(), Some(kind));
        }
        for (width, height, scale) in [
            (0, 1080, 1.0),
            (1920, 0, 1.0),
            (1920, 1080, 0.0),
            (1920, 1080, 0.001),
            (1920, 1080, -1.0),
            (1920, 1080, f64::NAN),
            (1920, 1080, f64::INFINITY),
        ] {
            assert_eq!(
                screen_key(width, height, scale),
                None,
                "{width}x{height}@{scale}"
            );
        }
    }

    /// Each kind of screen keeps its own zoom. One with none of its own
    /// keeps the zoom the windows are at, unwritten until it is changed
    /// there; a change on one screen leaves the other's alone; both are
    /// there after a restart.
    #[test]
    fn each_kind_of_screen_keeps_its_own_zoom() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Nida").join("windows.json");
        let mut store = WindowChoiceStore::open(path.clone());
        let unchanged = |_: &Path, _: String| -> Result<(), String> { panic!("nothing to write") };
        assert_eq!(on(&mut store, BIG, 1.0), None, "none of its own yet");
        store.set_zoom_with(1.0, unchanged).unwrap();
        store.set_zoom_with(1.6, write_now).unwrap();

        assert_eq!(on(&mut store, SMALL, 1.6), None, "none of its own: as it is");
        store.set_zoom_with(1.6, unchanged).unwrap();
        // ⌘0 there: 1 is kept as its own like any other.
        store.set_zoom_with(1.0, write_now).unwrap();
        assert_eq!(on(&mut store, BIG, 1.0), Some(1.6), "back: its own");
        assert_eq!(on(&mut store, BIG, 1.6), None, "still on it: nothing to take");
        store.set_zoom_with(1.6, unchanged).unwrap();
        assert_eq!(on(&mut store, SMALL, 1.6), Some(1.0));

        let expected = serde_json::json!({
            "settings_controls_below": false,
            "zooms": { BIG: 1.6, SMALL: 1.0 },
        });
        assert_eq!(file(&path), expected);

        let mut next = WindowChoiceStore::open(path);
        assert_eq!(next.zoom(), 1.0, "none kept for no screen");
        assert_eq!(on(&mut next, SMALL, 1.0), Some(1.0));
        assert_eq!(on(&mut next, BIG, 1.0), Some(1.6));
        next.set_zoom_with(1.6, unchanged).unwrap();
    }

    /// A zoom changed on one screen and not yet kept — the frame after it
    /// not drawn, the engine late — is that screen's still when the control
    /// window comes onto another: not the other's, which keeps its own, or
    /// the zoom unwritten when it has none.
    #[test]
    fn a_zoom_changed_on_a_screen_is_that_screens_though_not_yet_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("windows.json");
        let mut store = WindowChoiceStore::open(path.clone());
        assert_eq!(on(&mut store, BIG, 1.0), None);
        // ⌘+ on the big screen, then onto the small one before a frame.
        assert_eq!(on(&mut store, SMALL, 1.1), None, "none of its own: as it is");
        assert!(!path.exists(), "held, not written here");
        store.set_zoom_with(1.1, write_now).unwrap();
        assert_eq!(file(&path)["zooms"], serde_json::json!({ BIG: 1.1 }));

        // And onto one with a zoom of its own.
        store.set_zoom_with(1.0, write_now).unwrap();
        assert_eq!(on(&mut store, BIG, 1.0), Some(1.1));
        assert_eq!(on(&mut store, SMALL, 1.2), Some(1.0), "⌘+ on the big one first");
        store.set_zoom_with(1.0, write_now).unwrap();
        assert_eq!(
            file(&path)["zooms"],
            serde_json::json!({ BIG: 1.2, SMALL: 1.0 })
        );
    }

    /// A file from before each kind of screen had its own zoom: its one
    /// zoom is where a screen with none of its own starts — unwritten until
    /// changed there — and stays in the file for the next such screen.
    #[test]
    fn the_zoom_from_before_is_where_a_screen_with_none_starts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("windows.json");
        let before = "{\"zoom\": 1.3, \"settings_controls_below\": true}";
        std::fs::write(&path, before).unwrap();
        let mut store = WindowChoiceStore::open(path.clone());
        assert_eq!(store.zoom(), 1.3);
        assert_eq!(on(&mut store, BIG, 1.3), Some(1.3), "none of its own: the one before");
        store
            .set_zoom_with(1.3, |_, _| panic!("unchanged there"))
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);

        // ⌘0 there: its own from now on, the 1.3 still the next screen's.
        store.set_zoom_with(1.0, write_now).unwrap();
        let mut next = WindowChoiceStore::open(path);
        assert_eq!(next.zoom(), 1.3, "where a screen not met yet starts");
        assert!(next.choices().settings_controls_below);
        assert_eq!(on(&mut next, SMALL, 1.3), Some(1.3));
        assert_eq!(on(&mut next, BIG, 1.3), Some(1.0));
    }

    /// Onto a screen with no zoom of its own from one that has: the zoom
    /// from before each kind had its own, when there is one — not the zoom
    /// of the screen come from. Unwritten until changed there.
    #[test]
    fn a_screen_with_none_takes_the_zoom_from_before_not_the_last_screens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("windows.json");
        let before = "{\"zoom\": 1.3, \"zooms\": {\"3840x2160@1\": 1.6}}";
        std::fs::write(&path, before).unwrap();
        let mut store = WindowChoiceStore::open(path.clone());
        assert_eq!(on(&mut store, BIG, 1.3), Some(1.6));
        assert_eq!(on(&mut store, SMALL, 1.6), Some(1.3));
        store
            .set_zoom_with(1.3, |_, _| panic!("unchanged there"))
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        // With none from before either, it stays as it is.
        std::fs::write(&path, "{\"zooms\": {\"3840x2160@1\": 1.6}}").unwrap();
        let mut store = WindowChoiceStore::open(path);
        assert_eq!(on(&mut store, BIG, 1.0), Some(1.6));
        assert_eq!(on(&mut store, SMALL, 1.6), None);
    }

    /// A screen that cannot be told leaves the zoom with the screen before
    /// it: a change is that screen's still.
    #[test]
    fn a_screen_that_cannot_be_told_leaves_it_on_the_one_before() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("windows.json");
        let mut store = WindowChoiceStore::open(path.clone());
        assert_eq!(on(&mut store, BIG, 1.0), None);
        store.set_zoom_with(1.6, write_now).unwrap();
        assert_eq!(store.on_screen(None, 1.6), None);
        store.set_zoom_with(1.7, write_now).unwrap();
        let mut next = WindowChoiceStore::open(path);
        assert_eq!(next.zoom(), 1.0, "not kept as no screen's");
        assert_eq!(on(&mut next, BIG, 1.0), Some(1.7));
    }

    /// What is no zoom among the screens' in the file is left out — as is
    /// a list of them that is none — and the rest is read, held to what
    /// egui takes.
    #[test]
    fn what_is_no_zoom_among_the_screens_is_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("windows.json");
        let open = |zooms: &str| {
            let text = format!(
                "{{\"zoom\": 1.3, \"zooms\": {zooms}, \"settings_controls_below\": true}}"
            );
            std::fs::write(&path, text).unwrap();
            let store = WindowChoiceStore::open(path.clone());
            assert_eq!(store.zoom(), 1.3, "zooms {zooms}");
            assert!(store.choices().settings_controls_below, "zooms {zooms}");
            store
        };
        let mut store = open(
            "{\"a\": 1.2, \"b\": 0, \"c\": -1, \"d\": \"big\", \"e\": null, \
             \"f\": 9, \"g\": 0.05, \"h\": [1], \"i\": 1e60}",
        );
        // Left out, a screen has none of its own: the 1.3 from before.
        let mut at = 1.3;
        for (screen, starts_at) in [
            ("a", 1.2),
            ("b", 1.3),
            ("c", 1.3),
            ("d", 1.3),
            ("e", 1.3),
            ("f", 5.0),
            ("g", 0.2),
            ("h", 1.3),
            ("i", 1.3),
        ] {
            assert_eq!(on(&mut store, screen, at), Some(starts_at), "screen {screen}");
            at = starts_at;
        }
        for none in ["[1.5]", "\"1.5\"", "2", "null"] {
            assert_eq!(on(&mut open(none), BIG, 1.3), Some(1.3), "zooms {none}");
        }
    }

    /// What a newer Nida keeps in the file that this one knows nothing of
    /// is there still after this one writes. What another Nida running has
    /// changed since this one read the file is written over: the last to
    /// write has the file. A file gone or damaged is written whole from
    /// what is held here; one far too large to be Nida's is not read.
    #[test]
    fn what_is_not_known_here_is_left_in_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("windows.json");
        let theirs = |text: serde_json::Value| std::fs::write(&path, text.to_string()).unwrap();
        theirs(serde_json::json!({
            "settings_controls_below": true,
            "zooms": { "a": 1.2 },
            "theme": "dark",
            "later": { "list": [1, 2], "on": true },
        }));
        let mut store = WindowChoiceStore::open(path.clone());
        assert_eq!(on(&mut store, "c", 1.0), None);
        store.set_zoom_with(1.6, write_now).unwrap();
        let ours = serde_json::json!({
            "settings_controls_below": true,
            "zooms": { "a": 1.2, "c": 1.6 },
            "theme": "dark",
            "later": { "list": [1, 2], "on": true },
        });
        assert_eq!(file(&path), ours, "what is not known here, as it was");
        store.set(WindowChoices::default()).unwrap();
        assert_eq!(file(&path)["theme"], "dark", "and after a choice");
        assert_eq!(file(&path)["zooms"], ours["zooms"]);
        store
            .set(WindowChoices {
                settings_controls_below: true,
            })
            .unwrap();

        // Another Nida, meanwhile: written over by the next change here.
        theirs(serde_json::json!({ "zooms": { "b": 1.4 }, "newer": 7 }));
        store.set_zoom_with(1.7, write_now).unwrap();
        let mut ours = ours;
        ours["zooms"]["c"] = serde_json::json!(1.7);
        assert_eq!(file(&path), ours);

        for gone in [None, Some("{ not json"), Some("[1, 2]")] {
            match gone {
                Some(damaged) => std::fs::write(&path, damaged).unwrap(),
                None => std::fs::remove_file(&path).unwrap(),
            }
            store.set_zoom_with(1.8, write_now).unwrap();
            store.set_zoom_with(1.7, write_now).unwrap();
            assert_eq!(file(&path), ours, "after {gone:?}");
        }

        // Far too large: not read, and none of it kept.
        let large = "x".repeat(70 * 1024);
        theirs(serde_json::json!({ "zoom": 2.0, "settings_controls_below": true, "pad": large }));
        let store = WindowChoiceStore::open(path.clone());
        assert_eq!(store.zoom(), 1.0);
        assert_eq!(store.choices(), WindowChoices::default());
        // Just under: read.
        let fits = "x".repeat(60 * 1024);
        theirs(serde_json::json!({ "zoom": 2.0, "pad": fits }));
        assert_eq!(WindowChoiceStore::open(path).zoom(), 2.0);
    }

    /// Nida never writes a file it would not read back. What a newer Nida
    /// keeps in it can be large, and larger laid out for reading: such a
    /// file is written close; one too large even so is not written, said,
    /// and left as it was.
    #[test]
    fn a_file_nida_would_not_read_back_is_not_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("windows.json");
        // 20 KiB as it is; laid out a number to a line, over the 64.
        let zeros = vec![0; 10_000];
        std::fs::write(&path, serde_json::json!({ "later": zeros }).to_string()).unwrap();
        let mut store = WindowChoiceStore::open(path.clone());
        assert_eq!(on(&mut store, BIG, 1.0), None);
        store.set_zoom_with(1.5, write_now).unwrap();
        let written = std::fs::metadata(&path).unwrap().len();
        assert!(written < MAX_FILE, "written close: {written} bytes");
        let mut next = WindowChoiceStore::open(path.clone());
        assert_eq!(on(&mut next, BIG, 1.0), Some(1.5), "and read back");
        assert_eq!(file(&path)["later"].as_array().unwrap().len(), 10_000);

        // Just under what is read as it is: a zoom more would put it over.
        let pad = "x".repeat(usize::try_from(MAX_FILE).unwrap() - 20);
        let before = serde_json::json!({ "pad": pad }).to_string();
        std::fs::write(&path, &before).unwrap();
        let mut store = WindowChoiceStore::open(path.clone());
        assert_eq!(on(&mut store, BIG, 1.0), None);
        let not_written = store.set_zoom_with(1.5, |_, _| panic!("not handed over"));
        assert!(not_written.unwrap_err().contains("more than Nida reads"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        assert_eq!(on(&mut store, SMALL, 1.5), None, "held for this run all the same");
    }

    /// No more kinds of screen are kept than anyone meets: one more is
    /// held for the run, the file left as it is.
    #[test]
    fn no_more_screens_are_kept_than_anyone_meets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("windows.json");
        let mut store = WindowChoiceStore::open(path.clone());
        let mut at = 1.0;
        for n in 0..MAX_SCREENS {
            assert_eq!(on(&mut store, &format!("{n}x1@1"), at), None);
            at = if n % 2 == 0 { 1.5 } else { 1.4 };
            store.set_zoom_with(at, write_now).unwrap();
        }
        let kept = file(&path)["zooms"].as_object().unwrap().len();
        assert_eq!(kept, MAX_SCREENS);
        let before = std::fs::read_to_string(&path).unwrap();
        assert_eq!(on(&mut store, "one more", at), None);
        store
            .set_zoom_with(2.0, |_, _| panic!("not kept: nothing to write"))
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        // One already kept is still kept as it changes.
        assert_eq!(on(&mut store, "0x1@1", 2.0), Some(1.5));
        store.set_zoom_with(1.7, write_now).unwrap();
        assert_eq!(file(&path)["zooms"]["0x1@1"], serde_json::json!(1.7));
        // And a file that holds more than that many is read to that many.
        let many: serde_json::Map<String, serde_json::Value> =
            (0..200).map(|n| (format!("{n:03}"), serde_json::json!(1.5))).collect();
        std::fs::write(&path, serde_json::json!({ "zooms": many }).to_string()).unwrap();
        let mut store = WindowChoiceStore::open(path);
        assert_eq!(on(&mut store, "000", 1.0), Some(1.5));
        assert_eq!(on(&mut store, "199", 1.5), None, "past the last read");
    }

    /// A change that could not be handed over is written with the next one
    /// that is: a screen's zoom with another's.
    #[test]
    fn a_change_not_handed_over_goes_with_the_next() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("windows.json");
        std::fs::write(&path, "{}").unwrap();
        let mut store = WindowChoiceStore::open(path.clone());
        assert_eq!(on(&mut store, BIG, 1.0), None);
        store
            .set_zoom_with(1.6, |_, _| Err("no thread".into()))
            .unwrap_err();
        store
            .set_zoom_with(1.6, |_, _| panic!("not tried again every frame"))
            .unwrap();
        assert_eq!(on(&mut store, SMALL, 1.6), None);
        store.set_zoom_with(1.2, write_now).unwrap();
        assert_eq!(
            file(&path),
            serde_json::json!({
                "settings_controls_below": false,
                "zooms": { BIG: 1.6, SMALL: 1.2 },
            })
        );
    }
}
