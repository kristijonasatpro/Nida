//! `UIRunner` — windowed delivery layer for the Varda engine.
//!
//! Owns the window, egui state, blit pipeline, texture registrations, and `WindowSurface`.
//! The engine (`VardaApp`) is owned here and driven each frame.
//! For headless operation (HTTP API, CLI), this module is simply not used.

use crate::app::render::{DeckLoadResult, FileDialogKind, FileDialogResult};
use crate::app::{AppConfig, VardaApp};
use crate::renderer::context::{GpuContext, WindowSurface};
use crate::usecases::ui;

use winit::{
    event_loop::{ActiveEventLoop, EventLoop},
    window::{Window, WindowId},
};

mod camera_detect;
mod clock_maker;
mod deck_load;
mod detect;
mod drag_position;
mod engine_thread;
mod event_loop;
mod monitor_frames;
mod frame_mix;
mod panel_windows;
mod preview;
mod shows;
mod vsync;

pub(crate) use event_loop::WindowHost;

use preview::PreviewEncoder;

use deck_load::{apply_deck_texture_outcomes, register_deck_preview_texture, DeckLoadTargets};
use detect::{spawn_detect_thread, DetectRequest, DetectResponse};

// The flags are unrelated (a frame due, a detection under way, a gesture, the
// show saved on the way out), not one state enum.
#[allow(clippy::struct_excessive_bools)]
pub struct UIRunner {
    // ── Session config (CLI flags + workspace defaults) ──────────────
    config: AppConfig,

    // ── Window / egui state (delivery layer) ────────────────────────
    window: Option<&'static Window>,
    window_surface: Option<WindowSurface>,
    egui_ctx: egui::Context,
    egui_state: Option<egui_winit::State>,
    egui_renderer: Option<egui_wgpu::Renderer>,
    preview_encoder: Option<PreviewEncoder>,
    /// The textures this frame's UI draws, tessellated: the previews to
    /// encode (see `encode_previews`).
    textures_drawn: std::collections::HashSet<egui::TextureId>,
    /// The channels whose picture — the channel's, or a layer's of it — the
    /// windows drew last frame (see `visible_tiles`).
    visible_tiles: Vec<usize>,
    /// The decks whose thumbnails the windows drew last frame, by UUID (see
    /// `previewed_decks`).
    previewed_decks: Vec<String>,
    /// The channels the UI showed big or under the pointer last frame, by
    /// UUID (see `UISession::shown_full`): drawn at the show's rate.
    shown_full: Vec<String>,
    /// What a hold of the engine did besides its timed parts — the
    /// commands it ran (see `report_long_hold`).
    hold_notes: Vec<String>,
    /// When a long hold was last said.
    long_hold_reported: Option<std::time::Instant>,
    /// The control window minimised or covered (macOS says): what it draws
    /// is not seen.
    ui_occluded: bool,
    /// The largest each texture was drawn at, in pixels: the size its
    /// preview is made (see `PreviewEncoder::target_size`).
    drawn_px: std::collections::HashMap<egui::TextureId, [u32; 2]>,
    deck_preview_textures: std::collections::HashMap<String, egui::TextureId>,
    /// A folder picker for recordings, open on its own thread.
    record_folder_pick: Option<std::sync::mpsc::Receiver<Option<std::path::PathBuf>>>,
    /// A Show menu dialog (Open…, Save As…), open on its own thread.
    show_pick: Option<shows::PendingPick>,
    /// Wakes the event loop from other threads (the engine thread, after
    /// each frame).
    proxy: Option<winit::event_loop::EventLoopProxy<()>>,
    /// The engine thread has drawn a frame the control window has not shown.
    ui_due: bool,
    /// When the control window last drew a frame.
    last_ui_frame: Option<std::time::Instant>,
    /// What moved in the show at the last frame drawn: how often the next
    /// are drawn (see [`UIRunner::ui_period`]).
    ui_motion: crate::app::state::ui_motion::UiMotion,
    /// When a hand was last on the control window or a panel's window: the
    /// mouse, a key, a scroll, a file dragged.
    last_input: Option<std::time::Instant>,
    /// How soon egui asked to be drawn again at the last frame — an
    /// animation, a blink, a tooltip's delay; `Duration::MAX` for not.
    egui_wants: std::time::Duration,
    /// The wait the frames now drawn were meant to have between them — none
    /// at full rate — and the longer of it and the wait before: a frame
    /// drawn at the idle rate is not taken for a slow one, nor its gap on
    /// screen for a hitch, nor the idle gap before a frame drawn at full
    /// rate again (a hand back on the window).
    ui_frame_period: std::time::Duration,
    ui_frame_allowance: std::time::Duration,
    /// Where the control window's frames' time goes (see `app::frame_parts`).
    ui_parts: crate::app::frame_parts::FrameParts,
    /// Control window frames drawn.
    ui_frames: u32,
    /// What the operator did in a frame the engine could not be had in time
    /// to apply it: applied at the next frame.
    stashed_actions: Option<ui::UIActions>,
    /// When the engine was last not had in time, for a report now and then.
    engine_late_reported: Option<std::time::Instant>,
    /// Test hook: the control window freezes this long once a second —
    /// holding the engine, or not (see [`UiStall`]).
    ui_stall: Option<UiStall>,
    last_ui_stall: Option<std::time::Instant>,
    /// How long each frame is held on the control window, as last set on
    /// its surface.
    ui_frame_hold: Option<f64>,
    /// Whether that hold is off because the window's screen does not fit
    /// the show's rate (see `control_hold`): said in the log when it
    /// changes, either way.
    ui_hold_off_for_screen: bool,
    /// How evenly the control window's frames reached its screen.
    ui_on_screen: crate::renderer::on_screen::OnScreen,
    /// Each control frame presented and not yet reported on screen: the wait
    /// it was drawn for (see `ui_frame_allowance`), oldest first — macOS
    /// reports frames a little later, after the rate may have changed.
    ui_presented_allowances: std::collections::VecDeque<f64>,
    /// The control window's frames waiting to be shown, and the most seen
    /// since the last report.
    ui_queue: crate::renderer::on_screen::Waiting,
    ui_waiting_most: u64,
    /// The control window's screen held at the show's rate (see
    /// `crate::screen_rate`).
    screen_rate: crate::screen_rate::ScreenRate,
    /// What keeping it needs, read while the show was held: the output
    /// windows' screens, the show's rate, and whether it is wanted (see
    /// `keep_screen_rate`).
    screen_rate_asked: Option<(Option<Vec<u32>>, u32, bool)>,
    /// The output whose window covers the control window's screen, as the
    /// show last said (see `note_over_controls`).
    over_controls: Option<crate::app::OverControls>,
    /// What was done to it, to tell the show.
    screen_rate_kept: Option<crate::screen_rate::Kept>,
    night_shift: crate::night_shift::NightShift,
    /// Night Shift as the show last asked: outputs on screens, and keeping
    /// it off for them wanted (see `keep_night_shift`).
    night_shift_asked: Option<(bool, bool)>,
    /// What was done to Night Shift, to tell the show.
    night_shift_kept: Option<crate::night_shift::Kept>,
    /// Shows opened lately, for the Show menu.
    recent_shows: std::sync::Arc<Vec<std::path::PathBuf>>,
    /// The show folder the window is named after (see `show_changed`).
    named_after: std::path::PathBuf,
    /// How many shows had been opened by name when the Recent list was
    /// last kept (see `VardaApp::shows_named`).
    shows_named: u64,
    /// Where the Recent list is kept (see `shows::recent_file`).
    recent_file: Option<std::path::PathBuf>,
    /// The saved layouts' writes on their way.
    layout_writes: LayoutWrites,
    channel_preview_textures: std::collections::HashMap<usize, egui::TextureId>,
    output_preview_textures: std::collections::HashMap<usize, egui::TextureId>,
    main_output_texture: Option<egui::TextureId>,
    /// The Main and Preview monitors' frames as the window shows them, and
    /// the texture of each this frame (see `pick_monitor_frames`).
    monitor_picker: monitor_frames::Picker,
    monitor_picked: [Option<egui::TextureId>; 2],
    /// The window's screen and the show are such that the monitors may mix
    /// frames (see `frame_mix` and [`mixing_for`]): the window is presented
    /// in step with its screen for as long as this holds — not only while
    /// pictures move, for a change of that costs the outputs frames.
    mixing: Option<Mixing>,
    /// The pass that mixes two frames (made at start: see
    /// `sync_preview_registrations`).
    frame_mixer: Option<frame_mix::FrameMixer>,
    /// The refreshes of the window's screen, counted from a moment of its
    /// own while frames are mixed: that moment, and how many had passed
    /// when the monitors' frames were last picked (see [`MixClock`]).
    mix_clock: Option<MixClock>,
    /// Pictures last moved in the show: the window keeps drawing at each
    /// refresh for [`MIXING_LINGERS`] after (see [`Self::mixing_now`]).
    pictures_moved_at: Option<std::time::Instant>,
    /// The window left off drawing at each refresh though it might: its
    /// screen gave it no frame, or kept it waiting (see [`MixingRest`]).
    mixing_rest: MixingRest,
    /// How the monitors' frames were last picked — mixed, or what kept them
    /// from it: what the readings say, so they say it of the frame drawn.
    mixing_picked: crate::engine::MonitorsMixing,
    /// The Preview monitor was drawn last frame (it says so — its texture
    /// is a tile's too, until its frames come).
    preview_monitor_shown: bool,
    dome_preview_renderer: Option<crate::renderer::dome_preview::DomePreviewRenderer>,
    dome_preview_texture: Option<egui::TextureId>,
    // Camera detection mode state
    camera_detect_texture: Option<egui::TextureId>,
    /// The camera's view it shows: another when the camera's picture is
    /// (another size, ten bits turned on or off), and it is pointed there.
    camera_detect_view: Option<wgpu::TextureView>,
    camera_detect_camera_id: Option<crate::camera::CameraId>,
    camera_detect_contours: Vec<crate::surface::detect::DetectedContour>,
    // Background detection thread channels
    detect_req_tx: std::sync::mpsc::Sender<DetectRequest>,
    detect_res_rx: std::sync::mpsc::Receiver<DetectResponse>,
    detect_in_flight: bool,
    main_window_id: Option<WindowId>,

    // ── UI-consumer-owned layout/selection state ─────────────────────
    layout: super::UILayoutState,
    /// What the selection was on, by UUID, as the last frame ended: found
    /// again as the next starts, wherever the API has moved it meanwhile.
    selection_anchor: super::state::SelectionAnchor,
    /// The channels this frame's UI was drawn from: what its clicks'
    /// positions name (see [`settle_selection`]).
    frame_order: super::state::ChannelOrder,
    /// The operator's saved screen layouts, kept for the user.
    saved_layouts: crate::usecases::ui::screen_layout::SavedLayoutStore,
    /// Choices made in windows, kept for the user across shows and runs.
    window_choices: crate::usecases::ui::window_choices::WindowChoiceStore,

    // ── File dialog channel (async, non-blocking) ─────────────────────
    file_dialog_tx: std::sync::mpsc::Sender<FileDialogResult>,
    file_dialog_rx: std::sync::mpsc::Receiver<FileDialogResult>,

    // ── Background deck loading channel (async, non-blocking) ────────
    deck_load_tx: std::sync::mpsc::Sender<DeckLoadResult>,
    deck_load_rx: std::sync::mpsc::Receiver<DeckLoadResult>,
    /// Number of deck loads currently in-flight on background threads
    pending_deck_loads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    deck_load_targets: DeckLoadTargets,
    /// Inputs made for files still loading, each removed again if its file
    /// fails to open.
    inputs_awaiting_files: std::collections::HashSet<String>,

    // ── Engine (created after GPU init in resumed()) ─────────────────
    /// The engine, while this thread holds it: always when headless; in the
    /// windowed app, only while the control window borrows it from the
    /// engine thread (see [`engine_thread`]).
    varda: Option<Box<VardaApp>>,
    /// The engine thread, in the windowed app.
    engine: Option<engine_thread::EngineThread>,
    /// The GPU, for the control window to draw with while the engine is on
    /// its own thread.
    gpu: Option<GpuContext>,

    // ── Deferred GPU init (avoids Metal dispatch-queue deadlock on Rosetta/Intel) ──
    gpu_init_handle: Option<std::thread::JoinHandle<anyhow::Result<(GpuContext, WindowSurface)>>>,
    startup_t0: Option<std::time::Instant>,

    // ── Undo/redo ─────────────────────────────────────────────────────
    // The undo/redo timeline itself lives on `VardaApp` (shared with the
    // HTTP/headless command bus). The runner only tracks gesture edges so a
    // continuous stage/warp drag collapses into one undo step.
    /// Previous frame's `gesture_active` flag, for detecting drag start vs.
    /// continuation so a continuous stage/warp drag collapses into one undo step.
    prev_gesture_active: bool,

    // ── Performance: gate publish_state to reduce snapshot overhead ──
    publish_counter: u32,

    // ── HTTP API server (background thread) ──────────────────────────
    api_handle: Option<crate::usecases::api::runner::ApiServerHandle>,

    // ── Adaptive frame pacing (windowed + headless) ────────────────
    /// The ideal start time for the next frame. Advances by `frame_budget`
    /// each frame to maintain a steady cadence. When a frame overshoots its
    /// budget, the anchor snaps forward to `now + budget` to avoid catch-up
    /// bursts.
    cadence_anchor: Option<std::time::Instant>,

    // ── Signal-driven shutdown (SIGINT/SIGTERM) ─────────────────────
    shutdown_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Set once the windowed app has saved the show on its way out (see
    /// `shut_down`), so the window's close and the loop's end save it once.
    shut_down: bool,

    // ── Cached window geometry (avoids XGetGeometry round-trip per frame) ──
    // winit 0.30's Window::inner_size() on X11 issues a synchronous XGetGeometry
    // request every call. egui_winit::State::take_egui_input() calls inner_size()
    // unconditionally, causing a blocking X11 round-trip each frame. We cache
    // the size here, updated from Resized/ScaleFactorChanged events, and bypass
    // take_egui_input() to avoid the stall.
    egui_start_time: std::time::Instant,
    cached_screen_size: winit::dpi::PhysicalSize<u32>,
    cached_scale_factor: f32,
    /// The share of the window's pixels the control window is drawn at (see
    /// `ui_render_scale`): 1, or less on a scaled display mode.
    ui_render_scale: f32,
    /// When the share was last worked out: again every couple of seconds,
    /// a screen's mode changed under a window that did not move.
    ui_render_scale_at: Option<std::time::Instant>,
    /// When the zoom last changed, while its file is still to be handed
    /// over (see `keep_zoom`).
    zoom_changed_at: Option<std::time::Instant>,

    // ── Panels in windows of their own (see `panel_windows`) ─────────
    panel_windows: panel_windows::PanelWindows,
    /// The control window has the keyboard (a panel's window may, too).
    main_focused: bool,
    /// The control window's keys pressed and not let go (see `HeldKeys`).
    main_held: panel_windows::HeldKeys,
}

impl UIRunner {
    pub fn new(config: AppConfig) -> Self {
        // A test's runner never reads or writes this computer's window
        // choices (as its Recent list and saved layouts, below).
        let window_choices = if cfg!(test) {
            crate::usecases::ui::window_choices::WindowChoiceStore::default()
        } else {
            crate::usecases::ui::window_choices::WindowChoiceStore::open_default()
        };
        Self::with_window_choices(config, window_choices)
    }

    /// As [`Self::new`], with the choices kept for the windows — their zoom
    /// among them — as given.
    fn with_window_choices(
        config: AppConfig,
        window_choices: crate::usecases::ui::window_choices::WindowChoiceStore,
    ) -> Self {
        let (file_dialog_tx, file_dialog_rx) = std::sync::mpsc::channel();
        let (deck_load_tx, deck_load_rx) = std::sync::mpsc::channel();
        let (detect_req_tx, detect_req_rx) = std::sync::mpsc::channel();
        let detect_res_rx = spawn_detect_thread(detect_req_rx);
        Self {
            config,
            window: None,
            window_surface: None,
            egui_ctx: {
                let ctx = egui::Context::default();
                ui::one_pass_a_frame(&ctx);
                ui::always_dark(&ctx);
                // The windows — the panels' own too, which share it — at
                // the zoom they were left at, from the first frame on: the
                // control window's screen's, once it has one (`on_screen`).
                ui::zoom_now(&ctx, window_choices.zoom());
                ctx
            },
            egui_state: None,
            egui_renderer: None,
            preview_encoder: None,
            textures_drawn: std::collections::HashSet::new(),
            visible_tiles: Vec::new(),
            previewed_decks: Vec::new(),
            shown_full: Vec::new(),
            hold_notes: Vec::new(),
            long_hold_reported: None,
            ui_occluded: false,
            drawn_px: std::collections::HashMap::new(),
            deck_preview_textures: std::collections::HashMap::new(),
            record_folder_pick: None,
            show_pick: None,
            proxy: None,
            ui_due: false,
            last_ui_frame: None,
            ui_motion: crate::app::state::ui_motion::UiMotion::default(),
            last_input: None,
            egui_wants: std::time::Duration::ZERO,
            ui_frame_period: std::time::Duration::ZERO,
            ui_frame_allowance: std::time::Duration::ZERO,
            ui_parts: crate::app::frame_parts::FrameParts::of("control window"),
            ui_frames: 0,
            stashed_actions: None,
            engine_late_reported: None,
            ui_stall: UiStall::from_env(),
            last_ui_stall: None,
            ui_frame_hold: None,
            ui_hold_off_for_screen: false,
            ui_on_screen: crate::renderer::on_screen::OnScreen::default(),
            ui_presented_allowances: std::collections::VecDeque::new(),
            ui_queue: crate::renderer::on_screen::Waiting::default(),
            ui_waiting_most: 0,
            screen_rate: crate::screen_rate::ScreenRate::default(),
            screen_rate_asked: None,
            over_controls: None,
            screen_rate_kept: None,
            night_shift: crate::night_shift::NightShift::default(),
            night_shift_asked: None,
            night_shift_kept: None,
            recent_shows: std::sync::Arc::default(),
            named_after: std::path::PathBuf::new(),
            shows_named: 0,
            // A test's runner never reads or writes this computer's Recent
            // list, saved layouts or window choices: a first frame names the
            // window after its scratch show, which put that show at the head
            // of the operator's list for Nida to reopen.
            recent_file: if cfg!(test) {
                None
            } else {
                crate::app::shows::recent_file()
            },
            layout_writes: LayoutWrites::default(),
            channel_preview_textures: std::collections::HashMap::new(),
            output_preview_textures: std::collections::HashMap::new(),
            main_output_texture: None,
            monitor_picker: monitor_frames::Picker::default(),
            monitor_picked: [None, None],
            mixing: None,
            frame_mixer: None,
            mix_clock: None,
            pictures_moved_at: None,
            mixing_rest: MixingRest::default(),
            mixing_picked: crate::engine::MonitorsMixing::Off,
            preview_monitor_shown: false,
            dome_preview_renderer: None,
            dome_preview_texture: None,
            camera_detect_texture: None,
            camera_detect_view: None,
            camera_detect_camera_id: None,
            camera_detect_contours: Vec::new(),
            detect_req_tx,
            detect_res_rx,
            detect_in_flight: false,
            main_window_id: None,
            layout: super::UILayoutState::default(),
            selection_anchor: super::state::SelectionAnchor::default(),
            frame_order: super::state::ChannelOrder::default(),
            saved_layouts: if cfg!(test) {
                crate::usecases::ui::screen_layout::SavedLayoutStore::default()
            } else {
                crate::usecases::ui::screen_layout::SavedLayoutStore::open_default()
            },
            window_choices,
            file_dialog_tx,
            file_dialog_rx,
            deck_load_tx,
            deck_load_rx,
            pending_deck_loads: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            deck_load_targets: DeckLoadTargets::default(),
            inputs_awaiting_files: std::collections::HashSet::new(),
            varda: None,
            engine: None,
            gpu: None,
            gpu_init_handle: None,
            startup_t0: None,
            prev_gesture_active: false,
            publish_counter: 0,
            api_handle: None,
            cadence_anchor: None,
            shutdown_flag: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            shut_down: false,
            egui_start_time: std::time::Instant::now(),
            cached_screen_size: winit::dpi::PhysicalSize::new(0, 0),
            cached_scale_factor: 1.0,
            ui_render_scale: 1.0,
            ui_render_scale_at: None,
            zoom_changed_at: None,
            panel_windows: panel_windows::PanelWindows::default(),
            main_focused: true,
            main_held: panel_windows::HeldKeys::default(),
        }
    }

    /// A saved layout whose file did not land is not kept: the menu as the
    /// file has it, read again here, on the main thread with the engine
    /// not held — the outputs do not wait for it.
    fn take_lost_layouts(&mut self) {
        use std::sync::atomic::Ordering;
        // Not while one is on its way: it will say again when it lands.
        let writes = &self.layout_writes;
        if writes.on_way.load(Ordering::SeqCst) == 0 && writes.lost.swap(false, Ordering::SeqCst) {
            self.saved_layouts.reload();
        }
    }

    /// The panel arrangement the frame left, and saving or forgetting a
    /// named layout — which writes the user's layouts file, so it happens
    /// here rather than in the UI.
    fn apply_screen_layout_actions(&mut self, ui_actions: &mut ui::UIActions) {
        let session = &mut ui_actions.session;
        // A fold is kept with the workspace too.
        let mut changed = session.toggle_collapsed_channel.is_some();
        if let Some(mut screen) = session.screen_layout.take() {
            let old = &self.layout.screen;
            changed = screen.name != old.name
                || screen.locked != old.locked
                || screen.windows != old.windows
                || !crate::usecases::ui::screen_layout::same_arrangement(&screen.dock, &old.dock);
            // A layout chosen puts its panels' windows where it keeps them:
            // one open already is moved there.
            let zoom = self.egui_ctx.zoom_factor();
            for (pane, rect) in placements(&mut screen.windows, zoom) {
                self.panel_windows.place(ui::panels::window_viewport(pane), rect, zoom);
            }
            self.layout.screen = screen;
        }
        // The files below are written in the background, as a save is: the
        // outputs do not wait for the disk (see `persistence::writer`).
        // Said once the file is there.
        if let Some(name) = session.save_layout_as.take() {
            let varda = self.varda.as_deref_mut();
            let said = ui::screen_layout::valid_name(&name)
                .ok()
                .map(|saved| format!("Saved layout \"{saved}\""));
            let writes = self.layout_writes.clone();
            let result =
                self.saved_layouts
                    .save_as_with(&name, &self.layout.screen.dock, &self.layout.screen.windows, |path, text| {
                        let failed = ui::screen_layout::not_saved(path);
                        let then = Some(writes.landing());
                        keep_file(varda, "the saved layouts", path, text, said, failed, then)
                    });
            match result {
                Ok(saved) => {
                    self.layout.screen.name = saved;
                    changed = true;
                }
                Err(e) => {
                    if let Some(varda) = self.varda.as_mut() {
                        varda.notify_error(e);
                    }
                }
            }
        }
        if let Some(name) = session.delete_saved_layout.take() {
            let varda = self.varda.as_deref_mut();
            let said = Some(format!("Deleted layout \"{name}\""));
            let writes = self.layout_writes.clone();
            let result = self.saved_layouts.delete_with(&name, |path, text| {
                let failed = ui::screen_layout::not_saved(path);
                let then = Some(writes.landing());
                keep_file(varda, "the saved layouts", path, text, said, failed, then)
            });
            if let (Err(e), Some(varda)) = (result, self.varda.as_mut()) {
                varda.notify_error(e);
            }
        }
        if let Some(choices) = session.window_choices.take() {
            let varda = self.varda.as_deref_mut();
            let kept = self
                .window_choices
                .set_with(choices, |path, text| keep_windows_choices(varda, path, text));
            self.windows_choices_kept(kept);
        }
        // And the zoom the frame was at, kept in the same file.
        self.keep_zoom(false);
        // A save through the API carries no layout; it uses this one.
        if changed {
            if let Some(varda) = self.varda.as_mut() {
                varda.remember_layout(&self.layout);
            }
        }
    }

    /// The control window is on a screen of `kind` — at start, before a
    /// frame is laid out, or come onto it since: the windows, the panels'
    /// own too, at the zoom that kind of screen was left at. A kind with
    /// none of its own leaves the zoom as it is. The zoom it leaves a
    /// screen at is that screen's first — a ⌘+ there whose frame's keeping
    /// has not come round yet.
    fn on_screen(&mut self, kind: Option<String>) {
        let at = self.egui_ctx.zoom_factor();
        if let Some(zoom) = self.window_choices.on_screen(kind, at) {
            ui::zoom_now(&self.egui_ctx, zoom);
        }
    }

    /// The control window's pass, the panels' windows' inside it: the UI
    /// laid out from `ui_data`, and what the operator did in it. A zoom
    /// asked for with ⌘+, ⌘− or ⌘0 is the windows' from here — not from
    /// the next pass's start, where egui would have it land, the control
    /// window on another screen by then perhaps (see `ui::zoom_asked`).
    fn ui_pass(
        &mut self,
        raw_input: egui::RawInput,
        ui_data: &ui::UIData,
    ) -> (egui::FullOutput, ui::UIActions) {
        let mut ui_actions = ui::UIActions::new();
        let full_output = self.egui_ctx.run_ui(raw_input, |ui| {
            ui_actions = ui::panels::render_ui(ui, ui_data);
        });
        if let Some(zoom) = ui_actions.session.zoom.take() {
            ui::zoom_now(&self.egui_ctx, zoom);
        }
        (full_output, ui_actions)
    }

    /// The zoom the windows are at (⌘+ / ⌘−) kept for the next run, for
    /// the kind of screen the control window is on: asked every frame, the
    /// file written — as the windows' choices are, in the background —
    /// only when it has changed.
    ///
    /// ⌘+ held down changes it frame after frame: the file is handed over
    /// once the zoom has stood for a moment ([`ZOOM_STANDS`]), not for each
    /// step — or `now`, as Nida quits.
    pub(super) fn keep_zoom(&mut self, now: bool) {
        let zoom = self.egui_ctx.zoom_factor();
        if self.window_choices.hold(zoom) {
            self.zoom_changed_at = Some(std::time::Instant::now());
        }
        if !self.window_choices.unwritten() {
            self.zoom_changed_at = None;
            return;
        }
        let stands = self
            .zoom_changed_at
            .is_none_or(|at| at.elapsed() >= ZOOM_STANDS);
        if !(now || stands) {
            return;
        }
        self.zoom_changed_at = None;
        let varda = self.varda.as_deref_mut();
        let kept = self
            .window_choices
            .write_held_with(|path, text| keep_windows_choices(varda, path, text));
        self.windows_choices_kept(kept);
    }

    /// What came of handing the windows' choices over: one that could not
    /// be holds for this run, and is said.
    fn windows_choices_kept(&mut self, kept: Result<(), String>) {
        let Err(e) = kept else { return };
        log::warn!("{e}");
        if let Some(varda) = self.varda.as_mut() {
            varda.notify_error(e);
        }
    }

    /// Run the UI event loop. Blocks until the window is closed.
    ///
    /// # Errors
    ///
    /// Returns an error if the winit event loop cannot be created (no display
    /// server, or one already exists on this thread), or if the event loop
    /// itself terminates with an error.
    pub fn run(mut self) -> anyhow::Result<()> {
        crate::streaming::try_encoders_meanwhile();
        // Install Ctrl-C handler for graceful shutdown (especially useful in headless)
        let flag = self.shutdown_flag.clone();
        let _ = ctrlc::set_handler(move || {
            log::info!("Received interrupt signal, shutting down...");
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });

        let event_loop = EventLoop::new()?;
        self.proxy = Some(event_loop.create_proxy());
        event_loop
            .run_app(&mut self)
            .map_err(|e| anyhow::anyhow!("Event loop error: {e:?}"))?;
        Ok(())
    }
}

/// How long the zoom must have stood before its file is handed over to be
/// written (see `UIRunner::keep_zoom`).
const ZOOM_STANDS: std::time::Duration = std::time::Duration::from_millis(500);

/// Hand the windows' choices' file to the show's writer, as the saved
/// layouts are (see [`keep_file`]): written in the background, the outputs
/// not waiting for the disk — or, with no engine to hand it to and no show
/// to hold, now.
fn keep_windows_choices(
    varda: Option<&mut VardaApp>,
    path: &std::path::Path,
    text: String,
) -> Result<(), String> {
    let failed = ui::window_choices::not_kept(path);
    keep_file(varda, "the windows' choices", path, text, None, failed, None)
}

/// The panels' windows a layout chosen wants put where it keeps them, each
/// with its place in points at `zoom` — the windows' now, whatever zoom the
/// place was kept at; asked once, and not again.
fn placements(
    windows: &mut [ui::screen_layout::PaneWindow],
    zoom: f32,
) -> Vec<(ui::screen_layout::Pane, [f32; 4])> {
    let mut wanted = Vec::new();
    for window in windows.iter_mut().filter(|w| w.place) {
        if let Some(rect) = window.rect_at(zoom) {
            wanted.push((window.pane, rect));
        }
        window.place = false;
    }
    wanted
}

/// Hand a file of Nida's own to the show's writer (see
/// `VardaApp::keep_file`) — or, with no engine to hand it to, write it now.
fn keep_file(
    varda: Option<&mut VardaApp>,
    label: &str,
    path: &std::path::Path,
    text: String,
    said: Option<String>,
    failed: String,
    then: Option<crate::persistence::writer::Then>,
) -> Result<(), String> {
    let Some(varda) = varda else {
        return path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .map_err(anyhow::Error::from)
            .and_then(|()| crate::persistence::atomic_write(path, &text))
            .map_err(|e| format!("{failed}: {e}"));
    };
    varda.keep_file(label, path, text, said, failed, then);
    Ok(())
}

/// The saved layouts' writes on their way: how many, and whether the last
/// to land did not — the menu is then read again from the file, once none
/// is on its way (see `UIRunner::take_lost_layouts`).
#[derive(Clone, Default)]
struct LayoutWrites {
    on_way: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    lost: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl LayoutWrites {
    /// One more on its way; what to tell once it has landed. The last to
    /// land decides: one that failed leaves the file as it was; one that
    /// landed wrote the whole list as it is here, an earlier failure's
    /// change and all.
    fn landing(&self) -> crate::persistence::writer::Then {
        use std::sync::atomic::Ordering;
        self.on_way.fetch_add(1, Ordering::SeqCst);
        let writes = self.clone();
        Box::new(move |landed| {
            if writes.on_way.fetch_sub(1, Ordering::SeqCst) == 1 {
                writes
                    .lost
                    .store(!landed.errors.is_empty(), Ordering::SeqCst);
            }
        })
    }
}

/// Each `MoveChannel` among `commands`: the channel, where it is, and where
/// it will be once moved.
fn channel_moves(
    varda: &VardaApp,
    commands: &[crate::engine::EngineCommand],
) -> Vec<(String, usize, usize)> {
    let mut order: Vec<String> = varda
        .mixer_ref()
        .channels()
        .iter()
        .map(|c| c.uuid().to_string())
        .collect();
    let mut moves = Vec::new();
    for command in commands {
        if let crate::engine::EngineCommand::MoveChannel {
            channel_uuid,
            before_channel_uuid,
        } = command
        {
            if let Some((from, to)) =
                super::state::move_target(&order, channel_uuid, before_channel_uuid.as_deref())
            {
                let uuid = order.remove(from);
                order.insert(to, uuid);
                moves.push((channel_uuid.clone(), from, to));
            }
        }
    }
    moves
}

/// The selection kept on what the operator had selected — `selected`, by
/// UUID from the channels the frame was drawn from — wherever that is in
/// the show now. Held by position, an undo or redo, a layer moved into
/// another input, or the API reordering channels while the frame was drawn
/// left it on whichever channel took that place, and the next take sent
/// that one.
fn settle_selection(
    layout: &mut super::UILayoutState,
    selected: &super::state::SelectionAnchor,
    varda: &VardaApp,
) {
    layout.reanchor(
        selected,
        &super::state::ChannelOrder::of(varda.mixer_ref().channels()),
    );
}

/// Whether this frame's mutations deserve their own undo entry.
///
/// A held drag reports a mutation on every frame it moves, so only the frame
/// that *starts* the gesture takes a snapshot. Without this a single region drag
/// would fill the fifty-deep history by itself and undo would rewind the show a
/// pixel at a time.
fn wants_history_snapshot(
    prev_gesture_active: &mut bool,
    dirty: bool,
    gesture_active: bool,
) -> bool {
    let continuation = gesture_active && *prev_gesture_active;
    *prev_gesture_active = gesture_active;
    dirty && !continuation
}

/// A command's name — its kind, without what it carries: its `Debug` cut
/// off at the name's end, so a command carrying a whole list does not
/// write it out (Codex: every lower-third row, each slider move).
fn command_name(command: &crate::engine::EngineCommand) -> String {
    use std::fmt::Write as _;
    /// Takes the name, then refuses the rest — which ends the formatting.
    struct NameOnly(String);
    impl std::fmt::Write for NameOnly {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            if let Some(end) = s.find(|c: char| !c.is_alphanumeric() && c != '_') {
                self.0.push_str(&s[..end]);
                Err(std::fmt::Error)
            } else {
                self.0.push_str(s);
                Ok(())
            }
        }
    }
    let mut name = NameOnly(String::new());
    let _ = write!(name, "{command:?}");
    name.0
}

/// A hold of the engine this long holds up the outputs' frame: said.
const LONG_HOLD: std::time::Duration = std::time::Duration::from_millis(10);

/// Where a hold went: each part's time now less what it had before it,
/// longest first, the notable ones.
fn held_parts(before: &[(String, f32)], now: &[(String, f32)]) -> String {
    let mut parts: Vec<(&str, f32)> = now
        .iter()
        .map(|(name, ms)| {
            let had = before.iter().find(|(b, _)| b == name).map_or(0.0, |(_, ms)| *ms);
            (name.as_str(), ms - had)
        })
        .filter(|(_, ms)| *ms >= 0.5)
        .collect();
    parts.sort_by(|a, b| b.1.total_cmp(&a.1));
    if parts.is_empty() {
        return "no part over half a millisecond".to_string();
    }
    parts
        .iter()
        .map(|(name, ms)| format!("{name} {ms:.1}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Where the channels of `uuids` are now (those still there).
fn channels_of(channels: &[crate::channel::Channel], uuids: &[String]) -> Vec<usize> {
    uuids
        .iter()
        .filter_map(|uuid| channels.iter().position(|c| c.uuid() == uuid))
        .collect()
}

/// The channels the control window watches at the show's rate: the cued
/// one(s), and those it shows big or under the pointer.
fn watched_now(layout: &super::UILayoutState, shown_full: &[usize]) -> Vec<usize> {
    let mut watched = layout.preview_channels();
    for &ch in shown_full {
        if !watched.contains(&ch) {
            watched.push(ch);
        }
    }
    watched
}

/// The channels whose picture the windows drew — the channel's own tile, or
/// a layer's of it — from the textures drawn and what each preview texture
/// is of.
fn visible_tiles(
    drawn: &std::collections::HashSet<egui::TextureId>,
    channel_textures: &std::collections::HashMap<usize, egui::TextureId>,
    deck_textures: &std::collections::HashMap<String, egui::TextureId>,
    channels: &[crate::channel::Channel],
) -> Vec<usize> {
    let mut seen: Vec<usize> = channel_textures
        .iter()
        .filter(|(_, texture)| drawn.contains(texture))
        .map(|(ch, _)| *ch)
        .collect();
    for (ch, channel) in channels.iter().enumerate() {
        let layer_seen = channel.decks.iter().any(|slot| {
            deck_textures
                .get(slot.deck.uuid())
                .is_some_and(|texture| drawn.contains(texture))
        });
        if layer_seen && !seen.contains(&ch) {
            seen.push(ch);
        }
    }
    seen.sort_unstable();
    seen
}

/// The decks, by UUID, whose thumbnails were among the textures `drawn`.
fn previewed_decks(
    drawn: &std::collections::HashSet<egui::TextureId>,
    deck_textures: &std::collections::HashMap<String, egui::TextureId>,
) -> Vec<String> {
    let mut seen: Vec<String> = deck_textures
        .iter()
        .filter(|(_, texture)| drawn.contains(texture))
        .map(|(uuid, _)| uuid.clone())
        .collect();
    seen.sort_unstable();
    seen
}

/// The kind of screen `monitor` is, for the zoom kept for each kind (see
/// `window_choices::screen_key`).
fn screen_kind(monitor: Option<&winit::monitor::MonitorHandle>) -> Option<String> {
    let monitor = monitor?;
    let size = monitor.size();
    ui::window_choices::screen_key(size.width, size.height, monitor.scale_factor())
}

/// The share of its pixels a window on `monitor` is drawn at: on a scaled
/// display mode — a 4K panel set to look like 2560×1440 is drawn at
/// 5120×2880 and scaled down by macOS — the panel's own pixels, no more
/// than it shows (Max5 measured the control window's drawing at 5K costing
/// the Studio a third of its GPU); else 1. `NIDA_FULL_RES_UI=1` keeps 1.
fn ui_render_scale(monitor: Option<&winit::monitor::MonitorHandle>) -> f32 {
    if std::env::var_os("NIDA_FULL_RES_UI").is_some() {
        return 1.0;
    }
    let Some(monitor) = monitor else {
        return 1.0;
    };
    let Some((panel, _)) = crate::app::screens::panel_of(monitor) else {
        return 1.0;
    };
    draw_share(panel, monitor.size().width, monitor.scale_factor())
}

/// The share of its pixels a window is drawn at on a screen whose panel is
/// `panel` pixels wide, in a mode drawn `drawn` pixels wide at `scale`
/// pixels to a point: the panel's share of a mode macOS scales down — one
/// drawn larger than the panel, and looking no larger than the panel is —
/// and all of any other.
///
/// A "panel" smaller than what the mode looks like is no panel. A screen
/// can name a small mode as its own: an MSI MP161 E2, 1920×1080, names
/// 720×480 — and the control window, drawn at 720 of its 1920 pixels and
/// stretched by macOS, was a blur on it while the show behind was sharp
/// (an operator, on the day of a show, 18 November 2026).
fn draw_share(panel: u32, drawn: u32, scale: f64) -> f32 {
    if !crate::app::screens::scaled_down(panel, drawn, scale) {
        return 1.0;
    }
    #[allow(clippy::cast_precision_loss)]
    let share = panel as f32 / drawn.max(1) as f32;
    if share < 0.99 {
        share.max(0.25)
    } else {
        1.0
    }
}

impl UIRunner {
    /// The control window drawn at the share of its pixels its screen calls
    /// for (see [`ui_render_scale`]), its surface sized to suit — on
    /// starting, and when it is resized, moved or its scale changes. And at
    /// the zoom kept for that kind of screen (see `on_screen`).
    fn apply_ui_render_scale(&mut self) {
        let Some(window) = self.window else {
            return;
        };
        let monitor = window.current_monitor();
        self.ui_render_scale = ui_render_scale(monitor.as_ref());
        self.ui_render_scale_at = Some(std::time::Instant::now());
        let size = window.inner_size();
        self.resize_ui_surface(size);
        self.on_screen(screen_kind(monitor.as_ref()));
    }

    /// The share worked out again if it has not been for a couple of
    /// seconds — a "looks like" mode changed, or a window widened onto
    /// another screen without moving, says nothing to it.
    fn refresh_ui_render_scale(&mut self) {
        if self
            .ui_render_scale_at
            .is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(2))
        {
            self.apply_ui_render_scale();
        }
    }

    /// The control window's surface for a window of `size` pixels, at the
    /// share of them it is drawn at.
    fn resize_ui_surface(&mut self, size: winit::dpi::PhysicalSize<u32>) {
        let scale = self.ui_render_scale;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_precision_loss)]
        let drawn = winit::dpi::PhysicalSize::new(
            ((size.width as f32 * scale).round() as u32).max(1),
            ((size.height as f32 * scale).round() as u32).max(1),
        );
        if let (Some(ws), Some(gpu)) = (&mut self.window_surface, &self.gpu) {
            if ws.size != drawn {
                ws.resize(gpu, drawn);
            }
        }
    }

    /// Complete initialization once GPU context is available.
    /// Called from `resumed()` for headless or from `about_to_wait()` for windowed.
    fn finish_init(
        &mut self,
        gpu: GpuContext,
        win_surface: Option<WindowSurface>,
        startup_t0: std::time::Instant,
        event_loop: &ActiveEventLoop,
    ) {
        // Set up egui for windowed mode
        if let (Some(window_static), Some(ws)) = (self.window, &win_surface) {
            self.cached_screen_size = window_static.inner_size();
            self.cached_scale_factor = window_static.scale_factor() as f32;
            self.egui_start_time = std::time::Instant::now();
            self.egui_state = Some(egui_winit::State::new(
                self.egui_ctx.clone(),
                egui::ViewportId::ROOT,
                window_static,
                Some(window_static.scale_factor() as f32),
                None,
                Some(2 * 1024),
            ));
            self.egui_renderer = Some(egui_wgpu::Renderer::new(
                &gpu.device,
                ws.surface_config.format,
                egui_wgpu::RendererOptions::default(),
            ));
            // Panels in windows of their own: windows of the runner's.
            self.panel_windows.install(&self.egui_ctx);

            // Set the application icon on egui's viewport (controls dock/taskbar icon)
            {
                static ICON_BYTES: &[u8] = include_bytes!("../../../../assets/icon.png");
                if let Ok(img) = image::load_from_memory(ICON_BYTES) {
                    let rgba = img.into_rgba8();
                    let icon_data = egui::IconData {
                        rgba: rgba.as_raw().clone(),
                        width: rgba.width(),
                        height: rgba.height(),
                    };
                    self.egui_ctx
                        .send_viewport_cmd(egui::ViewportCommand::Icon(Some(std::sync::Arc::new(
                            icon_data,
                        ))));
                }
            }
        }
        if let Some(ws) = win_surface {
            self.window_surface = Some(ws);
        }

        // Create engine now that GPU is ready
        log::info!("[STARTUP] Creating engine (audio, MIDI, shaders, mixer)...");
        let mut varda = match VardaApp::new(gpu, &self.config) {
            Ok(mut v) => {
                self.share_shutdown(&mut v);
                Box::new(v)
            }
            Err(e) => {
                log::error!("Failed to initialize engine: {e}");
                event_loop.exit();
                return;
            }
        };
        log::info!(
            "[STARTUP] Engine ready: {} shaders ({:.0?})",
            varda.shader_count(),
            startup_t0.elapsed()
        );
        // What the first REC or STREAM draws with, made ahead (see
        // `VardaApp::make_recording_ahead`).
        varda.make_recording_ahead();

        // The show open last time, unless the command line names one: the
        // app bundle names the show to start with, not the one to keep.
        self.recent_shows = std::sync::Arc::new(
            self.recent_file
                .as_deref()
                .map_or_else(Vec::new, crate::app::shows::recent_shows_in),
        );
        if !self.config.headless && !workspace_on_command_line() {
            if let Some(last) = self.recent_shows.first().cloned() {
                if last != varda.show_folder() {
                    log::info!("[STARTUP] Reopening the last show: {}", last.display());
                    varda.start_in_show(&last);
                }
            }
        }

        // Load workspace (may replace default mixer with saved scene)
        log::info!("[STARTUP] Loading workspace...");
        let loaded = varda.load_workspace();
        if let Some(loaded_layout) = loaded.layout {
            self.layout = loaded_layout;
            self.saved_layouts.reconnect(&mut self.layout.screen);
        }
        for pane in test_panel_windows() {
            self.layout.screen.open_in_window(pane);
        }
        // `load_workspace` clears the engine-owned undo/redo timeline.
        log::info!("[STARTUP] Workspace loaded ({:.0?})", startup_t0.elapsed());

        // The clicker, heard with another app in front: the one learned
        // before read again (nothing is asked of macOS at start).
        if !self.config.headless {
            crate::clicker::start(varda.command_sender());
            // Whether the control window has the keyboard, as macOS has it
            // now: a focus event before this may have come and gone.
            if let Some(window) = self.window {
                crate::clicker::set_focused(window.has_focus());
            }
        }

        // Start HTTP API server on background thread
        if self.api_handle.is_none() {
            self.api_handle = crate::usecases::api::runner::start(
                self.config.api_port,
                varda.command_sender(),
                varda.state_reader(),
            );
            // The log says why, but an app opened from the Finder logs to a
            // file no one is watching: the window says it too, once.
            if self.api_handle.is_none() && !self.config.headless {
                varda.session.notifications.notify_once(
                    "api-off",
                    crate::notifications::NotificationLevel::Warning,
                    api_off(self.config.api_port),
                );
            }
        }

        self.gpu = Some(varda.gpu_context().clone());
        // The library's shaders compiled ahead, in the background, from
        // here: one picked while the show runs is not compiled then.
        varda.warm_pipelines();
        self.apply_ui_render_scale();
        // The show it starts in moves nothing (see `show_moved`).
        self.named_after = varda.show_folder().to_path_buf();
        self.shows_named = varda.shows_named();
        self.varda = Some(varda);

        // Register GPU textures with egui for previews (windowed only)
        if !self.config.headless {
            self.register_preview_textures();
            // A show named on the command line (a test, a one-off) is not
            // one to come back to next time — until it is opened by name
            // (see `show_moved`).
            if !workspace_on_command_line() {
                self.show_changed();
            }
            // Every channel's picture is a tile in the control window: kept
            // drawn, now and then, while off air.
            if let Some(varda) = self.varda.as_mut() {
                varda.set_ui_tiles(true);
            }
            // From here the engine runs on a thread of its own, waking the
            // control window after each frame it draws.
            if let (Some(varda), Some(proxy), Some(gpu)) =
                (self.varda.take(), self.proxy.clone(), self.gpu.clone())
            {
                let proxy = std::sync::Mutex::new(proxy);
                self.engine = Some(engine_thread::EngineThread::start(varda, gpu, move || {
                    if let Ok(proxy) = proxy.lock() {
                        let _ = proxy.send_event(());
                    }
                }));
            }
        }
        log::info!(
            "[STARTUP] Initialization complete ({:.0?})",
            startup_t0.elapsed()
        );
    }

    /// Advance the cadence anchor after a frame completes (render or headless).
    ///
    /// The anchor represents the ideal start time for the next frame. Each call
    /// advances it by one frame budget to maintain a steady cadence. If the
    /// frame overshot its budget (anchor is already in the past), the anchor
    /// snaps forward to `now + budget` instead of trying to catch up — this
    /// prevents the burst-pause pattern where multiple short frames fire in
    /// rapid succession after one long frame.
    fn advance_cadence_anchor(&mut self, target_fps: u32) {
        self.cadence_anchor = engine_thread::next_cadence_anchor(
            self.cadence_anchor,
            target_fps,
            std::time::Instant::now(),
        );
    }

    /// The API's Shutdown and Ctrl-C raise the one flag the loop reads,
    /// windowed or headless (see `about_to_wait`).
    fn share_shutdown(&self, varda: &mut VardaApp) {
        varda.shutdown_requested = std::sync::Arc::clone(&self.shutdown_flag);
    }

    /// Headless render loop — engine processing without UI/egui.
    fn render_headless(&mut self, host: &dyn WindowHost) {
        // The frame's slot on the even cadence the loop sleeps to.
        let slot = self.cadence_anchor;
        let Some(varda) = self.varda.as_mut() else {
            return;
        };

        // Check for shutdown request (from API or SIGINT/SIGTERM)
        if varda
            .shutdown_requested
            .load(std::sync::atomic::Ordering::Relaxed)
            || self
                .shutdown_flag
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            log::info!("Shutdown requested, saving workspace and exiting...");
            if let Err(e) = varda.save_workspace(&self.layout) {
                log::error!("{e}");
            }
            varda.refuse_commands();
            crate::decklink::input::shutdown();
            if let Some(api) = self.api_handle.take() {
                api.shutdown();
            }
            if let Some(kept) = self.night_shift.give_back_now() {
                log::info!("Shutdown: {kept:?}");
            }
            host.exit();
            return;
        }

        varda.update_frame_timing();
        varda.set_frame_refresh_at(slot.filter(|_| varda.target_fps() > 0));
        varda.update_notifications();
        varda.process_commands();
        varda.process_inputs();
        // Per-frame state advances here: after commands, before any render
        // encode. See `VardaApp::advance_frame_state`.
        varda.advance_frame_state();

        // Create pending output windows (API-driven in headless)
        host.create_pending_outputs(varda);
        host.refresh_monitors(varda);
        // Night Shift off while an output is on a screen (see `night_shift`).
        if let Some(kept) = self
            .night_shift
            .keep(varda.outputs_on_screens(), varda.night_shift_off())
        {
            varda.note_night_shift(kept);
        }
        #[cfg(feature = "html")]
        host.create_pending_interactive(varda);

        // Publish the cued channel(s) so off-air previews render live (issue #72).
        let shown = channels_of(varda.mixer_ref().channels(), &self.shown_full);
        varda.set_preview_channels(watched_now(&self.layout, &shown));
        // And the tiles shown: an off-air input is drawn for its tile only
        // while it is seen.
        varda.set_tile_channels(self.visible_tiles.clone());
        varda.set_previewed_decks(self.previewed_decks.clone());
        varda.set_ui_selected_deck(self.layout.selected_deck);

        // GPU render (mixer compositing)
        varda.render_mixer_frame();

        // Push content rotation to domemaster renderer (headless path)
        let c_az = self
            .layout
            .dome_geometry
            .content_azimuth_degrees
            .to_radians();
        let c_el = self
            .layout
            .dome_geometry
            .content_elevation_degrees
            .to_radians();
        let c_roll = self.layout.dome_geometry.content_roll_degrees.to_radians();
        varda.set_domemaster_content_rotation(c_az, c_el, c_roll);

        // Render output windows + publish state
        varda.render_outputs();
        #[cfg(feature = "html")]
        varda.render_interactive();
        self.publish_counter += 1;
        if self.publish_counter.is_multiple_of(10) {
            varda.publish_state();
        }
    }

    /// One frame of the control window, on the main thread.
    ///
    /// The engine draws the show on its own thread (see [`engine_thread`]);
    /// this borrows it twice, briefly: before laying out the UI, to read
    /// what the UI shows, and after, to apply what the operator did. Laying
    /// out the UI and waiting for a frame of its own to draw into, it does
    /// without it — so neither holds up an output.
    fn render(&mut self, event_loop: &ActiveEventLoop) {
        self.take_lost_layouts();
        self.refresh_ui_render_scale();
        let started = std::time::Instant::now();
        self.last_ui_frame = Some(started);
        self.ui_parts.begin(started, None);
        // What the operator did in a frame the engine was not had for.
        if let Some(stashed) = self.stashed_actions.take() {
            let mut actions = Some(stashed);
            if self
                .with_engine("applying what was done", |this| {
                    this.ui_after(actions.take().expect("once"))
                })
                .is_none()
            {
                self.stashed_actions = actions;
                return;
            }
        }
        let Some(Some(ui_data)) =
            self.with_engine("reading the show", |this| this.ui_before(event_loop))
        else {
            return;
        };
        self.keep_screen_rate();
        self.keep_night_shift();
        let Some(window) = self.window else { return };
        self.stall_for_test();

        // 5. Run egui frame
        let t_egui = std::time::Instant::now();
        // Bypass take_egui_input() to avoid an XGetGeometry round-trip every frame.
        // winit 0.30's Window::inner_size() on X11 is a synchronous xcb request;
        // take_egui_input() calls it unconditionally. We replicate what it does
        // using cached values updated from Resized/ScaleFactorChanged events.
        let raw_input = {
            let Some(egui_state) = &mut self.egui_state else {
                return;
            };
            let display_scale = self.cached_scale_factor;
            let pixels_per_point = self.egui_ctx.zoom_factor() * display_scale;
            let w = self.cached_screen_size.width as f32 / pixels_per_point;
            let h = self.cached_screen_size.height as f32 / pixels_per_point;
            let input = egui_state.egui_input_mut();
            input.time = Some(self.egui_start_time.elapsed().as_secs_f64());
            if w > 0.0 && h > 0.0 {
                input.screen_rect = Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(w, h),
                ));
            }
            input.viewport_id = egui::ViewportId::ROOT;
            // Laid out in points as ever (above), drawn at the share of the
            // window's pixels `ui_render_scale` says: egui lays out, draws
            // its letters and tessellates at that density alike.
            input
                .viewports
                .entry(egui::ViewportId::ROOT)
                .or_default()
                .native_pixels_per_point = Some(display_scale * self.ui_render_scale);
            // Files dragged in from another app: give egui the real pointer,
            // which the OS does not send while the drag is running.
            if !input.hovered_files.is_empty() || !input.dropped_files.is_empty() {
                if let Some((x, y)) = self.window.and_then(drag_position::pointer_in_window) {
                    let zoom = f64::from(self.egui_ctx.zoom_factor());
                    input.events.push(egui::Event::PointerMoved(egui::pos2(
                        (x / zoom) as f32,
                        (y / zoom) as f32,
                    )));
                }
            }
            input.take()
        };
        self.panel_windows.begin_frame(self.cached_scale_factor);
        let (mut full_output, mut ui_actions) = self.ui_pass(raw_input, &ui_data);
        // How soon egui wants the next frame, in this window or a panel's.
        self.egui_wants = full_output
            .viewport_output
            .values()
            .map(|v| v.repaint_delay)
            .min()
            .unwrap_or(std::time::Duration::MAX);
        // After the panels' windows' own, whose passes ran inside this one;
        // applied at the next frame painted, should this one not be.
        self.panel_windows
            .push_textures(std::mem::take(&mut full_output.textures_delta));
        self.panel_windows.close_unshown();
        self.make_panel_windows(event_loop, &mut ui_actions);
        {
            let Some(egui_state) = &mut self.egui_state else {
                return;
            };
            egui_state.handle_platform_output(window, full_output.platform_output);
        }
        self.part("ui", t_egui);
        // Tessellated before the previews are encoded: the meshes say which
        // textures this frame draws — on screen, not scrolled or clipped
        // away — and only those previews are encoded.
        let t_part = std::time::Instant::now();
        // (At the share of the window's pixels `ui_render_scale` says — see
        // the input above.)
        let pixels_per_point = full_output.pixels_per_point;
        let paint_jobs = self
            .egui_ctx
            .tessellate(full_output.shapes, pixels_per_point);
        self.textures_drawn.clear();
        self.drawn_px.clear();
        for job in paint_jobs.iter().filter(|_| !self.ui_occluded) {
            if let egui::epaint::Primitive::Mesh(mesh) = &job.primitive {
                self.textures_drawn.insert(mesh.texture_id);
                let size = mesh.calc_bounds().size() * pixels_per_point;
                let size = [size.x.ceil() as u32, size.y.ceil() as u32];
                let largest = self.drawn_px.entry(mesh.texture_id).or_insert(size);
                *largest = [largest[0].max(size[0]), largest[1].max(size[1])];
            }
        }
        // And the panels' windows': their previews are kept up too.
        let (drawn, drawn_px) = (&mut self.textures_drawn, &mut self.drawn_px);
        self.panel_windows.for_each_drawn(|texture, size| {
            drawn.insert(texture);
            let largest = drawn_px.entry(texture).or_insert(size);
            *largest = [largest[0].max(size[0]), largest[1].max(size[1])];
        });

        self.part("ui tessellate", t_part);

        let mut actions = Some(ui_actions);
        let shown = match self.with_engine("applying what was done", |this| {
            this.ui_after(actions.take().expect("once"))
        }) {
            Some(Some(shown)) => shown,
            Some(None) => return,
            // Kept for the next frame, not lost.
            None => {
                self.stashed_actions = actions;
                return;
            }
        };

        self.ui_motion = shown.motion;
        // The control window's own frame: the UI.
        let t_submit = std::time::Instant::now();
        self.submit_frame(&paint_jobs, pixels_per_point, &shown);
        self.part("ui submit", t_submit);
        // A frame's time: the show's — or, while the window draws at each
        // refresh of its screen, a refresh.
        #[allow(clippy::cast_precision_loss)]
        let a_frame_ms = self.mixing_now().map_or(1000.0 / shown.target_fps.max(1) as f32, |mixing| {
            mixing.refresh.as_secs_f32() * 1000.0
        });
        let frame_ms = a_frame_ms.max(self.ui_frame_allowance.as_secs_f32() * 1000.0);
        self.ui_parts.end(std::time::Instant::now(), frame_ms);
    }

    /// The test hook's freeze, once a second (see [`UiStall`]).
    fn stall_for_test(&mut self) {
        let Some(stall) = self.ui_stall else { return };
        if self
            .last_ui_stall
            .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(1))
        {
            return;
        }
        self.last_ui_stall = Some(std::time::Instant::now());
        if stall.holding_engine {
            let _ = self.with_engine("a test's stall", |_| std::thread::sleep(stall.freeze));
        } else {
            std::thread::sleep(stall.freeze);
        }
    }

    /// Borrow the engine for `f`: from the engine thread, waiting for it to
    /// finish a frame if it is in one — or as held here already (headless,
    /// tests, before the engine thread starts). Put back after.
    ///
    /// `None` when the engine thread keeps it past [`ENGINE_PATIENCE`]: this
    /// thread then goes back to macOS's event loop rather than wait on — the
    /// engine thread may be waiting for it (a call only the main thread can
    /// answer, which the engine should never make), and would never finish.
    /// An output has come to cover the control window's screen, or the one
    /// that did has gone from it: what it is and the way out written over
    /// it for some seconds, or taken down (see `crate::app::screens::hint`).
    fn note_over_controls(&mut self, now: Option<crate::app::OverControls>) {
        if self.over_controls == now {
            return;
        }
        match &now {
            Some(over) => {
                log::info!(
                    "Output '{}' covers the control window's screen: Esc in any of Nida's windows takes it off",
                    over.name
                );
                Self::hint_over_controls(over);
            }
            None => crate::app::screens::clear_hint(),
        }
        self.over_controls = now;
    }

    /// The hint over an output that covers the control window's screen, put
    /// up (again).
    pub(super) fn hint_over_controls(over: &crate::app::OverControls) {
        if let Some(display) = over.display {
            crate::app::screens::hint(display, crate::app::over_controls_hint(&over.name));
        }
    }

    fn with_engine<R>(&mut self, what: &'static str, f: impl FnOnce(&mut Self) -> R) -> Option<R> {
        let borrowed = match (&self.engine, &self.varda) {
            (Some(engine), None) => {
                let t = std::time::Instant::now();
                let taken = engine.baton().take_within(Some(ENGINE_PATIENCE));
                self.ui_parts.add("engine wait", t.elapsed());
                match taken {
                    engine_thread::Taken::Engine(app) => self.varda = Some(app),
                    engine_thread::Taken::Late => {
                        self.report_engine_late();
                        return None;
                    }
                    engine_thread::Taken::Closed => {}
                }
                true
            }
            _ => false,
        };
        let before = borrowed.then(|| (std::time::Instant::now(), self.ui_parts.so_far()));
        self.hold_notes.clear();
        let result = f(self);
        if borrowed {
            if let (Some(engine), Some(app)) = (&self.engine, self.varda.take()) {
                engine.baton().put(app);
            }
        }
        if let Some((at, parts)) = before {
            self.report_long_hold(what, at.elapsed(), &parts);
        }
        Some(result)
    }

    /// Say — at most once a second — that the control window held the show
    /// long enough to hold up the outputs, doing what, part by part (Max5:
    /// "ui hold" 20–50 ms frames, to match with the operator's clicks).
    fn report_long_hold(&mut self, what: &str, held: std::time::Duration, before: &[(String, f32)]) {
        if held < LONG_HOLD
            || self.engine.as_ref().is_some_and(engine_thread::EngineThread::starting)
            || self
                .long_hold_reported
                .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(1))
        {
            return;
        }
        self.long_hold_reported = Some(std::time::Instant::now());
        let parts = held_parts(before, &self.ui_parts.so_far());
        let notes = if self.hold_notes.is_empty() {
            String::new()
        } else {
            format!("; {}", self.hold_notes.join(", "))
        };
        log::warn!(
            "The control window held the show {:.1} ms ({what}): {parts}{notes}",
            held.as_secs_f64() * 1000.0
        );
    }

    /// The control window's screen at the show's rate (see `screen_rate`),
    /// set — or given back — without the show held: changing a screen's
    /// mode takes macOS a moment, and done while the window held the show,
    /// every output and recording stood still through it (a freeze after
    /// each change of the show's rate, Max5). Told to the show next time.
    fn keep_screen_rate(&mut self) {
        let (Some(window), Some((outputs, fps, on))) = (self.window, self.screen_rate_asked.take()) else {
            return;
        };
        let display = || window.current_monitor().and_then(|m| display_id(&m));
        if let Some(kept) = self.screen_rate.keep(display, || outputs, fps, on) {
            self.screen_rate_kept = Some(kept);
        }
    }

    /// Night Shift off while an output is on a screen, or given back (see
    /// `night_shift`), asked of macOS without the show held: every few
    /// seconds it asked macOS's display service with the show waiting on
    /// the control window. Told to the show next time.
    fn keep_night_shift(&mut self) {
        let Some((outputs, on)) = self.night_shift_asked.take() else {
            return;
        };
        if let Some(kept) = self.night_shift.keep(outputs, on) {
            self.night_shift_kept = Some(kept);
        }
    }

    /// The Main and Preview monitors' next frames (see `monitor_frames`):
    /// say what the window shows — the cued input, the sizes drawn — and
    /// step each to the frame after the one it showed.
    fn pick_monitor_frames(&mut self) {
        // While the window draws at each refresh: how many refreshes of its
        // screen since the frames were last picked (see [`MixClock`]).
        // Asked once, for the picking and for the readings alike.
        self.mixing_picked = self.mixing_state();
        let mixing = self
            .mixing
            .filter(|_| self.mixing_picked == crate::engine::MonitorsMixing::Mixing);
        let refreshes = if let Some(mixing) = mixing {
            MixClock::tick(&mut self.mix_clock, std::time::Instant::now(), mixing.refresh)
        } else {
            self.mix_clock = None;
            1
        };
        let (Some(engine), Some(varda), Some(egui_renderer)) =
            (&self.engine, &self.varda, self.egui_renderer.as_mut())
        else {
            self.monitor_picked = [None, None];
            return;
        };
        let share = std::sync::Arc::clone(engine.monitors());
        let cued = self
            .layout
            .preview_channels()
            .first()
            .and_then(|&ch| varda.mixer_ref().channels().get(ch))
            .map(|ch| ch.uuid().to_string());
        let drawn_px = &self.drawn_px;
        let drawn = |texture: Option<egui::TextureId>| texture.and_then(|t| drawn_px.get(&t).copied());
        let mut shared = monitor_frames::lock(&share);
        // Only a monitor drawn last frame, in a window seen, is wanted: none
        // is copied while the monitors are hidden. Main's picture is drawn
        // wherever the master is (the LED panel too).
        let main_drawn = drawn(self.monitor_picked[monitor_frames::MAIN])
            .or_else(|| drawn(self.main_output_texture));
        // The Preview monitor says it is laid out; drawn in a window seen —
        // the control window or a panel's — its picture is among those drawn
        // (its own frames, or the input's thumbnail until they come).
        let cued_thumbnail = self
            .layout
            .preview_channels()
            .first()
            .and_then(|ch| self.channel_preview_textures.get(ch).copied());
        let preview_seen = self.preview_monitor_shown
            && (drawn(self.monitor_picked[monitor_frames::PREVIEW]).is_some()
                || drawn(cued_thumbnail).is_some());
        shared.wants = [
            main_drawn.map(|size| monitor_frames::Want {
                channel: None,
                drawn: Some(size),
            }),
            cued.filter(|_| preview_seen).map(|uuid| monitor_frames::Want {
                channel: Some(uuid),
                drawn: drawn(self.monitor_picked[monitor_frames::PREVIEW]),
            }),
        ];
        for at in [monitor_frames::MAIN, monitor_frames::PREVIEW] {
            self.monitor_picked[at] = None;
            let Some(frames) = shared.frames[at].as_ref() else {
                continue;
            };
            // Frames of what it shows now, not what it showed.
            let wanted = shared.wants[at].as_ref().map(|w| w.channel.clone());
            if wanted != Some(frames.source.clone()) {
                continue;
            }
            let gpu = varda.gpu_context();
            self.monitor_picked[at] = match (mixing, self.frame_mixer.as_ref()) {
                (Some(mixing), Some(mixer)) => {
                    let how = monitor_frames::Mixed {
                        mixer,
                        a_refresh: mixing.a_refresh,
                        refreshes,
                    };
                    self.monitor_picker
                        .pick_mixed(at, frames, &how, gpu, egui_renderer)
                }
                _ => self.monitor_picker.pick(at, frames, gpu, egui_renderer),
            };
        }
    }

    /// Say — now and then — that the engine thread kept the engine too long,
    /// and where it was.
    fn report_engine_late(&mut self) {
        // Its first frames load the show and build shaders: long, and fine.
        if self.engine.as_ref().is_some_and(engine_thread::EngineThread::starting) {
            return;
        }
        let now = std::time::Instant::now();
        if self
            .engine_late_reported
            .is_some_and(|at| now.duration_since(at) < std::time::Duration::from_secs(10))
        {
            return;
        }
        self.engine_late_reported = Some(now);
        let phase = self.engine.as_ref().map(engine_thread::EngineThread::phase);
        log::warn!(
            "The engine thread kept the show over {ENGINE_PATIENCE:?} (at {phase:?}): \
             the control window skipped a frame"
        );
    }

    /// Time `took` since `since` on `part` of the control window's frame.
    /// (Inside a hold, it names where the hold went — see `held_parts`.)
    fn part(&mut self, part: &str, since: std::time::Instant) {
        self.ui_parts.add(part, since.elapsed());
    }

    /// Before the UI is laid out, with the engine: the control window's
    /// settings, preview textures, windows and screens, and what the UI
    /// shows.
    fn ui_before(&mut self, event_loop: &ActiveEventLoop) -> Option<crate::usecases::ui::UIData> {
        if let (Some(ws), Some(varda)) = (&mut self.window_surface, &self.varda) {
            let span = self.window.and_then(crate::renderer::context::refresh_span);
            // The monitors mix frames where the switch is on and the screen
            // does not fit the show: the window then draws at each refresh
            // of its screen, presented in step with it.
            //
            // The way the window is presented follows the SWITCH, the show's
            // rate and the screen — things an operator changes, now and
            // then — and not whether pictures move just now: each change of
            // it has the GPU finish all it was given first, the show held
            // meanwhile, and a show goes from still to moving at every cue.
            let mixing = mixing_for(varda.smooth_monitors(), varda.target_fps(), span);
            if mixing.is_some() != self.mixing.is_some() {
                match (mixing, span) {
                    (Some(_), Some(span)) => log::info!(
                        "The monitors mix frames: this screen refreshes {:.2} times a second, \
                         the show makes {} frames",
                        1.0 / span.shortest,
                        varda.target_fps()
                    ),
                    _ => log::info!("The monitors step through whole frames again"),
                }
                self.mix_clock = None;
                self.mixing_rest = MixingRest::default();
            }
            self.mixing = mixing;
            if self.ui_motion == crate::app::state::ui_motion::UiMotion::Pictures {
                self.pictures_moved_at = Some(std::time::Instant::now());
            }
            ws.set_vsync(varda.gpu_context(), varda.control_vsync() || mixing.is_some());
            // Held a frame's time only on a screen that can keep a frame up
            // exactly that long (see `control_hold`).
            let asked = varda.frame_hold_secs();
            let hold = control_hold(asked, span);
            // Said both ways — off for its screen's sake, and on again: a
            // screen's mode changes under a show (Nida's own doing, or the
            // operator's), and the log is what tells afterwards which way
            // the window was held when its frames were counted.
            let off_for_its_screen = asked.is_some() && hold.is_none();
            if off_for_its_screen != self.ui_hold_off_for_screen {
                if let (Some(period), Some(span)) = (asked, span) {
                    let (hz, fps) = (1.0 / span.shortest, 1.0 / period);
                    if off_for_its_screen {
                        log::info!(
                            "The control window's frames are not held a frame's time: its screen \
                             refreshes {hz:.2} times a second, not a whole number of times a frame \
                             at {fps:.0} fps — held, each would stay up a refresh too long and \
                             frames be skipped"
                        );
                    } else {
                        log::info!(
                            "The control window's frames are held a frame's time again: its \
                             screen refreshes {hz:.2} times a second, a whole number of times a \
                             frame at {fps:.0} fps"
                        );
                    }
                }
                self.ui_hold_off_for_screen = off_for_its_screen;
            }
            if self.ui_frame_hold != hold {
                crate::renderer::context::set_frame_hold(&ws.surface, hold);
                self.ui_frame_hold = hold;
            }
        }

        // 2. Sync egui texture registrations
        let t_part = std::time::Instant::now();
        self.refresh_textures();
        self.part("textures", t_part);

        let window = self.window?;

        // 3. Create pending output windows + refresh monitors
        let t_part = std::time::Instant::now();
        let over_controls;
        {
            let varda = self.varda.as_mut()?;
            varda.create_pending_outputs(event_loop);
            varda.reopen_unshown_outputs(event_loop);
            varda.refresh_monitors(event_loop);
            varda.note_control_window(window.current_monitor());
            over_controls = varda.mind_outputs_over_controls();
            // What the control window's screen at the show's rate needs (see
            // `keep_screen_rate`): every output window's screen asked now,
            // with those just made — and what was done last time told.
            self.screen_rate_asked = Some((
                varda
                    .output_screens_now()
                    .and_then(|screens| screens.iter().map(display_id).collect::<Option<Vec<u32>>>()),
                varda.target_fps(),
                varda.control_screen_rate(),
            ));
            if let Some(kept) = self.screen_rate_kept.take() {
                varda.note_screen_rate(&kept);
            }
            // Night Shift off while an output is on a screen (see
            // `night_shift`): asked of macOS after the show is let go (see
            // `keep_night_shift`), what was done told here the time after.
            self.night_shift_asked = Some((varda.outputs_on_screens(), varda.night_shift_off()));
            if let Some(kept) = self.night_shift_kept.take() {
                varda.note_night_shift(kept);
            }
            #[cfg(feature = "html")]
            varda.create_pending_interactive(event_loop);
        }
        self.note_over_controls(over_controls);

        // 3b. Render dome preview if open (either dome_preview_open or dome_mode_active)
        if self.layout.dome_preview_open || self.layout.dome_mode_active {
            if let (Some(renderer), Some(varda)) = (&mut self.dome_preview_renderer, &self.varda) {
                let context = varda.gpu_context();

                // Update slice overlays when in dome mode
                if self.layout.dome_mode_active {
                    let setup = self
                        .layout
                        .dome_preset
                        .to_setup_with_geometry(self.layout.dome_geometry);
                    renderer.set_slice_overlays(&context.device, &setup);
                } else {
                    renderer.clear_slice_overlays();
                }

                // Use domemaster output if available, otherwise fall back to mixer composite
                let source_view = varda
                    .domemaster_view()
                    .unwrap_or_else(|| varda.mixer_ref().composite_view());
                let c_az = self
                    .layout
                    .dome_geometry
                    .content_azimuth_degrees
                    .to_radians();
                let c_el = self
                    .layout
                    .dome_geometry
                    .content_elevation_degrees
                    .to_radians();
                let c_roll = self.layout.dome_geometry.content_roll_degrees.to_radians();
                renderer.render(context, source_view, c_az, c_el, c_roll);
            }
        }

        self.sync_camera_detect_capture();
        self.part("windows", t_part);

        // 4. Collect UI data snapshot (engine → UI, with UI-owned layout state)
        let t_part = std::time::Instant::now();
        let varda_ref = self.varda.as_ref()?;
        // The selection on what it was on as the last frame ended, wherever
        // that is now: the API may have moved channels since. The channels
        // as they are now are what this frame is drawn from.
        self.frame_order = super::state::ChannelOrder::of(varda_ref.mixer_ref().channels());
        self.layout
            .reanchor(&self.selection_anchor, &self.frame_order);
        // The monitors' next frames, for the selection as it now is.
        self.pick_monitor_frames();
        let stats = crate::engine::ControlMonitorsStats {
            mixing: self.mixing_picked,
            ..self.monitor_picker.stats()
        };
        if let Some(varda) = self.varda.as_mut() {
            varda.set_control_monitors(stats);
        }
        let varda_ref = self.varda.as_ref()?;
        let mut ui_data = crate::usecases::ui::build_ui_data(
            varda_ref,
            &self.layout,
            &self.deck_preview_textures,
            &self.channel_preview_textures,
            &self.output_preview_textures,
            self.main_output_texture,
        );
        if !self.config.headless {
            crate::clicker::frame(
                &ui_data.keymap_bindings,
                crate::clicker::WindowKeys {
                    keyboard_learn: ui_data.keyboard_learn_active,
                    stage_editor: ui_data.stage_editor_open,
                },
            );
            ui_data.clicker = crate::clicker::status();
        }
        // The monitors' pictures stepped a show frame a window frame.
        if let Some(main) = self.monitor_picked[monitor_frames::MAIN] {
            ui_data.main_output_texture = Some(main);
        }
        ui_data.preview_monitor_texture = self.monitor_picked[monitor_frames::PREVIEW]
            .zip(self.layout.preview_channels().first().copied())
            .map(|(texture, ch)| (ch, texture));
        ui_data.saved_layouts = self.saved_layouts.layouts();
        ui_data.window_choices = self.window_choices.choices();
        ui_data.recent_shows = std::sync::Arc::clone(&self.recent_shows);
        ui_data.can_undo = varda_ref.history_can_undo();
        ui_data.can_redo = varda_ref.history_can_redo();
        ui_data.pending_deck_loads = self
            .pending_deck_loads
            .load(std::sync::atomic::Ordering::Relaxed);
        ui_data.dome_preview_open = self.layout.dome_preview_open;
        ui_data.dome_preview_texture = self.dome_preview_texture;
        ui_data.camera_detect_texture = self.camera_detect_texture;
        ui_data.camera_detect_mode = self.layout.camera_detect_mode.clone();

        // Poll background detection results (non-blocking)
        while let Ok(response) = self.detect_res_rx.try_recv() {
            self.detect_in_flight = false;
            if response.is_capture {
                // Capture complete — transition to Preview mode
                let n = response.contours.len();
                self.camera_detect_contours = response.contours.clone();
                self.layout.camera_detect_mode = ui::CameraDetectMode::Preview {
                    camera_id: response.camera_id,
                    contours: response.contours,
                    selected: vec![true; n],
                };
                // Re-snapshot UIData mode since we just changed it
                ui_data.camera_detect_mode = self.layout.camera_detect_mode.clone();
            } else {
                // Live overlay update
                self.camera_detect_contours = response.contours;
            }
        }

        // Submit new detection work if in Live mode and no work in flight
        if let ui::CameraDetectMode::Live {
            camera_id,
            ref params,
        } = self.layout.camera_detect_mode
        {
            if !self.detect_in_flight {
                if let Some(frame) = varda_ref.camera_manager().snapshot_frame(camera_id) {
                    let _ = self.detect_req_tx.send(DetectRequest {
                        rgba: frame.0,
                        w: frame.1,
                        h: frame.2,
                        params: params.clone(),
                        is_capture: false,
                        camera_id,
                    });
                    self.detect_in_flight = true;
                }
            }
        }

        ui_data
            .camera_detect_contours
            .clone_from(&self.camera_detect_contours);
        self.part("ui data", t_part);

        // How the control window has been doing, for the performance figures.
        self.ui_frames += 1;
        if self.ui_frames.is_multiple_of(10) {
            #[allow(clippy::cast_precision_loss)]
            let period_ms = self.ui_period().as_secs_f32() * 1000.0;
            let hands_on = self.last_input.is_some_and(|at| at.elapsed() < HANDS_ON);
            let widgets_ms = (self.egui_wants < std::time::Duration::from_secs(3600))
                .then_some(self.egui_wants.as_secs_f32() * 1000.0);
            if let Some(varda) = self.varda.as_mut() {
                varda.set_control_rate(period_ms, hands_on, widgets_ms);
                varda.set_control_on_screen(
                    self.ui_on_screen.stats(),
                    crate::engine::ControlQueueStats {
                        waiting: self.ui_waiting_most,
                    },
                );
                varda.set_control_parts(self.ui_parts.stats(), self.ui_parts.slow_frames());
                self.ui_waiting_most = 0;
            }
        }
        Some(ui_data)
    }

    /// After the UI is laid out, with the engine: what the operator did,
    /// the Show menu, what the engine keeps of the UI, and the previews.
    /// Returns what the control window shows under the UI.
    fn ui_after(&mut self, mut ui_actions: ui::UIActions) -> Option<Shown> {
        let t_part = std::time::Instant::now();
        self.shown_full = std::mem::take(&mut ui_actions.session.shown_full);
        self.preview_monitor_shown = ui_actions.session.preview_monitor_shown;

        // 6. Apply all UI actions
        // 6a. UI-consumer-owned selection/layout state
        self.layout.apply_selections(&ui_actions);
        // What the operator has selected, as drawn: settled where it is once
        // this frame's changes are in (see `settle_selection`).
        let selected = self.layout.anchor(&self.frame_order);
        self.apply_screen_layout_actions(&mut ui_actions);

        // 6a2. Dome camera actions — apply to renderer (not layout state)
        {
            let dome_resized = false;
            for action in &ui_actions.session.dome_actions {
                match action {
                    ui::DomeAction::RotateCamera { delta_x, delta_y } => {
                        if let Some(renderer) = &mut self.dome_preview_renderer {
                            renderer.camera.rotate(*delta_x, *delta_y);
                        }
                    }
                    ui::DomeAction::ZoomCamera { delta } => {
                        if let Some(renderer) = &mut self.dome_preview_renderer {
                            renderer.camera.zoom(*delta);
                        }
                    }
                    ui::DomeAction::ResetCamera => {
                        if let Some(renderer) = &mut self.dome_preview_renderer {
                            renderer.camera.reset();
                        }
                    }
                    _ => {} // Config actions handled by layout.apply_selections
                }
            }
            // Handle dome resize if needed
            if let (Some(renderer), Some(varda)) = (&mut self.dome_preview_renderer, &self.varda) {
                let context = varda.gpu_context();
                if let Some(egui_renderer) = &mut self.egui_renderer {
                    // Check if dome_preview_texture needs re-registration after resize
                    if dome_resized {
                        let _ = dome_resized; // suppress unused warning
                    }
                    let _ = (context, egui_renderer, renderer); // used below if resize
                }
            }
        }

        self.apply_camera_detect_actions(&mut ui_actions);

        // 6b. Engine actions (delegated to VardaApp)
        {
            let varda = self.varda.as_mut()?;
            let egui_renderer = self.egui_renderer.as_mut()?;

            // ── Undo/redo: snapshot before undoable mutations ──
            // Unified scene+stage timeline with general gesture coalescing
            // (ui-engine-boundary.md WS3). A snapshot is pushed when the frame
            // carries any undoable mutation AND it is not the *continuation* of a
            // held drag — so a continuous gesture of any kind (warp drag, param
            // slider) collapses into a single undo step (snapshot on the first
            // frame). Undoability is decided by the single, compiler-checked
            // `command_is_undoable` predicate (via `batch_has_undoable`) for
            // migrated domains, plus the residual `has_undoable_*` gates for
            // fields not yet migrated to `commands`.
            let dirty = ui_actions.has_undoable_action()
                || ui_actions.has_undoable_stage_action()
                || varda.batch_has_undoable(&ui_actions.commands);
            // A recording pass is one long gesture: it pushed its own entry
            // when the first parameter was touched, and every write until it
            // ends belongs to that entry.
            if wants_history_snapshot(
                &mut self.prev_gesture_active,
                dirty,
                ui_actions.session.gesture_active || varda.is_recording(),
            ) {
                let t = std::time::Instant::now();
                let snapshot = varda.history_snapshot(&self.layout);
                varda.push_history(snapshot);
                self.ui_parts.add("undo snapshot", t.elapsed());
            }

            // Intercept shader_to_add: resolve and route to background loading
            if let Some((place, gen_idx)) = ui_actions.session.shader_to_add.take() {
                if let Some(shader) = varda.resolve_generator(gen_idx) {
                    let spot = if place.back {
                        deck_load::Spot::Back(self.deck_load_targets.batch())
                    } else {
                        deck_load::Spot::Before(place.before_deck_uuid)
                    };
                    let token = self.deck_load_targets.record_spot(place.channel_uuid, spot);
                    let context = varda.gpu_context();
                    VardaApp::spawn_deck_loads(
                        &self.deck_load_tx,
                        context,
                        &self.pending_deck_loads,
                        varda.render_width(),
                        varda.render_height(),
                        Vec::new(),
                        Vec::new(),
                        vec![(token, shader)],
                    );
                }
            }

            // Where each channel moved this frame will end up, found before the
            // move: the selection is held by position and follows it after.
            let moves = channel_moves(varda, &ui_actions.commands);
            // The commands run, named for a long hold's report.
            for command in &ui_actions.commands {
                let name = command_name(command);
                if self.hold_notes.len() < 8 && !self.hold_notes.contains(&name) {
                    self.hold_notes.push(name);
                }
            }
            let t = std::time::Instant::now();
            let engine_outcome = varda.apply_engine_actions(&mut ui_actions);
            self.ui_parts.add("commands", t.elapsed());
            for (uuid, from, to) in moves {
                if varda
                    .mixer_ref()
                    .channels()
                    .get(to)
                    .is_some_and(|c| c.uuid() == uuid)
                {
                    self.layout.fixup_channel_move(from, to);
                }
            }
            apply_deck_texture_outcomes(
                &engine_outcome.texture_outcomes,
                egui_renderer,
                varda.gpu_context(),
                varda.mixer_ref(),
                &mut self.deck_preview_textures,
            );

            // ── Drain MIDI-triggered global actions ──
            if std::mem::take(&mut varda.midi_pending_undo) {
                ui_actions.session.undo_requested = true;
            }
            if std::mem::take(&mut varda.midi_pending_redo) {
                ui_actions.session.redo_requested = true;
            }
            if std::mem::take(&mut varda.midi_pending_save) {
                ui_actions.session.save_requested = true;
            }

            // ── Undo/redo: restore via the engine's shared timeline ──
            // The restore (scene + stage diff-apply) lives on `VardaApp` so the
            // windowed and headless/API consumers behave identically; the
            // runner only layers on UI-specific refresh (dome layout flags +
            // GPU preview texture re-registration).
            if ui_actions.session.undo_requested || ui_actions.session.redo_requested {
                let undo = ui_actions.session.undo_requested;
                let outcome = varda.history_gui(&self.layout, undo);
                if let crate::engine::CommandOutcome::HistoryRestored {
                    structural_changed: _,
                    dome_layout,
                } = outcome
                {
                    // Dome layout flags live in UI layout, not engine state.
                    self.layout.dome_mode_active = dome_layout.dome_mode_active;
                    self.layout.dome_preset = dome_layout.dome_preset;
                    self.layout.dome_geometry = dome_layout.dome_geometry;

                    let label = if undo { "↩ Undo" } else { "↪ Redo" };
                    varda.notify_info(label);

                    // Previews need nothing here, even when channels or
                    // decks came and went: each frame's preview sync
                    // registers new ones, retires gone ones, and keeps the
                    // rest pointed at their gamma-encoded copies. Pointing
                    // them at the engine's own linear textures (as this
                    // once did) showed them dark and over-contrasty until a
                    // restart.
                }
            }

            varda.apply_ui_actions(&ui_actions);
            varda.update_controller_leds();

            // A resolution change recreates the engine's textures, but the
            // previews show gamma-encoded copies that are re-encoded from
            // whatever the engine holds each frame, so they need no repair.
            // Re-pointing them at the new linear textures (as this once did)
            // showed every preview dark and over-contrasty until a restart.

            // Fix up selection state after channel removal
            if let Some(ch_idx) = engine_outcome.removed_channel {
                self.layout.fixup_channel_removal(ch_idx);
            }

            // Written on a thread of its own, the outputs carrying on; "saved"
            // is said once the files have landed.
            if ui_actions.session.save_requested {
                varda.save_in_background(&self.layout);
            }

            // Where recordings go: a folder picker, off the frame.
            if std::mem::take(&mut ui_actions.session.choose_record_folder)
                && self.record_folder_pick.is_none()
            {
                let (tx, rx) = std::sync::mpsc::channel();
                let start = varda.record_settings().options.folder.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(
                        rfd::FileDialog::new()
                            .set_title("Where recordings go")
                            .set_directory(&start)
                            .pick_folder(),
                    );
                });
                self.record_folder_pick = Some(rx);
            }
            if let Some(rx) = &self.record_folder_pick {
                if let Ok(picked) = rx.try_recv() {
                    self.record_folder_pick = None;
                    if let Some(folder) = picked {
                        let options = crate::record::RecordOptions {
                            folder,
                            ..varda.record_settings().options.clone()
                        };
                        let _ = varda.cmd_set_record_options(options);
                    }
                }
            }
            if let Some(file) = ui_actions.session.reveal_file.take() {
                reveal_in_file_manager(&file);
            }
            if let Some(ask) = ui_actions.session.clicker_ask.take() {
                crate::clicker::ask(ask);
            }

            // Spawn file dialogs on background threads (non-blocking)
            if let Some(uuid) = ui_actions.session.open_image_dialog_for_channel.take() {
                VardaApp::open_file_dialog(&self.file_dialog_tx, FileDialogKind::Image, Some(uuid));
            }
            if let Some(uuid) = ui_actions.session.open_video_dialog_for_channel.take() {
                VardaApp::open_file_dialog(&self.file_dialog_tx, FileDialogKind::Video, Some(uuid));
            }
            if std::mem::take(&mut ui_actions.session.open_image_dialog_for_new_inputs) {
                VardaApp::open_file_dialog(&self.file_dialog_tx, FileDialogKind::Image, None);
            }
            if std::mem::take(&mut ui_actions.session.open_video_dialog_for_new_inputs) {
                VardaApp::open_file_dialog(&self.file_dialog_tx, FileDialogKind::Video, None);
            }

            // Files dropped in from Finder: decks in drop order, on one loader
            // thread so they land in that order.
            for (place, paths) in std::mem::take(&mut ui_actions.session.files_to_add) {
                deck_load::add_dropped_files(
                    varda,
                    &mut self.deck_load_targets,
                    &self.deck_load_tx,
                    &self.pending_deck_loads,
                    &place,
                    paths,
                );
            }
            // Dropped where no channel is: an input each.
            let as_inputs = std::mem::take(&mut ui_actions.session.files_as_inputs);
            if !as_inputs.is_empty() {
                deck_load::add_dropped_files_as_inputs(
                    varda,
                    &mut self.deck_load_targets,
                    &mut self.inputs_awaiting_files,
                    &self.deck_load_tx,
                    &self.pending_deck_loads,
                    as_inputs,
                );
            }

            // Poll completed file dialog results → spawn background deck loads.
            // The dialog carries a channel UUID rather than an index: the user
            // may have spent minutes browsing while the UI stayed live.
            while let Ok(result) = self.file_dialog_rx.try_recv() {
                let targets: Vec<String> = if let Some(uuid) = &result.channel_uuid {
                    if varda.mixer_ref().find_channel_by_uuid(uuid).is_none() {
                        log::warn!(
                            "Dropping {} file dialog result(s): channel {} no longer exists",
                            result.paths.len(),
                            uuid
                        );
                        continue;
                    }
                    vec![uuid.clone(); result.paths.len()]
                } else {
                    // A new input for each file, named after it; one undo
                    // takes them all away.
                    let snapshot = varda.history_snapshot(&self.layout);
                    varda.push_history(snapshot);
                    result
                        .paths
                        .iter()
                        .filter_map(|path| {
                            let uuid = deck_load::new_input_for(varda, path)?;
                            self.inputs_awaiting_files.insert(uuid.clone());
                            Some(uuid)
                        })
                        .collect()
                };
                // One loader thread, in the order picked: with a thread per
                // file, several slides picked together landed shuffled.
                // Stacked in one input: behind its layers — what it shows,
                // on air perhaps, stays — last first, so they keep the order
                // picked down the lists of layers (see
                // `deck_load::add_dropped_files`).
                let stacked = result.channel_uuid.is_some();
                let spot = if stacked {
                    deck_load::Spot::Back(self.deck_load_targets.batch())
                } else {
                    deck_load::Spot::Before(None)
                };
                let mut files: Vec<_> = result
                    .paths
                    .into_iter()
                    .zip(targets)
                    .map(|(path, channel_uuid)| {
                        let token = self.deck_load_targets.record_spot(channel_uuid, spot.clone());
                        let file = match result.kind {
                            FileDialogKind::Image => crate::app::DeckFile::Image(path),
                            FileDialogKind::Video => crate::app::DeckFile::Video(path),
                        };
                        (token, file)
                    })
                    .collect();
                if stacked {
                    files.reverse();
                }
                VardaApp::spawn_ordered_deck_loads(
                    &self.deck_load_tx,
                    varda.gpu_context(),
                    &self.pending_deck_loads,
                    (varda.render_width(), varda.render_height()),
                    files,
                );
            }

            // Poll completed background deck loads (non-blocking)
            while let Ok(result) = self.deck_load_rx.try_recv() {
                let target = self.deck_load_targets.claim(result.token);
                match result.deck {
                    Ok(deck) => {
                        // Resolve the target here, not at spawn: the channel list
                        // can change while a decode or shader compile runs, and an
                        // index captured back then would now name a different
                        // channel. See `/spec/api-addressing.md`.
                        let Some((channel_uuid, spot)) = target else {
                            log::warn!(
                                "Dropping background load '{}': no target channel was recorded",
                                result.name
                            );
                            continue;
                        };
                        let Some(ch_idx) = varda.mixer_ref().find_channel_by_uuid(&channel_uuid)
                        else {
                            log::warn!(
                                "Dropping background load '{}': channel {} no longer exists",
                                result.name,
                                channel_uuid
                            );
                            continue;
                        };
                        // Same post-construction wiring the synchronous
                        // `add_deck` command performs — analyzer startup and
                        // required-device acquisition. Without it a shader
                        // dropped from the Library renders against blank
                        // preprocessor textures with no error shown.
                        let mut deck = deck;
                        // A deck that cannot be finalized is not added (the
                        // notice is logged too); an input made for its file
                        // goes with it.
                        if let Err(e) = varda.finalize_new_deck(&mut deck) {
                            varda.notify_error(format!("Failed to add deck: {e}"));
                            if self.inputs_awaiting_files.remove(&channel_uuid) {
                                deck_load::remove_if_empty(varda, &channel_uuid);
                            }
                            continue;
                        }
                        let deck_uuid = deck.uuid().to_string();
                        self.inputs_awaiting_files.remove(&channel_uuid);
                        if let Some(ch) = varda.mixer_mut().channel_mut(ch_idx) {
                            // Where it was dropped, as the channel is now:
                            // before the deck it was dropped in front of, if
                            // that deck is still in it (else last), or
                            // behind its layers.
                            let decks: Vec<String> =
                                ch.decks.iter().map(|s| s.deck.uuid().to_string()).collect();
                            let decks: Vec<&str> = decks.iter().map(String::as_str).collect();
                            let at = self.deck_load_targets.landing(&spot, &decks, &deck_uuid);
                            let idx = ch.insert_deck_at(deck, at);
                            log::info!(
                                "Background load complete: deck {} to channel {}: {}",
                                idx,
                                channel_uuid,
                                result.name
                            );
                        }
                        // Re-borrow for texture registration (separate from mixer borrow)
                        register_deck_preview_texture(
                            egui_renderer,
                            varda.gpu_context(),
                            varda.mixer_ref(),
                            &deck_uuid,
                            &mut self.deck_preview_textures,
                        );
                    }
                    Err(e) => {
                        log::error!("Background deck load failed for '{}': {}", result.name, e);
                        varda.notify_error(format!("Input not added: {}: {e:#}", result.name));
                        // An input made for this file goes with it.
                        if let Some((channel_uuid, _)) = target {
                            if self.inputs_awaiting_files.remove(&channel_uuid) {
                                deck_load::remove_if_empty(varda, &channel_uuid);
                            }
                        }
                    }
                }
            }
        }


        // The Show menu: its dialogs, and moving between shows.
        if let Some(action) = ui_actions.session.show_action.take() {
            self.start_show_action(action);
        }
        self.poll_show_pick();
        self.show_moved();
        self.part("actions", t_part);

        // What the engine keeps of the UI: the cued channels (their off-air
        // previews render live, issue #72), the tiles seen (an off-air input
        // is drawn for its tile only while it is), the deck being edited,
        // and the dome's content rotation (real-time, MIDI-mappable).
        {
            let varda = self.varda.as_mut()?;
            // What was done to the control window's screen, told at the
            // first hold after (see `keep_screen_rate`).
            if let Some(kept) = self.screen_rate_kept.take() {
                varda.note_screen_rate(&kept);
            }
            settle_selection(&mut self.layout, &selected, varda);
            let shown = channels_of(varda.mixer_ref().channels(), &self.shown_full);
            varda.set_preview_channels(watched_now(&self.layout, &shown));
            self.visible_tiles = visible_tiles(
                &self.textures_drawn,
                &self.channel_preview_textures,
                &self.deck_preview_textures,
                varda.mixer_ref().channels(),
            );
            varda.set_tile_channels(self.visible_tiles.clone());
            self.previewed_decks = previewed_decks(&self.textures_drawn, &self.deck_preview_textures);
            varda.set_previewed_decks(self.previewed_decks.clone());
            varda.set_ui_selected_deck(self.layout.selected_deck);
            self.selection_anchor = self.layout.anchor(&super::state::ChannelOrder::of(
                varda.mixer_ref().channels(),
            ));
            let dome = &self.layout.dome_geometry;
            varda.set_domemaster_content_rotation(
                dome.content_azimuth_degrees.to_radians(),
                dome.content_elevation_degrees.to_radians(),
                dome.content_roll_degrees.to_radians(),
            );
            // Interactive HTML windows are winit windows: drawn here, on the
            // main thread, where winit may be asked for things.
            #[cfg(feature = "html")]
            varda.render_interactive();
        }

        // Previews, gamma-encoded from the engine's latest frame for the
        // thumbnails the UI draws.
        let t_part = std::time::Instant::now();
        self.encode_previews();
        self.part("previews", t_part);

        let varda = self.varda.as_ref()?;
        crate::renderer::present_trace::TRACE.note(
            CONTROL,
            u64::from(self.ui_frames),
            // The frame drawn last: its count has moved on past it.
            crate::renderer::present_trace::Step::Sampled {
                engine_frame: varda.frame_stats.frame_count.saturating_sub(1),
            },
        );
        Some(Shown {
            target_fps: varda.target_fps(),
            motion: varda.ui_motion(),
        })
    }

    /// Apply egui's texture changes, draw and present the UI, then release the
    /// textures egui freed. Both halves run on every frame — including one the
    /// surface cannot be drawn to (e.g. Occluded at startup) — so the renderer
    /// never misses an upload (the font atlas is sent only once) or keeps a
    /// freed texture.
    fn submit_frame(
        &mut self,
        paint_jobs: &[egui::ClippedPrimitive],
        pixels_per_point: f32,
        shown: &Shown,
    ) {
        let t_part = std::time::Instant::now();
        // Every pass's textures since the last frame painted — the panels'
        // windows' and this window's, in the order egui made them.
        let mut textures = self.panel_windows.take_textures();
        if let (Some(context), Some(egui_renderer)) = (&self.gpu, &mut self.egui_renderer) {
            for (id, deltas) in textures.iter().flat_map(|t| &t.set) {
                for delta in deltas {
                    egui_renderer.update_texture(&context.device, &context.queue, *id, delta);
                }
            }
        }
        self.part("ui textures", t_part);
        let parts = self.present_ui(paint_jobs, pixels_per_point);
        if let Some(ws) = &self.window_surface {
            let times = crate::renderer::context::take_presented_times(&ws.surface);
            self.ui_queue.reported(times.len());
            self.ui_waiting_most = self.ui_waiting_most.max(self.ui_queue.waiting());
            if !times.is_empty() {
                let frame = self.mixing_now().map_or(1.0 / f64::from(shown.target_fps.max(1)), |mixing| {
                    mixing.refresh.as_secs_f64()
                });
                record_presented(
                    &mut self.ui_on_screen,
                    &times,
                    &mut self.ui_presented_allowances,
                    frame,
                );
                crate::renderer::present_trace::TRACE.note(
                    CONTROL,
                    0,
                    crate::renderer::present_trace::Step::Shown { times },
                );
            }
        }
        for (part, took) in parts {
            // The wait for the window's next frame is its screen's pace, not
            // the UI's work.
            if part == UI_ACQUIRE {
                self.ui_parts.add_wait(part, took);
            } else {
                self.ui_parts.add(part, took);
            }
        }
        let t_part = std::time::Instant::now();
        let mut waited = std::time::Duration::ZERO;
        if let (Some(context), Some(egui_renderer)) = (&self.gpu, &mut self.egui_renderer) {
            waited = self.panel_windows.paint(context, egui_renderer);
        }
        // A panel's window waits for its screen as the control window does.
        if !waited.is_zero() {
            self.ui_parts.add_wait(UI_ACQUIRE_PANELS, waited);
        }
        self.ui_parts
            .add("ui panel windows", t_part.elapsed().saturating_sub(waited));
        if let Some(egui_renderer) = &mut self.egui_renderer {
            for id in textures.iter().flat_map(|t| &t.free) {
                egui_renderer.free_texture(id);
            }
        }
        for delta in &mut textures {
            delta.clear();
        }
    }

    /// The panels' windows the dock showed for the first time this frame,
    /// made: a panel whose window could not be had put back — in the layout
    /// this frame hands back (`actions`), which the runner keeps once the
    /// frame is done — and said.
    fn make_panel_windows(&mut self, event_loop: &ActiveEventLoop, actions: &mut ui::UIActions) {
        let (Some(gpu), Some(ws)) = (&self.gpu, &self.window_surface) else {
            return;
        };
        // A panel's window is presented as the machine's windows are — not
        // as the control window happens to be now: that one is presented in
        // step with its screen while its monitors may mix frames (see
        // `frame_mix`), and a panel opened meanwhile kept that; on a slower
        // screen of its own, its wait for a frame paced the whole window's
        // drawing.
        let like = wgpu::SurfaceConfiguration {
            present_mode: ws.default_present_mode,
            ..ws.surface_config.clone()
        };
        let failed = self
            .panel_windows
            .make_wanted(&self.egui_ctx, event_loop, gpu, &like, self.window);
        for (id, why) in failed {
            let screen = match actions.session.screen_layout.as_mut() {
                Some(screen) => screen,
                None => &mut self.layout.screen,
            };
            let pane = screen
                .windows
                .iter()
                .map(|w| w.pane)
                .find(|pane| ui::panels::window_viewport(*pane) == id);
            if let Some(pane) = pane {
                screen.put_back(pane);
            }
            let said = format!("A panel's window could not be opened — it is back in the panels: {why}");
            let _ = self.with_engine("a dialog's answer", |this| {
                if let Some(varda) = this.varda.as_mut() {
                    varda.notify_error(said);
                }
            });
        }
    }

    /// Draw the UI and present it. Returns the time each part took, for the
    /// frame's parts.
    ///
    /// Nothing is drawn under the UI: its panels cover the window edge to
    /// edge in an opaque fill, so the show's picture blitted beneath them —
    /// as Varda's window did — was never seen, yet cost a full-window draw
    /// of a 16-bit picture every frame (about 2 ms of GPU a frame for a 4K
    /// window on an M5 Max; most of the window's GPU time).
    fn present_ui(
        &mut self,
        paint_jobs: &[egui::ClippedPrimitive],
        pixels_per_point: f32,
    ) -> Vec<(&'static str, std::time::Duration)> {
        use crate::renderer::present_trace::{Step, TRACE};
        let mut parts = Vec::with_capacity(4);
        let Some(context) = &self.gpu else {
            return parts;
        };
        let Some(win_surface) = &self.window_surface else {
            return parts;
        };

        let Some(egui_renderer) = &mut self.egui_renderer else {
            return parts;
        };

        // The GPU's finished work taken in is the frame's own work; only the
        // wait for the window's frame is its screen's pace.
        let t_part = std::time::Instant::now();
        let _ = context.device.poll(wgpu::PollType::Poll);
        parts.push(("ui poll", t_part.elapsed()));
        // Its screen has kept it waiting twice running (see `MixingRest`):
        // not asked for a frame again just yet.
        if self.mixing.is_some() && self.mixing_rest.skips(std::time::Instant::now()) {
            return parts;
        }
        let t_part = std::time::Instant::now();
        let acquired = win_surface.surface.get_current_texture();
        let waited = t_part.elapsed();
        parts.push((UI_ACQUIRE, waited));
        let had = matches!(
            acquired,
            wgpu::CurrentSurfaceTexture::Success(_) | wgpu::CurrentSurfaceTexture::Suboptimal(_)
        );
        // Presented in step with its screen, the window waits here for the
        // screen's next frame. A screen that gives none, or keeps it
        // waiting (locked, asleep, a window not really shown), is not drawn
        // for at each refresh for a while: the controls would stand still
        // through each wait, one after another.
        if self.mixing.is_some() {
            let kept_waiting = !had || waited >= MIXING_WAITS_AT_MOST;
            self.mixing_rest.asked(std::time::Instant::now(), kept_waiting);
        }
        let step = if had { Step::Acquired } else { Step::NoFrame };
        TRACE.note(CONTROL, u64::from(self.ui_frames), step);
        let t_draw = std::time::Instant::now();
        let output = match acquired {
            wgpu::CurrentSurfaceTexture::Success(o) => o,
            wgpu::CurrentSurfaceTexture::Suboptimal(o) => {
                log::warn!("UI surface suboptimal, will reconfigure");
                o
            }
            wgpu::CurrentSurfaceTexture::Outdated => {
                log::warn!("UI surface outdated, reconfiguring");
                context.configure_surface(&win_surface.surface, &win_surface.surface_config);
                match win_surface.surface.get_current_texture() {
                    wgpu::CurrentSurfaceTexture::Success(o)
                    | wgpu::CurrentSurfaceTexture::Suboptimal(o) => o,
                    other => {
                        log::error!("Failed to get surface texture after reconfigure: {other:?}");
                        return parts;
                    }
                }
            }
            other => {
                log::debug!("UI surface unavailable: {other:?}");
                return parts;
            }
        };
        let view = output
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        let mut encoder = context
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Screen Encoder"),
            });

        // The scale egui laid this frame out and read the pointer at — zoom
        // (Cmd +/−) included. The bare window scale factor drops the zoom, so
        // at any zoom but 100% the drawn UI and the pointer drift apart.
        let screen_desc = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [win_surface.size.width, win_surface.size.height],
            pixels_per_point,
        };

        egui_renderer.update_buffers(
            &context.device,
            &context.queue,
            &mut encoder,
            paint_jobs,
            &screen_desc,
        );

        {
            let rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Control Window Pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.0,
                            g: 0.0,
                            b: 0.0,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let mut rp_static = rp.forget_lifetime();
            egui_renderer.render(&mut rp_static, paint_jobs, &screen_desc);
        }

        context.submit(std::iter::once(encoder.finish()));
        TRACE.note(CONTROL, u64::from(self.ui_frames), Step::Submitted);
        parts.push(("ui draw", t_draw.elapsed()));
        let t_part = std::time::Instant::now();
        context.present(output);
        // The wait this frame was drawn for, for when macOS reports it shown.
        if self.ui_presented_allowances.len() >= PRESENTED_KEPT {
            self.ui_presented_allowances.pop_front();
        }
        self.ui_presented_allowances
            .push_back(self.ui_frame_allowance.as_secs_f64());
        TRACE.note(CONTROL, u64::from(self.ui_frames), Step::Presented);
        self.ui_queue.presented();
        parts.push(("ui present", t_part.elapsed()));
        parts
    }
}

/// A test hook: `NIDA_TEST_PANEL_WINDOWS=Switcher,Audio` opens those panels
/// in windows of their own at start — named as `Pane` names them — for a
/// look at the windows with no hand on the mouse.
fn test_panel_windows() -> Vec<ui::screen_layout::Pane> {
    let Ok(names) = std::env::var("NIDA_TEST_PANEL_WINDOWS") else {
        return Vec::new();
    };
    log::warn!("Test hook: panels in windows of their own at start: {names}");
    names
        .split(',')
        .filter_map(|name| {
            ui::screen_layout::Pane::ALL
                .into_iter()
                .find(|pane| format!("{pane:?}").eq_ignore_ascii_case(name.trim()))
        })
        .collect()
}

/// A test hook: the control window freezes `freeze` once a second, as a busy
/// moment of UI would — `NIDA_TEST_UI_STALL=25` for 25 ms with the engine
/// left to its thread, `=25:hold` holding the engine meanwhile, as when both
/// ran on the main thread. The outputs' on-screen hitches
/// (`/api/state/performance`) show the difference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UiStall {
    freeze: std::time::Duration,
    holding_engine: bool,
}

impl UiStall {
    fn from_env() -> Option<Self> {
        let stall = Self::parse(&std::env::var("NIDA_TEST_UI_STALL").ok()?)?;
        log::warn!("Test hook: the control window freezes {stall:?} once a second");
        Some(stall)
    }

    fn parse(text: &str) -> Option<Self> {
        let (ms, hold) = match text.split_once(':') {
            Some((ms, "hold")) => (ms, true),
            Some(_) => return None,
            None => (text, false),
        };
        let ms: u64 = ms.trim().parse().ok().filter(|ms| *ms > 0)?;
        Some(Self {
            freeze: std::time::Duration::from_millis(ms),
            holding_engine: hold,
        })
    }
}

/// How long the control window waits for the engine thread to finish a
/// frame before giving up on its own frame. A frame takes a few
/// milliseconds; a command that loads a show, longer.
const ENGINE_PATIENCE: std::time::Duration = std::time::Duration::from_millis(100);

/// The control window's name in a present trace.
const CONTROL: &str = "control window";

/// The part of the control window's frame spent waiting for a frame of its
/// own to draw into.
const UI_ACQUIRE: &str = "ui acquire";

/// The same wait of the panels' windows, all of them together.
const UI_ACQUIRE_PANELS: &str = "ui panel acquire";

/// A screen's `CGDirectDisplayID`, where there is one (macOS).
// `None` off macOS, where there are no display ids.
#[allow(clippy::unnecessary_wraps)]
fn display_id(monitor: &winit::monitor::MonitorHandle) -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::MonitorHandleExtMacOS as _;
        Some(monitor.native_id())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = monitor;
        None
    }
}

/// What the control window's frame is drawn at, taken with the engine.
struct Shown {
    target_fps: u32,
    /// What moves in the show: how often the next frames are drawn.
    motion: crate::app::state::ui_motion::UiMotion,
}

/// The wait between the control window's frames: none with a hand on it or
/// pictures moving, [`SOUND_PERIOD`] while only sound moves,
/// [`IDLE_PERIOD`] while the show stands still — but no longer than egui
/// asked for (`egui_wants`).
fn frame_period(
    hands_on: bool,
    motion: crate::app::state::ui_motion::UiMotion,
    egui_wants: std::time::Duration,
) -> std::time::Duration {
    use crate::app::state::ui_motion::UiMotion;
    let rate = if hands_on {
        std::time::Duration::ZERO
    } else {
        match motion {
            UiMotion::Pictures => std::time::Duration::ZERO,
            UiMotion::Sound => SOUND_PERIOD,
            UiMotion::Still => IDLE_PERIOD,
        }
    };
    rate.min(egui_wants)
}

/// Control frames presented whose report on screen is awaited, at most: one
/// never reported does not hold the rest back.
const PRESENTED_KEPT: usize = 16;

/// Take the control frames macOS reports shown, each judged against the
/// wait it was drawn for — taken from `allowances` in the order they were
/// presented — or a frame (`frame`) where that was less.
fn record_presented(
    on_screen: &mut crate::renderer::on_screen::OnScreen,
    times: &[f64],
    allowances: &mut std::collections::VecDeque<f64>,
    frame: f64,
) {
    for &shown in times {
        let allowance = allowances.pop_front().unwrap_or(0.0);
        on_screen.record(&[shown], frame.max(allowance));
    }
}

/// How long the control window's frames are held on screen: a frame's time
/// (`asked`; `None`: not held) — only on a screen that can keep a frame up
/// exactly that long (see `RefreshSpan::keeps_a_frame_time`). On a 165 Hz
/// screen at 50 fps each frame held 20 ms stayed up four refreshes, 24.2 ms,
/// and the window showed 41 frames a second of the show's 50 (2026-12-09).
/// Nothing known of its screen (`span`): as asked.
fn control_hold(
    asked: Option<f64>,
    span: Option<crate::renderer::context::RefreshSpan>,
) -> Option<f64> {
    asked.filter(|period| span.is_none_or(|span| span.keeps_a_frame_time(*period)))
}

/// How long after pictures last moved the window keeps drawing at each
/// refresh of its screen: a still between two takes does not have it change
/// its pace and back.
const MIXING_LINGERS: std::time::Duration = std::time::Duration::from_secs(2);

/// The longest the window waits for its screen's next frame without taking
/// it that the screen is not showing it (a refresh is 7 to 33 ms).
const MIXING_WAITS_AT_MOST: std::time::Duration = std::time::Duration::from_millis(250);

/// How long the window then leaves off drawing at each refresh.
const MIXING_RESTS: std::time::Duration = std::time::Duration::from_secs(2);

impl UIRunner {
    /// Whether the window draws at each refresh of its screen NOW, its
    /// monitors mixing frames, and how: its screen and the show are such
    /// ([`mixing_for`]), pictures move or did a moment ago, it is not
    /// covered, and its screen has not just kept it waiting.
    fn mixing_now(&self) -> Option<Mixing> {
        self.mixing
            .filter(|_| self.mixing_state() == crate::engine::MonitorsMixing::Mixing)
    }

    /// The same, said for the readings (`control_monitors.mixing`): whether
    /// the monitors mix frames now, or the first thing that keeps them
    /// from it.
    fn mixing_state(&self) -> crate::engine::MonitorsMixing {
        let now = std::time::Instant::now();
        let moving = self
            .pictures_moved_at
            .is_some_and(|at| now.duration_since(at) < MIXING_LINGERS);
        if self.mixing.is_none() {
            return crate::engine::MonitorsMixing::Off;
        }
        mixing_state(self.ui_occluded, self.mixing_rest.resting(now), moving)
    }
}

/// Where the monitors may mix frames (the switch on, a screen that needs
/// it): whether they do now, or the first thing that keeps them from it —
/// a window `covered`, a screen the window is `resting` from, a show in
/// which nothing is `moving`.
fn mixing_state(covered: bool, resting: bool, moving: bool) -> crate::engine::MonitorsMixing {
    use crate::engine::MonitorsMixing as State;
    match (covered, resting, moving) {
        (true, ..) => State::WindowCovered,
        (false, true, _) => State::ScreenGivesNoFrame,
        (false, false, false) => State::NothingMoves,
        (false, false, true) => State::Mixing,
    }
}

/// How long the window, kept waiting by its screen twice running, goes
/// without asking it for a frame at all.
const MIXING_ASKS_AGAIN_AFTER: std::time::Duration = std::time::Duration::from_millis(500);

/// The window left off drawing at each refresh of its screen: the screen
/// gave it no frame, or kept it waiting for one (locked, asleep, a window
/// not really shown).
///
/// Once: for [`MIXING_RESTS`] the window draws when the show has drawn, as
/// with the switch off — a hiccup costs nothing to see. Kept waiting AGAIN
/// while it rests: it stops asking its screen for a frame but twice a
/// second, until one comes without a wait — presented in step with its
/// screen, every asking would be another wait, and the controls stood still
/// through one after another.
#[derive(Debug, Clone, Copy, Default)]
struct MixingRest {
    until: Option<std::time::Instant>,
    asks_again_at: Option<std::time::Instant>,
}

impl MixingRest {
    fn resting(&self, now: std::time::Instant) -> bool {
        self.until.is_some_and(|until| now < until)
    }

    /// Whether the window does not ask its screen for a frame at `now`.
    fn skips(&self, now: std::time::Instant) -> bool {
        self.asks_again_at.is_some_and(|at| now < at)
    }

    /// The window asked its screen for a frame at `now`, and was — or was
    /// not — `kept_waiting`.
    fn asked(&mut self, now: std::time::Instant, kept_waiting: bool) {
        if !kept_waiting {
            self.asks_again_at = None;
            return;
        }
        if self.resting(now) {
            self.asks_again_at = Some(now + MIXING_ASKS_AGAIN_AFTER);
        }
        self.until = Some(now + MIXING_RESTS);
    }
}

/// The refreshes of the window's screen, counted while frames are mixed.
///
/// From a moment of its own, each time the frames are picked: how many
/// refreshes had passed by then — and so, since the last pick. Not the time
/// since the last pick rounded to refreshes: a window frame begun 9 ms late
/// and the next on time are 26 ms and 7 ms apart, two refreshes and "one"
/// — three for the two that passed, and the monitors a refresh ahead of
/// the show from then on. Counted from one moment, a late frame is made up
/// by the next: two and none.
#[derive(Debug, Clone, Copy)]
struct MixClock {
    from: std::time::Instant,
    refreshes: u64,
    /// The time between two refreshes it counts by: another screen's, it
    /// counts anew.
    refresh: std::time::Duration,
}

impl MixClock {
    /// The refreshes since the frames were last picked, at `now`, on a
    /// screen refreshing every `refresh`: one for the first pick, and after
    /// a gap of more than eight (counted anew from now).
    fn tick(clock: &mut Option<Self>, now: std::time::Instant, refresh: std::time::Duration) -> u32 {
        let passed = clock.filter(|was| !refresh.is_zero() && was.refresh == refresh).map(|was| {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let by_now = (now.duration_since(was.from).as_secs_f64() / refresh.as_secs_f64()).round() as u64;
            (was, by_now)
        });
        match passed {
            Some((was, by_now)) if by_now.saturating_sub(was.refreshes) <= 8 => {
                *clock = Some(Self {
                    refreshes: by_now.max(was.refreshes),
                    ..was
                });
                u32::try_from(by_now.saturating_sub(was.refreshes)).unwrap_or(1)
            }
            _ => {
                *clock = Some(Self {
                    from: now,
                    refreshes: 0,
                    refresh,
                });
                1
            }
        }
    }
}

/// How the monitors mix frames (see `frame_mix`).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Mixing {
    /// Show frames passing at each refresh of the window's screen.
    a_refresh: f64,
    /// The time between two refreshes of the window's screen.
    refresh: std::time::Duration,
}

/// Whether the monitors may mix frames, and how: the switch is on
/// (`SetSmoothMonitors`), the show has a rate, and the window's screen
/// refreshes at a fixed rate that the show's frames do not fit — one under
/// twice the show's rate. (At twice and more, a frame stays up three
/// refreshes or four rather than one or two: little to gain, and the window
/// drawn two and three times as often to gain it. A screen that varies its
/// refresh shows each frame its own time already.) Whether they do so just
/// now is [`UIRunner::mixing_now`].
fn mixing_for(on: bool, fps: u32, span: Option<crate::renderer::context::RefreshSpan>) -> Option<Mixing> {
    let span = span.filter(|span| on && fps > 0 && !span.varies() && span.shortest > 0.0)?;
    let refresh = 1.0 / span.shortest;
    crate::screen_rate::uneven(refresh, fps)?;
    let a_refresh = f64::from(fps) / refresh;
    (a_refresh > 0.5).then(|| Mixing {
        a_refresh,
        refresh: std::time::Duration::from_secs_f64(span.shortest),
    })
}

/// While the monitors mix frames the window draws at each refresh of its
/// screen, not when the show has drawn a frame: whether it is due again,
/// `since` it last began one. Nine tenths of a refresh — presented in step
/// with the screen, it waits out the rest for its picture; were it not to
/// wait (a window that is not on screen), this keeps it from drawing
/// without rest.
fn mixing_frame_due(since: Option<std::time::Duration>, refresh: std::time::Duration) -> bool {
    since.is_none_or(|since| since >= refresh.mul_f64(0.9))
}

/// The wait a control frame is judged against: the longer of the wait it
/// is drawn after (`period`) and the one before (`previous`) — a hand back
/// on a window drawn at the idle rate makes the next frame come after an
/// idle wait, not a slow one.
fn frame_allowance(previous: std::time::Duration, period: std::time::Duration) -> std::time::Duration {
    previous.max(period)
}

#[cfg(test)]
mod frame_period_tests {
    use super::*;
    use crate::app::state::ui_motion::UiMotion;
    use std::time::Duration;

    /// The monitors mix frames where the switch is on, pictures move, and
    /// the window's screen refreshes at a fixed rate that the show's frames
    /// do not fit, under twice the show's: 50 on 60, a screen slower than
    /// the show. Not where the screen fits (60 on 60, 30 on 60), refreshes
    /// twice as often or more (50 on 120 or 165), varies its refresh, or
    /// says nothing; not for an uncapped show. (Whether pictures move
    /// just now is not asked here: the window's way of presenting must not
    /// change at every cue.)
    #[test]
    fn the_monitors_mix_frames_only_where_the_screen_does_not_fit_the_show() {
        use crate::renderer::context::RefreshSpan;
        let fixed = |hz: f64| Some(RefreshSpan::fixed(1.0 / hz));
        let at = mixing_for;
        let mixing = at(true, 50, fixed(60.0)).expect("50 on 60");
        assert!((mixing.a_refresh - 50.0 / 60.0).abs() < 1e-9, "{mixing:?}");
        assert!((mixing.refresh.as_secs_f64() - 1.0 / 60.0).abs() < 1e-9);
        assert!(at(true, 60, fixed(50.0)).is_some(), "a screen slower than the show");
        assert!(at(true, 50, fixed(59.94)).is_some());
        assert_eq!(at(false, 50, fixed(60.0)), None, "the switch is off");
        for (fps, hz) in [(60, 60.0), (30, 60.0), (60, 59.94), (50, 100.0)] {
            assert_eq!(at(true, fps, fixed(hz)), None, "{fps} fits {hz}");
        }
        for hz in [120.0, 144.0, 165.0] {
            assert_eq!(at(true, 50, fixed(hz)), None, "twice the show's rate and more: {hz}");
        }
        let varies = RefreshSpan {
            shortest: 1.0 / 120.0,
            longest: 1.0 / 48.0,
        };
        assert_eq!(at(true, 50, Some(varies)), None, "a screen that varies its refresh");
        assert_eq!(at(true, 50, None), None, "a screen that says nothing");
        assert_eq!(at(true, 0, fixed(60.0)), None, "an uncapped show");
    }

    /// The monitors mix only with the switch on a screen that needs it, the
    /// window seen, its screen giving frames and pictures moving — and the
    /// readings name the first of those that is missing.
    #[test]
    fn the_readings_say_what_keeps_the_monitors_from_mixing() {
        use crate::engine::MonitorsMixing as State;
        assert_eq!(mixing_state(false, false, true), State::Mixing);
        assert_eq!(mixing_state(true, false, true), State::WindowCovered);
        assert_eq!(mixing_state(true, true, false), State::WindowCovered);
        assert_eq!(mixing_state(false, true, true), State::ScreenGivesNoFrame);
        assert_eq!(mixing_state(false, true, false), State::ScreenGivesNoFrame);
        assert_eq!(mixing_state(false, false, false), State::NothingMoves);
        assert_eq!(State::default(), State::Off);
        assert_eq!(serde_json::to_string(&State::ScreenGivesNoFrame).unwrap(), "\"screen_gives_no_frame\"");
    }

    /// A screen that keeps the window waiting once: it rests — draws when
    /// the show has drawn — for two seconds, and goes on asking its screen
    /// for frames. Kept waiting again while it rests: it asks only twice a
    /// second, till a frame comes without a wait.
    #[test]
    fn a_screen_that_keeps_the_window_waiting_is_asked_less() {
        let begun = std::time::Instant::now();
        let at = |ms: u64| begun + Duration::from_millis(ms);
        let mut rest = MixingRest::default();
        assert!(!rest.resting(at(0)) && !rest.skips(at(0)));
        rest.asked(at(0), false);
        assert!(!rest.resting(at(1)), "a frame came: nothing to rest from");
        rest.asked(at(10), true);
        assert!(rest.resting(at(100)) && rest.resting(at(2000)) && !rest.resting(at(2011)));
        assert!(!rest.skips(at(100)), "once: it goes on asking");
        rest.asked(at(1000), true);
        assert!(rest.skips(at(1100)) && rest.skips(at(1499)) && !rest.skips(at(1500)));
        assert!(rest.resting(at(2900)), "and rests two seconds from then");
        rest.asked(at(1500), true);
        assert!(rest.skips(at(1999)) && !rest.skips(at(2000)), "twice a second");
        rest.asked(at(2000), false);
        assert!(!rest.skips(at(2001)), "a frame without a wait: asked as ever again");
    }

    /// Refreshes are counted from one moment, not from pick to pick: a
    /// window frame begun late and the next on time are two refreshes and
    /// none — two in all, as passed — where each gap rounded by itself made
    /// three. One for the first pick, and anew after a long gap. And while
    /// frames are mixed a window frame is due nine tenths of a refresh after
    /// the last began.
    #[test]
    fn refreshes_are_counted_from_one_moment_and_a_mixed_frame_is_due_each_refresh() {
        let refresh = Duration::from_secs_f64(1.0 / 60.0);
        let begun = std::time::Instant::now();
        let at = |ms: f64| begun + Duration::from_secs_f64(ms / 1000.0);
        let mut clock = None;
        assert_eq!(MixClock::tick(&mut clock, at(0.0), refresh), 1, "the first");
        // On time, on time; 9.5 ms late; on time again; on time.
        let picks = [16.7, 33.3, 59.5, 66.7, 83.3];
        let counted: Vec<u32> = picks.iter().map(|ms| MixClock::tick(&mut clock, at(*ms), refresh)).collect();
        assert_eq!(counted, [1, 1, 2, 0, 1], "five refreshes passed, five counted");
        // A long wait: counted anew.
        assert_eq!(MixClock::tick(&mut clock, at(1500.0), refresh), 1);
        assert_eq!(MixClock::tick(&mut clock, at(1516.7), refresh), 1);
        // Another screen, refreshing 75 times a second: counted anew, by
        // its refreshes (counted on from the old moment by the new
        // refresh, none seemed to pass for seconds).
        let faster = Duration::from_secs_f64(1.0 / 75.0);
        assert_eq!(MixClock::tick(&mut clock, at(31_516.7), faster), 1);
        let counted: Vec<u32> = [13.3, 26.7, 40.0]
            .iter()
            .map(|ms| MixClock::tick(&mut clock, at(31_516.7 + ms), faster))
            .collect();
        assert_eq!(counted, [1, 1, 1]);
        assert!(mixing_frame_due(None, refresh));
        assert!(!mixing_frame_due(Some(Duration::from_millis(10)), refresh));
        assert!(mixing_frame_due(Some(Duration::from_micros(15_100)), refresh));
    }

    /// The control window's frames are held a frame's time where its screen
    /// can keep one up exactly that long, and not where it cannot: a 165 Hz
    /// screen at 50 fps kept each up four refreshes — 41 frames a second
    /// shown of 50 (2026-12-09).
    #[test]
    fn the_control_window_holds_frames_only_where_its_screen_fits_the_show() {
        use crate::renderer::context::RefreshSpan;
        let fixed = |hz: f64| Some(RefreshSpan::fixed(1.0 / hz));
        let fifty = Some(1.0 / 50.0);
        let sixty = Some(1.0 / 60.0);
        assert_eq!(control_hold(fifty, fixed(165.0)), None, "3.3 refreshes a frame");
        assert_eq!(control_hold(fifty, fixed(60.0)), None);
        assert_eq!(control_hold(fifty, fixed(50.0)), fifty, "as before");
        assert_eq!(control_hold(fifty, fixed(100.0)), fifty);
        assert_eq!(control_hold(sixty, fixed(60.0)), sixty, "as before");
        assert_eq!(control_hold(sixty, fixed(120.0)), sixty, "as before");
        assert_eq!(control_hold(sixty, fixed(165.0)), None);
        assert_eq!(control_hold(sixty, fixed(50.0)), None, "a screen slower than the show");
        let varying = Some(RefreshSpan { shortest: 1.0 / 120.0, longest: 1.0 / 24.0 });
        assert_eq!(control_hold(fifty, varying), fifty, "a varying screen: as before");
        assert_eq!(control_hold(fifty, None), fifty, "its screen not known: as before");
        assert_eq!(control_hold(None, fixed(50.0)), None, "not asked");
    }

    /// Every frame with a hand on the window or pictures moving; about 30
    /// a second for sound alone; about 15 standing still — sooner when egui
    /// asks, never later.
    #[test]
    fn the_window_is_drawn_as_often_as_what_moves_needs() {
        let never = Duration::MAX;
        assert_eq!(frame_period(true, UiMotion::Still, never), Duration::ZERO);
        assert_eq!(frame_period(false, UiMotion::Pictures, never), Duration::ZERO);
        assert_eq!(frame_period(false, UiMotion::Sound, never), SOUND_PERIOD);
        assert_eq!(frame_period(false, UiMotion::Still, never), IDLE_PERIOD);
        let blink = Duration::from_millis(40);
        assert_eq!(frame_period(false, UiMotion::Still, blink), blink, "egui's sooner");
        assert_eq!(
            frame_period(false, UiMotion::Sound, Duration::from_millis(100)),
            SOUND_PERIOD,
            "never later than the motion needs"
        );
        assert_eq!(frame_period(false, UiMotion::Still, Duration::ZERO), Duration::ZERO);
        assert!(IDLE_PERIOD <= Duration::from_millis(70), "about 15 a second");
    }

    /// A frame reported shown after the rate went back to full is judged by
    /// the wait it was drawn for, not the rate now: its idle gap is no hitch.
    #[test]
    fn a_frame_reported_late_is_judged_by_its_own_wait() {
        let frame = 1.0 / 60.0;
        let idle = IDLE_PERIOD.as_secs_f64();
        // Shown 16.7 ms apart, then an idle gap, then 16.7 ms again.
        let times = [1.0, 1.0 + frame, 1.0 + frame + 0.0667, 1.0 + 2.0 * frame + 0.0667];
        let mut on_screen = crate::renderer::on_screen::OnScreen::default();
        let mut allowances: std::collections::VecDeque<f64> =
            [0.0, 0.0, idle, 0.0].into_iter().collect();
        // Reported in two goes, the idle frame's in the second.
        record_presented(&mut on_screen, &times[..2], &mut allowances, frame);
        record_presented(&mut on_screen, &times[2..], &mut allowances, frame);
        assert_eq!(on_screen.stats().hitches, 0);
        assert!(allowances.is_empty());
    }

    /// Back to full rate after the idle rate, the frame after the idle wait
    /// is judged by it; at full rate again, by a frame.
    #[test]
    fn a_frame_after_an_idle_wait_is_judged_by_it() {
        assert_eq!(frame_allowance(IDLE_PERIOD, Duration::ZERO), IDLE_PERIOD);
        assert_eq!(frame_allowance(Duration::ZERO, IDLE_PERIOD), IDLE_PERIOD);
        assert_eq!(frame_allowance(Duration::ZERO, Duration::ZERO), Duration::ZERO);
    }
}

/// A hand on the window keeps it drawn every frame this long after.
const HANDS_ON: std::time::Duration = std::time::Duration::from_secs(1);
/// Between frames while only sound moves: about 30 a second, the meters
/// smooth enough.
const SOUND_PERIOD: std::time::Duration = std::time::Duration::from_millis(30);
/// Between frames while the show stands still: about 15 a second — a
/// clock's seconds, a slide changed by the clicker or the API, a meter
/// coming up, all shown within a few hundredths of a second.
const IDLE_PERIOD: std::time::Duration = std::time::Duration::from_millis(60);

impl UIRunner {
    /// How long the control window waits between frames: none while a hand
    /// is on it or pictures move in the show; [`SOUND_PERIOD`] while only
    /// sound moves; [`IDLE_PERIOD`] while the show stands still — sooner
    /// when egui asks for a frame (an animation, a blink, a tooltip).
    fn ui_period(&self) -> std::time::Duration {
        let hands_on = self.last_input.is_some_and(|at| at.elapsed() < HANDS_ON);
        frame_period(hands_on, self.ui_motion, self.egui_wants)
    }

    /// A hand on the control window or a panel's window: drawn at once, and
    /// every frame for [`HANDS_ON`] after.
    fn note_input(&mut self) {
        self.last_input = Some(std::time::Instant::now());
        self.ui_due = true;
    }
}

/// Whether a show folder was named on the command line (`--workspace`),
/// rather than by the app bundle's environment.
fn workspace_on_command_line() -> bool {
    std::env::args().any(|a| a == "--workspace" || a.starts_with("--workspace="))
}

/// What the window says when the HTTP API could not start on `port`.
fn api_off(port: u16) -> String {
    format!(
        "No HTTP API: port {port} is busy, most likely with another program. Nothing can \
         control Nida over HTTP until Nida is opened again with the port free."
    )
}

/// Show `file` selected in Finder — or open its folder in the file manager
/// elsewhere.
fn reveal_in_file_manager(file: &std::path::Path) {
    #[cfg(target_os = "macos")]
    let spawned = std::process::Command::new("open")
        .arg("-R")
        .arg(file)
        .spawn();
    #[cfg(not(target_os = "macos"))]
    let spawned = std::process::Command::new("xdg-open")
        .arg(file.parent().unwrap_or(file))
        .spawn();
    if let Err(e) = spawned {
        log::warn!("Could not show {} in the file manager: {e}", file.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    // ── Frame pacing ────────────────────────────────────────────────
    //
    // `UIRunner::new` needs no window, GPU, or event loop — every such field is
    // `None` — so the pacing logic is directly exercisable.

    fn runner() -> UIRunner {
        UIRunner::new(AppConfig::parse_from(["varda", "--headless"]))
    }

    /// A hold's report names where it went: each part's time less what it
    /// had before the hold, longest first; parts under half a millisecond
    /// left out.
    #[test]
    fn a_long_holds_parts_are_what_it_added() {
        let before = vec![("ui data".to_string(), 3.0), ("textures".to_string(), 0.2)];
        let now = vec![
            ("ui data".to_string(), 4.0),
            ("textures".to_string(), 0.4),
            ("commands".to_string(), 31.5),
            ("undo snapshot".to_string(), 12.25),
        ];
        assert_eq!(
            super::held_parts(&before, &now),
            "commands 31.5, undo snapshot 12.2, ui data 1.0"
        );
        assert_eq!(
            super::held_parts(&now, &now),
            "no part over half a millisecond"
        );
    }

    /// A command is named by its kind alone, its payload not written out.
    #[test]
    fn a_command_is_named_by_its_kind() {
        use crate::engine::EngineCommand;
        assert_eq!(super::command_name(&EngineCommand::SetCrossfader(0.5)), "SetCrossfader");
        assert_eq!(super::command_name(&EngineCommand::UnloadLut), "UnloadLut");
        assert_eq!(
            super::command_name(&EngineCommand::LoadLut { filename: "x".repeat(10_000) }),
            "LoadLut"
        );
    }

    /// Channels shown big or under the pointer are drawn at the show's rate
    /// with the cued one, each once.
    #[test]
    fn channels_shown_big_are_watched_with_the_cued_one() {
        let mut layout = crate::usecases::ui::UILayoutState {
            selected_channel: Some(2),
            ..Default::default()
        };
        assert_eq!(super::watched_now(&layout, &[5, 2, 7]), vec![2, 5, 7]);
        layout.selected_channel = None;
        assert_eq!(super::watched_now(&layout, &[]), Vec::<usize>::new());
    }

    /// The tiles seen: channels whose own tile was drawn, or a layer's; not
    /// ones whose tiles were not.
    #[test]
    fn the_tiles_seen_are_the_channels_whose_pictures_were_drawn() {
        let Some(mut app) = headless_app_with(3) else {
            return;
        };
        let deck = crate::deck::Deck::new_solid_color(
            app.gpu_context(),
            [1.0, 0.0, 0.0, 1.0],
            64,
            64,
        )
        .expect("deck");
        let uuid = deck.uuid().to_string();
        app.mixer_mut().channel_mut(2).expect("ch 2").add_deck(deck);
        let channel_textures: std::collections::HashMap<usize, egui::TextureId> = (0..3)
            .map(|ch| (ch, egui::TextureId::User(ch as u64)))
            .collect();
        let deck_textures: std::collections::HashMap<String, egui::TextureId> =
            [(uuid, egui::TextureId::User(10))].into_iter().collect();
        // Ch 0's tile drawn, and Ch 2's layer's.
        let drawn: std::collections::HashSet<egui::TextureId> =
            [egui::TextureId::User(0), egui::TextureId::User(10)].into_iter().collect();
        assert_eq!(
            visible_tiles(&drawn, &channel_textures, &deck_textures, app.mixer_ref().channels()),
            vec![0, 2]
        );
    }

    fn headless_app_with(channels: usize) -> Option<VardaApp> {
        let gpu = GpuContext::new_headless().ok()?;
        let mut app = VardaApp::new(gpu, &crate::testing::headless_config()).ok()?;
        while app.mixer_ref().channels().len() < channels {
            app.execute_command(crate::engine::EngineCommand::AddChannel);
        }
        Some(app)
    }

    fn channel_order(app: &VardaApp) -> Vec<String> {
        let channels = app.mixer_ref().channels();
        channels.iter().map(|c| c.uuid().to_string()).collect()
    }

    /// Undo puts a moved input back; the selection stays on that input, so
    /// the next take sends it — held by position, it stayed where the input
    /// had been, on another one.
    #[test]
    fn undoing_a_move_keeps_the_selection_on_its_input() {
        use crate::engine::{CommandOutcome, EngineCommand};
        let Some(mut app) = headless_app_with(3) else {
            return;
        };
        let before = channel_order(&app);
        let b = before[1].clone();
        let mut layout = super::super::UILayoutState {
            selected_channel: Some(1),
            ..Default::default()
        };
        // As a frame does: the snapshot, the move, the selection along.
        let snapshot = app.history_snapshot(&layout);
        app.push_history(snapshot);
        app.execute_command(EngineCommand::MoveChannel {
            channel_uuid: b.clone(),
            before_channel_uuid: None,
        });
        layout.fixup_channel_move(1, 2);
        assert_eq!(channel_order(&app)[2], b);

        // The next frames, drawn from the channels as they are: Undo, Redo.
        for (undo, at) in [(true, 1), (false, 2)] {
            let drawn = super::super::state::ChannelOrder::of(app.mixer_ref().channels());
            let selected = layout.anchor(&drawn);
            let restored = app.history_gui(&layout, undo);
            assert!(matches!(restored, CommandOutcome::HistoryRestored { .. }));
            settle_selection(&mut layout, &selected, &app);
            assert_eq!(channel_order(&app)[at], b, "undo {undo}");
            assert_eq!(
                layout.selected_channel,
                Some(at),
                "still on it, undo {undo}"
            );
        }
    }

    /// A layer selected and dragged into another input while the API moves
    /// that input, both in one frame: the selection stays on the layer,
    /// so the next take sends the input it is in now.
    #[test]
    fn the_selection_follows_its_layer_into_another_input_mid_frame() {
        use crate::engine::{CommandResult, EngineCommand};
        let Some(mut app) = headless_app_with(3) else {
            return;
        };
        let order = channel_order(&app);
        let layer =
            |app: &mut VardaApp| match app.execute_command(EngineCommand::AddSolidColorDeck {
                channel_uuid: order[0].clone(),
                color: [1.0, 0.0, 0.0, 1.0],
            }) {
                CommandResult::OkWithId { uuid } => uuid,
                other => panic!("{other:?}"),
            };
        let (d, _e) = (layer(&mut app), layer(&mut app));
        let mut layout = super::super::UILayoutState {
            selected_deck: Some((0, 0)),
            ..Default::default()
        };
        let drawn = super::super::state::ChannelOrder::of(app.mixer_ref().channels());
        let selected = layout.anchor(&drawn);
        app.execute_command(EngineCommand::MoveDeck {
            deck_uuid: d.clone(),
            dst_channel_uuid: order[2].clone(),
            before_deck_uuid: None,
        });
        app.execute_command(EngineCommand::MoveChannel {
            channel_uuid: order[2].clone(),
            before_channel_uuid: Some(order[1].clone()),
        });
        settle_selection(&mut layout, &selected, &app);
        let (ch, dk) = layout.selected_deck.expect("still selected");
        let channel = &app.mixer_ref().channels()[ch];
        assert_eq!(channel.decks[dk].deck.uuid(), d, "the layer it was on");
        assert_eq!(channel.uuid(), order[2], "in the input it went to");
    }

    #[test]
    fn cadence_anchor_is_cleared_when_fps_is_uncapped() {
        let mut runner = runner();
        runner.advance_cadence_anchor(60);
        assert!(runner.cadence_anchor.is_some());
        runner.advance_cadence_anchor(0);
        assert!(
            runner.cadence_anchor.is_none(),
            "target_fps 0 means uncapped — no pacing deadline"
        );
    }

    #[test]
    fn cadence_anchor_starts_one_budget_ahead() {
        let mut runner = runner();
        let before = std::time::Instant::now();
        runner.advance_cadence_anchor(60);
        let anchor = runner.cadence_anchor.expect("anchor set");
        let budget = std::time::Duration::from_secs_f64(1.0 / 60.0);
        assert!(anchor >= before + budget, "at least one budget out");
        assert!(
            anchor <= std::time::Instant::now() + budget,
            "not more than one budget out"
        );
    }

    /// A frame that finishes inside its budget keeps the existing cadence: the
    /// anchor advances by exactly one budget rather than resetting to `now`.
    /// This is what stops frame times from drifting.
    #[test]
    fn cadence_anchor_advances_by_one_budget_when_on_time() {
        let mut runner = runner();
        let budget = std::time::Duration::from_secs_f64(1.0 / 60.0);
        // Far enough ahead that `now` is comfortably before the deadline.
        let anchor = std::time::Instant::now() + budget * 10;
        runner.cadence_anchor = Some(anchor);
        runner.advance_cadence_anchor(60);
        assert_eq!(
            runner.cadence_anchor,
            Some(anchor + budget),
            "on-time frame advances the anchor by exactly one budget"
        );
    }

    /// A frame that overshot its deadline restarts the cadence from `now` rather
    /// than chasing the stale anchor, which would emit a burst of zero-budget
    /// catch-up frames.
    #[test]
    fn cadence_anchor_snaps_forward_after_an_overshoot() {
        let mut runner = runner();
        let budget = std::time::Duration::from_secs_f64(1.0 / 60.0);
        let stale = std::time::Instant::now()
            .checked_sub(budget * 10)
            .expect("clock is far enough past boot to subtract 10 frames");
        runner.cadence_anchor = Some(stale);
        let before = std::time::Instant::now();
        runner.advance_cadence_anchor(60);
        let anchor = runner.cadence_anchor.expect("anchor set");
        assert!(
            anchor >= before && anchor <= std::time::Instant::now(),
            "an overshot frame is followed at once — a whole budget's wait on \
             top of the overrun drops a frame every time one runs long"
        );
        assert_ne!(anchor, stale + budget, "must not chase the stale deadline");

        // From there the cadence holds: the next on-time frame is one budget on,
        // not a burst of catch-up frames.
        runner.advance_cadence_anchor(60);
        assert_eq!(runner.cadence_anchor, Some(anchor + budget));
    }

    #[test]
    fn cadence_budget_scales_with_target_fps() {
        let mut fast = runner();
        fast.advance_cadence_anchor(120);
        let fast_anchor = fast.cadence_anchor.expect("anchor");
        let mut slow = runner();
        slow.advance_cadence_anchor(30);
        let slow_anchor = slow.cadence_anchor.expect("anchor");
        assert!(
            fast_anchor < slow_anchor,
            "a higher target fps yields a nearer deadline"
        );
    }

    // ── Detection worker thread ─────────────────────────────────────

    /// The worker echoes `is_capture` and `camera_id` back untouched, which is how
    /// the runner tells a freeze-frame capture from a live overlay refresh.
    #[test]
    fn detect_worker_round_trips_request_metadata() {
        let (req_tx, req_rx) = std::sync::mpsc::channel();
        let res_rx = spawn_detect_thread(req_rx);

        req_tx
            .send(DetectRequest {
                rgba: vec![0; 4 * 8 * 8],
                w: 8,
                h: 8,
                params: crate::surface::detect::DetectionParams::default(),
                is_capture: true,
                camera_id: 7,
            })
            .expect("send request");

        let res = res_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("worker replied");
        assert!(res.is_capture, "capture flag echoed back");
        assert_eq!(res.camera_id, 7);
    }

    /// A blank frame yields no contours rather than letting the error escape the
    /// thread — the worker must survive undetectable input and stay available.
    #[test]
    fn detect_worker_survives_undetectable_input_and_keeps_serving() {
        let (req_tx, req_rx) = std::sync::mpsc::channel();
        let res_rx = spawn_detect_thread(req_rx);

        for _ in 0..2 {
            req_tx
                .send(DetectRequest {
                    rgba: vec![0; 4 * 8 * 8],
                    w: 8,
                    h: 8,
                    params: crate::surface::detect::DetectionParams::default(),
                    is_capture: false,
                    camera_id: 1,
                })
                .expect("send request");
            let res = res_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("worker replied");
            assert!(res.contours.is_empty(), "blank frame has no contours");
        }
    }

    // ── render_headless ─────────────────────────────────────────────
    //
    // A real `ActiveEventLoop` cannot be constructed in a test, so `WindowHost`
    // stands in for it. Everything else is real: a headless `GpuContext` and a
    // genuine `VardaApp`, driven frame by frame.

    #[derive(Default)]
    struct FakeHost {
        exits: std::cell::Cell<u32>,
        outputs_created: std::cell::Cell<u32>,
        monitors_refreshed: std::cell::Cell<u32>,
    }

    impl WindowHost for FakeHost {
        fn exit(&self) {
            self.exits.set(self.exits.get() + 1);
        }

        fn create_pending_outputs(&self, _varda: &mut VardaApp) {
            self.outputs_created.set(self.outputs_created.get() + 1);
        }

        fn refresh_monitors(&self, _varda: &mut VardaApp) {
            self.monitors_refreshed
                .set(self.monitors_refreshed.get() + 1);
        }

        #[cfg(feature = "html")]
        fn create_pending_interactive(&self, _varda: &mut VardaApp) {}
    }

    /// A runner with a real headless engine attached, or `None` when the machine
    /// has no GPU adapter — matching the skip-without-adapter pattern used by the
    /// other GPU tests.
    fn headless_runner() -> Option<UIRunner> {
        let gpu = GpuContext::new_headless().ok()?;
        // One config for both halves, so the engine and the runner agree on
        // which scratch workspace a shutdown save writes to. The scratch
        // workspace is not optional: `render_headless` saves on shutdown.
        let config = crate::testing::headless_config();
        let varda = VardaApp::new(gpu, &config).expect("VardaApp::new");
        let mut runner = UIRunner::new(config);
        runner.varda = Some(Box::new(varda));
        Some(runner)
    }

    /// A window is drawn at less than all its pixels only on a mode macOS
    /// scales down to the panel. A screen that names a mode smaller than
    /// the one in use as its panel's own has the window drawn whole: at
    /// that mode's share it was a blur.
    #[test]
    fn a_window_is_drawn_at_the_panels_share_of_a_mode_scaled_down_only() {
        let near = |share: f32, want: f32| (share - want).abs() < 1e-4;
        // A 4K panel set to look like 2560×1440: drawn at 5120, shown on 3840.
        assert!(near(draw_share(3840, 5120, 2.0), 0.75));
        // Set to look like 1920×1080, or at its own pixels, or below them.
        assert!(near(draw_share(3840, 3840, 2.0), 1.0));
        assert!(near(draw_share(3840, 3840, 1.0), 1.0));
        assert!(near(draw_share(3840, 1920, 1.0), 1.0));
        // A laptop's panel at "more space".
        assert!(near(draw_share(3456, 4112, 2.0), 3456.0 / 4112.0));
        // An MSI MP161 E2: 1920×1080, in use at its own pixels, and names
        // 720×480 as its panel's. Whole — as 1920 points, and as 960.
        assert!(near(draw_share(720, 1920, 1.0), 1.0));
        assert!(near(draw_share(720, 1920, 2.0), 1.0));
        // No less than a quarter; a panel of no size, a scale of none.
        assert!(near(draw_share(1000, 8000, 8.0), 0.25));
        assert!(near(draw_share(0, 1920, 1.0), 1.0));
        assert!(near(draw_share(3840, 5120, 0.0), 1.0));
    }

    #[test]
    fn render_headless_drives_a_frame_with_no_window() {
        let Some(mut runner) = headless_runner() else {
            return;
        };
        let host = FakeHost::default();
        runner.render_headless(&host);

        assert_eq!(host.exits.get(), 0, "a normal frame must not exit");
        assert_eq!(
            host.outputs_created.get(),
            1,
            "each frame reconciles pending output windows"
        );
        assert_eq!(
            host.monitors_refreshed.get(),
            1,
            "each frame refreshes the monitor list"
        );
        assert_eq!(runner.publish_counter, 1);
    }

    /// On the timer, a frame moves what moves by whole frames (a playlist's
    /// transition) on to its slot on the even cadence, not to the moment the
    /// loop happened to wake — which may be late.
    #[test]
    fn render_headless_moves_frames_on_to_their_cadence_slot() {
        let Some(mut runner) = headless_runner() else {
            return;
        };
        let host = FakeHost::default();
        let slot = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_millis(9))
            .unwrap();
        runner.cadence_anchor = Some(slot);
        runner.render_headless(&host);
        let varda = runner.varda.as_ref().unwrap();
        assert_eq!(varda.mixer_ref().frame_timing.refresh_at, Some(slot));
    }

    /// State publishing is gated to every tenth frame to keep snapshot cost off
    /// the per-frame path. Observed through the shared reader the HTTP API uses.
    #[test]
    fn render_headless_publishes_state_every_tenth_frame() {
        let Some(mut runner) = headless_runner() else {
            return;
        };
        let reader = runner
            .varda
            .as_ref()
            .expect("engine attached")
            .state_reader();
        // Start from a known-empty slot regardless of construction-time publishing.
        reader.write().expect("state lock").take();

        let host = FakeHost::default();
        for frame in 1..10 {
            runner.render_headless(&host);
            assert!(
                reader.read().expect("state lock").is_none(),
                "frame {frame} must not publish"
            );
        }

        runner.render_headless(&host);
        assert_eq!(runner.publish_counter, 10);
        assert!(
            reader.read().expect("state lock").is_some(),
            "the tenth frame publishes engine state"
        );
    }

    /// A flagged shutdown exits and skips the frame's work entirely, so nothing
    /// is rendered or reconciled after the signal.
    /// The API's Shutdown raises the flag the window loop reads: answered
    /// "ok", the windowed app went on running.
    #[test]
    fn the_apis_shutdown_raises_the_flag_the_loop_quits_on() {
        let Some(mut runner) = headless_runner() else {
            return;
        };
        let mut varda = runner.varda.take().unwrap();
        runner.share_shutdown(&mut varda);
        assert!(!runner
            .shutdown_flag
            .load(std::sync::atomic::Ordering::SeqCst));
        assert!(matches!(
            varda.execute_command(crate::engine::EngineCommand::Shutdown),
            crate::engine::CommandResult::Ok
        ));
        assert!(runner
            .shutdown_flag
            .load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn render_headless_exits_and_skips_work_when_shutdown_flagged() {
        let Some(mut runner) = headless_runner() else {
            return;
        };
        let workspace = runner
            .config
            .workspace_root
            .clone()
            .expect("headless_config supplies a scratch workspace");
        runner
            .shutdown_flag
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let host = FakeHost::default();
        runner.render_headless(&host);

        // This test writes a default scene to disk. Pin where, so the isolation
        // is enforced rather than merely conventional.
        assert!(
            workspace.join(".varda").join("scene.json").is_file(),
            "the shutdown save must land in the scratch workspace"
        );
        assert_eq!(host.exits.get(), 1, "shutdown exits the event loop");
        assert_eq!(
            host.outputs_created.get(),
            0,
            "shutdown returns before reconciling outputs"
        );
        assert_eq!(
            runner.publish_counter, 0,
            "shutdown returns before the publish gate"
        );
    }

    /// A timeline drag pushes a mutation every frame it moves. Exactly one of
    /// them may become an undo entry, or a two-second drag would bury the rest
    /// of the session's history.
    #[test]
    fn a_held_drag_is_one_undo_entry() {
        let mut prev = false;
        let frames: Vec<bool> = (0..40)
            .map(|_| wants_history_snapshot(&mut prev, true, true))
            .collect();
        assert_eq!(frames.iter().filter(|pushed| **pushed).count(), 1);
        assert!(frames[0], "the entry belongs to the frame that started it");
    }

    /// Releasing and grabbing again is a second edit, and undo has to be able to
    /// step between them.
    #[test]
    fn a_second_drag_gets_its_own_entry() {
        let mut prev = false;
        let mut pushes = 0;
        for gesture in [true, true, false, true, true] {
            if wants_history_snapshot(&mut prev, true, gesture) {
                pushes += 1;
            }
        }
        assert_eq!(pushes, 3, "two drags and the release between them");
    }

    /// Discrete edits are unaffected: every click is still its own step.
    #[test]
    fn clicks_are_not_coalesced() {
        let mut prev = false;
        let pushes = (0..5)
            .filter(|_| wants_history_snapshot(&mut prev, true, false))
            .count();
        assert_eq!(pushes, 5);
    }

    #[test]
    fn the_ui_stall_test_hook_reads_a_time_and_whether_it_holds_the_engine() {
        let ms = std::time::Duration::from_millis;
        assert_eq!(
            UiStall::parse("25"),
            Some(UiStall {
                freeze: ms(25),
                holding_engine: false
            })
        );
        assert_eq!(
            UiStall::parse("40:hold"),
            Some(UiStall {
                freeze: ms(40),
                holding_engine: true
            })
        );
        assert_eq!(UiStall::parse("0"), None);
        assert_eq!(UiStall::parse("25:grab"), None);
        assert_eq!(UiStall::parse("soon"), None);
    }

    /// A frame that changed nothing never takes a snapshot, gesture or not.
    #[test]
    fn a_quiet_frame_records_nothing() {
        let mut prev = false;
        assert!(!wants_history_snapshot(&mut prev, false, true));
        assert!(!wants_history_snapshot(&mut prev, false, false));
    }

    /// The windowed app saves the show on its way out, and once: closing its
    /// window saves it and ends the loop, and the loop's end (`exiting`, where
    /// Quit lands too) must not save it again.
    #[test]
    fn the_show_is_saved_once_on_the_way_out() {
        let Ok(gpu) = GpuContext::new_headless() else {
            return;
        };
        let app = VardaApp::new(gpu, &crate::testing::headless_config()).expect("VardaApp::new");
        let scene = app.session.workspace.scene_path();
        assert!(!scene.exists(), "a new workspace");
        let mut runner = runner();
        runner.varda = Some(Box::new(app));

        runner.shut_down();
        assert!(scene.exists(), "saved on the way out");
        std::fs::remove_file(&scene).expect("remove the saved scene");
        runner.shut_down();
        assert!(!scene.exists(), "saved once");
    }

    /// What the operator is told, as the toasts show it.
    fn said(varda: &VardaApp) -> Vec<String> {
        varda
            .session
            .notifications
            .visible()
            .iter()
            .map(|n| n.message.clone())
            .collect()
    }

    fn recent_in(file: &std::path::Path) -> Vec<std::path::PathBuf> {
        serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap()
    }

    /// A Save As through the API is answered by the runner's own frames once
    /// the show has moved: each frame takes in what the writer has landed.
    #[test]
    fn the_headless_runner_answers_a_save_as_once_the_show_has_moved() {
        let Some(mut runner) = headless_runner() else {
            return;
        };
        let host = FakeHost::default();
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("Day 2");
        let varda = runner.varda.as_mut().unwrap();
        varda.slow_saves_for_test(std::time::Duration::from_millis(300));
        let (reply, mut answer) = tokio::sync::oneshot::channel();
        varda
            .command_sender()
            .send((
                crate::engine::EngineCommand::SaveShowAs {
                    folder: target.clone(),
                },
                Some(reply),
            ))
            .unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let result = loop {
            runner.render_headless(&host);
            if let Ok(result) = answer.try_recv() {
                break result;
            }
            assert!(std::time::Instant::now() < until, "never answered");
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert!(
            matches!(result, crate::engine::CommandResult::Ok),
            "{result:?}"
        );
        assert_eq!(runner.varda.as_ref().unwrap().show_folder(), target);
    }

    /// The Show menu's Backups: the show is as it was opened, the operator
    /// is told, and the show as it was until then is kept.
    #[test]
    fn the_show_menu_brings_the_show_back_as_it_was_opened() {
        let Some(mut runner) = headless_runner() else {
            return;
        };
        let varda = runner.varda.as_mut().unwrap();
        varda.save_workspace(&runner.layout).unwrap();
        assert!(varda.load_workspace().is_ok());
        let copy = varda.show_copies()[0].name.clone();
        let made = varda.execute_command(crate::engine::EngineCommand::CreateHeadlessOutput {
            target: crate::renderer::context::OutputTarget::SyphonServer {
                server_name: "Made since".into(),
            },
        });
        assert!(matches!(made, crate::engine::CommandResult::Ok), "{made:?}");
        assert_eq!(varda.outputs_ref().len(), 1);

        let show = runner.varda.as_ref().unwrap().show_folder().to_path_buf();
        // A clip being read for an input meanwhile is not put in after.
        let on_its_way = runner.deck_load_targets.record("an input".into());
        runner.start_show_action(ui::ShowAction::BringBack {
            show: show.clone(),
            copy: copy.clone(),
        });
        assert!(runner.deck_load_targets.claim(on_its_way).is_none());
        let varda = runner.varda.as_ref().unwrap();
        assert!(varda.outputs_ref().is_empty(), "as it was opened: no output");
        let copies = varda.show_copies();
        assert_eq!(copies.len(), 2, "as it was until then, kept");
        assert_eq!((copies[0].outputs, copies[1].outputs), (Some(1), Some(0)));
        assert!(
            said(varda).iter().any(|m| m.contains("is as it was opened")),
            "{:?}",
            said(varda)
        );

        // A copy that is not there: said, and nothing else.
        runner.start_show_action(ui::ShowAction::BringBack {
            show: show.clone(),
            copy: "2020-01-01 00-00-00".into(),
        });
        let varda = runner.varda.as_ref().unwrap();
        assert!(said(varda).iter().any(|m| m.starts_with("The show is not brought back")));
        assert_eq!(varda.show_copies().len(), 2);

        // Asked of another show than the one open: not this one's to bring
        // back, though it has a copy of the name.
        let name = varda.show_copies()[1].name.clone();
        runner.start_show_action(ui::ShowAction::BringBack {
            show: std::path::PathBuf::from("/Shows/Another"),
            copy: name,
        });
        let varda = runner.varda.as_ref().unwrap();
        assert!(
            said(varda).iter().any(|m| m.contains("it was asked of the show in /Shows/Another")),
            "{:?}",
            said(varda)
        );
        assert_eq!(varda.show_copies().len(), 2, "nothing kept, nothing brought back");
    }

    /// A show saved on a layout the operator had saved as "Broadcast",
    /// before Broadcast was a built-in, opens named after that layout — kept
    /// now as "Broadcast (saved)" — not after the built-in.
    #[test]
    fn a_show_opens_on_the_saved_layout_a_builtin_took_the_name_of() {
        use crate::usecases::ui::screen_layout::{
            remove_pane, store_saved, Builtin, Pane, SavedLayout, SavedLayoutStore, ScreenLayout,
        };
        let Some(mut runner) = headless_runner() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("layouts.json");
        let mut mine = Builtin::Classic.dock();
        remove_pane(&mut mine, Pane::Setup);
        let saved = SavedLayout {
            name: "Broadcast".into(),
            dock: mine.clone(),
            windows: Vec::new(),
            was: None,
        };
        store_saved(&path, &[saved]).unwrap();
        runner.saved_layouts = SavedLayoutStore::open(path);
        // As Nida 0.5 saved it, when "Broadcast" was the operator's own.
        runner.layout.screen = ScreenLayout {
            name: "Broadcast".into(),
            dock: mine,
            locked: false,
            naming: 0,
            windows: Vec::new(),
        };
        let varda = runner.varda.as_mut().unwrap();
        varda.save_workspace(&runner.layout).unwrap();
        varda.flush_saves();
        let folder = varda.show_folder().to_path_buf();
        runner.open_show(&folder);
        assert_eq!(runner.layout.screen.name, "Broadcast (saved)");
        assert!(!runner.layout.screen.has(Pane::Setup), "its panels");
    }

    /// "Layout ▸ Save as" keeps the layout at once and hands its file to the
    /// show's writer: the outputs do not wait for the disk, and it is said
    /// to be saved once it is there.
    #[test]
    fn a_layout_saved_is_written_in_the_background_and_said_once_there() {
        let Some(mut runner) = headless_runner() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("layouts.json");
        runner.saved_layouts =
            crate::usecases::ui::screen_layout::SavedLayoutStore::open(path.clone());
        runner
            .varda
            .as_mut()
            .unwrap()
            .slow_saves_for_test(std::time::Duration::from_millis(300));
        let mut actions = ui::UIActions::new();
        actions.session.save_layout_as = Some("Show day".into());
        let t = std::time::Instant::now();
        runner.apply_screen_layout_actions(&mut actions);
        assert!(t.elapsed() < std::time::Duration::from_millis(150));
        assert_eq!(runner.saved_layouts.layouts().len(), 1, "kept at once");
        assert_eq!(runner.layout.screen.name, "Show day");
        assert!(!path.exists(), "not written yet");
        let varda = runner.varda.as_mut().unwrap();
        assert!(!said(varda).iter().any(|m| m.contains("Saved layout")));
        varda.flush_saves();
        assert!(path.is_file());
        assert!(said(varda).contains(&"Saved layout \"Show day\"".to_string()));
    }

    /// A saved layout whose file does not land is not kept: once it is
    /// known, the menu is read again from the file, as a restart would.
    #[test]
    fn a_layout_whose_file_does_not_land_is_not_kept() {
        let Some(mut runner) = headless_runner() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        // A file where the layouts' folder should be.
        std::fs::write(tmp.path().join("settings"), "").unwrap();
        let path = tmp.path().join("settings").join("layouts.json");
        runner.saved_layouts =
            crate::usecases::ui::screen_layout::SavedLayoutStore::open(path.clone());
        let mut actions = ui::UIActions::new();
        actions.session.save_layout_as = Some("Show day".into());
        runner.apply_screen_layout_actions(&mut actions);
        assert_eq!(runner.saved_layouts.layouts().len(), 1, "kept at once");
        let varda = runner.varda.as_mut().unwrap();
        varda.flush_saves();
        assert!(said(varda)
            .iter()
            .any(|m| m.starts_with("Could not save layouts to")));
        runner.take_lost_layouts();
        assert!(
            runner.saved_layouts.layouts().is_empty(),
            "as the file has it"
        );
    }

    /// A layout write that breaks is a failure like any other: once it has
    /// landed the menu is as the file has it, and later ones still recover.
    #[test]
    fn a_layout_write_that_breaks_is_recovered_from() {
        let Some(mut runner) = headless_runner() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("layouts.json");
        runner.saved_layouts =
            crate::usecases::ui::screen_layout::SavedLayoutStore::open(path.clone());
        let save = |runner: &mut UIRunner, name: &str| {
            let mut actions = ui::UIActions::new();
            actions.session.save_layout_as = Some(name.into());
            runner.apply_screen_layout_actions(&mut actions);
        };
        for _ in 0..2 {
            runner.varda.as_mut().unwrap().break_files_for_test(1);
            save(&mut runner, "Broken");
            runner.varda.as_mut().unwrap().flush_saves();
            runner.take_lost_layouts();
            assert!(
                runner.saved_layouts.layouts().is_empty(),
                "as the file has it"
            );
        }
    }

    /// A layout write that failed is not undone while a later one is on its
    /// way: that one wrote the whole list, the failed change with it, and
    /// once it lands the menu and the file agree.
    #[test]
    fn a_failed_layout_write_waits_for_the_one_after_it() {
        let Some(mut runner) = headless_runner() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("layouts.json");
        runner.saved_layouts =
            crate::usecases::ui::screen_layout::SavedLayoutStore::open(path.clone());
        let save = |runner: &mut UIRunner, name: &str| {
            let mut actions = ui::UIActions::new();
            actions.session.save_layout_as = Some(name.into());
            runner.apply_screen_layout_actions(&mut actions);
        };
        runner.varda.as_mut().unwrap().refuse_files_for_test(1);
        save(&mut runner, "Refused");
        runner.varda.as_mut().unwrap().flush_saves();
        runner
            .varda
            .as_mut()
            .unwrap()
            .slow_saves_for_test(std::time::Duration::from_millis(300));
        save(&mut runner, "Later");
        runner.take_lost_layouts();
        assert_eq!(
            runner.saved_layouts.layouts().len(),
            2,
            "not while one is on its way"
        );
        runner.varda.as_mut().unwrap().flush_saves();
        runner.take_lost_layouts();
        assert_eq!(runner.saved_layouts.layouts().len(), 2);
        let on_disk = crate::usecases::ui::screen_layout::SavedLayoutStore::open(path);
        assert_eq!(on_disk.layouts().len(), 2, "the later write carried both");
    }

    /// A Save As that has landed puts the show it moved to at the head of
    /// the Recent list, written in the background; a show that has not
    /// moved writes nothing.
    #[test]
    fn a_show_that_moved_heads_the_recent_list() {
        let Some(mut runner) = headless_runner() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let recent = tmp.path().join("recent-shows.json");
        runner.recent_file = Some(recent.clone());
        runner.named_after = runner.varda.as_ref().unwrap().show_folder().to_path_buf();
        runner.show_moved();
        runner.varda.as_mut().unwrap().flush_saves();
        assert!(!recent.exists(), "nothing moved, nothing written");
        let target = tmp.path().join("Day 2");
        let varda = runner.varda.as_mut().unwrap();
        varda
            .save_show_as(&target, &crate::usecases::ui::UILayoutState::default())
            .unwrap();
        varda.flush_saves();
        runner.show_moved();
        assert_eq!(runner.named_after, target);
        runner.varda.as_mut().unwrap().flush_saves();
        assert_eq!(recent_in(&recent).first(), Some(&target));
    }

    /// A show Nida was started with by name on the command line is for that
    /// run alone — until it is opened by name: the API's Open of the show
    /// already open is the operator's word that it is the show to come back
    /// to. Left unsaid, a show opened so, worked in and quit was not the one
    /// Nida opened next morning: the Recent list still began with the show
    /// of the day before.
    #[test]
    fn a_show_opened_by_name_over_itself_heads_the_recent_list() {
        let Some(mut runner) = headless_runner() else {
            return;
        };
        let host = FakeHost::default();
        let tmp = tempfile::tempdir().unwrap();
        let recent = tmp.path().join("recent-shows.json");
        let before = tmp.path().join("Day 1");
        let layout = crate::usecases::ui::UILayoutState::default();
        let varda = runner.varda.as_mut().unwrap();
        varda.save_workspace(&layout).unwrap();
        varda.flush_saves();
        let open = varda.show_folder().to_path_buf();
        // The list as the day before left it, and Nida started with the
        // show named on the command line: nothing written of it.
        std::fs::create_dir_all(before.join(".varda")).unwrap();
        std::fs::copy(open.join(".varda/scene.json"), before.join(".varda/scene.json")).unwrap();
        std::fs::write(&recent, serde_json::to_string(&[&before]).unwrap()).unwrap();
        runner.recent_file = Some(recent.clone());
        runner.recent_shows = std::sync::Arc::new(crate::app::shows::recent_shows_in(&recent));
        assert_eq!(
            *runner.recent_shows,
            *std::slice::from_ref(&before),
            "the day before's is a show"
        );
        runner.named_after.clone_from(&open);
        runner.show_moved();
        runner.varda.as_mut().unwrap().flush_saves();
        assert_eq!(
            recent_in(&recent),
            *std::slice::from_ref(&before),
            "named on the command line alone"
        );

        let (reply, mut answer) = tokio::sync::oneshot::channel();
        runner
            .varda
            .as_ref()
            .unwrap()
            .command_sender()
            .send((
                crate::engine::EngineCommand::OpenShow {
                    folder: open.clone(),
                },
                Some(reply),
            ))
            .unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let result = loop {
            runner.render_headless(&host);
            if let Ok(result) = answer.try_recv() {
                break result;
            }
            assert!(std::time::Instant::now() < until, "never answered");
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert!(
            matches!(result, crate::engine::CommandResult::Ok),
            "{result:?}"
        );
        // As the window's frame does after the commands (see `ui_after`).
        runner.show_moved();
        runner.varda.as_mut().unwrap().flush_saves();
        assert_eq!(recent_in(&recent), [open.clone(), before.clone()]);
        assert_eq!(*runner.recent_shows, [open.clone(), before]);

        // Once: a frame after it writes nothing more.
        std::fs::remove_file(&recent).unwrap();
        runner.show_moved();
        runner.varda.as_mut().unwrap().flush_saves();
        assert!(!recent.exists(), "written once for the one opening");
    }

    /// Quitting while a Save As copies the show: the show it moves to is
    /// the one the Recent list keeps, to open next time.
    #[test]
    fn quitting_mid_save_as_keeps_the_new_show_for_next_time() {
        let Some(mut runner) = headless_runner() else {
            return;
        };
        // As the window's runner quits.
        runner.config.headless = false;
        let tmp = tempfile::tempdir().unwrap();
        let recent = tmp.path().join("recent-shows.json");
        runner.recent_file = Some(recent.clone());
        runner.named_after = runner.varda.as_ref().unwrap().show_folder().to_path_buf();
        let target = tmp.path().join("Day 2");
        let varda = runner.varda.as_mut().unwrap();
        varda.slow_saves_for_test(std::time::Duration::from_millis(300));
        varda
            .save_show_as(&target, &crate::usecases::ui::UILayoutState::default())
            .unwrap();
        runner.shut_down();
        assert_eq!(recent_in(&recent).first(), Some(&target));
        assert!(target.join(".varda/scene.json").is_file());
    }

    /// A test's runner keeps no Recent list of this computer's: its first
    /// frame names the window after its scratch show, which once put that
    /// show at the head of the operator's list, for Nida to reopen.
    #[test]
    fn a_test_runner_keeps_no_recent_list_of_this_computers() {
        assert_eq!(runner().recent_file, None);
        let Some(mut runner) = headless_runner() else {
            return;
        };
        runner.show_moved();
        assert_eq!(runner.recent_file, None, "nowhere to write it");
    }

    // ── The windows' zoom ───────────────────────────────────────────

    /// A runner whose windows' choices are kept in `path`.
    fn runner_keeping(path: &std::path::Path) -> UIRunner {
        UIRunner::with_window_choices(
            AppConfig::parse_from(["varda", "--headless"]),
            crate::usecases::ui::window_choices::WindowChoiceStore::open(path.to_path_buf()),
        )
    }

    /// The zoom has stood a moment since it last changed: what is held of
    /// it is handed over, as the keeping of a frame that moment on would.
    fn zoom_stands(runner: &mut UIRunner) {
        if let Some(at) = runner.zoom_changed_at.as_mut() {
            *at = at.checked_sub(ZOOM_STANDS).expect("a clock that has run that long");
        }
        runner.keep_zoom(false);
    }

    /// One frame of the control window, each of `keys` pressed with ⌘
    /// held: its pass, as `render` runs it, and what the runner keeps of
    /// the frame after, the zoom then standing a moment — unless the
    /// engine is `late`, and that waits for the next.
    fn frame(runner: &mut UIRunner, keys: &[egui::Key], late: bool) {
        let modifiers = egui::Modifiers::COMMAND;
        let events = keys.iter().map(|&key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        });
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1920.0, 1080.0),
            )),
            events: events.collect(),
            ..Default::default()
        };
        let (mut output, mut actions) = runner.ui_pass(input, &ui::UIData::test_fixture());
        output.textures_delta.clear();
        if !late {
            runner.apply_screen_layout_actions(&mut actions);
            zoom_stands(runner);
        }
    }

    fn frame_with(runner: &mut UIRunner, keys: &[egui::Key]) {
        frame(runner, keys, false);
    }

    /// The screens' zooms in the windows' choices file.
    fn zooms_in(path: &std::path::Path) -> serde_json::Value {
        let file: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        file["zooms"].clone()
    }

    /// ⌘+ and ⌘− zoom the windows, from the frame they are pressed in; the
    /// zoom is written to the windows' choices when it changes, not every
    /// frame —
    /// for the kind of screen the control window is on, and no other. A
    /// screen come onto takes the zoom it was left at, at once; one with
    /// none of its own keeps the zoom, unwritten until changed there. The
    /// next run starts each screen at its own: there before a frame is
    /// laid out, and for a panel's window of its own, made at the same.
    #[test]
    fn nida_opens_each_screen_at_the_zoom_it_was_left_at() {
        const BIG: &str = "3840x2160@1";
        const SMALL: &str = "1920x1080@1";
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("Nida").join("windows.json");
        let mut runner = runner_keeping(&path);
        // The control window's screen, as told once the window is there.
        runner.on_screen(Some(BIG.into()));
        assert_eq!(runner.egui_ctx.zoom_factor(), 1.0, "none kept: as ever");
        frame_with(&mut runner, &[]);
        assert!(!path.exists(), "unchanged: nothing written");

        for _ in 0..5 {
            frame_with(&mut runner, &[egui::Key::Plus]);
        }
        assert_eq!(runner.egui_ctx.zoom_factor(), 1.5, "at once");
        assert!(path.is_file(), "written when it changed");
        std::fs::remove_file(&path).unwrap();
        frame_with(&mut runner, &[]);
        assert!(!path.exists(), "and not again while it stays");

        // Onto a screen with no zoom of its own: as it is, nothing written
        // until ⌘− there — which the first screen does not hear of.
        runner.on_screen(Some(SMALL.into()));
        frame_with(&mut runner, &[]);
        assert_eq!(runner.egui_ctx.zoom_factor(), 1.5);
        assert!(!path.exists(), "nothing changed there yet");
        frame_with(&mut runner, &[egui::Key::Minus]);
        frame_with(&mut runner, &[egui::Key::Minus]);
        assert_eq!(runner.egui_ctx.zoom_factor(), 1.3);
        assert!(path.is_file());
        runner.on_screen(Some(BIG.into()));
        assert_eq!(runner.egui_ctx.zoom_factor(), 1.5, "back, before a frame");
        runner.on_screen(Some(SMALL.into()));
        assert_eq!(runner.egui_ctx.zoom_factor(), 1.3);

        let mut next = runner_keeping(&path);
        assert_eq!(next.egui_ctx.zoom_factor(), 1.0, "its screen not told yet");
        next.on_screen(Some(BIG.into()));
        assert_eq!(next.egui_ctx.zoom_factor(), 1.5, "before a frame");
        let panel = egui::ViewportBuilder::default().with_inner_size([300.0, 200.0]);
        assert_eq!(
            egui_winit::create_winit_window_attributes(&next.egui_ctx, panel).inner_size,
            Some(winit::dpi::LogicalSize::new(450.0, 300.0).into()),
            "a panel's window at the zoom"
        );

        // ⌘0: back to no zoom there, for the run after too; the other
        // screen's is as it was.
        frame_with(&mut next, &[egui::Key::Num0]);
        let mut last = runner_keeping(&path);
        last.on_screen(Some(BIG.into()));
        assert_eq!(last.egui_ctx.zoom_factor(), 1.0);
        last.on_screen(Some(SMALL.into()));
        assert_eq!(last.egui_ctx.zoom_factor(), 1.3);
    }

    /// A file from before each kind of screen had its own zoom: its one
    /// zoom is where a screen with none of its own starts, and stays in
    /// the file for the next such screen once this one has its own.
    #[test]
    fn a_zoom_from_before_screens_had_their_own_is_where_a_new_screen_starts() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("windows.json");
        std::fs::write(&path, "{\"zoom\": 1.4}").unwrap();
        let mut runner = runner_keeping(&path);
        assert_eq!(runner.egui_ctx.zoom_factor(), 1.4);
        runner.on_screen(Some("1920x1080@1".into()));
        frame_with(&mut runner, &[]);
        assert_eq!(runner.egui_ctx.zoom_factor(), 1.4);
        frame_with(&mut runner, &[egui::Key::Num0]);

        let mut next = runner_keeping(&path);
        next.on_screen(Some("3840x2160@1".into()));
        assert_eq!(next.egui_ctx.zoom_factor(), 1.4, "a screen not met yet");
        let mut next = runner_keeping(&path);
        next.on_screen(Some("1920x1080@1".into()));
        assert_eq!(next.egui_ctx.zoom_factor(), 1.0, "the one it was changed on");
    }

    /// ⌘+ on one screen is that screen's, though the control window is on
    /// another before the frame's keeping has come round — the engine late
    /// for it. Left to egui the change waited for the next frame, landed on
    /// whichever screen the window was on by then, and was kept as its.
    #[test]
    fn a_zoom_key_is_the_screens_it_was_pressed_on() {
        const BIG: &str = "3840x2160@1";
        const SMALL: &str = "1920x1080@1";
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("windows.json");
        let mut runner = runner_keeping(&path);
        runner.on_screen(Some(BIG.into()));

        // Onto a screen with no zoom of its own, between the two frames.
        frame(&mut runner, &[egui::Key::Plus], true);
        assert_eq!(runner.egui_ctx.zoom_factor(), 1.1, "the windows' at once");
        runner.on_screen(Some(SMALL.into()));
        frame_with(&mut runner, &[]);
        assert_eq!(runner.egui_ctx.zoom_factor(), 1.1, "as it is there");
        assert_eq!(zooms_in(&path), serde_json::json!({ BIG: 1.1 }));

        // And onto one with its own.
        frame_with(&mut runner, &[egui::Key::Num0]);
        runner.on_screen(Some(BIG.into()));
        assert_eq!(runner.egui_ctx.zoom_factor(), 1.1);
        frame(&mut runner, &[egui::Key::Plus], true);
        runner.on_screen(Some(SMALL.into()));
        assert_eq!(runner.egui_ctx.zoom_factor(), 1.0, "its own, at once");
        frame_with(&mut runner, &[]);
        assert_eq!(runner.egui_ctx.zoom_factor(), 1.0);
        assert_eq!(
            zooms_in(&path),
            serde_json::json!({ BIG: 1.2, SMALL: 1.0 })
        );
    }

    /// ⌘+ held down, the zoom changing frame after frame, hands no file
    /// over to be written until the zoom has stood a moment — then one,
    /// with where it ended. As Nida quits what is held goes at once.
    #[test]
    fn a_zoom_still_changing_is_written_once_it_stands() {
        const BIG: &str = "3840x2160@1";
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("windows.json");
        let mut runner = runner_keeping(&path);
        runner.on_screen(Some(BIG.into()));
        // A frame with ⌘+ pressed, and what the runner keeps of it — the
        // next coming straight after.
        let press = |runner: &mut UIRunner, keys: &[egui::Key]| {
            let events = keys.iter().map(|&key| egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: true,
                modifiers: egui::Modifiers::COMMAND,
            });
            let input = egui::RawInput {
                events: events.collect(),
                ..Default::default()
            };
            let (mut output, mut actions) = runner.ui_pass(input, &ui::UIData::test_fixture());
            output.textures_delta.clear();
            runner.apply_screen_layout_actions(&mut actions);
        };
        for _ in 0..5 {
            press(&mut runner, &[egui::Key::Plus]);
        }
        assert_eq!(runner.egui_ctx.zoom_factor(), 1.5, "the windows' at once");
        assert!(!path.exists(), "still changing: not yet");
        zoom_stands(&mut runner);
        assert_eq!(zooms_in(&path), serde_json::json!({ BIG: 1.5 }));
        std::fs::remove_file(&path).unwrap();
        press(&mut runner, &[]);
        zoom_stands(&mut runner);
        assert!(!path.exists(), "written once");

        // Changed, and Nida quit before it has stood.
        press(&mut runner, &[egui::Key::Plus]);
        assert!(!path.exists());
        runner.shut_down();
        assert_eq!(zooms_in(&path), serde_json::json!({ BIG: 1.6 }));
    }

    /// With an engine, the windows' choices are the show's writer's to
    /// write, as the saved layouts are — not written here, the show held
    /// for the disk: a file the writer cannot write is not there, and
    /// said; the next change is written, what was held with it.
    #[test]
    fn the_windows_choices_are_written_by_the_shows_writer() {
        use ui::window_choices::{WindowChoiceStore, WindowChoices};
        let Some(mut runner) = headless_runner() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("Nida").join("windows.json");
        runner.window_choices = WindowChoiceStore::open(path.clone());
        let not_kept = |runner: &UIRunner| {
            said(runner.varda.as_ref().unwrap())
                .iter()
                .filter(|said| said.contains("Could not keep the window's choice"))
                .count()
        };
        // The writer's next file breaks; one written here would not.
        runner.varda.as_ref().unwrap().break_files_for_test(1);
        ui::zoom_now(&runner.egui_ctx, 1.5);
        runner.keep_zoom(true);
        runner.varda.as_mut().unwrap().flush_saves();
        assert!(!path.exists(), "the writer's to write, and it could not");
        assert_eq!(not_kept(&runner), 1, "said");

        let mut actions = ui::UIActions::new();
        actions.session.window_choices = Some(WindowChoices {
            settings_controls_below: true,
        });
        runner.apply_screen_layout_actions(&mut actions);
        runner.varda.as_mut().unwrap().flush_saves();
        assert_eq!(not_kept(&runner), 1);
        let kept = WindowChoiceStore::open(path);
        assert_eq!(kept.zoom(), 1.5, "held, and written with the next");
        assert!(kept.choices().settings_controls_below);
    }

    /// A layout chosen puts a window where it keeps it, in points at the
    /// zoom the windows are at now — whatever zoom its place was kept at;
    /// one from before the zoom was kept, as it reads. Asked once.
    #[test]
    fn a_layouts_window_goes_where_it_was_whatever_the_zoom() {
        use ui::screen_layout::{Pane, PaneWindow};
        let window = |pane, zoom, place| PaneWindow {
            pane,
            rect: Some([300.0, 150.0, 600.0, 400.0]),
            zoom,
            place,
        };
        let mut windows = [
            window(Pane::Audio, Some(1.5), true),
            window(Pane::Switcher, None, true),
            window(Pane::Rundown, Some(1.5), false),
        ];
        assert_eq!(
            placements(&mut windows, 1.0),
            vec![
                (Pane::Audio, [450.0, 225.0, 900.0, 600.0]),
                (Pane::Switcher, [300.0, 150.0, 600.0, 400.0]),
            ]
        );
        assert!(windows.iter().all(|w| !w.place), "asked once");
        assert!(placements(&mut windows, 1.0).is_empty());
    }
}
