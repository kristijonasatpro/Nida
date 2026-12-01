//! `UIActions` — everything a frame of UI emits, plus the drag payload types.
//!
//! Split into the outbound `EngineCommand` stream and UI-local [`UISession`]
//! state (/spec/ui-engine-boundary.md WS4).

use super::{DomeAction, ParamUIInfo, UISession};
use crate::ShaderParams;

/// All UI output collected during a frame, split into two buckets (WS4):
///
/// - [`commands`](Self::commands): the outbound engine-mutation stream. Panels
///   push `EngineCommand`s directly (the single mutation vocabulary shared with
///   the HTTP/CLI consumers); the app-layer drain runs each through the same
///   dispatch as the command bus.
/// - [`session`](Self::session): UI-local ephemeral state (selection, panel
///   visibility, learn mode, dialog triggers, undo/redo/save). See [`UISession`].
pub struct UIActions {
    /// Outbound engine mutations (see /spec/ui-engine-boundary.md WS2).
    pub commands: Vec<crate::engine::EngineCommand>,
    /// UI-local session/ephemeral state (see [`UISession`], WS4).
    pub session: UISession,
}

impl Default for UIActions {
    fn default() -> Self {
        Self::new()
    }
}

/// Run the UI one pass a frame. egui runs a frame's UI again when a pass
/// asks it to — a grid or a resizable area seen for the first time — but
/// gives the frame's input to the first pass only, while a frame's actions
/// are applied once it is done: the last pass's, run from the same data
/// without the clicks, undid them (a layout picked from the menu went back to
/// the one before whenever its panels were new), and keeping the first would
/// lose what a later pass finishes (a drop). One pass sees each input once;
/// a new grid is sized a frame late.
pub fn one_pass_a_frame(ctx: &egui::Context) {
    ctx.options_mut(|o| o.max_passes = std::num::NonZeroUsize::MIN);
}

/// Keep Nida dark whatever the Mac's appearance. Its colours are made for a
/// dark window, and it starts dark: the window says nothing of the Mac's
/// appearance until it changes. When it changed while Nida ran, egui took
/// it up — to light, its own light look, whitish around the dark tiles,
/// until Nida was opened again.
pub fn always_dark(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
}

/// Put the windows at `zoom`, between frames: the one ⌘+ and ⌘− left their
/// screen at — at start, or as the control window comes onto another
/// screen. Put into egui's options, not asked of egui: asked, it takes the
/// zoom up as the next frame starts — after that frame was sized for the
/// zoom before — and at start rescales a window it has not been told the
/// size of.
pub fn zoom_now(ctx: &egui::Context, zoom: f32) {
    ctx.options_mut(|o| o.zoom_factor = zoom);
}

/// The zoom ⌘+, ⌘− or ⌘0 pressed in this pass asks for: egui's own keys
/// and steps, taken here — last in a window's pass, where egui takes them
/// — rather than left to egui, which holds the change back until the next
/// pass starts. Held so it is no screen's yet: the control window moved
/// onto another meanwhile, it landed there and was kept as that screen's.
/// Taken here it is the windows' at once ([`zoom_now`]), on the screen it
/// was pressed on. egui's own turn at the keys comes after, and finds none.
pub fn zoom_asked(ctx: &egui::Context) -> Option<f32> {
    use super::window_choices::zoom_stepped;
    use egui::gui_zoom::kb_shortcuts::{ZOOM_IN, ZOOM_IN_SECONDARY, ZOOM_OUT, ZOOM_RESET};
    // Each taken, whichever is acted on: one left would be egui's.
    let pressed = |keys: &egui::KeyboardShortcut| ctx.input_mut(|i| i.consume_shortcut(keys));
    let reset = pressed(&ZOOM_RESET);
    let plus = pressed(&ZOOM_IN);
    let equals = pressed(&ZOOM_IN_SECONDARY);
    let minus = pressed(&ZOOM_OUT);
    let now = ctx.zoom_factor();
    if reset {
        Some(1.0)
    } else if minus {
        Some(zoom_stepped(now, -0.1))
    } else if plus || equals {
        Some(zoom_stepped(now, 0.1))
    } else {
        None
    }
}

impl UIActions {
    pub fn new() -> Self {
        Self {
            commands: Vec::new(),
            session: UISession::new(),
        }
    }

    /// Whether this frame's actions include any undoable mutation carried by a
    /// non-command field. Source-deck adds, deck remove/move/reorder, channel
    /// add, effects, presets, and mixer edits now flow through `commands` and
    /// are gated by `batch_has_undoable`. Only two irreducible residuals remain
    /// here: the async shader load (`shader_to_add`, resolved off-frame and thus
    /// never on `commands`) and channel removal (`remove_channel`, kept a field
    /// so the runner can fix up UI selection with the removed index).
    pub fn has_undoable_action(&self) -> bool {
        self.session.shader_to_add.is_some()
            || self.session.remove_channel.is_some()
            // Files dropped beside the inputs make inputs: in the frame's one
            // undo with a PowerPoint deck dropped with them, made by its
            // command. Not when none can make one.
            || self
                .session
                .files_as_inputs
                .iter()
                .any(|f| crate::deck::media::MediaKind::of(f).is_some())
    }

    /// Whether this frame's actions include any undoable *stage* mutation
    /// (surface geometry/warp/holes/combine/reorder, surface→output
    /// assignments, or authored dome changes).
    ///
    /// Deliberately excludes non-authored actions on the same collections:
    /// output-window lifecycle (create/remove/reposition) and dome preview
    /// camera navigation (rotate/zoom/reset) are live/venue controls, not
    /// stage-editor edits, so they must not create history entries.
    ///
    /// Does NOT distinguish continuous vs discrete edits — gesture collapsing is
    /// handled by the `gesture_active` edge in the runner.
    pub fn has_undoable_stage_action(&self) -> bool {
        self.session.dome_actions.iter().any(|a| {
            !matches!(
                a,
                DomeAction::RotateCamera { .. }
                    | DomeAction::ZoomCamera { .. }
                    | DomeAction::ResetCamera
            )
        })
    }
}

/// Drag payload types for library drag-and-drop
#[derive(Debug, Clone)]
pub enum LibraryDrag {
    /// Generator shader from library (registry index)
    Generator(usize),
    /// Effect/filter shader from library (registry index)
    Effect(usize),
    /// Camera device from library (`CameraId`)
    Camera(crate::camera::CameraId),
    /// Depth sensor from library (`DepthSensorId`)
    DepthSensor(crate::depth::DepthSensorId),
    /// Screen or window capture target, addressed by name rather than by
    /// platform handle so the payload stays valid across a rescan.
    ScreenCapture(crate::scene::CaptureTargetConfig),
    /// Varda's own program or a channel composite. See spec/program-tap.md.
    Tap(crate::scene::TapSourceConfig),
    /// NDI network source (source name)
    Ndi(String),
    /// Syphon server (server name)
    Syphon(String),
    /// SRT network source (url, mode)
    Srt(String, crate::stream::SrtMode),
    /// HLS stream source (url)
    Hls(String),
    /// DASH stream source (url)
    Dash(String),
    /// RTMP stream source (url, mode)
    Rtmp(String, crate::stream::RtmpMode),
    /// HTML content source (url)
    Html(String),
    /// Deck preset from library (index into `preset_library.deck_presets`)
    DeckPreset(usize),
    /// Channel preset from library (index into `preset_library.channel_presets`)
    ChannelPreset(usize),
}

/// Drag payload for moving a deck to another channel or reordering it within
/// its own. Named by UUID because the payload is set on drag start and read on
/// release: the deck's index can shift in between.
#[derive(Debug, Clone, PartialEq)]
pub struct DeckDrag {
    pub deck_uuid: String,
}

/// Drag payload for effect reordering within a chain. The chain is named by
/// UUID because the payload outlives the frame it was created in — the drop is
/// applied after release, by which point an index could name another entity.
#[derive(Debug, Clone, PartialEq)]
pub enum EffectDrag {
    /// Deck effect: (`deck_uuid`, `effect_idx`)
    Deck(String, usize),
    /// Channel effect: (`channel_uuid`, `effect_idx`)
    Channel(String, usize),
    /// Master effect: (`effect_idx`)
    Master(usize),
}

/// Drag payload for reordering steps within a sequence (bottom bar only)
#[derive(Debug, Clone, PartialEq)]
pub struct SequenceStepDrag {
    pub sequence_uuid: String,
    pub step_idx: usize,
}

/// Helper to extract params from `ShaderParams` for UI display
pub fn collect_params(params: &ShaderParams) -> Vec<ParamUIInfo> {
    params
        .param_order
        .iter()
        .filter_map(|name| {
            let value = params.values.get(name)?;
            let def = params.definitions.get(name);
            Some(ParamUIInfo {
                name: name.clone(),
                label: def.and_then(|d| d.label.clone()),
                value: *value,
                min: def.and_then(|d| d.min),
                max: def.and_then(|d| d.max),
                choices: def.and_then(crate::isf::ISFInput::choices),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The theme a context takes after the Mac's appearance turns light.
    fn after_a_switch_to_light(ctx: &egui::Context) -> egui::Theme {
        let input = egui::RawInput {
            system_theme: Some(egui::Theme::Light),
            ..Default::default()
        };
        ctx.run_ui(input, |_| {}).textures_delta.clear();
        ctx.theme()
    }

    /// Files dropped beside the inputs are in the frame's one undo — with
    /// the input a PowerPoint deck dropped with them makes by its command —
    /// unless none of them can make an input.
    #[test]
    fn files_dropped_as_inputs_are_undone_with_the_frame() {
        let mut actions = UIActions::new();
        actions.session.files_as_inputs = vec!["/show/notes.pdf".into()];
        assert!(!actions.has_undoable_action(), "nothing it can make");
        actions
            .session
            .files_as_inputs
            .push("/show/slide 1.png".into());
        assert!(actions.has_undoable_action());
    }

    #[test]
    fn nida_stays_dark_when_the_mac_turns_light() {
        let plain = egui::Context::default();
        assert_eq!(
            after_a_switch_to_light(&plain),
            egui::Theme::Light,
            "precondition: egui follows the Mac"
        );
        let ctx = egui::Context::default();
        always_dark(&ctx);
        assert_eq!(after_a_switch_to_light(&ctx), egui::Theme::Dark);
        assert!(ctx.global_style().visuals.dark_mode);
    }

    /// A frame of a 800×600 window on a screen of two pixels a point: the
    /// pixels a point it is drawn at, and the window it is laid out in.
    fn a_frame(ctx: &egui::Context) -> (f32, egui::Rect) {
        let mut input = egui::RawInput {
            screen_rect: Some(a_window()),
            ..Default::default()
        };
        input
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(2.0);
        let mut laid_out_in = egui::Rect::NOTHING;
        let mut output = ctx.run_ui(input, |ui| laid_out_in = ui.ctx().content_rect());
        output.textures_delta.clear();
        (output.pixels_per_point, laid_out_in)
    }

    fn a_window() -> egui::Rect {
        egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))
    }

    /// Nida starts at the zoom its screen was left at: there before a frame
    /// — the runner sizes the first by it — and that frame is laid out at
    /// it, in its window. Asked of egui as ⌘+ asks, it was neither. And so
    /// for the frame after the control window comes onto another screen.
    #[test]
    fn the_first_frame_is_laid_out_at_the_zoom_nida_starts_at() {
        let asked = egui::Context::default();
        asked.set_zoom_factor(1.5);
        assert_eq!(asked.zoom_factor(), 1.0, "precondition: not yet");
        assert_ne!(a_frame(&asked).1, a_window(), "precondition");

        let ctx = egui::Context::default();
        zoom_now(&ctx, 1.5);
        assert_eq!(ctx.zoom_factor(), 1.5);
        assert_eq!(a_frame(&ctx), (3.0, a_window()));

        zoom_now(&ctx, 0.5);
        assert_eq!(ctx.zoom_factor(), 0.5);
        assert_eq!(a_frame(&ctx), (1.0, a_window()));
    }

    /// A pass with `keys` pressed, ⌘ held: the zoom they ask for, taken
    /// last in it.
    fn zoom_asked_with(ctx: &egui::Context, keys: &[egui::Key]) -> Option<f32> {
        let modifiers = egui::Modifiers::COMMAND;
        let events = keys.iter().map(|&key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        });
        let input = egui::RawInput {
            events: events.collect(),
            ..Default::default()
        };
        let mut asked = None;
        ctx.run_ui(input, |ui| asked = zoom_asked(ui.ctx()))
            .textures_delta
            .clear();
        asked
    }

    /// ⌘+ (and ⌘=), ⌘− and ⌘0 ask for a zoom in the pass they are pressed
    /// in — egui's steps, within its range — and are not egui's after: it
    /// holds no change back for the next pass, which would land on
    /// whichever screen the control window is on by then.
    #[test]
    fn the_zoom_keys_are_taken_in_the_pass_they_are_pressed_in() {
        use egui::Key::{Equals, Minus, Num0, Plus};
        let ctx = egui::Context::default();
        assert_eq!(zoom_asked_with(&ctx, &[]), None);
        for (keys, from, asked) in [
            (&[Plus][..], 1.0, 1.1),
            (&[Equals], 1.0, 1.1),
            (&[Plus, Equals], 1.0, 1.1),
            (&[Minus], 1.0, 0.9),
            (&[Num0], 1.7, 1.0),
            (&[Plus, Minus], 1.5, 1.4),
            (&[Plus, Minus, Num0], 1.5, 1.0),
            (&[Plus], 5.0, 5.0),
            (&[Minus], 0.2, 0.2),
            (&[Plus], 1.23, 1.3),
        ] {
            zoom_now(&ctx, from);
            assert_eq!(zoom_asked_with(&ctx, keys), Some(asked), "{keys:?} at {from}");
            assert_eq!(ctx.zoom_factor(), from, "asked, not done here");
            // egui's turn at the keys found none: nothing lands a pass on.
            assert_eq!(zoom_asked_with(&ctx, &[]), None);
            assert_eq!(ctx.zoom_factor(), from, "{keys:?}: none held back by egui");
        }
        // Precondition: left to egui, the change waits for the next pass.
        zoom_now(&ctx, 1.0);
        let input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: Plus,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            }],
            ..Default::default()
        };
        ctx.run_ui(input, |_| {}).textures_delta.clear();
        assert_eq!(ctx.zoom_factor(), 1.0);
        ctx.run_ui(egui::RawInput::default(), |_| {}).textures_delta.clear();
        assert_eq!(ctx.zoom_factor(), 1.1);
    }
}
