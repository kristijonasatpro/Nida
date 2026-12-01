//! Screen layouts: which panels the control window shows, and where.
//!
//! Everything below the top bar is a dock of panels. Three layouts come built
//! in — **Classic** (Varda's own), **Broadcast** (Preview and Program on top,
//! the inputs below) and **VJ** (layers as rows, the output top right, the
//! browser bottom right) — and the operator can drag any panel anywhere,
//! resize the dividers, then save the arrangement under a name.
//!
//! Saved layouts belong to the operator rather than to a show, so they live in
//! one file for the user ([`saved_layouts_path`]) and are there for the next
//! workspace too. The arrangement in use is kept with the workspace, in
//! `stage.json`.

use std::path::{Path, PathBuf};

use egui_dock::{DockState, Node, NodeIndex, Surface, Tree};
use serde::{Deserialize, Serialize};

/// A panel of the control window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Pane {
    /// Generators, effects, files, cameras, streams: what decks are made from.
    Library,
    /// The channels side by side, their decks stacked in each (Classic).
    Channels,
    /// The channels as rows, their decks across, as layers and clips (VJ).
    Layers,
    /// One tile per channel, taken to Main from the tile (Broadcast).
    Inputs,
    /// Preview, the take buttons, and Program side by side — Broadcast's top half.
    Monitors,
    /// The Main output picture.
    Output,
    /// The buses and their Preview / Program.
    Switcher,
    /// The rundown: the show's steps in order, each taken with one press.
    Rundown,
    /// The Presentations panel: a Slides input's talks in running order,
    /// each started with one press.
    Presentations,
    /// Every lower third in the show: its names, each shown in one press,
    /// Show/Hide/Next, and its look.
    LowerThirds,
    /// The audio mixer.
    Audio,
    /// Whatever is selected: a deck's settings, a channel's or the master's
    /// effects.
    Details,
    /// Tonemap, modulation, MIDI, stage layout and outputs.
    Setup,
    /// A timer's controls — start, pause, reset, its length — by its
    /// panel number (see [`crate::engine::value::timer::panel_of`]). One
    /// per timer, opened from the timer.
    Timer(u64),
}

impl Pane {
    pub const ALL: [Self; 13] = [
        Self::Library,
        Self::Channels,
        Self::Layers,
        Self::Inputs,
        Self::Monitors,
        Self::Output,
        Self::Switcher,
        Self::Rundown,
        Self::Presentations,
        Self::LowerThirds,
        Self::Audio,
        Self::Details,
        Self::Setup,
    ];

    /// The name on the panel's tab.
    pub fn title(self) -> &'static str {
        match self {
            Self::Library => "Library",
            Self::Channels => "Channels",
            Self::Layers => "Layers",
            Self::Inputs => "Inputs",
            Self::Monitors => "Preview / Program",
            Self::Output => "Main Output",
            Self::Switcher => "Switcher",
            Self::Rundown => "Rundown",
            Self::Presentations => "Presentations",
            Self::LowerThirds => "Lower thirds",
            Self::Audio => "Audio Mixer",
            Self::Details => "Properties",
            Self::Setup => "Setup",
            // Named after its timer where the timer is known (see `dock`).
            Self::Timer(_) => "Timer",
        }
    }

    /// One line on what the panel is, for the Panels menu.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Library => "Generators, effects, cameras, streams — drag them into a channel",
            Self::Channels => "Channels side by side, decks stacked in each (Classic)",
            Self::Layers => "Channels as rows, decks across, top layer on top (VJ)",
            Self::Inputs => "A tile per channel with Cut and Fade on it (Broadcast)",
            Self::Monitors => "Preview and Program with the take buttons between (Broadcast)",
            Self::Output => "The Main output picture",
            Self::Switcher => "Buses: what each screen shows, Cut and Auto",
            Self::Rundown => "The show in order: steps taken with one press, and GO",
            Self::Presentations => {
                "The talks in running order — PowerPoint, PDF, web, clips — each started with \
                 one press"
            }
            Self::LowerThirds => {
                "Every lower third: its names, each shown in one press, Show, Hide and Next"
            }
            Self::Audio => "Audio mixer: faders, meters, monitoring",
            Self::Details => "Settings of whatever is selected",
            Self::Setup => "Tonemap, modulation, MIDI, stage layout, outputs",
            Self::Timer(_) => "A timer's start, pause, reset and length",
        }
    }

    /// The panels that show the channels and their decks.
    pub fn is_desk(self) -> bool {
        matches!(self, Self::Channels | Self::Layers | Self::Inputs)
    }

    /// Whether the panel can be in a window of its own — on another screen,
    /// say. Not those things are dragged into or out of (decks, effects,
    /// the Library's): a drag reaches no further than its own window.
    pub fn can_have_window(self) -> bool {
        matches!(
            self,
            Self::Monitors
                | Self::Output
                | Self::Switcher
                | Self::Rundown
                | Self::Presentations
                | Self::LowerThirds
                | Self::Audio
                | Self::Timer(_)
        )
    }
}

/// A layout that comes with Varda.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Builtin {
    Classic,
    Broadcast,
    Vj,
}

impl Builtin {
    pub const ALL: [Self; 3] = [Self::Classic, Self::Broadcast, Self::Vj];

    pub fn name(self) -> &'static str {
        match self {
            Self::Classic => "Classic",
            Self::Broadcast => "Broadcast",
            Self::Vj => "VJ",
        }
    }

    /// The name it had before, which shows and saved layouts written then
    /// still give: Broadcast was "vMix" and VJ "Resolume", after the programs
    /// they are laid out like.
    fn former_name(self) -> Option<&'static str> {
        match self {
            Self::Classic => None,
            Self::Broadcast => Some("vMix"),
            Self::Vj => Some("Resolume"),
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            Self::Classic => "Library left, channel columns, Main Output and switcher right",
            Self::Broadcast => "Preview and Program on top, input tiles below, audio beside them",
            Self::Vj => "Layers as rows with the output top right, properties and browser below",
        }
    }

    /// The built-in called `name` in a layout written before Broadcast and
    /// VJ were built-ins (naming 0): Classic, vMix or Resolume. A "Broadcast"
    /// or "VJ" then was a layout the operator saved.
    fn named_before(name: &str) -> Option<Self> {
        let name = name.trim();
        Self::ALL.into_iter().find(|b| {
            b.former_name()
                .unwrap_or(b.name())
                .eq_ignore_ascii_case(name)
        })
    }

    /// The built-in called `name`, ignoring case — by its name or the one it
    /// had before.
    pub fn named(name: &str) -> Option<Self> {
        let name = name.trim();
        Self::ALL.into_iter().find(|b| {
            b.name().eq_ignore_ascii_case(name)
                || b.former_name()
                    .is_some_and(|former| former.eq_ignore_ascii_case(name))
        })
    }

    /// The arrangement. Every split is made as `split_right` / `split_below`,
    /// whose fraction is the share of the part left or above.
    pub fn dock(self) -> DockState<Pane> {
        match self {
            Self::Classic => {
                let mut dock = DockState::new(vec![Pane::Library]);
                let tree = dock.main_surface_mut();
                let [_, rest] = tree.split_right(NodeIndex::root(), 0.13, vec![Pane::Channels]);
                let [center, right] = tree.split_right(rest, 0.8, vec![Pane::Output]);
                tree.split_below(center, 0.78, vec![Pane::Details]);
                // The switcher and the audio mixer both in view, as they were
                // stacked in the old right panel; setup behind the mixer.
                let [_, tools] = tree.split_below(
                    right,
                    0.3,
                    vec![Pane::Switcher, Pane::Rundown, Pane::Presentations],
                );
                tree.split_below(tools, 0.55, vec![Pane::Audio, Pane::Setup]);
                dock
            }
            Self::Broadcast => {
                let mut dock = DockState::new(vec![Pane::Monitors]);
                let tree = dock.main_surface_mut();
                let [_, below] = tree.split_below(NodeIndex::root(), 0.46, vec![Pane::Inputs]);
                tree.split_right(
                    below,
                    0.7,
                    vec![
                        Pane::Audio,
                        Pane::Switcher,
                        Pane::Rundown,
                        Pane::Presentations,
                        Pane::Details,
                        Pane::Library,
                        Pane::Setup,
                    ],
                );
                dock
            }
            Self::Vj => {
                let mut dock = DockState::new(vec![Pane::Layers]);
                let tree = dock.main_surface_mut();
                let [top, bottom] = tree.split_below(NodeIndex::root(), 0.58, vec![Pane::Details]);
                tree.split_right(top, 0.68, vec![Pane::Output]);
                tree.split_right(
                    bottom,
                    0.62,
                    vec![
                        Pane::Library,
                        Pane::Switcher,
                        Pane::Rundown,
                        Pane::Presentations,
                        Pane::Audio,
                        Pane::Setup,
                    ],
                );
                dock
            }
        }
    }
}

/// The arrangement in use, kept with the workspace.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScreenLayout {
    /// The layout last chosen or saved — a built-in's name or a saved one's —
    /// which the arrangement may since have been changed from.
    pub name: String,
    #[serde(with = "portable_dock")]
    pub dock: DockState<Pane>,
    /// Panels can't be dragged or closed, so a show can't knock them about.
    #[serde(default)]
    pub locked: bool,
    /// The built-ins' names `name` was written under: 0 in a show from before
    /// Broadcast and VJ were built-ins (a "Broadcast" then was the operator's
    /// own), [`NAMING`] since.
    #[serde(default)]
    pub naming: u32,
    /// Panels in windows of their own — on another screen, say — in the
    /// order they were opened. A layout chosen, or reset to, puts in windows
    /// the panels it has in them — a saved one, where they were; a built-in
    /// none — and the others back in the dock.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<PaneWindow>,
}

/// A panel in a window of its own rather than in the dock: closing the
/// window puts it back.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct PaneWindow {
    pub pane: Pane,
    /// Where the window was last, in points of the screens' space: its
    /// frame's top-left corner, and the size inside it. None till it has
    /// been on screen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rect: Option<[f32; 4]>,
    /// The zoom `rect`'s points are at. The windows' zoom is each kind of
    /// screen's own (see `window_choices`), and the same place is other
    /// points at another: read at the zoom it was kept at, a window opens
    /// where and as large as it was. None in a layout from before it was
    /// kept: the zoom it is read at, as it always was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zoom: Option<f32>,
    /// A layout chosen, or reset to, wants the window put at `rect` — open
    /// already, it is moved there. Asked, not kept: not saved, and not part
    /// of the layout's sameness.
    #[serde(skip)]
    pub place: bool,
}

impl PartialEq for PaneWindow {
    fn eq(&self, other: &Self) -> bool {
        self.pane == other.pane && self.rect == other.rect && self.zoom == other.zoom
    }
}

/// The zooms the windows can be at: egui's own range.
const ZOOMS: std::ops::RangeInclusive<f32> = 0.2..=5.0;

impl PaneWindow {
    /// Where the window was last (see `rect`), in points at `zoom` — the
    /// one the windows are at now.
    pub fn rect_at(&self, zoom: f32) -> Option<[f32; 4]> {
        let rect = self.rect?;
        // Kept at a zoom the windows can be at: anything else beside the
        // place — a saved layout edited by hand, which is not looked over
        // as a show's is — is none kept, and the place is as it reads.
        let kept = self.zoom.filter(|kept| ZOOMS.contains(kept));
        let at = match kept {
            Some(kept) if zoom.is_finite() && zoom > 0.0 && kept.to_bits() != zoom.to_bits() => {
                rect.map(|v| v * kept / zoom)
            }
            _ => rect,
        };
        Some(if at.iter().all(|v| v.is_finite()) { at } else { rect })
    }
}

/// The built-ins' names layouts are written under now (see
/// [`ScreenLayout::naming`]).
pub const NAMING: u32 = 1;

impl Default for ScreenLayout {
    fn default() -> Self {
        Self::builtin(Builtin::Classic)
    }
}

impl ScreenLayout {
    pub fn builtin(builtin: Builtin) -> Self {
        Self {
            name: builtin.name().to_string(),
            dock: builtin.dock(),
            locked: false,
            naming: NAMING,
            windows: Vec::new(),
        }
    }

    /// Whether a panel is anywhere in the arrangement: in the dock, or in a
    /// window of its own.
    pub fn has(&self, pane: Pane) -> bool {
        has_pane(&self.dock, pane) || self.in_window(pane)
    }

    /// Whether a panel is in a window of its own.
    pub fn in_window(&self, pane: Pane) -> bool {
        self.windows.iter().any(|w| w.pane == pane)
    }

    /// Move a panel out of the dock into a window of its own — opened, when
    /// it was not open at all — if it can have one.
    pub fn open_in_window(&mut self, pane: Pane) {
        if !pane.can_have_window() {
            return;
        }
        remove_pane(&mut self.dock, pane);
        if !self.in_window(pane) {
            self.windows.push(PaneWindow {
                pane,
                rect: None,
                zoom: None,
                place: false,
            });
        }
    }

    /// Put a panel in a window of its own back in the dock, where it is
    /// most likely wanted (see [`add_pane`]).
    pub fn put_back(&mut self, pane: Pane) {
        if self.in_window(pane) {
            self.windows.retain(|w| w.pane != pane);
            add_pane(&mut self.dock, pane);
        }
    }

    /// Open a panel in the dock, unless it is open already (in a window too).
    pub fn open(&mut self, pane: Pane) {
        if !self.in_window(pane) {
            add_pane(&mut self.dock, pane);
        }
    }

    /// Close a panel wherever it is, its window with it. Returns whether it
    /// was open.
    pub fn close(&mut self, pane: Pane) -> bool {
        let windowed = self.in_window(pane);
        self.windows.retain(|w| w.pane != pane);
        remove_pane(&mut self.dock, pane) || windowed
    }

    /// Open a panel that is closed; close one that is open.
    pub fn toggle(&mut self, pane: Pane) {
        if !self.close(pane) {
            self.open(pane);
        }
    }

    /// Arranged as a layout has it — chosen, or reset to: its dock, and its
    /// panels in windows of their own where it had them (a built-in has
    /// none). A panel in a window now that the layout does not have in one
    /// goes back to the dock as the layout has it — or closes, if the layout
    /// has it nowhere.
    pub fn arrange(&mut self, dock: DockState<Pane>, windows: &[PaneWindow]) {
        let mut seen = std::collections::HashSet::new();
        self.windows = windows
            .iter()
            .filter(|w| w.pane.can_have_window() && seen.insert(w.pane))
            .map(|w| PaneWindow { place: true, ..*w })
            .collect();
        self.dock = self.without_windows(dock);
        // A panel the layout has in a window that can have none — a later
        // Nida's choice — goes in the dock, not lost.
        for window in windows {
            if !window.pane.can_have_window() {
                add_pane(&mut self.dock, window.pane);
            }
        }
    }

    /// Whether the arrangement is as a layout has it: its dock, and the
    /// same panels in windows of their own — wherever the windows are now.
    pub fn arranged_as(&self, dock: &DockState<Pane>, windows: &[PaneWindow]) -> bool {
        let panes = |windows: &[PaneWindow]| -> std::collections::HashSet<Pane> {
            windows
                .iter()
                .map(|w| w.pane)
                .filter(|pane| pane.can_have_window())
                .collect()
        };
        let mut theirs = dock.clone();
        for window in windows {
            if window.pane.can_have_window() {
                remove_pane(&mut theirs, window.pane);
            } else {
                add_pane(&mut theirs, window.pane);
            }
        }
        panes(&self.windows) == panes(windows) && same_arrangement(&self.dock, &theirs)
    }

    fn without_windows(&self, mut dock: DockState<Pane>) -> DockState<Pane> {
        for window in &self.windows {
            remove_pane(&mut dock, window.pane);
        }
        dock
    }

    /// Made safe to show, however it was written: a built-in goes by its name
    /// as it is now (a show saved before says "vMix" or "Resolume"; its
    /// "Broadcast" or "VJ" was the operator's own, left for
    /// [`SavedLayoutStore::reconnect`]), a panel twice keeps its first place,
    /// and an arrangement `egui_dock` could not draw is replaced by Classic.
    #[must_use]
    pub fn sanitized(mut self) -> Self {
        let builtin = if self.naming < NAMING {
            Builtin::named_before(&self.name)
        } else {
            Builtin::named(&self.name)
        };
        if let Some(builtin) = builtin {
            builtin.name().clone_into(&mut self.name);
            self.naming = NAMING;
        }
        dedupe(&mut self.dock);
        // A panel in one window, and nowhere else; a place that is not one
        // (a file edited by hand) forgotten; a panel that can have no
        // window (a later Nida's choice) put in the dock.
        let mut seen = std::collections::HashSet::new();
        self.windows.retain(|w| seen.insert(w.pane));
        for window in std::mem::take(&mut self.windows) {
            if window.pane.can_have_window() {
                self.windows.push(window);
            } else {
                add_pane(&mut self.dock, window.pane);
            }
        }
        for window in &mut self.windows {
            remove_pane(&mut self.dock, window.pane);
            if window
                .rect
                .is_some_and(|[x, y, w, h]| ![x, y, w, h].iter().all(|v| v.is_finite()) || w < 1.0 || h < 1.0)
            {
                window.rect = None;
            }
            // And a zoom that is none: the place as it was read before.
            if window.zoom.is_some_and(|zoom| !ZOOMS.contains(&zoom)) {
                window.zoom = None;
            }
        }
        if !is_drawable(&self.dock) {
            log::warn!(
                "Screen layout \"{}\" is damaged — using Classic instead",
                self.name
            );
            let (locked, windows) = (self.locked, std::mem::take(&mut self.windows));
            self = Self::builtin(Builtin::Classic);
            self.locked = locked;
            let dock = self.dock.clone();
            self.arrange(dock, &windows);
        }
        self
    }
}

/// A layout the operator saved.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedLayout {
    pub name: String,
    #[serde(with = "portable_dock")]
    pub dock: DockState<Pane>,
    /// The panels it has in windows of their own, and where: a layout for
    /// two screens. None in a layout saved before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<PaneWindow>,
    /// The name it was saved under before a built-in took it, which shows
    /// from then still give (see [`SavedLayoutStore::reconnect`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub was: Option<String>,
}

/// A dock written without the sizes the last frame gave its panels. They are
/// recomputed every frame, and a panel not yet drawn has an infinite one,
/// which JSON cannot hold.
mod portable_dock {
    use super::{DockState, Node, Pane};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S: Serializer>(
        dock: &DockState<Pane>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let mut dock = dock.clone();
        for (_, node) in dock.iter_all_nodes_mut() {
            match node {
                Node::Leaf(leaf) => {
                    leaf.rect = egui::Rect::ZERO;
                    leaf.viewport = egui::Rect::ZERO;
                }
                Node::Vertical(split) | Node::Horizontal(split) => split.rect = egui::Rect::ZERO,
                Node::Empty => {}
            }
        }
        dock.serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<DockState<Pane>, D::Error> {
        DockState::deserialize(deserializer)
    }
}

#[derive(Default, Serialize, Deserialize)]
struct SavedFile {
    #[serde(default)]
    layouts: Vec<SavedLayout>,
}

/// The operator's saved layouts and the file they are kept in.
#[derive(Clone, Debug, Default)]
pub struct SavedLayoutStore {
    path: Option<PathBuf>,
    layouts: std::sync::Arc<Vec<SavedLayout>>,
}

impl SavedLayoutStore {
    /// The layouts in the user's file ([`saved_layouts_path`]).
    pub fn open_default() -> Self {
        match saved_layouts_path() {
            Some(path) => Self::open(path),
            None => Self::default(),
        }
    }

    /// The layouts in `path`, which saves go to.
    pub fn open(path: PathBuf) -> Self {
        let layouts = std::sync::Arc::new(load_saved(&path));
        Self {
            path: Some(path),
            layouts,
        }
    }

    /// Shared, so handing them to each frame's UI data costs nothing.
    pub fn layouts(&self) -> std::sync::Arc<Vec<SavedLayout>> {
        self.layouts.clone()
    }

    /// The layouts as their file holds them, read again: a change whose
    /// write did not land is not kept.
    pub fn reload(&mut self) {
        if let Some(path) = &self.path {
            self.layouts = std::sync::Arc::new(load_saved(path));
        }
    }

    /// A show from before Broadcast and VJ were built-ins that used a layout
    /// the operator had saved under one of those names: named after that
    /// layout again, as it is kept now. From then on the show is written
    /// under today's names.
    pub fn reconnect(&self, screen: &mut ScreenLayout) {
        if screen.naming >= NAMING {
            return;
        }
        screen.naming = NAMING;
        if Builtin::named(&screen.name).is_none() {
            return;
        }
        let was = |l: &&SavedLayout| {
            l.was
                .as_deref()
                .is_some_and(|was| was.trim().eq_ignore_ascii_case(screen.name.trim()))
        };
        if let Some(saved) = self.layouts.iter().find(was) {
            screen.name.clone_from(&saved.name);
        }
    }

    /// Save `dock` as `name` (replacing one of that name) and write the file.
    /// Returns the name it was saved under.
    ///
    /// # Errors
    ///
    /// A message for the operator if the name won't do or the file can't be
    /// written; nothing changes then.
    pub fn save_as(
        &mut self,
        name: &str,
        dock: &DockState<Pane>,
        windows: &[PaneWindow],
    ) -> Result<String, String> {
        self.save_as_with(name, dock, windows, |path, text| write_now(path, &text))
    }

    /// As [`Self::save_as`], the file handed to `write` — the show's writer,
    /// so the outputs do not wait for the disk (see `persistence::writer`).
    ///
    /// # Errors
    ///
    /// A message for the operator if the name won't do, or `write` says the
    /// file can't be written; nothing changes then.
    pub fn save_as_with(
        &mut self,
        name: &str,
        dock: &DockState<Pane>,
        windows: &[PaneWindow],
        write: impl FnOnce(&Path, String) -> Result<(), String>,
    ) -> Result<String, String> {
        let name = valid_name(name)?.to_string();
        let mut layouts = self.layouts.as_ref().clone();
        upsert(&mut layouts, &name, dock.clone(), windows.to_vec());
        self.write(layouts, write)?;
        Ok(name)
    }

    /// Forget the layout called `name` and write the file.
    ///
    /// # Errors
    ///
    /// A message for the operator if there is no such layout or the file
    /// can't be written.
    pub fn delete(&mut self, name: &str) -> Result<(), String> {
        self.delete_with(name, |path, text| write_now(path, &text))
    }

    /// As [`Self::delete`], the file handed to `write`.
    ///
    /// # Errors
    ///
    /// A message for the operator if there is no such layout, or `write`
    /// says the file can't be written.
    pub fn delete_with(
        &mut self,
        name: &str,
        write: impl FnOnce(&Path, String) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut layouts = self.layouts.as_ref().clone();
        if !remove(&mut layouts, name) {
            return Err(format!("No saved layout called \"{name}\""));
        }
        self.write(layouts, write)
    }

    fn write(
        &mut self,
        layouts: Vec<SavedLayout>,
        write: impl FnOnce(&Path, String) -> Result<(), String>,
    ) -> Result<(), String> {
        let path = self
            .path
            .as_ref()
            .ok_or("There is no folder to keep saved layouts in")?;
        let text = saved_text(&layouts).map_err(|e| format!("{}: {e}", not_saved(path)))?;
        write(path, text)?;
        self.layouts = std::sync::Arc::new(layouts);
        Ok(())
    }
}

/// Write the saved layouts' `text` to `path` now.
fn write_now(path: &Path, text: &str) -> Result<(), String> {
    store_text(path, text).map_err(|e| format!("{}: {e}", not_saved(path)))
}

/// How saved layouts that could not be written to `path` are put to the
/// operator, before why.
pub fn not_saved(path: &Path) -> String {
    format!("Could not save layouts to {}", path.display())
}

/// Where saved layouts are kept: `VARDA_LAYOUTS_FILE` if set, otherwise
/// `layouts.json` in Varda's folder of the user's application data
/// (`~/Library/Application Support/Varda` on a Mac).
pub fn saved_layouts_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("VARDA_LAYOUTS_FILE") {
        return Some(PathBuf::from(path));
    }
    dirs::data_dir().map(|dir| dir.join("Varda").join("layouts.json"))
}

/// The saved layouts in `path`; none if it doesn't exist yet. A damaged file
/// loses its layouts rather than stopping Varda, and a damaged layout in it
/// is left out. One saved under a name a built-in has since taken (Broadcast,
/// VJ) is kept under a name of its own.
pub fn load_saved(path: &Path) -> Vec<SavedLayout> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            log::warn!("Could not read saved layouts {}: {e}", path.display());
            return Vec::new();
        }
    };
    match serde_json::from_str::<SavedFile>(&text) {
        Ok(file) => {
            let mut names: Vec<String> = file.layouts.iter().map(|l| l.name.clone()).collect();
            file.layouts
                .into_iter()
                .filter_map(|mut layout| {
                    dedupe(&mut layout.dock);
                    if Builtin::named(&layout.name).is_some() {
                        let own = own_name(&layout.name, &names);
                        log::info!(
                            "Saved layout \"{}\" is now \"{own}\": a built-in has its name",
                            layout.name
                        );
                        names.push(own.clone());
                        layout.was = Some(std::mem::replace(&mut layout.name, own));
                    }
                    let ok = is_drawable(&layout.dock) && valid_name(&layout.name).is_ok();
                    if !ok {
                        log::warn!("Leaving out damaged saved layout \"{}\"", layout.name);
                    }
                    ok.then_some(layout)
                })
                .collect()
        }
        Err(e) => {
            log::warn!("Saved layouts {} are damaged: {e}", path.display());
            Vec::new()
        }
    }
}

/// A name for a saved layout whose own a built-in has taken, none of `taken`:
/// "VJ" becomes "VJ (saved)", or "VJ (saved 2)" if that is taken too.
fn own_name(name: &str, taken: &[String]) -> String {
    let name = name.trim();
    // One of the first `taken.len() + 1` is free: no more are taken.
    (1..=taken.len() + 1)
        .map(|n| match n {
            1 => format!("{name} (saved)"),
            n => format!("{name} (saved {n})"),
        })
        .find(|own| !taken.iter().any(|t| t.trim().eq_ignore_ascii_case(own)))
        .unwrap_or_else(|| format!("{name} (saved)"))
}

/// Write the saved layouts to `path`, making its folder if need be.
///
/// # Errors
///
/// If the folder can't be made or the file can't be written.
pub fn store_saved(path: &Path, layouts: &[SavedLayout]) -> anyhow::Result<()> {
    store_text(path, &saved_text(layouts)?)
}

/// The saved layouts as their file holds them.
fn saved_text(layouts: &[SavedLayout]) -> serde_json::Result<String> {
    serde_json::to_string_pretty(&SavedFile {
        layouts: layouts.to_vec(),
    })
}

fn store_text(path: &Path, text: &str) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    crate::persistence::atomic_write(path, text)
}

/// The name a layout would be saved under, or why it can't be.
///
/// # Errors
///
/// If the name is empty, too long, or a built-in's.
pub fn valid_name(name: &str) -> Result<&str, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Give the layout a name".into());
    }
    if name.chars().count() > 40 {
        return Err("Layout names are at most 40 characters".into());
    }
    if let Some(builtin) = Builtin::named(name) {
        return Err(if builtin.name().eq_ignore_ascii_case(name) {
            format!(
                "\"{}\" is a built-in layout — choose another name",
                builtin.name()
            )
        } else {
            format!(
                "\"{name}\" is the built-in \"{}\" layout's old name — choose another name",
                builtin.name()
            )
        });
    }
    Ok(name)
}

/// Save `dock`, with the panels in `windows`, as `name`, replacing a saved
/// layout of the same name (ignoring case). Returns whether one was replaced.
pub fn upsert(
    layouts: &mut Vec<SavedLayout>,
    name: &str,
    dock: DockState<Pane>,
    windows: Vec<PaneWindow>,
) -> bool {
    if let Some(existing) = layouts
        .iter_mut()
        .find(|l| l.name.eq_ignore_ascii_case(name))
    {
        existing.name = name.to_string();
        existing.dock = dock;
        existing.windows = windows;
        true
    } else {
        layouts.push(SavedLayout {
            name: name.to_string(),
            dock,
            windows,
            was: None,
        });
        false
    }
}

/// Forget the saved layout called `name`. Returns whether there was one.
pub fn remove(layouts: &mut Vec<SavedLayout>, name: &str) -> bool {
    let before = layouts.len();
    layouts.retain(|l| !l.name.eq_ignore_ascii_case(name));
    layouts.len() != before
}

/// Whether `pane` is anywhere in `dock`, including a floating window.
pub fn has_pane(dock: &DockState<Pane>, pane: Pane) -> bool {
    dock.find_tab(&pane).is_some()
}

/// Close `pane` wherever it is. Returns whether it was there.
pub fn remove_pane(dock: &mut DockState<Pane>, pane: Pane) -> bool {
    match dock.find_tab(&pane) {
        Some(path) => {
            dock.remove_tab(path);
            true
        }
        None => false,
    }
}

/// Open `pane` where it is most likely wanted: the Library down the left,
/// Preview / Program across the top, Properties along the bottom, a desk
/// beside the other desks, anything else among the side tools. The operator
/// can drag it from there.
pub fn add_pane(dock: &mut DockState<Pane>, pane: Pane) {
    if has_pane(dock, pane) {
        return;
    }
    if dock.main_surface().num_tabs() == 0 {
        *dock.main_surface_mut() = Tree::new(vec![pane]);
        return;
    }
    let tree = dock.main_surface_mut();
    match pane {
        Pane::Library => {
            tree.split_left(NodeIndex::root(), 0.13, vec![pane]);
        }
        Pane::Monitors => {
            tree.split_above(NodeIndex::root(), 0.42, vec![pane]);
        }
        Pane::Details => {
            tree.split_below(NodeIndex::root(), 0.78, vec![pane]);
        }
        _ => {
            let beside: &[Pane] = if pane.is_desk() {
                &[Pane::Channels, Pane::Layers, Pane::Inputs]
            } else {
                &[
                    Pane::Switcher,
                    Pane::Rundown,
                    Pane::Presentations,
                    Pane::Audio,
                    Pane::Setup,
                    Pane::Library,
                    Pane::Output,
                ]
            };
            let leaf = beside.iter().find_map(|p| tree.find_tab(p).map(|(n, _)| n));
            match leaf {
                Some(node) => {
                    if let Node::Leaf(leaf) = &mut tree[node] {
                        leaf.append_tab(pane);
                    }
                }
                None => tree.push_to_first_leaf(pane),
            }
        }
    }
}

/// Open `pane` if it is closed, close it if it is open.
pub fn toggle_pane(dock: &mut DockState<Pane>, pane: Pane) {
    if !remove_pane(dock, pane) {
        add_pane(dock, pane);
    }
}

/// Whether two arrangements put the same panels in the same places, with
/// dividers within a whisker of each other. Which tab is in front, sizes the
/// window gave them, and scrolling don't count.
pub fn same_arrangement(a: &DockState<Pane>, b: &DockState<Pane>) -> bool {
    let shape = |dock: &DockState<Pane>| -> Vec<Vec<NodeShape>> {
        dock.iter_surfaces()
            .filter_map(|surface| match surface {
                Surface::Main(tree) | Surface::Window(tree, _) => Some(tree_shape(tree)),
                Surface::Empty => None,
            })
            .collect()
    };
    let (a, b) = (shape(a), shape(b));
    a.len() == b.len()
        && a.iter()
            .zip(&b)
            .all(|(x, y)| x.len() == y.len() && x.iter().zip(y).all(|(m, n)| m.same_as(n)))
}

#[derive(Debug)]
enum NodeShape {
    Empty,
    Leaf(Vec<Pane>),
    Split { vertical: bool, fraction: f32 },
}

impl NodeShape {
    fn same_as(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Empty, Self::Empty) => true,
            (Self::Leaf(a), Self::Leaf(b)) => a == b,
            (
                Self::Split {
                    vertical: va,
                    fraction: fa,
                },
                Self::Split {
                    vertical: vb,
                    fraction: fb,
                },
            ) => va == vb && (fa - fb).abs() < 0.01,
            _ => false,
        }
    }
}

fn tree_shape(tree: &Tree<Pane>) -> Vec<NodeShape> {
    let mut shape: Vec<NodeShape> = tree
        .iter()
        .map(|node| match node {
            Node::Empty => NodeShape::Empty,
            Node::Leaf(leaf) => NodeShape::Leaf(leaf.tabs.clone()),
            Node::Vertical(split) => NodeShape::Split {
                vertical: true,
                fraction: split.fraction,
            },
            Node::Horizontal(split) => NodeShape::Split {
                vertical: false,
                fraction: split.fraction,
            },
        })
        .collect();
    // Trailing empty slots are room the tree kept, not part of the shape.
    while matches!(shape.last(), Some(NodeShape::Empty)) {
        shape.pop();
    }
    shape
}

/// Keep each panel's first appearance only: the tab id is the panel, and two
/// tabs with one id confuse the dock.
fn dedupe(dock: &mut DockState<Pane>) {
    let mut seen = std::collections::HashSet::new();
    dock.retain_tabs(|pane| seen.insert(*pane));
}

/// Whether `egui_dock` can draw `dock` without tripping over itself: every split
/// has both halves, every leaf has a tab in front that exists. A file edited
/// by hand, or written by a later Varda, may not hold to that.
fn is_drawable(dock: &DockState<Pane>) -> bool {
    dock.iter_surfaces().all(|surface| match surface {
        Surface::Empty => true,
        Surface::Main(tree) | Surface::Window(tree, _) => tree_is_drawable(tree),
    })
}

fn tree_is_drawable(tree: &Tree<Pane>) -> bool {
    let nodes: Vec<&Node<Pane>> = tree.iter().collect();
    let present = |i: usize| nodes.get(i).is_some_and(|n| !n.is_empty());
    nodes.iter().enumerate().all(|(i, node)| match node {
        Node::Empty => true,
        Node::Leaf(leaf) => leaf.tabs.is_empty() || leaf.active.0 < leaf.tabs.len(),
        Node::Vertical(split) | Node::Horizontal(split) => {
            (0.0..=1.0).contains(&split.fraction) && present(2 * i + 1) && present(2 * i + 2)
        }
    }) && nodes.iter().enumerate().skip(1).all(|(i, node)| {
        // Nothing hangs below a leaf or an empty slot.
        node.is_empty() || matches!(nodes.get((i - 1) / 2), Some(n) if n.is_parent())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panes(dock: &DockState<Pane>) -> Vec<Pane> {
        dock.iter_all_tabs().map(|(_, p)| *p).collect()
    }

    /// A panel goes into a window of its own and back: out of the dock and
    /// into it again, open all the while. One things are dragged into or out
    /// of stays in the dock.
    #[test]
    fn a_panel_goes_into_a_window_of_its_own_and_back() {
        let mut screen = ScreenLayout::builtin(Builtin::Broadcast);
        assert!(has_pane(&screen.dock, Pane::Switcher));
        screen.open_in_window(Pane::Switcher);
        assert!(screen.in_window(Pane::Switcher) && screen.has(Pane::Switcher));
        assert!(!has_pane(&screen.dock, Pane::Switcher), "not in the dock too");
        screen.open_in_window(Pane::Switcher);
        assert_eq!(screen.windows.len(), 1, "one window for it");
        screen.open(Pane::Switcher);
        assert!(!has_pane(&screen.dock, Pane::Switcher), "open already, in its window");
        screen.put_back(Pane::Switcher);
        assert!(!screen.in_window(Pane::Switcher));
        assert!(has_pane(&screen.dock, Pane::Switcher), "back in the dock");

        // A desk takes decks dragged in: no window for it.
        screen.open_in_window(Pane::Inputs);
        assert!(!screen.in_window(Pane::Inputs) && has_pane(&screen.dock, Pane::Inputs));

        // Closed, its window goes with it; toggled in its window, closed;
        // toggled closed, opened in the dock.
        screen.open_in_window(Pane::Audio);
        assert!(screen.close(Pane::Audio));
        assert!(!screen.has(Pane::Audio) && screen.windows.is_empty());
        assert!(!screen.close(Pane::Audio), "closed already");
        screen.toggle(Pane::Audio);
        assert!(has_pane(&screen.dock, Pane::Audio) && !screen.in_window(Pane::Audio));
        screen.open_in_window(Pane::Audio);
        screen.toggle(Pane::Audio);
        assert!(!screen.has(Pane::Audio));
    }

    /// A built-in layout chosen, or reset to, puts the panels in windows of
    /// their own back in the dock as it has them. A layout saved with panels
    /// in windows — one for two screens — keeps them, where they were: chosen,
    /// those panels go to their windows and the others back. Which panels
    /// are in windows counts in whether the arrangement is still the layout;
    /// where the windows are does not.
    #[test]
    fn a_built_in_layout_puts_the_windows_back_and_a_saved_one_keeps_its_own() {
        let mut screen = ScreenLayout::builtin(Builtin::Classic);
        screen.open_in_window(Pane::Audio);
        assert!(!screen.arranged_as(&Builtin::Classic.dock(), &[]), "changed");
        screen.arrange(Builtin::Broadcast.dock(), &[]);
        assert!(screen.windows.is_empty(), "back in the dock");
        assert!(has_pane(&screen.dock, Pane::Audio));
        assert!(screen.arranged_as(&Builtin::Broadcast.dock(), &[]));

        // "Two screens": Audio and Switcher in windows, where they were.
        screen.open_in_window(Pane::Audio);
        screen.open_in_window(Pane::Switcher);
        screen.windows[0].rect = Some([2000.0, 100.0, 600.0, 400.0]);
        let (dock, windows) = (screen.dock.clone(), screen.windows.clone());
        screen.arrange(Builtin::Classic.dock(), &[]);
        screen.arrange(dock.clone(), &windows);
        assert_eq!(screen.windows, windows, "in their windows again, where they were");
        assert!(!has_pane(&screen.dock, Pane::Audio) && !has_pane(&screen.dock, Pane::Switcher));
        assert!(screen.arranged_as(&dock, &windows));
        // A window moved is still the layout; a panel put back is not.
        screen.windows[0].rect = Some([10.0, 10.0, 600.0, 400.0]);
        assert!(screen.arranged_as(&dock, &windows));
        screen.put_back(Pane::Switcher);
        assert!(!screen.arranged_as(&dock, &windows));
        // Chosen, each window is asked to go where the layout keeps it.
        screen.arrange(dock.clone(), &windows);
        assert!(screen.windows.iter().all(|w| w.place));

        // A panel the layout has in a window that can have none goes in the
        // dock — not lost — and the layout still reads as itself.
        let library = [PaneWindow {
            pane: Pane::Library,
            rect: None,
            zoom: None,
            place: false,
        }];
        let mut no_library = Builtin::Classic.dock();
        remove_pane(&mut no_library, Pane::Library);
        screen.arrange(no_library.clone(), &library);
        assert!(screen.windows.is_empty());
        assert!(has_pane(&screen.dock, Pane::Library), "in the dock, not lost");
        assert!(screen.arranged_as(&no_library, &library));
    }

    /// Windows read from a show: a panel in one window only, and not in the
    /// dock too; a place that is not one forgotten; a panel that can have
    /// no window put in the dock. Written and read back as they were; a show
    /// from before has none.
    #[test]
    fn a_shows_panel_windows_are_made_safe() {
        let mut layout = ScreenLayout::builtin(Builtin::Broadcast);
        let switcher = PaneWindow {
            pane: Pane::Switcher,
            rect: Some([10.0, 20.0, 800.0, 400.0]),
            zoom: None,
            place: false,
        };
        layout.windows = vec![
            switcher,
            PaneWindow {
                pane: Pane::Switcher,
                rect: None,
                zoom: None,
                place: false,
            },
            PaneWindow {
                pane: Pane::Audio,
                rect: Some([f32::NAN, 0.0, 10.0, 10.0]),
                zoom: None,
                place: false,
            },
            PaneWindow {
                pane: Pane::Rundown,
                rect: Some([0.0, 0.0, 0.0, 300.0]),
                zoom: None,
                place: false,
            },
            PaneWindow {
                pane: Pane::Setup,
                rect: None,
                zoom: None,
                place: false,
            },
        ];
        remove_pane(&mut layout.dock, Pane::Setup);
        let layout = layout.sanitized();
        let audio = PaneWindow {
            pane: Pane::Audio,
            rect: None,
            zoom: None,
            place: false,
        };
        let rundown = PaneWindow {
            pane: Pane::Rundown,
            rect: None,
            zoom: None,
            place: false,
        };
        assert_eq!(layout.windows, vec![switcher, audio, rundown]);
        assert!(!has_pane(&layout.dock, Pane::Switcher), "in its window only");
        assert!(has_pane(&layout.dock, Pane::Setup), "no window for it: in the dock");

        let text = serde_json::to_string(&layout).unwrap();
        let back: ScreenLayout = serde_json::from_str(&text).unwrap();
        assert_eq!(back.windows, layout.windows);
        let mut before: serde_json::Value = serde_json::from_str(&text).unwrap();
        before.as_object_mut().unwrap().remove("windows");
        let before: ScreenLayout = serde_json::from_value(before).unwrap();
        assert!(before.windows.is_empty());
        assert!(
            !serde_json::to_string(&ScreenLayout::default())
                .unwrap()
                .contains("windows"),
            "none: not written"
        );
    }

    #[test]
    fn each_builtin_has_a_desk_and_no_panel_twice() {
        for builtin in Builtin::ALL {
            let dock = builtin.dock();
            let all = panes(&dock);
            let unique: std::collections::HashSet<_> = all.iter().collect();
            assert_eq!(unique.len(), all.len(), "{builtin:?}: {all:?}");
            assert!(
                all.iter().any(|p| p.is_desk()),
                "{builtin:?} shows no channels"
            );
            assert!(is_drawable(&dock), "{builtin:?}");
        }
    }

    #[test]
    fn each_builtin_is_what_its_name_says() {
        assert!(has_pane(&Builtin::Broadcast.dock(), Pane::Monitors));
        assert!(has_pane(&Builtin::Broadcast.dock(), Pane::Inputs));
        assert!(has_pane(&Builtin::Vj.dock(), Pane::Layers));
        assert!(has_pane(&Builtin::Vj.dock(), Pane::Output));
        assert!(has_pane(&Builtin::Classic.dock(), Pane::Channels));
        assert!(!has_pane(&Builtin::Classic.dock(), Pane::Monitors));
    }

    #[test]
    fn builtins_are_found_by_name_whatever_the_case() {
        assert_eq!(Builtin::named("broadcast"), Some(Builtin::Broadcast));
        assert_eq!(Builtin::named(" vj "), Some(Builtin::Vj));
        assert_eq!(Builtin::named("My show"), None);
    }

    /// Shows and saved layouts written before the built-ins were renamed
    /// still name them as they were.
    #[test]
    fn builtins_are_found_by_the_names_they_had_before() {
        assert_eq!(Builtin::named("vmix"), Some(Builtin::Broadcast));
        assert_eq!(Builtin::named(" RESOLUME "), Some(Builtin::Vj));
        assert_eq!(Builtin::named("Classic"), Some(Builtin::Classic));
    }

    #[test]
    fn a_show_saved_with_a_builtins_old_name_opens_it_by_its_new_one() {
        // As Nida 0.5 wrote it: no `naming`.
        let mut json = serde_json::to_value(ScreenLayout::builtin(Builtin::Vj)).unwrap();
        json["name"] = "Resolume".into();
        json.as_object_mut().unwrap().remove("naming");
        let back = serde_json::from_value::<ScreenLayout>(json)
            .unwrap()
            .sanitized();
        assert_eq!((back.name.as_str(), back.naming), ("VJ", NAMING));
        assert!(same_arrangement(&back.dock, &Builtin::Vj.dock()));
        let mut layout = ScreenLayout::builtin(Builtin::Broadcast);
        (layout.name, layout.naming) = ("vMix".into(), 0);
        assert_eq!(layout.sanitized().name, "Broadcast");
        // A "Broadcast" then was the operator's own: left for reconnect.
        let mut layout = ScreenLayout::builtin(Builtin::Broadcast);
        layout.naming = 0;
        let layout = layout.sanitized();
        assert_eq!((layout.name.as_str(), layout.naming), ("Broadcast", 0));
    }

    /// A show from before Broadcast was a built-in, on a layout the
    /// operator saved as "Broadcast", is named after that layout again —
    /// changed since or not, and after the layouts' file was written again.
    /// A show since, on the built-in, stays on it, however its panels lie;
    /// so does an old show that was on vMix.
    #[test]
    fn a_show_on_a_layout_saved_under_a_builtins_new_name_finds_it_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layouts.json");
        let mut mine = Builtin::Classic.dock();
        remove_pane(&mut mine, Pane::Setup);
        let file = SavedFile {
            layouts: vec![SavedLayout {
                name: "broadcast".into(),
                dock: mine.clone(),
                windows: Vec::new(),
                was: None,
            }],
        };
        std::fs::write(&path, serde_json::to_string(&file).unwrap()).unwrap();
        let old_show = |dock: &DockState<Pane>| {
            ScreenLayout {
                name: "Broadcast".into(),
                dock: dock.clone(),
                locked: false,
                naming: 0,
                windows: Vec::new(),
            }
            .sanitized()
        };
        let mut store = SavedLayoutStore::open(path.clone());
        let mut show = old_show(&mine);
        store.reconnect(&mut show);
        assert_eq!(
            (show.name.as_str(), show.naming),
            ("broadcast (saved)", NAMING)
        );
        let mut changed = mine.clone();
        remove_pane(&mut changed, Pane::Audio);
        let mut show = old_show(&changed);
        store.reconnect(&mut show);
        assert_eq!(show.name, "broadcast (saved)");

        store.save_as("Other", &Builtin::Vj.dock(), &[]).unwrap();
        let store = SavedLayoutStore::open(path);
        let mut show = old_show(&mine);
        store.reconnect(&mut show);
        assert_eq!(
            show.name, "broadcast (saved)",
            "the old name is kept in the file"
        );

        let mut since = ScreenLayout {
            dock: mine.clone(),
            ..ScreenLayout::builtin(Builtin::Broadcast)
        };
        store.reconnect(&mut since);
        assert_eq!(since.name, "Broadcast");
        let mut on_vmix = ScreenLayout {
            name: "vMix".into(),
            dock: mine,
            locked: false,
            naming: 0,
            windows: Vec::new(),
        }
        .sanitized();
        store.reconnect(&mut on_vmix);
        assert_eq!(on_vmix.name, "Broadcast");
    }

    /// A layout saved as "VJ" before VJ was a built-in is not lost.
    #[test]
    fn a_saved_layout_with_a_builtins_new_name_is_kept_under_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layouts.json");
        let saved = |name: &str| SavedLayout {
            name: name.into(),
            dock: Builtin::Classic.dock(),
            windows: Vec::new(),
            was: None,
        };
        let file = SavedFile {
            layouts: vec![
                saved("VJ"),
                saved("vj (saved)"),
                saved("Broadcast"),
                saved("Mine"),
            ],
        };
        std::fs::write(&path, serde_json::to_string(&file).unwrap()).unwrap();
        let names: Vec<String> = load_saved(&path).into_iter().map(|l| l.name).collect();
        assert_eq!(
            names,
            ["VJ (saved 2)", "vj (saved)", "Broadcast (saved)", "Mine"]
        );
    }

    #[test]
    fn a_closed_panel_comes_back_where_it_belongs() {
        let mut dock = Builtin::Classic.dock();
        assert!(remove_pane(&mut dock, Pane::Library));
        assert!(!has_pane(&dock, Pane::Library));
        add_pane(&mut dock, Pane::Library);
        assert!(has_pane(&dock, Pane::Library));
        // Down the left: the root now splits sideways with the Library first.
        let tree = dock.main_surface();
        assert!(tree[NodeIndex::root()].is_horizontal());
        assert_eq!(
            tree[NodeIndex::root().left()].tabs(),
            Some(&[Pane::Library][..])
        );
        assert!(is_drawable(&dock));
    }

    #[test]
    fn a_desk_joins_the_other_desk() {
        let mut dock = Builtin::Classic.dock();
        add_pane(&mut dock, Pane::Inputs);
        let (channels, _) = dock.main_surface().find_tab(&Pane::Channels).unwrap();
        let (inputs, _) = dock.main_surface().find_tab(&Pane::Inputs).unwrap();
        assert_eq!(channels, inputs, "same tab group");
    }

    #[test]
    fn toggling_twice_leaves_the_panel_open_somewhere() {
        let mut dock = Builtin::Broadcast.dock();
        toggle_pane(&mut dock, Pane::Output);
        assert!(has_pane(&dock, Pane::Output));
        toggle_pane(&mut dock, Pane::Output);
        assert!(!has_pane(&dock, Pane::Output));
    }

    #[test]
    fn a_panel_opens_in_an_empty_window() {
        let mut dock = Builtin::Broadcast.dock();
        for pane in Pane::ALL {
            remove_pane(&mut dock, pane);
        }
        assert_eq!(dock.main_surface().num_tabs(), 0);
        add_pane(&mut dock, Pane::Switcher);
        assert_eq!(panes(&dock), vec![Pane::Switcher]);
        add_pane(&mut dock, Pane::Library);
        assert!(is_drawable(&dock));
    }

    #[test]
    fn an_arrangement_equals_itself_but_not_a_moved_divider_or_panel() {
        let a = Builtin::Vj.dock();
        assert!(same_arrangement(&a, &Builtin::Vj.dock()));
        assert!(!same_arrangement(&a, &Builtin::Broadcast.dock()));

        let mut moved = Builtin::Vj.dock();
        if let Node::Vertical(split) = &mut moved.main_surface_mut()[NodeIndex::root()] {
            split.fraction += 0.1;
        }
        assert!(!same_arrangement(&a, &moved));

        let mut closed = Builtin::Vj.dock();
        remove_pane(&mut closed, Pane::Audio);
        assert!(!same_arrangement(&a, &closed));
    }

    #[test]
    fn a_panel_twice_keeps_its_first_place() {
        let mut dock = Builtin::Classic.dock();
        dock.push_to_first_leaf(Pane::Output);
        let layout = ScreenLayout {
            name: "x".into(),
            dock,
            locked: false,
            naming: NAMING,
            windows: Vec::new(),
        }
        .sanitized();
        let outputs = panes(&layout.dock)
            .into_iter()
            .filter(|p| *p == Pane::Output)
            .count();
        assert_eq!(outputs, 1);
    }

    #[test]
    fn a_damaged_arrangement_falls_back_to_classic() {
        let mut dock = Builtin::Classic.dock();
        // A split whose halves are gone.
        let tree = dock.main_surface_mut();
        *tree = Tree::new(vec![Pane::Library]);
        tree[NodeIndex::root()] = Node::Horizontal(egui_dock::SplitNode::new(
            egui::Rect::NOTHING,
            0.5,
            false,
            0,
        ));
        let layout = ScreenLayout {
            name: "Broken".into(),
            dock,
            locked: true,
            naming: NAMING,
            windows: Vec::new(),
        }
        .sanitized();
        assert_eq!(layout.name, "Classic");
        assert!(layout.locked, "the lock is the operator's, kept");
        assert!(same_arrangement(&layout.dock, &Builtin::Classic.dock()));
    }

    #[test]
    fn names_are_checked() {
        assert_eq!(valid_name("  My show "), Ok("My show"));
        assert!(valid_name("   ").is_err());
        assert!(valid_name("Broadcast").is_err(), "a built-in's name");
        assert!(valid_name("vMix").is_err(), "a built-in's old name");
        assert!(valid_name(&"x".repeat(41)).is_err());
    }

    #[test]
    fn saving_a_name_again_replaces_it() {
        let mut saved = Vec::new();
        assert!(!upsert(&mut saved, "Show", Builtin::Broadcast.dock(), Vec::new()));
        assert!(upsert(&mut saved, "show", Builtin::Vj.dock(), Vec::new()));
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].name, "show");
        assert!(same_arrangement(&saved[0].dock, &Builtin::Vj.dock()));
        assert!(remove(&mut saved, "SHOW"));
        assert!(saved.is_empty());
        assert!(!remove(&mut saved, "Show"));
    }

    #[test]
    fn saved_layouts_survive_a_round_trip_through_their_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("layouts.json");
        assert!(load_saved(&path).is_empty(), "no file yet");
        let mut dock = Builtin::Broadcast.dock();
        remove_pane(&mut dock, Pane::Setup);
        let saved = vec![SavedLayout {
            name: "Conference".into(),
            dock,
            windows: Vec::new(),
            was: None,
        }];
        store_saved(&path, &saved).unwrap();
        let loaded = load_saved(&path);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "Conference");
        assert!(same_arrangement(&loaded[0].dock, &saved[0].dock));
    }

    #[test]
    fn the_store_writes_every_change_to_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layouts.json");
        let mut store = SavedLayoutStore::open(path.clone());
        assert_eq!(
            store.save_as("  Show day ", &Builtin::Broadcast.dock(), &[]),
            Ok("Show day".to_string())
        );
        assert!(store.save_as("VJ", &Builtin::Broadcast.dock(), &[]).is_err());
        assert_eq!(SavedLayoutStore::open(path.clone()).layouts().len(), 1);
        assert!(store.delete("show day").is_ok());
        assert!(store.delete("show day").is_err(), "already gone");
        assert!(SavedLayoutStore::open(path).layouts().is_empty());
    }

    /// Handed to the show's writer, the file is what a save to it would
    /// write, and the layout is kept at once; a write refused keeps nothing.
    #[test]
    fn the_store_hands_its_file_to_be_written_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layouts.json");
        let mut store = SavedLayoutStore::open(path.clone());
        let mut handed = None;
        let saved = store.save_as_with("Show day", &Builtin::Broadcast.dock(), &[], |to, text| {
            handed = Some((to.to_path_buf(), text));
            Ok(())
        });
        assert_eq!(saved, Ok("Show day".to_string()));
        assert_eq!(store.layouts().len(), 1, "kept at once");
        assert!(!path.exists(), "written by whoever it was handed to");
        let (to, text) = handed.unwrap();
        assert_eq!(to, path);
        std::fs::write(&path, text).unwrap();
        assert_eq!(
            SavedLayoutStore::open(path.clone()).layouts()[0].name,
            "Show day"
        );

        let refused = store.delete_with("Show day", |_, _| Err("disk full".into()));
        assert_eq!(refused, Err("disk full".to_string()));
        assert_eq!(store.layouts().len(), 1, "nothing changes");
    }

    #[test]
    fn a_damaged_saved_layouts_file_loads_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layouts.json");
        std::fs::write(&path, "{ not json").unwrap();
        assert!(load_saved(&path).is_empty());
    }

    #[test]
    fn a_screen_layout_survives_json() {
        let mut layout = ScreenLayout::builtin(Builtin::Vj);
        layout.locked = true;
        let json = serde_json::to_string(&layout).unwrap();
        let back: ScreenLayout = serde_json::from_str(&json).unwrap();
        assert_eq!(back.name, "VJ");
        assert!(back.locked);
        assert!(same_arrangement(&back.dock, &layout.dock));
    }
    /// A layout saved with panels in windows of their own keeps them, where
    /// they were, in the file; one saved before has none.
    #[test]
    fn a_saved_layout_keeps_its_windows_in_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layouts.json");
        let mut store = SavedLayoutStore::open(path.clone());
        let windows = [PaneWindow {
            pane: Pane::Audio,
            rect: Some([2000.0, 100.0, 600.0, 400.0]),
            zoom: None,
            place: false,
        }];
        let mut dock = Builtin::Classic.dock();
        remove_pane(&mut dock, Pane::Audio);
        store.save_as("Two screens", &dock, &windows).unwrap();
        let layouts = SavedLayoutStore::open(path).layouts();
        let saved = layouts.iter().find(|l| l.name == "Two screens").unwrap();
        assert_eq!(saved.windows, windows);
        let old: SavedLayout = serde_json::from_str(
            &serde_json::to_string(&SavedLayout {
                windows: Vec::new(),
                ..saved.clone()
            })
            .unwrap(),
        )
        .unwrap();
        assert!(old.windows.is_empty());
        let text = serde_json::to_string(&old).unwrap();
        assert!(!text.contains("windows"), "none written when none: {text}");
    }

    /// A window's place is kept with the zoom its points are at, and read
    /// at whatever zoom the windows are at now: the same place and size on
    /// the screen. One kept before the zoom was reads as it always did, at
    /// the zoom it is read at — and is written as it was.
    #[test]
    fn a_windows_place_is_read_at_the_zoom_it_was_kept_at() {
        let kept = PaneWindow {
            pane: Pane::Audio,
            rect: Some([300.0, 150.0, 600.0, 400.0]),
            zoom: Some(1.5),
            place: false,
        };
        assert_eq!(kept.rect_at(1.5), kept.rect, "at the zoom it was kept at");
        assert_eq!(kept.rect_at(1.0), Some([450.0, 225.0, 900.0, 600.0]));
        assert_eq!(kept.rect_at(3.0), Some([150.0, 75.0, 300.0, 200.0]));
        for none in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            assert_eq!(kept.rect_at(none), kept.rect, "no zoom to read it at: {none}");
            // Nor one it could have been kept at: as it reads.
            let odd = PaneWindow { zoom: Some(none), ..kept };
            assert_eq!(odd.rect_at(1.0), kept.rect, "kept at {none}");
        }
        for odd in [0.1, 6.0, 1e30] {
            let odd = PaneWindow { zoom: Some(odd), ..kept };
            assert_eq!(odd.rect_at(1.0), kept.rect, "not a zoom egui takes");
        }
        // A place that would be no place at the other zoom: as it reads.
        let far = PaneWindow { rect: Some([3e38, 0.0, 600.0, 400.0]), zoom: Some(5.0), ..kept };
        assert_eq!(far.rect_at(0.2), far.rect);
        let before = PaneWindow { zoom: None, ..kept };
        assert_eq!(before.rect_at(1.0), before.rect);
        assert_eq!(before.rect_at(2.0), before.rect);
        assert_eq!(PaneWindow { rect: None, ..kept }.rect_at(1.0), None);
        assert_ne!(kept, before, "other points at another zoom: another place");

        // In a show: the zoom beside the place; none where none was kept.
        let mut layout = ScreenLayout::builtin(Builtin::Classic);
        layout.windows = vec![kept];
        let layout = layout.sanitized();
        let text = serde_json::to_string(&layout).unwrap();
        assert!(text.contains(",\"zoom\":1.5"), "{text}");
        let back: ScreenLayout = serde_json::from_str(&text).unwrap();
        assert_eq!(back.windows, vec![kept]);
        let old = text.replace(",\"zoom\":1.5", "");
        let back: ScreenLayout = serde_json::from_str(&old).unwrap();
        assert_eq!(back.windows, vec![before], "a show from before");
        let again = serde_json::to_string(&back.sanitized()).unwrap();
        assert!(!again.contains("zoom"), "written as it was: {again}");
        // A zoom that is none — a file edited by hand — is none kept.
        for none in ["0", "-1.5", "1e60", "null", "0.1", "6"] {
            let odd = text.replace("\"zoom\":1.5", &format!("\"zoom\":{none}"));
            let back: ScreenLayout = serde_json::from_str(&odd).unwrap();
            assert_eq!(back.sanitized().windows, vec![before], "zoom {none}");
        }

        // And in a saved layout.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layouts.json");
        let mut dock = Builtin::Classic.dock();
        remove_pane(&mut dock, Pane::Audio);
        let mut store = SavedLayoutStore::open(path.clone());
        store.save_as("Two screens", &dock, &[kept]).unwrap();
        assert_eq!(SavedLayoutStore::open(path).layouts()[0].windows, vec![kept]);
    }
}

