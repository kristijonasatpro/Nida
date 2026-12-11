//! Per-frame view model: the engine state projected into plain data the panels
//! render from.
//!
//! Built once per frame by [`super::build_ui_data`]. Panels read this and never
//! touch the engine directly (/spec/ui-engine-boundary.md).

use super::{panels, CameraDetectMode};
use crate::audio::AudioSourceId;
use crate::channel::DeckRenderFps;
use crate::modulation::{ADSRStage, AudioReactMode, LFOWaveform, StepInterpolation};
use crate::params::ParamValue;
use crate::renderer::context::OutputSource;
use crate::renderer::slicer::{DomeGeometry, DomePreset};
use crate::surface::detect::DetectedContour;
use crate::surface::{CircleHint, ContentMapping, SurfaceOutputType, SurfacePath};
use crate::{BlendMode, ScalingMode};

/// Parameter info for UI rendering (collected before egui to avoid borrow conflicts)
#[derive(Clone)]
pub struct ParamUIInfo {
    pub name: String,
    pub label: Option<String>,
    pub value: ParamValue,
    pub min: Option<f32>,
    pub max: Option<f32>,
    /// A list setting's choices: each value and its name.
    pub choices: Option<Vec<(i32, String)>>,
}

/// Shader parameters info for UI (generator or effect)
#[derive(Clone)]
pub struct ShaderParamsUI {
    pub shader_name: String,
    pub params: Vec<ParamUIInfo>,
}

/// Modulation source data snapshot for UI display (paired with UUID)
#[derive(Clone)]
pub struct ModSourceUIEntry {
    pub uuid: String,
    pub source: ModSourceUI,
    /// Which notion of time this source follows. See /spec/timebase.md.
    pub timebase: crate::timebase::Timebase,
}

impl ModSourceUIEntry {
    /// Short label naming this source, for anywhere a modulator is listed as a
    /// choice or shown as the origin of a value. `idx` is the source's position
    /// in the full modulation list, which is also what picks its colour.
    pub fn label(&self, idx: usize) -> String {
        match &self.source {
            ModSourceUI::LFO { .. } => format!("LFO {}", idx + 1),
            ModSourceUI::Audio {
                freq_low,
                freq_high,
                ..
            } => format!("Audio {freq_low:.0}-{freq_high:.0}Hz"),
            ModSourceUI::ADSR { .. } => format!("ADSR {}", idx + 1),
            ModSourceUI::StepSequencer { .. } => format!("StepSeq {}", idx + 1),
            ModSourceUI::Analyzer { analyzer_type, .. } => {
                format!("Analyzer {} {}", analyzer_type, idx + 1)
            }
            ModSourceUI::Envelope { .. } => format!("Automation {}", idx + 1),
        }
    }
}

/// Modulation source data snapshot for UI display
#[derive(Clone)]
pub enum ModSourceUI {
    LFO {
        waveform: LFOWaveform,
        frequency: f32,
        phase: f32,
        amplitude: f32,
        bipolar: bool,
    },
    Audio {
        source_id: Option<AudioSourceId>,
        freq_low: f32,
        freq_high: f32,
        gain: f32,
        smoothing: f32,
        mode: AudioReactMode,
        noise_gate: f32,
    },
    ADSR {
        attack: f32,
        decay: f32,
        sustain: f32,
        release: f32,
        stage: ADSRStage,
    },
    StepSequencer {
        steps: Vec<f32>,
        rate: f32,
        interpolation: StepInterpolation,
        bipolar: bool,
    },
    Analyzer {
        deck_id: String,
        analyzer_type: String,
        output_name: String,
        smoothing: f32,
    },
    /// Automation curve. Edited in its arrangement lane rather than as a card in
    /// the right panel; see /spec/automation.md § UI.
    Envelope {
        breakpoints: Vec<crate::modulation::Breakpoint>,
    },
}

/// Infinite non-colliding modulation source colors via binary hue subdivision.
///
/// Uses the same subdivision algorithm as channel colors but offset by half the
/// hue wheel (0.26 vs 0.76) and with higher saturation / different lightness
/// bands, so modulator colors are always visually distinct from channel colors.
pub fn modulator_color(idx: usize) -> egui::Color32 {
    // Opposite side of the hue wheel from channel colors (0.76 + 0.5 = 0.26)
    const HUE_OFFSET: f32 = 0.26;

    // Brighter / more saturated styles than channels to stand out on dark UI
    const RING_STYLES: [(f32, f32); 6] = [
        (0.90, 0.55), // ring 0: vivid
        (0.85, 0.62), // ring 1: vivid light
        (0.95, 0.48), // ring 2: saturated deep
        (0.70, 0.70), // ring 3: soft bright
        (0.95, 0.42), // ring 4: very saturated dark
        (0.65, 0.75), // ring 5+: pastel
    ];

    let (ring, hue_frac) = panels::utils::hue_subdivision(idx);
    let hue = (HUE_OFFSET + hue_frac) % 1.0;
    let (sat, lit) = RING_STYLES[ring.min(RING_STYLES.len() - 1)];

    let (r, g, b) = panels::utils::hsl_to_rgb(hue, sat, lit);
    egui::Color32::from_rgb((r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8)
}

/// Modulation assignment snapshot for UI display
#[derive(Clone)]
pub struct ModAssignmentUI {
    pub source_id: String,
    pub amount: f32,
}

/// Effect info tuple for UI: (name, enabled, params)
/// Effect info for UI: (uuid, name, enabled, params)
pub type EffectInfo = (String, String, bool, ShaderParamsUI);

/// Video playback state snapshot for UI display
#[derive(Clone)]
pub struct VideoPlaybackUI {
    pub playing: bool,
    pub position: f64,
    pub duration: f64,
    /// The performer's set point, which is what the slider shows.
    pub speed: f64,
    /// The rate playback is actually running at, which is what the ghost
    /// indicator draws. See /spec/video-playback-modulation.md.
    pub effective_speed: f64,
    /// How far a modulator has carried the playhead. The scrub bar's ghost sits
    /// at `position - position_offset`, the point the swing is centred on.
    pub position_offset: f64,
    pub loop_mode: crate::video::LoopMode,
    pub in_point: f64,
    pub out_point: f64,
    pub frame_rate: f64,
    pub transport_sync: crate::video::DeckTransportSync,
    /// Decoded on the Mac's media engine rather than in software.
    pub hardware_decode: bool,
    /// Auto Play / Pause / Restart as it goes on and off air.
    pub auto: crate::engine::value::video::AutoPlayback,
    /// A sound file: nothing to see.
    pub sound_only: bool,
}

/// Auto-transition state snapshot for UI display
// Mirrors independent engine-side flags one-for-one; collapsing them would obscure the mapping.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone)]
pub struct AutoTransitionUI {
    pub enabled: bool,
    pub trigger_is_clip_end: bool,
    pub play_duration_value: f64,
    pub play_duration_is_beats: bool,
    pub transition_duration_value: f64,
    pub transition_duration_is_beats: bool,
    pub transition_shader_name: Option<String>,
    pub phase: crate::channel::DeckTransitionPhase,
}

/// Normalized (`0..1`) point-cloud params backing the bottom-bar faders.
/// See spec/depth-sensors.md.
#[derive(Clone)]
pub struct PointCloudUI {
    pub orbit_yaw: f32,
    pub orbit_pitch: f32,
    pub zoom: f32,
    pub point_size: f32,
    pub depth_min: f32,
    pub depth_max: f32,
    pub seed: f32,
    pub drift: f32,
    pub disruption: f32,
    /// 0 = Rgb, 1 = `DepthRamp`, 2 = Solid.
    pub color_mode: u8,
}

/// Normalized (`0..1`) depth-preprocessor params backing the bottom-bar faders.
/// See spec/depth-sensor-preprocessor.md.
#[derive(Clone)]
pub struct DepthPreproUI {
    pub sensor_name: String,
    pub near: f32,
    pub far: f32,
    pub smoothing: f32,
    pub hole_fill: f32,
    pub mask_feather: f32,
    pub motion_gain: f32,
    pub mirror: bool,
}

/// Screen-capture controls for the deck detail panel.
/// See spec/screen-capture.md.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone)]
pub struct ScreenCaptureUI {
    pub target_label: String,
    pub is_display: bool,
    /// The identity its display is kept by; none for a window, or a display
    /// kept by its name alone.
    pub target_uuid: Option<String>,
    /// A display kept by its name alone: whichever screen has that name
    /// now, until its screen is picked again.
    pub kept_by_name: bool,
    /// Normalized rate, matching `deck/<uuid>/capture/rate`.
    pub rate: f32,
    pub rate_fps: f32,
    /// `[x, y, w, h]`, normalized.
    pub crop: [f32; 4],
    pub show_cursor: bool,
    pub exclude_varda: bool,
    pub bound: bool,
    pub connected: bool,
}

/// Tap controls for the deck detail panel. See spec/program-tap.md.
#[derive(Clone)]
pub struct TapUI {
    /// `"master_program"`, `"channel"` or `"bus"`.
    pub kind: String,
    pub channel_uuid: Option<String>,
    /// The bus it shows, when `kind` is `"bus"`.
    pub bus_uuid: Option<String>,
    pub label: String,
    pub bound: bool,
}

/// Deck info for UI display
// Flat projection of independent deck flags (solo/mute/transparent/source kind).
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone)]
pub struct DeckUIInfo {
    pub deck_idx: usize,
    pub uuid: String,
    pub name: String,
    /// True when this deck's source is an HTML/Servo instance.
    pub is_html: bool,
    /// True when this deck's source is a depth sensor (point-cloud) source.
    pub is_depth_sensor: bool,
    /// Point-cloud controls (None = not a depth-sensor source).
    pub point_cloud: Option<PointCloudUI>,
    /// Depth-preprocessor controls (None = no `depth_sensor` preprocessor).
    pub depth_prepro: Option<DepthPreproUI>,
    /// Screen-capture controls (None = not a screen-capture source).
    pub screen_capture: Option<ScreenCaptureUI>,
    /// Tap controls (None = not a tap source).
    pub tap: Option<TapUI>,
    /// A playlist's items and where it has got (None = not a playlist).
    pub playlist: Option<crate::engine::value::playlist::PlaylistSnapshot>,
    /// A Slides input's talks and where it has got (None = not one).
    pub slides: Option<crate::engine::value::slides::SlidesSnapshot>,
    /// A timer's settings and what it reads (None = not a timer).
    pub timer: Option<crate::engine::value::timer::TimerSnapshot>,
    /// A lower third's rows, look and what is on air (None = not one).
    pub lower_third: Option<crate::engine::value::lower_third::LowerThirdSnapshot>,
    /// A text input's text and look (None = not one).
    pub text: Option<crate::engine::value::text::TextSnapshot>,
    /// A PowerPoint input's show (None = not a PowerPoint input).
    pub presentation: Option<crate::engine::value::presentation::PresentationSnapshot>,
    /// A presenter view: the PowerPoint input's layer it shows.
    pub presenter_of: Option<String>,
    /// A presenter view's layout.
    pub presenter_layout: Option<crate::engine::value::presentation::PresenterLayout>,
    /// An input kept offline, as saved: why (None = not offline).
    pub offline: Option<String>,
    /// How a camera's picture is read into colours (None = not a camera).
    pub camera_colour: Option<crate::engine::value::camera::CameraColour>,
    /// What a camera's picture is coded as (None = not a camera).
    pub camera_profile: Option<crate::engine::value::camera::CameraProfile>,
    /// Whether a camera's newest picture is shown every frame (None = not a
    /// camera).
    pub camera_lowest_latency: Option<bool>,
    /// What a camera sends, as its pictures say (None = not a camera, or no
    /// picture read yet).
    pub camera_signal: Option<crate::engine::value::camera::CameraSignal>,
    /// A stream layer's stream as it is now (None = not a stream input).
    pub stream: Option<crate::engine::types::StreamReceiverSnapshot>,
    /// A camera layer's camera, by id.
    pub camera_id: Option<crate::camera::CameraId>,
    /// The format its camera is opened at; none, its best.
    pub camera_mode: Option<crate::engine::value::camera::CameraMode>,
    /// True when the interactive window is currently open for this deck.
    pub is_html_interactive: bool,
    pub opacity: f32,
    /// Effective opacity accounting for auto-transition state (for visual feedback only)
    pub effective_opacity: f32,
    pub blend_mode: BlendMode,
    pub solo: bool,
    pub mute: bool,
    /// True when this deck preserves source alpha (transparent compositing).
    pub transparent: bool,
    pub scaling_mode: Option<ScalingMode>,
    /// The source picture's size, for a source a scaling mode fits.
    pub source_size: Option<[u32; 2]>,
    /// A colour layer's colour, straight RGBA 0 to 1.
    pub solid_color: Option<[f32; 4]>,
    pub generator: ShaderParamsUI,
    pub effects: Vec<EffectInfo>,
    /// Video playback state (only present for video decks)
    pub video_playback: Option<VideoPlaybackUI>,
    /// Auto-transition state (None = no auto-transition configured)
    pub auto_transition: Option<AutoTransitionUI>,
    /// Per-deck render FPS setting
    pub render_fps: DeckRenderFps,
    /// Resolution the deck renders at, relative to the master.
    pub render_scale: crate::deck::DeckRenderScale,
    /// Effective render rate this deck is achieving
    pub effective_render_fps: f32,
    /// Smoothed render cost in microseconds
    pub render_cost_us: f32,
    /// GPU-measured render cost in microseconds (0 = not available)
    pub gpu_render_cost_us: f32,
}

/// Channel info for UI display
#[derive(Clone)]
pub struct ChannelUIInfo {
    pub ch_idx: usize,
    pub uuid: String,
    pub name: String,
    /// Never named: `name` is "Input 8", by where it is, not one given.
    pub unnamed: bool,
    pub opacity: f32,
    pub blend_mode: BlendMode,
    pub decks: Vec<DeckUIInfo>,
    pub effects: Vec<EffectInfo>,
    /// An overlay in Main mode: switched on and off over Main.
    pub overlay: bool,
    /// Where it is on air: "Main", or the name of the bus showing it (see
    /// `ChannelSnapshot::on_air`). `None` off air.
    pub on_air: Option<String>,
    /// The colour the operator gave it; `None` takes the one its place
    /// gives (see [`ChannelUIInfo::accent`]).
    pub color: Option<egui::Color32>,
}

impl ChannelUIInfo {
    /// Its number: where it is in the Inputs row, as its tile shows it.
    pub fn number(&self) -> usize {
        self.ch_idx + 1
    }

    /// Its colour: the one the operator gave it, else the one its place
    /// gives — on its tile, its switcher buttons, its settings.
    pub fn accent(&self) -> egui::Color32 {
        self.color
            .unwrap_or_else(|| crate::usecases::ui::panels::utils::channel_color(self.ch_idx))
    }

    /// Its number, then its name — as its tile, the Audio Mixer and the
    /// lists to pick an input from show it. One never named is its number.
    pub fn numbered(&self) -> String {
        let number = self.number();
        if self.unnamed {
            format!("{number}  Input")
        } else {
            format!("{number}  {}", self.name)
        }
    }
}

/// Audio input device info for UI display.
#[derive(Clone)]
pub struct AudioDeviceUI {
    pub id: AudioSourceId,
    pub name: String,
    pub active: bool,
}

/// Audio data snapshot for UI display
#[derive(Clone)]
pub struct AudioUIData {
    pub level: f32,
    pub bass: f32,
    pub mid: f32,
    pub treble: f32,
    pub bpm: Option<f32>,
    pub beat_phase: f32,
    pub enabled: bool,
    /// Available audio input devices
    pub devices: Vec<AudioDeviceUI>,
    /// FFT spectrum of primary source (for spectrum visualization, 256 bins)
    pub fft: Vec<f32>,
    /// Sample rate of primary source
    pub sample_rate: f32,
}

/// Notification snapshot for UI rendering (avoids borrowing `NotificationSystem` during egui)
#[derive(Clone)]
pub struct NotificationUI {
    /// The notification's id, which putting it away names.
    pub id: u64,
    pub level: crate::notifications::NotificationLevel,
    pub message: String,
    pub progress: f32,
}

/// Per-channel render statistics for the FPS popover
pub struct ChannelRenderStats {
    pub name: String,
    /// The channel's frame rate as its motion shows it: the slowest visible
    /// layer that moves (see `channel_fps`).
    pub fps: f32,
    /// Number of active (rendered) decks
    pub active_deck_count: u32,
    /// Total channel render time in milliseconds
    pub render_time_ms: f32,
    /// Off air, and its tile left undrawn for now: its draw made frames
    /// start late (see `Mixer::frame_started_late`).
    pub tile_rests: bool,
    /// How often it is drawn, and what every frame for, as the GPU pop-up
    /// says it: "on air", "Preview of LED", "cued", "tile", "–" (see
    /// `ChannelSnapshot::drawn`).
    pub drawn: String,
}

/// SRT source entry for the library panel config card
#[derive(Clone)]
pub struct SrtLibraryEntry {
    pub url: String,
    pub mode: crate::stream::SrtMode,
    pub connected: bool,
}

/// HLS source entry for the library panel
#[derive(Clone)]
pub struct HlsLibraryEntry {
    pub url: String,
    pub connected: bool,
}

/// DASH source entry for the library panel
#[derive(Clone)]
pub struct DashLibraryEntry {
    pub url: String,
    pub connected: bool,
}

/// RTMP source entry for the library panel
#[derive(Clone)]
pub struct RtmpLibraryEntry {
    pub url: String,
    pub mode: crate::stream::RtmpMode,
    pub connected: bool,
}

/// HTML source entry for the library panel
#[derive(Clone)]
pub struct HtmlLibraryEntry {
    pub url: String,
    pub active: bool,
}

/// All collected data needed to render the UI
// Aggregate view model; its bools are unrelated engine states, not a state machine.
#[allow(clippy::struct_excessive_bools)]
pub struct UIData {
    pub generators: Vec<(String, usize)>,
    /// The Broadcast backgrounds, by mood (also among `generators`).
    pub broadcast: Vec<crate::engine::BroadcastLook>,
    pub filters: Vec<(String, usize)>,
    /// The frames a layer's picture can be put in (Position → Frame).
    pub frames: Vec<crate::engine::FrameLook>,
    /// Each masked effect's mask, by effect UUID.
    pub effect_masks: std::collections::HashMap<String, crate::engine::value::mask::EffectMask>,
    /// For each mask on a layer, by effect UUID: where a point of the mask
    /// is in the layer's frame now, as the layer has been placed since the
    /// mask was drawn.
    pub mask_frames: std::collections::HashMap<String, crate::engine::value::mask::Affine>,
    /// How each layer that is placed anywhere but filling the frame is
    /// placed now, by layer UUID: what a mask drawn on the picture shown is
    /// drawn against.
    pub layer_placed: std::collections::HashMap<String, Vec<crate::engine::value::mask::Placement>>,
    pub shader_count: usize,
    pub channels: Vec<ChannelUIInfo>,
    pub master_effect_info: Vec<EffectInfo>,
    pub modulation_sources: Vec<ModSourceUIEntry>,
    /// Current computed values for each modulation source by UUID
    pub modulation_current_values: std::collections::HashMap<String, f32>,
    /// Modulation assignments: `param_key` -> list of (`source_id`, amount)
    pub modulation_assignments: std::collections::HashMap<String, Vec<ModAssignmentUI>>,
    /// User-defined macro controls (one control → many parameter targets).
    pub macros: Vec<crate::macros::Macro>,
    pub audio: AudioUIData,
    /// Deck preview textures keyed by deck UUID. UUID keys survive reordering
    /// and removal, so the map needs no reindex pass — see
    /// [`/spec/api-addressing.md`].
    pub deck_preview_textures: std::collections::HashMap<String, egui::TextureId>,
    /// Channel preview textures keyed by `ch_idx`
    pub channel_preview_textures: std::collections::HashMap<usize, egui::TextureId>,
    /// Output preview textures keyed by output index
    pub output_preview_textures: std::collections::HashMap<usize, egui::TextureId>,
    pub main_output_texture: Option<egui::TextureId>,
    /// The Preview monitor's picture, stepped a show frame a window frame
    /// (see `monitor_frames`), and the input it is of.
    pub preview_monitor_texture: Option<(usize, egui::TextureId)>,
    pub notifications: Vec<NotificationUI>,
    /// Crossfader position (0.0 = A, 1.0 = B)
    pub crossfader: f32,
    /// Whether an auto-crossfade is currently running
    pub auto_crossfade_active: bool,
    /// Progress of auto-crossfade (0.0–1.0), if active
    pub auto_crossfade_progress: f32,
    /// Current tonemap mode
    pub tonemap_mode: crate::renderer::tonemap::TonemapMode,
    /// Active LUT filename (if any)
    pub active_lut_filename: Option<String>,
    /// Available LUT files in .varda/luts/
    pub available_luts: Vec<String>,
    /// Whether MIDI learn mode is active
    pub midi_learn_active: bool,
    /// The parameter path currently waiting for MIDI learn
    pub midi_learn_target: Option<String>,
    /// Whether keyboard learn mode is active
    pub keyboard_learn_active: bool,
    /// Display string for current keyboard learn target
    pub keyboard_learn_target: Option<String>,
    /// All current keybindings (read-only snapshot for dispatch + settings panel)
    pub keymap_bindings:
        std::collections::HashMap<crate::keymap::KeyCombo, crate::keymap::KeyTarget>,
    /// How the clicker read with another app in front stands (see
    /// `crate::clicker`).
    pub clicker: crate::clicker::ClickerStatus,
    /// Available transition shader names (from registry)
    pub transition_names: Vec<String>,
    /// Currently active transition name, if any
    pub active_transition_name: Option<String>,
    /// Currently selected deck for detail view in bottom bar (`ch_idx`, `deck_idx`)
    pub selected_deck: Option<(usize, usize)>,
    /// Currently selected channel for detail view in bottom bar (`ch_idx`)
    pub selected_channel: Option<usize>,
    /// Whether the master output is selected for detail view in bottom bar
    pub selected_master: bool,
    /// Currently selected sequence for detail view in bottom bar (`seq_idx`)
    pub selected_sequence: Option<usize>,
    /// Currently selected step within the selected sequence (`seq_idx`, `step_idx`)
    pub selected_sequence_step: Option<(usize, usize)>,
    /// Currently selected macro (by UUID) for detail view in bottom bar
    pub selected_macro: Option<String>,
    /// Unified outputs (windowed + headless) for UI display
    pub outputs: Vec<OutputUI>,
    /// Surfaces in the stage layout
    pub surfaces: Vec<SurfaceUI>,
    /// Whether the full-screen stage editor is open (replaces deck view)
    pub stage_editor_open: bool,
    /// Whether the central area shows the arrangement timeline instead of the
    /// mixer. See /spec/arrangement.md § UI.
    pub arrangement_mode_open: bool,
    /// The scene's arrangement, absent in a Performance-only scene.
    pub arrangement: Option<crate::engine::types::ArrangementSnapshot>,
    /// Timeline horizontal zoom, in pixels per second of show time.
    pub arrangement_pixels_per_second: f32,
    /// Show position at the timeline's left edge.
    pub arrangement_scroll: f64,
    /// Rows scrolled off the top of the timeline, in pixels.
    pub arrangement_scroll_y: f32,
    /// Whether timeline edits round to whole frames at the ruler's rate.
    pub arrangement_snap: bool,
    /// The stretch of show being worked on. Seeded from the transport's loop on
    /// a scene that was saved with one, so a durable loop opens visible.
    pub arrangement_focus: Option<crate::usecases::ui::state::FocusRange>,
    /// What copy is holding, so a menu can name it and disable Paste when it
    /// holds nothing that fits. See /spec/clipboard.md § UI surface.
    pub clipboard: Option<crate::engine::ClipboardSummary>,
    /// Whether the 3D dome preview is open in the stage editor
    pub dome_preview_open: bool,
    /// Dome preview texture (rendered 3D hemisphere)
    pub dome_preview_texture: Option<egui::TextureId>,
    /// Whether the stage editor is in 3D Dome mode (vs 2D Polygon mode)
    pub dome_mode_active: bool,
    /// Active dome preset
    pub dome_preset: DomePreset,
    /// Active dome geometry (radius, truncation, tilt)
    pub dome_geometry: DomeGeometry,
    /// Size the domemaster is rendered at (square)
    pub domemaster_resolution: crate::renderer::dome::DomemasterResolution,
    /// Camera detection mode texture (live camera feed registered with egui)
    pub camera_detect_texture: Option<egui::TextureId>,
    /// Current camera detection mode state
    pub camera_detect_mode: CameraDetectMode,
    /// Contours detected in current frame (for overlay rendering)
    pub camera_detect_contours: Vec<DetectedContour>,
    /// Whether the library panel (left sidebar) is open
    pub library_panel_open: bool,
    /// Whether the right panel (master output sidebar) is open
    pub right_panel_open: bool,
    /// Which panels the window shows, and where.
    pub screen: crate::usecases::ui::screen_layout::ScreenLayout,
    /// The operator's saved layouts, for the Layout menu.
    pub saved_layouts: std::sync::Arc<Vec<crate::usecases::ui::screen_layout::SavedLayout>>,
    /// The open show's name (its folder's) and folder.
    pub show_name: String,
    pub show_folder: std::path::PathBuf,
    /// Shows opened lately, the latest first, for the Show menu.
    pub recent_shows: std::sync::Arc<Vec<std::path::PathBuf>>,
    /// The copies kept of this show as it was opened, the newest first, for
    /// the Show menu's Backups.
    pub show_copies: std::sync::Arc<Vec<crate::persistence::backups::ShowCopy>>,
    /// Choices made in windows, kept for every show (see `window_choices`).
    pub window_choices: crate::usecases::ui::window_choices::WindowChoices,
    /// Why another show cannot be opened now (the stream or recording is
    /// running), if it cannot.
    pub show_switch_refused: Option<String>,
    /// Channels folded to a strip in the Inputs panel, by UUID.
    pub collapsed_channels: Vec<String>,
    /// Stage editor grid size (normalized, e.g. 0.05 = 20 divisions)
    pub stage_editor_grid_size: f32,
    /// Whether snap-to-grid is enabled in the stage editor
    pub stage_editor_snap: bool,
    /// Available display monitors (refreshed each frame)
    pub available_monitors: Vec<MonitorInfo>,
    /// Production buses, in order.
    pub buses: Vec<BusUI>,
    /// The rundown: its steps, where the show is, what comes next.
    pub rundown: crate::engine::RundownSnapshot,
    /// The audio mixer: buses, source strips, meters, sound devices.
    pub audio_mix: crate::audio_mix::AudioMixSnapshot,
    /// Main, the vMix way: the mode, what is on air, fades, overlays.
    pub main: crate::mixer::MainSnapshot,
    /// The stream's settings, keys and passwords included, for its window.
    pub stream_settings: crate::streaming::StreamSettings,
    /// How the stream and each destination are doing.
    pub stream_status: crate::streaming::StreamStatus,
    /// Recording: settings and how it is doing.
    pub record: crate::record::RecordSnapshot,
    /// Connected MIDI devices
    pub midi_devices: Vec<MidiDeviceUI>,
    /// Current MIDI mappings (for display)
    pub midi_mappings: Vec<MidiMappingUI>,
    /// The show's mappings of controllers that are not connected: each
    /// controller's name, and how many wait for it.
    pub midi_waiting: Vec<(String, usize)>,
    /// Available camera devices (name, id)
    pub cameras: Vec<(String, crate::camera::CameraId)>,
    /// The OS refuses this app the cameras (Camera access off on a Mac).
    pub camera_access_denied: bool,
    /// The cameras whose sound comes with their pictures (Blackmagic
    /// inputs): into the mixer by themselves.
    pub cameras_with_own_sound: Vec<crate::camera::CameraId>,
    /// The cameras that take the format coming in, whatever they were
    /// opened at: no format to choose.
    pub cameras_following_signal: Vec<crate::camera::CameraId>,
    /// macOS camera effects on for this app, which change every camera's
    /// picture on air (see `CameraSnapshot::video_effects`).
    pub camera_video_effects: Vec<String>,
    /// The sizes and rates each camera offers, largest and fastest first.
    pub camera_modes: Vec<(
        crate::camera::CameraId,
        Vec<crate::engine::value::camera::CameraMode>,
    )>,
    /// Detected depth sensors (name, id)
    pub depth_sensors: Vec<(String, crate::depth::DepthSensorId)>,
    /// Capture targets found by the last screen-capture scan.
    pub capture_targets: Vec<crate::engine::CaptureTargetSnapshot>,
    /// Screen-recording permission state (`granted` / `denied` / …). Rendered
    /// inline in the library panel, because it is the reason a capture deck can
    /// be black. See spec/screen-capture.md § Permissions.
    pub screen_capture_permission: String,
    /// Whether screen capture is compiled in and not disabled by CLI flag.
    pub screen_capture_available: bool,
    /// Discovered NDI sources (name)
    pub ndi_sources: Vec<String>,
    /// Blackmagic devices that can put out video (see `crate::decklink`).
    pub decklink_devices: Vec<crate::decklink::DeckLinkDevice>,
    /// Whether NDI runtime is available
    pub ndi_available: bool,
    /// Discovered Syphon servers (name)
    pub syphon_sources: Vec<String>,
    /// Whether Syphon framework is available
    pub syphon_available: bool,
    /// SRT library source configs for the library panel
    pub srt_library_configs: Vec<SrtLibraryEntry>,
    /// HLS library source configs
    pub hls_library_configs: Vec<HlsLibraryEntry>,
    /// DASH library source configs
    pub dash_library_configs: Vec<DashLibraryEntry>,
    /// RTMP library source configs
    pub rtmp_library_configs: Vec<RtmpLibraryEntry>,
    /// HTML library source configs
    pub html_library_configs: Vec<HtmlLibraryEntry>,
    // Recording/SRT state is now per-output (see OutputUI.is_active, active_duration)
    /// Transition sequences (multiple named sequences)
    pub sequences: Vec<SequenceUIData>,
    /// Number of channels (for channel dropdowns in sequence builder)
    pub channel_count: usize,
    /// Pipeline-derived FPS: average of per-channel FPSes (from deck render timing)
    pub fps: f32,
    /// Per-channel render stats: (`channel_name`, `fps`, `active_deck_count`, `render_time_ms`)
    pub channel_render_stats: Vec<ChannelRenderStats>,
    /// GPU device name (e.g. "Apple M1 Pro")
    pub gpu_device_name: String,
    /// GPU backend (e.g. "Metal", "Vulkan", "Dx12")
    pub gpu_backend: String,
    /// GPU driver info string
    pub gpu_driver: String,
    /// GPU driver version/info
    pub gpu_driver_info: String,
    /// GPU device type (e.g. "`DiscreteGpu`", "`IntegratedGpu`")
    pub gpu_device_type: String,
    /// GPU utilization % (0–100), from GPU timestamp data
    pub gpu_utilization: f32,
    /// Whether `gpu_utilization` is the OS's own figure for how busy the GPU
    /// is (macOS), rather than Nida's estimate from the layers' costs.
    pub gpu_utilization_measured: bool,
    /// Late frames of the last five seconds: the refreshes that showed no
    /// new frame — missed by frames started more than half a frame late, or
    /// the show short of its rate by them (`app::late_frames`, the API's
    /// `pacing.late_frames`); none uncapped.
    pub late_frames: u32,
    /// The output whose screen held the most frames too long in the last
    /// five seconds, and how many (see [`OutputUI::held_frames`]); `None`
    /// with none held.
    pub held_output: Option<(String, u32)>,
    /// Nida's own share of the GPU (0–100), as Activity Monitor shows it.
    pub nida_gpu: Option<f32>,
    /// Nida's own memory in bytes (its footprint, as Activity Monitor).
    pub nida_ram: Option<u64>,
    /// CPU usage % (0–100)
    pub cpu_usage: f32,
    /// RAM used in bytes
    pub ram_used: u64,
    /// RAM total in bytes
    pub ram_total: u64,
    /// Clock sync source label ("Audio", "MIDI", "OSC", "None")
    pub clock_source: String,
    /// Clock sync BPM (if active)
    pub clock_bpm: Option<f32>,
    /// Clock sync active
    pub clock_active: bool,
    /// Clock MIDI device name (if source is MIDI)
    pub clock_device_name: Option<String>,
    /// Detected MIDI clock sources for the popover
    pub clock_detected_midi: Vec<crate::engine::types::DetectedClockSourceSnapshot>,
    /// Whether OSC clock is currently active
    pub clock_osc_active: bool,
    /// OSC BPM (if active)
    pub clock_osc_bpm: Option<f32>,
    /// Audio BPM (fallback)
    pub clock_audio_bpm: Option<f32>,
    /// Current clock preference label
    pub clock_preference: String,
    /// Device ID if preference is `ForceMidi`
    pub clock_preference_force_device_id: Option<crate::midi::DeviceId>,
    /// Manual BPM value (if preference is `ForceManual`)
    pub clock_manual_bpm: Option<f32>,
    /// How many modulation sources are locked to the beat. Drives the readout's
    /// emphasis; see /spec/transport.md § Tempo and position are both shown.
    pub clock_beat_followers: usize,
    /// Absolute show position. Distinct from the tempo clock above; see
    /// /spec/transport.md.
    pub transport: crate::engine::types::TransportSnapshot,
    /// Every timecode input being listened to, and which one is driving.
    /// Read by the transport popover so a bad cable is diagnosable separately
    /// from a stopped show. See /spec/timecode.md.
    pub timecode: crate::engine::types::TimecodeSnapshot,
    /// Current master render width
    pub render_width: u32,
    /// Current master render height
    pub render_height: u32,
    /// Whether the render resolution follows the output screens.
    pub render_auto: bool,
    /// A smaller size for the show that every output still gets all it
    /// shows from (see `VardaApp::render_hint`).
    pub render_hint: Option<crate::app::RenderHint>,
    /// GPU's maximum 2D texture dimension — the only bound on custom render
    /// resolution (Varda imposes no artificial cap).
    pub max_render_dimension: u32,
    /// Target FPS (0 = uncapped)
    pub target_fps: u32,
    /// Latency: frames the GPU may still be drawing when the next starts
    /// (1 Low, 2 Normal, 3 High).
    pub frames_in_flight: u32,
    /// Night Shift kept off while an output is on a screen.
    pub night_shift_off: bool,
    /// The control window's screen set to the show's rate while Nida runs.
    pub control_screen_rate: bool,
    /// The monitors mix frames on a screen that does not fit the show's
    /// rate.
    pub smooth_monitors: bool,
    /// Whether undo is available
    pub can_undo: bool,
    /// Whether redo is available
    pub can_redo: bool,
    /// Number of decks currently loading in background threads
    pub pending_deck_loads: usize,
    /// Loaded deck preset names (from `PresetLibrary`)
    pub deck_presets: Vec<String>,
    /// Loaded channel preset names (from `PresetLibrary`)
    pub channel_presets: Vec<String>,
}

/// Read-only snapshot of a single transition sequence
#[derive(Clone)]
pub struct SequenceUIData {
    /// Stable UUID — the address for every sequence command.
    pub uuid: String,
    /// Display name
    pub name: String,
    /// Whether the sequence is enabled
    pub enabled: bool,
    /// Whether the sequencer is currently playing
    pub playing: bool,
    /// Current step index (while playing)
    pub current_step: usize,
    /// Elapsed time within the current step (seconds)
    pub step_elapsed: f64,
    /// Step descriptions for display
    pub steps: Vec<SequenceStepUI>,
}

/// A single step displayed in the sequence builder
#[derive(Clone)]
pub struct SequenceStepUI {
    pub label: String,
    pub kind: SequenceStepKindUI,
}

/// UI-friendly step kind representation
#[derive(Clone)]
pub enum SequenceStepKindUI {
    Fade {
        from_ch: String,
        to_ch: String,
        duration_val: f64,
        duration_unit: crate::channel::DurationUnit,
        easing: String,
        transition_shader: Option<String>,
        target_amount: f32,
    },
    Wait {
        duration_val: f64,
        duration_unit: crate::channel::DurationUnit,
    },
    GoTo {
        step_index: usize,
    },
}

/// A production bus as the switcher shows it.
#[derive(Clone)]
pub struct BusUI {
    pub bus: crate::engine::BusSnapshot,
    /// The monitor the bus is shown on, if any — including one it is still
    /// waiting for.
    pub screen: Option<String>,
}

/// Info about an available display monitor (for UI display selector)
#[derive(Clone)]
pub struct MonitorInfo {
    /// What outputs address it by.
    pub name: String,
    pub index: usize,
    pub width: u32,
    pub height: u32,
    /// The control window is on this screen.
    pub is_control: bool,
    /// How it is shown: the name given to it, or what the platform calls
    /// it, with its size and rate.
    pub label: String,
    /// What the platform calls it ("Color LCD").
    pub model: Option<String>,
    /// The name given to it on this computer.
    pub given_name: Option<String>,
    /// Its lasting identity (see `app::screens`).
    pub identity: String,
    /// This Mac's screen: the one with the menu bar.
    pub main: bool,
}

/// MIDI device info for UI display.
#[derive(Clone)]
pub struct MidiDeviceUI {
    pub id: crate::midi::DeviceId,
    pub name: String,
    pub enabled: bool,
    pub has_output: bool,
    pub profile: String,
}

/// MIDI mapping entry for UI display.
#[derive(Clone)]
pub struct MidiMappingUI {
    pub key: crate::midi::MidiKey,
    pub key_display: String,
    pub device_name: String,
    pub param_path: String,
}

/// Snapshot of a surface assignment for UI display
#[derive(Clone)]
pub struct SurfaceAssignmentUI {
    pub surface_uuid: String,
    pub surface_name: String,
    pub enabled: bool,
    /// Per-surface overlap zones (Auto mode). Empty when Manual or no overlaps.
    pub overlap_zones: crate::renderer::edge_blend::SurfaceOverlapZones,
}

/// Snapshot of an output's state for UI display (unified — windowed or headless)
#[derive(Clone)]
pub struct OutputUI {
    pub uuid: String,
    pub name: String,
    /// The output target (unified enum)
    pub target: crate::renderer::context::OutputTarget,
    /// Current display target label (e.g. "Windowed", "Rec: /path", "SRT: srt://...")
    pub target_label: String,
    /// Whether this output is windowed (has an OS window)
    pub is_windowed: bool,
    /// Whether this output is actively recording/streaming (headless only)
    pub is_active: bool,
    /// Duration of active recording/streaming
    pub active_duration: std::time::Duration,
    pub surface_assignments: Vec<SurfaceAssignmentUI>,
    pub calibration_mode: crate::renderer::context::CalibrationMode,
    /// Edge blend mode (Auto / Manual)
    pub edge_blend_mode: crate::renderer::edge_blend::EdgeBlendMode,
    /// Edge blending configuration
    pub edge_blend: crate::renderer::edge_blend::EdgeBlendConfig,
    /// Per-output rotation (0°/90°/180°/270°)
    pub rotation: crate::renderer::context::OutputRotation,
    /// Persisted precision and dithering request.
    pub presentation_request: crate::engine::value::render::PresentationRequest,
    /// Runtime format selected by the active adapter.
    pub resolved_presentation: crate::engine::value::render::ResolvedPresentation,
    /// Audio passthrough health for an active ffmpeg output (None = video-only).
    pub audio_passthrough: Option<AudioPassthroughUI>,
    /// ffmpeg video health (None = no subprocess on this output).
    pub delivery: Option<DeliveryHealthUI>,
    /// Pixel size of the texture the output panel previews. A headless output
    /// is at the render resolution; a windowed one is at its (rotated) window
    /// size, which need not share the render aspect. The panel has to size the
    /// widget from this rather than from the render resolution, or a windowed
    /// preview is stretched whenever the two disagree.
    pub preview_width: u32,
    pub preview_height: u32,
    /// What a headless output sends (`Master` or a bus); `None` for a window.
    pub source: Option<crate::renderer::context::OutputSource>,
    /// The audio-mixer bus a recording or stream carries.
    pub audio_bus: Option<String>,
    /// The LED screens the output's feed carries, when it is an LED feed.
    pub led: Option<crate::engine::value::led::LedLayout>,
    /// Of the last five seconds' frames, those its screen held too long —
    /// the one before each repeated: the stutter an eye sees on that screen,
    /// which the show's own frame rate does not say (a window's; none for a
    /// recording or a stream, whose own figures say what they dropped).
    pub held_frames: u32,
}

/// Live audio passthrough health for an active output.
#[derive(Clone)]
pub struct AudioPassthroughUI {
    /// Selected capture device name.
    pub device: String,
    /// PCM chunks written to ffmpeg so far.
    pub frames_written: u64,
    /// PCM chunks dropped on backpressure.
    pub frames_dropped: u64,
    /// Samples of silence written in place of those drops. This, not the chunk
    /// count, is what the listener hears.
    pub silence_spliced: u64,
}

/// Live ffmpeg video health for an active recording or stream.
#[derive(Clone)]
pub struct DeliveryHealthUI {
    pub frames_written: u64,
    pub frames_dropped: u64,
    pub frames_padded: u64,
}

/// Dome-mode UI actions (camera interaction, mode toggle, config changes).
#[derive(Debug, Clone)]
pub enum DomeAction {
    /// Toggle between 2D Polygon mode and 3D Dome mode
    SetMode(bool),
    /// Set dome preset
    SetPreset(DomePreset),
    /// Set dome radius
    SetRadius(f32),
    /// Set dome truncation angle in degrees
    SetTruncation(f32),
    /// Set dome tilt angle in degrees
    SetTilt(f32),
    /// Set content azimuth rotation in degrees
    SetContentAzimuth(f32),
    /// Set content elevation rotation in degrees
    SetContentElevation(f32),
    /// Set content roll rotation in degrees
    SetContentRoll(f32),
    /// Rotate orbit camera by pixel delta
    RotateCamera { delta_x: f32, delta_y: f32 },
    /// Zoom orbit camera by scroll delta
    ZoomCamera { delta: f32 },
    /// Reset orbit camera to default
    ResetCamera,
}

/// Snapshot of a surface for UI display
#[derive(Clone)]
pub struct SurfaceUI {
    pub uuid: String,
    pub name: String,
    pub vertices: Vec<[f32; 2]>,
    pub extra_contours: Vec<Vec<[f32; 2]>>,
    pub source: OutputSource,
    pub content_mapping: ContentMapping,
    pub output_type: SurfaceOutputType,
    pub circle_hint: Option<CircleHint>,
    /// Effective per-surface warp (corner-pin or mesh); `None` = no warp. While
    /// `warp_bound`, this is the shape-conforming warp. Drives the stage
    /// bottom-bar warp editor.
    pub warp: Option<crate::renderer::warp::WarpMode>,
    /// Whether the warp auto-conforms to the surface shape. When `true` the
    /// bottom-bar warp controls are locked (read-only).
    pub warp_bound: bool,
    /// Curve authoring path, when the surface is bezier-edited. Drives the
    /// anchor/handle overlay and edge hit-testing in the stage editor.
    pub path: Option<SurfacePath>,
    /// Subtractive cut-out holes (8i.7), drawn as editable overlay contours.
    pub holes: Vec<SurfacePath>,
    /// Flattened hole contours (canvas coords) for overlay rendering.
    pub hole_contours: Vec<Vec<[f32; 2]>>,
}

impl UIData {
    /// The camera listed as macOS has it that is the same Blackmagic box as
    /// camera `id` — one read through Blackmagic's own way, its sound with
    /// its pictures: only when that is certain, one of each by the box's
    /// exact name.
    pub fn macos_twin(
        &self,
        id: crate::camera::CameraId,
    ) -> Option<(String, crate::camera::CameraId)> {
        use crate::decklink::input::same_box;
        if !self.cameras_with_own_sound.contains(&id) {
            return None;
        }
        let name = &self.cameras.iter().find(|(_, c)| *c == id)?.0;
        let own = |c: &crate::camera::CameraId| self.cameras_with_own_sound.contains(c);
        let ours = self
            .cameras
            .iter()
            .filter(|(n, c)| own(c) && same_box(name, n))
            .count();
        let twins: Vec<&(String, crate::camera::CameraId)> = self
            .cameras
            .iter()
            .filter(|(n, c)| !own(c) && same_box(name, n))
            .collect();
        match twins.as_slice() {
            [twin] if ours == 1 => Some((*twin).clone()),
            _ => None,
        }
    }

    /// The cameras to offer: each Blackmagic box once, read through its own
    /// way — its sound comes with its pictures — its macOS-listed twin only
    /// chosen on purpose (see [`Self::macos_twin`]).
    pub fn cameras_listed(&self) -> Vec<(String, crate::camera::CameraId)> {
        let twins: Vec<crate::camera::CameraId> = self
            .cameras_with_own_sound
            .iter()
            .filter_map(|id| self.macos_twin(*id).map(|(_, twin)| twin))
            .collect();
        self.cameras
            .iter()
            .filter(|(_, id)| !twins.contains(id))
            .cloned()
            .collect()
    }
}
